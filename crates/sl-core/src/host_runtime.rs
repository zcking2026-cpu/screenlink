use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sl_capture::{check_platform_permissions, open_os_permission_settings};
use sl_identity::{DeviceIdentity, TrustedPeerStore};
use sl_protocol::{
    DeviceId, DiscoveryBeacon, OsKind, PermissionReport, QualityMode, SessionCloseReason,
    PROTOCOL_VERSION,
};
use sl_transport::LanDiscoveryService;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::clock::{Clock, SystemClock};
use crate::events::{
    emit_core_event, CoreEvent, HostApprovalDecision, HostDaemonSnapshot, LocalDeviceInfo,
    PortFallbackNotice, RawDiscoveredPeer, TrustedPeerInfo, CORE_EVENT_CHANNEL_CAPACITY,
};
use crate::host::HostService;
use crate::preferences::{AppPreferences, PreferencesPatch};
use crate::runtime::{
    build_allowed_roots, can_run_host, default_host_backend_factory, start_active_discovery,
    start_host_with_port_fallback, HostBackendFactory, HostStartParams,
};
use crate::CoreError;

/// Dependency-injection hooks for [`HostDaemonRuntime::start_with_hooks`].
pub struct HostRuntimeHooks {
    pub os_kind: OsKind,
    pub bind_ip: IpAddr,
    pub enable_discovery: bool,
    pub shared_link_rate_limit_bps: Option<u64>,
    pub clock: Arc<dyn Clock>,
    pub permission_checker: Arc<dyn Fn() -> PermissionReport + Send + Sync>,
    pub host_backend_factory: HostBackendFactory,
}

impl HostRuntimeHooks {
    pub fn production() -> Self {
        Self {
            os_kind: OsKind::current(),
            bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            enable_discovery: true,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(check_platform_permissions),
            host_backend_factory: default_host_backend_factory(),
        }
    }

    fn as_host_start_params(&self) -> HostStartParams<'_> {
        HostStartParams {
            os_kind: self.os_kind,
            bind_ip: self.bind_ip,
            shared_link_rate_limit_bps: self.shared_link_rate_limit_bps,
            clock: &self.clock,
            host_backend_factory: &self.host_backend_factory,
        }
    }
}

struct HostDaemonState {
    prefs: AppPreferences,
    preferences_revision: u64,
    permission_report: PermissionReport,
    effective_quic_port: u16,
    effective_discovery_port: u16,
    accepting_connections: bool,
    host_active: bool,
    beacon: DiscoveryBeacon,
}

#[derive(Clone, Debug, Default)]
struct CachedHostNotices {
    port_fallback: Option<PortFallbackNotice>,
    last_elevation_notice: Option<String>,
}

/// Standalone persistent Host daemon runtime encapsulating [`HostService`], active LAN discovery,
/// platform permission gating, live preferences, and cached host notices for full-state snapshots.
pub struct HostDaemonRuntime {
    daemon_instance_id: u64,
    config_dir: PathBuf,
    identity: DeviceIdentity,
    discovery: Mutex<Option<LanDiscoveryService>>,
    host: tokio::sync::Mutex<Option<HostService>>,
    state: Mutex<HostDaemonState>,
    notices: Arc<Mutex<CachedHostNotices>>,
    hooks: HostRuntimeHooks,
    raw_event_tx: mpsc::Sender<CoreEvent>,
    event_forwarder: Mutex<Option<JoinHandle<()>>>,
}

impl HostDaemonRuntime {
    /// Start the production Host daemon runtime using native OS backends and permission checks.
    pub async fn start(
        config_dir: PathBuf,
        prefs: AppPreferences,
    ) -> Result<(Self, mpsc::Receiver<CoreEvent>), CoreError> {
        Self::start_with_hooks(config_dir, prefs, HostRuntimeHooks::production()).await
    }

    /// Start the Host daemon runtime with injectable hooks for headless E2E testing.
    pub async fn start_with_hooks(
        config_dir: PathBuf,
        prefs: AppPreferences,
        hooks: HostRuntimeHooks,
    ) -> Result<(Self, mpsc::Receiver<CoreEvent>), CoreError> {
        std::fs::create_dir_all(&config_dir)?;
        let identity = DeviceIdentity::load_or_generate(&config_dir)?;

        let (raw_event_tx, mut raw_event_rx) = mpsc::channel(CORE_EVENT_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(CORE_EVENT_CHANNEL_CAPACITY);

        let perm_report = (hooks.permission_checker)();
        let can_host = can_run_host(&perm_report);

        let (host_opt, effective_quic_port, port_fallback) = if can_host {
            match start_host_with_port_fallback(
                &config_dir,
                &identity,
                &prefs,
                hooks.as_host_start_params(),
                prefs.accepting_connections,
                &raw_event_tx,
            )
            .await
            {
                Ok((svc, actual_port, fallback)) => (Some(svc), actual_port, fallback),
                Err(err) => {
                    warn!(%err, "failed to start native HostService; continuing with Host inactive");
                    (None, 0, None)
                }
            }
        } else {
            info!(
                ?perm_report,
                "HostService gated by platform permissions; daemon running without active HostService"
            );
            (None, 0, None)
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

        let notices = Arc::new(Mutex::new(CachedHostNotices {
            port_fallback,
            last_elevation_notice: None,
        }));

        let notices_for_task = Arc::clone(&notices);
        let event_forwarder = tokio::spawn(async move {
            while let Some(ev) = raw_event_rx.recv().await {
                match &ev {
                    CoreEvent::HostPortFallback { requested, actual } => {
                        let mut guard = notices_for_task
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        guard.port_fallback = Some(PortFallbackNotice {
                            requested: *requested,
                            actual: *actual,
                        });
                    }
                    CoreEvent::InputElevationRequired { message } => {
                        let mut guard = notices_for_task
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        guard.last_elevation_notice = Some(message.clone());
                    }
                    _ => {}
                }
                emit_core_event(&event_tx, ev);
            }
        });

        let daemon_instance_id = rand::random::<u64>().max(1);
        let runtime = Self {
            daemon_instance_id,
            config_dir,
            identity,
            discovery: Mutex::new(discovery_opt),
            host: tokio::sync::Mutex::new(host_opt),
            state: Mutex::new(HostDaemonState {
                prefs,
                preferences_revision: 1,
                permission_report: perm_report,
                effective_quic_port,
                effective_discovery_port,
                accepting_connections,
                host_active,
                beacon,
            }),
            notices,
            hooks,
            raw_event_tx,
            event_forwarder: Mutex::new(Some(event_forwarder)),
        };

        Ok((runtime, event_rx))
    }

    pub fn daemon_instance_id(&self) -> u64 {
        self.daemon_instance_id
    }

    pub fn local_device_info(&self) -> LocalDeviceInfo {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.build_local_device_info(&st)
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
            let (svc, actual_port, port_fallback) = start_host_with_port_fallback(
                &self.config_dir,
                &self.identity,
                &prefs,
                self.hooks.as_host_start_params(),
                prefs.accepting_connections,
                &self.raw_event_tx,
            )
            .await?;
            *host_guard = Some(svc);

            {
                let mut notices = self.notices.lock().unwrap_or_else(|e| e.into_inner());
                notices.port_fallback = port_fallback;
            }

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
            &self.raw_event_tx,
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

    pub fn list_raw_discovered_peers(&self) -> Vec<RawDiscoveredPeer> {
        let local_prefix = self.identity.device_id.prefix8();
        let guard = self.discovery.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .map(|d| d.peers())
            .unwrap_or_default()
            .into_iter()
            .filter(|peer| peer.beacon.device_id_prefix != local_prefix)
            .map(RawDiscoveredPeer::from)
            .collect()
    }

    pub async fn list_trusted_peers(&self) -> Vec<TrustedPeerInfo> {
        let host_guard = self.host.lock().await;
        if let Some(host) = host_guard.as_ref() {
            return host.list_trusted_peers().await;
        }
        drop(host_guard);

        self.load_trusted_peers_from_disk()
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
            emit_core_event(&self.raw_event_tx, CoreEvent::TrustedPeersChanged(list));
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

    #[doc(hidden)]
    pub async fn debug_active_session_quality(&self) -> Option<QualityMode> {
        let host_guard = self.host.lock().await;
        if let Some(host) = host_guard.as_ref() {
            host.debug_active_session_quality().await
        } else {
            None
        }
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
            st.preferences_revision = st.preferences_revision.saturating_add(1);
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
    ) -> Result<(AppPreferences, u64, u64), CoreError> {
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

        let (beacon, revision) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let next_accepting = st.host_active && prefs.accepting_connections;
            st.beacon.display_name = prefs.display_name.clone();
            st.beacon.accepting_connections = next_accepting;
            st.accepting_connections = next_accepting;
            st.prefs = prefs.clone();
            st.preferences_revision = st.preferences_revision.saturating_add(1);
            (st.beacon.clone(), st.preferences_revision)
        };
        self.push_beacon_update(beacon);
        Ok((prefs, self.daemon_instance_id, revision))
    }

    pub async fn update_preferences_versioned(
        &self,
        prefs: AppPreferences,
    ) -> Result<(AppPreferences, u64, u64), CoreError> {
        let host_guard = self.host.lock().await;
        self.apply_preferences_under_host_guard(&host_guard, prefs)
            .await
    }

    pub async fn update_preferences(&self, prefs: AppPreferences) -> Result<(), CoreError> {
        self.update_preferences_versioned(prefs).await.map(|_| ())
    }

    pub async fn patch_preferences_versioned(
        &self,
        patch: PreferencesPatch,
    ) -> Result<(AppPreferences, u64, u64), CoreError> {
        let host_guard = self.host.lock().await;
        let mut prefs = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.prefs.clone()
        };
        prefs.apply_patch(patch);
        self.apply_preferences_under_host_guard(&host_guard, prefs)
            .await
    }

    pub async fn patch_preferences(
        &self,
        patch: PreferencesPatch,
    ) -> Result<AppPreferences, CoreError> {
        self.patch_preferences_versioned(patch)
            .await
            .map(|(prefs, _, _)| prefs)
    }

    /// Return a complete point-in-time snapshot of the Host daemon state for late-attaching
    /// IPC / GUI clients.
    pub async fn snapshot(&self) -> HostDaemonSnapshot {
        let host_guard = self.host.lock().await;
        let (active_incoming, pending_approvals, trusted_peers) =
            if let Some(host) = host_guard.as_ref() {
                host.snapshot_state().await
            } else {
                (None, Vec::new(), self.load_trusted_peers_from_disk())
            };

        let (local_info, permissions, preferences, preferences_revision) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                self.build_local_device_info(&st),
                st.permission_report.clone(),
                st.prefs.clone(),
                st.preferences_revision,
            )
        };
        let notices = self
            .notices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        drop(host_guard);

        HostDaemonSnapshot {
            daemon_instance_id: self.daemon_instance_id,
            preferences_revision,
            local_info,
            permissions,
            preferences,
            port_fallback: notices.port_fallback,
            last_elevation_notice: notices.last_elevation_notice,
            active_incoming,
            pending_approvals,
            trusted_peers,
        }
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

        if let Some(host) = self.host.lock().await.take() {
            host.shutdown().await;
        }

        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.host_active = false;
            st.accepting_connections = false;
            st.effective_quic_port = 0;
            st.effective_discovery_port = 0;
            st.beacon.quic_port = 0;
            st.beacon.accepting_connections = false;
        }

        for _ in 0..8 {
            if self.raw_event_tx.capacity() == self.raw_event_tx.max_capacity() {
                break;
            }
            tokio::task::yield_now().await;
        }
        let forwarder = self
            .event_forwarder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = forwarder {
            handle.abort();
            let _ = handle.await;
        }
    }

    fn build_local_device_info(&self, st: &HostDaemonState) -> LocalDeviceInfo {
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

    fn load_trusted_peers_from_disk(&self) -> Vec<TrustedPeerInfo> {
        TrustedPeerStore::load(self.config_dir.join("trusted_peers.json"))
            .map(|store| store.list().into_iter().map(TrustedPeerInfo::from).collect())
            .unwrap_or_default()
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

impl Drop for HostDaemonRuntime {
    fn drop(&mut self) {
        if let Some(handle) = self
            .event_forwarder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sl_capture::{MockCapturer, MockCursorCapturer};
    use sl_clipboard::MockClipboard;
    use sl_input::MockInjector;
    use sl_protocol::DisplayInfo;
    use tempfile::tempdir;

    fn test_hooks() -> HostRuntimeHooks {
        HostRuntimeHooks {
            os_kind: OsKind::Windows,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(|| PermissionReport {
                screen_recording_granted: true,
                accessibility_granted: true,
                wayland_host_blocked: false,
                guidance: None,
            }),
            host_backend_factory: Arc::new(|| {
                Ok((
                    Box::new(MockCapturer::new(vec![DisplayInfo {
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
                    }])),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(MockClipboard::new()),
                ))
            }),
        }
    }

    #[tokio::test]
    async fn post_write_actor_error_rolls_back_preferences_on_disk_and_in_memory() {
        let dir = tempdir().expect("tempdir");
        let prefs_path = dir.path().join("preferences.json");

        let mut initial_prefs = AppPreferences::for_test(dir.path());
        initial_prefs.display_name = "Rollback-Host".to_string();
        initial_prefs.accepting_connections = false;
        initial_prefs
            .save(&prefs_path)
            .expect("save initial preferences");

        let (host_daemon, _ev_rx) = HostDaemonRuntime::start_with_hooks(
            dir.path().to_path_buf(),
            initial_prefs.clone(),
            test_hooks(),
        )
        .await
        .expect("start host daemon");
        assert!(!host_daemon.get_preferences().accepting_connections);
        assert!(!host_daemon.local_device_info().accepting_connections);

        // Shut down the inner HostService actor WITHOUT clearing `self.host` so subsequent
        // live actor calls deterministically fail AFTER `preferences.json` has been written.
        {
            let guard = host_daemon.host.lock().await;
            guard
                .as_ref()
                .expect("active HostService")
                .shutdown()
                .await;
        }

        // 1) `set_accepting_connections(true)` writes to disk, hits the stopped actor, and
        // must roll back `preferences.json` while keeping in-memory state unchanged.
        let err = host_daemon.set_accepting_connections(true).await;
        assert!(
            matches!(err, Err(CoreError::HostUnavailable(_))),
            "expected HostUnavailable from stopped actor, got {err:?}"
        );
        assert!(!host_daemon.get_preferences().accepting_connections);
        assert!(!host_daemon.local_device_info().accepting_connections);
        assert!(!host_daemon.discovery_beacon_snapshot().accepting_connections);
        let disk_after_set =
            AppPreferences::load_or_default(&prefs_path).expect("reload prefs after set_accepting");
        assert!(!disk_after_set.accepting_connections);
        assert_eq!(disk_after_set.display_name, "Rollback-Host");

        // 2) `update_preferences(...)` flipping `accepting_connections` and `display_name`
        // hits the stopped actor after writing and must restore both fields on disk.
        let mut flipped = host_daemon.get_preferences();
        flipped.accepting_connections = true;
        flipped.display_name = "Should-Rollback-Both".to_string();
        let err = host_daemon.update_preferences(flipped).await;
        assert!(
            matches!(err, Err(CoreError::HostUnavailable(_))),
            "expected HostUnavailable from stopped actor, got {err:?}"
        );
        assert!(!host_daemon.get_preferences().accepting_connections);
        assert_eq!(host_daemon.get_preferences().display_name, "Rollback-Host");
        let disk_after_update =
            AppPreferences::load_or_default(&prefs_path).expect("reload prefs after update");
        assert!(!disk_after_update.accepting_connections);
        assert_eq!(disk_after_update.display_name, "Rollback-Host");

        // 3) `update_preferences(...)` with live host delta only (`display_name` changed,
        // `accepting_connections` unchanged) exercises the `update_live_settings` rollback branch.
        let mut renamed = host_daemon.get_preferences();
        renamed.display_name = "Should-Rollback-Name".to_string();
        let err = host_daemon.update_preferences(renamed).await;
        assert!(
            matches!(err, Err(CoreError::HostUnavailable(_))),
            "expected HostUnavailable from stopped actor, got {err:?}"
        );
        assert_eq!(host_daemon.get_preferences().display_name, "Rollback-Host");
        let disk_after_rename =
            AppPreferences::load_or_default(&prefs_path).expect("reload prefs after rename");
        assert!(!disk_after_rename.accepting_connections);
        assert_eq!(disk_after_rename.display_name, "Rollback-Host");

        host_daemon.shutdown().await;
    }
}
