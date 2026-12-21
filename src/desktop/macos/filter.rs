use super::InputSource;

// Also passed by value to the capture bridge. Zero denotes an ordered-out surface.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FilterCacheState {
    pub generation: u64,
    pub display: u32,
    pub ids: [u32; 3],
}
impl FilterCacheState {
    pub fn covers(self, next: Self) -> bool {
        self.display == next.display
            && self.generation == next.generation
            && covers_ids(self.ids, next.ids)
    }
}

pub fn covers_ids(old: [u32; 3], next: [u32; 3]) -> bool {
    old == next || next.into_iter().all(|id| id == 0 || old.contains(&id))
}

pub fn active_ids(mut ids: [u32; 3]) -> ([u32; 3], usize) {
    ids.sort_unstable();
    let hidden = ids.partition_point(|&id| id == 0);
    ids.rotate_left(hidden);
    (ids, ids.len() - hidden)
}

// A visible window can have no interactive region (TrayOnly).
pub fn valid_hud(ids: [u32; 3], pill_surface: bool, panel: bool) -> bool {
    ids[0] != 0 && pill_surface == (ids[1] != 0) && panel == (ids[2] != 0)
}

pub fn event_source(pid: i64, data: i64, marker: i64) -> InputSource {
    if data == marker {
        InputSource::Synthetic
    } else if pid == 0 {
        InputSource::Physical
    } else {
        InputSource::ExternalInjected
    }
}

pub fn on_overlay(ids: [u32; 3], target: i64, inside: bool) -> bool {
    if target == 0 {
        inside
    } else {
        target == i64::from(ids[1]) || target == i64::from(ids[2])
    }
}

pub enum Hit {
    Outside,
    Panel,
    Pill,
    TrustedPill,
}

// This only exempts a click from takeover. AppKit authenticates the decision.
pub fn button_on_overlay(
    source: InputSource,
    ids: [u32; 3],
    target: i64,
    recipient: i64,
    hit: Hit,
) -> bool {
    let own = i64::from(std::process::id());
    if source != InputSource::Physical || (recipient != 0 && recipient != own) {
        return false;
    }
    let inside = match hit {
        Hit::Pill | Hit::TrustedPill => ids[1] != 0,
        Hit::Panel => ids[2] != 0,
        Hit::Outside => false,
    };
    // The annotated window can disagree with the recipient on a trusted click.
    on_overlay(ids, target, inside)
        || (recipient == own && inside && matches!(hit, Hit::TrustedPill))
}
