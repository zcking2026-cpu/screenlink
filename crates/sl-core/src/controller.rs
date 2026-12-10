use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use sl_capture::{
    mode_fits_caps, parse_avcc_sps_info, profile_matches_accepted, validate_avcc_payload,
};
use sl_clipboard::{ClipboardBackend, ClipboardSyncEngine};
use sl_codec::{ApplyOutcome, ClientFramebuffer};
use sl_identity::{HostIdentityVerdict, HostSelection, KnownHostRecord, KnownHostStore};
use sl_protocol::{
    encode_frame, encode_slhv_packet, read_framed_async, write_framed_async, AuthDecision,
    AuthHello, AvcProfileSpec, CaptureStatus, ClipboardPacket, ControlMessage, DeviceId, DirEntry,
    DisplayInfo, DownloadKind, FileOffer, FileRejectReason, HostCapabilities, HostInfo,
    HwVideoModeCap, HwVideoPacket, MouseButton, OsKind, PhysicalKeyCode, PointerDatagram,
    ProtocolError, QualityMode, ResolutionPreset, SessionCloseReason, SessionTelemetry, ShortcutId,
    StreamKind, TargetFps, TransferDirection, VideoCodecKind, VideoFramePacket, VideoPipelineKind,
    WsClientPacket, DEFAULT_QUIC_PORT, MAX_CLIPBOARD_IMAGE_BYTES, MAX_CODEC_CONFIG_BYTES,
    MAX_CONTROL_FRAME_BYTES, MAX_HW_VIDEO_PAYLOAD_BYTES, MAX_HW_VIDEO_WIRE_BYTES,
    MAX_VIDEO_FRAME_BYTES, PROTOCOL_VERSION, SLHV_FLAG_GENERATION_CHANGED, SLHV_FLAG_KEYFRAME,
};
use sl_transfer::{
    is_host_initiated_id, read_file_offer, reject_file_offer, AllowedRootsPolicy, BatchTracker,
    CancellationToken, PendingDownloadRegistry, TransferEngine,
    TransferItemState as RawTransferItemState, TransferSlotCoordinator,
    DEFAULT_MAX_CONCURRENT_FILE_STREAMS,
};
use sl_transport::{quinn, PeerConnection, QuicTransport, TransportError};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::clock::Clock;
use crate::events::{
    emit_core_event, BatchSummary, ControllerSessionState, CoreEvent, CursorShapeEvent,
    HostConfirmAction, HostIdentityPrompt, HostIdentityPromptKind, KnownHostInfo,
    TransferItemState, TransferProgressEvent,
};
use crate::CoreError;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(70);
const LIST_DIR_TIMEOUT: Duration = Duration::from_secs(10);
const PING_TIMEOUT: Duration = Duration::from_secs(5);
const TELEMETRY_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);
const HEARTBEAT_PING_TIMEOUT: Duration = Duration::from_millis(450);
const BATCH_READY_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CURSOR_BYTES: usize = 256 * 256 * 4;
const STREAM_ERR_REJECTED: u32 = 0x11;
pub const MAX_HW_QUEUE_PACKETS: usize = 12;
pub const MAX_HW_QUEUE_BYTES: usize = 12 * 1024 * 1024;
pub const MAX_HW_QUEUE_AGE: Duration = Duration::from_millis(250);
const PENDING_MEDIA_ORDER_TIMEOUT: Duration = Duration::from_millis(500);
const KEYFRAME_REQUEST_THROTTLE: Duration = Duration::from_millis(250);
const MAX_GENERATION_META_ENTRIES: usize = 16;

/// Optional controller video defaults applied automatically upon session activation.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ControllerInitialVideoPrefs {
    pub target_fps: TargetFps,
    pub quality_mode: QualityMode,
    pub resolution_preset: ResolutionPreset,
}

/// Configuration and injected clipboard backend for [`ControllerSession::connect_with_backends`].
pub struct ControllerConfig {
    pub display_name: String,
    pub os_kind: OsKind,
    pub max_texture_size: u32,
    pub clipboard_enabled: bool,
    pub clipboard: Box<dyn ClipboardBackend>,
    pub clipboard_poll_interval: Duration,
}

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
            .map_err(|_| CoreError::InvalidState("controller control stream closed".into()))
    }

    async fn send_and_flush(&self, msg: ControlMessage) -> Result<(), CoreError> {
        let (done_tx, done_rx) = oneshot::channel();
        self.tx
            .send(ControlWriteReq {
                msg,
                finish_and_wait_ack: false,
                done: Some(done_tx),
            })
            .map_err(|_| CoreError::InvalidState("controller control stream closed".into()))?;
        done_rx
            .await
            .map_err(|_| CoreError::InvalidState("controller control writer dropped".into()))?
    }

    async fn send_final_and_wait_ack(&self, msg: ControlMessage) -> Result<(), CoreError> {
        let (done_tx, done_rx) = oneshot::channel();
        self.tx
            .send(ControlWriteReq {
                msg,
                finish_and_wait_ack: true,
                done: Some(done_tx),
            })
            .map_err(|_| CoreError::InvalidState("controller control stream closed".into()))?;
        done_rx
            .await
            .map_err(|_| CoreError::InvalidState("controller control writer dropped".into()))?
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

struct PendingIdentityState {
    verdict: HostIdentityVerdict,
    prompt: HostIdentityPrompt,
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

type PingWaiterMap = Arc<Mutex<HashMap<u64, (Instant, oneshot::Sender<Duration>)>>>;
type ListDirWaiterMap =
    Arc<Mutex<HashMap<u64, oneshot::Sender<Result<(String, Vec<DirEntry>), String>>>>>;
type BatchWaiterMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<(), String>>>>>;

struct ActiveChannels {
    ctrl_sender: ControlSender,
    slot_coordinator: TransferSlotCoordinator,
    pending_downloads: Arc<Mutex<PendingDownloadRegistry>>,
    batch_tracker: BatchTracker,
    ping_waiters: PingWaiterMap,
    list_dir_waiters: ListDirWaiterMap,
    outgoing_batch_waiters: BatchWaiterMap,
    outgoing_batch_cancels: Arc<Mutex<HashMap<u64, CancellationToken>>>,
    progress_tx: mpsc::Sender<sl_transfer::TransferProgressEvent>,
    tasks: Vec<JoinHandle<()>>,
}

struct SessionMetadata {
    state: ControllerSessionState,
    host_info: Option<HostInfo>,
    capabilities: Option<HostCapabilities>,
    displays: Vec<DisplayInfo>,
    capture_status: CaptureStatus,
    telemetry: SessionTelemetry,
    fps_window_start: Instant,
    fps_window_frames: u32,
    last_telemetry_emit: Option<Instant>,
}

#[derive(Clone, Debug)]
struct GenerationMeta {
    active: VideoPipelineKind,
    #[allow(dead_code)]
    codec: Option<VideoCodecKind>,
    applied_fps: u16,
    coded_width: u16,
    coded_height: u16,
    display_id: u32,
}

#[derive(Clone, Debug)]
struct PendingPipelineCandidate {
    generation: u32,
    meta: GenerationMeta,
    #[allow(dead_code)]
    registered_at: Instant,
}

struct QueuedHwFrame {
    packet: HwVideoPacket,
    enqueued_at: Instant,
    approx_bytes: usize,
}

struct MediaPipelineState {
    committed_gen: u32,
    active_pipeline: VideoPipelineKind,
    applied_fps: u16,
    active_display_id: u32,
    pending_candidate: Option<PendingPipelineCandidate>,
    candidate_first_idr_seq: Option<u64>,
    negotiated_profiles: Vec<AvcProfileSpec>,
    negotiated_modes: Vec<HwVideoModeCap>,
    generation_metadata: HashMap<u32, GenerationMeta>,
    hw_queue: VecDeque<QueuedHwFrame>,
    hw_queue_bytes: usize,
    dequeued_hw_frames: HashSet<(u32, u64)>,
    last_emitted_hw_gen: u32,
    min_accepted_hw_gen: u32,
    last_keyframe_req_at: Option<Instant>,
    pending_rollover_gen: Option<u32>,
    owner_stream_id: Option<u64>,
    next_early_waiter_id: u64,
}

impl MediaPipelineState {
    fn new() -> Self {
        Self {
            committed_gen: 0,
            active_pipeline: VideoPipelineKind::Tile,
            applied_fps: 60,
            active_display_id: 0,
            pending_candidate: None,
            candidate_first_idr_seq: None,
            negotiated_profiles: Vec::new(),
            negotiated_modes: Vec::new(),
            generation_metadata: HashMap::new(),
            hw_queue: VecDeque::new(),
            hw_queue_bytes: 0,
            dequeued_hw_frames: HashSet::new(),
            last_emitted_hw_gen: 0,
            min_accepted_hw_gen: 0,
            last_keyframe_req_at: None,
            pending_rollover_gen: None,
            owner_stream_id: None,
            next_early_waiter_id: 1,
        }
    }

    fn record_generation_meta(&mut self, generation: u32, meta: GenerationMeta) {
        self.generation_metadata.insert(generation, meta);
        while self.generation_metadata.len() > MAX_GENERATION_META_ENTRIES {
            let candidate_gen = self.pending_candidate.as_ref().map(|c| c.generation);
            let oldest = self
                .generation_metadata
                .keys()
                .copied()
                .filter(|&g| g != self.committed_gen && Some(g) != candidate_gen)
                .min();
            if let Some(oldest_gen) = oldest {
                self.generation_metadata.remove(&oldest_gen);
            } else {
                break;
            }
        }
    }

    fn flush_hw_queue(&mut self) {
        self.hw_queue.clear();
        self.hw_queue_bytes = 0;
    }

    fn should_send_throttled_keyframe_req(&mut self) -> bool {
        let now = Instant::now();
        if self
            .last_keyframe_req_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= KEYFRAME_REQUEST_THROTTLE)
        {
            self.last_keyframe_req_at = Some(now);
            true
        } else {
            false
        }
    }

    fn schedule_hw_rollover_request(&mut self, generation: u32) -> Option<u32> {
        let target_gen = self
            .pending_rollover_gen
            .map_or(generation, |prev| prev.max(generation));
        if self.should_send_throttled_keyframe_req() {
            self.pending_rollover_gen = None;
            Some(target_gen)
        } else {
            self.pending_rollover_gen = Some(target_gen);
            None
        }
    }
}

/// Active or pending-confirmation Controller session communicating over QUIC mTLS.
pub struct ControllerSession {
    session_id: String,
    remote_addr: SocketAddr,
    selection: HostSelection,
    conn: PeerConnection,
    known_hosts: Arc<Mutex<KnownHostStore>>,
    clock: Arc<dyn Clock>,
    display_name: String,
    os_kind: OsKind,
    max_texture_size: u32,
    initial_video_prefs: Option<ControllerInitialVideoPrefs>,
    clipboard_enabled: Arc<AtomicBool>,
    clipboard_poll_interval: Duration,
    clipboard_backend: Mutex<Option<Box<dyn ClipboardBackend>>>,
    event_tx: mpsc::Sender<CoreEvent>,
    session_cancel: CancellationToken,
    confirm_lock: tokio::sync::Mutex<()>,
    pending_identity: Mutex<Option<PendingIdentityState>>,
    meta: Mutex<SessionMetadata>,
    active: Mutex<Option<ActiveChannels>>,
    framebuffer: Arc<Mutex<ClientFramebuffer>>,
    framebuffer_notify: Arc<Notify>,
    media_pipeline: Arc<Mutex<MediaPipelineState>>,
    pipeline_state_notify: Arc<Notify>,
    hw_maintenance_notify: Arc<Notify>,
    active_video_generation: Arc<AtomicU32>,
    last_frame_seq: Arc<AtomicU64>,
    video_ack_paused: Arc<AtomicBool>,
    next_ping_seq: AtomicU64,
    next_request_id: AtomicU64,
    next_transfer_id: Arc<AtomicU64>,
    next_batch_id: AtomicU64,
}

impl ControllerSession {
    /// Connect to a remote Host over QUIC mTLS and perform unified Host identity verification
    /// BEFORE opening any feature channels or mutating `known_hosts.json`.
    #[allow(clippy::too_many_arguments)]
    pub async fn connect_with_backends(
        session_id: String,
        transport: QuicTransport,
        selection: HostSelection,
        known_hosts: Arc<Mutex<KnownHostStore>>,
        clock: Arc<dyn Clock>,
        config: ControllerConfig,
        event_tx: mpsc::Sender<CoreEvent>,
    ) -> Result<Arc<Self>, CoreError> {
        Self::connect_with_backends_registered(
            session_id,
            transport,
            selection,
            known_hosts,
            clock,
            config,
            event_tx,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn connect_with_backends_registered(
        session_id: String,
        transport: QuicTransport,
        mut selection: HostSelection,
        known_hosts: Arc<Mutex<KnownHostStore>>,
        clock: Arc<dyn Clock>,
        config: ControllerConfig,
        event_tx: mpsc::Sender<CoreEvent>,
        on_created: Option<Box<dyn FnOnce(Arc<Self>) + Send>>,
        initial_video_prefs: Option<ControllerInitialVideoPrefs>,
    ) -> Result<Arc<Self>, CoreError> {
        let remote_addr = parse_target_addr(&selection.addr)?;
        selection.addr = remote_addr.to_string();

        let conn = transport.connect(remote_addr).await?;
        let actual_host_id = conn.peer_device_id().clone();
        if actual_host_id == *transport.local_device_id() {
            conn.close(0, b"self connection not allowed");
            return Err(CoreError::SelfConnectionNotAllowed);
        }

        let verdict = {
            let store = known_hosts.lock().unwrap_or_else(|e| e.into_inner());
            store.verify_host(&selection, &actual_host_id)
        };

        let initial_state = match &verdict {
            HostIdentityVerdict::KnownMatch(_) => ControllerSessionState::Connecting,
            _ => ControllerSessionState::PendingHostIdentityConfirmation,
        };

        let pending = match &verdict {
            HostIdentityVerdict::KnownMatch(_) => None,
            other => {
                let prompt = build_identity_prompt(&session_id, &selection.addr, other);
                Some(PendingIdentityState {
                    verdict: other.clone(),
                    prompt,
                })
            }
        };

        let session = Arc::new(Self {
            session_id: session_id.clone(),
            remote_addr,
            selection,
            conn,
            known_hosts,
            clock,
            display_name: config.display_name,
            os_kind: config.os_kind,
            max_texture_size: config.max_texture_size.max(2048),
            initial_video_prefs,
            clipboard_enabled: Arc::new(AtomicBool::new(config.clipboard_enabled)),
            clipboard_poll_interval: config.clipboard_poll_interval,
            clipboard_backend: Mutex::new(Some(config.clipboard)),
            event_tx: event_tx.clone(),
            session_cancel: CancellationToken::new(),
            confirm_lock: tokio::sync::Mutex::new(()),
            pending_identity: Mutex::new(pending),
            meta: Mutex::new(SessionMetadata {
                state: initial_state,
                host_info: None,
                capabilities: None,
                displays: Vec::new(),
                capture_status: CaptureStatus::Active,
                telemetry: SessionTelemetry::default(),
                fps_window_start: Instant::now(),
                fps_window_frames: 0,
                last_telemetry_emit: None,
            }),
            active: Mutex::new(None),
            framebuffer: Arc::new(Mutex::new(ClientFramebuffer::new())),
            framebuffer_notify: Arc::new(Notify::new()),
            media_pipeline: Arc::new(Mutex::new(MediaPipelineState::new())),
            pipeline_state_notify: Arc::new(Notify::new()),
            hw_maintenance_notify: Arc::new(Notify::new()),
            active_video_generation: Arc::new(AtomicU32::new(0)),
            last_frame_seq: Arc::new(AtomicU64::new(0)),
            video_ack_paused: Arc::new(AtomicBool::new(false)),
            next_ping_seq: AtomicU64::new(1),
            next_request_id: AtomicU64::new(1),
            next_transfer_id: Arc::new(AtomicU64::new(1)),
            next_batch_id: AtomicU64::new(1),
        });

        // Register the session in CoreRuntime BEFORE emitting any lifecycle CoreEvents so
        // immediate event listeners calling `get_controller_session(&session_id)` never race.
        if let Some(register) = on_created {
            register(Arc::clone(&session));
        }

        match verdict {
            HostIdentityVerdict::KnownMatch(existing) => {
                session
                    .complete_handshake_and_activate(PinUpdateMode::UpdateKnown(
                        existing.first_seen_at_unix,
                    ))
                    .await?;
            }
            _ => {
                if let Some(prompt) = session.pending_identity_prompt() {
                    emit_core_event(
                        &event_tx,
                        CoreEvent::HostIdentityConfirmationRequired(Box::new(prompt)),
                    );
                }
            }
        }

        Ok(session)
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn peer_device_id(&self) -> &DeviceId {
        self.conn.peer_device_id()
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    pub fn state(&self) -> ControllerSessionState {
        self.meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .clone()
    }

    pub fn is_closed(&self) -> bool {
        matches!(
            self.state(),
            ControllerSessionState::Closed(_) | ControllerSessionState::Rejected(_)
        )
    }

    pub async fn closed(&self) {
        self.conn.closed().await;
    }

    pub fn pending_identity_prompt(&self) -> Option<HostIdentityPrompt> {
        self.pending_identity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|p| p.prompt.clone())
    }

    pub fn host_info(&self) -> Option<HostInfo> {
        self.meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .host_info
            .clone()
    }

    pub fn capabilities(&self) -> Option<HostCapabilities> {
        self.meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capabilities
            .clone()
    }

    pub fn displays(&self) -> Vec<DisplayInfo> {
        self.meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .displays
            .clone()
    }

    pub fn capture_status(&self) -> CaptureStatus {
        self.meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capture_status
    }

    pub fn telemetry(&self) -> SessionTelemetry {
        self.meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .telemetry
    }

    /// Resolve a `PendingHostIdentityConfirmation` pause (`ConfirmFirstUse`, `RePairAndReplace`, or `Reject`).
    pub async fn confirm_host_identity(
        self: &Arc<Self>,
        action: HostConfirmAction,
    ) -> Result<(), CoreError> {
        let _guard = self.confirm_lock.lock().await;

        if self.is_closed() {
            return Err(CoreError::InvalidState(
                "session is already closed".into(),
            ));
        }

        let verdict = {
            let pending = self
                .pending_identity
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(st) = pending.as_ref() else {
                return Err(CoreError::InvalidState(
                    "session is not awaiting host identity confirmation".into(),
                ));
            };
            st.verdict.clone()
        };

        match action {
            HostConfirmAction::Reject => {
                self.pending_identity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                self.session_cancel.cancel();
                self.conn.close(0, b"host identity rejected by user");
                self.set_closed_state(SessionCloseReason::UserDisconnected);
                Ok(())
            }
            HostConfirmAction::ConfirmFirstUse => {
                if !matches!(verdict, HostIdentityVerdict::FirstUse { .. }) {
                    return Err(CoreError::InvalidState(
                        "ConfirmFirstUse is only valid for FirstUse; KeyMismatch/AmbiguousPin/EndpointConflict require RePairAndReplace or Reject".into(),
                    ));
                }
                self.pending_identity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                self.complete_handshake_and_activate(PinUpdateMode::RecordFirstUse)
                    .await
            }
            HostConfirmAction::RePairAndReplace => {
                self.pending_identity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                self.complete_handshake_and_activate(PinUpdateMode::RePairAndReplace(Box::new(
                    verdict,
                )))
                .await
            }
        }
    }

    async fn complete_handshake_and_activate(
        self: &Arc<Self>,
        pin_mode: PinUpdateMode,
    ) -> Result<(), CoreError> {
        {
            let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(
                m.state,
                ControllerSessionState::Closed(_) | ControllerSessionState::Rejected(_)
            ) {
                return Err(CoreError::InvalidState("session is already closed".into()));
            }
            m.state = ControllerSessionState::Connecting;
        }

        let fail_close = |err: CoreError, close_reason: SessionCloseReason| -> CoreError {
            self.session_cancel.cancel();
            self.conn.close(0, b"handshake failed");
            self.set_closed_state(close_reason);
            err
        };

        let (ctrl_send, mut ctrl_recv) = match self.conn.open_typed_bi(StreamKind::Control).await {
            Ok(pair) => pair,
            Err(err) => {
                let reason = SessionCloseReason::InternalError(err.to_string());
                return Err(fail_close(err.into(), reason));
            }
        };
        let (ctrl_sender, ctrl_writer_task) = spawn_control_writer(ctrl_send, self.conn.clone());

        let hello = ControlMessage::AuthHello(AuthHello {
            protocol_version: PROTOCOL_VERSION,
            display_name: self.display_name.clone(),
            os_kind: self.os_kind,
            max_texture_size: self.max_texture_size,
            requested_clipboard: self.clipboard_enabled.load(Ordering::SeqCst),
        });
        if let Err(err) = ctrl_sender.send_and_flush(hello).await {
            ctrl_writer_task.abort();
            let reason = SessionCloseReason::InternalError(err.to_string());
            return Err(fail_close(err, reason));
        }

        let decision_res: Result<AuthDecision, (CoreError, SessionCloseReason)> =
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
                loop {
                    let msg: ControlMessage =
                        read_framed_async(&mut ctrl_recv, MAX_CONTROL_FRAME_BYTES)
                            .await
                            .map_err(|e| {
                                let ce: CoreError = e.into();
                                let r = SessionCloseReason::InternalError(ce.to_string());
                                (ce, r)
                            })?;
                    match msg {
                        ControlMessage::AuthDecision(dec) => return Ok(dec),
                        ControlMessage::Ping { seq, sent_unix_ms } => {
                            let _ = ctrl_sender.send_nowait(ControlMessage::Pong {
                                seq,
                                echoed_unix_ms: sent_unix_ms,
                            });
                        }
                        ControlMessage::SessionClose { reason } => {
                            return Err((
                                CoreError::InvalidState(format!(
                                    "host closed during handshake: {reason:?}"
                                )),
                                reason,
                            ));
                        }
                        _ => {}
                    }
                }
            })
            .await
            {
                Ok(inner) => inner,
                Err(_) => Err((
                    CoreError::InvalidState("handshake timed out".into()),
                    SessionCloseReason::InternalError("handshake timed out".into()),
                )),
            };

        let decision = match decision_res {
            Ok(d) => d,
            Err((err, reason)) => {
                ctrl_writer_task.abort();
                return Err(fail_close(err, reason));
            }
        };

        let (trusted, host_info, capabilities, displays) = match decision {
            AuthDecision::Accepted {
                trusted,
                host_info,
                capabilities,
                displays,
            } => (trusted, host_info, capabilities, displays),
            AuthDecision::Rejected { reason } => {
                self.session_cancel.cancel();
                ctrl_writer_task.abort();
                self.conn.close(2, b"rejected by host");
                {
                    let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                    m.state = ControllerSessionState::Rejected(reason);
                }
                emit_core_event(
                    &self.event_tx,
                    CoreEvent::ControllerSessionRejected {
                        session_id: self.session_id.clone(),
                        reason,
                    },
                );
                return Err(CoreError::InvalidState(format!(
                    "connection rejected by host: {reason:?}"
                )));
            }
        };

        // Persist known_hosts pin ONLY after Host explicitly accepted the authenticated connection!
        let now_unix = self.clock.now_unix_secs();
        let actual_id = self.conn.peer_device_id().clone();
        let first_seen = match &pin_mode {
            PinUpdateMode::UpdateKnown(ts) => *ts,
            _ => now_unix,
        };
        let new_record = KnownHostRecord {
            host_device_id: actual_id,
            display_name: host_info.display_name.clone(),
            last_ip: self.remote_addr.ip().to_string(),
            quic_port: self.remote_addr.port(),
            first_seen_at_unix: first_seen,
            last_connected_at_unix: now_unix,
        };
        let persist_res: Result<(), CoreError> = {
            let mut store = self.known_hosts.lock().unwrap_or_else(|e| e.into_inner());
            match pin_mode {
                PinUpdateMode::UpdateKnown(_) | PinUpdateMode::RecordFirstUse => {
                    store.record_or_update(new_record).map_err(CoreError::from)
                }
                PinUpdateMode::RePairAndReplace(verdict) => {
                    apply_repair_pin(&mut store, &self.selection, &verdict, new_record)
                }
            }
        };
        if let Err(err) = persist_res {
            ctrl_writer_task.abort();
            let reason = SessionCloseReason::InternalError(err.to_string());
            return Err(fail_close(err, reason));
        }

        // Initialize transfer coordinators and registries
        let pending_downloads = Arc::new(Mutex::new(PendingDownloadRegistry::new()));
        let batch_tracker = BatchTracker::with_registry(Arc::clone(&pending_downloads));
        let (slot_ctrl_tx, mut slot_ctrl_rx) = mpsc::unbounded_channel();
        let slot_coordinator = TransferSlotCoordinator::new_requester(
            DEFAULT_MAX_CONCURRENT_FILE_STREAMS,
            slot_ctrl_tx,
        );
        let (progress_tx, mut progress_rx) = mpsc::channel(128);

        let ping_waiters = Arc::new(Mutex::new(HashMap::new()));
        let list_dir_waiters = Arc::new(Mutex::new(HashMap::new()));
        let outgoing_batch_waiters = Arc::new(Mutex::new(HashMap::new()));
        let outgoing_batch_cancels = Arc::new(Mutex::new(HashMap::new()));

        let mut tasks = vec![ctrl_writer_task];

        // Forward requester TransferSlotCoordinator messages -> ControlSender
        tasks.push(tokio::spawn({
            let ctrl_sender = ctrl_sender.clone();
            let cancel = self.session_cancel.clone();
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
        }));

        // Forward file transfer progress -> CoreEvent
        tasks.push(tokio::spawn({
            let event_tx = self.event_tx.clone();
            let session_id = self.session_id.clone();
            let cancel = self.session_cancel.clone();
            async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        ev = progress_rx.recv() => {
                            let Some(ev) = ev else { break; };
                            emit_core_event(
                                &event_tx,
                                CoreEvent::TransferProgress(
                                    TransferProgressEvent::from_transfer(Some(session_id.clone()), ev),
                                ),
                            );
                        }
                    }
                }
            }
        }));

        // Open Controller-initiated StreamKind::Clipboard bi-stream (cardinality 1)
        if let Ok((clip_send, clip_recv)) = self.conn.open_typed_bi(StreamKind::Clipboard).await {
            if let Some(backend) = self
                .clipboard_backend
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let (clip_r, clip_w) = spawn_controller_clipboard_tasks(
                    clip_send,
                    clip_recv,
                    backend,
                    Arc::clone(&self.clipboard_enabled),
                    self.clipboard_poll_interval,
                    self.session_cancel.clone(),
                );
                tasks.push(clip_r);
                tasks.push(clip_w);
            }
        }

        // Guard against concurrent `close()` racing with `complete_handshake_and_activate()`:
        // check cancellation / closed state and atomically transition to Active + store ActiveChannels
        // before spawning the accept & control reader loops.
        {
            let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            let mut active_guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if self.session_cancel.is_cancelled()
                || matches!(
                    m.state,
                    ControllerSessionState::Closed(_) | ControllerSessionState::Rejected(_)
                )
            {
                drop(active_guard);
                drop(m);
                slot_coordinator.close();
                for t in tasks {
                    t.abort();
                }
                return Err(CoreError::InvalidState(
                    "session closed during activation".into(),
                ));
            }
            m.state = ControllerSessionState::Active;
            m.host_info = Some(host_info.clone());
            m.capabilities = Some(capabilities.clone());
            m.displays = displays.clone();
            if let Some(primary_id) = displays
                .iter()
                .find(|d| d.is_primary)
                .or_else(|| displays.first())
                .map(|d| d.id)
            {
                let mut mp = self
                    .media_pipeline
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if mp.committed_gen == 0 {
                    mp.active_display_id = primary_id;
                }
            }
            *active_guard = Some(ActiveChannels {
                ctrl_sender: ctrl_sender.clone(),
                slot_coordinator: slot_coordinator.clone(),
                pending_downloads: Arc::clone(&pending_downloads),
                batch_tracker: batch_tracker.clone(),
                ping_waiters: Arc::clone(&ping_waiters),
                list_dir_waiters: Arc::clone(&list_dir_waiters),
                outgoing_batch_waiters: Arc::clone(&outgoing_batch_waiters),
                outgoing_batch_cancels: Arc::clone(&outgoing_batch_cancels),
                progress_tx: progress_tx.clone(),
                tasks: Vec::new(),
            });
        }

        // Spawn SINGLE incoming Control reader loop
        tasks.push(tokio::spawn(run_controller_control_reader(
            Arc::clone(self),
            ctrl_recv,
            ctrl_sender.clone(),
            slot_coordinator.clone(),
            Arc::clone(&pending_downloads),
            batch_tracker.clone(),
            ping_waiters,
            list_dir_waiters,
            outgoing_batch_waiters,
            outgoing_batch_cancels,
        )));

        // Spawn SINGLE incoming bi-stream dispatcher (StreamKind::FileTransfer downloads)
        tasks.push(tokio::spawn(run_controller_bi_dispatcher(
            Arc::clone(self),
            slot_coordinator,
            pending_downloads,
            batch_tracker,
            progress_tx,
        )));

        // Spawn SINGLE incoming uni-stream dispatcher (StreamKind::VideoUni streams)
        tasks.push(tokio::spawn(run_controller_uni_dispatcher(
            Arc::clone(self),
            ctrl_sender.clone(),
        )));

        // Spawn background HwVideoQueue 200ms expiry & deferred throttled rollover flush worker.
        tasks.push(tokio::spawn(run_controller_hw_queue_maintenance(
            Arc::clone(self),
            ctrl_sender.clone(),
        )));

        // Spawn lightweight 500ms Ping/Pong heartbeat & non-starving TelemetryUpdated emitter
        // (only once Active so pending-approval / identity-confirmation sessions stay untouched).
        tasks.push(tokio::spawn(run_controller_telemetry_heartbeat(Arc::clone(
            self,
        ))));

        // Attach background task handles to ActiveChannels (or abort immediately if close() raced).
        {
            let mut active_guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if self.session_cancel.is_cancelled() {
                let removed = active_guard.take();
                drop(active_guard);
                if let Some(active) = removed {
                    active.slot_coordinator.close();
                    for t in active.tasks {
                        t.abort();
                    }
                }
                for t in tasks {
                    t.abort();
                }
                return Err(CoreError::InvalidState(
                    "session closed during activation".into(),
                ));
            }
            if let Some(active) = active_guard.as_mut() {
                active.tasks.extend(tasks);
            } else {
                drop(active_guard);
                for t in tasks {
                    t.abort();
                }
                return Err(CoreError::InvalidState(
                    "session closed during activation".into(),
                ));
            }
        }

        // Apply saved controller video preferences FIFO on the control stream BEFORE emitting
        // `ControllerSessionActivated` (and before WebCodecs `SetVideoPipeline` arrives) so the
        // remote Host immediately adopts the controller's persisted quality/resolution/FPS.
        if let Some(video_prefs) = self.initial_video_prefs {
            let _ = ctrl_sender.send_nowait(ControlMessage::SetQualityMode(
                video_prefs.quality_mode,
            ));
            let _ = ctrl_sender.send_nowait(ControlMessage::SetResolutionPreset(
                video_prefs.resolution_preset,
            ));
            let _ = ctrl_sender.send_nowait(ControlMessage::SetTargetFps(video_prefs.target_fps));
        }

        emit_core_event(
            &self.event_tx,
            CoreEvent::ControllerSessionActivated {
                session_id: self.session_id.clone(),
                host_info,
                capabilities,
                displays,
                trusted,
            },
        );
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Video / Framebuffer Bridge Accessors (for Task 8 WsBridgeServer & Tests)
    // -----------------------------------------------------------------------

    pub fn framebuffer_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.framebuffer_notify)
    }

    pub fn take_slvf_packet(&self) -> Option<Vec<u8>> {
        let (active_pipeline, committed_gen) = {
            let st = self.media_pipeline.lock().unwrap_or_else(|e| e.into_inner());
            (st.active_pipeline, st.committed_gen)
        };
        let mut fb = self.framebuffer.lock().unwrap_or_else(|e| e.into_inner());
        if fb.active_generation() < committed_gen || active_pipeline == VideoPipelineKind::HwH264 {
            return None;
        }
        fb.take_slvf_packet()
    }

    pub fn media_generation_state(&self) -> (u32, Option<u32>, VideoPipelineKind) {
        let st = self.media_pipeline.lock().unwrap_or_else(|e| e.into_inner());
        (
            st.committed_gen,
            st.pending_candidate.as_ref().map(|c| c.generation),
            st.active_pipeline,
        )
    }

    pub fn peek_slhv_generation(&self) -> Option<u32> {
        self.media_pipeline
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .hw_queue
            .front()
            .map(|f| f.packet.generation)
    }

    pub fn take_slhv_packet(&self) -> Option<(u32, u64, Vec<u8>)> {
        let mut expired_request_gen: Option<u32> = None;
        let mut wake_maint = false;
        let result = {
            let mut st = self.media_pipeline.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(front) = st.hw_queue.front() {
                if front.enqueued_at.elapsed() >= MAX_HW_QUEUE_AGE {
                    let expired_gen = front.packet.generation;
                    st.flush_hw_queue();
                    st.min_accepted_hw_gen =
                        st.min_accepted_hw_gen.max(expired_gen.saturating_add(1));
                    expired_request_gen = st.schedule_hw_rollover_request(expired_gen);
                    if expired_request_gen.is_none() {
                        wake_maint = true;
                    }
                    None
                } else {
                    let item = st.hw_queue.pop_front()?;
                    st.hw_queue_bytes = st.hw_queue_bytes.saturating_sub(item.approx_bytes);
                    let pkt = item.packet;
                    let mut flags = 0u16;
                    if pkt.is_keyframe {
                        flags |= SLHV_FLAG_KEYFRAME;
                    }
                    let gen_changed = pkt.generation != st.last_emitted_hw_gen;
                    if gen_changed {
                        flags |= SLHV_FLAG_GENERATION_CHANGED;
                    }
                    match encode_slhv_packet(
                        pkt.frame_seq,
                        pkt.pts_us,
                        pkt.display_id,
                        pkt.width,
                        pkt.height,
                        pkt.generation,
                        flags,
                        pkt.codec_config.as_deref().unwrap_or(&[]),
                        &pkt.data,
                    ) {
                        Ok(bytes) => {
                            if gen_changed {
                                st.last_emitted_hw_gen = pkt.generation;
                            }
                            st.dequeued_hw_frames.insert((pkt.generation, pkt.frame_seq));
                            if pkt.is_keyframe
                                && st.candidate_first_idr_seq.is_none()
                                && st
                                    .pending_candidate
                                    .as_ref()
                                    .is_some_and(|c| c.generation == pkt.generation)
                            {
                                st.candidate_first_idr_seq = Some(pkt.frame_seq);
                            }
                            Some((pkt.generation, pkt.frame_seq, bytes))
                        }
                        Err(_) => None,
                    }
                }
            } else {
                None
            }
        };

        if wake_maint {
            self.hw_maintenance_notify.notify_one();
        }
        if let Some(gen) = expired_request_gen {
            if let Ok(ctrl) = self.require_control_sender() {
                let _ = ctrl.send_nowait(ControlMessage::RequestKeyframe { generation: gen });
            }
        }

        result
    }

    pub async fn on_hw_frame_acked(
        &self,
        generation: u32,
        frame_seq: u64,
    ) -> Result<(), CoreError> {
        let (should_ack, is_committed_ack, promoted_meta) = {
            let mut st = self.media_pipeline.lock().unwrap_or_else(|e| e.into_inner());
            if st
                .pending_candidate
                .as_ref()
                .is_some_and(|c| c.generation == generation && c.meta.active == VideoPipelineKind::HwH264)
            {
                if !st.dequeued_hw_frames.remove(&(generation, frame_seq)) {
                    // Duplicate or un-dequeued ACK: drop without forwarding to QUIC.
                    (false, false, None)
                } else if st.candidate_first_idr_seq == Some(frame_seq) {
                    let cand = st.pending_candidate.take().expect("candidate present");
                    st.candidate_first_idr_seq = None;
                    st.committed_gen = generation;
                    st.active_pipeline = VideoPipelineKind::HwH264;
                    st.applied_fps = cand.meta.applied_fps;
                    st.active_display_id = cand.meta.display_id;
                    // Retire any queued or dequeued HW frames belonging to older generations.
                    st.hw_queue.retain(|f| f.packet.generation >= generation);
                    st.hw_queue_bytes = st.hw_queue.iter().map(|f| f.approx_bytes).sum();
                    st.dequeued_hw_frames.retain(|&(g, _)| g >= generation);
                    (true, true, Some(cand.meta))
                } else {
                    // Non-first-IDR (delta) frame ACK cannot promote an uncommitted candidate.
                    (true, false, None)
                }
            } else if st.active_pipeline == VideoPipelineKind::HwH264
                && generation == st.committed_gen
            {
                if st.dequeued_hw_frames.remove(&(generation, frame_seq)) {
                    (true, true, None)
                } else {
                    (false, false, None)
                }
            } else {
                // Stale or non-HW generation ACK: ignore without advancing credits or sending QUIC VideoAck.
                (false, false, None)
            }
        };

        if !should_ack {
            return Ok(());
        }

        if let Some(meta) = promoted_meta {
            let cur_gen = self.active_video_generation.load(Ordering::Acquire);
            if generation > cur_gen {
                self.active_video_generation
                    .store(generation, Ordering::Release);
                self.last_frame_seq.store(frame_seq, Ordering::Release);
            }
            {
                let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                m.telemetry.active_pipeline = VideoPipelineKind::HwH264;
                m.telemetry.applied_fps = meta.applied_fps;
            }
            self.framebuffer_notify.notify_waiters();
        } else if is_committed_ack {
            let cur_gen = self.active_video_generation.load(Ordering::Acquire);
            let cur_seq = self.last_frame_seq.load(Ordering::Acquire);
            if generation > cur_gen {
                self.active_video_generation
                    .store(generation, Ordering::Release);
                self.last_frame_seq.store(frame_seq, Ordering::Release);
            } else if generation == cur_gen && frame_seq >= cur_seq {
                self.last_frame_seq.store(frame_seq, Ordering::Release);
            }
        }

        if !self.video_ack_paused.load(Ordering::SeqCst) {
            if let Ok(ctrl) = self.require_control_sender() {
                ctrl.send_nowait(ControlMessage::VideoAck {
                    generation,
                    frame_seq,
                })?;
            }
        }
        Ok(())
    }

    pub fn on_hw_bridge_reattach(&self) {
        let mut wake_maint = false;
        let maybe_req_gen = {
            let mut st = self.media_pipeline.lock().unwrap_or_else(|e| e.into_inner());
            st.flush_hw_queue();
            st.dequeued_hw_frames.clear();
            st.candidate_first_idr_seq = None;
            st.last_emitted_hw_gen = 0;

            let hw_active = st.active_pipeline == VideoPipelineKind::HwH264
                || st
                    .pending_candidate
                    .as_ref()
                    .is_some_and(|c| c.meta.active == VideoPipelineKind::HwH264);
            if hw_active {
                let cur_gen = st
                    .pending_candidate
                    .as_ref()
                    .map(|c| c.generation)
                    .unwrap_or(st.committed_gen);
                st.min_accepted_hw_gen = st.min_accepted_hw_gen.max(cur_gen.saturating_add(1));
                let req = st.schedule_hw_rollover_request(cur_gen);
                if req.is_none() {
                    wake_maint = true;
                }
                req
            } else {
                None
            }
        };

        if wake_maint {
            self.hw_maintenance_notify.notify_one();
        }
        if let Some(gen) = maybe_req_gen {
            if let Ok(ctrl) = self.require_control_sender() {
                let _ = ctrl.send_nowait(ControlMessage::RequestKeyframe { generation: gen });
            }
        }
    }

    pub fn record_present_stats(
        &self,
        submitted_draw_fps: f32,
        dropped_frames: u32,
        decode_ms: f32,
        present_ms: f32,
    ) {
        let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        if submitted_draw_fps.is_finite() {
            m.telemetry.submitted_draw_fps = submitted_draw_fps;
        }
        m.telemetry.dropped_frames = dropped_frames;
        if decode_ms.is_finite() {
            m.telemetry.decode_ms = decode_ms;
        }
        if present_ms.is_finite() {
            m.telemetry.present_ms = present_ms;
        }
        m.telemetry.pipeline_latency_ms = m.telemetry.rtt_ms
            + m.telemetry.capture_ms
            + m.telemetry.encode_ms
            + m.telemetry.decode_ms
            + m.telemetry.present_ms;
    }

    pub async fn negotiate_video_pipeline(
        &self,
        preferred_codec: Option<VideoCodecKind>,
        accepted_profiles: Vec<AvcProfileSpec>,
        supported_modes: Vec<HwVideoModeCap>,
    ) -> Result<(), CoreError> {
        {
            let mut st = self.media_pipeline.lock().unwrap_or_else(|e| e.into_inner());
            st.negotiated_profiles = accepted_profiles.clone();
            st.negotiated_modes = supported_modes.clone();
        }
        self.require_control_sender()?
            .send_nowait(ControlMessage::SetVideoPipeline {
                preferred_codec,
                accepted_profiles,
                supported_modes,
            })
    }

    pub fn active_pipeline_state(&self) -> (VideoPipelineKind, u16, u32, u32) {
        let st = self.media_pipeline.lock().unwrap_or_else(|e| e.into_inner());
        (
            st.active_pipeline,
            st.applied_fps,
            st.committed_gen,
            st.active_display_id,
        )
    }

    pub fn initial_video_settings(&self) -> Option<(TargetFps, QualityMode, ResolutionPreset)> {
        self.initial_video_prefs
            .map(|p| (p.target_fps, p.quality_mode, p.resolution_preset))
    }

    pub fn clipboard_enabled(&self) -> bool {
        self.clipboard_enabled.load(Ordering::SeqCst)
    }

    /// Validates wire bounds, authoritative generation geometry, AVCC NAL framing, SPS coded
    /// dimensions, negotiated profile, and mode envelope before admitting `packet` into the bounded
    /// `HwVideoQueue`. Does NOT send `VideoAck`.
    pub fn validate_and_enqueue_hw_packet(&self, packet: HwVideoPacket) -> Result<(), String> {
        let (applied_fps_for_gen, accepted_profiles, supported_modes) = {
            let st = self.media_pipeline.lock().unwrap_or_else(|e| e.into_inner());
            if packet.generation < st.min_accepted_hw_gen {
                return Err(format!(
                    "dropping HW packet for retired generation {} (< min {})",
                    packet.generation, st.min_accepted_hw_gen
                ));
            }
            let authorized = (st.active_pipeline == VideoPipelineKind::HwH264
                && packet.generation == st.committed_gen)
                || st.pending_candidate.as_ref().is_some_and(|c| {
                    c.generation == packet.generation && c.meta.active == VideoPipelineKind::HwH264
                });
            if !authorized {
                return Err(format!(
                    "HW packet generation {} not authorized (committed={}, pending={:?})",
                    packet.generation,
                    st.committed_gen,
                    st.pending_candidate.as_ref().map(|c| c.generation)
                ));
            }
            let gen_meta = st
                .generation_metadata
                .get(&packet.generation)
                .cloned()
                .or_else(|| {
                    st.pending_candidate
                        .as_ref()
                        .filter(|c| c.generation == packet.generation)
                        .map(|c| c.meta.clone())
                })
                .ok_or_else(|| {
                    format!(
                        "missing authoritative VideoPipelineState metadata for HW generation {}",
                        packet.generation
                    )
                })?;
            if gen_meta.active != VideoPipelineKind::HwH264 {
                return Err(format!(
                    "HW packet generation {} metadata is not HwH264 ({:?})",
                    packet.generation, gen_meta.active
                ));
            }
            if packet.display_id != gen_meta.display_id {
                return Err(format!(
                    "HW packet display_id {} disagrees with generation {} metadata display_id {}",
                    packet.display_id, packet.generation, gen_meta.display_id
                ));
            }
            if (packet.width, packet.height) != (gen_meta.coded_width, gen_meta.coded_height) {
                return Err(format!(
                    "HW packet dimensions {}x{} disagree with generation {} metadata {}x{}",
                    packet.width,
                    packet.height,
                    packet.generation,
                    gen_meta.coded_width,
                    gen_meta.coded_height
                ));
            }
            (
                gen_meta.applied_fps,
                st.negotiated_profiles.clone(),
                st.negotiated_modes.clone(),
            )
        };

        validate_hw_video_packet(
            &packet,
            applied_fps_for_gen,
            &accepted_profiles,
            &supported_modes,
        )?;

        let capture_ms = packet.capture_ms;
        let encode_ms = packet.encode_ms;
        let frame_seq = packet.frame_seq;
        let approx_bytes = packet.data.len() + packet.codec_config.as_ref().map_or(0, Vec::len);

        let mut request_kf_gen: Option<u32> = None;
        let mut wake_maint = false;
        let enqueue_res = {
            let mut st = self.media_pipeline.lock().unwrap_or_else(|e| e.into_inner());
            let still_ok = packet.generation >= st.min_accepted_hw_gen
                && ((st.active_pipeline == VideoPipelineKind::HwH264
                    && packet.generation == st.committed_gen)
                    || st.pending_candidate.as_ref().is_some_and(|c| {
                        c.generation == packet.generation
                            && c.meta.active == VideoPipelineKind::HwH264
                    }));
            if !still_ok {
                Err("pipeline generation changed before enqueue".to_string())
            } else if st
                .hw_queue
                .front()
                .is_some_and(|f| f.enqueued_at.elapsed() >= MAX_HW_QUEUE_AGE)
            {
                let gen = st
                    .hw_queue
                    .front()
                    .map(|f| f.packet.generation)
                    .unwrap_or(packet.generation)
                    .max(packet.generation);
                st.flush_hw_queue();
                st.min_accepted_hw_gen = st.min_accepted_hw_gen.max(gen.saturating_add(1));
                request_kf_gen = st.schedule_hw_rollover_request(gen);
                if request_kf_gen.is_none() {
                    wake_maint = true;
                }
                Err("HwVideoQueue aged past 200ms; flushed and requested keyframe rollover"
                    .to_string())
            } else if st.hw_queue.len() >= MAX_HW_QUEUE_PACKETS
                || st.hw_queue_bytes.saturating_add(approx_bytes) > MAX_HW_QUEUE_BYTES
            {
                let gen = packet.generation;
                st.flush_hw_queue();
                st.min_accepted_hw_gen = st.min_accepted_hw_gen.max(gen.saturating_add(1));
                request_kf_gen = st.schedule_hw_rollover_request(gen);
                if request_kf_gen.is_none() {
                    wake_maint = true;
                }
                Err("HwVideoQueue capacity exceeded; flushed and requested keyframe rollover"
                    .to_string())
            } else {
                st.hw_queue_bytes = st.hw_queue_bytes.saturating_add(approx_bytes);
                st.hw_queue.push_back(QueuedHwFrame {
                    packet,
                    enqueued_at: Instant::now(),
                    approx_bytes,
                });
                wake_maint = true;
                Ok(())
            }
        };

        if wake_maint {
            self.hw_maintenance_notify.notify_one();
        }
        if let Some(gen) = request_kf_gen {
            if let Ok(ctrl) = self.require_control_sender() {
                let _ = ctrl.send_nowait(ControlMessage::RequestKeyframe { generation: gen });
            }
        }

        enqueue_res?;

        self.conn.pacer().notify_interactive_activity();
        let (telemetry_snapshot, should_emit_telemetry) = {
            let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            m.telemetry.capture_ms = capture_ms;
            m.telemetry.encode_ms = encode_ms;
            m.telemetry.rtt_ms = self.conn.rtt_ms() as f32;
            m.fps_window_frames += 1;
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(m.fps_window_start);
            if elapsed >= TELEMETRY_HEARTBEAT_INTERVAL {
                m.telemetry.fps = m.fps_window_frames as f32 / elapsed.as_secs_f32();
                m.fps_window_frames = 0;
                m.fps_window_start = now;
            }
            m.telemetry.pipeline_latency_ms = m.telemetry.rtt_ms
                + m.telemetry.capture_ms
                + m.telemetry.encode_ms
                + m.telemetry.decode_ms
                + m.telemetry.present_ms;
            let due = frame_seq == 1
                || m.last_telemetry_emit.is_none_or(|prev| {
                    now.saturating_duration_since(prev) >= TELEMETRY_HEARTBEAT_INTERVAL
                });
            if due {
                m.last_telemetry_emit = Some(now);
            }
            (m.telemetry, due)
        };

        self.framebuffer_notify.notify_waiters();

        if should_emit_telemetry {
            emit_core_event(
                &self.event_tx,
                CoreEvent::TelemetryUpdated {
                    session_id: self.session_id.clone(),
                    telemetry: telemetry_snapshot,
                },
            );
        }

        Ok(())
    }

    pub fn mark_framebuffer_all_dirty(&self) {
        {
            let mut fb = self.framebuffer.lock().unwrap_or_else(|e| e.into_inner());
            fb.mark_all_dirty();
        }
        self.framebuffer_notify.notify_waiters();
    }

    pub fn framebuffer_snapshot(&self) -> (u16, u16, u32, Vec<u8>) {
        let fb = self.framebuffer.lock().unwrap_or_else(|e| e.into_inner());
        let (w, h) = fb.dimensions();
        (w, h, fb.active_generation(), fb.pixels().to_vec())
    }

    pub fn active_video_generation(&self) -> u32 {
        self.active_video_generation.load(Ordering::SeqCst)
    }

    pub fn last_frame_seq(&self) -> u64 {
        self.last_frame_seq.load(Ordering::SeqCst)
    }

    pub fn record_ws_present_ms(&self, present_ms: f32) {
        let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        m.telemetry.present_ms = present_ms;
        m.telemetry.pipeline_latency_ms = m.telemetry.rtt_ms
            + m.telemetry.capture_ms
            + m.telemetry.encode_ms
            + m.telemetry.decode_ms
            + m.telemetry.present_ms;
    }

    /// Test & diagnostic hook to simulate stalled `VideoAck`s for generation recovery tests.
    pub fn set_video_ack_paused(&self, paused: bool) {
        self.video_ack_paused.store(paused, Ordering::SeqCst);
    }

    /// Test helper to exercise `ClientFramebuffer` stale-generation filtering directly.
    pub fn apply_incoming_video_packet_for_test(&self, packet: &VideoFramePacket) -> bool {
        let mut fb = self.framebuffer.lock().unwrap_or_else(|e| e.into_inner());
        matches!(fb.apply_frame(packet), Ok(ApplyOutcome::Applied))
    }

    /// Test helper to apply a `VideoPipelineState` transition directly on a live `ControllerSession`.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_video_pipeline_state_for_test(
        &self,
        generation: u32,
        active: VideoPipelineKind,
        codec: Option<VideoCodecKind>,
        applied_fps: u16,
        coded_width: u16,
        coded_height: u16,
        display_id: u32,
        reason: Option<String>,
    ) {
        self.apply_video_pipeline_state(
            generation,
            active,
            codec,
            applied_fps,
            coded_width,
            coded_height,
            display_id,
            reason,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_video_pipeline_state(
        &self,
        generation: u32,
        active: VideoPipelineKind,
        codec: Option<VideoCodecKind>,
        applied_fps: u16,
        coded_width: u16,
        coded_height: u16,
        display_id: u32,
        reason: Option<String>,
    ) {
        let (accepted_update, switched_from_hw_to_tile) = {
            let mut st = self
                .media_pipeline
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if generation < st.committed_gen {
                (false, false)
            } else {
                let meta = GenerationMeta {
                    active,
                    codec,
                    applied_fps,
                    coded_width,
                    coded_height,
                    display_id,
                };
                st.record_generation_meta(generation, meta.clone());
                match active {
                    VideoPipelineKind::Tile => {
                        let was_hw = st.active_pipeline == VideoPipelineKind::HwH264
                            || st
                                .pending_candidate
                                .as_ref()
                                .is_some_and(|c| c.meta.active == VideoPipelineKind::HwH264);
                        st.committed_gen = generation;
                        st.active_pipeline = VideoPipelineKind::Tile;
                        st.applied_fps = applied_fps;
                        st.active_display_id = display_id;
                        st.pending_candidate = None;
                        st.candidate_first_idr_seq = None;
                        st.pending_rollover_gen = None;
                        st.flush_hw_queue();
                        st.dequeued_hw_frames.clear();
                        (true, was_hw)
                    }
                    VideoPipelineKind::HwH264 => {
                        st.pending_candidate = Some(PendingPipelineCandidate {
                            generation,
                            meta,
                            registered_at: Instant::now(),
                        });
                        st.candidate_first_idr_seq = None;
                        if st.pending_rollover_gen.is_some_and(|pg| generation > pg) {
                            st.pending_rollover_gen = None;
                        }
                        // Retire any queued HW packets from superseded older generations.
                        st.hw_queue.retain(|f| f.packet.generation >= generation);
                        st.hw_queue_bytes = st.hw_queue.iter().map(|f| f.approx_bytes).sum();
                        let committed = st.committed_gen;
                        st.dequeued_hw_frames
                            .retain(|&(g, _)| g == committed || g >= generation);
                        (true, false)
                    }
                }
            }
        };

        if accepted_update {
            if active == VideoPipelineKind::Tile {
                {
                    let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                    m.telemetry.active_pipeline = VideoPipelineKind::Tile;
                    m.telemetry.applied_fps = applied_fps;
                }
                if switched_from_hw_to_tile {
                    self.mark_framebuffer_all_dirty();
                }
            }
            self.hw_maintenance_notify.notify_one();
            self.framebuffer_notify.notify_waiters();
            self.pipeline_state_notify.notify_waiters();
            emit_core_event(
                &self.event_tx,
                CoreEvent::VideoPipelineChanged {
                    session_id: self.session_id.clone(),
                    generation,
                    active,
                    codec,
                    applied_fps,
                    coded_width,
                    coded_height,
                    display_id,
                    reason,
                },
            );
        }
    }

    /// Test helper to inject a raw control message onto Stream #0 (e.g. stale-gen VideoAck tests).
    pub async fn send_raw_control_message(&self, msg: ControlMessage) -> Result<(), CoreError> {
        let ctrl = self.require_control_sender()?;
        ctrl.send_and_flush(msg).await
    }

    /// Dispatch a decoded binary `WsClientPacket` (`0x01`–`0x07`) from Task 8's WebSocket bridge.
    pub async fn handle_ws_client_packet(&self, packet: WsClientPacket) -> Result<(), CoreError> {
        match packet {
            WsClientPacket::WsAck { frame_seq: _ } => Ok(()),
            WsClientPacket::PointerMove {
                display_id,
                nx,
                ny,
                input_seq,
            } => self.send_pointer_move(display_id, nx, ny, input_seq),
            WsClientPacket::MouseButton {
                display_id,
                nx,
                ny,
                input_seq,
                button,
                pressed,
            } => {
                self.send_mouse_button(display_id, nx, ny, input_seq, button, pressed)
                    .await
            }
            WsClientPacket::MouseScroll {
                display_id,
                nx,
                ny,
                input_seq,
                dx,
                dy,
            } => {
                self.send_mouse_scroll(display_id, nx, ny, input_seq, dx, dy)
                    .await
            }
            WsClientPacket::KeyEvent { code, pressed } => self.send_key_event(code, pressed).await,
            WsClientPacket::TextInput { text } => self.send_text_input(text).await,
            WsClientPacket::ReleaseAllKeys => self.send_release_all_keys().await,
            WsClientPacket::PresentStats {
                submitted_draw_fps,
                dropped_frames,
                decode_ms,
                present_ms,
            } => {
                self.record_present_stats(submitted_draw_fps, dropped_frames, decode_ms, present_ms);
                Ok(())
            }
            WsClientPacket::HwAck {
                generation,
                frame_seq,
            } => self.on_hw_frame_acked(generation, frame_seq).await,
        }
    }

    // -----------------------------------------------------------------------
    // Session Control & Input Operations
    // -----------------------------------------------------------------------

    fn require_control_sender(&self) -> Result<ControlSender, CoreError> {
        let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .map(|a| a.ctrl_sender.clone())
            .ok_or_else(|| CoreError::InvalidState("controller session is not active".into()))
    }

    pub async fn switch_display(&self, display_id: u32) -> Result<(), CoreError> {
        self.require_control_sender()?
            .send_nowait(ControlMessage::SwitchDisplay { display_id })
    }

    pub async fn set_quality_mode(&self, mode: QualityMode) -> Result<(), CoreError> {
        self.require_control_sender()?
            .send_nowait(ControlMessage::SetQualityMode(mode))
    }

    pub async fn set_resolution_preset(&self, preset: ResolutionPreset) -> Result<(), CoreError> {
        self.require_control_sender()?
            .send_nowait(ControlMessage::SetResolutionPreset(preset))
    }

    pub async fn set_target_fps(&self, fps: TargetFps) -> Result<(), CoreError> {
        self.require_control_sender()?
            .send_nowait(ControlMessage::SetTargetFps(fps))
    }

    pub async fn set_clipboard_enabled(&self, enabled: bool) -> Result<(), CoreError> {
        self.clipboard_enabled.store(enabled, Ordering::SeqCst);
        self.require_control_sender()?
            .send_nowait(ControlMessage::SetClipboardEnabled(enabled))
    }

    pub async fn request_keyframe(&self) -> Result<(), CoreError> {
        let gen = self.active_video_generation.load(Ordering::SeqCst);
        self.require_control_sender()?
            .send_nowait(ControlMessage::RequestKeyframe { generation: gen })
    }

    pub fn send_pointer_move(
        &self,
        display_id: u32,
        nx: f32,
        ny: f32,
        input_seq: u32,
    ) -> Result<(), CoreError> {
        if self.state() != ControllerSessionState::Active {
            return Err(CoreError::InvalidState(
                "controller session is not active".into(),
            ));
        }
        self.conn.pacer().notify_interactive_activity();
        let dg = PointerDatagram {
            display_id,
            nx,
            ny,
            input_seq,
        };
        let encoded = encode_frame(&dg, 1024)?;
        self.conn.send_datagram(Bytes::from(encoded))?;
        Ok(())
    }

    pub async fn send_mouse_button(
        &self,
        display_id: u32,
        nx: f32,
        ny: f32,
        input_seq: u32,
        button: MouseButton,
        pressed: bool,
    ) -> Result<(), CoreError> {
        self.conn.pacer().notify_interactive_activity();
        self.require_control_sender()?
            .send_nowait(ControlMessage::MouseButton {
                display_id,
                nx,
                ny,
                input_seq,
                button,
                pressed,
            })
    }

    pub async fn send_mouse_scroll(
        &self,
        display_id: u32,
        nx: f32,
        ny: f32,
        input_seq: u32,
        dx: f32,
        dy: f32,
    ) -> Result<(), CoreError> {
        self.conn.pacer().notify_interactive_activity();
        self.require_control_sender()?
            .send_nowait(ControlMessage::MouseScroll {
                display_id,
                nx,
                ny,
                input_seq,
                dx,
                dy,
            })
    }

    pub async fn send_key_event(
        &self,
        code: PhysicalKeyCode,
        pressed: bool,
    ) -> Result<(), CoreError> {
        self.conn.pacer().notify_interactive_activity();
        self.require_control_sender()?
            .send_nowait(ControlMessage::KeyEvent { code, pressed })
    }

    pub async fn send_text_input(&self, text: String) -> Result<(), CoreError> {
        self.conn.pacer().notify_interactive_activity();
        self.require_control_sender()?
            .send_nowait(ControlMessage::TextInput { text })
    }

    pub async fn send_shortcut(&self, shortcut: ShortcutId) -> Result<(), CoreError> {
        self.conn.pacer().notify_interactive_activity();
        self.require_control_sender()?
            .send_nowait(ControlMessage::SendShortcut { shortcut })
    }

    pub async fn send_release_all_keys(&self) -> Result<(), CoreError> {
        self.require_control_sender()?
            .send_nowait(ControlMessage::ReleaseAllKeys)
    }

    pub async fn ping(&self) -> Result<Duration, CoreError> {
        self.ping_inner(PING_TIMEOUT, true).await
    }

    async fn ping_inner(
        &self,
        timeout: Duration,
        mark_interactive: bool,
    ) -> Result<Duration, CoreError> {
        if mark_interactive {
            self.conn.pacer().notify_interactive_activity();
        }
        let (ctrl, waiters) = {
            let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let active = guard
                .as_ref()
                .ok_or_else(|| CoreError::InvalidState("controller session is not active".into()))?;
            (active.ctrl_sender.clone(), Arc::clone(&active.ping_waiters))
        };

        let seq = self.next_ping_seq.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let sent_at = Instant::now();
        waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(seq, (sent_at, tx));

        let sent_unix_ms = self.clock.now_millis();
        if let Err(err) = ctrl.send_nowait(ControlMessage::Ping { seq, sent_unix_ms }) {
            waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&seq);
            return Err(err);
        }

        let res = tokio::select! {
            biased;
            _ = self.session_cancel.cancelled() => {
                Err(CoreError::InvalidState("controller session closed".into()))
            }
            wait_res = tokio::time::timeout(timeout, rx) => {
                match wait_res {
                    Ok(Ok(rtt)) => Ok(rtt),
                    _ => Err(CoreError::InvalidState("ping timed out".into())),
                }
            }
        };
        if res.is_err() {
            waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&seq);
        }
        res
    }

    // -----------------------------------------------------------------------
    // Remote Browse, Receiver-Owned Download, Upload & Cancellation
    // -----------------------------------------------------------------------

    pub async fn list_remote_dir(
        &self,
        path: Option<String>,
    ) -> Result<(String, Vec<DirEntry>), CoreError> {
        let (ctrl, waiters) = {
            let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let active = guard
                .as_ref()
                .ok_or_else(|| CoreError::InvalidState("controller session is not active".into()))?;
            (
                active.ctrl_sender.clone(),
                Arc::clone(&active.list_dir_waiters),
            )
        };

        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(request_id, tx);

        if let Err(err) = ctrl.send_nowait(ControlMessage::ListDir { request_id, path }) {
            waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&request_id);
            return Err(err);
        }

        match tokio::time::timeout(LIST_DIR_TIMEOUT, rx).await {
            Ok(Ok(Ok(res))) => Ok(res),
            Ok(Ok(Err(msg))) => Err(CoreError::InvalidState(msg)),
            _ => {
                waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&request_id);
                Err(CoreError::InvalidState("ListDir request timed out".into()))
            }
        }
    }

    pub async fn request_file_download(
        &self,
        remote_path: String,
        local_dest_dir: PathBuf,
        expected_kind: DownloadKind,
    ) -> Result<u64, CoreError> {
        let (ctrl, registry) = {
            let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let active = guard
                .as_ref()
                .ok_or_else(|| CoreError::InvalidState("controller session is not active".into()))?;
            (
                active.ctrl_sender.clone(),
                Arc::clone(&active.pending_downloads),
            )
        };

        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        // Register receiver-owned destination BEFORE sending RequestFileDownload (eliminates race).
        {
            let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.register(request_id, local_dest_dir, expected_kind)?;
        }

        if let Err(err) = ctrl.send_nowait(ControlMessage::RequestFileDownload {
            request_id,
            remote_path,
            expected_kind,
        }) {
            registry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retire_request(request_id);
            return Err(err);
        }

        Ok(request_id)
    }

    pub async fn upload_local_paths(
        &self,
        local_paths: Vec<PathBuf>,
        target_dir: Option<String>,
    ) -> Result<Vec<u64>, CoreError> {
        let (ctrl, coord, tracker, batch_waiters, batch_cancels, progress_tx) = {
            let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let active = guard
                .as_ref()
                .ok_or_else(|| CoreError::InvalidState("controller session is not active".into()))?;
            (
                active.ctrl_sender.clone(),
                active.slot_coordinator.clone(),
                active.batch_tracker.clone(),
                Arc::clone(&active.outgoing_batch_waiters),
                Arc::clone(&active.outgoing_batch_cancels),
                active.progress_tx.clone(),
            )
        };

        // Pre-probe and validate ALL local_paths BEFORE spawning any upload task so a later
        // invalid path or symlink fails atomically without leaving earlier paths partially uploading.
        let probed = tokio::task::spawn_blocking(move || -> Result<Vec<UploadProbe>, CoreError> {
            let mut results = Vec::with_capacity(local_paths.len());
            for path_for_probe in local_paths {
                let meta = std::fs::symlink_metadata(&path_for_probe)?;
                if is_symlink_or_reparse(&meta) {
                    return Err(CoreError::Transfer(
                        sl_transfer::TransferError::SymlinkRejected(
                            path_for_probe.display().to_string(),
                        ),
                    ));
                }
                if meta.is_file() {
                    let file = std::fs::File::open(&path_for_probe)?;
                    let opened_meta = file.metadata()?;
                    if !opened_meta.is_file() {
                        return Err(CoreError::Transfer(
                            sl_transfer::TransferError::NonRegularFile(
                                path_for_probe.display().to_string(),
                            ),
                        ));
                    }
                    let total_size = opened_meta.len();
                    let name = path_for_probe
                        .file_name()
                        .and_then(|n| n.to_str())
                        .ok_or_else(|| {
                            CoreError::Transfer(sl_transfer::TransferError::InvalidPath(
                                "non-UTF8 file name".into(),
                            ))
                        })?
                        .to_string();
                    results.push(UploadProbe::RegularFile {
                        file,
                        total_size,
                        name,
                    });
                } else if meta.is_dir() {
                    let root_name = path_for_probe
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| path_for_probe.display().to_string());
                    results.push(UploadProbe::Directory {
                        path: path_for_probe,
                        root_name,
                    });
                } else {
                    return Err(CoreError::Transfer(
                        sl_transfer::TransferError::NonRegularFile(
                            path_for_probe.display().to_string(),
                        ),
                    ));
                }
            }
            Ok(results)
        })
        .await
        .map_err(|e| CoreError::InvalidState(format!("upload probe panicked: {e}")))??;

        let mut ids = Vec::with_capacity(probed.len());
        for probe in probed {
            match probe {
                UploadProbe::RegularFile {
                    file,
                    total_size,
                    name,
                } => {
                    let transfer_id = self.next_transfer_id.fetch_add(2, Ordering::Relaxed);
                    ids.push(transfer_id);

                    let conn = self.conn.clone();
                    let coord = coord.clone();
                    let tracker = tracker.clone();
                    let cancel = self.session_cancel.child_token();
                    let progress_tx = progress_tx.clone();
                    let target_dir = target_dir.clone();
                    tracker.register_standalone_transfer(
                        TransferDirection::Upload,
                        transfer_id,
                        cancel.clone(),
                    );

                    tokio::spawn(async move {
                        let Ok(_permit) = coord.acquire_local(transfer_id, &cancel).await else {
                            tracker.remove_standalone_transfer(
                                TransferDirection::Upload,
                                transfer_id,
                            );
                            return;
                        };
                        let offer = FileOffer {
                            transfer_id,
                            request_id: None,
                            batch_id: None,
                            target_dir,
                            relative_segments: vec![name],
                            total_size,
                            direction: TransferDirection::Upload,
                        };
                        let _ = TransferEngine::send_file_stream(
                            &conn,
                            offer,
                            file,
                            cancel,
                            Some(progress_tx),
                        )
                        .await;
                        tracker.remove_standalone_transfer(TransferDirection::Upload, transfer_id);
                    });
                }
                UploadProbe::Directory {
                    path: local_path,
                    root_name,
                } => {
                    let batch_id = self.next_batch_id.fetch_add(2, Ordering::Relaxed);
                    ids.push(batch_id);

                    let conn = self.conn.clone();
                    let ctrl = ctrl.clone();
                    let coord = coord.clone();
                    let tracker = tracker.clone();
                    let batch_waiters = Arc::clone(&batch_waiters);
                    let batch_cancels = Arc::clone(&batch_cancels);
                    let progress_tx = progress_tx.clone();
                    let event_tx = self.event_tx.clone();
                    let session_id = self.session_id.clone();
                    let target_dir = target_dir.clone();
                    let batch_cancel = self.session_cancel.child_token();
                    let next_transfer_id = Arc::clone(&self.next_transfer_id);

                    batch_cancels
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(batch_id, batch_cancel.clone());

                    tokio::spawn(async move {
                        let _cancel_guard = BatchCancelGuard {
                            map: Arc::clone(&batch_cancels),
                            batch_id,
                        };

                        let emit_dir_failure = |file_name: String, err_msg: String| {
                            let fail_transfer_id =
                                next_transfer_id.fetch_add(2, Ordering::Relaxed);
                            emit_core_event(
                                &event_tx,
                                CoreEvent::TransferProgress(TransferProgressEvent {
                                    session_id: Some(session_id.clone()),
                                    transfer_id: fail_transfer_id,
                                    batch_id: Some(batch_id),
                                    direction: TransferDirection::Upload,
                                    file_name,
                                    bytes_transferred: 0,
                                    total_bytes: 0,
                                    speed_bps: 0.0,
                                    state: TransferItemState::Failed(err_msg),
                                }),
                            );
                        };

                        let walk_res = tokio::task::spawn_blocking(move || {
                            let parent = local_path
                                .parent()
                                .filter(|p| !p.as_os_str().is_empty())
                                .unwrap_or(&local_path)
                                .to_path_buf();
                            let policy = AllowedRootsPolicy::new(vec![parent.clone()], parent)?;
                            policy.walk_authorized_folder(&local_path)
                        })
                        .await;

                        let walk = match walk_res {
                            Ok(Ok(walk)) => walk,
                            Ok(Err(err)) => {
                                emit_dir_failure(root_name, err.to_string());
                                return;
                            }
                            Err(join_err) => {
                                emit_dir_failure(
                                    root_name,
                                    format!("folder scan panicked: {join_err}"),
                                );
                                return;
                            }
                        };

                        let display_root_name = walk.root_folder_name.clone();
                        let (ready_tx, ready_rx) = oneshot::channel();
                        batch_waiters
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(batch_id, ready_tx);

                        if let Err(err) = ctrl.send_nowait(ControlMessage::BatchStart {
                            batch_id,
                            request_id: None,
                            root_folder_name: walk.root_folder_name,
                            target_dir,
                            direction: TransferDirection::Upload,
                        }) {
                            batch_waiters
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&batch_id);
                            emit_dir_failure(display_root_name, err.to_string());
                            return;
                        }

                        let ready = tokio::select! {
                            biased;
                            _ = batch_cancel.cancelled() => {
                                batch_waiters
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&batch_id);
                                return;
                            }
                            res = tokio::time::timeout(BATCH_READY_TIMEOUT, ready_rx) => res,
                        };
                        batch_waiters
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&batch_id);
                        match ready {
                            Ok(Ok(Ok(()))) => {}
                            Ok(Ok(Err(reason))) => {
                                emit_dir_failure(display_root_name, reason);
                                return;
                            }
                            Ok(Err(_)) => {
                                emit_dir_failure(
                                    display_root_name,
                                    "remote host closed before accepting folder upload".into(),
                                );
                                return;
                            }
                            Err(_) => {
                                emit_dir_failure(
                                    display_root_name,
                                    "timed out waiting for remote host to accept folder upload"
                                        .into(),
                                );
                                return;
                            }
                        }

                        let total_declared_dirs = walk.dirs.len() as u64;
                        for dir_segs in walk.dirs {
                            if batch_cancel.is_cancelled() {
                                return;
                            }
                            if ctrl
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
                        let mut tasks = Vec::with_capacity(walk.files.len());
                        for (rel_segments, file, total_size) in walk.files {
                            let transfer_id = next_transfer_id.fetch_add(2, Ordering::Relaxed);
                            let conn = conn.clone();
                            let coord = coord.clone();
                            let tracker = tracker.clone();
                            let cancel = batch_cancel.child_token();
                            let progress_tx = progress_tx.clone();
                            tracker.register_standalone_transfer(
                                TransferDirection::Upload,
                                transfer_id,
                                cancel.clone(),
                            );
                            tasks.push(tokio::spawn(async move {
                                let Ok(_permit) = coord.acquire_local(transfer_id, &cancel).await
                                else {
                                    tracker.remove_standalone_transfer(
                                        TransferDirection::Upload,
                                        transfer_id,
                                    );
                                    return;
                                };
                                let offer = FileOffer {
                                    transfer_id,
                                    request_id: None,
                                    batch_id: Some(batch_id),
                                    target_dir: None,
                                    relative_segments: rel_segments,
                                    total_size,
                                    direction: TransferDirection::Upload,
                                };
                                let _ = TransferEngine::send_file_stream(
                                    &conn,
                                    offer,
                                    file,
                                    cancel,
                                    Some(progress_tx),
                                )
                                .await;
                                tracker.remove_standalone_transfer(
                                    TransferDirection::Upload,
                                    transfer_id,
                                );
                            }));
                        }

                        let _ = ctrl.send_nowait(ControlMessage::BatchComplete {
                            batch_id,
                            total_offered_files,
                            total_declared_dirs,
                            skipped_entries: walk.skipped,
                        });

                        for t in tasks {
                            let _ = t.await;
                        }
                    });
                }
            }
        }

        Ok(ids)
    }

    pub async fn cancel_transfer(&self, transfer_id: u64) -> Result<(), CoreError> {
        let (ctrl, tracker) = {
            let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let active = guard
                .as_ref()
                .ok_or_else(|| CoreError::InvalidState("controller session is not active".into()))?;
            (active.ctrl_sender.clone(), active.batch_tracker.clone())
        };
        tracker.cancel_transfer(transfer_id);
        let _ = ctrl.send_nowait(ControlMessage::TransferCancel {
            transfer_id: Some(transfer_id),
            batch_id: None,
        });
        Ok(())
    }

    pub async fn cancel_batch(&self, batch_id: u64) -> Result<(), CoreError> {
        let (ctrl, tracker, cancels) = {
            let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let active = guard
                .as_ref()
                .ok_or_else(|| CoreError::InvalidState("controller session is not active".into()))?;
            (
                active.ctrl_sender.clone(),
                active.batch_tracker.clone(),
                Arc::clone(&active.outgoing_batch_cancels),
            )
        };
        tracker.cancel_batch(batch_id);
        if let Some(tok) = cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&batch_id)
        {
            tok.cancel();
        }
        let _ = ctrl.send_nowait(ControlMessage::TransferCancel {
            transfer_id: None,
            batch_id: Some(batch_id),
        });
        Ok(())
    }

    /// Gracefully release keys, notify Host, abort session tasks, and close QUIC.
    pub async fn close(&self, reason: SessionCloseReason) {
        self.pending_identity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.session_cancel.cancel();

        let active_opt = self.active.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(active) = active_opt {
            let _ = active.ctrl_sender.send_nowait(ControlMessage::ReleaseAllKeys);
            let _ = tokio::time::timeout(
                Duration::from_millis(200),
                active
                    .ctrl_sender
                    .send_final_and_wait_ack(ControlMessage::SessionClose {
                        reason: reason.clone(),
                    }),
            )
            .await;
            active.slot_coordinator.close();
            active
                .pending_downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear_all();
            for t in active.tasks {
                t.abort();
            }
        }

        self.conn.close(0, b"controller session closed");
        self.set_closed_state(reason);
    }

    fn set_closed_state(&self, reason: SessionCloseReason) {
        let should_emit = {
            let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(
                m.state,
                ControllerSessionState::Closed(_) | ControllerSessionState::Rejected(_)
            ) {
                false
            } else {
                m.state = ControllerSessionState::Closed(reason.clone());
                true
            }
        };
        if should_emit {
            emit_core_event(
                &self.event_tx,
                CoreEvent::ControllerSessionClosed {
                    session_id: self.session_id.clone(),
                    reason,
                },
            );
        }
    }
}

enum UploadProbe {
    RegularFile {
        file: std::fs::File,
        total_size: u64,
        name: String,
    },
    Directory {
        path: PathBuf,
        root_name: String,
    },
}

fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

enum PinUpdateMode {
    UpdateKnown(i64),
    RecordFirstUse,
    RePairAndReplace(Box<HostIdentityVerdict>),
}

fn parse_target_addr(addr: &str) -> Result<SocketAddr, CoreError> {
    let trimmed = addr.trim();
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return Ok(sock);
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, DEFAULT_QUIC_PORT));
    }
    Err(CoreError::InvalidAddress(format!(
        "invalid target host address '{addr}'"
    )))
}

fn build_identity_prompt(
    session_id: &str,
    addr: &str,
    verdict: &HostIdentityVerdict,
) -> HostIdentityPrompt {
    match verdict {
        HostIdentityVerdict::FirstUse { actual } => HostIdentityPrompt {
            session_id: session_id.to_string(),
            addr: addr.to_string(),
            actual_device_id: actual.clone(),
            actual_short_code: actual.short_code(),
            kind: HostIdentityPromptKind::FirstUse,
        },
        HostIdentityVerdict::KeyMismatch {
            expected,
            actual,
            last_display_name,
        } => HostIdentityPrompt {
            session_id: session_id.to_string(),
            addr: addr.to_string(),
            actual_device_id: actual.clone(),
            actual_short_code: actual.short_code(),
            kind: HostIdentityPromptKind::KeyMismatch {
                expected_device_id: expected.clone(),
                expected_short_code: expected.short_code(),
                last_display_name: last_display_name.clone(),
            },
        },
        HostIdentityVerdict::AmbiguousPin { candidates, actual } => HostIdentityPrompt {
            session_id: session_id.to_string(),
            addr: addr.to_string(),
            actual_device_id: actual.clone(),
            actual_short_code: actual.short_code(),
            kind: HostIdentityPromptKind::AmbiguousPin {
                candidates: candidates.iter().cloned().map(KnownHostInfo::from).collect(),
            },
        },
        HostIdentityVerdict::EndpointConflict {
            by_prefix,
            by_addr,
            actual,
        } => HostIdentityPrompt {
            session_id: session_id.to_string(),
            addr: addr.to_string(),
            actual_device_id: actual.clone(),
            actual_short_code: actual.short_code(),
            kind: HostIdentityPromptKind::EndpointConflict {
                by_prefix: KnownHostInfo::from(by_prefix.clone()),
                by_addr: KnownHostInfo::from(by_addr.clone()),
            },
        },
        HostIdentityVerdict::KnownMatch(rec) => HostIdentityPrompt {
            session_id: session_id.to_string(),
            addr: addr.to_string(),
            actual_device_id: rec.host_device_id.clone(),
            actual_short_code: rec.host_device_id.short_code(),
            kind: HostIdentityPromptKind::FirstUse,
        },
    }
}

fn apply_repair_pin(
    store: &mut KnownHostStore,
    selection: &HostSelection,
    verdict: &HostIdentityVerdict,
    new_record: KnownHostRecord,
) -> Result<(), CoreError> {
    if let HostIdentityVerdict::KeyMismatch { expected, .. } = verdict {
        if let Some(old_rec) = store.get(expected).cloned() {
            let old_addr = format_host_endpoint(&old_rec.last_ip, old_rec.quic_port);
            if old_addr != selection.addr
                && store
                    .replace_pin_for_addr(&old_addr, new_record.clone())
                    .is_ok()
            {
                return Ok(());
            }
        }
    }
    store.replace_pin_for_addr(&selection.addr, new_record)?;
    Ok(())
}

fn format_host_endpoint(ip: &str, port: u16) -> String {
    let trimmed = ip.trim();
    if let Ok(ip_addr) = trimmed.parse::<IpAddr>() {
        return SocketAddr::new(ip_addr, port).to_string();
    }
    if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("[{trimmed}]:{port}")
    } else {
        format!("{trimmed}:{port}")
    }
}

// ---------------------------------------------------------------------------
// Controller Stream Dispatchers & Clipboard Tasks
// ---------------------------------------------------------------------------

fn spawn_controller_clipboard_tasks(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    backend: Box<dyn ClipboardBackend>,
    clipboard_enabled: Arc<AtomicBool>,
    poll_interval: Duration,
    cancel: CancellationToken,
) -> (JoinHandle<()>, JoinHandle<()>) {
    let shared = Arc::new(Mutex::new((backend, ClipboardSyncEngine::new())));

    let reader = tokio::spawn({
        let shared = Arc::clone(&shared);
        let enabled = Arc::clone(&clipboard_enabled);
        let cancel = cancel.clone();
        async move {
            let max_bytes = MAX_CLIPBOARD_IMAGE_BYTES + 1024;
            loop {
                let pkt = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    res = read_framed_async::<_, ClipboardPacket>(&mut recv, max_bytes) => {
                        match res {
                            Ok(p) => p,
                            Err(_) => break,
                        }
                    }
                };
                if !enabled.load(Ordering::SeqCst) {
                    continue;
                }
                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                let (b, engine) = &mut *guard;
                if let Err(err) = engine.apply_remote(&pkt, b.as_mut()) {
                    debug!(%err, "failed to apply remote clipboard packet on Controller");
                }
            }
        }
    });

    let writer = tokio::spawn({
        let shared = Arc::clone(&shared);
        let enabled = Arc::clone(&clipboard_enabled);
        async move {
            let max_bytes = MAX_CLIPBOARD_IMAGE_BYTES + 1024;
            let mut ticker = tokio::time::interval(poll_interval.max(Duration::from_millis(10)));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        if !enabled.load(Ordering::SeqCst) {
                            continue;
                        }
                        let maybe_pkt = {
                            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                            let (b, engine) = &mut *guard;
                            engine.poll_local(b.as_mut()).ok().flatten()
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
        }
    });

    (reader, writer)
}

enum ControllerBatchCtrlOp {
    Start {
        batch_id: u64,
        request_id: Option<u64>,
        root_folder_name: String,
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

#[allow(clippy::too_many_arguments)]
async fn run_controller_control_reader(
    session: Arc<ControllerSession>,
    mut recv: quinn::RecvStream,
    ctrl_sender: ControlSender,
    slot_coordinator: TransferSlotCoordinator,
    pending_downloads: Arc<Mutex<PendingDownloadRegistry>>,
    batch_tracker: BatchTracker,
    ping_waiters: PingWaiterMap,
    list_dir_waiters: ListDirWaiterMap,
    outgoing_batch_waiters: BatchWaiterMap,
    outgoing_batch_cancels: Arc<Mutex<HashMap<u64, CancellationToken>>>,
) {
    // Dedicated FIFO batch worker keeps NTFS mkdir/handle checks off Stream #0 so Ping/Pong
    // and input/video control frames never stall behind filesystem I/O while strictly preserving
    // BatchStart -> BatchDir -> BatchComplete ordering.
    let (batch_ctrl_tx, mut batch_ctrl_rx) =
        mpsc::unbounded_channel::<ControllerBatchCtrlOp>();
    let batch_worker = tokio::spawn({
        let session = Arc::clone(&session);
        let ctrl_sender = ctrl_sender.clone();
        let pending_downloads = Arc::clone(&pending_downloads);
        let batch_tracker = batch_tracker.clone();
        async move {
            loop {
                let op = tokio::select! {
                    biased;
                    _ = session.session_cancel.cancelled() => break,
                    res = batch_ctrl_rx.recv() => {
                        let Some(op) = res else { break; };
                        op
                    }
                };
                match op {
                    ControllerBatchCtrlOp::Start {
                        batch_id,
                        request_id,
                        root_folder_name,
                        direction,
                    } => {
                        if direction != TransferDirection::Download {
                            batch_tracker.on_batch_rejected(batch_id);
                            let _ = ctrl_sender.send_nowait(ControlMessage::BatchRejected {
                                batch_id,
                                reason: "Controller only accepts Download BatchStart".into(),
                            });
                            continue;
                        }
                        if !is_host_initiated_id(batch_id) {
                            batch_tracker.on_batch_rejected(batch_id);
                            let _ = ctrl_sender.send_nowait(ControlMessage::BatchRejected {
                                batch_id,
                                reason: "invalid host batch id".into(),
                            });
                            continue;
                        }
                        let Some(req_id) = request_id else {
                            batch_tracker.on_batch_rejected(batch_id);
                            let _ = ctrl_sender.send_nowait(ControlMessage::BatchRejected {
                                batch_id,
                                reason: "UnsolicitedPushNotAllowed".into(),
                            });
                            continue;
                        };
                        let bind_res = pending_downloads
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .bind_batch(req_id, batch_id);
                        match bind_res {
                            Ok(dest_handle) => {
                                let tracker = batch_tracker.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    tracker.on_batch_start(
                                        batch_id,
                                        Some(req_id),
                                        &root_folder_name,
                                        dest_handle,
                                    )
                                })
                                .await;
                                match res {
                                    Ok(Ok(_root_path)) => {
                                        let _ = ctrl_sender
                                            .send_nowait(ControlMessage::BatchReady { batch_id });
                                    }
                                    Ok(Err(err)) => {
                                        batch_tracker.on_batch_rejected(batch_id);
                                        let _ = ctrl_sender.send_nowait(
                                            ControlMessage::BatchRejected {
                                                batch_id,
                                                reason: err.to_string(),
                                            },
                                        );
                                    }
                                    Err(join_err) => {
                                        batch_tracker.on_batch_rejected(batch_id);
                                        let _ = ctrl_sender.send_nowait(
                                            ControlMessage::BatchRejected {
                                                batch_id,
                                                reason: join_err.to_string(),
                                            },
                                        );
                                    }
                                }
                            }
                            Err(reason) => {
                                batch_tracker.on_batch_rejected(batch_id);
                                let _ = ctrl_sender.send_nowait(ControlMessage::BatchRejected {
                                    batch_id,
                                    reason: format!("{reason:?}"),
                                });
                            }
                        }
                    }
                    ControllerBatchCtrlOp::Dir {
                        batch_id,
                        relative_segments,
                    } => {
                        let tracker = batch_tracker.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            tracker.on_batch_dir(batch_id, &relative_segments)
                        })
                        .await;
                    }
                    ControllerBatchCtrlOp::Complete {
                        batch_id,
                        total_offered_files,
                        total_declared_dirs,
                        skipped_entries,
                    } => {
                        if let Some(summary) = batch_tracker.on_batch_complete(
                            batch_id,
                            total_offered_files,
                            total_declared_dirs,
                            skipped_entries,
                        ) {
                            emit_core_event(
                                &session.event_tx,
                                CoreEvent::BatchCompleted(BatchSummary::from_transfer(
                                    Some(session.session_id.clone()),
                                    summary,
                                )),
                            );
                        }
                    }
                }
            }
        }
    });
    loop {
        let msg = tokio::select! {
            biased;
            _ = session.session_cancel.cancelled() => break,
            res = read_framed_async::<_, ControlMessage>(&mut recv, MAX_CONTROL_FRAME_BYTES) => {
                match res {
                    Ok(m) => m,
                    Err(_) => {
                        session.set_closed_state(SessionCloseReason::UserDisconnected);
                        break;
                    }
                }
            }
        };

        match msg {
            ControlMessage::Ping { seq, sent_unix_ms } => {
                let _ = ctrl_sender.send_nowait(ControlMessage::Pong {
                    seq,
                    echoed_unix_ms: sent_unix_ms,
                });
            }
            ControlMessage::Pong { seq, .. } => {
                if let Some((sent_at, tx)) = ping_waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&seq)
                {
                    let rtt = sent_at.elapsed();
                    let rtt_ms = rtt.as_secs_f64() * 1000.0;
                    session.conn.pacer().update_rtt_sample(rtt_ms);
                    {
                        let mut m = session.meta.lock().unwrap_or_else(|e| e.into_inner());
                        m.telemetry.rtt_ms = rtt_ms as f32;
                        m.telemetry.pipeline_latency_ms = m.telemetry.rtt_ms
                            + m.telemetry.capture_ms
                            + m.telemetry.encode_ms
                            + m.telemetry.decode_ms
                            + m.telemetry.present_ms;
                    }
                    let _ = tx.send(rtt);
                }
            }
            ControlMessage::SessionClose { reason } => {
                session.session_cancel.cancel();
                slot_coordinator.close();
                pending_downloads
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear_all();
                session.conn.close(0, b"peer closed session");
                session.set_closed_state(reason);
                break;
            }
            ControlMessage::CaptureStatusChanged(status) => {
                {
                    let mut m = session.meta.lock().unwrap_or_else(|e| e.into_inner());
                    m.capture_status = status;
                }
                emit_core_event(
                    &session.event_tx,
                    CoreEvent::CaptureStatusChanged {
                        session_id: session.session_id.clone(),
                        status,
                    },
                );
            }
            ControlMessage::CursorShapeUpdate {
                shape_hash,
                visible,
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba_lz4,
            } => {
                if let Some(expected_len) = usize::from(width)
                    .checked_mul(usize::from(height))
                    .and_then(|px| px.checked_mul(4))
                {
                    if expected_len <= MAX_CURSOR_BYTES {
                        let mut rgba = vec![0u8; expected_len];
                        let ok = if expected_len == 0 {
                            true
                        } else {
                            lz4_flex::block::decompress_into(&rgba_lz4, &mut rgba)
                                .is_ok_and(|n| n == expected_len)
                        };
                        if ok {
                            emit_core_event(
                                &session.event_tx,
                                CoreEvent::CursorShapeUpdated(CursorShapeEvent {
                                    session_id: session.session_id.clone(),
                                    shape_hash_hex: hex::encode(shape_hash),
                                    visible,
                                    width,
                                    height,
                                    hotspot_x,
                                    hotspot_y,
                                    rgba,
                                }),
                            );
                        }
                    }
                }
            }
            ControlMessage::DirListing {
                request_id,
                current_path,
                entries,
                error,
            } => {
                if let Some(tx) = list_dir_waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&request_id)
                {
                    let res = match &error {
                        None => Ok((current_path.clone(), entries.clone())),
                        Some(err) => Err(err.clone()),
                    };
                    let _ = tx.send(res);
                }
                emit_core_event(
                    &session.event_tx,
                    CoreEvent::DirListingReceived {
                        session_id: session.session_id.clone(),
                        request_id,
                        current_path,
                        entries,
                        error,
                    },
                );
            }
            ControlMessage::FileDownloadRejected { request_id, reason } => {
                pending_downloads
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retire_request(request_id);
                emit_core_event(
                    &session.event_tx,
                    CoreEvent::FileDownloadRejected {
                        session_id: session.session_id.clone(),
                        request_id,
                        reason,
                    },
                );
            }
            ControlMessage::BatchStart {
                batch_id,
                request_id,
                root_folder_name,
                target_dir: _ignored_remote_target_dir,
                direction,
            } => {
                // Controller strictly enforces receiver-owned destination sovereignty:
                // ignores remote `target_dir` and binds ONLY against registered `pending_downloads[request_id]`.
                let _ = batch_ctrl_tx.send(ControllerBatchCtrlOp::Start {
                    batch_id,
                    request_id,
                    root_folder_name,
                    direction,
                });
            }
            ControlMessage::BatchReady { batch_id } => {
                if let Some(tx) = outgoing_batch_waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&batch_id)
                {
                    let _ = tx.send(Ok(()));
                }
            }
            ControlMessage::BatchRejected { batch_id, reason } => {
                if let Some(tx) = outgoing_batch_waiters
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
            } if is_host_initiated_id(batch_id) => {
                let _ = batch_ctrl_tx.send(ControllerBatchCtrlOp::Dir {
                    batch_id,
                    relative_segments,
                });
            }
            ControlMessage::BatchComplete {
                batch_id,
                total_offered_files,
                total_declared_dirs,
                skipped_entries,
            } if is_host_initiated_id(batch_id) => {
                let _ = batch_ctrl_tx.send(ControllerBatchCtrlOp::Complete {
                    batch_id,
                    total_offered_files,
                    total_declared_dirs,
                    skipped_entries,
                });
            }
            ControlMessage::TransferSlotGrant { transfer_id } => {
                slot_coordinator.on_slot_grant(transfer_id);
            }
            ControlMessage::TransferCancel {
                transfer_id,
                batch_id,
            } => {
                if let Some(tid) = transfer_id {
                    batch_tracker.cancel_transfer(tid);
                }
                if let Some(bid) = batch_id {
                    batch_tracker.cancel_batch(bid);
                    if let Some(tok) = outgoing_batch_cancels
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&bid)
                    {
                        tok.cancel();
                    }
                }
            }
            ControlMessage::VideoPipelineState {
                generation,
                active,
                codec,
                applied_fps,
                coded_width,
                coded_height,
                display_id,
                reason,
            } => {
                session.apply_video_pipeline_state(
                    generation,
                    active,
                    codec,
                    applied_fps,
                    coded_width,
                    coded_height,
                    display_id,
                    reason,
                );
            }
            _ => {}
        }
    }
    batch_worker.abort();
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

async fn run_controller_bi_dispatcher(
    session: Arc<ControllerSession>,
    slot_coordinator: TransferSlotCoordinator,
    pending_downloads: Arc<Mutex<PendingDownloadRegistry>>,
    batch_tracker: BatchTracker,
    progress_tx: mpsc::Sender<sl_transfer::TransferProgressEvent>,
) {
    loop {
        let accepted = tokio::select! {
            biased;
            _ = session.session_cancel.cancelled() => break,
            res = session.conn.accept_typed_bi() => res,
        };
        let (kind, mut send, mut recv) = match accepted {
            Ok(s) => s,
            Err(ref err) if is_stream_local_accept_err(err) => {
                debug!(%err, "ignoring stream-local incoming bi accept error on Controller");
                continue;
            }
            Err(_) => break,
        };

        if kind != StreamKind::FileTransfer {
            let _ = send.reset(STREAM_ERR_REJECTED.into());
            let _ = recv.stop(STREAM_ERR_REJECTED.into());
            continue;
        }

        let session = Arc::clone(&session);
        let slot_coordinator = slot_coordinator.clone();
        let pending_downloads = Arc::clone(&pending_downloads);
        let batch_tracker = batch_tracker.clone();
        let progress_tx = progress_tx.clone();
        tokio::spawn(async move {
            let Ok(offer) = read_file_offer(&mut recv).await else {
                return;
            };
            if offer.direction != TransferDirection::Download
                || !is_host_initiated_id(offer.transfer_id)
                || offer.batch_id.is_some_and(|bid| !is_host_initiated_id(bid))
            {
                let _ = reject_file_offer(&mut send, FileRejectReason::UnauthorizedTarget).await;
                return;
            }

            let Some(slot_claim) = slot_coordinator.claim_incoming_slot(offer.transfer_id) else {
                let _ = reject_file_offer(&mut send, FileRejectReason::CapacityExceeded).await;
                return;
            };

            // Receiver-owned destination sovereignty: ALWAYS ignore `offer.target_dir`!
            let (dest_handle, cancel) = if let Some(batch_id) = offer.batch_id {
                match batch_tracker
                    .wait_or_bind_batch_file(batch_id, offer.transfer_id, BATCH_READY_TIMEOUT)
                    .await
                {
                    Ok(handle) => {
                        let cancel = batch_tracker
                            .token_for_transfer(offer.transfer_id)
                            .unwrap_or_else(|| session.session_cancel.child_token());
                        (handle, cancel)
                    }
                    Err(reason) => {
                        let _ = reject_file_offer(&mut send, reason).await;
                        return;
                    }
                }
            } else {
                let Some(req_id) = offer.request_id else {
                    let _ =
                        reject_file_offer(&mut send, FileRejectReason::UnsolicitedPushNotAllowed)
                            .await;
                    return;
                };
                let bind = pending_downloads
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .bind_single_file(req_id, offer.transfer_id);
                match bind {
                    Ok(handle) => {
                        let cancel = session.session_cancel.child_token();
                        batch_tracker.register_standalone_transfer(
                            TransferDirection::Download,
                            offer.transfer_id,
                            cancel.clone(),
                        );
                        (handle, cancel)
                    }
                    Err(reason) => {
                        let _ = reject_file_offer(&mut send, reason).await;
                        return;
                    }
                }
            };

            let batch_id = offer.batch_id;
            let transfer_id = offer.transfer_id;
            let res = TransferEngine::receive_file_stream(
                send,
                recv,
                offer,
                dest_handle,
                cancel,
                Some(progress_tx),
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
                    batch_tracker.on_batch_file_terminal(bid, transfer_id, terminal_state)
                {
                    emit_core_event(
                        &session.event_tx,
                        CoreEvent::BatchCompleted(BatchSummary::from_transfer(
                            Some(session.session_id.clone()),
                            summary,
                        )),
                    );
                }
            } else {
                pending_downloads
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retire_single_file(transfer_id);
                batch_tracker
                    .remove_standalone_transfer(TransferDirection::Download, transfer_id);
            }
        });
    }
}

fn validate_hw_video_packet(
    packet: &HwVideoPacket,
    applied_fps_for_gen: u16,
    accepted_profiles: &[AvcProfileSpec],
    supported_modes: &[HwVideoModeCap],
) -> Result<(), String> {
    if packet.codec != VideoCodecKind::H264 {
        return Err(format!("unsupported HW codec: {:?}", packet.codec));
    }
    if packet.width == 0 || packet.height == 0 {
        return Err(format!(
            "invalid HW packet dimensions {}x{}",
            packet.width, packet.height
        ));
    }
    if packet.data.is_empty() || packet.data.len() > MAX_HW_VIDEO_PAYLOAD_BYTES {
        return Err(format!(
            "HW packet payload size {} out of bounds (1..={MAX_HW_VIDEO_PAYLOAD_BYTES})",
            packet.data.len()
        ));
    }
    if let Some(cfg) = packet.codec_config.as_deref() {
        if cfg.len() > MAX_CODEC_CONFIG_BYTES {
            return Err(format!(
                "HW packet codec_config size {} exceeds {MAX_CODEC_CONFIG_BYTES}",
                cfg.len()
            ));
        }
    }
    validate_avcc_payload(&packet.data, packet.is_keyframe)?;
    if packet.is_keyframe || packet.codec_config.is_some() {
        let avcc = packet
            .codec_config
            .as_deref()
            .ok_or_else(|| "HW keyframe is missing ISO avcC codec_config".to_string())?;
        let sps = parse_avcc_sps_info(avcc)?;
        if (sps.coded_width, sps.coded_height) != (packet.width, packet.height) {
            return Err(format!(
                "SPS coded dimensions {}x{} disagree with packet {}x{}",
                sps.coded_width, sps.coded_height, packet.width, packet.height
            ));
        }
        if !profile_matches_accepted(&sps, accepted_profiles) {
            return Err(format!(
                "SPS profile {:02x}/{:02x}/{:02x} rejected by controller accepted_profiles",
                sps.profile_idc, sps.constraint_flags, sps.level_idc
            ));
        }
        if !mode_fits_caps(
            sps.coded_width,
            sps.coded_height,
            applied_fps_for_gen,
            supported_modes,
        ) {
            return Err(format!(
                "SPS mode {}x{}@{}fps outside controller supported_modes",
                sps.coded_width, sps.coded_height, applied_fps_for_gen
            ));
        }
    }
    Ok(())
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum MediaGenDecision {
    Authorized,
    StaleOrRejected,
    AwaitControl,
}

fn check_media_gen_locked(
    st: &mut MediaPipelineState,
    generation: u32,
    expected_kind: VideoPipelineKind,
) -> MediaGenDecision {
    if generation == 0 {
        return MediaGenDecision::StaleOrRejected;
    }
    match expected_kind {
        VideoPipelineKind::Tile => {
            if st.active_pipeline == VideoPipelineKind::Tile && st.committed_gen == 0 {
                // Sole explicit exception: initial Tile generation == 1 may proceed before
                // VideoPipelineState arrives. All gen > 1 streams require control confirmation.
                if generation == 1 {
                    st.committed_gen = 1;
                    MediaGenDecision::Authorized
                } else {
                    MediaGenDecision::AwaitControl
                }
            } else if st.active_pipeline == VideoPipelineKind::Tile
                && generation == st.committed_gen
            {
                MediaGenDecision::Authorized
            } else if generation < st.committed_gen
                || (generation == st.committed_gen
                    && st.active_pipeline != VideoPipelineKind::Tile)
                || st.pending_candidate.as_ref().is_some_and(|c| {
                    c.generation == generation && c.meta.active != VideoPipelineKind::Tile
                })
            {
                MediaGenDecision::StaleOrRejected
            } else {
                MediaGenDecision::AwaitControl
            }
        }
        VideoPipelineKind::HwH264 => {
            if generation < st.min_accepted_hw_gen {
                return MediaGenDecision::StaleOrRejected;
            }
            let authorized = (st.active_pipeline == VideoPipelineKind::HwH264
                && generation == st.committed_gen)
                || st.pending_candidate.as_ref().is_some_and(|c| {
                    c.generation == generation && c.meta.active == VideoPipelineKind::HwH264
                });
            if authorized {
                MediaGenDecision::Authorized
            } else if generation <= st.committed_gen
                || st
                    .pending_candidate
                    .as_ref()
                    .is_some_and(|c| c.generation >= generation)
            {
                MediaGenDecision::StaleOrRejected
            } else {
                MediaGenDecision::AwaitControl
            }
        }
    }
}

struct EarlyMediaWaiterGuard {
    media_pipeline: Arc<Mutex<MediaPipelineState>>,
    pipeline_state_notify: Arc<Notify>,
    my_id: u64,
}

impl Drop for EarlyMediaWaiterGuard {
    fn drop(&mut self) {
        let mut st = self
            .media_pipeline
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if st.owner_stream_id == Some(self.my_id) {
            st.owner_stream_id = None;
            drop(st);
            self.pipeline_state_notify.notify_waiters();
        }
    }
}

/// Handles bidirectional media-before-control ordering (`F-001`/`F-003`):
/// If a `VideoUni` (`gen > 1`) or `HwVideoUni` stream delivers a newer generation slightly ahead of
/// `ControlMessage::VideoPipelineState(generation)`, hold at most 1 strictly single-owner pending
/// early-media waiter for up to 500 ms until `VideoPipelineState` confirms it; immediately reject
/// any 2nd concurrent early waiter.
async fn wait_for_media_generation_confirmation(
    session: &ControllerSession,
    generation: u32,
    expected_kind: VideoPipelineKind,
) -> bool {
    let guard = {
        let mut st = session
            .media_pipeline
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match check_media_gen_locked(&mut st, generation, expected_kind) {
            MediaGenDecision::Authorized => return true,
            MediaGenDecision::StaleOrRejected => return false,
            MediaGenDecision::AwaitControl => {
                if st.owner_stream_id.is_some() {
                    return false;
                }
                let my_id = st.next_early_waiter_id;
                st.next_early_waiter_id = st.next_early_waiter_id.wrapping_add(1).max(1);
                st.owner_stream_id = Some(my_id);
                EarlyMediaWaiterGuard {
                    media_pipeline: Arc::clone(&session.media_pipeline),
                    pipeline_state_notify: Arc::clone(&session.pipeline_state_notify),
                    my_id,
                }
            }
        }
    };

    let deadline = tokio::time::Instant::now() + PENDING_MEDIA_ORDER_TIMEOUT;
    let confirmed = loop {
        let notified = session.pipeline_state_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let status = {
            let mut st = session
                .media_pipeline
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match check_media_gen_locked(&mut st, generation, expected_kind) {
                MediaGenDecision::Authorized => Some(true),
                MediaGenDecision::StaleOrRejected => Some(false),
                MediaGenDecision::AwaitControl => None,
            }
        };
        if let Some(res) = status {
            break res;
        }

        tokio::select! {
            biased;
            _ = session.session_cancel.cancelled() => break false,
            _ = &mut notified => {}
            _ = tokio::time::sleep_until(deadline) => break false,
        }
    };

    drop(guard);
    confirmed
}

async fn run_controller_hw_queue_maintenance(
    session: Arc<ControllerSession>,
    ctrl_sender: ControlSender,
) {
    loop {
        let notified = session.hw_maintenance_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let (to_send, next_deadline) = {
            let mut st = session
                .media_pipeline
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let mut req_to_send: Option<u32> = None;

            if let Some(front) = st.hw_queue.front() {
                let expiry_at = front.enqueued_at + MAX_HW_QUEUE_AGE;
                if now >= expiry_at {
                    let expired_gen = front.packet.generation;
                    st.flush_hw_queue();
                    st.min_accepted_hw_gen =
                        st.min_accepted_hw_gen.max(expired_gen.saturating_add(1));
                    req_to_send = st.schedule_hw_rollover_request(expired_gen);
                }
            }

            if req_to_send.is_none() {
                if let Some(pending_gen) = st.pending_rollover_gen {
                    let superseded_by_tile = st.active_pipeline == VideoPipelineKind::Tile
                        && st.pending_candidate.is_none();
                    let superseded_by_newer_gen = st.committed_gen > pending_gen
                        || st
                            .pending_candidate
                            .as_ref()
                            .is_some_and(|c| c.generation > pending_gen);
                    if superseded_by_tile || superseded_by_newer_gen {
                        st.pending_rollover_gen = None;
                    } else if st.should_send_throttled_keyframe_req() {
                        st.pending_rollover_gen = None;
                        req_to_send = Some(pending_gen);
                    }
                }
            }

            let mut next_dl: Option<Instant> = None;
            if let Some(front) = st.hw_queue.front() {
                let exp = front.enqueued_at + MAX_HW_QUEUE_AGE;
                next_dl = Some(next_dl.map_or(exp, |d| d.min(exp)));
            }
            if st.pending_rollover_gen.is_some() {
                let throttle_dl = st
                    .last_keyframe_req_at
                    .map_or(now, |prev| prev + KEYFRAME_REQUEST_THROTTLE);
                next_dl = Some(next_dl.map_or(throttle_dl, |d| d.min(throttle_dl)));
            }
            (req_to_send, next_dl)
        };

        if let Some(gen) = to_send {
            if ctrl_sender
                .send_nowait(ControlMessage::RequestKeyframe { generation: gen })
                .is_err()
            {
                break;
            }
            continue;
        }

        tokio::select! {
            biased;
            _ = session.session_cancel.cancelled() => break,
            _ = &mut notified => {}
            _ = async {
                if let Some(dl) = next_deadline {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(dl)).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
}

async fn run_controller_uni_dispatcher(
    session: Arc<ControllerSession>,
    ctrl_sender: ControlSender,
) {
    loop {
        let accepted = tokio::select! {
            biased;
            _ = session.session_cancel.cancelled() => break,
            res = session.conn.accept_typed_uni() => res,
        };
        let (kind, mut recv) = match accepted {
            Ok(s) => s,
            Err(ref err) if is_stream_local_accept_err(err) => {
                debug!(%err, "ignoring stream-local incoming uni accept error on Controller");
                continue;
            }
            Err(_) => break,
        };

        match kind {
            StreamKind::VideoUni => {
                let session = Arc::clone(&session);
                let ctrl_sender = ctrl_sender.clone();
                tokio::spawn(async move {
                    loop {
                        let packet = tokio::select! {
                            biased;
                            _ = session.session_cancel.cancelled() => break,
                            res = read_framed_async::<_, VideoFramePacket>(&mut recv, MAX_VIDEO_FRAME_BYTES) => {
                                match res {
                                    Ok(pkt) => pkt,
                                    Err(_) => break,
                                }
                            }
                        };

                        let generation = packet.generation;
                        let frame_seq = packet.frame_seq;
                        let capture_ms = packet.capture_ms;
                        let encode_ms = packet.encode_ms;

                        if !wait_for_media_generation_confirmation(
                            &session,
                            generation,
                            VideoPipelineKind::Tile,
                        )
                        .await
                        {
                            let _ = recv.stop(0u32.into());
                            break;
                        }

                        let fb = Arc::clone(&session.framebuffer);
                        let active_gen = Arc::clone(&session.active_video_generation);
                        let last_seq = Arc::clone(&session.last_frame_seq);
                        let apply_res = tokio::task::spawn_blocking(move || {
                            let t0 = Instant::now();
                            let mut guard = fb.lock().unwrap_or_else(|e| e.into_inner());
                            let outcome = guard.apply_frame(&packet);
                            let decode_ms = t0.elapsed().as_secs_f32() * 1000.0;
                            if matches!(outcome, Ok(ApplyOutcome::Applied)) {
                                let cur_gen = active_gen.load(Ordering::Acquire);
                                let cur_seq = last_seq.load(Ordering::Acquire);
                                if generation > cur_gen {
                                    active_gen.store(generation, Ordering::Release);
                                    last_seq.store(frame_seq, Ordering::Release);
                                } else if generation == cur_gen && frame_seq >= cur_seq {
                                    last_seq.store(frame_seq, Ordering::Release);
                                }
                            }
                            (outcome, decode_ms)
                        })
                        .await;

                        match apply_res {
                            Ok((Ok(ApplyOutcome::IgnoredStaleGeneration), _)) => {
                                // Retired stream from an older generation: ignore without sending VideoAck!
                                let _ = recv.stop(0u32.into());
                                break;
                            }
                            Ok((Ok(ApplyOutcome::Applied), decode_ms)) => {
                                session.conn.pacer().notify_interactive_activity();

                                let (telemetry_snapshot, should_emit_telemetry) = {
                                    let mut m = session.meta.lock().unwrap_or_else(|e| e.into_inner());
                                    m.telemetry.capture_ms = capture_ms;
                                    m.telemetry.encode_ms = encode_ms;
                                    m.telemetry.decode_ms = decode_ms;
                                    m.telemetry.rtt_ms = session.conn.rtt_ms() as f32;
                                    m.fps_window_frames += 1;
                                    let now = Instant::now();
                                    let elapsed = now.saturating_duration_since(m.fps_window_start);
                                    if elapsed >= TELEMETRY_HEARTBEAT_INTERVAL {
                                        m.telemetry.fps =
                                            m.fps_window_frames as f32 / elapsed.as_secs_f32();
                                        m.fps_window_frames = 0;
                                        m.fps_window_start = now;
                                    }
                                    m.telemetry.pipeline_latency_ms = m.telemetry.rtt_ms
                                        + m.telemetry.capture_ms
                                        + m.telemetry.encode_ms
                                        + m.telemetry.decode_ms
                                        + m.telemetry.present_ms;
                                    let due = frame_seq == 1
                                        || m.last_telemetry_emit.is_none_or(|prev| {
                                            now.saturating_duration_since(prev)
                                                >= TELEMETRY_HEARTBEAT_INTERVAL
                                        });
                                    if due {
                                        m.last_telemetry_emit = Some(now);
                                    }
                                    (m.telemetry, due)
                                };

                                session.framebuffer_notify.notify_waiters();

                                if !session.video_ack_paused.load(Ordering::SeqCst)
                                    && generation >= session.active_video_generation.load(Ordering::Acquire)
                                {
                                    let _ = ctrl_sender.send_nowait(ControlMessage::VideoAck {
                                        generation,
                                        frame_seq,
                                    });
                                }

                                if should_emit_telemetry {
                                    emit_core_event(
                                        &session.event_tx,
                                        CoreEvent::TelemetryUpdated {
                                            session_id: session.session_id.clone(),
                                            telemetry: telemetry_snapshot,
                                        },
                                    );
                                }
                            }
                            Ok((Err(err), _)) => {
                                warn!(%err, generation, "ClientFramebuffer rejected video frame; requesting keyframe");
                                let _ = ctrl_sender.send_nowait(ControlMessage::RequestKeyframe {
                                    generation,
                                });
                            }
                            Err(join_err) => {
                                warn!(%join_err, "video decode task panicked");
                                break;
                            }
                        }
                    }
                });
            }
            StreamKind::HwVideoUni => {
                let session = Arc::clone(&session);
                tokio::spawn(async move {
                    loop {
                        // Strict pre-allocation wire cap (`MAX_HW_VIDEO_WIRE_BYTES`) before deserializing (`F-008`).
                        let packet = tokio::select! {
                            biased;
                            _ = session.session_cancel.cancelled() => break,
                            res = read_framed_async::<_, HwVideoPacket>(&mut recv, MAX_HW_VIDEO_WIRE_BYTES) => {
                                match res {
                                    Ok(pkt) => pkt,
                                    Err(_) => break,
                                }
                            }
                        };

                        let generation = packet.generation;
                        if !wait_for_media_generation_confirmation(
                            &session,
                            generation,
                            VideoPipelineKind::HwH264,
                        )
                        .await
                        {
                            let _ = recv.stop(0u32.into());
                            break;
                        }

                        if let Err(err) = session.validate_and_enqueue_hw_packet(packet) {
                            debug!(%err, generation, "rejected or dropped incoming HwVideoPacket");
                            let still_current = {
                                let st = session
                                    .media_pipeline
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                generation >= st.min_accepted_hw_gen
                                    && ((st.active_pipeline == VideoPipelineKind::HwH264
                                        && generation == st.committed_gen)
                                        || st.pending_candidate.as_ref().is_some_and(|c| {
                                            c.generation == generation
                                                && c.meta.active == VideoPipelineKind::HwH264
                                        }))
                            };
                            if !still_current {
                                let _ = recv.stop(0u32.into());
                                break;
                            }
                        }
                    }
                });
            }
            _ => {
                let _ = recv.stop(STREAM_ERR_REJECTED.into());
            }
        }
    }
}

async fn run_controller_telemetry_heartbeat(session: Arc<ControllerSession>) {
    let mut ticker = tokio::time::interval(TELEMETRY_HEARTBEAT_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip immediate t=0 tick so initial activation settles before periodic heartbeats start.
    ticker.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = session.session_cancel.cancelled() => break,
            _ = ticker.tick() => {
                // Measure RTT continuously even on static screens (without tripping interactive
                // bulk-transfer throttling during idle file transfers).
                let _ = session
                    .ping_inner(HEARTBEAT_PING_TIMEOUT, false)
                    .await;

                if session.session_cancel.is_cancelled() {
                    break;
                }

                let maybe_snapshot = {
                    let mut m = session.meta.lock().unwrap_or_else(|e| e.into_inner());
                    let now = Instant::now();
                    let fps_elapsed = now.saturating_duration_since(m.fps_window_start);
                    if fps_elapsed >= TELEMETRY_HEARTBEAT_INTERVAL {
                        m.telemetry.fps =
                            m.fps_window_frames as f32 / fps_elapsed.as_secs_f32();
                        m.fps_window_frames = 0;
                        m.fps_window_start = now;
                    }
                    if m.telemetry.rtt_ms <= 0.0 {
                        m.telemetry.rtt_ms = session.conn.rtt_ms() as f32;
                    }
                    m.telemetry.pipeline_latency_ms = m.telemetry.rtt_ms
                        + m.telemetry.capture_ms
                        + m.telemetry.encode_ms
                        + m.telemetry.decode_ms
                        + m.telemetry.present_ms;
                    let due = m.last_telemetry_emit.is_none_or(|prev| {
                        now.saturating_duration_since(prev) >= TELEMETRY_HEARTBEAT_INTERVAL
                    });
                    if due {
                        m.last_telemetry_emit = Some(now);
                        Some(m.telemetry)
                    } else {
                        None
                    }
                };

                if let Some(telemetry) = maybe_snapshot {
                    emit_core_event(
                        &session.event_tx,
                        CoreEvent::TelemetryUpdated {
                            session_id: session.session_id.clone(),
                            telemetry,
                        },
                    );
                }
            }
        }
    }
}
