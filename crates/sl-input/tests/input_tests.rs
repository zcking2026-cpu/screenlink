use sl_input::{
    accumulate_enigo_scroll_steps, host_capabilities_for_os, map_normalized_to_target_coords,
    InjectedEvent, InputError, InputInjector, MockInjector, PointerSequencer, PressedKeyTracker,
    VirtualDesktopBounds,
};
use sl_protocol::{DisplayInfo, MouseButton, OsKind, PhysicalKeyCode, PointerDatagram, ShortcutId};

#[test]
fn hidpi_multi_monitor_negative_offset_coordinate_mapping() {
    // 3 monitors across Windows virtual desktop:
    // Left:    150% scale, 1920x1080 physical, x = -1920, y = 0
    // Primary: 200% scale, 3840x2160 physical, x = 0,     y = 0
    // Right:   100% scale, 1920x1080 physical, x = 3840,  y = 540
    let left = DisplayInfo {
        id: 1,
        name: "Left 150%".into(),
        width_px: 1920,
        height_px: 1080,
        logical_width: 1280,
        logical_height: 720,
        scale_factor: 1.5,
        x: -1920,
        y: 0,
        is_primary: false,
        refresh_hz: Some(60),
    };
    let primary = DisplayInfo {
        id: 0,
        name: "Primary 200%".into(),
        width_px: 3840,
        height_px: 2160,
        logical_width: 1920,
        logical_height: 1080,
        scale_factor: 2.0,
        x: 0,
        y: 0,
        is_primary: true,
        refresh_hz: Some(120),
    };
    let right = DisplayInfo {
        id: 2,
        name: "Right 100%".into(),
        width_px: 1920,
        height_px: 1080,
        logical_width: 1920,
        logical_height: 1080,
        scale_factor: 1.0,
        x: 3840,
        y: 540,
        is_primary: false,
        refresh_hz: Some(60),
    };

    let vdesk = VirtualDesktopBounds {
        x: -1920,
        y: 0,
        width: 7680,
        height: 2160,
    };

    // Windows virtual desktop [0..65535] mapping
    assert_eq!(
        map_normalized_to_target_coords(OsKind::Windows, &left, vdesk, 0.0, 0.0),
        (0, 0)
    );
    let (prim_x0, prim_y0) =
        map_normalized_to_target_coords(OsKind::Windows, &primary, vdesk, 0.0, 0.0);
    // 1920 / 7679 * 65535 = 16385.88 -> 16386
    assert!((16384..=16388).contains(&prim_x0), "got {prim_x0}");
    assert_eq!(prim_y0, 0);

    let (right_x1, right_y1) =
        map_normalized_to_target_coords(OsKind::Windows, &right, vdesk, 1.0, 1.0);
    assert_eq!(right_x1, 65535);
    // (540 + 1079) / 2159 * 65535 = 49143.7 -> 49144
    assert!((49142..=49146).contains(&right_y1), "got {right_y1}");

    // Clamping & NaN safety
    assert_eq!(
        map_normalized_to_target_coords(OsKind::Windows, &left, vdesk, f32::NAN, -0.5),
        (0, 0)
    );
    assert_eq!(
        map_normalized_to_target_coords(OsKind::Windows, &right, vdesk, 2.5, 1.0),
        (65535, right_y1)
    );

    // macOS uses logical coordinates with display origin
    let mac_secondary = DisplayInfo {
        id: 2,
        name: "Mac Retina Left".into(),
        width_px: 3840,
        height_px: 2160,
        logical_width: 1920,
        logical_height: 1080,
        scale_factor: 2.0,
        x: -1920,
        y: -100,
        is_primary: false,
        refresh_hz: Some(60),
    };
    assert_eq!(
        map_normalized_to_target_coords(OsKind::MacOS, &mac_secondary, vdesk, 0.0, 0.0),
        (-1920, -100)
    );
    assert_eq!(
        map_normalized_to_target_coords(OsKind::MacOS, &mac_secondary, vdesk, 1.0, 1.0),
        (-1, 979)
    );

    // Linux uses physical pixel coordinates with display origin
    assert_eq!(
        map_normalized_to_target_coords(OsKind::Linux, &left, vdesk, 1.0, 1.0),
        (-1, 1079)
    );
}

#[test]
fn pointer_sequencer_handles_dropped_late_moves_and_newer_move_before_click() {
    let mut seq = PointerSequencer::new();
    let mut mock = MockInjector::new();

    // Move seq 1 applied
    assert!(seq
        .apply_move(
            &PointerDatagram {
                display_id: 0,
                nx: 0.1,
                ny: 0.1,
                input_seq: 1,
            },
            &mut mock,
        )
        .unwrap());

    // Move seq 2 dropped; Move seq 3 arrives and applies
    assert!(seq
        .apply_move(
            &PointerDatagram {
                display_id: 0,
                nx: 0.3,
                ny: 0.3,
                input_seq: 3,
            },
            &mut mock,
        )
        .unwrap());

    // Late stale move seq 2 arrives -> ignored!
    assert!(!seq
        .apply_move(
            &PointerDatagram {
                display_id: 0,
                nx: 0.2,
                ny: 0.2,
                input_seq: 2,
            },
            &mut mock,
        )
        .unwrap());

    // Newer move seq 10 arrives before reliable click seq 5
    assert!(seq
        .apply_move(
            &PointerDatagram {
                display_id: 1,
                nx: 0.9,
                ny: 0.8,
                input_seq: 10,
            },
            &mut mock,
        )
        .unwrap());

    mock.clear();

    // Reliable click seq 5 arrives -> moves to click spot, presses button, then IMMEDIATELY restores to (1, 0.9, 0.8)
    seq.apply_button(0, 0.5, 0.5, MouseButton::Left, true, 5, &mut mock)
        .unwrap();
    assert_eq!(
        mock.events(),
        &[
            InjectedEvent::MoveMouse {
                display_id: 0,
                nx: 0.5,
                ny: 0.5
            },
            InjectedEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true
            },
            InjectedEvent::MoveMouse {
                display_id: 1,
                nx: 0.9,
                ny: 0.8
            },
        ]
    );

    mock.clear();

    // Reliable scroll seq 6 (still older than 10) also restores to (1, 0.9, 0.8)
    seq.apply_scroll(0, 0.4, 0.4, 0.0, -3.0, 6, &mut mock)
        .unwrap();
    assert_eq!(
        mock.events(),
        &[
            InjectedEvent::MoveMouse {
                display_id: 0,
                nx: 0.4,
                ny: 0.4
            },
            InjectedEvent::MouseScroll { dx: 0.0, dy: -3.0 },
            InjectedEvent::MoveMouse {
                display_id: 1,
                nx: 0.9,
                ny: 0.8
            },
        ]
    );

    mock.clear();

    // Newer click seq 12 advances last_mouse_seq & last_pos without restoring old position
    seq.apply_button(0, 0.6, 0.6, MouseButton::Left, false, 12, &mut mock)
        .unwrap();
    assert_eq!(
        mock.events(),
        &[
            InjectedEvent::MoveMouse {
                display_id: 0,
                nx: 0.6,
                ny: 0.6
            },
            InjectedEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false
            },
        ]
    );
    // Subsequent stale move seq 11 is now rejected because click seq 12 updated last_mouse_seq
    assert!(!seq
        .apply_move(
            &PointerDatagram {
                display_id: 0,
                nx: 0.1,
                ny: 0.1,
                input_seq: 11,
            },
            &mut mock,
        )
        .unwrap());
}

#[test]
fn pressed_key_tracker_releases_all_held_keys_and_buttons() {
    let mut tracker = PressedKeyTracker::new();
    let mut mock = MockInjector::new();

    tracker.on_key(PhysicalKeyCode(0xE0), true); // Left Ctrl
    tracker.on_key(PhysicalKeyCode(0x06), true); // KeyC
    tracker.on_key(PhysicalKeyCode(0x06), true); // duplicate press deduped
    tracker.on_button(MouseButton::Left, true);
    tracker.on_button(MouseButton::Right, true);
    tracker.on_button(MouseButton::Right, false); // released before release_all

    tracker.release_all(&mut mock).expect("release_all");
    assert!(tracker.is_empty());

    // Must release Left button and both held keys exactly once, NOT Right button
    assert!(mock.events().contains(&InjectedEvent::MouseButton {
        button: MouseButton::Left,
        pressed: false,
    }));
    assert!(!mock.events().contains(&InjectedEvent::MouseButton {
        button: MouseButton::Right,
        pressed: false,
    }));
    assert!(mock.events().contains(&InjectedEvent::Key {
        code: PhysicalKeyCode(0xE0),
        pressed: false,
    }));
    assert!(mock.events().contains(&InjectedEvent::Key {
        code: PhysicalKeyCode(0x06),
        pressed: false,
    }));
    assert_eq!(mock.events().len(), 3);
}

#[test]
fn host_capabilities_for_os_matches_platform_shortcuts() {
    let win = host_capabilities_for_os(OsKind::Windows);
    assert_eq!(
        win.supported_shortcuts,
        vec![
            ShortcutId::AltTab,
            ShortcutId::CtrlShiftEsc,
            ShortcutId::WinD,
            ShortcutId::WinTab,
        ]
    );
    // Windows deliberately omits CtrlAltDel and WinL (neither exists in supported_shortcuts)
    assert!(!win.supported_shortcuts.contains(&ShortcutId::CmdTab));
    assert!(!win.supported_shortcuts.contains(&ShortcutId::Super));
    assert!(win.supports_cursor_shape);
    assert!(win.supports_unicode_text);

    let mac = host_capabilities_for_os(OsKind::MacOS);
    assert_eq!(
        mac.supported_shortcuts,
        vec![ShortcutId::CmdTab, ShortcutId::CmdSpace, ShortcutId::CtrlUp]
    );
    assert!(mac.supports_cursor_shape);
    assert!(mac.supports_unicode_text);

    let linux = host_capabilities_for_os(OsKind::Linux);
    assert_eq!(
        linux.supported_shortcuts,
        vec![ShortcutId::AltTab, ShortcutId::Super]
    );
    assert!(linux.supports_cursor_shape);
    assert!(linux.supports_unicode_text);
}

#[test]
fn unicode_text_input_and_elevation_required_error() {
    let mut mock = MockInjector::new();
    let sample = "你好，ScreenLink！🚀 café";
    mock.text_input(sample).expect("unicode text input");
    assert_eq!(mock.events(), &[InjectedEvent::TextInput(sample.into())]);

    mock.simulate_elevation_error = true;
    assert_eq!(
        mock.move_mouse(0, 0.5, 0.5),
        Err(InputError::ElevationRequired)
    );
    assert_eq!(
        mock.key_event(PhysicalKeyCode(0x04), true),
        Err(InputError::ElevationRequired)
    );
    assert_eq!(mock.text_input("abc"), Err(InputError::ElevationRequired));
}

#[test]
fn enigo_scroll_inverts_vertical_polarity_and_accumulates_fractional_deltas() {
    let mut acc_x = 0.0_f32;
    let mut acc_y = 0.0_f32;

    // Wire protocol: +dy = scroll UP; Enigo Axis::Vertical: +steps = scroll DOWN -> must negate!
    assert_eq!(
        accumulate_enigo_scroll_steps(&mut acc_x, &mut acc_y, 0.0, 1.0),
        (0, -1)
    );
    assert_eq!(acc_y, 0.0);
    assert_eq!(
        accumulate_enigo_scroll_steps(&mut acc_x, &mut acc_y, 0.0, -2.0),
        (0, 2)
    );
    assert_eq!(acc_y, 0.0);

    // Horizontal polarity stays positive (+dx = scroll RIGHT -> +1 Enigo horizontal step)
    assert_eq!(
        accumulate_enigo_scroll_steps(&mut acc_x, &mut acc_y, 1.0, 0.0),
        (1, 0)
    );
    assert_eq!(acc_x, 0.0);

    // Fractional vertical trackpad accumulation: three dy = +0.4 events emit 0, 0, -1 with 0.2 remainder
    assert_eq!(
        accumulate_enigo_scroll_steps(&mut acc_x, &mut acc_y, 0.0, 0.4),
        (0, 0)
    );
    assert_eq!(
        accumulate_enigo_scroll_steps(&mut acc_x, &mut acc_y, 0.0, 0.4),
        (0, 0)
    );
    assert_eq!(
        accumulate_enigo_scroll_steps(&mut acc_x, &mut acc_y, 0.0, 0.4),
        (0, -1)
    );
    assert!(
        (acc_y - (-0.2)).abs() < 1e-5,
        "expected -0.2 enigo vertical remainder (0.2 upward), got {acc_y}"
    );

    // Fractional horizontal accumulation: three dx = +0.4 events emit 0, 0, +1 with +0.2 remainder
    assert_eq!(
        accumulate_enigo_scroll_steps(&mut acc_x, &mut acc_y, 0.4, 0.0),
        (0, 0)
    );
    assert_eq!(
        accumulate_enigo_scroll_steps(&mut acc_x, &mut acc_y, 0.4, 0.0),
        (0, 0)
    );
    assert_eq!(
        accumulate_enigo_scroll_steps(&mut acc_x, &mut acc_y, 0.4, 0.0),
        (1, 0)
    );
    assert!(
        (acc_x - 0.2).abs() < 1e-5,
        "expected +0.2 enigo horizontal remainder, got {acc_x}"
    );

    // Non-finite inputs reset accumulators cleanly and emit zero steps
    assert_eq!(
        accumulate_enigo_scroll_steps(&mut acc_x, &mut acc_y, f32::NAN, f32::INFINITY),
        (0, 0)
    );
    assert_eq!(acc_x, 0.0);
    assert_eq!(acc_y, 0.0);

    // Extreme finite values clamp safely without overflowing i32
    let (sx, sy) = accumulate_enigo_scroll_steps(&mut acc_x, &mut acc_y, 1e20, -1e20);
    assert_eq!(sx, 10_000);
    assert_eq!(sy, 10_000);
    assert_eq!(acc_x, 0.0);
    assert_eq!(acc_y, 0.0);
}
