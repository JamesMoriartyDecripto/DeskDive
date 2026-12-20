//! Opt-in native Wayland input for wlroots-family compositors.
//!
//! Uses zwlr_virtual_pointer_v1 and zwp_virtual_keyboard_v1, which niri exposes
//! to desktop clients. Physical takeover comes from the evdev monitor in the
//! parent module; injection alone never claims a healthy physical monitor.
//!
//! The keymap is a small generated XKB text keymap. Every distinct keysym gets
//! a logical evdev code starting at 1, matching the wtype technique, so
//! arbitrary Unicode characters do not depend on the user's keyboard layout.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd};
use std::time::Instant;

use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, delegate_noop,
    protocol::{wl_registry, wl_seat::WlSeat},
};

use crate::desktop::{DesktopError, MouseButton, Rect};

mod wire {
    #![allow(
        dead_code,
        non_camel_case_types,
        non_snake_case,
        non_upper_case_globals,
        unused_imports,
        unused_variables,
        clippy::all
    )]
    pub(crate) mod virtual_pointer {
        #![allow(
            dead_code,
            non_camel_case_types,
            non_snake_case,
            non_upper_case_globals,
            unused_imports,
            unused_variables,
            clippy::all
        )]
        use wayland_client;
        pub(crate) use wayland_client::protocol::wl_pointer;
        use wayland_client::protocol::*;

        pub mod __interfaces {
            use wayland_client::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!(
                "./protocols/wlr-virtual-pointer-unstable-v1.xml"
            );
        }

        use self::__interfaces::*;

        wayland_scanner::generate_client_code!("./protocols/wlr-virtual-pointer-unstable-v1.xml");
    }

    pub(crate) mod virtual_keyboard {
        #![allow(
            dead_code,
            non_camel_case_types,
            non_snake_case,
            non_upper_case_globals,
            unused_imports,
            unused_variables,
            clippy::all
        )]
        use wayland_client;
        use wayland_client::protocol::*;
        pub(crate) use wayland_client::protocol::{wl_keyboard, wl_seat};

        pub mod __interfaces {
            use wayland_client::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("./protocols/virtual-keyboard-unstable-v1.xml");
        }

        use self::__interfaces::*;

        wayland_scanner::generate_client_code!("./protocols/virtual-keyboard-unstable-v1.xml");
    }
}

use wire::virtual_keyboard::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wire::virtual_keyboard::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wire::virtual_pointer::wl_pointer::{Axis, AxisSource, ButtonState};
use wire::virtual_pointer::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wire::virtual_pointer::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

const KEYMAP_FORMAT_XKB_V1: u32 = 1;
const MAX_SLOTS: usize = 240;
const POINTER_EXTENT: u32 = 100_000;
const WHEEL_STEP: f64 = 15.0;
const TEXT_KEY_PAUSE: std::time::Duration = std::time::Duration::from_millis(2);

pub(crate) fn enabled() -> bool {
    parse_enabled(std::env::var("DESKDIVE_WAYLAND_INPUT").ok().as_deref())
}

fn parse_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

struct Global {
    name: u32,
    interface: String,
    version: u32,
}

#[derive(Default)]
struct InputState {
    globals: Vec<Global>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for InputState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => state.globals.push(Global {
                name,
                interface,
                version,
            }),
            wl_registry::Event::GlobalRemove { name } => {
                state.globals.retain(|global| global.name != name);
            }
            _ => {}
        }
    }
}

delegate_noop!(InputState: ignore WlSeat);
delegate_noop!(InputState: ignore ZwlrVirtualPointerManagerV1);
delegate_noop!(InputState: ignore ZwlrVirtualPointerV1);
delegate_noop!(InputState: ignore ZwpVirtualKeyboardManagerV1);
delegate_noop!(InputState: ignore ZwpVirtualKeyboardV1);

pub(crate) struct WaylandInput {
    conn: Connection,
    queue: EventQueue<InputState>,
    state: InputState,
    pointer: ZwlrVirtualPointerV1,
    keyboard: ZwpVirtualKeyboardV1,
    _seat: WlSeat,
    slots: Vec<u32>,
    slot_index: HashMap<u32, u32>,
    held_keys: HashSet<u32>,
    mods: u32,
    keymap_uploaded: bool,
    pointer_last: Option<(i32, i32)>,
    left: bool,
    right: bool,
    started: Instant,
}

impl WaylandInput {
    pub(crate) fn connect() -> Result<Self, DesktopError> {
        let conn = Connection::connect_to_env()
            .map_err(|error| DesktopError::Unavailable(format!("Wayland input: {error}")))?;
        let mut queue = conn.new_event_queue::<InputState>();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut state = InputState::default();
        queue
            .roundtrip(&mut state)
            .map_err(|error| DesktopError::Unavailable(format!("Wayland input: {error}")))?;
        let find = |interface: &str| {
            state
                .globals
                .iter()
                .find(|global| global.interface == interface)
                .map(|global| (global.name, global.version))
        };
        let Some((seat_name, seat_version)) = find("wl_seat") else {
            return Err(DesktopError::Unavailable(
                "Wayland input: compositor has no wl_seat".into(),
            ));
        };
        let Some((pointer_name, pointer_version)) = find("zwlr_virtual_pointer_manager_v1") else {
            return Err(DesktopError::Unavailable(
                "Wayland input: compositor lacks zwlr_virtual_pointer_manager_v1".into(),
            ));
        };
        let Some((keyboard_name, keyboard_version)) = find("zwp_virtual_keyboard_manager_v1")
        else {
            return Err(DesktopError::Unavailable(
                "Wayland input: compositor lacks zwp_virtual_keyboard_manager_v1".into(),
            ));
        };
        let seat = registry.bind::<WlSeat, _, _>(seat_name, seat_version.min(1), &qh, ());
        let pointer_manager = registry.bind::<ZwlrVirtualPointerManagerV1, _, _>(
            pointer_name,
            pointer_version.min(1),
            &qh,
            (),
        );
        let keyboard_manager = registry.bind::<ZwpVirtualKeyboardManagerV1, _, _>(
            keyboard_name,
            keyboard_version.min(1),
            &qh,
            (),
        );
        let pointer = pointer_manager.create_virtual_pointer(None, &qh, ());
        let keyboard = keyboard_manager.create_virtual_keyboard(&seat, &qh, ());
        queue
            .roundtrip(&mut state)
            .map_err(|error| DesktopError::Backend(format!("Wayland input: {error}")))?;
        Ok(Self {
            conn,
            queue,
            state,
            pointer,
            keyboard,
            _seat: seat,
            slots: Vec::new(),
            slot_index: HashMap::new(),
            held_keys: HashSet::new(),
            mods: 0,
            keymap_uploaded: false,
            pointer_last: None,
            left: false,
            right: false,
            started: Instant::now(),
        })
    }

    pub(crate) fn pointer_state(&self) -> Option<(i32, i32, bool, bool)> {
        self.pointer_last
            .map(|(x, y)| (x, y, self.left, self.right))
    }

    fn time_ms(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    fn flush(&self) -> Result<(), DesktopError> {
        self.conn
            .flush()
            .map_err(|error| DesktopError::Backend(format!("Wayland input: {error}")))
    }

    fn ensure_keymap(&mut self) -> Result<(), DesktopError> {
        if self.keymap_uploaded {
            return Ok(());
        }
        self.upload_keymap()
    }

    fn upload_keymap(&mut self) -> Result<(), DesktopError> {
        let text = keymap_text(&self.slots);
        let bytes = text.as_bytes();
        // SAFETY: a valid nul-terminated name is passed and a non-negative result
        // is a fresh descriptor owned exclusively by this File.
        let raw =
            unsafe { libc::memfd_create(c"deskdive-wayland-keymap".as_ptr(), libc::MFD_CLOEXEC) };
        if raw < 0 {
            return Err(DesktopError::Backend(format!(
                "Wayland input keymap: {}",
                std::io::Error::last_os_error()
            )));
        }
        let mut file = unsafe { File::from_raw_fd(raw) };
        file.write_all(bytes)
            .map_err(|error| DesktopError::Backend(format!("Wayland input keymap: {error}")))?;
        let size = u32::try_from(bytes.len())
            .map_err(|_| DesktopError::Backend("Wayland input keymap too large".into()))?;
        self.keyboard
            .keymap(KEYMAP_FORMAT_XKB_V1, file.as_fd(), size);
        self.queue
            .roundtrip(&mut self.state)
            .map_err(|error| DesktopError::Backend(format!("Wayland input keymap: {error}")))?;
        drop(file);
        self.keymap_uploaded = true;
        // Installing a keymap resets the compositor keyboard state.
        self.keyboard.modifiers(self.mods, 0, 0, 0);
        self.flush()
    }

    fn allocate_symbol(&mut self, sym: u32) -> Result<u32, DesktopError> {
        if let Some(&code) = self.slot_index.get(&sym) {
            return Ok(code);
        }
        if self.slots.len() >= MAX_SLOTS {
            return Err(DesktopError::InvalidInput(
                "too many distinct keysyms for the virtual keyboard".into(),
            ));
        }
        keysym_name(sym).ok_or_else(|| DesktopError::InvalidInput(format!("keysym {sym:#x}")))?;
        let code = self.slots.len() as u32 + 1;
        self.slots.push(sym);
        self.slot_index.insert(sym, code);
        self.upload_keymap()?;
        Ok(code)
    }

    pub(crate) fn move_absolute(
        &mut self,
        nx: f64,
        ny: f64,
        physical: (i32, i32),
    ) -> Result<(), DesktopError> {
        let x = (nx.clamp(0.0, 1.0) * f64::from(POINTER_EXTENT)).round() as u32;
        let y = (ny.clamp(0.0, 1.0) * f64::from(POINTER_EXTENT)).round() as u32;
        self.pointer
            .motion_absolute(self.time_ms(), x, y, POINTER_EXTENT, POINTER_EXTENT);
        self.pointer.frame();
        self.flush()?;
        self.pointer_last = Some(physical);
        Ok(())
    }

    pub(crate) fn button(
        &mut self,
        button: MouseButton,
        pressed: bool,
    ) -> Result<(), DesktopError> {
        let code = match button {
            MouseButton::Left => 0x110,
            MouseButton::Right => 0x111,
            MouseButton::Middle => 0x112,
        };
        let state = if pressed {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        };
        self.pointer.button(self.time_ms(), code, state);
        self.pointer.frame();
        self.flush()?;
        match button {
            MouseButton::Left => self.left = pressed,
            MouseButton::Right => self.right = pressed,
            MouseButton::Middle => {}
        }
        Ok(())
    }

    pub(crate) fn wheel(&mut self, delta: i32) -> Result<(), DesktopError> {
        if delta == 0 {
            return Ok(());
        }
        let steps = delta.unsigned_abs().min(16);
        // DeskDive Wheel delta is positive upward (X11 button 4). Wayland axis
        // values and discrete steps are positive downward.
        let direction = -delta.signum();
        let value = WHEEL_STEP * f64::from(steps) * f64::from(direction);
        let discrete = i32::try_from(steps).unwrap_or(1) * direction;
        let time = self.time_ms();
        self.pointer.axis_source(AxisSource::Wheel);
        self.pointer.axis(time, Axis::VerticalScroll, value);
        self.pointer
            .axis_discrete(time, Axis::VerticalScroll, value, discrete);
        self.pointer.frame();
        self.flush()
    }

    pub(crate) fn key(&mut self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        if let Some(mask) = modifier_mask(key) {
            if pressed {
                self.mods |= mask;
            } else {
                self.mods &= !mask;
            }
            self.ensure_keymap()?;
            self.keyboard.modifiers(self.mods, 0, 0, 0);
            return self.flush();
        }
        let sym = symbol(key).ok_or_else(|| DesktopError::InvalidInput(format!("keysym {key}")))?;
        let code = self.allocate_symbol(sym)?;
        self.send_key_code(code, pressed)?;
        if pressed {
            self.held_keys.insert(code);
        } else {
            self.held_keys.remove(&code);
        }
        Ok(())
    }

    fn send_key_code(&mut self, code: u32, pressed: bool) -> Result<(), DesktopError> {
        // The virtual keyboard protocol mirrors wl_keyboard.key_state: 1 pressed, 0 released.
        self.keyboard.key(self.time_ms(), code, u32::from(pressed));
        self.flush()
    }

    /// Synchronous by design; the Driver runs it on a blocking thread.
    pub(crate) fn type_text(&mut self, text: &str) -> Result<(), DesktopError> {
        let chars: Vec<char> = text.chars().collect();
        let mut start = 0;
        while start < chars.len() {
            let mut end = start;
            let mut unique = HashSet::new();
            while end < chars.len() {
                let sym = char_symbol(chars[end]);
                if !unique.contains(&sym) && unique.len() >= MAX_SLOTS {
                    break;
                }
                unique.insert(sym);
                end += 1;
            }
            self.prepare_chunk(&unique)?;
            for ch in &chars[start..end] {
                let sym = char_symbol(*ch);
                let code = *self
                    .slot_index
                    .get(&sym)
                    .ok_or_else(|| DesktopError::InvalidInput(format!("keysym {sym:#x}")))?;
                self.send_key_code(code, true)?;
                self.held_keys.insert(code);
                std::thread::sleep(TEXT_KEY_PAUSE);
                self.send_key_code(code, false)?;
                self.held_keys.remove(&code);
                std::thread::sleep(TEXT_KEY_PAUSE);
            }
            start = end;
        }
        Ok(())
    }

    fn prepare_chunk(&mut self, symbols: &HashSet<u32>) -> Result<(), DesktopError> {
        for &sym in symbols {
            keysym_name(sym)
                .ok_or_else(|| DesktopError::InvalidInput(format!("keysym {sym:#x}")))?;
        }
        let needed = symbols
            .iter()
            .filter(|sym| !self.slot_index.contains_key(sym))
            .count();
        if self.slots.len() + needed > MAX_SLOTS {
            if !self.held_keys.is_empty() {
                return Err(DesktopError::InvalidInput(
                    "cannot replace the Wayland keymap while a key is held".into(),
                ));
            }
            self.slots.clear();
            self.slot_index.clear();
            self.upload_keymap()?;
        }
        let added = symbols.iter().any(|sym| !self.slot_index.contains_key(sym));
        if added {
            for &sym in symbols {
                if self.slot_index.contains_key(&sym) {
                    continue;
                }
                let code = self.slots.len() as u32 + 1;
                self.slots.push(sym);
                self.slot_index.insert(sym, code);
            }
            self.upload_keymap()?;
        }
        Ok(())
    }
}

/// Physical pixels to compositor logical position.
pub(crate) fn normalized_layout_point(
    monitors: &[(Rect, Rect)],
    x: i32,
    y: i32,
) -> Result<(f64, f64), DesktopError> {
    let Some((physical, logical)) = monitors.iter().find(|(physical, _)| {
        x >= physical.x
            && y >= physical.y
            && x < physical.x.saturating_add(physical.width as i32)
            && y < physical.y.saturating_add(physical.height as i32)
    }) else {
        return Err(DesktopError::InvalidInput(format!(
            "point ({x}, {y}) is outside every Wayland monitor"
        )));
    };
    let left = monitors
        .iter()
        .map(|(_, logical)| logical.x)
        .min()
        .unwrap_or(0);
    let top = monitors
        .iter()
        .map(|(_, logical)| logical.y)
        .min()
        .unwrap_or(0);
    let right = monitors
        .iter()
        .map(|(_, logical)| logical.x.saturating_add(logical.width as i32))
        .max()
        .unwrap_or(left + 1);
    let bottom = monitors
        .iter()
        .map(|(_, logical)| logical.y.saturating_add(logical.height as i32))
        .max()
        .unwrap_or(top + 1);
    let width = f64::from((right - left).max(1));
    let height = f64::from((bottom - top).max(1));
    let lx = f64::from(logical.x)
        + f64::from(x - physical.x) * f64::from(logical.width) / f64::from(physical.width.max(1));
    let ly = f64::from(logical.y)
        + f64::from(y - physical.y) * f64::from(logical.height) / f64::from(physical.height.max(1));
    Ok((
        (lx - f64::from(left)) / width,
        (ly - f64::from(top)) / height,
    ))
}

fn modifier_mask(key: &str) -> Option<u32> {
    Some(match key.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => 1 << 2,
        "shift" => 1 << 0,
        "alt" => 1 << 3,
        "super" | "win" | "meta" | "cmd" => 1 << 6,
        _ => return None,
    })
}

fn symbol(key: &str) -> Option<u32> {
    let lower = key.to_ascii_lowercase();
    Some(match lower.as_str() {
        "ctrl" | "control" => 0xffe3,
        "shift" => 0xffe1,
        "alt" => 0xffe9,
        "super" | "win" | "meta" | "cmd" => 0xffeb,
        "esc" | "escape" => 0xff1b,
        "enter" | "return" => 0xff0d,
        "backspace" => 0xff08,
        "delete" | "del" => 0xffff,
        "tab" => 0xff09,
        "space" => 0x20,
        "home" => 0xff50,
        "left" | "arrowleft" => 0xff51,
        "up" | "arrowup" => 0xff52,
        "right" | "arrowright" => 0xff53,
        "down" | "arrowdown" => 0xff54,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        "end" => 0xff57,
        "insert" => 0xff63,
        s if s.chars().count() == 1 => char_symbol(s.chars().next()?),
        s if s.starts_with('f') => {
            0xffbd
                + s[1..]
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (1..=24).contains(n))?
        }
        _ => return None,
    })
}

fn char_symbol(ch: char) -> u32 {
    match ch {
        '\r' | '\n' => 0xff0d,
        '\t' => 0xff09,
        '\u{8}' => 0xff08,
        '\u{20}'..='\u{7e}' | '\u{a0}'..='\u{ff}' => ch as u32,
        _ => 0x0100_0000 | ch as u32,
    }
}

fn keysym_name(sym: u32) -> Option<String> {
    let name = match sym {
        0xff08 => "BackSpace",
        0xff09 => "Tab",
        0xff0d => "Return",
        0xff1b => "Escape",
        0xffff => "Delete",
        0xff50 => "Home",
        0xff51 => "Left",
        0xff52 => "Up",
        0xff53 => "Right",
        0xff54 => "Down",
        0xff55 => "Prior",
        0xff56 => "Next",
        0xff57 => "End",
        0xff63 => "Insert",
        0xffbe..=0xffd5 => return Some(format!("F{}", sym - 0xffbd)),
        _ => {
            let ch = match sym {
                0x0100_0000..=0x0110_ffff => char::from_u32(sym & 0x00ff_ffff),
                0x20..=0x7e | 0xa0..=0xff => char::from_u32(sym),
                _ => None,
            }?;
            return Some(format!("U{:04X}", ch as u32));
        }
    };
    Some(name.into())
}

/// Second-level keysym for the standard US layout, when Shift changes the
/// symbol. type_text maps each character directly and never relies on this;
/// it keeps key chords like Shift+a or Shift+1 faithful.
fn keysym_shifted(sym: u32) -> Option<u32> {
    let ch = match sym {
        0x20..=0x7e | 0xa0..=0xff => char::from_u32(sym)?,
        0x0100_0000..=0x0110_ffff => char::from_u32(sym & 0x00ff_ffff)?,
        _ => return None,
    };
    let shifted = match ch {
        'a'..='z' => ch.to_ascii_uppercase(),
        'A'..='Z' => return None,
        '1' => '!',
        '2' => '@',
        '3' => '#',
        '4' => '$',
        '5' => '%',
        '6' => '^',
        '7' => '&',
        '8' => '*',
        '9' => '(',
        '0' => ')',
        '-' => '_',
        '=' => '+',
        '[' => '{',
        ']' => '}',
        '\\' => '|',
        ';' => ':',
        '\'' => '"',
        ',' => '<',
        '.' => '>',
        '/' => '?',
        '`' => '~',
        other if other.is_alphabetic() => {
            let mut upper = other.to_uppercase();
            let first = upper.next()?;
            if upper.next().is_some() || first == other {
                return None;
            }
            first
        }
        _ => return None,
    };
    Some(if shifted.is_ascii() {
        shifted as u32
    } else {
        0x0100_0000 | shifted as u32
    })
}

fn keymap_text(slots: &[u32]) -> String {
    let mut text = String::from("xkb_keymap {\n");
    let maximum = slots.len() + 9;
    text.push_str("xkb_keycodes \"(unnamed)\" {\nminimum = 8;\n");
    text.push_str(&format!("maximum = {maximum};\n"));
    for index in 0..slots.len() {
        let code = index + 1;
        text.push_str(&format!("<K{code}> = {};\n", code + 8));
    }
    text.push_str("};\n");
    text.push_str("xkb_types \"(unnamed)\" { include \"complete\" };\n");
    text.push_str("xkb_compatibility \"(unnamed)\" { include \"complete\" };\n");
    text.push_str("xkb_symbols \"(unnamed)\" {\n");
    for (index, sym) in slots.iter().enumerate() {
        let code = index + 1;
        let name = keysym_name(*sym).unwrap_or_else(|| "NoSymbol".into());
        match keysym_shifted(*sym).and_then(keysym_name) {
            Some(shifted) => {
                text.push_str(&format!("key <K{code}> {{ [ {name}, {shifted} ] }};\n"))
            }
            None => text.push_str(&format!("key <K{code}> {{ [ {name} ] }};\n")),
        }
    }
    text.push_str("};\n};\n");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_button_enum_values_match_the_protocol() {
        assert_eq!(ButtonState::Released as u32, 0);
        assert_eq!(ButtonState::Pressed as u32, 1);
        assert_eq!(AxisSource::Wheel as u32, 0);
        assert_eq!(Axis::VerticalScroll as u32, 0);
    }

    #[test]
    fn opt_in_parses_truthy_values_only() {
        for value in ["1", "true", "YES", " on "] {
            assert!(parse_enabled(Some(value)), "{value}");
        }
        for value in [None, Some(""), Some("0"), Some("false"), Some("no")] {
            assert!(!parse_enabled(value), "{value:?}");
        }
    }

    #[test]
    fn modifiers_and_named_keys_match_x11_keysyms() {
        assert_eq!(modifier_mask("Ctrl"), Some(4));
        assert_eq!(modifier_mask("Shift"), Some(1));
        assert_eq!(modifier_mask("Alt"), Some(8));
        assert_eq!(modifier_mask("Super"), Some(64));
        assert_eq!(modifier_mask("a"), None);
        assert_eq!(symbol("Enter"), Some(0xff0d));
        assert_eq!(symbol("F12"), Some(0xffc9));
        assert_eq!(symbol("é"), Some(0xe9));
        assert_eq!(symbol("界"), Some(0x0100_754c));
        assert_eq!(symbol("F25"), None);
    }

    #[test]
    fn keymap_names_cover_unicode_and_named_keys() {
        assert_eq!(keysym_name(char_symbol('a')).as_deref(), Some("U0061"));
        assert_eq!(keysym_name(char_symbol('é')).as_deref(), Some("U00E9"));
        assert_eq!(keysym_name(char_symbol('😀')).as_deref(), Some("U1F600"));
        assert_eq!(keysym_name(0xff0d).as_deref(), Some("Return"));
        assert_eq!(
            keysym_name(symbol("PageUp").unwrap()).as_deref(),
            Some("Prior")
        );
        assert_eq!(keysym_name(symbol("F1").unwrap()).as_deref(), Some("F1"));
        assert_eq!(keysym_name(0x1234), None);
    }

    #[test]
    fn keymap_text_maps_each_symbol_to_a_logical_evdev_code() {
        let text = keymap_text(&[char_symbol('a'), char_symbol('é'), 0xff0d]);
        assert!(text.contains("<K1> = 9;"));
        assert!(text.contains("<K3> = 11;"));
        assert!(text.contains("key <K1> { [ U0061, U0041 ] };"));
        assert!(text.contains("key <K2> { [ U00E9, U00C9 ] };"));
        assert!(text.contains("key <K3> { [ Return ] };"));
        assert!(text.contains("maximum = 12;"));
        assert!(keymap_text(&[]).contains("maximum = 9;"));
    }

    #[test]
    fn physical_pixels_map_into_the_logical_workspace() {
        let dp = Rect {
            x: 0,
            y: 0,
            width: 3440,
            height: 1440,
        };
        let dp_logical = Rect {
            x: 0,
            y: 0,
            width: 3440,
            height: 1440,
        };
        let edp = Rect {
            x: 4587,
            y: 0,
            width: 2560,
            height: 1600,
        };
        let edp_logical = Rect {
            x: 3440,
            y: 0,
            width: 1920,
            height: 1200,
        };
        let monitors = [(dp, dp_logical), (edp, edp_logical)];
        let (nx, ny) = normalized_layout_point(&monitors, 1720, 720).unwrap();
        assert!((nx - 1720.0 / 5360.0).abs() < 1e-9, "{nx}");
        assert!((ny - 720.0 / 1440.0).abs() < 1e-9, "{ny}");
        let (nx, ny) = normalized_layout_point(&monitors, 4587 + 1280, 800).unwrap();
        assert!((nx - (3440.0 + 960.0) / 5360.0).abs() < 1e-9, "{nx}");
        assert!((ny - 600.0 / 1440.0).abs() < 1e-9, "{ny}");
        assert!(normalized_layout_point(&monitors, 4000, 100).is_err());
    }
}
