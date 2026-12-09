use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ProtocolError;

#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StreamKind {
    Control = 0x01,
    Clipboard = 0x02,
    FileTransfer = 0x03,
    VideoUni = 0x04,
    HwVideoUni = 0x05,
}

impl TryFrom<u8> for StreamKind {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x01 => Ok(Self::Control),
            0x02 => Ok(Self::Clipboard),
            0x03 => Ok(Self::FileTransfer),
            0x04 => Ok(Self::VideoUni),
            0x05 => Ok(Self::HwVideoUni),
            other => Err(ProtocolError::InvalidStreamKind(other)),
        }
    }
}

impl From<StreamKind> for u8 {
    fn from(kind: StreamKind) -> u8 {
        kind as u8
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId {
    hex: String,
    bytes: [u8; 32],
}

impl DeviceId {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        let hex = hex::encode(bytes);
        Self { hex, bytes }
    }

    pub fn parse(s: &str) -> Result<Self, ProtocolError> {
        if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ProtocolError::InvalidDeviceId(
                "expected 64 ASCII hexadecimal characters".into(),
            ));
        }
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(s, &mut bytes)
            .map_err(|e| ProtocolError::InvalidDeviceId(e.to_string()))?;
        Ok(Self::from_bytes(bytes))
    }

    pub fn as_str(&self) -> &str {
        &self.hex
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    pub fn short_code(&self) -> String {
        let upper = self.hex[..12].to_ascii_uppercase();
        format!("{}-{}-{}", &upper[0..4], &upper[4..8], &upper[8..12])
    }

    pub fn prefix8(&self) -> [u8; 8] {
        let mut out = [0u8; 8];
        out.copy_from_slice(&self.bytes[..8]);
        out
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex)
    }
}

impl AsRef<str> for DeviceId {
    fn as_ref(&self) -> &str {
        &self.hex
    }
}

impl FromStr for DeviceId {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for DeviceId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.hex)
    }
}

impl<'de> Deserialize<'de> for DeviceId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OsKind {
    Windows,
    MacOS,
    Linux,
}

impl OsKind {
    pub fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOS
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Self::Linux
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ShortcutId {
    AltTab,
    CtrlShiftEsc,
    WinD,
    WinTab,
    CmdTab,
    CmdSpace,
    CtrlUp,
    Super,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoCodecKind {
    H264,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum VideoPipelineKind {
    #[default]
    Tile,
    HwH264,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AvcProfileSpec {
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub max_level_idc: u8,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HwVideoModeCap {
    pub max_width: u16,
    pub max_height: u16,
    pub max_fps: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCapabilities {
    pub supported_shortcuts: Vec<ShortcutId>,
    pub supports_cursor_shape: bool,
    pub supports_unicode_text: bool,
    #[serde(default)]
    pub supported_hw_codecs: Vec<VideoCodecKind>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    pub width_px: u32,
    pub height_px: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale_factor: f32,
    pub x: i32,
    pub y: i32,
    pub is_primary: bool,
    #[serde(default)]
    pub refresh_hz: Option<u32>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ResolutionPreset {
    #[default]
    Logical1x,
    Cap1080p,
    Native,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum QualityMode {
    #[default]
    Auto,
    CrispText,
    Smooth,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TargetFps {
    Fps30,
    #[default]
    Fps60,
    Fps90,
    Fps120,
    Fps144,
    Fps165,
    MatchDisplay,
}

impl TargetFps {
    pub fn effective_hz(
        &self,
        display_refresh_hz: Option<u32>,
        decoder_max_fps: Option<u16>,
    ) -> u32 {
        let mut hz = match self {
            Self::Fps30 => 30,
            Self::Fps60 => 60,
            Self::Fps90 => 90,
            Self::Fps120 => 120,
            Self::Fps144 => 144,
            Self::Fps165 => 165,
            Self::MatchDisplay => display_refresh_hz
                .filter(|&v| v > 0)
                .unwrap_or(60)
                .clamp(30, 240),
        };
        if !matches!(self, Self::MatchDisplay) {
            if let Some(display_hz) = display_refresh_hz.filter(|&v| v > 0) {
                hz = hz.min(display_hz.clamp(15, 240));
            }
        }
        if let Some(max_fps) = decoder_max_fps.filter(|&v| v > 0) {
            hz = hz.min(u32::from(max_fps));
        }
        hz.max(1)
    }

    pub fn interval_us(
        &self,
        display_refresh_hz: Option<u32>,
        decoder_max_fps: Option<u16>,
    ) -> u64 {
        let hz = u64::from(self.effective_hz(display_refresh_hz, decoder_max_fps));
        (1_000_000 / hz).max(1)
    }

    pub fn interval_ms(&self) -> u64 {
        match self {
            Self::Fps30 => 33,
            Self::Fps60 => 16,
            other => (other.interval_us(None, None) / 1000).max(1),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PhysicalKeyCode(pub u16);

#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left = 0,
    Right = 1,
    Middle = 2,
    Back = 3,
    Forward = 4,
}

impl TryFrom<u8> for MouseButton {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Left),
            1 => Ok(Self::Right),
            2 => Ok(Self::Middle),
            3 => Ok(Self::Back),
            4 => Ok(Self::Forward),
            other => Err(ProtocolError::InvalidMouseButton(other)),
        }
    }
}

impl From<MouseButton> for u8 {
    fn from(button: MouseButton) -> u8 {
        button as u8
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CaptureStatus {
    Active,
    SecureDesktopPaused,
    Recovering,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionReport {
    pub screen_recording_granted: bool,
    pub accessibility_granted: bool,
    pub wayland_host_blocked: bool,
    pub guidance: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryBeacon {
    pub protocol_version: u16,
    pub device_id_prefix: [u8; 8],
    pub display_name: String,
    pub os_kind: OsKind,
    pub quic_port: u16,
    pub accepting_connections: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
    pub device_id: DeviceId,
    pub display_name: String,
    pub os_kind: OsKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthHello {
    pub protocol_version: u16,
    pub display_name: String,
    pub os_kind: OsKind,
    pub max_texture_size: u32,
    pub requested_clipboard: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RejectReason {
    UserRejected,
    CooldownActive,
    TooManyPending,
    Timeout,
    HostBusy,
    HostNotAccepting,
    ProtocolMismatch,
    SelfConnectionNotAllowed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AuthDecision {
    Accepted {
        trusted: bool,
        host_info: HostInfo,
        capabilities: HostCapabilities,
        displays: Vec<DisplayInfo>,
    },
    Rejected {
        reason: RejectReason,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionCloseReason {
    UserDisconnected,
    ReplacedByNewSession,
    TrustRevoked,
    ProtocolViolation,
    OrphanBridgeTimeout,
    InternalError(String),
}

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PointerDatagram {
    pub display_id: u32,
    pub nx: f32,
    pub ny: f32,
    pub input_seq: u32,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TileEncoding {
    Lz4Rgba,
    Jpeg,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoTile {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub encoding: TileEncoding,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VideoFramePacket {
    pub generation: u32,
    pub frame_seq: u64,
    pub display_id: u32,
    pub width: u16,
    pub height: u16,
    pub is_keyframe: bool,
    pub capture_ms: f32,
    pub encode_ms: f32,
    pub tiles: Vec<VideoTile>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HwVideoPacket {
    pub generation: u32,
    pub frame_seq: u64,
    pub display_id: u32,
    pub codec: VideoCodecKind,
    pub width: u16,
    pub height: u16,
    pub pts_us: u64,
    pub is_keyframe: bool,
    pub capture_ms: f32,
    pub encode_ms: f32,
    /// Standard ISO/IEC 14496-15 `avcC` record (required on every IDR keyframe).
    pub codec_config: Option<Vec<u8>>,
    /// Strictly 4-byte big-endian length-prefixed AVCC NAL access unit.
    pub data: Vec<u8>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClipboardKind {
    Text,
    ImageRgba { width: u32, height: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardPacket {
    pub kind: ClipboardKind,
    pub sha256: [u8; 32],
    pub payload: Vec<u8>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TransferDirection {
    Upload,
    Download,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DownloadKind {
    SingleFile,
    FolderBatch,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_unix: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedEntry {
    pub relative_path: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileOffer {
    pub transfer_id: u64,
    pub request_id: Option<u64>,
    pub batch_id: Option<u64>,
    pub target_dir: Option<String>,
    pub relative_segments: Vec<String>,
    pub total_size: u64,
    pub direction: TransferDirection,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileRejectReason {
    UnsolicitedPushNotAllowed,
    InvalidPath,
    UnauthorizedTarget,
    AlreadyBound,
    WrongKind,
    CapacityExceeded,
    IoError(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileAccept {
    pub accepted: bool,
    pub reject_reason: Option<FileRejectReason>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFinish {
    pub sha256: [u8; 32],
}

#[derive(Copy, Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionTelemetry {
    pub rtt_ms: f32,
    pub fps: f32,
    pub capture_ms: f32,
    pub encode_ms: f32,
    pub decode_ms: f32,
    pub present_ms: f32,
    pub pipeline_latency_ms: f32,
    #[serde(default)]
    pub submitted_draw_fps: f32,
    #[serde(default)]
    pub dropped_frames: u32,
    #[serde(default)]
    pub active_pipeline: VideoPipelineKind,
    #[serde(default)]
    pub applied_fps: u16,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ControlMessage {
    AuthHello(AuthHello),
    AuthDecision(AuthDecision),
    Ping {
        seq: u64,
        sent_unix_ms: u64,
    },
    Pong {
        seq: u64,
        echoed_unix_ms: u64,
    },
    SessionClose {
        reason: SessionCloseReason,
    },
    VideoAck {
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
    SetClipboardEnabled(bool),
    CursorShapeUpdate {
        shape_hash: [u8; 32],
        visible: bool,
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        rgba_lz4: Vec<u8>,
    },
    CaptureStatusChanged(CaptureStatus),
    MouseButton {
        display_id: u32,
        nx: f32,
        ny: f32,
        input_seq: u32,
        button: MouseButton,
        pressed: bool,
    },
    MouseScroll {
        display_id: u32,
        nx: f32,
        ny: f32,
        input_seq: u32,
        dx: f32,
        dy: f32,
    },
    KeyEvent {
        code: PhysicalKeyCode,
        pressed: bool,
    },
    TextInput {
        text: String,
    },
    SendShortcut {
        shortcut: ShortcutId,
    },
    ReleaseAllKeys,
    ListDir {
        request_id: u64,
        path: Option<String>,
    },
    DirListing {
        request_id: u64,
        current_path: String,
        entries: Vec<DirEntry>,
        error: Option<String>,
    },
    RequestFileDownload {
        request_id: u64,
        remote_path: String,
        expected_kind: DownloadKind,
    },
    FileDownloadRejected {
        request_id: u64,
        reason: String,
    },
    BatchStart {
        batch_id: u64,
        request_id: Option<u64>,
        root_folder_name: String,
        target_dir: Option<String>,
        direction: TransferDirection,
    },
    BatchReady {
        batch_id: u64,
    },
    BatchRejected {
        batch_id: u64,
        reason: String,
    },
    BatchDir {
        batch_id: u64,
        relative_segments: Vec<String>,
    },
    BatchComplete {
        batch_id: u64,
        total_offered_files: u64,
        total_declared_dirs: u64,
        skipped_entries: Vec<SkippedEntry>,
    },
    TransferSlotRequest {
        transfer_id: u64,
    },
    TransferSlotGrant {
        transfer_id: u64,
    },
    TransferSlotRelease {
        transfer_id: u64,
    },
    TransferCancel {
        transfer_id: Option<u64>,
        batch_id: Option<u64>,
    },
    SetVideoPipeline {
        preferred_codec: Option<VideoCodecKind>,
        accepted_profiles: Vec<AvcProfileSpec>,
        supported_modes: Vec<HwVideoModeCap>,
    },
    VideoPipelineState {
        generation: u32,
        active: VideoPipelineKind,
        codec: Option<VideoCodecKind>,
        applied_fps: u16,
        coded_width: u16,
        coded_height: u16,
        display_id: u32,
        reason: Option<String>,
    },
}
