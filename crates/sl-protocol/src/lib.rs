pub mod bridge;
pub mod framing;
pub mod messages;
pub mod path;

pub use bridge::{
    decode_slhv_packet, decode_ws_client_packet, encode_slhv_packet, encode_ws_client_packet,
    SlhvHeader, WsClientPacket, SLHV_FLAG_GENERATION_CHANGED, SLHV_FLAG_KEYFRAME,
    SLHV_HEADER_BYTES, SLHV_MAGIC, SLVF_FLAG_FULL_SNAPSHOT, SLVF_FLAG_GENERATION_CHANGED,
    SLVF_HEADER_BYTES, SLVF_MAGIC, WS_OPCODE_ACK, WS_OPCODE_HW_ACK, WS_OPCODE_KEY_EVENT,
    WS_OPCODE_MOUSE_BUTTON, WS_OPCODE_MOUSE_SCROLL, WS_OPCODE_POINTER_MOVE,
    WS_OPCODE_PRESENT_STATS, WS_OPCODE_RELEASE_ALL_KEYS, WS_OPCODE_TEXT_INPUT,
};
pub use framing::{decode_frame, encode_frame, read_framed_async, write_framed_async};
pub use messages::{
    AuthDecision, AuthHello, AvcProfileSpec, CaptureStatus, ClipboardKind, ClipboardPacket,
    ControlMessage, DeviceId, DirEntry, DiscoveryBeacon, DisplayInfo, DownloadKind, FileAccept,
    FileFinish, FileOffer, FileRejectReason, HostCapabilities, HostInfo, HwVideoModeCap,
    HwVideoPacket, MouseButton, OsKind, PermissionReport, PhysicalKeyCode, PointerDatagram,
    QualityMode, RejectReason, ResolutionPreset, SessionCloseReason, SessionTelemetry, ShortcutId,
    SkippedEntry, StreamKind, TargetFps, TileEncoding, TransferDirection, VideoCodecKind,
    VideoFramePacket, VideoPipelineKind, VideoTile,
};
pub use path::validate_relative_segments;

pub const PROTOCOL_VERSION: u16 = 2;
pub const DEFAULT_QUIC_PORT: u16 = 27890;
pub const DEFAULT_DISCOVERY_PORT: u16 = 27891;
pub const DISCOVERY_MULTICAST_V4: &str = "239.255.42.99";

pub const MAX_CONTROL_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_VIDEO_FRAME_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_HW_VIDEO_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CODEC_CONFIG_BYTES: usize = 4096;
pub const MAX_HW_VIDEO_WIRE_BYTES: usize =
    MAX_HW_VIDEO_PAYLOAD_BYTES + MAX_CODEC_CONFIG_BYTES + 4096;
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_TEXT_INPUT_BYTES: usize = 4096;
pub const FILE_CHUNK_BYTES: usize = 256 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("invalid stream kind: 0x{0:02x}")]
    InvalidStreamKind(u8),
    #[error("invalid mouse button: {0}")]
    InvalidMouseButton(u8),
    #[error("invalid device id: {0}")]
    InvalidDeviceId(String),
    #[error("frame too large: {size} bytes exceeds limit {max} bytes")]
    FrameTooLarge { size: usize, max: usize },
    #[error("truncated frame: expected {expected} bytes, got {actual}")]
    TruncatedFrame { expected: usize, actual: usize },
    #[error("unexpected trailing bytes in frame: {0} extra bytes")]
    TrailingBytes(usize),
    #[error("serialization error: {0}")]
    Serialization(#[from] postcard::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid bridge packet opcode: 0x{0:02x}")]
    InvalidBridgeOpcode(u8),
    #[error("invalid bridge packet: {0}")]
    InvalidBridgePacket(String),
    #[error("invalid utf-8 in text input: {0}")]
    InvalidUtf8(#[from] std::str::Utf8Error),
    #[error("text input too large: {size} bytes exceeds limit {max} bytes")]
    TextInputTooLarge { size: usize, max: usize },
    #[error("invalid relative path: {0}")]
    InvalidRelativePath(String),
}
