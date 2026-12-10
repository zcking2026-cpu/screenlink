use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sl_capture::{MockCapturer, MockCursorCapturer};
use sl_clipboard::MockClipboard;
use sl_core::{
    ActiveIncomingSessionInfo, AppPreferences, ControllerRuntime, ControllerRuntimeHooks,
    ControllerSessionState, CoreError, CoreEvent, CoreRuntime, CoreRuntimeHooks,
    HostApprovalDecision, HostApprovalRequest, HostBackends, HostConfirmAction, HostDaemonRuntime,
    HostRuntimeHooks, HostService, HostServiceConfig, ManualClock, PortFallbackNotice,
    PreferencesPatch, RawDiscoveredPeer, SystemClock, TrustedPeerInfo, PENDING_EXPIRY_MS,
};
use sl_identity::{DeviceIdentity, TrustedPeerStore};
use sl_input::MockInjector;
use sl_protocol::{
    DisplayInfo, OsKind, PermissionReport, PhysicalKeyCode, QualityMode, RejectReason,
    ResolutionPreset, SessionCloseReason, TargetFps,
};
use sl_transfer::AllowedRootsPolicy;
use sl_transport::{QuicTransport, QuicTransportConfig};
use tempfile::tempdir;
use tokio::sync::mpsc;

fn default_displays() -> Vec<DisplayInfo> {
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

async fn recv_event_matching<F, T>(
    rx: &mut mpsc::Receiver<CoreEvent>,
    timeout: Duration,
    mut pred: F,
) -> Option<T>
where
    F: FnMut(&CoreEvent) -> Option<T>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        match tokio::time::timeout(deadline - now, rx.recv()).await {
            Ok(Some(ev)) => {
                if let Some(found) = pred(&ev) {
                    return Some(found);
                }
            }
            _ => return None,
        }
    }
}

#[tokio::test]
async fn host_service_pending_approvals_recomputes_remaining_expiry_and_emits_resolved() {
    let host_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();

    let clock = Arc::new(ManualClock::new(1_700_000_000));
    let mut host_prefs = AppPreferences::for_test(host_dir.path());
    host_prefs.display_name = "Split-Host".into();

    let (host_daemon, mut host_ev_rx) = HostDaemonRuntime::start_with_hooks(
        host_dir.path().to_path_buf(),
        host_prefs,
        HostRuntimeHooks {
            os_kind: OsKind::Windows,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::clone(&clock) as Arc<dyn sl_core::Clock>,
            permission_checker: Arc::new(granted_permissions),
            host_backend_factory: Arc::new(|| {
                Ok((
                    Box::new(MockCapturer::new(default_displays())),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(MockClipboard::new()),
                ))
            }),
        },
    )
    .await
    .expect("start HostDaemonRuntime");

    let mut ctrl_prefs = AppPreferences::for_test(ctrl_dir.path());
    ctrl_prefs.display_name = "Split-Controller".into();

    let (controller, _ctrl_ev_rx) = ControllerRuntime::start_with_hooks(
        ctrl_dir.path().to_path_buf(),
        ctrl_prefs,
        ControllerRuntimeHooks {
            os_kind: OsKind::MacOS,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            shared_link_rate_limit_bps: None,
            clock: Arc::clone(&clock) as Arc<dyn sl_core::Clock>,
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start ControllerRuntime");

    let host_port = host_daemon.local_device_info().quic_port;
    assert_ne!(host_port, 0);
    let controller_device_id = controller.local_device_info().device_id;

    let session = controller
        .connect_manual(format!("127.0.0.1:{host_port}"), 4096)
        .await
        .expect("controller connect_manual");
    assert_eq!(
        session.state(),
        ControllerSessionState::PendingHostIdentityConfirmation
    );

    let confirm_task = tokio::spawn({
        let session = Arc::clone(&session);
        async move {
            session
                .confirm_host_identity(HostConfirmAction::ConfirmFirstUse)
                .await
        }
    });

    let req = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("HostDaemonRuntime should emit HostApprovalRequested");
    assert_eq!(req.expires_in_secs, 60);
    assert_eq!(req.device_id, controller_device_id);

    // Advance ManualClock by 17 seconds and verify snapshot recomputes expires_in_secs == 43.
    clock.advance_ms(17_000);
    let snap_pending = host_daemon.snapshot().await;
    assert_eq!(snap_pending.pending_approvals.len(), 1);
    assert_eq!(snap_pending.pending_approvals[0].request_id, req.request_id);
    assert_eq!(snap_pending.pending_approvals[0].expires_in_secs, 43);
    assert!(snap_pending.active_incoming.is_none());

    host_daemon
        .submit_host_approval(req.request_id, HostApprovalDecision::AllowAndTrust)
        .await
        .expect("submit AllowAndTrust");

    let resolved_id = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::HostApprovalResolved { request_id } => Some(*request_id),
        _ => None,
    })
    .await
    .expect("HostDaemonRuntime should emit HostApprovalResolved");
    assert_eq!(resolved_id, req.request_id);

    confirm_task
        .await
        .expect("confirm task join")
        .expect("confirm_host_identity should succeed");
    assert_eq!(session.state(), ControllerSessionState::Active);

    let snap_active = host_daemon.snapshot().await;
    assert!(snap_active.pending_approvals.is_empty());
    let active = snap_active
        .active_incoming
        .expect("snapshot should expose active incoming session");
    assert_eq!(active.device_id, controller_device_id);
    assert_eq!(active.display_name, "Split-Controller");
    assert_eq!(active.os_kind, OsKind::MacOS);
    assert_eq!(active.remote_ip, "127.0.0.1");
    assert!(active.trusted);
    assert!(
        snap_active
            .trusted_peers
            .iter()
            .any(|p| p.device_id == controller_device_id),
        "trusted_peers should include controller after AllowAndTrust"
    );

    // Verify controller.enrich_discovered_peers enriches known & trusted remote host cleanly.
    let host_info = host_daemon.local_device_info();
    let mut trusted_set = HashSet::new();
    trusted_set.insert(host_info.device_id.clone());
    let enriched = controller.enrich_discovered_peers(
        vec![RawDiscoveredPeer {
            device_id_prefix: host_info.device_id.prefix8(),
            display_name: host_info.display_name.clone(),
            os_kind: host_info.os_kind,
            addr: format!("127.0.0.1:{host_port}"),
            quic_port: host_port,
            accepting_connections: true,
            last_seen_unix_ms: 1_700_000_017_000,
        }],
        &trusted_set,
    );
    assert_eq!(enriched.len(), 1);
    assert_eq!(enriched[0].known_device_id, Some(host_info.device_id));
    assert!(enriched[0].is_known_host);
    assert!(enriched[0].is_trusted);
    assert_eq!(
        enriched[0].device_id_prefix_hex,
        hex::encode(enriched[0].device_id_prefix)
    );

    controller.shutdown().await;
    host_daemon.shutdown().await;
}

#[tokio::test]
async fn split_controller_rejects_self_connection_with_shared_identity() {
    let shared_dir = tempdir().unwrap();

    let (host_daemon, _host_ev_rx) = HostDaemonRuntime::start_with_hooks(
        shared_dir.path().to_path_buf(),
        AppPreferences::for_test(shared_dir.path()),
        HostRuntimeHooks {
            os_kind: OsKind::Windows,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(granted_permissions),
            host_backend_factory: Arc::new(|| {
                Ok((
                    Box::new(MockCapturer::new(default_displays())),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(MockClipboard::new()),
                ))
            }),
        },
    )
    .await
    .expect("start HostDaemonRuntime");

    let (controller, _ctrl_ev_rx) = ControllerRuntime::start_with_hooks(
        shared_dir.path().to_path_buf(),
        AppPreferences::for_test(shared_dir.path()),
        ControllerRuntimeHooks {
            os_kind: OsKind::Windows,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start ControllerRuntime on same config_dir");

    let host_info = host_daemon.local_device_info();
    let ctrl_info = controller.local_device_info();
    assert_eq!(host_info.device_id, ctrl_info.device_id);
    assert_eq!(ctrl_info.quic_port, 0);
    assert_eq!(ctrl_info.discovery_port, 0);
    assert!(!ctrl_info.accepting_connections);
    assert!(!ctrl_info.host_active);

    let local_prefix = host_info.device_id.prefix8();
    let mut remote_prefix = local_prefix;
    remote_prefix[0] ^= 0xFF;

    let enriched = controller.enrich_discovered_peers(
        vec![
            RawDiscoveredPeer {
                device_id_prefix: local_prefix,
                display_name: "Local-Self".into(),
                os_kind: OsKind::Windows,
                addr: format!("127.0.0.1:{}", host_info.quic_port),
                quic_port: host_info.quic_port,
                accepting_connections: true,
                last_seen_unix_ms: 1_700_000_000_000,
            },
            RawDiscoveredPeer {
                device_id_prefix: remote_prefix,
                display_name: "Remote-Host".into(),
                os_kind: OsKind::MacOS,
                addr: "192.168.1.50:27890".into(),
                quic_port: 27890,
                accepting_connections: true,
                last_seen_unix_ms: 1_700_000_000_500,
            },
        ],
        &HashSet::new(),
    );

    assert_eq!(enriched.len(), 1);
    assert_eq!(enriched[0].device_id_prefix, remote_prefix);
    assert_eq!(enriched[0].display_name, "Remote-Host");

    let self_err = controller
        .connect_manual(format!("127.0.0.1:{}", host_info.quic_port), 4096)
        .await
        .err()
        .expect("self connection must be rejected");
    assert!(
        matches!(self_err, CoreError::SelfConnectionNotAllowed),
        "expected SelfConnectionNotAllowed, got {self_err:?}"
    );

    controller.shutdown().await;
    host_daemon.shutdown().await;
}

#[tokio::test]
async fn controller_passive_discovery_toggle_does_not_affect_active_sessions() {
    let host_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();

    let (host_daemon, mut host_ev_rx) = HostDaemonRuntime::start_with_hooks(
        host_dir.path().to_path_buf(),
        AppPreferences::for_test(host_dir.path()),
        HostRuntimeHooks {
            os_kind: OsKind::Windows,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(granted_permissions),
            host_backend_factory: Arc::new(|| {
                Ok((
                    Box::new(MockCapturer::new(default_displays())),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(MockClipboard::new()),
                ))
            }),
        },
    )
    .await
    .expect("start HostDaemonRuntime");

    let (controller, _ctrl_ev_rx) = ControllerRuntime::start_with_hooks(
        ctrl_dir.path().to_path_buf(),
        AppPreferences::for_test(ctrl_dir.path()),
        ControllerRuntimeHooks {
            os_kind: OsKind::MacOS,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start ControllerRuntime");

    let host_port = host_daemon.local_device_info().quic_port;
    let session = controller
        .connect_manual(format!("127.0.0.1:{host_port}"), 4096)
        .await
        .expect("connect_manual");

    let confirm_task = tokio::spawn({
        let session = Arc::clone(&session);
        async move {
            session
                .confirm_host_identity(HostConfirmAction::ConfirmFirstUse)
                .await
        }
    });

    let req = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("HostApprovalRequested");
    host_daemon
        .submit_host_approval(req.request_id, HostApprovalDecision::AllowOnce)
        .await
        .unwrap();
    confirm_task.await.unwrap().unwrap();
    assert_eq!(session.state(), ControllerSessionState::Active);

    assert!(!controller.is_passive_discovery_enabled());
    assert_eq!(controller.local_device_info().discovery_port, 0);

    controller.set_passive_discovery_enabled(true);
    assert!(controller.is_passive_discovery_enabled());
    let enabled_port = controller.local_device_info().discovery_port;
    assert_ne!(enabled_port, 0);
    assert_eq!(session.state(), ControllerSessionState::Active);

    // update_local_preferences(persist_to_disk = false) updates memory without creating preferences.json.
    let prefs_path = ctrl_dir.path().join("preferences.json");
    let mut updated_prefs = controller.get_preferences();
    updated_prefs.display_name = "InMemory-Only".into();
    controller
        .update_local_preferences(updated_prefs.clone(), false)
        .expect("in-memory update_local_preferences");
    assert_eq!(controller.get_preferences().display_name, "InMemory-Only");
    assert!(
        !prefs_path.exists(),
        "persist_to_disk=false must not write preferences.json"
    );

    // update_local_preferences(persist_to_disk = true) writes preferences.json and restarts
    // passive discovery when discovery_port changes while enabled.
    let probe_udp = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)).unwrap();
    let new_discovery_port = probe_udp.local_addr().unwrap().port();
    drop(probe_udp);

    updated_prefs.display_name = "Persisted-Offline".into();
    updated_prefs.discovery_port = new_discovery_port;
    controller
        .update_local_preferences(updated_prefs, true)
        .expect("persisted update_local_preferences");
    assert!(prefs_path.exists());
    assert_eq!(
        AppPreferences::load_or_default(&prefs_path)
            .unwrap()
            .display_name,
        "Persisted-Offline"
    );
    assert!(controller.is_passive_discovery_enabled());
    assert_ne!(controller.local_device_info().discovery_port, 0);
    assert_eq!(session.state(), ControllerSessionState::Active);

    controller.set_passive_discovery_enabled(false);
    assert!(!controller.is_passive_discovery_enabled());
    assert_eq!(controller.local_device_info().discovery_port, 0);
    assert_eq!(session.state(), ControllerSessionState::Active);
    assert!(controller.list_passive_discovered_peers().is_empty());

    controller
        .close_controller_session(session.session_id(), SessionCloseReason::UserDisconnected)
        .await
        .expect("close active controller session");
    assert!(controller.list_controller_sessions().is_empty());

    controller.shutdown().await;
    host_daemon.shutdown().await;
}

#[tokio::test]
async fn host_daemon_snapshot_captures_notices_reject_resolved_hotstart_and_revoke() {
    // 1) Port fallback notice is immediately available in snapshot() before draining event_rx.
    let occupied_udp =
        UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let occupied_port = occupied_udp.local_addr().unwrap().port();

    let host_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();

    let mut host_prefs = AppPreferences::for_test(host_dir.path());
    host_prefs.display_name = "Fallback-Host".into();
    host_prefs.quic_port = occupied_port;

    let injector = Arc::new(Mutex::new(MockInjector::new()));
    let inj_for_factory = Arc::clone(&injector);

    let (host_daemon, mut host_ev_rx) = HostDaemonRuntime::start_with_hooks(
        host_dir.path().to_path_buf(),
        host_prefs,
        HostRuntimeHooks {
            os_kind: OsKind::Windows,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(granted_permissions),
            host_backend_factory: Arc::new(move || {
                Ok((
                    Box::new(MockCapturer::new(default_displays())),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(Arc::clone(&inj_for_factory)),
                    Box::new(MockClipboard::new()),
                ))
            }),
        },
    )
    .await
    .expect("start HostDaemonRuntime with port collision");

    let actual_port = host_daemon.local_device_info().quic_port;
    assert_ne!(actual_port, 0);
    assert_ne!(actual_port, occupied_port);
    let initial_snap = host_daemon.snapshot().await;
    assert_eq!(
        initial_snap.port_fallback,
        Some(PortFallbackNotice {
            requested: occupied_port,
            actual: actual_port,
        })
    );
    assert!(initial_snap.last_elevation_notice.is_none());

    // 2) Reject emits HostApprovalResolved { request_id } and clears pending_approvals.
    let (controller, _ctrl_ev_rx) = ControllerRuntime::start_with_hooks(
        ctrl_dir.path().to_path_buf(),
        AppPreferences::for_test(ctrl_dir.path()),
        ControllerRuntimeHooks {
            os_kind: OsKind::Linux,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start ControllerRuntime");

    let session_reject = controller
        .connect_manual(format!("127.0.0.1:{actual_port}"), 4096)
        .await
        .expect("connect for reject");
    let reject_confirm = tokio::spawn({
        let s = Arc::clone(&session_reject);
        async move { s.confirm_host_identity(HostConfirmAction::ConfirmFirstUse).await }
    });
    let req_reject = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("HostApprovalRequested for reject");

    host_daemon
        .submit_host_approval(req_reject.request_id, HostApprovalDecision::Reject)
        .await
        .expect("submit Reject");

    let resolved_reject =
        recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::HostApprovalResolved { request_id } => Some(*request_id),
            _ => None,
        })
        .await
        .expect("Reject must also emit HostApprovalResolved");
    assert_eq!(resolved_reject, req_reject.request_id);
    assert!(host_daemon.snapshot().await.pending_approvals.is_empty());
    let _ = reject_confirm.await;

    // 3) InputElevationRequired is intercepted and persisted in snapshot().last_elevation_notice,
    //    and revoke_trusted_peer disconnects active incoming session cleanly.
    let ctrl2_dir = tempdir().unwrap();
    let (controller2, _ctrl2_ev_rx) = ControllerRuntime::start_with_hooks(
        ctrl2_dir.path().to_path_buf(),
        AppPreferences::for_test(ctrl2_dir.path()),
        ControllerRuntimeHooks {
            os_kind: OsKind::MacOS,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start second ControllerRuntime");
    let ctrl2_id = controller2.local_device_info().device_id;

    let session2 = controller2
        .connect_manual(format!("127.0.0.1:{actual_port}"), 4096)
        .await
        .expect("connect ctrl2");
    let confirm2 = tokio::spawn({
        let s = Arc::clone(&session2);
        async move { s.confirm_host_identity(HostConfirmAction::ConfirmFirstUse).await }
    });
    let req2 = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("HostApprovalRequested for ctrl2");
    host_daemon
        .submit_host_approval(req2.request_id, HostApprovalDecision::AllowAndTrust)
        .await
        .expect("AllowAndTrust ctrl2");
    confirm2.await.unwrap().unwrap();

    injector.lock().unwrap().set_simulate_elevation_error(true);
    session2
        .send_key_event(PhysicalKeyCode(0x04), true)
        .await
        .expect("send key event");
    let elev_msg = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::InputElevationRequired { message } => Some(message.clone()),
        _ => None,
    })
    .await
    .expect("InputElevationRequired event");
    assert_eq!(
        host_daemon.snapshot().await.last_elevation_notice,
        Some(elev_msg)
    );

    assert!(host_daemon.revoke_trusted_peer(ctrl2_id).await.unwrap());
    let snap_after_revoke = host_daemon.snapshot().await;
    assert!(snap_after_revoke.active_incoming.is_none());
    assert!(snap_after_revoke.trusted_peers.is_empty());

    // 4) Permission-gated HostDaemonRuntime hot-starts HostService on recheck_permissions().
    let gated_dir = tempdir().unwrap();
    let granted = Arc::new(AtomicBool::new(false));
    let granted_cb = Arc::clone(&granted);
    let (gated_host, _gated_ev_rx) = HostDaemonRuntime::start_with_hooks(
        gated_dir.path().to_path_buf(),
        AppPreferences::for_test(gated_dir.path()),
        HostRuntimeHooks {
            os_kind: OsKind::MacOS,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(move || {
                let ok = granted_cb.load(Ordering::SeqCst);
                sl_capture::evaluate_permission_report(OsKind::MacOS, ok, ok, None)
            }),
            host_backend_factory: Arc::new(|| {
                Ok((
                    Box::new(MockCapturer::new(default_displays())),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(MockClipboard::new()),
                ))
            }),
        },
    )
    .await
    .expect("start permission-gated HostDaemonRuntime");

    assert!(!gated_host.local_device_info().host_active);
    assert_eq!(gated_host.local_device_info().quic_port, 0);

    granted.store(true, Ordering::SeqCst);
    let report = gated_host
        .recheck_permissions()
        .await
        .expect("recheck_permissions");
    assert!(report.screen_recording_granted && report.accessibility_granted);
    assert!(gated_host.local_device_info().host_active);
    assert_ne!(gated_host.local_device_info().quic_port, 0);

    gated_host.shutdown().await;
    controller2.shutdown().await;
    controller.shutdown().await;
    host_daemon.shutdown().await;
    drop(occupied_udp);
}

#[tokio::test]
async fn passive_discovery_enable_and_port_change_work_outside_tokio_context() {
    let ctrl_dir = tempdir().unwrap();
    let (controller, _ctrl_ev_rx) = ControllerRuntime::start_with_hooks(
        ctrl_dir.path().to_path_buf(),
        AppPreferences::for_test(ctrl_dir.path()),
        ControllerRuntimeHooks {
            os_kind: OsKind::Windows,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start ControllerRuntime");

    let controller = Arc::new(controller);
    assert!(!controller.is_passive_discovery_enabled());

    // Invoke sync passive-discovery enable + discovery_port change from a plain OS thread
    // (no active Tokio runtime context on this thread).
    let ctrl_for_thread = Arc::clone(&controller);
    let enabled_from_sync_thread = std::thread::spawn(move || {
        ctrl_for_thread.set_passive_discovery_enabled(true);
        let enabled_after_toggle = ctrl_for_thread.is_passive_discovery_enabled();
        let port_after_toggle = ctrl_for_thread.local_device_info().discovery_port;

        let probe_udp =
            UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)).unwrap();
        let next_port = probe_udp.local_addr().unwrap().port();
        drop(probe_udp);

        let mut prefs = ctrl_for_thread.get_preferences();
        prefs.discovery_port = next_port;
        ctrl_for_thread
            .update_local_preferences(prefs, false)
            .expect("update_local_preferences from non-Tokio thread");
        let enabled_after_port_change = ctrl_for_thread.is_passive_discovery_enabled();
        let port_after_port_change = ctrl_for_thread.local_device_info().discovery_port;

        (
            enabled_after_toggle,
            port_after_toggle,
            enabled_after_port_change,
            port_after_port_change,
        )
    })
    .join()
    .expect("sync thread should not panic");

    assert!(
        enabled_from_sync_thread.0,
        "set_passive_discovery_enabled(true) must succeed outside Tokio context"
    );
    assert_ne!(enabled_from_sync_thread.1, 0);
    assert!(
        enabled_from_sync_thread.2,
        "update_local_preferences discovery_port restart must succeed outside Tokio context"
    );
    assert_ne!(enabled_from_sync_thread.3, 0);

    controller.shutdown().await;
}

fn assert_admission_snapshot_consistent(
    active_incoming: &Option<ActiveIncomingSessionInfo>,
    pending_approvals: &[HostApprovalRequest],
    trusted_peers: &[TrustedPeerInfo],
) {
    let has_active = active_incoming.is_some();
    for req in pending_approvals {
        assert_eq!(
            req.has_active_session, has_active,
            "pending approval {} reported has_active_session={}, but active_incoming.is_some()={}",
            req.request_id, req.has_active_session, has_active
        );
    }
    if let Some(active) = active_incoming {
        if active.trusted {
            assert!(
                trusted_peers.iter().any(|p| p.device_id == active.device_id),
                "active trusted session {} missing from trusted_peers in same snapshot",
                active.device_id
            );
        }
    }
}

#[tokio::test]
async fn host_service_snapshot_state_is_consistent_across_transitions() {
    let host_dir = tempdir().unwrap();
    let ctrl1_dir = tempdir().unwrap();
    let ctrl2_dir = tempdir().unwrap();

    let clock = Arc::new(ManualClock::new(1_700_000_000));
    let host_identity = DeviceIdentity::load_or_generate(host_dir.path()).unwrap();
    let transport = QuicTransport::bind(
        QuicTransportConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            shared_link_rate_limit_bps: None,
        },
        &host_identity,
    )
    .expect("bind HostService transport");
    let trusted_store = TrustedPeerStore::load(host_dir.path().join("trusted_peers.json")).unwrap();
    let allowed_roots = AllowedRootsPolicy::new(
        vec![host_dir.path().to_path_buf()],
        host_dir.path().to_path_buf(),
    )
    .unwrap();
    let (host_ev_tx, mut host_ev_rx) = mpsc::channel(256);

    let host = HostService::start_with_backends(
        HostServiceConfig::new(host_identity, "Direct-Host".into(), OsKind::Windows),
        HostBackends {
            transport,
            trusted_store,
            allowed_roots,
            capturer: Box::new(MockCapturer::new(default_displays())),
            cursor_capturer: Box::new(MockCursorCapturer::new()),
            injector: Box::new(MockInjector::new()),
            clipboard: Box::new(MockClipboard::new()),
            clock: Arc::clone(&clock) as Arc<dyn sl_core::Clock>,
        },
        host_ev_tx,
    )
    .await
    .expect("start HostService");
    let host_port = host.local_addr().port();

    // 1) Idle state.
    let (active, pending, trusted) = host.snapshot_state().await;
    assert!(active.is_none());
    assert!(pending.is_empty());
    assert!(trusted.is_empty());

    let mut ctrl1_prefs = AppPreferences::for_test(ctrl1_dir.path());
    ctrl1_prefs.display_name = "Snapshot-Ctrl-1".into();
    let (ctrl1, _ctrl1_ev_rx) = ControllerRuntime::start_with_hooks(
        ctrl1_dir.path().to_path_buf(),
        ctrl1_prefs,
        ControllerRuntimeHooks {
            os_kind: OsKind::MacOS,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            shared_link_rate_limit_bps: None,
            clock: Arc::clone(&clock) as Arc<dyn sl_core::Clock>,
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start ctrl1");
    let ctrl1_id = ctrl1.local_device_info().device_id;

    let mut ctrl2_prefs = AppPreferences::for_test(ctrl2_dir.path());
    ctrl2_prefs.display_name = "Snapshot-Ctrl-2".into();
    let (ctrl2, _ctrl2_ev_rx) = ControllerRuntime::start_with_hooks(
        ctrl2_dir.path().to_path_buf(),
        ctrl2_prefs,
        ControllerRuntimeHooks {
            os_kind: OsKind::Linux,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            shared_link_rate_limit_bps: None,
            clock: Arc::clone(&clock) as Arc<dyn sl_core::Clock>,
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start ctrl2");
    let ctrl2_id = ctrl2.local_device_info().device_id;

    // 2) Pending request for ctrl1; verify single-turn expiry recomputation & empty active/trusted.
    let sess1 = ctrl1
        .connect_manual(format!("127.0.0.1:{host_port}"), 4096)
        .await
        .expect("ctrl1 connect_manual");
    let confirm1 = tokio::spawn({
        let s = Arc::clone(&sess1);
        async move { s.confirm_host_identity(HostConfirmAction::ConfirmFirstUse).await }
    });
    let req1 = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("HostApprovalRequested for ctrl1");

    clock.advance_ms(12_000);
    let (active, pending, trusted) = host.snapshot_state().await;
    assert_admission_snapshot_consistent(&active, &pending, &trusted);
    assert!(active.is_none());
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].request_id, req1.request_id);
    assert_eq!(pending[0].device_id, ctrl1_id);
    assert_eq!(pending[0].expires_in_secs, 48);
    assert!(!pending[0].has_active_session);
    assert!(!pending[0].is_trusted_peer);
    assert!(trusted.is_empty());

    // 3) AllowAndTrust ctrl1; verify active + trusted updated atomically and pending cleared.
    host.submit_approval(req1.request_id, HostApprovalDecision::AllowAndTrust)
        .await
        .expect("AllowAndTrust ctrl1");
    confirm1.await.unwrap().unwrap();

    let (active, pending, trusted) = host.snapshot_state().await;
    assert_admission_snapshot_consistent(&active, &pending, &trusted);
    let active_info = active.expect("ctrl1 should be active");
    assert_eq!(active_info.device_id, ctrl1_id);
    assert!(active_info.trusted);
    assert!(pending.is_empty());
    assert_eq!(trusted.len(), 1);
    assert_eq!(trusted[0].device_id, ctrl1_id);

    // 4) Second controller queues while ctrl1 is active; snapshot_state shows consistent overlap.
    let sess2 = ctrl2
        .connect_manual(format!("127.0.0.1:{host_port}"), 4096)
        .await
        .expect("ctrl2 connect_manual");
    let confirm2 = tokio::spawn({
        let s = Arc::clone(&sess2);
        async move { s.confirm_host_identity(HostConfirmAction::ConfirmFirstUse).await }
    });
    let req2 = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("HostApprovalRequested for ctrl2");

    let (active, pending, trusted) = host.snapshot_state().await;
    assert_admission_snapshot_consistent(&active, &pending, &trusted);
    assert_eq!(
        active.as_ref().map(|a| &a.device_id),
        Some(&ctrl1_id)
    );
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].request_id, req2.request_id);
    assert_eq!(pending[0].device_id, ctrl2_id);
    assert!(pending[0].has_active_session);
    assert_eq!(trusted.len(), 1);

    // 5) Advance past pending expiry; snapshot_state sweeps expired requests in the same turn.
    clock.advance_ms(PENDING_EXPIRY_MS + 1_000);
    let (active, pending, trusted) = host.snapshot_state().await;
    assert_admission_snapshot_consistent(&active, &pending, &trusted);
    assert_eq!(
        active.as_ref().map(|a| &a.device_id),
        Some(&ctrl1_id)
    );
    assert!(pending.is_empty(), "expired request must be swept before snapshot_state");
    assert_eq!(trusted.len(), 1);
    let _ = confirm2.await;

    // 6) Revoke ctrl1; active session and trust entry clear together.
    assert!(host.revoke_trusted_peer(ctrl1_id).await.unwrap());
    let (active, pending, trusted) = host.snapshot_state().await;
    assert_admission_snapshot_consistent(&active, &pending, &trusted);
    assert!(active.is_none());
    assert!(pending.is_empty());
    assert!(trusted.is_empty());

    // 7) After shutdown, snapshot_state degrades gracefully to empty defaults.
    ctrl2.shutdown().await;
    ctrl1.shutdown().await;
    host.shutdown().await;
    let (active, pending, trusted) = host.snapshot_state().await;
    assert!(active.is_none());
    assert!(pending.is_empty());
    assert!(trusted.is_empty());
}

#[tokio::test]
async fn host_daemon_snapshot_stays_consistent_across_remote_transitions() {
    let host_dir = tempdir().unwrap();
    let ctrl1_dir = tempdir().unwrap();
    let ctrl2_dir = tempdir().unwrap();

    let (host_daemon, mut host_ev_rx) = HostDaemonRuntime::start_with_hooks(
        host_dir.path().to_path_buf(),
        AppPreferences::for_test(host_dir.path()),
        HostRuntimeHooks {
            os_kind: OsKind::Windows,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(granted_permissions),
            host_backend_factory: Arc::new(|| {
                Ok((
                    Box::new(MockCapturer::new(default_displays())),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(MockClipboard::new()),
                ))
            }),
        },
    )
    .await
    .expect("start HostDaemonRuntime");
    let host_daemon = Arc::new(host_daemon);
    let host_port = host_daemon.local_device_info().quic_port;

    let (ctrl1, _ctrl1_ev_rx) = ControllerRuntime::start_with_hooks(
        ctrl1_dir.path().to_path_buf(),
        AppPreferences::for_test(ctrl1_dir.path()),
        ControllerRuntimeHooks {
            os_kind: OsKind::MacOS,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start ctrl1");
    let ctrl1_id = ctrl1.local_device_info().device_id;

    let (ctrl2, _ctrl2_ev_rx) = ControllerRuntime::start_with_hooks(
        ctrl2_dir.path().to_path_buf(),
        AppPreferences::for_test(ctrl2_dir.path()),
        ControllerRuntimeHooks {
            os_kind: OsKind::Linux,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start ctrl2");
    let ctrl2_id = ctrl2.local_device_info().device_id;

    // Establish trusted active session for ctrl1.
    let sess1 = ctrl1
        .connect_manual(format!("127.0.0.1:{host_port}"), 4096)
        .await
        .expect("ctrl1 initial connect");
    let confirm1 = tokio::spawn({
        let s = Arc::clone(&sess1);
        async move { s.confirm_host_identity(HostConfirmAction::ConfirmFirstUse).await }
    });
    let req1 = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("HostApprovalRequested for ctrl1");
    host_daemon
        .submit_host_approval(req1.request_id, HostApprovalDecision::AllowAndTrust)
        .await
        .expect("AllowAndTrust ctrl1");
    confirm1.await.unwrap().unwrap();
    recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::HostSessionConnected { device_id, .. } if *device_id == ctrl1_id => Some(()),
        _ => None,
    })
    .await
    .expect("HostSessionConnected for ctrl1");

    // Queue pending request from ctrl2 while ctrl1 is active so active/pending cross-fields are observable.
    let sess2 = ctrl2
        .connect_manual(format!("127.0.0.1:{host_port}"), 4096)
        .await
        .expect("ctrl2 connect");
    let confirm2 = tokio::spawn({
        let s = Arc::clone(&sess2);
        async move { s.confirm_host_identity(HostConfirmAction::ConfirmFirstUse).await }
    });
    let req2 = recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::HostApprovalRequested(r) => Some(r.clone()),
        _ => None,
    })
    .await
    .expect("HostApprovalRequested for ctrl2");
    assert_eq!(req2.device_id, ctrl2_id);

    // Concurrently poll HostDaemonRuntime::snapshot() while remote disconnect & trusted auto-admit
    // reconnect transitions execute directly inside AdmissionActor.
    let stop_poller = Arc::new(AtomicBool::new(false));
    let poller = tokio::spawn({
        let host_daemon = Arc::clone(&host_daemon);
        let stop_poller = Arc::clone(&stop_poller);
        async move {
            let mut snapshots_checked = 0usize;
            while !stop_poller.load(Ordering::Relaxed) {
                let snap = host_daemon.snapshot().await;
                assert_admission_snapshot_consistent(
                    &snap.active_incoming,
                    &snap.pending_approvals,
                    &snap.trusted_peers,
                );
                snapshots_checked += 1;
                tokio::task::yield_now().await;
            }
            snapshots_checked
        }
    });

    // Transition 1: remote disconnect of ctrl1 while ctrl2 stays pending.
    ctrl1
        .close_controller_session(sess1.session_id(), SessionCloseReason::UserDisconnected)
        .await
        .expect("close ctrl1 session");
    recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::HostSessionDisconnected { device_id, .. } if *device_id == ctrl1_id => Some(()),
        _ => None,
    })
    .await
    .expect("HostSessionDisconnected for ctrl1");

    let snap_idle = host_daemon.snapshot().await;
    assert_admission_snapshot_consistent(
        &snap_idle.active_incoming,
        &snap_idle.pending_approvals,
        &snap_idle.trusted_peers,
    );
    assert!(snap_idle.active_incoming.is_none());
    assert_eq!(snap_idle.pending_approvals.len(), 1);
    assert_eq!(snap_idle.pending_approvals[0].device_id, ctrl2_id);
    assert!(!snap_idle.pending_approvals[0].has_active_session);
    assert_eq!(snap_idle.trusted_peers.len(), 1);
    assert_eq!(snap_idle.trusted_peers[0].device_id, ctrl1_id);

    // Transition 2: trusted ctrl1 reconnects and auto-admits while ctrl2 is still pending.
    let sess1_reconnected = ctrl1
        .connect_manual(format!("127.0.0.1:{host_port}"), 4096)
        .await
        .expect("ctrl1 trusted reconnect");
    assert_eq!(sess1_reconnected.state(), ControllerSessionState::Active);
    recv_event_matching(&mut host_ev_rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::HostSessionConnected { device_id, .. } if *device_id == ctrl1_id => Some(()),
        _ => None,
    })
    .await
    .expect("HostSessionConnected for trusted ctrl1 reconnect");

    let snap_reconnected = host_daemon.snapshot().await;
    assert_admission_snapshot_consistent(
        &snap_reconnected.active_incoming,
        &snap_reconnected.pending_approvals,
        &snap_reconnected.trusted_peers,
    );
    assert_eq!(
        snap_reconnected.active_incoming.as_ref().map(|a| &a.device_id),
        Some(&ctrl1_id)
    );
    assert_eq!(snap_reconnected.pending_approvals.len(), 1);
    assert_eq!(snap_reconnected.pending_approvals[0].device_id, ctrl2_id);
    assert!(snap_reconnected.pending_approvals[0].has_active_session);
    assert_eq!(snap_reconnected.trusted_peers.len(), 1);

    // Transition 3: revoke trusted peer ctrl1 while ctrl2 remains pending.
    assert!(host_daemon.revoke_trusted_peer(ctrl1_id).await.unwrap());

    stop_poller.store(true, Ordering::Relaxed);
    let snapshots_checked = poller.await.expect("snapshot poller task must not panic");
    assert!(
        snapshots_checked > 0,
        "concurrent snapshot poller should observe transitions"
    );

    let snap_final = host_daemon.snapshot().await;
    assert_admission_snapshot_consistent(
        &snap_final.active_incoming,
        &snap_final.pending_approvals,
        &snap_final.trusted_peers,
    );
    assert!(snap_final.active_incoming.is_none());
    assert_eq!(snap_final.pending_approvals.len(), 1);
    assert_eq!(snap_final.pending_approvals[0].device_id, ctrl2_id);
    assert!(!snap_final.pending_approvals[0].has_active_session);
    assert!(snap_final.trusted_peers.is_empty());

    ctrl2.shutdown().await;
    let _ = confirm2.await;
    ctrl1.shutdown().await;
    host_daemon.shutdown().await;
}

#[tokio::test]
async fn host_daemon_persists_accepting_connections_across_restart() {
    let host_dir = tempdir().unwrap();
    let prefs_path = host_dir.path().join("preferences.json");
    let mut initial_prefs = AppPreferences::for_test(host_dir.path());
    initial_prefs.display_name = "Persist-Accepting-Host".to_string();
    initial_prefs.save(&prefs_path).expect("save initial prefs");

    let start_daemon = |prefs: AppPreferences| {
        HostDaemonRuntime::start_with_hooks(
            host_dir.path().to_path_buf(),
            prefs,
            HostRuntimeHooks {
                os_kind: OsKind::MacOS,
                bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                enable_discovery: false,
                shared_link_rate_limit_bps: None,
                clock: Arc::new(SystemClock::new()),
                permission_checker: Arc::new(granted_permissions),
                host_backend_factory: Arc::new(|| {
                    Ok((
                        Box::new(MockCapturer::new(default_displays())),
                        Box::new(MockCursorCapturer::new()),
                        Box::new(MockInjector::new()),
                        Box::new(MockClipboard::new()),
                    ))
                }),
            },
        )
    };

    let (daemon1, _ev1) = start_daemon(initial_prefs).await.expect("start daemon1");
    assert!(daemon1.local_device_info().accepting_connections);
    daemon1
        .set_accepting_connections(false)
        .await
        .expect("disable accepting");
    assert!(!daemon1.local_device_info().accepting_connections);
    assert!(!daemon1.discovery_beacon_snapshot().accepting_connections);
    daemon1.shutdown().await;

    let reloaded_prefs = AppPreferences::load_or_default(&prefs_path).expect("reload prefs");
    assert!(!reloaded_prefs.accepting_connections);

    let (daemon2, _ev2) = start_daemon(reloaded_prefs).await.expect("restart daemon2");
    assert!(
        !daemon2.local_device_info().accepting_connections,
        "accepting_connections=false must persist across HostDaemonRuntime restart"
    );
    assert!(!daemon2.discovery_beacon_snapshot().accepting_connections);

    daemon2
        .set_accepting_connections(true)
        .await
        .expect("re-enable accepting");
    daemon2.shutdown().await;

    let reloaded_again = AppPreferences::load_or_default(&prefs_path).expect("reload prefs again");
    assert!(reloaded_again.accepting_connections);
}

#[tokio::test]
async fn controller_runtime_auto_applies_saved_video_preferences_on_connect() {
    let host_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();

    // Host has default prefs (60 fps / Auto / Logical1x) on a 120 Hz HiDPI display
    // where Logical1x = 1280x720, Cap1080p = 1920x1080, Native = 2560x1440.
    let mut host_prefs = AppPreferences::for_test(host_dir.path());
    host_prefs.display_name = "Default-Settings-Host".to_string();
    let (host_daemon, mut host_ev_rx) = HostDaemonRuntime::start_with_hooks(
        host_dir.path().to_path_buf(),
        host_prefs,
        HostRuntimeHooks {
            os_kind: OsKind::MacOS,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(granted_permissions),
            host_backend_factory: Arc::new(|| {
                Ok((
                    Box::new(MockCapturer::new(vec![DisplayInfo {
                        id: 0,
                        name: "Retina 120Hz".to_string(),
                        width_px: 2560,
                        height_px: 1440,
                        logical_width: 1280,
                        logical_height: 720,
                        scale_factor: 2.0,
                        x: 0,
                        y: 0,
                        is_primary: true,
                        refresh_hz: Some(120),
                    }])),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(MockClipboard::new()),
                ))
            }),
        },
    )
    .await
    .expect("start host daemon");
    assert_eq!(
        host_daemon.get_preferences().default_quality,
        QualityMode::Auto
    );
    let host_port = host_daemon.local_device_info().quic_port;

    // Controller has persisted non-default video preferences (120 fps / Smooth / Cap1080p).
    let mut ctrl_prefs = AppPreferences::for_test(ctrl_dir.path());
    ctrl_prefs.display_name = "Saved-Prefs-Controller".to_string();
    ctrl_prefs.target_fps = TargetFps::Fps120;
    ctrl_prefs.default_quality = QualityMode::Smooth;
    ctrl_prefs.default_resolution = ResolutionPreset::Cap1080p;
    ctrl_prefs.clipboard_enabled = false;
    ctrl_prefs
        .save(&ctrl_dir.path().join("preferences.json"))
        .expect("save controller prefs");

    let loaded_ctrl_prefs =
        AppPreferences::load_or_default(&ctrl_dir.path().join("preferences.json"))
            .expect("reload controller prefs");
    let (ctrl, mut ctrl_ev_rx) = ControllerRuntime::start_with_hooks(
        ctrl_dir.path().to_path_buf(),
        loaded_ctrl_prefs,
        ControllerRuntimeHooks {
            os_kind: OsKind::Windows,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start controller");

    let session = ctrl
        .connect_manual(format!("127.0.0.1:{host_port}"), 4096)
        .await
        .expect("connect to host");

    let confirm_sess = Arc::clone(&session);
    let confirm_task = tokio::spawn(async move {
        confirm_sess
            .confirm_host_identity(HostConfirmAction::ConfirmFirstUse)
            .await
    });

    let req_id = recv_event_matching(&mut host_ev_rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::HostApprovalRequested(req) => Some(req.request_id),
        _ => None,
    })
    .await
    .expect("approval request");
    host_daemon
        .submit_host_approval(req_id, HostApprovalDecision::AllowOnce)
        .await
        .expect("allow session");
    confirm_task
        .await
        .expect("confirm join")
        .expect("confirm ok");

    // Without calling `session.set_target_fps` or `session.set_resolution_preset`, the Host must
    // automatically adopt the controller's saved Cap1080p (1920x1080) and 120 fps settings!
    let matched = recv_event_matching(&mut ctrl_ev_rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::VideoPipelineChanged {
            applied_fps,
            coded_width,
            coded_height,
            ..
        } if *applied_fps == 120 && *coded_width == 1920 && *coded_height == 1080 => {
            Some((*applied_fps, *coded_width, *coded_height))
        }
        _ => None,
    })
    .await;
    assert_eq!(
        matched,
        Some((120, 1920, 1080)),
        "ControllerRuntime must auto-apply persisted target_fps and default_resolution upon activation"
    );

    let quality_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut applied_quality = None;
    while tokio::time::Instant::now() < quality_deadline {
        applied_quality = host_daemon.debug_active_session_quality().await;
        if applied_quality == Some(QualityMode::Smooth) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        applied_quality,
        Some(QualityMode::Smooth),
        "Host active session must auto-apply persisted QualityMode::Smooth (host default was Auto)"
    );

    ctrl.shutdown().await;
    host_daemon.shutdown().await;
}

#[tokio::test]
async fn viewer_only_and_display_name_preference_updates_preserve_active_incoming_stream() {
    let host_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();

    // Host has default prefs (60 fps / Auto / Logical1x) on a 120 Hz 2560x1440 HiDPI display
    // where Logical1x = 1280x720 and Native = 2560x1440.
    let mut host_prefs = AppPreferences::for_test(host_dir.path());
    host_prefs.display_name = "Preserve-Stream-Host".to_string();
    let (host_daemon, mut host_ev_rx) = HostDaemonRuntime::start_with_hooks(
        host_dir.path().to_path_buf(),
        host_prefs,
        HostRuntimeHooks {
            os_kind: OsKind::MacOS,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(granted_permissions),
            host_backend_factory: Arc::new(|| {
                Ok((
                    Box::new(MockCapturer::new(vec![DisplayInfo {
                        id: 0,
                        name: "Retina 120Hz".to_string(),
                        width_px: 2560,
                        height_px: 1440,
                        logical_width: 1280,
                        logical_height: 720,
                        scale_factor: 2.0,
                        x: 0,
                        y: 0,
                        is_primary: true,
                        refresh_hz: Some(120),
                    }])),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(MockClipboard::new()),
                ))
            }),
        },
    )
    .await
    .expect("start host daemon");
    let host_port = host_daemon.local_device_info().quic_port;

    // Controller has saved prefs (120 fps / Smooth / Native -> 2560x1440 @ 120 fps).
    let mut ctrl_prefs = AppPreferences::for_test(ctrl_dir.path());
    ctrl_prefs.display_name = "Native-120-Controller".to_string();
    ctrl_prefs.target_fps = TargetFps::Fps120;
    ctrl_prefs.default_quality = QualityMode::Smooth;
    ctrl_prefs.default_resolution = ResolutionPreset::Native;
    ctrl_prefs.clipboard_enabled = false;
    let (ctrl, mut ctrl_ev_rx) = ControllerRuntime::start_with_hooks(
        ctrl_dir.path().to_path_buf(),
        ctrl_prefs,
        ControllerRuntimeHooks {
            os_kind: OsKind::Windows,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start controller");

    let session = ctrl
        .connect_manual(format!("127.0.0.1:{host_port}"), 4096)
        .await
        .expect("connect to host");
    assert_eq!(
        session.initial_video_settings(),
        Some((
            TargetFps::Fps120,
            QualityMode::Smooth,
            ResolutionPreset::Native
        ))
    );
    assert!(!session.clipboard_enabled());

    let confirm_sess = Arc::clone(&session);
    let confirm_task = tokio::spawn(async move {
        confirm_sess
            .confirm_host_identity(HostConfirmAction::ConfirmFirstUse)
            .await
    });

    let req_id = recv_event_matching(&mut host_ev_rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::HostApprovalRequested(req) => Some(req.request_id),
        _ => None,
    })
    .await
    .expect("approval request");
    host_daemon
        .submit_host_approval(req_id, HostApprovalDecision::AllowOnce)
        .await
        .expect("allow session");
    confirm_task
        .await
        .expect("confirm join")
        .expect("confirm ok");

    let matched = recv_event_matching(&mut ctrl_ev_rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::VideoPipelineChanged {
            applied_fps,
            coded_width,
            coded_height,
            ..
        } if *applied_fps == 120 && *coded_width == 2560 && *coded_height == 1440 => {
            Some((*applied_fps, *coded_width, *coded_height))
        }
        _ => None,
    })
    .await;
    assert_eq!(matched, Some((120, 2560, 1440)));

    // Wait until the capture thread has finished switching from the host's initial 1280x720
    // frame size to the negotiated 2560x1440 Native frame so an in-flight pre-switch frame
    // cannot trigger a delayed Tile dimension rollover during the quiet assertion window below.
    let settled_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let (w, h, _, _) = session.framebuffer_snapshot();
        if w == 2560 && h == 1440 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < settled_deadline,
            "timed out waiting for first 2560x1440 frame; last dims=({w}, {h})"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    session.ping().await.expect("ping after 2560x1440 settle");
    while ctrl_ev_rx.try_recv().is_ok() {}

    let (_, initial_fps, initial_gen, _) = session.active_pipeline_state();
    assert_eq!(initial_fps, 120);

    // 1) Viewer-only preference update on Host must NOT reset active incoming stream.
    let mut viewer_only = host_daemon.get_preferences();
    viewer_only.hud_pinned = true;
    viewer_only.default_scale_mode = "actual".to_string();
    host_daemon
        .update_preferences(viewer_only)
        .await
        .expect("update viewer-only prefs");
    session.ping().await.expect("ping after viewer-only update");

    let unexpected_after_viewer =
        recv_event_matching(&mut ctrl_ev_rx, Duration::from_millis(300), |ev| match ev {
            CoreEvent::VideoPipelineChanged {
                applied_fps,
                coded_width,
                coded_height,
                ..
            } => Some((*applied_fps, *coded_width, *coded_height)),
            _ => None,
        })
        .await;
    assert_eq!(
        unexpected_after_viewer, None,
        "viewer-only Host preference update must not reset active 120 fps / 2560x1440 stream"
    );
    let (_, fps_after_viewer, gen_after_viewer, _) = session.active_pipeline_state();
    assert_eq!(fps_after_viewer, 120);
    assert_eq!(gen_after_viewer, initial_gen);

    // 2) display_name-only preference update on Host must ALSO preserve active incoming stream.
    let mut rename_only = host_daemon.get_preferences();
    rename_only.display_name = "Renamed-Host".to_string();
    host_daemon
        .update_preferences(rename_only)
        .await
        .expect("update display_name");
    assert_eq!(host_daemon.local_device_info().display_name, "Renamed-Host");
    session
        .ping()
        .await
        .expect("ping after display_name update");

    let unexpected_after_rename =
        recv_event_matching(&mut ctrl_ev_rx, Duration::from_millis(300), |ev| match ev {
            CoreEvent::VideoPipelineChanged {
                applied_fps,
                coded_width,
                coded_height,
                ..
            } => Some((*applied_fps, *coded_width, *coded_height)),
            _ => None,
        })
        .await;
    assert_eq!(
        unexpected_after_rename, None,
        "display_name-only Host preference update must not reset active 120 fps / 2560x1440 stream"
    );
    let (_, fps_after_rename, gen_after_rename, _) = session.active_pipeline_state();
    assert_eq!(fps_after_rename, 120);
    assert_eq!(gen_after_rename, initial_gen);

    ctrl.shutdown().await;
    host_daemon.shutdown().await;
}

#[tokio::test]
async fn failed_accepting_connections_save_keeps_live_admission_gate_closed() {
    let host_dir = tempdir().unwrap();
    let ctrl_dir = tempdir().unwrap();
    let prefs_path = host_dir.path().join("preferences.json");

    let mut host_prefs = AppPreferences::for_test(host_dir.path());
    host_prefs.display_name = "Closed-Gate-Host".to_string();
    host_prefs.accepting_connections = false;
    host_prefs.save(&prefs_path).expect("save initial prefs");

    let (host_daemon, _host_ev_rx) = HostDaemonRuntime::start_with_hooks(
        host_dir.path().to_path_buf(),
        host_prefs.clone(),
        HostRuntimeHooks {
            os_kind: OsKind::MacOS,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(granted_permissions),
            host_backend_factory: Arc::new(|| {
                Ok((
                    Box::new(MockCapturer::new(default_displays())),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(MockClipboard::new()),
                ))
            }),
        },
    )
    .await
    .expect("start host daemon");
    let host_port = host_daemon.local_device_info().quic_port;
    assert!(!host_daemon.local_device_info().accepting_connections);
    assert!(!host_daemon.discovery_beacon_snapshot().accepting_connections);

    // Replace preferences.json with a directory so atomic rename deterministically fails on Windows & Unix.
    std::fs::remove_file(&prefs_path).expect("remove preferences.json");
    std::fs::create_dir(&prefs_path).expect("create blocking directory at preferences.json");

    let err = host_daemon.set_accepting_connections(true).await;
    assert!(
        err.is_err(),
        "set_accepting_connections(true) must fail when preferences.json cannot be saved"
    );
    assert!(!host_daemon.local_device_info().accepting_connections);
    assert!(!host_daemon.discovery_beacon_snapshot().accepting_connections);
    assert!(!host_daemon.get_preferences().accepting_connections);

    // Remove the blocking directory and save preferences with accepting_connections=false.
    std::fs::remove_dir(&prefs_path).expect("remove blocking directory");
    let mut restored_prefs = host_daemon.get_preferences();
    restored_prefs.accepting_connections = false;
    host_daemon
        .update_preferences(restored_prefs)
        .await
        .expect("recreate preferences.json with accepting_connections=false");

    // Connect a ControllerRuntime and verify the live admission gate STILL rejects with HostNotAccepting.
    let mut ctrl_prefs = AppPreferences::for_test(ctrl_dir.path());
    ctrl_prefs.display_name = "Rejected-Controller".to_string();
    let (ctrl, mut ctrl_ev_rx) = ControllerRuntime::start_with_hooks(
        ctrl_dir.path().to_path_buf(),
        ctrl_prefs,
        ControllerRuntimeHooks {
            os_kind: OsKind::Windows,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start controller");

    let session = ctrl
        .connect_manual(format!("127.0.0.1:{host_port}"), 4096)
        .await
        .expect("transport connect");
    let confirm_res = session
        .confirm_host_identity(HostConfirmAction::ConfirmFirstUse)
        .await;
    assert!(
        confirm_res.is_err(),
        "live admission gate must reject incoming connection after failed accepting save"
    );
    assert_eq!(
        session.state(),
        ControllerSessionState::Rejected(RejectReason::HostNotAccepting)
    );

    let rejected_reason =
        recv_event_matching(&mut ctrl_ev_rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ControllerSessionRejected { reason, .. } => Some(*reason),
            _ => None,
        })
        .await;
    assert_eq!(rejected_reason, Some(RejectReason::HostNotAccepting));

    ctrl.shutdown().await;
    host_daemon.shutdown().await;
}

#[tokio::test]
async fn online_viewer_only_patch_succeeds_when_receive_dir_becomes_invalid_file() {
    let host_dir = tempdir().unwrap();
    let prefs_path = host_dir.path().join("preferences.json");

    let mut host_prefs = AppPreferences::for_test(host_dir.path());
    host_prefs.display_name = "Viewer-Patch-Host".to_string();
    let receive_dir = host_prefs.receive_dir.clone();
    std::fs::create_dir_all(&receive_dir).expect("create initial receive_dir");
    host_prefs.save(&prefs_path).expect("save initial prefs");

    let (host_daemon, _host_ev_rx) = HostDaemonRuntime::start_with_hooks(
        host_dir.path().to_path_buf(),
        host_prefs.clone(),
        HostRuntimeHooks {
            os_kind: OsKind::MacOS,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(granted_permissions),
            host_backend_factory: Arc::new(|| {
                Ok((
                    Box::new(MockCapturer::new(default_displays())),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(MockClipboard::new()),
                ))
            }),
        },
    )
    .await
    .expect("start host daemon");
    assert!(receive_dir.is_dir());

    // Replace the previously valid receive_dir directory with a regular file after startup.
    std::fs::remove_dir_all(&receive_dir).expect("remove receive_dir directory");
    std::fs::write(&receive_dir, b"not-a-dir").expect("replace receive_dir with regular file");
    assert!(receive_dir.is_file());

    // Viewer-only patch does not change receive_dir or allowed_roots, so it must succeed and persist.
    let patched = host_daemon
        .patch_preferences(PreferencesPatch {
            default_scale_mode: Some("actual".to_string()),
            hud_pinned: Some(true),
            ..Default::default()
        })
        .await
        .expect("viewer-only patch must succeed when receive_dir is unchanged");
    assert_eq!(patched.default_scale_mode, "actual");
    assert!(patched.hud_pinned);

    let on_disk = AppPreferences::load_or_default(&prefs_path).expect("reload persisted prefs");
    assert_eq!(on_disk.default_scale_mode, "actual");
    assert!(on_disk.hud_pinned);
    assert_eq!(on_disk.receive_dir, receive_dir);

    // Explicitly changing receive_dir to another regular file must still fail validation BEFORE saving.
    let bad_receive_file = host_dir.path().join("other_not_a_dir");
    std::fs::write(&bad_receive_file, b"not-a-dir-either").expect("create invalid target file");
    let err = host_daemon
        .patch_preferences(PreferencesPatch {
            receive_dir: Some(bad_receive_file.clone()),
            display_name: Some("Must-Not-Save".to_string()),
            ..Default::default()
        })
        .await;
    assert!(
        err.is_err(),
        "explicitly changing receive_dir to a regular file must fail validation"
    );

    let disk_after_fail =
        AppPreferences::load_or_default(&prefs_path).expect("reload prefs after rejected path patch");
    assert_eq!(disk_after_fail.receive_dir, receive_dir);
    assert_eq!(disk_after_fail.display_name, "Viewer-Patch-Host");
    assert_eq!(disk_after_fail.default_scale_mode, "actual");
    assert!(disk_after_fail.hud_pinned);
    assert_eq!(host_daemon.get_preferences().receive_dir, receive_dir);
    assert_eq!(host_daemon.get_preferences().display_name, "Viewer-Patch-Host");

    host_daemon.shutdown().await;

    // Also verify the matching behavior on CoreRuntime::patch_preferences.
    let core_dir = tempdir().unwrap();
    let core_prefs_path = core_dir.path().join("preferences.json");
    let mut core_prefs = AppPreferences::for_test(core_dir.path());
    core_prefs.display_name = "Core-Viewer-Patch".to_string();
    let core_receive_dir = core_prefs.receive_dir.clone();
    std::fs::create_dir_all(&core_receive_dir).expect("create core receive_dir");
    core_prefs
        .save(&core_prefs_path)
        .expect("save initial core prefs");

    let (core_rt, _core_ev_rx) = CoreRuntime::start_with_hooks(
        core_dir.path().to_path_buf(),
        core_prefs,
        CoreRuntimeHooks {
            os_kind: OsKind::MacOS,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(granted_permissions),
            host_backend_factory: Arc::new(|| {
                Ok((
                    Box::new(MockCapturer::new(default_displays())),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(MockClipboard::new()),
                ))
            }),
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start core runtime");

    std::fs::remove_dir_all(&core_receive_dir).expect("remove core receive_dir");
    std::fs::write(&core_receive_dir, b"not-a-dir").expect("replace core receive_dir with file");

    let core_patched = core_rt
        .patch_preferences(PreferencesPatch {
            default_scale_mode: Some("actual".to_string()),
            hud_pinned: Some(true),
            ..Default::default()
        })
        .await
        .expect("CoreRuntime viewer-only patch must succeed when receive_dir is unchanged");
    assert_eq!(core_patched.default_scale_mode, "actual");
    assert!(core_patched.hud_pinned);
    let core_disk =
        AppPreferences::load_or_default(&core_prefs_path).expect("reload core prefs");
    assert_eq!(core_disk.default_scale_mode, "actual");
    assert!(core_disk.hud_pinned);

    let core_bad_file = core_dir.path().join("core_other_not_a_dir");
    std::fs::write(&core_bad_file, b"still-not-a-dir").expect("create bad core receive file");
    let core_err = core_rt
        .patch_preferences(PreferencesPatch {
            receive_dir: Some(core_bad_file),
            display_name: Some("Core-Must-Not-Save".to_string()),
            ..Default::default()
        })
        .await;
    assert!(
        core_err.is_err(),
        "CoreRuntime changing receive_dir to a regular file must fail before saving"
    );
    let core_disk_after =
        AppPreferences::load_or_default(&core_prefs_path).expect("reload core prefs after failure");
    assert_eq!(core_disk_after.receive_dir, core_receive_dir);
    assert_eq!(core_disk_after.display_name, "Core-Viewer-Patch");

    core_rt.shutdown().await;
}
