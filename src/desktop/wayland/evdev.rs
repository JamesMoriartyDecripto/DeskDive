//! Read-only physical input monitor for opt-in Wayland input.
//!
//! Wayland compositors do not expose physical input origin. With
//! DESKDIVE_WAYLAND_INPUT=1, read /dev/input/event* so physical mouse or
//! keyboard activity pauses automation immediately. Devices are opened
//! read-only and never grabbed. Missing permissions or devices leave
//! physical_input_monitoring false, which keeps acting fail-closed.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::PathBuf,
};

use futures::stream;
use tokio::sync::mpsc;

use crate::desktop::{DesktopError, InputEvent, InputKind, InputSource, MouseButton};

const EVENT_SIZE: usize = 24;
const MAX_EVENTS_PER_READ: usize = 64;

const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;

const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_WHEEL: u16 = 8;

const KEY_ESC: u16 = 1;
const KEY_ENTER: u16 = 28;
const KEY_LEFTCTRL: u16 = 29;
const KEY_RIGHTCTRL: u16 = 97;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_MAX: u16 = 0x120;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct RawInputEvent {
    time: libc::timeval,
    kind: u16,
    code: u16,
    value: i32,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<RawInputEvent>() == EVENT_SIZE);

fn parse_raw(raw: &RawInputEvent) -> Option<InputEvent> {
    // Ignore kernel key autorepeat (value 2) so holding Escape or a modifier
    // cannot count as multiple presses.
    if raw.value == 2 && raw.kind == EV_KEY {
        return None;
    }
    let kind = match (raw.kind, raw.code) {
        (EV_KEY, BTN_LEFT | BTN_RIGHT | BTN_MIDDLE) => InputKind::Button {
            button: match raw.code {
                BTN_LEFT => MouseButton::Left,
                BTN_RIGHT => MouseButton::Right,
                _ => MouseButton::Middle,
            },
            pressed: raw.value == 1,
            on_overlay: false,
        },
        (EV_KEY, code) if code < BTN_LEFT => InputKind::Key {
            key: match code {
                KEY_ESC => "Escape",
                KEY_ENTER => "Enter",
                KEY_LEFTCTRL | KEY_RIGHTCTRL => "Ctrl",
                _ => "Key",
            }
            .into(),
            pressed: raw.value == 1,
        },
        (EV_KEY, code) if code < BTN_MAX => return None,
        (EV_REL, REL_X) if raw.value != 0 => InputKind::Motion {
            dx: f64::from(raw.value),
            dy: 0.0,
        },
        (EV_REL, REL_Y) if raw.value != 0 => InputKind::Motion {
            dx: 0.0,
            dy: f64::from(raw.value),
        },
        (EV_REL, REL_WHEEL) if raw.value != 0 => InputKind::Scroll { delta: raw.value },
        _ => return None,
    };
    let millis = raw
        .time
        .tv_sec
        .saturating_mul(1000)
        .saturating_add(raw.time.tv_usec / 1000);
    Some(InputEvent {
        source: InputSource::Physical,
        at: tokio::time::Instant::now(),
        server_time_ms: Some(millis as u32),
        kind,
    })
}

fn decode_bytes(bytes: &[u8]) -> Vec<InputEvent> {
    bytes
        .as_chunks::<EVENT_SIZE>()
        .0
        .iter()
        .filter_map(|chunk| {
            // SAFETY: RawInputEvent is a plain C layout of exactly EVENT_SIZE
            // bytes on supported 64-bit Linux targets, and chunk is that long.
            let raw = unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast::<RawInputEvent>()) };
            parse_raw(&raw)
        })
        .collect()
}

fn device_paths() -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir("/dev/input") else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            (name.starts_with("event") && !name.contains('.')).then(|| entry.path())
        })
        .collect();
    paths.sort();
    paths
}

struct Device {
    path: PathBuf,
    id: (u64, u64),
    file: File,
}

fn open_device(path: &PathBuf) -> io::Result<Device> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let metadata = std::fs::metadata(path)?;
    Ok(Device {
        path: path.clone(),
        id: (metadata.dev(), metadata.ino()),
        file,
    })
}

fn refresh_devices(devices: &mut Vec<Device>) {
    devices.retain(|device| {
        std::fs::metadata(&device.path)
            .is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == device.id)
    });
    for path in device_paths() {
        if devices.iter().any(|device| device.path == path) {
            continue;
        }
        if let Ok(device) = open_device(&path) {
            devices.push(device);
        }
    }
}

/// True when at least one /dev/input/event* device can be opened read-only.
pub(crate) fn probe() -> bool {
    device_paths().iter().any(|path| open_device(path).is_ok())
}

fn poll_once(devices: &mut [Device], timeout_ms: i32) -> bool {
    let mut fds: Vec<libc::pollfd> = devices
        .iter()
        .map(|device| libc::pollfd {
            fd: device.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // SAFETY: fds points to a valid slice of pollfd entries for this call.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    if ready <= 0 {
        return false;
    }
    fds.iter().any(|fd| fd.revents != 0)
}

fn read_available(
    file: &mut File,
    tx: &mpsc::UnboundedSender<Result<InputEvent, DesktopError>>,
) -> io::Result<()> {
    let mut buffer = [0u8; EVENT_SIZE * MAX_EVENTS_PER_READ];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                for event in decode_bytes(&buffer[..n]) {
                    if tx.send(Ok(event)).is_err() {
                        return Err(io::ErrorKind::BrokenPipe.into());
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

fn run(tx: mpsc::UnboundedSender<Result<InputEvent, DesktopError>>) {
    let mut devices: Vec<Device> = Vec::new();
    refresh_devices(&mut devices);
    if devices.is_empty() {
        let _ = tx.send(Err(DesktopError::Unavailable(
            "physical input monitor unavailable: cannot read /dev/input/event* (add the user to the input group)".into(),
        )));
        return;
    }
    loop {
        if tx.is_closed() {
            return;
        }
        if poll_once(&mut devices, 500) {
            let mut index = 0;
            while index < devices.len() {
                match read_available(&mut devices[index].file, &tx) {
                    Ok(()) => index += 1,
                    Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return,
                    Err(_) => {
                        devices.remove(index);
                    }
                }
            }
        }
        refresh_devices(&mut devices);
        if devices.is_empty() {
            let _ = tx.send(Err(DesktopError::Unavailable(
                "physical input monitor unavailable: all input devices disappeared".into(),
            )));
            return;
        }
    }
}

pub(crate) fn subscribe() -> futures::stream::BoxStream<'static, Result<InputEvent, DesktopError>> {
    let (tx, rx) = mpsc::unbounded_channel();
    match std::thread::Builder::new()
        .name("deskdive-evdev-monitor".into())
        .spawn(move || run(tx))
    {
        Ok(_) => Box::pin(stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|event| (event, rx))
        })),
        Err(error) => Box::pin(stream::once(async move {
            Err(DesktopError::Unavailable(format!(
                "physical input monitor unavailable: {error}"
            )))
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(secs: i64, usec: i64, kind: u16, code: u16, value: i32) -> RawInputEvent {
        RawInputEvent {
            time: libc::timeval {
                tv_sec: secs,
                tv_usec: usec,
            },
            kind,
            code,
            value,
        }
    }

    #[test]
    fn escape_is_reported_for_double_escape_but_repeat_is_ignored() {
        let press = parse_raw(&raw(10, 500_000, EV_KEY, KEY_ESC, 1)).unwrap();
        assert!(matches!(
            press.kind,
            InputKind::Key { ref key, pressed: true } if key == "Escape"
        ));
        assert_eq!(press.server_time_ms, Some(10_500));
        assert_eq!(press.source, InputSource::Physical);
        assert!(parse_raw(&raw(10, 500_000, EV_KEY, KEY_ESC, 2)).is_none());
        let release = parse_raw(&raw(10, 600_000, EV_KEY, KEY_ESC, 0)).unwrap();
        assert!(matches!(
            release.kind,
            InputKind::Key { ref key, pressed: false } if key == "Escape"
        ));
    }

    #[test]
    fn mouse_buttons_motion_and_scroll_map_to_input_kinds() {
        assert!(matches!(
            parse_raw(&raw(1, 0, EV_KEY, BTN_LEFT, 1)).unwrap().kind,
            InputKind::Button {
                button: MouseButton::Left,
                pressed: true,
                on_overlay: false,
            }
        ));
        assert!(matches!(
            parse_raw(&raw(1, 0, EV_KEY, BTN_RIGHT, 0)).unwrap().kind,
            InputKind::Button {
                button: MouseButton::Right,
                pressed: false,
                ..
            }
        ));
        assert!(matches!(
            parse_raw(&raw(1, 0, EV_REL, REL_X, -5)).unwrap().kind,
            InputKind::Motion { dx, dy } if dx == -5.0 && dy == 0.0
        ));
        assert!(matches!(
            parse_raw(&raw(1, 0, EV_REL, REL_WHEEL, 1)).unwrap().kind,
            InputKind::Scroll { delta: 1 }
        ));
        assert!(parse_raw(&raw(1, 0, EV_KEY, 0x113, 1)).is_none());
        assert!(parse_raw(&raw(1, 0, 3, 0, 1)).is_none());
    }

    #[test]
    fn decode_bytes_reads_packed_events() {
        let event = raw(2, 1_000, EV_KEY, KEY_ENTER, 1);
        let bytes = unsafe {
            std::slice::from_raw_parts((&event as *const RawInputEvent).cast::<u8>(), EVENT_SIZE)
        };
        let events = decode_bytes(bytes);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0].kind,
            InputKind::Key { ref key, pressed: true } if key == "Enter"
        ));
        assert!(decode_bytes(&bytes[..10]).is_empty());
    }
}
