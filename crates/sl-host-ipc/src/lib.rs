pub mod client;
pub mod paths;
pub mod protocol;
pub mod server;
pub mod service;

pub use client::{
    HostClientNotification, HostIpcClient, HostIpcConnection, HostIpcStreamItem,
};
pub use paths::{
    absolutize_config_dir, acquire_hostd_lock, choose_unix_socket_path_for_test,
    default_config_dir, find_companion_binary, hostd_lock_path, ipc_metadata_path,
    is_hostd_lock_held, paths_equal, resolve_config_dir, APP_IDENTIFIER,
};
#[cfg(unix)]
pub use paths::resolve_unix_socket_path;
pub use protocol::{
    constant_time_eq, read_ipc_frame, read_ipc_metadata, write_ipc_frame,
    write_ipc_metadata_atomic, HostIpcEvent, IpcClientFrame, IpcClientKind, IpcEndpoint,
    IpcMetadata, IpcRequest, IpcResponsePayload, IpcServerFrame, IPC_AUTH_TIMEOUT,
    IPC_PROTOCOL_VERSION, MAX_IPC_FRAME_BYTES,
};
pub use server::{ApprovalWakeupHook, HostIpcServer};
pub use service::{ServiceManager, ServiceMechanism, ServiceStatus};

#[derive(Debug, thiserror::Error)]
pub enum HostIpcError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("core error: {0}")]
    Core(String),
    #[error("host daemon is already running for this config directory")]
    AlreadyRunning,
    #[error("host daemon is not running")]
    NotRunning,
    #[error("authentication failed: {0}")]
    AuthFailed(String),
    #[error("IPC protocol version mismatch: expected {expected}, got {actual}")]
    ProtocolMismatch { expected: u32, actual: u32 },
    #[error("IPC frame too large: {0} bytes exceeds limit")]
    FrameTooLarge(usize),
    #[error("IPC operation timed out")]
    Timeout,
    #[error("IPC connection closed")]
    Disconnected,
    #[error("invalid IPC path or endpoint: {0}")]
    InvalidPath(String),
    #[error("host daemon service error: {0}")]
    Service(String),
}

impl From<sl_core::CoreError> for HostIpcError {
    fn from(err: sl_core::CoreError) -> Self {
        Self::Core(err.to_string())
    }
}
