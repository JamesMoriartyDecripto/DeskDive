use super::*;
#[cfg(any(test, target_os = "macos"))]
pub(in crate::overlay) fn appkit_event_instant(
    now: Instant,
    uptime_secs: f64,
    event_secs: f64,
) -> Instant {
    now.checked_sub(Duration::from_secs_f64((uptime_secs - event_secs).max(0.0)))
        .unwrap_or(now)
}

#[cfg(any(test, target_os = "macos"))]
pub(in crate::overlay) fn appkit_physical_click(source: Option<(i64, i64)>, marker: i64) -> bool {
    matches!(source, Some((0, user_data)) if user_data != marker)
}

#[cfg(any(target_os = "linux", windows))]
fn visibility_hook(
    weak: std::sync::Weak<mpsc::Sender<Request>>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Arc<dyn Fn(bool) -> Result<(), String> + Send + Sync> {
    // The registry must not keep the worker alive. The fallback runs on the
    // capture thread and needs a synchronous compositor acknowledgement.
    Arc::new(move |hide| {
        let sender = weak.upgrade().ok_or_else(|| closed().to_string())?;
        let (done, ack) = mpsc::sync_channel(1);
        #[cfg(target_os = "linux")]
        let command = if hide {
            Command::ForceHide
        } else {
            Command::ForceRestore
        };
        #[cfg(windows)]
        let command = if hide {
            Command::Hide
        } else {
            Command::Restore
        };
        sender
            .send((
                command,
                Box::new(move |result| {
                    let _ = done.send(result);
                }),
            ))
            .map_err(|_| closed().to_string())?;
        drop(sender);
        if let Some(waker) = &waker {
            waker();
        }
        ack.recv()
            .map_err(|_| closed().to_string())?
            .map_err(|e| e.to_string())
    })
}

#[cfg(target_os = "macos")]
pub(in crate::overlay) use macos::Panels as Windows;
#[cfg(target_os = "windows")]
pub(in crate::overlay) use win32::Windows;
#[cfg(target_os = "linux")]
pub(in crate::overlay) use x11::Windows;

pub(super) fn install<S: Surfaces>(
    _windows: &mut S,
    _weak: std::sync::Weak<mpsc::Sender<Request>>,
    _waker: Option<Arc<dyn Fn() + Send + Sync>>,
) -> ResultOf<()> {
    #[cfg(target_os = "linux")]
    _windows.set_visibility_hook(visibility_hook(_weak, _waker))?;
    #[cfg(windows)]
    {
        *crate::desktop::win32::VISIBILITY_HOOK.lock().unwrap() =
            Some(visibility_hook(_weak, _waker));
    }
    Ok(())
}

/// Both the card and its local detail viewport must belong to the acknowledged bitmap.
pub(super) fn card_scroll_hit(
    presentation: &HudPresentation,
    pill: &PillState,
    layout: &PillLayout,
) -> Option<(u64, Rect)> {
    let HudPresentation::Trusted(trusted) = presentation else {
        return None;
    };
    let card = layout.card.as_ref()?;
    let current = match trusted {
        TrustedPresentation::DesktopReview { prompt, .. } => {
            matches!(pill, PillState::Reviewing(shown) if shown == prompt)
                && prompt.deadline > Instant::now()
        }
        TrustedPresentation::AgentPermission {
            presentation_id,
            request,
            ..
        } => {
            matches!(&layout.permission, Some((id, shown)) if id == presentation_id && shown == request)
        }
    };
    if !current || card.overflow == 0 {
        return None;
    }
    let viewport = card.detail_viewport(layout.scale);
    (viewport.width > 0 && viewport.height > 0).then_some((trusted.presentation_id(), viewport))
}
