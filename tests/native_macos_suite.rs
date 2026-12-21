use deskdive::desktop::{DesktopError, InputSource, Rect, TextEntryEvidence};
#[path = "../src/overlay/macos/viewport.rs"]
mod viewport;
use viewport::clamp_viewport;
fn r(x: i32, y: i32, width: u32, height: u32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}
#[test]
fn clipped_bitmap_preserves_source_coordinates() {
    let visible = r(-100, 10, 100, 80);
    assert_eq!(
        clamp_viewport(r(-120, 5, 40, 20), visible),
        Some((r(-100, 10, 20, 15), r(20, 5, 20, 15)))
    );
}
#[test]
fn viewport_edges_are_half_open() {
    let v = r(-100, 10, 100, 80);
    for b in [
        r(0, 10, 1, 1),
        r(-101, 9, 1, 1),
        r(-1, 90, 2, 1),
        r(-50, 20, 0, 5),
        r(-50, 20, 1, 0),
    ] {
        assert_eq!(clamp_viewport(b, v), None);
    }
    assert_eq!(
        clamp_viewport(r(-1, 89, 20, 20), v),
        Some((r(-1, 89, 1, 1), r(0, 0, 1, 1)))
    );
    assert_eq!(
        clamp_viewport(r(-101, 0, 200, 200), v),
        Some((v, r(1, 10, 100, 80)))
    );
    assert_eq!(clamp_viewport(v, v), Some((v, r(0, 0, 100, 80))));
    let edge = r(i32::MAX, 0, 1, 1);
    assert_eq!(clamp_viewport(edge, edge), Some((edge, r(0, 0, 1, 1))));
}

#[path = "../src/desktop/macos/protected.rs"]
mod protected;

#[test]
fn only_a_genuine_ax_no_value_is_an_absent_element() {
    use protected::ax_attribute;
    assert_eq!(ax_attribute(0, Some(7)), Ok(Some(7)));
    assert_eq!(ax_attribute::<i32>(-25212, None), Ok(None));
    for status in [-25205, -25204, -25202, 0] {
        assert!(ax_attribute::<i32>(status, None).is_err(), "{status}");
    }
    for status in [-25212, -25205, -25204] {
        assert!(ax_attribute(status, Some(7)).is_err(), "{status}");
    }
}

#[test]
fn missing_focus_needs_two_no_values_and_one_stable_named_window() {
    use protected::{Foreground, ax_attribute, merge_focus};
    let target = |pid, name: &str, window_id, window| Foreground {
        pid,
        application: name.into(),
        window_id,
        window,
    };
    let edit = || target(12, "TextEdit", 42, 1);
    let absent = || ax_attribute::<i32>(-25212, None);
    assert_eq!(
        merge_focus(edit(), absent(), absent(), edit()),
        TextEntryEvidence::UnknownFocus {
            application: "TextEdit".into(),
            window_id: "42".into(),
        }
    );
    for other in [
        target(13, "TextEdit", 42, 1),
        target(12, "Finder", 42, 1),
        target(12, "TextEdit", 43, 1),
        target(12, "TextEdit", 42, 2),
    ] {
        assert_eq!(
            merge_focus(edit(), absent(), absent(), other),
            TextEntryEvidence::Unavailable
        );
    }
    for (pid, name, id) in [(0, "TextEdit", 42), (12, "  ", 42), (12, "TextEdit", 0)] {
        let invalid = || target(pid, name, id, 1);
        assert_eq!(
            merge_focus(invalid(), absent(), absent(), invalid()),
            TextEntryEvidence::Unavailable
        );
    }
}

#[test]
fn conflicting_protected_or_failed_focus_cannot_clear_entry_or_offer_recovery() {
    use TextEntryEvidence::*;
    use protected::{Foreground, ProtectedEntryReason::*, ax_attribute, merge_focus};
    let target = || Foreground {
        pid: 12,
        application: "TextEdit".into(),
        window_id: 42,
        window: 1,
    };
    let merge = |system, app| merge_focus(target(), system, app, target());
    let missing = ax_attribute(-25212, None);
    let field = ax_attribute(0, Some(7));
    assert_eq!(merge(field, field), Clear);
    assert_eq!(merge(field, Ok(Some(8))), Unavailable);
    for result in [field, missing] {
        for failure in [
            ax_attribute(-25205, None),
            ax_attribute(-25204, None),
            ax_attribute(0, None),
            Err(Untrusted),
        ] {
            assert_eq!(merge(failure, result), Unavailable);
            assert_eq!(merge(result, failure), Unavailable);
        }
        for protected in [Err(SecureField), Err(SecureInput)] {
            assert_eq!(merge(result, protected), Protected);
            assert_eq!(merge(protected, result), Protected);
        }
    }
    assert_eq!(merge(missing, field), Unavailable);
    assert_eq!(merge(field, missing), Unavailable);
}

#[test]
fn unknown_focus_is_evidence_only_and_never_discloses_the_target_on_rejection() {
    use TextEntryEvidence::*;
    protected::require_clear(Clear).unwrap();
    for evidence in [
        UnknownFocus {
            application: "TextEdit".into(),
            window_id: "1432".into(),
        },
        Protected,
        Unavailable,
    ] {
        let error = protected::require_clear(evidence).unwrap_err().to_string();
        assert!(!error.contains("TextEdit") && !error.contains("1432"));
    }
}

#[test]
fn protected_input_requires_positive_focus_evidence() {
    use protected::{ProtectedEntryReason::*, ax_attribute, check_roles as check, check_trust};
    let role = Some("AXTextField");
    let sub = ax_attribute(0, Some("AXSearchField"));
    let secure = Some("AXSecureTextField");
    assert_eq!(check_trust(false, true), Ok(()));
    assert_eq!(check_trust(true, false), Err(SecureInput));
    assert_eq!(check_trust(true, true), Err(SecureInput));
    assert_eq!(check_trust(false, false), Err(Untrusted));
    assert_eq!(check(role, sub), Ok(()));
    assert_eq!(check(secure, Ok(None)), Err(SecureField));
    assert_eq!(check(role, Ok(secure)), Err(SecureField));
    assert_eq!(check(None, Ok(secure)), Err(SecureField));
    assert_eq!(check(secure, Err(QueryFailed)), Err(SecureField));
    for status in [-25212, -25205] {
        for control in ["AXTextField", "AXTextArea"] {
            assert_eq!(check(Some(control), ax_attribute(status, None)), Ok(()));
        }
    }
    for missing in [None, Some("")] {
        assert_eq!(check(missing, Ok(None)), Err(QueryFailed));
        assert_eq!(check(missing, Ok(Some("AXSearchField"))), Err(QueryFailed));
    }
    for invalid in [
        ax_attribute(-25204, None),
        ax_attribute(0, None),
        Ok(Some("")),
    ] {
        assert_eq!(check(role, invalid), Err(QueryFailed));
    }
}
#[path = "../src/desktop/macos/filter.rs"]
mod filter;
#[test]
fn filters_survive_only_unchanged_or_shrinking_visibility() {
    use filter::FilterCacheState;
    let key = |display, generation, ids| FilterCacheState {
        display,
        generation,
        ids,
    };
    let all = key(1, 1, [9, 2, 4]);
    let pair = key(1, 1, [2, 9, 0]);
    let hidden = key(1, 1, [0; 3]);
    assert!(all.covers(key(1, 1, [4, 9, 2])));
    assert!(all.covers(pair));
    assert!(pair.covers(hidden));
    assert!(!hidden.covers(pair));
    assert!(!pair.covers(all));
    assert!(!pair.covers(key(1, 1, [9, 7, 0])));
    assert!(!pair.covers(key(2, 1, [9, 0, 0])));
    assert!(!pair.covers(key(1, 2, [9, 2, 0])));
    assert!(!pair.covers(key(1, 2, [9, 0, 0])));
    assert!(!pair.covers(key(1, 0, [9, 0, 0])));
}
#[path = "../src/overlay/macos/wake.rs"]
mod wake;
#[test]
fn wake_before_wait_is_not_lost() {
    use std::{sync::Arc, time::Duration};
    let signal = Arc::new(wake::Signal::default());
    signal.notify();
    assert!(signal.wait(Some(Duration::ZERO)));
    assert!(!signal.wait(Some(Duration::ZERO)));
    let other = signal.clone();
    let t = std::thread::spawn(move || other.notify());
    assert!(signal.wait(None));
    t.join().unwrap();
}
#[test]
fn retina_visible_frame_rounds_inward_on_negative_display() {
    let screen = r(-2000, -200, 2000, 1600);
    assert_eq!(
        viewport::visible_pixels(
            screen,
            (-1000., 100., 800.),
            (-980.25, 110., 980.25, 765.75),
            2.
        ),
        r(-1960, -151, 1960, 1531)
    );
}
#[test]
fn clipped_pointer_uses_full_bitmap_for_hit_testing() {
    let v = viewport::Viewport {
        screen: r(100, 20, 20, 50),
        crop_offset: (10, 5),
    };
    assert_eq!(v.coordinates((2, 3)), ((102, 23), (12, 8)));
    assert_eq!(v.coordinates((-5, 60)), ((95, 80), (5, 65)));
}
#[test]
fn pointer_rejects_unproven_clicks_and_keeps_drag_outside_region() {
    use viewport::Pointer;
    let mut p = Pointer::default();
    assert!(!p.accepts(1, (2, 2), true));
    p.region = Some(r(1, 1, 4, 4));
    assert!(!p.accepts(1, (2, 2), false));
    assert!(!p.accepts(1, (5, 2), true));
    assert!(!p.accepts(4, (2, 2), false));
    assert!(p.accepts(1, (2, 2), true));
    assert!(p.accepts(6, (10, 20), true));
    assert!(!p.accepts(2, (10, 20), false));
    assert!(p.accepts(2, (10, 20), true));
    assert!(!p.accepts(6, (10, 20), true));
    assert!(p.accepts(4, (2, 2), true));
    assert!(p.accepts(9, (10, 20), false));
}
#[test]
fn damage_across_displays_maps_both_source_and_destination() {
    let patch = r(90, 30, 25, 30);
    assert_eq!(
        viewport::damage_region(patch, r(100, 40, 80, 60)),
        Some((r(10, 10, 15, 20), r(0, 0, 15, 20)))
    );
    assert_eq!(
        viewport::damage_region(patch, r(0, 0, 100, 80)),
        Some((r(0, 0, 10, 30), r(90, 30, 10, 30)))
    );
    assert_eq!(viewport::damage_region(patch, r(115, 0, 100, 80)), None);
}
#[cfg(not(target_os = "macos"))]
#[path = "../src/tray/macos.rs"]
mod tray_macos;

#[cfg(not(target_os = "macos"))]
use deskdive::overlay;

#[cfg(not(target_os = "macos"))]
#[test]
fn status_item_keeps_distinct_recording_tags_when_the_menu_refreshes() {
    use deskdive::{
        i18n::{I18nCatalog, Locale, MsgKey},
        recording::RecordingState,
    };
    let mut panel = overlay::panel::QuickPanel::default();
    panel.settings.locale = Locale::Ru;
    let ru = I18nCatalog::new(Locale::Ru);
    let (start, label) = tray_macos::recording_entry(&panel).unwrap();
    assert_eq!(label, ru.text(MsgKey::RecStart));
    panel.recording.state = RecordingState::ProtectedPaused;
    let (stop, label) = tray_macos::recording_entry(&panel).unwrap();
    assert_eq!(label, ru.text(MsgKey::RecStop));
    assert_ne!(start, stop);
    assert!(panel.tray_tooltip().contains("REC 00:00"));
    panel.recording.state = RecordingState::Unavailable;
    assert!(tray_macos::recording_entry(&panel).is_none());
}

#[test]
fn ordered_out_ids_are_omitted_but_missing_live_ids_fail_closed() {
    use filter::{active_ids, valid_hud};
    assert_eq!(active_ids([0; 3]), ([0; 3], 0));
    assert_eq!(active_ids([6, 0, 2]), ([2, 6, 0], 2));
    assert_eq!(active_ids([3, 9, 1]), ([1, 3, 9], 3));
    for (pill_surface, hit_region) in [(true, true), (false, false), (true, false)] {
        for panel in [false, true] {
            let ids = [
                3,
                if pill_surface { 9 } else { 0 },
                if panel { 1 } else { 0 },
            ];
            assert!(valid_hud(ids, pill_surface, panel));
            assert_eq!(
                active_ids(ids).1,
                1 + usize::from(pill_surface) + usize::from(panel)
            );
            assert_eq!(filter::on_overlay(ids, 0, hit_region), hit_region);
            for index in 0..3 {
                let mut invalid = ids;
                invalid[index] = if ids[index] == 0 { 7 } else { 0 };
                assert!(!valid_hud(invalid, pill_surface, panel));
            }
        }
    }
}

#[test]
fn quartz_distinguishes_hardware_our_marker_and_other_event_generators() {
    use InputSource::*;
    let origin = |pid, data| filter::event_source(pid, data, 123);
    assert_eq!(origin(0, 0), Physical);
    assert_eq!(origin(0, 123), Synthetic);
    assert_eq!(origin(99, 123), Synthetic);
    assert_eq!(origin(99, 0), ExternalInjected);
    assert_eq!(origin(-1, 0), ExternalInjected);
}

#[test]
fn monitor_falls_back_to_geometry_only_for_unknown_targets() {
    use filter::on_overlay;
    let shown = [1, 2, 3];
    assert!(on_overlay(shown, 2, false));
    assert!(on_overlay(shown, 3, false));
    assert!(!on_overlay([1, 2, 0], 3, true));
    assert!(!on_overlay(shown, 1, true));
    assert!(on_overlay(shown, 0, true));
    assert!(!on_overlay(shown, 0, false));
}

#[test]
fn mismatched_quartz_window_needs_a_physical_hit_on_our_live_trusted_pill() {
    use InputSource::*;
    use filter::Hit::*;
    let own = i64::from(std::process::id());
    let hit = |source, target, recipient, region| {
        filter::button_on_overlay(source, [1, 2, 3], target, recipient, region)
    };
    assert!(hit(Physical, 9, own, TrustedPill));
    assert!(hit(Physical, 2, 0, TrustedPill));
    assert!(hit(Physical, 0, 0, Panel));
    assert!(!hit(Physical, 9, 0, TrustedPill));
    for region in [Pill, Panel, Outside] {
        assert!(!hit(Physical, 9, own, region));
    }
    for target in [0, 2, 9] {
        assert!(!hit(Physical, target, own + 1, TrustedPill));
        assert!(!hit(ExternalInjected, target, own, TrustedPill));
        assert!(!hit(Synthetic, target, own, TrustedPill));
    }
    assert!(!filter::button_on_overlay(
        Physical,
        [1, 0, 3],
        9,
        own,
        TrustedPill
    ));
}

#[test]
fn panel_only_accepts_physical_down_within_visible_crop() {
    let v = viewport::Viewport {
        screen: r(200, -100, 12, 6),
        crop_offset: (4, 10),
    };
    assert!(v.panel_click(1, true, (201, -99)));
    assert!(!v.panel_click(1, false, (201, -99)));
    assert!(!v.panel_click(2, true, (201, -99)));
    assert!(!v.panel_click(1, true, (212, -99)));
}

#[test]
fn protected_key_down_guards_text_and_cmd_v_without_blocking_releases_or_controls() {
    assert!(protected::is_protected_key_down("a", false));
    assert!(protected::is_protected_key_down(" ", false));
    assert!(protected::is_protected_key_down("space", false));
    assert!(protected::is_protected_key_down("v", true));
    assert!(protected::is_protected_key_down("V", true));
    assert!(!protected::is_protected_key_down("a", true));
    assert!(!protected::is_protected_key_down("Escape", false));
    assert!(!protected::is_protected_key_down("Return", false));
    assert!(!protected::is_protected_key_down("Backspace", false));
    assert!(!protected::is_protected_key_down("Shift", false));
    assert!(!protected::is_protected_key_down("Left", false));
}

#[tokio::test]
async fn tab_then_paste_and_successive_printable_keys_probe_the_current_focus() {
    use deskdive::desktop::{DesktopBackend, FakeDesktop, Primitive};

    for sequence in [["Tab", "Meta", "v"], ["a", "Tab", "b"]] {
        let desktop = FakeDesktop::new();
        let obs = desktop.observe(Default::default()).await.unwrap();
        let chord: Vec<String> = sequence.into_iter().map(String::from).collect();
        let mut keys = desktop.apply(
            obs.observation_id,
            Primitive::Key {
                chord: chord.clone(),
            },
            Default::default(),
        );
        // The fake driver yields after each down. Hold the prefix exactly as
        // it would be when the next key asks AX about the focused field.
        for index in 0..chord.len() {
            let focus = desktop.clone();
            let result = protected::before_key_down(
                &chord[index],
                &chord[..index],
                &Default::default(),
                &Default::default(),
                move || match focus.held_keys().as_slice() {
                    [] => TextEntryEvidence::Clear,
                    [_] => panic!("Modifiers and Tab must not probe"),
                    _ => TextEntryEvidence::Protected,
                },
            )
            .await;
            if index + 1 == chord.len() {
                assert!(result.unwrap_err().to_string().contains("Protected"));
                assert_eq!(desktop.held_keys(), chord[..index]);
            } else {
                result.unwrap();
                assert!(futures::poll!(&mut keys).is_pending());
            }
        }
        drop(keys);
        assert!(desktop.held_keys().is_empty());
    }
}

#[tokio::test]
async fn interrupting_a_blocked_paste_probe_releases_on_the_same_loop_before_100_ms() {
    use deskdive::desktop::{DesktopBackend, FakeDesktop, MouseButton, Primitive};
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };
    use tokio_util::sync::CancellationToken;

    for cancel_action in [true, false] {
        let desktop = FakeDesktop::new();
        let obs = desktop.observe(Default::default()).await.unwrap();
        desktop
            .apply(
                obs.observation_id,
                Primitive::Press {
                    button: MouseButton::Left,
                },
                Default::default(),
            )
            .await
            .unwrap();
        let token = CancellationToken::new();
        let interrupted = CancellationToken::new();
        let (started, waiting) = tokio::sync::oneshot::channel();
        let (resume, blocked) = mpsc::channel();
        let chord = vec!["Meta".into(), "v".into()];
        let mut keys = desktop.apply(
            obs.observation_id,
            Primitive::Key {
                chord: chord.clone(),
            },
            token.clone(),
        );
        assert!(futures::poll!(&mut keys).is_pending());
        let paste = async {
            let result =
                protected::before_key_down("v", &chord[..1], &token, &interrupted, move || {
                    started.send(()).unwrap();
                    blocked.recv_timeout(Duration::from_secs(2)).unwrap();
                    TextEntryEvidence::Clear
                })
                .await;
            assert!(matches!(result, Err(DesktopError::Cancelled)));
            drop(keys);
            Instant::now()
        };
        let interrupt = async {
            waiting.await.unwrap();
            assert_eq!(desktop.held_keys(), ["Meta"]);
            assert_eq!(desktop.held_buttons(), [MouseButton::Left]);
            let start = Instant::now();
            if cancel_action {
                token.cancel();
            } else {
                interrupted.cancel();
            }
            start
        };
        // The AX worker stays blocked until cancellation and release both finish.
        let (released, start) = tokio::join!(paste, interrupt);
        resume.send(()).unwrap();
        assert!(released.duration_since(start) < Duration::from_millis(100));
        assert!(desktop.held_buttons().is_empty() && desktop.held_keys().is_empty());
    }
}

#[tokio::test]
async fn paste_preflight_checks_command_aliases_and_skips_control_chords() {
    for key in ["Meta", "Cmd", "Command", "Super", "Win"] {
        assert!(
            protected::before_key_down(
                "V",
                &[key.into()],
                &Default::default(),
                &Default::default(),
                || { TextEntryEvidence::Protected }
            )
            .await
            .is_err()
        );
    }
    protected::before_key_down(
        "a",
        &["Cmd".into()],
        &Default::default(),
        &Default::default(),
        || panic!("control chord must not probe"),
    )
    .await
    .unwrap();
}

#[test]
fn companion_pass_through_ignores_painted_halo_margin_and_maps_interactive_points() {
    let region = Some(r(20, 20, 56, 56));
    let mut pointer = viewport::Pointer::default();
    pointer.region = region;
    assert!(viewport::should_ignore_mouse(
        pointer.region,
        Some((13, 48)),
        pointer.dragging()
    ));
    assert!(pointer.accepts(1, (40, 40), true));
    assert!(!viewport::should_ignore_mouse(
        pointer.region,
        Some((13, 48)),
        pointer.dragging()
    ));
    assert!(pointer.accepts(2, (13, 48), true));
    assert!(viewport::should_ignore_mouse(
        pointer.region,
        Some((13, 48)),
        pointer.dragging()
    ));
    assert!(!viewport::should_ignore_mouse(
        region,
        Some((40, 40)),
        false
    ));
    assert!(viewport::should_ignore_mouse(None, Some((40, 40)), false));
    let vp = viewport::Viewport {
        screen: r(0, 0, 76, 96),
        crop_offset: (20, 0),
    };
    assert_eq!(
        viewport::hit_rect_in_points(Some(r(20, 20, 56, 56)), vp, (100., 50.), 2.0),
        Some((100., 60., 28., 28.))
    );
    assert_eq!(
        viewport::hit_rect_in_points(Some(r(0, 20, 18, 56)), vp, (100., 50.), 2.0),
        None
    );
}

// Supply only the private HUD event sink when compiling the actual AppKit
// editor on hosts without AppKit. No input behavior is implemented here.
#[cfg(not(target_os = "macos"))]
mod native {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ImeEdit {
        pub text: String,
        pub selected: Option<std::ops::Range<usize>>,
        pub replacement: Option<std::ops::Range<usize>>,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub enum UiInput {
        Text(String),
        Preedit(ImeEdit),
        CommitText(ImeEdit),
        CancelComposition,
        Backspace,
        Enter,
        Escape,
    }
}

#[cfg(not(target_os = "macos"))]
#[rustfmt::skip] // Also formatted via overlay/mod.rs with its normal module search path.
#[path = "../src/overlay/macos.rs"]
mod macos;

#[cfg(not(target_os = "macos"))]
mod ime {
    use super::macos::*;
    use super::native::{ImeEdit, UiInput::*};

    const NONE: TextRange = TextRange::NONE;
    fn r(location: usize, length: usize) -> TextRange {
        TextRange { location, length }
    }

    #[test]
    fn pinyin_replaces_once_and_waits_for_another_return() {
        let mut e = Editor::default();
        e.focus("a😀b".into(), None);
        e.input(MARK, "ni", r(2, 0), r(1, 2));
        e.input(MARK, "ni hao", r(3, 3), NONE);
        assert_eq!(e.document(), ("ani haob".into(), r(1, 6), r(4, 3)));
        assert_eq!(
            e.events.last(),
            Some(&Preedit(ImeEdit {
                text: "ni hao".into(),
                selected: Some(3..6),
                replacement: Some(1..5),
            }))
        );
        e.events.clear();
        e.input(INSERT, "你好", NONE, NONE);
        e.input(UNMARK, "", NONE, NONE);
        assert_eq!(
            e.events,
            [CommitText(ImeEdit {
                text: "你好".into(),
                selected: None,
                replacement: Some(1..5),
            })]
        );
        assert_eq!(e.document(), ("a你好b".into(), NONE, r(3, 0)));
        e.input(ENTER, "", NONE, NONE);
        assert!(matches!(
            take_inputs(&mut e.events).as_slice(),
            [CommitText(_)]
        ));
        assert_eq!(take_inputs(&mut e.events), [Enter]);
    }

    #[test]
    fn explicit_commit_can_cover_the_mark_and_adjacent_draft_text() {
        let mut e = Editor::default();
        e.focus("A😀BC".into(), None);
        e.input(MARK, "にほん", r(3, 0), r(1, 2));
        e.input(INSERT, "日本", NONE, r(1, 4));
        assert_eq!(e.document(), ("A日本C".into(), NONE, r(3, 0)));
        assert!(matches!(e.events.last(), Some(CommitText(edit))
            if edit.replacement == Some(1..6) && edit.text == "日本"));
        e.input(INSERT, "語", NONE, NONE);
        assert_eq!(e.document(), ("A日本語C".into(), NONE, r(4, 0)));
        e.input(DELETE, "", NONE, NONE);
        assert_eq!(e.document(), ("A日本C".into(), NONE, r(3, 0)));
    }

    #[test]
    fn japanese_partial_mark_and_document_replacement_use_distinct_origins() {
        let mut e = Editor::default();
        e.focus("😀".into(), None);
        e.input(MARK, "にほんご", r(0, 3), NONE);
        e.input(MARK, "日本", r(0, 2), r(0, 3));
        assert_eq!(e.document(), ("😀日本ご".into(), r(2, 3), r(2, 2)));
        e.input(ENTER, "", NONE, NONE);
        assert!(matches!(e.events.last(), Some(Preedit(_))));
        e.input(INSERT, "語", NONE, r(4, 1));
        assert_eq!(e.document(), ("😀日本語".into(), NONE, r(5, 0)));
        assert!(matches!(e.events.last(), Some(CommitText(edit)) if edit.text == "日本語"));
        e.input(MARK, "かな", r(2, 0), NONE);
        e.events.clear();
        e.input(UNMARK, "", NONE, NONE);
        e.input(UNMARK, "", NONE, NONE);
        assert_eq!(e.events.len(), 1);
        assert!(matches!(&e.events[0], CommitText(edit) if edit.text == "かな"));
    }

    #[test]
    fn surrogate_boundaries_reject_invalid_edits_without_changing_the_mark() {
        let mut e = Editor::default();
        e.focus("😀旧".into(), None);
        for bad in [r(1, 0), r(0, 1), r(2, usize::MAX), r(4, 0)] {
            e.input(MARK, "x", NONE, bad);
            e.input(INSERT, "x", NONE, bad);
        }
        assert!(e.events.is_empty());
        e.input(MARK, "𠮷野", r(0, 2), r(2, 1));
        assert!(
            matches!(e.events.last(), Some(Preedit(edit)) if edit.selected == Some(0..4) && edit.replacement == Some(4..7))
        );
        e.input(MARK, "𠮷野", r(1, 1), NONE);
        e.input(INSERT, "x", NONE, r(3, 1));
        e.input(MARK, "x", NONE, r(0, 1));
        e.input(INSERT, "\r", NONE, NONE);
        assert_eq!(e.events.len(), 1);
        assert_eq!(e.document(), ("😀𠮷野".into(), r(2, 3), r(2, 2)));
    }

    #[test]
    fn escape_cancels_the_mark_before_the_editor_and_blank_input_does_not_submit() {
        let mut e = Editor::default();
        e.focus("".into(), None);
        e.input(ENTER, "", NONE, NONE);
        e.input(INSERT, " ", NONE, NONE);
        e.input(ENTER, "", NONE, NONE);
        e.input(DELETE, "", NONE, NONE);
        assert_eq!(e.events, [Text(" ".into()), Backspace]);
        e.input(INSERT, "😀", NONE, NONE);
        e.input(MARK, "pin", NONE, r(0, 2));
        e.events.clear();
        e.input(CANCEL, "", NONE, NONE);
        e.input(UNMARK, "", NONE, NONE);
        assert_eq!(e.events, [CancelComposition]);
        assert_eq!(e.document(), ("😀".into(), NONE, r(2, 0)));
        e.input(CANCEL, "", NONE, NONE);
        assert_eq!(e.events.last(), Some(&Escape));
    }

    #[test]
    fn capture_restores_only_the_current_edit_and_focus_loss_discards_it() {
        let mut e = Editor::default();
        e.focus("draft".into(), None);
        e.input(MARK, "かな", r(0, 2), r(1, 3));
        let Some(Preedit(edit)) = e.events.pop() else {
            panic!("expected marked text")
        };
        let before = e.document();
        e.blur(true);
        e.input(UNMARK, "", NONE, NONE);
        e.input(INSERT, "仮名", NONE, NONE);
        e.focus("draft".into(), Some(edit));
        assert_eq!(e.document(), before);
        assert!(e.events.is_empty());
        e.blur(true);
        e.focus("other".into(), None);
        assert_eq!(e.document(), ("other".into(), NONE, r(5, 0)));
        e.input(MARK, "ni", NONE, NONE);
        e.blur(false);
        e.input(UNMARK, "", NONE, NONE);
        assert!(e.events.is_empty());
        assert_eq!(e.document(), (String::new(), NONE, r(0, 0)));
    }

    #[test]
    fn candidate_uses_cropped_bitmap_and_retina_window_points() {
        let pixels = (80, 20, 32, 36);
        assert_eq!(
            candidate_rect(pixels, (12, 4), 44., 2.),
            (34., 18., 16., 18.)
        );
        assert_eq!(
            candidate_rect((46, 10, 0, 18), (0, 0), 44., 1.),
            (46., 16., 0., 18.)
        );
    }
}

#[test]
fn input_view_and_fixture_use_the_correct_rect_dispatch_for_each_apple_abi() {
    let view = include_str!("../src/overlay/macos/input.m");
    let fixture = include_str!("fixtures/ime_input.m");
    for source in [view, fixture] {
        let (_, dispatch) = source.split_once("#if defined(__x86_64__)").unwrap();
        let (intel, other) = dispatch.split_once("#else").unwrap();
        let (arm, _) = other.split_once("#endif").unwrap();
        assert!(intel.contains("((void (*)(NSRect *, id, SEL,"));
        assert!(intel.contains("objc_msgSend_stret)"));
        assert!(arm.contains("((NSRect (*)(id, SEL,"));
        assert!(arm.contains("objc_msgSend)"));
        assert!(!arm.contains("objc_msgSend_stret"));
    }
    assert!(view.contains("NSView <NSTextInputClient>"));
    assert!(view.contains("interpretKeyEvents:"));
    assert!(view.contains("invalidateCharacterCoordinates"));
    assert!(fixture.contains("../../src/overlay/macos/input.m"));
    assert!(fixture.contains("((NSRange (*)(id, SEL))objc_msgSend)"));
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires a logged-in macOS AppKit session and Xcode command line tools"]
fn native_input_client_fixture() {
    use std::process::Command;
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("ime_input");
    assert!(
        Command::new("xcrun")
            .args([
                "clang",
                "-fobjc-arc",
                "-fblocks",
                "-framework",
                "AppKit",
                "-framework",
                "Foundation",
                "tests/fixtures/ime_input.m",
                "-o"
            ])
            .arg(&bin)
            .status()
            .unwrap()
            .success()
    );
    assert!(Command::new(bin).status().unwrap().success());
}
