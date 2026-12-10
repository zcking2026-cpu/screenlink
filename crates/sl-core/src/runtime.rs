use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sl_capture::{
    check_platform_permissions, default_platform_capturer, default_platform_cursor_capturer,
    open_os_permission_settings, CursorCapturer, ScreenCapturer,
};
use sl_clipboard::{ArboardClipboard, ClipboardBackend, MockClipboard};
use sl_identity::{
    DeviceIdentity, DiscoveryPinResolution, HostSelection, KnownHostStore, TrustedPeerStore,
};
use sl_input::{EnigoInjector, InputInjector};
use sl_protocol::{
    DeviceId, DiscoveryBeacon, OsKind, PermissionReport, SessionCloseReason, PROTOCOL_VERSION,
};
use sl_transfer::AllowedRootsPolicy;
use sl_transport::{LanDiscoveryService, QuicTransport, QuicTransportConfig};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::clock::{Clock, SystemClock};
use crate::controller::{ControllerConfig, ControllerInitialVideoPrefs, ControllerSession};
use crate::events::{
    emit_core_event, CoreEvent, DiscoveredPeerInfo, HostApprovalDecision, LocalDeviceInfo,
    PortFallbackNotice, TrustedPeerInfo, CORE_EVENT_CHANNEL_CAPACITY,
};
use crate::host::{HostBackends, HostService, HostServiceConfig};
use crate::preferences::{AppPreferences, PreferencesPatch};
use crate::CoreError;

pub type HostBackendTuple = (
    Box<dyn ScreenCapturer>,
    Box<dyn CursorCapturer>,
    Box<dyn InputInjector>,
    Box<dyn ClipboardBackend>,
);

pub type HostBackendFactory =
    Arc<dyn Fn() -> Result<HostBackendTuple, CoreError> + Send + Sync>;

/// Dependency-injection hooks for [`CoreRuntime::start_with_hooks`] (used in headless E2E tests).
pub struct CoreRuntimeHooks {
    pub os_kind: OsKind,
    pub bind_ip: IpAddr,
    pub enable_discovery: bool,
    pub shared_link_rate_limit_bps: Option<u64>,
    pub clock: Arc<dyn Clock>,
    pub permission_checker: Arc<dyn Fn() -> PermissionReport + Send + Sync>,
    pub host_backend_factory: HostBackendFactory,
    pub controller_clipboard_factory: Arc<dyn Fn() -> Box<dyn ClipboardBackend> + Send + Sync>,
}

impl CoreRuntimeHooks {
    pub fn production() -> Self {
        Self {
            os_kind: OsKind::current(),
            bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            enable_discovery: true,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(check_platform_permissions),
            host_backend_factory: default_host_backend_factory(),
            controller_clipboard_factory: default_controller_clipboard_factory(),
        }
    }

    pub(crate) fn as_host_start_params(&self) -> HostStartParams<'_> {
        HostStartParams {
            os_kind: self.os_kind,
            bind_ip: self.bind_ip,
            shared_link_rate_limit_bps: self.shared_link_rate_limit_bps,
            clock: &self.clock,
            host_backend_factory: &self.host_backend_factory,
        }
    }
}

pub(crate) fn default_host_backend_factory() -> HostBackendFactory {
    Arc::new(|| {
        let mut capturer = default_platform_capturer()?;
        let displays = capturer.list_displays().unwrap_or_default();
        let cursor_capturer = default_platform_cursor_capturer();
        let injector: Box<dyn InputInjector> = Box::new(EnigoInjector::with_displays(displays)?);
        let clipboard: Box<dyn ClipboardBackend> = match ArboardClipboard::new() {
            Ok(c) => Box::new(c),
            Err(err) => {
                warn!(%err, "failed to initialize OS clipboard for Host; falling back to mock");
                Box::new(MockClipboard::new())
            }
        };
        Ok((capturer, cursor_capturer, injector, clipboard))
    })
}

pub(crate) fn default_controller_clipboard_factory(
) -> Arc<dyn Fn() -> Box<dyn ClipboardBackend> + Send + Sync> {
    Arc::new(|| match ArboardClipboard::new() {
        Ok(c) => Box::new(c),
        Err(err) => {
            warn!(%err, "failed to initialize OS clipboard for Controller; falling back to mock");
            Box::new(MockClipboard::new())
        }
    })
}

struct RuntimeState {
    prefs: AppPreferences,
    permission_report: PermissionReport,
    effective_quic_port: u16,
    effective_discovery_port: u16,
    accepting_connections: bool,
    host_active: bool,
    beacon: DiscoveryBeacon,
}

/// Top-level ScreenLink runtime facade consumed by `apps/desktop/src-tauri`.
///
/// Aggregates `HostService`, `ControllerSession`s, `LanDiscoveryService`, identity stores,
/// permission gating, and port-fallback handling so the desktop shell depends ONLY on
/// `sl-core` and `sl-protocol`.
pub struct CoreRuntime {
    config_dir: PathBuf,
    identity: DeviceIdentity,
    controller_transport: QuicTransport,
    known_hosts: Arc<Mutex<KnownHostStore>>,
    discovery: Mutex<Option<LanDiscoveryService>>,
    host: tokio::sync::Mutex<Option<HostService>>,
    sessions: Arc<Mutex<HashMap<String, Arc<ControllerSession>>>>,
    state: Mutex<RuntimeState>,
    hooks: CoreRuntimeHooks,
    event_tx: mpsc::Sender<CoreEvent>,
}

impl CoreRuntime {
    /// Start the production desktop runtime using native OS backends and platform permission checks.
    pub async fn start(
        config_dir: PathBuf,
        prefs: AppPreferences,
    ) -> Result<(Self, mpsc::Receiver<CoreEvent>), CoreError> {
        Self::start_with_hooks(config_dir, prefs, CoreRuntimeHooks::production()).await
    }

    /// Start the runtime with injectable hooks for deterministic headless E2E testing.
    pub async fn start_with_hooks(
        config_dir: PathBuf,
        prefs: AppPreferences,
        hooks: CoreRuntimeHooks,
    ) -> Result<(Self, mpsc::Receiver<CoreEvent>), CoreError> {
        std::fs::create_dir_all(&config_dir)?;
        let identity = DeviceIdentity::load_or_generate(&config_dir)?;
        let known_hosts = Arc::new(Mutex::new(KnownHostStore::load(
            config_dir.join("known_hosts.json"),
        )?));

        // Controller transport is ALWAYS bound so Controller mode works even when Host is gated!
        let controller_transport = QuicTransport::bind(
            QuicTransportConfig {
                bind_addr: SocketAddr::new(hooks.bind_ip, 0),
                shared_link_rate_limit_bps: hooks.shared_link_rate_limit_bps,
            },
            &identity,
        )?;

        let (event_tx, event_rx) = mpsc::channel(CORE_EVENT_CHANNEL_CAPACITY);
        let perm_report = (hooks.permission_checker)();
        let can_host = can_run_host(&perm_report);

        let (host_opt, effective_quic_port) = if can_host {
            match start_host_with_port_fallback(
                &config_dir,
                &identity,
                &prefs,
                hooks.as_host_start_params(),
                prefs.accepting_connections,
                &event_tx,
            )
            .await
            {
                Ok((svc, actual_port, _)) => (Some(svc), actual_port),
                Err(err) => {
                    warn!(%err, "failed to start native HostService; continuing in Controller-only mode");
                    (None, 0)
                }
            }
        } else {
            info!(?perm_report, "HostService gated by platform permissions; Controller mode active");
            (None, 0)
        };

        let host_active = host_opt.is_some();
        let accepting_connections = host_active && prefs.accepting_connections;

        let beacon = DiscoveryBeacon {
            protocol_version: PROTOCOL_VERSION,
            device_id_prefix: identity.device_id.prefix8(),
            display_name: prefs.display_name.clone(),
            os_kind: hooks.os_kind,
            quic_port: effective_quic_port,
            accepting_connections,
        };

        let (discovery_opt, effective_discovery_port) = if hooks.enable_discovery {
            start_active_discovery(beacon.clone(), prefs.discovery_port)
        } else {
            (None, 0)
        };

        let runtime = Self {
            config_dir,
            identity,
            controller_transport,
            known_hosts,
            discovery: Mutex::new(discovery_opt),
            host: tokio::sync::Mutex::new(host_opt),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            state: Mutex::new(RuntimeState {
                prefs,
                permission_report: perm_report,
                effective_quic_port,
                effective_discovery_port,
                accepting_connections,
                host_active,
                beacon,
            }),
            hooks,
            event_tx,
        };

        Ok((runtime, event_rx))
    }

    pub fn local_device_info(&self) -> LocalDeviceInfo {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        LocalDeviceInfo {
            device_id: self.identity.device_id.clone(),
            short_code: self.identity.device_id.short_code(),
            display_name: st.prefs.display_name.clone(),
            os_kind: self.hooks.os_kind,
            quic_port: st.effective_quic_port,
            discovery_port: st.effective_discovery_port,
            accepting_connections: st.accepting_connections,
            host_active: st.host_active,
        }
    }

    pub fn discovery_beacon_snapshot(&self) -> DiscoveryBeacon {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .beacon
            .clone()
    }

    pub fn permission_report(&self) -> PermissionReport {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .permission_report
            .clone()
    }

    /// Re-evaluate OS permissions and automatically construct & start `HostService` if previously
    /// missing grants (e.g. macOS Screen Recording / Accessibility) are now granted.
    pub async fn recheck_permissions(&self) -> Result<PermissionReport, CoreError> {
        let report = (self.hooks.permission_checker)();
        let can_host = can_run_host(&report);

        let mut host_guard = self.host.lock().await;
        if can_host && host_guard.is_none() {
            let prefs = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .prefs
                .clone();
            let (svc, actual_port, _) = start_host_with_port_fallback(
                &self.config_dir,
                &self.identity,
                &prefs,
                self.hooks.as_host_start_params(),
                prefs.accepting_connections,
                &self.event_tx,
            )
            .await?;
            *host_guard = Some(svc);

            let updated_beacon = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let accepting = st.prefs.accepting_connections;
                st.permission_report = report.clone();
                st.effective_quic_port = actual_port;
                st.host_active = true;
                st.accepting_connections = accepting;
                st.beacon.quic_port = actual_port;
                st.beacon.accepting_connections = accepting;
                st.beacon.clone()
            };
            self.push_beacon_update(updated_beacon);
        } else {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.permission_report = report.clone();
        }

        let host_active = host_guard.is_some();
        drop(host_guard);

        emit_core_event(
            &self.event_tx,
            CoreEvent::PermissionStatusChanged {
                report: report.clone(),
                host_active,
            },
        );
        Ok(report)
    }

    pub fn open_permission_settings(&self) -> Result<(), CoreError> {
        open_os_permission_settings()?;
        Ok(())
    }

    pub async fn list_discovered_peers(&self) -> Vec<DiscoveredPeerInfo> {
        let raw_peers = {
            let guard = self.discovery.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map(|d| d.peers()).unwrap_or_default()
        };
        let trusted_ids: std::collections::HashSet<DeviceId> = self
            .list_trusted_peers()
            .await
            .into_iter()
            .map(|p| p.device_id)
            .collect();
        let known_guard = self.known_hosts.lock().unwrap_or_else(|e| e.into_inner());

        raw_peers
            .into_iter()
            .map(|peer| {
                let addr_str = peer.addr.to_string();
                let resolved =
                    known_guard.resolve_discovery_pin(peer.beacon.device_id_prefix, &addr_str);
                let (known_device_id, is_known_host) = match resolved {
                    DiscoveryPinResolution::UniqueKnown(rec) => {
                        (Some(rec.host_device_id), true)
                    }
                    DiscoveryPinResolution::EndpointConflict { by_prefix, .. } => {
                        (Some(by_prefix.host_device_id), true)
                    }
                    DiscoveryPinResolution::Ambiguous(_) | DiscoveryPinResolution::Unknown => {
                        (None, false)
                    }
                };
                let is_trusted = known_device_id
                    .as_ref()
                    .is_some_and(|id| trusted_ids.contains(id));

                DiscoveredPeerInfo {
                    device_id_prefix_hex: hex::encode(peer.beacon.device_id_prefix),
                    device_id_prefix: peer.beacon.device_id_prefix,
                    display_name: peer.beacon.display_name,
                    os_kind: peer.beacon.os_kind,
                    addr: addr_str,
                    quic_port: peer.beacon.quic_port,
                    accepting_connections: peer.beacon.accepting_connections,
                    last_seen_unix_ms: peer.last_seen_unix_ms,
                    known_device_id,
                    is_known_host,
                    is_trusted,
                }
            })
            .collect()
    }

    pub async fn list_trusted_peers(&self) -> Vec<TrustedPeerInfo> {
        let host_guard = self.host.lock().await;
        if let Some(host) = host_guard.as_ref() {
            return host.list_trusted_peers().await;
        }
        drop(host_guard);

        TrustedPeerStore::load(self.config_dir.join("trusted_peers.json"))
            .map(|store| store.list().into_iter().map(TrustedPeerInfo::from).collect())
            .unwrap_or_default()
    }

    pub async fn revoke_trusted_peer(&self, device_id: DeviceId) -> Result<bool, CoreError> {
        let host_guard = self.host.lock().await;
        if let Some(host) = host_guard.as_ref() {
            return host.revoke_trusted_peer(device_id).await;
        }

        // Keep `host_guard` held across trusted_peers.json mutation to close the TOCTOU window
        // against a concurrent `recheck_permissions()` activating HostService from disk.
        let mut store = TrustedPeerStore::load(self.config_dir.join("trusted_peers.json"))?;
        let removed = store.revoke(&device_id)?;
        let list = if removed {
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
        drop(host_guard);

        if let Some(list) = list {
            emit_core_event(&self.event_tx, CoreEvent::TrustedPeersChanged(list));
        }
        Ok(removed)
    }

    pub async fn submit_host_approval(
        &self,
        request_id: u64,
        decision: HostApprovalDecision,
    ) -> Result<(), CoreError> {
        let host_guard = self.host.lock().await;
        let host = host_guard
            .as_ref()
            .ok_or_else(|| CoreError::HostUnavailable("host service is not active".into()))?;
        host.submit_approval(request_id, decision).await
    }

    pub async fn disconnect_active_host_session(&self) -> Result<(), CoreError> {
        let host_guard = self.host.lock().await;
        let host = host_guard
            .as_ref()
            .ok_or_else(|| CoreError::HostUnavailable("host service is not active".into()))?;
        host.disconnect_active_session(SessionCloseReason::UserDisconnected)
            .await;
        Ok(())
    }

    pub async fn set_accepting_connections(&self, accepting: bool) -> Result<(), CoreError> {
        let host_guard = self.host.lock().await;
        let Some(host) = host_guard.as_ref() else {
            return Err(CoreError::HostUnavailable(
                "host service is gated by platform permissions".into(),
            ));
        };
        let prev_prefs = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.prefs.clone()
        };
        let mut updated_prefs = prev_prefs.clone();
        updated_prefs.accepting_connections = accepting;
        let prefs_path = self.config_dir.join("preferences.json");
        updated_prefs.save(&prefs_path)?;

        if let Err(err) = host.set_accepting_connections(accepting).await {
            let _ = prev_prefs.save(&prefs_path);
            return Err(err);
        }

        let beacon = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.prefs.accepting_connections = accepting;
            st.accepting_connections = accepting;
            st.beacon.accepting_connections = accepting;
            st.beacon.clone()
        };
        self.push_beacon_update(beacon);
        drop(host_guard);
        Ok(())
    }

    pub fn get_preferences(&self) -> AppPreferences {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .prefs
            .clone()
    }

    async fn apply_preferences_under_host_guard(
        &self,
        host_guard: &tokio::sync::MutexGuard<'_, Option<HostService>>,
        mut prefs: AppPreferences,
    ) -> Result<AppPreferences, CoreError> {
        prefs.default_scale_mode =
            crate::preferences::normalize_scale_mode(&prefs.default_scale_mode).to_string();
        let (prev_prefs, prev_accepting) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (st.prefs.clone(), st.accepting_connections)
        };
        let roots_changed = prefs.allowed_roots != prev_prefs.allowed_roots
            || prefs.receive_dir != prev_prefs.receive_dir;
        let allowed_roots_opt = if roots_changed {
            Some(build_allowed_roots(&prefs)?)
        } else {
            None
        };
        let prefs_path = self.config_dir.join("preferences.json");
        prefs.save(&prefs_path)?;

        let host_active = host_guard.is_some();
        let next_accepting = host_active && prefs.accepting_connections;
        let accepting_changed = prev_accepting != next_accepting;

        let display_name_opt =
            (prefs.display_name != prev_prefs.display_name).then(|| prefs.display_name.clone());
        let target_fps_opt = (prefs.target_fps != prev_prefs.target_fps).then_some(prefs.target_fps);
        let quality_opt =
            (prefs.default_quality != prev_prefs.default_quality).then_some(prefs.default_quality);
        let resolution_opt = (prefs.default_resolution != prev_prefs.default_resolution)
            .then_some(prefs.default_resolution);
        let clipboard_opt = (prefs.clipboard_enabled != prev_prefs.clipboard_enabled)
            .then_some(prefs.clipboard_enabled);
        let has_live_host_delta = display_name_opt.is_some()
            || target_fps_opt.is_some()
            || quality_opt.is_some()
            || resolution_opt.is_some()
            || clipboard_opt.is_some()
            || allowed_roots_opt.is_some();

        if let Some(host) = host_guard.as_ref() {
            let mut applied_accepting = false;
            if accepting_changed {
                if let Err(err) = host
                    .set_accepting_connections(prefs.accepting_connections)
                    .await
                {
                    let _ = prev_prefs.save(&prefs_path);
                    return Err(err);
                }
                applied_accepting = true;
            }
            if has_live_host_delta {
                if let Err(err) = host
                    .update_live_settings(
                        display_name_opt,
                        target_fps_opt,
                        quality_opt,
                        resolution_opt,
                        clipboard_opt,
                        allowed_roots_opt,
                    )
                    .await
                {
                    if applied_accepting {
                        let _ = host
                            .set_accepting_connections(prev_prefs.accepting_connections)
                            .await;
                    }
                    let _ = prev_prefs.save(&prefs_path);
                    return Err(err);
                }
            }
        }

        let beacon = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let next_accepting = st.host_active && prefs.accepting_connections;
            st.beacon.display_name = prefs.display_name.clone();
            st.beacon.accepting_connections = next_accepting;
            st.accepting_connections = next_accepting;
            st.prefs = prefs.clone();
            st.beacon.clone()
        };
        self.push_beacon_update(beacon);
        Ok(prefs)
    }

    pub async fn update_preferences(&self, prefs: AppPreferences) -> Result<(), CoreError> {
        let host_guard = self.host.lock().await;
        self.apply_preferences_under_host_guard(&host_guard, prefs)
            .await
            .map(|_| ())
    }

    pub async fn patch_preferences(
        &self,
        patch: PreferencesPatch,
    ) -> Result<AppPreferences, CoreError> {
        let host_guard = self.host.lock().await;
        let mut prefs = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.prefs.clone()
        };
        prefs.apply_patch(patch);
        self.apply_preferences_under_host_guard(&host_guard, prefs)
            .await
    }

    pub async fn connect_discovered(
        &self,
        prefix: [u8; 8],
        addr: String,
        max_texture_size: u32,
    ) -> Result<Arc<ControllerSession>, CoreError> {
        let selection = HostSelection {
            expected_device_id: None,
            discovery_prefix: Some(prefix),
            addr,
        };
        self.connect_with_selection(selection, max_texture_size)
            .await
    }

    pub async fn connect_manual(
        &self,
        addr: String,
        max_texture_size: u32,
    ) -> Result<Arc<ControllerSession>, CoreError> {
        let selection = HostSelection {
            expected_device_id: None,
            discovery_prefix: None,
            addr,
        };
        self.connect_with_selection(selection, max_texture_size)
            .await
    }

    async fn connect_with_selection(
        &self,
        selection: HostSelection,
        max_texture_size: u32,
    ) -> Result<Arc<ControllerSession>, CoreError> {
        let session_id = format!("s-{}", hex::encode(rand::random::<[u8; 6]>()));
        let prefs = self.get_preferences();
        let clipboard = (self.hooks.controller_clipboard_factory)();

        let sessions_ref = Arc::clone(&self.sessions);
        let sid_for_reg = session_id.clone();
        let on_created: Box<dyn FnOnce(Arc<ControllerSession>) + Send> = Box::new(move |sess| {
            sessions_ref
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(sid_for_reg, sess);
        });

        let initial_video_prefs = ControllerInitialVideoPrefs {
            target_fps: prefs.target_fps,
            quality_mode: prefs.default_quality,
            resolution_preset: prefs.default_resolution,
        };

        match ControllerSession::connect_with_backends_registered(
            session_id.clone(),
            self.controller_transport.clone(),
            selection,
            Arc::clone(&self.known_hosts),
            Arc::clone(&self.hooks.clock),
            ControllerConfig {
                display_name: prefs.display_name,
                os_kind: self.hooks.os_kind,
                max_texture_size,
                clipboard_enabled: prefs.clipboard_enabled,
                clipboard,
                clipboard_poll_interval: Duration::from_millis(200),
            },
            self.event_tx.clone(),
            Some(on_created),
            Some(initial_video_prefs),
        )
        .await
        {
            Ok(session) => Ok(session),
            Err(err) => {
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&session_id);
                Err(err)
            }
        }
    }

    pub fn get_controller_session(&self, session_id: &str) -> Option<Arc<ControllerSession>> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
    }

    pub fn list_controller_sessions(&self) -> Vec<String> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    pub async fn close_controller_session(
        &self,
        session_id: &str,
        reason: SessionCloseReason,
    ) -> Result<(), CoreError> {
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id)
            .ok_or_else(|| CoreError::SessionNotFound(session_id.to_string()))?;
        session.close(reason).await;
        Ok(())
    }

    pub async fn shutdown(&self) {
        if let Some(disc) = self
            .discovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            disc.shutdown();
        }

        let sessions: Vec<Arc<ControllerSession>> = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, s)| s).collect()
        };
        for s in sessions {
            s.close(SessionCloseReason::UserDisconnected).await;
        }

        if let Some(host) = self.host.lock().await.take() {
            host.shutdown().await;
        }
        self.controller_transport.close();
    }

    fn push_beacon_update(&self, beacon: DiscoveryBeacon) {
        if let Some(disc) = self
            .discovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            disc.update_beacon(beacon);
        }
    }
}

pub(crate) fn can_run_host(report: &PermissionReport) -> bool {
    report.screen_recording_granted && report.accessibility_granted && !report.wayland_host_blocked
}

pub(crate) fn build_allowed_roots(prefs: &AppPreferences) -> Result<AllowedRootsPolicy, CoreError> {
    if !prefs.receive_dir.exists() {
        std::fs::create_dir_all(&prefs.receive_dir)?;
    }
    let mut existing_roots: Vec<PathBuf> = prefs
        .allowed_roots
        .iter()
        .filter(|p| p.is_dir())
        .cloned()
        .collect();
    if existing_roots.is_empty() {
        existing_roots.push(prefs.receive_dir.clone());
    }
    Ok(AllowedRootsPolicy::new(
        existing_roots,
        prefs.receive_dir.clone(),
    )?)
}

pub(crate) fn start_active_discovery(
    beacon: DiscoveryBeacon,
    requested_port: u16,
) -> (Option<LanDiscoveryService>, u16) {
    match LanDiscoveryService::start(beacon.clone(), requested_port) {
        Ok(svc) => {
            let port = svc.local_addr().port();
            (Some(svc), port)
        }
        Err(err) => {
            warn!(%err, requested_port, "LAN discovery bind failed; trying ephemeral port");
            match LanDiscoveryService::start(beacon, 0) {
                Ok(svc) => {
                    let port = svc.local_addr().port();
                    (Some(svc), port)
                }
                Err(err2) => {
                    warn!(%err2, "LAN discovery unavailable; manual IP connect remains active");
                    (None, 0)
                }
            }
        }
    }
}

pub(crate) struct HostStartParams<'a> {
    pub os_kind: OsKind,
    pub bind_ip: IpAddr,
    pub shared_link_rate_limit_bps: Option<u64>,
    pub clock: &'a Arc<dyn Clock>,
    pub host_backend_factory: &'a HostBackendFactory,
}

pub(crate) async fn start_host_with_port_fallback(
    config_dir: &Path,
    identity: &DeviceIdentity,
    prefs: &AppPreferences,
    params: HostStartParams<'_>,
    accepting: bool,
    event_tx: &mpsc::Sender<CoreEvent>,
) -> Result<(HostService, u16, Option<PortFallbackNotice>), CoreError> {
    let requested_port = prefs.quic_port;
    let mut fallback_port: Option<u16> = None;
    let transport = match QuicTransport::bind(
        QuicTransportConfig {
            bind_addr: SocketAddr::new(params.bind_ip, requested_port),
            shared_link_rate_limit_bps: params.shared_link_rate_limit_bps,
        },
        identity,
    ) {
        Ok(t) => t,
        Err(err) if requested_port != 0 => {
            warn!(
                %err,
                requested_port,
                "requested QUIC UDP port is in use; falling back to ephemeral port"
            );
            let fallback = QuicTransport::bind(
                QuicTransportConfig {
                    bind_addr: SocketAddr::new(params.bind_ip, 0),
                    shared_link_rate_limit_bps: params.shared_link_rate_limit_bps,
                },
                identity,
            )?;
            fallback_port = Some(fallback.local_addr()?.port());
            fallback
        }
        Err(err) => return Err(err.into()),
    };

    let actual_port = transport.local_addr()?.port();
    let (capturer, cursor_capturer, injector, clipboard) = (params.host_backend_factory)()?;
    let trusted_store = TrustedPeerStore::load(config_dir.join("trusted_peers.json"))?;
    let allowed_roots = build_allowed_roots(prefs)?;

    let host = HostService::start_with_backends(
        HostServiceConfig {
            identity: identity.clone(),
            display_name: prefs.display_name.clone(),
            os_kind: params.os_kind,
            accepting_connections: accepting,
            initial_target_fps: prefs.target_fps,
            initial_quality: prefs.default_quality,
            initial_resolution: prefs.default_resolution,
            initial_clipboard_enabled: prefs.clipboard_enabled,
            hw_video_factory: None,
            hw_supported_codecs_override: None,
            hw_candidate_timeout: None,
        },
        HostBackends {
            transport,
            trusted_store,
            allowed_roots,
            capturer,
            cursor_capturer,
            injector,
            clipboard,
            clock: Arc::clone(params.clock),
        },
        event_tx.clone(),
    )
    .await?;

    let port_fallback = fallback_port.map(|actual| PortFallbackNotice {
        requested: requested_port,
        actual,
    });
    if let Some(ref notice) = port_fallback {
        emit_core_event(
            event_tx,
            CoreEvent::HostPortFallback {
                requested: notice.requested,
                actual: notice.actual,
            },
        );
    }

    Ok((host, actual_port, port_fallback))
}
