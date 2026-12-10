pub mod clock;
pub mod controller;
pub mod controller_runtime;
pub mod events;
pub mod host;
pub mod host_runtime;
pub mod preferences;
pub mod runtime;

pub use clock::{Clock, ManualClock, SystemClock};
pub use controller::{
    ControllerConfig, ControllerSession, MAX_HW_QUEUE_AGE, MAX_HW_QUEUE_BYTES,
    MAX_HW_QUEUE_PACKETS,
};
pub use controller_runtime::{ControllerRuntime, ControllerRuntimeHooks};
pub use events::{
    ActiveIncomingSessionInfo, BatchSummary, ControllerSessionState, CoreEvent, CursorShapeEvent,
    DiscoveredPeerInfo, HostApprovalDecision, HostApprovalRequest, HostConfirmAction,
    HostDaemonSnapshot, HostIdentityPrompt, HostIdentityPromptKind, KnownHostInfo,
    LocalDeviceInfo, PortFallbackNotice, RawDiscoveredPeer, TransferItemState,
    TransferProgressEvent, TrustedPeerInfo,
};
pub use host::{
    HostBackends, HostService, HostServiceConfig, HwVideoFactory, DEFAULT_HW_CANDIDATE_TIMEOUT,
    KEYFRAME_ACK_MIN_MS, KEYFRAME_MIN_RATE_BPS, KEYFRAME_NO_PROGRESS_MS, MAX_PENDING_REQUESTS,
    MAX_QUIC_VIDEO_INFLIGHT, ORDINARY_DELTA_STALL_MS, PENDING_EXPIRY_MS,
    PENDING_REJECT_COOLDOWN_MS,
};
pub use host_runtime::{HostDaemonRuntime, HostRuntimeHooks};
pub use preferences::{normalize_scale_mode, AppPreferences, PreferencesPatch};
pub use runtime::{CoreRuntime, CoreRuntimeHooks, HostBackendFactory, HostBackendTuple};

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol error: {0}")]
    Protocol(#[from] sl_protocol::ProtocolError),
    #[error("identity error: {0}")]
    Identity(#[from] sl_identity::IdentityError),
    #[error("transport error: {0}")]
    Transport(#[from] sl_transport::TransportError),
    #[error("capture error: {0}")]
    Capture(#[from] sl_capture::CaptureError),
    #[error("input error: {0}")]
    Input(#[from] sl_input::InputError),
    #[error("clipboard error: {0}")]
    Clipboard(#[from] sl_clipboard::ClipboardError),
    #[error("codec error: {0}")]
    Codec(#[from] sl_codec::CodecError),
    #[error("transfer error: {0}")]
    Transfer(#[from] sl_transfer::TransferError),
    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("session not found: {0}")]
    SessionNotFound(String),
    #[error("approval request not found or expired: {0}")]
    RequestNotFound(u64),
    #[error("invalid state: {0}")]
    InvalidState(String),
    #[error("host unavailable: {0}")]
    HostUnavailable(String),
    #[error("invalid address: {0}")]
    InvalidAddress(String),
    #[error("不能连接并控制本机自身")]
    SelfConnectionNotAllowed,
}
