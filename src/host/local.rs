use futures::future::BoxFuture;
use image::codecs::jpeg::JpegEncoder;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use super::{
    Host, HostError, HostObservation, ObserveResult, ObserveToken, Rejection, SubmissionOutcome,
    observation::crop,
};
use crate::{
    control::{
        ControlError, ControlHandle, ControlStatus, Envelope, GrantOwner, ResultMsg,
        SessionResetOutcome, SessionResetReason, SessionState, Update,
    },
    desktop::{CaptureRequest, FRAME_HISTORY_BYTES, Observation, Rect},
};

#[derive(Clone, Debug)]
pub struct LocalHost {
    control: ControlHandle,
    jpeg_encodes: Arc<AtomicU64>,
    monitor_id: Option<String>,
}

impl LocalHost {
    pub fn new(control: ControlHandle) -> Self {
        Self {
            control,
            jpeg_encodes: Default::default(),
            monitor_id: None,
        }
    }

    /// Actual JPEG encoder invocations across clones of this host.
    pub fn jpeg_encodes(&self) -> u64 {
        self.jpeg_encodes.load(Ordering::Relaxed)
    }

    pub fn with_monitor(mut self, monitor_id: Option<String>) -> Self {
        self.monitor_id = monitor_id;
        self
    }

    /// Preserve native geometry and pixels for local consumers (pointer checks,
    /// differential capture). Validate the crop before publishing its frame ID.
    pub async fn capture(
        &self,
        mut request: CaptureRequest,
        roi: Option<Rect>,
    ) -> Result<Observation, HostError> {
        request.monitor_id = request.monitor_id.or_else(|| self.monitor_id.clone());
        match roi {
            Some(roi) => self.control.observe_roi(request, roi).await,
            None => self.control.observe(request).await,
        }
        .map_err(|error| match error {
            ControlError::Blocked(state) => HostError::Blocked(state),
            other => HostError::Control(other),
        })
    }

    pub fn control(&self) -> &ControlHandle {
        &self.control
    }
}

impl Host for LocalHost {
    fn status(&self) -> BoxFuture<'_, Result<ControlStatus, HostError>> {
        Box::pin(async move { Ok(self.control.client_status().await?.0) })
    }

    fn observe(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
    ) -> BoxFuture<'_, Result<HostObservation, HostError>> {
        Box::pin(async move {
            let obs = self.capture(request, roi).await?;
            let encodes = self.jpeg_encodes.clone();
            tokio::task::spawn_blocking(move || encode(obs, None, &encodes))
                .await
                .map_err(|_| HostError::Unavailable("capture encode task aborted".into()))?
        })
    }

    fn observe_since(
        &self,
        mut request: CaptureRequest,
        roi: Option<Rect>,
        since: Option<ObserveToken>,
    ) -> BoxFuture<'_, Result<ObserveResult, HostError>> {
        Box::pin(async move {
            request.monitor_id = request.monitor_id.or_else(|| self.monitor_id.clone());
            let mut capture = request.clone();
            if roi.is_some() {
                // The action frame remains the full display. Resize only after cropping.
                capture.max_size = None;
            }
            let obs = self.capture(capture, roi).await?;
            let encodes = self.jpeg_encodes.clone();
            tokio::task::spawn_blocking(move || {
                let cropped = roi.map(|r| crop(&obs.frame, obs.bounds, r, request.max_size));
                let token = ObserveToken::from_frame(
                    &obs,
                    request,
                    roi,
                    cropped.as_ref().unwrap_or(&obs.frame),
                );
                if since.as_ref() == Some(&token) {
                    return Ok(ObserveResult::Unchanged {
                        observation_id: obs.observation_id,
                        bounds: obs.bounds,
                        monitors: obs.monitors,
                        active_window: obs.active_window,
                        pointer: obs.pointer,
                        digest: token.raw_digest,
                    });
                }
                let mut full = encode(obs, cropped, &encodes)?;
                full.attach_token(&token)?;
                Ok(ObserveResult::Full(full))
            })
            .await
            .map_err(|_| HostError::Unavailable("capture encode task aborted".into()))?
        })
    }

    fn submit(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
    ) -> BoxFuture<'_, Result<SubmissionOutcome, HostError>> {
        Box::pin(async move {
            Ok(self
                .submit_with_options(owner, envelope, update, super::SubmitOptions::default())
                .await?
                .outcome)
        })
    }

    fn submit_with_options(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
        options: super::SubmitOptions,
    ) -> BoxFuture<'_, Result<super::SubmitReply, HostError>> {
        Box::pin(async move {
            options.validate(owner, &update)?;
            // An omitted wire owner must never bypass the execution grant.
            let mut res = self
                .control
                .submit_with_options(
                    Some(owner.unwrap_or(GrantOwner::Cli)),
                    envelope,
                    update,
                    options,
                )
                .await;
            let frame = res.as_mut().ok().and_then(|(_, frame)| frame.take());
            let outcome = match res {
                Err(ControlError::Busy(holder)) => Err(HostError::Busy(holder)),
                Err(ControlError::Blocked(state)) => {
                    Ok(SubmissionOutcome::Rejected(Rejection::Blocked(state)))
                }
                Err(ControlError::Desktop(crate::desktop::DesktopError::Unavailable(reason))) => {
                    Err(HostError::Unavailable(reason))
                }
                Err(ControlError::InvalidRequest(msg)) => {
                    Ok(SubmissionOutcome::Rejected(Rejection::Invalid(msg)))
                }
                Err(ControlError::InvalidRoi { .. }) => Ok(SubmissionOutcome::Rejected(
                    Rejection::Invalid("invalid roi".into()),
                )),
                Err(err) => Ok(SubmissionOutcome::Rejected(Rejection::Failed(
                    err.to_string(),
                ))),
                Ok((msg, _)) => {
                    let (pending, state) = if matches!(msg, ResultMsg::Nack { .. }) {
                        let (st, _) = self.control.client_status().await?;
                        (st.review_id, st.state)
                    } else {
                        (None, SessionState::Ready)
                    };
                    Ok(SubmissionOutcome::from_result(msg, pending, state))
                }
            }?;
            // Bound optional feedback before encoding, without losing the applied outcome.
            let observation = if options.return_observation
                && matches!(outcome, SubmissionOutcome::Applied { .. })
                && let Some(frame) = frame
                && frame.frame.len() <= FRAME_HISTORY_BYTES
            {
                let encodes = self.jpeg_encodes.clone();
                tokio::task::spawn_blocking(move || encode(frame, None, &encodes))
                    .await
                    .ok()
                    .and_then(Result::ok)
            } else {
                None
            };
            Ok(super::SubmitReply {
                outcome,
                observation,
            })
        })
    }

    fn pause(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { Ok(self.control.pause().await?) })
    }

    fn resume(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { Ok(self.control.resume().await?) })
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { Ok(self.control.stop().await?) })
    }

    fn reset_session(&self) -> BoxFuture<'_, Result<SessionResetOutcome, HostError>> {
        Box::pin(async move {
            Ok(self
                .control
                .reset_session(SessionResetReason::UserRequested)
                .await?)
        })
    }
}

fn encode(
    obs: Observation,
    cropped: Option<image::RgbaImage>,
    encodes: &AtomicU64,
) -> Result<HostObservation, HostError> {
    let mut image = Vec::new();
    encodes.fetch_add(1, Ordering::Relaxed);
    JpegEncoder::new(&mut image)
        .encode_image(cropped.as_ref().unwrap_or(&obs.frame))
        .map_err(|e| HostError::Unavailable(e.to_string()))?;
    Ok(HostObservation {
        observation_id: obs.observation_id,
        bounds: obs.bounds,
        image,
        monitors: obs.monitors,
        active_window: obs.active_window,
        pointer: obs.pointer,
    })
}
