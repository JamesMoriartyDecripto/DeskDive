//! Read-only compositor metadata. No dispatchers, pointer probes or X11 state.
use super::{LogicalOutput, Rect, WaylandMonitor, WindowInfo, output_within, place_monitors};
use serde::{Deserialize, de::DeserializeOwned};
use std::{process::Command, time::Duration};

pub(super) fn detected() -> bool {
    std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok_and(|s| !s.trim().is_empty())
        || std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|s| {
            s.split(':')
                .any(|d| d.trim().eq_ignore_ascii_case("Hyprland"))
        })
}

fn query<T: DeserializeOwned>(request: &str) -> Option<T> {
    let result = output_within(
        Command::new("hyprctl").args(["-j", request]),
        Duration::from_millis(500),
    )
    .ok()?;
    if !result.status.success() {
        return None;
    }
    serde_json::from_slice(&result.stdout).ok()
}

#[derive(Deserialize)]
struct Monitor {
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: f64,
    transform: u8,
    disabled: Option<bool>,
    focused: Option<bool>,
}

impl Monitor {
    fn output(self) -> Option<LogicalOutput> {
        if self.name.trim().is_empty() || !self.scale.is_finite() || self.scale <= 0. {
            return None;
        }
        let native = match self.transform {
            0 | 2 | 4 | 6 => (self.width, self.height),
            1 | 3 | 5 | 7 => (self.height, self.width),
            _ => return None,
        };
        let logical = |n| (f64::from(n) / self.scale).round() as u32;
        Some(LogicalOutput {
            name: self.name,
            logical: Rect {
                x: self.x,
                y: self.y,
                width: logical(native.0),
                height: logical(native.1),
            },
            native,
            scale: self.scale,
        })
    }
}

/// Native fallback for sessions without a usable xdg-output snapshot. Never
/// mix a partial reply with another layout or infer a primary from focus.
pub(super) fn monitors() -> Option<Vec<WaylandMonitor>> {
    let reply: Vec<Monitor> = query("monitors")?;
    let outputs = reply
        .into_iter()
        .filter(|o| o.disabled != Some(true))
        .map(Monitor::output)
        .collect::<Option<Vec<_>>>()?;
    let mut monitors = place_monitors(outputs).ok()?;
    for monitor in &mut monitors {
        monitor.info.primary = false;
    }
    Some(monitors)
}

/// The display with keyboard focus, also when its workspace has no window.
pub(super) fn focused_monitor() -> Option<String> {
    query::<Vec<Monitor>>("monitors")?
        .into_iter()
        .find(|m| m.focused == Some(true))
        .map(|m| m.name)
}

#[derive(Deserialize)]
struct ActiveWindow {
    address: String,
    title: String,
    class: Option<String>,
    mapped: Option<bool>,
    hidden: Option<bool>,
    at: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
}

pub(super) fn active_window(monitors: &[WaylandMonitor]) -> Option<WindowInfo> {
    let window: ActiveWindow = query("activewindow")?;
    let address = u64::from_str_radix(window.address.strip_prefix("0x")?, 16).ok()?;
    if address == 0 || window.mapped == Some(false) || window.hidden == Some(true) {
        return None;
    }
    let bounds = window
        .at
        .zip(window.size)
        .and_then(|((x, y), (width, height))| {
            let region = Rect {
                x,
                y,
                width,
                height,
            };
            let mut matches = monitors
                .iter()
                .filter_map(|m| m.logical.project_region(region, m.info.bounds));
            let bounds = matches.next()?;
            matches.next().is_none().then_some(bounds)
        });
    Some(WindowInfo {
        id: window.address,
        title: window.title,
        app: window.class.filter(|name| !name.trim().is_empty()),
        editable: None,
        bounds,
    })
}
