pub mod arboard_backend;
pub mod state;

pub use arboard_backend::ArboardClipboard;
pub use state::{compute_clipboard_sha256, ClipboardSyncEngine, MockClipboard, PendingRemoteWrite};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardContent {
    Empty,
    Text(String),
    ImageRgba {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ClipboardError {
    #[error("clipboard text exceeds maximum size ({size} > {max} bytes)")]
    TextTooLarge { size: usize, max: usize },
    #[error("clipboard image exceeds maximum size ({size} > {max} bytes)")]
    ImageTooLarge { size: usize, max: usize },
    #[error("clipboard image dimensions invalid: {width}x{height} for {actual} bytes")]
    InvalidImageDimensions {
        width: u32,
        height: u32,
        actual: usize,
    },
    #[error("clipboard text payload is not valid UTF-8: {0}")]
    InvalidUtf8(String),
    #[error("clipboard payload SHA-256 mismatch")]
    HashMismatch,
    #[error("clipboard backend error: {0}")]
    Backend(String),
}

pub trait ClipboardBackend: Send {
    fn read(&mut self) -> Result<(ClipboardContent, Option<u64>), ClipboardError>;
    fn write(&mut self, content: &ClipboardContent) -> Result<Option<u64>, ClipboardError>;
}
