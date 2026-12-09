pub mod encoder;
pub mod framebuffer;
pub mod tile;

pub use encoder::TileEncoder;
pub use framebuffer::{ApplyOutcome, ClientFramebuffer};
pub use sl_protocol::{
    SLVF_FLAG_FULL_SNAPSHOT, SLVF_FLAG_GENERATION_CHANGED, SLVF_HEADER_BYTES, SLVF_MAGIC,
};

pub const TILE_SIZE: u32 = 64;
pub const LOSSY_MOTION_RATIO_THRESHOLD: f32 = 0.45;
pub const SETTLE_DIRTY_RATIO_THRESHOLD: f32 = 0.10;
pub const SETTLE_ELAPSED_MS: u64 = 120;
pub const SETTLE_MIN_TICKS: u32 = 2;
pub const REFINEMENT_TILES_PER_TICK: usize = 64;
pub const CRISP_TEXT_MAX_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_FRAMEBUFFER_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("invalid frame dimensions: {width}x{height}")]
    InvalidDimensions { width: u16, height: u16 },
    #[error("invalid RGBA buffer length: expected {expected} bytes, got {actual}")]
    InvalidBufferLength { expected: usize, actual: usize },
    #[error("frame dimension arithmetic overflow")]
    DimensionOverflow,
    #[error("frame exceeds maximum framebuffer size: {bytes} bytes > {max} bytes")]
    FrameTooLarge { bytes: usize, max: usize },
    #[error("tile count {count} exceeds maximum {max}")]
    TooManyTiles { count: usize, max: usize },
    #[error("tile ({x},{y} {w}x{h}) out of bounds for frame {frame_width}x{frame_height}")]
    TileOutOfBounds {
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        frame_width: u16,
        frame_height: u16,
    },
    #[error(
        "keyframe required to initialize or reset framebuffer (generation {generation}, {width}x{height})"
    )]
    KeyframeRequired {
        generation: u32,
        width: u16,
        height: u16,
    },
    #[error("LZ4 decode failed: {0}")]
    Lz4DecodeFailed(String),
    #[error("LZ4 decoded byte length mismatch: expected {expected}, got {actual}")]
    Lz4LengthMismatch { expected: usize, actual: usize },
    #[error("JPEG encode failed: {0}")]
    JpegEncodeFailed(String),
    #[error("JPEG decode failed: {0}")]
    JpegDecodeFailed(String),
    #[error(
        "JPEG header dimensions {actual_w}x{actual_h} do not match tile {expected_w}x{expected_h}"
    )]
    JpegDimensionMismatch {
        expected_w: u16,
        expected_h: u16,
        actual_w: usize,
        actual_h: usize,
    },
}
