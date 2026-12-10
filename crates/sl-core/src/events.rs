use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sl_identity::{KnownHostRecord, TrustedPeerRecord};
use sl_protocol::{
    CaptureStatus, DeviceId, DirEntry, DisplayInfo, HostCapabilities, HostInfo, OsKind,
    PermissionReport, RejectReason, SessionCloseReason, SessionTelemetry, SkippedEntry,
    TransferDirection, VideoCodecKind, VideoPipelineKind,
};

use crate::preferences::AppPreferences;

/// Desktop-facing snapshot of the local node's identity and runtime status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalDeviceInfo {
    pub device_id: DeviceId,
    pub short_code: String,
    pub display_name: String,
    pub os_kind: OsKind,
    pub quic_port: u16,
    pub discovery_port: u16,
    pub accepting_connections: bool,
    pub host_active: bool,
}

/// Snapshot of the currently active incoming Host control session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveIncomingSessionInfo {
    pub device_id: DeviceId,
    pub display_name: String,
    pub os_kind: OsKind,
    pub remote_ip: String,
    pub trusted: bool,
}

/// Notice recorded when the requested Host QUIC UDP port was in use and fell back to an ephemeral port.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortFallbackNotice {
    pub requested: u16,
    pub actual: u16,
}

/// Raw LAN-discovered peer entry before Controller-side `known_hosts` / `trusted_peers` enrichment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawDiscoveredPeer {
    pub device_id_prefix: [u8; 8],
    pub display_name: String,
    pub os_kind: OsKind,
    pub addr: String,
    pub quic_port: u16,
    pub accepting_connections: bool,
    pub last_seen_unix_ms: u64,
}

impl From<sl_transport::DiscoveredPeer> for RawDiscoveredPeer {
    fn from(peer: sl_transport::DiscoveredPeer) -> Self {
        Self {
            device_id_prefix: peer.beacon.device_id_prefix,
            display_name: peer.beacon.display_name,
            os_kind: peer.beacon.os_kind,
            addr: peer.addr.to_string(),
            quic_port: peer.beacon.quic_port,
            accepting_connections: peer.beacon.accepting_connections,
            last_seen_unix_ms: peer.last_seen_unix_ms,
        }
    }
}

/// Complete point-in-time state snapshot of [`crate::HostDaemonRuntime`] for IPC/GUI hydration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostDaemonSnapshot {
    #[serde(default)]
    pub daemon_instance_id: u64,
    #[serde(default)]
    pub preferences_revision: u64,
    pub local_info: LocalDeviceInfo,
    pub permissions: PermissionReport,
    pub preferences: AppPreferences,
    pub port_fallback: Option<PortFallbackNotice>,
    pub last_elevation_notice: Option<String>,
    pub active_incoming: Option<ActiveIncomingSessionInfo>,
    pub pending_approvals: Vec<HostApprovalRequest>,
    pub trusted_peers: Vec<TrustedPeerInfo>,
}

/// Desktop-facing representation of a peer discovered over LAN UDP multicast/broadcast.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredPeerInfo {
    pub device_id_prefix_hex: String,
    pub device_id_prefix: [u8; 8],
    pub display_name: String,
    pub os_kind: OsKind,
    pub addr: String,
    pub quic_port: u16,
    pub accepting_connections: bool,
    pub last_seen_unix_ms: u64,
    pub known_device_id: Option<DeviceId>,
    pub is_known_host: bool,
    pub is_trusted: bool,
}

/// Desktop-facing trusted peer entry persisted in `trusted_peers.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedPeerInfo {
    pub device_id: DeviceId,
    pub short_code: String,
    pub display_name: String,
    pub os_kind: OsKind,
    pub trusted_at_unix: i64,
    pub last_connected_at_unix: i64,
    pub last_ip: String,
}

impl From<TrustedPeerRecord> for TrustedPeerInfo {
    fn from(rec: TrustedPeerRecord) -> Self {
        let short_code = rec.device_id.short_code();
        Self {
            device_id: rec.device_id,
            short_code,
            display_name: rec.display_name,
            os_kind: rec.os_kind,
            trusted_at_unix: rec.trusted_at_unix,
            last_connected_at_unix: rec.last_connected_at_unix,
            last_ip: rec.last_ip,
        }
    }
}

/// Desktop-facing known host entry persisted in `known_hosts.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownHostInfo {
    pub host_device_id: DeviceId,
    pub short_code: String,
    pub display_name: String,
    pub last_ip: String,
    pub quic_port: u16,
    pub first_seen_at_unix: i64,
    pub last_connected_at_unix: i64,
}

impl From<KnownHostRecord> for KnownHostInfo {
    fn from(rec: KnownHostRecord) -> Self {
        let short_code = rec.host_device_id.short_code();
        Self {
            host_device_id: rec.host_device_id,
            short_code,
            display_name: rec.display_name,
            last_ip: rec.last_ip,
            quic_port: rec.quic_port,
            first_seen_at_unix: rec.first_seen_at_unix,
            last_connected_at_unix: rec.last_connected_at_unix,
        }
    }
}

/// Host UI prompt emitted when an incoming peer requires manual approval or active-session replacement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostApprovalRequest {
    pub request_id: u64,
    pub device_id: DeviceId,
    pub short_code: String,
    pub display_name: String,
    pub os_kind: OsKind,
    pub remote_ip: String,
    pub expires_in_secs: u64,
    pub is_trusted_peer: bool,
    pub has_active_session: bool,
}

/// Decision submitted by the Host UI to the serialized admission actor.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostApprovalDecision {
    Reject,
    AllowOnce,
    AllowAndTrust,
    ReplaceActive,
    ReplaceActiveAndTrust,
}

/// Explicit user decision required when a Controller connection pauses in `PendingHostIdentityConfirmation`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostConfirmAction {
    ConfirmFirstUse,
    RePairAndReplace,
    Reject,
}

/// Classification of why Controller identity verification paused before activating channels.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostIdentityPromptKind {
    FirstUse,
    KeyMismatch {
        expected_device_id: DeviceId,
        expected_short_code: String,
        last_display_name: String,
    },
    AmbiguousPin {
        candidates: Vec<KnownHostInfo>,
    },
    EndpointConflict {
        by_prefix: KnownHostInfo,
        by_addr: KnownHostInfo,
    },
}

/// Desktop-facing prompt describing a Host identity waiting for Controller user confirmation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostIdentityPrompt {
    pub session_id: String,
    pub addr: String,
    pub actual_device_id: DeviceId,
    pub actual_short_code: String,
    pub kind: HostIdentityPromptKind,
}

/// Serializable desktop-facing transfer item lifecycle state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferItemState {
    Queued,
    Active,
    Completed(PathBuf),
    Failed(String),
    Cancelled,
}

impl From<sl_transfer::TransferItemState> for TransferItemState {
    fn from(state: sl_transfer::TransferItemState) -> Self {
        match state {
            sl_transfer::TransferItemState::Queued => Self::Queued,
            sl_transfer::TransferItemState::Active => Self::Active,
            sl_transfer::TransferItemState::Completed(p) => Self::Completed(p),
            sl_transfer::TransferItemState::Failed(msg) => Self::Failed(msg),
            sl_transfer::TransferItemState::Cancelled => Self::Cancelled,
        }
    }
}

/// Serializable desktop-facing transfer progress event.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TransferProgressEvent {
    pub session_id: Option<String>,
    pub transfer_id: u64,
    pub batch_id: Option<u64>,
    pub direction: TransferDirection,
    pub file_name: String,
    pub bytes_transferred: u64,
    pub total_bytes: u64,
    pub speed_bps: f64,
    pub state: TransferItemState,
}

impl TransferProgressEvent {
    pub fn from_transfer(
        session_id: Option<String>,
        ev: sl_transfer::TransferProgressEvent,
    ) -> Self {
        Self {
            session_id,
            transfer_id: ev.transfer_id,
            batch_id: ev.batch_id,
            direction: ev.direction,
            file_name: ev.file_name,
            bytes_transferred: ev.bytes_transferred,
            total_bytes: ev.total_bytes,
            speed_bps: ev.speed_bps,
            state: ev.state.into(),
        }
    }
}

/// Serializable desktop-facing recursive folder transfer completion summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchSummary {
    pub session_id: Option<String>,
    pub batch_id: u64,
    pub request_id: Option<u64>,
    pub root_path: PathBuf,
    pub completed_files: u64,
    pub failed_files: u64,
    pub cancelled_files: u64,
    pub declared_dirs: u64,
    pub skipped_entries: Vec<SkippedEntry>,
}

impl BatchSummary {
    pub fn from_transfer(session_id: Option<String>, summary: sl_transfer::BatchSummary) -> Self {
        Self {
            session_id,
            batch_id: summary.batch_id,
            request_id: summary.request_id,
            root_path: summary.root_path,
            completed_files: summary.completed_files,
            failed_files: summary.failed_files,
            cancelled_files: summary.cancelled_files,
            declared_dirs: summary.declared_dirs,
            skipped_entries: summary.skipped_entries,
        }
    }
}

/// Decoded remote cursor shape forwarded to the desktop UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorShapeEvent {
    pub session_id: String,
    pub shape_hash_hex: String,
    pub visible: bool,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Vec<u8>,
}

/// Lifecycle state of a [`crate::ControllerSession`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControllerSessionState {
    PendingHostIdentityConfirmation,
    Connecting,
    Active,
    Rejected(RejectReason),
    Closed(SessionCloseReason),
}

/// Unified event stream emitted by `CoreRuntime`, `HostService`, and `ControllerSession`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum CoreEvent {
    // Host events
    HostApprovalRequested(HostApprovalRequest),
    HostApprovalExpired {
        request_id: u64,
        device_id: DeviceId,
    },
    HostApprovalResolved {
        request_id: u64,
    },
    HostSessionConnected {
        device_id: DeviceId,
        display_name: String,
        os_kind: OsKind,
        remote_ip: String,
        trusted: bool,
    },
    HostSessionDisconnected {
        device_id: DeviceId,
        reason: SessionCloseReason,
    },
    HostPortFallback {
        requested: u16,
        actual: u16,
    },
    InputElevationRequired {
        message: String,
    },
    PermissionStatusChanged {
        report: PermissionReport,
        host_active: bool,
    },
    TrustedPeersChanged(Vec<TrustedPeerInfo>),

    // Controller events
    HostIdentityConfirmationRequired(Box<HostIdentityPrompt>),
    ControllerSessionActivated {
        session_id: String,
        host_info: HostInfo,
        capabilities: HostCapabilities,
        displays: Vec<DisplayInfo>,
        trusted: bool,
    },
    ControllerSessionRejected {
        session_id: String,
        reason: RejectReason,
    },
    ControllerSessionClosed {
        session_id: String,
        reason: SessionCloseReason,
    },
    CaptureStatusChanged {
        session_id: String,
        status: CaptureStatus,
    },
    VideoPipelineChanged {
        session_id: String,
        generation: u32,
        active: VideoPipelineKind,
        codec: Option<VideoCodecKind>,
        applied_fps: u16,
        coded_width: u16,
        coded_height: u16,
        display_id: u32,
        reason: Option<String>,
    },
    CursorShapeUpdated(CursorShapeEvent),
    TelemetryUpdated {
        session_id: String,
        telemetry: SessionTelemetry,
    },
    DirListingReceived {
        session_id: String,
        request_id: u64,
        current_path: String,
        entries: Vec<DirEntry>,
        error: Option<String>,
    },
    FileDownloadRejected {
        session_id: String,
        request_id: u64,
        reason: String,
    },
    TransferProgress(TransferProgressEvent),
    BatchCompleted(BatchSummary),
}

pub const CORE_EVENT_CHANNEL_CAPACITY: usize = 1024;
const CRITICAL_EVENT_RESERVE_SLOTS: usize = 64;

/// Non-blocking `CoreEvent` emitter that reserves channel headroom for critical lifecycle and
/// terminal events so noisy bursts (in-flight transfer progress, telemetry, cursor updates,
/// elevation notices) never crowd out approvals, closures, or batch completion summaries, while
/// never blocking if a consumer is not draining `event_rx`.
pub(crate) fn emit_core_event(tx: &tokio::sync::mpsc::Sender<CoreEvent>, event: CoreEvent) {
    let is_noisy = match &event {
        CoreEvent::TransferProgress(p) => {
            matches!(
                p.state,
                TransferItemState::Queued | TransferItemState::Active
            )
        }
        CoreEvent::InputElevationRequired { .. }
        | CoreEvent::TelemetryUpdated { .. }
        | CoreEvent::CursorShapeUpdated(_) => true,
        _ => false,
    };
    let reserve = CRITICAL_EVENT_RESERVE_SLOTS.min(tx.max_capacity() / 2);
    if is_noisy && tx.capacity() <= reserve {
        return;
    }
    let _ = tx.try_send(event);
}
