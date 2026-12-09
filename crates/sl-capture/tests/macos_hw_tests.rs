#![cfg(target_os = "macos")]

use std::time::{Duration, Instant};

use sl_capture::hw_macos::encode_synthetic_smoke;
use sl_capture::platform_macos::MacosScreenCapturer;
use sl_capture::{
    create_hw_video_encoder, parse_avcc_sps_info, probe_supported_hw_codecs,
    sps_has_zero_reorder_guarantee, validate_avcc_payload, HwVideoConfig, ScreenCapturer,
};
use sl_protocol::{AvcProfileSpec, VideoCodecKind};

#[test]
fn macos_probe_supported_hw_codecs_reports_h264() {
    let codecs = probe_supported_hw_codecs();
    assert_eq!(codecs, vec![VideoCodecKind::H264]);
}

#[test]
fn macos_videotoolbox_synthetic_nv12_smoke_high_profile_720p60() {
    let frames = encode_synthetic_smoke(1280, 720, 60, 0x64)
        .expect("Apple Silicon VideoToolbox synthetic NV12 encode should succeed");

    assert!(
        frames.len() >= 5,
        "expected >= 5 encoded frames, got {}",
        frames.len()
    );

    let first = &frames[0];
    assert!(
        first.is_keyframe,
        "first emitted frame must be an IDR keyframe"
    );
    let first_avcc = first
        .codec_config
        .as_deref()
        .expect("first IDR frame must include ISO avcC codec_config");

    let sps = parse_avcc_sps_info(first_avcc).expect("valid VideoToolbox avcC/SPS");
    let first_sps_len = u16::from_be_bytes([first_avcc[6], first_avcc[7]]) as usize;
    let first_sps_nal = &first_avcc[8..8 + first_sps_len];
    assert!(
        sps_has_zero_reorder_guarantee(first_sps_nal).expect("parse VUI from VT SPS"),
        "normalized VideoToolbox SPS must signal zero DPB reorder frames for Windows D3D11 decoders"
    );
    eprintln!(
        "[macOS VT synthetic High 720p] parsed SPS: {sps:?} (constraint_flags=0x{:02x})",
        sps.constraint_flags
    );
    assert_eq!((sps.coded_width, sps.coded_height), (1280, 720));
    assert_eq!(
        sps.profile_idc, 0x64,
        "expected High profile (0x64), got 0x{:02x}",
        sps.profile_idc
    );

    let mut keyframe_count = 0usize;
    let mut prev_pts: Option<u64> = None;
    for (idx, frame) in frames.iter().enumerate() {
        assert_eq!((frame.width, frame.height), (1280, 720));
        assert!(frame.encode_ms.is_finite() && frame.encode_ms >= 0.0);
        if let Some(prev) = prev_pts {
            assert!(
                frame.pts_us > prev,
                "frame {idx} pts_us ({}) must strictly increase over {prev}",
                frame.pts_us
            );
        }
        prev_pts = Some(frame.pts_us);

        validate_avcc_payload(&frame.data, frame.is_keyframe).unwrap_or_else(|err| {
            panic!(
                "frame {idx} (keyframe={}) failed 4-byte AVCC validation: {err}",
                frame.is_keyframe
            )
        });

        if frame.is_keyframe {
            keyframe_count += 1;
            let cfg = frame
                .codec_config
                .as_deref()
                .expect("every IDR keyframe must carry cached avcC");
            assert_eq!(
                cfg[4] & 0x03,
                3,
                "avcC lengthSizeMinusOne must be 3 (4-byte)"
            );
        }
    }

    assert!(
        keyframe_count >= 2,
        "expected >= 2 IDR keyframes (initial + forced mid-stream IDR), got {keyframe_count}"
    );
}

#[test]
fn macos_videotoolbox_synthetic_nv12_smoke_main_profile_1080p_cropped() {
    let frames = encode_synthetic_smoke(1920, 1080, 60, 0x4D)
        .expect("Apple Silicon VideoToolbox 1080p Main profile encode should succeed");

    assert!(
        frames.len() >= 5,
        "expected >= 5 encoded frames, got {}",
        frames.len()
    );
    let first = &frames[0];
    assert!(first.is_keyframe);
    let sps = parse_avcc_sps_info(first.codec_config.as_deref().expect("avcC on IDR"))
        .expect("valid 1080p SPS");
    eprintln!(
        "[macOS VT synthetic Main 1080p] parsed SPS: {sps:?} (constraint_flags=0x{:02x})",
        sps.constraint_flags
    );
    assert_eq!((sps.coded_width, sps.coded_height), (1920, 1080));
    assert_eq!(sps.profile_idc, 0x4D);

    for frame in &frames {
        validate_avcc_payload(&frame.data, frame.is_keyframe).expect("valid 4-byte AVCC");
    }
}

#[test]
fn macos_videotoolbox_synthetic_nv12_smoke_native_2940x1912_high_zero_reorder() {
    let frames = encode_synthetic_smoke(2940, 1912, 60, 0x64)
        .expect("Apple Silicon VideoToolbox native 2940x1912 High encode should succeed");

    assert!(
        frames.len() >= 5,
        "expected >= 5 encoded frames, got {}",
        frames.len()
    );
    let first = &frames[0];
    assert!(first.is_keyframe);
    let avcc = first
        .codec_config
        .as_deref()
        .expect("native 2940x1912 IDR must carry ISO avcC");
    let sps = parse_avcc_sps_info(avcc).expect("valid 2940x1912 SPS");
    assert_eq!((sps.coded_width, sps.coded_height), (2940, 1912));
    assert_eq!(sps.profile_idc, 0x64);

    let sps_len = u16::from_be_bytes([avcc[6], avcc[7]]) as usize;
    let sps_nal = &avcc[8..8 + sps_len];
    assert!(
        sps_has_zero_reorder_guarantee(sps_nal).expect("parse 2940x1912 SPS VUI"),
        "native 2940x1912 VideoToolbox SPS must guarantee zero DPB reordering"
    );

    for frame in &frames {
        assert_eq!((frame.width, frame.height), (2940, 1912));
        validate_avcc_payload(&frame.data, frame.is_keyframe).expect("valid 4-byte AVCC");
    }
}

#[test]
#[ignore = "requires macOS Screen Recording TCC authorization; run explicitly with --include-ignored on an authorized Mac"]
fn macos_live_screencapturekit_to_videotoolbox_initial_and_retained_idr_smoke() {
    let mut capturer = MacosScreenCapturer::new().expect("create MacosScreenCapturer");
    let displays = capturer.list_displays().expect("list macOS displays");
    assert!(
        !displays.is_empty(),
        "expected at least one active macOS display"
    );
    let primary = displays
        .iter()
        .find(|d| d.is_primary)
        .unwrap_or(&displays[0]);
    let display_id = primary.id;

    let config = HwVideoConfig {
        display_id,
        width: 1280,
        height: 720,
        target_fps: 60,
        bitrate_bps: 8_000_000,
        target_profile: AvcProfileSpec {
            profile_idc: 0x64,
            constraint_flags: 0x00,
            max_level_idc: 51,
        },
        codec: VideoCodecKind::H264,
    };

    let mut session = create_hw_video_encoder(config)
        .expect("start live ScreenCaptureKit -> VideoToolbox H.264 session");

    // 1. Wait (bounded 5s) for the initial IDR frame.
    let initial_deadline = Instant::now() + Duration::from_secs(5);
    let mut initial_idr = None;
    while Instant::now() < initial_deadline {
        if let Some(frame) = session
            .recv_frame(Duration::from_millis(100))
            .expect("recv_frame waiting for initial macOS live IDR")
        {
            if frame.is_keyframe {
                initial_idr = Some(frame);
                break;
            }
        }
    }

    let idr = initial_idr
        .expect("expected initial IDR from live ScreenCaptureKit -> VideoToolbox within 5s");
    assert_eq!(idr.display_id, display_id);
    assert_eq!((idr.width, idr.height), (1280, 720));
    validate_avcc_payload(&idr.data, true).expect("initial live IDR must be valid 4-byte AVCC");
    let idr_avcc = idr
        .codec_config
        .as_deref()
        .expect("initial live IDR must carry ISO avcC");
    let idr_sps = parse_avcc_sps_info(idr_avcc).expect("valid initial live IDR avcC/SPS");
    eprintln!(
        "[macOS live SC->VT] initial IDR SPS: {idr_sps:?} (constraint_flags=0x{:02x}), pts_us={}, bytes={}",
        idr_sps.constraint_flags,
        idr.pts_us,
        idr.data.len()
    );
    assert_eq!((idr_sps.coded_width, idr_sps.coded_height), (1280, 720));
    assert_eq!(
        idr_sps.profile_idc, 0x64,
        "expected High profile (0x64), got 0x{:02x}",
        idr_sps.profile_idc
    );

    // 2. Let capture settle briefly (~150 ms) while draining any queued frames.
    let mut prev_pts = idr.pts_us;
    let settle_deadline = Instant::now() + Duration::from_millis(150);
    while Instant::now() < settle_deadline {
        let remaining = settle_deadline.saturating_duration_since(Instant::now());
        if let Some(frame) = session
            .recv_frame(remaining.min(Duration::from_millis(25)))
            .expect("recv_frame while settling live macOS session")
        {
            validate_avcc_payload(&frame.data, frame.is_keyframe)
                .expect("settled live frame must be valid 4-byte AVCC");
            prev_pts = prev_pts.max(frame.pts_us);
        }
    }

    // 3. Force a fresh IDR via retained-frame path on a potentially quiet desktop (bounded 3s).
    session
        .force_keyframe()
        .expect("force_keyframe on live macOS session");

    let force_deadline = Instant::now() + Duration::from_secs(3);
    let mut forced_idr = None;
    while Instant::now() < force_deadline {
        if let Some(frame) = session
            .recv_frame(Duration::from_millis(100))
            .expect("recv_frame waiting for forced macOS live IDR")
        {
            validate_avcc_payload(&frame.data, frame.is_keyframe)
                .expect("live frame while awaiting forced IDR must be valid 4-byte AVCC");
            if frame.is_keyframe && frame.pts_us > prev_pts {
                forced_idr = Some(frame);
                break;
            }
        }
    }

    let forced = forced_idr
        .expect("expected forced retained-frame IDR (is_keyframe && pts_us > prev_pts) within 3s");
    assert_eq!(forced.display_id, display_id);
    assert_eq!((forced.width, forced.height), (1280, 720));
    validate_avcc_payload(&forced.data, true).expect("forced live IDR must be valid 4-byte AVCC");
    let forced_avcc = forced
        .codec_config
        .as_deref()
        .expect("forced live IDR must carry ISO avcC");
    let forced_sps = parse_avcc_sps_info(forced_avcc).expect("valid forced live IDR avcC/SPS");
    eprintln!(
        "[macOS live SC->VT] forced IDR SPS: {forced_sps:?} (constraint_flags=0x{:02x}), prev_pts={}, forced_pts={}, bytes={}",
        forced_sps.constraint_flags,
        prev_pts,
        forced.pts_us,
        forced.data.len()
    );
    assert_eq!(
        (forced_sps.coded_width, forced_sps.coded_height),
        (1280, 720)
    );
    assert_eq!(
        forced_sps.profile_idc, 0x64,
        "expected High profile (0x64), got 0x{:02x}",
        forced_sps.profile_idc
    );

    session.stop();
}

#[test]
#[ignore = "high-resolution macOS SCStream->VT benchmark; run with --release -- --exact --include-ignored --nocapture"]
fn macos_high_res_hw_encode_benchmark() {
    let mut capturer = MacosScreenCapturer::new().expect("create MacosScreenCapturer");
    let displays = capturer.list_displays().expect("list macOS displays");
    let primary = displays
        .iter()
        .find(|d| d.is_primary)
        .unwrap_or(&displays[0]);
    eprintln!("[macOS bench] primary display: {primary:?}");

    // 1. Synthetic VideoToolbox encode at 1280x832, 2560x1664, 3840x2160.
    for &(w, h, fps) in &[(1280u16, 832u16, 60u32), (2560, 1664, 60), (3840, 2160, 60)] {
        let t0 = Instant::now();
        let frames = encode_synthetic_smoke(w, h, fps, 0x64).expect("synthetic VT encode");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let avg_enc = frames.iter().map(|f| f64::from(f.encode_ms)).sum::<f64>()
            / frames.len().max(1) as f64;
        let sps = frames
            .first()
            .and_then(|f| f.codec_config.as_deref())
            .and_then(|c| parse_avcc_sps_info(c).ok());
        let sizes_kb: Vec<f64> = frames.iter().map(|f| f.data.len() as f64 / 1024.0).collect();
        eprintln!(
            "[macOS synthetic {w}x{h}@{fps}] frames={} total={elapsed_ms:.1}ms avg_encode={avg_enc:.2}ms sizes_kb={sizes_kb:.1?} sps={sps:?}",
            frames.len()
        );
    }

    // 2. Live SCStream -> VideoToolbox at Native 2560x1664@60 for 2 seconds.
    let w = ((primary.width_px as u16) & !1).max(16);
    let h = ((primary.height_px as u16) & !1).max(16);
    let config = HwVideoConfig {
        display_id: primary.id,
        width: w,
        height: h,
        target_fps: 60,
        bitrate_bps: 30_000_000,
        target_profile: AvcProfileSpec {
            profile_idc: 0x64,
            constraint_flags: 0x00,
            max_level_idc: 52,
        },
        codec: VideoCodecKind::H264,
    };
    let mut session = create_hw_video_encoder(config).expect("live macOS native SC->VT");
    let t0 = Instant::now();
    let mut count = 0u32;
    let mut idrs = 0u32;
    let mut discont = 0u32;
    let mut sum_cap = 0.0f64;
    let mut sum_enc = 0.0f64;
    let mut sum_bytes = 0usize;
    let mut first_sps = None;
    while t0.elapsed() < Duration::from_secs(2) {
        if let Some(frame) = session
            .recv_frame(Duration::from_millis(50))
            .expect("recv_frame")
        {
            if first_sps.is_none() {
                first_sps = frame
                    .codec_config
                    .as_deref()
                    .and_then(|c| parse_avcc_sps_info(c).ok());
            }
            count += 1;
            if frame.is_keyframe {
                idrs += 1;
            }
            if frame.discontinuity {
                discont += 1;
            }
            sum_cap += f64::from(frame.capture_ms);
            sum_enc += f64::from(frame.encode_ms);
            sum_bytes += frame.data.len();
        }
    }
    let elapsed_s = t0.elapsed().as_secs_f64();
    eprintln!(
        "[macOS live {w}x{h}@60] frames={count} ({:.1} fps) idrs={idrs} discont={discont} avg_cap={:.2}ms avg_enc={:.2}ms avg_kb={:.1} sps={first_sps:?}",
        f64::from(count) / elapsed_s,
        sum_cap / f64::from(count.max(1)),
        sum_enc / f64::from(count.max(1)),
        sum_bytes as f64 / f64::from(count.max(1)) / 1024.0,
    );
    session.stop();
}
