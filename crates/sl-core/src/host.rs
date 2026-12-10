use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use sl_capture::{
    compute_target_dimensions, create_hw_video_encoder, mode_fits_caps, parse_avcc_sps_info,
    probe_supported_hw_codecs, profile_matches_accepted, validate_avcc_payload, CaptureError,
    CapturedFrame, CursorCapturer, HwEncodedFrame, HwVideoConfig, HwVideoEncoderSession,
    HwVideoError, ScreenCapturer,
};
use sl_clipboard::{ClipboardBackend, ClipboardSyncEngine};
use sl_codec::TileEncoder;
use sl_identity::{DeviceIdentity, TrustedPeerRecord, TrustedPeerStore};
use sl_input::{host_capabilities_for_os, InputError, InputInjector, PointerSequencer};
use sl_protocol::{
    decode_frame, encode_frame, read_framed_async, write_framed_async, AuthDecision, AuthHello,
    AvcProfileSpec, CaptureStatus, ClipboardPacket, ControlMessage, DeviceId, DisplayInfo,
    DownloadKind, FileOffer, FileRejectReason, HostInfo, HwVideoModeCap, HwVideoPacket, OsKind,
    PointerDatagram, ProtocolError, QualityMode, RejectReason, ResolutionPreset,
    SessionCloseReason, StreamKind, TargetFps, TransferDirection, VideoCodecKind,
    VideoPipelineKind, MAX_CLIPBOARD_IMAGE_BYTES, MAX_CODEC_CONFIG_BYTES, MAX_CONTROL_FRAME_BYTES,
    MAX_HW_VIDEO_PAYLOAD_BYTES, MAX_HW_VIDEO_WIRE_BYTES, MAX_VIDEO_FRAME_BYTES, PROTOCOL_VERSION,
};
use sl_transfer::{
    is_controller_initiated_id, read_file_offer, reject_file_offer, AllowedRootsPolicy,
    BatchTracker, CancellationToken, TransferEngine, TransferItemState as RawTransferItemState,
    TransferSlotCoordinator, DEFAULT_MAX_CONCURRENT_FILE_STREAMS,
};
use sl_transport::{quinn, PeerConnection, QuicTransport, TransportError};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot, watch, Notify, OnceCell};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::clock::Clock;
use crate::events::{
    emit_core_event, ActiveIncomingSessionInfo, BatchSummary, CoreEvent, HostApprovalDecision,
    HostApprovalRequest, TransferProgressEvent, TrustedPeerInfo,
};
use crate::CoreError;

pub const PENDING_REJECT_COOLDOWN_MS: u64 = 10_000;
pub const MAX_PENDING_REQUESTS: usize = 5;
pub const PENDING_EXPIRY_MS: u64 = 60_000;
pub const MAX_QUIC_VIDEO_INFLIGHT: usize = 2;
pub const MAX_ADAPTIVE_VIDEO_INFLIGHT: usize = 6;
pub const ORDINARY_DELTA_STALL_MS: u64 = 150;
const DELTA_STALL_MAX_MS: u64 = 1_500;
const DELTA_MIN_RATE_BPS: u64 = 512 * 1024;
pub const KEYFRAME_NO_PROGRESS_MS: u64 = 500;
pub const KEYFRAME_ACK_MIN_MS: u64 = 1_000;
pub const KEYFRAME_MIN_RATE_BPS: u64 = 128 * 1024;
const VIDEO_WRITE_CHUNK_BYTES: usize = 16 * 1024;
const SECURE_DESKTOP_RETRY_INITIAL_MS: u64 = 150;
const SECURE_DESKTOP_RETRY_MAX_MS: u64 = 500;
const CLIPBOARD_POLL_INTERVAL_MS: u64 = 100;
const BATCH_READY_TIMEOUT: Duration = Duration::from_secs(5);
const ELEVATION_EVENT_DEBOUNCE: Duration = Duration::from_secs(3);

const CODE_NORMAL_CLOSE: u32 = 0;
const CODE_PROTOCOL_VIOLATION: u32 = 1;
const CODE_REJECTED: u32 = 2;
const CODE_REPLACED: u32 = 3;
const CODE_TRUST_REVOKED: u32 = 4;
const STREAM_ERR_PENDING_REJECTED: u32 = 0x10;

static CACHED_HOST_HW_CODECS: OnceCell<Vec<VideoCodecKind>> = OnceCell::const_new();

async fn resolve_supported_hw_codecs(
    override_codecs: Option<Vec<VideoCodecKind>>,
) -> Vec<VideoCodecKind> {
    if let Some(codecs) = override_codecs {
        return codecs;
    }
    CACHED_HOST_HW_CODECS
        .get_or_init(|| async {
            tokio::task::spawn_blocking(probe_supported_hw_codecs)
                .await
                .unwrap_or_default()
        })
        .await
        .clone()
}

pub const DEFAULT_HW_CANDIDATE_TIMEOUT: Duration = Duration::from_millis(2500);
const HW_ABR_MIN_BITRATE_BPS: u32 = 4_000_000;
const HW_ABR_RECOVERY_INTERVAL: Duration = Duration::from_secs(3);
const HW_MAX_UNACKED_AGE_MS: u64 = 120;
const HW_STALL_MIN_MS: u64 = 250;
const CURSOR_POLL_INTERVAL_MS: u64 = 20;

pub type HwVideoFactory = Arc<
    dyn Fn(HwVideoConfig) -> Result<Box<dyn HwVideoEncoderSession>, HwVideoError> + Send + Sync,
>;

/// Configuration parameters for [`HostService`].
#[derive(Clone)]
pub struct HostServiceConfig {
    pub identity: DeviceIdentity,
    pub display_name: String,
    pub os_kind: OsKind,
    pub accepting_connections: bool,
    pub initial_target_fps: TargetFps,
    pub initial_quality: QualityMode,
    pub initial_resolution: ResolutionPreset,
    pub initial_clipboard_enabled: bool,
    pub hw_video_factory: Option<HwVideoFactory>,
    pub hw_supported_codecs_override: Option<Vec<VideoCodecKind>>,
    pub hw_candidate_timeout: Option<Duration>,
}

impl fmt::Debug for HostServiceConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostServiceConfig")
            .field("identity", &self.identity.device_id)
            .field("display_name", &self.display_name)
            .field("os_kind", &self.os_kind)
            .field("accepting_connections", &self.accepting_connections)
            .field("initial_target_fps", &self.initial_target_fps)
            .field("initial_quality", &self.initial_quality)
            .field("initial_resolution", &self.initial_resolution)
            .field("initial_clipboard_enabled", &self.initial_clipboard_enabled)
            .field("hw_video_factory", &self.hw_video_factory.is_some())
            .field(
                "hw_supported_codecs_override",
                &self.hw_supported_codecs_override,
            )
            .field("hw_candidate_timeout", &self.hw_candidate_timeout)
            .finish()
    }
}

impl HostServiceConfig {
    pub fn new(identity: DeviceIdentity, display_name: String, os_kind: OsKind) -> Self {
        Self {
            identity,
            display_name,
            os_kind,
            accepting_connections: true,
            initial_target_fps: TargetFps::default(),
            initial_quality: QualityMode::default(),
            initial_resolution: ResolutionPreset::default(),
            initial_clipboard_enabled: true,
            hw_video_factory: None,
            hw_supported_codecs_override: None,
            hw_candidate_timeout: None,
        }
    }
}

/// Injectable platform and storage backends for [`HostService::start_with_backends`].
pub struct HostBackends {
    pub transport: QuicTransport,
    pub trusted_store: TrustedPeerStore,
    pub allowed_roots: AllowedRootsPolicy,
    pub capturer: Box<dyn ScreenCapturer>,
    pub cursor_capturer: Box<dyn CursorCapturer>,
    pub injector: Box<dyn InputInjector>,
    pub clipboard: Box<dyn ClipboardBackend>,
    pub clock: Arc<dyn Clock>,
}

struct HostSessionResources {
    capturer: Box<dyn ScreenCapturer>,
    cursor_capturer: Box<dyn CursorCapturer>,
    injector: Box<dyn InputInjector>,
    clipboard: Box<dyn ClipboardBackend>,
}

/// Handle to a running [`HostService`] owning the QUIC accept loop and single serialized admission actor.
pub struct HostService {
    local_addr: std::net::SocketAddr,
    transport: QuicTransport,
    admission_tx: mpsc::Sender<AdmissionCmd>,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
    actor_task: Mutex<Option<JoinHandle<()>>>,
}

impl HostService {
    /// Start a Host service with explicitly injected backends and clock (production and E2E tests).
    pub async fn start_with_backends(
        config: HostServiceConfig,
        backends: HostBackends,
        event_tx: mpsc::Sender<CoreEvent>,
    ) -> Result<Self, CoreError> {
        let local_addr = backends.transport.local_addr()?;
        let (admission_tx, admission_rx) = mpsc::channel(256);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let transport_for_accept = backends.transport.clone();
        let admission_for_accept = admission_tx.clone();
        let shutdown_for_accept = shutdown_rx.clone();

        let resources = HostSessionResources {
            capturer: backends.capturer,
            cursor_capturer: backends.cursor_capturer,
            injector: backends.injector,
            clipboard: backends.clipboard,
        };

        let actor = AdmissionActor {
            local_device_id: backends.transport.local_device_id().clone(),
            config,
            trusted_store: backends.trusted_store,
            allowed_roots: Arc::new(RwLock::new(backends.allowed_roots)),
            clock: backends.clock,
            event_tx,
            next_request_id: 1,
            pending_requests: HashMap::new(),
            cooldowns: HashMap::new(),
            active_session: None,
            resources: Some(resources),
        };

        let actor_task = tokio::spawn(actor.run(admission_rx, shutdown_rx));
        let accept_task = tokio::spawn(run_accept_loop(
            transport_for_accept,
            admission_for_accept,
            shutdown_for_accept,
        ));

        Ok(Self {
            local_addr,
            transport: backends.transport,
            admission_tx,
            shutdown_tx,
            accept_task: Mutex::new(Some(accept_task)),
            actor_task: Mutex::new(Some(actor_task)),
        })
    }

    pub fn local_addr(&self) -> std::net::SocketAddr {
        self.local_addr
    }

    pub async fn submit_approval(
        &self,
        request_id: u64,
        decision: HostApprovalDecision,
    ) -> Result<(), CoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.admission_tx
            .send(AdmissionCmd::SubmitApproval {
                request_id,
                decision,
                reply_tx,
            })
            .await
            .map_err(|_| CoreError::HostUnavailable("host admission actor stopped".into()))?;
        reply_rx
            .await
            .map_err(|_| CoreError::HostUnavailable("host admission actor dropped".into()))?
    }

    pub async fn list_trusted_peers(&self) -> Vec<TrustedPeerInfo> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .admission_tx
            .send(AdmissionCmd::ListTrustedPeers { reply_tx })
            .await
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.await.unwrap_or_default()
    }

    pub async fn pending_approval_requests(&self) -> Vec<HostApprovalRequest> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .admission_tx
            .send(AdmissionCmd::GetPendingApprovals { reply_tx })
            .await
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.await.unwrap_or_default()
    }

    pub async fn active_incoming_session(&self) -> Option<ActiveIncomingSessionInfo> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .admission_tx
            .send(AdmissionCmd::GetActiveSession { reply_tx })
            .await
            .is_err()
        {
            return None;
        }
        reply_rx.await.unwrap_or(None)
    }

    #[doc(hidden)]
    pub async fn debug_active_session_quality(&self) -> Option<QualityMode> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .admission_tx
            .send(AdmissionCmd::GetActiveSessionQuality { reply_tx })
            .await
            .is_err()
        {
            return None;
        }
        reply_rx.await.unwrap_or(None)
    }

    pub async fn snapshot_state(
        &self,
    ) -> (
        Option<ActiveIncomingSessionInfo>,
        Vec<HostApprovalRequest>,
        Vec<TrustedPeerInfo>,
    ) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .admission_tx
            .send(AdmissionCmd::GetSnapshotState { reply_tx })
            .await
            .is_err()
        {
            return (None, Vec::new(), Vec::new());
        }
        reply_rx.await.unwrap_or_default()
    }

    pub async fn revoke_trusted_peer(&self, device_id: DeviceId) -> Result<bool, CoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.admission_tx
            .send(AdmissionCmd::RevokeTrustedPeer {
                device_id,
                reply_tx,
            })
            .await
            .map_err(|_| CoreError::HostUnavailable("host admission actor stopped".into()))?;
        reply_rx
            .await
            .map_err(|_| CoreError::HostUnavailable("host admission actor dropped".into()))?
    }

    pub async fn set_accepting_connections(&self, accepting: bool) -> Result<(), CoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.admission_tx
            .send(AdmissionCmd::SetAccepting {
                accepting,
                reply_tx,
            })
            .await
            .map_err(|_| CoreError::HostUnavailable("host admission actor stopped".into()))?;
        reply_rx
            .await
            .map_err(|_| CoreError::HostUnavailable("host admission actor dropped".into()))
    }

    pub async fn update_live_settings(
        &self,
        display_name: Option<String>,
        target_fps: Option<TargetFps>,
        quality: Option<QualityMode>,
        resolution: Option<ResolutionPreset>,
        clipboard_enabled: Option<bool>,
        allowed_roots: Option<AllowedRootsPolicy>,
    ) -> Result<(), CoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.admission_tx
            .send(AdmissionCmd::UpdateSettings {
                display_name,
                target_fps,
                quality,
                resolution,
                clipboard_enabled,
                allowed_roots,
                reply_tx,
            })
            .await
            .map_err(|_| CoreError::HostUnavailable("host admission actor stopped".into()))?;
        reply_rx
            .await
            .map_err(|_| CoreError::HostUnavailable("host admission actor dropped".into()))
    }

    pub async fn disconnect_active_session(&self, reason: SessionCloseReason) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .admission_tx
            .send(AdmissionCmd::DisconnectActive { reason, reply_tx })
            .await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }

    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        self.transport.close();
        let accept = self
            .accept_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = accept {
            let _ = handle.await;
        }
        let actor = self
            .actor_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = actor {
            let _ = handle.await;
        }
    }
}

impl Drop for HostService {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        self.transport.close();
    }
}

// ---------------------------------------------------------------------------
// Control writer helper (prioritized through optional SharedLinkLimiter)
// ---------------------------------------------------------------------------

struct ControlWriteReq {
    msg: ControlMessage,
    finish_and_wait_ack: bool,
    done: Option<oneshot::Sender<Result<(), CoreError>>>,
}

#[derive(Clone)]
struct ControlSender {
    tx: mpsc::UnboundedSender<ControlWriteReq>,
}

impl ControlSender {
    fn send_nowait(&self, msg: ControlMessage) -> Result<(), CoreError> {
        self.tx
            .send(ControlWriteReq {
                msg,
                finish_and_wait_ack: false,
                done: None,
            })
            .map_err(|_| CoreError::InvalidState("control stream closed".into()))
    }

    async fn send_and_flush(&self, msg: ControlMessage) -> Result<(), CoreError> {
        let (done_tx, done_rx) = oneshot::channel();
        self.tx
            .send(ControlWriteReq {
                msg,
                finish_and_wait_ack: false,
                done: Some(done_tx),
            })
            .map_err(|_| CoreError::InvalidState("control stream closed".into()))?;
        done_rx
            .await
            .map_err(|_| CoreError::InvalidState("control writer dropped".into()))?
    }

    async fn send_final_and_wait_ack(&self, msg: ControlMessage) -> Result<(), CoreError> {
        let (done_tx, done_rx) = oneshot::channel();
        self.tx
            .send(ControlWriteReq {
                msg,
                finish_and_wait_ack: true,
                done: Some(done_tx),
            })
            .map_err(|_| CoreError::InvalidState("control stream closed".into()))?;
        done_rx
            .await
            .map_err(|_| CoreError::InvalidState("control writer dropped".into()))?
    }

    fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

fn spawn_control_writer(
    mut send: quinn::SendStream,
    conn: PeerConnection,
) -> (ControlSender, JoinHandle<()>) {
    let (tx, mut rx) = mpsc::unbounded_channel::<ControlWriteReq>();
    let handle = tokio::spawn(async move {
        let limiter = conn.shared_limiter();
        while let Some(req) = rx.recv().await {
            let finish_after = req.finish_and_wait_ack;
            let res: Result<(), CoreError> = async {
                let encoded = encode_frame(&req.msg, MAX_CONTROL_FRAME_BYTES)?;
                if let Some(lim) = &limiter {
                    lim.acquire_priority(encoded.len(), true).await;
                }
                AsyncWriteExt::write_all(&mut send, &encoded).await?;
                if finish_after {
                    let _ = send.finish();
                    // Wait until peer's QUIC transport ACKs the final stream bytes + FIN so
                    // an immediate `conn.close()` never drops the final AuthDecision/SessionClose.
                    let _ = tokio::time::timeout(Duration::from_millis(150), send.stopped()).await;
                }
                Ok(())
            }
            .await;
            let failed = res.is_err();
            if let Some(done) = req.done {
                let _ = done.send(res);
            }
            if failed || finish_after {
                break;
            }
        }
        let _ = send.finish();
    });
    (ControlSender { tx }, handle)
}

// ---------------------------------------------------------------------------
// Per-connection PendingApproval gate & single incoming stream dispatcher
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum ConnPhase {
    PendingApproval,
    Active(Box<ActiveSessionDispatch>),
    Closed,
}

async fn run_accept_loop(
    transport: QuicTransport,
    admission_tx: mpsc::Sender<AdmissionCmd>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let next_conn_id = AtomicU64::new(1);
    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = transport.accept() => {
                let Some(conn) = accepted else {
                    break;
                };
                let conn_id = next_conn_id.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(handle_incoming_connection(
                    conn_id,
                    conn,
                    admission_tx.clone(),
                ));
            }
        }
    }
}

fn is_stream_local_accept_err(err: &TransportError) -> bool {
    match err {
        TransportError::Protocol(ProtocolError::InvalidStreamKind(_)) => true,
        TransportError::ReadExact(quinn::ReadExactError::FinishedEarly(_)) => true,
        TransportError::ReadExact(quinn::ReadExactError::ReadError(read_err)) => {
            !matches!(read_err, quinn::ReadError::ConnectionLost(_))
        }
        _ => false,
    }
}

async fn handle_incoming_connection(
    conn_id: u64,
    conn: PeerConnection,
    admission_tx: mpsc::Sender<AdmissionCmd>,
) {
    let conn_alive = Arc::new(AtomicBool::new(true));
    let (phase_tx, phase_rx) = watch::channel(ConnPhase::PendingApproval);

    // Watch QUIC connection closure so stale pending approvals fail closed immediately.
    let close_watcher = tokio::spawn({
        let conn = conn.clone();
        let conn_alive = Arc::clone(&conn_alive);
        let admission_tx = admission_tx.clone();
        async move {
            conn.closed().await;
            conn_alive.store(false, Ordering::SeqCst);
            let _ = admission_tx
                .send(AdmissionCmd::ConnectionDropped { conn_id })
                .await;
        }
    });

    // Host never accepts unidirectional streams from Controller; reject any immediately.
    let uni_rejector = tokio::spawn({
        let conn = conn.clone();
        async move {
            loop {
                match conn.accept_typed_uni().await {
                    Ok((_kind, mut recv)) => {
                        let _ = recv.stop(STREAM_ERR_PENDING_REJECTED.into());
                    }
                    Err(ref err) if is_stream_local_accept_err(err) => {
                        debug!(%err, "ignoring stream-local incoming uni accept error on Host");
                        continue;
                    }
                    Err(_) => break,
                }
            }
        }
    });

    // Single datagram dispatcher gated by PendingApproval before domain input injection.
    let datagram_task = tokio::spawn({
        let conn = conn.clone();
        let phase_rx = phase_rx.clone();
        async move {
            while let Ok(bytes) = conn.read_datagram().await {
                let phase = phase_rx.borrow().clone();
                match phase {
                    ConnPhase::PendingApproval => {
                        // Silently drop Pointer Datagrams while PendingApproval (keep connection alive).
                        continue;
                    }
                    ConnPhase::Active(dispatch) => {
                        if let Ok(dg) = decode_frame::<PointerDatagram>(&bytes, 1024) {
                            conn.pacer().notify_interactive_activity();
                            dispatch.handle_pointer_datagram(dg);
                        }
                    }
                    ConnPhase::Closed => break,
                }
            }
        }
    });

    // Single incoming bidirectional stream accept-and-dispatch loop on Host.
    let mut control_accepted = false;
    let mut phase_tx_opt = Some(phase_tx);

    loop {
        let (kind, mut send, mut recv) = match conn.accept_typed_bi().await {
            Ok(s) => s,
            Err(ref err) if is_stream_local_accept_err(err) => {
                debug!(%err, "ignoring stream-local incoming bi accept error on Host");
                continue;
            }
            Err(_) => break,
        };

        if !control_accepted && kind == StreamKind::Control {
            control_accepted = true;
            let (ctrl_sender, _writer_handle) = spawn_control_writer(send, conn.clone());
            let phase_tx_for_ctrl = phase_tx_opt.take().expect("phase_tx once");
            tokio::spawn(run_host_control_reader(
                conn_id,
                conn.clone(),
                recv,
                ctrl_sender,
                phase_tx_for_ctrl,
                phase_rx.clone(),
                Arc::clone(&conn_alive),
                admission_tx.clone(),
            ));
            continue;
        }

        let phase = phase_rx.borrow().clone();
        match phase {
            ConnPhase::PendingApproval | ConnPhase::Closed => {
                // Reject ALL non-Control (or duplicate Control) streams while PendingApproval!
                let _ = send.reset(STREAM_ERR_PENDING_REJECTED.into());
                let _ = recv.stop(STREAM_ERR_PENDING_REJECTED.into());
            }
            ConnPhase::Active(dispatch) => match kind {
                StreamKind::Clipboard => {
                    dispatch.attach_clipboard_stream(send, recv);
                }
                StreamKind::FileTransfer => {
                    tokio::spawn(async move {
                        dispatch.handle_incoming_file_stream(send, recv).await;
                    });
                }
                StreamKind::Control | StreamKind::VideoUni | StreamKind::HwVideoUni => {
                    let _ = send.reset(STREAM_ERR_PENDING_REJECTED.into());
                    let _ = recv.stop(STREAM_ERR_PENDING_REJECTED.into());
                }
            },
        }
    }

    conn_alive.store(false, Ordering::SeqCst);
    uni_rejector.abort();
    datagram_task.abort();
    let _ = close_watcher.await;
}

#[allow(clippy::too_many_arguments)]
async fn run_host_control_reader(
    conn_id: u64,
    conn: PeerConnection,
    mut recv: quinn::RecvStream,
    ctrl_sender: ControlSender,
    phase_tx: watch::Sender<ConnPhase>,
    phase_rx: watch::Receiver<ConnPhase>,
    conn_alive: Arc<AtomicBool>,
    admission_tx: mpsc::Sender<AdmissionCmd>,
) {
    let mut hello_seen = false;
    let mut phase_tx_opt = Some(phase_tx);

    loop {
        let msg = match read_framed_async::<_, ControlMessage>(&mut recv, MAX_CONTROL_FRAME_BYTES)
            .await
        {
            Ok(m) => m,
            Err(_) => {
                conn_alive.store(false, Ordering::SeqCst);
                let _ = admission_tx
                    .send(AdmissionCmd::ConnectionDropped { conn_id })
                    .await;
                break;
            }
        };

        let phase = phase_rx.borrow().clone();
        match phase {
            ConnPhase::PendingApproval => match msg {
                ControlMessage::AuthHello(hello) => {
                    if hello_seen {
                        trigger_protocol_violation(
                            conn_id,
                            &conn,
                            &ctrl_sender,
                            &conn_alive,
                            &admission_tx,
                        )
                        .await;
                        break;
                    }
                    hello_seen = true;
                    if let Some(phase_tx) = phase_tx_opt.take() {
                        let _ = admission_tx
                            .send(AdmissionCmd::IncomingAuthHello {
                                conn_id,
                                conn: conn.clone(),
                                hello,
                                ctrl_sender: ctrl_sender.clone(),
                                phase_tx,
                                conn_alive: Arc::clone(&conn_alive),
                            })
                            .await;
                    }
                }
                ControlMessage::Ping { seq, sent_unix_ms } => {
                    let _ = ctrl_sender.send_nowait(ControlMessage::Pong {
                        seq,
                        echoed_unix_ms: sent_unix_ms,
                    });
                }
                ControlMessage::Pong { .. } => {}
                ControlMessage::SessionClose { .. } => {
                    conn_alive.store(false, Ordering::SeqCst);
                    conn.close(CODE_NORMAL_CLOSE, b"closed by peer while pending");
                    let _ = admission_tx
                        .send(AdmissionCmd::ConnectionDropped { conn_id })
                        .await;
                    break;
                }
                other => {
                    debug!(
                        conn_id,
                        ?other,
                        "non-whitelisted ControlMessage received during PendingApproval"
                    );
                    trigger_protocol_violation(
                        conn_id,
                        &conn,
                        &ctrl_sender,
                        &conn_alive,
                        &admission_tx,
                    )
                    .await;
                    break;
                }
            },
            ConnPhase::Active(dispatch) => {
                if let ControlMessage::SessionClose { reason } = msg {
                    conn_alive.store(false, Ordering::SeqCst);
                    let _ = admission_tx
                        .send(AdmissionCmd::SessionClosedByPeer { conn_id, reason })
                        .await;
                    break;
                }
                dispatch.handle_control_message(msg);
            }
            ConnPhase::Closed => break,
        }
    }
}

async fn trigger_protocol_violation(
    conn_id: u64,
    conn: &PeerConnection,
    ctrl_sender: &ControlSender,
    conn_alive: &AtomicBool,
    admission_tx: &mpsc::Sender<AdmissionCmd>,
) {
    conn_alive.store(false, Ordering::SeqCst);
    let _ = tokio::time::timeout(
        Duration::from_millis(200),
        ctrl_sender.send_final_and_wait_ack(ControlMessage::SessionClose {
            reason: SessionCloseReason::ProtocolViolation,
        }),
    )
    .await;
    conn.close(CODE_PROTOCOL_VIOLATION, b"protocol violation");
    let _ = admission_tx
        .send(AdmissionCmd::ConnectionDropped { conn_id })
        .await;
}

// ---------------------------------------------------------------------------
// Single Serialized Admission Actor
// ---------------------------------------------------------------------------

enum AdmissionCmd {
    IncomingAuthHello {
        conn_id: u64,
        conn: PeerConnection,
        hello: AuthHello,
        ctrl_sender: ControlSender,
        phase_tx: watch::Sender<ConnPhase>,
        conn_alive: Arc<AtomicBool>,
    },
    SubmitApproval {
        request_id: u64,
        decision: HostApprovalDecision,
        reply_tx: oneshot::Sender<Result<(), CoreError>>,
    },
    RevokeTrustedPeer {
        device_id: DeviceId,
        reply_tx: oneshot::Sender<Result<bool, CoreError>>,
    },
    ListTrustedPeers {
        reply_tx: oneshot::Sender<Vec<TrustedPeerInfo>>,
    },
    GetPendingApprovals {
        reply_tx: oneshot::Sender<Vec<HostApprovalRequest>>,
    },
    GetActiveSession {
        reply_tx: oneshot::Sender<Option<ActiveIncomingSessionInfo>>,
    },
    GetActiveSessionQuality {
        reply_tx: oneshot::Sender<Option<QualityMode>>,
    },
    GetSnapshotState {
        reply_tx: oneshot::Sender<(
            Option<ActiveIncomingSessionInfo>,
            Vec<HostApprovalRequest>,
            Vec<TrustedPeerInfo>,
        )>,
    },
    SetAccepting {
        accepting: bool,
        reply_tx: oneshot::Sender<()>,
    },
    UpdateSettings {
        display_name: Option<String>,
        target_fps: Option<TargetFps>,
        quality: Option<QualityMode>,
        resolution: Option<ResolutionPreset>,
        clipboard_enabled: Option<bool>,
        allowed_roots: Option<AllowedRootsPolicy>,
        reply_tx: oneshot::Sender<()>,
    },
    DisconnectActive {
        reason: SessionCloseReason,
        reply_tx: oneshot::Sender<()>,
    },
    ConnectionDropped {
        conn_id: u64,
    },
    SessionClosedByPeer {
        conn_id: u64,
        reason: SessionCloseReason,
    },
}

struct PendingEntry {
    conn_id: u64,
    device_id: DeviceId,
    conn: PeerConnection,
    hello: AuthHello,
    ctrl_sender: ControlSender,
    phase_tx: watch::Sender<ConnPhase>,
    conn_alive: Arc<AtomicBool>,
    expires_at_ms: u64,
    is_trusted_peer: bool,
}

struct AdmissionActor {
    local_device_id: DeviceId,
    config: HostServiceConfig,
    trusted_store: TrustedPeerStore,
    allowed_roots: Arc<RwLock<AllowedRootsPolicy>>,
    clock: Arc<dyn Clock>,
    event_tx: mpsc::Sender<CoreEvent>,
    next_request_id: u64,
    pending_requests: HashMap<u64, PendingEntry>,
    cooldowns: HashMap<DeviceId, u64>,
    active_session: Option<RunningHostSession>,
    resources: Option<HostSessionResources>,
}

impl AdmissionActor {
    async fn run(
        mut self,
        mut cmd_rx: mpsc::Receiver<AdmissionCmd>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let clock_notify = self.clock.advance_notify();
        let mut sweep_interval = tokio::time::interval(Duration::from_millis(250));
        sweep_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = async {
                    if let Some(ref notify) = clock_notify {
                        notify.notified().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    self.sweep_expired().await;
                }
                _ = sweep_interval.tick() => {
                    self.sweep_expired().await;
                }
                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        break;
                    };
                    self.sweep_expired().await;
                    self.handle_cmd(cmd).await;
                }
            }
        }

        // Clean shutdown: reject pending requests and tear down any active session cleanly.
        let pending: Vec<PendingEntry> = self.pending_requests.drain().map(|(_, v)| v).collect();
        for entry in pending {
            send_reject_and_close(
                &entry.ctrl_sender,
                &entry.conn,
                &entry.phase_tx,
                RejectReason::HostNotAccepting,
            )
            .await;
        }
        self.teardown_active_session(SessionCloseReason::UserDisconnected, false)
            .await;
    }

    async fn sweep_expired(&mut self) {
        let now_ms = self.clock.now_millis();
        self.cooldowns.retain(|_, until| *until > now_ms);

        let expired_ids: Vec<u64> = self
            .pending_requests
            .iter()
            .filter_map(|(&req_id, entry)| (now_ms >= entry.expires_at_ms).then_some(req_id))
            .collect();

        for req_id in expired_ids {
            if let Some(entry) = self.pending_requests.remove(&req_id) {
                send_reject_and_close(
                    &entry.ctrl_sender,
                    &entry.conn,
                    &entry.phase_tx,
                    RejectReason::Timeout,
                )
                .await;
                emit_core_event(
                    &self.event_tx,
                    CoreEvent::HostApprovalExpired {
                        request_id: req_id,
                        device_id: entry.device_id,
                    },
                );
            }
        }
    }

    async fn handle_cmd(&mut self, cmd: AdmissionCmd) {
        match cmd {
            AdmissionCmd::IncomingAuthHello {
                conn_id,
                conn,
                hello,
                ctrl_sender,
                phase_tx,
                conn_alive,
            } => {
                self.on_incoming_auth_hello(
                    conn_id,
                    conn,
                    hello,
                    ctrl_sender,
                    phase_tx,
                    conn_alive,
                )
                .await;
            }
            AdmissionCmd::SubmitApproval {
                request_id,
                decision,
                reply_tx,
            } => {
                let res = self.on_submit_approval(request_id, decision).await;
                let _ = reply_tx.send(res);
            }
            AdmissionCmd::RevokeTrustedPeer {
                device_id,
                reply_tx,
            } => {
                let res = self.on_revoke_trusted_peer(device_id).await;
                let _ = reply_tx.send(res);
            }
            AdmissionCmd::ListTrustedPeers { reply_tx } => {
                let _ = reply_tx.send(self.trusted_peers_snapshot());
            }
            AdmissionCmd::GetPendingApprovals { reply_tx } => {
                let _ = reply_tx.send(self.pending_approvals_snapshot());
            }
            AdmissionCmd::GetActiveSession { reply_tx } => {
                let _ = reply_tx.send(self.active_session_snapshot());
            }
            AdmissionCmd::GetActiveSessionQuality { reply_tx } => {
                let quality = self
                    .active_session
                    .as_ref()
                    .map(RunningHostSession::applied_quality_mode);
                let _ = reply_tx.send(quality);
            }
            AdmissionCmd::GetSnapshotState { reply_tx } => {
                let _ = reply_tx.send((
                    self.active_session_snapshot(),
                    self.pending_approvals_snapshot(),
                    self.trusted_peers_snapshot(),
                ));
            }
            AdmissionCmd::SetAccepting {
                accepting,
                reply_tx,
            } => {
                self.config.accepting_connections = accepting;
                let _ = reply_tx.send(());
            }
            AdmissionCmd::UpdateSettings {
                display_name,
                target_fps,
                quality,
                resolution,
                clipboard_enabled,
                allowed_roots,
                reply_tx,
            } => {
                if let Some(name) = display_name {
                    self.config.display_name = name;
                }
                if let Some(fps) = target_fps {
                    self.config.initial_target_fps = fps;
                }
                if let Some(q) = quality {
                    self.config.initial_quality = q;
                }
                if let Some(res) = resolution {
                    self.config.initial_resolution = res;
                }
                if let Some(clip) = clipboard_enabled {
                    self.config.initial_clipboard_enabled = clip;
                }
                if let Some(roots) = allowed_roots {
                    if let Ok(mut guard) = self.allowed_roots.write() {
                        *guard = roots;
                    }
                }
                if target_fps.is_some()
                    || quality.is_some()
                    || resolution.is_some()
                    || clipboard_enabled.is_some()
                {
                    if let Some(active) = &self.active_session {
                        active.apply_live_settings(
                            target_fps,
                            quality,
                            resolution,
                            clipboard_enabled,
                        );
                    }
                }
                let _ = reply_tx.send(());
            }
            AdmissionCmd::DisconnectActive { reason, reply_tx } => {
                self.teardown_active_session(reason, true).await;
                let _ = reply_tx.send(());
            }
            AdmissionCmd::ConnectionDropped { conn_id } => {
                self.on_connection_dropped(conn_id).await;
            }
            AdmissionCmd::SessionClosedByPeer { conn_id, reason } => {
                if self
                    .active_session
                    .as_ref()
                    .is_some_and(|s| s.conn_id == conn_id)
                {
                    self.teardown_active_session(reason, false).await;
                }
            }
        }
    }

    fn trusted_peers_snapshot(&self) -> Vec<TrustedPeerInfo> {
        self.trusted_store
            .list()
            .into_iter()
            .map(TrustedPeerInfo::from)
            .collect()
    }

    fn pending_approvals_snapshot(&self) -> Vec<HostApprovalRequest> {
        let now_ms = self.clock.now_millis();
        let has_active_session = self.active_session.is_some();
        let mut list: Vec<HostApprovalRequest> = self
            .pending_requests
            .iter()
            .map(|(&request_id, entry)| {
                let expires_in_secs = entry
                    .expires_at_ms
                    .saturating_sub(now_ms)
                    .div_ceil(1000);
                HostApprovalRequest {
                    request_id,
                    device_id: entry.device_id.clone(),
                    short_code: entry.device_id.short_code(),
                    display_name: entry.hello.display_name.clone(),
                    os_kind: entry.hello.os_kind,
                    remote_ip: entry.conn.remote_addr().ip().to_string(),
                    expires_in_secs,
                    is_trusted_peer: entry.is_trusted_peer,
                    has_active_session,
                }
            })
            .collect();
        list.sort_by_key(|req| req.request_id);
        list
    }

    fn active_session_snapshot(&self) -> Option<ActiveIncomingSessionInfo> {
        self.active_session
            .as_ref()
            .map(RunningHostSession::active_info)
    }

    async fn on_incoming_auth_hello(
        &mut self,
        conn_id: u64,
        conn: PeerConnection,
        hello: AuthHello,
        ctrl_sender: ControlSender,
        phase_tx: watch::Sender<ConnPhase>,
        conn_alive: Arc<AtomicBool>,
    ) {
        let device_id = conn.peer_device_id().clone();

        if device_id == self.local_device_id {
            send_reject_and_close(
                &ctrl_sender,
                &conn,
                &phase_tx,
                RejectReason::SelfConnectionNotAllowed,
            )
            .await;
            return;
        }

        if !self.config.accepting_connections {
            send_reject_and_close(
                &ctrl_sender,
                &conn,
                &phase_tx,
                RejectReason::HostNotAccepting,
            )
            .await;
            return;
        }

        if hello.protocol_version != PROTOCOL_VERSION {
            send_reject_and_close(
                &ctrl_sender,
                &conn,
                &phase_tx,
                RejectReason::ProtocolMismatch,
            )
            .await;
            return;
        }

        if !conn_alive.load(Ordering::SeqCst) || ctrl_sender.is_closed() {
            return;
        }

        let is_trusted = self.trusted_store.is_trusted(&device_id);
        let now_ms = self.clock.now_millis();

        // Branch A: Trusted peer with NO active session -> auto-admit immediately!
        if is_trusted && self.active_session.is_none() {
            let remote_ip = conn.remote_addr().ip().to_string();
            let _ = self
                .trusted_store
                .touch_connected(&device_id, &remote_ip, self.clock.now_unix_secs());
            if let Err(err) = self
                .activate_session(
                    conn_id,
                    conn.clone(),
                    hello,
                    ctrl_sender.clone(),
                    phase_tx,
                    conn_alive,
                    true,
                )
                .await
            {
                warn!(%err, "failed to activate auto-admitted trusted session");
                conn.close(CODE_NORMAL_CLOSE, b"activation failed");
            }
            return;
        }

        // Per-device_id 10s rejection cooldown for non-trusted peers.
        if !is_trusted {
            if let Some(&until) = self.cooldowns.get(&device_id) {
                if now_ms < until {
                    send_reject_and_close(
                        &ctrl_sender,
                        &conn,
                        &phase_tx,
                        RejectReason::CooldownActive,
                    )
                    .await;
                    return;
                }
            }
        }

        // Max 5 global pending requests.
        if self.pending_requests.len() >= MAX_PENDING_REQUESTS {
            send_reject_and_close(
                &ctrl_sender,
                &conn,
                &phase_tx,
                RejectReason::TooManyPending,
            )
            .await;
            return;
        }

        let request_id = self.next_request_id;
        self.next_request_id += 1;

        let remote_ip = conn.remote_addr().ip().to_string();
        let req_event = HostApprovalRequest {
            request_id,
            device_id: device_id.clone(),
            short_code: device_id.short_code(),
            display_name: hello.display_name.clone(),
            os_kind: hello.os_kind,
            remote_ip,
            expires_in_secs: PENDING_EXPIRY_MS / 1000,
            is_trusted_peer: is_trusted,
            has_active_session: self.active_session.is_some(),
        };

        self.pending_requests.insert(
            request_id,
            PendingEntry {
                conn_id,
                device_id,
                conn,
                hello,
                ctrl_sender,
                phase_tx,
                conn_alive,
                expires_at_ms: now_ms.saturating_add(PENDING_EXPIRY_MS),
                is_trusted_peer: is_trusted,
            },
        );

        emit_core_event(&self.event_tx, CoreEvent::HostApprovalRequested(req_event));
    }

    async fn on_submit_approval(
        &mut self,
        request_id: u64,
        decision: HostApprovalDecision,
    ) -> Result<(), CoreError> {
        let Some(entry) = self.pending_requests.remove(&request_id) else {
            return Err(CoreError::RequestNotFound(request_id));
        };

        // 1) Validate liveness & non-expiration BEFORE any durable trust write or active teardown!
        let now_ms = self.clock.now_millis();
        if now_ms >= entry.expires_at_ms {
            send_reject_and_close(
                &entry.ctrl_sender,
                &entry.conn,
                &entry.phase_tx,
                RejectReason::Timeout,
            )
            .await;
            emit_core_event(
                &self.event_tx,
                CoreEvent::HostApprovalExpired {
                    request_id,
                    device_id: entry.device_id,
                },
            );
            return Err(CoreError::RequestNotFound(request_id));
        }

        if !entry.conn_alive.load(Ordering::SeqCst) || entry.ctrl_sender.is_closed() {
            let _ = entry.phase_tx.send(ConnPhase::Closed);
            emit_core_event(
                &self.event_tx,
                CoreEvent::HostApprovalExpired {
                    request_id,
                    device_id: entry.device_id,
                },
            );
            return Err(CoreError::InvalidState(
                "pending peer disconnected before approval".into(),
            ));
        }

        // 2) Explicit rejection path
        if decision == HostApprovalDecision::Reject {
            if !entry.is_trusted_peer {
                self.cooldowns.insert(
                    entry.device_id.clone(),
                    now_ms.saturating_add(PENDING_REJECT_COOLDOWN_MS),
                );
            }
            send_reject_and_close(
                &entry.ctrl_sender,
                &entry.conn,
                &entry.phase_tx,
                RejectReason::UserRejected,
            )
            .await;
            emit_core_event(&self.event_tx, CoreEvent::HostApprovalResolved { request_id });
            return Ok(());
        }

        // 3) Check single-active-session invariant BEFORE writing durable trust!
        let explicit_replace = matches!(
            decision,
            HostApprovalDecision::ReplaceActive | HostApprovalDecision::ReplaceActiveAndTrust
        );
        if self.active_session.is_some() && !explicit_replace {
            send_reject_and_close(
                &entry.ctrl_sender,
                &entry.conn,
                &entry.phase_tx,
                RejectReason::HostBusy,
            )
            .await;
            emit_core_event(&self.event_tx, CoreEvent::HostApprovalResolved { request_id });
            return Err(CoreError::InvalidState(
                "another session is already active; explicit replace approval required".into(),
            ));
        }

        // 4) If replacing an active session, synchronously complete full teardown FIRST
        //    (ReleaseAllKeys -> stop capture/encoder/clipboard/transfers -> ReplacedByNewSession + close old QUIC)
        if self.active_session.is_some() {
            self.teardown_active_session(SessionCloseReason::ReplacedByNewSession, true)
                .await;
        }

        // Re-verify replacement connection is still alive after synchronous teardown, BEFORE writing trust!
        if !entry.conn_alive.load(Ordering::SeqCst) || entry.ctrl_sender.is_closed() {
            let _ = entry.phase_tx.send(ConnPhase::Closed);
            emit_core_event(&self.event_tx, CoreEvent::HostApprovalResolved { request_id });
            return Err(CoreError::InvalidState(
                "replacement peer disconnected during teardown".into(),
            ));
        }

        // 5) Persist durable trust ONLY after all liveness & session checks succeed.
        let wants_trust = matches!(
            decision,
            HostApprovalDecision::AllowAndTrust | HostApprovalDecision::ReplaceActiveAndTrust
        );
        let was_trusted = self.trusted_store.is_trusted(&entry.device_id);
        let effective_trusted = was_trusted || wants_trust;
        let now_unix = self.clock.now_unix_secs();
        let remote_ip = entry.conn.remote_addr().ip().to_string();

        if wants_trust {
            let record = TrustedPeerRecord {
                device_id: entry.device_id.clone(),
                display_name: entry.hello.display_name.clone(),
                os_kind: entry.hello.os_kind,
                trusted_at_unix: now_unix,
                last_connected_at_unix: now_unix,
                last_ip: remote_ip.clone(),
            };
            if let Err(err) = self.trusted_store.trust(record) {
                let _ = entry.phase_tx.send(ConnPhase::Closed);
                entry.conn.close(CODE_NORMAL_CLOSE, b"trust persistence failed");
                emit_core_event(&self.event_tx, CoreEvent::HostApprovalResolved { request_id });
                return Err(err.into());
            }
        } else if was_trusted {
            let _ = self
                .trusted_store
                .touch_connected(&entry.device_id, &remote_ip, now_unix);
        }

        // 6) Activate replacement session and synchronously flush AuthDecision::Accepted.
        //    If the peer dropped in the exact microsecond before send completed, roll back new trust!
        if let Err(err) = self
            .activate_session(
                entry.conn_id,
                entry.conn.clone(),
                entry.hello,
                entry.ctrl_sender,
                entry.phase_tx,
                entry.conn_alive,
                effective_trusted,
            )
            .await
        {
            if wants_trust && !was_trusted {
                let _ = self.trusted_store.revoke(&entry.device_id);
            }
            emit_core_event(&self.event_tx, CoreEvent::HostApprovalResolved { request_id });
            return Err(err);
        }

        if wants_trust {
            self.emit_trusted_peers_changed();
        }
        emit_core_event(&self.event_tx, CoreEvent::HostApprovalResolved { request_id });
        Ok(())
    }

    async fn on_revoke_trusted_peer(&mut self, device_id: DeviceId) -> Result<bool, CoreError> {
        let existed = self.trusted_store.revoke(&device_id)?;

        // Invalidate ALL pending requests for this device_id atomically.
        let matching_reqs: Vec<u64> = self
            .pending_requests
            .iter()
            .filter_map(|(&req_id, e)| (e.device_id == device_id).then_some(req_id))
            .collect();
        for req_id in matching_reqs {
            if let Some(entry) = self.pending_requests.remove(&req_id) {
                send_reject_and_close(
                    &entry.ctrl_sender,
                    &entry.conn,
                    &entry.phase_tx,
                    RejectReason::UserRejected,
                )
                .await;
                emit_core_event(
                    &self.event_tx,
                    CoreEvent::HostApprovalExpired {
                        request_id: req_id,
                        device_id: entry.device_id,
                    },
                );
            }
        }

        // Immediately tear down active session if it belongs to this device_id (ReleaseAllKeys + TrustRevoked + close QUIC).
        if self
            .active_session
            .as_ref()
            .is_some_and(|s| s.device_id == device_id)
        {
            self.teardown_active_session(SessionCloseReason::TrustRevoked, true)
                .await;
        }

        if existed {
            self.emit_trusted_peers_changed();
        }
        Ok(existed)
    }

    async fn on_connection_dropped(&mut self, conn_id: u64) {
        let pending_req = self
            .pending_requests
            .iter()
            .find_map(|(&req_id, e)| (e.conn_id == conn_id).then_some(req_id));
        if let Some(req_id) = pending_req {
            if let Some(entry) = self.pending_requests.remove(&req_id) {
                let _ = entry.phase_tx.send(ConnPhase::Closed);
                emit_core_event(
                    &self.event_tx,
                    CoreEvent::HostApprovalExpired {
                        request_id: req_id,
                        device_id: entry.device_id,
                    },
                );
            }
        }

        if self
            .active_session
            .as_ref()
            .is_some_and(|s| s.conn_id == conn_id)
        {
            self.teardown_active_session(SessionCloseReason::UserDisconnected, false)
                .await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn activate_session(
        &mut self,
        conn_id: u64,
        conn: PeerConnection,
        hello: AuthHello,
        ctrl_sender: ControlSender,
        phase_tx: watch::Sender<ConnPhase>,
        conn_alive: Arc<AtomicBool>,
        trusted: bool,
    ) -> Result<(), CoreError> {
        let mut resources = self.resources.take().ok_or_else(|| {
            CoreError::InvalidState("host resources unavailable during activation".into())
        })?;

        let displays = match resources.capturer.list_displays() {
            Ok(d) if !d.is_empty() => d,
            Ok(_) => Vec::new(),
            Err(err) => {
                warn!(%err, "capturer.list_displays failed; returning empty display list");
                Vec::new()
            }
        };

        let supported_hw_codecs =
            resolve_supported_hw_codecs(self.config.hw_supported_codecs_override.clone()).await;
        let mut capabilities = host_capabilities_for_os(self.config.os_kind);
        capabilities.supported_hw_codecs = supported_hw_codecs.clone();

        let decision = ControlMessage::AuthDecision(AuthDecision::Accepted {
            trusted,
            host_info: HostInfo {
                device_id: self.config.identity.device_id.clone(),
                display_name: self.config.display_name.clone(),
                os_kind: self.config.os_kind,
            },
            capabilities,
            displays: displays.clone(),
        });

        // Publish `ConnPhase::Active` BEFORE flushing `AuthDecision::Accepted` so a fast
        // Controller opening `Clipboard` or sending active `ControlMessage`s immediately upon
        // receipt of `Accepted` never races with `PendingApproval`. Capture and video encoder
        // tasks are only spawned after `send_and_flush` succeeds; on failure we roll back cleanly.
        if !conn_alive.load(Ordering::SeqCst) {
            self.resources = Some(resources);
            let _ = phase_tx.send(ConnPhase::Closed);
            return Err(CoreError::InvalidState(
                "peer closed before AuthDecision could be delivered".into(),
            ));
        }

        let initial_display_id = displays
            .iter()
            .find(|d| d.is_primary)
            .or_else(|| displays.first())
            .map(|d| d.id)
            .unwrap_or(0);

        let device_id = conn.peer_device_id().clone();
        let remote_ip = conn.remote_addr().ip().to_string();

        let prepared = PreparedHostSession::prepare_active(
            conn_id,
            device_id.clone(),
            remote_ip.clone(),
            trusted,
            conn,
            hello.clone(),
            ctrl_sender.clone(),
            phase_tx,
            resources,
            Arc::clone(&self.allowed_roots),
            displays,
            initial_display_id,
            self.config.initial_target_fps,
            self.config.initial_quality,
            self.config.initial_resolution,
            self.config.initial_clipboard_enabled,
            supported_hw_codecs,
            self.config.hw_video_factory.clone(),
            self.config
                .hw_candidate_timeout
                .unwrap_or(DEFAULT_HW_CANDIDATE_TIMEOUT),
            self.event_tx.clone(),
        );

        if let Err(err) = tokio::time::timeout(
            Duration::from_secs(2),
            ctrl_sender.send_and_flush(decision),
        )
        .await
        .map_err(|_| CoreError::InvalidState("timed out flushing AuthDecision".into()))
        .and_then(|r| r)
        {
            let recovered = prepared.rollback().await;
            self.resources = Some(recovered);
            return Err(err);
        }

        let running = prepared.start_media_tasks();

        self.active_session = Some(running);
        emit_core_event(
            &self.event_tx,
            CoreEvent::HostSessionConnected {
                device_id,
                display_name: hello.display_name,
                os_kind: hello.os_kind,
                remote_ip,
                trusted,
            },
        );
        Ok(())
    }

    async fn teardown_active_session(
        &mut self,
        reason: SessionCloseReason,
        send_close_frame: bool,
    ) {
        let Some(active) = self.active_session.take() else {
            return;
        };
        let device_id = active.device_id.clone();
        let resources = active.teardown(reason.clone(), send_close_frame).await;
        self.resources = Some(resources);
        emit_core_event(
            &self.event_tx,
            CoreEvent::HostSessionDisconnected { device_id, reason },
        );
    }

    fn emit_trusted_peers_changed(&self) {
        let list = self
            .trusted_store
            .list()
            .into_iter()
            .map(TrustedPeerInfo::from)
            .collect();
        emit_core_event(&self.event_tx, CoreEvent::TrustedPeersChanged(list));
    }
}

async fn send_reject_and_close(
    ctrl_sender: &ControlSender,
    conn: &PeerConnection,
    phase_tx: &watch::Sender<ConnPhase>,
    reason: RejectReason,
) {
    let _ = phase_tx.send(ConnPhase::Closed);
    let _ = tokio::time::timeout(
        Duration::from_millis(300),
        ctrl_sender.send_final_and_wait_ack(ControlMessage::AuthDecision(
            AuthDecision::Rejected { reason },
        )),
    )
    .await;
    conn.close(CODE_REJECTED, b"auth rejected");
}

// ---------------------------------------------------------------------------
// Active Host Session (Capture, LatestFrameSlot, Video Encoder, Input, Clipboard, File)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct CaptureSettings {
    display_id: u32,
    preset: ResolutionPreset,
    target_fps: TargetFps,
    display_refresh_hz: Option<u32>,
    controller_max_texture_size: u32,
}

struct LatestFrame {
    frame: Arc<CapturedFrame>,
    capture_ms: f32,
}

struct LatestFrameSlot {
    latest: Mutex<Option<LatestFrame>>,
    notify: Notify,
}

impl LatestFrameSlot {
    fn new() -> Self {
        Self {
            latest: Mutex::new(None),
            notify: Notify::new(),
        }
    }

    fn store(&self, frame: LatestFrame) {
        {
            let mut guard = self.latest.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(frame);
        }
        self.notify.notify_one();
    }

    fn take(&self) -> Option<LatestFrame> {
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    async fn notified(&self) {
        self.notify.notified().await;
    }
}

#[derive(Clone, Copy, Debug)]
enum RolloverReason {
    DisplaySwitch,
    ResolutionChange,
    RequestKeyframe,
    DeltaStall,
    KeyframeStall,
    CaptureRecovered,
    PeerStoppedStream,
}

#[derive(Clone, Debug)]
struct NegotiatedPipeline {
    preferred_codec: Option<VideoCodecKind>,
    accepted_profiles: Vec<AvcProfileSpec>,
    supported_modes: Vec<HwVideoModeCap>,
}

enum MediaCmd {
    Ack {
        generation: u32,
        frame_seq: u64,
    },
    RequestKeyframe {
        generation: u32,
    },
    SwitchDisplay {
        display_id: u32,
    },
    SetQualityMode(QualityMode),
    SetResolutionPreset(ResolutionPreset),
    SetTargetFps(TargetFps),
    SetVideoPipeline {
        preferred_codec: Option<VideoCodecKind>,
        accepted_profiles: Vec<AvcProfileSpec>,
        supported_modes: Vec<HwVideoModeCap>,
    },
    LiveSettings {
        target_fps: Option<TargetFps>,
        quality: Option<QualityMode>,
        resolution: Option<ResolutionPreset>,
    },
    TileRollover(RolloverReason),
    DisplaysRefreshed(Vec<DisplayInfo>),
}

struct HostInputState {
    injector: Option<Box<dyn InputInjector>>,
    sequencer: PointerSequencer,
}

struct ClipboardAttachment {
    backend: Option<Box<dyn ClipboardBackend>>,
    engine: ClipboardSyncEngine,
    attached: bool,
    tasks: Vec<JoinHandle<()>>,
}

enum HostBatchCtrlOp {
    Start {
        batch_id: u64,
        request_id: Option<u64>,
        root_folder_name: String,
        target_dir: Option<String>,
        direction: TransferDirection,
    },
    Dir {
        batch_id: u64,
        relative_segments: Vec<String>,
    },
    Complete {
        batch_id: u64,
        total_offered_files: u64,
        total_declared_dirs: u64,
        skipped_entries: Vec<sl_protocol::SkippedEntry>,
    },
}

struct BatchCancelGuard {
    map: Arc<Mutex<HashMap<u64, CancellationToken>>>,
    batch_id: u64,
}

impl Drop for BatchCancelGuard {
    fn drop(&mut self) {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.batch_id);
    }
}

type BatchWaiterMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<(), String>>>>>;

#[derive(Clone)]
struct ActiveSessionDispatch {
    conn: PeerConnection,
    ctrl_sender: ControlSender,
    session_cancel: CancellationToken,
    media_cmd_tx: mpsc::UnboundedSender<MediaCmd>,
    input_state: Arc<Mutex<HostInputState>>,
    last_elevation_emit: Arc<Mutex<Option<Instant>>>,
    host_clipboard_enabled: Arc<AtomicBool>,
    peer_clipboard_enabled: Arc<AtomicBool>,
    clipboard_state: Arc<Mutex<ClipboardAttachment>>,
    allowed_roots: Arc<RwLock<AllowedRootsPolicy>>,
    slot_coordinator: TransferSlotCoordinator,
    batch_tracker: BatchTracker,
    batch_ctrl_tx: mpsc::UnboundedSender<HostBatchCtrlOp>,
    outgoing_batch_waiters: BatchWaiterMap,
    outgoing_batch_cancels: Arc<Mutex<HashMap<u64, CancellationToken>>>,
    next_transfer_id: Arc<AtomicU64>,
    next_batch_id: Arc<AtomicU64>,
    progress_tx: mpsc::Sender<sl_transfer::TransferProgressEvent>,
    event_tx: mpsc::Sender<CoreEvent>,
}

impl ActiveSessionDispatch {
    fn handle_pointer_datagram(&self, dg: PointerDatagram) {
        let res = {
            let mut guard = self.input_state.lock().unwrap_or_else(|e| e.into_inner());
            let HostInputState {
                injector,
                sequencer,
            } = &mut *guard;
            if let Some(inj) = injector.as_deref_mut() {
                sequencer.apply_move(&dg, inj).map(|_| ())
            } else {
                Ok(())
            }
        };
        if let Err(InputError::ElevationRequired) = res {
            self.emit_elevation_required();
        }
    }

    fn handle_control_message(&self, msg: ControlMessage) {
        match msg {
            ControlMessage::Ping { seq, sent_unix_ms } => {
                self.conn.pacer().update_rtt_sample(self.conn.rtt_ms());
                let _ = self.ctrl_sender.send_nowait(ControlMessage::Pong {
                    seq,
                    echoed_unix_ms: sent_unix_ms,
                });
            }
            ControlMessage::Pong { .. } => {
                self.conn.pacer().update_rtt_sample(self.conn.rtt_ms());
            }
            ControlMessage::VideoAck {
                generation,
                frame_seq,
            } => {
                self.conn.pacer().update_rtt_sample(self.conn.rtt_ms());
                let _ = self.media_cmd_tx.send(MediaCmd::Ack {
                    generation,
                    frame_seq,
                });
            }
            ControlMessage::RequestKeyframe { generation } => {
                let _ = self
                    .media_cmd_tx
                    .send(MediaCmd::RequestKeyframe { generation });
            }
            ControlMessage::SwitchDisplay { display_id } => {
                let _ = self
                    .media_cmd_tx
                    .send(MediaCmd::SwitchDisplay { display_id });
            }
            ControlMessage::SetQualityMode(mode) => {
                let _ = self.media_cmd_tx.send(MediaCmd::SetQualityMode(mode));
            }
            ControlMessage::SetResolutionPreset(preset) => {
                let _ = self
                    .media_cmd_tx
                    .send(MediaCmd::SetResolutionPreset(preset));
            }
            ControlMessage::SetTargetFps(fps) => {
                let _ = self.media_cmd_tx.send(MediaCmd::SetTargetFps(fps));
            }
            ControlMessage::SetVideoPipeline {
                preferred_codec,
                accepted_profiles,
                supported_modes,
            } => {
                let _ = self.media_cmd_tx.send(MediaCmd::SetVideoPipeline {
                    preferred_codec,
                    accepted_profiles,
                    supported_modes,
                });
            }
            ControlMessage::SetClipboardEnabled(enabled) => {
                self.peer_clipboard_enabled.store(enabled, Ordering::SeqCst);
            }
            ControlMessage::MouseButton {
                display_id,
                nx,
                ny,
                input_seq,
                button,
                pressed,
            } => {
                self.conn.pacer().notify_interactive_activity();
                let res = self.with_injector(|seq, inj| {
                    seq.apply_button(display_id, nx, ny, button, pressed, input_seq, inj)
                });
                if let Err(InputError::ElevationRequired) = res {
                    self.emit_elevation_required();
                }
            }
            ControlMessage::MouseScroll {
                display_id,
                nx,
                ny,
                input_seq,
                dx,
                dy,
            } => {
                self.conn.pacer().notify_interactive_activity();
                let res = self.with_injector(|seq, inj| {
                    seq.apply_scroll(display_id, nx, ny, dx, dy, input_seq, inj)
                });
                if let Err(InputError::ElevationRequired) = res {
                    self.emit_elevation_required();
                }
            }
            ControlMessage::KeyEvent { code, pressed } => {
                self.conn.pacer().notify_interactive_activity();
                let res = self.with_injector(|_, inj| inj.key_event(code, pressed));
                if let Err(InputError::ElevationRequired) = res {
                    self.emit_elevation_required();
                }
            }
            ControlMessage::TextInput { text } => {
                self.conn.pacer().notify_interactive_activity();
                let res = self.with_injector(|_, inj| inj.text_input(&text));
                if let Err(InputError::ElevationRequired) = res {
                    self.emit_elevation_required();
                }
            }
            ControlMessage::SendShortcut { shortcut } => {
                self.conn.pacer().notify_interactive_activity();
                let res = self.with_injector(|_, inj| inj.send_shortcut(shortcut));
                if let Err(InputError::ElevationRequired) = res {
                    self.emit_elevation_required();
                }
            }
            ControlMessage::ReleaseAllKeys => {
                let _ = self.with_injector(|_, inj| inj.release_all_keys());
            }
            ControlMessage::ListDir { request_id, path } => {
                let policy = self.allowed_roots.read().unwrap_or_else(|e| e.into_inner()).clone();
                let ctrl = self.ctrl_sender.clone();
                tokio::spawn(async move {
                    let res = tokio::task::spawn_blocking(move || policy.list_dir(path.as_deref()))
                        .await;
                    let msg = match res {
                        Ok(Ok((current_path, entries))) => ControlMessage::DirListing {
                            request_id,
                            current_path,
                            entries,
                            error: None,
                        },
                        Ok(Err(err)) => ControlMessage::DirListing {
                            request_id,
                            current_path: String::new(),
                            entries: Vec::new(),
                            error: Some(err.to_string()),
                        },
                        Err(join_err) => ControlMessage::DirListing {
                            request_id,
                            current_path: String::new(),
                            entries: Vec::new(),
                            error: Some(join_err.to_string()),
                        },
                    };
                    let _ = ctrl.send_nowait(msg);
                });
            }
            ControlMessage::RequestFileDownload {
                request_id,
                remote_path,
                expected_kind,
            } => {
                let dispatch = self.clone();
                tokio::spawn(async move {
                    dispatch
                        .handle_download_request(request_id, remote_path, expected_kind)
                        .await;
                });
            }
            ControlMessage::BatchStart {
                batch_id,
                request_id,
                root_folder_name,
                target_dir,
                direction,
            } => {
                let _ = self.batch_ctrl_tx.send(HostBatchCtrlOp::Start {
                    batch_id,
                    request_id,
                    root_folder_name,
                    target_dir,
                    direction,
                });
            }
            ControlMessage::BatchReady { batch_id } => {
                if let Some(tx) = self
                    .outgoing_batch_waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&batch_id)
                {
                    let _ = tx.send(Ok(()));
                }
            }
            ControlMessage::BatchRejected { batch_id, reason } => {
                if let Some(tx) = self
                    .outgoing_batch_waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&batch_id)
                {
                    let _ = tx.send(Err(reason));
                }
            }
            ControlMessage::BatchDir {
                batch_id,
                relative_segments,
            } if is_controller_initiated_id(batch_id) => {
                let _ = self.batch_ctrl_tx.send(HostBatchCtrlOp::Dir {
                    batch_id,
                    relative_segments,
                });
            }
            ControlMessage::BatchComplete {
                batch_id,
                total_offered_files,
                total_declared_dirs,
                skipped_entries,
            } if is_controller_initiated_id(batch_id) => {
                let _ = self.batch_ctrl_tx.send(HostBatchCtrlOp::Complete {
                    batch_id,
                    total_offered_files,
                    total_declared_dirs,
                    skipped_entries,
                });
            }
            ControlMessage::TransferSlotRequest { transfer_id }
                if is_controller_initiated_id(transfer_id) =>
            {
                self.slot_coordinator.on_remote_slot_request(transfer_id);
            }
            ControlMessage::TransferSlotRelease { transfer_id } => {
                self.slot_coordinator.on_remote_slot_release(transfer_id);
            }
            ControlMessage::TransferCancel {
                transfer_id,
                batch_id,
            } => {
                if let Some(tid) = transfer_id {
                    self.batch_tracker.cancel_transfer(tid);
                }
                if let Some(bid) = batch_id {
                    self.batch_tracker.cancel_batch(bid);
                    if let Some(tok) = self
                        .outgoing_batch_cancels
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&bid)
                    {
                        tok.cancel();
                    }
                }
            }
            _ => {}
        }
    }

    fn with_injector<F>(&self, f: F) -> Result<(), InputError>
    where
        F: FnOnce(&mut PointerSequencer, &mut dyn InputInjector) -> Result<(), InputError>,
    {
        let mut guard = self.input_state.lock().unwrap_or_else(|e| e.into_inner());
        let HostInputState {
            injector,
            sequencer,
        } = &mut *guard;
        if let Some(inj) = injector.as_deref_mut() {
            f(sequencer, inj)
        } else {
            Ok(())
        }
    }

    fn emit_elevation_required(&self) {
        let should_emit = {
            let mut last = self
                .last_elevation_emit
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if last.is_none_or(|prev| now.duration_since(prev) >= ELEVATION_EVENT_DEBOUNCE) {
                *last = Some(now);
                true
            } else {
                false
            }
        };
        if should_emit {
            emit_core_event(
                &self.event_tx,
                CoreEvent::InputElevationRequired {
                    message: "Target window requires administrator privileges for input injection"
                        .into(),
                },
            );
        }
    }

    fn attach_clipboard_stream(&self, mut send: quinn::SendStream, mut recv: quinn::RecvStream) {
        let mut guard = self
            .clipboard_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.attached {
            let _ = send.reset(STREAM_ERR_PENDING_REJECTED.into());
            let _ = recv.stop(STREAM_ERR_PENDING_REJECTED.into());
            return;
        }
        guard.attached = true;

        let clip_state_r = Arc::clone(&self.clipboard_state);
        let host_clip_enabled_r = Arc::clone(&self.host_clipboard_enabled);
        let peer_clip_enabled_r = Arc::clone(&self.peer_clipboard_enabled);
        let cancel_r = self.session_cancel.clone();
        let reader = tokio::spawn(async move {
            let max_bytes = MAX_CLIPBOARD_IMAGE_BYTES + 1024;
            loop {
                let pkt = tokio::select! {
                    biased;
                    _ = cancel_r.cancelled() => break,
                    res = read_framed_async::<_, ClipboardPacket>(&mut recv, max_bytes) => {
                        match res {
                            Ok(p) => p,
                            Err(_) => break,
                        }
                    }
                };
                if !(host_clip_enabled_r.load(Ordering::SeqCst)
                    && peer_clip_enabled_r.load(Ordering::SeqCst))
                {
                    continue;
                }
                let mut st = clip_state_r.lock().unwrap_or_else(|e| e.into_inner());
                let ClipboardAttachment {
                    backend, engine, ..
                } = &mut *st;
                if let Some(b) = backend.as_deref_mut() {
                    if let Err(err) = engine.apply_remote(&pkt, b) {
                        debug!(%err, "failed to apply remote clipboard packet on Host");
                    }
                }
            }
        });

        let clip_state_w = Arc::clone(&self.clipboard_state);
        let host_clip_enabled_w = Arc::clone(&self.host_clipboard_enabled);
        let peer_clip_enabled_w = Arc::clone(&self.peer_clipboard_enabled);
        let cancel_w = self.session_cancel.clone();
        let writer = tokio::spawn(async move {
            let max_bytes = MAX_CLIPBOARD_IMAGE_BYTES + 1024;
            let mut ticker = tokio::time::interval(Duration::from_millis(CLIPBOARD_POLL_INTERVAL_MS));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    _ = cancel_w.cancelled() => break,
                    _ = ticker.tick() => {
                        if !(host_clip_enabled_w.load(Ordering::SeqCst)
                            && peer_clip_enabled_w.load(Ordering::SeqCst))
                        {
                            continue;
                        }
                        let maybe_pkt = {
                            let mut st = clip_state_w.lock().unwrap_or_else(|e| e.into_inner());
                            let ClipboardAttachment { backend, engine, .. } = &mut *st;
                            if let Some(b) = backend.as_deref_mut() {
                                engine.poll_local(b).ok().flatten()
                            } else {
                                None
                            }
                        };
                        if let Some(pkt) = maybe_pkt {
                            if write_framed_async(&mut send, &pkt, max_bytes).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
            let _ = send.finish();
        });

        guard.tasks.push(reader);
        guard.tasks.push(writer);
    }

    async fn handle_incoming_file_stream(
        &self,
        mut send: quinn::SendStream,
        mut recv: quinn::RecvStream,
    ) {
        let Ok(offer) = read_file_offer(&mut recv).await else {
            return;
        };

        if offer.direction != TransferDirection::Upload
            || !is_controller_initiated_id(offer.transfer_id)
            || offer
                .batch_id
                .is_some_and(|bid| !is_controller_initiated_id(bid))
        {
            let _ = reject_file_offer(&mut send, FileRejectReason::UnauthorizedTarget).await;
            return;
        }

        let Some(slot_claim) = self.slot_coordinator.claim_incoming_slot(offer.transfer_id) else {
            let _ = reject_file_offer(&mut send, FileRejectReason::CapacityExceeded).await;
            return;
        };

        let (dest_handle, cancel) = if let Some(batch_id) = offer.batch_id {
            match self
                .batch_tracker
                .wait_or_bind_batch_file(batch_id, offer.transfer_id, BATCH_READY_TIMEOUT)
                .await
            {
                Ok(handle) => {
                    let cancel = self
                        .batch_tracker
                        .token_for_transfer(offer.transfer_id)
                        .unwrap_or_else(|| self.session_cancel.child_token());
                    (handle, cancel)
                }
                Err(reason) => {
                    let _ = reject_file_offer(&mut send, reason).await;
                    return;
                }
            }
        } else {
            let policy = self.allowed_roots.read().unwrap_or_else(|e| e.into_inner()).clone();
            let target_dir = offer.target_dir.clone();
            let handle_res = tokio::task::spawn_blocking(move || {
                policy.open_authorized_dir_handle(target_dir.as_deref())
            })
            .await;
            let dest_handle = match handle_res {
                Ok(Ok(h)) => h,
                _ => {
                    let _ = reject_file_offer(&mut send, FileRejectReason::UnauthorizedTarget).await;
                    return;
                }
            };
            let cancel = self.session_cancel.child_token();
            self.batch_tracker.register_standalone_transfer(
                TransferDirection::Upload,
                offer.transfer_id,
                cancel.clone(),
            );
            (dest_handle, cancel)
        };

        let batch_id = offer.batch_id;
        let transfer_id = offer.transfer_id;
        let res = TransferEngine::receive_file_stream(
            send,
            recv,
            offer,
            dest_handle,
            cancel,
            Some(self.progress_tx.clone()),
        )
        .await;
        drop(slot_claim);

        let terminal_state = match res {
            Ok(path) => RawTransferItemState::Completed(path),
            Err(sl_transfer::TransferError::Cancelled) => RawTransferItemState::Cancelled,
            Err(err) => RawTransferItemState::Failed(err.to_string()),
        };

        if let Some(bid) = batch_id {
            if let Some(summary) =
                self.batch_tracker
                    .on_batch_file_terminal(bid, transfer_id, terminal_state)
            {
                emit_core_event(
                    &self.event_tx,
                    CoreEvent::BatchCompleted(BatchSummary::from_transfer(None, summary)),
                );
            }
        } else {
            self.batch_tracker
                .remove_standalone_transfer(TransferDirection::Upload, transfer_id);
        }
    }

    async fn handle_download_request(
        &self,
        request_id: u64,
        remote_path: String,
        expected_kind: DownloadKind,
    ) {
        let policy = self.allowed_roots.read().unwrap_or_else(|e| e.into_inner()).clone();

        match expected_kind {
            DownloadKind::SingleFile => {
                let path_clone = remote_path.clone();
                let open_res = tokio::task::spawn_blocking(move || {
                    let p = Path::new(&path_clone);
                    let file = policy.open_authorized_regular_file(p)?;
                    let total_size = file.metadata()?.len();
                    let name = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .ok_or_else(|| {
                            sl_transfer::TransferError::InvalidPath("non-UTF8 filename".into())
                        })?
                        .to_string();
                    Ok::<_, sl_transfer::TransferError>((file, total_size, name))
                })
                .await;

                let (file, total_size, name) = match open_res {
                    Ok(Ok(tuple)) => tuple,
                    Ok(Err(err)) => {
                        let _ = self.ctrl_sender.send_nowait(
                            ControlMessage::FileDownloadRejected {
                                request_id,
                                reason: err.to_string(),
                            },
                        );
                        return;
                    }
                    Err(join_err) => {
                        let _ = self.ctrl_sender.send_nowait(
                            ControlMessage::FileDownloadRejected {
                                request_id,
                                reason: join_err.to_string(),
                            },
                        );
                        return;
                    }
                };

                let transfer_id = self.next_transfer_id.fetch_add(2, Ordering::Relaxed);
                let cancel = self.session_cancel.child_token();
                self.batch_tracker.register_standalone_transfer(
                    TransferDirection::Download,
                    transfer_id,
                    cancel.clone(),
                );
                let Ok(permit) = self
                    .slot_coordinator
                    .acquire_local(transfer_id, &cancel)
                    .await
                else {
                    self.batch_tracker
                        .remove_standalone_transfer(TransferDirection::Download, transfer_id);
                    return;
                };
                permit.arm_receiver_release_ack();

                let offer = FileOffer {
                    transfer_id,
                    request_id: Some(request_id),
                    batch_id: None,
                    target_dir: None,
                    relative_segments: vec![name],
                    total_size,
                    direction: TransferDirection::Download,
                };
                let _ = TransferEngine::send_file_stream_with_permit(
                    &self.conn,
                    offer,
                    file,
                    cancel,
                    Some(self.progress_tx.clone()),
                    Some(&permit),
                )
                .await;
                self.batch_tracker
                    .remove_standalone_transfer(TransferDirection::Download, transfer_id);
            }
            DownloadKind::FolderBatch => {
                let path_clone = remote_path.clone();
                let walk_res = tokio::task::spawn_blocking(move || {
                    policy.walk_authorized_folder(Path::new(&path_clone))
                })
                .await;

                let walk = match walk_res {
                    Ok(Ok(w)) => w,
                    Ok(Err(err)) => {
                        let _ = self.ctrl_sender.send_nowait(
                            ControlMessage::FileDownloadRejected {
                                request_id,
                                reason: err.to_string(),
                            },
                        );
                        return;
                    }
                    Err(join_err) => {
                        let _ = self.ctrl_sender.send_nowait(
                            ControlMessage::FileDownloadRejected {
                                request_id,
                                reason: join_err.to_string(),
                            },
                        );
                        return;
                    }
                };

                let batch_id = self.next_batch_id.fetch_add(2, Ordering::Relaxed);
                let batch_cancel = self.session_cancel.child_token();
                self.outgoing_batch_cancels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(batch_id, batch_cancel.clone());
                let _cancel_guard = BatchCancelGuard {
                    map: Arc::clone(&self.outgoing_batch_cancels),
                    batch_id,
                };

                let (ready_tx, ready_rx) = oneshot::channel();
                self.outgoing_batch_waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(batch_id, ready_tx);

                if self
                    .ctrl_sender
                    .send_nowait(ControlMessage::BatchStart {
                        batch_id,
                        request_id: Some(request_id),
                        root_folder_name: walk.root_folder_name,
                        target_dir: None,
                        direction: TransferDirection::Download,
                    })
                    .is_err()
                {
                    self.outgoing_batch_waiters
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&batch_id);
                    return;
                }

                let ready_res = tokio::time::timeout(BATCH_READY_TIMEOUT, ready_rx).await;
                self.outgoing_batch_waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&batch_id);
                if !matches!(ready_res, Ok(Ok(Ok(())))) {
                    return;
                }

                // Declare all directories (including nested empty directories) first on Control Stream.
                let total_declared_dirs = walk.dirs.len() as u64;
                for dir_segs in walk.dirs {
                    if batch_cancel.is_cancelled() {
                        return;
                    }
                    if self
                        .ctrl_sender
                        .send_nowait(ControlMessage::BatchDir {
                            batch_id,
                            relative_segments: dir_segs,
                        })
                        .is_err()
                    {
                        return;
                    }
                }

                let total_offered_files = walk.files.len() as u64;
                let mut file_tasks = Vec::with_capacity(walk.files.len());
                for (rel_segments, file, total_size) in walk.files {
                    let transfer_id = self.next_transfer_id.fetch_add(2, Ordering::Relaxed);
                    let conn = self.conn.clone();
                    let coord = self.slot_coordinator.clone();
                    let cancel = batch_cancel.child_token();
                    let progress_tx = self.progress_tx.clone();
                    let tracker = self.batch_tracker.clone();
                    tracker.register_standalone_transfer(
                        TransferDirection::Download,
                        transfer_id,
                        cancel.clone(),
                    );
                    let task = tokio::spawn(async move {
                        let Ok(permit) = coord.acquire_local(transfer_id, &cancel).await else {
                            tracker.remove_standalone_transfer(
                                TransferDirection::Download,
                                transfer_id,
                            );
                            return;
                        };
                        permit.arm_receiver_release_ack();
                        let offer = FileOffer {
                            transfer_id,
                            request_id: Some(request_id),
                            batch_id: Some(batch_id),
                            target_dir: None,
                            relative_segments: rel_segments,
                            total_size,
                            direction: TransferDirection::Download,
                        };
                        let _ = TransferEngine::send_file_stream_with_permit(
                            &conn,
                            offer,
                            file,
                            cancel,
                            Some(progress_tx),
                            Some(&permit),
                        )
                        .await;
                        tracker.remove_standalone_transfer(
                            TransferDirection::Download,
                            transfer_id,
                        );
                    });
                    file_tasks.push(task);
                }

                // Emit BatchComplete immediately after launching all file offers (may arrive BEFORE
                // the final file finishes — BatchTracker on receiver waits for all terminal files!).
                let _ = self.ctrl_sender.send_nowait(ControlMessage::BatchComplete {
                    batch_id,
                    total_offered_files,
                    total_declared_dirs,
                    skipped_entries: walk.skipped,
                });

                for t in file_tasks {
                    let _ = t.await;
                }
            }
        }
    }
}

struct PreparedHostSession {
    conn_id: u64,
    device_id: DeviceId,
    display_name: String,
    os_kind: OsKind,
    remote_ip: String,
    trusted: bool,
    conn: PeerConnection,
    ctrl_sender: ControlSender,
    phase_tx: watch::Sender<ConnPhase>,
    session_cancel: CancellationToken,
    media_cmd_tx: mpsc::UnboundedSender<MediaCmd>,
    media_cmd_rx: mpsc::UnboundedReceiver<MediaCmd>,
    displays: Vec<DisplayInfo>,
    initial_display_id: u32,
    initial_target_fps: TargetFps,
    initial_quality: QualityMode,
    initial_resolution: ResolutionPreset,
    controller_max_texture_size: u32,
    supported_hw_codecs: Vec<VideoCodecKind>,
    hw_video_factory: Option<HwVideoFactory>,
    hw_candidate_timeout: Duration,
    capturer: Box<dyn ScreenCapturer>,
    cursor_capturer: Box<dyn CursorCapturer>,
    host_clipboard_enabled: Arc<AtomicBool>,
    input_state: Arc<Mutex<HostInputState>>,
    clipboard_state: Arc<Mutex<ClipboardAttachment>>,
    slot_coordinator: TransferSlotCoordinator,
    progress_forward_task: JoinHandle<()>,
    slot_forward_task: JoinHandle<()>,
    batch_ctrl_task: JoinHandle<()>,
}

impl PreparedHostSession {
    #[allow(clippy::too_many_arguments)]
    fn prepare_active(
        conn_id: u64,
        device_id: DeviceId,
        remote_ip: String,
        trusted: bool,
        conn: PeerConnection,
        hello: AuthHello,
        ctrl_sender: ControlSender,
        phase_tx: watch::Sender<ConnPhase>,
        resources: HostSessionResources,
        allowed_roots: Arc<RwLock<AllowedRootsPolicy>>,
        displays: Vec<DisplayInfo>,
        initial_display_id: u32,
        initial_target_fps: TargetFps,
        initial_quality: QualityMode,
        initial_resolution: ResolutionPreset,
        initial_host_clipboard_enabled: bool,
        supported_hw_codecs: Vec<VideoCodecKind>,
        hw_video_factory: Option<HwVideoFactory>,
        hw_candidate_timeout: Duration,
        event_tx: mpsc::Sender<CoreEvent>,
    ) -> Self {
        let session_cancel = CancellationToken::new();
        let (media_cmd_tx, media_cmd_rx) = mpsc::unbounded_channel();
        let host_clipboard_enabled = Arc::new(AtomicBool::new(initial_host_clipboard_enabled));
        let peer_clipboard_enabled = Arc::new(AtomicBool::new(hello.requested_clipboard));
        let controller_max_texture_size = hello.max_texture_size.max(2048);

        let mut injector = resources.injector;
        if !displays.is_empty() {
            injector.update_displays(displays.clone());
        }
        let input_state = Arc::new(Mutex::new(HostInputState {
            injector: Some(injector),
            sequencer: PointerSequencer::new(),
        }));
        let clipboard_state = Arc::new(Mutex::new(ClipboardAttachment {
            backend: Some(resources.clipboard),
            engine: ClipboardSyncEngine::new(),
            attached: false,
            tasks: Vec::new(),
        }));

        // Wire Authority TransferSlotCoordinator -> ControlSender
        let (slot_ctrl_tx, mut slot_ctrl_rx) = mpsc::unbounded_channel();
        let slot_coordinator =
            TransferSlotCoordinator::new_authority(DEFAULT_MAX_CONCURRENT_FILE_STREAMS, slot_ctrl_tx);
        let slot_forward_task = tokio::spawn({
            let ctrl_sender = ctrl_sender.clone();
            let cancel = session_cancel.clone();
            async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        msg = slot_ctrl_rx.recv() => {
                            let Some(m) = msg else { break; };
                            if ctrl_sender.send_nowait(m).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });

        let (progress_tx, mut progress_rx) = mpsc::channel(128);
        let progress_forward_task = tokio::spawn({
            let event_tx = event_tx.clone();
            let cancel = session_cancel.clone();
            async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        ev = progress_rx.recv() => {
                            let Some(ev) = ev else { break; };
                            emit_core_event(
                                &event_tx,
                                CoreEvent::TransferProgress(TransferProgressEvent::from_transfer(
                                    None, ev,
                                )),
                            );
                        }
                    }
                }
            }
        });

        let batch_tracker = BatchTracker::new();
        let (batch_ctrl_tx, mut batch_ctrl_rx) = mpsc::unbounded_channel::<HostBatchCtrlOp>();
        let batch_ctrl_task = tokio::spawn({
            let allowed_roots = Arc::clone(&allowed_roots);
            let tracker = batch_tracker.clone();
            let ctrl_sender = ctrl_sender.clone();
            let event_tx = event_tx.clone();
            let cancel = session_cancel.clone();
            async move {
                loop {
                    let op = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        res = batch_ctrl_rx.recv() => {
                            let Some(op) = res else { break; };
                            op
                        }
                    };
                    match op {
                        HostBatchCtrlOp::Start {
                            batch_id,
                            request_id,
                            root_folder_name,
                            target_dir,
                            direction,
                        } => {
                            if direction != TransferDirection::Upload {
                                tracker.on_batch_rejected(batch_id);
                                let _ = ctrl_sender.send_nowait(ControlMessage::BatchRejected {
                                    batch_id,
                                    reason: "Host only accepts Upload BatchStart".into(),
                                });
                                continue;
                            }
                            if !is_controller_initiated_id(batch_id) {
                                tracker.on_batch_rejected(batch_id);
                                let _ = ctrl_sender.send_nowait(ControlMessage::BatchRejected {
                                    batch_id,
                                    reason: "invalid controller batch id".into(),
                                });
                                continue;
                            }
                            let policy = allowed_roots
                                .read()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            let t = tracker.clone();
                            let res = tokio::task::spawn_blocking(move || {
                                let dest =
                                    policy.open_authorized_dir_handle(target_dir.as_deref())?;
                                t.on_batch_start(batch_id, request_id, &root_folder_name, dest)
                            })
                            .await;
                            match res {
                                Ok(Ok(_)) => {
                                    let _ =
                                        ctrl_sender.send_nowait(ControlMessage::BatchReady { batch_id });
                                }
                                Ok(Err(err)) => {
                                    tracker.on_batch_rejected(batch_id);
                                    let _ = ctrl_sender.send_nowait(ControlMessage::BatchRejected {
                                        batch_id,
                                        reason: err.to_string(),
                                    });
                                }
                                Err(join_err) => {
                                    tracker.on_batch_rejected(batch_id);
                                    let _ = ctrl_sender.send_nowait(ControlMessage::BatchRejected {
                                        batch_id,
                                        reason: join_err.to_string(),
                                    });
                                }
                            }
                        }
                        HostBatchCtrlOp::Dir {
                            batch_id,
                            relative_segments,
                        } => {
                            let t = tracker.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                t.on_batch_dir(batch_id, &relative_segments)
                            })
                            .await;
                        }
                        HostBatchCtrlOp::Complete {
                            batch_id,
                            total_offered_files,
                            total_declared_dirs,
                            skipped_entries,
                        } => {
                            if let Some(summary) = tracker.on_batch_complete(
                                batch_id,
                                total_offered_files,
                                total_declared_dirs,
                                skipped_entries,
                            ) {
                                emit_core_event(
                                    &event_tx,
                                    CoreEvent::BatchCompleted(BatchSummary::from_transfer(
                                        None, summary,
                                    )),
                                );
                            }
                        }
                    }
                }
            }
        });

        let dispatch = ActiveSessionDispatch {
            conn: conn.clone(),
            ctrl_sender: ctrl_sender.clone(),
            session_cancel: session_cancel.clone(),
            media_cmd_tx: media_cmd_tx.clone(),
            input_state: Arc::clone(&input_state),
            last_elevation_emit: Arc::new(Mutex::new(None)),
            host_clipboard_enabled: Arc::clone(&host_clipboard_enabled),
            peer_clipboard_enabled,
            clipboard_state: Arc::clone(&clipboard_state),
            allowed_roots,
            slot_coordinator: slot_coordinator.clone(),
            batch_tracker,
            batch_ctrl_tx,
            outgoing_batch_waiters: Arc::new(Mutex::new(HashMap::new())),
            outgoing_batch_cancels: Arc::new(Mutex::new(HashMap::new())),
            next_transfer_id: Arc::new(AtomicU64::new(2)),
            next_batch_id: Arc::new(AtomicU64::new(2)),
            progress_tx,
            event_tx,
        };

        // Transition connection phase to Active BEFORE sending AuthDecision::Accepted!
        let _ = phase_tx.send(ConnPhase::Active(Box::new(dispatch)));

        Self {
            conn_id,
            device_id,
            display_name: hello.display_name,
            os_kind: hello.os_kind,
            remote_ip,
            trusted,
            conn,
            ctrl_sender,
            phase_tx,
            session_cancel,
            media_cmd_tx,
            media_cmd_rx,
            displays,
            initial_display_id,
            initial_target_fps,
            initial_quality,
            initial_resolution,
            controller_max_texture_size,
            supported_hw_codecs,
            hw_video_factory,
            hw_candidate_timeout,
            capturer: resources.capturer,
            cursor_capturer: resources.cursor_capturer,
            host_clipboard_enabled,
            input_state,
            clipboard_state,
            slot_coordinator,
            progress_forward_task,
            slot_forward_task,
            batch_ctrl_task,
        }
    }

    fn start_media_tasks(self) -> RunningHostSession {
        let cursor_paused = Arc::new(AtomicBool::new(false));
        let applied_quality_mode = Arc::new(Mutex::new(self.initial_quality));
        let cursor_task = tokio::spawn(run_cursor_loop(
            self.cursor_capturer,
            self.ctrl_sender.clone(),
            Arc::clone(&cursor_paused),
            self.session_cancel.clone(),
        ));

        let media_task = tokio::spawn(run_unified_media_controller(
            self.conn.clone(),
            self.ctrl_sender.clone(),
            self.capturer,
            self.displays,
            self.initial_display_id,
            self.initial_target_fps,
            self.initial_quality,
            Arc::clone(&applied_quality_mode),
            self.initial_resolution,
            self.controller_max_texture_size,
            self.supported_hw_codecs,
            self.hw_video_factory,
            self.hw_candidate_timeout,
            Arc::clone(&self.input_state),
            cursor_paused,
            self.media_cmd_tx.clone(),
            self.media_cmd_rx,
            self.session_cancel.clone(),
        ));

        RunningHostSession {
            conn_id: self.conn_id,
            device_id: self.device_id,
            display_name: self.display_name,
            os_kind: self.os_kind,
            remote_ip: self.remote_ip,
            trusted: self.trusted,
            conn: self.conn,
            ctrl_sender: self.ctrl_sender,
            phase_tx: self.phase_tx,
            session_cancel: self.session_cancel,
            media_cmd_tx: self.media_cmd_tx,
            applied_quality_mode,
            host_clipboard_enabled: self.host_clipboard_enabled,
            input_state: self.input_state,
            clipboard_state: self.clipboard_state,
            slot_coordinator: self.slot_coordinator,
            media_task,
            cursor_task,
            progress_forward_task: self.progress_forward_task,
            slot_forward_task: self.slot_forward_task,
            batch_ctrl_task: self.batch_ctrl_task,
        }
    }

    async fn rollback(self) -> HostSessionResources {
        let _ = self.phase_tx.send(ConnPhase::Closed);
        self.conn.close(CODE_NORMAL_CLOSE, b"activation rollback");
        self.session_cancel.cancel();
        self.slot_coordinator.close();

        let injector = {
            let mut guard = self.input_state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(inj) = guard.injector.as_deref_mut() {
                let _ = inj.release_all_keys();
            }
            guard.sequencer.reset();
            guard
                .injector
                .take()
                .expect("injector present during rollback")
        };

        let clip_tasks: Vec<JoinHandle<()>> = {
            let mut guard = self
                .clipboard_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.attached = true;
            std::mem::take(&mut guard.tasks)
        };
        for t in clip_tasks {
            let _ = t.await;
        }
        let clipboard = {
            let mut guard = self
                .clipboard_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard
                .backend
                .take()
                .expect("clipboard backend present during rollback")
        };

        let _ = self.progress_forward_task.await;
        let _ = self.slot_forward_task.await;
        let _ = self.batch_ctrl_task.await;

        HostSessionResources {
            capturer: self.capturer,
            cursor_capturer: self.cursor_capturer,
            injector,
            clipboard,
        }
    }
}

struct RunningHostSession {
    conn_id: u64,
    device_id: DeviceId,
    display_name: String,
    os_kind: OsKind,
    remote_ip: String,
    trusted: bool,
    conn: PeerConnection,
    ctrl_sender: ControlSender,
    phase_tx: watch::Sender<ConnPhase>,
    session_cancel: CancellationToken,
    media_cmd_tx: mpsc::UnboundedSender<MediaCmd>,
    applied_quality_mode: Arc<Mutex<QualityMode>>,
    host_clipboard_enabled: Arc<AtomicBool>,
    input_state: Arc<Mutex<HostInputState>>,
    clipboard_state: Arc<Mutex<ClipboardAttachment>>,
    slot_coordinator: TransferSlotCoordinator,
    media_task: JoinHandle<Box<dyn ScreenCapturer>>,
    cursor_task: JoinHandle<Box<dyn CursorCapturer>>,
    progress_forward_task: JoinHandle<()>,
    slot_forward_task: JoinHandle<()>,
    batch_ctrl_task: JoinHandle<()>,
}

impl RunningHostSession {
    fn active_info(&self) -> ActiveIncomingSessionInfo {
        ActiveIncomingSessionInfo {
            device_id: self.device_id.clone(),
            display_name: self.display_name.clone(),
            os_kind: self.os_kind,
            remote_ip: self.remote_ip.clone(),
            trusted: self.trusted,
        }
    }

    fn applied_quality_mode(&self) -> QualityMode {
        *self
            .applied_quality_mode
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
    fn apply_live_settings(
        &self,
        target_fps: Option<TargetFps>,
        quality: Option<QualityMode>,
        resolution: Option<ResolutionPreset>,
        clipboard_enabled: Option<bool>,
    ) {
        if target_fps.is_some() || quality.is_some() || resolution.is_some() {
            let _ = self.media_cmd_tx.send(MediaCmd::LiveSettings {
                target_fps,
                quality,
                resolution,
            });
        }
        if let Some(enabled) = clipboard_enabled {
            self.host_clipboard_enabled
                .store(enabled, Ordering::SeqCst);
        }
    }

    /// Synchronous, ordered teardown invariant:
    /// 1. Transition phase to Closed & release all held keys on InputInjector.
    /// 2. Cancel & join capture, video encoder, clipboard, and transfer tasks.
    /// 3. Send `SessionClose { reason }` (if requested) and close old QUIC connection.
    /// 4. Return exclusive device resources to the admission actor.
    async fn teardown(
        self,
        reason: SessionCloseReason,
        send_close_frame: bool,
    ) -> HostSessionResources {
        let _ = self.phase_tx.send(ConnPhase::Closed);
        self.session_cancel.cancel();
        self.slot_coordinator.close();

        // 1) Synchronously release all keys BEFORE anything else.
        let injector = {
            let mut guard = self.input_state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(inj) = guard.injector.as_deref_mut() {
                let _ = inj.release_all_keys();
            }
            guard.sequencer.reset();
            guard
                .injector
                .take()
                .expect("injector must be present during session teardown")
        };

        // 2) Stop and join clipboard tasks, then recover clipboard backend.
        // Mark `attached = true` before draining so a racing `attach_clipboard_stream` cannot
        // spawn late tasks after teardown has drained `guard.tasks`.
        let clip_tasks: Vec<JoinHandle<()>> = {
            let mut guard = self
                .clipboard_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.attached = true;
            std::mem::take(&mut guard.tasks)
        };
        for t in clip_tasks {
            let _ = t.await;
        }
        let clipboard = {
            let mut guard = self
                .clipboard_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard
                .backend
                .take()
                .expect("clipboard backend must be present during session teardown")
        };

        // 3) Join unified media & cursor tasks synchronously.
        let capturer = self
            .media_task
            .await
            .expect("unified media controller task should not panic");
        let cursor_capturer = self
            .cursor_task
            .await
            .expect("cursor polling task should not panic");
        let _ = self.progress_forward_task.await;
        let _ = self.slot_forward_task.await;
        let _ = self.batch_ctrl_task.await;

        // 4) Send SessionClose & close old QUIC connection BEFORE returning.
        if send_close_frame {
            let _ = tokio::time::timeout(
                Duration::from_millis(250),
                self.ctrl_sender
                    .send_final_and_wait_ack(ControlMessage::SessionClose {
                        reason: reason.clone(),
                    }),
            )
            .await;
        }
        let close_code = match reason {
            SessionCloseReason::ReplacedByNewSession => CODE_REPLACED,
            SessionCloseReason::TrustRevoked => CODE_TRUST_REVOKED,
            SessionCloseReason::ProtocolViolation => CODE_PROTOCOL_VIOLATION,
            _ => CODE_NORMAL_CLOSE,
        };
        self.conn.close(close_code, b"host session teardown");

        HostSessionResources {
            capturer,
            cursor_capturer,
            injector,
            clipboard,
        }
    }
}

// ---------------------------------------------------------------------------
// Cursor Polling Loop (Shared Across Tile & Hardware Video Modes)
// ---------------------------------------------------------------------------

async fn run_cursor_loop(
    cursor_capturer: Box<dyn CursorCapturer>,
    ctrl_sender: ControlSender,
    cursor_paused: Arc<AtomicBool>,
    cancel: CancellationToken,
) -> Box<dyn CursorCapturer> {
    let mut cursor_opt = Some(cursor_capturer);
    let mut ticker = tokio::time::interval(Duration::from_millis(CURSOR_POLL_INTERVAL_MS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Yield initial tick so session activation prioritizes first video keyframe capture.
    ticker.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => {
                if cursor_paused.load(Ordering::SeqCst) {
                    continue;
                }
                let cur = cursor_opt.take().expect("cursor capturer present");
                let (returned_cur, sprite) = tokio::task::spawn_blocking(move || {
                    let mut cur = cur;
                    let sprite = cur.poll_cursor();
                    (cur, sprite)
                })
                .await
                .expect("cursor blocking task panicked");
                cursor_opt = Some(returned_cur);

                if cancel.is_cancelled() {
                    break;
                }
                if let Some(sprite) = sprite {
                    let rgba_lz4 = lz4_flex::block::compress(&sprite.rgba);
                    let _ = ctrl_sender.send_nowait(ControlMessage::CursorShapeUpdate {
                        shape_hash: sprite.shape_hash,
                        visible: sprite.visible,
                        width: sprite.width,
                        height: sprite.height,
                        hotspot_x: sprite.hotspot_x,
                        hotspot_y: sprite.hotspot_y,
                        rgba_lz4,
                    });
                }
            }
        }
    }

    cursor_opt.expect("cursor capturer must be returned")
}

// ---------------------------------------------------------------------------
// Exclusive Tile Capture Child Task (Only Active While MediaBackend::Tile)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn run_tile_capture_loop(
    capturer: Box<dyn ScreenCapturer>,
    mut settings_rx: watch::Receiver<CaptureSettings>,
    latest_slot: Arc<LatestFrameSlot>,
    ctrl_sender: ControlSender,
    media_cmd_tx: mpsc::UnboundedSender<MediaCmd>,
    capture_status: Arc<Mutex<CaptureStatus>>,
    cursor_paused: Arc<AtomicBool>,
    cancel: CancellationToken,
) -> Box<dyn ScreenCapturer> {
    let mut capturer_opt = Some(capturer);
    let mut status = *capture_status.lock().unwrap_or_else(|e| e.into_inner());
    let mut retry_backoff_ms = SECURE_DESKTOP_RETRY_INITIAL_MS;

    loop {
        if cancel.is_cancelled() {
            break;
        }
        let settings = *settings_rx.borrow();
        let cap = capturer_opt.take().expect("capturer present");

        let tick_start = Instant::now();
        let (returned_cap, capture_res, capture_ms) = tokio::task::spawn_blocking(move || {
            let mut cap = cap;
            let t0 = Instant::now();
            let res = cap.capture_frame(
                settings.display_id,
                settings.preset,
                settings.controller_max_texture_size,
            );
            let elapsed_ms = t0.elapsed().as_secs_f32() * 1000.0;
            (cap, res, elapsed_ms)
        })
        .await
        .expect("capture blocking task panicked");

        capturer_opt = Some(returned_cap);

        if cancel.is_cancelled() {
            break;
        }

        match capture_res {
            Ok(frame) => {
                latest_slot.store(LatestFrame {
                    frame: Arc::new(frame),
                    capture_ms,
                });
                if status != CaptureStatus::Active {
                    status = CaptureStatus::Active;
                    *capture_status.lock().unwrap_or_else(|e| e.into_inner()) =
                        CaptureStatus::Active;
                    cursor_paused.store(false, Ordering::SeqCst);
                    retry_backoff_ms = SECURE_DESKTOP_RETRY_INITIAL_MS;
                    let _ =
                        media_cmd_tx.send(MediaCmd::TileRollover(RolloverReason::CaptureRecovered));
                    let _ = ctrl_sender
                        .send_nowait(ControlMessage::CaptureStatusChanged(CaptureStatus::Active));
                }

                // Microsecond-accurate pacing at live TargetFps clamped to display refresh_hz.
                let interval_us = settings
                    .target_fps
                    .interval_us(settings.display_refresh_hz, None);
                let target_dur = Duration::from_micros(interval_us);
                let elapsed = tick_start.elapsed();
                if let Some(remaining) = target_dur.checked_sub(elapsed) {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        _ = settings_rx.changed() => {}
                        _ = tokio::time::sleep(remaining) => {}
                    }
                }
            }
            Err(CaptureError::SecureDesktopPaused) => {
                if status != CaptureStatus::SecureDesktopPaused {
                    status = CaptureStatus::SecureDesktopPaused;
                    *capture_status.lock().unwrap_or_else(|e| e.into_inner()) =
                        CaptureStatus::SecureDesktopPaused;
                    cursor_paused.store(true, Ordering::SeqCst);
                    retry_backoff_ms = SECURE_DESKTOP_RETRY_INITIAL_MS;
                    let _ = ctrl_sender.send_nowait(ControlMessage::CaptureStatusChanged(
                        CaptureStatus::SecureDesktopPaused,
                    ));
                }

                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(retry_backoff_ms)) => {}
                }
                retry_backoff_ms = (retry_backoff_ms * 2).min(SECURE_DESKTOP_RETRY_MAX_MS);

                if cancel.is_cancelled() {
                    break;
                }
                let cap = capturer_opt.take().expect("capturer present");
                let (returned_cap, recreate_res) = tokio::task::spawn_blocking(move || {
                    let mut cap = cap;
                    let res = cap.recreate();
                    (cap, res)
                })
                .await
                .expect("recreate blocking task panicked");
                capturer_opt = Some(returned_cap);
                if let Err(err) = recreate_res {
                    debug!(%err, "capturer.recreate() still paused on secure desktop");
                }
            }
            Err(CaptureError::DisplayChanged) => {
                let cap = capturer_opt.take().expect("capturer present");
                let (returned_cap, refreshed_displays) = tokio::task::spawn_blocking(move || {
                    let mut cap = cap;
                    let _ = cap.recreate();
                    let displays = cap.list_displays().ok();
                    (cap, displays)
                })
                .await
                .expect("recreate on DisplayChanged panicked");
                capturer_opt = Some(returned_cap);
                if let Some(displays) = refreshed_displays {
                    if !displays.is_empty() {
                        let _ = media_cmd_tx.send(MediaCmd::DisplaysRefreshed(displays));
                    }
                }
                let _ = media_cmd_tx.send(MediaCmd::TileRollover(RolloverReason::CaptureRecovered));
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
            Err(err) => {
                debug!(%err, "transient capture error; backing off before retry");
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
        }
    }

    capturer_opt.expect("capturer must be returned")
}

// ---------------------------------------------------------------------------
// Hardware Encoder Pump Thread (Exclusively Owned by MediaBackend::Hw)
// ---------------------------------------------------------------------------

struct HwWorkerControl {
    stop_requested: AtomicBool,
    force_keyframe_requested: AtomicBool,
    pending_bitrate_bps: AtomicU32,
}

struct HwEncoderWorker {
    control: Arc<HwWorkerControl>,
    frame_rx: mpsc::Receiver<Result<HwEncodedFrame, HwVideoError>>,
    join_handle: Option<std::thread::JoinHandle<()>>,
}

impl HwEncoderWorker {
    fn spawn(session: Box<dyn HwVideoEncoderSession>) -> Self {
        let control = Arc::new(HwWorkerControl {
            stop_requested: AtomicBool::new(false),
            force_keyframe_requested: AtomicBool::new(false),
            pending_bitrate_bps: AtomicU32::new(0),
        });
        let (frame_tx, frame_rx) = mpsc::channel(8);
        let thread_ctrl = Arc::clone(&control);
        let join_handle = std::thread::Builder::new()
            .name("sl-hw-video-pump".to_string())
            .spawn(move || {
                let mut session = session;
                loop {
                    if thread_ctrl.stop_requested.load(Ordering::SeqCst) {
                        break;
                    }
                    if thread_ctrl
                        .force_keyframe_requested
                        .swap(false, Ordering::SeqCst)
                    {
                        if let Err(err) = session.force_keyframe() {
                            let _ = frame_tx.blocking_send(Err(err));
                            break;
                        }
                    }
                    let br = thread_ctrl.pending_bitrate_bps.swap(0, Ordering::SeqCst);
                    if br > 0 {
                        if let Err(err) = session.update_bitrate(br) {
                            debug!(%err, br, "hw encoder update_bitrate returned error");
                        }
                    }
                    match session.recv_frame(Duration::from_millis(10)) {
                        Ok(Some(frame)) => {
                            if frame_tx.blocking_send(Ok(frame)).is_err() {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let _ = frame_tx.blocking_send(Err(err));
                            break;
                        }
                    }
                }
                session.stop();
                drop(session);
            })
            .ok();

        Self {
            control,
            frame_rx,
            join_handle,
        }
    }

    fn request_force_keyframe(&self) {
        self.control
            .force_keyframe_requested
            .store(true, Ordering::SeqCst);
    }

    fn request_bitrate(&self, bitrate_bps: u32) {
        self.control
            .pending_bitrate_bps
            .store(bitrate_bps.max(HW_ABR_MIN_BITRATE_BPS), Ordering::SeqCst);
    }

    fn drain_queued_frames(&mut self) {
        while self.frame_rx.try_recv().is_ok() {}
    }

    async fn stop_and_join(mut self) {
        self.control.stop_requested.store(true, Ordering::SeqCst);
        // Drop receiver FIRST so any blocked `blocking_send` inside the pump thread wakes up immediately.
        drop(self.frame_rx);
        if let Some(handle) = self.join_handle.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }
}

// ---------------------------------------------------------------------------
// Unified Host Media Controller (Exclusive Tile vs Hardware H.264 Pipeline)
// ---------------------------------------------------------------------------

struct InflightFrame {
    generation: u32,
    frame_seq: u64,
    is_keyframe: bool,
    ack_deadline: Instant,
}

enum MediaWriteOutcome {
    Written,
    TimedOut,
    PeerStoppedStream,
    Interrupted(MediaCmd),
    CancelledOrClosed,
}

/// Compute an RTT- and payload-size-aware delta stall deadline.
/// On loopback / wired low-RTT links (`rtt_ms <= 5ms`) this stays at the exact
/// `ORDINARY_DELTA_STALL_MS` (150ms) floor; on Wi-Fi links with 30-100ms jitter it
/// prevents spurious keyframe rollover storms that collapse interactive FPS.
fn delta_stall_budget(rtt_ms: f64, wire_bytes: usize) -> Duration {
    let rtt_budget = if rtt_ms.is_finite() && rtt_ms > 5.0 {
        (rtt_ms.ceil() as u64).saturating_mul(4).saturating_add(120)
    } else {
        ORDINARY_DELTA_STALL_MS
    };
    let tx_budget = (wire_bytes as u64).saturating_mul(1000) / DELTA_MIN_RATE_BPS;
    let ms = ORDINARY_DELTA_STALL_MS
        .max(rtt_budget)
        .max(tx_budget)
        .min(DELTA_STALL_MAX_MS);
    Duration::from_millis(ms)
}

/// Compute the RTT-adaptive QUIC Tile video inflight window so high-jitter Wi-Fi LANs
/// keep the Bandwidth-Delay Product full without relaxing tight low-RTT bounds.
fn effective_tile_inflight_limit(rtt_ms: f64, interval_us: u64) -> usize {
    if !rtt_ms.is_finite() || rtt_ms < 20.0 {
        return MAX_QUIC_VIDEO_INFLIGHT;
    }
    let frame_ms = (interval_us as f64 / 1000.0).max(1.0);
    let needed = (rtt_ms / frame_ms).ceil() as usize + 1;
    needed.clamp(MAX_QUIC_VIDEO_INFLIGHT, MAX_ADAPTIVE_VIDEO_INFLIGHT)
}

/// Compute the end-to-end RTT-adaptive HW credit window (`F-016`):
/// `limit = ((rtt_ms / (interval_us as f64 / 1000.0)).ceil() as usize + 3).clamp(3, 16)`.
/// Scales cleanly from tight low-RTT LAN windows up to 16 in-flight frames for
/// 2.5K/4K @ 120-165 Hz over Wi-Fi without starving the pipeline.
fn effective_hw_inflight_limit(rtt_ms: f64, interval_us: u64) -> usize {
    let frame_ms = (interval_us as f64 / 1000.0).max(1.0);
    let rtt = if rtt_ms.is_finite() && rtt_ms > 0.0 {
        rtt_ms
    } else {
        0.5
    };
    ((rtt / frame_ms).ceil() as usize + 3).clamp(3, 16)
}

/// Compute an RTT-aware unacked-frame age limit for hardware H.264 pacing so
/// low-RTT LAN keeps the tight 120 ms floor while high-res Wi-Fi bursts never
/// stall prematurely and trigger encoder channel overflows.
fn hw_max_unacked_age(rtt_ms: f64) -> Duration {
    let adaptive_ms = if rtt_ms.is_finite() && rtt_ms > 5.0 {
        (rtt_ms.ceil() as u64).saturating_mul(3).saturating_add(80)
    } else {
        HW_MAX_UNACKED_AGE_MS
    };
    Duration::from_millis(adaptive_ms.clamp(HW_MAX_UNACKED_AGE_MS, 350))
}

/// Computes target HW ABR bitrate in bps (`Auto`: 20-45 Mbps, `Smooth`: 10-25 Mbps)
/// scaled linearly by pixel rate (`width * height * fps`).
fn compute_hw_target_bitrate_bps(quality: QualityMode, width: u16, height: u16, fps: u16) -> u32 {
    let px_per_sec = f64::from(width) * f64::from(height) * f64::from(fps.max(1));
    let low_ref = 1920.0 * 1080.0 * 60.0;
    let high_ref = 2560.0 * 1440.0 * 165.0;
    let t = ((px_per_sec - low_ref) / (high_ref - low_ref)).clamp(0.0, 1.0);
    let (min_bps, max_bps) = match quality {
        QualityMode::Smooth => (10_000_000.0, 25_000_000.0),
        QualityMode::Auto | QualityMode::CrispText => (20_000_000.0, 45_000_000.0),
    };
    (min_bps + t * (max_bps - min_bps)).round() as u32
}

fn fit_dims_to_cap(desired_w: u16, desired_h: u16, max_w: u16, max_h: u16) -> Option<(u16, u16)> {
    if max_w < 16 || max_h < 16 || desired_w < 16 || desired_h < 16 {
        return None;
    }
    let (w, h) = if desired_w <= max_w && desired_h <= max_h {
        (desired_w, desired_h)
    } else {
        let sx = f64::from(max_w) / f64::from(desired_w);
        let sy = f64::from(max_h) / f64::from(desired_h);
        let scale = sx.min(sy);
        let sw = ((f64::from(desired_w) * scale).floor() as u16).min(max_w);
        let sh = ((f64::from(desired_h) * scale).floor() as u16).min(max_h);
        (sw, sh)
    };
    let even_w = w & !1;
    let even_h = h & !1;
    if even_w < 16 || even_h < 16 {
        return None;
    }
    Some((even_w, even_h))
}

fn select_preferred_profile(accepted: &[AvcProfileSpec]) -> Option<AvcProfileSpec> {
    accepted
        .iter()
        .copied()
        .filter(|p| p.profile_idc != 0 && p.max_level_idc != 0)
        .max_by_key(|p| {
            let tier: u8 = match p.profile_idc {
                0x64 => 3, // High
                0x4D => 2, // Main
                0x42 => 1, // Baseline
                _ => 0,
            };
            (tier, p.max_level_idc, p.constraint_flags)
        })
}

fn validate_hw_frame_pre_transmit(
    frame: &HwEncodedFrame,
    expected_display_id: u32,
    expected_width: u16,
    expected_height: u16,
    applied_fps: u16,
    accepted_profiles: &[AvcProfileSpec],
    supported_modes: &[HwVideoModeCap],
) -> Result<(), String> {
    if frame.display_id != expected_display_id {
        return Err(format!(
            "HW frame display_id {} disagrees with negotiated display_id {}",
            frame.display_id, expected_display_id
        ));
    }
    if frame.width == 0 || frame.height == 0 {
        return Err(format!(
            "invalid HW frame dimensions {}x{}",
            frame.width, frame.height
        ));
    }
    if (frame.width, frame.height) != (expected_width, expected_height) {
        return Err(format!(
            "HW frame dimensions {}x{} disagree with negotiated coded dimensions {}x{}",
            frame.width, frame.height, expected_width, expected_height
        ));
    }
    if frame.data.is_empty() || frame.data.len() > MAX_HW_VIDEO_PAYLOAD_BYTES {
        return Err(format!("invalid HW payload size: {} bytes", frame.data.len()));
    }
    if let Some(cfg) = frame.codec_config.as_deref() {
        if cfg.len() > MAX_CODEC_CONFIG_BYTES {
            return Err(format!("HW codec_config exceeds limit: {} bytes", cfg.len()));
        }
    }
    validate_avcc_payload(&frame.data, frame.is_keyframe)?;
    if frame.is_keyframe || frame.codec_config.is_some() {
        let avcc = frame
            .codec_config
            .as_deref()
            .ok_or_else(|| "HW keyframe is missing ISO avcC codec_config".to_string())?;
        let sps = parse_avcc_sps_info(avcc)?;
        if (sps.coded_width, sps.coded_height) != (frame.width, frame.height) {
            return Err(format!(
                "SPS coded dimensions {}x{} disagree with HW frame {}x{}",
                sps.coded_width, sps.coded_height, frame.width, frame.height
            ));
        }
        if !profile_matches_accepted(&sps, accepted_profiles) {
            return Err(format!(
                "HW encoder SPS profile {:02x}/{:02x}/{:02x} not in accepted_profiles",
                sps.profile_idc, sps.constraint_flags, sps.level_idc
            ));
        }
        if !mode_fits_caps(sps.coded_width, sps.coded_height, applied_fps, supported_modes) {
            return Err(format!(
                "HW encoder mode {}x{}@{}fps outside controller supported_modes",
                sps.coded_width, sps.coded_height, applied_fps
            ));
        }
    }
    Ok(())
}

/// Shared 16 KB chunked, cancel-safe, `shared_limiter()`-paced QUIC video writer used identically
/// by BOTH Tile (`VideoUni`) and Hardware H.264 (`HwVideoUni`) streams (`F-012`).
#[allow(clippy::too_many_arguments)]
async fn write_frame_progress_aware<F>(
    mut stream: quinn::SendStream,
    conn: &PeerConnection,
    wire_bytes: &[u8],
    is_keyframe: bool,
    hard_deadline: Option<Instant>,
    media_cmd_rx: &mut mpsc::UnboundedReceiver<MediaCmd>,
    cancel: &CancellationToken,
    mut on_inline_cmd: F,
) -> (Option<quinn::SendStream>, MediaWriteOutcome)
where
    F: FnMut(MediaCmd) -> Option<MediaCmd>,
{
    let limiter = conn.shared_limiter();
    let write_start = Instant::now();
    let mut total_deadline = if is_keyframe {
        let adaptive_ms =
            ((wire_bytes.len() as u64 * 1000) / KEYFRAME_MIN_RATE_BPS).max(KEYFRAME_ACK_MIN_MS);
        write_start + Duration::from_millis(adaptive_ms)
    } else {
        write_start + delta_stall_budget(conn.rtt_ms(), wire_bytes.len())
    };
    if let Some(hd) = hard_deadline {
        total_deadline = total_deadline.min(hd);
    }

    let mut offset = 0usize;
    let outcome = 'frame: loop {
        if offset >= wire_bytes.len() {
            break MediaWriteOutcome::Written;
        }
        let now = Instant::now();
        if now >= total_deadline {
            break MediaWriteOutcome::TimedOut;
        }
        let chunk_end = (offset + VIDEO_WRITE_CHUNK_BYTES).min(wire_bytes.len());
        let chunk = &wire_bytes[offset..chunk_end];

        let step_deadline = if is_keyframe {
            let no_progress = now + Duration::from_millis(KEYFRAME_NO_PROGRESS_MS);
            no_progress.min(total_deadline)
        } else {
            total_deadline
        };

        let step_sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(step_deadline));
        tokio::pin!(step_sleep);

        // Phase A: Acquire shared-link limiter tokens ONCE per 16 KB chunk with a pinned future so
        // non-aborting commands (Ack / inline Tile quality / stale RequestKeyframe) never drop or
        // re-charge tokens.
        if let Some(lim) = &limiter {
            let acquire_fut = lim.acquire_video(chunk.len());
            tokio::pin!(acquire_fut);
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        break 'frame MediaWriteOutcome::CancelledOrClosed;
                    }
                    maybe_cmd = media_cmd_rx.recv() => {
                        match maybe_cmd {
                            Some(cmd) => {
                                if let Some(interrupt) = on_inline_cmd(cmd) {
                                    break 'frame MediaWriteOutcome::Interrupted(interrupt);
                                }
                            }
                            None => break 'frame MediaWriteOutcome::CancelledOrClosed,
                        }
                    }
                    _ = &mut step_sleep => {
                        break 'frame MediaWriteOutcome::TimedOut;
                    }
                    () = &mut acquire_fut => {
                        break;
                    }
                }
            }
        }

        // Phase B: Strictly cancel-safe chunk stream write advancing `written += n`.
        let mut written = 0usize;
        while written < chunk.len() {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    break 'frame MediaWriteOutcome::CancelledOrClosed;
                }
                maybe_cmd = media_cmd_rx.recv() => {
                    match maybe_cmd {
                        Some(cmd) => {
                            if let Some(interrupt) = on_inline_cmd(cmd) {
                                break 'frame MediaWriteOutcome::Interrupted(interrupt);
                            }
                        }
                        None => break 'frame MediaWriteOutcome::CancelledOrClosed,
                    }
                }
                _ = &mut step_sleep => {
                    break 'frame MediaWriteOutcome::TimedOut;
                }
                res = stream.write(&chunk[written..]) => {
                    match res {
                        Ok(0) => {
                            break 'frame MediaWriteOutcome::CancelledOrClosed;
                        }
                        Ok(n) => {
                            written += n;
                        }
                        Err(quinn::WriteError::Stopped(code)) if !cancel.is_cancelled() => {
                            debug!(
                                ?code,
                                "peer stopped media uni stream; rolling over generation"
                            );
                            break 'frame MediaWriteOutcome::PeerStoppedStream;
                        }
                        Err(_) => {
                            break 'frame MediaWriteOutcome::CancelledOrClosed;
                        }
                    }
                }
            }
        }

        offset = chunk_end;
    };

    if matches!(outcome, MediaWriteOutcome::Written) {
        (Some(stream), outcome)
    } else {
        let _ = stream.reset(1u32.into());
        (None, outcome)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HwPlan {
    display_id: u32,
    coded_width: u16,
    coded_height: u16,
    applied_fps: u16,
    target_profile: AvcProfileSpec,
    bitrate_bps: u32,
}

struct TileBackendState {
    cap_cancel: CancellationToken,
    cap_task: JoinHandle<Box<dyn ScreenCapturer>>,
    settings_tx: watch::Sender<CaptureSettings>,
    latest_slot: Arc<LatestFrameSlot>,
    encoder: Option<TileEncoder>,
    stream: Option<quinn::SendStream>,
    inflight: VecDeque<InflightFrame>,
    last_dims: Option<(u16, u16)>,
    last_frame: Option<LatestFrame>,
    need_immediate_keyframe: bool,
    epoch: Instant,
}

struct HwBackendState {
    idle_capturer: Box<dyn ScreenCapturer>,
    worker: HwEncoderWorker,
    stream: Option<quinn::SendStream>,
    config: HwVideoConfig,
    inflight_seqs: BTreeMap<u64, Instant>,
    next_frame_seq: u64,
    candidate_deadline: Option<Instant>,
    candidate_idr_seq: Option<u64>,
    sent_idr_for_gen: bool,
    awaiting_rollover_idr: bool,
    target_bitrate_bps: u32,
    current_bitrate_bps: u32,
    last_abr_adjust: Instant,
    accepted_profiles: Vec<AvcProfileSpec>,
    supported_modes: Vec<HwVideoModeCap>,
}

struct HwPausedState {
    idle_capturer: Box<dyn ScreenCapturer>,
    retry_backoff_ms: u64,
    next_retry_at: Instant,
}

enum MediaBackend {
    Tile(Box<TileBackendState>),
    Hw(Box<HwBackendState>),
    HwSecureDesktopPaused(Box<HwPausedState>),
    Empty,
}

struct UnifiedMediaController {
    conn: PeerConnection,
    ctrl_sender: ControlSender,
    cancel: CancellationToken,
    media_cmd_tx: mpsc::UnboundedSender<MediaCmd>,
    input_state: Arc<Mutex<HostInputState>>,
    cursor_paused: Arc<AtomicBool>,
    supported_hw_codecs: Vec<VideoCodecKind>,
    hw_video_factory: Option<HwVideoFactory>,
    hw_candidate_timeout: Duration,
    displays: Vec<DisplayInfo>,
    display_id: u32,
    resolution_preset: ResolutionPreset,
    target_fps: TargetFps,
    quality_mode: QualityMode,
    applied_quality_mode: Arc<Mutex<QualityMode>>,
    controller_max_texture_size: u32,
    negotiated: Option<NegotiatedPipeline>,
    media_generation: u32,
    active_pipeline: VideoPipelineKind,
    applied_fps: u16,
    coded_width: u16,
    coded_height: u16,
    capture_status: Arc<Mutex<CaptureStatus>>,
    idle_tile_encoder: Option<TileEncoder>,
    backend: MediaBackend,
}

impl UnifiedMediaController {
    fn set_quality_mode(&mut self, mode: QualityMode) {
        self.quality_mode = mode;
        *self
            .applied_quality_mode
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = mode;
    }

    fn active_display(&self) -> Option<&DisplayInfo> {
        self.displays
            .iter()
            .find(|d| d.id == self.display_id)
            .or_else(|| self.displays.iter().find(|d| d.is_primary))
            .or_else(|| self.displays.first())
    }

    fn active_display_refresh_hz(&self) -> Option<u32> {
        self.active_display().and_then(|d| d.refresh_hz)
    }

    fn compute_tile_geometry(&self) -> (u16, u16, u16) {
        let (w, h, hz) = if let Some(d) = self.active_display() {
            let (tw, th) = compute_target_dimensions(
                d.width_px,
                d.height_px,
                d.scale_factor,
                self.resolution_preset,
                self.controller_max_texture_size,
            );
            (tw, th, d.refresh_hz)
        } else {
            (self.coded_width.max(16), self.coded_height.max(16), None)
        };
        let applied_fps = self.target_fps.effective_hz(hz, None).min(u32::from(u16::MAX)) as u16;
        (w, h, applied_fps)
    }

    fn current_capture_settings(&self) -> CaptureSettings {
        CaptureSettings {
            display_id: self.display_id,
            preset: self.resolution_preset,
            target_fps: self.target_fps,
            display_refresh_hz: self.active_display_refresh_hz(),
            controller_max_texture_size: self.controller_max_texture_size,
        }
    }

    fn emit_pipeline_state(&self, reason: Option<String>) {
        let codec = match self.active_pipeline {
            VideoPipelineKind::Tile => None,
            VideoPipelineKind::HwH264 => Some(VideoCodecKind::H264),
        };
        let _ = self.ctrl_sender.send_nowait(ControlMessage::VideoPipelineState {
            generation: self.media_generation,
            active: self.active_pipeline,
            codec,
            applied_fps: self.applied_fps,
            coded_width: self.coded_width,
            coded_height: self.coded_height,
            display_id: self.display_id,
            reason,
        });
    }

    fn can_request_hw(&self) -> bool {
        self.quality_mode != QualityMode::CrispText
            && self.supported_hw_codecs.contains(&VideoCodecKind::H264)
            && self.negotiated.as_ref().is_some_and(|n| {
                n.preferred_codec == Some(VideoCodecKind::H264)
                    && !n.accepted_profiles.is_empty()
                    && !n.supported_modes.is_empty()
            })
    }

    fn select_hw_plan(&self) -> Option<(HwPlan, Vec<AvcProfileSpec>, Vec<HwVideoModeCap>)> {
        if !self.can_request_hw() {
            return None;
        }
        let neg = self.negotiated.as_ref()?;
        let target_profile = select_preferred_profile(&neg.accepted_profiles)?;

        let (raw_w, raw_h, refresh_hz) = if let Some(d) = self.active_display() {
            let (tw, th) = compute_target_dimensions(
                d.width_px,
                d.height_px,
                d.scale_factor,
                self.resolution_preset,
                self.controller_max_texture_size,
            );
            (tw, th, d.refresh_hz)
        } else {
            (1920, 1080, None)
        };
        let desired_w = (raw_w & !1).max(16);
        let desired_h = (raw_h & !1).max(16);

        let mut best: Option<(u64, u16, u16, u16)> = None;
        for cap in &neg.supported_modes {
            if cap.max_fps == 0 {
                continue;
            }
            let Some((w, h)) = fit_dims_to_cap(desired_w, desired_h, cap.max_width, cap.max_height)
            else {
                continue;
            };
            let eff_fps = self
                .target_fps
                .effective_hz(refresh_hz, Some(cap.max_fps))
                .min(u32::from(cap.max_fps))
                .min(u32::from(u16::MAX)) as u16;
            if eff_fps == 0 || !mode_fits_caps(w, h, eff_fps, &neg.supported_modes) {
                continue;
            }
            let area = u64::from(w) * u64::from(h);
            let better = match best {
                None => true,
                Some((best_area, best_fps, _, _)) => (area, eff_fps) > (best_area, best_fps),
            };
            if better {
                best = Some((area, eff_fps, w, h));
            }
        }

        let (_, applied_fps, coded_width, coded_height) = best?;
        let bitrate_bps =
            compute_hw_target_bitrate_bps(self.quality_mode, coded_width, coded_height, applied_fps);
        Some((
            HwPlan {
                display_id: self.display_id,
                coded_width,
                coded_height,
                applied_fps,
                target_profile,
                bitrate_bps,
            },
            neg.accepted_profiles.clone(),
            neg.supported_modes.clone(),
        ))
    }

    async fn create_hw_encoder(
        factory: Option<HwVideoFactory>,
        config: HwVideoConfig,
    ) -> Result<Box<dyn HwVideoEncoderSession>, HwVideoError> {
        tokio::task::spawn_blocking(move || match factory {
            Some(f) => f(config),
            None => create_hw_video_encoder(config),
        })
        .await
        .map_err(|e| HwVideoError::EncoderFailed(format!("hw encoder spawn panicked: {e}")))?
    }

    async fn start_tile_backend(&mut self, capturer: Box<dyn ScreenCapturer>) -> bool {
        self.conn.pacer().notify_interactive_activity();
        let latest_slot = Arc::new(LatestFrameSlot::new());
        let (settings_tx, settings_rx) = watch::channel(self.current_capture_settings());
        let cap_cancel = self.cancel.child_token();
        let cap_task = tokio::spawn(run_tile_capture_loop(
            capturer,
            settings_rx,
            Arc::clone(&latest_slot),
            self.ctrl_sender.clone(),
            self.media_cmd_tx.clone(),
            Arc::clone(&self.capture_status),
            Arc::clone(&self.cursor_paused),
            cap_cancel.clone(),
        ));

        let mut tile_enc = self
            .idle_tile_encoder
            .take()
            .unwrap_or_else(|| TileEncoder::new(self.quality_mode));
        tile_enc.set_mode(self.quality_mode);
        tile_enc.reset_generation(self.media_generation);
        let stream = match self.conn.open_typed_uni(StreamKind::VideoUni).await {
            Ok(s) => Some(s),
            Err(err) => {
                debug!(%err, "failed to open VideoUni stream");
                None
            }
        };

        let (w, h, fps) = self.compute_tile_geometry();
        self.active_pipeline = VideoPipelineKind::Tile;
        self.coded_width = w;
        self.coded_height = h;
        self.applied_fps = fps;

        let ok = stream.is_some();
        self.backend = MediaBackend::Tile(Box::new(TileBackendState {
            cap_cancel,
            cap_task,
            settings_tx,
            latest_slot,
            encoder: Some(tile_enc),
            stream,
            inflight: VecDeque::new(),
            last_dims: None,
            last_frame: None,
            need_immediate_keyframe: true,
            epoch: Instant::now(),
        }));
        ok
    }

    /// Stops whatever backend is currently running and returns the exclusively owned `ScreenCapturer`.
    async fn stop_current_backend_for_transition(&mut self) -> Box<dyn ScreenCapturer> {
        match std::mem::replace(&mut self.backend, MediaBackend::Empty) {
            MediaBackend::Tile(mut tile) => {
                tile.cap_cancel.cancel();
                let capturer = tile
                    .cap_task
                    .await
                    .expect("tile capture task should not panic");
                if let Some(mut stream) = tile.stream.take() {
                    let _ = stream.finish();
                }
                if let Some(mut enc) = tile.encoder.take() {
                    enc.reset_generation(self.media_generation);
                    self.idle_tile_encoder = Some(enc);
                }
                capturer
            }
            MediaBackend::Hw(mut hw) => {
                hw.worker.stop_and_join().await;
                if let Some(mut stream) = hw.stream.take() {
                    let _ = stream.reset(1u32.into());
                }
                hw.idle_capturer
            }
            MediaBackend::HwSecureDesktopPaused(paused) => paused.idle_capturer,
            MediaBackend::Empty => unreachable!("MediaBackend::Empty during active loop"),
        }
    }

    async fn transition_to_hw(
        &mut self,
        plan: HwPlan,
        accepted_profiles: Vec<AvcProfileSpec>,
        supported_modes: Vec<HwVideoModeCap>,
        capturer_already_released: bool,
    ) -> bool {
        let mut capturer = self.stop_current_backend_for_transition().await;

        // Strict exclusive ownership (`F-007`): release OS capture resources (e.g. DXGI duplication)
        // strictly BEFORE starting any native hardware encoder session!
        if !capturer_already_released {
            capturer = tokio::task::spawn_blocking(move || {
                capturer.release_capture_resources();
                capturer
            })
            .await
            .expect("release_capture_resources panicked");
        }

        let hw_cfg = HwVideoConfig {
            display_id: plan.display_id,
            width: plan.coded_width,
            height: plan.coded_height,
            target_fps: u32::from(plan.applied_fps),
            bitrate_bps: plan.bitrate_bps,
            target_profile: plan.target_profile,
            codec: VideoCodecKind::H264,
        };
        let (norm_w, norm_h) = hw_cfg.normalized_dimensions();

        match Self::create_hw_encoder(self.hw_video_factory.clone(), hw_cfg.clone()).await {
            Ok(session) => {
                self.media_generation = self.media_generation.wrapping_add(1).max(1);
                self.active_pipeline = VideoPipelineKind::HwH264;
                self.applied_fps = plan.applied_fps;
                self.coded_width = norm_w;
                self.coded_height = norm_h;

                let stream = match self.conn.open_typed_uni(StreamKind::HwVideoUni).await {
                    Ok(s) => s,
                    Err(err) => {
                        debug!(%err, "failed to open HwVideoUni stream");
                        let mut session = session;
                        session.stop();
                        drop(session);
                        let cap = tokio::task::spawn_blocking(move || {
                            let _ = capturer.recreate();
                            capturer
                        })
                        .await
                        .expect("recreate panicked");
                        let _ = self.start_tile_backend(cap).await;
                        return false;
                    }
                };

                self.emit_pipeline_state(None);
                let worker = HwEncoderWorker::spawn(session);
                self.backend = MediaBackend::Hw(Box::new(HwBackendState {
                    idle_capturer: capturer,
                    worker,
                    stream: Some(stream),
                    config: hw_cfg,
                    inflight_seqs: BTreeMap::new(),
                    next_frame_seq: 1,
                    candidate_deadline: Some(Instant::now() + self.hw_candidate_timeout),
                    candidate_idr_seq: None,
                    sent_idr_for_gen: false,
                    awaiting_rollover_idr: false,
                    target_bitrate_bps: plan.bitrate_bps,
                    current_bitrate_bps: plan.bitrate_bps,
                    last_abr_adjust: Instant::now(),
                    accepted_profiles,
                    supported_modes,
                }));
                true
            }
            Err(HwVideoError::SecureDesktopPaused) => {
                let mut st = self.capture_status.lock().unwrap_or_else(|e| e.into_inner());
                if *st != CaptureStatus::SecureDesktopPaused {
                    *st = CaptureStatus::SecureDesktopPaused;
                    drop(st);
                    self.cursor_paused.store(true, Ordering::SeqCst);
                    let _ = self.ctrl_sender.send_nowait(
                        ControlMessage::CaptureStatusChanged(CaptureStatus::SecureDesktopPaused),
                    );
                }
                self.backend = MediaBackend::HwSecureDesktopPaused(Box::new(HwPausedState {
                    idle_capturer: capturer,
                    retry_backoff_ms: SECURE_DESKTOP_RETRY_INITIAL_MS,
                    next_retry_at: Instant::now()
                        + Duration::from_millis(SECURE_DESKTOP_RETRY_INITIAL_MS),
                }));
                true
            }
            Err(err) => {
                warn!(%err, "failed to start HW encoder; restoring Tile SLVF pipeline");
                let cap = tokio::task::spawn_blocking(move || {
                    let _ = capturer.recreate();
                    capturer
                })
                .await
                .expect("recreate after hw start failure panicked");
                self.media_generation = self.media_generation.wrapping_add(1).max(1);
                let ok = self.start_tile_backend(cap).await;
                self.emit_pipeline_state(Some(format!("hw encoder start failed: {err}")));
                ok
            }
        }
    }

    async fn fallback_to_tile(&mut self, reason: Option<String>) -> bool {
        let mut capturer = self.stop_current_backend_for_transition().await;
        capturer = tokio::task::spawn_blocking(move || {
            let _ = capturer.recreate();
            capturer
        })
        .await
        .expect("capturer.recreate during Tile fallback panicked");

        self.media_generation = self.media_generation.wrapping_add(1).max(1);
        let ok = self.start_tile_backend(capturer).await;
        self.emit_pipeline_state(reason);
        ok
    }

    async fn rollover_tile_generation(&mut self, reason: RolloverReason) -> bool {
        let next_gen = self.media_generation.wrapping_add(1).max(1);
        let (w, h, fps) = self.compute_tile_geometry();
        let display_id = self.display_id;
        let conn = self.conn.clone();

        let MediaBackend::Tile(tile) = &mut self.backend else {
            return true;
        };
        if let Some(mut old_stream) = tile.stream.take() {
            let _ = old_stream.reset(1u32.into());
        }
        self.media_generation = next_gen;
        self.active_pipeline = VideoPipelineKind::Tile;
        self.coded_width = w;
        self.coded_height = h;
        self.applied_fps = fps;

        tile.encoder
            .as_mut()
            .expect("tile encoder present")
            .reset_generation(next_gen);
        tile.inflight.clear();
        tile.last_dims = None;
        if matches!(
            reason,
            RolloverReason::DisplaySwitch | RolloverReason::ResolutionChange
        ) {
            tile.last_frame = None;
        }
        tile.need_immediate_keyframe = true;

        debug!(?reason, next_gen, display_id, "rolling over Tile video generation");
        self.emit_pipeline_state(None);

        match conn.open_typed_uni(StreamKind::VideoUni).await {
            Ok(stream) => {
                if let MediaBackend::Tile(tile) = &mut self.backend {
                    tile.stream = Some(stream);
                }
                true
            }
            Err(err) => {
                debug!(%err, "failed to open replacement VideoUni stream");
                false
            }
        }
    }

    async fn rollover_hw_generation(&mut self, force_keyframe: bool) -> bool {
        let next_gen = self.media_generation.wrapping_add(1).max(1);
        let conn = self.conn.clone();
        let hw_candidate_timeout = self.hw_candidate_timeout;

        let MediaBackend::Hw(hw) = &mut self.backend else {
            return true;
        };
        if let Some(mut old_stream) = hw.stream.take() {
            let _ = old_stream.reset(1u32.into());
        }
        hw.inflight_seqs.clear();
        hw.next_frame_seq = 1;
        // Preserve an already-running uncommitted candidate deadline so periodic RequestKeyframe
        // rollovers (e.g. 200ms HwVideoQueue expiry) can never starve candidate Tile fallback.
        hw.candidate_deadline
            .get_or_insert_with(|| Instant::now() + hw_candidate_timeout);
        hw.candidate_idr_seq = None;
        hw.sent_idr_for_gen = false;
        if force_keyframe {
            hw.worker.drain_queued_frames();
            hw.worker.request_force_keyframe();
            hw.awaiting_rollover_idr = true;
        } else {
            hw.awaiting_rollover_idr = false;
        }

        self.media_generation = next_gen;
        self.emit_pipeline_state(None);

        match conn.open_typed_uni(StreamKind::HwVideoUni).await {
            Ok(stream) => {
                if let MediaBackend::Hw(hw) = &mut self.backend {
                    hw.stream = Some(stream);
                }
                true
            }
            Err(err) => {
                debug!(%err, "failed to open replacement HwVideoUni stream");
                false
            }
        }
    }

    async fn reconcile_pipeline(&mut self, emit_stay_tile_reason: bool) -> bool {
        if self.quality_mode == QualityMode::CrispText {
            if !matches!(self.backend, MediaBackend::Tile(_)) {
                return self
                    .fallback_to_tile(Some("CrispText quality mode".to_string()))
                    .await;
            }
            if emit_stay_tile_reason
                && self
                    .negotiated
                    .as_ref()
                    .is_some_and(|n| n.preferred_codec == Some(VideoCodecKind::H264))
            {
                self.emit_pipeline_state(Some("CrispText quality mode".to_string()));
            }
            return true;
        }

        let requested_h264 = self
            .negotiated
            .as_ref()
            .is_some_and(|n| n.preferred_codec == Some(VideoCodecKind::H264));

        if !requested_h264 {
            if !matches!(self.backend, MediaBackend::Tile(_)) {
                return self
                    .fallback_to_tile(Some("client requested tile pipeline".to_string()))
                    .await;
            }
            return true;
        }

        if !self.supported_hw_codecs.contains(&VideoCodecKind::H264) {
            if !matches!(self.backend, MediaBackend::Tile(_)) {
                return self
                    .fallback_to_tile(Some("hardware H.264 unsupported on host".to_string()))
                    .await;
            }
            if emit_stay_tile_reason {
                self.emit_pipeline_state(Some("hardware H.264 unsupported on host".to_string()));
            }
            return true;
        }

        let Some((plan, accepted_profiles, supported_modes)) = self.select_hw_plan() else {
            if !matches!(self.backend, MediaBackend::Tile(_)) {
                return self
                    .fallback_to_tile(Some("no matching decoder mode/profile".to_string()))
                    .await;
            }
            if emit_stay_tile_reason {
                self.emit_pipeline_state(Some("no matching decoder mode/profile".to_string()));
            }
            return true;
        };

        match &mut self.backend {
            MediaBackend::Tile(_) => {
                self.transition_to_hw(plan, accepted_profiles, supported_modes, false)
                    .await
            }
            MediaBackend::Hw(hw) => {
                let needs_restart = hw.config.display_id != plan.display_id
                    || hw.config.width != plan.coded_width
                    || hw.config.height != plan.coded_height
                    || hw.config.target_fps != u32::from(plan.applied_fps)
                    || hw.config.target_profile != plan.target_profile;
                if needs_restart {
                    self.transition_to_hw(plan, accepted_profiles, supported_modes, true)
                        .await
                } else {
                    hw.accepted_profiles = accepted_profiles;
                    hw.supported_modes = supported_modes;
                    if hw.target_bitrate_bps != plan.bitrate_bps {
                        hw.target_bitrate_bps = plan.bitrate_bps;
                        hw.current_bitrate_bps = plan.bitrate_bps;
                        hw.last_abr_adjust = Instant::now();
                        hw.worker.request_bitrate(plan.bitrate_bps);
                    }
                    true
                }
            }
            MediaBackend::HwSecureDesktopPaused(_) => true,
            MediaBackend::Empty => false,
        }
    }

    async fn handle_cmd(&mut self, cmd: MediaCmd) -> bool {
        match cmd {
            MediaCmd::Ack {
                generation,
                frame_seq,
            } => {
                self.handle_ack_only(generation, frame_seq);
                true
            }
            MediaCmd::RequestKeyframe { generation } => {
                if generation != 0 && generation < self.media_generation {
                    return true;
                }
                match self.backend {
                    MediaBackend::Tile(_) => {
                        self.rollover_tile_generation(RolloverReason::RequestKeyframe)
                            .await
                    }
                    MediaBackend::Hw(_) => self.rollover_hw_generation(true).await,
                    MediaBackend::HwSecureDesktopPaused(_) | MediaBackend::Empty => true,
                }
            }
            MediaCmd::SwitchDisplay { display_id } => {
                self.display_id = display_id;
                match &self.backend {
                    MediaBackend::Tile(tile) => {
                        let _ = tile.settings_tx.send(self.current_capture_settings());
                        self.rollover_tile_generation(RolloverReason::DisplaySwitch)
                            .await
                    }
                    MediaBackend::Hw(_) | MediaBackend::HwSecureDesktopPaused(_) => {
                        self.reconcile_pipeline(false).await
                    }
                    MediaBackend::Empty => false,
                }
            }
            MediaCmd::SetResolutionPreset(preset) => {
                let changed = self.resolution_preset != preset;
                self.resolution_preset = preset;
                match &self.backend {
                    MediaBackend::Tile(tile) => {
                        let _ = tile.settings_tx.send(self.current_capture_settings());
                        if changed {
                            self.rollover_tile_generation(RolloverReason::ResolutionChange)
                                .await
                        } else {
                            true
                        }
                    }
                    MediaBackend::Hw(_) | MediaBackend::HwSecureDesktopPaused(_) => {
                        self.reconcile_pipeline(false).await
                    }
                    MediaBackend::Empty => false,
                }
            }
            MediaCmd::SetTargetFps(fps) => {
                self.target_fps = fps;
                match &self.backend {
                    MediaBackend::Tile(tile) => {
                        let _ = tile.settings_tx.send(self.current_capture_settings());
                        let (w, h, applied_fps) = self.compute_tile_geometry();
                        self.coded_width = w;
                        self.coded_height = h;
                        self.applied_fps = applied_fps;
                        self.emit_pipeline_state(None);
                        true
                    }
                    MediaBackend::Hw(_) | MediaBackend::HwSecureDesktopPaused(_) => {
                        self.reconcile_pipeline(false).await
                    }
                    MediaBackend::Empty => false,
                }
            }
            MediaCmd::SetQualityMode(mode) => {
                self.set_quality_mode(mode);
                if let MediaBackend::Tile(tile) = &mut self.backend {
                    if let Some(enc) = tile.encoder.as_mut() {
                        enc.set_mode(mode);
                    }
                }
                self.reconcile_pipeline(false).await
            }
            MediaCmd::SetVideoPipeline {
                preferred_codec,
                accepted_profiles,
                supported_modes,
            } => {
                self.negotiated = Some(NegotiatedPipeline {
                    preferred_codec,
                    accepted_profiles,
                    supported_modes,
                });
                self.reconcile_pipeline(true).await
            }
            MediaCmd::LiveSettings {
                target_fps,
                quality,
                resolution,
            } => {
                let next_fps = target_fps.unwrap_or(self.target_fps);
                let next_quality = quality.unwrap_or(self.quality_mode);
                let next_res = resolution.unwrap_or(self.resolution_preset);
                let fps_changed = self.target_fps != next_fps;
                let quality_changed = self.quality_mode != next_quality;
                let res_changed = self.resolution_preset != next_res;
                if !fps_changed && !quality_changed && !res_changed {
                    return true;
                }
                self.target_fps = next_fps;
                self.set_quality_mode(next_quality);
                self.resolution_preset = next_res;
                let settings = self.current_capture_settings();
                let should_rollover_tile = if let MediaBackend::Tile(tile) = &mut self.backend {
                    if quality_changed {
                        if let Some(enc) = tile.encoder.as_mut() {
                            enc.set_mode(self.quality_mode);
                        }
                    }
                    if fps_changed || res_changed {
                        let _ = tile.settings_tx.send(settings);
                    }
                    res_changed
                } else {
                    false
                };
                if should_rollover_tile && !self.can_request_hw() {
                    return self
                        .rollover_tile_generation(RolloverReason::ResolutionChange)
                        .await;
                }
                let alive = self.reconcile_pipeline(false).await;
                if alive && matches!(self.backend, MediaBackend::Tile(_)) {
                    if should_rollover_tile {
                        return self
                            .rollover_tile_generation(RolloverReason::ResolutionChange)
                            .await;
                    }
                    if fps_changed {
                        let (w, h, applied_fps) = self.compute_tile_geometry();
                        if self.coded_width != w
                            || self.coded_height != h
                            || self.applied_fps != applied_fps
                        {
                            self.coded_width = w;
                            self.coded_height = h;
                            self.applied_fps = applied_fps;
                            self.emit_pipeline_state(None);
                        }
                    }
                }
                alive
            }
            MediaCmd::TileRollover(reason) => {
                if matches!(self.backend, MediaBackend::Tile(_)) {
                    self.rollover_tile_generation(reason).await
                } else {
                    true
                }
            }
            MediaCmd::DisplaysRefreshed(displays) => {
                if !displays.is_empty() {
                    self.displays = displays;
                    if !self.displays.iter().any(|d| d.id == self.display_id) {
                        self.display_id = self
                            .displays
                            .iter()
                            .find(|d| d.is_primary)
                            .or_else(|| self.displays.first())
                            .map(|d| d.id)
                            .unwrap_or(0);
                    }
                    self.sync_input_displays();
                    if let MediaBackend::Tile(tile) = &self.backend {
                        let _ = tile.settings_tx.send(self.current_capture_settings());
                    }
                }
                true
            }
        }
    }

    fn sync_input_displays(&self) {
        let mut guard = self.input_state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(inj) = guard.injector.as_deref_mut() {
            inj.update_displays(self.displays.clone());
        }
    }

    fn try_update_hw_in_place(&mut self) -> bool {
        let Some((plan, accepted_profiles, supported_modes)) = self.select_hw_plan() else {
            return false;
        };
        let MediaBackend::Hw(hw) = &mut self.backend else {
            return false;
        };
        let needs_restart = hw.config.display_id != plan.display_id
            || hw.config.width != plan.coded_width
            || hw.config.height != plan.coded_height
            || hw.config.target_fps != u32::from(plan.applied_fps)
            || hw.config.target_profile != plan.target_profile;
        if needs_restart {
            return false;
        }
        hw.accepted_profiles = accepted_profiles;
        hw.supported_modes = supported_modes;
        if hw.target_bitrate_bps != plan.bitrate_bps {
            hw.target_bitrate_bps = plan.bitrate_bps;
            hw.current_bitrate_bps = plan.bitrate_bps;
            hw.last_abr_adjust = Instant::now();
            hw.worker.request_bitrate(plan.bitrate_bps);
        }
        true
    }

    fn try_apply_hw_cmd_inline(&mut self, cmd: MediaCmd) -> Option<MediaCmd> {
        match cmd {
            MediaCmd::Ack {
                generation,
                frame_seq,
            } => {
                self.handle_ack_only(generation, frame_seq);
                None
            }
            MediaCmd::RequestKeyframe { generation: rg }
                if rg != 0 && rg < self.media_generation =>
            {
                None
            }
            MediaCmd::TileRollover(_) => None,
            MediaCmd::SetQualityMode(mode) if mode != QualityMode::CrispText => {
                let old = self.quality_mode;
                self.quality_mode = mode;
                if self.try_update_hw_in_place() {
                    self.set_quality_mode(mode);
                    None
                } else {
                    self.quality_mode = old;
                    Some(MediaCmd::SetQualityMode(mode))
                }
            }
            MediaCmd::SetTargetFps(fps) => {
                let old = self.target_fps;
                self.target_fps = fps;
                if self.try_update_hw_in_place() {
                    None
                } else {
                    self.target_fps = old;
                    Some(MediaCmd::SetTargetFps(fps))
                }
            }
            MediaCmd::SetResolutionPreset(preset) => {
                let old = self.resolution_preset;
                self.resolution_preset = preset;
                if self.try_update_hw_in_place() {
                    None
                } else {
                    self.resolution_preset = old;
                    Some(MediaCmd::SetResolutionPreset(preset))
                }
            }
            MediaCmd::SetVideoPipeline {
                preferred_codec,
                accepted_profiles,
                supported_modes,
            } => {
                let old = self.negotiated.replace(NegotiatedPipeline {
                    preferred_codec,
                    accepted_profiles,
                    supported_modes,
                });
                if self.try_update_hw_in_place() {
                    None
                } else {
                    let attempted = std::mem::replace(&mut self.negotiated, old)
                        .expect("negotiated pipeline just set");
                    Some(MediaCmd::SetVideoPipeline {
                        preferred_codec: attempted.preferred_codec,
                        accepted_profiles: attempted.accepted_profiles,
                        supported_modes: attempted.supported_modes,
                    })
                }
            }
            MediaCmd::LiveSettings {
                target_fps,
                quality,
                resolution,
            } if quality != Some(QualityMode::CrispText) => {
                let next_fps = target_fps.unwrap_or(self.target_fps);
                let next_quality = quality.unwrap_or(self.quality_mode);
                let next_res = resolution.unwrap_or(self.resolution_preset);
                if next_fps == self.target_fps
                    && next_quality == self.quality_mode
                    && next_res == self.resolution_preset
                {
                    None
                } else {
                    let old_fps = self.target_fps;
                    let old_quality = self.quality_mode;
                    let old_res = self.resolution_preset;
                    self.target_fps = next_fps;
                    self.quality_mode = next_quality;
                    self.resolution_preset = next_res;
                    if self.try_update_hw_in_place() {
                        self.set_quality_mode(next_quality);
                        None
                    } else {
                        self.target_fps = old_fps;
                        self.quality_mode = old_quality;
                        self.resolution_preset = old_res;
                        Some(MediaCmd::LiveSettings {
                            target_fps,
                            quality,
                            resolution,
                        })
                    }
                }
            }
            other => Some(other),
        }
    }

    fn handle_ack_only(&mut self, generation: u32, frame_seq: u64) {
        if generation != self.media_generation {
            return;
        }
        match &mut self.backend {
            MediaBackend::Tile(tile) => {
                while let Some(front) = tile.inflight.front() {
                    if front.generation == generation && front.frame_seq <= frame_seq {
                        tile.inflight.pop_front();
                    } else {
                        break;
                    }
                }
            }
            MediaBackend::Hw(hw) => {
                // End-to-end exact-entry credit ledger (`F-016`) + exact IDR match (`F-002`):
                // release credit strictly once per `(gen, seq)` and promote ONLY on exact candidate IDR seq.
                if hw.inflight_seqs.remove(&frame_seq).is_some()
                    && hw.candidate_deadline.is_some()
                    && hw.candidate_idr_seq == Some(frame_seq)
                {
                    hw.candidate_deadline = None;
                }
            }
            MediaBackend::HwSecureDesktopPaused(_) | MediaBackend::Empty => {}
        }
    }

    async fn handle_hw_display_changed(&mut self) -> bool {
        let mut capturer = self.stop_current_backend_for_transition().await;
        let (returned_cap, refreshed) = tokio::task::spawn_blocking(move || {
            let _ = capturer.recreate();
            let displays = capturer.list_displays().ok();
            (capturer, displays)
        })
        .await
        .expect("list_displays on HW DisplayChanged panicked");
        let mut capturer = returned_cap;

        if let Some(displays) = refreshed {
            if !displays.is_empty() {
                self.displays = displays;
                if !self.displays.iter().any(|d| d.id == self.display_id) {
                    self.display_id = self
                        .displays
                        .iter()
                        .find(|d| d.is_primary)
                        .or_else(|| self.displays.first())
                        .map(|d| d.id)
                        .unwrap_or(0);
                }
                // Propagate refreshed monitor bounds to live InputInjector BEFORE publishing replacement generation (`F-009`).
                self.sync_input_displays();
            }
        }

        if let Some((plan, accepted_profiles, supported_modes)) = self.select_hw_plan() {
            capturer = tokio::task::spawn_blocking(move || {
                capturer.release_capture_resources();
                capturer
            })
            .await
            .expect("release_capture_resources on HW DisplayChanged panicked");
            self.backend = MediaBackend::HwSecureDesktopPaused(Box::new(HwPausedState {
                idle_capturer: capturer,
                retry_backoff_ms: SECURE_DESKTOP_RETRY_INITIAL_MS,
                next_retry_at: Instant::now(),
            }));
            self.transition_to_hw(plan, accepted_profiles, supported_modes, true)
                .await
        } else {
            self.media_generation = self.media_generation.wrapping_add(1).max(1);
            let ok = self.start_tile_backend(capturer).await;
            self.emit_pipeline_state(Some(
                "display changed; restored Tile pipeline".to_string(),
            ));
            ok
        }
    }

    async fn shutdown_and_recover_capturer(mut self) -> Box<dyn ScreenCapturer> {
        let was_hw = matches!(
            self.backend,
            MediaBackend::Hw(_) | MediaBackend::HwSecureDesktopPaused(_)
        );
        let mut capturer = self.stop_current_backend_for_transition().await;
        if was_hw {
            let slot = Arc::new(std::sync::Mutex::new(Some(capturer)));
            let slot_bg = Arc::clone(&slot);
            let _ = tokio::task::spawn_blocking(move || {
                let taken = slot_bg
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(mut cap) = taken {
                    let _ = cap.recreate();
                    *slot_bg.lock().unwrap_or_else(|e| e.into_inner()) = Some(cap);
                }
            })
            .await;
            capturer = slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .expect("capturer must remain in recovery slot");
        }
        capturer
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_unified_media_controller(
    conn: PeerConnection,
    ctrl_sender: ControlSender,
    capturer: Box<dyn ScreenCapturer>,
    displays: Vec<DisplayInfo>,
    initial_display_id: u32,
    initial_target_fps: TargetFps,
    initial_quality: QualityMode,
    applied_quality_mode: Arc<Mutex<QualityMode>>,
    initial_resolution: ResolutionPreset,
    controller_max_texture_size: u32,
    supported_hw_codecs: Vec<VideoCodecKind>,
    hw_video_factory: Option<HwVideoFactory>,
    hw_candidate_timeout: Duration,
    input_state: Arc<Mutex<HostInputState>>,
    cursor_paused: Arc<AtomicBool>,
    media_cmd_tx: mpsc::UnboundedSender<MediaCmd>,
    mut media_cmd_rx: mpsc::UnboundedReceiver<MediaCmd>,
    cancel: CancellationToken,
) -> Box<dyn ScreenCapturer> {
    *applied_quality_mode
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = initial_quality;
    let mut ctrl = UnifiedMediaController {
        conn,
        ctrl_sender,
        cancel: cancel.clone(),
        media_cmd_tx,
        input_state,
        cursor_paused,
        supported_hw_codecs,
        hw_video_factory,
        hw_candidate_timeout,
        displays,
        display_id: initial_display_id,
        resolution_preset: initial_resolution,
        target_fps: initial_target_fps,
        quality_mode: initial_quality,
        applied_quality_mode,
        controller_max_texture_size,
        negotiated: None,
        media_generation: 1,
        active_pipeline: VideoPipelineKind::Tile,
        applied_fps: 60,
        coded_width: 0,
        coded_height: 0,
        capture_status: Arc::new(Mutex::new(CaptureStatus::Active)),
        idle_tile_encoder: None,
        backend: MediaBackend::Empty,
    };

    if !ctrl.start_tile_backend(capturer).await {
        return ctrl.shutdown_and_recover_capturer().await;
    }
    ctrl.emit_pipeline_state(None);

    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    enum InterruptedStream {
        Tile,
        Hw,
    }
    let mut pending_cmd: Option<(MediaCmd, InterruptedStream)> = None;

    'main: loop {
        if cancel.is_cancelled() {
            break;
        }

        if let Some((cmd, interrupted)) = pending_cmd.take() {
            let gen_before = ctrl.media_generation;
            if !ctrl.handle_cmd(cmd).await {
                break;
            }
            match interrupted {
                InterruptedStream::Hw => {
                    if matches!(
                        ctrl.backend,
                        MediaBackend::Hw(ref hw)
                            if ctrl.media_generation == gen_before || hw.stream.is_none()
                    ) && !ctrl.rollover_hw_generation(true).await
                    {
                        break;
                    }
                }
                InterruptedStream::Tile => {
                    if matches!(
                        ctrl.backend,
                        MediaBackend::Tile(ref tile)
                            if ctrl.media_generation == gen_before || tile.stream.is_none()
                    ) && !ctrl
                        .rollover_tile_generation(RolloverReason::RequestKeyframe)
                        .await
                    {
                        break;
                    }
                }
            }
            continue;
        }

        while let Ok(cmd) = media_cmd_rx.try_recv() {
            if !ctrl.handle_cmd(cmd).await {
                break 'main;
            }
        }

        if cancel.is_cancelled() {
            break;
        }

        match &mut ctrl.backend {
            MediaBackend::Tile(_) => {
                // 1) Check oldest unacked Tile frame stall deadline.
                let stall_reason = if let MediaBackend::Tile(tile) = &ctrl.backend {
                    tile.inflight.front().and_then(|oldest| {
                        (Instant::now() >= oldest.ack_deadline).then_some(if oldest.is_keyframe {
                            RolloverReason::KeyframeStall
                        } else {
                            RolloverReason::DeltaStall
                        })
                    })
                } else {
                    None
                };
                if let Some(reason) = stall_reason {
                    if !ctrl.rollover_tile_generation(reason).await {
                        break;
                    }
                    continue;
                }

                let interval_us = ctrl
                    .target_fps
                    .interval_us(ctrl.active_display_refresh_hz(), None);
                let inflight_limit =
                    effective_tile_inflight_limit(ctrl.conn.rtt_ms(), interval_us);

                let (has_credit, frame_to_encode, next_deadline, latest_slot) =
                    if let MediaBackend::Tile(tile) = &mut ctrl.backend {
                        let has_credit = tile.inflight.len() < inflight_limit;
                        let frame = if has_credit {
                            if let Some(fresh) = tile.latest_slot.take() {
                                tile.last_frame = Some(LatestFrame {
                                    frame: Arc::clone(&fresh.frame),
                                    capture_ms: fresh.capture_ms,
                                });
                                Some(fresh)
                            } else if tile.need_immediate_keyframe {
                                tile.last_frame.as_ref().map(|f| LatestFrame {
                                    frame: Arc::clone(&f.frame),
                                    capture_ms: f.capture_ms,
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let next_dl = tile
                            .inflight
                            .front()
                            .map(|f| tokio::time::Instant::from_std(f.ack_deadline));
                        (has_credit, frame, next_dl, Arc::clone(&tile.latest_slot))
                    } else {
                        unreachable!()
                    };

                if let Some(latest) = frame_to_encode {
                    let new_dims = (latest.frame.width, latest.frame.height);
                    let needs_dim_rollover = if let MediaBackend::Tile(tile) = &ctrl.backend {
                        tile.last_dims.is_some_and(|d| d != new_dims)
                            && !tile.need_immediate_keyframe
                    } else {
                        false
                    };
                    if needs_dim_rollover {
                        ctrl.coded_width = new_dims.0;
                        ctrl.coded_height = new_dims.1;
                        if !ctrl
                            .rollover_tile_generation(RolloverReason::ResolutionChange)
                            .await
                        {
                            break;
                        }
                    }

                    // Ensure VideoUni stream is open.
                    let needs_stream = matches!(&ctrl.backend, MediaBackend::Tile(t) if t.stream.is_none());
                    if needs_stream {
                        match ctrl.conn.open_typed_uni(StreamKind::VideoUni).await {
                            Ok(s) => {
                                if let MediaBackend::Tile(tile) = &mut ctrl.backend {
                                    tile.stream = Some(s);
                                }
                            }
                            Err(_) => break,
                        }
                    }

                    let (mut enc, now_ms) = if let MediaBackend::Tile(tile) = &mut ctrl.backend {
                        (
                            tile.encoder.take().expect("tile encoder present"),
                            tile.epoch.elapsed().as_millis() as u64,
                        )
                    } else {
                        unreachable!()
                    };
                    let frame_clone = latest.frame;
                    let capture_ms = latest.capture_ms;

                    let (returned_enc, enc_res) = tokio::task::spawn_blocking(move || {
                        let res = enc.encode_frame(
                            frame_clone.display_id,
                            frame_clone.width,
                            frame_clone.height,
                            &frame_clone.rgba,
                            now_ms,
                        );
                        (enc, res)
                    })
                    .await
                    .expect("tile encoder blocking task panicked");
                    if let MediaBackend::Tile(tile) = &mut ctrl.backend {
                        tile.encoder = Some(returned_enc);
                    }

                    match enc_res {
                        Ok(Some(mut packet)) => {
                            packet.capture_ms = capture_ms;
                            let Ok(wire_bytes) = encode_frame(&packet, MAX_VIDEO_FRAME_BYTES)
                            else {
                                continue;
                            };
                            let is_keyframe = packet.is_keyframe;
                            let generation = packet.generation;
                            let frame_seq = packet.frame_seq;
                            let dims = (packet.width, packet.height);

                            ctrl.conn.pacer().notify_interactive_activity();

                            let stream = match &mut ctrl.backend {
                                MediaBackend::Tile(tile) => tile.stream.take(),
                                _ => None,
                            };
                            let Some(stream) = stream else {
                                break;
                            };

                            let current_gen = ctrl.media_generation;
                            let can_upgrade_on_non_crisp = ctrl
                                .supported_hw_codecs
                                .contains(&VideoCodecKind::H264)
                                && ctrl.negotiated.as_ref().is_some_and(|n| {
                                    n.preferred_codec == Some(VideoCodecKind::H264)
                                        && !n.accepted_profiles.is_empty()
                                        && !n.supported_modes.is_empty()
                                });
                            let conn = ctrl.conn.clone();

                            let (returned_stream, outcome) = {
                                let MediaBackend::Tile(tile) = &mut ctrl.backend else {
                                    unreachable!()
                                };
                                write_frame_progress_aware(
                                    stream,
                                    &conn,
                                    &wire_bytes,
                                    is_keyframe,
                                    None,
                                    &mut media_cmd_rx,
                                    &cancel,
                                    |cmd| match cmd {
                                        MediaCmd::Ack {
                                            generation: ack_gen,
                                            frame_seq: ack_seq,
                                        } => {
                                            if ack_gen == current_gen {
                                                while let Some(front) = tile.inflight.front() {
                                                    if front.generation == ack_gen
                                                        && front.frame_seq <= ack_seq
                                                    {
                                                        tile.inflight.pop_front();
                                                    } else {
                                                        break;
                                                    }
                                                }
                                            }
                                            None
                                        }
                                        MediaCmd::SetQualityMode(mode)
                                            if mode == QualityMode::CrispText
                                                || !can_upgrade_on_non_crisp =>
                                        {
                                            ctrl.quality_mode = mode;
                                            *ctrl
                                                .applied_quality_mode
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner()) = mode;
                                            if let Some(enc) = tile.encoder.as_mut() {
                                                enc.set_mode(mode);
                                            }
                                            None
                                        }
                                        MediaCmd::RequestKeyframe { generation: rg }
                                            if rg != 0 && rg < current_gen =>
                                        {
                                            None
                                        }
                                        other => Some(other),
                                    },
                                )
                                .await
                            };

                            if let MediaBackend::Tile(tile) = &mut ctrl.backend {
                                tile.stream = returned_stream;
                            }

                            match outcome {
                                MediaWriteOutcome::Written => {
                                    let sent_at = Instant::now();
                                    let ack_deadline = if is_keyframe {
                                        let ack_ms = ((wire_bytes.len() as u64 * 1000)
                                            / KEYFRAME_MIN_RATE_BPS)
                                            .max(KEYFRAME_ACK_MIN_MS);
                                        sent_at + Duration::from_millis(ack_ms)
                                    } else {
                                        sent_at
                                            + delta_stall_budget(conn.rtt_ms(), wire_bytes.len())
                                    };
                                    if let MediaBackend::Tile(tile) = &mut ctrl.backend {
                                        tile.last_dims = Some(dims);
                                        tile.need_immediate_keyframe = false;
                                        tile.inflight.push_back(InflightFrame {
                                            generation,
                                            frame_seq,
                                            is_keyframe,
                                            ack_deadline,
                                        });
                                    }
                                    ctrl.coded_width = dims.0;
                                    ctrl.coded_height = dims.1;
                                }
                                MediaWriteOutcome::TimedOut => {
                                    let reason = if is_keyframe {
                                        RolloverReason::KeyframeStall
                                    } else {
                                        RolloverReason::DeltaStall
                                    };
                                    if !ctrl.rollover_tile_generation(reason).await {
                                        break;
                                    }
                                }
                                MediaWriteOutcome::PeerStoppedStream => {
                                    if !ctrl
                                        .rollover_tile_generation(RolloverReason::PeerStoppedStream)
                                        .await
                                    {
                                        break;
                                    }
                                }
                                MediaWriteOutcome::Interrupted(cmd) => {
                                    pending_cmd = Some((cmd, InterruptedStream::Tile));
                                }
                                MediaWriteOutcome::CancelledOrClosed => {
                                    break;
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            warn!(%err, "TileEncoder failed to encode frame");
                        }
                    }
                    continue;
                }

                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    maybe_cmd = media_cmd_rx.recv() => {
                        match maybe_cmd {
                            Some(cmd) => {
                                if !ctrl.handle_cmd(cmd).await {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    _ = latest_slot.notified(), if has_credit => {}
                    _ = async {
                        if let Some(dl) = next_deadline {
                            tokio::time::sleep_until(dl).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {}
                }
            }
            MediaBackend::Hw(_) => {
                // 1) Check 2.5s candidate-generation deadline BEFORE reading new frames.
                let candidate_timed_out = matches!(
                    &ctrl.backend,
                    MediaBackend::Hw(hw)
                        if hw.candidate_deadline.is_some_and(|dl| Instant::now() >= dl)
                );
                if candidate_timed_out {
                    warn!(
                        gen = ctrl.media_generation,
                        "HW candidate generation timed out waiting for first IDR VideoAck; falling back to Tile"
                    );
                    if !ctrl
                        .fallback_to_tile(Some("hw candidate decode timeout".to_string()))
                        .await
                    {
                        break;
                    }
                    continue;
                }

                // 2) ABR bitrate recovery (+10% every 3s without stalls) and steady-state stall detection.
                let interval_us = ctrl
                    .target_fps
                    .interval_us(ctrl.active_display_refresh_hz(), Some(ctrl.applied_fps));
                let rtt_ms = ctrl.conn.rtt_ms();
                let hw_limit = effective_hw_inflight_limit(rtt_ms, interval_us);
                let hw_max_age = hw_max_unacked_age(rtt_ms);
                let hw_stall_timeout = delta_stall_budget(rtt_ms, 0)
                    .max(Duration::from_millis(HW_STALL_MIN_MS));

                let (has_hw_credit, steady_stalled, next_wake_dl) =
                    if let MediaBackend::Hw(hw) = &mut ctrl.backend {
                        if hw.current_bitrate_bps < hw.target_bitrate_bps
                            && hw.last_abr_adjust.elapsed() >= HW_ABR_RECOVERY_INTERVAL
                        {
                            let recovered = ((u64::from(hw.current_bitrate_bps) * 11) / 10)
                                .min(u64::from(hw.target_bitrate_bps))
                                as u32;
                            hw.current_bitrate_bps = recovered;
                            hw.last_abr_adjust = Instant::now();
                            hw.worker.request_bitrate(recovered);
                        }

                        let oldest_sent = hw.inflight_seqs.values().copied().min();
                        let mut wake: Option<Instant> = hw.candidate_deadline;
                        if hw.current_bitrate_bps < hw.target_bitrate_bps {
                            let abr_dl = hw.last_abr_adjust + HW_ABR_RECOVERY_INTERVAL;
                            wake = Some(wake.map_or(abr_dl, |w| w.min(abr_dl)));
                        }

                        if let Some(oldest) = oldest_sent {
                            let age = oldest.elapsed();
                            let max_age = hw_max_age;
                            if age < max_age {
                                let age_dl = oldest + max_age;
                                wake = Some(wake.map_or(age_dl, |w| w.min(age_dl)));
                            }
                            let has_credit = hw.inflight_seqs.len() < hw_limit && age < max_age;
                            if hw.candidate_deadline.is_some() {
                                (has_credit, false, wake)
                            } else {
                                let stalled = age >= hw_stall_timeout;
                                let stall_dl = oldest + hw_stall_timeout;
                                wake = Some(wake.map_or(stall_dl, |w| w.min(stall_dl)));
                                (has_credit, stalled, wake)
                            }
                        } else {
                            (true, false, wake)
                        }
                    } else {
                        unreachable!()
                    };

                if steady_stalled {
                    if let MediaBackend::Hw(hw) = &mut ctrl.backend {
                        let reduced = ((u64::from(hw.current_bitrate_bps) * 3) / 4)
                            .max(u64::from(HW_ABR_MIN_BITRATE_BPS))
                            as u32;
                        hw.current_bitrate_bps = reduced;
                        hw.last_abr_adjust = Instant::now();
                        hw.worker.request_bitrate(reduced);
                    }
                    if !ctrl.rollover_hw_generation(true).await {
                        break;
                    }
                    continue;
                }

                let next_wake_tokio = next_wake_dl.map(tokio::time::Instant::from_std);
                enum HwLoopEvent {
                    Cancelled,
                    Cmd(Option<MediaCmd>),
                    Frame(Option<Result<HwEncodedFrame, HwVideoError>>),
                    Timer,
                }

                let ev = {
                    let MediaBackend::Hw(hw) = &mut ctrl.backend else {
                        unreachable!()
                    };
                    let poll_frames = has_hw_credit || hw.awaiting_rollover_idr;
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => HwLoopEvent::Cancelled,
                        maybe_cmd = media_cmd_rx.recv() => HwLoopEvent::Cmd(maybe_cmd),
                        maybe_frame = hw.worker.frame_rx.recv(), if poll_frames => {
                            HwLoopEvent::Frame(maybe_frame)
                        }
                        _ = async {
                            if let Some(dl) = next_wake_tokio {
                                tokio::time::sleep_until(dl).await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => HwLoopEvent::Timer,
                    }
                };

                match ev {
                    HwLoopEvent::Cancelled | HwLoopEvent::Cmd(None) => break,
                    HwLoopEvent::Cmd(Some(cmd)) => {
                        if !ctrl.handle_cmd(cmd).await {
                            break;
                        }
                    }
                    HwLoopEvent::Timer => {}
                    HwLoopEvent::Frame(None) => {
                        if !ctrl
                            .fallback_to_tile(Some("hw encoder worker exited".to_string()))
                            .await
                        {
                            break;
                        }
                    }
                    HwLoopEvent::Frame(Some(Err(HwVideoError::SecureDesktopPaused))) => {
                        let idle_capturer = ctrl.stop_current_backend_for_transition().await;
                        {
                            let mut st =
                                ctrl.capture_status.lock().unwrap_or_else(|e| e.into_inner());
                            if *st != CaptureStatus::SecureDesktopPaused {
                                *st = CaptureStatus::SecureDesktopPaused;
                                drop(st);
                                ctrl.cursor_paused.store(true, Ordering::SeqCst);
                                let _ = ctrl.ctrl_sender.send_nowait(
                                    ControlMessage::CaptureStatusChanged(
                                        CaptureStatus::SecureDesktopPaused,
                                    ),
                                );
                            }
                        }
                        ctrl.backend =
                            MediaBackend::HwSecureDesktopPaused(Box::new(HwPausedState {
                                idle_capturer,
                                retry_backoff_ms: SECURE_DESKTOP_RETRY_INITIAL_MS,
                                next_retry_at: Instant::now()
                                    + Duration::from_millis(SECURE_DESKTOP_RETRY_INITIAL_MS),
                            }));
                    }
                    HwLoopEvent::Frame(Some(Err(HwVideoError::DisplayChanged))) => {
                        if !ctrl.handle_hw_display_changed().await {
                            break;
                        }
                    }
                    HwLoopEvent::Frame(Some(Err(err))) => {
                        warn!(%err, "HW encoder session failed; falling back to Tile SLVF");
                        if !ctrl
                            .fallback_to_tile(Some(format!("hw encoder error: {err}")))
                            .await
                        {
                            break;
                        }
                    }
                    HwLoopEvent::Frame(Some(Ok(frame))) => {
                        {
                            let mut st =
                                ctrl.capture_status.lock().unwrap_or_else(|e| e.into_inner());
                            if *st != CaptureStatus::Active {
                                *st = CaptureStatus::Active;
                                drop(st);
                                ctrl.cursor_paused.store(false, Ordering::SeqCst);
                                let _ = ctrl.ctrl_sender.send_nowait(
                                    ControlMessage::CaptureStatusChanged(CaptureStatus::Active),
                                );
                            }
                        }

                        // Native discontinuity drop (`F-004`): roll generation explicitly before sending IDR.
                        if frame.discontinuity {
                            if frame.is_keyframe {
                                if !ctrl.rollover_hw_generation(false).await {
                                    break;
                                }
                            } else {
                                if !ctrl.rollover_hw_generation(true).await {
                                    break;
                                }
                                continue;
                            }
                        }

                        // Skip stale non-IDR frames while waiting for a requested rollover IDR.
                        let skip_non_idr = matches!(
                            &ctrl.backend,
                            MediaBackend::Hw(hw) if hw.awaiting_rollover_idr && !frame.is_keyframe
                        );
                        if skip_non_idr {
                            continue;
                        }

                        // Strict pre-transmit geometry, SPS & AVCC verification before sending over QUIC!
                        let validation_res = if let MediaBackend::Hw(hw) = &ctrl.backend {
                            validate_hw_frame_pre_transmit(
                                &frame,
                                ctrl.display_id,
                                ctrl.coded_width,
                                ctrl.coded_height,
                                ctrl.applied_fps,
                                &hw.accepted_profiles,
                                &hw.supported_modes,
                            )
                        } else {
                            Ok(())
                        };
                        if let Err(err) = validation_res {
                            warn!(%err, "pre-transmit HW SPS/AVCC validation failed; falling back to Tile");
                            if !ctrl
                                .fallback_to_tile(Some(format!(
                                    "hw encoder bitstream violation: {err}"
                                )))
                                .await
                            {
                                break;
                            }
                            continue;
                        }

                        let (frame_seq, stream, hard_deadline) =
                            if let MediaBackend::Hw(hw) = &mut ctrl.backend {
                                hw.awaiting_rollover_idr = false;
                                let seq = hw.next_frame_seq;
                                hw.next_frame_seq = hw.next_frame_seq.wrapping_add(1).max(1);
                                (seq, hw.stream.take(), hw.candidate_deadline)
                            } else {
                                unreachable!()
                            };

                        let stream = match stream {
                            Some(s) => s,
                            None => match ctrl.conn.open_typed_uni(StreamKind::HwVideoUni).await {
                                Ok(s) => s,
                                Err(_) => break,
                            },
                        };

                        let is_keyframe = frame.is_keyframe;
                        let packet = HwVideoPacket {
                            generation: ctrl.media_generation,
                            frame_seq,
                            display_id: frame.display_id,
                            codec: VideoCodecKind::H264,
                            width: frame.width,
                            height: frame.height,
                            pts_us: frame.pts_us,
                            is_keyframe,
                            capture_ms: frame.capture_ms,
                            encode_ms: frame.encode_ms,
                            codec_config: frame.codec_config,
                            data: frame.data,
                        };
                        let Ok(wire_bytes) = encode_frame(&packet, MAX_HW_VIDEO_WIRE_BYTES) else {
                            warn!("failed to serialize HwVideoPacket within MAX_HW_VIDEO_WIRE_BYTES; falling back to Tile");
                            if !ctrl
                                .fallback_to_tile(Some("hw packet exceeded wire limit".to_string()))
                                .await
                            {
                                break;
                            }
                            continue;
                        };

                        ctrl.conn.pacer().notify_interactive_activity();
                        let conn = ctrl.conn.clone();

                        let (returned_stream, outcome) = write_frame_progress_aware(
                            stream,
                            &conn,
                            &wire_bytes,
                            is_keyframe,
                            hard_deadline,
                            &mut media_cmd_rx,
                            &cancel,
                            |cmd| ctrl.try_apply_hw_cmd_inline(cmd),
                        )
                        .await;

                        if let MediaBackend::Hw(hw) = &mut ctrl.backend {
                            hw.stream = returned_stream;
                        }

                        match outcome {
                            MediaWriteOutcome::Written => {
                                if let MediaBackend::Hw(hw) = &mut ctrl.backend {
                                    hw.inflight_seqs.insert(frame_seq, Instant::now());
                                    if is_keyframe && !hw.sent_idr_for_gen {
                                        hw.sent_idr_for_gen = true;
                                        hw.candidate_idr_seq = Some(frame_seq);
                                    }
                                }
                            }
                            MediaWriteOutcome::TimedOut => {
                                let cand_expired = matches!(
                                    &ctrl.backend,
                                    MediaBackend::Hw(hw)
                                        if hw.candidate_deadline.is_some_and(|dl| Instant::now() >= dl)
                                );
                                if cand_expired {
                                    if !ctrl
                                        .fallback_to_tile(Some(
                                            "hw candidate decode timeout".to_string(),
                                        ))
                                        .await
                                    {
                                        break;
                                    }
                                } else {
                                    if let MediaBackend::Hw(hw) = &mut ctrl.backend {
                                        let reduced = ((u64::from(hw.current_bitrate_bps) * 3) / 4)
                                            .max(u64::from(HW_ABR_MIN_BITRATE_BPS))
                                            as u32;
                                        hw.current_bitrate_bps = reduced;
                                        hw.last_abr_adjust = Instant::now();
                                        hw.worker.request_bitrate(reduced);
                                    }
                                    if !ctrl.rollover_hw_generation(true).await {
                                        break;
                                    }
                                }
                            }
                            MediaWriteOutcome::PeerStoppedStream => {
                                let cand_expired = matches!(
                                    &ctrl.backend,
                                    MediaBackend::Hw(hw)
                                        if hw.candidate_deadline.is_some_and(|dl| Instant::now() >= dl)
                                );
                                if cand_expired {
                                    if !ctrl
                                        .fallback_to_tile(Some(
                                            "hw candidate decode timeout".to_string(),
                                        ))
                                        .await
                                    {
                                        break;
                                    }
                                } else if !ctrl.rollover_hw_generation(true).await {
                                    break;
                                }
                            }
                            MediaWriteOutcome::Interrupted(cmd) => {
                                pending_cmd = Some((cmd, InterruptedStream::Hw));
                            }
                            MediaWriteOutcome::CancelledOrClosed => {
                                break;
                            }
                        }
                    }
                }
            }
            MediaBackend::HwSecureDesktopPaused(_) => {
                let retry_at = match &ctrl.backend {
                    MediaBackend::HwSecureDesktopPaused(p) => p.next_retry_at,
                    _ => unreachable!(),
                };
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    maybe_cmd = media_cmd_rx.recv() => {
                        match maybe_cmd {
                            Some(cmd) => {
                                if !ctrl.handle_cmd(cmd).await {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(retry_at)) => {
                        if let Some((plan, accepted_profiles, supported_modes)) = ctrl.select_hw_plan() {
                            let prev_backoff = match &ctrl.backend {
                                MediaBackend::HwSecureDesktopPaused(p) => p.retry_backoff_ms,
                                _ => SECURE_DESKTOP_RETRY_INITIAL_MS,
                            };
                            let next_backoff = (prev_backoff * 2).min(SECURE_DESKTOP_RETRY_MAX_MS);
                            if !ctrl.transition_to_hw(plan, accepted_profiles, supported_modes, true).await {
                                break;
                            }
                            if let MediaBackend::HwSecureDesktopPaused(p) = &mut ctrl.backend {
                                p.retry_backoff_ms = next_backoff;
                                p.next_retry_at = Instant::now() + Duration::from_millis(next_backoff);
                            }
                        } else if !ctrl
                            .fallback_to_tile(Some("hw unavailable after secure desktop pause".to_string()))
                            .await
                        {
                            break;
                        }
                    }
                }
            }
            MediaBackend::Empty => break,
        }
    }

    ctrl.shutdown_and_recover_capturer().await
}
