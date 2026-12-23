//! Opt-in native Wayland input for wlroots-family compositors.
//!
//! Uses zwlr_virtual_pointer_v1 and zwp_virtual_keyboard_v1, which niri exposes
//! to desktop clients. Physical takeover comes from the evdev monitor in the
//! parent module; injection alone never claims a healthy physical monitor.
//!
//! The keymap is a small generated XKB text keymap, as wtype does, so arbitrary
//! Unicode characters do not depend on the user's keyboard layout. Named keys
//! sit on their real evdev codes. Characters take only printable key codes,
//! because clients act on some codes whatever the keysym: Chromium deletes on
//! KEY_BACKSPACE, reloads on KEY_F5 and closes the window on KEY_CLOSE.

use std::collections::HashSet;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd};
use std::sync::Mutex;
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
/// Evdev codes of the printable keys, the only codes a character may use.
/// Their count bounds the distinct characters in one keymap.
const CHAR_CODES: [u32; 49] = [
    2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, // 1 to =
    16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, // q to ]
    30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, // a to `
    43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, // \ to /
    57, 86, // space, 102nd
];
/// The US layout character on each CHAR_CODES key. Compositor shortcuts such
/// as Hyprland's `SUPER, code:11` match the physical key, so a chord's
/// character must sit on the key where a real keyboard has it.
const US_LAYOUT: &str = "1234567890-=qwertyuiop[]asdfghjkl;'`\\zxcvbnm,./ <";
const POINTER_EXTENT: u32 = 100_000;
const WHEEL_STEP: f64 = 15.0;
const TEXT_KEY_PAUSE: std::time::Duration = std::time::Duration::from_millis(1);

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
    keyboard_manager: ZwpVirtualKeyboardManagerV1,
    keyboard: ZwpVirtualKeyboardV1,
    seat: WlSeat,
    /// Characters in the current keymap; the one at index i is on CHAR_CODES[i].
    slots: Vec<u32>,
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
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self, DesktopError> {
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
            keyboard_manager,
            keyboard,
            seat,
            slots: us_slots(),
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
        self.install_keymap(self.slots.clone())
    }

    /// Hyprland applies only the first keymap a virtual keyboard receives, so
    /// every later keymap goes to a fresh keyboard, as wtype does per run.
    /// The slots are committed only once the keymap is sent.
    fn install_keymap(&mut self, slots: Vec<u32>) -> Result<(), DesktopError> {
        // A held key belongs to the current keyboard and must be released there.
        if self.keymap_uploaded && !self.held_keys.is_empty() {
            return Err(DesktopError::InvalidInput(
                "cannot replace the Wayland keymap while a key is held".into(),
            ));
        }
        let text = keymap_text(&slots);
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
        if self.keymap_uploaded {
            let fresh =
                self.keyboard_manager
                    .create_virtual_keyboard(&self.seat, &self.queue.handle(), ());
            std::mem::replace(&mut self.keyboard, fresh).destroy();
        }
        self.keyboard
            .keymap(KEYMAP_FORMAT_XKB_V1, file.as_fd(), size);
        self.queue
            .roundtrip(&mut self.state)
            .map_err(|error| DesktopError::Backend(format!("Wayland input keymap: {error}")))?;
        drop(file);
        self.keymap_uploaded = true;
        self.slots = slots;
        // A fresh keyboard starts with no modifiers held.
        self.keyboard.modifiers(self.mods, 0, 0, 0);
        self.flush()
    }

    fn code(&self, sym: u32) -> Option<u32> {
        named_code(sym).or_else(|| {
            let index = self.slots.iter().position(|&slot| slot == sym)?;
            Some(CHAR_CODES[index])
        })
    }

    fn allocate_symbol(&mut self, sym: u32) -> Result<u32, DesktopError> {
        if let Some(index) = US_LAYOUT.chars().position(|ch| char_symbol(ch) == sym) {
            if self.slots.get(index) == Some(&sym) {
                self.ensure_keymap()?;
            } else {
                // Typed text may have moved it; put the whole layout back.
                self.install_keymap(us_slots())?;
            }
            return Ok(CHAR_CODES[index]);
        }
        if let Some(code) = self.code(sym) {
            self.ensure_keymap()?;
            return Ok(code);
        }
        keysym_name(sym).ok_or_else(|| DesktopError::InvalidInput(format!("keysym {sym:#x}")))?;
        let mut slots = if self.slots.len() < CHAR_CODES.len() {
            self.slots.clone()
        } else {
            Vec::new()
        };
        slots.push(sym);
        self.install_keymap(slots)?;
        Ok(CHAR_CODES[self.slots.len() - 1])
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

    /// Press and release in one flush, so no text key outlives the call.
    fn tap(&mut self, sym: u32) -> Result<(), DesktopError> {
        let code = self
            .code(sym)
            .ok_or_else(|| DesktopError::InvalidInput(format!("keysym {sym:#x}")))?;
        let time = self.time_ms();
        self.keyboard.key(time, code, 1);
        self.keyboard.key(time, code, 0);
        self.flush()
    }

    /// `symbols` are distinct characters, at most CHAR_CODES.len() of them.
    fn prepare_chunk(&mut self, symbols: &[u32]) -> Result<(), DesktopError> {
        for &sym in symbols {
            keysym_name(sym)
                .ok_or_else(|| DesktopError::InvalidInput(format!("keysym {sym:#x}")))?;
        }
        let needed = symbols
            .iter()
            .filter(|sym| !self.slots.contains(sym))
            .count();
        if needed == 0 {
            return self.ensure_keymap();
        }
        let mut slots = if self.slots.len() + needed > CHAR_CODES.len() {
            Vec::new()
        } else {
            self.slots.clone()
        };
        for &sym in symbols {
            if !slots.contains(&sym) {
                slots.push(sym);
            }
        }
        self.install_keymap(slots)
    }
}

/// Async so that dropping the action stops typing between characters. The
/// lock covers one keymap update or one key tap, never an await.
pub(crate) async fn type_text(input: &Mutex<WaylandInput>, text: &str) -> Result<(), DesktopError> {
    let symbols: Vec<u32> = text.chars().map(char_symbol).collect();
    let mut start = 0;
    while start < symbols.len() {
        // In order of first appearance, so the same text gets the same codes.
        let mut chars = Vec::new();
        let mut end = start;
        while end < symbols.len() {
            let sym = symbols[end];
            if named_code(sym).is_none() && !chars.contains(&sym) {
                if chars.len() == CHAR_CODES.len() {
                    break;
                }
                chars.push(sym);
            }
            end += 1;
        }
        input.lock().unwrap().prepare_chunk(&chars)?;
        for &sym in &symbols[start..end] {
            input.lock().unwrap().tap(sym)?;
            tokio::time::sleep(TEXT_KEY_PAUSE).await;
        }
        start = end;
    }
    Ok(())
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
    let mut lower = key.to_ascii_lowercase();
    // Models also write "Page_Down", "page down" or "PgDn".
    if lower.chars().count() > 1 {
        lower.retain(|c| c != '_' && c != ' ');
    }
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
        "pageup" | "pgup" | "prior" => 0xff55,
        "pagedown" | "pgdn" | "next" => 0xff56,
        "end" => 0xff57,
        "insert" => 0xff63,
        s if punctuation(s).is_some() => char_symbol(punctuation(s)?),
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

/// Punctuation keys by name, as models write them: "Ctrl+plus" zooms in.
fn punctuation(name: &str) -> Option<char> {
    Some(match name {
        "plus" | "kpadd" | "kpplus" | "numpadadd" | "add" => '+',
        "minus" | "kpsubtract" | "kpminus" | "numpadsubtract" | "subtract" | "hyphen" => '-',
        "equal" | "equals" => '=',
        "comma" => ',',
        "period" | "dot" => '.',
        "slash" => '/',
        "backslash" => '\\',
        "semicolon" => ';',
        "apostrophe" | "quote" => '\'',
        "grave" => '`',
        "bracketleft" => '[',
        "bracketright" => ']',
        "asterisk" | "kpmultiply" => '*',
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

/// The real evdev code of a named key, so KeyboardEvent.code and shortcuts
/// match a physical keyboard.
fn named_code(sym: u32) -> Option<u32> {
    Some(match sym {
        0xff1b => 1,                           // Escape
        0xff08 => 14,                          // BackSpace
        0xff09 => 15,                          // Tab
        0xff0d => 28,                          // Return
        0xff50 => 102,                         // Home
        0xff52 => 103,                         // Up
        0xff55 => 104,                         // Prior
        0xff51 => 105,                         // Left
        0xff53 => 106,                         // Right
        0xff57 => 107,                         // End
        0xff54 => 108,                         // Down
        0xff56 => 109,                         // Next
        0xff63 => 110,                         // Insert
        0xffff => 111,                         // Delete
        0xffbe..=0xffc7 => sym - 0xffbe + 59,  // F1 to F10
        0xffc8..=0xffc9 => sym - 0xffc8 + 87,  // F11, F12
        0xffca..=0xffd5 => sym - 0xffca + 183, // F13 to F24
        _ => return None,
    })
}

fn us_slots() -> Vec<u32> {
    US_LAYOUT.chars().map(char_symbol).collect()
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

/// Every named key is always present, so pressing one never needs a new keymap.
fn keymap_text(slots: &[u32]) -> String {
    let named = (0xff00..=0xffff).filter_map(|sym| Some((named_code(sym)?, sym)));
    let keys: Vec<(u32, u32)> = named
        .chain(CHAR_CODES.into_iter().zip(slots.iter().copied()))
        .collect();
    let maximum = keys.iter().map(|&(code, _)| code + 8).max().unwrap_or(8);
    let mut text = String::from("xkb_keymap {\n");
    text.push_str("xkb_keycodes \"(unnamed)\" {\nminimum = 8;\n");
    text.push_str(&format!("maximum = {maximum};\n"));
    for &(code, _) in &keys {
        text.push_str(&format!("<K{code}> = {};\n", code + 8));
    }
    text.push_str("};\n");
    text.push_str("xkb_types \"(unnamed)\" { include \"complete\" };\n");
    text.push_str("xkb_compatibility \"(unnamed)\" { include \"complete\" };\n");
    text.push_str("xkb_symbols \"(unnamed)\" {\n");
    for &(code, sym) in &keys {
        let name = keysym_name(sym).unwrap_or_else(|| "NoSymbol".into());
        match keysym_shifted(sym).and_then(keysym_name) {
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
    use std::collections::{HashMap, VecDeque};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::fs::FileExt;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::time::Duration;

    #[derive(Clone, Debug, PartialEq)]
    enum Sent {
        Keymap(String),
        Key { code: u32, pressed: bool },
        Modifiers(u32),
        Destroy,
    }

    type Log = Arc<Mutex<Vec<(u32, Sent)>>>;

    /// The client's byte stream plus the descriptors that arrive with it.
    struct Wire {
        stream: UnixStream,
        bytes: VecDeque<u8>,
        fds: VecDeque<OwnedFd>,
    }

    impl Wire {
        fn read_exact(&mut self, out: &mut [u8]) -> bool {
            while self.bytes.len() < out.len() {
                let mut data = [0u8; 4096];
                let mut control = [0u64; 32];
                let mut iov = libc::iovec {
                    iov_base: data.as_mut_ptr().cast(),
                    iov_len: data.len(),
                };
                // SAFETY: msghdr is plain data and every pointer in it refers to a
                // live local buffer of the stated length.
                let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
                msg.msg_iov = &mut iov;
                msg.msg_iovlen = 1;
                msg.msg_control = control.as_mut_ptr().cast();
                msg.msg_controllen = std::mem::size_of_val(&control);
                let read = unsafe {
                    libc::recvmsg(self.stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC)
                };
                if read <= 0 {
                    return false;
                }
                self.bytes.extend(&data[..read as usize]);
                // SAFETY: the kernel filled msg; SCM_RIGHTS data is an array of
                // descriptors this process now owns.
                unsafe {
                    let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
                    while !cmsg.is_null() {
                        if (*cmsg).cmsg_level == libc::SOL_SOCKET
                            && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                        {
                            let len = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                            let fds = libc::CMSG_DATA(cmsg).cast::<i32>();
                            for index in 0..len / 4 {
                                let fd = fds.add(index).read_unaligned();
                                self.fds.push_back(OwnedFd::from_raw_fd(fd));
                            }
                        }
                        cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
                    }
                }
            }
            let len = out.len();
            for (byte, read) in out.iter_mut().zip(self.bytes.drain(..len)) {
                *byte = read;
            }
            true
        }
    }

    /// A compositor on the far end of a socketpair that logs every request a
    /// virtual keyboard receives, keymaps as their text.
    fn fake_compositor() -> (WaylandInput, Log) {
        let (client, server) = UnixStream::pair().unwrap();
        let log = Log::default();
        let server_log = log.clone();
        std::thread::spawn(move || serve(server, &server_log));
        let conn = Connection::from_socket(client).unwrap();
        (WaylandInput::from_connection(conn).unwrap(), log)
    }

    fn serve(stream: UnixStream, log: &Log) {
        let mut writer = stream.try_clone().unwrap();
        let mut wire = Wire {
            stream,
            bytes: VecDeque::new(),
            fds: VecDeque::new(),
        };
        let mut send = |object: u32, opcode: u32, body: &[u8]| {
            let size = (8 + body.len()) as u32;
            let mut message = object.to_ne_bytes().to_vec();
            message.extend(((size << 16) | opcode).to_ne_bytes());
            message.extend(body);
            std::io::Write::write_all(&mut writer, &message).unwrap();
        };
        let (mut registry, mut manager, mut keyboards) = (0, 0, HashSet::new());
        let mut header = [0u8; 8];
        while wire.read_exact(&mut header) {
            let object = u32::from_ne_bytes(header[..4].try_into().unwrap());
            let word = u32::from_ne_bytes(header[4..].try_into().unwrap());
            let mut body = vec![0u8; (word >> 16) as usize - 8];
            assert!(wire.read_exact(&mut body));
            let args: Vec<u32> = body
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&chunk| u32::from_ne_bytes(chunk))
                .collect();
            match (object, word & 0xffff) {
                // wl_display.sync: done, then free the callback id.
                (1, 0) => {
                    send(args[0], 0, &0u32.to_ne_bytes());
                    send(1, 1, &args[0].to_ne_bytes());
                }
                // wl_display.get_registry: announce the three globals.
                (1, 1) => {
                    registry = args[0];
                    for (name, interface) in [
                        (1u32, "wl_seat"),
                        (2, "zwlr_virtual_pointer_manager_v1"),
                        (3, "zwp_virtual_keyboard_manager_v1"),
                    ] {
                        let mut global = name.to_ne_bytes().to_vec();
                        global.extend((interface.len() as u32 + 1).to_ne_bytes());
                        global.extend(interface.as_bytes());
                        global.resize(global.len() + 4 - interface.len() % 4, 0);
                        global.extend(1u32.to_ne_bytes());
                        send(registry, 0, &global);
                    }
                }
                (id, 0) if id == registry && args[0] == 3 => manager = *args.last().unwrap(),
                (id, 0) if id == manager => {
                    keyboards.insert(args[1]);
                }
                (id, opcode) if keyboards.contains(&id) => {
                    let sent = match opcode {
                        // keymap(format, fd, size): the fd travels out of band.
                        0 => {
                            let file = File::from(wire.fds.pop_front().unwrap());
                            let mut text = vec![0u8; args[1] as usize];
                            file.read_exact_at(&mut text, 0).unwrap();
                            Sent::Keymap(String::from_utf8(text).unwrap())
                        }
                        1 => Sent::Key {
                            code: args[1],
                            pressed: args[2] == 1,
                        },
                        2 => Sent::Modifiers(args[0]),
                        _ => Sent::Destroy,
                    };
                    log.lock().unwrap().push((id, sent));
                }
                _ => {}
            }
        }
    }

    /// Waits until the compositor has handled every request sent so far, checks
    /// what Hyprland needs and returns the log.
    fn settle(input: &Mutex<WaylandInput>, log: &Log) -> Vec<(u32, Sent)> {
        let mut input = input.lock().unwrap();
        let WaylandInput { queue, state, .. } = &mut *input;
        queue.roundtrip(state).unwrap();
        let log = log.lock().unwrap().clone();
        let (mut keymapped, mut destroyed) = (HashSet::new(), HashSet::new());
        let mut held = HashSet::new();
        for (keyboard, sent) in &log {
            let keyboard = *keyboard;
            assert!(!destroyed.contains(&keyboard), "{sent:?} after destroy");
            match *sent {
                Sent::Keymap(_) => assert!(keymapped.insert(keyboard), "second keymap"),
                Sent::Destroy => {
                    assert!(!held.iter().any(|&(k, _)| k == keyboard), "destroyed held");
                    destroyed.insert(keyboard);
                }
                Sent::Key { code, pressed } => {
                    assert!(keymapped.contains(&keyboard), "key before keymap");
                    let changed = if pressed {
                        held.insert((keyboard, code))
                    } else {
                        held.remove(&(keyboard, code))
                    };
                    assert!(changed, "{sent:?} repeats the key state");
                }
                Sent::Modifiers(_) => assert!(keymapped.contains(&keyboard)),
            }
        }
        log
    }

    fn presses(log: &[(u32, Sent)]) -> usize {
        log.iter()
            .filter(|(_, sent)| matches!(sent, Sent::Key { pressed: true, .. }))
            .count()
    }

    /// Each evdev code's keysym levels, read as a compositor reads the keymap:
    /// key names resolve through the keycodes section, whose codes must be
    /// distinct and within the declared maximum.
    fn parse_keymap(text: &str) -> HashMap<u32, Vec<String>> {
        let maximum: u32 = text
            .lines()
            .find_map(|line| line.strip_prefix("maximum = ")?.strip_suffix(';'))
            .unwrap()
            .parse()
            .unwrap();
        let (mut keycodes, mut levels) = (HashMap::new(), HashMap::new());
        for line in text.lines() {
            if let Some((name, keycode)) = line.strip_prefix('<').and_then(|l| l.split_once("> = "))
            {
                let keycode: u32 = keycode.strip_suffix(';').unwrap().parse().unwrap();
                assert!((8..=maximum).contains(&keycode), "{line} past {maximum}");
                assert!(!keycodes.values().any(|&code| code == keycode - 8), "{line}");
                keycodes.insert(name, keycode - 8);
            } else if let Some((name, syms)) =
                line.strip_prefix("key <").and_then(|l| l.split_once("> { [ "))
            {
                let syms = syms.strip_suffix(" ] };").unwrap();
                levels.insert(keycodes[name], syms.split(", ").map(String::from).collect());
            }
        }
        levels
    }

    /// Each press as the compositor reads it: the evdev code and the keysym it
    /// has in its keyboard's keymap.
    fn typed(log: &[(u32, Sent)]) -> Vec<(u32, String)> {
        let mut keymaps = HashMap::new();
        let mut typed = Vec::new();
        for (keyboard, sent) in log {
            match sent {
                Sent::Keymap(text) => {
                    keymaps.insert(*keyboard, parse_keymap(text));
                }
                Sent::Key {
                    code,
                    pressed: true,
                } => typed.push((*code, keymaps[keyboard][code][0].clone())),
                _ => {}
            }
        }
        typed
    }

    /// The keysyms a physical keyboard produces for `text`.
    fn keysyms(text: &str) -> Vec<String> {
        text.chars()
            .map(|ch| match ch {
                '\n' => "Return".into(),
                '\t' => "Tab".into(),
                '\u{8}' => "BackSpace".into(),
                ch => format!("U{:04X}", ch as u32),
            })
            .collect()
    }

    /// Printable keys in linux/input-event-codes.h.
    fn printable(code: u32) -> bool {
        matches!(code, 2..=13 | 16..=27 | 30..=41 | 43..=53 | 57 | 86)
    }

    /// (key name, keysym, evdev code) of every named key.
    fn named_keys() -> Vec<(String, String, u32)> {
        let fixed = [
            ("escape", "Escape", 1),
            ("backspace", "BackSpace", 14),
            ("tab", "Tab", 15),
            ("enter", "Return", 28),
            ("home", "Home", 102),
            ("up", "Up", 103),
            ("pageup", "Prior", 104),
            ("left", "Left", 105),
            ("right", "Right", 106),
            ("end", "End", 107),
            ("down", "Down", 108),
            ("pagedown", "Next", 109),
            ("insert", "Insert", 110),
            ("delete", "Delete", 111),
        ];
        let function = (1..=24).map(|n| {
            let code = match n {
                1..=10 => 58 + n,
                11 | 12 => 76 + n,
                _ => 170 + n,
            };
            (format!("f{n}"), format!("F{n}"), code)
        });
        fixed
            .into_iter()
            .map(|(key, sym, code)| (key.into(), sym.into(), code))
            .chain(function)
            .collect()
    }

    /// Distinct characters well past the 49 printable codes, mixed with the
    /// named keys that text can carry.
    fn many_characters() -> String {
        let ascii: String = (' '..='~').collect();
        let latin: String = ('¡'..='ÿ').collect();
        format!("hello, world!\n{ascii}\t{latin}€界😀\u{8}è\nhello again, world!")
    }

    /// Asserts each typed character produced its keysym, characters on
    /// printable codes and Return, Tab and BackSpace on their real codes.
    fn assert_typed(text: &str, typed: &[(u32, String)]) {
        let names: Vec<&String> = typed.iter().map(|(_, name)| name).collect();
        assert_eq!(names, keysyms(text).iter().collect::<Vec<_>>());
        for (ch, &(code, _)) in text.chars().zip(typed) {
            match ch {
                '\n' => assert_eq!(code, 28),
                '\t' => assert_eq!(code, 15),
                '\u{8}' => assert_eq!(code, 14),
                ch => assert!(printable(code), "{ch:?} on {code}"),
            }
        }
    }

    #[tokio::test]
    async fn text_past_the_pool_types_fully_on_printable_codes() {
        let (input, log) = fake_compositor();
        let input = Mutex::new(input);
        let text = many_characters();
        type_text(&input, &text).await.unwrap();
        assert_typed(&text, &typed(&settle(&input, &log)));
    }

    #[test]
    fn keys_past_the_pool_press_fully_on_printable_codes() {
        let (input, log) = fake_compositor();
        let input = Mutex::new(input);
        // Lowercase only: key() reads a single letter case-insensitively.
        let keys: String = ('!'..='@').chain('['..='`').chain('à'..='ÿ').collect();
        for ch in keys.chars() {
            let key = ch.to_string();
            input.lock().unwrap().key(&key, true).unwrap();
            input.lock().unwrap().key(&key, false).unwrap();
        }
        assert_typed(&keys, &typed(&settle(&input, &log)));
    }

    #[tokio::test]
    async fn named_keys_press_their_real_evdev_codes() {
        let (input, log) = fake_compositor();
        let input = Mutex::new(input);
        let named = named_keys();
        type_text(&input, "a").await.unwrap();
        for (key, _, _) in &named {
            input.lock().unwrap().key(key, true).unwrap();
            input.lock().unwrap().key(key, false).unwrap();
        }
        let typed = typed(&settle(&input, &log));
        let expected: Vec<(u32, String)> = named
            .into_iter()
            .map(|(_, sym, code)| (code, sym))
            .collect();
        assert_eq!(typed[1..], expected);
    }

    #[tokio::test]
    async fn the_same_requests_press_the_same_codes() {
        let mut runs = Vec::new();
        for _ in 0..2 {
            let (input, log) = fake_compositor();
            let input = Mutex::new(input);
            input.lock().unwrap().key("q", true).unwrap();
            input.lock().unwrap().key("q", false).unwrap();
            type_text(&input, &many_characters()).await.unwrap();
            runs.push(typed(&settle(&input, &log)));
        }
        assert_eq!(runs[0], runs[1]);
    }

    #[tokio::test]
    async fn new_symbols_after_the_first_keymap_reach_a_fresh_keyboard() {
        let (input, log) = fake_compositor();
        let input = Mutex::new(input);
        for (key, pressed) in [("ctrl", true), ("a", true), ("a", false), ("ctrl", false)] {
            input.lock().unwrap().key(key, pressed).unwrap();
        }
        type_text(&input, "hello world").await.unwrap();
        type_text(&input, "xyz è").await.unwrap();
        let log = settle(&input, &log);
        assert_eq!(presses(&log), 1 + 11 + 5);
        // Ctrl, set on the first keyboard, is still held for the 'a' press.
        let a = log
            .iter()
            .position(|(_, sent)| matches!(sent, Sent::Key { pressed: true, .. }))
            .unwrap();
        let modifiers = log[..a]
            .iter()
            .rev()
            .find_map(|(keyboard, sent)| match *sent {
                Sent::Modifiers(mods) if *keyboard == log[a].0 => Some(mods),
                _ => None,
            });
        assert_eq!(modifiers, Some(1 << 2));
    }

    #[tokio::test]
    async fn chord_characters_press_their_us_layout_keys() {
        let (input, log) = fake_compositor();
        let input = Mutex::new(input);
        for key in ["3", "2", "a"] {
            input.lock().unwrap().key(key, true).unwrap();
            input.lock().unwrap().key(key, false).unwrap();
        }
        // Typed text may take the keys over; the next chord puts them back.
        type_text(&input, "è").await.unwrap();
        input.lock().unwrap().key("2", true).unwrap();
        input.lock().unwrap().key("2", false).unwrap();
        let codes: Vec<u32> = typed(&settle(&input, &log))
            .into_iter()
            .map(|(code, _)| code)
            .collect();
        assert_eq!(codes[..3], [4, 3, 30]);
        assert_eq!(codes.last(), Some(&3));
    }

    #[test]
    fn a_new_symbol_is_refused_while_a_key_is_held() {
        let (input, log) = fake_compositor();
        let input = Mutex::new(input);
        input.lock().unwrap().key("a", true).unwrap();
        let refused = input.lock().unwrap().key("è", true);
        assert!(matches!(refused, Err(DesktopError::InvalidInput(_))));
        input.lock().unwrap().key("a", false).unwrap();
        input.lock().unwrap().key("è", true).unwrap();
        input.lock().unwrap().key("è", false).unwrap();
        assert_eq!(presses(&settle(&input, &log)), 2);
    }

    #[tokio::test]
    async fn dropping_type_text_stops_typing() {
        let (input, log) = fake_compositor();
        let input = Mutex::new(input);
        let text = "the quick brown fox ".repeat(30);
        let typing = type_text(&input, &text);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), typing)
                .await
                .is_err()
        );
        let at_drop = presses(&settle(&input, &log));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let later = presses(&settle(&input, &log));
        assert!(at_drop > 0 && at_drop < text.len(), "{at_drop}");
        assert_eq!(later, at_drop);
    }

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
        assert_eq!(symbol("plus"), Some(0x2b));
        assert_eq!(symbol("KP_Add"), Some(0x2b));
        assert_eq!(symbol("equal"), Some(0x3d));
        assert_eq!(symbol("minus"), Some(0x2d));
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
    fn keymap_text_puts_named_keys_on_real_codes_and_characters_on_printable_ones() {
        let named: HashMap<u32, Vec<String>> = named_keys()
            .into_iter()
            .map(|(_, sym, code)| (code, vec![sym]))
            .collect();
        assert_eq!(parse_keymap(&keymap_text(&[])), named);
        let keymap = parse_keymap(&keymap_text(&[
            char_symbol('a'),
            char_symbol('é'),
            char_symbol(','),
        ]));
        let mut characters: Vec<Vec<String>> = keymap
            .into_iter()
            .filter(|(code, levels)| named.get(code) != Some(levels))
            .map(|(code, levels)| {
                assert!(printable(code), "{levels:?} on {code}");
                levels
            })
            .collect();
        characters.sort();
        assert_eq!(
            characters,
            [["U002C", "U003C"], ["U0061", "U0041"], ["U00E9", "U00C9"]]
        );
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
