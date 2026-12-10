use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use sha2::{Digest, Sha256};
use sl_capture::{
    CaptureError, CapturedFrame, MockCapturer, MockCursorCapturer, ScreenCapturer,
};
use sl_clipboard::{ClipboardBackend, ClipboardContent, ClipboardError, MockClipboard};
use sl_core::{
    AppPreferences, ControllerConfig, ControllerSession, ControllerSessionState, CoreError,
    CoreEvent, CoreRuntime, CoreRuntimeHooks, HostApprovalDecision, HostBackends,
    HostConfirmAction, HostIdentityPromptKind, HostService, HostServiceConfig, ManualClock,
    SystemClock, TransferItemState,
};
use sl_identity::{
    DeviceIdentity, HostSelection, KnownHostRecord, KnownHostStore, TrustedPeerRecord,
    TrustedPeerStore,
};
use sl_input::{InjectedEvent, MockInjector};
use sl_protocol::{
    encode_frame, read_framed_async, write_framed_async, AuthDecision, AuthHello, CaptureStatus,
    ClipboardKind, ClipboardPacket, ControlMessage, DisplayInfo, DownloadKind, FileAccept,
    FileFinish, FileOffer, FileRejectReason, HostCapabilities, HostInfo, OsKind, PermissionReport,
    PhysicalKeyCode, PointerDatagram, QualityMode, RejectReason, ResolutionPreset,
    SessionCloseReason, StreamKind, TargetFps, TileEncoding, TransferDirection, VideoFramePacket,
    VideoTile, MAX_CONTROL_FRAME_BYTES, PROTOCOL_VERSION,
};
use sl_transfer::AllowedRootsPolicy;
use sl_transport::{PeerConnection, QuicTransport, QuicTransportConfig};
use tempfile::tempdir;
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// Shared mock wrappers for headless E2E observability & dynamic scripting
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct SharedCapturer {
    inner: Arc<Mutex<MockCapturer>>,
    capture_timestamps: Arc<Mutex<Vec<Instant>>>,
    fixed_pattern_frame: Arc<Mutex<Option<CapturedFrame>>>,
    next_tag: Arc<AtomicUsize>,
    tag_timestamps: Arc<Mutex<Vec<(u8, Instant)>>>,
    /// Optional scripted frames queue checked before MockCapturer's default generation.
    dynamic_queue: Arc<Mutex<VecDeque<Result<CapturedFrame, CaptureError>>>>,
}

impl SharedCapturer {
    fn new(displays: Vec<DisplayInfo>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(MockCapturer::new(displays))),
            capture_timestamps: Arc::new(Mutex::new(Vec::new())),
            fixed_pattern_frame: Arc::new(Mutex::new(None)),
            next_tag: Arc::new(AtomicUsize::new(1)),
            tag_timestamps: Arc::new(Mutex::new(Vec::new())),
            dynamic_queue: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    fn recreate_count(&self) -> usize {
        self.inner.lock().unwrap().recreate_count()
    }

    fn push_dynamic(&self, item: Result<CapturedFrame, CaptureError>) {
        self.dynamic_queue.lock().unwrap().push_back(item);
    }

    fn set_fixed_frame(&self, frame: Option<CapturedFrame>) {
        *self.fixed_pattern_frame.lock().unwrap() = frame;
    }

    fn clear_timestamps(&self) {
        self.capture_timestamps.lock().unwrap().clear();
    }

    fn timestamps(&self) -> Vec<Instant> {
        self.capture_timestamps.lock().unwrap().clone()
    }

    fn tag_timestamp(&self, tag: u8) -> Option<Instant> {
        self.tag_timestamps
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(t, _)| *t == tag)
            .map(|(_, ts)| *ts)
    }
}

impl ScreenCapturer for SharedCapturer {
    fn list_displays(&mut self) -> Result<Vec<DisplayInfo>, CaptureError> {
        self.inner.lock().unwrap().list_displays()
    }

    fn capture_frame(
        &mut self,
        display_id: u32,
        preset: ResolutionPreset,
        controller_max_texture_size: u32,
    ) -> Result<CapturedFrame, CaptureError> {
        let now = Instant::now();
        self.capture_timestamps.lock().unwrap().push(now);

        if let Some(scripted) = self.dynamic_queue.lock().unwrap().pop_front() {
            return scripted;
        }

        if let Some(fixed) = self.fixed_pattern_frame.lock().unwrap().clone() {
            return Ok(fixed);
        }

        let mut frame = self.inner.lock().unwrap().capture_frame(
            display_id,
            preset,
            controller_max_texture_size,
        )?;
        let tag = ((self.next_tag.fetch_add(1, Ordering::SeqCst) % 240) + 8) as u8;
        // Paint the entire top-left 64x64 tile uniform gray (tag, tag, tag, 255) so the tag
        // survives BOTH Lz4Rgba and lossy JPEG encoding accurately for exact frame-age timing.
        let tile_w = usize::from(frame.width).min(64);
        let tile_h = usize::from(frame.height).min(64);
        let stride = usize::from(frame.width) * 4;
        for y in 0..tile_h {
            let row = &mut frame.rgba[y * stride..y * stride + tile_w * 4];
            for px in row.as_chunks_mut::<4>().0 {
                px[0] = tag;
                px[1] = tag;
                px[2] = tag;
                px[3] = 255;
            }
        }
        self.tag_timestamps.lock().unwrap().push((tag, now));
        Ok(frame)
    }

    fn recreate(&mut self) -> Result<(), CaptureError> {
        self.inner.lock().unwrap().recreate()
    }
}

#[derive(Clone)]
struct SharedClipboard(Arc<Mutex<MockClipboard>>);

impl SharedClipboard {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(MockClipboard::new())))
    }

    fn set_local(&self, content: ClipboardContent) {
        self.0.lock().unwrap().set_local(content);
    }

    fn current(&self) -> ClipboardContent {
        self.0.lock().unwrap().current().clone()
    }
}

impl ClipboardBackend for SharedClipboard {
    fn read(&mut self) -> Result<(ClipboardContent, Option<u64>), ClipboardError> {
        self.0.lock().unwrap().read()
    }

    fn write(&mut self, content: &ClipboardContent) -> Result<Option<u64>, ClipboardError> {
        self.0.lock().unwrap().write(content)
    }
}

fn default_displays() -> Vec<DisplayInfo> {
    vec![DisplayInfo {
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
    }]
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

async fn open_raw_pending_control(
    client_transport: &QuicTransport,
    host_addr: SocketAddr,
    name: &str,
) -> (
    PeerConnection,
    sl_transport::quinn::SendStream,
    sl_transport::quinn::RecvStream,
) {
    let conn = client_transport
        .connect(host_addr)
        .await
        .expect("connect raw client");
    let (mut send, recv) = conn
        .open_typed_bi(StreamKind::Control)
        .await
        .expect("open control stream");
    let hello = ControlMessage::AuthHello(AuthHello {
        protocol_version: PROTOCOL_VERSION,
        display_name: name.to_string(),
        os_kind: OsKind::Windows,
        max_texture_size: 4096,
        requested_clipboard: true,
    });
    write_framed_async(&mut send, &hello, MAX_CONTROL_FRAME_BYTES)
        .await
        .expect("send AuthHello");
    (conn, send, recv)
}

fn make_solid_frame(display_id: u32, width: u16, height: u16, r: u8, g: u8, b: u8) -> CapturedFrame {
    let mut rgba = vec![0u8; usize::from(width) * usize::from(height) * 4];
    for px in rgba.as_chunks_mut::<4>().0 {
        px[0] = r;
        px[1] = g;
        px[2] = b;
        px[3] = 255;
    }
    CapturedFrame {
        display_id,
        width,
        height,
        rgba,
    }
}

fn make_high_entropy_frame(display_id: u32, width: u16, height: u16, seed: u32) -> CapturedFrame {
    let mut rgba = vec![0u8; usize::from(width) * usize::from(height) * 4];
    let mut x = seed.max(1);
    for px in rgba.as_chunks_mut::<4>().0 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        px[0] = (x & 0xFF) as u8;
        px[1] = ((x >> 8) & 0xFF) as u8;
        px[2] = ((x >> 16) & 0xFF) as u8;
        px[3] = 255;
    }
    CapturedFrame {
        display_id,
        width,
        height,
        rgba,
    }
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

// ===========================================================================
// Test 1: PendingApproval isolates datagrams, non-Control streams, and
//         reliable Control messages SEPARATELY
// ===========================================================================
#[tokio::test]
async fn pending_approval_isolates_datagrams_non_control_streams_and_reliable_control_separately() {
    let host_dir = tempdir().unwrap();
    let client_dir = tempdir().unwrap();

    let host_id = DeviceIdentity::load_or_generate(host_dir.path()).unwrap();
    let client_id = DeviceIdentity::load_or_generate(client_dir.path()).unwrap();

    let host_transport = loopback_transport(&host_id, None);
    let host_addr = host_transport.local_addr().unwrap();
    let client_transport = loopback_transport(&client_id, None);

    let injector = Arc::new(Mutex::new(MockInjector::new()));
    let capturer = SharedCapturer::new(default_displays());
    let host_clipboard = SharedClipboard::new();
    let (host_ev_tx, mut host_ev_rx) = mpsc::channel(64);

    let allowed_roots = AllowedRootsPolicy::new(
        vec![host_dir.path().to_path_buf()],
        host_dir.path().join("recv"),
    )
    .unwrap();
    let trusted_store = TrustedPeerStore::load(host_dir.path().join("trusted_peers.json")).unwrap();
    let clock = Arc::new(SystemClock::new());

    let host = HostService::start_with_backends(
        HostServiceConfig {
            identity: host_id,
            display_name: "Host-A".into(),
            os_kind: OsKind::Windows,
            accepting_connections: true,
            initial_target_fps: TargetFps::Fps60,
            initial_quality: QualityMode::Auto,
            initial_resolution: ResolutionPreset::Logical1x,
            initial_clipboard_enabled: true,
            hw_video_factory: None,
            hw_supported_codecs_override: None,
            hw_candidate_timeout: None,
        },
        HostBackends {
            transport: host_transport,
            trusted_store,
            allowed_roots,
            capturer: Box::new(capturer),
            cursor_capturer: Box::new(MockCursorCapturer::new()),
            injector: Box::new(Arc::clone(&injector)),
            clipboard: Box::new(host_clipboard.clone()),
            clock,
        },
        host_ev_tx,
    )
    .await
    .unwrap();

    // 1) Connect raw client -> enters PendingApproval
    let (conn, mut ctrl_send, mut ctrl_recv) =
        open_raw_pending_control(&client_transport, host_addr, "Untrusted-Client").await;

    let req = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("host should emit HostApprovalRequested");
    assert_eq!(req.device_id, client_id.device_id);

    // 1a) Pointer datagrams while PendingApproval MUST be silently dropped (connection stays alive!)
    let dg = PointerDatagram {
        display_id: 0,
        nx: 0.5,
        ny: 0.5,
        input_seq: 1,
    };
    let dg_bytes = encode_frame(&dg, 1024).unwrap();
    conn.send_datagram(Bytes::from(dg_bytes)).unwrap();

    // Verify connection is STILL alive by sending whitelisted Ping and receiving Pong
    write_framed_async(
        &mut ctrl_send,
        &ControlMessage::Ping {
            seq: 42,
            sent_unix_ms: 1000,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    let pong: ControlMessage = tokio::time::timeout(
        Duration::from_secs(2),
        read_framed_async(&mut ctrl_recv, MAX_CONTROL_FRAME_BYTES),
    )
    .await
    .expect("pong timeout")
    .expect("read pong");
    assert_eq!(
        pong,
        ControlMessage::Pong {
            seq: 42,
            echoed_unix_ms: 1000
        }
    );
    assert!(
        injector.lock().unwrap().events().is_empty(),
        "datagram during PendingApproval must NOT reach InputInjector"
    );

    // 1b) Non-Control streams (Clipboard & FileTransfer) MUST be rejected during PendingApproval
    let (mut clip_send, mut clip_recv) = conn
        .open_typed_bi(StreamKind::Clipboard)
        .await
        .expect("open clipboard stream");
    let clip_pkt = ClipboardPacket {
        kind: ClipboardKind::Text,
        sha256: sha256_bytes(b"sneaky"),
        payload: b"sneaky".to_vec(),
    };
    let _ = write_framed_async(&mut clip_send, &clip_pkt, MAX_CONTROL_FRAME_BYTES).await;
    let clip_res = tokio::time::timeout(Duration::from_secs(2), clip_recv.read_to_end(1024))
        .await
        .expect("clipboard stream rejection timeout");
    assert!(
        clip_res.is_err(),
        "Clipboard stream during PendingApproval must be rejected/reset"
    );
    assert_eq!(host_clipboard.current(), ClipboardContent::Empty);

    let (_file_send, mut file_recv) = conn
        .open_typed_bi(StreamKind::FileTransfer)
        .await
        .expect("open file stream");
    let file_res = tokio::time::timeout(Duration::from_secs(2), file_recv.read_to_end(1024))
        .await
        .expect("file stream rejection timeout");
    assert!(
        file_res.is_err(),
        "FileTransfer stream during PendingApproval must be rejected/reset"
    );

    // Verify connection is STILL alive after non-Control stream rejections via Ping/Pong
    write_framed_async(
        &mut ctrl_send,
        &ControlMessage::Ping {
            seq: 43,
            sent_unix_ms: 1001,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    let pong2: ControlMessage = tokio::time::timeout(
        Duration::from_secs(2),
        read_framed_async(&mut ctrl_recv, MAX_CONTROL_FRAME_BYTES),
    )
    .await
    .expect("pong2 timeout")
    .expect("read pong2");
    assert_eq!(
        pong2,
        ControlMessage::Pong {
            seq: 43,
            echoed_unix_ms: 1001
        }
    );

    // 1c) Non-whitelisted reliable ControlMessage (KeyEvent) on Stream #0 MUST close QUIC with ProtocolViolation
    write_framed_async(
        &mut ctrl_send,
        &ControlMessage::KeyEvent {
            code: PhysicalKeyCode(0x04),
            pressed: true,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();

    // Expect SessionClose { ProtocolViolation } or immediate QUIC closure
    let close_msg = tokio::time::timeout(
        Duration::from_secs(2),
        read_framed_async::<_, ControlMessage>(&mut ctrl_recv, MAX_CONTROL_FRAME_BYTES),
    )
    .await;
    if let Ok(Ok(msg)) = close_msg {
        assert_eq!(
            msg,
            ControlMessage::SessionClose {
                reason: SessionCloseReason::ProtocolViolation
            }
        );
    }
    tokio::time::timeout(Duration::from_secs(2), conn.closed())
        .await
        .expect("QUIC connection must close on ProtocolViolation");
    assert!(
        injector.lock().unwrap().events().is_empty(),
        "KeyEvent during PendingApproval must NEVER reach InputInjector"
    );

    // 1d) Also verify ListDir during PendingApproval immediately closes QUIC with ProtocolViolation
    let (conn2, mut ctrl_send2, mut ctrl_recv2) =
        open_raw_pending_control(&client_transport, host_addr, "Untrusted-Client-2").await;
    let _req2 = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("host should emit second approval request");

    write_framed_async(
        &mut ctrl_send2,
        &ControlMessage::ListDir {
            request_id: 99,
            path: None,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    let close_msg2 = tokio::time::timeout(
        Duration::from_secs(2),
        read_framed_async::<_, ControlMessage>(&mut ctrl_recv2, MAX_CONTROL_FRAME_BYTES),
    )
    .await;
    if let Ok(Ok(msg)) = close_msg2 {
        assert_eq!(
            msg,
            ControlMessage::SessionClose {
                reason: SessionCloseReason::ProtocolViolation
            }
        );
    }
    tokio::time::timeout(Duration::from_secs(2), conn2.closed())
        .await
        .expect("QUIC connection must close on ListDir during PendingApproval");

    host.shutdown().await;
    client_transport.close();
}

// ===========================================================================
// Test 2: Pending limits (10s reject cooldown, max 5 pending, 60s expiry)
//         AND stale approval after caller disconnect (trust NOT written!)
// ===========================================================================
#[tokio::test]
async fn pending_limits_cooldown_max_queue_expiry_and_stale_approval() {
    let host_dir = tempdir().unwrap();
    let host_id = DeviceIdentity::load_or_generate(host_dir.path()).unwrap();
    let host_transport = loopback_transport(&host_id, None);
    let host_addr = host_transport.local_addr().unwrap();

    let clock = Arc::new(ManualClock::new(1_700_000_000));
    let (host_ev_tx, mut host_ev_rx) = mpsc::channel(128);
    let trusted_path = host_dir.path().join("trusted_peers.json");

    let host = HostService::start_with_backends(
        HostServiceConfig {
            identity: host_id,
            display_name: "Host-Limits".into(),
            os_kind: OsKind::Windows,
            accepting_connections: true,
            initial_target_fps: TargetFps::Fps60,
            initial_quality: QualityMode::Auto,
            initial_resolution: ResolutionPreset::Logical1x,
            initial_clipboard_enabled: true,
            hw_video_factory: None,
            hw_supported_codecs_override: None,
            hw_candidate_timeout: None,
        },
        HostBackends {
            transport: host_transport,
            trusted_store: TrustedPeerStore::load(trusted_path.clone()).unwrap(),
            allowed_roots: AllowedRootsPolicy::new(
                vec![host_dir.path().to_path_buf()],
                host_dir.path().join("recv"),
            )
            .unwrap(),
            capturer: Box::new(SharedCapturer::new(default_displays())),
            cursor_capturer: Box::new(MockCursorCapturer::new()),
            injector: Box::new(MockInjector::new()),
            clipboard: Box::new(SharedClipboard::new()),
            clock: clock.clone(),
        },
        host_ev_tx,
    )
    .await
    .unwrap();

    // Helper to create distinct client identities & transports
    let mut client_dirs = Vec::new();
    let mut client_transports = Vec::new();
    let mut client_ids = Vec::new();
    for _ in 0..7 {
        let d = tempdir().unwrap();
        let id = DeviceIdentity::load_or_generate(d.path()).unwrap();
        let t = loopback_transport(&id, None);
        client_ids.push(id);
        client_transports.push(t);
        client_dirs.push(d);
    }

    // --- 2a) 10s per-device_id rejection cooldown ---
    let (_c0, _s0, mut r0) =
        open_raw_pending_control(&client_transports[0], host_addr, "Peer-0").await;
    let req0 = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("req0");
    host.submit_approval(req0.request_id, HostApprovalDecision::Reject)
        .await
        .unwrap();
    let dec0: ControlMessage = read_framed_async(&mut r0, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(
        dec0,
        ControlMessage::AuthDecision(AuthDecision::Rejected {
            reason: RejectReason::UserRejected
        })
    );

    // Immediate retry within 10s -> CooldownActive
    clock.advance(Duration::from_secs(5));
    let (_c0b, _s0b, mut r0b) =
        open_raw_pending_control(&client_transports[0], host_addr, "Peer-0-retry").await;
    let dec0b: ControlMessage = read_framed_async(&mut r0b, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(
        dec0b,
        ControlMessage::AuthDecision(AuthDecision::Rejected {
            reason: RejectReason::CooldownActive
        })
    );

    // Advance past 10s -> cooldown clears and Peer-0 can request again!
    clock.advance(Duration::from_secs(6));
    let (c0c, _s0c, r0c) =
        open_raw_pending_control(&client_transports[0], host_addr, "Peer-0-after-cd").await;
    let req0c = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("Peer-0 should be accepted into pending queue after cooldown expires");

    // --- 2b) Stale approval after caller disconnect: trust MUST NOT be written! ---
    c0c.close(0, b"caller disconnected before approval");
    // Give Host a brief moment to process QUIC connection close
    tokio::time::sleep(Duration::from_millis(80)).await;
    let stale_res = host
        .submit_approval(req0c.request_id, HostApprovalDecision::AllowAndTrust)
        .await;
    assert!(
        stale_res.is_err(),
        "approving a disconnected pending request must fail cleanly"
    );
    drop(r0c);
    // Verify BOTH memory and on-disk trusted_peers.json do NOT contain Peer-0!
    assert!(host.list_trusted_peers().await.is_empty());
    let reloaded_trust = TrustedPeerStore::load(trusted_path.clone()).unwrap();
    assert!(
        !reloaded_trust.is_trusted(&client_ids[0].device_id),
        "stale AllowAndTrust MUST NOT write durable trust to trusted_peers.json"
    );

    // --- 2c) Max 5 global pending requests -> 6th rejected with TooManyPending ---
    let mut held = Vec::new();
    for (idx, transport) in client_transports[1..=5].iter().enumerate() {
        let peer_num = idx + 1;
        let conn_tuple =
            open_raw_pending_control(transport, host_addr, &format!("Peer-{peer_num}")).await;
        let _r = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
            CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
            _ => None,
        })
        .await
        .expect("pending request accepted");
        held.push(conn_tuple);
    }

    let (_c6, _s6, mut r6) =
        open_raw_pending_control(&client_transports[6], host_addr, "Peer-6").await;
    let dec6: ControlMessage = read_framed_async(&mut r6, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(
        dec6,
        ControlMessage::AuthDecision(AuthDecision::Rejected {
            reason: RejectReason::TooManyPending
        })
    );

    // --- 2d) 60s pending expiry via ManualClock ---
    clock.advance(Duration::from_secs(61));
    for (_conn, _send, mut recv) in held {
        let dec: ControlMessage = tokio::time::timeout(
            Duration::from_secs(3),
            read_framed_async(&mut recv, MAX_CONTROL_FRAME_BYTES),
        )
        .await
        .expect("expiry rejection timeout")
        .expect("read expiry rejection");
        assert_eq!(
            dec,
            ControlMessage::AuthDecision(AuthDecision::Rejected {
                reason: RejectReason::Timeout
            })
        );
    }

    host.shutdown().await;
    for t in client_transports {
        t.close();
    }
}

// ===========================================================================
// Test 3: Trust lifecycle (AllowOnce vs AllowAndTrust), serialized concurrent
//         pending + trusted admission (no dual session), synchronous teardown
//         before replacement, and instant revocation + ReleaseAllKeys
// ===========================================================================
#[tokio::test]
async fn trust_lifecycle_serialized_replacement_and_instant_revocation() {
    let host_dir = tempdir().unwrap();
    let peer_a_dir = tempdir().unwrap();
    let peer_b_dir = tempdir().unwrap();

    let host_id = DeviceIdentity::load_or_generate(host_dir.path()).unwrap();
    let peer_a_id = DeviceIdentity::load_or_generate(peer_a_dir.path()).unwrap();
    let peer_b_id = DeviceIdentity::load_or_generate(peer_b_dir.path()).unwrap();

    let host_transport = loopback_transport(&host_id, None);
    let host_addr = host_transport.local_addr().unwrap();
    let peer_a_transport = loopback_transport(&peer_a_id, None);
    let peer_b_transport = loopback_transport(&peer_b_id, None);

    let injector = Arc::new(Mutex::new(MockInjector::new()));
    let trusted_path = host_dir.path().join("trusted_peers.json");
    let (host_ev_tx, mut host_ev_rx) = mpsc::channel(128);

    let host = HostService::start_with_backends(
        HostServiceConfig {
            identity: host_id,
            display_name: "Host-Trust".into(),
            os_kind: OsKind::Windows,
            accepting_connections: true,
            initial_target_fps: TargetFps::Fps60,
            initial_quality: QualityMode::Auto,
            initial_resolution: ResolutionPreset::Logical1x,
            initial_clipboard_enabled: true,
            hw_video_factory: None,
            hw_supported_codecs_override: None,
            hw_candidate_timeout: None,
        },
        HostBackends {
            transport: host_transport,
            trusted_store: TrustedPeerStore::load(trusted_path.clone()).unwrap(),
            allowed_roots: AllowedRootsPolicy::new(
                vec![host_dir.path().to_path_buf()],
                host_dir.path().join("recv"),
            )
            .unwrap(),
            capturer: Box::new(SharedCapturer::new(default_displays())),
            cursor_capturer: Box::new(MockCursorCapturer::new()),
            injector: Box::new(Arc::clone(&injector)),
            clipboard: Box::new(SharedClipboard::new()),
            clock: Arc::new(SystemClock::new()),
        },
        host_ev_tx,
    )
    .await
    .unwrap();

    // --- 3a) Peer A: AllowOnce does NOT persist trust; reconnect still prompts ---
    let (ca1, _sa1, mut ra1) =
        open_raw_pending_control(&peer_a_transport, host_addr, "Peer-A").await;
    let req_a1 = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("req_a1");
    host.submit_approval(req_a1.request_id, HostApprovalDecision::AllowOnce)
        .await
        .unwrap();
    let dec_a1: ControlMessage = read_framed_async(&mut ra1, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();
    assert!(matches!(
        dec_a1,
        ControlMessage::AuthDecision(AuthDecision::Accepted { trusted: false, .. })
    ));
    assert!(host.list_trusted_peers().await.is_empty());
    ca1.close(0, b"done once");
    recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostSessionDisconnected { device_id, .. } if device_id == &peer_a_id.device_id => Some(()),
        _ => None,
    })
    .await
    .expect("peer A disconnected");

    // Peer A reconnects -> still prompts -> now AllowAndTrust!
    let (ca2, _sa2, mut ra2) =
        open_raw_pending_control(&peer_a_transport, host_addr, "Peer-A").await;
    let req_a2 = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("req_a2");
    host.submit_approval(req_a2.request_id, HostApprovalDecision::AllowAndTrust)
        .await
        .unwrap();
    let dec_a2: ControlMessage = read_framed_async(&mut ra2, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();
    assert!(matches!(
        dec_a2,
        ControlMessage::AuthDecision(AuthDecision::Accepted { trusted: true, .. })
    ));
    assert_eq!(host.list_trusted_peers().await.len(), 1);
    ca2.close(0, b"disconnect trusted");
    recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostSessionDisconnected { device_id, .. } if device_id == &peer_a_id.device_id => Some(()),
        _ => None,
    })
    .await
    .expect("peer A disconnected 2");

    // --- 3b) Concurrent pending untrusted Peer B + trusted Peer A auto-admission (NO dual session!) ---
    let (_cb1, _sb1, mut rb1) =
        open_raw_pending_control(&peer_b_transport, host_addr, "Peer-B").await;
    let req_b1 = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostApprovalRequested(r) if r.device_id == peer_b_id.device_id => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("req_b1");

    // While Peer B is waiting for approval, trusted Peer A connects and auto-admits!
    let (ca3, mut sa3, mut ra3) =
        open_raw_pending_control(&peer_a_transport, host_addr, "Peer-A").await;
    let dec_a3: ControlMessage = read_framed_async(&mut ra3, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();
    assert!(matches!(
        dec_a3,
        ControlMessage::AuthDecision(AuthDecision::Accepted { trusted: true, .. })
    ));

    // Submitting non-replacing AllowAndTrust for Peer B while Peer A is active MUST NOT create dual session or trust B!
    let non_replace_err = host
        .submit_approval(req_b1.request_id, HostApprovalDecision::AllowAndTrust)
        .await;
    assert!(
        non_replace_err.is_err(),
        "AllowAndTrust without explicit ReplaceActive must fail when another session is active"
    );
    let dec_b1: ControlMessage = read_framed_async(&mut rb1, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(
        dec_b1,
        ControlMessage::AuthDecision(AuthDecision::Rejected {
            reason: RejectReason::HostBusy
        })
    );
    assert!(
        !TrustedPeerStore::load(trusted_path.clone())
            .unwrap()
            .is_trusted(&peer_b_id.device_id),
        "rejected HostBusy Peer-B must NOT be written to trusted_peers.json"
    );

    // Peer A presses a key so we verify synchronous ReleaseAllKeys before replacement!
    write_framed_async(
        &mut sa3,
        &ControlMessage::KeyEvent {
            code: PhysicalKeyCode(0x04),
            pressed: true,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    injector.lock().unwrap().clear();

    // --- 3c) Explicit synchronous replacement: ReleaseAllKeys + ReplacedByNewSession + old QUIC close BEFORE Accepted ---
    let (cb2, mut sb2, mut rb2) =
        open_raw_pending_control(&peer_b_transport, host_addr, "Peer-B-replace").await;
    let req_b2 = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostApprovalRequested(r) if r.device_id == peer_b_id.device_id => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("req_b2");
    assert!(req_b2.has_active_session);

    host.submit_approval(req_b2.request_id, HostApprovalDecision::ReplaceActiveAndTrust)
        .await
        .unwrap();

    // Old session (Peer A) must receive ReplacedByNewSession and close!
    let close_a = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match read_framed_async::<_, ControlMessage>(&mut ra3, MAX_CONTROL_FRAME_BYTES).await {
                Ok(ControlMessage::SessionClose { reason }) => break Some(reason),
                Ok(_) => continue,
                Err(_) => break None,
            }
        }
    })
    .await
    .expect("read close_a timeout");
    assert_eq!(close_a, Some(SessionCloseReason::ReplacedByNewSession));
    tokio::time::timeout(Duration::from_secs(2), ca3.closed())
        .await
        .expect("Peer A QUIC connection must close during replacement");

    // Verify ReleaseAllKeys was invoked during synchronous teardown!
    assert!(
        injector
            .lock()
            .unwrap()
            .events()
            .contains(&InjectedEvent::ReleaseAllKeys),
        "replacement teardown MUST call ReleaseAllKeys"
    );

    // Replacement session (Peer B) received Accepted { trusted: true }
    let dec_b2: ControlMessage = read_framed_async(&mut rb2, MAX_CONTROL_FRAME_BYTES)
        .await
        .unwrap();
    assert!(matches!(
        dec_b2,
        ControlMessage::AuthDecision(AuthDecision::Accepted { trusted: true, .. })
    ));

    // --- 3d) Instant revocation: TrustRevoked + ReleaseAllKeys + immediate disconnect ---
    write_framed_async(
        &mut sb2,
        &ControlMessage::KeyEvent {
            code: PhysicalKeyCode(0x05),
            pressed: true,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    injector.lock().unwrap().clear();

    let revoked = host
        .revoke_trusted_peer(peer_b_id.device_id.clone())
        .await
        .unwrap();
    assert!(revoked);

    let close_b = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match read_framed_async::<_, ControlMessage>(&mut rb2, MAX_CONTROL_FRAME_BYTES).await {
                Ok(ControlMessage::SessionClose { reason }) => break Some(reason),
                Ok(_) => continue,
                Err(_) => break None,
            }
        }
    })
    .await
    .expect("read close_b timeout");
    assert_eq!(close_b, Some(SessionCloseReason::TrustRevoked));
    tokio::time::timeout(Duration::from_secs(2), cb2.closed())
        .await
        .expect("revoked Peer B QUIC must close immediately");
    assert!(
        injector
            .lock()
            .unwrap()
            .events()
            .contains(&InjectedEvent::ReleaseAllKeys),
        "instant revocation MUST call ReleaseAllKeys"
    );
    assert!(!TrustedPeerStore::load(trusted_path)
        .unwrap()
        .is_trusted(&peer_b_id.device_id));

    host.shutdown().await;
    peer_a_transport.close();
    peer_b_transport.close();
}

// ===========================================================================
// Test 4: Discovery pin confirmation (changed-IP pin, unmatched-prefix address
//         pin fallback, KeyMismatch & EndpointConflict hold before ConfirmFirstUse
//         / RePairAndReplace / Reject) + concurrent Clipboard & FileTransfer
// ===========================================================================
#[tokio::test]
async fn discovery_pin_confirmation_repair_and_concurrent_clipboard_file_dispatch() {
    let host1_dir = tempdir().unwrap();
    let host2_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();

    let host1_id = DeviceIdentity::load_or_generate(host1_dir.path()).unwrap();
    let host2_id = DeviceIdentity::load_or_generate(host2_dir.path()).unwrap();
    let ctrl_id = DeviceIdentity::load_or_generate(ctrl_dir.path()).unwrap();

    let host1_transport = loopback_transport(&host1_id, None);
    let host1_addr = host1_transport.local_addr().unwrap();
    let host2_transport = loopback_transport(&host2_id, None);
    let host2_addr = host2_transport.local_addr().unwrap();
    let ctrl_transport = loopback_transport(&ctrl_id, None);

    // Pre-trust controller on both hosts so Host side auto-accepts once Controller finishes identity confirmation
    let mut h1_trust = TrustedPeerStore::load(host1_dir.path().join("trusted_peers.json")).unwrap();
    h1_trust
        .trust(sl_identity::TrustedPeerRecord {
            device_id: ctrl_id.device_id.clone(),
            display_name: "Controller".into(),
            os_kind: OsKind::MacOS,
            trusted_at_unix: 100,
            last_connected_at_unix: 100,
            last_ip: "127.0.0.1".into(),
        })
        .unwrap();
    let mut h2_trust = TrustedPeerStore::load(host2_dir.path().join("trusted_peers.json")).unwrap();
    h2_trust
        .trust(sl_identity::TrustedPeerRecord {
            device_id: ctrl_id.device_id.clone(),
            display_name: "Controller".into(),
            os_kind: OsKind::MacOS,
            trusted_at_unix: 100,
            last_connected_at_unix: 100,
            last_ip: "127.0.0.1".into(),
        })
        .unwrap();

    let host1_clip = SharedClipboard::new();
    let host2_clip = SharedClipboard::new();
    let host1_recv = host1_dir.path().join("recv");
    let host2_recv = host2_dir.path().join("recv");
    let (h1_ev_tx, _h1_ev_rx) = mpsc::channel(64);
    let (h2_ev_tx, _h2_ev_rx) = mpsc::channel(64);

    let host1 = HostService::start_with_backends(
        HostServiceConfig {
            identity: host1_id.clone(),
            display_name: "Host-One".into(),
            os_kind: OsKind::Windows,
            accepting_connections: true,
            initial_target_fps: TargetFps::Fps60,
            initial_quality: QualityMode::Auto,
            initial_resolution: ResolutionPreset::Logical1x,
            initial_clipboard_enabled: true,
            hw_video_factory: None,
            hw_supported_codecs_override: None,
            hw_candidate_timeout: None,
        },
        HostBackends {
            transport: host1_transport,
            trusted_store: h1_trust,
            allowed_roots: AllowedRootsPolicy::new(
                vec![host1_dir.path().to_path_buf()],
                host1_recv.clone(),
            )
            .unwrap(),
            capturer: Box::new(SharedCapturer::new(default_displays())),
            cursor_capturer: Box::new(MockCursorCapturer::new()),
            injector: Box::new(MockInjector::new()),
            clipboard: Box::new(host1_clip.clone()),
            clock: Arc::new(SystemClock::new()),
        },
        h1_ev_tx,
    )
    .await
    .unwrap();

    let host2 = HostService::start_with_backends(
        HostServiceConfig {
            identity: host2_id.clone(),
            display_name: "Host-Two".into(),
            os_kind: OsKind::Linux,
            accepting_connections: true,
            initial_target_fps: TargetFps::Fps60,
            initial_quality: QualityMode::Auto,
            initial_resolution: ResolutionPreset::Logical1x,
            initial_clipboard_enabled: true,
            hw_video_factory: None,
            hw_supported_codecs_override: None,
            hw_candidate_timeout: None,
        },
        HostBackends {
            transport: host2_transport,
            trusted_store: h2_trust,
            allowed_roots: AllowedRootsPolicy::new(
                vec![host2_dir.path().to_path_buf()],
                host2_recv.clone(),
            )
            .unwrap(),
            capturer: Box::new(SharedCapturer::new(default_displays())),
            cursor_capturer: Box::new(MockCursorCapturer::new()),
            injector: Box::new(MockInjector::new()),
            clipboard: Box::new(host2_clip.clone()),
            clock: Arc::new(SystemClock::new()),
        },
        h2_ev_tx,
    )
    .await
    .unwrap();

    let known_hosts_path = ctrl_dir.path().join("known_hosts.json");
    let known_hosts = Arc::new(Mutex::new(
        KnownHostStore::load(known_hosts_path.clone()).unwrap(),
    ));
    let (ctrl_ev_tx, mut ctrl_ev_rx) = mpsc::channel(128);
    let clock = Arc::new(SystemClock::new());

    // --- 4a) FirstUse via discovery -> held in PendingHostIdentityConfirmation with NO channels / NO known_hosts mutation ---
    let s1 = ControllerSession::connect_with_backends(
        "sess-1".into(),
        ctrl_transport.clone(),
        HostSelection {
            expected_device_id: None,
            discovery_prefix: Some(host1_id.device_id.prefix8()),
            addr: host1_addr.to_string(),
        },
        Arc::clone(&known_hosts),
        clock.clone(),
        ControllerConfig {
            display_name: "Controller".into(),
            os_kind: OsKind::MacOS,
            max_texture_size: 4096,
            clipboard_enabled: true,
            clipboard: Box::new(SharedClipboard::new()),
            clipboard_poll_interval: Duration::from_millis(30),
        },
        ctrl_ev_tx.clone(),
    )
    .await
    .unwrap();

    assert_eq!(s1.state(), ControllerSessionState::PendingHostIdentityConfirmation);
    let prompt1 = s1.pending_identity_prompt().expect("FirstUse prompt");
    assert!(matches!(prompt1.kind, HostIdentityPromptKind::FirstUse));
    assert!(
        KnownHostStore::load(known_hosts_path.clone())
            .unwrap()
            .list()
            .is_empty(),
        "known_hosts.json must remain untouched before ConfirmFirstUse"
    );
    assert!(
        s1.send_key_event(PhysicalKeyCode(0x04), true).await.is_err(),
        "feature channels must be gated while PendingHostIdentityConfirmation"
    );

    s1.confirm_host_identity(HostConfirmAction::ConfirmFirstUse)
        .await
        .unwrap();
    assert_eq!(s1.state(), ControllerSessionState::Active);
    assert!(KnownHostStore::load(known_hosts_path.clone())
        .unwrap()
        .get(&host1_id.device_id)
        .is_some());
    s1.close(SessionCloseReason::UserDisconnected).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // --- 4b) Changed-IP discovery pin: simulate Host1 previously recorded at old IP 192.168.99.10:27890 ---
    {
        let mut kh = known_hosts.lock().unwrap();
        kh.record_or_update(KnownHostRecord {
            host_device_id: host1_id.device_id.clone(),
            display_name: "Host-One".into(),
            last_ip: "192.168.99.10".into(),
            quic_port: 27890,
            first_seen_at_unix: 100,
            last_connected_at_unix: 100,
        })
        .unwrap();
    }
    // Host1 now discovered at loopback host1_addr (changed IP) -> KnownMatch auto-activates without prompt!
    let s2 = ControllerSession::connect_with_backends(
        "sess-2".into(),
        ctrl_transport.clone(),
        HostSelection {
            expected_device_id: None,
            discovery_prefix: Some(host1_id.device_id.prefix8()),
            addr: host1_addr.to_string(),
        },
        Arc::clone(&known_hosts),
        clock.clone(),
        ControllerConfig {
            display_name: "Controller".into(),
            os_kind: OsKind::MacOS,
            max_texture_size: 4096,
            clipboard_enabled: true,
            clipboard: Box::new(SharedClipboard::new()),
            clipboard_poll_interval: Duration::from_millis(30),
        },
        ctrl_ev_tx.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        s2.state(),
        ControllerSessionState::Active,
        "changed-IP discovery matching stored prefix + verified SPKI must auto-connect"
    );
    s2.close(SessionCloseReason::UserDisconnected).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // --- 4c) Unmatched-prefix discovery falls back to address pin -> KeyMismatch! ---
    // Currently host1_addr is pinned to host1_id. Now advertise an unmatched prefix pointing to host1_addr,
    // OR pin host2_addr to host1_id and discover host2_id (unmatched prefix) at host2_addr!
    {
        let mut kh = known_hosts.lock().unwrap();
        kh.record_or_update(KnownHostRecord {
            host_device_id: host1_id.device_id.clone(),
            display_name: "Host-One-At-H2-Addr".into(),
            last_ip: host2_addr.ip().to_string(),
            quic_port: host2_addr.port(),
            first_seen_at_unix: 100,
            last_connected_at_unix: 100,
        })
        .unwrap();
    }
    // Discover host2_id (prefix NOT in known_hosts) at host2_addr (which IS pinned to host1_id) -> KeyMismatch!
    let s3 = ControllerSession::connect_with_backends(
        "sess-3".into(),
        ctrl_transport.clone(),
        HostSelection {
            expected_device_id: None,
            discovery_prefix: Some(host2_id.device_id.prefix8()),
            addr: host2_addr.to_string(),
        },
        Arc::clone(&known_hosts),
        clock.clone(),
        ControllerConfig {
            display_name: "Controller".into(),
            os_kind: OsKind::MacOS,
            max_texture_size: 4096,
            clipboard_enabled: true,
            clipboard: Box::new(SharedClipboard::new()),
            clipboard_poll_interval: Duration::from_millis(30),
        },
        ctrl_ev_tx.clone(),
    )
    .await
    .unwrap();
    assert_eq!(s3.state(), ControllerSessionState::PendingHostIdentityConfirmation);
    let prompt3 = s3.pending_identity_prompt().expect("KeyMismatch prompt");
    assert!(matches!(
        prompt3.kind,
        HostIdentityPromptKind::KeyMismatch { ref expected_device_id, .. }
            if expected_device_id == &host1_id.device_id
    ));
    // ConfirmFirstUse MUST be rejected on KeyMismatch!
    assert!(s3
        .confirm_host_identity(HostConfirmAction::ConfirmFirstUse)
        .await
        .is_err());
    // Reject closes QUIC WITHOUT mutating pin!
    s3.confirm_host_identity(HostConfirmAction::Reject)
        .await
        .unwrap();
    assert!(s3.is_closed());
    assert!(
        KnownHostStore::load(known_hosts_path.clone())
            .unwrap()
            .get(&host2_id.device_id)
            .is_none(),
        "Reject must not mutate known_hosts.json"
    );

    // --- 4d) EndpointConflict hold -> RePairAndReplace updates pin and activates session ---
    // Record host2_id at a different old IP while host1_id is still pinned at host2_addr ->
    // discovery with host2_id prefix at host2_addr yields EndpointConflict!
    {
        let mut kh = known_hosts.lock().unwrap();
        kh.record_or_update(KnownHostRecord {
            host_device_id: host2_id.device_id.clone(),
            display_name: "Host-Two-Old".into(),
            last_ip: "10.0.0.55".into(),
            quic_port: 27890,
            first_seen_at_unix: 100,
            last_connected_at_unix: 100,
        })
        .unwrap();
    }
    let ctrl_clip = SharedClipboard::new();
    let s4 = ControllerSession::connect_with_backends(
        "sess-4".into(),
        ctrl_transport.clone(),
        HostSelection {
            expected_device_id: None,
            discovery_prefix: Some(host2_id.device_id.prefix8()),
            addr: host2_addr.to_string(),
        },
        Arc::clone(&known_hosts),
        clock.clone(),
        ControllerConfig {
            display_name: "Controller".into(),
            os_kind: OsKind::MacOS,
            max_texture_size: 4096,
            clipboard_enabled: true,
            clipboard: Box::new(ctrl_clip.clone()),
            clipboard_poll_interval: Duration::from_millis(30),
        },
        ctrl_ev_tx.clone(),
    )
    .await
    .unwrap();
    assert_eq!(s4.state(), ControllerSessionState::PendingHostIdentityConfirmation);
    let prompt4 = s4.pending_identity_prompt().expect("EndpointConflict prompt");
    assert!(matches!(
        prompt4.kind,
        HostIdentityPromptKind::EndpointConflict { .. }
    ));

    // RePairAndReplace updates pin atomically and activates session!
    s4.confirm_host_identity(HostConfirmAction::RePairAndReplace)
        .await
        .unwrap();
    assert_eq!(s4.state(), ControllerSessionState::Active);

    // Verify pin was updated so host2_addr now resolves uniquely to host2_id
    let reloaded = KnownHostStore::load(known_hosts_path).unwrap();
    assert_eq!(
        reloaded
            .get(&host2_id.device_id)
            .expect("host2 pinned")
            .quic_port,
        host2_addr.port()
    );

    // --- 4e) Active session concurrently uses Clipboard + FileTransfer via single accept-and-dispatch owners ---
    let upload_src = ctrl_dir.path().join("hello_文档.txt");
    let upload_payload = b"ScreenLink concurrent clipboard + file payload 1234567890";
    std::fs::write(&upload_src, upload_payload).unwrap();

    // Trigger both clipboard update AND file upload concurrently!
    ctrl_clip.set_local(ClipboardContent::Text("sync-clipboard-hello".into()));
    let upload_ids = s4
        .upload_local_paths(vec![upload_src], None)
        .await
        .expect("upload_local_paths");
    assert_eq!(upload_ids.len(), 1);

    // Wait for upload completion event AND clipboard arrival on Host2
    let completed = recv_event_matching(&mut ctrl_ev_rx, Duration::from_secs(5), |e| match e {
        CoreEvent::TransferProgress(p)
            if p.transfer_id == upload_ids[0]
                && matches!(p.state, TransferItemState::Completed(_)) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    assert!(completed.is_some(), "file upload should complete");

    let published = host2_recv.join("hello_文档.txt");
    assert_eq!(std::fs::read(&published).unwrap(), upload_payload);

    // Wait for clipboard sync on host2
    let clip_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < clip_deadline {
        if host2_clip.current() == ClipboardContent::Text("sync-clipboard-hello".into()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        host2_clip.current(),
        ClipboardContent::Text("sync-clipboard-hello".into())
    );

    // Also verify Host -> Controller reverse clipboard sync concurrently
    host2_clip.set_local(ClipboardContent::Text("reverse-from-host".into()));
    let rev_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < rev_deadline {
        if ctrl_clip.current() == ClipboardContent::Text("reverse-from-host".into()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        ctrl_clip.current(),
        ClipboardContent::Text("reverse-from-host".into())
    );

    s4.close(SessionCloseReason::UserDisconnected).await;
    host1.shutdown().await;
    host2.shutdown().await;
    ctrl_transport.close();
}

// ===========================================================================
// Test 5: Windows SecureDesktopPaused recreate() recovery on SAME QUIC session
//         + runtime TargetFps default 60fps -> 30fps cadence switch
// ===========================================================================
#[tokio::test]
async fn windows_secure_desktop_recreate_recovery_and_runtime_fps_cadence_switch() {
    let host_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();

    let host_id = DeviceIdentity::load_or_generate(host_dir.path()).unwrap();
    let ctrl_id = DeviceIdentity::load_or_generate(ctrl_dir.path()).unwrap();

    let host_transport = loopback_transport(&host_id, None);
    let host_addr = host_transport.local_addr().unwrap();
    let ctrl_transport = loopback_transport(&ctrl_id, None);

    let mut trust = TrustedPeerStore::load(host_dir.path().join("trusted_peers.json")).unwrap();
    trust
        .trust(sl_identity::TrustedPeerRecord {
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
            display_name: "WinHost".into(),
            last_ip: host_addr.ip().to_string(),
            quic_port: host_addr.port(),
            first_seen_at_unix: 100,
            last_connected_at_unix: 100,
        })
        .unwrap();

    let capturer = SharedCapturer::new(default_displays());
    let (host_ev_tx, _host_ev_rx) = mpsc::channel(64);
    let (ctrl_ev_tx, mut ctrl_ev_rx) = mpsc::channel(128);

    let host = HostService::start_with_backends(
        HostServiceConfig {
            identity: host_id,
            display_name: "WinHost".into(),
            os_kind: OsKind::Windows,
            accepting_connections: true,
            initial_target_fps: TargetFps::default(), // verifies default is Fps60!
            initial_quality: QualityMode::Auto,
            initial_resolution: ResolutionPreset::Logical1x,
            initial_clipboard_enabled: false,
            hw_video_factory: None,
            hw_supported_codecs_override: None,
            hw_candidate_timeout: None,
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
            cursor_capturer: Box::new(MockCursorCapturer::new()),
            injector: Box::new(MockInjector::new()),
            clipboard: Box::new(SharedClipboard::new()),
            clock: Arc::new(SystemClock::new()),
        },
        host_ev_tx,
    )
    .await
    .unwrap();

    assert_eq!(TargetFps::default(), TargetFps::Fps60);

    let session = ControllerSession::connect_with_backends(
        "sess-uac".into(),
        ctrl_transport.clone(),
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
            clipboard: Box::new(SharedClipboard::new()),
            clipboard_poll_interval: Duration::from_millis(100),
        },
        ctrl_ev_tx,
    )
    .await
    .unwrap();
    assert_eq!(session.state(), ControllerSessionState::Active);

    // Wait for initial generation 1 frame to arrive
    let start_wait = tokio::time::Instant::now() + Duration::from_secs(3);
    while session.active_video_generation() < 1 && tokio::time::Instant::now() < start_wait {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let gen_before = session.active_video_generation();
    assert!(gen_before >= 1);

    // Measure 60fps cadence (default ~16ms)
    capturer.clear_timestamps();
    tokio::time::sleep(Duration::from_millis(260)).await;
    let ts_60 = capturer.timestamps();
    assert!(
        ts_60.len() >= 8,
        "at 60fps default, expected >= 8 captures in 260ms, got {}",
        ts_60.len()
    );
    let avg_60_ms = ts_60
        .windows(2)
        .map(|w| w[1].duration_since(w[0]).as_secs_f64() * 1000.0)
        .sum::<f64>()
        / (ts_60.len() - 1) as f64;

    // --- 5a) Inject SecureDesktopPaused errors then a distinct resumed green frame ---
    capturer.push_dynamic(Err(CaptureError::SecureDesktopPaused));
    capturer.push_dynamic(Err(CaptureError::SecureDesktopPaused));
    capturer.push_dynamic(Ok(make_solid_frame(0, 256, 192, 10, 200, 30)));

    // Controller must receive CaptureStatusChanged(SecureDesktopPaused)
    let paused = recv_event_matching(&mut ctrl_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::CaptureStatusChanged {
            status: CaptureStatus::SecureDesktopPaused,
            ..
        } => Some(()),
        _ => None,
    })
    .await;
    assert!(
        paused.is_some(),
        "Controller must observe CaptureStatusChanged(SecureDesktopPaused)"
    );

    // Wait for recovery: Active status AND generation > gen_before on SAME QUIC session!
    let recovered = recv_event_matching(&mut ctrl_ev_rx, Duration::from_secs(4), |e| match e {
        CoreEvent::CaptureStatusChanged {
            status: CaptureStatus::Active,
            ..
        } => Some(()),
        _ => None,
    })
    .await;
    assert!(
        recovered.is_some(),
        "Controller must observe CaptureStatusChanged(Active) after recovery"
    );

    let gen_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while session.active_video_generation() <= gen_before
        && tokio::time::Instant::now() < gen_deadline
    {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    assert!(
        capturer.recreate_count() >= 1,
        "Host MUST call capturer.recreate() during SecureDesktopPaused recovery, got {}",
        capturer.recreate_count()
    );
    assert!(
        session.active_video_generation() > gen_before,
        "Resumed stream must roll to generation + 1 (before={gen_before}, after={})",
        session.active_video_generation()
    );
    assert!(
        !session.is_closed(),
        "SecureDesktopPaused recovery must keep the SAME QUIC session alive"
    );

    // --- 5b) Runtime TargetFps switch to Fps30 measurably changes capture cadence (~33ms) ---
    session.set_target_fps(TargetFps::Fps30).await.unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    capturer.clear_timestamps();
    tokio::time::sleep(Duration::from_millis(360)).await;
    let ts_30 = capturer.timestamps();
    assert!(
        ts_30.len() >= 5,
        "at 30fps expected >= 5 captures in 360ms, got {}",
        ts_30.len()
    );
    let avg_30_ms = ts_30
        .windows(2)
        .map(|w| w[1].duration_since(w[0]).as_secs_f64() * 1000.0)
        .sum::<f64>()
        / (ts_30.len() - 1) as f64;

    assert!(
        avg_30_ms >= 26.0 && avg_30_ms > avg_60_ms + 7.0,
        "switching to Fps30 must measurably slow cadence (~33ms vs ~16ms): avg_60={avg_60_ms:.1}ms, avg_30={avg_30_ms:.1}ms"
    );

    session.close(SessionCloseReason::UserDisconnected).await;
    host.shutdown().await;
    ctrl_transport.close();
}

// ===========================================================================
// Test 6: Capacity-1 LatestFrameSlot coalescing, stale-gen frames/acks ignored,
//         >150ms unacked delta recovery, 50 Mbps shared-limiter slow keyframe
//         >150ms, loaded control P95 < 15ms & frame age < 50ms, AND mixed
//         Browse-to-Download folder batch (BatchComplete before final file)
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn video_latest_slot_stale_generation_slow_keyframe_and_50mbps_loaded_latency() {
    let host_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();

    let host_id = DeviceIdentity::load_or_generate(host_dir.path()).unwrap();
    let ctrl_id = DeviceIdentity::load_or_generate(ctrl_dir.path()).unwrap();

    // 50 Mbps = 6,250,000 bytes/sec portable shared-link limiter on BOTH peers!
    const FIFTY_MBPS_BYTES_PER_SEC: u64 = 50_000_000 / 8;
    let host_transport = loopback_transport(&host_id, Some(FIFTY_MBPS_BYTES_PER_SEC));
    let host_addr = host_transport.local_addr().unwrap();
    let ctrl_transport = loopback_transport(&ctrl_id, Some(FIFTY_MBPS_BYTES_PER_SEC));

    let mut trust = TrustedPeerStore::load(host_dir.path().join("trusted_peers.json")).unwrap();
    trust
        .trust(sl_identity::TrustedPeerRecord {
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
            display_name: "Host-50M".into(),
            last_ip: host_addr.ip().to_string(),
            quic_port: host_addr.port(),
            first_seen_at_unix: 100,
            last_connected_at_unix: 100,
        })
        .unwrap();

    // Prepare Host shared files for Browse-to-Download folder batch (including nested empty dir!)
    let shared_folder = host_dir.path().join("project_bundle");
    std::fs::create_dir_all(shared_folder.join("src")).unwrap();
    std::fs::create_dir_all(shared_folder.join("nested").join("empty_dir")).unwrap();
    let small_a = b"hello from src/main.rs".to_vec();
    let big_blob: Vec<u8> = (0..(2 * 1024 * 1024))
        .map(|i| ((i * 31 + 17) & 0xFF) as u8)
        .collect();
    std::fs::write(shared_folder.join("src").join("main.rs"), &small_a).unwrap();
    std::fs::write(shared_folder.join("assets.bin"), &big_blob).unwrap();

    // Also prepare a large upload file on Controller for bidirectional file load
    let upload_file = ctrl_dir.path().join("upload_load.bin");
    let upload_blob: Vec<u8> = (0..(2 * 1024 * 1024))
        .map(|i| ((i * 19 + 7) & 0xFF) as u8)
        .collect();
    std::fs::write(&upload_file, &upload_blob).unwrap();

    let capturer = SharedCapturer::new(default_displays());
    let (host_ev_tx, _host_ev_rx) = mpsc::channel(64);
    let (ctrl_ev_tx, mut ctrl_ev_rx) = mpsc::channel(256);

    let host = HostService::start_with_backends(
        HostServiceConfig {
            identity: host_id,
            display_name: "Host-50M".into(),
            os_kind: OsKind::Windows,
            accepting_connections: true,
            initial_target_fps: TargetFps::Fps60,
            initial_quality: QualityMode::Auto,
            initial_resolution: ResolutionPreset::Logical1x,
            initial_clipboard_enabled: false,
            hw_video_factory: None,
            hw_supported_codecs_override: None,
            hw_candidate_timeout: None,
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
            cursor_capturer: Box::new(MockCursorCapturer::new()),
            injector: Box::new(MockInjector::new()),
            clipboard: Box::new(SharedClipboard::new()),
            clock: Arc::new(SystemClock::new()),
        },
        host_ev_tx,
    )
    .await
    .unwrap();

    let session = ControllerSession::connect_with_backends(
        "sess-50m".into(),
        ctrl_transport.clone(),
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
            clipboard: Box::new(SharedClipboard::new()),
            clipboard_poll_interval: Duration::from_millis(200),
        },
        ctrl_ev_tx,
    )
    .await
    .unwrap();
    assert_eq!(session.state(), ControllerSessionState::Active);

    // Wait for initial gen 1 keyframe
    let wait_gen1 = tokio::time::Instant::now() + Duration::from_secs(3);
    while session.active_video_generation() < 1 && tokio::time::Instant::now() < wait_gen1 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(session.active_video_generation(), 1);

    // --- 6a) Credit starvation coalescing (LatestFrameSlot) + >150ms unacked delta recovery ---
    // First, verify capacity-1 coalescing BEFORE 150ms stall expires:
    // Pause VideoAcks, feed 5 distinct uniform-gray frames (40, 80, 120, 160, 200) while credits
    // exhaust at MAX_QUIC_VIDEO_INFLIGHT=2, then explicitly return credit BEFORE 150ms and assert
    // the SAME generation delivers frame #5's exact rendered color (R=200) without FIFO queueing!
    session.set_video_ack_paused(true);
    let seq_before_coalesce = session.last_frame_seq();
    for step in 1..=4u8 {
        capturer.push_dynamic(Ok(make_solid_frame(0, 256, 192, step * 40, step * 40, step * 40)));
    }
    capturer.set_fixed_frame(Some(make_solid_frame(0, 256, 192, 200, 200, 200)));
    tokio::time::sleep(Duration::from_millis(85)).await;
    let seq_during_starvation = session.last_frame_seq();
    assert!(
        seq_during_starvation <= seq_before_coalesce + 3,
        "credit starvation must gate inflight frames to <=2 (before={seq_before_coalesce}, during={seq_during_starvation})"
    );
    // Return credit BEFORE 150ms timeout -> LatestFrameSlot coalescing delivers latest frame (R=200)!
    session.set_video_ack_paused(false);
    session
        .send_raw_control_message(ControlMessage::VideoAck {
            generation: session.active_video_generation(),
            frame_seq: seq_during_starvation,
        })
        .await
        .unwrap();
    let coalesce_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut coalesced_r200 = false;
    while tokio::time::Instant::now() < coalesce_deadline {
        let (_, _, _, px) = session.framebuffer_snapshot();
        if px.len() >= 4 && px[0] == 200 && px[1] == 200 && px[2] == 200 {
            coalesced_r200 = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        coalesced_r200,
        "returning credit after starvation must deliver coalesced latest frame color (R=200)"
    );
    capturer.set_fixed_frame(None);

    // Now test >150ms unacked delta expiration triggering generation + 1 recovery!
    let gen_before_stall = session.active_video_generation();
    session.set_video_ack_paused(true);
    capturer.push_dynamic(Ok(make_solid_frame(0, 256, 192, 11, 22, 33)));
    capturer.push_dynamic(Ok(make_solid_frame(0, 256, 192, 44, 55, 66)));
    // Wait past 150ms ordinary delta stall threshold while acks are paused!
    tokio::time::sleep(Duration::from_millis(230)).await;
    session.set_video_ack_paused(false);
    let gen_roll_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while session.active_video_generation() <= gen_before_stall
        && tokio::time::Instant::now() < gen_roll_deadline
    {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let gen_after_stall = session.active_video_generation();
    assert!(
        gen_after_stall > gen_before_stall,
        ">150ms unacked delta must trigger generation + 1 recovery stream (before={gen_before_stall}, after={gen_after_stall})"
    );

    // --- 6b) Stale-generation VideoAcks & stale-generation frames are ignored ---
    let stale_gen = gen_after_stall - 1;
    // Pause current-gen acks and flood stale-gen VideoAcks; Host MUST ignore stale acks so
    // current-gen unacked delta STILL hits >150ms timeout and rolls generation forward!
    session.set_video_ack_paused(true);
    capturer.push_dynamic(Ok(make_solid_frame(0, 256, 192, 77, 88, 99)));
    for _ in 0..3 {
        session
            .send_raw_control_message(ControlMessage::VideoAck {
                generation: stale_gen,
                frame_seq: u64::MAX,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    session.set_video_ack_paused(false);
    let stale_ack_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while session.active_video_generation() <= gen_after_stall
        && tokio::time::Instant::now() < stale_ack_deadline
    {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        session.active_video_generation() > gen_after_stall,
        "stale-generation VideoAcks must NOT release current generation inflight credits"
    );

    // Freeze capturer to a fixed solid frame and wait for ClientFramebuffer to stabilize on it
    // before snapshotting `pixels_pre_stale`, eliminating any race with live dynamic frames!
    let frozen = make_solid_frame(0, 256, 192, 88, 88, 88);
    let frozen_rgba = frozen.rgba.clone();
    capturer.set_fixed_frame(Some(frozen));
    let freeze_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut frozen_applied = false;
    while tokio::time::Instant::now() < freeze_deadline {
        let (_, _, _, px) = session.framebuffer_snapshot();
        if px == frozen_rgba {
            frozen_applied = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        frozen_applied,
        "frozen solid frame must be applied to ClientFramebuffer before stale-packet check"
    );
    // Allow any remaining in-flight frames to drain so no color mutations arrive during check.
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Verify stale-generation video frame is ignored and leaves ClientFramebuffer pixels intact!
    let (_, _, gen_pre_stale, pixels_pre_stale) = session.framebuffer_snapshot();
    assert_eq!(pixels_pre_stale, frozen_rgba);
    let stale_pkt = VideoFramePacket {
        generation: stale_gen,
        frame_seq: 999999,
        display_id: 0,
        width: 256,
        height: 192,
        is_keyframe: true,
        capture_ms: 0.0,
        encode_ms: 0.0,
        tiles: vec![VideoTile {
            x: 0,
            y: 0,
            w: 64,
            h: 64,
            encoding: TileEncoding::Lz4Rgba,
            payload: lz4_flex::block::compress(&vec![0xAA; 64 * 64 * 4]),
        }],
    };
    assert!(
        !session.apply_incoming_video_packet_for_test(&stale_pkt),
        "stale generation packet MUST be ignored"
    );
    let (_, _, gen_post_stale, pixels_post_stale) = session.framebuffer_snapshot();
    assert_eq!(gen_post_stale, gen_pre_stale);
    assert_eq!(pixels_post_stale, pixels_pre_stale);
    capturer.set_fixed_frame(None);

    // Wait briefly for healthy acks to stabilize
    tokio::time::sleep(Duration::from_millis(60)).await;

    // --- 6c) 50 Mbps shared-limiter slow keyframe (>150ms) + mid-write VideoCmd cancel-safety ---
    // A 1024x480 high-entropy frame is 1,966,080 bytes (~1.97 MB <= 2 MB CrispText LZ4 cap),
    // taking >150ms to transmit over the 50 Mbps (6.25 MB/s) SharedLinkLimiter even from full burst!
    // Inject non-aborting VideoAcks & SetQualityMode mid-write to verify cancel-safe chunk writes
    // NEVER duplicate bytes or corrupt the VideoUni stream!
    session.set_quality_mode(QualityMode::CrispText).await.unwrap();
    // FIFO barrier on Stream #0 ensuring Host has applied CrispText BEFORE feeding the 1024x480 frame.
    session.ping().await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    let big_kf = make_high_entropy_frame(0, 1024, 480, 0xCAFE_BABE);
    let expected_rgba = big_kf.rgba.clone();
    let gen_before_kf = session.active_video_generation();
    let kf_start = Instant::now();
    capturer.set_fixed_frame(Some(big_kf));
    session.request_keyframe().await.unwrap();

    // Send non-aborting VideoCmds while the 1.97 MB keyframe is actively streaming across chunks!
    let mid_write_poker = tokio::spawn({
        let session = Arc::clone(&session);
        async move {
            for seq in 1..=4u64 {
                tokio::time::sleep(Duration::from_millis(25)).await;
                let _ = session
                    .send_raw_control_message(ControlMessage::VideoAck {
                        generation: gen_before_kf,
                        frame_seq: seq,
                    })
                    .await;
                let _ = session.set_quality_mode(QualityMode::CrispText).await;
            }
        }
    });

    let kf_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut restored_ok = false;
    while tokio::time::Instant::now() < kf_deadline {
        let (w, h, g, px) = session.framebuffer_snapshot();
        if g > gen_before_kf && w == 1024 && h == 480 && px == expected_rgba {
            restored_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = mid_write_poker.await;
    let kf_elapsed = kf_start.elapsed();
    assert!(
        restored_ok,
        "50 Mbps slow keyframe with mid-write VideoCmds must complete and restore 1024x480 ClientFramebuffer bit-exactly (elapsed={kf_elapsed:?})"
    );
    assert!(
        kf_elapsed >= Duration::from_millis(150),
        "expected 1.97 MB keyframe on 50 Mbps shared limiter to exceed 150ms delta timeout, got {kf_elapsed:?}"
    );

    // Return to normal small dynamic frames in Auto mode for loaded latency measurement
    capturer.set_fixed_frame(None);
    session.set_quality_mode(QualityMode::Auto).await.unwrap();
    // Wait for dimensions to settle back to 256x192
    let settle_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < settle_deadline {
        let (w, h, _, _) = session.framebuffer_snapshot();
        if w == 256 && h == 192 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // --- 6d) Mixed Browse-to-Download folder batch + bidirectional upload under 50 Mbps limiter ---
    // 1) Browse remote root via ListDir
    let (_root_path, root_entries) = session.list_remote_dir(None).await.expect("list_remote_dir");
    assert!(!root_entries.is_empty());
    let (_dir_path, sub_entries) = session
        .list_remote_dir(Some(host_dir.path().to_string_lossy().into_owned()))
        .await
        .expect("list host_dir");
    let bundle_entry = sub_entries
        .iter()
        .find(|e| e.name == "project_bundle" && e.is_dir)
        .expect("project_bundle dir should appear in ListDir");

    // 2) Start BOTH a Browse-to-Download folder batch (Host -> Controller, receiver-owned local dest!)
    //    AND a Controller -> Host upload concurrently so link is bidirectionally loaded at 50 Mbps!
    let receiver_dest = ctrl_dir.path().join("my_chosen_downloads");
    let download_req_id = session
        .request_file_download(
            bundle_entry.path.clone(),
            receiver_dest.clone(),
            DownloadKind::FolderBatch,
        )
        .await
        .expect("request_file_download");
    let upload_ids = session
        .upload_local_paths(vec![upload_file], None)
        .await
        .expect("upload_local_paths");
    assert_eq!(upload_ids.len(), 1);

    // 3) Measure 20 Control Ping latencies AND video frame ages while bidirectional file transfer is active!
    let mut control_latencies_ms = Vec::new();
    let mut frame_ages_ms = Vec::new();
    let notify = session.framebuffer_notify();

    for _ in 0..20 {
        let rtt = session.ping().await.expect("control ping under load");
        control_latencies_ms.push(rtt.as_secs_f64() * 1000.0);

        if tokio::time::timeout(Duration::from_millis(80), notify.notified())
            .await
            .is_ok()
        {
            let recv_now = Instant::now();
            let (_, _, _, px) = session.framebuffer_snapshot();
            if px.len() >= 4 {
                let tag = px[0];
                if let Some(cap_ts) = capturer.tag_timestamp(tag) {
                    frame_ages_ms.push(recv_now.saturating_duration_since(cap_ts).as_secs_f64() * 1000.0);
                }
            }
        }
    }

    control_latencies_ms.sort_by(|a, b| a.total_cmp(b));
    let p95_idx = ((control_latencies_ms.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(control_latencies_ms.len() - 1);
    let control_p95_ms = control_latencies_ms[p95_idx];
    assert!(
        control_p95_ms < 15.0,
        "loaded control P95 latency must be < 15ms, got {control_p95_ms:.2}ms (samples={control_latencies_ms:?})"
    );

    assert!(
        !frame_ages_ms.is_empty(),
        "must observe video frames arriving during bidirectional file transfer"
    );
    frame_ages_ms.sort_by(|a, b| a.total_cmp(b));
    let frame_p95_idx = ((frame_ages_ms.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(frame_ages_ms.len() - 1);
    let frame_age_p95_ms = frame_ages_ms[frame_p95_idx];
    assert!(
        frame_age_p95_ms < 50.0,
        "loaded video frame age P95 must be < 50ms, got {frame_age_p95_ms:.2}ms (samples={frame_ages_ms:?})"
    );

    // 4) Wait for BatchCompleted summary for our Browse-to-Download folder batch
    let batch_summary = recv_event_matching(&mut ctrl_ev_rx, Duration::from_secs(15), |e| match e {
        CoreEvent::BatchCompleted(s) if s.request_id == Some(download_req_id) => Some(s.clone()),
        _ => None,
    })
    .await
    .expect("BatchCompleted summary must arrive after all files finish");

    assert_eq!(batch_summary.completed_files, 2);
    assert_eq!(batch_summary.failed_files, 0);
    assert_eq!(batch_summary.declared_dirs, 3); // src, nested, nested/empty_dir
    assert!(
        batch_summary.root_path.starts_with(&receiver_dest)
            || std::fs::canonicalize(&batch_summary.root_path)
                .unwrap()
                .starts_with(std::fs::canonicalize(&receiver_dest).unwrap()),
        "batch must publish strictly into receiver-owned local destination"
    );
    assert!(batch_summary.root_path.join("nested").join("empty_dir").is_dir());
    assert_eq!(
        sha256_bytes(&std::fs::read(batch_summary.root_path.join("src").join("main.rs")).unwrap()),
        sha256_bytes(&small_a)
    );
    assert_eq!(
        sha256_bytes(&std::fs::read(batch_summary.root_path.join("assets.bin")).unwrap()),
        sha256_bytes(&big_blob)
    );

    session.close(SessionCloseReason::UserDisconnected).await;
    host.shutdown().await;
    ctrl_transport.close();
}

// ===========================================================================
// Test 7: Permission gating (macOS TCC + Linux Wayland keep Controller active,
//         recheck_permissions() unlocks Host), UDP port-in-use HostPortFallback
//         updating local_device_info + DiscoveryBeacon.quic_port, and
//         InputError::ElevationRequired -> CoreEvent::InputElevationRequired
// ===========================================================================
#[tokio::test]
async fn permission_gating_windows_port_fallback_and_uac_feedback() {
    // --- 7a) Missing macOS TCC grants gate Host while keeping Controller usable; recheck unlocks Host! ---
    let mac_dir = tempdir().unwrap();
    let granted_flag = Arc::new(AtomicBool::new(false));
    let granted_for_cb = Arc::clone(&granted_flag);
    let injector_mac = Arc::new(Mutex::new(MockInjector::new()));
    let injector_for_factory = Arc::clone(&injector_mac);

    let mut mac_prefs = AppPreferences::for_test(mac_dir.path());
    mac_prefs.display_name = "Mac-Gated".into();

    let (mac_rt, mut mac_ev_rx) = CoreRuntime::start_with_hooks(
        mac_dir.path().to_path_buf(),
        mac_prefs,
        CoreRuntimeHooks {
            os_kind: OsKind::MacOS,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(move || {
                let ok = granted_for_cb.load(Ordering::SeqCst);
                sl_capture::evaluate_permission_report(OsKind::MacOS, ok, ok, None)
            }),
            host_backend_factory: Arc::new(move || {
                Ok((
                    Box::new(SharedCapturer::new(default_displays())),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(Arc::clone(&injector_for_factory)),
                    Box::new(SharedClipboard::new()),
                ))
            }),
            controller_clipboard_factory: Arc::new(|| Box::new(SharedClipboard::new())),
        },
    )
    .await
    .unwrap();

    assert!(!mac_rt.local_device_info().host_active);
    assert!(!mac_rt.permission_report().screen_recording_granted);

    // --- 7b) Linux Wayland blocks Host while keeping Controller usable! ---
    let wayland_dir = tempdir().unwrap();
    let (wayland_rt, _wl_ev_rx) = CoreRuntime::start_with_hooks(
        wayland_dir.path().to_path_buf(),
        AppPreferences::for_test(wayland_dir.path()),
        CoreRuntimeHooks {
            os_kind: OsKind::Linux,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(|| {
                sl_capture::evaluate_permission_report(OsKind::Linux, false, false, Some("wayland"))
            }),
            host_backend_factory: Arc::new(|| {
                Ok((
                    Box::new(SharedCapturer::new(default_displays())),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(SharedClipboard::new()),
                ))
            }),
            controller_clipboard_factory: Arc::new(|| Box::new(SharedClipboard::new())),
        },
    )
    .await
    .unwrap();

    assert!(wayland_rt.permission_report().wayland_host_blocked);
    assert!(!wayland_rt.local_device_info().host_active);

    // --- 7c) Windows UDP port-in-use fallback updates local_device_info + DiscoveryBeacon + emits HostPortFallback ---
    // Hold a UDP port on 127.0.0.1 so requested quic_port collides deterministically!
    let occupied_udp = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let occupied_port = occupied_udp.local_addr().unwrap().port();

    let win_dir = tempdir().unwrap();
    let mut win_prefs = AppPreferences::for_test(win_dir.path());
    win_prefs.display_name = "Win-Fallback".into();
    win_prefs.quic_port = occupied_port;

    let win_injector = Arc::new(Mutex::new(MockInjector::new()));
    let win_inj_factory = Arc::clone(&win_injector);

    let (win_rt, mut win_ev_rx) = CoreRuntime::start_with_hooks(
        win_dir.path().to_path_buf(),
        win_prefs,
        CoreRuntimeHooks {
            os_kind: OsKind::Windows,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(|| PermissionReport {
                screen_recording_granted: true,
                accessibility_granted: true,
                wayland_host_blocked: false,
                guidance: None,
            }),
            host_backend_factory: Arc::new(move || {
                Ok((
                    Box::new(SharedCapturer::new(default_displays())),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(Arc::clone(&win_inj_factory)),
                    Box::new(SharedClipboard::new()),
                ))
            }),
            controller_clipboard_factory: Arc::new(|| Box::new(SharedClipboard::new())),
        },
    )
    .await
    .unwrap();

    let fallback = recv_event_matching(&mut win_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::HostPortFallback { requested, actual } => Some((*requested, *actual)),
        _ => None,
    })
    .await
    .expect("HostPortFallback event must be emitted when requested UDP port is in use");

    assert_eq!(fallback.0, occupied_port);
    assert_ne!(fallback.1, occupied_port);
    assert_ne!(fallback.1, 0);
    assert_eq!(win_rt.local_device_info().quic_port, fallback.1);
    assert_eq!(win_rt.discovery_beacon_snapshot().quic_port, fallback.1);
    assert!(win_rt.local_device_info().host_active);

    // --- 7d) Wayland (Host-gated) node CAN STILL connect as Controller to Win-Fallback! ---
    // Connect Wayland node (Controller) to Win-Fallback's actual fallback port!
    let win_effective_addr = format!("127.0.0.1:{}", win_rt.local_device_info().quic_port);
    let wl_session = wayland_rt
        .connect_manual(win_effective_addr, 4096)
        .await
        .expect("Wayland node must still be able to connect as Controller!");
    assert_eq!(
        wl_session.state(),
        ControllerSessionState::PendingHostIdentityConfirmation
    );

    // Approve both sides (Controller ConfirmFirstUse + Host AllowOnce)
    let confirm_task = tokio::spawn({
        let wl_session = Arc::clone(&wl_session);
        async move {
            wl_session
                .confirm_host_identity(HostConfirmAction::ConfirmFirstUse)
                .await
        }
    });
    let host_req = recv_event_matching(&mut win_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("Win-Fallback should receive approval request from Wayland controller");
    win_rt
        .submit_host_approval(host_req.request_id, HostApprovalDecision::AllowOnce)
        .await
        .unwrap();
    confirm_task.await.unwrap().unwrap();
    assert_eq!(wl_session.state(), ControllerSessionState::Active);

    // --- 7e) Windows InputError::ElevationRequired emits CoreEvent::InputElevationRequired ---
    win_injector.lock().unwrap().set_simulate_elevation_error(true);
    wl_session
        .send_key_event(PhysicalKeyCode(0x04), true)
        .await
        .unwrap();
    let uac_event = recv_event_matching(&mut win_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::InputElevationRequired { message } => Some(message.clone()),
        _ => None,
    })
    .await;
    assert!(
        uac_event.is_some(),
        "InputError::ElevationRequired on Host MUST emit CoreEvent::InputElevationRequired"
    );

    // --- 7f) macOS recheck_permissions() auto-enables Host once TCC grants arrive! ---
    granted_flag.store(true, Ordering::SeqCst);
    let new_report = mac_rt.recheck_permissions().await.unwrap();
    assert!(new_report.screen_recording_granted && new_report.accessibility_granted);
    assert!(
        mac_rt.local_device_info().host_active,
        "recheck_permissions() must automatically activate Host when grants arrive"
    );
    assert_ne!(mac_rt.local_device_info().quic_port, 0);
    let perm_ev = recv_event_matching(&mut mac_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::PermissionStatusChanged { host_active, .. } if *host_active => Some(()),
        _ => None,
    })
    .await;
    assert!(perm_ev.is_some());

    wl_session.close(SessionCloseReason::UserDisconnected).await;
    win_rt.shutdown().await;
    mac_rt.shutdown().await;
    wayland_rt.shutdown().await;
    drop(occupied_udp);
}

// ===========================================================================
// Test 8: Static-screen periodic Ping/Pong & TelemetryUpdated heartbeat,
//         separate host_clipboard_enabled / peer_clipboard_enabled gating,
//         and atomic upload_local_paths pre-probe + folder-failure CoreEvent
// ===========================================================================
#[tokio::test]
async fn telemetry_heartbeat_clipboard_flag_isolation_and_atomic_upload_validation() {
    let host_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();

    let host_id = DeviceIdentity::load_or_generate(host_dir.path()).unwrap();
    let ctrl_id = DeviceIdentity::load_or_generate(ctrl_dir.path()).unwrap();

    let host_transport = loopback_transport(&host_id, None);
    let host_addr = host_transport.local_addr().unwrap();
    let ctrl_transport = loopback_transport(&ctrl_id, None);

    let mut trust = TrustedPeerStore::load(host_dir.path().join("trusted_peers.json")).unwrap();
    trust
        .trust(sl_identity::TrustedPeerRecord {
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
            display_name: "Host-Review".into(),
            last_ip: host_addr.ip().to_string(),
            quic_port: host_addr.port(),
            first_seen_at_unix: 100,
            last_connected_at_unix: 100,
        })
        .unwrap();

    let host_clip = SharedClipboard::new();
    let ctrl_clip = SharedClipboard::new();
    let capturer = SharedCapturer::new(default_displays());
    // Freeze capturer to a completely static frame so only frame_seq=1 is transmitted!
    capturer.set_fixed_frame(Some(make_solid_frame(0, 256, 192, 64, 64, 64)));

    let recv_dir = host_dir.path().join("recv");
    let (host_ev_tx, _host_ev_rx) = mpsc::channel(64);
    let (ctrl_ev_tx, mut ctrl_ev_rx) = mpsc::channel(256);

    let host = HostService::start_with_backends(
        HostServiceConfig {
            identity: host_id,
            display_name: "Host-Review".into(),
            os_kind: OsKind::Windows,
            accepting_connections: true,
            initial_target_fps: TargetFps::Fps60,
            initial_quality: QualityMode::Auto,
            initial_resolution: ResolutionPreset::Logical1x,
            initial_clipboard_enabled: true, // Host enables clipboard...
            hw_video_factory: None,
            hw_supported_codecs_override: None,
            hw_candidate_timeout: None,
        },
        HostBackends {
            transport: host_transport,
            trusted_store: trust,
            allowed_roots: AllowedRootsPolicy::new(
                vec![host_dir.path().to_path_buf()],
                recv_dir.clone(),
            )
            .unwrap(),
            capturer: Box::new(capturer.clone()),
            cursor_capturer: Box::new(MockCursorCapturer::new()),
            injector: Box::new(MockInjector::new()),
            clipboard: Box::new(host_clip.clone()),
            clock: Arc::new(SystemClock::new()),
        },
        host_ev_tx,
    )
    .await
    .unwrap();

    let session = ControllerSession::connect_with_backends(
        "sess-review".into(),
        ctrl_transport.clone(),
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
            clipboard_enabled: false, // ...while Controller starts with requested_clipboard = false!
            clipboard: Box::new(ctrl_clip.clone()),
            clipboard_poll_interval: Duration::from_millis(30),
        },
        ctrl_ev_tx,
    )
    .await
    .unwrap();
    assert_eq!(session.state(), ControllerSessionState::Active);

    // --- 8a) Static screen still emits initial TelemetryUpdated AND periodic heartbeat updates ---
    session.record_ws_present_ms(3.5);
    let first_telem = recv_event_matching(&mut ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::TelemetryUpdated { telemetry, .. } => Some(*telemetry),
        _ => None,
    })
    .await
    .expect("frame_seq == 1 or heartbeat must emit initial TelemetryUpdated on static screen");
    assert!(first_telem.pipeline_latency_ms >= 0.0);

    let second_telem = recv_event_matching(&mut ctrl_ev_rx, Duration::from_secs(2), |e| match e {
        CoreEvent::TelemetryUpdated { telemetry, .. } if telemetry.present_ms >= 3.0 => {
            Some(*telemetry)
        }
        _ => None,
    })
    .await
    .expect("500ms heartbeat must emit TelemetryUpdated with updated present_ms on static screen");
    assert!(second_telem.rtt_ms >= 0.0);
    assert!((second_telem.present_ms - 3.5).abs() < 0.01);

    // --- 8b) Separate host_clipboard_enabled vs peer_clipboard_enabled flags ---
    // Saving unrelated Host preferences (with clipboard_enabled=true) must NOT override
    // Controller's requested_clipboard == false!
    host.update_live_settings(
        Some("Host-Review-Renamed".into()),
        Some(TargetFps::Fps60),
        Some(QualityMode::Auto),
        Some(ResolutionPreset::Logical1x),
        Some(true),
        None,
    )
    .await
    .unwrap();
    host_clip.set_local(ClipboardContent::Text("should-not-leak-to-ctrl".into()));
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_eq!(
        ctrl_clip.current(),
        ClipboardContent::Empty,
        "saving Host prefs must NOT override Controller's requested_clipboard == false"
    );

    // Now Host disables clipboard while Controller tries SetClipboardEnabled(true) -> must stay blocked!
    host.update_live_settings(
        Some("Host-Review-Renamed".into()),
        Some(TargetFps::Fps60),
        Some(QualityMode::Auto),
        Some(ResolutionPreset::Logical1x),
        Some(false),
        None,
    )
    .await
    .unwrap();
    session.set_clipboard_enabled(true).await.unwrap();
    session.ping().await.unwrap();
    ctrl_clip.set_local(ClipboardContent::Text("ctrl-blocked-by-host-pref".into()));
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_ne!(
        host_clip.current(),
        ClipboardContent::Text("ctrl-blocked-by-host-pref".into()),
        "SetClipboardEnabled(true) from peer must still respect Host's clipboard_enabled=false"
    );

    // --- 8c) Atomic pre-probe in upload_local_paths & folder-upload failure TransferProgress ---
    let good_file = ctrl_dir.path().join("should_not_partially_upload.txt");
    std::fs::write(&good_file, b"atomic check").unwrap();
    let missing_file = ctrl_dir.path().join("does_not_exist_12345.bin");
    let err = session
        .upload_local_paths(vec![good_file.clone(), missing_file], None)
        .await
        .expect_err("invalid second path must fail upload_local_paths atomically");
    let _ = err;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !recv_dir.join("should_not_partially_upload.txt").exists(),
        "earlier valid path must NOT be partially uploaded when a later path fails validation"
    );

    // Uploading a folder to an unauthorized target_dir triggers Host BatchRejected, which must
    // emit a terminal CoreEvent::TransferProgress(Failed) so the UI does not silently stall!
    let folder = ctrl_dir.path().join("rejected_folder");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("a.txt"), b"hello").unwrap();
    let outside_dir = tempdir().unwrap();
    let batch_ids = session
        .upload_local_paths(
            vec![folder],
            Some(outside_dir.path().to_string_lossy().into_owned()),
        )
        .await
        .expect("probing valid folder should succeed before remote BatchStart");
    assert_eq!(batch_ids.len(), 1);

    let failed_ev = recv_event_matching(&mut ctrl_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::TransferProgress(p)
            if p.direction == TransferDirection::Upload
                && p.file_name == "rejected_folder"
                && matches!(p.state, TransferItemState::Failed(_)) =>
        {
            Some(p.clone())
        }
        _ => None,
    })
    .await;
    assert!(
        failed_ev.is_some(),
        "rejected folder upload must emit a terminal TransferProgress::Failed event"
    );

    session.close(SessionCloseReason::UserDisconnected).await;
    host.shutdown().await;
    ctrl_transport.close();
}

// ===========================================================================
// Test 9: Production dispatcher rejects ungranted FileTransfer stream with
//         CapacityExceeded (F-001) + overlapping Upload & Download use
//         disjoint parity IDs and cancel independently without clobbering (F-002)
// ===========================================================================
#[tokio::test]
async fn e2e_ungranted_file_stream_rejected_and_concurrent_upload_download_cancel_isolation() {
    let host_dir = tempdir().unwrap();
    let raw_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();

    let host_id = DeviceIdentity::load_or_generate(host_dir.path()).unwrap();
    let raw_id = DeviceIdentity::load_or_generate(raw_dir.path()).unwrap();
    let ctrl_id = DeviceIdentity::load_or_generate(ctrl_dir.path()).unwrap();

    // 1 MB/s shared-link cap keeps 2 MB transfers in-flight long enough to exercise concurrent
    // bidirectional overlap and independent mid-stream cancellation deterministically.
    const TWO_MB_PER_SEC: u64 = 2 * 1024 * 1024;
    let host_transport = loopback_transport(&host_id, Some(TWO_MB_PER_SEC));
    let host_addr = host_transport.local_addr().unwrap();
    let raw_transport = loopback_transport(&raw_id, Some(TWO_MB_PER_SEC));
    let ctrl_transport = loopback_transport(&ctrl_id, Some(TWO_MB_PER_SEC));

    let mut trust = TrustedPeerStore::load(host_dir.path().join("trusted_peers.json")).unwrap();
    trust
        .trust(sl_identity::TrustedPeerRecord {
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
            display_name: "Host-F001-F002".into(),
            last_ip: host_addr.ip().to_string(),
            quic_port: host_addr.port(),
            first_seen_at_unix: 100,
            last_connected_at_unix: 100,
        })
        .unwrap();

    let recv_dir = host_dir.path().join("recv");
    let (host_ev_tx, mut host_ev_rx) = mpsc::channel(64);
    let (ctrl_ev_tx, mut ctrl_ev_rx) = mpsc::channel(256);

    let host = HostService::start_with_backends(
        HostServiceConfig {
            identity: host_id,
            display_name: "Host-F001-F002".into(),
            os_kind: OsKind::Windows,
            accepting_connections: true,
            initial_target_fps: TargetFps::Fps60,
            initial_quality: QualityMode::Auto,
            initial_resolution: ResolutionPreset::Logical1x,
            initial_clipboard_enabled: false,
            hw_video_factory: None,
            hw_supported_codecs_override: None,
            hw_candidate_timeout: None,
        },
        HostBackends {
            transport: host_transport,
            trusted_store: trust,
            allowed_roots: AllowedRootsPolicy::new(
                vec![host_dir.path().to_path_buf()],
                recv_dir.clone(),
            )
            .unwrap(),
            capturer: Box::new(SharedCapturer::new(default_displays())),
            cursor_capturer: Box::new(MockCursorCapturer::new()),
            injector: Box::new(MockInjector::new()),
            clipboard: Box::new(SharedClipboard::new()),
            clock: Arc::new(SystemClock::new()),
        },
        host_ev_tx,
    )
    .await
    .unwrap();

    // --- (a) F-001: Ungranted raw StreamKind::FileTransfer rejected with CapacityExceeded ---
    let (raw_conn, _raw_ctrl_send, mut raw_ctrl_recv) =
        open_raw_pending_control(&raw_transport, host_addr, "Raw-Peer").await;
    let raw_req = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostApprovalRequested(r) if r.device_id == raw_id.device_id => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("host should emit HostApprovalRequested for raw peer");
    host.submit_approval(raw_req.request_id, HostApprovalDecision::AllowOnce)
        .await
        .unwrap();
    let dec: ControlMessage = tokio::time::timeout(
        Duration::from_secs(3),
        read_framed_async(&mut raw_ctrl_recv, MAX_CONTROL_FRAME_BYTES),
    )
    .await
    .expect("read AuthDecision timeout")
    .expect("read AuthDecision");
    assert!(matches!(
        dec,
        ControlMessage::AuthDecision(AuthDecision::Accepted { .. })
    ));

    // Open StreamKind::FileTransfer directly WITHOUT requesting a TransferSlotGrant!
    let (mut ungranted_send, mut ungranted_recv) = raw_conn
        .open_typed_bi(StreamKind::FileTransfer)
        .await
        .expect("open raw FileTransfer stream");
    let ungranted_offer = FileOffer {
        transfer_id: 999,
        request_id: None,
        batch_id: None,
        target_dir: None,
        relative_segments: vec!["ungranted.bin".into()],
        total_size: 4096,
        direction: TransferDirection::Upload,
    };
    write_framed_async(&mut ungranted_send, &ungranted_offer, MAX_CONTROL_FRAME_BYTES)
        .await
        .expect("write ungranted FileOffer");
    let accept: FileAccept = tokio::time::timeout(
        Duration::from_secs(3),
        read_framed_async(&mut ungranted_recv, MAX_CONTROL_FRAME_BYTES),
    )
    .await
    .expect("read rejection FileAccept timeout")
    .expect("read rejection FileAccept");
    assert!(!accept.accepted);
    assert_eq!(accept.reject_reason, Some(FileRejectReason::CapacityExceeded));
    assert!(
        !recv_dir.join("ungranted.bin").exists(),
        "rejected ungranted stream must not publish target file"
    );
    let staging_dir = recv_dir.join(".screenlink-staging");
    if staging_dir.exists() {
        let remaining: Vec<_> = std::fs::read_dir(&staging_dir).unwrap().collect();
        assert!(
            remaining.is_empty(),
            "rejected ungranted stream must not open any staging files: {remaining:?}"
        );
    }

    raw_conn.close(0, b"raw peer done");
    recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostSessionDisconnected { device_id, .. } if device_id == &raw_id.device_id => {
            Some(())
        }
        _ => None,
    })
    .await
    .expect("raw peer disconnect");
    raw_transport.close();

    // --- (b) F-002: Concurrent Upload + Download on fresh session use disjoint IDs & cancel independently ---
    let host_dl_1 = host_dir.path().join("host_dl_1.bin");
    let host_dl_2 = host_dir.path().join("host_dl_2.bin");
    let ctrl_up_1 = ctrl_dir.path().join("ctrl_up_1.bin");
    let ctrl_up_2 = ctrl_dir.path().join("ctrl_up_2.bin");
    let dl_bytes_1: Vec<u8> = (0..(2 * 1024 * 1024))
        .map(|i| ((i * 29 + 3) & 0xFF) as u8)
        .collect();
    let dl_bytes_2: Vec<u8> = (0..(2 * 1024 * 1024))
        .map(|i| ((i * 37 + 11) & 0xFF) as u8)
        .collect();
    let up_bytes_1: Vec<u8> = (0..(2 * 1024 * 1024))
        .map(|i| ((i * 41 + 5) & 0xFF) as u8)
        .collect();
    let up_bytes_2: Vec<u8> = (0..(2 * 1024 * 1024))
        .map(|i| ((i * 43 + 9) & 0xFF) as u8)
        .collect();
    std::fs::write(&host_dl_1, &dl_bytes_1).unwrap();
    std::fs::write(&host_dl_2, &dl_bytes_2).unwrap();
    std::fs::write(&ctrl_up_1, &up_bytes_1).unwrap();
    std::fs::write(&ctrl_up_2, &up_bytes_2).unwrap();

    let session = ControllerSession::connect_with_backends(
        "sess-f002".into(),
        ctrl_transport.clone(),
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
            clipboard: Box::new(SharedClipboard::new()),
            clipboard_poll_interval: Duration::from_millis(200),
        },
        ctrl_ev_tx,
    )
    .await
    .unwrap();
    assert_eq!(session.state(), ControllerSessionState::Active);

    // Pair 1: Launch Upload (odd id=1) & Download (even id=2) concurrently, cancel Upload 1 -> Download 2 completes!
    let ctrl_dl_dest_1 = ctrl_dir.path().join("dl_dest_1");
    let _req_1 = session
        .request_file_download(
            host_dl_1.to_string_lossy().into_owned(),
            ctrl_dl_dest_1.clone(),
            DownloadKind::SingleFile,
        )
        .await
        .unwrap();
    let up_ids_1 = session
        .upload_local_paths(vec![ctrl_up_1], None)
        .await
        .unwrap();
    assert_eq!(up_ids_1, vec![1], "Controller first transfer ID must be odd 1");
    let up_id_1 = up_ids_1[0];

    let mut up_1_active = false;
    let mut dl_id_1: Option<u64> = None;
    let wait_both_1 = tokio::time::Instant::now() + Duration::from_secs(5);
    while (!up_1_active || dl_id_1.is_none()) && tokio::time::Instant::now() < wait_both_1 {
        if let Some(ev) = recv_event_matching(&mut ctrl_ev_rx, Duration::from_millis(500), |e| {
            match e {
                CoreEvent::TransferProgress(p)
                    if matches!(p.state, TransferItemState::Active) =>
                {
                    Some(p.clone())
                }
                _ => None,
            }
        })
        .await
        {
            if ev.direction == TransferDirection::Upload && ev.transfer_id == up_id_1 {
                up_1_active = true;
            } else if ev.direction == TransferDirection::Download {
                dl_id_1 = Some(ev.transfer_id);
            }
        }
    }
    assert!(up_1_active, "Upload 1 must enter Active state");
    let dl_id_1 = dl_id_1.expect("Download 1 must enter Active state");
    assert_eq!(dl_id_1 % 2, 0, "Host first download transfer ID must be even, got {dl_id_1}");
    assert_ne!(up_id_1, dl_id_1);

    session.cancel_transfer(up_id_1).await.unwrap();

    let mut up_1_cancelled = false;
    let mut dl_1_completed: Option<std::path::PathBuf> = None;
    let settle_1 = tokio::time::Instant::now() + Duration::from_secs(10);
    while (!up_1_cancelled || dl_1_completed.is_none()) && tokio::time::Instant::now() < settle_1
    {
        if let Some(ev) = recv_event_matching(&mut ctrl_ev_rx, Duration::from_millis(500), |e| {
            match e {
                CoreEvent::TransferProgress(p)
                    if matches!(
                        p.state,
                        TransferItemState::Cancelled | TransferItemState::Completed(_)
                    ) =>
                {
                    Some(p.clone())
                }
                _ => None,
            }
        })
        .await
        {
            match (ev.direction, ev.transfer_id, ev.state) {
                (TransferDirection::Upload, tid, TransferItemState::Cancelled)
                    if tid == up_id_1 =>
                {
                    up_1_cancelled = true;
                }
                (TransferDirection::Download, tid, TransferItemState::Completed(path))
                    if tid == dl_id_1 =>
                {
                    dl_1_completed = Some(path);
                }
                (TransferDirection::Download, tid, TransferItemState::Cancelled)
                    if tid == dl_id_1 =>
                {
                    panic!("cancelling Upload {up_id_1} must NOT cancel Download {dl_id_1}");
                }
                _ => {}
            }
        }
    }
    assert!(up_1_cancelled, "Upload {up_id_1} must report Cancelled");
    let dl_1_path = dl_1_completed.expect("Download must complete cleanly after Upload cancel");
    assert_eq!(
        sha256_bytes(&std::fs::read(&dl_1_path).unwrap()),
        sha256_bytes(&dl_bytes_1)
    );
    assert!(
        !recv_dir.join("ctrl_up_1.bin").exists(),
        "cancelled upload must not publish partial file"
    );

    // Pair 2: Launch Upload (odd id=3) & Download (even id=4) concurrently, cancel Download 4 -> Upload 3 completes!
    let ctrl_dl_dest_2 = ctrl_dir.path().join("dl_dest_2");
    let _req_2 = session
        .request_file_download(
            host_dl_2.to_string_lossy().into_owned(),
            ctrl_dl_dest_2.clone(),
            DownloadKind::SingleFile,
        )
        .await
        .unwrap();
    let up_ids_2 = session
        .upload_local_paths(vec![ctrl_up_2], None)
        .await
        .unwrap();
    assert_eq!(up_ids_2, vec![3], "Controller second transfer ID must be odd 3");
    let up_id_2 = up_ids_2[0];

    let mut up_2_active = false;
    let mut dl_id_2: Option<u64> = None;
    let wait_both_2 = tokio::time::Instant::now() + Duration::from_secs(5);
    while (!up_2_active || dl_id_2.is_none()) && tokio::time::Instant::now() < wait_both_2 {
        if let Some(ev) = recv_event_matching(&mut ctrl_ev_rx, Duration::from_millis(500), |e| {
            match e {
                CoreEvent::TransferProgress(p)
                    if matches!(p.state, TransferItemState::Active) =>
                {
                    Some(p.clone())
                }
                _ => None,
            }
        })
        .await
        {
            if ev.direction == TransferDirection::Upload && ev.transfer_id == up_id_2 {
                up_2_active = true;
            } else if ev.direction == TransferDirection::Download && ev.transfer_id != dl_id_1 {
                dl_id_2 = Some(ev.transfer_id);
            }
        }
    }
    assert!(up_2_active, "Upload 3 must enter Active state");
    let dl_id_2 = dl_id_2.expect("Download 4 must enter Active state");
    assert_eq!(dl_id_2, 4, "Host second download transfer ID must be even 4");

    session.cancel_transfer(dl_id_2).await.unwrap();

    let mut dl_2_cancelled = false;
    let mut up_2_completed = false;
    let settle_2 = tokio::time::Instant::now() + Duration::from_secs(10);
    while (!dl_2_cancelled || !up_2_completed) && tokio::time::Instant::now() < settle_2 {
        if let Some(ev) = recv_event_matching(&mut ctrl_ev_rx, Duration::from_millis(500), |e| {
            match e {
                CoreEvent::TransferProgress(p)
                    if matches!(
                        p.state,
                        TransferItemState::Cancelled | TransferItemState::Completed(_)
                    ) =>
                {
                    Some(p.clone())
                }
                _ => None,
            }
        })
        .await
        {
            match (ev.direction, ev.transfer_id, ev.state) {
                (TransferDirection::Download, tid, TransferItemState::Cancelled)
                    if tid == dl_id_2 =>
                {
                    dl_2_cancelled = true;
                }
                (TransferDirection::Upload, tid, TransferItemState::Completed(_))
                    if tid == up_id_2 =>
                {
                    up_2_completed = true;
                }
                (TransferDirection::Upload, tid, TransferItemState::Cancelled)
                    if tid == up_id_2 =>
                {
                    panic!("cancelling Download {dl_id_2} must NOT cancel Upload {up_id_2}");
                }
                _ => {}
            }
        }
    }
    assert!(dl_2_cancelled, "Download {dl_id_2} must report Cancelled");
    assert!(up_2_completed, "Upload {up_id_2} must complete cleanly after Download cancel");
    assert_eq!(
        sha256_bytes(&std::fs::read(recv_dir.join("ctrl_up_2.bin")).unwrap()),
        sha256_bytes(&up_bytes_2)
    );
    assert!(
        !ctrl_dl_dest_2.join("host_dl_2.bin").exists(),
        "cancelled download must not publish partial file"
    );

    session.close(SessionCloseReason::UserDisconnected).await;
    host.shutdown().await;
    ctrl_transport.close();
}

// ===========================================================================
// Test 10: Cancelled download at full capacity holds Host slot until
//          Controller retires IncomingSlotClaimGuard (TransferSlotRelease),
//          then queued Download #4 starts and succeeds cleanly (F-001)
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_cancelled_download_at_capacity_holds_host_slot_until_controller_retires_claim() {
    let host_dir = tempdir().unwrap();
    let raw_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();

    let host_id = DeviceIdentity::load_or_generate(host_dir.path()).unwrap();
    let raw_id = DeviceIdentity::load_or_generate(raw_dir.path()).unwrap();
    let ctrl_id = DeviceIdentity::load_or_generate(ctrl_dir.path()).unwrap();

    const TWO_MB_PER_SEC: u64 = 2 * 1024 * 1024;
    let host_transport = loopback_transport(&host_id, Some(TWO_MB_PER_SEC));
    let host_addr = host_transport.local_addr().unwrap();
    let raw_transport = loopback_transport(&raw_id, Some(TWO_MB_PER_SEC));
    let ctrl_transport = loopback_transport(&ctrl_id, Some(TWO_MB_PER_SEC));

    let mut trust = TrustedPeerStore::load(host_dir.path().join("trusted_peers.json")).unwrap();
    trust
        .trust(sl_identity::TrustedPeerRecord {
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
            display_name: "Host-F001-ReleaseGate".into(),
            last_ip: host_addr.ip().to_string(),
            quic_port: host_addr.port(),
            first_seen_at_unix: 100,
            last_connected_at_unix: 100,
        })
        .unwrap();

    // Prepare 4 downloadable files for Part A (raw peer) and 4 larger files for Part B (full ControllerSession).
    let mut raw_files = Vec::new();
    let mut raw_payloads = Vec::new();
    for i in 1..=4usize {
        let p = host_dir.path().join(format!("raw_dl_{i}.bin"));
        let data: Vec<u8> = (0..(128 * 1024))
            .map(|k| ((k + i * 17) & 0xFF) as u8)
            .collect();
        std::fs::write(&p, &data).unwrap();
        raw_files.push(p);
        raw_payloads.push(data);
    }

    let capturer = SharedCapturer::new(default_displays());
    capturer.set_fixed_frame(Some(make_solid_frame(0, 256, 192, 64, 64, 64)));
    let recv_dir = host_dir.path().join("recv");
    let (host_ev_tx, mut host_ev_rx) = mpsc::channel(64);
    let (ctrl_ev_tx, mut ctrl_ev_rx) = mpsc::channel(256);

    let host = HostService::start_with_backends(
        HostServiceConfig {
            identity: host_id,
            display_name: "Host-F001-ReleaseGate".into(),
            os_kind: OsKind::Windows,
            accepting_connections: true,
            initial_target_fps: TargetFps::Fps60,
            initial_quality: QualityMode::Auto,
            initial_resolution: ResolutionPreset::Logical1x,
            initial_clipboard_enabled: false,
            hw_video_factory: None,
            hw_supported_codecs_override: None,
            hw_candidate_timeout: None,
        },
        HostBackends {
            transport: host_transport,
            trusted_store: trust,
            allowed_roots: AllowedRootsPolicy::new(
                vec![host_dir.path().to_path_buf()],
                recv_dir.clone(),
            )
            .unwrap(),
            capturer: Box::new(capturer),
            cursor_capturer: Box::new(MockCursorCapturer::new()),
            injector: Box::new(MockInjector::new()),
            clipboard: Box::new(SharedClipboard::new()),
            clock: Arc::new(SystemClock::new()),
        },
        host_ev_tx,
    )
    .await
    .unwrap();

    // --- Part A: Deterministic HostService test holding TransferSlotRelease on cancelled stream #1 ---
    let (raw_conn, mut raw_ctrl_send, mut raw_ctrl_recv) =
        open_raw_pending_control(&raw_transport, host_addr, "Raw-SlotGate").await;
    let raw_req = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostApprovalRequested(r) if r.device_id == raw_id.device_id => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("raw approval request");
    host.submit_approval(raw_req.request_id, HostApprovalDecision::AllowOnce)
        .await
        .unwrap();
    let dec: ControlMessage = tokio::time::timeout(
        Duration::from_secs(3),
        read_framed_async(&mut raw_ctrl_recv, MAX_CONTROL_FRAME_BYTES),
    )
    .await
    .expect("AuthDecision timeout")
    .expect("read AuthDecision");
    assert!(matches!(
        dec,
        ControlMessage::AuthDecision(AuthDecision::Accepted { .. })
    ));

    // Request 4 concurrent single-file downloads from HostService (max_slots = 3).
    for (idx, path) in raw_files.iter().enumerate() {
        write_framed_async(
            &mut raw_ctrl_send,
            &ControlMessage::RequestFileDownload {
                request_id: (idx as u64) + 1,
                remote_path: path.to_string_lossy().into_owned(),
                expected_kind: DownloadKind::SingleFile,
            },
            MAX_CONTROL_FRAME_BYTES,
        )
        .await
        .unwrap();
    }

    // Accept the 3 allowed FileTransfer streams from HostService and accept each FileOffer.
    let mut active_streams = Vec::new();
    for _ in 0..3 {
        let (kind, mut send, mut recv) =
            tokio::time::timeout(Duration::from_secs(3), raw_conn.accept_typed_bi())
                .await
                .expect("accept initial 3 download streams timeout")
                .expect("accept typed bi");
        assert_eq!(kind, StreamKind::FileTransfer);
        let offer: FileOffer = read_framed_async(&mut recv, MAX_CONTROL_FRAME_BYTES)
            .await
            .expect("read download offer");
        assert_eq!(offer.direction, TransferDirection::Download);
        write_framed_async(
            &mut send,
            &FileAccept {
                accepted: true,
                reject_reason: None,
            },
            MAX_CONTROL_FRAME_BYTES,
        )
        .await
        .expect("write FileAccept");
        active_streams.push((offer, send, recv));
    }

    // Confirm HostService does NOT open a 4th FileTransfer stream while 3 slots are active.
    assert!(
        tokio::time::timeout(Duration::from_millis(80), raw_conn.accept_typed_bi())
            .await
            .is_err(),
        "HostService must not open 4th FileTransfer stream while 3 downloads are active"
    );

    // Cancel the first download (e.g. active_streams[0]) WITHOUT sending TransferSlotRelease yet.
    let (cancelled_offer, _cancelled_send, mut cancelled_recv) = active_streams.remove(0);
    let cancelled_tid = cancelled_offer.transfer_id;
    write_framed_async(
        &mut raw_ctrl_send,
        &ControlMessage::TransferCancel {
            transfer_id: Some(cancelled_tid),
            batch_id: None,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();

    // Wait for HostService to abort/reset the cancelled download stream (dropping its TransferSlotPermit).
    let cancel_res = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::io::AsyncReadExt::read_to_end(&mut cancelled_recv, &mut Vec::new()),
    )
    .await
    .expect("cancelled stream read timeout");
    assert!(
        cancel_res.is_err(),
        "HostService must reset/abort cancelled download stream immediately"
    );

    // CRITICAL CHECK: Even after Host's sender aborted and dropped TransferSlotPermit, Host MUST
    // NOT start Download #4 until Controller retires its IncomingSlotClaimGuard via TransferSlotRelease!
    assert!(
        tokio::time::timeout(Duration::from_millis(150), raw_conn.accept_typed_bi())
            .await
            .is_err(),
        "HostService must keep cancelled download's slot reserved until TransferSlotRelease arrives"
    );

    // Now simulate Controller retiring its IncomingSlotClaimGuard by sending TransferSlotRelease.
    write_framed_async(
        &mut raw_ctrl_send,
        &ControlMessage::TransferSlotRelease {
            transfer_id: cancelled_tid,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();

    // HostService must IMMEDIATELY open Download #4!
    let (kind4, mut send4, mut recv4) =
        tokio::time::timeout(Duration::from_secs(3), raw_conn.accept_typed_bi())
            .await
            .expect("HostService must open Download #4 promptly after TransferSlotRelease")
            .expect("accept Download #4");
    assert_eq!(kind4, StreamKind::FileTransfer);
    let offer4: FileOffer = read_framed_async(&mut recv4, MAX_CONTROL_FRAME_BYTES)
        .await
        .expect("read offer4");
    write_framed_async(
        &mut send4,
        &FileAccept {
            accepted: true,
            reject_reason: None,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    active_streams.push((offer4, send4, recv4));

    // Drain the remaining 3 active downloads and verify every byte + SHA-256 matches!
    for (offer, send, mut recv) in active_streams {
        let mut buf = vec![0u8; offer.total_size as usize];
        tokio::io::AsyncReadExt::read_exact(&mut recv, &mut buf)
            .await
            .expect("read download payload");
        let finish: FileFinish = read_framed_async(&mut recv, MAX_CONTROL_FRAME_BYTES)
            .await
            .expect("read FileFinish");
        assert_eq!(sha256_bytes(&buf), finish.sha256);
        let idx = (offer.request_id.expect("request_id") - 1) as usize;
        assert_eq!(buf, raw_payloads[idx]);
        let mut send = send;
        let _ = send.finish();
        write_framed_async(
            &mut raw_ctrl_send,
            &ControlMessage::TransferSlotRelease {
                transfer_id: offer.transfer_id,
            },
            MAX_CONTROL_FRAME_BYTES,
        )
        .await
        .unwrap();
    }

    raw_conn.close(0, b"raw slot gate done");
    recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostSessionDisconnected { device_id, .. } if device_id == &raw_id.device_id => {
            Some(())
        }
        _ => None,
    })
    .await
    .expect("raw peer disconnect");
    raw_transport.close();

    // --- Part B: Full ControllerSession <-> HostService 4-download saturation + cancel ---
    let mut sess_files = Vec::new();
    let mut sess_shas = Vec::new();
    for i in 1..=4usize {
        let p = host_dir.path().join(format!("sess_dl_{i}.bin"));
        let data: Vec<u8> = (0..(1536 * 1024))
            .map(|k| ((k * 13 + i * 23) & 0xFF) as u8)
            .collect();
        sess_shas.push(sha256_bytes(&data));
        std::fs::write(&p, &data).unwrap();
        sess_files.push(p);
    }

    let session = ControllerSession::connect_with_backends(
        "sess-f001-sat".into(),
        ctrl_transport.clone(),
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
            clipboard: Box::new(SharedClipboard::new()),
            clipboard_poll_interval: Duration::from_millis(200),
        },
        ctrl_ev_tx,
    )
    .await
    .unwrap();
    assert_eq!(session.state(), ControllerSessionState::Active);

    let dest_dir = ctrl_dir.path().join("sat_downloads");
    for path in &sess_files {
        session
            .request_file_download(
                path.to_string_lossy().into_owned(),
                dest_dir.clone(),
                DownloadKind::SingleFile,
            )
            .await
            .unwrap();
    }

    // Wait until 3 distinct downloads reach Active, then cancel the first one while #4 is queued!
    let mut active_tids = Vec::new();
    let wait_active = tokio::time::Instant::now() + Duration::from_secs(5);
    while active_tids.len() < 3 && tokio::time::Instant::now() < wait_active {
        if let Some(tid) = recv_event_matching(&mut ctrl_ev_rx, Duration::from_millis(400), |e| {
            match e {
                CoreEvent::TransferProgress(p)
                    if p.direction == TransferDirection::Download
                        && matches!(p.state, TransferItemState::Active)
                        && !active_tids.contains(&p.transfer_id) =>
                {
                    Some(p.transfer_id)
                }
                CoreEvent::TransferProgress(p) if matches!(p.state, TransferItemState::Failed(_)) => {
                    panic!("unexpected download failure before cancel: {p:?}");
                }
                _ => None,
            }
        })
        .await
        {
            active_tids.push(tid);
        }
    }
    assert_eq!(active_tids.len(), 3, "expected 3 concurrent active downloads");

    let cancel_tid = active_tids[0];
    session.cancel_transfer(cancel_tid).await.unwrap();

    let mut saw_cancelled = false;
    let mut completed_files: Vec<(String, std::path::PathBuf)> = Vec::new();
    let settle = tokio::time::Instant::now() + Duration::from_secs(15);
    while (!saw_cancelled || completed_files.len() < 3) && tokio::time::Instant::now() < settle {
        if let Some(ev) = recv_event_matching(&mut ctrl_ev_rx, Duration::from_millis(500), |e| {
            match e {
                CoreEvent::TransferProgress(p)
                    if p.direction == TransferDirection::Download
                        && matches!(
                            p.state,
                            TransferItemState::Cancelled
                                | TransferItemState::Completed(_)
                                | TransferItemState::Failed(_)
                        ) =>
                {
                    Some(p.clone())
                }
                _ => None,
            }
        })
        .await
        {
            match ev.state {
                TransferItemState::Cancelled if ev.transfer_id == cancel_tid => {
                    saw_cancelled = true;
                }
                TransferItemState::Completed(path) => {
                    completed_files.push((ev.file_name, path));
                }
                TransferItemState::Failed(err) => {
                    panic!(
                        "queued Download #4 must NOT fail with CapacityExceeded or error: {} ({err})",
                        ev.file_name
                    );
                }
                _ => {}
            }
        }
    }
    assert!(saw_cancelled, "cancelled download {cancel_tid} must emit Cancelled");
    assert_eq!(
        completed_files.len(),
        3,
        "remaining 2 downloads + queued Download #4 must all complete: {completed_files:?}"
    );
    for (name, path) in &completed_files {
        let idx = match name.as_str() {
            "sess_dl_1.bin" => 0,
            "sess_dl_2.bin" => 1,
            "sess_dl_3.bin" => 2,
            "sess_dl_4.bin" => 3,
            other => panic!("unexpected file name {other}"),
        };
        assert_eq!(sha256_bytes(&std::fs::read(path).unwrap()), sess_shas[idx]);
    }

    session.close(SessionCloseReason::UserDisconnected).await;
    host.shutdown().await;
    ctrl_transport.close();
}

// ===========================================================================
// Test 11: Both Host and Controller reject wrong-namespace IDs in
//          TransferSlotRequest, BatchStart, and FileOffer without impacting
//          legitimate opposite-direction transfers (F-002)
// ===========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_conflicting_namespace_ids_rejected_without_clobbering_opposite_direction() {
    // --- Part A: Host rejects Controller-spoofed even IDs while Host Download 2 is active ---
    let host_dir = tempdir().unwrap();
    let spoof_dir = tempdir().unwrap();

    let host_id = DeviceIdentity::load_or_generate(host_dir.path()).unwrap();
    let spoof_id = DeviceIdentity::load_or_generate(spoof_dir.path()).unwrap();

    let host_transport = loopback_transport(&host_id, None);
    let host_addr = host_transport.local_addr().unwrap();
    let spoof_transport = loopback_transport(&spoof_id, None);

    let trust = TrustedPeerStore::load(host_dir.path().join("trusted_peers.json")).unwrap();
    let recv_dir = host_dir.path().join("recv");
    let (host_ev_tx, mut host_ev_rx) = mpsc::channel(64);

    let host = HostService::start_with_backends(
        HostServiceConfig {
            identity: host_id,
            display_name: "Host-F002-Namespace".into(),
            os_kind: OsKind::Windows,
            accepting_connections: true,
            initial_target_fps: TargetFps::Fps60,
            initial_quality: QualityMode::Auto,
            initial_resolution: ResolutionPreset::Logical1x,
            initial_clipboard_enabled: false,
            hw_video_factory: None,
            hw_supported_codecs_override: None,
            hw_candidate_timeout: None,
        },
        HostBackends {
            transport: host_transport,
            trusted_store: trust,
            allowed_roots: AllowedRootsPolicy::new(
                vec![host_dir.path().to_path_buf()],
                recv_dir.clone(),
            )
            .unwrap(),
            capturer: Box::new(SharedCapturer::new(default_displays())),
            cursor_capturer: Box::new(MockCursorCapturer::new()),
            injector: Box::new(MockInjector::new()),
            clipboard: Box::new(SharedClipboard::new()),
            clock: Arc::new(SystemClock::new()),
        },
        host_ev_tx,
    )
    .await
    .unwrap();

    let legit_dl_path = host_dir.path().join("legit_dl.bin");
    let legit_dl_bytes: Vec<u8> = (0..(128 * 1024))
        .map(|i| ((i * 31 + 7) & 0xFF) as u8)
        .collect();
    std::fs::write(&legit_dl_path, &legit_dl_bytes).unwrap();

    let (spoof_conn, mut spoof_ctrl_send, mut spoof_ctrl_recv) =
        open_raw_pending_control(&spoof_transport, host_addr, "Spoof-Ctrl").await;
    let req = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |e| match e {
        CoreEvent::HostApprovalRequested(r) if r.device_id == spoof_id.device_id => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("approval req");
    host.submit_approval(req.request_id, HostApprovalDecision::AllowOnce)
        .await
        .unwrap();
    let dec: ControlMessage = read_framed_async(&mut spoof_ctrl_recv, MAX_CONTROL_FRAME_BYTES)
        .await
        .expect("read AuthDecision");
    assert!(matches!(
        dec,
        ControlMessage::AuthDecision(AuthDecision::Accepted { .. })
    ));

    // Request a legitimate Download -> Host assigns transfer_id = 2 (even).
    write_framed_async(
        &mut spoof_ctrl_send,
        &ControlMessage::RequestFileDownload {
            request_id: 1,
            remote_path: legit_dl_path.to_string_lossy().into_owned(),
            expected_kind: DownloadKind::SingleFile,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();

    let (kind, mut dl_send, mut dl_recv) =
        tokio::time::timeout(Duration::from_secs(3), spoof_conn.accept_typed_bi())
            .await
            .expect("accept legit download stream")
            .expect("typed bi");
    assert_eq!(kind, StreamKind::FileTransfer);
    let dl_offer: FileOffer = read_framed_async(&mut dl_recv, MAX_CONTROL_FRAME_BYTES)
        .await
        .expect("read legit download offer");
    assert_eq!(dl_offer.transfer_id, 2);
    write_framed_async(
        &mut dl_send,
        &FileAccept {
            accepted: true,
            reject_reason: None,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();

    // While Host Download 2 is active, send even-namespace spoofs from Controller:
    // 1) TransferSlotRequest(2) must be ignored (no TransferSlotGrant(2)),
    // 2) BatchStart(2) must be rejected with BatchRejected(2),
    // 3) Upload FileOffer(transfer_id=2) must be rejected with UnauthorizedTarget,
    // 4) Upload FileOffer(transfer_id=3, batch_id=Some(2)) must be rejected with UnauthorizedTarget.
    write_framed_async(
        &mut spoof_ctrl_send,
        &ControlMessage::TransferSlotRequest { transfer_id: 2 },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();
    write_framed_async(
        &mut spoof_ctrl_send,
        &ControlMessage::BatchStart {
            batch_id: 2,
            request_id: None,
            root_folder_name: "spoof_dir".into(),
            target_dir: None,
            direction: TransferDirection::Upload,
        },
        MAX_CONTROL_FRAME_BYTES,
    )
    .await
    .unwrap();

    let saw_batch_rejected = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let msg: ControlMessage =
                read_framed_async(&mut spoof_ctrl_recv, MAX_CONTROL_FRAME_BYTES)
                    .await
                    .expect("read control msg");
            match msg {
                ControlMessage::TransferSlotGrant { transfer_id: 2 } => {
                    panic!("Host MUST NOT grant TransferSlotRequest with even transfer_id=2");
                }
                ControlMessage::BatchReady { batch_id: 2 } => {
                    panic!("Host MUST NOT accept BatchStart with even batch_id=2");
                }
                ControlMessage::BatchRejected { batch_id: 2, .. } => break true,
                _ => {}
            }
        }
    })
    .await
    .expect("BatchRejected(2) timeout");
    assert!(saw_batch_rejected);

    for (tid, bid, name) in [(2u64, None, "spoof_even.bin"), (3u64, Some(2u64), "spoof_batch.bin")]
    {
        let (mut up_send, mut up_recv) = spoof_conn
            .open_typed_bi(StreamKind::FileTransfer)
            .await
            .expect("open spoof upload");
        write_framed_async(
            &mut up_send,
            &FileOffer {
                transfer_id: tid,
                request_id: None,
                batch_id: bid,
                target_dir: None,
                relative_segments: vec![name.into()],
                total_size: 16,
                direction: TransferDirection::Upload,
            },
            MAX_CONTROL_FRAME_BYTES,
        )
        .await
        .unwrap();
        let reject: FileAccept = tokio::time::timeout(
            Duration::from_secs(3),
            read_framed_async(&mut up_recv, MAX_CONTROL_FRAME_BYTES),
        )
        .await
        .expect("read spoof rejection timeout")
        .expect("read spoof rejection");
        assert!(!reject.accepted);
        assert_eq!(reject.reject_reason, Some(FileRejectReason::UnauthorizedTarget));
    }

    assert!(!recv_dir.join("spoof_even.bin").exists());
    assert!(!recv_dir.join("spoof_batch.bin").exists());
    assert!(!recv_dir.join("spoof_dir").exists());

    // Legitimate Host Download 2 must complete cleanly with exact SHA-256!
    let mut got_dl = vec![0u8; legit_dl_bytes.len()];
    tokio::io::AsyncReadExt::read_exact(&mut dl_recv, &mut got_dl)
        .await
        .expect("read legit download");
    let dl_finish: FileFinish = read_framed_async(&mut dl_recv, MAX_CONTROL_FRAME_BYTES)
        .await
        .expect("read legit FileFinish");
    assert_eq!(sha256_bytes(&got_dl), dl_finish.sha256);
    assert_eq!(got_dl, legit_dl_bytes);
    let _ = dl_send.finish();

    spoof_conn.close(0, b"spoof test part A done");
    host.shutdown().await;
    spoof_transport.close();

    // --- Part B: ControllerSession rejects Host-spoofed odd IDs while Upload 1 is active ---
    let mock_host_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();
    let mock_host_id = DeviceIdentity::load_or_generate(mock_host_dir.path()).unwrap();
    let ctrl_id = DeviceIdentity::load_or_generate(ctrl_dir.path()).unwrap();

    let mock_host_transport = loopback_transport(&mock_host_id, None);
    let mock_host_addr = mock_host_transport.local_addr().unwrap();
    let ctrl_transport = loopback_transport(&ctrl_id, None);

    let mut known_hosts = KnownHostStore::load(ctrl_dir.path().join("known_hosts.json")).unwrap();
    known_hosts
        .record_or_update(KnownHostRecord {
            host_device_id: mock_host_id.device_id.clone(),
            display_name: "MockHost-Spoof".into(),
            last_ip: mock_host_addr.ip().to_string(),
            quic_port: mock_host_addr.port(),
            first_seen_at_unix: 100,
            last_connected_at_unix: 100,
        })
        .unwrap();

    let mock_host_task = tokio::spawn({
        let mock_host_transport = mock_host_transport.clone();
        let mock_host_device_id = mock_host_id.device_id.clone();
        async move {
            let conn = mock_host_transport.accept().await.expect("accept ctrl");
            let (kind, mut ctrl_send, mut ctrl_recv) =
                conn.accept_typed_bi().await.expect("accept control");
            assert_eq!(kind, StreamKind::Control);
            let _hello: ControlMessage = read_framed_async(&mut ctrl_recv, MAX_CONTROL_FRAME_BYTES)
                .await
                .expect("read AuthHello");
            write_framed_async(
                &mut ctrl_send,
                &ControlMessage::AuthDecision(AuthDecision::Accepted {
                    trusted: true,
                    host_info: HostInfo {
                        device_id: mock_host_device_id,
                        display_name: "MockHost-Spoof".into(),
                        os_kind: OsKind::Windows,
                    },
                    capabilities: HostCapabilities {
                        supported_shortcuts: Vec::new(),
                        supports_cursor_shape: false,
                        supports_unicode_text: false,
                        supported_hw_codecs: Vec::new(),
                    },
                    displays: default_displays(),
                }),
                MAX_CONTROL_FRAME_BYTES,
            )
            .await
            .expect("send Accepted");

            // Wait for TransferSlotRequest(1) from Controller's Upload 1 and grant it.
            loop {
                let msg: ControlMessage =
                    read_framed_async(&mut ctrl_recv, MAX_CONTROL_FRAME_BYTES)
                        .await
                        .expect("read ctrl");
                if let ControlMessage::TransferSlotRequest { transfer_id } = msg {
                    assert_eq!(transfer_id, 1);
                    write_framed_async(
                        &mut ctrl_send,
                        &ControlMessage::TransferSlotGrant { transfer_id },
                        MAX_CONTROL_FRAME_BYTES,
                    )
                    .await
                    .unwrap();
                    break;
                }
            }

            // Accept Controller's Upload 1 stream and hold it open while sending odd-ID spoofs!
            let (up_kind, mut up_send, mut up_recv) = loop {
                let (k, s, r) = conn.accept_typed_bi().await.expect("accept stream");
                if k == StreamKind::FileTransfer {
                    break (k, s, r);
                }
            };
            assert_eq!(up_kind, StreamKind::FileTransfer);
            let up_offer: FileOffer = read_framed_async(&mut up_recv, MAX_CONTROL_FRAME_BYTES)
                .await
                .expect("read Upload 1 offer");
            assert_eq!(up_offer.transfer_id, 1);
            write_framed_async(
                &mut up_send,
                &FileAccept {
                    accepted: true,
                    reject_reason: None,
                },
                MAX_CONTROL_FRAME_BYTES,
            )
            .await
            .unwrap();

            // Send odd batch_id=1 BatchStart -> Controller must return BatchRejected(1).
            write_framed_async(
                &mut ctrl_send,
                &ControlMessage::BatchStart {
                    batch_id: 1,
                    request_id: Some(99),
                    root_folder_name: "spoof_odd_batch".into(),
                    target_dir: None,
                    direction: TransferDirection::Download,
                },
                MAX_CONTROL_FRAME_BYTES,
            )
            .await
            .unwrap();
            loop {
                let msg: ControlMessage =
                    read_framed_async(&mut ctrl_recv, MAX_CONTROL_FRAME_BYTES)
                        .await
                        .expect("wait BatchRejected");
                match msg {
                    ControlMessage::BatchReady { batch_id: 1 } => {
                        panic!("Controller MUST NOT accept BatchStart with odd batch_id=1");
                    }
                    ControlMessage::BatchRejected { batch_id: 1, .. } => break,
                    _ => {}
                }
            }

            // Send odd transfer_id=1 Download FileOffer -> Controller must reject with UnauthorizedTarget.
            let (mut dl_send, mut dl_recv) = conn
                .open_typed_bi(StreamKind::FileTransfer)
                .await
                .expect("open spoof odd download");
            write_framed_async(
                &mut dl_send,
                &FileOffer {
                    transfer_id: 1,
                    request_id: Some(99),
                    batch_id: None,
                    target_dir: None,
                    relative_segments: vec!["spoof_odd.bin".into()],
                    total_size: 16,
                    direction: TransferDirection::Download,
                },
                MAX_CONTROL_FRAME_BYTES,
            )
            .await
            .unwrap();
            let reject: FileAccept = read_framed_async(&mut dl_recv, MAX_CONTROL_FRAME_BYTES)
                .await
                .expect("read odd download reject");
            assert!(!reject.accepted);
            assert_eq!(reject.reject_reason, Some(FileRejectReason::UnauthorizedTarget));

            // Now finish reading Controller's legitimate Upload 1!
            let mut got_up = vec![0u8; up_offer.total_size as usize];
            tokio::io::AsyncReadExt::read_exact(&mut up_recv, &mut got_up)
                .await
                .expect("read Upload 1 bytes");
            let up_finish: FileFinish = read_framed_async(&mut up_recv, MAX_CONTROL_FRAME_BYTES)
                .await
                .expect("read Upload 1 finish");
            assert_eq!(sha256_bytes(&got_up), up_finish.sha256);
            let _ = up_send.finish();
            (conn, ctrl_send, ctrl_recv, up_send, got_up)
        }
    });

    let (ctrl_ev_tx, mut ctrl_ev_rx) = mpsc::channel(128);
    let session = ControllerSession::connect_with_backends(
        "sess-f002-ctrl-ns".into(),
        ctrl_transport.clone(),
        HostSelection {
            expected_device_id: None,
            discovery_prefix: None,
            addr: mock_host_addr.to_string(),
        },
        Arc::new(Mutex::new(known_hosts)),
        Arc::new(SystemClock::new()),
        ControllerConfig {
            display_name: "Controller".into(),
            os_kind: OsKind::Windows,
            max_texture_size: 4096,
            clipboard_enabled: false,
            clipboard: Box::new(SharedClipboard::new()),
            clipboard_poll_interval: Duration::from_millis(200),
        },
        ctrl_ev_tx,
    )
    .await
    .unwrap();

    let up_file = ctrl_dir.path().join("legit_up.bin");
    let up_bytes = vec![0x7Cu8; 32 * 1024];
    std::fs::write(&up_file, &up_bytes).unwrap();
    let up_ids = session.upload_local_paths(vec![up_file], None).await.unwrap();
    assert_eq!(up_ids, vec![1]);

    let up_completed = recv_event_matching(&mut ctrl_ev_rx, Duration::from_secs(5), |e| match e {
        CoreEvent::TransferProgress(p)
            if p.transfer_id == 1 && matches!(p.state, TransferItemState::Completed(_)) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    assert!(
        up_completed.is_some(),
        "Controller Upload 1 must complete cleanly despite odd-ID spoofs"
    );

    let (_keep_conn, _keep_cs, _keep_cr, _keep_us, got_up) =
        mock_host_task.await.expect("mock host joined");
    assert_eq!(got_up, up_bytes);

    session.close(SessionCloseReason::UserDisconnected).await;
    ctrl_transport.close();
    mock_host_transport.close();
}

// ============================================================================
// Test 12: Self-connection rejected by BOTH Controller and Host (even if trusted)
// ============================================================================

#[tokio::test]
async fn self_connection_rejected_by_both_controller_and_host() {
    let dir = tempdir().unwrap();
    let recv_dir = dir.path().join("recv");
    std::fs::create_dir_all(&recv_dir).unwrap();

    let self_identity = DeviceIdentity::load_or_generate(dir.path()).unwrap();
    let host_transport = loopback_transport(&self_identity, None);
    let host_addr = host_transport.local_addr().unwrap();

    // Even if trusted_peers.json somehow contains our own DeviceId, Host MUST reject self!
    let mut trusted_store = TrustedPeerStore::load(dir.path().join("trusted_peers.json")).unwrap();
    trusted_store
        .trust(TrustedPeerRecord {
            device_id: self_identity.device_id.clone(),
            display_name: "SelfHost".into(),
            os_kind: OsKind::MacOS,
            trusted_at_unix: 100,
            last_connected_at_unix: 100,
            last_ip: "127.0.0.1".into(),
        })
        .unwrap();

    let clock = Arc::new(SystemClock::new());
    let (host_ev_tx, mut host_ev_rx) = mpsc::channel(64);
    let self_ctrl_transport = loopback_transport(&self_identity, None);
    let host = HostService::start_with_backends(
        HostServiceConfig {
            identity: self_identity,
            display_name: "SelfHost".into(),
            os_kind: OsKind::MacOS,
            accepting_connections: true,
            initial_target_fps: TargetFps::Fps30,
            initial_quality: QualityMode::Auto,
            initial_resolution: ResolutionPreset::Logical1x,
            initial_clipboard_enabled: true,
            hw_video_factory: None,
            hw_supported_codecs_override: None,
            hw_candidate_timeout: None,
        },
        HostBackends {
            transport: host_transport,
            trusted_store,
            allowed_roots: AllowedRootsPolicy::new(vec![recv_dir.clone()], recv_dir.clone())
                .unwrap(),
            capturer: Box::new(SharedCapturer::new(default_displays())),
            cursor_capturer: Box::new(MockCursorCapturer::new()),
            injector: Box::new(Arc::new(Mutex::new(MockInjector::new()))),
            clipboard: Box::new(SharedClipboard::new()),
            clock: clock.clone(),
        },
        host_ev_tx,
    )
    .await
    .unwrap();

    // 1) Controller dialing its own DeviceIdentity MUST fail immediately before KnownHost / window.
    let known_hosts = Arc::new(Mutex::new(
        KnownHostStore::load(dir.path().join("known_hosts.json")).unwrap(),
    ));
    let (ctrl_ev_tx, mut ctrl_ev_rx) = mpsc::channel(32);

    let err = match ControllerSession::connect_with_backends(
        "s-self-test".into(),
        self_ctrl_transport.clone(),
        HostSelection {
            expected_device_id: None,
            discovery_prefix: None,
            addr: host_addr.to_string(),
        },
        Arc::clone(&known_hosts),
        clock,
        ControllerConfig {
            display_name: "SelfController".into(),
            os_kind: OsKind::MacOS,
            max_texture_size: 4096,
            clipboard_enabled: true,
            clipboard: Box::new(SharedClipboard::new()),
            clipboard_poll_interval: Duration::from_millis(200),
        },
        ctrl_ev_tx,
    )
    .await
    {
        Ok(_) => panic!("connecting Controller to its own Host identity must be rejected"),
        Err(err) => err,
    };
    assert!(
        matches!(err, CoreError::SelfConnectionNotAllowed),
        "expected CoreError::SelfConnectionNotAllowed, got {err:?}"
    );
    assert!(
        known_hosts
            .lock()
            .unwrap()
            .list()
            .is_empty(),
        "rejected self-connection must not persist known_hosts"
    );
    assert!(
        ctrl_ev_rx.try_recv().is_err(),
        "rejected self-connection must not emit identity prompt or activation events"
    );

    // 2) Defense-in-depth: raw QUIC client presenting the same DeviceIdentity + AuthHello
    //    must be rejected directly by Host with RejectReason::SelfConnectionNotAllowed.
    let raw_conn = self_ctrl_transport.connect(host_addr).await.unwrap();
    let (mut ctrl_send, mut ctrl_recv) = raw_conn.open_typed_bi(StreamKind::Control).await.unwrap();
    write_framed_async(
        &mut ctrl_send,
        &ControlMessage::AuthHello(AuthHello {
            protocol_version: PROTOCOL_VERSION,
            display_name: "SelfSpoof".into(),
            os_kind: OsKind::MacOS,
            max_texture_size: 4096,
            requested_clipboard: true,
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
    .expect("read AuthDecision timeout")
    .expect("read AuthDecision");
    assert_eq!(
        decision,
        ControlMessage::AuthDecision(AuthDecision::Rejected {
            reason: RejectReason::SelfConnectionNotAllowed,
        })
    );

    // Confirm Host emitted zero approval prompts or active session events for self.
    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(ev) = host_ev_rx.try_recv() {
        assert!(
            !matches!(
                ev,
                CoreEvent::HostApprovalRequested(_) | CoreEvent::HostSessionConnected { .. }
            ),
            "Host must never prompt or activate a self-connection, saw {ev:?}"
        );
    }

    raw_conn.close(0, b"done");
    self_ctrl_transport.close();
    host.shutdown().await;
}
