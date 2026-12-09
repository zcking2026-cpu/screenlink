use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sl_core::{
    AppPreferences, ControllerSession, ControllerSessionState, CoreError, CoreEvent, CoreRuntime,
    CursorShapeEvent, HostIdentityPrompt, LocalDeviceInfo,
};
use sl_protocol::{
    AvcProfileSpec, CaptureStatus, DisplayInfo, HostCapabilities, HostInfo, HwVideoModeCap,
    QualityMode, RejectReason, ResolutionPreset, SessionCloseReason, SessionTelemetry, TargetFps,
    VideoCodecKind, VideoPipelineKind,
};

use crate::ws_bridge::WsBridgeServer;

/// Cached Host UDP port-fallback notice preserved across WebView mount timing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortFallbackNotice {
    pub requested: u16,
    pub actual: u16,
}

/// Desktop-facing local device info including any cached startup port-fallback or elevation notice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalInfoDto {
    #[serde(flatten)]
    pub device: LocalDeviceInfo,
    pub port_fallback: Option<PortFallbackNotice>,
    pub last_elevation_notice: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct CachedHostNotices {
    port_fallback: Option<PortFallbackNotice>,
    last_elevation_notice: Option<String>,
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
}

/// Shared Tauri managed application state combining `CoreRuntime`, the authenticated
/// `127.0.0.1` binary WebSocket bridge, and per-session cached UI snapshot metadata.
pub struct AppState {
    pub runtime: Arc<CoreRuntime>,
    pub ws_bridge: Arc<WsBridgeServer>,
    sessions: Arc<Mutex<HashMap<String, TrackedSession>>>,
    notices: Arc<Mutex<CachedHostNotices>>,
    shutdown_once: AtomicBool,
}

impl AppState {
    pub fn new(runtime: Arc<CoreRuntime>, ws_bridge: Arc<WsBridgeServer>) -> Self {
        Self {
            runtime,
            ws_bridge,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            notices: Arc::new(Mutex::new(CachedHostNotices::default())),
            shutdown_once: AtomicBool::new(false),
        }
    }

    pub fn local_info(&self) -> LocalInfoDto {
        let notices = self
            .notices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        LocalInfoDto {
            device: self.runtime.local_device_info(),
            port_fallback: notices.port_fallback,
            last_elevation_notice: notices.last_elevation_notice,
        }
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
        let prefs = self.runtime.get_preferences();
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map
            .entry(session.session_id().to_string())
            .or_insert_with(|| TrackedSession::from_prefs(&prefs));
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
            .runtime
            .get_controller_session(session_id)
            .ok_or_else(|| format!("session not found: {session_id}"))?;
        session
            .negotiate_video_pipeline(preferred_codec, accepted_profiles, supported_modes)
            .await
            .map_err(|e| e.to_string())
    }

    /// Update cached per-session snapshot fields and host notices from `CoreEvent` stream.
    pub fn apply_core_event(&self, event: &CoreEvent) {
        match event {
            CoreEvent::HostPortFallback { requested, actual } => {
                let mut notices = self.notices.lock().unwrap_or_else(|e| e.into_inner());
                notices.port_fallback = Some(PortFallbackNotice {
                    requested: *requested,
                    actual: *actual,
                });
                return;
            }
            CoreEvent::InputElevationRequired { message } => {
                let mut notices = self.notices.lock().unwrap_or_else(|e| e.into_inner());
                notices.last_elevation_notice = Some(message.clone());
                return;
            }
            _ => {}
        }

        let prefs = self.runtime.get_preferences();
        let mut unregister_sid: Option<String> = None;
        {
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            match event {
                CoreEvent::HostIdentityConfirmationRequired(prompt) => {
                    let entry = map
                        .entry(prompt.session_id.clone())
                        .or_insert_with(|| TrackedSession::from_prefs(&prefs));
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
                    let entry = map
                        .entry(session_id.clone())
                        .or_insert_with(|| TrackedSession::from_prefs(&prefs));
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

        let live = self.runtime.get_controller_session(session_id);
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

        let prefs = self.runtime.get_preferences();
        let base = tracked.unwrap_or_else(|| TrackedSession::from_prefs(&prefs));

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
            .runtime
            .close_controller_session(session_id, reason.clone())
            .await
        {
            Ok(()) | Err(CoreError::SessionNotFound(_)) => {}
            Err(err) => {
                tracing::warn!(%err, session_id, "error closing controller session during teardown");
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

    /// Idempotently shut down the WebSocket bridge and `CoreRuntime`.
    pub async fn shutdown(&self) {
        if self.shutdown_once.swap(true, Ordering::SeqCst) {
            return;
        }
        self.ws_bridge.shutdown();
        self.runtime.shutdown().await;
    }
}
