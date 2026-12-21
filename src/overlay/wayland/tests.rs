use super::*;
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    time::Duration,
};
use wayland_client::Connection;

#[test]
fn kwin_fractional_output_starts_at_4608() {
    use crate::desktop::{kwin::LogicalOutput, wayland::overlay_monitors};

    let outputs = [
        LogicalOutput {
            name: "DP-1".into(),
            logical: Rect {
                x: 0,
                y: 0,
                width: 3840,
                height: 1600,
            },
            native: (3840, 1600),
            scale: 1.0,
        },
        LogicalOutput {
            name: "DP-2".into(),
            logical: Rect {
                x: 3840,
                y: 0,
                width: 1200,
                height: 2133,
            },
            native: (1440, 2560),
            // The rotated monitor's two integer logical axes imply 1.20009376...
            scale: (1440. / 1200. + 2560. / 2133.) * 0.5,
        },
    ];
    let monitors = overlay_monitors(&outputs).unwrap();
    assert_eq!(monitors[1].bounds.x, 4608);
    // At 1x the first display ends before the 1.2x grid's next origin.
    assert!(!monitors.iter().any(|m| m.bounds.contains(4607, 0)));
    let mut adjoining = outputs;
    adjoining[0].native = (4608, 1920);
    adjoining[0].scale = 1.2;
    let monitors = overlay_monitors(&adjoining).unwrap();
    assert!(monitors[0].bounds.contains(4607, 0));
    assert!(monitors[1].bounds.contains(4608, 0));
    assert_eq!(monitors[1].bounds.width, 1440);
    assert_eq!(monitors[1].bounds.height, 2560);
}

#[test]
fn signed_staggered_outputs_keep_native_edges_and_real_gaps() {
    use crate::desktop::{CoordinateMapper, kwin::LogicalOutput, wayland::overlay_monitors};

    let output = |name: &str, x, y| LogicalOutput {
        name: name.into(),
        logical: Rect {
            x,
            y,
            width: 1371,
            height: 771,
        },
        native: (1920, 1080),
        scale: 1.4,
    };
    let outputs = [
        output("above", 0, -771),
        output("right", 1371, 0),
        output("left", -1371, -20),
        output("center", 0, 0),
        output("below", 0, 772),
        LogicalOutput {
            name: "far".into(),
            logical: Rect {
                x: 2752,
                y: 0,
                width: 800,
                height: 600,
            },
            native: (800, 600),
            scale: 1.0,
        },
    ];
    let map = CoordinateMapper::new(overlay_monitors(&outputs).unwrap()).unwrap();
    let bounds = |id| map.bounds(Some(id)).unwrap();
    assert_eq!((bounds("left").x, bounds("left").y), (-1920, -28));
    assert_eq!(bounds("above").y, -1080);
    assert_eq!(bounds("center").x, 0);
    assert_eq!(bounds("right").x, 1920);
    assert_eq!(bounds("far").width, 800);
    let at = |x, y| map.to_logical(None, map.to_normalized(None, x, y).unwrap());
    for (x, y, id) in [
        (-1, 0, "left"),
        (0, -1, "above"),
        (0, 0, "center"),
        (1919, 0, "center"),
        (1920, 0, "right"),
        (3839, 0, "right"),
    ] {
        let point = at(x, y).unwrap();
        assert_eq!(point.monitor_id, id);
        assert_eq!(
            map.to_physical(None, map.from_logical(None, &point).unwrap())
                .unwrap(),
            (x, y)
        );
    }
    assert!(at(0, 1080).is_err());
    assert!(at(3840, 0).is_err());
    assert!(at(-1, 1079).is_err());
}

#[test]
fn missing_layer_shell_reports_the_compositor_limitation() {
    let (client, mut server) = UnixStream::pair().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    // A compositor with an empty registry still answers wl_display.sync.
    let compositor = std::thread::spawn(move || {
        let mut request = [0; 12];
        server.read_exact(&mut request).unwrap(); // get_registry
        server.read_exact(&mut request).unwrap(); // sync
        let mut done = [0; 12];
        done[..4].copy_from_slice(&request[8..]);
        done[4..8].copy_from_slice(&(12u32 << 16).to_ne_bytes());
        server.write_all(&done).unwrap();
        server
    });
    let result = Windows::from_connection(Connection::from_socket(client).unwrap());
    assert!(matches!(result, Err(OverlayError::Unavailable(reason))
        if reason.contains("compositor lacks zwlr_layer_shell_v1")));
    compositor.join().unwrap();
}

#[test]
fn display_only_hud_sleeps_until_woken() -> ResultOf<()> {
    if std::env::var_os("DESKDIVE_TEST_WAYLAND").is_none() {
        return Ok(());
    }
    assert_eq!(has_layer_shell(), Some(true));
    let mut hud = Windows::new()?;
    assert!(!hud.supports_confirmation());
    assert_eq!(hud.poll_interval(), None);
    assert_eq!(
        hud.capture_strategy()?,
        crate::overlay::CaptureStrategy::Hide
    );
    let displays = hud.displays()?;
    let primary = displays.first().expect("wayland screen");
    assert!(primary.bounds.width > 0 && primary.bounds.height > 0);
    assert!(hud.ui_scale(primary)? > 0.);
    assert!(hud.poll()?.is_empty());
    let wake = hud.waker().expect("worker needs an out-of-band wakeup");
    wake();
    let start = std::time::Instant::now();
    hud.wait(Some(Duration::from_secs(1)))?;
    assert!(start.elapsed() < Duration::from_millis(500));
    assert!(hud.poll()?.is_empty());
    Ok(())
}

#[test]
fn retained_canvas_survives_scale_only_redraw() -> ResultOf<()> {
    if std::env::var_os("DESKDIVE_TEST_SWAY").is_none() {
        return Ok(());
    }
    fn scale(value: &str) {
        assert!(
            std::process::Command::new("swaymsg")
                .args(["output", "HEADLESS-1", "scale", value])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            scale("1.5");
        }
    }
    let mut hud = Windows::new()?;
    let workspace = hud.workspace()?;
    let mut canvas = Pixmap::new(workspace.width, workspace.height).unwrap();
    canvas.fill(tiny_skia::Color::from_rgba8(11, 30, 77, 255));
    let pill = Pixmap::new(30, 30).unwrap();
    let bounds = Rect {
        x: 90,
        y: 0,
        width: 30,
        height: 30,
    };
    hud.draw(Some(&canvas), &pill, workspace, bounds)?;
    hud.set_visible(true)?;
    let _restore = Restore;
    scale("1");
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        hud.wait(Some(Duration::from_millis(50)))?;
        if hud.poll()?.iter().any(|e| matches!(e, UiInput::Redraw)) {
            break;
        }
    }
    let displays = hud.displays()?;
    assert_eq!(hud.ui_scale(&displays[0])?, 1.);
    assert_eq!(hud.workspace()?, workspace);
    hud.draw(None, &pill, workspace, bounds)?;
    hud.set_visible(true)?;
    let shot = std::process::Command::new("grim")
        .arg("-")
        .output()
        .unwrap();
    let image = image::load_from_memory(&shot.stdout).unwrap().to_rgb8();
    assert_eq!(image.get_pixel(5, 5).0, [11, 30, 77]);
    Ok(())
}

/// An isolated 960x540 wlroots output at 150%. The screenshot is taken by an
/// independent client so the test checks the final placement and channel order.
#[test]
fn fractional_output_maps_hides_and_restores_both_surfaces() -> ResultOf<()> {
    if std::env::var_os("DESKDIVE_TEST_WLR").is_none() {
        return Ok(());
    }
    let screenshot = || {
        let shot = std::process::Command::new("grim")
            .args(["-s", "1.5", "-"])
            .output()
            .unwrap();
        assert!(
            shot.status.success(),
            "{}",
            String::from_utf8_lossy(&shot.stderr)
        );
        image::load_from_memory(&shot.stdout).unwrap().to_rgb8()
    };
    let mut hud = Windows::new()?;
    let workspace = hud.workspace()?;
    assert_eq!((workspace.width, workspace.height), (960, 540));
    let displays = hud.displays()?;
    assert_eq!(hud.ui_scale(&displays[0])?, 1.5);
    let mut canvas = Pixmap::new(960, 540).unwrap();
    canvas.fill(tiny_skia::Color::from_rgba8(220, 31, 9, 255));
    let mut pill = Pixmap::new(60, 45).unwrap();
    pill.fill(tiny_skia::Color::from_rgba8(20, 95, 238, 255));
    let bounds = Rect {
        x: 300,
        y: 90,
        width: 60,
        height: 45,
    };
    let before = screenshot();
    hud.draw(Some(&canvas), &pill, workspace, bounds)?;
    hud.set_visible(true)?;
    let shown = screenshot();
    assert_eq!(shown.get_pixel(10, 10).0, [220, 31, 9]);
    assert_eq!(shown.get_pixel(308, 104).0, [20, 95, 238]);
    assert_eq!(shown.get_pixel(372, 104).0, [220, 31, 9]);
    hud.set_visible(false)?;
    assert_eq!(screenshot(), before);
    hud.set_visible(true)?;
    assert_eq!(screenshot(), shown);
    Ok(())
}

#[test]
fn pointer_routes_only_local_controls_and_scales_each_surface() {
    use super::pointer::{Action, translate};
    let bounds = Rect {
        x: 1728,
        y: 30,
        width: 144,
        height: 144,
    };
    let logical = Rect {
        x: 1152,
        y: 20,
        width: 96,
        height: 96,
    };
    let shape = InputShape {
        rect: Rect {
            x: 0,
            y: 0,
            ..bounds
        },
        radius_px: 0,
    };
    let event = |role, action| translate(role, bounds, logical, shape, (21.5, 28.), action);
    assert!(event(Role::Canvas, Action::Press).is_none());
    assert!(matches!(
        event(Role::Companion, Action::Motion),
        Some(UiInput::Motion(1760, 72))
    ));
    assert!(matches!(
        event(Role::Companion, Action::Press),
        Some(UiInput::Press(1760, 72))
    ));
    assert!(matches!(
        event(Role::Companion, Action::Release),
        Some(UiInput::Release(1760, 72))
    ));
    assert!(matches!(
        event(Role::Panel, Action::Press),
        Some(UiInput::PanelClick(32, 42))
    ));
    assert!(matches!(
        event(Role::Panel, Action::Release),
        Some(UiInput::PanelDrag(32, 42, true))
    ));
    assert!(matches!(
        event(Role::Panel, Action::Scroll(-1)),
        Some(UiInput::PanelScroll(-1))
    ));
}

#[test]
fn kwin_motion_changes_origin_at_sync_and_release_reuses_the_last_sample() {
    use display::State;
    use wayland_client::{Dispatch, Proxy, protocol::wl_callback};

    let (client, _server) = UnixStream::pair().unwrap();
    let conn = Connection::from_socket(client).unwrap();
    let queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    let id = conn.display().id();
    let mut state = State::default();
    let initial = Rect {
        x: 542,
        y: 18,
        width: 195,
        height: 44,
    };
    let moved = Rect {
        x: 572,
        y: 58,
        ..initial
    };
    let next = Rect {
        x: 602,
        y: 98,
        ..initial
    };
    state.pointer.enter(id.clone(), (61., 22.));
    state.pointer.button(true);
    state.pointer.motion((91., 62.));
    state.pointer.before_move(initial);
    state.pointer.pending.clear();
    let sync = |state: &mut State, bounds| {
        let data = (id.clone(), bounds);
        State::event(
            state,
            &conn.display().sync(&qh, data.clone()),
            wl_callback::Event::Done { callback_data: 0 },
            &data,
            &conn,
            &qh,
        );
    };
    state.pointer.motion((98., 65.));
    sync(&mut state, moved);
    state.pointer.motion((91., 62.));
    state.pointer.before_move(moved);
    sync(&mut state, next);
    state.pointer.button(false);
    state.pointer.motion((61., 22.));
    let origins: Vec<_> = state
        .pointer
        .pending
        .iter()
        .map(|(_, p, _)| p.pixels)
        .collect();
    assert_eq!(origins, [Some(initial), Some(moved), Some(moved), None]);
    assert!(state.pointer.held_surface().is_none());
}

#[test]
fn full_pill_mask_and_half_open_edges_survive_fractional_scaling() {
    use pointer::{Action, translate};
    let host = Rect {
        x: -1920,
        y: -50,
        width: 1920,
        height: 1080,
    };
    let bounds = Rect {
        x: -1139,
        y: -32,
        width: 357,
        height: 66,
    };
    let dest = surface::logical_rect(bounds, host, (1280, 720));
    assert_eq!(
        dest,
        Rect {
            x: 521,
            y: 12,
            width: 238,
            height: 44
        }
    );
    let input = InputShape {
        rect: Rect {
            x: 0,
            y: 0,
            ..bounds
        },
        radius_px: 33,
    };
    let mut regions = Vec::new();
    surface::input_runs(input, dest, bounds, |r| regions.push(r));
    let hit = |x, y| regions.iter().any(|r| r.contains(x, y));
    assert!(hit(20, 10) && hit(237, 22) && hit(0, 22));
    assert!(!hit(0, 0) && !hit(238, 22) && !hit(20, 44));
    let event = |x, y, action| translate(Role::Pill, bounds, dest, input, (x, y), action);
    assert!(matches!(
        event(20., 10., Action::Press),
        Some(UiInput::PillPress(-1109, -17))
    ));
    for action in [Action::Motion, Action::Drag] {
        assert!(matches!(
            event(240., -2., action),
            Some(UiInput::Motion(-779, -35))
        ));
    }
    assert!(matches!(
        event(240., -2., Action::Release),
        Some(UiInput::Release(-779, -35))
    ));
    assert!(matches!(event(0., 0., Action::Leave), Some(UiInput::Leave)));
    assert!(event(20., 10., Action::Scroll(1)).is_none());
    assert!(event(0., 0., Action::Press).is_none());
    assert!(event(238., 22., Action::Press).is_none());
    assert!(event(20., 44., Action::Press).is_none());

    let clipped = InputShape {
        rect: Rect {
            x: 330,
            y: 6,
            width: 27,
            height: 54,
        },
        radius_px: 0,
    };
    regions.clear();
    surface::input_runs(clipped, dest, bounds, |r| regions.push(r));
    assert_eq!(
        regions,
        [Rect {
            x: 220,
            y: 4,
            width: 18,
            height: 36
        }]
    );
}
