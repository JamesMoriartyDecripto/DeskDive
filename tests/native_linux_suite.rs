#![cfg(all(target_os = "linux", feature = "wayland"))]

use deskdive::desktop;
use futures::StreamExt;
use std::{
    io::{Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    process::Command,
};

// Exercise the private Stage 2 stream without exporting a test API or changing
// the capture-only backend. Deterministic tests replace only the device endpoint.
mod physical {
    include!("../src/desktop/wayland/physical.rs");
    use tokio::io::AsyncWriteExt;
    use tokio::net::UnixListener;
    use tokio::time::timeout;

    fn socket_device(path: &Path) -> io::Result<Option<Device>> {
        let socket = std::os::unix::net::UnixStream::connect(path)?;
        socket.set_nonblocking(true)?;
        Ok(Some(Device {
            file: std::os::fd::OwnedFd::from(socket).into(),
            group: path.display().to_string(),
            escape: true,
        }))
    }

    #[tokio::test]
    #[ignore = "Explicit local probe of real evdev nodes, no Escape or release proof"]
    async fn real_evdev_read_only_open_probe() {
        let mut input = WAYLAND_MONITOR.sync_scope(true, events);
        // Fail on startup error, without waiting for or logging user input.
        if let Some(item) = futures::FutureExt::now_or_never(input.next()) {
            item.expect("evdev ended at startup").unwrap();
        }
        let mut devices = Vec::new();
        for fd in fs::read_dir("/proc/self/fd").unwrap() {
            let fd = fd.unwrap();
            let Ok(path) = fs::read_link(fd.path()) else {
                continue;
            };
            if path.parent() != Some(Path::new("/dev/input")) {
                continue;
            }
            let info =
                fs::read_to_string(Path::new("/proc/self/fdinfo").join(fd.file_name())).unwrap();
            let flags = info
                .lines()
                .find_map(|line| line.strip_prefix("flags:"))
                .unwrap();
            let flags = i32::from_str_radix(flags.trim(), 8).unwrap();
            assert_eq!(flags & libc::O_ACCMODE, libc::O_RDONLY);
            assert_ne!(flags & libc::O_NONBLOCK, 0);
            assert_ne!(flags & libc::O_CLOEXEC, 0);
            devices.push(path);
        }
        assert!(!devices.is_empty());
        devices.sort();
        eprintln!("Read-only evdev nodes {devices:?}");
    }

    #[tokio::test]
    async fn hotplug_adds_a_second_keyboard_and_removal_terminates_the_stream() {
        let dir = tempfile::tempdir().unwrap();
        let first = UnixListener::bind(dir.path().join("event0")).unwrap();
        let mut input = monitor(dir.path(), socket_device);
        let path = dir.path().join("event10");
        timeout(Duration::from_secs(3), async {
            let (mut a, _) = first.accept().await.unwrap();
            a.write_all(&tests::record(10_000, 1, 1, 1)).await.unwrap();
            let down = input.next().await.unwrap().unwrap();
            let second = UnixListener::bind(&path).unwrap();
            let (event, _b) = tokio::join!(input.next(), async {
                let (mut b, _) = second.accept().await.unwrap();
                b.write_all(&tests::record(10_000, 1, 1, 1)).await.unwrap();
                b
            });
            assert_eq!(event.unwrap().unwrap().kind, down.kind);
            std::fs::remove_file(path).unwrap();
            assert!(matches!(
                input.next().await,
                Some(Err(DesktopError::Backend(_)))
            ));
            assert!(input.next().await.is_none());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn mirrored_escape_preserves_release_and_the_next_press_interval() {
        let dir = tempfile::tempdir().unwrap();
        let a = UnixListener::bind(dir.path().join("event8")).unwrap();
        let b = UnixListener::bind(dir.path().join("event9")).unwrap();
        let mut input = monitor(dir.path(), |path| {
            let mut device = socket_device(path)?.unwrap();
            device.group = "same port".into();
            Ok(Some(device))
        });
        timeout(Duration::from_secs(3), async {
            let (mut first, _) = a.accept().await.unwrap();
            let (mut other, _) = b.accept().await.unwrap();
            first
                .write_all(&tests::record(10_000, 1, 1, 1))
                .await
                .unwrap();
            let down = input.next().await.unwrap().unwrap();
            for (us, value) in [(10_100, 1), (15_000, 2), (25_000, 0), (90_000, 1)] {
                other
                    .write_all(&tests::record(us, 1, 1, value))
                    .await
                    .unwrap();
            }
            let up = input.next().await.unwrap().unwrap();
            let next = input.next().await.unwrap().unwrap();
            assert_eq!(
                up.kind,
                InputKind::Key {
                    key: "Escape".into(),
                    pressed: false
                }
            );
            assert_eq!(next.kind, down.kind);
            assert_eq!(
                next.server_time_ms.unwrap() - down.server_time_ms.unwrap(),
                80
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn held_escape_then_eof_or_loss_of_sync_is_terminal() {
        for dropped in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let keyboard = UnixListener::bind(dir.path().join("event1")).unwrap();
            let mut input = monitor(dir.path(), socket_device);
            timeout(Duration::from_secs(3), async {
                let (mut feed, _) = keyboard.accept().await.unwrap();
                feed.write_all(&tests::record(123_000, 1, 1, 1))
                    .await
                    .unwrap();
                let down = input.next().await.unwrap().unwrap();
                assert_eq!(down.source, InputSource::Physical);
                assert_eq!(down.server_time_ms, Some(123));
                assert_eq!(
                    down.kind,
                    InputKind::Key {
                        key: "Escape".into(),
                        pressed: true
                    }
                );
                if dropped {
                    feed.write_all(&tests::record(130_000, 0, 3, 0))
                        .await
                        .unwrap();
                } else {
                    drop(feed);
                }
                assert!(matches!(
                    input.next().await,
                    Some(Err(DesktopError::Backend(_)))
                ));
                assert!(input.next().await.is_none());
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn unavailable_without_a_verified_escape_device() {
        let dir = tempfile::tempdir().unwrap();
        let _mouse = UnixListener::bind(dir.path().join("event0")).unwrap();
        let mut input = monitor(dir.path(), |path| {
            let mut mouse = socket_device(path)?.unwrap();
            mouse.escape = false;
            Ok(Some(mouse))
        });
        assert!(matches!(
            input.next().await,
            Some(Err(DesktopError::Unavailable(_)))
        ));
        assert!(input.next().await.is_none());
    }
}

#[tokio::test]
async fn wayland_evdev_requires_explicit_session_opt_in() {
    let config = deskdive::config::ControlSettings::default();
    assert!(!config.wayland_monitor);
    for mut stream in [
        physical::events(),
        physical::WAYLAND_MONITOR.sync_scope(config.wayland_monitor, physical::events),
    ] {
        assert!(matches!(
            stream.next().await,
            Some(Err(desktop::DesktopError::Unavailable(_)))
        ));
        assert!(stream.next().await.is_none());
    }
}

fn doctor(advertise: bool) -> serde_json::Value {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("wayland-test");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            // Session detection connects without a handshake.
            let mut request = [0; 12];
            if stream.read_exact(&mut request).is_err() {
                continue;
            }
            if &request == b"stop server!" {
                break;
            }
            let registry = u32::from_ne_bytes(request[8..].try_into().unwrap());
            stream.read_exact(&mut request).unwrap();
            let mut response = Vec::new();
            if advertise {
                // wl_registry.global(name, interface, version)
                let interface = b"zwlr_layer_shell_v1\0";
                response.extend(
                    [registry, 40 << 16, 1, 20]
                        .into_iter()
                        .flat_map(u32::to_ne_bytes),
                );
                response.extend(interface);
                response.extend(4u32.to_ne_bytes());
            }
            // wl_callback.done for wl_display.sync
            response.extend(&request[8..]);
            response.extend((12u32 << 16).to_ne_bytes());
            response.extend(1u32.to_ne_bytes());
            stream.write_all(&response).unwrap();
            let _ = stream.read(&mut [0]);
        }
    });
    let config = dir.path().join("offline.toml");
    std::fs::write(
        &config,
        "[routing]\nspeech='disabled'\nbrain='disabled'\nmotor='direct'\nverify='os'\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_deskdive"))
        .env_clear()
        .env("HOME", dir.path())
        .env("PATH", dir.path())
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("WAYLAND_DISPLAY", "wayland-test")
        .env("XDG_SESSION_TYPE", "wayland")
        .args(["doctor", "--json", "--session", "wayland", "--config"])
        .arg(config)
        .output()
        .unwrap();
    UnixStream::connect(socket)
        .unwrap()
        .write_all(b"stop server!")
        .unwrap();
    server.join().unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn doctor_distinguishes_layer_shell_from_capture_and_input() {
    for advertised in [false, true] {
        let report = doctor(advertised);
        let checks = report["checks"].as_array().unwrap();
        let check = |name| {
            checks
                .iter()
                .find(|c| c["name"] == name)
                .unwrap_or_else(|| panic!("{report}"))
        };
        let overlay = check("Wayland overlay");
        assert_eq!(overlay["ok"], advertised);
        let detail = overlay["detail"].as_str().unwrap();
        assert!(detail.contains(if advertised {
            "Guide"
        } else {
            "no zwlr_layer_shell_v1"
        }));
        assert_eq!(check("Input injection")["ok"], false);
        assert_eq!(check("Wayland capture")["ok"], false);
    }
}

#[test]
fn black_wayland_frame_does_not_blame_xwayland() {
    use deskdive::desktop::wayland::WaylandDesktop;
    let mut image = image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 0, 0, 255]));
    let hint = WaylandDesktop::blank_capture_diagnostic(&image).unwrap();
    assert!(hint.contains("monitor") && !hint.contains("XWayland"));
    image.put_pixel(0, 1, image::Rgba([0, 0, 1, 255]));
    assert!(WaylandDesktop::blank_capture_diagnostic(&image).is_none());
}

#[test]
fn register_refreshes_plasma_5_cache_when_only_kf5_is_installed() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let cache = home.path().join("kbuildsycoca5");
    std::fs::write(&cache, "#!/bin/sh\necho \"$@\" > \"$HOME/refresh\"\n").unwrap();
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_deskdive"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", home.path())
        .arg("register")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("refresh")).unwrap(),
        "--noincremental\n"
    );
}
