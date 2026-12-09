use std::time::Duration;

use sl_capture::{
    bgra_to_rgba_and_downscale, build_avcc_record, build_synthetic_sps_nal,
    compute_cursor_shape_hash, compute_target_dimensions, downscale_rgba_bilinear,
    ensure_avcc_zero_reorder_vui, ensure_sps_zero_reorder_vui, evaluate_permission_report,
    mode_fits_caps, parse_avcc_sps_info, parse_sps_rbsp, profile_matches_accepted,
    sps_has_zero_reorder_guarantee, strip_emulation_prevention_bytes, validate_avcc_payload,
    AvccNormalizer, CaptureError, CapturedFrame, CursorCapturer, CursorSprite, DiscontinuityGate,
    HwVideoConfig, HwVideoEncoderSession, HwVideoError, MockCapturer, MockCursorCapturer,
    MockHwAction, MockHwVideoEncoder, ScreenCapturer, SpsInfo,
};
use sl_protocol::{
    AvcProfileSpec, DisplayInfo, HwVideoModeCap, OsKind, ResolutionPreset, VideoCodecKind,
};

fn retina_5k_display() -> DisplayInfo {
    DisplayInfo {
        id: 1,
        name: "Studio Display 5K".into(),
        width_px: 5120,
        height_px: 2880,
        logical_width: 2560,
        logical_height: 1440,
        scale_factor: 2.0,
        x: 0,
        y: 0,
        is_primary: true,
        refresh_hz: Some(60),
    }
}

#[test]
fn retina_5k_resolution_presets_clamping_and_bilinear_downscale() {
    // 5K Retina (5120x2880 @ 2.0x) with 4096 max texture size
    assert_eq!(
        compute_target_dimensions(5120, 2880, 2.0, ResolutionPreset::Logical1x, 4096),
        (2560, 1440)
    );
    assert_eq!(
        compute_target_dimensions(5120, 2880, 2.0, ResolutionPreset::Cap1080p, 4096),
        (1920, 1080)
    );
    assert_eq!(
        compute_target_dimensions(5120, 2880, 2.0, ResolutionPreset::Native, 4096),
        (4096, 2304)
    );

    // 5K Native with 8192 max texture stays full 5K
    assert_eq!(
        compute_target_dimensions(5120, 2880, 2.0, ResolutionPreset::Native, 8192),
        (5120, 2880)
    );

    // 6K Display Logical1x still caps long edge at 2560
    assert_eq!(
        compute_target_dimensions(6016, 3384, 2.0, ResolutionPreset::Logical1x, 8192),
        (2560, 1440)
    );

    // Tight controller_max_texture_size clamps Logical1x & Cap1080p proportionally
    assert_eq!(
        compute_target_dimensions(5120, 2880, 2.0, ResolutionPreset::Logical1x, 1280),
        (1280, 720)
    );
    assert_eq!(
        compute_target_dimensions(2160, 3840, 2.0, ResolutionPreset::Cap1080p, 4096),
        (1080, 1920)
    );

    // Small screen is not upscaled by Cap1080p
    assert_eq!(
        compute_target_dimensions(1280, 720, 1.0, ResolutionPreset::Cap1080p, 4096),
        (1280, 720)
    );

    // Degenerate/NaN inputs remain >= 1x1
    assert_eq!(
        compute_target_dimensions(0, 0, f32::NAN, ResolutionPreset::Logical1x, 0),
        (1, 1)
    );

    // Solid color downscale preserves exact RGBA
    let src_w = 8u32;
    let src_h = 4u32;
    let mut solid = Vec::with_capacity((src_w * src_h * 4) as usize);
    for _ in 0..(src_w * src_h) {
        solid.extend_from_slice(&[12, 134, 240, 255]);
    }
    let down = downscale_rgba_bilinear(&solid, src_w, src_h, 4, 2);
    assert_eq!(down.len(), 4 * 2 * 4);
    for px in down.as_chunks::<4>().0 {
        assert_eq!(px, &[12, 134, 240, 255]);
    }

    // 2x2 black/white checkerboard downscaled to 1x1 averages smoothly to mid-gray
    let checker: Vec<u8> = vec![
        0, 0, 0, 255, 255, 255, 255, 255, // row 0
        255, 255, 255, 255, 0, 0, 0, 255, // row 1
    ];
    let avg = downscale_rgba_bilinear(&checker, 2, 2, 1, 1);
    assert_eq!(avg.len(), 4);
    assert!((126..=129).contains(&avg[0]), "expected ~128, got {}", avg[0]);
    assert_eq!(avg[3], 255);
}

#[test]
fn mock_capturer_handles_secure_desktop_paused_recreate_and_recovery() {
    let display = retina_5k_display();
    let mut capturer = MockCapturer::new(vec![display.clone()]);

    let displays = capturer.list_displays().expect("list displays");
    assert_eq!(displays.len(), 1);
    assert_eq!(displays[0].id, 1);

    // Script SecureDesktopPaused followed by an explicit recovered frame
    capturer.push_error(CaptureError::SecureDesktopPaused);
    capturer.push_frame(CapturedFrame {
        display_id: 1,
        width: 4,
        height: 4,
        rgba: vec![0xAA; 4 * 4 * 4],
    });

    let err = capturer
        .capture_frame(1, ResolutionPreset::Logical1x, 4096)
        .expect_err("expected SecureDesktopPaused");
    assert_eq!(err, CaptureError::SecureDesktopPaused);
    assert_eq!(capturer.capture_count(), 1);
    assert_eq!(capturer.recreate_count(), 0);

    // Caller recovers by invoking recreate()
    capturer.recreate().expect("recreate succeeds");
    assert_eq!(capturer.recreate_count(), 1);

    let frame = capturer
        .capture_frame(1, ResolutionPreset::Logical1x, 4096)
        .expect("recovered frame");
    assert_eq!(frame.display_id, 1);
    assert_eq!((frame.width, frame.height), (4, 4));
    assert_eq!(capturer.capture_count(), 2);

    // Missing display fails with DisplayNotFound
    let missing = capturer
        .capture_frame(999, ResolutionPreset::Logical1x, 4096)
        .expect_err("unknown display");
    assert_eq!(missing, CaptureError::DisplayNotFound(999));
}

#[test]
fn mock_cursor_capturer_deduplicates_identical_shapes_and_emits_changes() {
    let mut cursor = MockCursorCapturer::new();
    let arrow_rgba = vec![255u8; 4 * 4 * 4];
    let arrow_hash = compute_cursor_shape_hash(true, 4, 4, 0, 0, &arrow_rgba);
    let arrow = CursorSprite {
        shape_hash: arrow_hash,
        visible: true,
        width: 4,
        height: 4,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba: arrow_rgba.clone(),
    };

    let ibeam_rgba = vec![128u8; 4 * 4 * 4];
    let ibeam_hash = compute_cursor_shape_hash(true, 4, 4, 2, 2, &ibeam_rgba);
    let ibeam = CursorSprite {
        shape_hash: ibeam_hash,
        visible: true,
        width: 4,
        height: 4,
        hotspot_x: 2,
        hotspot_y: 2,
        rgba: ibeam_rgba,
    };

    let hidden = CursorSprite {
        shape_hash: compute_cursor_shape_hash(false, 0, 0, 0, 0, &[]),
        visible: false,
        width: 0,
        height: 0,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba: Vec::new(),
    };

    cursor.push_cursor(arrow.clone());
    cursor.push_cursor(arrow.clone()); // exact duplicate -> suppressed
    cursor.push_cursor(ibeam.clone()); // new shape -> emitted
    cursor.push_cursor(hidden.clone()); // visibility change -> emitted
    cursor.push_cursor(hidden); // duplicate hidden -> suppressed

    assert_eq!(cursor.poll_cursor(), Some(arrow));
    assert_eq!(cursor.poll_cursor(), None);
    assert_eq!(cursor.poll_cursor(), Some(ibeam));
    let hidden_out = cursor.poll_cursor().expect("hidden emitted");
    assert!(!hidden_out.visible);
    assert_eq!(cursor.poll_cursor(), None);
}

#[test]
fn evaluate_permission_report_detects_missing_macos_tcc_and_linux_wayland() {
    // macOS missing both TCC grants
    let mac_none = evaluate_permission_report(OsKind::MacOS, false, false, None);
    assert!(!mac_none.screen_recording_granted);
    assert!(!mac_none.accessibility_granted);
    assert!(!mac_none.wayland_host_blocked);
    assert!(mac_none.guidance.is_some());

    // macOS missing only Screen Recording
    let mac_no_sr = evaluate_permission_report(OsKind::MacOS, false, true, None);
    assert!(!mac_no_sr.screen_recording_granted);
    assert!(mac_no_sr.accessibility_granted);
    assert!(mac_no_sr.guidance.as_deref().unwrap_or("").contains("Screen Recording"));

    // macOS missing only Accessibility
    let mac_no_ax = evaluate_permission_report(OsKind::MacOS, true, false, None);
    assert!(mac_no_ax.screen_recording_granted);
    assert!(!mac_no_ax.accessibility_granted);
    assert!(mac_no_ax.guidance.as_deref().unwrap_or("").contains("Accessibility"));

    // macOS fully granted
    let mac_ok = evaluate_permission_report(OsKind::MacOS, true, true, None);
    assert!(mac_ok.screen_recording_granted);
    assert!(mac_ok.accessibility_granted);
    assert!(!mac_ok.wayland_host_blocked);
    assert!(mac_ok.guidance.is_none());

    // Linux Wayland blocks host capture with actionable guidance
    let wayland = evaluate_permission_report(OsKind::Linux, true, true, Some("wayland"));
    assert!(wayland.wayland_host_blocked);
    assert!(!wayland.screen_recording_granted);
    assert!(wayland.guidance.as_deref().unwrap_or("").contains("X11"));

    // Linux X11 allowed
    let x11 = evaluate_permission_report(OsKind::Linux, true, true, Some("x11"));
    assert!(!x11.wayland_host_blocked);
    assert!(x11.screen_recording_granted);
    assert!(x11.accessibility_granted);
    assert!(x11.guidance.is_none());

    // Windows granted
    let win = evaluate_permission_report(OsKind::Windows, true, true, None);
    assert!(win.screen_recording_granted);
    assert!(win.accessibility_granted);
    assert!(!win.wayland_host_blocked);
    assert!(win.guidance.is_none());
}

#[test]
fn fused_bgra_to_rgba_and_downscale_handles_padded_stride() {
    // 4x4 BGRA buffer with 24-byte padded row stride (8 bytes padding per row)
    let src_w = 4u32;
    let src_h = 4u32;
    let stride = 24usize;
    let mut raw = vec![0xEEu8; (src_h as usize) * stride];
    for y in 0..(src_h as usize) {
        for x in 0..(src_w as usize) {
            let off = y * stride + x * 4;
            raw[off] = 30; // B
            raw[off + 1] = 120; // G
            raw[off + 2] = 210; // R
            raw[off + 3] = 0; // A (must become 255)
        }
    }

    // 1:1 path
    let same = bgra_to_rgba_and_downscale(&raw, stride, src_w, src_h, 4, 4);
    assert_eq!(same.len(), 4 * 4 * 4);
    for px in same.as_chunks::<4>().0 {
        assert_eq!(*px, [210, 120, 30, 255]);
    }

    // 2x downscale path (Retina 2x -> Logical 1x)
    let half = bgra_to_rgba_and_downscale(&raw, stride, src_w, src_h, 2, 2);
    assert_eq!(half.len(), 2 * 2 * 4);
    for px in half.as_chunks::<4>().0 {
        assert_eq!(*px, [210, 120, 30, 255]);
    }
}

#[test]
fn sps_rbsp_parser_extracts_exact_cropped_dimensions_and_profile_level() {
    for (profile, constraints, level, w, h) in [
        (0x64u8, 0x00u8, 60u8, 2560u16, 1440u16), // High L6.0 1440p
        (0x64u8, 0x00u8, 42u8, 1920u16, 1080u16), // High L4.2 1080p (cropped 1088 -> 1080)
        (0x4Du8, 0x00u8, 52u8, 3840u16, 2160u16), // Main L5.2 4K
        (0x42u8, 0xE0u8, 42u8, 1470u16, 956u16),  // Constrained Baseline non-16-aligned Retina 1x
    ] {
        let sps = build_synthetic_sps_nal(profile, constraints, level, w, h);
        let parsed = parse_sps_rbsp(&sps).expect("valid SPS RBSP");
        assert_eq!(
            parsed,
            SpsInfo {
                profile_idc: profile,
                constraint_flags: constraints,
                level_idc: level,
                coded_width: w,
                coded_height: h,
            }
        );

        let pps = [0x68u8, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
        let avcc = build_avcc_record(&sps, &pps).expect("valid avcC");
        assert_eq!(parse_avcc_sps_info(&avcc).unwrap(), parsed);

        // Tampering avcC header byte so it disagrees with embedded SPS must be rejected.
        let mut tampered = avcc.clone();
        tampered[3] = level.saturating_sub(1);
        assert!(parse_avcc_sps_info(&tampered).is_err());
    }

    // Exact constraint_flags matching:
    // 1. Constrained Baseline (0x42/0xE0) rejects unconstrained 0x42/0x00 and extra-bit 0x42/0xF0.
    let accepted_cb = vec![AvcProfileSpec {
        profile_idc: 0x42,
        constraint_flags: 0xE0,
        max_level_idc: 51,
    }];
    let unconstrained = SpsInfo {
        profile_idc: 0x42,
        constraint_flags: 0x00,
        level_idc: 42,
        coded_width: 1920,
        coded_height: 1080,
    };
    let constrained = SpsInfo {
        constraint_flags: 0xE0,
        ..unconstrained
    };
    let extra_bits_cb = SpsInfo {
        constraint_flags: 0xF0,
        ..unconstrained
    };
    assert!(!profile_matches_accepted(&unconstrained, &accepted_cb));
    assert!(profile_matches_accepted(&constrained, &accepted_cb));
    assert!(!profile_matches_accepted(&extra_bits_cb, &accepted_cb));

    // 2. High (0x64/0x00) rejects non-zero constraint byte such as 0x64/0x40.
    let accepted_high = vec![AvcProfileSpec {
        profile_idc: 0x64,
        constraint_flags: 0x00,
        max_level_idc: 51,
    }];
    let high_exact = SpsInfo {
        profile_idc: 0x64,
        constraint_flags: 0x00,
        level_idc: 42,
        coded_width: 1920,
        coded_height: 1080,
    };
    let high_nonzero_constraints = SpsInfo {
        constraint_flags: 0x40,
        ..high_exact
    };
    assert!(profile_matches_accepted(&high_exact, &accepted_high));
    assert!(!profile_matches_accepted(
        &high_nonzero_constraints,
        &accepted_high
    ));

    // Mode cap tuple matching allows 1440p@165 alongside 4K@60 without capping 1440p to 60.
    let caps = vec![
        HwVideoModeCap {
            max_width: 3840,
            max_height: 2160,
            max_fps: 60,
        },
        HwVideoModeCap {
            max_width: 2560,
            max_height: 1440,
            max_fps: 165,
        },
    ];
    assert!(mode_fits_caps(2560, 1440, 165, &caps));
    assert!(!mode_fits_caps(3840, 2160, 120, &caps));
}

#[test]
fn avcc_normalizer_handles_split_annex_b_and_n_byte_length_prefixes() {
    let sps = build_synthetic_sps_nal(0x64, 0x00, 60, 2560, 1440);
    let pps = vec![0x68u8, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
    let idr = vec![0x65u8, 0x88, 0x84, 0x21, 0xA0];
    let pslice = vec![0x41u8, 0x9A, 0x22, 0x33];

    // 1. Split Annex-B: Sample 1 carries ONLY SPS + PPS (mixed 4-byte & 3-byte start codes)
    let mut norm = AvccNormalizer::new();
    let mut sample1 = Vec::new();
    sample1.extend_from_slice(&[0, 0, 0, 1]);
    sample1.extend_from_slice(&sps);
    sample1.extend_from_slice(&[0, 0, 1]);
    sample1.extend_from_slice(&pps);
    let (au1, kf1, cfg1) = norm.normalize_annex_b(&sample1).unwrap();
    assert!(au1.is_empty());
    assert!(!kf1);
    assert!(cfg1.is_none());
    assert!(norm.cached_avcc().is_some());

    // Sample 2 carries AUD + IDR without inline SPS/PPS -> must attach cached avcC!
    let mut sample2 = Vec::new();
    sample2.extend_from_slice(&[0, 0, 1, 0x09, 0x10]); // AUD (stripped)
    sample2.extend_from_slice(&[0, 0, 0, 1]);
    sample2.extend_from_slice(&idr);
    let (au2, kf2, cfg2) = norm.normalize_annex_b(&sample2).unwrap();
    assert!(kf2);
    let cfg2 = cfg2.expect("cached avcC attached on IDR");
    assert_eq!(parse_avcc_sps_info(&cfg2).unwrap().coded_width, 2560);
    validate_avcc_payload(&au2, true).expect("valid 4-byte AVCC IDR");

    // Sample 3 carries P-slice -> no avcC needed, valid non-IDR AVCC
    let mut sample3 = vec![0, 0, 1];
    sample3.extend_from_slice(&pslice);
    let (au3, kf3, cfg3) = norm.normalize_annex_b(&sample3).unwrap();
    assert!(!kf3);
    assert!(cfg3.is_none());
    validate_avcc_payload(&au3, false).expect("valid P-slice AVCC");
    assert!(validate_avcc_payload(&au3, true).is_err());

    // 2. 2-byte length-prefixed AVCC normalized to 4-byte BE AVCC (and lengthSizeMinusOne -> 3)
    let mut avcc_2byte = build_avcc_record(&sps, &pps).unwrap();
    avcc_2byte[4] = 0xFD; // lengthSizeMinusOne = 1 (2-byte lengths)
    let mut payload_2byte = Vec::new();
    payload_2byte.extend_from_slice(&(idr.len() as u16).to_be_bytes());
    payload_2byte.extend_from_slice(&idr);
    let mut norm2 = AvccNormalizer::new();
    let (au_norm, kf_norm, cfg_norm) = norm2
        .normalize_length_prefixed(&payload_2byte, 2, Some(&avcc_2byte))
        .unwrap();
    assert!(kf_norm);
    assert_eq!(cfg_norm.unwrap()[4] & 0x03, 3);
    validate_avcc_payload(&au_norm, true).unwrap();

    // Corrupt / truncated payloads rejected
    assert!(validate_avcc_payload(&[], false).is_err());
    assert!(validate_avcc_payload(&[0, 0, 0, 10, 0x65, 0x88], true).is_err());
    assert!(validate_avcc_payload(&[0, 0, 0, 0, 0x65], true).is_err());
}

#[test]
fn avcc_normalizer_inline_sps_pps_updates_win_over_unchanged_external_avcc() {
    fn pack_4byte_avcc(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
        out
    }

    let sps_720p = build_synthetic_sps_nal(0x64, 0x00, 40, 1280, 720);
    let pps_v1 = vec![0x68u8, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
    let ext_avcc_720p = build_avcc_record(&sps_720p, &pps_v1).unwrap();

    let sps_1080p = build_synthetic_sps_nal(0x64, 0x00, 42, 1920, 1080);
    let pps_v2 = vec![0x68u8, 0xEE, 0x3C, 0x80];
    let expected_avcc_1080p = build_avcc_record(&sps_1080p, &pps_v2).unwrap();

    let sps_1440p = build_synthetic_sps_nal(0x64, 0x00, 51, 2560, 1440);
    let expected_avcc_1440p_seeded_pps = build_avcc_record(&sps_1440p, &pps_v1).unwrap();

    let idr = vec![0x65u8, 0x88, 0x84, 0x21, 0xA0];
    let pslice = vec![0x41u8, 0x9A, 0x22, 0x33];

    let mut norm = AvccNormalizer::new();

    // (a) Initial external_avcc seeds cached_avcc as well as latest_sps & latest_pps.
    let sample1 = pack_4byte_avcc(&[&idr]);
    let (au1, kf1, cfg1) = norm
        .normalize_length_prefixed(&sample1, 4, Some(&ext_avcc_720p))
        .unwrap();
    assert!(kf1);
    validate_avcc_payload(&au1, true).unwrap();
    let cfg1 = cfg1.expect("initial IDR emits seeded avcC");
    assert_eq!(cfg1, ext_avcc_720p);
    assert_eq!(
        parse_avcc_sps_info(&cfg1).unwrap().coded_width,
        1280,
        "initial cached avcC must reflect 720p external_avcc"
    );

    // Inline SPS-only update with unchanged external_avcc must still rebuild cached_avcc using the
    // PPS that was seeded from external_avcc.
    let sample1b = pack_4byte_avcc(&[&sps_1440p, &pslice]);
    let (au1b, kf1b, cfg1b) = norm
        .normalize_length_prefixed(&sample1b, 4, Some(&ext_avcc_720p))
        .unwrap();
    assert!(!kf1b);
    validate_avcc_payload(&au1b, false).unwrap();
    let cfg1b = cfg1b.expect("inline SPS update must emit rebuilt avcC");
    assert_eq!(cfg1b, expected_avcc_1440p_seeded_pps);
    assert_eq!(parse_avcc_sps_info(&cfg1b).unwrap().coded_width, 2560);

    // (b) Subsequent sample carrying BOTH the same unchanged external_avcc AND updated inline
    // SPS + PPS must update cached_avcc to the new inline SPS/PPS.
    let sample2 = pack_4byte_avcc(&[&sps_1080p, &pps_v2, &pslice]);
    let (au2, kf2, cfg2) = norm
        .normalize_length_prefixed(&sample2, 4, Some(&ext_avcc_720p))
        .unwrap();
    assert!(!kf2);
    validate_avcc_payload(&au2, false).unwrap();
    let cfg2 = cfg2.expect("inline SPS/PPS update must emit rebuilt avcC");
    assert_eq!(cfg2, expected_avcc_1080p);
    assert_eq!(norm.cached_avcc(), Some(expected_avcc_1080p.as_slice()));
    let sps2 = parse_avcc_sps_info(&cfg2).unwrap();
    assert_eq!((sps2.coded_width, sps2.coded_height), (1920, 1080));

    // (c) A following IDR carrying the old unchanged external_avcc (and no inline SPS/PPS) must
    // still emit the updated cached_avcc without reverting back to 720p!
    let sample3 = pack_4byte_avcc(&[&idr]);
    let (au3, kf3, cfg3) = norm
        .normalize_length_prefixed(&sample3, 4, Some(&ext_avcc_720p))
        .unwrap();
    assert!(kf3);
    validate_avcc_payload(&au3, true).unwrap();
    let cfg3 = cfg3.expect("following IDR must emit updated cached avcC");
    assert_eq!(cfg3, expected_avcc_1080p);
    let sps3 = parse_avcc_sps_info(&cfg3).unwrap();
    assert_eq!((sps3.coded_width, sps3.coded_height), (1920, 1080));
}

#[test]
fn discontinuity_gate_and_mock_hw_encoder_lifecycle() {
    let mut gate = DiscontinuityGate::new();
    assert_eq!(gate.filter_frame(true), Some(false));
    assert_eq!(gate.filter_frame(false), Some(false));
    gate.mark_dropped();
    assert!(gate.is_awaiting_idr());
    assert_eq!(gate.filter_frame(false), None); // dependent P-frame dropped
    assert_eq!(gate.filter_frame(true), Some(true)); // next IDR tagged discontinuity=true
    assert!(!gate.is_awaiting_idr());
    assert_eq!(gate.filter_frame(false), Some(false));

    let cfg = HwVideoConfig {
        display_id: 1,
        width: 2561, // odd -> rounds down to 2560
        height: 1441,
        target_fps: 120,
        bitrate_bps: 25_000_000,
        target_profile: AvcProfileSpec {
            profile_idc: 0x64,
            constraint_flags: 0x00,
            max_level_idc: 60,
        },
        codec: VideoCodecKind::H264,
    };
    assert_eq!(cfg.normalized_dimensions(), (2560, 1440));
    let (mut enc, handle) = MockHwVideoEncoder::new(cfg);

    let f1 = enc.recv_frame(Duration::from_millis(50)).unwrap().unwrap();
    assert!(f1.is_keyframe);
    let sps = parse_avcc_sps_info(f1.codec_config.as_deref().unwrap()).unwrap();
    assert_eq!((sps.coded_width, sps.coded_height), (2560, 1440));
    validate_avcc_payload(&f1.data, true).unwrap();

    // Static mode emits nothing until force_keyframe() is called.
    handle.set_static_mode(true);
    assert!(enc.recv_frame(Duration::from_millis(20)).unwrap().is_none());
    enc.force_keyframe().unwrap();
    assert_eq!(handle.force_keyframe_count(), 1);
    let f2 = enc.recv_frame(Duration::from_millis(50)).unwrap().unwrap();
    assert!(f2.is_keyframe);

    // Scripted SecureDesktopPaused error propagates accurately.
    handle.push_action(MockHwAction::Error(HwVideoError::SecureDesktopPaused));
    assert_eq!(
        enc.recv_frame(Duration::from_millis(20)),
        Err(HwVideoError::SecureDesktopPaused)
    );

    enc.update_bitrate(12_000_000).unwrap();
    assert_eq!(handle.last_bitrate_bps(), 12_000_000);
    enc.stop();
    assert!(handle.is_stopped());
    assert_eq!(
        enc.recv_frame(Duration::from_millis(10)),
        Err(HwVideoError::Stopped)
    );
}

fn decode_hex_bytes(hex: &str) -> Vec<u8> {
    assert!(hex.len().is_multiple_of(2));
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex byte"))
        .collect()
}

fn first_sps_from_avcc(avcc: &[u8]) -> &[u8] {
    let sps_len = u16::from_be_bytes([avcc[6], avcc[7]]) as usize;
    &avcc[8..8 + sps_len]
}

#[test]
fn ensure_zero_reorder_vui_patches_apple_videotoolbox_avcc_and_preserves_existing_vui() {
    // 1. Real Apple Silicon VideoToolbox High 1470x956 (L4.2) & Native 2940x1912 (L5.2) avcC
    // records (both emit pic_order_cnt_type=0, vui_parameters_present_flag=0, trailing fdf8f800).
    let cases = [
        (
            "0164002affe1000b2764002aac56805c079ead01000428ee3cb0fdf8f800",
            "0164002affe100102764002aac56805c079eae01e1108d4001000428ee3cb0fdf8f800",
            1470u16,
            956u16,
            42u8,
        ),
        (
            "01640034ffe1000c27640034ac56802e00f1ee5401000428ee3cb0fdf8f800",
            "01640034ffe1001027640034ac56802e00f1ee580784423501000428ee3cb0fdf8f800",
            2940u16,
            1912u16,
            52u8,
        ),
    ];

    for (orig_hex, expected_hex, w, h, level) in cases {
        let orig = decode_hex_bytes(orig_hex);
        let expected = decode_hex_bytes(expected_hex);

        assert!(
            !sps_has_zero_reorder_guarantee(first_sps_from_avcc(&orig)).unwrap(),
            "raw Apple VideoToolbox SPS must be detected as lacking zero-reorder VUI"
        );

        let patched = ensure_avcc_zero_reorder_vui(&orig).expect("patch VideoToolbox avcC");
        assert_eq!(patched, expected);
        assert!(sps_has_zero_reorder_guarantee(first_sps_from_avcc(&patched)).unwrap());
        assert_eq!(&patched[patched.len() - 4..], &[0xFD, 0xF8, 0xF8, 0x00]);
        let info = parse_avcc_sps_info(&patched).unwrap();
        assert_eq!(
            info,
            SpsInfo {
                profile_idc: 0x64,
                constraint_flags: 0x00,
                level_idc: level,
                coded_width: w,
                coded_height: h,
            }
        );

        // Idempotent when called a second time.
        assert_eq!(ensure_avcc_zero_reorder_vui(&patched).unwrap(), patched);

        // AvccNormalizer::normalize_length_prefixed leaves unconfirmed SPS unchanged by default,
        // and emits patched zero-reorder avcC on IDR when zero-reorder VUI is explicitly enabled.
        let mut default_norm = AvccNormalizer::new();
        let idr = [0u8, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0xA0];
        let (_au_raw, is_kf_raw, cfg_raw) = default_norm
            .normalize_length_prefixed(&idr, 4, Some(&orig))
            .expect("normalize unconfirmed VT IDR");
        assert!(is_kf_raw);
        assert_eq!(cfg_raw.expect("unmodified avcC by default"), orig);

        let mut norm = AvccNormalizer::new().with_zero_reorder_vui(true);
        let (_au, is_kf, cfg) = norm
            .normalize_length_prefixed(&idr, 4, Some(&orig))
            .expect("normalize zero-reorder VT IDR");
        assert!(is_kf);
        assert_eq!(cfg.expect("patched avcC on IDR"), expected);
    }

    // 2. Existing VUI with BT.709 colorimetry + timing_info and bitstream_restriction_flag=0
    // must preserve its color/timing bits while appending max_num_reorder_frames=0.
    // Start from the real Apple 1470x956 SPS RBSP (78 bits before vui_parameters_present_flag).
    let orig_1470 = decode_hex_bytes("0164002affe1000b2764002aac56805c079ead01000428ee3cb0fdf8f800");
    let orig_sps = first_sps_from_avcc(&orig_1470);
    let orig_rbsp = strip_emulation_prevention_bytes(&orig_sps[1..]);

    let build_sps_with_vui = |bsr_reorder: Option<u32>| -> Vec<u8> {
        let mut bits: Vec<u8> = Vec::new();
        for bit_idx in 0..78 {
            bits.push((orig_rbsp[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1);
        }
        let push_bits = |bits: &mut Vec<u8>, val: u32, n: usize| {
            for i in (0..n).rev() {
                bits.push(((val >> i) & 1) as u8);
            }
        };
        let push_ue = |bits: &mut Vec<u8>, val: u32| {
            let code = u64::from(val) + 1;
            let len = 64 - code.leading_zeros() as usize;
            for _ in 0..(len - 1) {
                bits.push(0);
            }
            for i in (0..len).rev() {
                bits.push(((code >> i) & 1) as u8);
            }
        };

        bits.push(1); // vui_parameters_present_flag = 1
        bits.push(0); // aspect_ratio_info_present_flag = 0
        bits.push(0); // overscan_info_present_flag = 0
        bits.push(1); // video_signal_type_present_flag = 1
        push_bits(&mut bits, 5, 3); // video_format = unspecified
        bits.push(0); // video_full_range_flag = 0
        bits.push(1); // colour_description_present_flag = 1
        push_bits(&mut bits, 1, 8); // colour_primaries = BT.709
        push_bits(&mut bits, 1, 8); // transfer_characteristics = BT.709
        push_bits(&mut bits, 1, 8); // matrix_coefficients = BT.709
        bits.push(0); // chroma_loc_info_present_flag = 0
        bits.push(1); // timing_info_present_flag = 1
        push_bits(&mut bits, 1, 32); // num_units_in_tick = 1
        push_bits(&mut bits, 120, 32); // time_scale = 120
        bits.push(1); // fixed_frame_rate_flag = 1
        bits.push(0); // nal_hrd_parameters_present_flag = 0
        bits.push(0); // vcl_hrd_parameters_present_flag = 0
        bits.push(0); // pic_struct_present_flag = 0
        if let Some(reorder) = bsr_reorder {
            bits.push(1); // bitstream_restriction_flag = 1
            bits.push(1); // motion_vectors_over_pic_boundaries_flag = 1
            push_ue(&mut bits, 0);
            push_ue(&mut bits, 0);
            push_ue(&mut bits, 15);
            push_ue(&mut bits, 15);
            push_ue(&mut bits, reorder);
            push_ue(&mut bits, 4);
        } else {
            bits.push(0); // bitstream_restriction_flag = 0
        }
        // RBSP trailing stop bit + zero padding
        bits.push(1);
        while !bits.len().is_multiple_of(8) {
            bits.push(0);
        }
        let mut rbsp_bytes = Vec::with_capacity(bits.len() / 8);
        for chunk in bits.as_chunks::<8>().0 {
            let mut b = 0u8;
            for &bit in chunk {
                b = (b << 1) | bit;
            }
            rbsp_bytes.push(b);
        }
        // Insert emulation prevention bytes
        let mut escaped = vec![orig_sps[0]];
        let mut zeros = 0usize;
        for b in rbsp_bytes {
            if zeros == 2 && b <= 3 {
                escaped.push(0x03);
                zeros = 0;
            }
            escaped.push(b);
            zeros = if b == 0 { zeros + 1 } else { 0 };
        }
        escaped
    };

    // Case 2a: VUI with BT.709 + timing_info and bitstream_restriction_flag = 0
    let sps_vui_no_bsr = build_sps_with_vui(None);
    assert!(!sps_has_zero_reorder_guarantee(&sps_vui_no_bsr).unwrap());
    let patched_no_bsr = ensure_sps_zero_reorder_vui(&sps_vui_no_bsr).unwrap();
    assert!(sps_has_zero_reorder_guarantee(&patched_no_bsr).unwrap());
    assert_eq!(parse_sps_rbsp(&patched_no_bsr).unwrap(), parse_sps_rbsp(&sps_vui_no_bsr).unwrap());
    // Prefix bits up through pic_struct_present_flag (78 + 1 + 1 + 1 + 1 + 3 + 1 + 1 + 24 + 1 + 1 + 32 + 32 + 1 + 1 + 1 + 1 = 181 bits)
    // must match bit-for-bit, preserving BT.709 colorimetry and timing_info!
    let orig_vui_rbsp = strip_emulation_prevention_bytes(&sps_vui_no_bsr[1..]);
    let patched_vui_rbsp = strip_emulation_prevention_bytes(&patched_no_bsr[1..]);
    for bit_idx in 0..181 {
        let a = (orig_vui_rbsp[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1;
        let b = (patched_vui_rbsp[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1;
        assert_eq!(a, b, "existing VUI bit {bit_idx} must be preserved verbatim");
    }

    // Case 2b: VUI with bitstream_restriction_flag = 1 and max_num_reorder_frames = 4 -> patched to 0
    let sps_vui_reorder4 = build_sps_with_vui(Some(4));
    assert!(!sps_has_zero_reorder_guarantee(&sps_vui_reorder4).unwrap());
    let patched_reorder0 = ensure_sps_zero_reorder_vui(&sps_vui_reorder4).unwrap();
    assert!(sps_has_zero_reorder_guarantee(&patched_reorder0).unwrap());
    assert_eq!(
        ensure_sps_zero_reorder_vui(&patched_reorder0).unwrap(),
        patched_reorder0
    );

    // Case 2c: Annex-B inline SPS normalization preserves SPS by default (unconfirmed encoder)
    // and enforces zero-reorder VUI when explicitly enabled (`with_zero_reorder_vui(true)`).
    let mut annex_b = Vec::new();
    annex_b.extend_from_slice(&[0, 0, 0, 1]);
    annex_b.extend_from_slice(orig_sps);
    annex_b.extend_from_slice(&[0, 0, 0, 1, 0x28, 0xEE, 0x3C, 0xB0]);
    annex_b.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
    let mut annex_default = AvccNormalizer::new();
    let (_au_def, is_kf_def, cfg_def) = annex_default.normalize_annex_b(&annex_b).unwrap();
    assert!(is_kf_def);
    let cfg_def = cfg_def.expect("Annex-B unconfirmed IDR avcC");
    assert!(!sps_has_zero_reorder_guarantee(first_sps_from_avcc(&cfg_def)).unwrap());

    let mut annex_norm = AvccNormalizer::new().with_zero_reorder_vui(true);
    let (_au, is_kf, cfg) = annex_norm.normalize_annex_b(&annex_b).unwrap();
    assert!(is_kf);
    let cfg = cfg.expect("Annex-B zero-reorder IDR avcC");
    assert!(sps_has_zero_reorder_guarantee(first_sps_from_avcc(&cfg)).unwrap());

    // Synthetic poc_type=2 SPS stays byte-identical (already zero-reorder by spec).
    let poc2_sps = build_synthetic_sps_nal(0x64, 0x00, 52, 2560, 1440);
    assert!(sps_has_zero_reorder_guarantee(&poc2_sps).unwrap());
    assert_eq!(ensure_sps_zero_reorder_vui(&poc2_sps).unwrap(), poc2_sps);
}
