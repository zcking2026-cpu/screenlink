#![cfg(target_os = "windows")]

use std::time::{Duration, Instant};

use sl_capture::hw_windows::{
    classify_dxgi_error, create_d3d11_video_device, ComMfGuard, MfH264Encoder, SlotLeasePool,
    SubmitOutcome, NV12_POOL_SLOTS,
};
use sl_capture::platform_windows::WindowsScreenCapturer;
use sl_capture::{
    parse_avcc_sps_info, probe_supported_hw_codecs, profile_matches_accepted,
    validate_avcc_payload, HwEncodedFrame, HwVideoConfig, HwVideoError, ScreenCapturer,
};
use sl_protocol::{AvcProfileSpec, VideoCodecKind};
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_SESSION_DISCONNECTED,
};

#[test]
fn windows_probe_detects_hardware_h264_encoder() {
    let codecs = probe_supported_hw_codecs();
    eprintln!("[probe_supported_hw_codecs] detected: {codecs:?}");
    assert!(
        codecs.contains(&VideoCodecKind::H264),
        "expected hardware H.264 MFT on Windows GPU host, got {codecs:?}"
    );
}

#[test]
fn windows_live_mf_h264_mft_encodes_avcc_retained_idr_and_fires_tracked_release() {
    // Declared first so ComMfGuard drops LAST (after encoder & D3D11 objects).
    let _com_mf = ComMfGuard::init().expect("COM + Media Foundation init");

    let (device, context) = create_d3d11_video_device().expect("create D3D11 video device");
    let target_profile = AvcProfileSpec {
        profile_idc: 0x64, // High
        constraint_flags: 0x00,
        max_level_idc: 51,
    };
    let config = HwVideoConfig {
        display_id: 0,
        width: 1280,
        height: 720,
        target_fps: 60,
        bitrate_bps: 8_000_000,
        target_profile,
        codec: VideoCodecKind::H264,
    };

    let mut encoder = MfH264Encoder::new(device, context, config).expect("init HW H.264 MFT");
    eprintln!(
        "[live MFT] name='{}', async={}",
        encoder.mft_name(),
        encoder.is_async_mft()
    );

    let mut emitted: Vec<HwEncodedFrame> = Vec::new();
    let frame_step_us = 1_000_000u64 / 60;

    // Submit 14 synthetic GPU BGRA frames (frames 0..10 at 1280x720, frames 10..14 at 1920x1080
    // to exercise GPU VideoProcessor resize + BGRA->NV12 conversion simultaneously).
    for i in 0u32..14 {
        let (src_w, src_h) = if i < 10 { (1280, 720) } else { (1920, 1080) };
        let tex = encoder
            .create_synthetic_bgra_texture(src_w, src_h, i)
            .expect("create synthetic BGRA texture");
        let pts_us = u64::from(i) * frame_step_us;

        let mut submitted = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !submitted && Instant::now() < deadline {
            let (outcome, mut frames) = encoder
                .submit_bgra_texture(&tex, pts_us, 0.25)
                .expect("submit BGRA texture");
            emitted.append(&mut frames);
            match outcome {
                SubmitOutcome::Submitted => submitted = true,
                SubmitOutcome::SkippedPoolExhausted | SubmitOutcome::SkippedBackpressure => {
                    let mut more = encoder
                        .poll_outputs(Duration::from_millis(5))
                        .expect("poll outputs");
                    emitted.append(&mut more);
                }
                SubmitOutcome::NoRetainedFrame => unreachable!(),
            }
        }
        assert!(submitted, "frame {i} should submit within 2s");

        if i == 6 {
            encoder
                .update_bitrate(12_000_000)
                .expect("dynamic bitrate update");
        }
    }

    // Wait briefly so pipeline frames emit before forcing a static retained-NV12 IDR.
    let settle_deadline = Instant::now() + Duration::from_millis(500);
    while emitted.len() < 10 && Instant::now() < settle_deadline {
        let mut more = encoder
            .poll_outputs(Duration::from_millis(10))
            .expect("poll outputs");
        emitted.append(&mut more);
    }

    assert!(
        encoder.has_retained_frame(),
        "retained_nv12 should be populated after submitting frames"
    );

    let idrs_before_force = emitted.iter().filter(|f| f.is_keyframe).count();
    let forced_pts_us = 15 * frame_step_us;
    let mut forced_submitted = false;
    let force_deadline = Instant::now() + Duration::from_secs(2);
    while !forced_submitted && Instant::now() < force_deadline {
        let (outcome, mut frames) = encoder
            .submit_retained_keyframe(forced_pts_us)
            .expect("submit retained keyframe");
        emitted.append(&mut frames);
        if outcome == SubmitOutcome::Submitted {
            forced_submitted = true;
        } else {
            let mut more = encoder
                .poll_outputs(Duration::from_millis(5))
                .expect("poll outputs");
            emitted.append(&mut more);
        }
    }
    assert!(
        forced_submitted,
        "retained_nv12 forced keyframe should submit cleanly"
    );

    // Drain remaining frames from the hardware MFT.
    let mut drained = encoder
        .drain(Duration::from_secs(2))
        .expect("drain hardware MFT");
    emitted.append(&mut drained);

    // Wait briefly for MF async work-queue tracked callbacks to settle if still finishing.
    let cb_deadline = Instant::now() + Duration::from_millis(500);
    while encoder.pool().tracked_release_count() == 0 && Instant::now() < cb_deadline {
        std::thread::sleep(Duration::from_millis(2));
    }

    let tracked_releases = encoder.pool().tracked_release_count();
    let sync_fallbacks = encoder.pool().sync_fallback_release_count();
    let idr_count = emitted.iter().filter(|f| f.is_keyframe).count();
    eprintln!(
        "[live MFT] emitted={}, idrs={} (before_force={}), tracked_releases={}, sync_fallbacks={}, tracked_supported={}",
        emitted.len(),
        idr_count,
        idrs_before_force,
        tracked_releases,
        sync_fallbacks,
        encoder.tracked_samples_supported()
    );

    assert!(
        emitted.len() >= 12,
        "expected >= 12 emitted frames from live HW MFT, got {}",
        emitted.len()
    );

    // Verify first emitted frame is an IDR with valid ISO avcC matching 1280x720 + High profile.
    let first = &emitted[0];
    assert!(first.is_keyframe, "first emitted frame must be IDR");
    let avcc = first
        .codec_config
        .as_deref()
        .expect("first IDR must include ISO avcC record");
    let sps = parse_avcc_sps_info(avcc).expect("parse real hardware encoder SPS RBSP");
    eprintln!("[live MFT] parsed SPS: {sps:?}");
    assert_eq!((sps.coded_width, sps.coded_height), (1280, 720));
    assert!(
        profile_matches_accepted(&sps, &[target_profile]),
        "hardware encoder SPS {sps:?} did not match requested profile {target_profile:?}"
    );

    // Verify every single emitted frame is valid 4-byte length-prefixed AVCC.
    for (idx, frame) in emitted.iter().enumerate() {
        assert_eq!((frame.width, frame.height), (1280, 720));
        validate_avcc_payload(&frame.data, frame.is_keyframe).unwrap_or_else(|err| {
            panic!(
                "frame {idx} (keyframe={}) failed AVCC validation: {err}",
                frame.is_keyframe
            )
        });
        if frame.is_keyframe {
            let cfg = frame
                .codec_config
                .as_deref()
                .expect("every IDR must attach avcC");
            let kf_sps = parse_avcc_sps_info(cfg).expect("valid IDR avcC");
            assert_eq!((kf_sps.coded_width, kf_sps.coded_height), (1280, 720));
        }
    }

    // Verify the retained_nv12 forced keyframe produced an additional IDR.
    assert!(
        idr_count > idrs_before_force,
        "expected forced retained_nv12 keyframe to emit an additional IDR (total={idr_count}, before={idrs_before_force})"
    );

    // Verify IMFTrackedSample::SetAllocator + SlotReleaseCallback actually fired on live NVENC!
    assert!(
        encoder.tracked_samples_supported(),
        "expected IMFTrackedSample::SetAllocator to succeed on live Windows MF"
    );
    assert!(
        tracked_releases > 0,
        "expected SlotReleaseCallback::Invoke to fire on live HW MFT (tracked_releases={tracked_releases})"
    );

    // Dropping the encoder must release any final MFT-held tracked sample so all 6 slots return.
    let pool = encoder.pool().clone();
    drop(encoder);
    let final_deadline = Instant::now() + Duration::from_secs(1);
    while pool.available_count() < NV12_POOL_SLOTS && Instant::now() < final_deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    eprintln!(
        "[live MFT] post-drop available_slots={}/{}, total_tracked_releases={}",
        pool.available_count(),
        NV12_POOL_SLOTS,
        pool.tracked_release_count()
    );
    assert_eq!(
        pool.available_count(),
        NV12_POOL_SLOTS,
        "all 6 GPU pool slots must return once encoder shuts down"
    );
}

#[test]
fn windows_slot_lease_pool_exhaustion_skips_without_overwriting_and_recovers() {
    // 1. Pure SlotLeasePool state-machine invariant check.
    let pool = SlotLeasePool::new(NV12_POOL_SLOTS);
    assert_eq!(pool.capacity(), 6);
    assert_eq!(pool.available_count(), 6);
    let mut leased = Vec::new();
    for _ in 0..NV12_POOL_SLOTS {
        leased.push(pool.try_lease().expect("slot available"));
    }
    assert_eq!(pool.available_count(), 0);
    assert_eq!(pool.leased_count(), 6);
    assert_eq!(pool.try_lease(), None);
    assert_eq!(pool.skipped_frame_count(), 1);
    drop(leased);

    // 2. Live MfH264Encoder pool exhaustion holding 6 real tracked IMFSamples.
    let _com_mf = ComMfGuard::init().expect("COM + Media Foundation init");
    let (device, context) = create_d3d11_video_device().expect("create D3D11 video device");
    let target_profile = AvcProfileSpec {
        profile_idc: 0x64,
        constraint_flags: 0x00,
        max_level_idc: 51,
    };
    let config = HwVideoConfig {
        display_id: 0,
        width: 640,
        height: 360,
        target_fps: 60,
        bitrate_bps: 4_000_000,
        target_profile,
        codec: VideoCodecKind::H264,
    };

    let mut encoder = MfH264Encoder::new(device, context, config).expect("init HW H.264 MFT");

    // Submit 1 frame first so `retained_nv12` is populated. Note that hardware MFTs like NVENC
    // may retain a COM reference to the most recent input IMFSample until the next input or
    // shutdown, which is precisely why SlotLeasePool tracks per-slot leases via IMFTrackedSample.
    let tex0 = encoder
        .create_synthetic_bgra_texture(640, 360, 0)
        .expect("create synthetic BGRA texture 0");
    let mut initial_frames = Vec::new();
    let init_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let (outcome, mut frames) = encoder
            .submit_bgra_texture(&tex0, 0, 0.1)
            .expect("initial submit");
        initial_frames.append(&mut frames);
        if outcome == SubmitOutcome::Submitted {
            break;
        }
        assert!(Instant::now() < init_deadline, "initial frame timed out");
        std::thread::sleep(Duration::from_millis(2));
    }

    // Wait for the initial frame output to drain.
    let drain_deadline = Instant::now() + Duration::from_millis(500);
    while initial_frames.is_empty() && Instant::now() < drain_deadline {
        let mut more = encoder
            .poll_outputs(Duration::from_millis(10))
            .expect("poll outputs");
        initial_frames.append(&mut more);
    }

    let retained_hash_before = encoder
        .retained_nv12_luma_checksum_for_test()
        .expect("checksum retained_nv12 after frame 0");

    let mft_held_slots = encoder.pool().leased_count();
    let available_before_exhaust = encoder.pool().available_count();
    assert!(
        available_before_exhaust > 0,
        "expected free pool slots remaining after 1 frame (mft_held={mft_held_slots})"
    );

    // Hold all remaining free slots using real tracked IMFSamples so all 6 slots are leased.
    let tracked_before = encoder.pool().tracked_release_count();
    let mut held_samples = Vec::new();
    while let Some((slot, sample)) = encoder
        .lease_tracked_sample_for_test()
        .expect("create tracked test sample")
    {
        held_samples.push((slot, sample));
    }
    let held_count = held_samples.len();
    assert_eq!(held_count, available_before_exhaust);
    assert_eq!(encoder.pool().available_count(), 0);
    assert_eq!(encoder.pool().leased_count(), NV12_POOL_SLOTS);
    assert!(
        encoder
            .lease_tracked_sample_for_test()
            .expect("extra lease query")
            .is_none(),
        "extra lease must return None when all 6 slots are leased"
    );

    // Submitting a distinct new BGRA frame while all 6 pool slots are leased MUST skip MFT
    // submission cleanly, while still refreshing the dedicated `retained_nv12` surface!
    let tex1 = encoder
        .create_synthetic_bgra_texture(640, 360, 42)
        .expect("create distinct synthetic BGRA texture 42");
    let skipped_before = encoder.pool().skipped_frame_count();
    let (bgra_outcome, _) = encoder
        .submit_bgra_texture(&tex1, 16_666, 0.1)
        .expect("exhausted BGRA submit");
    assert_eq!(bgra_outcome, SubmitOutcome::SkippedPoolExhausted);

    let retained_hash_after = encoder
        .retained_nv12_luma_checksum_for_test()
        .expect("checksum retained_nv12 after skipped frame 42");
    assert_ne!(
        retained_hash_after, retained_hash_before,
        "retained_nv12 must refresh from the latest BGRA frame even while all 6 pool slots are leased"
    );

    let (retained_outcome, _) = encoder
        .submit_retained_keyframe(33_333)
        .expect("exhausted retained submit");
    assert_eq!(retained_outcome, SubmitOutcome::SkippedPoolExhausted);
    assert!(
        encoder.pool().skipped_frame_count() >= skipped_before + 2,
        "pool skipped counter should track both exhausted attempts"
    );
    assert_eq!(
        encoder.pool().available_count(),
        0,
        "no in-flight slot may be recycled while held samples remain alive"
    );

    // Release all held tracked IMFSamples -> SlotReleaseCallback::Invoke fires for every slot.
    drop(held_samples);

    let release_deadline = Instant::now() + Duration::from_secs(1);
    while encoder.pool().available_count() < held_count && Instant::now() < release_deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(encoder.pool().available_count() >= held_count);
    assert!(
        encoder.pool().tracked_release_count() >= tracked_before + held_count as u64,
        "dropping all {held_count} tracked IMFSamples must invoke SlotReleaseCallback for each"
    );

    // WITHOUT submitting another BGRA frame, invoke the retained-frame forced IDR path and verify
    // the encoder emits a valid IDR directly from the updated `retained_nv12`.
    let retained_idr_pts_us = 50_000u64;
    let mut retained_idr_frames = Vec::new();
    let mut retained_idr_submitted = false;
    let retained_submit_deadline = Instant::now() + Duration::from_secs(2);
    while !retained_idr_submitted && Instant::now() < retained_submit_deadline {
        let (outcome, mut frames) = encoder
            .submit_retained_keyframe(retained_idr_pts_us)
            .expect("post-exhaustion retained forced IDR submit");
        retained_idr_frames.append(&mut frames);
        if outcome == SubmitOutcome::Submitted {
            retained_idr_submitted = true;
        } else {
            let mut more = encoder
                .poll_outputs(Duration::from_millis(5))
                .expect("poll outputs while waiting to submit retained IDR");
            retained_idr_frames.append(&mut more);
        }
    }
    assert!(
        retained_idr_submitted,
        "retained-frame forced IDR should submit cleanly once pool slots return"
    );

    let retained_poll_deadline = Instant::now() + Duration::from_secs(2);
    while !retained_idr_frames.iter().any(|f| f.is_keyframe)
        && Instant::now() < retained_poll_deadline
    {
        let mut more = encoder
            .poll_outputs(Duration::from_millis(10))
            .expect("poll outputs for retained forced IDR");
        retained_idr_frames.append(&mut more);
    }
    let forced_idr = retained_idr_frames
        .iter()
        .find(|f| f.is_keyframe)
        .expect("expected valid IDR from updated retained_nv12 without another BGRA submission");
    assert_eq!((forced_idr.width, forced_idr.height), (640, 360));
    validate_avcc_payload(&forced_idr.data, true)
        .expect("retained forced IDR must be valid 4-byte AVCC");
    let forced_sps = parse_avcc_sps_info(
        forced_idr
            .codec_config
            .as_deref()
            .expect("retained forced IDR must attach ISO avcC"),
    )
    .expect("valid retained forced IDR SPS");
    assert_eq!((forced_sps.coded_width, forced_sps.coded_height), (640, 360));
    assert!(
        profile_matches_accepted(&forced_sps, &[target_profile]),
        "retained forced IDR SPS {forced_sps:?} did not match requested profile {target_profile:?}"
    );

    // Subsequent submissions succeed cleanly and produce valid AVCC frames.
    let mut recovered_frames = Vec::new();
    for idx in 4u32..10 {
        let tex = encoder
            .create_synthetic_bgra_texture(640, 360, idx)
            .expect("create post-recovery BGRA texture");
        let (outcome, mut frames) = encoder
            .submit_bgra_texture(&tex, u64::from(idx) * 16_666, 0.1)
            .expect("post-recovery submit");
        assert_eq!(outcome, SubmitOutcome::Submitted);
        recovered_frames.append(&mut frames);
    }
    let mut drained = encoder
        .drain(Duration::from_secs(2))
        .expect("post-recovery drain");
    recovered_frames.append(&mut drained);

    assert!(
        !recovered_frames.is_empty(),
        "encoder must emit valid frames after pool slots are returned"
    );
    for frame in &recovered_frames {
        validate_avcc_payload(&frame.data, frame.is_keyframe)
            .expect("post-recovery frame must be valid AVCC");
    }

    // Confirm all 6 slots return cleanly once encoder shuts down.
    let enc_pool = encoder.pool().clone();
    drop(encoder);
    let drop_deadline = Instant::now() + Duration::from_secs(1);
    while enc_pool.available_count() < NV12_POOL_SLOTS && Instant::now() < drop_deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(enc_pool.available_count(), NV12_POOL_SLOTS);
}

#[test]
fn windows_dxgi_error_classification_matches_secure_desktop_contract() {
    // When secure desktop IS active: E_ACCESSDENIED and DXGI_ERROR_ACCESS_LOST -> SecureDesktopPaused.
    assert_eq!(
        classify_dxgi_error(E_ACCESSDENIED, true),
        HwVideoError::SecureDesktopPaused
    );
    assert_eq!(
        classify_dxgi_error(DXGI_ERROR_ACCESS_LOST, true),
        HwVideoError::SecureDesktopPaused
    );

    // When secure desktop is NOT active: BOTH E_ACCESSDENIED and DXGI_ERROR_ACCESS_LOST
    // (plus device/session loss) -> DisplayChanged.
    assert_eq!(
        classify_dxgi_error(E_ACCESSDENIED, false),
        HwVideoError::DisplayChanged
    );
    assert_eq!(
        classify_dxgi_error(DXGI_ERROR_ACCESS_LOST, false),
        HwVideoError::DisplayChanged
    );
    assert_eq!(
        classify_dxgi_error(DXGI_ERROR_DEVICE_REMOVED, false),
        HwVideoError::DisplayChanged
    );
    assert_eq!(
        classify_dxgi_error(DXGI_ERROR_DEVICE_RESET, false),
        HwVideoError::DisplayChanged
    );
    assert_eq!(
        classify_dxgi_error(DXGI_ERROR_SESSION_DISCONNECTED, false),
        HwVideoError::DisplayChanged
    );

    // WindowsScreenCapturer::release_capture_resources() drops DXGI resources cleanly.
    if let Ok(mut capturer) = WindowsScreenCapturer::new() {
        capturer.release_capture_resources();
    }
}

#[test]
#[ignore = "high-resolution GPU throughput benchmark; run with --release -- --exact --include-ignored --nocapture"]
fn windows_high_res_hw_encode_benchmark() {
    // First measure raw Windows std::thread::sleep quantization so we know timer granularity.
    let mut sleep_samples_ms = Vec::new();
    for _ in 0..10 {
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_micros(500));
        sleep_samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let avg_sleep_ms = sleep_samples_ms.iter().sum::<f64>() / sleep_samples_ms.len() as f64;
    eprintln!(
        "[bench] thread::sleep(500us) actual avg={avg_sleep_ms:.2}ms samples={sleep_samples_ms:.2?}"
    );

    let _com_mf = ComMfGuard::init().expect("COM + MF init");
    let cases: &[(u16, u16, u32, u32, u8)] = &[
        (1920, 1080, 120, 25_000_000, 52),
        (2560, 1440, 120, 38_000_000, 52),
        (2560, 1440, 165, 45_000_000, 60),
        (3840, 2160, 60, 45_000_000, 52),
    ];

    for &(w, h, fps, bitrate_bps, max_level) in cases {
        let (device, context) = create_d3d11_video_device().expect("D3D11 video device");
        let config = HwVideoConfig {
            display_id: 0,
            width: w,
            height: h,
            target_fps: fps,
            bitrate_bps,
            target_profile: AvcProfileSpec {
                profile_idc: 0x64,
                constraint_flags: 0x00,
                max_level_idc: max_level,
            },
            codec: VideoCodecKind::H264,
        };

        let init_t0 = Instant::now();
        let mut encoder = match MfH264Encoder::new(device, context, config) {
            Ok(enc) => enc,
            Err(err) => {
                eprintln!("[bench {w}x{h}@{fps}] INIT FAILED: {err}");
                continue;
            }
        };
        let init_ms = init_t0.elapsed().as_secs_f64() * 1000.0;

        // Pre-create 4 synthetic BGRA textures to avoid measuring CPU texture generation.
        let mut textures = Vec::with_capacity(4);
        for i in 0..4u32 {
            textures.push(
                encoder
                    .create_synthetic_bgra_texture(u32::from(w), u32::from(h), i)
                    .expect("synthetic bgra"),
            );
        }

        let total_frames = 120u32;
        let step_us = 1_000_000u64 / u64::from(fps);
        let mut emitted = Vec::with_capacity(total_frames as usize);
        let mut submit_sum_ms = 0.0f64;
        let mut skips_pool = 0u32;
        let mut skips_bp = 0u32;

        let bench_t0 = Instant::now();
        for i in 0..total_frames {
            let tex = &textures[(i % 4) as usize];
            let pts_us = u64::from(i) * step_us;
            loop {
                let s0 = Instant::now();
                let (outcome, mut frames) = encoder
                    .submit_bgra_texture(tex, pts_us, 0.0)
                    .expect("submit");
                submit_sum_ms += s0.elapsed().as_secs_f64() * 1000.0;
                emitted.append(&mut frames);
                match outcome {
                    SubmitOutcome::Submitted => break,
                    SubmitOutcome::SkippedPoolExhausted => {
                        skips_pool += 1;
                        let mut more = encoder.poll_outputs(Duration::from_millis(1)).expect("poll");
                        emitted.append(&mut more);
                    }
                    SubmitOutcome::SkippedBackpressure => {
                        skips_bp += 1;
                        let mut more = encoder.poll_outputs(Duration::from_millis(1)).expect("poll");
                        emitted.append(&mut more);
                    }
                    SubmitOutcome::NoRetainedFrame => unreachable!(),
                }
            }
        }
        let mut drained = encoder.drain(Duration::from_secs(2)).expect("drain");
        emitted.append(&mut drained);
        let elapsed_s = bench_t0.elapsed().as_secs_f64();

        let actual_fps = emitted.len() as f64 / elapsed_s.max(0.0001);
        let avg_submit_ms = submit_sum_ms / f64::from(total_frames);
        let avg_enc_ms = emitted.iter().map(|f| f64::from(f.encode_ms)).sum::<f64>()
            / emitted.len().max(1) as f64;
        let idr_bytes: Vec<usize> = emitted
            .iter()
            .filter(|f| f.is_keyframe)
            .map(|f| f.data.len())
            .collect();
        let p_bytes: Vec<usize> = emitted
            .iter()
            .filter(|f| !f.is_keyframe)
            .map(|f| f.data.len())
            .collect();
        let avg_p_kb = if p_bytes.is_empty() {
            0.0
        } else {
            p_bytes.iter().sum::<usize>() as f64 / p_bytes.len() as f64 / 1024.0
        };
        let first_sps = emitted
            .first()
            .and_then(|f| f.codec_config.as_deref())
            .and_then(|cfg| parse_avcc_sps_info(cfg).ok());

        eprintln!(
            "[bench {w}x{h}@{fps} {}Mbps] init={init_ms:.1}ms emitted={} elapsed={:.3}s => {:.1} fps | avg_submit={avg_submit_ms:.2}ms avg_encode={avg_enc_ms:.2}ms | skips(pool={skips_pool},bp={skips_bp}) | idr_kb={:.1?} avg_p_kb={avg_p_kb:.1} | sps={first_sps:?}",
            bitrate_bps / 1_000_000,
            emitted.len(),
            elapsed_s,
            actual_fps,
            idr_bytes.iter().map(|b| *b as f64 / 1024.0).collect::<Vec<_>>(),
        );
    }
}
