pub mod batch;
pub mod engine;
pub mod publish;
pub mod roots;

pub use batch::{
    is_controller_initiated_id, is_host_initiated_id, BatchSummary, BatchTracker,
    PendingDownloadRegistry,
};
pub use engine::{
    read_file_offer, reject_file_offer, CancellationToken, IncomingSlotClaimGuard,
    TransferEngine, TransferItemState, TransferProgressEvent, TransferSlotCoordinator,
    TransferSlotPermit, DEFAULT_MAX_CONCURRENT_FILE_STREAMS,
};
pub use publish::{AuthorizedDirHandle, StagedFile};
pub use roots::{AllowedRootsPolicy, FolderWalkResult};

use sl_protocol::FileRejectReason;

#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol error: {0}")]
    Protocol(#[from] sl_protocol::ProtocolError),
    #[error("transport error: {0}")]
    Transport(#[from] sl_transport::TransportError),
    #[error("invalid path: {0}")]
    InvalidPath(String),
    #[error("unauthorized path outside allowed roots: {0}")]
    UnauthorizedPath(String),
    #[error("non-regular file rejected: {0}")]
    NonRegularFile(String),
    #[error("symlink or reparse point rejected: {0}")]
    SymlinkRejected(String),
    #[error("directory confinement boundary escaped or redirected: {0}")]
    BoundaryEscape(String),
    #[error("atomic publish collision retry limit exhausted for {0}")]
    PublishExhausted(String),
    #[error("target filesystem does not support atomic no-replace publish: {0}")]
    PublishUnsupported(String),
    #[error("SHA-256 verification failed")]
    Sha256Mismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
    #[error("transfer size mismatch: expected {expected} bytes, got {actual} bytes")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("file offer rejected by peer: {0:?}")]
    OfferRejected(FileRejectReason),
    #[error("transfer cancelled")]
    Cancelled,
    #[error("unknown batch id: {0}")]
    BatchNotFound(u64),
    #[error("batch rejected: {0}")]
    BatchRejected(String),
    #[error("operation timed out: {0}")]
    Timeout(String),
    #[error("invalid transfer state: {0}")]
    InvalidState(String),
    #[error("stream closed unexpectedly: {0}")]
    StreamClosed(String),
}
