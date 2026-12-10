use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sl_clipboard::ClipboardBackend;
use sl_identity::{DeviceIdentity, DiscoveryPinResolution, HostSelection, KnownHostStore};
use sl_protocol::{DeviceId, OsKind, SessionCloseReason};
use sl_transport::{LanDiscoveryService, QuicTransport, QuicTransportConfig};
use tokio::sync::mpsc;
use tracing::warn;

use crate::clock::{Clock, SystemClock};
use crate::controller::{ControllerConfig, ControllerInitialVideoPrefs, ControllerSession};
use crate::events::{
    CoreEvent, DiscoveredPeerInfo, LocalDeviceInfo, RawDiscoveredPeer, CORE_EVENT_CHANNEL_CAPACITY,
};
use crate::preferences::AppPreferences;
use crate::runtime::default_controller_clipboard_factory;
use crate::CoreError;

/// Dependency-injection hooks for [`ControllerRuntime::start_with_hooks`].
pub struct ControllerRuntimeHooks {
    pub os_kind: OsKind,
    pub bind_ip: IpAddr,
    pub shared_link_rate_limit_bps: Option<u64>,
    pub clock: Arc<dyn Clock>,
    pub controller_clipboard_factory: Arc<dyn Fn() -> Box<dyn ClipboardBackend> + Send + Sync>,
}

impl ControllerRuntimeHooks {
    pub fn production() -> Self {
        Self {
            os_kind: OsKind::current(),
            bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            controller_clipboard_factory: default_controller_clipboard_factory(),
        }
    }
}

/// Pure Controller runtime encapsulating outbound [`ControllerSession`]s, `known_hosts.json`,
/// shared local machine identity, and on-demand passive LAN discovery fallback.
pub struct ControllerRuntime {
    config_dir: PathBuf,
    identity: DeviceIdentity,
    controller_transport: QuicTransport,
    known_hosts: Arc<Mutex<KnownHostStore>>,
    passive_discovery: Mutex<Option<LanDiscoveryService>>,
    sessions: Arc<Mutex<HashMap<String, Arc<ControllerSession>>>>,
    prefs: Mutex<AppPreferences>,
    hooks: ControllerRuntimeHooks,
    event_tx: mpsc::Sender<CoreEvent>,
    runtime_handle: tokio::runtime::Handle,
}

impl ControllerRuntime {
    /// Start the production Controller runtime using native OS clipboard backends.
    pub async fn start(
        config_dir: PathBuf,
        prefs: AppPreferences,
    ) -> Result<(Self, mpsc::Receiver<CoreEvent>), CoreError> {
        Self::start_with_hooks(config_dir, prefs, ControllerRuntimeHooks::production()).await
    }

    /// Start the Controller runtime with injectable hooks for deterministic headless E2E testing.
    pub async fn start_with_hooks(
        config_dir: PathBuf,
        prefs: AppPreferences,
        hooks: ControllerRuntimeHooks,
    ) -> Result<(Self, mpsc::Receiver<CoreEvent>), CoreError> {
        std::fs::create_dir_all(&config_dir)?;
        let identity = DeviceIdentity::load_or_generate(&config_dir)?;
        let known_hosts = Arc::new(Mutex::new(KnownHostStore::load(
            config_dir.join("known_hosts.json"),
        )?));

        let controller_transport = QuicTransport::bind(
            QuicTransportConfig {
                bind_addr: SocketAddr::new(hooks.bind_ip, 0),
                shared_link_rate_limit_bps: hooks.shared_link_rate_limit_bps,
            },
            &identity,
        )?;

        let (event_tx, event_rx) = mpsc::channel(CORE_EVENT_CHANNEL_CAPACITY);
        let runtime_handle = tokio::runtime::Handle::current();

        let runtime = Self {
            config_dir,
            identity,
            controller_transport,
            known_hosts,
            passive_discovery: Mutex::new(None),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            prefs: Mutex::new(prefs),
            hooks,
            event_tx,
            runtime_handle,
        };

        Ok((runtime, event_rx))
    }

    /// Offline-safe machine identity snapshot (`quic_port: 0`, `host_active: false`,
    /// `accepting_connections: false`; `discovery_port` reflects passive discovery if active).
    pub fn local_device_info(&self) -> LocalDeviceInfo {
        let display_name = self
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .display_name
            .clone();
        let discovery_port = self
            .passive_discovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|d| d.local_addr().port())
            .unwrap_or(0);
        LocalDeviceInfo {
            device_id: self.identity.device_id.clone(),
            short_code: self.identity.device_id.short_code(),
            display_name,
            os_kind: self.hooks.os_kind,
            quic_port: 0,
            discovery_port,
            accepting_connections: false,
            host_active: false,
        }
    }

    /// Enable or disable passive UDP LAN discovery (never emits discovery beacons).
    pub fn set_passive_discovery_enabled(&self, enabled: bool) {
        if enabled {
            let requested_port = self.get_preferences().discovery_port;
            let mut guard = self
                .passive_discovery
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                let _enter = self.runtime_handle.enter();
                *guard = start_passive_with_fallback(
                    self.identity.device_id.prefix8(),
                    requested_port,
                );
            }
        } else {
            let old = self
                .passive_discovery
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(svc) = old {
                svc.shutdown();
            }
        }
    }

    pub fn is_passive_discovery_enabled(&self) -> bool {
        self.passive_discovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    pub fn list_passive_discovered_peers(&self) -> Vec<RawDiscoveredPeer> {
        let local_prefix = self.identity.device_id.prefix8();
        let guard = self
            .passive_discovery
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .map(|d| d.peers())
            .unwrap_or_default()
            .into_iter()
            .filter(|peer| peer.beacon.device_id_prefix != local_prefix)
            .map(RawDiscoveredPeer::from)
            .collect()
    }

    /// Enrich raw LAN-discovered peers (from `hostd` IPC or passive discovery) with `known_hosts`
    /// and `trusted_ids`, strictly filtering out any peer matching this machine's local prefix.
    pub fn enrich_discovered_peers(
        &self,
        raw_peers: Vec<RawDiscoveredPeer>,
        trusted_ids: &HashSet<DeviceId>,
    ) -> Vec<DiscoveredPeerInfo> {
        let local_prefix = self.identity.device_id.prefix8();
        let known_guard = self.known_hosts.lock().unwrap_or_else(|e| e.into_inner());

        raw_peers
            .into_iter()
            .filter(|peer| peer.device_id_prefix != local_prefix)
            .map(|peer| {
                let resolved =
                    known_guard.resolve_discovery_pin(peer.device_id_prefix, &peer.addr);
                let (known_device_id, is_known_host) = match resolved {
                    DiscoveryPinResolution::UniqueKnown(rec) => (Some(rec.host_device_id), true),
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
                    device_id_prefix_hex: hex::encode(peer.device_id_prefix),
                    device_id_prefix: peer.device_id_prefix,
                    display_name: peer.display_name,
                    os_kind: peer.os_kind,
                    addr: peer.addr,
                    quic_port: peer.quic_port,
                    accepting_connections: peer.accepting_connections,
                    last_seen_unix_ms: peer.last_seen_unix_ms,
                    known_device_id,
                    is_known_host,
                    is_trusted,
                }
            })
            .collect()
    }

    pub fn get_preferences(&self) -> AppPreferences {
        self.prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Update cached controller preferences, optionally persisting `preferences.json` to disk
    /// (used when `hostd` is offline). Restarts passive discovery if `discovery_port` changed
    /// while passive discovery is currently enabled.
    pub fn update_local_preferences(
        &self,
        mut prefs: AppPreferences,
        persist_to_disk: bool,
    ) -> Result<(), CoreError> {
        prefs.default_scale_mode =
            crate::preferences::normalize_scale_mode(&prefs.default_scale_mode).to_string();
        if persist_to_disk {
            prefs.save(&self.config_dir.join("preferences.json"))?;
        }

        let prev_discovery_port = {
            let mut guard = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
            let prev = guard.discovery_port;
            *guard = prefs.clone();
            prev
        };

        if prev_discovery_port != prefs.discovery_port {
            let mut disc_guard = self
                .passive_discovery
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(old) = disc_guard.take() {
                old.shutdown();
                drop(old);
                let _enter = self.runtime_handle.enter();
                *disc_guard = start_passive_with_fallback(
                    self.identity.device_id.prefix8(),
                    prefs.discovery_port,
                );
            }
        }

        Ok(())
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
            .passive_discovery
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

        self.controller_transport.close();
    }
}

fn start_passive_with_fallback(
    local_prefix: [u8; 8],
    requested_port: u16,
) -> Option<LanDiscoveryService> {
    match LanDiscoveryService::start_passive(local_prefix, requested_port) {
        Ok(svc) => Some(svc),
        Err(err) if requested_port != 0 => {
            warn!(
                %err,
                requested_port,
                "passive LAN discovery bind failed; trying ephemeral port"
            );
            match LanDiscoveryService::start_passive(local_prefix, 0) {
                Ok(svc) => Some(svc),
                Err(err2) => {
                    warn!(%err2, "passive LAN discovery unavailable; manual IP connect remains active");
                    None
                }
            }
        }
        Err(err) => {
            warn!(%err, "passive LAN discovery unavailable; manual IP connect remains active");
            None
        }
    }
}
