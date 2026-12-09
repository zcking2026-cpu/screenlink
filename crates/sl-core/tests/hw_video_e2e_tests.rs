use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use sl_capture::{
    build_synthetic_avcc, build_synthetic_avcc_frame, parse_avcc_sps_info, CaptureError,
    CapturedFrame, CursorCapturer, CursorSprite, HwVideoConfig, HwVideoError, MockCapturer,
    MockCursorCapturer, MockHwAction, MockHwVideoEncoder, MockHwVideoHandle, ScreenCapturer,
};
use sl_clipboard::MockClipboard;
use sl_core::{
    ControllerConfig, ControllerSession, ControllerSessionState, CoreEvent, HostBackends,
    HostService, HostServiceConfig, HwVideoFactory, SystemClock,
};
use sl_identity::{
    DeviceIdentity, HostSelection, KnownHostRecord, KnownHostStore, TrustedPeerRecord,
    TrustedPeerStore,
};
use sl_input::{map_normalized_to_target_coords, MockInjector, VirtualDesktopBounds};
use sl_protocol::{
    decode_slhv_packet, read_framed_async, write_framed_async, AuthDecision, AuthHello,
    AvcProfileSpec, CaptureStatus, ControlMessage, DisplayInfo, DownloadKind, HostCapabilities,
    HostInfo, HwVideoModeCap, HwVideoPacket, OsKind, QualityMode, ResolutionPreset,
    SessionCloseReason, StreamKind, TargetFps, TileEncoding, VideoCodecKind, VideoFramePacket,
    VideoPipelineKind, VideoTile, MAX_CODEC_CONFIG_BYTES, MAX_CONTROL_FRAME_BYTES,
    MAX_HW_VIDEO_PAYLOAD_BYTES, MAX_HW_VIDEO_WIRE_BYTES, MAX_VIDEO_FRAME_BYTES, PROTOCOL_VERSION,
    SLHV_FLAG_GENERATION_CHANGED, SLHV_FLAG_KEYFRAME,
};
use sl_transfer::AllowedRootsPolicy;
use sl_transport::{QuicTransport, QuicTransportConfig};
use tempfile::tempdir;
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// Shared Mock Wrappers & Test Helpers
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct ObservableCapturer {
    inner: Arc<Mutex<MockCapturer>>,
    release_count: Arc<AtomicUsize>,
    recreate_count: Arc<AtomicUsize>,
}

impl ObservableCapturer {
    fn new(displays: Vec<DisplayInfo>) -> Self {
        let mock = MockCapturer::new(displays);
        let release_count = mock.release_counter();
        let recreate_count = mock.recreate_counter();
        Self {
            inner: Arc::new(Mutex::new(mock)),
            release_count,
            recreate_count,
        }
    }

    fn release_count(&self) -> usize {
        self.release_count.load(Ordering::SeqCst)
    }

    fn recreate_count(&self) -> usize {
        self.recreate_count.load(Ordering::SeqCst)
    }

    fn set_displays(&self, displays: Vec<DisplayInfo>) {
        self.inner.lock().unwrap().set_displays(displays);
    }
}

impl ScreenCapturer for ObservableCapturer {
    fn list_displays(&mut self) -> Result<Vec<DisplayInfo>, CaptureError> {
        self.inner.lock().unwrap().list_displays()
    }

    fn capture_frame(
        &mut self,
        display_id: u32,
        preset: ResolutionPreset,
        controller_max_texture_size: u32,
    ) -> Result<CapturedFrame, CaptureError> {
        self.inner.lock().unwrap().capture_frame(
            display_id,
            preset,
            controller_max_texture_size,
        )
    }

    fn recreate(&mut self) -> Result<(), CaptureError> {
        self.inner.lock().unwrap().recreate()
    }

    fn release_capture_resources(&mut self) {
        self.inner.lock().unwrap().release_capture_resources();
    }
}

fn loopback_transport(
    identity: &DeviceIdentity,
    shared_link_rate_limit_bps: Option<u64>,
) -> QuicTransport {
    QuicTransport::bind(
        QuicTransportConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            shared_link_rate_limit_bps,
        },
        identity,
    )
    .expect("bind loopback transport")
}

fn high_refresh_display() -> DisplayInfo {
    DisplayInfo {
        id: 0,
        name: "DISPLAY1".to_string(),
        width_px: 2560,
        height_px: 1440,
        logical_width: 2560,
        logical_height: 1440,
        scale_factor: 1.0,
        x: 0,
        y: 0,
        is_primary: true,
        refresh_hz: Some(165),
    }
}

fn small_display_60() -> DisplayInfo {
    DisplayInfo {
        id: 0,
        name: "Primary".to_string(),
        width_px: 256,
        height_px: 192,
        logical_width: 256,
        logical_height: 192,
        scale_factor: 1.0,
        x: 0,
        y: 0,
        is_primary: true,
        refresh_hz: Some(60),
    }
}

fn standard_profiles() -> Vec<AvcProfileSpec> {
    vec![
        AvcProfileSpec {
            profile_idc: 0x64,
            constraint_flags: 0x00,
            max_level_idc: 0x33,
        },
        AvcProfileSpec {
            profile_idc: 0x4D,
            constraint_flags: 0x00,
            max_level_idc: 0x33,
        },
        AvcProfileSpec {
            profile_idc: 0x42,
            constraint_flags: 0xE0,
            max_level_idc: 0x33,
        },
    ]
}

fn standard_modes() -> Vec<HwVideoModeCap> {
    vec![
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
        HwVideoModeCap {
            max_width: 1920,
            max_height: 1080,
            max_fps: 165,
        },
    ]
}

async fn recv_event_matching<F, T>(
    rx: &mut mpsc::Receiver<CoreEvent>,
    timeout: Duration,
    mut pred: F,
) -> Option<T>
where
    F: FnMut(&CoreEvent) -> Option<T>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        match tokio::time::timeout(deadline - now, rx.recv()).await {
            Ok(Some(ev)) => {
                if let Some(found) = pred(&ev) {
                    return Some(found);
                }
            }
            _ => return None,
        }
    }
}

async fn wait_for_slhv(
    session: &ControllerSession,
    timeout: Duration,
) -> Option<(u32, u64, Vec<u8>)> {
    let notify = session.framebuffer_notify();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(pkt) = session.take_slhv_packet() {
            return Some(pkt);
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        let _ = tokio::time::timeout(deadline - now, notified).await;
    }
}

async fn wait_for_slhv_matching<F>(
    session: &ControllerSession,
    timeout: Duration,
    mut pred: F,
) -> Option<(u32, u64, Vec<u8>)>
where
    F: FnMut(u32, u64, &[u8]) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        let (gen, seq, bytes) = wait_for_slhv(session, deadline - now).await?;
        if pred(gen, seq, &bytes) {
            return Some((gen, seq, bytes));
        }
    }
}

async fn wait_for_slvf_generation(
    session: &ControllerSession,
    min_gen: u32,
    timeout: Duration,
) -> Option<Vec<u8>> {
    let notify = session.framebuffer_notify();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(pkt) = session.take_slvf_packet() {
            if pkt.len() >= 20 {
                let gen = u32::from_le_bytes(pkt[16..20].try_into().unwrap());
                if gen >= min_gen {
                    return Some(pkt);
                }
            }
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        let _ = tokio::time::timeout(deadline - now, notified).await;
    }
}

#[derive(Clone)]
struct ObservableCursorCapturer {
    inner: Arc<Mutex<MockCursorCapturer>>,
}

impl ObservableCursorCapturer {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(MockCursorCapturer::new())),
        }
    }

    fn push_shape(
        &self,
        visible: bool,
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        rgba: Vec<u8>,
    ) {
        self.inner
            .lock()
            .unwrap()
            .push_shape(visible, width, height, hotspot_x, hotspot_y, rgba);
    }
}

impl CursorCapturer for ObservableCursorCapturer {
    fn poll_cursor(&mut self) -> Option<CursorSprite> {
        self.inner.lock().unwrap().poll_cursor()
    }
}

struct TestRig {
    _host_dir: tempfile::TempDir,
    _ctrl_dir: tempfile::TempDir,
    host_dir_path: std::path::PathBuf,
    ctrl_dir_path: std::path::PathBuf,
    host: HostService,
    session: Arc<ControllerSession>,
    ctrl_ev_rx: mpsc::Receiver<CoreEvent>,
    capturer: ObservableCapturer,
    cursor_capturer: ObservableCursorCapturer,
    injector: Arc<Mutex<MockInjector>>,
}

async fn start_hw_test_rig(
    displays: Vec<DisplayInfo>,
    initial_fps: TargetFps,
    shared_link_rate_limit_bps: Option<u64>,
    hw_candidate_timeout: Option<Duration>,
    hw_factory: HwVideoFactory,
) -> TestRig {
    let host_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();
    let host_dir_path = host_dir.path().to_path_buf();
    let ctrl_dir_path = ctrl_dir.path().to_path_buf();

    let host_id = DeviceIdentity::load_or_generate(host_dir.path()).unwrap();
    let ctrl_id = DeviceIdentity::load_or_generate(ctrl_dir.path()).unwrap();

    let host_transport = loopback_transport(&host_id, shared_link_rate_limit_bps);
    let host_addr = host_transport.local_addr().unwrap();
    let ctrl_transport = loopback_transport(&ctrl_id, shared_link_rate_limit_bps);

    let mut trust = TrustedPeerStore::load(host_dir.path().join("trusted_peers.json")).unwrap();
    trust
        .trust(TrustedPeerRecord {
            device_id: ctrl_id.device_id.clone(),
            display_name: "Controller".into(),
            os_kind: OsKind::Windows,
            trusted_at_unix: 100,
            last_connected_at_unix: 100,
            last_ip: "127.0.0.1".into(),
        })
        .unwrap();

    let mut known_hosts = KnownHostStore::load(ctrl_dir.path().join("known_hosts.json")).unwrap();
    known_hosts
        .record_or_update(KnownHostRecord {
            host_device_id: host_id.device_id.clone(),
            display_name: "Host-HW".into(),
            last_ip: host_addr.ip().to_string(),
            quic_port: host_addr.port(),
            first_seen_at_unix: 100,
            last_connected_at_unix: 100,
        })
        .unwrap();

    let capturer = ObservableCapturer::new(displays);
    let cursor_capturer = ObservableCursorCapturer::new();
    let injector = Arc::new(Mutex::new(MockInjector::new()));
    let (host_ev_tx, _host_ev_rx) = mpsc::channel(64);
    let (ctrl_ev_tx, ctrl_ev_rx) = mpsc::channel(512);

    let host = HostService::start_with_backends(
        HostServiceConfig {
            identity: host_id,
            display_name: "Host-HW".into(),
            os_kind: OsKind::Windows,
            accepting_connections: true,
            initial_target_fps: initial_fps,
            initial_quality: QualityMode::Auto,
            initial_resolution: ResolutionPreset::Logical1x,
            initial_clipboard_enabled: false,
            hw_video_factory: Some(hw_factory),
            hw_supported_codecs_override: Some(vec![VideoCodecKind::H264]),
            hw_candidate_timeout,
        },
        HostBackends {
            transport: host_transport,
            trusted_store: trust,
            allowed_roots: AllowedRootsPolicy::new(
                vec![host_dir.path().to_path_buf()],
                host_dir.path().join("recv"),
            )
            .unwrap(),
            capturer: Box::new(capturer.clone()),
            cursor_capturer: Box::new(cursor_capturer.clone()),
            injector: Box::new(Arc::clone(&injector)),
            clipboard: Box::new(MockClipboard::new()),
            clock: Arc::new(SystemClock::new()),
        },
        host_ev_tx,
    )
    .await
    .unwrap();

    let session = ControllerSession::connect_with_backends(
        "sess-hw".into(),
        ctrl_transport,
        HostSelection {
            expected_device_id: None,
            discovery_prefix: None,
            addr: host_addr.to_string(),
        },
        Arc::new(Mutex::new(known_hosts)),
        Arc::new(SystemClock::new()),
        ControllerConfig {
            display_name: "Controller".into(),
            os_kind: OsKind::Windows,
            max_texture_size: 4096,
            clipboard_enabled: false,
            clipboard: Box::new(MockClipboard::new()),
            clipboard_poll_interval: Duration::from_millis(200),
        },
        ctrl_ev_tx,
    )
    .await
    .unwrap();
    assert_eq!(session.state(), ControllerSessionState::Active);

    TestRig {
        _host_dir: host_dir,
        _ctrl_dir: ctrl_dir,
        host_dir_path,
        ctrl_dir_path,
        host,
        session,
        ctrl_ev_rx,
        capturer,
        cursor_capturer,
        injector,
    }
}

// ===========================================================================
// Test 1: Tile -> HW Upgrade, Exclusive Release Ordering, 4K@60 vs 1440p@165
//         Mode Selection, End-to-End Credit Gating & Stale/Dup ACK Isolation
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_upgrade_exclusive_release_end_to_end_credit_and_stale_ack_isolation() {
    let created_configs: Arc<Mutex<Vec<HwVideoConfig>>> = Arc::new(Mutex::new(Vec::new()));
    let release_at_create = Arc::new(AtomicUsize::new(0));
    let release_counter_slot: Arc<Mutex<Option<Arc<AtomicUsize>>>> = Arc::new(Mutex::new(None));

    let cfg_log = Arc::clone(&created_configs);
    let rel_at_create = Arc::clone(&release_at_create);
    let rel_slot = Arc::clone(&release_counter_slot);
    let factory: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        if let Some(counter) = rel_slot.lock().unwrap().as_ref() {
            rel_at_create.store(counter.load(Ordering::SeqCst), Ordering::SeqCst);
        }
        cfg_log.lock().unwrap().push(cfg.clone());
        let (enc, _handle) = MockHwVideoEncoder::new(cfg);
        Ok(Box::new(enc))
    });

    let mut rig = start_hw_test_rig(
        vec![high_refresh_display()],
        TargetFps::MatchDisplay,
        None,
        Some(Duration::from_secs(3)),
        factory,
    )
    .await;
    *release_counter_slot.lock().unwrap() = Some(Arc::clone(&rig.capturer.release_count));

    // Verify Host advertised H.264 in composed HostCapabilities
    let caps = rig.session.capabilities().expect("host capabilities present");
    assert_eq!(caps.supported_hw_codecs, vec![VideoCodecKind::H264]);

    // Session starts safely on Tile generation 1
    let init_ev = recv_event_matching(&mut rig.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged {
            generation,
            active: VideoPipelineKind::Tile,
            ..
        } => Some(*generation),
        _ => None,
    })
    .await
    .expect("initial Tile VideoPipelineChanged must arrive");
    assert_eq!(init_ev, 1);
    assert_eq!(rig.session.active_pipeline_state().0, VideoPipelineKind::Tile);

    // Negotiate H.264 with BOTH 4K@60 and 1440p@165 -> 1440p@165 must NOT be capped by 4K@60!
    rig.session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            standard_profiles(),
            standard_modes(),
        )
        .await
        .unwrap();

    let (hw_gen, applied_fps, coded_w, coded_h) =
        recv_event_matching(&mut rig.ctrl_ev_rx, Duration::from_secs(3), |e| match e {
            CoreEvent::VideoPipelineChanged {
                generation,
                active: VideoPipelineKind::HwH264,
                applied_fps,
                coded_width,
                coded_height,
                ..
            } => Some((*generation, *applied_fps, *coded_width, *coded_height)),
            _ => None,
        })
        .await
        .expect("Host must announce HwH264 candidate generation");
    assert_eq!(hw_gen, 2);
    assert_eq!(applied_fps, 165, "1440p@165 must NOT be capped by 4K@60");
    assert_eq!((coded_w, coded_h), (2560, 1440));
        assert!(
            rig.capturer.release_count() >= 1,
            "capturer.release_capture_resources() must have been called"
        );
        assert!(
            release_at_create.load(Ordering::SeqCst) >= 1,
            "capturer.release_capture_resources() MUST run strictly BEFORE creating HwVideoEncoderSession"
        );

    // Candidate is NOT committed until first IDR is ACKed via on_hw_frame_acked!
    assert_eq!(
        rig.session.active_pipeline_state().0,
        VideoPipelineKind::Tile,
        "Controller must keep Tile committed until first HW IDR is decoded & ACKed"
    );

    // Receive SLHV IDR packet
    let (idr_gen, idr_seq, idr_bytes) = wait_for_slhv(&rig.session, Duration::from_secs(3))
        .await
        .expect("SLHV IDR packet must arrive");
    assert_eq!(idr_gen, hw_gen);
    assert_eq!(idr_seq, 1);
    let (hdr, cfg, payload) = decode_slhv_packet(&idr_bytes).expect("valid SLHV header");
    assert_ne!(hdr.flags & SLHV_FLAG_KEYFRAME, 0);
    assert_ne!(hdr.flags & SLHV_FLAG_GENERATION_CHANGED, 0);
    assert_eq!((hdr.width, hdr.height), (2560, 1440));
    let sps = parse_avcc_sps_info(cfg).expect("valid avcC SPS in SLHV IDR");
    assert_eq!((sps.coded_width, sps.coded_height), (2560, 1440));
    assert!(!payload.is_empty());

    // Drain any remaining unacked frames in the initial credit window WITHOUT calling on_hw_frame_acked,
    // and prove Host holds credit (bounded to <= 8 frames) even if stale-generation ACKs are injected!
    let mut unacked_seqs = vec![idr_seq];
    let drain_end = tokio::time::Instant::now() + Duration::from_millis(120);
    while tokio::time::Instant::now() < drain_end {
        if let Some((g, seq, _)) = wait_for_slhv(&rig.session, Duration::from_millis(25)).await {
            if g == hw_gen {
                unacked_seqs.push(seq);
            }
        }
    }
    let count_before_stale = unacked_seqs.len();
    assert!(
        count_before_stale <= 8,
        "Host HW credit window must bound unacked frames (got {count_before_stale})"
    );

    // Inject stale-generation ACK (gen 1) directly -> must NOT release gen 2 credit or promote gen 2!
    rig.session
        .send_raw_control_message(ControlMessage::VideoAck {
            generation: 1,
            frame_seq: u64::MAX,
        })
        .await
        .unwrap();
    rig.session.on_hw_frame_acked(1, 1).await.unwrap();
    assert!(
        wait_for_slhv(&rig.session, Duration::from_millis(80))
            .await
            .is_none(),
        "stale-generation VideoAck must NOT release current HW generation credits"
    );
    assert_eq!(rig.session.active_pipeline_state().0, VideoPipelineKind::Tile);

    // Now ACK the candidate IDR and drained frames -> promotes Controller to HwH264 & releases Host credit!
    for &seq in &unacked_seqs {
        rig.session.on_hw_frame_acked(hw_gen, seq).await.unwrap();
    }
    // Duplicate ACK on already-acked IDR must be cleanly ignored
    rig.session.on_hw_frame_acked(hw_gen, idr_seq).await.unwrap();

    let (active_pipe, active_fps, committed_gen, active_disp) =
        rig.session.active_pipeline_state();
    assert_eq!(active_pipe, VideoPipelineKind::HwH264);
    assert_eq!(active_fps, 165);
    assert_eq!(committed_gen, hw_gen);
    assert_eq!(active_disp, 0);

    // Steady-state HW frames must immediately resume flowing after credit release!
    let max_prev_seq = *unacked_seqs.last().unwrap();
    let (next_gen, next_seq, _) =
        wait_for_slhv_matching(&rig.session, Duration::from_secs(2), |g, s, _| {
            g == hw_gen && s > max_prev_seq
        })
        .await
        .expect("steady-state HW frames must resume after on_hw_frame_acked");
    assert_eq!(next_gen, hw_gen);
    assert!(next_seq > max_prev_seq);

    rig.session.close(SessionCloseReason::UserDisconnected).await;
    rig.host.shutdown().await;
}

// ===========================================================================
// Test 2: Candidate-Generation Timeout Fallback to Tile (Stalled & Unacked)
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_candidate_timeout_fallback_to_tile_when_stalled_or_unacked() {
    // --- Sub-case A: Stalled HW encoder producing zero frames ---
    let stalled_handle: Arc<Mutex<Option<MockHwVideoHandle>>> = Arc::new(Mutex::new(None));
    let handle_slot = Arc::clone(&stalled_handle);
    let stalled_factory: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        let (enc, handle) = MockHwVideoEncoder::new(cfg);
        handle.set_stalled(true);
        *handle_slot.lock().unwrap() = Some(handle);
        Ok(Box::new(enc))
    });

    let mut rig_a = start_hw_test_rig(
        vec![small_display_60()],
        TargetFps::Fps60,
        None,
        Some(Duration::from_millis(350)),
        stalled_factory,
    )
    .await;

    rig_a
        .session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            standard_profiles(),
            standard_modes(),
        )
        .await
        .unwrap();

    let hw_gen_a = recv_event_matching(&mut rig_a.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged {
            generation,
            active: VideoPipelineKind::HwH264,
            ..
        } => Some(*generation),
        _ => None,
    })
    .await
    .expect("candidate HwH264 announced");

    let (fallback_gen_a, reason_a) =
        recv_event_matching(&mut rig_a.ctrl_ev_rx, Duration::from_secs(3), |e| match e {
            CoreEvent::VideoPipelineChanged {
                generation,
                active: VideoPipelineKind::Tile,
                reason,
                ..
            } if *generation > hw_gen_a => Some((*generation, reason.clone())),
            _ => None,
        })
        .await
        .expect("stalled candidate must fall back to Tile after hw_candidate_timeout");

    assert!(fallback_gen_a > hw_gen_a);
    assert!(
        reason_a
            .as_deref()
            .is_some_and(|r| r.contains("timeout")),
        "expected timeout fallback reason, got {reason_a:?}"
    );
    assert!(
        stalled_handle
            .lock()
            .unwrap()
            .as_ref()
            .expect("handle created")
            .is_stopped(),
        "stalled HW encoder must be stopped cleanly on fallback"
    );
    assert!(
        rig_a.capturer.recreate_count() >= 1,
        "Host must call capturer.recreate() on HW fallback to Tile"
    );
    assert!(
        wait_for_slvf_generation(&rig_a.session, fallback_gen_a, Duration::from_secs(2))
            .await
            .is_some(),
        "Tile SLVF frames must resume after candidate timeout fallback"
    );

    rig_a.session.close(SessionCloseReason::UserDisconnected).await;
    rig_a.host.shutdown().await;

    // --- Sub-case B: Encoder emits IDR normally, but Controller NEVER calls on_hw_frame_acked ---
    let unacked_factory: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        let (enc, _handle) = MockHwVideoEncoder::new(cfg);
        Ok(Box::new(enc))
    });
    let mut rig_b = start_hw_test_rig(
        vec![small_display_60()],
        TargetFps::Fps60,
        None,
        Some(Duration::from_millis(350)),
        unacked_factory,
    )
    .await;

    rig_b
        .session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            standard_profiles(),
            standard_modes(),
        )
        .await
        .unwrap();

    // Receive the candidate IDR over SLHV, deliberately do NOT ACK it!
    let (cand_gen_b, _, _) = wait_for_slhv(&rig_b.session, Duration::from_secs(2))
        .await
        .expect("candidate IDR arrived");

    let fallback_gen_b =
        recv_event_matching(&mut rig_b.ctrl_ev_rx, Duration::from_secs(3), |e| match e {
            CoreEvent::VideoPipelineChanged {
                generation,
                active: VideoPipelineKind::Tile,
                ..
            } if *generation > cand_gen_b => Some(*generation),
            _ => None,
        })
        .await
        .expect("unacked candidate IDR must fall back to Tile after timeout");
    assert!(fallback_gen_b > cand_gen_b);
    assert!(
        wait_for_slvf_generation(&rig_b.session, fallback_gen_b, Duration::from_secs(2))
            .await
            .is_some(),
        "Tile SLVF must resume cleanly after unacked candidate timeout"
    );

    rig_b.session.close(SessionCloseReason::UserDisconnected).await;
    rig_b.host.shutdown().await;
}

// ===========================================================================
// Test 3: Bounded Wire Limits & SPS Profile/Dimension/AVCC Rejection
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bounded_wire_and_sps_bitstream_rejection_host_and_controller() {
    // --- Part A: Host pre-transmit SPS profile violation immediately falls back to Tile ---
    let bad_profile_factory: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        let (enc, handle) = MockHwVideoEncoder::new(cfg);
        // Negotiated profile is Constrained Baseline (0x42/0xE0/0x33), but encoder emits 0x42/0x00/0x33!
        handle.push_action(MockHwAction::EmitFrame {
            is_keyframe: true,
            discontinuity: false,
            payload_bytes: 256,
            override_profile: Some(AvcProfileSpec {
                profile_idc: 0x42,
                constraint_flags: 0x00,
                max_level_idc: 0x33,
            }),
            override_dims: None,
            corrupt_payload: false,
        });
        Ok(Box::new(enc))
    });

    let mut rig_a = start_hw_test_rig(
        vec![small_display_60()],
        TargetFps::Fps60,
        None,
        Some(Duration::from_secs(2)),
        bad_profile_factory,
    )
    .await;

    let constrained_baseline = vec![AvcProfileSpec {
        profile_idc: 0x42,
        constraint_flags: 0xE0,
        max_level_idc: 0x33,
    }];
    let caps_1080 = vec![HwVideoModeCap {
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
    }];

    rig_a
        .session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            constrained_baseline.clone(),
            caps_1080.clone(),
        )
        .await
        .unwrap();

    let hw_gen_a = recv_event_matching(&mut rig_a.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged {
            generation,
            active: VideoPipelineKind::HwH264,
            ..
        } => Some(*generation),
        _ => None,
    })
    .await
    .expect("candidate HwH264 announced");

    let (fallback_gen, reason) =
        recv_event_matching(&mut rig_a.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
            CoreEvent::VideoPipelineChanged {
                generation,
                active: VideoPipelineKind::Tile,
                reason,
                ..
            } if *generation > hw_gen_a => Some((*generation, reason.clone())),
            _ => None,
        })
        .await
        .expect("Host pre-transmit SPS check must reject violating encoder and fall back to Tile");
    assert!(fallback_gen > hw_gen_a);
    assert!(reason.is_some());
    assert!(
        rig_a.session.take_slhv_packet().is_none(),
        "Host must NOT transmit violating HW IDR over QUIC"
    );
    assert!(rig_a.capturer.recreate_count() >= 1);
    assert!(
        wait_for_slvf_generation(&rig_a.session, fallback_gen, Duration::from_secs(2))
            .await
            .is_some()
    );

    rig_a.session.close(SessionCloseReason::UserDisconnected).await;
    rig_a.host.shutdown().await;

    // --- Part B: Direct Controller validation (`validate_and_enqueue_hw_packet`) rejects all malformed cases ---
    let stalled_factory: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        let (enc, handle) = MockHwVideoEncoder::new(cfg);
        handle.set_stalled(true);
        Ok(Box::new(enc))
    });
    let mut rig_b = start_hw_test_rig(
        vec![small_display_60()],
        TargetFps::Fps60,
        None,
        Some(Duration::from_secs(5)),
        stalled_factory,
    )
    .await;

    rig_b
        .session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            constrained_baseline.clone(),
            caps_1080.clone(),
        )
        .await
        .unwrap();

    let cand_gen = recv_event_matching(&mut rig_b.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged {
            generation,
            active: VideoPipelineKind::HwH264,
            ..
        } => Some(*generation),
        _ => None,
    })
    .await
    .expect("candidate HwH264 registered on Controller");

    let good_profile = constrained_baseline[0];
    let good_avcc = build_synthetic_avcc(good_profile, 256, 192);
    let good_idr = build_synthetic_avcc_frame(true, 128);

    // 1) Payload > 4 MiB
    let mut oversized_payload = good_idr.clone();
    oversized_payload.resize(MAX_HW_VIDEO_PAYLOAD_BYTES + 1, 0x11);
    assert!(rig_b
        .session
        .validate_and_enqueue_hw_packet(HwVideoPacket {
            generation: cand_gen,
            frame_seq: 1,
            display_id: 0,
            codec: VideoCodecKind::H264,
            width: 256,
            height: 192,
            pts_us: 0,
            is_keyframe: true,
            capture_ms: 0.1,
            encode_ms: 0.1,
            codec_config: Some(good_avcc.clone()),
            data: oversized_payload,
        })
        .is_err());

    // 2) codec_config > 4 KiB
    let oversized_cfg = vec![0x01; MAX_CODEC_CONFIG_BYTES + 1];
    assert!(rig_b
        .session
        .validate_and_enqueue_hw_packet(HwVideoPacket {
            generation: cand_gen,
            frame_seq: 1,
            display_id: 0,
            codec: VideoCodecKind::H264,
            width: 256,
            height: 192,
            pts_us: 0,
            is_keyframe: true,
            capture_ms: 0.1,
            encode_ms: 0.1,
            codec_config: Some(oversized_cfg),
            data: good_idr.clone(),
        })
        .is_err());

    // 3) Corrupt AVCC framing
    assert!(rig_b
        .session
        .validate_and_enqueue_hw_packet(HwVideoPacket {
            generation: cand_gen,
            frame_seq: 1,
            display_id: 0,
            codec: VideoCodecKind::H264,
            width: 256,
            height: 192,
            pts_us: 0,
            is_keyframe: true,
            capture_ms: 0.1,
            encode_ms: 0.1,
            codec_config: Some(good_avcc.clone()),
            data: vec![0xFF, 0xFF, 0xFF, 0xFF, 0x00],
        })
        .is_err());

    // 4) Keyframe missing IDR NAL unit
    assert!(rig_b
        .session
        .validate_and_enqueue_hw_packet(HwVideoPacket {
            generation: cand_gen,
            frame_seq: 1,
            display_id: 0,
            codec: VideoCodecKind::H264,
            width: 256,
            height: 192,
            pts_us: 0,
            is_keyframe: true,
            capture_ms: 0.1,
            encode_ms: 0.1,
            codec_config: Some(good_avcc.clone()),
            data: build_synthetic_avcc_frame(false, 128),
        })
        .is_err());

    // 5) Mismatched SPS coded dimensions (1280x720 vs packet 256x192)
    let mismatch_avcc = build_synthetic_avcc(good_profile, 1280, 720);
    assert!(rig_b
        .session
        .validate_and_enqueue_hw_packet(HwVideoPacket {
            generation: cand_gen,
            frame_seq: 1,
            display_id: 0,
            codec: VideoCodecKind::H264,
            width: 256,
            height: 192,
            pts_us: 0,
            is_keyframe: true,
            capture_ms: 0.1,
            encode_ms: 0.1,
            codec_config: Some(mismatch_avcc),
            data: good_idr.clone(),
        })
        .is_err());

    // 6) Out-of-profile SPS (0x42/0x00 vs accepted 0x42/0xE0)
    let bad_prof_avcc = build_synthetic_avcc(
        AvcProfileSpec {
            profile_idc: 0x42,
            constraint_flags: 0x00,
            max_level_idc: 0x33,
        },
        256,
        192,
    );
    assert!(rig_b
        .session
        .validate_and_enqueue_hw_packet(HwVideoPacket {
            generation: cand_gen,
            frame_seq: 1,
            display_id: 0,
            codec: VideoCodecKind::H264,
            width: 256,
            height: 192,
            pts_us: 0,
            is_keyframe: true,
            capture_ms: 0.1,
            encode_ms: 0.1,
            codec_config: Some(bad_prof_avcc),
            data: good_idr.clone(),
        })
        .is_err());

    // 7) Out-of-envelope dimensions (3840x2160 vs cap 1920x1080@60)
    let huge_avcc = build_synthetic_avcc(good_profile, 3840, 2160);
    assert!(rig_b
        .session
        .validate_and_enqueue_hw_packet(HwVideoPacket {
            generation: cand_gen,
            frame_seq: 1,
            display_id: 0,
            codec: VideoCodecKind::H264,
            width: 3840,
            height: 2160,
            pts_us: 0,
            is_keyframe: true,
            capture_ms: 0.1,
            encode_ms: 0.1,
            codec_config: Some(huge_avcc),
            data: good_idr.clone(),
        })
        .is_err());

    // 7b) Wrong display_id vs authoritative VideoPipelineState generation metadata (`F-007`)
    assert!(rig_b
        .session
        .validate_and_enqueue_hw_packet(HwVideoPacket {
            generation: cand_gen,
            frame_seq: 1,
            display_id: 99,
            codec: VideoCodecKind::H264,
            width: 256,
            height: 192,
            pts_us: 0,
            is_keyframe: true,
            capture_ms: 0.1,
            encode_ms: 0.1,
            codec_config: Some(good_avcc.clone()),
            data: good_idr.clone(),
        })
        .is_err());

    // 7c) Wrong geometry (640x480 fits caps & matches SPS, but disagrees with generation metadata 256x192) (`F-007`)
    let wrong_geom_avcc = build_synthetic_avcc(good_profile, 640, 480);
    assert!(rig_b
        .session
        .validate_and_enqueue_hw_packet(HwVideoPacket {
            generation: cand_gen,
            frame_seq: 1,
            display_id: 0,
            codec: VideoCodecKind::H264,
            width: 640,
            height: 480,
            pts_us: 0,
            is_keyframe: true,
            capture_ms: 0.1,
            encode_ms: 0.1,
            codec_config: Some(wrong_geom_avcc),
            data: good_idr.clone(),
        })
        .is_err());

    assert!(
        rig_b.session.take_slhv_packet().is_none(),
        "none of the rejected malformed packets may enter HwVideoQueue"
    );

    // 8) Valid compliant IDR succeeds and enters HwVideoQueue
    rig_b
        .session
        .validate_and_enqueue_hw_packet(HwVideoPacket {
            generation: cand_gen,
            frame_seq: 1,
            display_id: 0,
            codec: VideoCodecKind::H264,
            width: 256,
            height: 192,
            pts_us: 1000,
            is_keyframe: true,
            capture_ms: 0.2,
            encode_ms: 0.4,
            codec_config: Some(good_avcc),
            data: good_idr,
        })
        .expect("compliant IDR must be accepted");
    assert!(rig_b.session.take_slhv_packet().is_some());

    rig_b.session.close(SessionCloseReason::UserDisconnected).await;
    rig_b.host.shutdown().await;
}

// ===========================================================================
// Test 4: Native Discontinuity Drop & Static-Desktop Reattach Rollover
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_discontinuity_and_static_desktop_reattach_rollover() {
    let hw_handle_slot: Arc<Mutex<Option<MockHwVideoHandle>>> = Arc::new(Mutex::new(None));
    let slot_clone = Arc::clone(&hw_handle_slot);
    let factory: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        let (enc, handle) = MockHwVideoEncoder::new(cfg);
        *slot_clone.lock().unwrap() = Some(handle);
        Ok(Box::new(enc))
    });

    let rig = start_hw_test_rig(
        vec![small_display_60()],
        TargetFps::Fps60,
        None,
        Some(Duration::from_secs(3)),
        factory,
    )
    .await;

    rig.session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            standard_profiles(),
            standard_modes(),
        )
        .await
        .unwrap();

    // Receive and ACK initial gen 2 IDR
    let (gen2, seq1, _) = wait_for_slhv(&rig.session, Duration::from_secs(3))
        .await
        .expect("initial HW IDR");
    assert_eq!(gen2, 2);
    rig.session.on_hw_frame_acked(gen2, seq1).await.unwrap();
    assert_eq!(rig.session.active_pipeline_state().0, VideoPipelineKind::HwH264);

    // --- Part A: Scripted discontinuity=true IDR triggers explicit generation rollover (gen 3) ---
    let handle = hw_handle_slot
        .lock()
        .unwrap()
        .clone()
        .expect("hw handle present");
    handle.push_action(MockHwAction::EmitFrame {
        is_keyframe: true,
        discontinuity: true,
        payload_bytes: 256,
        override_profile: None,
        override_dims: None,
        corrupt_payload: false,
    });

    let (gen3, seq_g3, bytes_g3) =
        wait_for_slhv_matching(&rig.session, Duration::from_secs(3), |g, _, _| g > gen2)
            .await
            .expect("discontinuity must trigger explicit generation rollover IDR");
    assert_eq!(gen3, gen2 + 1);
    assert_eq!(seq_g3, 1);
    let (hdr3, _, _) = decode_slhv_packet(&bytes_g3).unwrap();
    assert_ne!(hdr3.flags & SLHV_FLAG_KEYFRAME, 0);
    assert_ne!(hdr3.flags & SLHV_FLAG_GENERATION_CHANGED, 0);
    rig.session.on_hw_frame_acked(gen3, seq_g3).await.unwrap();

    // --- Part B: Static desktop WS bridge reattach triggers force_keyframe + rollover IDR (gen 4) ---
    handle.set_static_mode(true);
    // Drain any buffered gen 3 frames so desktop is completely static
    tokio::time::sleep(Duration::from_millis(60)).await;
    while rig.session.take_slhv_packet().is_some() {}

    let fk_before = handle.force_keyframe_count();
    rig.session.on_hw_bridge_reattach();

    let (gen4, seq_g4, bytes_g4) =
        wait_for_slhv_matching(&rig.session, Duration::from_secs(3), |g, _, _| g > gen3)
            .await
            .expect("reattach on static desktop must deliver fresh rollover IDR");
    assert_eq!(gen4, gen3 + 1);
    assert_eq!(seq_g4, 1);
    let (hdr4, _, _) = decode_slhv_packet(&bytes_g4).unwrap();
    assert_ne!(hdr4.flags & SLHV_FLAG_KEYFRAME, 0);
    assert_ne!(hdr4.flags & SLHV_FLAG_GENERATION_CHANGED, 0);
    assert!(
        handle.force_keyframe_count() > fk_before,
        "Host must call hw.force_keyframe() on RequestKeyframe rollover"
    );

    rig.session.on_hw_frame_acked(gen4, seq_g4).await.unwrap();
    assert_eq!(rig.session.active_pipeline_state().2, gen4);

    rig.session.close(SessionCloseReason::UserDisconnected).await;
    rig.host.shutdown().await;
}

// ===========================================================================
// Test 5: Live SwitchDisplay / SetResolutionPreset / SetTargetFps / CrispText
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_switch_display_resolution_fps_and_crisptext_toggle() {
    let displays = vec![
        high_refresh_display(), // id 0: 2560x1440 @ 165Hz
        DisplayInfo {
            id: 1,
            name: "DISPLAY2".to_string(),
            width_px: 1920,
            height_px: 1080,
            logical_width: 1920,
            logical_height: 1080,
            scale_factor: 1.0,
            x: 2560,
            y: 0,
            is_primary: false,
            refresh_hz: Some(120),
        },
    ];

    let created_configs: Arc<Mutex<Vec<HwVideoConfig>>> = Arc::new(Mutex::new(Vec::new()));
    let created_handles: Arc<Mutex<Vec<MockHwVideoHandle>>> = Arc::new(Mutex::new(Vec::new()));
    let cfg_log = Arc::clone(&created_configs);
    let handle_log = Arc::clone(&created_handles);

    let factory: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        cfg_log.lock().unwrap().push(cfg.clone());
        let (enc, handle) = MockHwVideoEncoder::new(cfg);
        handle_log.lock().unwrap().push(handle);
        Ok(Box::new(enc))
    });

    let mut rig = start_hw_test_rig(
        displays,
        TargetFps::Fps60,
        None,
        Some(Duration::from_secs(3)),
        factory,
    )
    .await;

    // 1) Initial upgrade on Display 0 (2560x1440 @ 60fps)
    rig.session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            standard_profiles(),
            standard_modes(),
        )
        .await
        .unwrap();

    let (g1, s1, _) = wait_for_slhv(&rig.session, Duration::from_secs(3))
        .await
        .expect("initial HW IDR");
    rig.session.on_hw_frame_acked(g1, s1).await.unwrap();
    assert_eq!(rig.session.active_pipeline_state(), (VideoPipelineKind::HwH264, 60, g1, 0));

    // 2) Live SetTargetFps(Fps165) -> HW restarts at 165fps
    rig.session.set_target_fps(TargetFps::Fps165).await.unwrap();
    let (g2, s2, _) =
        wait_for_slhv_matching(&rig.session, Duration::from_secs(3), |g, _, _| g > g1)
            .await
            .expect("SetTargetFps(165) must restart HW on newer generation");
    rig.session.on_hw_frame_acked(g2, s2).await.unwrap();
    assert_eq!(rig.session.active_pipeline_state(), (VideoPipelineKind::HwH264, 165, g2, 0));

    // 3) Live SetResolutionPreset(Cap1080p) -> HW restarts at 1920x1080
    rig.session
        .set_resolution_preset(ResolutionPreset::Cap1080p)
        .await
        .unwrap();
    let (g3, s3, b3) =
        wait_for_slhv_matching(&rig.session, Duration::from_secs(3), |g, _, _| g > g2)
            .await
            .expect("SetResolutionPreset(Cap1080p) must restart HW");
    let (hdr3, _, _) = decode_slhv_packet(&b3).unwrap();
    assert_eq!((hdr3.width, hdr3.height), (1920, 1080));
    rig.session.on_hw_frame_acked(g3, s3).await.unwrap();

    // 4) Live SwitchDisplay(1) -> Display 1 is 1920x1080 @ 120Hz (caps 165fps -> 120fps!)
    rig.session.switch_display(1).await.unwrap();
    let (g4, s4, b4) =
        wait_for_slhv_matching(&rig.session, Duration::from_secs(3), |g, _, _| g > g3)
            .await
            .expect("SwitchDisplay(1) must restart HW on display 1");
    let (hdr4, _, _) = decode_slhv_packet(&b4).unwrap();
    assert_eq!(hdr4.display_id, 1);
    assert_eq!((hdr4.width, hdr4.height), (1920, 1080));
    rig.session.on_hw_frame_acked(g4, s4).await.unwrap();
    assert_eq!(
        rig.session.active_pipeline_state(),
        (VideoPipelineKind::HwH264, 120, g4, 1)
    );

    // 5) Live SetQualityMode(CrispText) -> immediately drops to Tile SLVF
    rig.session
        .set_quality_mode(QualityMode::CrispText)
        .await
        .unwrap();
    let tile_gen =
        recv_event_matching(&mut rig.ctrl_ev_rx, Duration::from_secs(3), |e| match e {
            CoreEvent::VideoPipelineChanged {
                generation,
                active: VideoPipelineKind::Tile,
                ..
            } if *generation > g4 => Some(*generation),
            _ => None,
        })
        .await
        .expect("CrispText must switch immediately to Tile");
    assert!(
        wait_for_slvf_generation(&rig.session, tile_gen, Duration::from_secs(3))
            .await
            .is_some(),
        "Tile SLVF frames must flow in CrispText mode"
    );
    assert!(
        created_handles
            .lock()
            .unwrap()
            .last()
            .expect("hw handle")
            .is_stopped(),
        "HW encoder must be stopped when switching to CrispText"
    );

    // 6) Live SetQualityMode(Auto) -> re-upgrades back to HwH264 automatically!
    rig.session.set_quality_mode(QualityMode::Auto).await.unwrap();
    let (g_reup, s_reup, _) =
        wait_for_slhv_matching(&rig.session, Duration::from_secs(3), |g, _, _| g > tile_gen)
            .await
            .expect("Switching back to Auto must re-upgrade to HwH264");
    rig.session.on_hw_frame_acked(g_reup, s_reup).await.unwrap();
    assert_eq!(
        rig.session.active_pipeline_state().0,
        VideoPipelineKind::HwH264
    );

    let cfg_count = created_configs.lock().unwrap().len();
    assert!(
        cfg_count >= 5,
        "expected >= 5 HW configs across live changes, got {cfg_count}"
    );

    rig.session.close(SessionCloseReason::UserDisconnected).await;
    rig.host.shutdown().await;
}

// ===========================================================================
// Test 6: Windows HW SecureDesktopPaused & DisplayChanged Recovery (`F-009`)
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_hw_secure_desktop_paused_and_display_changed_recovery() {
    let call_num = Arc::new(AtomicUsize::new(0));
    let handles: Arc<Mutex<Vec<MockHwVideoHandle>>> = Arc::new(Mutex::new(Vec::new()));
    let configs: Arc<Mutex<Vec<HwVideoConfig>>> = Arc::new(Mutex::new(Vec::new()));

    let call_num_c = Arc::clone(&call_num);
    let handles_c = Arc::clone(&handles);
    let configs_c = Arc::clone(&configs);

    let factory: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        let idx = call_num_c.fetch_add(1, Ordering::SeqCst);
        if idx == 1 {
            // Simulate desktop still locked on the first backoff retry!
            return Err(HwVideoError::SecureDesktopPaused);
        }
        configs_c.lock().unwrap().push(cfg.clone());
        let (enc, handle) = MockHwVideoEncoder::new(cfg);
        handles_c.lock().unwrap().push(handle);
        Ok(Box::new(enc))
    });

    let initial_displays = vec![
        high_refresh_display(), // id 0: 2560x1440 at (0,0)
        DisplayInfo {
            id: 1,
            name: "DISPLAY2".to_string(),
            width_px: 1920,
            height_px: 1080,
            logical_width: 1920,
            logical_height: 1080,
            scale_factor: 1.0,
            x: 2560,
            y: 0,
            is_primary: false,
            refresh_hz: Some(60),
        },
    ];
    let mut rig = start_hw_test_rig(
        initial_displays.clone(),
        TargetFps::Fps60,
        None,
        Some(Duration::from_secs(3)),
        factory,
    )
    .await;

    // Send a pointer move before DisplayChanged and confirm mapping uses initial 2560x1440 bounds.
    rig.session.send_pointer_move(0, 1.0, 0.5, 1).unwrap();
    let expected_before = map_normalized_to_target_coords(
        OsKind::current(),
        &initial_displays[0],
        VirtualDesktopBounds::from_displays(&initial_displays, OsKind::current()),
        1.0,
        0.5,
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !rig.injector.lock().unwrap().mapped_moves().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("initial pointer move must reach injector");
    assert_eq!(
        rig.injector.lock().unwrap().mapped_moves()[0],
        (0, expected_before.0, expected_before.1)
    );

    rig.session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            standard_profiles(),
            standard_modes(),
        )
        .await
        .unwrap();

    let (gen_init, seq_init, _) = wait_for_slhv(&rig.session, Duration::from_secs(3))
        .await
        .expect("initial HW IDR");
    rig.session
        .on_hw_frame_acked(gen_init, seq_init)
        .await
        .unwrap();

    // --- Part A: Inject SecureDesktopPaused on active HW encoder ---
    handles.lock().unwrap()[0].push_action(MockHwAction::Error(HwVideoError::SecureDesktopPaused));

    let paused = recv_event_matching(&mut rig.ctrl_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::CaptureStatusChanged {
            status: CaptureStatus::SecureDesktopPaused,
            ..
        } => Some(()),
        _ => None,
    })
    .await;
    assert!(paused.is_some(), "must emit CaptureStatus::SecureDesktopPaused");

    let active = recv_event_matching(&mut rig.ctrl_ev_rx, Duration::from_secs(4), |e| match e {
        CoreEvent::CaptureStatusChanged {
            status: CaptureStatus::Active,
            ..
        } => Some(()),
        _ => None,
    })
    .await;
    assert!(active.is_some(), "must recover to CaptureStatus::Active after backoff retry");

    let (gen_rec, seq_rec, _) =
        wait_for_slhv_matching(&rig.session, Duration::from_secs(3), |g, _, _| g > gen_init)
            .await
            .expect("recovered HW IDR must arrive on newer generation");
    rig.session.on_hw_frame_acked(gen_rec, seq_rec).await.unwrap();
    assert!(!rig.session.is_closed());

    // --- Part B: Inject DisplayChanged with updated same-ID display resolution (1920x1080 @ 144Hz) ---
    let updated_displays = vec![
        DisplayInfo {
            id: 0,
            name: "DISPLAY1".to_string(),
            width_px: 1920,
            height_px: 1080,
            logical_width: 1920,
            logical_height: 1080,
            scale_factor: 1.0,
            x: 0,
            y: 0,
            is_primary: true,
            refresh_hz: Some(144),
        },
        DisplayInfo {
            id: 1,
            name: "DISPLAY2".to_string(),
            width_px: 1920,
            height_px: 1080,
            logical_width: 1920,
            logical_height: 1080,
            scale_factor: 1.0,
            x: 1920,
            y: 0,
            is_primary: false,
            refresh_hz: Some(60),
        },
    ];
    rig.capturer.set_displays(updated_displays.clone());
    handles
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .push_action(MockHwAction::Error(HwVideoError::DisplayChanged));

    let (gen_disp, seq_disp, bytes_disp) =
        wait_for_slhv_matching(&rig.session, Duration::from_secs(3), |g, _, _| g > gen_rec)
            .await
            .expect("DisplayChanged must restart HW encoder with refreshed display dimensions");
    let (hdr_disp, _, _) = decode_slhv_packet(&bytes_disp).unwrap();
    assert_eq!((hdr_disp.width, hdr_disp.height), (1920, 1080));
    rig.session
        .on_hw_frame_acked(gen_disp, seq_disp)
        .await
        .unwrap();

    // F-009: Same-display_id geometry change must have synchronized to live InputInjector BEFORE
    // publishing replacement VideoPipelineState so pointer normalization reflects 1920x1080 immediately!
    rig.session.send_pointer_move(0, 1.0, 0.5, 2).unwrap();
    let expected_after = map_normalized_to_target_coords(
        OsKind::current(),
        &updated_displays[0],
        VirtualDesktopBounds::from_displays(&updated_displays, OsKind::current()),
        1.0,
        0.5,
    );
    assert_ne!(
        expected_before, expected_after,
        "2-display same-ID resize must measurably shift normalized target coordinates"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if rig.injector.lock().unwrap().mapped_moves().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("post-DisplayChanged pointer move must reach injector");
    {
        let inj = rig.injector.lock().unwrap();
        assert_eq!(inj.displays()[0].width_px, 1920);
        assert_eq!(inj.displays()[0].height_px, 1080);
        assert_eq!(
            inj.mapped_moves()[1],
            (0, expected_after.0, expected_after.1),
            "post-DisplayChanged pointer move must map against refreshed 1920x1080 display bounds"
        );
    }

    rig.session.close(SessionCloseReason::UserDisconnected).await;
    rig.host.shutdown().await;
}

// ===========================================================================
// Test 7: 50 Mbps Loaded Control P95 < 15 ms With Active HwH264 + File Transfer (`F-012`)
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_h264_50mbps_loaded_control_p95_under_15ms_with_file_transfer() {
    const FIFTY_MBPS_BYTES_PER_SEC: u64 = 50_000_000 / 8;

    let factory: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        // 24 KB per access unit at 120 fps ~= 2.88 MB/s sustained HW video stream over 6.25 MB/s link.
        let (enc, _handle) = MockHwVideoEncoder::new(cfg);
        Ok(Box::new(enc.with_payload_bytes(24 * 1024)))
    });

    let mut rig = start_hw_test_rig(
        vec![high_refresh_display()],
        TargetFps::Fps120,
        Some(FIFTY_MBPS_BYTES_PER_SEC),
        Some(Duration::from_secs(3)),
        factory,
    )
    .await;

    // Prepare 2 MiB download + 2 MiB upload blobs to saturate the 50 Mbps shared link bidirectionally.
    let download_src = rig.host_dir_path.join("hw_load_download.bin");
    let download_blob: Vec<u8> = (0..(2 * 1024 * 1024))
        .map(|i| ((i * 29 + 13) & 0xFF) as u8)
        .collect();
    let expected_dl_sha: [u8; 32] = Sha256::digest(&download_blob).into();
    std::fs::write(&download_src, &download_blob).unwrap();

    let upload_src = rig.ctrl_dir_path.join("hw_load_upload.bin");
    let upload_blob: Vec<u8> = (0..(2 * 1024 * 1024))
        .map(|i| ((i * 17 + 5) & 0xFF) as u8)
        .collect();
    std::fs::write(&upload_src, &upload_blob).unwrap();

    // Upgrade to active HwH264 @ 120fps
    rig.session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            standard_profiles(),
            standard_modes(),
        )
        .await
        .unwrap();

    let (hw_gen, idr_seq, _) = wait_for_slhv(&rig.session, Duration::from_secs(3))
        .await
        .expect("initial HwH264 IDR");
    rig.session.on_hw_frame_acked(hw_gen, idr_seq).await.unwrap();
    assert_eq!(rig.session.active_pipeline_state().0, VideoPipelineKind::HwH264);

    // Spawn continuous HW consumer task ACKing frames so HwVideoUni stays continuously active!
    let stop_consumer = Arc::new(AtomicBool::new(false));
    let hw_acked_count = Arc::new(AtomicUsize::new(1));
    let consumer = tokio::spawn({
        let sess = Arc::clone(&rig.session);
        let stop = Arc::clone(&stop_consumer);
        let acked = Arc::clone(&hw_acked_count);
        async move {
            let notify = sess.framebuffer_notify();
            while !stop.load(Ordering::Relaxed) {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let mut drained = false;
                while let Some((g, seq, _)) = sess.take_slhv_packet() {
                    drained = true;
                    if sess.on_hw_frame_acked(g, seq).await.is_ok() {
                        acked.fetch_add(1, Ordering::Relaxed);
                    }
                }
                if !drained {
                    let _ = tokio::time::timeout(Duration::from_millis(20), notified).await;
                }
            }
        }
    });

    // Start bidirectional file transfer load concurrently with active HwH264 stream
    let dl_dest_dir = rig.ctrl_dir_path.join("dl_out");
    std::fs::create_dir_all(&dl_dest_dir).unwrap();
    let _req_id = rig
        .session
        .request_file_download(
            download_src.to_string_lossy().into_owned(),
            dl_dest_dir.clone(),
            DownloadKind::SingleFile,
        )
        .await
        .expect("request_file_download");
    let _up_ids = rig
        .session
        .upload_local_paths(vec![upload_src], None)
        .await
        .expect("upload_local_paths");

    // Measure 25 Control Ping RTT latencies across ~750 ms while HwH264 + bidirectional file transfer share 50 Mbps!
    let mut control_latencies_ms = Vec::with_capacity(25);
    for _ in 0..25 {
        let rtt = rig.session.ping().await.expect("control ping under HW + file load");
        control_latencies_ms.push(rtt.as_secs_f64() * 1000.0);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    control_latencies_ms.sort_by(|a, b| a.total_cmp(b));
    let p95_idx = ((control_latencies_ms.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(control_latencies_ms.len() - 1);
    let control_p95_ms = control_latencies_ms[p95_idx];
    println!(
        "[F-012] 50 Mbps loaded HwH264 + file transfer control P95 = {control_p95_ms:.2} ms (hw_acked={})",
        hw_acked_count.load(Ordering::Relaxed)
    );
    assert!(
        control_p95_ms < 15.0,
        "loaded control P95 with active HwH264 + file transfer must be < 15ms, got {control_p95_ms:.2}ms (samples={control_latencies_ms:?})"
    );
    assert!(
        hw_acked_count.load(Ordering::Relaxed) >= 20,
        "expected >= 20 active HwH264 frames ACKed during load, got {}",
        hw_acked_count.load(Ordering::Relaxed)
    );

    // Verify downloaded file completed bit-exactly
    let dl_done = recv_event_matching(&mut rig.ctrl_ev_rx, Duration::from_secs(15), |e| match e {
        CoreEvent::TransferProgress(p)
            if p.file_name == "hw_load_download.bin"
                && matches!(p.state, sl_core::TransferItemState::Completed(_)) =>
        {
            Some(p.state.clone())
        }
        _ => None,
    })
    .await
    .expect("concurrent download must finish cleanly");
    if let sl_core::TransferItemState::Completed(path) = dl_done {
        let got_sha: [u8; 32] = Sha256::digest(std::fs::read(&path).unwrap()).into();
        assert_eq!(got_sha, expected_dl_sha);
    }

    stop_consumer.store(true, Ordering::Relaxed);
    let _ = consumer.await;
    rig.session.close(SessionCloseReason::UserDisconnected).await;
    rig.host.shutdown().await;
}

// ===========================================================================
// Test 8: Client Runtime Fallback (`preferred_codec: None`) & HwVideoQueue Overflow Flush
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_client_null_fallback_and_bounded_queue_overflow_rollover() {
    let stalled_factory: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        let (enc, handle) = MockHwVideoEncoder::new(cfg);
        handle.set_stalled(true);
        Ok(Box::new(enc))
    });

    let mut rig = start_hw_test_rig(
        vec![small_display_60()],
        TargetFps::Fps60,
        None,
        Some(Duration::from_secs(5)),
        stalled_factory,
    )
    .await;

    rig.session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            standard_profiles(),
            standard_modes(),
        )
        .await
        .unwrap();

    let cand_gen = recv_event_matching(&mut rig.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged {
            generation,
            active: VideoPipelineKind::HwH264,
            ..
        } => Some(*generation),
        _ => None,
    })
    .await
    .expect("candidate HwH264 registered");

    // Fill HwVideoQueue to MAX_HW_QUEUE_PACKETS (8); the 9th packet MUST flush the queue and error!
    let profile = standard_profiles()[0];
    let avcc = build_synthetic_avcc(profile, 256, 192);
    for seq in 1..=sl_core::MAX_HW_QUEUE_PACKETS as u64 {
        let is_kf = seq == 1;
        rig.session
            .validate_and_enqueue_hw_packet(HwVideoPacket {
                generation: cand_gen,
                frame_seq: seq,
                display_id: 0,
                codec: VideoCodecKind::H264,
                width: 256,
                height: 192,
                pts_us: seq * 16_666,
                is_keyframe: is_kf,
                capture_ms: 0.1,
                encode_ms: 0.2,
                codec_config: is_kf.then(|| avcc.clone()),
                data: build_synthetic_avcc_frame(is_kf, 64),
            })
            .expect("within MAX_HW_QUEUE_PACKETS bound");
    }

    let overflow_res = rig.session.validate_and_enqueue_hw_packet(HwVideoPacket {
        generation: cand_gen,
        frame_seq: (sl_core::MAX_HW_QUEUE_PACKETS as u64) + 1,
        display_id: 0,
        codec: VideoCodecKind::H264,
        width: 256,
        height: 192,
        pts_us: 200_000,
        is_keyframe: false,
        capture_ms: 0.1,
        encode_ms: 0.2,
        codec_config: None,
        data: build_synthetic_avcc_frame(false, 64),
    });
    assert!(overflow_res.is_err(), "9th packet must trigger HwVideoQueue overflow flush");
    assert!(
        rig.session.take_slhv_packet().is_none(),
        "overflow must flush stale HwVideoQueue entries"
    );

    // Overflow sent RequestKeyframe -> Host must roll to cand_gen + 1!
    let rolled_gen = recv_event_matching(&mut rig.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged {
            generation,
            active: VideoPipelineKind::HwH264,
            ..
        } if *generation > cand_gen => Some(*generation),
        _ => None,
    })
    .await
    .expect("overflow RequestKeyframe must trigger explicit Host generation rollover");
    assert!(rolled_gen > cand_gen);

    // Client requests explicit fallback via negotiate_video_pipeline(None, [], []) (e.g. decode error)
    rig.session
        .negotiate_video_pipeline(None, Vec::new(), Vec::new())
        .await
        .unwrap();

    let tile_gen = recv_event_matching(&mut rig.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged {
            generation,
            active: VideoPipelineKind::Tile,
            ..
        } if *generation > rolled_gen => Some(*generation),
        _ => None,
    })
    .await
    .expect("negotiate_video_pipeline(None) must immediately restore Tile");
    assert!(
        wait_for_slvf_generation(&rig.session, tile_gen, Duration::from_secs(2))
            .await
            .is_some(),
        "Tile SLVF frames must resume after client-triggered fallback"
    );

    rig.session.close(SessionCloseReason::UserDisconnected).await;
    rig.host.shutdown().await;
}

// ===========================================================================
// Raw QUIC Peer Helper for Deterministic Controller-Side Protocol Tests
// ===========================================================================

struct RawHostPeer {
    _host_dir: tempfile::TempDir,
    _ctrl_dir: tempfile::TempDir,
    host_transport: QuicTransport,
    host_conn: sl_transport::PeerConnection,
    ctrl_send: sl_transport::quinn::SendStream,
    ctrl_recv: sl_transport::quinn::RecvStream,
    session: Arc<ControllerSession>,
    ctrl_ev_rx: mpsc::Receiver<CoreEvent>,
}

async fn start_raw_host_peer(displays: Vec<DisplayInfo>) -> RawHostPeer {
    let host_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();
    let host_id = DeviceIdentity::load_or_generate(host_dir.path()).unwrap();
    let ctrl_id = DeviceIdentity::load_or_generate(ctrl_dir.path()).unwrap();

    let host_transport = loopback_transport(&host_id, None);
    let host_addr = host_transport.local_addr().unwrap();
    let ctrl_transport = loopback_transport(&ctrl_id, None);

    let mut known_hosts = KnownHostStore::load(ctrl_dir.path().join("known_hosts.json")).unwrap();
    known_hosts
        .record_or_update(KnownHostRecord {
            host_device_id: host_id.device_id.clone(),
            display_name: "RawHost".into(),
            last_ip: host_addr.ip().to_string(),
            quic_port: host_addr.port(),
            first_seen_at_unix: 100,
            last_connected_at_unix: 100,
        })
        .unwrap();

    let accept_transport = host_transport.clone();
    let accept_host_id = host_id.device_id.clone();
    let accept_displays = displays.clone();
    let accept_task = tokio::spawn(async move {
        let conn = accept_transport.accept().await.expect("accept conn");
        let (kind, mut send, mut recv) = conn.accept_typed_bi().await.expect("accept ctrl bi");
        assert_eq!(kind, StreamKind::Control);
        let msg: ControlMessage = read_framed_async(&mut recv, MAX_CONTROL_FRAME_BYTES)
            .await
            .expect("read AuthHello");
        assert!(matches!(msg, ControlMessage::AuthHello(_)));
        write_framed_async(
            &mut send,
            &ControlMessage::AuthDecision(AuthDecision::Accepted {
                trusted: true,
                host_info: HostInfo {
                    device_id: accept_host_id,
                    display_name: "RawHost".into(),
                    os_kind: OsKind::Windows,
                },
                capabilities: HostCapabilities {
                    supported_shortcuts: Vec::new(),
                    supports_cursor_shape: true,
                    supports_unicode_text: true,
                    supported_hw_codecs: vec![VideoCodecKind::H264],
                },
                displays: accept_displays,
            }),
            MAX_CONTROL_FRAME_BYTES,
        )
        .await
        .expect("write AuthDecision");
        (conn, send, recv)
    });

    let (ctrl_ev_tx, ctrl_ev_rx) = mpsc::channel(256);
    let session = ControllerSession::connect_with_backends(
        "sess-raw".into(),
        ctrl_transport,
        HostSelection {
            expected_device_id: None,
            discovery_prefix: None,
            addr: host_addr.to_string(),
        },
        Arc::new(Mutex::new(known_hosts)),
        Arc::new(SystemClock::new()),
        ControllerConfig {
            display_name: "Controller".into(),
            os_kind: OsKind::Windows,
            max_texture_size: 4096,
            clipboard_enabled: false,
            clipboard: Box::new(MockClipboard::new()),
            clipboard_poll_interval: Duration::from_millis(200),
        },
        ctrl_ev_tx,
    )
    .await
    .unwrap();
    let (host_conn, ctrl_send, ctrl_recv) = accept_task.await.unwrap();

    RawHostPeer {
        _host_dir: host_dir,
        _ctrl_dir: ctrl_dir,
        host_transport,
        host_conn,
        ctrl_send,
        ctrl_recv,
        session,
        ctrl_ev_rx,
    }
}

fn make_solid_tile_packet(generation: u32, frame_seq: u64, fill: u8) -> VideoFramePacket {
    let tile_rgba = vec![fill; 64 * 64 * 4];
    let payload = lz4_flex::block::compress(&tile_rgba);
    VideoFramePacket {
        generation,
        frame_seq,
        display_id: 0,
        width: 64,
        height: 64,
        is_keyframe: true,
        capture_ms: 0.1,
        encode_ms: 0.1,
        tiles: vec![VideoTile {
            x: 0,
            y: 0,
            w: 64,
            h: 64,
            encoding: TileEncoding::Lz4Rgba,
            payload,
        }],
    }
}

fn make_hw_packet(
    generation: u32,
    frame_seq: u64,
    is_keyframe: bool,
    profile: AvcProfileSpec,
) -> HwVideoPacket {
    HwVideoPacket {
        generation,
        frame_seq,
        display_id: 0,
        codec: VideoCodecKind::H264,
        width: 256,
        height: 192,
        pts_us: frame_seq * 16_666,
        is_keyframe,
        capture_ms: 0.1,
        encode_ms: 0.2,
        codec_config: is_keyframe.then(|| build_synthetic_avcc(profile, 256, 192)),
        data: build_synthetic_avcc_frame(is_keyframe, 128),
    }
}

// ===========================================================================
// Test 9: Early-Media Single-Owner Slot & gen > 1 Control Confirmation (`F-001`)
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_media_single_owner_rejection_and_gen_gt_1_control_confirmation() {
    let mut peer = start_raw_host_peer(vec![small_display_60()]).await;
    peer.session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            standard_profiles(),
            standard_modes(),
        )
        .await
        .unwrap();
    // Drain SetVideoPipeline from host ctrl_recv
    let first_ctrl: ControlMessage =
        read_framed_async(&mut peer.ctrl_recv, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap();
    assert!(matches!(first_ctrl, ControlMessage::SetVideoPipeline { .. }));

    // 1) Tile gen == 2 before ANY VideoPipelineState (committed_gen == 0) must NOT auto-authorize;
    //    it claims the single early-media pending waiter slot.
    let mut early_tile_s1 = peer
        .host_conn
        .open_typed_uni(StreamKind::VideoUni)
        .await
        .unwrap();
    write_framed_async(
        &mut early_tile_s1,
        &make_solid_tile_packet(2, 1, 0x22),
        MAX_VIDEO_FRAME_BYTES,
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        peer.session.active_video_generation(),
        0,
        "gen > 1 Tile stream must NOT auto-authorize before VideoPipelineState"
    );

    // 2) While stream 1 occupies the single early-media slot, a 2nd concurrent early stream
    //    MUST be immediately rejected/stopped cleanly (`owner_stream_id.is_some()`)!
    let mut early_hw_s2 = peer
        .host_conn
        .open_typed_uni(StreamKind::HwVideoUni)
        .await
        .unwrap();
    write_framed_async(
        &mut early_hw_s2,
        &make_hw_packet(3, 1, true, standard_profiles()[0]),
        MAX_HW_VIDEO_WIRE_BYTES,
    )
    .await
    .unwrap();
    let stopped_res = tokio::time::timeout(Duration::from_millis(250), early_hw_s2.stopped()).await;
    assert!(
        stopped_res.is_ok(),
        "2nd concurrent early stream must be stopped immediately while 1st waiter holds slot"
    );

    // 3) Confirm stream 1 with VideoPipelineState(gen=2, Tile) -> stream 1 completes & releases slot via RAII guard!
    write_framed_async(
        &mut peer.ctrl_send,
        &ControlMessage::VideoPipelineState {
            generation: 2,
            active: VideoPipelineKind::Tile,
            codec: None,
            applied_fps: 60,
            coded_width: 64,
            coded_height: 64,
            display_id: 0,
            reason: None,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert!(
        wait_for_slvf_generation(&peer.session, 2, Duration::from_secs(2))
            .await
            .is_some(),
        "1st early Tile waiter must apply cleanly once confirmed by VideoPipelineState"
    );

    // 4) Because RAII drop guard released owner_stream_id, a subsequent early HW stream (gen=4)
    //    can now claim the slot and be confirmed by VideoPipelineState(gen=4, HwH264)!
    let mut early_hw_s3 = peer
        .host_conn
        .open_typed_uni(StreamKind::HwVideoUni)
        .await
        .unwrap();
    write_framed_async(
        &mut early_hw_s3,
        &make_hw_packet(4, 1, true, standard_profiles()[0]),
        MAX_HW_VIDEO_WIRE_BYTES,
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    write_framed_async(
        &mut peer.ctrl_send,
        &ControlMessage::VideoPipelineState {
            generation: 4,
            active: VideoPipelineKind::HwH264,
            codec: Some(VideoCodecKind::H264),
            applied_fps: 60,
            coded_width: 256,
            coded_height: 192,
            display_id: 0,
            reason: None,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    let (g4, seq4, _) = wait_for_slhv(&peer.session, Duration::from_secs(2))
        .await
        .expect("early HW stream must succeed after previous waiter's RAII guard freed the slot");
    assert_eq!((g4, seq4), (4, 1));

    // 5) Fresh peer: initial Tile generation == 1 remains the sole explicit exception before VideoPipelineState!
    let peer_init = start_raw_host_peer(vec![small_display_60()]).await;
    let mut init_tile = peer_init
        .host_conn
        .open_typed_uni(StreamKind::VideoUni)
        .await
        .unwrap();
    write_framed_async(
        &mut init_tile,
        &make_solid_tile_packet(1, 1, 0x11),
        MAX_VIDEO_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert!(
        wait_for_slvf_generation(&peer_init.session, 1, Duration::from_secs(2))
            .await
            .is_some(),
        "initial Tile generation == 1 must remain authorized without prior VideoPipelineState"
    );

    peer_init
        .session
        .close(SessionCloseReason::UserDisconnected)
        .await;
    peer_init.host_transport.close();
    peer.session
        .close(SessionCloseReason::UserDisconnected)
        .await;
    peer.host_transport.close();
}

// ===========================================================================
// Test 10: Delta ACK Cannot Promote Candidate, Duplicate/Un-dequeued ACK Dropped
//          & Candidate 120ms Age Credit Gate (`F-002` + `F-010`)
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delta_ack_cannot_promote_duplicate_ack_never_sent_and_candidate_age_gate() {
    // --- Part A (Raw Host): Un-dequeued, delta, and duplicate ACKs strictly isolated on Controller ---
    let mut peer = start_raw_host_peer(vec![small_display_60()]).await;
    peer.session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            standard_profiles(),
            standard_modes(),
        )
        .await
        .unwrap();
    let _: ControlMessage = read_framed_async(&mut peer.ctrl_recv, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();

    write_framed_async(
        &mut peer.ctrl_send,
        &ControlMessage::VideoPipelineState {
            generation: 2,
            active: VideoPipelineKind::HwH264,
            codec: Some(VideoCodecKind::H264),
            applied_fps: 60,
            coded_width: 256,
            coded_height: 192,
            display_id: 0,
            reason: None,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    recv_event_matching(&mut peer.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged { generation: 2, .. } => Some(()),
        _ => None,
    })
    .await
    .expect("candidate gen 2 announced");

    let prof = standard_profiles()[0];
    peer.session
        .validate_and_enqueue_hw_packet(make_hw_packet(2, 1, true, prof))
        .unwrap();
    peer.session
        .validate_and_enqueue_hw_packet(make_hw_packet(2, 2, false, prof))
        .unwrap();

    // Dequeue ONLY IDR (2, 1); leave delta (2, 2) un-dequeued in HwVideoQueue.
    let (g1, s1, _) = peer.session.take_slhv_packet().expect("dequeue IDR");
    assert_eq!((g1, s1), (2, 1));

    // Un-dequeued (2, 2) and fabricated (2, 99) ACKs MUST be dropped and NEVER reach QUIC!
    peer.session.on_hw_frame_acked(2, 2).await.unwrap();
    peer.session.on_hw_frame_acked(2, 99).await.unwrap();
    assert_eq!(peer.session.active_pipeline_state().0, VideoPipelineKind::Tile);

    // Dequeue delta (2, 2) and ACK delta BEFORE IDR -> MUST NOT promote candidate!
    let (g2, s2, _) = peer.session.take_slhv_packet().expect("dequeue delta");
    assert_eq!((g2, s2), (2, 2));
    peer.session.on_hw_frame_acked(2, 2).await.unwrap();
    assert_eq!(
        peer.session.active_pipeline_state().0,
        VideoPipelineKind::Tile,
        "delta frame ACK must NOT promote uncommitted HwH264 candidate"
    );
    // Duplicate delta ACK MUST NOT be forwarded to QUIC!
    peer.session.on_hw_frame_acked(2, 2).await.unwrap();

    // Now ACK first IDR (2, 1) TWICE -> first promotes & sends VideoAck, duplicate is dropped!
    peer.session.on_hw_frame_acked(2, 1).await.unwrap();
    peer.session.on_hw_frame_acked(2, 1).await.unwrap();
    assert_eq!(
        peer.session.active_pipeline_state().0,
        VideoPipelineKind::HwH264,
        "first IDR ACK must promote HwH264 candidate"
    );

    // Verify exact QUIC ControlMessages received on raw Host: strictly (2,2) once and (2,1) once!
    let mut acks = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(120);
    while tokio::time::Instant::now() < deadline {
        let rem = deadline - tokio::time::Instant::now();
        match tokio::time::timeout(
            rem,
            read_framed_async::<_, ControlMessage>(&mut peer.ctrl_recv, MAX_CONTROL_FRAME_BYTES),
        )
        .await
        {
            Ok(Ok(ControlMessage::VideoAck {
                generation,
                frame_seq,
            })) => acks.push((generation, frame_seq)),
            Ok(Ok(_)) => {}
            _ => break,
        }
    }
    assert_eq!(
        acks,
        vec![(2, 2), (2, 1)],
        "only single-use dequeued ACKs may reach QUIC; duplicates and un-dequeued ACKs must be dropped"
    );

    peer.session
        .close(SessionCloseReason::UserDisconnected)
        .await;
    peer.host_transport.close();

    // --- Part B (Real HostService): Delta ACK does not clear Host candidate_deadline, AND
    //     120ms candidate age gate holds back further candidate P-frames while IDR is unacked (`F-002` + `F-010`) ---
    let hw_handle_slot: Arc<Mutex<Option<MockHwVideoHandle>>> = Arc::new(Mutex::new(None));
    let slot_c = Arc::clone(&hw_handle_slot);
    let factory: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        let (enc, handle) = MockHwVideoEncoder::new(cfg);
        handle.set_static_mode(true);
        // Script IDR (seq 1) followed by one P-frame (seq 2).
        handle.push_action(MockHwAction::EmitFrame {
            is_keyframe: true,
            discontinuity: false,
            payload_bytes: 256,
            override_profile: None,
            override_dims: None,
            corrupt_payload: false,
        });
        handle.push_action(MockHwAction::EmitFrame {
            is_keyframe: false,
            discontinuity: false,
            payload_bytes: 256,
            override_profile: None,
            override_dims: None,
            corrupt_payload: false,
        });
        *slot_c.lock().unwrap() = Some(handle);
        Ok(Box::new(enc))
    });

    let mut rig = start_hw_test_rig(
        vec![small_display_60()],
        TargetFps::Fps60,
        None,
        Some(Duration::from_millis(500)),
        factory,
    )
    .await;
    rig.session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            standard_profiles(),
            standard_modes(),
        )
        .await
        .unwrap();

    let (g_idr, seq_idr, _) = wait_for_slhv(&rig.session, Duration::from_secs(2))
        .await
        .expect("candidate IDR");
    let (g_p, seq_p, _) = wait_for_slhv(&rig.session, Duration::from_secs(2))
        .await
        .expect("candidate delta P-frame");
    assert_eq!((g_idr, seq_idr), (2, 1));
    assert_eq!((g_p, seq_p), (2, 2));

    // ACK ONLY delta (2, 2): inflight_seqs.len() drops to 1 (< hw_limit), while IDR (2, 1) stays unacked!
    rig.session.on_hw_frame_acked(2, 2).await.unwrap();
    assert_eq!(rig.session.active_pipeline_state().0, VideoPipelineKind::Tile);

    // Wait 160ms (> 120ms candidate age gate, < 500ms candidate timeout) and push a 3rd P-frame!
    tokio::time::sleep(Duration::from_millis(160)).await;
    hw_handle_slot
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .push_action(MockHwAction::EmitFrame {
            is_keyframe: false,
            discontinuity: false,
            payload_bytes: 256,
            override_profile: None,
            override_dims: None,
            corrupt_payload: false,
        });
    assert!(
        wait_for_slhv(&rig.session, Duration::from_millis(90))
            .await
            .is_none(),
        "F-010: candidate 120ms frame-age gate must block candidate P-frames while IDR is unacked >120ms"
    );

    // Wait for the 500ms candidate timeout -> Host MUST still fall back to Tile because delta (2,2) did NOT satisfy candidate_idr_seq==1!
    let fallback_gen = recv_event_matching(&mut rig.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged {
            generation,
            active: VideoPipelineKind::Tile,
            ..
        } if *generation > 2 => Some(*generation),
        _ => None,
    })
    .await
    .expect("F-002: Host must still time out and fall back to Tile when only delta frame was ACKed");
    assert!(fallback_gen > 2);

    rig.session.close(SessionCloseReason::UserDisconnected).await;
    rig.host.shutdown().await;
}

// ===========================================================================
// Test 11: HwVideoQueue 200ms Background Expiry With 0 Bridge Credits
//          & Deferred Throttled Rollover After 250ms (`F-004`)
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_queue_200ms_background_expiry_without_credits_and_deferred_throttled_rollover() {
    let mut peer = start_raw_host_peer(vec![small_display_60()]).await;
    peer.session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            standard_profiles(),
            standard_modes(),
        )
        .await
        .unwrap();
    let _: ControlMessage = read_framed_async(&mut peer.ctrl_recv, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();

    // Announce gen 2 HwH264 and enqueue 1 packet, then NEVER call take_slhv_packet (0 bridge credits!).
    write_framed_async(
        &mut peer.ctrl_send,
        &ControlMessage::VideoPipelineState {
            generation: 2,
            active: VideoPipelineKind::HwH264,
            codec: Some(VideoCodecKind::H264),
            applied_fps: 60,
            coded_width: 256,
            coded_height: 192,
            display_id: 0,
            reason: None,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    recv_event_matching(&mut peer.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged { generation: 2, .. } => Some(()),
        _ => None,
    })
    .await
    .unwrap();

    let prof = standard_profiles()[0];
    peer.session
        .validate_and_enqueue_hw_packet(make_hw_packet(2, 1, true, prof))
        .unwrap();
    assert_eq!(peer.session.peek_slhv_generation(), Some(2));

    // Wait for background expiry (~200ms) WITHOUT touching take_slhv_packet!
    let kf_gen2 = tokio::time::timeout(Duration::from_millis(600), async {
        loop {
            let msg: ControlMessage =
                read_framed_async(&mut peer.ctrl_recv, MAX_CONTROL_FRAME_BYTES)
                    .await
                    .unwrap();
            if let ControlMessage::RequestKeyframe { generation } = msg {
                break generation;
            }
        }
    })
    .await
    .expect("200ms HwVideoQueue expiry must send RequestKeyframe even with 0 bridge credits");
    assert_eq!(kf_gen2, 2);
    assert_eq!(
        peer.session.peek_slhv_generation(),
        None,
        "expired packet must be flushed from HwVideoQueue"
    );

    // Immediately announce gen 3 while 250ms throttle is active, then trigger a throttled rollover!
    write_framed_async(
        &mut peer.ctrl_send,
        &ControlMessage::VideoPipelineState {
            generation: 3,
            active: VideoPipelineKind::HwH264,
            codec: Some(VideoCodecKind::H264),
            applied_fps: 60,
            coded_width: 256,
            coded_height: 192,
            display_id: 0,
            reason: None,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    recv_event_matching(&mut peer.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged { generation: 3, .. } => Some(()),
        _ => None,
    })
    .await
    .unwrap();

    // Trigger rollover immediately (< 50ms since previous RequestKeyframe -> throttled & latched!).
    peer.session.on_hw_bridge_reattach();

    // Must NOT arrive immediately while inside 250ms throttle window, then MUST arrive once 250ms elapses!
    let t_start = std::time::Instant::now();
    let kf_gen3 = tokio::time::timeout(Duration::from_millis(700), async {
        loop {
            let msg: ControlMessage =
                read_framed_async(&mut peer.ctrl_recv, MAX_CONTROL_FRAME_BYTES)
                    .await
                    .unwrap();
            if let ControlMessage::RequestKeyframe { generation } = msg {
                break generation;
            }
        }
    })
    .await
    .expect("deferred throttled RequestKeyframe(gen=3) must fire automatically once 250ms elapses");
    assert_eq!(kf_gen3, 3);
    assert!(
        t_start.elapsed() >= Duration::from_millis(120),
        "throttled rollover must wait for the 250ms interval before sending (elapsed={:?})",
        t_start.elapsed()
    );

    // Verify pending_rollover_gen is cleared when a newer VideoPipelineState arrives before 250ms elapses!
    write_framed_async(
        &mut peer.ctrl_send,
        &ControlMessage::VideoPipelineState {
            generation: 4,
            active: VideoPipelineKind::HwH264,
            codec: Some(VideoCodecKind::H264),
            applied_fps: 60,
            coded_width: 256,
            coded_height: 192,
            display_id: 0,
            reason: None,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    recv_event_matching(&mut peer.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged { generation: 4, .. } => Some(()),
        _ => None,
    })
    .await
    .unwrap();
    // Latch throttled rollover for gen 4, then immediately confirm gen 5 before throttle expires:
    peer.session.on_hw_bridge_reattach();
    write_framed_async(
        &mut peer.ctrl_send,
        &ControlMessage::VideoPipelineState {
            generation: 5,
            active: VideoPipelineKind::HwH264,
            codec: Some(VideoCodecKind::H264),
            applied_fps: 60,
            coded_width: 256,
            coded_height: 192,
            display_id: 0,
            reason: None,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    recv_event_matching(&mut peer.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged { generation: 5, .. } => Some(()),
        _ => None,
    })
    .await
    .unwrap();

    let spurious = tokio::time::timeout(Duration::from_millis(320), async {
        loop {
            let msg: ControlMessage =
                read_framed_async(&mut peer.ctrl_recv, MAX_CONTROL_FRAME_BYTES)
                    .await
                    .unwrap();
            if let ControlMessage::RequestKeyframe { generation } = msg {
                break generation;
            }
        }
    })
    .await;
    assert!(
        spurious.is_err(),
        "confirming newer generation > pending_rollover_gen must cancel deferred RequestKeyframe, got {spurious:?}"
    );

    peer.session
        .close(SessionCloseReason::UserDisconnected)
        .await;
    peer.host_transport.close();
}

// ===========================================================================
// Test 12: HwSecureDesktopPaused -> Tile Fallback Restores Active + Cursor,
//          Monotonic Tile frame_seq, Inline Smooth Bitrate, & Host Geometry Reject
//          (`F-003` + `F-005` + `F-006` + `F-007`)
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hw_paused_to_tile_restores_cursor_monotonic_seq_inline_smooth_and_host_geom_reject() {
    // --- Part A: HwSecureDesktopPaused -> Tile fallback restores Active + unpauses cursor + monotonic Tile frame_seq ---
    let call_idx = Arc::new(AtomicUsize::new(0));
    let handles: Arc<Mutex<Vec<MockHwVideoHandle>>> = Arc::new(Mutex::new(Vec::new()));
    let call_idx_c = Arc::clone(&call_idx);
    let handles_c = Arc::clone(&handles);
    let factory: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        let idx = call_idx_c.fetch_add(1, Ordering::SeqCst);
        if idx >= 1 {
            // Stay paused on HW retries so fallback to Tile happens directly from HwSecureDesktopPaused!
            return Err(HwVideoError::SecureDesktopPaused);
        }
        let (enc, handle) = MockHwVideoEncoder::new(cfg);
        handles_c.lock().unwrap().push(handle);
        Ok(Box::new(enc))
    });

    let mut rig = start_hw_test_rig(
        vec![small_display_60()],
        TargetFps::Fps60,
        None,
        Some(Duration::from_secs(3)),
        factory,
    )
    .await;

    // Observe initial Tile SLVF frame_seq before upgrading to HW
    let init_slvf = wait_for_slvf_generation(&rig.session, 1, Duration::from_secs(2))
        .await
        .expect("initial Tile SLVF");
    let seq_before_hw = u64::from_le_bytes(init_slvf[4..12].try_into().unwrap());
    assert!(seq_before_hw >= 1);

    rig.session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            standard_profiles(),
            standard_modes(),
        )
        .await
        .unwrap();
    let (hw_gen, idr_seq, _) = wait_for_slhv(&rig.session, Duration::from_secs(3))
        .await
        .expect("HW IDR");
    rig.session.on_hw_frame_acked(hw_gen, idr_seq).await.unwrap();
    assert_eq!(rig.session.active_pipeline_state().0, VideoPipelineKind::HwH264);

    // F-005: Toggle Auto -> Smooth inline bitrate update without dropping generation!
    let hw_handle = handles.lock().unwrap()[0].clone();
    let bitrate_before = hw_handle.last_bitrate_bps();
    rig.session
        .set_quality_mode(QualityMode::Smooth)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while hw_handle.last_bitrate_bps() == bitrate_before {
            if let Some((g, s, _)) = rig.session.take_slhv_packet() {
                let _ = rig.session.on_hw_frame_acked(g, s).await;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("SetQualityMode(Smooth) must update HW encoder bitrate live");
    assert!(
        hw_handle.last_bitrate_bps() < bitrate_before,
        "Smooth mode must lower HW target bitrate without restarting encoder"
    );
    assert_eq!(
        rig.session.active_pipeline_state().2,
        hw_gen,
        "Auto->Smooth must keep same HW generation without aborting stream"
    );

    // F-006: Enter HwSecureDesktopPaused, verify cursor is paused, then fall back to Tile via CrispText!
    hw_handle.push_action(MockHwAction::Error(HwVideoError::SecureDesktopPaused));
    assert!(
        recv_event_matching(&mut rig.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
            CoreEvent::CaptureStatusChanged {
                status: CaptureStatus::SecureDesktopPaused,
                ..
            } => Some(()),
            _ => None,
        })
        .await
        .is_some(),
        "must enter CaptureStatus::SecureDesktopPaused"
    );

    // Push a distinct cursor shape while paused -> must NOT be emitted while cursor_paused == true!
    rig.cursor_capturer
        .push_shape(true, 4, 4, 1, 1, vec![0xCC; 4 * 4 * 4]);
    assert!(
        recv_event_matching(&mut rig.ctrl_ev_rx, Duration::from_millis(80), |e| match e {
            CoreEvent::CursorShapeUpdated(_) => Some(()),
            _ => None,
        })
        .await
        .is_none(),
        "cursor polling must stay paused during HwSecureDesktopPaused"
    );

    // Fall back from HwSecureDesktopPaused -> Tile via CrispText!
    rig.session
        .set_quality_mode(QualityMode::CrispText)
        .await
        .unwrap();

    // Must receive BOTH CaptureStatusChanged(Active) AND CursorShapeUpdated (proving cursor unpaused)!
    let mut saw_active = false;
    let mut saw_cursor = false;
    let mut fallback_tile_gen = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !(saw_active && saw_cursor && fallback_tile_gen.is_some())
        && tokio::time::Instant::now() < deadline
    {
        let rem = deadline - tokio::time::Instant::now();
        if let Ok(Some(ev)) = tokio::time::timeout(rem, rig.ctrl_ev_rx.recv()).await {
            match ev {
                CoreEvent::CaptureStatusChanged {
                    status: CaptureStatus::Active,
                    ..
                } => saw_active = true,
                CoreEvent::CursorShapeUpdated(_) => saw_cursor = true,
                CoreEvent::VideoPipelineChanged {
                    generation,
                    active: VideoPipelineKind::Tile,
                    ..
                } if generation > hw_gen => fallback_tile_gen = Some(generation),
                _ => {}
            }
        }
    }
    assert!(
        saw_active,
        "F-006: HwSecureDesktopPaused -> Tile fallback must emit CaptureStatus::Active on first Tile capture"
    );
    assert!(
        saw_cursor,
        "F-006: HwSecureDesktopPaused -> Tile fallback must clear cursor_paused so cursor polling resumes"
    );

    // F-003: Replacement Tile SLVF frame_seq must remain strictly monotonic (> seq_before_hw)!
    let resumed_slvf = wait_for_slvf_generation(
        &rig.session,
        fallback_tile_gen.unwrap(),
        Duration::from_secs(2),
    )
    .await
    .expect("resumed Tile SLVF");
    let seq_after_fallback = u64::from_le_bytes(resumed_slvf[4..12].try_into().unwrap());
    assert!(
        seq_after_fallback > seq_before_hw,
        "Tile frame_seq must increase monotonically across TileEncoder recreation (before={seq_before_hw}, after={seq_after_fallback})"
    );

    rig.session.close(SessionCloseReason::UserDisconnected).await;
    rig.host.shutdown().await;

    // --- Part B (F-007 Host pre-transmit geometry rejection): Encoder emits 320x240 when negotiated 256x192 ---
    let bad_geom_factory: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        let (enc, handle) = MockHwVideoEncoder::new(cfg);
        handle.push_action(MockHwAction::EmitFrame {
            is_keyframe: true,
            discontinuity: false,
            payload_bytes: 256,
            override_profile: None,
            override_dims: Some((320, 240)),
            corrupt_payload: false,
        });
        Ok(Box::new(enc))
    });
    let mut rig_geom = start_hw_test_rig(
        vec![small_display_60()],
        TargetFps::Fps60,
        None,
        Some(Duration::from_secs(2)),
        bad_geom_factory,
    )
    .await;
    rig_geom
        .session
        .negotiate_video_pipeline(
            Some(VideoCodecKind::H264),
            standard_profiles(),
            standard_modes(),
        )
        .await
        .unwrap();
    let cand_g = recv_event_matching(&mut rig_geom.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged {
            generation,
            active: VideoPipelineKind::HwH264,
            ..
        } => Some(*generation),
        _ => None,
    })
    .await
    .expect("candidate HwH264 announced");
    let fb_g = recv_event_matching(&mut rig_geom.ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::VideoPipelineChanged {
            generation,
            active: VideoPipelineKind::Tile,
            ..
        } if *generation > cand_g => Some(*generation),
        _ => None,
    })
    .await
    .expect("F-007: Host must reject mismatched frame geometry (320x240 vs 256x192) and restore Tile");
    assert!(fb_g > cand_g);
    assert!(
        rig_geom.session.take_slhv_packet().is_none(),
        "Host must not transmit geometry-mismatched HW packet"
    );

    rig_geom
        .session
        .close(SessionCloseReason::UserDisconnected)
        .await;
    rig_geom.host.shutdown().await;
}

// ===========================================================================
// Raw QUIC Client -> Real HostService Helper & Test 13 (`F-012`)
// ===========================================================================

struct RawClientToRealHost {
    _host_dir: tempfile::TempDir,
    _ctrl_dir: tempfile::TempDir,
    host: HostService,
    ctrl_transport: QuicTransport,
    conn: sl_transport::PeerConnection,
    ctrl_send: sl_transport::quinn::SendStream,
    ctrl_rx: mpsc::UnboundedReceiver<ControlMessage>,
    ctrl_reader_task: tokio::task::JoinHandle<()>,
}

async fn start_real_host_raw_client(
    displays: Vec<DisplayInfo>,
    hw_candidate_timeout: Option<Duration>,
    hw_factory: HwVideoFactory,
) -> RawClientToRealHost {
    let host_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();
    let host_id = DeviceIdentity::load_or_generate(host_dir.path()).unwrap();
    let ctrl_id = DeviceIdentity::load_or_generate(ctrl_dir.path()).unwrap();

    let host_transport = loopback_transport(&host_id, None);
    let host_addr = host_transport.local_addr().unwrap();
    let ctrl_transport = loopback_transport(&ctrl_id, None);

    let mut trust = TrustedPeerStore::load(host_dir.path().join("trusted_peers.json")).unwrap();
    trust
        .trust(TrustedPeerRecord {
            device_id: ctrl_id.device_id.clone(),
            display_name: "RawController".into(),
            os_kind: OsKind::Windows,
            trusted_at_unix: 100,
            last_connected_at_unix: 100,
            last_ip: "127.0.0.1".into(),
        })
        .unwrap();

    let capturer = ObservableCapturer::new(displays);
    let cursor_capturer = ObservableCursorCapturer::new();
    let injector = Arc::new(Mutex::new(MockInjector::new()));
    let (host_ev_tx, _host_ev_rx) = mpsc::channel(64);

    let host = HostService::start_with_backends(
        HostServiceConfig {
            identity: host_id,
            display_name: "Host-F012".into(),
            os_kind: OsKind::Windows,
            accepting_connections: true,
            initial_target_fps: TargetFps::Fps60,
            initial_quality: QualityMode::Auto,
            initial_resolution: ResolutionPreset::Logical1x,
            initial_clipboard_enabled: false,
            hw_video_factory: Some(hw_factory),
            hw_supported_codecs_override: Some(vec![VideoCodecKind::H264]),
            hw_candidate_timeout,
        },
        HostBackends {
            transport: host_transport,
            trusted_store: trust,
            allowed_roots: AllowedRootsPolicy::new(
                vec![host_dir.path().to_path_buf()],
                host_dir.path().join("recv"),
            )
            .unwrap(),
            capturer: Box::new(capturer),
            cursor_capturer: Box::new(cursor_capturer),
            injector: Box::new(injector),
            clipboard: Box::new(MockClipboard::new()),
            clock: Arc::new(SystemClock::new()),
        },
        host_ev_tx,
    )
    .await
    .unwrap();

    let conn = ctrl_transport.connect(host_addr).await.unwrap();
    let (mut ctrl_send, mut ctrl_recv) = conn.open_typed_bi(StreamKind::Control).await.unwrap();

    write_framed_async(
        &mut ctrl_send,
        &ControlMessage::AuthHello(AuthHello {
            protocol_version: PROTOCOL_VERSION,
            display_name: "RawController".into(),
            os_kind: OsKind::Windows,
            max_texture_size: 4096,
            requested_clipboard: false,
        }),
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();

    let decision: ControlMessage = tokio::time::timeout(
        Duration::from_secs(3),
        read_framed_async(&mut ctrl_recv, MAX_CONTROL_FRAME_BYTES),
    )
    .await
    .expect("AuthDecision timeout")
    .expect("AuthDecision decode");
    assert!(
        matches!(decision, ControlMessage::AuthDecision(AuthDecision::Accepted { .. })),
        "expected Accepted AuthDecision, got {decision:?}"
    );

    let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
    let ctrl_reader_task = tokio::spawn(async move {
        while let Ok(msg) =
            read_framed_async::<_, ControlMessage>(&mut ctrl_recv, MAX_CONTROL_FRAME_BYTES).await
        {
            if ctrl_tx.send(msg).is_err() {
                break;
            }
        }
    });

    RawClientToRealHost {
        _host_dir: host_dir,
        _ctrl_dir: ctrl_dir,
        host,
        ctrl_transport,
        conn,
        ctrl_send,
        ctrl_rx,
        ctrl_reader_task,
    }
}

async fn accept_next_uni(
    conn: &sl_transport::PeerConnection,
) -> Result<(StreamKind, sl_transport::quinn::RecvStream), sl_transport::TransportError> {
    loop {
        match conn.accept_typed_uni().await {
            Ok(s) => return Ok(s),
            Err(sl_transport::TransportError::ReadExact(
                sl_transport::quinn::ReadExactError::FinishedEarly(_),
            )) => continue,
            Err(sl_transport::TransportError::ReadExact(
                sl_transport::quinn::ReadExactError::ReadError(ref e),
            )) if !matches!(e, sl_transport::quinn::ReadError::ConnectionLost(_)) => continue,
            Err(e) => return Err(e),
        }
    }
}

async fn recv_ctrl_matching<F, T>(
    rx: &mut mpsc::UnboundedReceiver<ControlMessage>,
    timeout: Duration,
    mut pred: F,
) -> Option<T>
where
    F: FnMut(&ControlMessage) -> Option<T>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        match tokio::time::timeout(deadline - now, rx.recv()).await {
            Ok(Some(msg)) => {
                if let Some(found) = pred(&msg) {
                    return Some(found);
                }
            }
            _ => return None,
        }
    }
}

// ===========================================================================
// Test 13: Peer-Stopped Media Uni Stream Rolls Over Without Halting Host Video
//          and Preserves Uncommitted Candidate Deadline (`F-012`)
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_stopped_hw_stream_rolls_over_and_recovers_without_halting_session() {
    // --- Part A: Tile + Committed HwH264 stream stopped BEFORE RequestKeyframe -> replacement IDR on same session ---
    let hw_handle_slot: Arc<Mutex<Option<MockHwVideoHandle>>> = Arc::new(Mutex::new(None));
    let slot_a = Arc::clone(&hw_handle_slot);
    let factory_a: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        let (enc, handle) = MockHwVideoEncoder::new(cfg);
        handle.set_static_mode(true);
        *slot_a.lock().unwrap() = Some(handle);
        Ok(Box::new(enc))
    });

    let mut client = start_real_host_raw_client(
        vec![small_display_60()],
        Some(Duration::from_secs(3)),
        factory_a,
    )
    .await;

    // 1) Verify initial Tile `VideoUni` peer STOP_SENDING rolls over cleanly instead of halting Host video.
    let init_tile_gen = recv_ctrl_matching(&mut client.ctrl_rx, Duration::from_secs(2), |m| match m
    {
        ControlMessage::VideoPipelineState {
            generation,
            active: VideoPipelineKind::Tile,
            ..
        } => Some(*generation),
        _ => None,
    })
    .await
    .expect("initial Tile VideoPipelineState");
    assert_eq!(init_tile_gen, 1);

    let (tile_kind_1, mut tile_recv_1) =
        tokio::time::timeout(Duration::from_secs(2), accept_next_uni(&client.conn))
            .await
            .expect("initial Tile uni stream timeout")
            .expect("initial Tile uni stream");
    assert_eq!(tile_kind_1, StreamKind::VideoUni);
    let tile_pkt_1: VideoFramePacket = tokio::time::timeout(
        Duration::from_secs(2),
        read_framed_async(&mut tile_recv_1, MAX_VIDEO_FRAME_BYTES),
    )
    .await
    .expect("initial Tile packet timeout")
    .expect("initial Tile packet");
    assert_eq!(tile_pkt_1.generation, 1);

    tile_recv_1.stop(0u32.into()).unwrap();

    let rolled_tile_gen =
        recv_ctrl_matching(&mut client.ctrl_rx, Duration::from_secs(2), |m| match m {
            ControlMessage::VideoPipelineState {
                generation,
                active: VideoPipelineKind::Tile,
                ..
            } if *generation > init_tile_gen => Some(*generation),
            _ => None,
        })
        .await
        .expect("peer-stopped VideoUni must roll over Tile generation instead of halting");
    assert!(rolled_tile_gen > init_tile_gen);

    let (tile_kind_2, mut tile_recv_2) =
        tokio::time::timeout(Duration::from_secs(2), accept_next_uni(&client.conn))
            .await
            .expect("replacement Tile uni stream timeout")
            .expect("replacement Tile uni stream");
    assert_eq!(tile_kind_2, StreamKind::VideoUni);
    let tile_pkt_2: VideoFramePacket = tokio::time::timeout(
        Duration::from_secs(2),
        read_framed_async(&mut tile_recv_2, MAX_VIDEO_FRAME_BYTES),
    )
    .await
    .expect("replacement Tile packet timeout")
    .expect("replacement Tile packet");
    assert!(tile_pkt_2.generation >= rolled_tile_gen);
    assert!(
        tile_pkt_2.is_keyframe,
        "replacement Tile stream after peer stop must begin with a keyframe"
    );

    // 2) Upgrade the SAME live session to HwH264.
    write_framed_async(
        &mut client.ctrl_send,
        &ControlMessage::SetVideoPipeline {
            preferred_codec: Some(VideoCodecKind::H264),
            accepted_profiles: standard_profiles(),
            supported_modes: standard_modes(),
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();

    let hw_gen_1 = recv_ctrl_matching(&mut client.ctrl_rx, Duration::from_secs(3), |m| match m {
        ControlMessage::VideoPipelineState {
            generation,
            active: VideoPipelineKind::HwH264,
            ..
        } if *generation > rolled_tile_gen => Some(*generation),
        _ => None,
    })
    .await
    .expect("Host must announce HwH264 generation");

    let mut hw_recv_1 = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (kind, recv) = accept_next_uni(&client.conn).await.unwrap();
            if kind == StreamKind::HwVideoUni {
                break recv;
            }
        }
    })
    .await
    .expect("active HwVideoUni stream must open");

    let idr_1: HwVideoPacket = tokio::time::timeout(
        Duration::from_secs(2),
        read_framed_async(&mut hw_recv_1, MAX_HW_VIDEO_WIRE_BYTES),
    )
    .await
    .expect("initial HW IDR timeout")
    .expect("initial HW IDR decode");
    assert_eq!(idr_1.generation, hw_gen_1);
    assert_eq!(idr_1.frame_seq, 1);
    assert!(idr_1.is_keyframe);
    let sps_1 = parse_avcc_sps_info(idr_1.codec_config.as_deref().expect("IDR avcC"))
        .expect("valid initial IDR SPS");
    assert_eq!((sps_1.coded_width, sps_1.coded_height), (256, 192));

    // Commit gen hw_gen_1 so Host enters steady-state HW streaming.
    write_framed_async(
        &mut client.ctrl_send,
        &ControlMessage::VideoAck {
            generation: hw_gen_1,
            frame_seq: 1,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;

    // 3) Send QUIC STOP_SENDING on the active HwVideoUni stream BEFORE delivering RequestKeyframe,
    //    and force Host to write onto the stopped stream first.
    let hw_handle = hw_handle_slot
        .lock()
        .unwrap()
        .clone()
        .expect("MockHwVideoHandle created");
    assert_eq!(hw_handle.force_keyframe_count(), 0);

    hw_recv_1.stop(0u32.into()).unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            hw_handle.push_action(MockHwAction::EmitFrame {
                is_keyframe: false,
                discontinuity: false,
                payload_bytes: 256,
                override_profile: None,
                override_dims: None,
                corrupt_payload: false,
            });
            for _ in 0..8 {
                if hw_handle.force_keyframe_count() >= 1 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    })
    .await
    .expect("Host must observe WriteError::Stopped and roll over with force_keyframe BEFORE RequestKeyframe");
    assert!(
        !hw_handle.is_stopped(),
        "Host must keep HW encoder & media loop alive on peer-stopped stream"
    );

    // 4) Now deliver the delayed RequestKeyframe for the stopped generation on the same session.
    write_framed_async(
        &mut client.ctrl_send,
        &ControlMessage::RequestKeyframe {
            generation: hw_gen_1,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();

    let hw_gen_2 = recv_ctrl_matching(&mut client.ctrl_rx, Duration::from_secs(2), |m| match m {
        ControlMessage::VideoPipelineState {
            generation,
            active: VideoPipelineKind::HwH264,
            ..
        } if *generation > hw_gen_1 => Some(*generation),
        _ => None,
    })
    .await
    .expect("Host must announce replacement HwH264 generation on the same session");
    assert_eq!(
        hw_gen_2,
        hw_gen_1 + 1,
        "delayed RequestKeyframe for stopped generation must deduplicate cleanly"
    );

    let (repl_kind, mut hw_recv_2) =
        tokio::time::timeout(Duration::from_secs(2), accept_next_uni(&client.conn))
            .await
            .expect("replacement HwVideoUni stream timeout")
            .expect("replacement HwVideoUni stream");
    assert_eq!(repl_kind, StreamKind::HwVideoUni);

    let idr_2: HwVideoPacket = tokio::time::timeout(
        Duration::from_secs(2),
        read_framed_async(&mut hw_recv_2, MAX_HW_VIDEO_WIRE_BYTES),
    )
    .await
    .expect("replacement HW IDR timeout")
    .expect("replacement HW IDR decode");
    assert_eq!(idr_2.generation, hw_gen_2);
    assert_eq!(idr_2.frame_seq, 1);
    assert!(idr_2.is_keyframe, "replacement stream must start with a valid IDR");
    let sps_2 = parse_avcc_sps_info(idr_2.codec_config.as_deref().expect("replacement IDR avcC"))
        .expect("valid replacement IDR SPS");
    assert_eq!((sps_2.coded_width, sps_2.coded_height), (256, 192));
    assert!(!idr_2.data.is_empty());

    // 5) ACK replacement IDR and verify steady-state delta frames continue flowing on the same session.
    write_framed_async(
        &mut client.ctrl_send,
        &ControlMessage::VideoAck {
            generation: hw_gen_2,
            frame_seq: 1,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    hw_handle.push_action(MockHwAction::EmitFrame {
        is_keyframe: false,
        discontinuity: false,
        payload_bytes: 256,
        override_profile: None,
        override_dims: None,
        corrupt_payload: false,
    });
    let delta_2: HwVideoPacket = tokio::time::timeout(
        Duration::from_secs(2),
        read_framed_async(&mut hw_recv_2, MAX_HW_VIDEO_WIRE_BYTES),
    )
    .await
    .expect("steady-state delta after peer-stopped recovery timeout")
    .expect("steady-state delta decode");
    assert_eq!(delta_2.generation, hw_gen_2);
    assert_eq!(delta_2.frame_seq, 2);
    assert!(!delta_2.is_keyframe);

    client.conn.close(0, b"test done");
    client.ctrl_reader_task.abort();
    client.ctrl_transport.close();
    client.host.shutdown().await;

    // --- Part B: Repeated peer-stopped rollovers on an uncommitted candidate MUST preserve candidate_deadline ---
    let cand_handle_slot: Arc<Mutex<Option<MockHwVideoHandle>>> = Arc::new(Mutex::new(None));
    let slot_b = Arc::clone(&cand_handle_slot);
    let factory_b: HwVideoFactory = Arc::new(move |cfg: HwVideoConfig| {
        let (enc, handle) = MockHwVideoEncoder::new(cfg);
        handle.set_static_mode(true);
        *slot_b.lock().unwrap() = Some(handle);
        Ok(Box::new(enc))
    });

    let mut client_b = start_real_host_raw_client(
        vec![small_display_60()],
        Some(Duration::from_millis(550)),
        factory_b,
    )
    .await;

    write_framed_async(
        &mut client_b.ctrl_send,
        &ControlMessage::SetVideoPipeline {
            preferred_codec: Some(VideoCodecKind::H264),
            accepted_profiles: standard_profiles(),
            supported_modes: standard_modes(),
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();

    let cand_gen = recv_ctrl_matching(&mut client_b.ctrl_rx, Duration::from_secs(2), |m| match m {
        ControlMessage::VideoPipelineState {
            generation,
            active: VideoPipelineKind::HwH264,
            ..
        } => Some(*generation),
        _ => None,
    })
    .await
    .expect("candidate HwH264 generation announced");

    let mut cur_hw_recv: Option<sl_transport::quinn::RecvStream> =
        Some(tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let (kind, mut recv) = accept_next_uni(&client_b.conn).await.unwrap();
                if kind == StreamKind::HwVideoUni {
                    let pkt: HwVideoPacket =
                        read_framed_async(&mut recv, MAX_HW_VIDEO_WIRE_BYTES)
                            .await
                            .unwrap();
                    assert_eq!(pkt.generation, cand_gen);
                    assert!(pkt.is_keyframe);
                    break recv;
                }
            }
        })
        .await
        .expect("candidate HwVideoUni stream + initial IDR"));

    let cand_handle = cand_handle_slot
        .lock()
        .unwrap()
        .clone()
        .expect("candidate MockHwVideoHandle created");

    let mut last_hw_gen = cand_gen;
    let mut rolled_hw_idrs = 0usize;
    let mut fallback_tile_gen: Option<u32> = None;

    // Repeatedly stop each uncommitted HwVideoUni stream well inside the 550ms candidate window.
    // If peer-stopped rollover reset `candidate_deadline`, fallback to Tile would be starved forever.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Some(mut recv) = cur_hw_recv.take() {
            let _ = recv.stop(0u32.into());
            tokio::time::sleep(Duration::from_millis(25)).await;
            cand_handle.push_action(MockHwAction::EmitFrame {
                is_keyframe: false,
                discontinuity: false,
                payload_bytes: 256,
                override_profile: None,
                override_dims: None,
                corrupt_payload: false,
            });
        }

        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(rem.min(Duration::from_millis(70)), accept_next_uni(&client_b.conn))
            .await
        {
            Ok(Ok((StreamKind::HwVideoUni, mut next_hw_recv))) => {
                match tokio::time::timeout(
                    Duration::from_millis(400),
                    read_framed_async::<_, HwVideoPacket>(&mut next_hw_recv, MAX_HW_VIDEO_WIRE_BYTES),
                )
                .await
                {
                    Ok(Ok(pkt)) => {
                        assert!(pkt.is_keyframe, "peer-stopped rollover must emit a fresh IDR");
                        assert!(pkt.generation > last_hw_gen);
                        assert!(pkt.codec_config.is_some());
                        last_hw_gen = pkt.generation;
                        rolled_hw_idrs += 1;
                        cur_hw_recv = Some(next_hw_recv);
                    }
                    _ => {
                        // Candidate timeout fired while Host opened the new stream and reset it for Tile fallback.
                    }
                }
            }
            Ok(Ok((StreamKind::VideoUni, mut tile_recv))) => {
                if let Ok(Ok(tile_pkt)) = tokio::time::timeout(
                    Duration::from_secs(1),
                    read_framed_async::<_, VideoFramePacket>(&mut tile_recv, MAX_VIDEO_FRAME_BYTES),
                )
                .await
                {
                    if tile_pkt.generation > last_hw_gen {
                        assert!(
                            tile_pkt.is_keyframe,
                            "Tile fallback stream after preserved candidate timeout must start with a keyframe"
                        );
                        let announced = recv_ctrl_matching(
                            &mut client_b.ctrl_rx,
                            Duration::from_secs(1),
                            |m| match m {
                                ControlMessage::VideoPipelineState {
                                    generation,
                                    active: VideoPipelineKind::Tile,
                                    ..
                                } if *generation == tile_pkt.generation => Some(*generation),
                                _ => None,
                            },
                        )
                        .await;
                        assert_eq!(announced, Some(tile_pkt.generation));
                        fallback_tile_gen = Some(tile_pkt.generation);
                        break;
                    }
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) => break,
            Err(_) => {
                // Retry pushing a P-frame in case STOP_SENDING arrived after the prior write.
                cand_handle.push_action(MockHwAction::EmitFrame {
                    is_keyframe: false,
                    discontinuity: false,
                    payload_bytes: 256,
                    override_profile: None,
                    override_dims: None,
                    corrupt_payload: false,
                });
            }
        }
    }

    assert!(
        rolled_hw_idrs >= 1,
        "at least one peer-stopped rollover IDR must occur before candidate timeout (got {rolled_hw_idrs})"
    );
    assert!(
        fallback_tile_gen.is_some(),
        "F-012: peer-stopped rollovers must preserve candidate_deadline so uncommitted HW still falls back to Tile"
    );

    client_b.conn.close(0, b"test done");
    client_b.ctrl_reader_task.abort();
    client_b.ctrl_transport.close();
    client_b.host.shutdown().await;
}
