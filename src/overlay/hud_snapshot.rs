//! Retained HUD surface snapshot for optional Windows operator recording compositing.
//! Never affects `WDA_EXCLUDEFROMCAPTURE` or AI/MCP/review observations.

use std::sync::{Arc, Mutex};

use tiny_skia::Pixmap;

use crate::{
    desktop::Rect,
    recording::{RecordingError, RecordingErrorCode},
};

/// What a monitor capture omits. Passive marks are already in WGC / CAPTUREBLT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exclusion {
    All,
    TrustedOnly,
    None,
    Mixed,
}

impl Exclusion {
    /// Probe real pixels only after all three protected HWNDs read back WDA.
    pub fn verify(affinity: [bool; 3], pixels_excluded: impl FnOnce() -> bool) -> Self {
        match affinity {
            [true, true, true] if pixels_excluded() => Self::All,
            [false, false, false] => Self::None,
            _ => Self::Mixed,
        }
    }
}

#[derive(Clone, Debug)]
pub struct HudSnapshot {
    pub workspace: Rect,
    pub pill: Option<(Rect, Pixmap)>,
    pub panel: Option<(Rect, Pixmap)>,
    pub canvas: Option<(Rect, Pixmap)>,
}

struct State {
    exclusion: Option<Exclusion>,
    snapshot: Option<Arc<HudSnapshot>>,
    recording: bool,
    clean_recording: bool,
    // WGC queues frames and may reuse the previous frame. An exposed layer
    // cannot be made safe retroactively by hiding it before the next read.
    exposed: bool,
}

static HUD: Mutex<State> = Mutex::new(State {
    exclusion: None,
    snapshot: None,
    recording: false,
    clean_recording: false,
    exposed: false,
});

pub fn overlay_excluded() -> Option<bool> {
    HUD.lock().unwrap().exclusion.map(|e| e == Exclusion::All)
}

#[must_use]
pub struct RecordingGuard(());

pub fn clean_recording() -> bool {
    HUD.lock().unwrap().clean_recording
}

pub fn begin_recording(include_hud: bool) -> RecordingGuard {
    let mut hud = HUD.lock().unwrap();
    hud.recording = true;
    hud.clean_recording = !include_hud;
    hud.exposed = hud.exclusion.is_some_and(|e| e != Exclusion::All);
    RecordingGuard(())
}

impl Drop for RecordingGuard {
    fn drop(&mut self) {
        let mut hud = HUD.lock().unwrap();
        hud.recording = false;
        hud.clean_recording = false;
        hud.exposed = false;
        hud.snapshot = None;
    }
}

#[test]
fn only_an_active_clean_recording_excludes_passive_sharing() {
    assert!(!clean_recording());
    let guard = begin_recording(false);
    assert!(clean_recording());
    clear();
    assert!(clean_recording());
    drop(guard);
    assert!(!clean_recording());
    let _guard = begin_recording(true);
    assert!(!clean_recording());
}

pub fn current() -> Option<Arc<HudSnapshot>> {
    HUD.lock().unwrap().snapshot.clone()
}

/// Check at probe, start and after every source read, including a reused WGC frame.
pub fn for_recording(include_hud: bool) -> Result<Option<Arc<HudSnapshot>>, RecordingError> {
    let hud = HUD.lock().unwrap();
    match hud.exclusion {
        Some(Exclusion::Mixed) => Err(RecordingError::new(
            RecordingErrorCode::CleanUnsupported,
            "Windows cannot verify capture exclusion for every DeskDive window",
        )),
        Some(Exclusion::All | Exclusion::TrustedOnly) if include_hud => Ok(hud.snapshot.clone()),
        _ if !include_hud
            && (hud.exposed || hud.exclusion.is_some_and(|e| e != Exclusion::All)) =>
        {
            Err(RecordingError::new(
                RecordingErrorCode::CleanUnsupported,
                "Clean recording requires Windows capture exclusion and no shared annotations",
            ))
        }
        _ => Ok(None),
    }
}

pub fn update(
    workspace: Rect,
    exclusion: Exclusion,
    pill: Option<(Rect, &Pixmap)>,
    panel: Option<(Rect, &Pixmap)>,
    clear_panel: bool,
    canvas: Option<(Rect, &Pixmap)>,
) {
    let mut hud = HUD.lock().unwrap();
    hud.exclusion = Some(exclusion);
    if !hud.recording {
        return;
    }
    hud.exposed |= exclusion != Exclusion::All;
    let next = Arc::make_mut(hud.snapshot.get_or_insert_with(|| {
        Arc::new(HudSnapshot {
            workspace,
            pill: None,
            panel: None,
            canvas: None,
        })
    }));
    next.workspace = workspace;
    if let Some((bounds, image)) = pill {
        next.pill = Some((bounds, image.clone()));
    }
    if clear_panel {
        next.panel = None;
    } else if let Some((bounds, image)) = panel {
        next.panel = Some((bounds, image.clone()));
    }
    if let Some((bounds, image)) = canvas {
        next.canvas = Some((bounds, image.clone()));
    }
}

pub fn clear() {
    let mut hud = HUD.lock().unwrap();
    hud.exclusion = None;
    hud.snapshot = None;
}

// tiny-skia stores premultiplied RGBA. Bounds are absolute virtual-desktop
// pixels, so clip each surface before translating into the selected monitor.
pub fn composite(frame: &mut [u8], area: Rect, hud: &HudSnapshot) {
    for (bounds, image) in [&hud.canvas, &hud.pill, &hud.panel].into_iter().flatten() {
        let dx = i64::from(bounds.x) - i64::from(area.x);
        let dy = i64::from(bounds.y) - i64::from(area.y);
        let left = dx.max(0);
        let right = (dx + i64::from(image.width())).min(i64::from(area.width));
        if right <= left {
            continue;
        }
        let bottom = (dy + i64::from(image.height())).min(i64::from(area.height));
        let n = (right - left) as usize * 4;
        for y in dy.max(0)..bottom {
            let src = ((y - dy) * i64::from(image.width()) + left - dx) as usize * 4;
            let dst = (y * i64::from(area.width) + left) as usize * 4;
            let row = image.data()[src..src + n].as_chunks::<4>().0;
            for (out, &[r, g, b, a]) in frame[dst..dst + n]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(row)
            {
                if a == 0 {
                    continue;
                }
                let inv = u16::from(255 - a);
                for (channel, color) in out.iter_mut().zip([b, g, r]) {
                    *channel = color + ((u16::from(*channel) * inv + 127) / 255) as u8;
                }
                out[3] = 255;
            }
        }
    }
}
