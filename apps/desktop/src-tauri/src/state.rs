use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
pub use sl_core::{PortFallbackNotice, PreferencesPatch};
use sl_core::{
    ActiveIncomingSessionInfo, AppPreferences, ControllerRuntime, ControllerSession,
    ControllerSessionState, CoreError, CoreEvent, CursorShapeEvent, DiscoveredPeerInfo,
    HostApprovalDecision, HostApprovalRequest, HostDaemonSnapshot, HostIdentityPrompt,
    LocalDeviceInfo, TrustedPeerInfo,
};
use sl_host_ipc::client::{HostClientNotification, HostIpcClient, HostIpcConnection};
use sl_host_ipc::paths::{acquire_hostd_lock, ipc_metadata_path};
use sl_host_ipc::protocol::{HostIpcEvent, IpcClientKind, IpcRequest, IpcResponsePayload};
use sl_host_ipc::service::{ServiceManager, ServiceMechanism, ServiceStatus};
use sl_host_ipc::HostIpcError;
use sl_identity::TrustedPeerStore;
use sl_protocol::{
    AvcProfileSpec, CaptureStatus, DeviceId, DisplayInfo, HostCapabilities, HostInfo,
    HwVideoModeCap, PermissionReport, QualityMode, RejectReason, ResolutionPreset,
    SessionCloseReason, SessionTelemetry, TargetFps, VideoCodecKind, VideoPipelineKind,
};
use tracing::warn;

use crate::ws_bridge::WsBridgeServer;

pub const HOST_DAEMON_OFFLINE_ERR: &str = "后台监听服务未运行";
pub const HOST_DAEMON_STARTING_ERR: &str = "后台监听服务正在启动或重连，请稍后重试";
const ONE_SHOT_IPC_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

pub fn map_host_ipc_err(err: HostIpcError) -> String {
    match err {
        HostIpcError::NotRunning | HostIpcError::Disconnected => {
            HOST_DAEMON_OFFLINE_ERR.to_string()
        }
        HostIpcError::ProtocolMismatch { expected, actual } => format!(
            "后台监听服务协议版本不匹配（客户端 v{expected}，服务 v{actual}），请重启监听服务后重试"
        ),
        HostIpcError::Service(msg) => msg,
        other => other.to_string(),
    }
}

/// Desktop-facing local device info including any cached startup port-fallback or elevation notice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalInfoDto {
    #[serde(flatten)]
    pub device: LocalDeviceInfo,
    pub port_fallback: Option<PortFallbackNotice>,
    pub last_elevation_notice: Option<String>,
}

/// Desktop-facing snapshot of the companion `screenlink-hostd` background service and live host state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostServiceStatusDto {
    pub daemon_connected: bool,
    pub daemon_pid: Option<u32>,
    pub autostart_installed: bool,
    pub path_mismatch: bool,
    pub hostd_binary_found: bool,
    pub hostd_binary_path: Option<String>,
    pub registered_binary_path: Option<String>,
    pub service_mechanism: ServiceMechanism,
    pub pending_approvals: Vec<HostApprovalRequest>,
    pub active_incoming: Option<ActiveIncomingSessionInfo>,
    pub preferences: Option<AppPreferences>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedServiceMeta {
    mechanism: ServiceMechanism,
    autostart_installed: bool,
    registered_binary_path: Option<PathBuf>,
    expected_binary_path: Option<PathBuf>,
    path_mismatch: bool,
}

impl From<&ServiceStatus> for CachedServiceMeta {
    fn from(svc: &ServiceStatus) -> Self {
        Self {
            mechanism: svc.mechanism,
            autostart_installed: svc.autostart_installed,
            registered_binary_path: svc.registered_binary_path.clone(),
            expected_binary_path: svc.expected_binary_path.clone(),
            path_mismatch: svc.path_mismatch,
        }
    }
}

fn default_service_mechanism() -> ServiceMechanism {
    #[cfg(target_os = "macos")]
    {
        ServiceMechanism::MacOsLaunchAgent
    }
    #[cfg(windows)]
    {
        ServiceMechanism::WindowsRegistryRun
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        ServiceMechanism::LinuxSystemdUser
    }
}

#[derive(Clone, Debug, Default)]
struct CachedHostState {
    daemon_connected: bool,
    daemon_pid: Option<u32>,
    active_daemon_instance_id: Option<u64>,
    applied_daemon_prefs_revision: u64,
    retired_daemon_instances: HashSet<u64>,
    snapshot: Option<HostDaemonSnapshot>,
    service_meta: Option<CachedServiceMeta>,
}

/// Complete per-session UI snapshot returned by `get_session_snapshot` so newly mounted
/// standalone session windows never miss events emitted before the frontend finished mounting.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session_id: String,
    pub state: ControllerSessionState,
    pub host_info: Option<HostInfo>,
    pub capabilities: Option<HostCapabilities>,
    pub displays: Vec<DisplayInfo>,
    pub pending_identity_prompt: Option<HostIdentityPrompt>,
    pub capture_status: CaptureStatus,
    pub telemetry: SessionTelemetry,
    pub clipboard_enabled: bool,
    pub quality_mode: QualityMode,
    pub resolution_preset: ResolutionPreset,
    pub target_fps: TargetFps,
    pub cursor: Option<CursorShapeEvent>,
    pub trusted: bool,
    pub active_pipeline: VideoPipelineKind,
    pub applied_fps: u16,
    pub pipeline_generation: u32,
    pub active_display_id: u32,
}

#[derive(Clone, Debug)]
struct TrackedSession {
    owner_window_label: Option<String>,
    state: ControllerSessionState,
    host_info: Option<HostInfo>,
    capabilities: Option<HostCapabilities>,
    displays: Vec<DisplayInfo>,
    pending_identity_prompt: Option<HostIdentityPrompt>,
    capture_status: CaptureStatus,
    telemetry: SessionTelemetry,
    clipboard_enabled: bool,
    quality_mode: QualityMode,
    resolution_preset: ResolutionPreset,
    target_fps: TargetFps,
    cursor: Option<CursorShapeEvent>,
    trusted: bool,
    active_pipeline: VideoPipelineKind,
    applied_fps: u16,
    pipeline_generation: u32,
    active_display_id: u32,
}

impl TrackedSession {
    fn from_prefs(prefs: &AppPreferences) -> Self {
        Self {
            owner_window_label: None,
            state: ControllerSessionState::Connecting,
            host_info: None,
            capabilities: None,
            displays: Vec::new(),
            pending_identity_prompt: None,
            capture_status: CaptureStatus::Active,
            telemetry: SessionTelemetry::default(),
            clipboard_enabled: prefs.clipboard_enabled,
            quality_mode: prefs.default_quality,
            resolution_preset: prefs.default_resolution,
            target_fps: prefs.target_fps,
            cursor: None,
            trusted: false,
            active_pipeline: VideoPipelineKind::Tile,
            applied_fps: prefs.target_fps.effective_hz(None, None) as u16,
            pipeline_generation: 0,
            active_display_id: 0,
        }
    }

    fn from_session(session: &ControllerSession, fallback_prefs: &AppPreferences) -> Self {
        let mut tracked = Self::from_prefs(fallback_prefs);
        if let Some((target_fps, quality_mode, resolution_preset)) = session.initial_video_settings()
        {
            tracked.target_fps = target_fps;
            tracked.quality_mode = quality_mode;
            tracked.resolution_preset = resolution_preset;
            tracked.applied_fps = target_fps.effective_hz(None, None) as u16;
        }
        tracked.clipboard_enabled = session.clipboard_enabled();
        tracked
    }
}

/// Shared Tauri managed application state combining the pure `ControllerRuntime`, local
/// `HostIpcClient` admin link to `screenlink-hostd`, `ServiceManager`, authenticated `127.0.0.1`
/// binary WebSocket bridge, and per-session cached UI snapshot metadata.
pub struct AppState {
    pub config_dir: PathBuf,
    pub controller: Arc<ControllerRuntime>,
    pub host_client: Arc<HostIpcClient>,
    pub service_manager: Arc<ServiceManager>,
    pub ws_bridge: Arc<WsBridgeServer>,
    sessions: Arc<Mutex<HashMap<String, TrackedSession>>>,
    host_cache: Arc<Mutex<CachedHostState>>,
    prefs_publish_lock: Mutex<()>,
    prefs_update_lock: tokio::sync::Mutex<()>,
    /// Serializes remote HUD setting changes across live QUIC enqueue, `TrackedSession` update,
    /// and durable preference persistence so overlapping commands never invert live vs. disk order.
    /// Lock order: `hud_setting_lock -> sessions (sync, dropped immediately) -> prefs_update_lock -> hostd.lock / IPC -> prefs_publish_lock -> host_cache`.
    hud_setting_lock: tokio::sync::Mutex<()>,
    service_meta_refreshing: AtomicBool,
    shutdown_once: AtomicBool,
}

impl AppState {
    pub fn new(
        config_dir: PathBuf,
        controller: Arc<ControllerRuntime>,
        host_client: Arc<HostIpcClient>,
        service_manager: Arc<ServiceManager>,
        ws_bridge: Arc<WsBridgeServer>,
    ) -> Self {
        // Avoid needlessly binding & tearing down UDP discovery when `hostd-ipc.json` already
        // exists on disk (meaning `hostd` is likely running and `Connected` will arrive in ~1 ms).
        if !ipc_metadata_path(&config_dir).exists() {
            controller.set_passive_discovery_enabled(true);
        }
        Self {
            config_dir,
            controller,
            host_client,
            service_manager,
            ws_bridge,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            host_cache: Arc::new(Mutex::new(CachedHostState::default())),
            prefs_publish_lock: Mutex::new(()),
            prefs_update_lock: tokio::sync::Mutex::new(()),
            hud_setting_lock: tokio::sync::Mutex::new(()),
            service_meta_refreshing: AtomicBool::new(false),
            shutdown_once: AtomicBool::new(false),
        }
    }

    pub fn is_daemon_connected(&self) -> bool {
        self.host_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .daemon_connected
    }

    /// Fallback hook for startup when a stale `hostd-ipc.json` prevented immediate passive bind
    /// and the initial `HostIpcClient` connect attempt did not reach a live daemon.
    pub fn ensure_passive_discovery_if_disconnected(&self) {
        if !self.is_daemon_connected() {
            self.controller.set_passive_discovery_enabled(true);
        }
    }

    pub fn local_info(&self) -> LocalInfoDto {
        let cache = self
            .host_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if cache.daemon_connected {
            if let Some(snap) = cache.snapshot {
                return LocalInfoDto {
                    device: snap.local_info,
                    port_fallback: snap.port_fallback,
                    last_elevation_notice: snap.last_elevation_notice,
                };
            }
        }
        LocalInfoDto {
            device: self.controller.local_device_info(),
            port_fallback: None,
            last_elevation_notice: None,
        }
    }

    pub fn permission_report(&self) -> PermissionReport {
        let cache = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.daemon_connected {
            if let Some(ref snap) = cache.snapshot {
                return snap.permissions.clone();
            }
        }
        // Neutral offline fallback so PermissionBanner does not show a misleading macOS/Wayland
        // permission error while `screenlink-hostd` is simply stopped.
        PermissionReport {
            screen_recording_granted: true,
            accessibility_granted: true,
            wayland_host_blocked: false,
            guidance: None,
        }
    }

    pub fn get_preferences(&self) -> AppPreferences {
        let cache = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.daemon_connected {
            if let Some(ref snap) = cache.snapshot {
                return snap.preferences.clone();
            }
        }
        drop(cache);
        self.controller.get_preferences()
    }

    async fn connect_oneshot_ipc(&self) -> Result<HostIpcConnection, String> {
        self.host_client.trigger_reconnect();
        match tokio::time::timeout(
            ONE_SHOT_IPC_CONNECT_TIMEOUT,
            HostIpcConnection::connect(&self.config_dir, IpcClientKind::Cli, false),
        )
        .await
        {
            Ok(Ok((conn, _snap, _pid, _ver))) => Ok(conn),
            Ok(Err(err @ HostIpcError::ProtocolMismatch { .. })) => Err(map_host_ipc_err(err)),
            Ok(Err(_)) | Err(_) => Err(HOST_DAEMON_STARTING_ERR.to_string()),
        }
    }

    /// Commits a versioned daemon preference snapshot in strict total order under
    /// `prefs_publish_lock`, updating `host_cache`, syncing `controller` in-memory preferences,
    /// and invoking `emit_prefs` before releasing the lock.
    ///
    /// Returns `(authoritative_prefs, accepted_for_publish)`. Stale revisions or replies from a
    /// superseded daemon instance are rejected without mutating `host_cache` or `controller` and
    /// without invoking `emit_prefs`.
    fn commit_daemon_preferences_ordered(
        &self,
        daemon_instance_id: u64,
        revision: u64,
        mut prefs: AppPreferences,
        allow_new_instance: bool,
        emit_prefs: impl FnOnce(&AppPreferences),
    ) -> Result<(AppPreferences, bool), String> {
        prefs.default_scale_mode =
            sl_core::normalize_scale_mode(&prefs.default_scale_mode).to_string();

        let _publish_guard = self
            .prefs_publish_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fallback_prefs = self.controller.get_preferences();

        let decision = {
            let mut cache = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
            let prev_instance = cache.active_daemon_instance_id;
            let prev_rev = cache.applied_daemon_prefs_revision;
            let prev_prefs = cache.snapshot.as_ref().map(|s| s.preferences.clone());

            let retired = daemon_instance_id != 0
                && cache.retired_daemon_instances.contains(&daemon_instance_id);

            let accepted = if retired {
                false
            } else if allow_new_instance {
                !(daemon_instance_id != 0
                    && prev_instance == Some(daemon_instance_id)
                    && revision < prev_rev)
            } else if cache.daemon_connected {
                prev_instance == Some(daemon_instance_id) && revision >= prev_rev
            } else {
                !(prev_instance == Some(daemon_instance_id) && revision < prev_rev)
            };

            if !accepted {
                Err(prev_prefs.unwrap_or(fallback_prefs))
            } else {
                cache.active_daemon_instance_id = Some(daemon_instance_id);
                cache.applied_daemon_prefs_revision = revision;
                if let Some(ref mut snap) = cache.snapshot {
                    snap.daemon_instance_id = daemon_instance_id;
                    snap.preferences_revision = revision;
                    snap.preferences = prefs.clone();
                    snap.local_info.display_name = prefs.display_name.clone();
                    snap.local_info.accepting_connections =
                        snap.local_info.host_active && prefs.accepting_connections;
                }
                let should_publish = allow_new_instance
                    || prev_instance != Some(daemon_instance_id)
                    || revision > prev_rev
                    || prev_prefs.as_ref() != Some(&prefs);
                Ok(should_publish)
            }
        };

        match decision {
            Err(current) => Ok((current, false)),
            Ok(should_publish) => {
                // Daemon is the single writer to `preferences.json` while online.
                self.controller
                    .update_local_preferences(prefs.clone(), false)
                    .map_err(|e| e.to_string())?;
                if should_publish {
                    emit_prefs(&prefs);
                }
                Ok((prefs, should_publish))
            }
        }
    }

    /// Retires any previously connected or handshaked daemon instances under `prefs_publish_lock`
    /// after a successful offline write (held under `hostd.lock`), ensuring cached reads
    /// immediately return the offline commit and any still-buffered notifications (including a
    /// queued initial `Connected` handshake) from a dead pre-offline daemon cannot overwrite it.
    fn retire_previous_daemon_for_offline_commit(&self) {
        let seen_instances = self.host_client.note_offline_commit();
        let mut cache = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev_id) = cache.active_daemon_instance_id {
            if prev_id != 0 {
                cache.retired_daemon_instances.insert(prev_id);
            }
            cache.applied_daemon_prefs_revision = u64::MAX;
        }
        for id in seen_instances {
            if id != 0 {
                cache.retired_daemon_instances.insert(id);
            }
        }
        cache.daemon_connected = false;
        cache.daemon_pid = None;
        cache.snapshot = None;
    }

    pub async fn update_preferences_and_emit(
        &self,
        mut prefs: AppPreferences,
        emit_prefs: impl FnOnce(&AppPreferences),
    ) -> Result<AppPreferences, String> {
        let _guard = self.prefs_update_lock.lock().await;
        prefs.default_scale_mode =
            sl_core::normalize_scale_mode(&prefs.default_scale_mode).to_string();

        if self.host_client.is_connected() {
            match self
                .host_client
                .request(IpcRequest::UpdatePreferences {
                    prefs: prefs.clone(),
                })
                .await
            {
                Ok(IpcResponsePayload::PreferencesState {
                    prefs: saved,
                    daemon_instance_id,
                    revision,
                }) => {
                    return self
                        .commit_daemon_preferences_ordered(
                            daemon_instance_id,
                            revision,
                            saved,
                            false,
                            emit_prefs,
                        )
                        .map(|(current, _)| current);
                }
                Ok(_) => {
                    return Err("unexpected IPC response for UpdatePreferences".to_string());
                }
                Err(HostIpcError::NotRunning | HostIpcError::Disconnected) => {
                    // Persistent client dropped concurrently; fall through to lock-guarded /
                    // one-shot IPC fallback below so we never silently race a live daemon.
                }
                Err(err) => return Err(map_host_ipc_err(err)),
            }
        }

        match acquire_hostd_lock(&self.config_dir) {
            Ok(_lock) => {
                // Hold `hostd.lock` across the direct disk write so `hostd` cannot start and
                // load stale preferences concurrently.
                let _publish_guard = self
                    .prefs_publish_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                self.controller
                    .update_local_preferences(prefs.clone(), true)
                    .map_err(|e| e.to_string())?;
                self.retire_previous_daemon_for_offline_commit();
                emit_prefs(&prefs);
                Ok(prefs)
            }
            Err(HostIpcError::AlreadyRunning) => {
                let conn = self.connect_oneshot_ipc().await?;
                let res = conn
                    .request(IpcRequest::UpdatePreferences {
                        prefs: prefs.clone(),
                    })
                    .await;
                conn.close();
                match res {
                    Ok(IpcResponsePayload::PreferencesState {
                        prefs: saved,
                        daemon_instance_id,
                        revision,
                    }) => self
                        .commit_daemon_preferences_ordered(
                            daemon_instance_id,
                            revision,
                            saved,
                            false,
                            emit_prefs,
                        )
                        .map(|(current, _)| current),
                    Ok(_) => Err("unexpected IPC response for UpdatePreferences".to_string()),
                    Err(
                        HostIpcError::NotRunning
                        | HostIpcError::Disconnected
                        | HostIpcError::Timeout,
                    ) => Err(HOST_DAEMON_STARTING_ERR.to_string()),
                    Err(err) => Err(map_host_ipc_err(err)),
                }
            }
            Err(err) => Err(err.to_string()),
        }
    }

    pub async fn update_preferences(&self, prefs: AppPreferences) -> Result<(), String> {
        self.update_preferences_and_emit(prefs, |_| {})
            .await
            .map(|_| ())
    }

    /// Applies a field-scoped [`PreferencesPatch`] under `self.prefs_update_lock`, sending
    /// `IpcRequest::PatchPreferences` to `screenlink-hostd` when online (or merging onto
    /// authoritative on-disk preferences under `hostd.lock` when offline) so only `Some(...)`
    /// fields are modified and concurrent external updates are never clobbered.
    ///
    /// Invokes `emit_prefs` synchronously under `prefs_publish_lock` ONLY when the resulting
    /// preference revision is accepted (stale or old-instance replies never emit stale events).
    pub async fn apply_preferences_patch_and_emit(
        &self,
        patch: PreferencesPatch,
        emit_prefs: impl FnOnce(&AppPreferences),
    ) -> Result<AppPreferences, String> {
        let _guard = self.prefs_update_lock.lock().await;

        if self.host_client.is_connected() {
            match self
                .host_client
                .request(IpcRequest::PatchPreferences {
                    patch: patch.clone(),
                })
                .await
            {
                Ok(IpcResponsePayload::PreferencesState {
                    prefs: saved,
                    daemon_instance_id,
                    revision,
                }) => {
                    return self
                        .commit_daemon_preferences_ordered(
                            daemon_instance_id,
                            revision,
                            saved,
                            false,
                            emit_prefs,
                        )
                        .map(|(current, _)| current);
                }
                Ok(_) => {
                    return Err("unexpected IPC response for PatchPreferences".to_string());
                }
                Err(HostIpcError::NotRunning | HostIpcError::Disconnected) => {
                    // Persistent client dropped concurrently; fall through to lock-guarded /
                    // one-shot IPC fallback below so we never silently race a live daemon.
                }
                Err(err) => return Err(map_host_ipc_err(err)),
            }
        }

        match acquire_hostd_lock(&self.config_dir) {
            Ok(_lock) => {
                // Hold `hostd.lock` across loading authoritative disk preferences and saving
                // the merged result so `hostd` cannot start and load stale preferences concurrently.
                let prefs_path = self.config_dir.join("preferences.json");
                let mut next = if prefs_path.exists() {
                    AppPreferences::load_or_default(&prefs_path).map_err(|e| e.to_string())?
                } else {
                    self.controller.get_preferences()
                };
                next.apply_patch(patch);
                next.default_scale_mode =
                    sl_core::normalize_scale_mode(&next.default_scale_mode).to_string();
                let _publish_guard = self
                    .prefs_publish_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                self.controller
                    .update_local_preferences(next.clone(), true)
                    .map_err(|e| e.to_string())?;
                self.retire_previous_daemon_for_offline_commit();
                emit_prefs(&next);
                Ok(next)
            }
            Err(HostIpcError::AlreadyRunning) => {
                let conn = self.connect_oneshot_ipc().await?;
                let res = conn.request(IpcRequest::PatchPreferences { patch }).await;
                conn.close();
                match res {
                    Ok(IpcResponsePayload::PreferencesState {
                        prefs: saved,
                        daemon_instance_id,
                        revision,
                    }) => self
                        .commit_daemon_preferences_ordered(
                            daemon_instance_id,
                            revision,
                            saved,
                            false,
                            emit_prefs,
                        )
                        .map(|(current, _)| current),
                    Ok(_) => Err("unexpected IPC response for PatchPreferences".to_string()),
                    Err(
                        HostIpcError::NotRunning
                        | HostIpcError::Disconnected
                        | HostIpcError::Timeout,
                    ) => Err(HOST_DAEMON_STARTING_ERR.to_string()),
                    Err(err) => Err(map_host_ipc_err(err)),
                }
            }
            Err(err) => Err(err.to_string()),
        }
    }

    pub async fn apply_preferences_patch(
        &self,
        patch: PreferencesPatch,
    ) -> Result<AppPreferences, String> {
        self.apply_preferences_patch_and_emit(patch, |_| {}).await
    }

    pub async fn list_discovered_peers_dto(&self) -> Vec<DiscoveredPeerInfo> {
        if self.host_client.is_connected() {
            match self
                .host_client
                .request(IpcRequest::ListDiscoveredPeers)
                .await
            {
                Ok(IpcResponsePayload::DiscoveredPeers(raw_peers)) => {
                    let trusted_ids = self.trusted_peer_ids_for_enrichment();
                    return self
                        .controller
                        .enrich_discovered_peers(raw_peers, &trusted_ids);
                }
                Ok(_) => {
                    warn!("unexpected IPC response payload for ListDiscoveredPeers; falling back to passive discovery");
                }
                Err(err) => {
                    warn!(%err, "ListDiscoveredPeers IPC failed; falling back to passive discovery");
                }
            }
        }

        let raw_peers = self.controller.list_passive_discovered_peers();
        let trusted_ids = self.load_offline_trusted_peer_ids();
        self.controller
            .enrich_discovered_peers(raw_peers, &trusted_ids)
    }

    pub async fn list_trusted_peers_dto(&self) -> Result<Vec<TrustedPeerInfo>, String> {
        if self.host_client.is_connected() {
            match self.host_client.request(IpcRequest::ListTrustedPeers).await {
                Ok(IpcResponsePayload::TrustedPeers(peers)) => return Ok(peers),
                Ok(_) => {
                    return Err("unexpected IPC response for ListTrustedPeers".to_string());
                }
                Err(HostIpcError::NotRunning | HostIpcError::Disconnected) => {
                    // Fall through to offline `trusted_peers.json` read.
                }
                Err(err) => return Err(map_host_ipc_err(err)),
            }
        }

        let store = TrustedPeerStore::load(self.config_dir.join("trusted_peers.json"))
            .map_err(|e| e.to_string())?;
        Ok(store
            .list()
            .into_iter()
            .map(TrustedPeerInfo::from)
            .collect())
    }

    fn revoke_trusted_peer_on_disk_locked(
        &self,
        device_id: &DeviceId,
    ) -> Result<(bool, Option<Vec<TrustedPeerInfo>>), String> {
        let mut store = TrustedPeerStore::load(self.config_dir.join("trusted_peers.json"))
            .map_err(|e| e.to_string())?;
        let removed = store.revoke(device_id).map_err(|e| e.to_string())?;
        let updated = if removed {
            Some(
                store
                    .list()
                    .into_iter()
                    .map(TrustedPeerInfo::from)
                    .collect(),
            )
        } else {
            None
        };
        Ok((removed, updated))
    }

    fn apply_online_trusted_peer_revoke(&self, device_id: &DeviceId, removed: bool) {
        if removed {
            let mut cache = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut snap) = cache.snapshot {
                snap.trusted_peers.retain(|p| p.device_id != *device_id);
            }
        }
    }

    /// Revoke a trusted peer directly in `trusted_peers.json` when `hostd` is offline.
    pub fn revoke_trusted_peer_offline(
        &self,
        device_id: &DeviceId,
    ) -> Result<(bool, Option<Vec<TrustedPeerInfo>>), String> {
        let _lock = match acquire_hostd_lock(&self.config_dir) {
            Ok(lock) => lock,
            Err(HostIpcError::AlreadyRunning) => {
                return Err(HOST_DAEMON_STARTING_ERR.to_string());
            }
            Err(err) => return Err(err.to_string()),
        };
        self.revoke_trusted_peer_on_disk_locked(device_id)
    }

    /// Revoke a trusted peer either through live `hostd` IPC or directly on disk when offline.
    /// Returns `(removed, offline_updated_list)` where `Some(list)` indicates the caller should
    /// emit `CoreEvent::TrustedPeersChanged(list)` (online revokes receive it from `hostd`).
    pub async fn revoke_trusted_peer(
        &self,
        device_id: DeviceId,
    ) -> Result<(bool, Option<Vec<TrustedPeerInfo>>), String> {
        if self.host_client.is_connected() {
            match self
                .host_client
                .request(IpcRequest::RevokeTrustedPeer {
                    device_id: device_id.clone(),
                })
                .await
            {
                Ok(IpcResponsePayload::Revoked(removed)) => {
                    self.apply_online_trusted_peer_revoke(&device_id, removed);
                    return Ok((removed, None));
                }
                Ok(_) => {
                    return Err("unexpected IPC response for RevokeTrustedPeer".to_string());
                }
                Err(HostIpcError::NotRunning | HostIpcError::Disconnected) => {
                    // Persistent client dropped concurrently; fall through to lock-guarded /
                    // one-shot IPC fallback below so we never silently race a live daemon.
                }
                Err(err) => return Err(map_host_ipc_err(err)),
            }
        }

        match acquire_hostd_lock(&self.config_dir) {
            Ok(_lock) => self.revoke_trusted_peer_on_disk_locked(&device_id),
            Err(HostIpcError::AlreadyRunning) => {
                let conn = self.connect_oneshot_ipc().await?;
                let res = conn
                    .request(IpcRequest::RevokeTrustedPeer {
                        device_id: device_id.clone(),
                    })
                    .await;
                conn.close();
                match res {
                    Ok(IpcResponsePayload::Revoked(removed)) => {
                        self.apply_online_trusted_peer_revoke(&device_id, removed);
                        Ok((removed, None))
                    }
                    Ok(_) => Err("unexpected IPC response for RevokeTrustedPeer".to_string()),
                    Err(
                        HostIpcError::NotRunning
                        | HostIpcError::Disconnected
                        | HostIpcError::Timeout,
                    ) => Err(HOST_DAEMON_STARTING_ERR.to_string()),
                    Err(err) => Err(map_host_ipc_err(err)),
                }
            }
            Err(err) => Err(err.to_string()),
        }
    }

    pub async fn recheck_permissions(&self) -> Result<PermissionReport, String> {
        let resp = self
            .host_client
            .request(IpcRequest::RecheckPermissions)
            .await
            .map_err(map_host_ipc_err)?;
        match resp {
            IpcResponsePayload::Permissions(report) => {
                let mut cache = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mut snap) = cache.snapshot {
                    snap.permissions = report.clone();
                }
                Ok(report)
            }
            _ => Err("unexpected IPC response for RecheckPermissions".to_string()),
        }
    }

    pub async fn open_permission_settings(&self) -> Result<(), String> {
        let resp = self
            .host_client
            .request(IpcRequest::OpenPermissionSettings)
            .await
            .map_err(map_host_ipc_err)?;
        match resp {
            IpcResponsePayload::Ack => Ok(()),
            _ => Err("unexpected IPC response for OpenPermissionSettings".to_string()),
        }
    }

    pub async fn submit_host_approval(
        &self,
        request_id: u64,
        decision: HostApprovalDecision,
    ) -> Result<(), String> {
        let resp = self
            .host_client
            .request(IpcRequest::SubmitApproval {
                request_id,
                decision,
            })
            .await
            .map_err(map_host_ipc_err)?;
        match resp {
            IpcResponsePayload::Ack => {
                let mut cache = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mut snap) = cache.snapshot {
                    snap.pending_approvals
                        .retain(|p| p.request_id != request_id);
                }
                Ok(())
            }
            _ => Err("unexpected IPC response for SubmitApproval".to_string()),
        }
    }

    pub async fn disconnect_active_host_session(&self) -> Result<(), String> {
        let resp = self
            .host_client
            .request(IpcRequest::DisconnectActiveSession)
            .await
            .map_err(map_host_ipc_err)?;
        match resp {
            IpcResponsePayload::Ack => {
                let mut cache = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mut snap) = cache.snapshot {
                    snap.active_incoming = None;
                }
                Ok(())
            }
            _ => Err("unexpected IPC response for DisconnectActiveSession".to_string()),
        }
    }

    pub async fn set_accepting_connections(&self, accepting: bool) -> Result<(), String> {
        let _guard = self.prefs_update_lock.lock().await;
        let resp = self
            .host_client
            .request(IpcRequest::SetAcceptingConnections { accepting })
            .await
            .map_err(map_host_ipc_err)?;
        match resp {
            // Let the daemon's versioned `HostStateChanged` notification update `host_cache`,
            // sync `controller`, and publish `PREFERENCES_CHANGED_TOPIC` + `HOST_DAEMON_STATE_TOPIC`
            // in strict revision order rather than mutating cache directly from an unversioned Ack.
            IpcResponsePayload::Ack => Ok(()),
            _ => Err("unexpected IPC response for SetAcceptingConnections".to_string()),
        }
    }

    /// Apply a notification from `HostIpcClient`, updating cached daemon state, toggling
    /// passive LAN discovery fallback, syncing in-memory preferences, invoking `emit_prefs`
    /// synchronously under `prefs_publish_lock` for accepted preference updates, and returning
    /// any `CoreEvent`s that should be forwarded to `CORE_EVENT_TOPIC`.
    pub fn apply_host_notification_with_prefs(
        &self,
        notif: &HostClientNotification,
        mut emit_prefs: impl FnMut(&AppPreferences),
    ) -> Vec<CoreEvent> {
        match notif {
            HostClientNotification::Connected {
                daemon_pid,
                snapshot,
                ..
            } => {
                let mut incoming_prefs = snapshot.preferences.clone();
                incoming_prefs.default_scale_mode =
                    sl_core::normalize_scale_mode(&incoming_prefs.default_scale_mode).to_string();
                let mut incoming_snap = snapshot.as_ref().clone();
                incoming_snap.preferences = incoming_prefs.clone();

                let _publish_guard = self
                    .prefs_publish_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let fallback_prefs = self.controller.get_preferences();

                let (is_retired, accepted_prefs) = {
                    let mut cache = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
                    if incoming_snap.daemon_instance_id != 0
                        && cache
                            .retired_daemon_instances
                            .contains(&incoming_snap.daemon_instance_id)
                    {
                        (true, None)
                    } else {
                        let same_instance_and_stale = incoming_snap.daemon_instance_id != 0
                            && cache.active_daemon_instance_id
                                == Some(incoming_snap.daemon_instance_id)
                            && incoming_snap.preferences_revision
                                < cache.applied_daemon_prefs_revision;

                        cache.daemon_connected = true;
                        cache.daemon_pid = Some(*daemon_pid);

                        if same_instance_and_stale {
                            let newer_prefs = cache
                                .snapshot
                                .as_ref()
                                .map(|s| s.preferences.clone())
                                .unwrap_or(fallback_prefs);
                            incoming_snap.preferences = newer_prefs.clone();
                            incoming_snap.local_info.display_name =
                                newer_prefs.display_name.clone();
                            incoming_snap.local_info.accepting_connections =
                                incoming_snap.local_info.host_active
                                    && newer_prefs.accepting_connections;
                            incoming_snap.preferences_revision =
                                cache.applied_daemon_prefs_revision;
                            cache.snapshot = Some(incoming_snap);
                            (false, None)
                        } else {
                            cache.active_daemon_instance_id =
                                Some(incoming_snap.daemon_instance_id);
                            cache.applied_daemon_prefs_revision =
                                incoming_snap.preferences_revision;
                            cache.snapshot = Some(incoming_snap);
                            (false, Some(incoming_prefs))
                        }
                    }
                };

                if is_retired {
                    return Vec::new();
                }

                self.controller.set_passive_discovery_enabled(false);
                if let Some(prefs) = accepted_prefs {
                    if let Err(err) = self
                        .controller
                        .update_local_preferences(prefs.clone(), false)
                    {
                        warn!(%err, "failed to sync controller preferences from hostd snapshot");
                    }
                    emit_prefs(&prefs);
                }
                Vec::new()
            }
            HostClientNotification::Resynced(snapshot)
            | HostClientNotification::Event(HostIpcEvent::HostStateChanged(snapshot)) => {
                let is_resync = matches!(notif, HostClientNotification::Resynced(_));
                let mut incoming_prefs = snapshot.preferences.clone();
                incoming_prefs.default_scale_mode =
                    sl_core::normalize_scale_mode(&incoming_prefs.default_scale_mode).to_string();
                let mut incoming_snap = snapshot.as_ref().clone();
                incoming_snap.preferences = incoming_prefs.clone();
                let incoming_instance = incoming_snap.daemon_instance_id;
                let incoming_rev = incoming_snap.preferences_revision;
                let pid = self.host_client.daemon_pid();

                let _publish_guard = self
                    .prefs_publish_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let fallback_prefs = self.controller.get_preferences();

                let (same_or_uninit, accepted_prefs, should_emit) = {
                    let mut cache = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
                    let prev_instance = cache.active_daemon_instance_id;
                    let prev_rev = cache.applied_daemon_prefs_revision;
                    let prev_prefs = cache.snapshot.as_ref().map(|s| s.preferences.clone());

                    let same_or_uninit =
                        prev_instance.is_none() || prev_instance == Some(incoming_instance);
                    let retired_by_offline_commit = (incoming_instance != 0
                        && cache.retired_daemon_instances.contains(&incoming_instance))
                        || (prev_instance == Some(incoming_instance) && prev_rev == u64::MAX);

                    if !same_or_uninit || retired_by_offline_commit {
                        (false, None, false)
                    } else if incoming_rev >= prev_rev {
                        cache.daemon_connected = true;
                        if cache.daemon_pid.is_none() {
                            cache.daemon_pid = pid;
                        }
                        cache.active_daemon_instance_id = Some(incoming_instance);
                        cache.applied_daemon_prefs_revision = incoming_rev;
                        cache.snapshot = Some(incoming_snap);
                        let should_emit = prev_instance.is_none()
                            || incoming_rev > prev_rev
                            || prev_prefs.as_ref() != Some(&incoming_prefs);
                        (true, Some(incoming_prefs), should_emit)
                    } else {
                        // Same daemon instance, stale preferences revision: keep newer preferences
                        // and derived local_info fields while still refreshing non-pref snapshot state.
                        cache.daemon_connected = true;
                        if cache.daemon_pid.is_none() {
                            cache.daemon_pid = pid;
                        }
                        let newer_prefs = prev_prefs.unwrap_or(fallback_prefs);
                        incoming_snap.preferences = newer_prefs.clone();
                        incoming_snap.local_info.display_name = newer_prefs.display_name.clone();
                        incoming_snap.local_info.accepting_connections =
                            incoming_snap.local_info.host_active
                                && newer_prefs.accepting_connections;
                        incoming_snap.preferences_revision = prev_rev;
                        cache.snapshot = Some(incoming_snap);
                        (true, None, false)
                    }
                };

                if is_resync && same_or_uninit {
                    self.controller.set_passive_discovery_enabled(false);
                }
                if let Some(prefs) = accepted_prefs {
                    if let Err(err) = self
                        .controller
                        .update_local_preferences(prefs.clone(), false)
                    {
                        if is_resync {
                            warn!(%err, "failed to sync controller preferences on hostd resync");
                        } else {
                            warn!(%err, "failed to sync controller preferences from HostStateChanged");
                        }
                    }
                    if should_emit {
                        emit_prefs(&prefs);
                    }
                }
                Vec::new()
            }
            HostClientNotification::Disconnected => {
                {
                    let _publish_guard = self
                        .prefs_publish_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let mut cache = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
                    cache.daemon_connected = false;
                    cache.daemon_pid = None;
                    cache.snapshot = None;
                }
                self.controller.set_passive_discovery_enabled(true);
                Vec::new()
            }
            HostClientNotification::Event(HostIpcEvent::Core(core_ev)) => {
                {
                    let mut cache = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(ref mut snap) = cache.snapshot {
                        apply_host_core_event_to_snapshot(snap, core_ev);
                    }
                }
                vec![core_ev.as_ref().clone()]
            }
        }
    }

    /// Apply a notification from `HostIpcClient`, updating cached daemon state, toggling
    /// passive LAN discovery fallback, syncing in-memory preferences, and returning any
    /// `CoreEvent`s that should be forwarded to `CORE_EVENT_TOPIC`.
    pub fn apply_host_notification(&self, notif: &HostClientNotification) -> Vec<CoreEvent> {
        self.apply_host_notification_with_prefs(notif, |_| {})
    }

    fn assemble_host_service_status(&self, cache: &CachedHostState) -> HostServiceStatusDto {
        let (
            service_mechanism,
            autostart_installed,
            registered_binary_path,
            expected_binary_path,
            path_mismatch,
        ) = match cache.service_meta {
            Some(ref meta) => (
                meta.mechanism,
                meta.autostart_installed,
                meta.registered_binary_path.clone(),
                meta.expected_binary_path.clone(),
                meta.path_mismatch,
            ),
            None => (
                default_service_mechanism(),
                false,
                None,
                self.service_manager
                    .expected_binary_path()
                    .map(Path::to_path_buf),
                false,
            ),
        };

        let hostd_binary_found = expected_binary_path.as_deref().is_some_and(|p| p.is_file());
        let hostd_binary_path = expected_binary_path.map(|p| p.to_string_lossy().into_owned());
        let registered_binary_path =
            registered_binary_path.map(|p| p.to_string_lossy().into_owned());
        let (daemon_pid, pending_approvals, active_incoming, preferences) =
            if cache.daemon_connected {
                let (approvals, incoming, preferences) = match cache.snapshot {
                    Some(ref snap) => (
                        snap.pending_approvals.clone(),
                        snap.active_incoming.clone(),
                        Some(snap.preferences.clone()),
                    ),
                    None => (Vec::new(), None, None),
                };
                (cache.daemon_pid, approvals, incoming, preferences)
            } else {
                (None, Vec::new(), None, None)
            };

        HostServiceStatusDto {
            daemon_connected: cache.daemon_connected,
            daemon_pid,
            autostart_installed,
            path_mismatch,
            hostd_binary_found,
            hostd_binary_path,
            registered_binary_path,
            service_mechanism,
            pending_approvals,
            active_incoming,
            preferences,
        }
    }

    /// Fast synchronous builder combining cached autostart/binary metadata with live IPC state.
    /// Never probes IPC or invokes platform service tools, preventing head-of-line blocking in
    /// the `host_ipc_rx` notification forwarder.
    pub fn build_cached_host_service_status(&self) -> HostServiceStatusDto {
        let cache = self
            .host_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.assemble_host_service_status(&cache)
    }

    /// Builds and emits [`HostServiceStatusDto`] while holding `prefs_publish_lock` so
    /// `HOST_DAEMON_STATE_TOPIC` payloads (which carry `preferences`) cannot overtake or reorder
    /// against `PREFERENCES_CHANGED_TOPIC` emissions.
    pub fn emit_cached_host_service_status(&self, emit: impl FnOnce(&HostServiceStatusDto)) {
        let _publish_guard = self
            .prefs_publish_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dto = self.build_cached_host_service_status();
        emit(&dto);
    }

    /// Update cached autostart/binary metadata from a queried [`ServiceStatus`] and merge with
    /// live daemon state into [`HostServiceStatusDto`].
    pub fn build_host_service_status_from(&self, svc: ServiceStatus) -> HostServiceStatusDto {
        let meta = CachedServiceMeta::from(&svc);
        let cache = {
            let mut guard = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.service_meta = Some(meta);
            guard.clone()
        };
        self.assemble_host_service_status(&cache)
    }

    /// Updates cached service metadata and emits [`HostServiceStatusDto`] under
    /// `prefs_publish_lock` so service-status updates share strict ordering with preference events.
    pub fn build_and_emit_host_service_status_from(
        &self,
        svc: ServiceStatus,
        emit: impl FnOnce(&HostServiceStatusDto),
    ) -> HostServiceStatusDto {
        let _publish_guard = self
            .prefs_publish_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dto = self.build_host_service_status_from(svc);
        emit(&dto);
        dto
    }

    /// Refresh cached autostart/binary metadata via `ServiceManager::status()` off the hot path.
    /// Returns `Some(dto)` if the cached metadata changed (or was previously uninitialized), or
    /// `None` if a refresh is already in flight or the metadata is unchanged.
    pub async fn refresh_service_metadata(&self) -> Option<HostServiceStatusDto> {
        self.refresh_service_metadata_and_emit(|_| {}).await
    }

    /// Refreshes cached service metadata and, if changed, emits [`HostServiceStatusDto`] under
    /// `prefs_publish_lock` so it shares strict ordering with `PREFERENCES_CHANGED_TOPIC`.
    pub async fn refresh_service_metadata_and_emit(
        &self,
        emit: impl FnOnce(&HostServiceStatusDto),
    ) -> Option<HostServiceStatusDto> {
        if self
            .service_meta_refreshing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return None;
        }
        struct RefreshGuard<'a>(&'a AtomicBool);
        impl Drop for RefreshGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = RefreshGuard(&self.service_meta_refreshing);

        let svc = self.service_manager.status().await;
        let next_meta = CachedServiceMeta::from(&svc);
        let _publish_guard = self
            .prefs_publish_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (changed, cache) = {
            let mut guard = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
            let changed = guard.service_meta.as_ref() != Some(&next_meta);
            guard.service_meta = Some(next_meta);
            (changed, guard.clone())
        };
        if changed {
            let dto = self.assemble_host_service_status(&cache);
            emit(&dto);
            Some(dto)
        } else {
            None
        }
    }

    pub async fn build_host_service_status(&self) -> HostServiceStatusDto {
        let svc = self.service_manager.status().await;
        self.build_host_service_status_from(svc)
    }

    pub async fn wait_for_daemon_connected(&self, expected_pid: Option<u32>, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut last_retrigger = tokio::time::Instant::now();
        loop {
            let ready = {
                let cache = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
                cache.daemon_connected
                    && expected_pid.is_none_or(|pid| cache.daemon_pid == Some(pid))
            };
            if ready || tokio::time::Instant::now() >= deadline {
                return;
            }
            if last_retrigger.elapsed() >= Duration::from_millis(250) {
                self.host_client.trigger_reconnect();
                last_retrigger = tokio::time::Instant::now();
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    pub async fn wait_for_daemon_disconnected(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if (!self.is_daemon_connected() && !self.host_client.is_connected())
                || tokio::time::Instant::now() >= deadline
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn trusted_peer_ids_for_enrichment(&self) -> HashSet<DeviceId> {
        let cache = self.host_cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.daemon_connected {
            if let Some(ref snap) = cache.snapshot {
                return snap
                    .trusted_peers
                    .iter()
                    .map(|p| p.device_id.clone())
                    .collect();
            }
        }
        drop(cache);
        self.load_offline_trusted_peer_ids()
    }

    fn load_offline_trusted_peer_ids(&self) -> HashSet<DeviceId> {
        TrustedPeerStore::load(self.config_dir.join("trusted_peers.json"))
            .map(|store| store.list().into_iter().map(|r| r.device_id).collect())
            .unwrap_or_default()
    }

    /// Record rejection state explicitly when `confirm_host_identity` fails due to Host rejection.
    pub fn record_session_rejected(&self, session_id: &str, reason: RejectReason) {
        if let Some(entry) = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(session_id)
        {
            entry.state = ControllerSessionState::Rejected(reason);
            entry.pending_identity_prompt = None;
        }
    }

    /// Record or update tracked session metadata when a standalone session window is created.
    pub fn register_session_window(&self, session: &ControllerSession, window_label: String) {
        let prefs = self.get_preferences();
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map
            .entry(session.session_id().to_string())
            .or_insert_with(|| TrackedSession::from_session(session, &prefs));
        entry.owner_window_label = Some(window_label);
        entry.state = session.state();
        if let Some(info) = session.host_info() {
            entry.host_info = Some(info);
        }
        if let Some(caps) = session.capabilities() {
            entry.capabilities = Some(caps);
        }
        let displays = session.displays();
        if !displays.is_empty() {
            entry.displays = displays;
        }
        entry.pending_identity_prompt = session.pending_identity_prompt();
        entry.capture_status = session.capture_status();
        entry.telemetry = session.telemetry();
        let (active_pipeline, applied_fps, pipeline_gen, active_display_id) =
            session.active_pipeline_state();
        entry.active_pipeline = active_pipeline;
        if applied_fps > 0 {
            entry.applied_fps = applied_fps;
        }
        entry.pipeline_generation = pipeline_gen;
        entry.active_display_id = active_display_id;
    }

    /// Enforces that `caller_window_label` is strictly the owning rendering session WebView
    /// for `session_id` (rejecting `"main"`, sibling windows, and unregistered sessions).
    pub fn verify_session_owner(
        &self,
        session_id: &str,
        caller_window_label: &str,
    ) -> Result<(), String> {
        let tracked_owner = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .and_then(|e| e.owner_window_label.clone());

        if let Some(owner) = tracked_owner {
            if owner == caller_window_label {
                return Ok(());
            }
            return Err(format!(
                "window '{caller_window_label}' is not authorized to control session '{session_id}'"
            ));
        }

        self.ws_bridge
            .verify_session_owner(session_id, caller_window_label)
            .map_err(|e| e.to_string())
    }

    /// Owner-checked video codec negotiation helper used by `commands::negotiate_video_codec`.
    pub async fn negotiate_video_codec_for_window(
        &self,
        session_id: &str,
        caller_window_label: &str,
        preferred_codec: Option<VideoCodecKind>,
        accepted_profiles: Vec<AvcProfileSpec>,
        supported_modes: Vec<HwVideoModeCap>,
    ) -> Result<(), String> {
        self.verify_session_owner(session_id, caller_window_label)?;
        let session = self
            .controller
            .get_controller_session(session_id)
            .ok_or_else(|| format!("session not found: {session_id}"))?;
        session
            .negotiate_video_pipeline(preferred_codec, accepted_profiles, supported_modes)
            .await
            .map_err(|e| e.to_string())
    }

    /// Update cached per-session snapshot fields from the `ControllerRuntime` `CoreEvent` stream.
    pub fn apply_core_event(&self, event: &CoreEvent) {
        let prefs = self.get_preferences();
        let live_session = match event {
            CoreEvent::HostIdentityConfirmationRequired(prompt) => {
                self.controller.get_controller_session(&prompt.session_id)
            }
            CoreEvent::ControllerSessionActivated { session_id, .. } => {
                self.controller.get_controller_session(session_id)
            }
            _ => None,
        };
        let mut unregister_sid: Option<String> = None;
        {
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            match event {
                CoreEvent::HostIdentityConfirmationRequired(prompt) => {
                    let entry = map.entry(prompt.session_id.clone()).or_insert_with(|| {
                        live_session
                            .as_deref()
                            .map(|s| TrackedSession::from_session(s, &prefs))
                            .unwrap_or_else(|| TrackedSession::from_prefs(&prefs))
                    });
                    entry.state = ControllerSessionState::PendingHostIdentityConfirmation;
                    entry.pending_identity_prompt = Some((**prompt).clone());
                }
                CoreEvent::ControllerSessionActivated {
                    session_id,
                    host_info,
                    capabilities,
                    displays,
                    trusted,
                } => {
                    let entry = map.entry(session_id.clone()).or_insert_with(|| {
                        live_session
                            .as_deref()
                            .map(|s| TrackedSession::from_session(s, &prefs))
                            .unwrap_or_else(|| TrackedSession::from_prefs(&prefs))
                    });
                    entry.state = ControllerSessionState::Active;
                    entry.host_info = Some(host_info.clone());
                    entry.capabilities = Some(capabilities.clone());
                    entry.displays = displays.clone();
                    if entry.pipeline_generation == 0 {
                        if let Some(primary_id) = displays
                            .iter()
                            .find(|d| d.is_primary)
                            .or_else(|| displays.first())
                            .map(|d| d.id)
                        {
                            entry.active_display_id = primary_id;
                        }
                    }
                    entry.pending_identity_prompt = None;
                    entry.trusted = *trusted;
                }
                CoreEvent::ControllerSessionRejected { session_id, reason } => {
                    if let Some(entry) = map.get_mut(session_id) {
                        entry.state = ControllerSessionState::Rejected(*reason);
                        entry.pending_identity_prompt = None;
                    }
                    unregister_sid = Some(session_id.clone());
                }
                CoreEvent::ControllerSessionClosed { session_id, reason } => {
                    if let Some(entry) = map.get_mut(session_id) {
                        if !matches!(entry.state, ControllerSessionState::Rejected(_)) {
                            entry.state = ControllerSessionState::Closed(reason.clone());
                        }
                        entry.pending_identity_prompt = None;
                    }
                    unregister_sid = Some(session_id.clone());
                }
                CoreEvent::CaptureStatusChanged { session_id, status } => {
                    if let Some(entry) = map.get_mut(session_id) {
                        entry.capture_status = *status;
                    }
                }
                CoreEvent::VideoPipelineChanged {
                    session_id,
                    generation,
                    active,
                    applied_fps,
                    display_id,
                    ..
                } => {
                    if let Some(entry) = map.get_mut(session_id) {
                        // Never overwrite committed snapshot fields with an uncommitted HwH264
                        // candidate announcement before promotion (`F-008`). Tile announcements
                        // commit immediately.
                        if *active == VideoPipelineKind::Tile
                            && *generation >= entry.pipeline_generation
                        {
                            entry.active_pipeline = VideoPipelineKind::Tile;
                            entry.applied_fps = *applied_fps;
                            entry.pipeline_generation = *generation;
                            entry.active_display_id = *display_id;
                            entry.telemetry.active_pipeline = VideoPipelineKind::Tile;
                            entry.telemetry.applied_fps = *applied_fps;
                        }
                    }
                }
                CoreEvent::CursorShapeUpdated(cursor) => {
                    if let Some(entry) = map.get_mut(&cursor.session_id) {
                        entry.cursor = Some(cursor.clone());
                    }
                }
                CoreEvent::TelemetryUpdated {
                    session_id,
                    telemetry,
                } => {
                    if let Some(entry) = map.get_mut(session_id) {
                        entry.telemetry = *telemetry;
                    }
                }
                _ => {}
            }
        }

        // Release `self.sessions` mutex BEFORE calling into `WsBridgeServer` to preserve lock order.
        if let Some(sid) = unregister_sid {
            self.ws_bridge.unregister_session(&sid);
        }
    }

    pub fn update_session_quality(&self, session_id: &str, mode: QualityMode) {
        if let Some(entry) = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(session_id)
        {
            entry.quality_mode = mode;
        }
    }

    pub fn update_session_resolution(&self, session_id: &str, preset: ResolutionPreset) {
        if let Some(entry) = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(session_id)
        {
            entry.resolution_preset = preset;
        }
    }

    pub fn update_session_target_fps(&self, session_id: &str, fps: TargetFps) {
        if let Some(entry) = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(session_id)
        {
            entry.target_fps = fps;
        }
    }

    pub fn update_session_clipboard(&self, session_id: &str, enabled: bool) {
        if let Some(entry) = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(session_id)
        {
            entry.clipboard_enabled = enabled;
        }
    }

    fn require_controller_session(
        &self,
        session_id: &str,
    ) -> Result<Arc<ControllerSession>, String> {
        self.controller
            .get_controller_session(session_id)
            .ok_or_else(|| format!("session not found: {session_id}"))
    }

    /// Serializes a remote HUD quality change across the live QUIC control stream,
    /// `TrackedSession`, and durable preferences persistence so overlapping commands cannot
    /// invert live session state vs. saved defaults.
    pub async fn set_session_quality_and_persist(
        &self,
        session_id: &str,
        mode: QualityMode,
        emit_prefs: impl FnOnce(&AppPreferences),
    ) -> Result<Option<String>, String> {
        let _hud_guard = self.hud_setting_lock.lock().await;
        let session = self.require_controller_session(session_id)?;
        session
            .set_quality_mode(mode)
            .await
            .map_err(|e| e.to_string())?;
        self.update_session_quality(session_id, mode);
        match self
            .apply_preferences_patch_and_emit(
                PreferencesPatch {
                    default_quality: Some(mode),
                    ..Default::default()
                },
                emit_prefs,
            )
            .await
        {
            Ok(_) => Ok(None),
            Err(err) => {
                warn!(%err, ?mode, "failed to persist quality preference from remote HUD");
                Ok(Some(err))
            }
        }
    }

    /// Serializes a remote HUD resolution preset change across the live QUIC control stream,
    /// `TrackedSession`, and durable preferences persistence.
    pub async fn set_session_resolution_and_persist(
        &self,
        session_id: &str,
        preset: ResolutionPreset,
        emit_prefs: impl FnOnce(&AppPreferences),
    ) -> Result<Option<String>, String> {
        let _hud_guard = self.hud_setting_lock.lock().await;
        let session = self.require_controller_session(session_id)?;
        session
            .set_resolution_preset(preset)
            .await
            .map_err(|e| e.to_string())?;
        self.update_session_resolution(session_id, preset);
        match self
            .apply_preferences_patch_and_emit(
                PreferencesPatch {
                    default_resolution: Some(preset),
                    ..Default::default()
                },
                emit_prefs,
            )
            .await
        {
            Ok(_) => Ok(None),
            Err(err) => {
                warn!(%err, ?preset, "failed to persist resolution preference from remote HUD");
                Ok(Some(err))
            }
        }
    }

    /// Serializes a remote HUD target FPS change across the live QUIC control stream,
    /// `TrackedSession`, and durable preferences persistence.
    pub async fn set_session_target_fps_and_persist(
        &self,
        session_id: &str,
        fps: TargetFps,
        emit_prefs: impl FnOnce(&AppPreferences),
    ) -> Result<Option<String>, String> {
        let _hud_guard = self.hud_setting_lock.lock().await;
        let session = self.require_controller_session(session_id)?;
        session
            .set_target_fps(fps)
            .await
            .map_err(|e| e.to_string())?;
        self.update_session_target_fps(session_id, fps);
        match self
            .apply_preferences_patch_and_emit(
                PreferencesPatch {
                    target_fps: Some(fps),
                    ..Default::default()
                },
                emit_prefs,
            )
            .await
        {
            Ok(_) => Ok(None),
            Err(err) => {
                warn!(%err, ?fps, "failed to persist target FPS preference from remote HUD");
                Ok(Some(err))
            }
        }
    }

    /// Serializes a remote HUD clipboard toggle across the live QUIC control stream,
    /// `TrackedSession`, and durable preferences persistence.
    pub async fn set_session_clipboard_and_persist(
        &self,
        session_id: &str,
        enabled: bool,
        emit_prefs: impl FnOnce(&AppPreferences),
    ) -> Result<Option<String>, String> {
        let _hud_guard = self.hud_setting_lock.lock().await;
        let session = self.require_controller_session(session_id)?;
        session
            .set_clipboard_enabled(enabled)
            .await
            .map_err(|e| e.to_string())?;
        self.update_session_clipboard(session_id, enabled);
        match self
            .apply_preferences_patch_and_emit(
                PreferencesPatch {
                    clipboard_enabled: Some(enabled),
                    ..Default::default()
                },
                emit_prefs,
            )
            .await
        {
            Ok(_) => Ok(None),
            Err(err) => {
                warn!(%err, enabled, "failed to persist clipboard preference from remote HUD");
                Ok(Some(err))
            }
        }
    }

    /// Build a live snapshot for `session_id`, enforcing caller window ownership.
    pub fn snapshot_for_window(
        &self,
        session_id: &str,
        caller_window_label: &str,
    ) -> Result<SessionSnapshot, String> {
        let tracked = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned();

        let live = self.controller.get_controller_session(session_id);
        if tracked.is_none() && live.is_none() {
            return Err(format!("session not found: {session_id}"));
        }

        if let Some(owner) = tracked
            .as_ref()
            .and_then(|t| t.owner_window_label.as_deref())
        {
            if caller_window_label != owner && caller_window_label != "main" {
                return Err(format!(
                    "window '{caller_window_label}' is not authorized to read session '{session_id}'"
                ));
            }
        }

        let prefs = self.get_preferences();
        let base = tracked.unwrap_or_else(|| {
            live.as_deref()
                .map(|s| TrackedSession::from_session(s, &prefs))
                .unwrap_or_else(|| TrackedSession::from_prefs(&prefs))
        });

        if let Some(sess) = live {
            let live_displays = sess.displays();
            let (active_pipeline, applied_fps, pipeline_generation, active_display_id) =
                sess.active_pipeline_state();
            Ok(SessionSnapshot {
                session_id: session_id.to_string(),
                state: sess.state(),
                host_info: sess.host_info().or(base.host_info),
                capabilities: sess.capabilities().or(base.capabilities),
                displays: if live_displays.is_empty() {
                    base.displays
                } else {
                    live_displays
                },
                pending_identity_prompt: sess.pending_identity_prompt(),
                capture_status: sess.capture_status(),
                telemetry: sess.telemetry(),
                clipboard_enabled: base.clipboard_enabled,
                quality_mode: base.quality_mode,
                resolution_preset: base.resolution_preset,
                target_fps: base.target_fps,
                cursor: base.cursor,
                trusted: base.trusted,
                active_pipeline,
                applied_fps,
                pipeline_generation,
                active_display_id,
            })
        } else {
            Ok(SessionSnapshot {
                session_id: session_id.to_string(),
                state: base.state,
                host_info: base.host_info,
                capabilities: base.capabilities,
                displays: base.displays,
                pending_identity_prompt: base.pending_identity_prompt,
                capture_status: base.capture_status,
                telemetry: base.telemetry,
                clipboard_enabled: base.clipboard_enabled,
                quality_mode: base.quality_mode,
                resolution_preset: base.resolution_preset,
                target_fps: base.target_fps,
                cursor: base.cursor,
                trusted: base.trusted,
                active_pipeline: base.active_pipeline,
                applied_fps: base.applied_fps,
                pipeline_generation: base.pipeline_generation,
                active_display_id: base.active_display_id,
            })
        }
    }

    /// Idempotently unregister a session from the WS bridge and close its QUIC session.
    pub async fn teardown_session(
        &self,
        session_id: &str,
        reason: SessionCloseReason,
        remove_snapshot: bool,
    ) {
        self.ws_bridge.unregister_session(session_id);
        match self
            .controller
            .close_controller_session(session_id, reason.clone())
            .await
        {
            Ok(()) | Err(CoreError::SessionNotFound(_)) => {}
            Err(err) => {
                warn!(%err, session_id, "error closing controller session during teardown");
            }
        }
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if remove_snapshot {
            map.remove(session_id);
        } else if let Some(entry) = map.get_mut(session_id) {
            if !matches!(
                entry.state,
                ControllerSessionState::Closed(_) | ControllerSessionState::Rejected(_)
            ) {
                entry.state = ControllerSessionState::Closed(reason);
            }
            entry.pending_identity_prompt = None;
        }
    }

    pub fn remove_session_tracking(&self, session_id: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    /// Idempotently shut down the WebSocket bridge, local IPC client, and `ControllerRuntime`.
    ///
    /// NEVER sends `IpcRequest::ShutdownDaemon`: closing `screenlink-desktop` must leave
    /// `screenlink-hostd` running uninterrupted in the background.
    pub async fn shutdown(&self) {
        if self.shutdown_once.swap(true, Ordering::SeqCst) {
            return;
        }
        self.ws_bridge.shutdown();
        self.host_client.shutdown().await;
        self.controller.shutdown().await;
    }
}

fn apply_host_core_event_to_snapshot(snap: &mut HostDaemonSnapshot, event: &CoreEvent) {
    match event {
        CoreEvent::HostApprovalRequested(req) => {
            snap.pending_approvals
                .retain(|p| p.request_id != req.request_id);
            snap.pending_approvals.push(req.clone());
        }
        CoreEvent::HostApprovalExpired { request_id, .. }
        | CoreEvent::HostApprovalResolved { request_id } => {
            snap.pending_approvals
                .retain(|p| p.request_id != *request_id);
        }
        CoreEvent::HostSessionConnected {
            device_id,
            display_name,
            os_kind,
            remote_ip,
            trusted,
        } => {
            snap.active_incoming = Some(ActiveIncomingSessionInfo {
                device_id: device_id.clone(),
                display_name: display_name.clone(),
                os_kind: *os_kind,
                remote_ip: remote_ip.clone(),
                trusted: *trusted,
            });
        }
        CoreEvent::HostSessionDisconnected { device_id, .. }
            if snap
                .active_incoming
                .as_ref()
                .is_some_and(|active| active.device_id == *device_id) =>
        {
            snap.active_incoming = None;
        }
        CoreEvent::HostPortFallback { requested, actual } => {
            snap.port_fallback = Some(PortFallbackNotice {
                requested: *requested,
                actual: *actual,
            });
            snap.local_info.quic_port = *actual;
        }
        CoreEvent::InputElevationRequired { message } => {
            snap.last_elevation_notice = Some(message.clone());
        }
        CoreEvent::PermissionStatusChanged {
            report,
            host_active,
        } => {
            snap.permissions = report.clone();
            snap.local_info.host_active = *host_active;
        }
        CoreEvent::TrustedPeersChanged(peers) => {
            snap.trusted_peers = peers.clone();
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use sl_capture::{MockCapturer, MockCursorCapturer};
    use sl_clipboard::MockClipboard;
    use sl_core::{
        ActiveIncomingSessionInfo, AppPreferences, ControllerRuntime, ControllerRuntimeHooks,
        CoreEvent, HostApprovalRequest, HostConfirmAction, HostDaemonRuntime, HostRuntimeHooks,
        SystemClock,
    };
    use sl_host_ipc::client::{HostClientNotification, HostIpcClient};
    use sl_host_ipc::protocol::HostIpcEvent;
    use sl_host_ipc::server::HostIpcServer;
    use sl_host_ipc::service::ServiceManager;
    use sl_identity::{TrustedPeerRecord, TrustedPeerStore};
    use sl_input::MockInjector;
    use sl_protocol::{DeviceId, DisplayInfo, OsKind, PermissionReport, SessionCloseReason};
    use tempfile::tempdir;

    use super::*;

    fn test_displays() -> Vec<DisplayInfo> {
        vec![DisplayInfo {
            id: 0,
            name: "Primary".to_string(),
            width_px: 256,
            height_px: 192,
            logical_width: 256,
            logical_height: 192,
            scale_factor: 1.0,
            x: 0,
            y: 0,
            is_primary: true,
            refresh_hz: Some(60),
        }]
    }

    fn granted_permissions() -> PermissionReport {
        PermissionReport {
            screen_recording_granted: true,
            accessibility_granted: true,
            wayland_host_blocked: false,
            guidance: None,
        }
    }

    async fn start_mock_host_daemon(dir: &Path) -> (Arc<HostDaemonRuntime>, HostIpcServer) {
        let mut prefs = AppPreferences::for_test(dir);
        prefs.display_name = "Test-Hostd".to_string();
        let (host_runtime, host_ev_rx) = HostDaemonRuntime::start_with_hooks(
            dir.to_path_buf(),
            prefs,
            HostRuntimeHooks {
                os_kind: OsKind::current(),
                bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                enable_discovery: false,
                shared_link_rate_limit_bps: None,
                clock: Arc::new(SystemClock::new()),
                permission_checker: Arc::new(granted_permissions),
                host_backend_factory: Arc::new(|| {
                    Ok((
                        Box::new(MockCapturer::new(test_displays())),
                        Box::new(MockCursorCapturer::new()),
                        Box::new(MockInjector::new()),
                        Box::new(MockClipboard::new()),
                    ))
                }),
            },
        )
        .await
        .expect("start mock HostDaemonRuntime");
        let host_runtime = Arc::new(host_runtime);
        let (ipc_server, _shutdown_rx) = HostIpcServer::start(
            dir.to_path_buf(),
            Arc::clone(&host_runtime),
            host_ev_rx,
            None,
        )
        .await
        .expect("start HostIpcServer");
        (host_runtime, ipc_server)
    }

    #[tokio::test]
    async fn desktop_state_connects_to_hostd_disables_passive_and_never_stops_hostd_on_shutdown() {
        let dir = tempdir().expect("create tempdir");
        let (host_runtime, ipc_server) = start_mock_host_daemon(dir.path()).await;
        let host_port = host_runtime.local_device_info().quic_port;
        assert!(host_port > 0, "mock hostd must bind an ephemeral QUIC port");

        let prefs = AppPreferences::for_test(dir.path());
        let (controller, _ctrl_ev_rx) = ControllerRuntime::start(dir.path().to_path_buf(), prefs)
            .await
            .expect("start ControllerRuntime");
        let (host_client, mut host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");

        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        // Pump host IPC notifications until Connected arrives.
        let connected = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(notif) = host_ipc_rx.recv().await {
                let is_connected = matches!(notif, HostClientNotification::Connected { .. });
                let _ = state.apply_host_notification(&notif);
                if is_connected {
                    return true;
                }
            }
            false
        })
        .await
        .expect("timed out waiting for Connected notification");
        assert!(connected, "expected HostClientNotification::Connected");

        assert!(state.is_daemon_connected());
        let local = state.local_info();
        assert_eq!(local.device.quic_port, host_port);
        assert!(local.device.host_active);
        assert!(local.device.accepting_connections);
        assert!(!state.controller.is_passive_discovery_enabled());

        // Online host-admin RPCs route through `hostd` IPC and keep local cache & controller in sync
        // via the daemon's versioned `HostStateChanged` broadcast.
        state
            .set_accepting_connections(false)
            .await
            .expect("online set_accepting_connections(false)");
        let mut emitted_after_toggle = Vec::new();
        let saw_state_changed = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(notif) = host_ipc_rx.recv().await {
                let is_state_changed = matches!(
                    notif,
                    HostClientNotification::Event(HostIpcEvent::HostStateChanged(_))
                );
                let _ = state.apply_host_notification_with_prefs(&notif, |prefs| {
                    emitted_after_toggle.push(prefs.clone());
                });
                if is_state_changed {
                    return true;
                }
            }
            false
        })
        .await
        .expect("timed out waiting for HostStateChanged after set_accepting_connections");
        assert!(saw_state_changed);
        assert_eq!(emitted_after_toggle.len(), 1);
        assert!(!emitted_after_toggle[0].accepting_connections);
        assert!(!state.local_info().device.accepting_connections);
        assert!(!state.controller.get_preferences().accepting_connections);
        assert!(!host_runtime.local_device_info().accepting_connections);

        let mut new_prefs = state.get_preferences();
        new_prefs.display_name = "Online-Renamed-Host".to_string();
        state
            .update_preferences(new_prefs)
            .await
            .expect("online update_preferences");
        assert_eq!(
            host_runtime.get_preferences().display_name,
            "Online-Renamed-Host"
        );
        assert_eq!(
            state.controller.get_preferences().display_name,
            "Online-Renamed-Host"
        );
        assert_eq!(
            state.local_info().device.display_name,
            "Online-Renamed-Host"
        );

        let rechecked = state
            .recheck_permissions()
            .await
            .expect("online recheck_permissions");
        assert!(rechecked.screen_recording_granted);
        assert!(rechecked.accessibility_granted);
        assert!(state.list_discovered_peers_dto().await.is_empty());

        // Shut down desktop AppState: MUST NEVER stop screenlink-hostd!
        state.shutdown().await;

        let (probe_conn, snap, daemon_pid, _ver) =
            HostIpcConnection::connect(dir.path(), IpcClientKind::Cli, false)
                .await
                .expect(
                    "HostIpcServer must STILL accept fresh connections after AppState::shutdown",
                );
        assert_eq!(daemon_pid, std::process::id());
        assert_eq!(snap.local_info.quic_port, host_port);
        assert_eq!(snap.preferences.display_name, "Online-Renamed-Host");
        probe_conn.close();

        ipc_server.shutdown().await;
        host_runtime.shutdown().await;
    }

    #[test]
    fn desktop_state_host_service_status_dto_json_shape_matches_contract() {
        let dto = HostServiceStatusDto {
            daemon_connected: true,
            daemon_pid: Some(4242),
            autostart_installed: true,
            path_mismatch: false,
            hostd_binary_found: true,
            hostd_binary_path: Some("/usr/local/bin/screenlink-hostd".to_string()),
            registered_binary_path: Some("/usr/local/bin/screenlink-hostd".to_string()),
            service_mechanism: ServiceMechanism::WindowsRegistryRun,
            pending_approvals: Vec::new(),
            active_incoming: None,
            preferences: Some(AppPreferences::default()),
        };
        let val = serde_json::to_value(&dto).expect("serialize HostServiceStatusDto");
        let obj = val.as_object().expect("JSON object");
        for key in [
            "daemon_connected",
            "daemon_pid",
            "autostart_installed",
            "path_mismatch",
            "hostd_binary_found",
            "hostd_binary_path",
            "registered_binary_path",
            "service_mechanism",
            "pending_approvals",
            "active_incoming",
            "preferences",
        ] {
            assert!(obj.contains_key(key), "missing expected JSON key: {key}");
        }
        assert_eq!(obj.len(), 11);
        let roundtrip: HostServiceStatusDto =
            serde_json::from_value(val).expect("deserialize HostServiceStatusDto");
        assert_eq!(roundtrip, dto);
    }

    #[tokio::test]
    async fn desktop_state_enables_passive_discovery_when_hostd_absent() {
        let dir = tempdir().expect("create tempdir");
        let prefs = AppPreferences::for_test(dir.path());
        let (controller, _ctrl_ev_rx) = ControllerRuntime::start(dir.path().to_path_buf(), prefs)
            .await
            .expect("start ControllerRuntime");
        let (host_client, _host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");

        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        let forwarded = state.apply_host_notification(&HostClientNotification::Disconnected);
        assert!(forwarded.is_empty());

        assert!(!state.is_daemon_connected());
        let local = state.local_info();
        assert!(!local.device.host_active);
        assert!(!local.device.accepting_connections);
        assert_eq!(local.device.quic_port, 0);
        assert!(state.controller.is_passive_discovery_enabled());

        let peers = state.list_discovered_peers_dto().await;
        assert!(peers.is_empty());
        let got_prefs = state.get_preferences();
        assert_eq!(got_prefs.display_name, "ScreenLink Test");

        // Offline permissions fallback is neutral (does not trigger misleading banner).
        let perms = state.permission_report();
        assert!(perms.screen_recording_granted);
        assert!(perms.accessibility_granted);
        assert!(!perms.wayland_host_blocked);
        assert!(perms.guidance.is_none());

        state.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_offline_trust_store_and_live_host_events() {
        let dir = tempdir().expect("create tempdir");
        let peer_id = DeviceId::from_bytes([0xAB; 32]);
        {
            let mut store = TrustedPeerStore::load(dir.path().join("trusted_peers.json"))
                .expect("load empty trusted store");
            store
                .trust(TrustedPeerRecord {
                    device_id: peer_id.clone(),
                    display_name: "Offline Peer".to_string(),
                    os_kind: OsKind::MacOS,
                    trusted_at_unix: 1_700_000_000,
                    last_connected_at_unix: 1_700_000_100,
                    last_ip: "192.168.1.9".to_string(),
                })
                .expect("trust peer");
        }

        let prefs = AppPreferences::for_test(dir.path());
        let (controller, _ctrl_ev_rx) = ControllerRuntime::start(dir.path().to_path_buf(), prefs)
            .await
            .expect("start ControllerRuntime");
        let (host_client, _host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");

        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        // Offline trusted peer listing & revocation work cleanly without hostd.
        let listed = state
            .list_trusted_peers_dto()
            .await
            .expect("offline list_trusted_peers_dto");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].device_id, peer_id);

        let (revoked, updated_list) = state
            .revoke_trusted_peer(peer_id.clone())
            .await
            .expect("offline revoke_trusted_peer");
        assert!(revoked);
        assert_eq!(updated_list.expect("updated trusted list").len(), 0);
        let (revoked_again, updated_again) = state
            .revoke_trusted_peer(peer_id.clone())
            .await
            .expect("second offline revoke_trusted_peer");
        assert!(!revoked_again);
        assert!(updated_again.is_none());
        assert!(state
            .list_trusted_peers_dto()
            .await
            .expect("list after revoke")
            .is_empty());

        // Offline update_preferences persists directly to preferences.json.
        let mut updated_prefs = state.get_preferences();
        updated_prefs.display_name = "Offline Renamed".to_string();
        state
            .update_preferences(updated_prefs.clone())
            .await
            .expect("offline update_preferences");
        let reloaded = AppPreferences::load_or_default(&dir.path().join("preferences.json"))
            .expect("reload preferences.json");
        assert_eq!(reloaded.display_name, "Offline Renamed");

        // Offline host-only RPCs return the exact Chinese offline message.
        assert_eq!(
            state.recheck_permissions().await.unwrap_err(),
            HOST_DAEMON_OFFLINE_ERR
        );
        assert_eq!(
            state.open_permission_settings().await.unwrap_err(),
            HOST_DAEMON_OFFLINE_ERR
        );
        assert_eq!(
            state
                .submit_host_approval(1, HostApprovalDecision::Reject)
                .await
                .unwrap_err(),
            HOST_DAEMON_OFFLINE_ERR
        );
        assert_eq!(
            state.disconnect_active_host_session().await.unwrap_err(),
            HOST_DAEMON_OFFLINE_ERR
        );
        assert_eq!(
            state.set_accepting_connections(true).await.unwrap_err(),
            HOST_DAEMON_OFFLINE_ERR
        );

        // Live HostIpcEvent::Core mutations update cached HostServiceStatusDto immediately.
        let (host_runtime, ipc_server) = start_mock_host_daemon(dir.path()).await;
        let initial_snap = host_runtime.snapshot().await;
        let _ = state.apply_host_notification(&HostClientNotification::Connected {
            daemon_pid: std::process::id(),
            binary_version: "0.1.0".to_string(),
            snapshot: Box::new(initial_snap),
        });

        let req = HostApprovalRequest {
            request_id: 42,
            device_id: peer_id.clone(),
            short_code: peer_id.short_code(),
            display_name: "Incoming Peer".to_string(),
            os_kind: OsKind::Linux,
            remote_ip: "10.0.0.5".to_string(),
            expires_in_secs: 60,
            is_trusted_peer: false,
            has_active_session: false,
        };
        let evs = state.apply_host_notification(&HostClientNotification::Event(
            HostIpcEvent::Core(Box::new(CoreEvent::HostApprovalRequested(req.clone()))),
        ));
        assert_eq!(evs.len(), 1);
        let status = state.build_host_service_status().await;
        assert!(status.daemon_connected);
        assert_eq!(status.pending_approvals, vec![req]);

        let _ = state.apply_host_notification(&HostClientNotification::Event(HostIpcEvent::Core(
            Box::new(CoreEvent::HostApprovalResolved { request_id: 42 }),
        )));
        let _ = state.apply_host_notification(&HostClientNotification::Event(HostIpcEvent::Core(
            Box::new(CoreEvent::HostSessionConnected {
                device_id: peer_id.clone(),
                display_name: "Incoming Peer".to_string(),
                os_kind: OsKind::Linux,
                remote_ip: "10.0.0.5".to_string(),
                trusted: true,
            }),
        )));
        let status2 = state.build_host_service_status().await;
        assert!(status2.pending_approvals.is_empty());
        assert_eq!(
            status2.active_incoming,
            Some(ActiveIncomingSessionInfo {
                device_id: peer_id.clone(),
                display_name: "Incoming Peer".to_string(),
                os_kind: OsKind::Linux,
                remote_ip: "10.0.0.5".to_string(),
                trusted: true,
            })
        );

        let _ = state.apply_host_notification(&HostClientNotification::Event(HostIpcEvent::Core(
            Box::new(CoreEvent::HostSessionDisconnected {
                device_id: peer_id,
                reason: SessionCloseReason::UserDisconnected,
            }),
        )));
        let status3 = state.build_host_service_status().await;
        assert!(status3.active_incoming.is_none());

        state.shutdown().await;
        ipc_server.shutdown().await;
        host_runtime.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_cached_host_service_status_tracks_live_state_and_clears_pid_on_disconnect(
    ) {
        let dir = tempdir().expect("create tempdir");
        let fake_bin = dir.path().join("screenlink-hostd");
        std::fs::write(&fake_bin, b"stub").expect("write stub hostd binary");

        let prefs = AppPreferences::for_test(dir.path());
        let (controller, _ctrl_ev_rx) =
            ControllerRuntime::start(dir.path().to_path_buf(), prefs.clone())
                .await
                .expect("start ControllerRuntime");
        let local_device = controller.local_device_info();
        let (host_client, _host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), Some(fake_bin.clone()));
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");

        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        // Seed cached autostart metadata while disconnected with a non-None `svc.daemon_pid`:
        // `daemon_pid` MUST stay strictly `None` when `!daemon_connected` (never leak stale PID).
        let seeded = state.build_host_service_status_from(ServiceStatus {
            mechanism: ServiceMechanism::MacOsLaunchAgent,
            autostart_installed: true,
            registered_binary_path: Some(fake_bin.clone()),
            expected_binary_path: Some(fake_bin.clone()),
            path_mismatch: false,
            daemon_running: true,
            daemon_pid: Some(99_999),
        });
        assert!(!seeded.daemon_connected);
        assert_eq!(seeded.daemon_pid, None);
        assert!(seeded.preferences.is_none());
        assert!(seeded.autostart_installed);
        assert!(seeded.hostd_binary_found);
        assert_eq!(seeded.service_mechanism, ServiceMechanism::MacOsLaunchAgent);

        // Connect notification updates live daemon_connected & daemon_pid synchronously without
        // needing an IPC probe, preserving cached autostart metadata.
        let snap = HostDaemonSnapshot {
            daemon_instance_id: 1,
            preferences_revision: 1,
            local_info: local_device,
            permissions: granted_permissions(),
            preferences: prefs.clone(),
            port_fallback: None,
            last_elevation_notice: None,
            active_incoming: None,
            pending_approvals: Vec::new(),
            trusted_peers: Vec::new(),
        };
        let _ = state.apply_host_notification(&HostClientNotification::Connected {
            daemon_pid: 4242,
            binary_version: "0.1.0".to_string(),
            snapshot: Box::new(snap),
        });
        let connected_dto = state.build_cached_host_service_status();
        assert!(connected_dto.daemon_connected);
        assert_eq!(connected_dto.daemon_pid, Some(4242));
        assert_eq!(connected_dto.preferences.as_ref(), Some(&prefs));
        assert!(connected_dto.autostart_installed);
        assert!(connected_dto.hostd_binary_found);
        assert!(connected_dto.pending_approvals.is_empty());
        assert!(connected_dto.active_incoming.is_none());

        // Live approval & incoming session lifecycle events reflect immediately via cached builder.
        let peer_id = DeviceId::from_bytes([0xCD; 32]);
        let req = HostApprovalRequest {
            request_id: 77,
            device_id: peer_id.clone(),
            short_code: peer_id.short_code(),
            display_name: "Fast Peer".to_string(),
            os_kind: OsKind::Windows,
            remote_ip: "127.0.0.1".to_string(),
            expires_in_secs: 60,
            is_trusted_peer: false,
            has_active_session: false,
        };
        let _ = state.apply_host_notification(&HostClientNotification::Event(HostIpcEvent::Core(
            Box::new(CoreEvent::HostApprovalRequested(req.clone())),
        )));
        let pending_dto = state.build_cached_host_service_status();
        assert_eq!(pending_dto.pending_approvals, vec![req]);

        let _ = state.apply_host_notification(&HostClientNotification::Event(HostIpcEvent::Core(
            Box::new(CoreEvent::HostApprovalResolved { request_id: 77 }),
        )));
        let _ = state.apply_host_notification(&HostClientNotification::Event(HostIpcEvent::Core(
            Box::new(CoreEvent::HostSessionConnected {
                device_id: peer_id.clone(),
                display_name: "Fast Peer".to_string(),
                os_kind: OsKind::Windows,
                remote_ip: "127.0.0.1".to_string(),
                trusted: true,
            }),
        )));
        let active_dto = state.build_cached_host_service_status();
        assert!(active_dto.pending_approvals.is_empty());
        assert_eq!(
            active_dto.active_incoming,
            Some(ActiveIncomingSessionInfo {
                device_id: peer_id,
                display_name: "Fast Peer".to_string(),
                os_kind: OsKind::Windows,
                remote_ip: "127.0.0.1".to_string(),
                trusted: true,
            })
        );

        // Disconnected clears daemon_connected, daemon_pid, pending_approvals, and active_incoming
        // synchronously while retaining cached autostart metadata.
        let _ = state.apply_host_notification(&HostClientNotification::Disconnected);
        let disconnected_dto = state.build_cached_host_service_status();
        assert!(!disconnected_dto.daemon_connected);
        assert_eq!(disconnected_dto.daemon_pid, None);
        assert!(disconnected_dto.preferences.is_none());
        assert!(disconnected_dto.pending_approvals.is_empty());
        assert!(disconnected_dto.active_incoming.is_none());
        assert!(disconnected_dto.autostart_installed);
        assert_eq!(
            disconnected_dto.service_mechanism,
            ServiceMechanism::MacOsLaunchAgent
        );

        state.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_ensure_passive_discovery_enables_fallback_only_when_disconnected() {
        let dir = tempdir().expect("create tempdir");
        // Seed a stale hostd-ipc.json so AppState::new defers enabling passive discovery.
        std::fs::write(ipc_metadata_path(dir.path()), b"{}")
            .expect("write stale hostd-ipc.json");

        let prefs = AppPreferences::for_test(dir.path());
        let (controller, _ctrl_ev_rx) =
            ControllerRuntime::start(dir.path().to_path_buf(), prefs.clone())
                .await
                .expect("start ControllerRuntime");
        let local_device = controller.local_device_info();
        let (host_client, _host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");

        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        // Stale metadata prevented immediate passive discovery bind on startup.
        assert!(!state.is_daemon_connected());
        assert!(!state.controller.is_passive_discovery_enabled());

        // Grace-period fallback enables passive discovery while still disconnected.
        state.ensure_passive_discovery_if_disconnected();
        assert!(state.controller.is_passive_discovery_enabled());

        // Once connected to hostd, passive discovery is disabled and calling the fallback hook
        // again must NOT re-enable it.
        let snap = HostDaemonSnapshot {
            daemon_instance_id: 1,
            preferences_revision: 1,
            local_info: local_device,
            permissions: granted_permissions(),
            preferences: prefs,
            port_fallback: None,
            last_elevation_notice: None,
            active_incoming: None,
            pending_approvals: Vec::new(),
            trusted_peers: Vec::new(),
        };
        let _ = state.apply_host_notification(&HostClientNotification::Connected {
            daemon_pid: 4242,
            binary_version: "0.1.0".to_string(),
            snapshot: Box::new(snap),
        });
        assert!(state.is_daemon_connected());
        assert!(!state.controller.is_passive_discovery_enabled());

        state.ensure_passive_discovery_if_disconnected();
        assert!(!state.controller.is_passive_discovery_enabled());

        state.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_refuses_disk_writes_while_hostd_lock_held_without_ipc() {
        let dir = tempdir().expect("create tempdir");
        let peer_id = DeviceId::from_bytes([0x55; 32]);
        {
            let mut store = TrustedPeerStore::load(dir.path().join("trusted_peers.json"))
                .expect("load trusted store");
            store
                .trust(TrustedPeerRecord {
                    device_id: peer_id.clone(),
                    display_name: "Locked Peer".to_string(),
                    os_kind: OsKind::Windows,
                    trusted_at_unix: 1_700_000_000,
                    last_connected_at_unix: 1_700_000_100,
                    last_ip: "192.168.1.44".to_string(),
                })
                .expect("seed trusted peer");
        }

        let mut initial_prefs = AppPreferences::for_test(dir.path());
        initial_prefs.display_name = "Before-Lock".to_string();
        initial_prefs.quic_port = 27890;
        initial_prefs
            .save(&dir.path().join("preferences.json"))
            .expect("seed preferences.json");

        let (controller, _ctrl_ev_rx) =
            ControllerRuntime::start(dir.path().to_path_buf(), initial_prefs.clone())
                .await
                .expect("start ControllerRuntime");
        let (host_client, _host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");

        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );
        assert!(!state.is_daemon_connected());
        assert!(!state.host_client.is_connected());

        // Simulate `screenlink-hostd` holding `hostd.lock` mid-startup before publishing IPC.
        let hostd_lock = acquire_hostd_lock(dir.path()).expect("acquire hostd.lock");

        let revoke_err = state
            .revoke_trusted_peer(peer_id.clone())
            .await
            .expect_err("revoke_trusted_peer must fail while hostd.lock is held without IPC");
        assert_eq!(revoke_err, HOST_DAEMON_STARTING_ERR);

        let mut attempted_prefs = initial_prefs.clone();
        attempted_prefs.display_name = "Should-Not-Write".to_string();
        attempted_prefs.quic_port = 29999;
        let prefs_err = state
            .update_preferences(attempted_prefs.clone())
            .await
            .expect_err("update_preferences must fail while hostd.lock is held without IPC");
        assert_eq!(prefs_err, HOST_DAEMON_STARTING_ERR);

        // Verify neither file nor in-memory controller preferences were modified.
        let persisted_store = TrustedPeerStore::load(dir.path().join("trusted_peers.json"))
            .expect("reload trusted_peers.json");
        assert_eq!(persisted_store.list().len(), 1);
        assert_eq!(persisted_store.list()[0].device_id, peer_id);

        let persisted_prefs = AppPreferences::load_or_default(&dir.path().join("preferences.json"))
            .expect("reload preferences.json");
        assert_eq!(persisted_prefs.display_name, "Before-Lock");
        assert_eq!(persisted_prefs.quic_port, 27890);
        assert_eq!(state.controller.get_preferences().display_name, "Before-Lock");

        // Once hostd truly exits and releases `hostd.lock`, offline mutations succeed cleanly.
        drop(hostd_lock);

        let (removed, updated_list) = state
            .revoke_trusted_peer(peer_id)
            .await
            .expect("offline revoke succeeds once hostd.lock is released");
        assert!(removed);
        assert_eq!(updated_list.expect("offline updated list").len(), 0);

        state
            .update_preferences(attempted_prefs)
            .await
            .expect("offline update_preferences succeeds once hostd.lock is released");
        let persisted_after = AppPreferences::load_or_default(&dir.path().join("preferences.json"))
            .expect("reload preferences.json after unlock");
        assert_eq!(persisted_after.display_name, "Should-Not-Write");
        assert_eq!(persisted_after.quic_port, 29999);

        state.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_routes_mutations_via_oneshot_ipc_while_persistent_client_disconnected() {
        let dir = tempdir().expect("create tempdir");
        let peer_id = DeviceId::from_bytes([0x77; 32]);
        {
            let mut store = TrustedPeerStore::load(dir.path().join("trusted_peers.json"))
                .expect("load trusted store");
            store
                .trust(TrustedPeerRecord {
                    device_id: peer_id.clone(),
                    display_name: "OneShot Peer".to_string(),
                    os_kind: OsKind::MacOS,
                    trusted_at_unix: 1_700_000_000,
                    last_connected_at_unix: 1_700_000_200,
                    last_ip: "192.168.1.77".to_string(),
                })
                .expect("seed trusted peer");
        }

        let initial_prefs = AppPreferences::for_test(dir.path());
        initial_prefs
            .save(&dir.path().join("preferences.json"))
            .expect("seed preferences.json");

        // Start two AppState instances BEFORE `hostd` exists so both persistent `HostIpcClient`s
        // fail their initial connect attempt and sleep on the 2 s reconnect backoff.
        let make_disconnected_state = || async {
            let (controller, _ctrl_ev_rx) =
                ControllerRuntime::start(dir.path().to_path_buf(), initial_prefs.clone())
                    .await
                    .expect("start ControllerRuntime");
            let (host_client, _host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
            let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
            let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");
            AppState::new(
                dir.path().to_path_buf(),
                Arc::new(controller),
                Arc::new(host_client),
                Arc::new(service_manager),
                Arc::new(ws_bridge),
            )
        };

        let state_prefs = make_disconnected_state().await;
        let state_revoke = make_disconnected_state().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!state_prefs.host_client.is_connected());
        assert!(!state_revoke.host_client.is_connected());

        // Now start the live daemon holding `hostd.lock` + listening on `HostIpcServer`.
        let _hostd_lock = acquire_hostd_lock(dir.path()).expect("acquire hostd.lock");
        let (host_runtime, ipc_server) = start_mock_host_daemon(dir.path()).await;
        assert_eq!(host_runtime.snapshot().await.trusted_peers.len(), 1);
        assert!(!state_prefs.host_client.is_connected());
        assert!(!state_revoke.host_client.is_connected());

        // 1) `update_preferences` routes via one-shot IPC and updates live `host_runtime` + local controller.
        let mut updated_prefs = initial_prefs.clone();
        updated_prefs.display_name = "Via-OneShot-IPC".to_string();
        updated_prefs.quic_port = 29123;
        state_prefs
            .update_preferences(updated_prefs)
            .await
            .expect("update_preferences via one-shot IPC");
        assert_eq!(
            host_runtime.get_preferences().display_name,
            "Via-OneShot-IPC"
        );
        assert_eq!(host_runtime.get_preferences().quic_port, 29123);
        assert_eq!(
            state_prefs.controller.get_preferences().display_name,
            "Via-OneShot-IPC"
        );

        // 2) `revoke_trusted_peer` routes via one-shot IPC and mutates live `host_runtime` trust store.
        assert!(!state_revoke.host_client.is_connected());
        let (removed, offline_updated) = state_revoke
            .revoke_trusted_peer(peer_id)
            .await
            .expect("revoke_trusted_peer via one-shot IPC");
        assert!(removed);
        assert!(offline_updated.is_none());
        assert!(
            host_runtime.snapshot().await.trusted_peers.is_empty(),
            "live daemon in-memory trust store must be updated via one-shot IPC"
        );

        state_prefs.shutdown().await;
        state_revoke.shutdown().await;
        ipc_server.shutdown().await;
        host_runtime.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_patch_preferences_persists_online_and_offline_and_normalizes_scale_mode()
    {
        let dir = tempdir().unwrap();
        let prefs_path = dir.path().join("preferences.json");
        let mut initial_prefs = AppPreferences::for_test(dir.path());
        initial_prefs.display_name = "Keep-My-Name".to_string();
        initial_prefs.save(&prefs_path).expect("save initial prefs");

        let (controller, _ctrl_ev_rx) =
            ControllerRuntime::start(dir.path().to_path_buf(), initial_prefs.clone())
                .await
                .expect("start ControllerRuntime");
        let (host_client, mut host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");
        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        // Offline patch preserves unrelated fields, normalizes scale mode, and writes preferences.json.
        let saved_offline = state
            .apply_preferences_patch(PreferencesPatch {
                target_fps: Some(TargetFps::Fps120),
                default_resolution: Some(ResolutionPreset::Native),
                default_scale_mode: Some("ACTUAL".to_string()),
                hud_pinned: Some(true),
                ..Default::default()
            })
            .await
            .expect("offline apply_preferences_patch");
        assert_eq!(saved_offline.display_name, "Keep-My-Name");
        assert_eq!(saved_offline.target_fps, TargetFps::Fps120);
        assert_eq!(saved_offline.default_resolution, ResolutionPreset::Native);
        assert_eq!(saved_offline.default_scale_mode, "actual");
        assert!(saved_offline.hud_pinned);

        let disk_offline =
            AppPreferences::load_or_default(&prefs_path).expect("reload offline prefs");
        assert_eq!(disk_offline.target_fps, TargetFps::Fps120);
        assert_eq!(disk_offline.default_resolution, ResolutionPreset::Native);
        assert_eq!(disk_offline.default_scale_mode, "actual");
        assert!(disk_offline.hud_pinned);

        // Now start a live host daemon loading the persisted preferences from disk (matching real
        // `screenlink-hostd`) and connect IPC.
        let daemon_prefs =
            AppPreferences::load_or_default(&prefs_path).expect("daemon loads persisted prefs");
        let (host_runtime, host_ev_rx) = HostDaemonRuntime::start_with_hooks(
            dir.path().to_path_buf(),
            daemon_prefs,
            HostRuntimeHooks {
                os_kind: OsKind::current(),
                bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                enable_discovery: false,
                shared_link_rate_limit_bps: None,
                clock: Arc::new(SystemClock::new()),
                permission_checker: Arc::new(granted_permissions),
                host_backend_factory: Arc::new(|| {
                    Ok((
                        Box::new(MockCapturer::new(test_displays())),
                        Box::new(MockCursorCapturer::new()),
                        Box::new(MockInjector::new()),
                        Box::new(MockClipboard::new()),
                    ))
                }),
            },
        )
        .await
        .expect("start HostDaemonRuntime with persisted prefs");
        let host_runtime = Arc::new(host_runtime);
        let (ipc_server, _shutdown_rx) = HostIpcServer::start(
            dir.path().to_path_buf(),
            Arc::clone(&host_runtime),
            host_ev_rx,
            None,
        )
        .await
        .expect("start HostIpcServer");
        state.host_client.trigger_reconnect();
        let connected_notif = tokio::time::timeout(Duration::from_secs(3), host_ipc_rx.recv())
            .await
            .expect("connect timeout")
            .expect("connect notif");
        state.apply_host_notification(&connected_notif);
        assert_eq!(state.get_preferences().target_fps, TargetFps::Fps120);
        assert_eq!(state.get_preferences().default_scale_mode, "actual");
        assert!(state.get_preferences().hud_pinned);

        // Online patch routes through hostd IPC, normalizes invalid scale_mode to "fit", and updates disk.
        let saved_online = state
            .apply_preferences_patch(PreferencesPatch {
                default_quality: Some(QualityMode::Smooth),
                clipboard_enabled: Some(false),
                default_scale_mode: Some("bogus".to_string()),
                hud_pinned: Some(false),
                ..Default::default()
            })
            .await
            .expect("online apply_preferences_patch");
        assert_eq!(saved_online.display_name, "Keep-My-Name");
        assert_eq!(saved_online.default_quality, QualityMode::Smooth);
        assert!(!saved_online.clipboard_enabled);
        assert_eq!(saved_online.default_scale_mode, "fit");
        assert!(!saved_online.hud_pinned);

        let disk_online =
            AppPreferences::load_or_default(&prefs_path).expect("reload online prefs");
        assert_eq!(disk_online.default_quality, QualityMode::Smooth);
        assert!(!disk_online.clipboard_enabled);
        assert_eq!(disk_online.default_scale_mode, "fit");
        assert!(!disk_online.hud_pinned);
        assert_eq!(host_runtime.get_preferences().default_quality, QualityMode::Smooth);

        state.shutdown().await;
        ipc_server.shutdown().await;
        host_runtime.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_apply_preferences_patch_preserves_concurrent_hud_fields() {
        let dir = tempdir().expect("create tempdir");
        let prefs_path = dir.path().join("preferences.json");
        let mut initial_prefs = AppPreferences::for_test(dir.path());
        initial_prefs.display_name = "Initial-Host".to_string();
        initial_prefs.quic_port = 27890;
        initial_prefs.hud_pinned = false;
        initial_prefs.save(&prefs_path).expect("save initial prefs");

        let (controller, _ctrl_ev_rx) =
            ControllerRuntime::start(dir.path().to_path_buf(), initial_prefs)
                .await
                .expect("start ControllerRuntime");
        let (host_client, _host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");
        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        // Remote HUD pins the toolbar and switches to 1:1 scale mode.
        let after_hud = state
            .apply_preferences_patch(PreferencesPatch {
                hud_pinned: Some(true),
                default_scale_mode: Some("actual".to_string()),
                ..Default::default()
            })
            .await
            .expect("patch hud fields");
        assert!(after_hud.hud_pinned);
        assert_eq!(after_hud.default_scale_mode, "actual");

        // PreferencesView saves ONLY display_name & quic_port (even if its local draft was stale).
        let after_identity = state
            .apply_preferences_patch(PreferencesPatch {
                display_name: Some("Renamed-Studio".to_string()),
                quic_port: Some(29123),
                ..Default::default()
            })
            .await
            .expect("patch identity & port");

        assert_eq!(after_identity.display_name, "Renamed-Studio");
        assert_eq!(after_identity.quic_port, 29123);
        assert!(after_identity.hud_pinned);
        assert_eq!(after_identity.default_scale_mode, "actual");

        // Verify in-memory state and on-disk preferences.json both preserved the HUD fields.
        let in_memory = state.get_preferences();
        assert_eq!(in_memory.display_name, "Renamed-Studio");
        assert_eq!(in_memory.quic_port, 29123);
        assert!(in_memory.hud_pinned);
        assert_eq!(in_memory.default_scale_mode, "actual");

        let on_disk = AppPreferences::load_or_default(&prefs_path).expect("reload prefs.json");
        assert_eq!(on_disk.display_name, "Renamed-Studio");
        assert_eq!(on_disk.quic_port, 29123);
        assert!(on_disk.hud_pinned);
        assert_eq!(on_disk.default_scale_mode, "actual");

        state.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_session_snapshot_uses_controller_captured_settings_despite_mid_connect_pref_change()
    {
        let host_dir = tempdir().expect("create host tempdir");
        let ctrl_dir = tempdir().expect("create controller tempdir");
        let (host_runtime, ipc_server) = start_mock_host_daemon(host_dir.path()).await;
        let host_port = host_runtime.local_device_info().quic_port;
        assert!(host_port > 0, "mock hostd must bind an ephemeral QUIC port");

        let mut initial_prefs = AppPreferences::for_test(ctrl_dir.path());
        initial_prefs.default_resolution = ResolutionPreset::Logical1x;
        initial_prefs.target_fps = TargetFps::Fps60;
        initial_prefs.default_quality = QualityMode::Auto;
        initial_prefs.clipboard_enabled = false;
        initial_prefs
            .save(&ctrl_dir.path().join("preferences.json"))
            .expect("save controller prefs");

        let (controller, mut ctrl_ev_rx) = ControllerRuntime::start_with_hooks(
            ctrl_dir.path().to_path_buf(),
            initial_prefs,
            ControllerRuntimeHooks {
                os_kind: OsKind::current(),
                bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                shared_link_rate_limit_bps: None,
                clock: Arc::new(SystemClock::new()),
                controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
            },
        )
        .await
        .expect("start ControllerRuntime");
        let (host_client, _host_ipc_rx) = HostIpcClient::start(ctrl_dir.path().to_path_buf());
        let service_manager = ServiceManager::new(ctrl_dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");
        let state = AppState::new(
            ctrl_dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        let session = state
            .controller
            .connect_manual(format!("127.0.0.1:{host_port}"), 4096)
            .await
            .expect("connect_manual to mock hostd");

        // Mutate global preferences mid-connect BEFORE apply_core_event & register_session_window run.
        state
            .apply_preferences_patch(PreferencesPatch {
                default_resolution: Some(ResolutionPreset::Cap1080p),
                target_fps: Some(TargetFps::Fps120),
                default_quality: Some(QualityMode::Smooth),
                clipboard_enabled: Some(true),
                ..Default::default()
            })
            .await
            .expect("mutate global preferences mid-connect");

        // Path 1: CoreEvent arrives before register_session_window -> seeds from ControllerSession.
        while let Ok(ev) = ctrl_ev_rx.try_recv() {
            state.apply_core_event(&ev);
        }
        state.register_session_window(&session, "session-f005".to_string());

        let snap = state
            .snapshot_for_window(session.session_id(), "session-f005")
            .expect("snapshot after apply_core_event + register_session_window");
        assert_eq!(snap.resolution_preset, ResolutionPreset::Logical1x);
        assert_eq!(snap.target_fps, TargetFps::Fps60);
        assert_eq!(snap.quality_mode, QualityMode::Auto);
        assert!(!snap.clipboard_enabled);

        // Path 2: register_session_window inserts fresh TrackedSession directly from ControllerSession.
        state.remove_session_tracking(session.session_id());
        state.register_session_window(&session, "session-f005".to_string());
        let snap_direct = state
            .snapshot_for_window(session.session_id(), "session-f005")
            .expect("snapshot after direct register_session_window");
        assert_eq!(snap_direct.resolution_preset, ResolutionPreset::Logical1x);
        assert_eq!(snap_direct.target_fps, TargetFps::Fps60);
        assert_eq!(snap_direct.quality_mode, QualityMode::Auto);
        assert!(!snap_direct.clipboard_enabled);

        state
            .teardown_session(
                session.session_id(),
                SessionCloseReason::UserDisconnected,
                true,
            )
            .await;
        state.shutdown().await;
        ipc_server.shutdown().await;
        host_runtime.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_online_patch_preserves_unseen_cli_admission_change() {
        let dir = tempdir().expect("create tempdir");
        let prefs_path = dir.path().join("preferences.json");
        let (host_runtime, ipc_server) = start_mock_host_daemon(dir.path()).await;
        assert!(host_runtime.local_device_info().accepting_connections);
        assert!(host_runtime.discovery_beacon_snapshot().accepting_connections);

        let initial_prefs = AppPreferences::for_test(dir.path());
        let (controller, _ctrl_ev_rx) =
            ControllerRuntime::start(dir.path().to_path_buf(), initial_prefs)
                .await
                .expect("start ControllerRuntime");
        let (host_client, mut host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");
        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        // Consume ONLY the initial Connected notification so AppState caches accepting_connections = true.
        let connected_notif = tokio::time::timeout(Duration::from_secs(3), host_ipc_rx.recv())
            .await
            .expect("connect timeout")
            .expect("connect notification");
        state.apply_host_notification(&connected_notif);
        assert!(state.is_daemon_connected());
        assert!(state.get_preferences().accepting_connections);
        assert!(!state.get_preferences().hud_pinned);

        // Do NOT drain/apply subsequent HostClientNotifications on AppState (simulating an unseen
        // notification still queued in the desktop event loop). Connect a second CLI client and
        // disable host admission directly on hostd.
        let (cli_conn, _snap, _pid, _ver) =
            HostIpcConnection::connect(dir.path(), IpcClientKind::Cli, false)
                .await
                .expect("connect CLI IPC client");
        let cli_resp = cli_conn
            .request(IpcRequest::SetAcceptingConnections { accepting: false })
            .await
            .expect("CLI SetAcceptingConnections");
        assert_eq!(cli_resp, IpcResponsePayload::Ack);
        cli_conn.close();

        // AppState's local cache is still stale (accepting_connections == true).
        assert!(
            state.get_preferences().accepting_connections,
            "AppState cache should still hold stale accepting_connections=true before event pump drains"
        );

        // Patching an unrelated HUD field must merge authoritatively on hostd without reopening admission.
        let saved = state
            .apply_preferences_patch(PreferencesPatch {
                hud_pinned: Some(true),
                ..Default::default()
            })
            .await
            .expect("apply HUD patch while desktop cache is stale");

        assert!(!saved.accepting_connections);
        assert!(saved.hud_pinned);

        let cached = state.get_preferences();
        assert!(!cached.accepting_connections);
        assert!(cached.hud_pinned);
        assert!(!state.local_info().device.accepting_connections);

        assert!(!host_runtime.local_device_info().accepting_connections);
        assert!(!host_runtime.discovery_beacon_snapshot().accepting_connections);

        let on_disk = AppPreferences::load_or_default(&prefs_path).expect("reload preferences.json");
        assert!(!on_disk.accepting_connections);
        assert!(on_disk.hud_pinned);

        drop(host_ipc_rx);
        state.shutdown().await;
        ipc_server.shutdown().await;
        host_runtime.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_rejects_v1_daemon_protocol_mismatch_without_overwriting_disk() {
        let dir = tempdir().expect("create tempdir");
        let prefs_path = dir.path().join("preferences.json");

        let mut persisted = AppPreferences::for_test(dir.path());
        persisted.accepting_connections = false;
        persisted.theme = "system".to_string();
        persisted.save(&prefs_path).expect("save initial prefs");

        // Simulate an already-running legacy v1 hostd holding hostd.lock and advertising protocol v1.
        let _lock = acquire_hostd_lock(dir.path()).expect("acquire hostd lock");
        let legacy_meta = sl_host_ipc::protocol::IpcMetadata {
            protocol_version: 1,
            pid: std::process::id(),
            started_at_unix_ms: 1,
            endpoint: sl_host_ipc::protocol::IpcEndpoint::Tcp("127.0.0.1:1".to_string()),
            auth_token: "a".repeat(64),
            device_id: sl_identity::DeviceIdentity::load_or_generate(dir.path())
                .expect("identity")
                .device_id,
            binary_version: "0.1.0".to_string(),
        };
        sl_host_ipc::protocol::write_ipc_metadata_atomic(
            &ipc_metadata_path(dir.path()),
            &legacy_meta,
        )
        .expect("write legacy v1 ipc metadata");

        let (controller, _ctrl_ev_rx) =
            ControllerRuntime::start(dir.path().to_path_buf(), persisted.clone())
                .await
                .expect("start ControllerRuntime");
        let (host_client, _host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");
        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        let err = state
            .apply_preferences_patch(PreferencesPatch {
                theme: Some("dark".to_string()),
                ..Default::default()
            })
            .await
            .expect_err("v2 desktop must reject saving patches against a v1 daemon");
        assert!(
            err.contains("协议版本不匹配") && err.contains("v2") && err.contains("v1"),
            "expected protocol mismatch guidance, got: {err}"
        );

        let on_disk = AppPreferences::load_or_default(&prefs_path).expect("reload disk prefs");
        assert!(!on_disk.accepting_connections);
        assert_eq!(on_disk.theme, "system");

        state.shutdown().await;
    }

    fn make_versioned_snapshot(
        local_device: &LocalDeviceInfo,
        daemon_instance_id: u64,
        preferences_revision: u64,
        prefs: AppPreferences,
    ) -> HostDaemonSnapshot {
        let mut local_info = local_device.clone();
        local_info.host_active = true;
        local_info.display_name = prefs.display_name.clone();
        local_info.accepting_connections = prefs.accepting_connections;
        HostDaemonSnapshot {
            daemon_instance_id,
            preferences_revision,
            local_info,
            permissions: granted_permissions(),
            preferences: prefs,
            port_fallback: None,
            last_elevation_notice: None,
            active_incoming: None,
            pending_approvals: Vec::new(),
            trusted_peers: Vec::new(),
        }
    }

    #[tokio::test]
    async fn desktop_state_ignores_stale_revision_reply_after_newer_host_state_changed() {
        let dir = tempdir().expect("create tempdir");
        let base_prefs = AppPreferences::for_test(dir.path());
        let (controller, _ctrl_ev_rx) =
            ControllerRuntime::start(dir.path().to_path_buf(), base_prefs.clone())
                .await
                .expect("start ControllerRuntime");
        let local_device = controller.local_device_info();
        let (host_client, _host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");
        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        let instance_id = 1001;
        let mut rev1_prefs = base_prefs.clone();
        rev1_prefs.display_name = "Rev-1".to_string();
        rev1_prefs.hud_pinned = false;
        let _ = state.apply_host_notification(&HostClientNotification::Connected {
            daemon_pid: 4100,
            binary_version: "0.1.0".to_string(),
            snapshot: Box::new(make_versioned_snapshot(
                &local_device,
                instance_id,
                1,
                rev1_prefs,
            )),
        });

        // Newer HostStateChanged (rev 3) arrives first.
        let mut rev3_prefs = base_prefs.clone();
        rev3_prefs.display_name = "Rev-3-Newer".to_string();
        rev3_prefs.hud_pinned = true;
        rev3_prefs.default_scale_mode = "actual".to_string();
        rev3_prefs.accepting_connections = false;
        let mut emitted = Vec::new();
        let _ = state.apply_host_notification_with_prefs(
            &HostClientNotification::Event(HostIpcEvent::HostStateChanged(Box::new(
                make_versioned_snapshot(&local_device, instance_id, 3, rev3_prefs.clone()),
            ))),
            |prefs| emitted.push(prefs.clone()),
        );
        assert_eq!(emitted, vec![rev3_prefs.clone()]);
        assert_eq!(state.get_preferences(), rev3_prefs);
        assert_eq!(state.controller.get_preferences(), rev3_prefs);

        // Stale older patch reply (rev 2) arrives after rev 3: MUST be ignored and NEVER emit.
        let mut rev2_prefs = base_prefs.clone();
        rev2_prefs.display_name = "Stale-Rev-2".to_string();
        rev2_prefs.hud_pinned = false;
        rev2_prefs.default_scale_mode = "fit".to_string();
        rev2_prefs.accepting_connections = true;
        let mut stale_reply_emitted = Vec::new();
        let (authoritative, accepted) = state
            .commit_daemon_preferences_ordered(instance_id, 2, rev2_prefs.clone(), false, |p| {
                stale_reply_emitted.push(p.clone());
            })
            .expect("commit_daemon_preferences_ordered stale rev 2");
        assert!(!accepted);
        assert_eq!(authoritative, rev3_prefs);
        assert!(stale_reply_emitted.is_empty());
        assert_eq!(state.get_preferences(), rev3_prefs);
        assert_eq!(state.controller.get_preferences(), rev3_prefs);
        assert_eq!(state.local_info().device.display_name, "Rev-3-Newer");
        assert!(!state.local_info().device.accepting_connections);

        // Stale HostStateChanged (rev 2) also preserves newer preferences while updating
        // non-preference fields (such as pending_approvals).
        let peer_id = DeviceId::from_bytes([0x99; 32]);
        let approval = HostApprovalRequest {
            request_id: 501,
            device_id: peer_id.clone(),
            short_code: peer_id.short_code(),
            display_name: "Waiting Peer".to_string(),
            os_kind: OsKind::MacOS,
            remote_ip: "127.0.0.1".to_string(),
            expires_in_secs: 60,
            is_trusted_peer: false,
            has_active_session: false,
        };
        let mut stale_snap = make_versioned_snapshot(&local_device, instance_id, 2, rev2_prefs);
        stale_snap.pending_approvals = vec![approval.clone()];
        let mut stale_notif_emitted = Vec::new();
        let _ = state.apply_host_notification_with_prefs(
            &HostClientNotification::Event(HostIpcEvent::HostStateChanged(Box::new(stale_snap))),
            |p| stale_notif_emitted.push(p.clone()),
        );
        assert!(stale_notif_emitted.is_empty());
        assert_eq!(state.get_preferences(), rev3_prefs);
        assert_eq!(state.controller.get_preferences(), rev3_prefs);
        assert_eq!(
            state.build_cached_host_service_status().pending_approvals,
            vec![approval]
        );

        state.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_ignores_old_daemon_instance_reply_after_restart() {
        let dir = tempdir().expect("create tempdir");
        let base_prefs = AppPreferences::for_test(dir.path());
        let (controller, _ctrl_ev_rx) =
            ControllerRuntime::start(dir.path().to_path_buf(), base_prefs.clone())
                .await
                .expect("start ControllerRuntime");
        let local_device = controller.local_device_info();
        let (host_client, _host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");
        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        let instance_a = 10_001;
        let instance_b = 20_002;

        let mut instance_a_prefs = base_prefs.clone();
        instance_a_prefs.display_name = "Daemon-A-Rev5".to_string();
        instance_a_prefs.hud_pinned = true;
        instance_a_prefs.default_scale_mode = "actual".to_string();
        let _ = state.apply_host_notification(&HostClientNotification::Connected {
            daemon_pid: 5100,
            binary_version: "0.1.0".to_string(),
            snapshot: Box::new(make_versioned_snapshot(
                &local_device,
                instance_a,
                5,
                instance_a_prefs.clone(),
            )),
        });
        assert_eq!(state.get_preferences(), instance_a_prefs);

        // Daemon A exits and Daemon B starts with a new instance ID and revision 1.
        let _ = state.apply_host_notification(&HostClientNotification::Disconnected);
        let mut instance_b_prefs = base_prefs.clone();
        instance_b_prefs.display_name = "Daemon-B-Rev1".to_string();
        instance_b_prefs.hud_pinned = false;
        instance_b_prefs.default_scale_mode = "fit".to_string();
        let mut connected_emitted = Vec::new();
        let _ = state.apply_host_notification_with_prefs(
            &HostClientNotification::Connected {
                daemon_pid: 5200,
                binary_version: "0.1.0".to_string(),
                snapshot: Box::new(make_versioned_snapshot(
                    &local_device,
                    instance_b,
                    1,
                    instance_b_prefs.clone(),
                )),
            },
            |p| connected_emitted.push(p.clone()),
        );
        assert_eq!(connected_emitted, vec![instance_b_prefs.clone()]);
        assert_eq!(state.get_preferences(), instance_b_prefs);
        assert_eq!(state.controller.get_preferences(), instance_b_prefs);

        // Late reply from old Daemon A (even with higher revision 5 > 1) MUST be rejected!
        let mut late_reply_emitted = Vec::new();
        let (authoritative, accepted) = state
            .commit_daemon_preferences_ordered(
                instance_a,
                5,
                instance_a_prefs.clone(),
                false,
                |p| late_reply_emitted.push(p.clone()),
            )
            .expect("commit_daemon_preferences_ordered old instance");
        assert!(!accepted);
        assert_eq!(authoritative, instance_b_prefs);
        assert!(late_reply_emitted.is_empty());
        assert_eq!(state.get_preferences(), instance_b_prefs);
        assert_eq!(state.controller.get_preferences(), instance_b_prefs);
        assert_eq!(state.local_info().device.display_name, "Daemon-B-Rev1");

        // Late HostStateChanged from old Daemon A (even rev 6) MUST also be ignored.
        let mut late_event_emitted = Vec::new();
        let _ = state.apply_host_notification_with_prefs(
            &HostClientNotification::Event(HostIpcEvent::HostStateChanged(Box::new(
                make_versioned_snapshot(&local_device, instance_a, 6, instance_a_prefs),
            ))),
            |p| late_event_emitted.push(p.clone()),
        );
        assert!(late_event_emitted.is_empty());
        assert_eq!(state.get_preferences(), instance_b_prefs);
        assert_eq!(state.controller.get_preferences(), instance_b_prefs);

        state.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_apply_host_notification_with_prefs_emits_on_connected_resynced_and_state_changed()
    {
        let dir = tempdir().expect("create tempdir");
        let base_prefs = AppPreferences::for_test(dir.path());
        let (controller, _ctrl_ev_rx) =
            ControllerRuntime::start(dir.path().to_path_buf(), base_prefs.clone())
                .await
                .expect("start ControllerRuntime");
        let local_device = controller.local_device_info();
        let (host_client, _host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");
        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        let instance_id = 30_003;
        let mut emitted = Vec::new();

        // 1. Connected -> emits initial daemon preferences.
        let mut p1 = base_prefs.clone();
        p1.display_name = "Bridge-Connected".to_string();
        p1.accepting_connections = true;
        let _ = state.apply_host_notification_with_prefs(
            &HostClientNotification::Connected {
                daemon_pid: 6100,
                binary_version: "0.1.0".to_string(),
                snapshot: Box::new(make_versioned_snapshot(
                    &local_device,
                    instance_id,
                    1,
                    p1.clone(),
                )),
            },
            |p| emitted.push(p.clone()),
        );
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0], p1);

        // 2. HostStateChanged (e.g. external CLI toggled accepting_connections & viewer scale) -> emits normalized prefs.
        let mut p2_raw = p1.clone();
        p2_raw.accepting_connections = false;
        p2_raw.default_scale_mode = "ACTUAL".to_string();
        let mut p2_expected = p2_raw.clone();
        p2_expected.default_scale_mode = "actual".to_string();
        let _ = state.apply_host_notification_with_prefs(
            &HostClientNotification::Event(HostIpcEvent::HostStateChanged(Box::new(
                make_versioned_snapshot(&local_device, instance_id, 2, p2_raw),
            ))),
            |p| emitted.push(p.clone()),
        );
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[1], p2_expected);
        assert_eq!(state.get_preferences(), p2_expected);
        assert_eq!(state.controller.get_preferences(), p2_expected);

        // 3. Resynced (rev 3) -> emits updated preferences.
        let mut p3 = p2_expected.clone();
        p3.hud_pinned = true;
        p3.target_fps = TargetFps::Fps120;
        let _ = state.apply_host_notification_with_prefs(
            &HostClientNotification::Resynced(Box::new(make_versioned_snapshot(
                &local_device,
                instance_id,
                3,
                p3.clone(),
            ))),
            |p| emitted.push(p.clone()),
        );
        assert_eq!(emitted.len(), 3);
        assert_eq!(emitted[2], p3);
        assert_eq!(state.get_preferences(), p3);
        assert_eq!(state.controller.get_preferences(), p3);

        // 4. Duplicate HostStateChanged at rev 3 with identical prefs -> does not double-emit.
        let _ = state.apply_host_notification_with_prefs(
            &HostClientNotification::Event(HostIpcEvent::HostStateChanged(Box::new(
                make_versioned_snapshot(&local_device, instance_id, 3, p3),
            ))),
            |p| emitted.push(p.clone()),
        );
        assert_eq!(emitted.len(), 3);

        state.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_offline_commit_retires_buffered_old_daemon_snapshots_and_allows_fresh_daemon_hydration() {
        let dir = tempdir().expect("create tempdir");
        let prefs_path = dir.path().join("preferences.json");
        let mut p1 = AppPreferences::for_test(dir.path());
        p1.theme = "system".to_string();
        p1.save(&prefs_path).expect("save initial prefs");

        let (controller, _ctrl_ev_rx) =
            ControllerRuntime::start(dir.path().to_path_buf(), p1.clone())
                .await
                .expect("start ControllerRuntime");
        let local_device = controller.local_device_info();
        let (host_client, _host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");
        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        let instance_a = 1001_u64;
        let instance_b = 2002_u64;
        let mut emitted = Vec::new();

        // 1. Daemon instance A connects at rev 1 (theme="system").
        let _ = state.apply_host_notification_with_prefs(
            &HostClientNotification::Connected {
                daemon_pid: 1111,
                binary_version: "0.1.0".to_string(),
                snapshot: Box::new(make_versioned_snapshot(&local_device, instance_a, 1, p1.clone())),
            },
            |p| emitted.push(p.clone()),
        );
        assert!(state.is_daemon_connected());
        assert_eq!(state.get_preferences().theme, "system");
        assert_eq!(emitted.len(), 1);

        // 2. Daemon A exits (hostd.lock is free), but before `Disconnected` is processed, a
        //    desktop offline preference patch runs and commits theme="dark" to disk.
        let mut offline_emitted = Vec::new();
        let saved = state
            .apply_preferences_patch_and_emit(
                PreferencesPatch {
                    theme: Some("dark".to_string()),
                    ..Default::default()
                },
                |p| offline_emitted.push(p.clone()),
            )
            .await
            .expect("offline patch succeeds while hostd.lock is free");
        assert_eq!(saved.theme, "dark");
        assert_eq!(offline_emitted.len(), 1);
        assert_eq!(offline_emitted[0].theme, "dark");
        assert!(!state.is_daemon_connected());
        assert_eq!(state.get_preferences().theme, "dark");
        assert_eq!(state.controller.get_preferences().theme, "dark");

        // 3. A still-buffered HostStateChanged from dead daemon instance A (rev 2, theme="light")
        //    arrives ahead of Disconnected -> MUST be rejected so the offline commit is preserved.
        let mut buffered_old = p1.clone();
        buffered_old.theme = "light".to_string();
        let _ = state.apply_host_notification_with_prefs(
            &HostClientNotification::Event(HostIpcEvent::HostStateChanged(Box::new(
                make_versioned_snapshot(&local_device, instance_a, 2, buffered_old),
            ))),
            |p| emitted.push(p.clone()),
        );
        assert_eq!(emitted.len(), 1, "buffered dead-daemon snapshot must not emit");
        assert!(!state.is_daemon_connected());
        assert_eq!(state.get_preferences().theme, "dark");
        assert_eq!(state.controller.get_preferences().theme, "dark");

        // 4. Disconnected arrives for dead daemon A -> offline commit remains intact.
        let _ = state.apply_host_notification_with_prefs(
            &HostClientNotification::Disconnected,
            |p| emitted.push(p.clone()),
        );
        assert_eq!(state.get_preferences().theme, "dark");

        // 5. Fresh daemon instance B starts (rev 1, having loaded disk prefs plus new hud_pinned) ->
        //    Connected MUST hydrate normally.
        let mut fresh_b = AppPreferences::load_or_default(&prefs_path).expect("reload disk prefs");
        assert_eq!(fresh_b.theme, "dark");
        fresh_b.hud_pinned = true;
        let _ = state.apply_host_notification_with_prefs(
            &HostClientNotification::Connected {
                daemon_pid: 2222,
                binary_version: "0.1.0".to_string(),
                snapshot: Box::new(make_versioned_snapshot(&local_device, instance_b, 1, fresh_b.clone())),
            },
            |p| emitted.push(p.clone()),
        );
        assert!(state.is_daemon_connected());
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[1], fresh_b);
        assert_eq!(state.get_preferences(), fresh_b);
        assert_eq!(state.controller.get_preferences(), fresh_b);

        state.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_offline_commit_retires_unprocessed_initial_connected_and_allows_fresh_daemon() {
        let dir = tempdir().expect("create tempdir");
        let prefs_path = dir.path().join("preferences.json");
        let mut initial = AppPreferences::for_test(dir.path());
        initial.display_name = "Test-Hostd".to_string();
        initial.target_fps = TargetFps::Fps60;
        initial.save(&prefs_path).expect("save initial prefs");

        // 1. Start real Daemon A (Fps60) and let HostIpcClient complete its initial handshake,
        //    but HOLD Daemon A's first `Connected` notification without applying it to AppState.
        let (host_a, ipc_a) = start_mock_host_daemon(dir.path()).await;
        let instance_a = host_a.daemon_instance_id();

        let (controller, _ctrl_ev_rx) =
            ControllerRuntime::start(dir.path().to_path_buf(), initial.clone())
                .await
                .expect("start ControllerRuntime");
        let (host_client, mut host_ipc_rx) = HostIpcClient::start(dir.path().to_path_buf());
        let service_manager = ServiceManager::new(dir.path().to_path_buf(), None);
        let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");
        let state = AppState::new(
            dir.path().to_path_buf(),
            Arc::new(controller),
            Arc::new(host_client),
            Arc::new(service_manager),
            Arc::new(ws_bridge),
        );

        let connected_a = tokio::time::timeout(Duration::from_secs(3), host_ipc_rx.recv())
            .await
            .expect("daemon A Connected timeout")
            .expect("daemon A Connected notification");
        assert!(
            matches!(
                &connected_a,
                HostClientNotification::Connected { snapshot, .. }
                    if snapshot.daemon_instance_id == instance_a
                        && snapshot.preferences.target_fps == TargetFps::Fps60
            ),
            "expected initial Connected from daemon A with Fps60, got {connected_a:?}"
        );
        // AppState has NOT registered Daemon A yet!
        assert!(!state.is_daemon_connected());

        // 2. Shut down Daemon A (releasing hostd.lock) and hold its Disconnected notification.
        ipc_a.shutdown().await;
        host_a.shutdown().await;
        let disconnected_a = tokio::time::timeout(Duration::from_secs(3), host_ipc_rx.recv())
            .await
            .expect("daemon A Disconnected timeout")
            .expect("daemon A Disconnected notification");
        assert!(
            matches!(disconnected_a, HostClientNotification::Disconnected),
            "expected Disconnected from daemon A, got {disconnected_a:?}"
        );

        // 3. Perform an offline preference save while hostd.lock is free: set TargetFps::Fps120.
        let mut offline_emitted = Vec::new();
        let saved = state
            .apply_preferences_patch_and_emit(
                PreferencesPatch {
                    target_fps: Some(TargetFps::Fps120),
                    ..Default::default()
                },
                |p| offline_emitted.push(p.clone()),
            )
            .await
            .expect("offline patch succeeds after daemon A exited");
        assert_eq!(saved.target_fps, TargetFps::Fps120);
        assert_eq!(offline_emitted.len(), 1);
        assert_eq!(offline_emitted[0].target_fps, TargetFps::Fps120);
        assert_eq!(state.get_preferences().target_fps, TargetFps::Fps120);
        assert_eq!(state.controller.get_preferences().target_fps, TargetFps::Fps120);

        // 4. Now deliver the held initial Connected(A) and Disconnected(A) in order.
        //    Connected(A) MUST be rejected as retired so Fps120 is preserved in AppState,
        //    ControllerRuntime, and window events!
        let mut stale_emitted = Vec::new();
        let _ = state.apply_host_notification_with_prefs(&connected_a, |p| {
            stale_emitted.push(p.clone());
        });
        assert!(
            stale_emitted.is_empty(),
            "held initial Connected from dead daemon A must not emit stale prefs"
        );
        assert!(!state.is_daemon_connected());
        assert_eq!(state.get_preferences().target_fps, TargetFps::Fps120);
        assert_eq!(state.controller.get_preferences().target_fps, TargetFps::Fps120);

        let _ = state.apply_host_notification_with_prefs(&disconnected_a, |p| {
            stale_emitted.push(p.clone());
        });
        assert!(stale_emitted.is_empty());
        assert_eq!(state.get_preferences().target_fps, TargetFps::Fps120);
        assert_eq!(state.controller.get_preferences().target_fps, TargetFps::Fps120);

        // 5. Start a fresh live Daemon B loading the persisted preferences.json (Fps120) plus
        //    a fresh hud_pinned=true change, trigger reconnect, and verify Connected(B) hydrates!
        let mut prefs_b = AppPreferences::load_or_default(&prefs_path).expect("load disk prefs");
        assert_eq!(prefs_b.target_fps, TargetFps::Fps120);
        prefs_b.hud_pinned = true;
        let (host_b, host_b_ev_rx) = HostDaemonRuntime::start_with_hooks(
            dir.path().to_path_buf(),
            prefs_b,
            HostRuntimeHooks {
                os_kind: OsKind::current(),
                bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                enable_discovery: false,
                shared_link_rate_limit_bps: None,
                clock: Arc::new(SystemClock::new()),
                permission_checker: Arc::new(granted_permissions),
                host_backend_factory: Arc::new(|| {
                    Ok((
                        Box::new(MockCapturer::new(test_displays())),
                        Box::new(MockCursorCapturer::new()),
                        Box::new(MockInjector::new()),
                        Box::new(MockClipboard::new()),
                    ))
                }),
            },
        )
        .await
        .expect("start fresh daemon B");
        let host_b = Arc::new(host_b);
        let instance_b = host_b.daemon_instance_id();
        assert_ne!(instance_a, instance_b);
        let (ipc_b, _shutdown_b) = HostIpcServer::start(
            dir.path().to_path_buf(),
            Arc::clone(&host_b),
            host_b_ev_rx,
            None,
        )
        .await
        .expect("start HostIpcServer B");

        state.host_client.trigger_reconnect();
        let connected_b = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match host_ipc_rx.recv().await {
                    Some(n @ HostClientNotification::Connected { .. }) => return n,
                    Some(_) => continue,
                    None => panic!("host_ipc_rx closed unexpectedly"),
                }
            }
        })
        .await
        .expect("daemon B Connected timeout");

        let mut fresh_emitted = Vec::new();
        let _ = state.apply_host_notification_with_prefs(&connected_b, |p| {
            fresh_emitted.push(p.clone());
        });
        assert!(state.is_daemon_connected());
        assert_eq!(fresh_emitted.len(), 1);
        assert_eq!(fresh_emitted[0].target_fps, TargetFps::Fps120);
        assert!(fresh_emitted[0].hud_pinned);
        assert_eq!(state.get_preferences().target_fps, TargetFps::Fps120);
        assert!(state.get_preferences().hud_pinned);
        assert_eq!(state.controller.get_preferences().target_fps, TargetFps::Fps120);
        assert!(state.controller.get_preferences().hud_pinned);

        drop(host_ipc_rx);
        state.shutdown().await;
        ipc_b.shutdown().await;
        host_b.shutdown().await;
    }

    async fn wait_for_condition(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if pred() {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    struct ActiveHudTestHarness {
        _host_dir: tempfile::TempDir,
        ctrl_dir: tempfile::TempDir,
        host_runtime: Arc<HostDaemonRuntime>,
        ipc_server: HostIpcServer,
        state: Arc<AppState>,
        session: Arc<ControllerSession>,
        window_label: String,
    }

    impl ActiveHudTestHarness {
        async fn start() -> Self {
            let host_dir = tempdir().expect("create host tempdir");
            let ctrl_dir = tempdir().expect("create controller tempdir");

            let mut initial_prefs = AppPreferences::for_test(ctrl_dir.path());
            initial_prefs.default_quality = QualityMode::Auto;
            initial_prefs.default_resolution = ResolutionPreset::Logical1x;
            initial_prefs.target_fps = TargetFps::Fps60;
            initial_prefs.clipboard_enabled = true;
            initial_prefs
                .save(&ctrl_dir.path().join("preferences.json"))
                .expect("save controller prefs");

            let (controller, _ctrl_ev_rx) = ControllerRuntime::start_with_hooks(
                ctrl_dir.path().to_path_buf(),
                initial_prefs,
                ControllerRuntimeHooks {
                    os_kind: OsKind::current(),
                    bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                    shared_link_rate_limit_bps: None,
                    clock: Arc::new(SystemClock::new()),
                    controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
                },
            )
            .await
            .expect("start ControllerRuntime");

            // Pre-trust controller on remote mock host so ConfirmFirstUse immediately activates.
            let ctrl_device_id = controller.local_device_info().device_id;
            {
                let mut store = TrustedPeerStore::load(host_dir.path().join("trusted_peers.json"))
                    .expect("load host trusted store");
                store
                    .trust(TrustedPeerRecord {
                        device_id: ctrl_device_id,
                        display_name: "HUD-Test-Controller".to_string(),
                        os_kind: OsKind::current(),
                        trusted_at_unix: 1_700_000_000,
                        last_connected_at_unix: 1_700_000_000,
                        last_ip: "127.0.0.1".to_string(),
                    })
                    .expect("pre-trust controller on mock host");
            }

            let (host_runtime, ipc_server) = start_mock_host_daemon(host_dir.path()).await;
            let host_port = host_runtime.local_device_info().quic_port;
            assert!(host_port > 0, "mock hostd must bind an ephemeral QUIC port");

            let (host_client, _host_ipc_rx) = HostIpcClient::start(ctrl_dir.path().to_path_buf());
            let service_manager = ServiceManager::new(ctrl_dir.path().to_path_buf(), None);
            let ws_bridge = WsBridgeServer::start().await.expect("start WsBridgeServer");
            let state = Arc::new(AppState::new(
                ctrl_dir.path().to_path_buf(),
                Arc::new(controller),
                Arc::new(host_client),
                Arc::new(service_manager),
                Arc::new(ws_bridge),
            ));

            let session = state
                .controller
                .connect_manual(format!("127.0.0.1:{host_port}"), 4096)
                .await
                .expect("connect_manual to mock hostd");
            let window_label = format!("session-{}", session.session_id());
            state.register_session_window(&session, window_label.clone());
            session
                .confirm_host_identity(HostConfirmAction::ConfirmFirstUse)
                .await
                .expect("confirm host identity and activate session");
            assert_eq!(session.state(), ControllerSessionState::Active);

            assert!(
                wait_for_condition(Duration::from_secs(3), || {
                    let (_, applied_fps, pipeline_gen, _) = session.active_pipeline_state();
                    pipeline_gen >= 1 && applied_fps == 60
                })
                .await,
                "initial tile pipeline state must settle at 60 FPS before HUD tests"
            );

            Self {
                _host_dir: host_dir,
                ctrl_dir,
                host_runtime,
                ipc_server,
                state,
                session,
                window_label,
            }
        }

        async fn shutdown(self) {
            self.state
                .teardown_session(
                    self.session.session_id(),
                    SessionCloseReason::UserDisconnected,
                    true,
                )
                .await;
            self.state.shutdown().await;
            self.ipc_server.shutdown().await;
            self.host_runtime.shutdown().await;
        }
    }

    #[tokio::test]
    async fn desktop_state_overlapping_hud_commands_preserve_live_and_disk_order() {
        let harness = ActiveHudTestHarness::start().await;
        let state = Arc::clone(&harness.state);
        let session = Arc::clone(&harness.session);
        let sid = session.session_id().to_string();
        let win = harness.window_label.clone();
        let prefs_path = harness.ctrl_dir.path().join("preferences.json");

        // --- 1. QualityMode overlap: Smooth vs CrispText ---
        {
            let emitted = Arc::new(Mutex::new(Vec::<QualityMode>::new()));
            let prefs_guard = state.prefs_update_lock.lock().await;

            let state_a = Arc::clone(&state);
            let sid_a = sid.clone();
            let emitted_a = Arc::clone(&emitted);
            let task_a = tokio::spawn(async move {
                state_a
                    .set_session_quality_and_persist(&sid_a, QualityMode::Smooth, |saved| {
                        emitted_a
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(saved.default_quality);
                    })
                    .await
            });

            // Wait until Task A has acquired hud_setting_lock, enqueued live Smooth, updated
            // TrackedSession to Smooth, and parked at prefs_update_lock (exact F-003 window).
            assert!(
                wait_for_condition(Duration::from_secs(2), || {
                    state.hud_setting_lock.try_lock().is_err()
                        && state
                            .snapshot_for_window(&sid, &win)
                            .map(|s| s.quality_mode == QualityMode::Smooth)
                            .unwrap_or(false)
                })
                .await,
                "Task A must pause after live quality update while holding hud_setting_lock"
            );

            let state_b = Arc::clone(&state);
            let sid_b = sid.clone();
            let emitted_b = Arc::clone(&emitted);
            let task_b = tokio::spawn(async move {
                state_b
                    .set_session_quality_and_persist(&sid_b, QualityMode::CrispText, |saved| {
                        emitted_b
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(saved.default_quality);
                    })
                    .await
            });

            tokio::time::sleep(Duration::from_millis(40)).await;
            tokio::task::yield_now().await;
            assert!(!task_b.is_finished(), "Task B must wait behind hud_setting_lock");
            assert_eq!(
                state
                    .snapshot_for_window(&sid, &win)
                    .expect("snapshot during overlap")
                    .quality_mode,
                QualityMode::Smooth,
                "Task B must not mutate TrackedSession while Task A's persistence is in flight"
            );

            drop(prefs_guard);
            let res_a = task_a.await.expect("join Task A");
            let res_b = task_b.await.expect("join Task B");
            assert_eq!(res_a, Ok(None));
            assert_eq!(res_b, Ok(None));

            assert_eq!(session.state(), ControllerSessionState::Active);
            assert_eq!(
                state
                    .snapshot_for_window(&sid, &win)
                    .expect("snapshot after quality overlap")
                    .quality_mode,
                QualityMode::CrispText
            );
            assert_eq!(
                AppPreferences::load_or_default(&prefs_path)
                    .expect("reload prefs after quality overlap")
                    .default_quality,
                QualityMode::CrispText
            );
            assert_eq!(
                *emitted.lock().unwrap_or_else(|e| e.into_inner()),
                vec![QualityMode::Smooth, QualityMode::CrispText]
            );
        }

        // --- 2. ResolutionPreset overlap: Cap1080p vs Native ---
        {
            let emitted = Arc::new(Mutex::new(Vec::<ResolutionPreset>::new()));
            let gen_before = session.active_pipeline_state().2;
            let prefs_guard = state.prefs_update_lock.lock().await;

            let state_a = Arc::clone(&state);
            let sid_a = sid.clone();
            let emitted_a = Arc::clone(&emitted);
            let task_a = tokio::spawn(async move {
                state_a
                    .set_session_resolution_and_persist(
                        &sid_a,
                        ResolutionPreset::Cap1080p,
                        |saved| {
                            emitted_a
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(saved.default_resolution);
                        },
                    )
                    .await
            });

            assert!(
                wait_for_condition(Duration::from_secs(3), || {
                    state.hud_setting_lock.try_lock().is_err()
                        && state
                            .snapshot_for_window(&sid, &win)
                            .map(|s| s.resolution_preset == ResolutionPreset::Cap1080p)
                            .unwrap_or(false)
                        && session.active_pipeline_state().2 > gen_before
                })
                .await,
                "Task A must apply Cap1080p on live host and TrackedSession before pausing"
            );
            let gen_after_a = session.active_pipeline_state().2;

            let state_b = Arc::clone(&state);
            let sid_b = sid.clone();
            let emitted_b = Arc::clone(&emitted);
            let task_b = tokio::spawn(async move {
                state_b
                    .set_session_resolution_and_persist(
                        &sid_b,
                        ResolutionPreset::Native,
                        |saved| {
                            emitted_b
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(saved.default_resolution);
                        },
                    )
                    .await
            });

            tokio::time::sleep(Duration::from_millis(40)).await;
            tokio::task::yield_now().await;
            assert!(!task_b.is_finished());
            assert_eq!(
                state
                    .snapshot_for_window(&sid, &win)
                    .expect("snapshot during resolution overlap")
                    .resolution_preset,
                ResolutionPreset::Cap1080p
            );
            assert_eq!(
                session.active_pipeline_state().2,
                gen_after_a,
                "Task B must not trigger a live resolution rollover while Task A holds hud_setting_lock"
            );

            drop(prefs_guard);
            assert_eq!(task_a.await.expect("join res Task A"), Ok(None));
            assert_eq!(task_b.await.expect("join res Task B"), Ok(None));

            assert!(
                wait_for_condition(Duration::from_secs(3), || {
                    session.active_pipeline_state().2 > gen_after_a
                })
                .await,
                "live host must receive Task B's Native resolution rollover after release"
            );
            assert_eq!(
                state
                    .snapshot_for_window(&sid, &win)
                    .expect("snapshot after resolution overlap")
                    .resolution_preset,
                ResolutionPreset::Native
            );
            assert_eq!(
                AppPreferences::load_or_default(&prefs_path)
                    .expect("reload prefs after resolution overlap")
                    .default_resolution,
                ResolutionPreset::Native
            );
            assert_eq!(
                *emitted.lock().unwrap_or_else(|e| e.into_inner()),
                vec![ResolutionPreset::Cap1080p, ResolutionPreset::Native]
            );
        }

        // --- 3. TargetFps overlap: Fps30 vs Fps60 ---
        {
            let emitted = Arc::new(Mutex::new(Vec::<TargetFps>::new()));
            let prefs_guard = state.prefs_update_lock.lock().await;

            let state_a = Arc::clone(&state);
            let sid_a = sid.clone();
            let emitted_a = Arc::clone(&emitted);
            let task_a = tokio::spawn(async move {
                state_a
                    .set_session_target_fps_and_persist(&sid_a, TargetFps::Fps30, |saved| {
                        emitted_a
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(saved.target_fps);
                    })
                    .await
            });

            assert!(
                wait_for_condition(Duration::from_secs(3), || {
                    state.hud_setting_lock.try_lock().is_err()
                        && state
                            .snapshot_for_window(&sid, &win)
                            .map(|s| s.target_fps == TargetFps::Fps30)
                            .unwrap_or(false)
                        && session.active_pipeline_state().1 == 30
                })
                .await,
                "Task A must apply 30 FPS on live host and TrackedSession before pausing"
            );

            let state_b = Arc::clone(&state);
            let sid_b = sid.clone();
            let emitted_b = Arc::clone(&emitted);
            let task_b = tokio::spawn(async move {
                state_b
                    .set_session_target_fps_and_persist(&sid_b, TargetFps::Fps60, |saved| {
                        emitted_b
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(saved.target_fps);
                    })
                    .await
            });

            tokio::time::sleep(Duration::from_millis(40)).await;
            tokio::task::yield_now().await;
            assert!(!task_b.is_finished());
            assert_eq!(
                state
                    .snapshot_for_window(&sid, &win)
                    .expect("snapshot during fps overlap")
                    .target_fps,
                TargetFps::Fps30
            );
            assert_eq!(
                session.active_pipeline_state().1,
                30,
                "Task B must not change live host FPS while Task A holds hud_setting_lock"
            );

            drop(prefs_guard);
            assert_eq!(task_a.await.expect("join fps Task A"), Ok(None));
            assert_eq!(task_b.await.expect("join fps Task B"), Ok(None));

            assert!(
                wait_for_condition(Duration::from_secs(3), || {
                    session.active_pipeline_state().1 == 60
                })
                .await,
                "live host must converge to Task B's 60 FPS after release"
            );
            assert_eq!(
                state
                    .snapshot_for_window(&sid, &win)
                    .expect("snapshot after fps overlap")
                    .target_fps,
                TargetFps::Fps60
            );
            assert_eq!(
                AppPreferences::load_or_default(&prefs_path)
                    .expect("reload prefs after fps overlap")
                    .target_fps,
                TargetFps::Fps60
            );
            assert_eq!(
                *emitted.lock().unwrap_or_else(|e| e.into_inner()),
                vec![TargetFps::Fps30, TargetFps::Fps60]
            );
        }

        // --- 4. Clipboard enabled overlap: false vs true ---
        {
            let emitted = Arc::new(Mutex::new(Vec::<bool>::new()));
            let prefs_guard = state.prefs_update_lock.lock().await;

            let state_a = Arc::clone(&state);
            let sid_a = sid.clone();
            let emitted_a = Arc::clone(&emitted);
            let task_a = tokio::spawn(async move {
                state_a
                    .set_session_clipboard_and_persist(&sid_a, false, |saved| {
                        emitted_a
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(saved.clipboard_enabled);
                    })
                    .await
            });

            assert!(
                wait_for_condition(Duration::from_secs(2), || {
                    state.hud_setting_lock.try_lock().is_err()
                        && !session.clipboard_enabled()
                        && state
                            .snapshot_for_window(&sid, &win)
                            .map(|s| !s.clipboard_enabled)
                            .unwrap_or(false)
                })
                .await,
                "Task A must disable clipboard on live session and TrackedSession before pausing"
            );

            let state_b = Arc::clone(&state);
            let sid_b = sid.clone();
            let emitted_b = Arc::clone(&emitted);
            let task_b = tokio::spawn(async move {
                state_b
                    .set_session_clipboard_and_persist(&sid_b, true, |saved| {
                        emitted_b
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(saved.clipboard_enabled);
                    })
                    .await
            });

            tokio::time::sleep(Duration::from_millis(40)).await;
            tokio::task::yield_now().await;
            assert!(!task_b.is_finished());
            assert!(
                !session.clipboard_enabled(),
                "Task B must not flip live ControllerSession clipboard flag while blocked"
            );
            assert!(
                !state
                    .snapshot_for_window(&sid, &win)
                    .expect("snapshot during clipboard overlap")
                    .clipboard_enabled
            );

            drop(prefs_guard);
            assert_eq!(task_a.await.expect("join clipboard Task A"), Ok(None));
            assert_eq!(task_b.await.expect("join clipboard Task B"), Ok(None));

            assert!(session.clipboard_enabled());
            assert!(
                state
                    .snapshot_for_window(&sid, &win)
                    .expect("snapshot after clipboard overlap")
                    .clipboard_enabled
            );
            assert!(
                AppPreferences::load_or_default(&prefs_path)
                    .expect("reload prefs after clipboard overlap")
                    .clipboard_enabled
            );
            assert_eq!(
                *emitted.lock().unwrap_or_else(|e| e.into_inner()),
                vec![false, true]
            );
        }

        harness.shutdown().await;
    }

    #[tokio::test]
    async fn desktop_state_hud_setting_returns_warning_on_persistence_failure_while_updating_live_session()
    {
        let harness = ActiveHudTestHarness::start().await;
        let sid = harness.session.session_id().to_string();
        let win = harness.window_label.clone();
        let prefs_path = harness.ctrl_dir.path().join("preferences.json");

        // Block preferences.json with a directory so offline persistence fails deterministically
        // across Windows, macOS, and Linux.
        std::fs::remove_file(&prefs_path).expect("remove initial preferences.json");
        std::fs::create_dir(&prefs_path).expect("replace preferences.json with directory");

        let mut emitted = Vec::new();
        let quality_warning = harness
            .state
            .set_session_quality_and_persist(&sid, QualityMode::CrispText, |saved| {
                emitted.push(saved.clone());
            })
            .await
            .expect("live quality command must still succeed when disk persistence fails");
        assert!(
            quality_warning.as_deref().is_some_and(|w| !w.is_empty()),
            "quality persistence failure must return a non-empty warning"
        );
        assert!(
            emitted.is_empty(),
            "failed persistence must not emit preferences-changed"
        );
        assert_eq!(
            harness
                .state
                .snapshot_for_window(&sid, &win)
                .expect("snapshot after failed quality persist")
                .quality_mode,
            QualityMode::CrispText
        );

        let clipboard_warning = harness
            .state
            .set_session_clipboard_and_persist(&sid, false, |saved| {
                emitted.push(saved.clone());
            })
            .await
            .expect("live clipboard command must still succeed when disk persistence fails");
        assert!(
            clipboard_warning.as_deref().is_some_and(|w| !w.is_empty()),
            "clipboard persistence failure must return a non-empty warning"
        );
        assert!(emitted.is_empty());
        assert!(
            !harness.session.clipboard_enabled(),
            "live ControllerSession clipboard flag must still update on persistence failure"
        );
        assert!(
            !harness
                .state
                .snapshot_for_window(&sid, &win)
                .expect("snapshot after failed clipboard persist")
                .clipboard_enabled
        );

        let fps_warning = harness
            .state
            .set_session_target_fps_and_persist(&sid, TargetFps::Fps30, |saved| {
                emitted.push(saved.clone());
            })
            .await
            .expect("live target FPS command must still succeed when disk persistence fails");
        assert!(
            fps_warning.as_deref().is_some_and(|w| !w.is_empty()),
            "target FPS persistence failure must return a non-empty warning"
        );
        assert!(emitted.is_empty());
        assert_eq!(
            harness
                .state
                .snapshot_for_window(&sid, &win)
                .expect("snapshot after failed fps persist")
                .target_fps,
            TargetFps::Fps30
        );
        assert!(
            wait_for_condition(Duration::from_secs(3), || {
                harness.session.active_pipeline_state().1 == 30
            })
            .await,
            "live host pipeline must still apply 30 FPS despite disk persistence failure"
        );

        harness.shutdown().await;
    }
}
