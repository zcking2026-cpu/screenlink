use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sl_capture::{MockCapturer, MockCursorCapturer};
use sl_clipboard::MockClipboard;
use sl_core::{
    AppPreferences, CoreEvent, HostApprovalRequest, HostDaemonRuntime, HostRuntimeHooks,
    PreferencesPatch, SystemClock, TransferItemState, TransferProgressEvent,
};
use sl_host_ipc::{
    acquire_hostd_lock, choose_unix_socket_path_for_test, ipc_metadata_path, read_ipc_frame,
    write_ipc_frame, write_ipc_metadata_atomic, HostClientNotification, HostIpcClient,
    HostIpcConnection, HostIpcError, HostIpcEvent, HostIpcServer, HostIpcStreamItem,
    IpcClientFrame, IpcClientKind, IpcEndpoint, IpcMetadata, IpcRequest, IpcResponsePayload,
    IpcServerFrame, IPC_PROTOCOL_VERSION,
};
use sl_input::MockInjector;
use sl_protocol::{DeviceId, DisplayInfo, OsKind, PermissionReport, TransferDirection};
use tempfile::tempdir;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, Notify};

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

async fn start_test_host_runtime(
    dir: &Path,
) -> (Arc<HostDaemonRuntime>, mpsc::Receiver<CoreEvent>) {
    let mut prefs = AppPreferences::for_test(dir);
    prefs.display_name = "IPC-Test-Host".into();

    let (runtime, ev_rx) = HostDaemonRuntime::start_with_hooks(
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
                    Box::new(MockCapturer::new(default_displays())),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(MockClipboard::new()),
                ))
            }),
        },
    )
    .await
    .expect("start test HostDaemonRuntime");

    (Arc::new(runtime), ev_rx)
}

trait RawIpcStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> RawIpcStream for T {}

async fn connect_raw_endpoint(endpoint: &IpcEndpoint) -> Box<dyn RawIpcStream> {
    match endpoint {
        IpcEndpoint::Tcp(addr) => {
            let stream = tokio::net::TcpStream::connect(addr)
                .await
                .expect("connect raw TCP IPC stream");
            let _ = stream.set_nodelay(true);
            Box::new(stream)
        }
        IpcEndpoint::Unix(path) => {
            #[cfg(unix)]
            {
                let stream = tokio::net::UnixStream::connect(path)
                    .await
                    .expect("connect raw Unix IPC stream");
                Box::new(stream)
            }
            #[cfg(not(unix))]
            {
                panic!("unexpected Unix endpoint on non-Unix platform: {path:?}");
            }
        }
    }
}

async fn wait_until<F>(timeout: Duration, mut pred: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn auth_rejects_wrong_token_and_wrong_protocol_version() {
    let dir = tempdir().unwrap();
    let (runtime, ev_rx) = start_test_host_runtime(dir.path()).await;
    let (server, _shutdown_rx) = HostIpcServer::start(
        dir.path().to_path_buf(),
        Arc::clone(&runtime),
        ev_rx,
        None,
    )
    .await
    .expect("start HostIpcServer");

    let meta = server.metadata().clone();

    // 1. Wrong auth token gets AuthErr and closed connection.
    {
        let mut stream = connect_raw_endpoint(&meta.endpoint).await;
        write_ipc_frame(
            &mut stream,
            &IpcClientFrame::Auth {
                protocol_version: IPC_PROTOCOL_VERSION,
                auth_token: "0".repeat(meta.auth_token.len()),
                client_kind: IpcClientKind::DesktopGui,
                subscribe_events: true,
            },
        )
        .await
        .expect("send bad token auth");

        let reply: IpcServerFrame = tokio::time::timeout(
            Duration::from_secs(3),
            read_ipc_frame(&mut stream),
        )
        .await
        .expect("auth reply timeout")
        .expect("read AuthErr frame");

        assert!(
            matches!(reply, IpcServerFrame::AuthErr { .. }),
            "expected AuthErr for bad token, got {reply:?}"
        );

        let next: Result<IpcServerFrame, HostIpcError> = tokio::time::timeout(
            Duration::from_secs(3),
            read_ipc_frame(&mut stream),
        )
        .await
        .expect("close timeout");
        assert!(
            next.is_err(),
            "connection must close after AuthErr, got {next:?}"
        );
    }

    // 2. Wrong protocol version gets AuthErr and closed connection.
    {
        let mut stream = connect_raw_endpoint(&meta.endpoint).await;
        write_ipc_frame(
            &mut stream,
            &IpcClientFrame::Auth {
                protocol_version: 999,
                auth_token: meta.auth_token.clone(),
                client_kind: IpcClientKind::Cli,
                subscribe_events: false,
            },
        )
        .await
        .expect("send wrong protocol version auth");

        let reply: IpcServerFrame = tokio::time::timeout(
            Duration::from_secs(3),
            read_ipc_frame(&mut stream),
        )
        .await
        .expect("auth reply timeout")
        .expect("read AuthErr frame");

        assert!(
            matches!(reply, IpcServerFrame::AuthErr { .. }),
            "expected AuthErr for wrong protocol version, got {reply:?}"
        );

        let next: Result<IpcServerFrame, HostIpcError> = tokio::time::timeout(
            Duration::from_secs(3),
            read_ipc_frame(&mut stream),
        )
        .await
        .expect("close timeout");
        assert!(
            next.is_err(),
            "connection must close after protocol mismatch AuthErr, got {next:?}"
        );
    }

    // 3. Mixed-version upgrade protection (F-009):
    //    (a) New v2 daemon with accepting_connections=false rejects legacy v1 desktop Auth before
    //        any legacy UpdatePreferences payload (omitting accepting_connections) can reopen admission.
    //    (b) New v2 client immediately rejects legacy v1 hostd-ipc.json with ProtocolMismatch.
    runtime
        .set_accepting_connections(false)
        .await
        .expect("disable host admission");
    assert!(!runtime.local_device_info().accepting_connections);
    assert!(!runtime.discovery_beacon_snapshot().accepting_connections);

    {
        let mut stream = connect_raw_endpoint(&meta.endpoint).await;
        write_ipc_frame(
            &mut stream,
            &IpcClientFrame::Auth {
                protocol_version: 1,
                auth_token: meta.auth_token.clone(),
                client_kind: IpcClientKind::DesktopGui,
                subscribe_events: true,
            },
        )
        .await
        .expect("send legacy v1 auth");

        // Pipeline a legacy v1 UpdatePreferences frame (missing accepting_connections, changing theme)
        // to prove the v2 daemon rejects the handshake and never deserializes or commits it.
        let legacy_update = serde_json::json!({
            "Request": {
                "req_id": 1,
                "request": {
                    "UpdatePreferences": {
                        "prefs": {
                            "display_name": "Legacy V1 Desktop",
                            "quic_port": 27890,
                            "discovery_port": 27891,
                            "target_fps": "Fps60",
                            "default_quality": "Auto",
                            "default_resolution": "Logical1x",
                            "clipboard_enabled": true,
                            "map_cmd_to_ctrl": true,
                            "receive_dir": dir.path().join("rx"),
                            "allowed_roots": [dir.path()],
                            "theme": "dark"
                        }
                    }
                }
            }
        });
        let _ = write_ipc_frame(&mut stream, &legacy_update).await;

        let reply: IpcServerFrame = tokio::time::timeout(
            Duration::from_secs(3),
            read_ipc_frame(&mut stream),
        )
        .await
        .expect("legacy v1 auth reply timeout")
        .expect("read legacy v1 AuthErr");
        match reply {
            IpcServerFrame::AuthErr { reason } => {
                assert!(
                    reason.contains("protocol version mismatch"),
                    "expected protocol version mismatch AuthErr, got: {reason}"
                );
            }
            other => panic!("expected AuthErr for legacy v1 client, got {other:?}"),
        }

        let next: Result<IpcServerFrame, HostIpcError> = tokio::time::timeout(
            Duration::from_secs(3),
            read_ipc_frame(&mut stream),
        )
        .await
        .expect("close timeout");
        assert!(
            next.is_err(),
            "connection must close after legacy v1 AuthErr, got {next:?}"
        );

        assert!(!runtime.local_device_info().accepting_connections);
        assert!(!runtime.discovery_beacon_snapshot().accepting_connections);
        assert_ne!(runtime.get_preferences().theme, "dark");
        let on_disk = AppPreferences::load_or_default(&dir.path().join("preferences.json"))
            .expect("reload preferences.json");
        assert!(!on_disk.accepting_connections);
        assert_ne!(on_disk.theme, "dark");
    }

    {
        let legacy_dir = tempdir().unwrap();
        let legacy_meta = IpcMetadata {
            protocol_version: 1,
            ..meta.clone()
        };
        write_ipc_metadata_atomic(&ipc_metadata_path(legacy_dir.path()), &legacy_meta)
            .expect("write legacy v1 metadata");
        let err = match HostIpcConnection::connect(legacy_dir.path(), IpcClientKind::DesktopGui, false)
            .await
        {
            Err(err) => err,
            Ok(_) => panic!("v2 client must detect v1 daemon metadata before connecting"),
        };
        assert!(
            matches!(
                err,
                HostIpcError::ProtocolMismatch {
                    expected: IPC_PROTOCOL_VERSION,
                    actual: 1
                }
            ),
            "expected ProtocolMismatch(expected={IPC_PROTOCOL_VERSION}, actual=1), got {err:?}"
        );
    }

    assert_eq!(server.gui_subscriber_count(), 0);
    server.shutdown().await;
    runtime.shutdown().await;
}

#[tokio::test]
async fn authenticated_rpc_and_event_streaming_with_gui_subscriber_count() {
    let dir = tempdir().unwrap();
    let (runtime, ev_rx) = start_test_host_runtime(dir.path()).await;
    let (server, _shutdown_rx) = HostIpcServer::start(
        dir.path().to_path_buf(),
        Arc::clone(&runtime),
        ev_rx,
        None,
    )
    .await
    .expect("start HostIpcServer");

    assert_eq!(server.gui_subscriber_count(), 0);

    let (mut gui_conn, initial_snap, daemon_pid, binary_version) =
        HostIpcConnection::connect(dir.path(), IpcClientKind::DesktopGui, true)
            .await
            .expect("connect DesktopGui subscriber");
    assert_eq!(daemon_pid, std::process::id());
    assert!(!binary_version.is_empty());
    assert!(initial_snap.local_info.accepting_connections);
    assert_eq!(initial_snap.daemon_instance_id, runtime.daemon_instance_id());
    assert!(initial_snap.daemon_instance_id >= 1);
    assert_eq!(initial_snap.preferences_revision, 1);
    assert_eq!(server.gui_subscriber_count(), 1);

    // CLI subscriber should NOT increment gui_subscriber_count.
    let (cli_conn, _, _, _) = HostIpcConnection::connect(dir.path(), IpcClientKind::Cli, true)
        .await
        .expect("connect Cli subscriber");
    assert_eq!(server.gui_subscriber_count(), 1);

    // Toggle accepting_connections via RPC and observe HostStateChanged broadcast.
    let ack = cli_conn
        .request(IpcRequest::SetAcceptingConnections { accepting: false })
        .await
        .expect("SetAcceptingConnections RPC");
    assert_eq!(ack, IpcResponsePayload::Ack);

    let item = tokio::time::timeout(Duration::from_secs(3), gui_conn.recv_event())
        .await
        .expect("recv_event timeout")
        .expect("expected HostStateChanged event");
    match item {
        HostIpcStreamItem::Event(HostIpcEvent::HostStateChanged(snap)) => {
            assert!(
                !snap.local_info.accepting_connections,
                "HostStateChanged snapshot must reflect accepting_connections == false"
            );
            assert_eq!(snap.daemon_instance_id, initial_snap.daemon_instance_id);
            assert_eq!(snap.preferences_revision, 2);
        }
        other => panic!("expected HostStateChanged, got {other:?}"),
    }

    // Exercise GetSnapshot and GetPreferences RPCs.
    let snap_resp = gui_conn
        .request(IpcRequest::GetSnapshot)
        .await
        .expect("GetSnapshot RPC");
    match snap_resp {
        IpcResponsePayload::Snapshot(snap) => {
            assert!(!snap.local_info.accepting_connections);
        }
        other => panic!("expected Snapshot payload, got {other:?}"),
    }

    let prefs_resp = gui_conn
        .request(IpcRequest::GetPreferences)
        .await
        .expect("GetPreferences RPC");
    let mut prefs = match prefs_resp {
        IpcResponsePayload::Preferences(p) => p,
        other => panic!("expected Preferences payload, got {other:?}"),
    };
    prefs.display_name = "Updated-IPC-Host".into();
    let update_resp = gui_conn
        .request(IpcRequest::UpdatePreferences { prefs })
        .await
        .expect("UpdatePreferences RPC");
    match update_resp {
        IpcResponsePayload::PreferencesState {
            prefs: saved,
            daemon_instance_id,
            revision,
        } => {
            assert_eq!(saved.display_name, "Updated-IPC-Host");
            assert_eq!(daemon_instance_id, initial_snap.daemon_instance_id);
            assert_eq!(revision, 3);
        }
        other => panic!("expected PreferencesState payload, got {other:?}"),
    }

    let prefs_event = tokio::time::timeout(Duration::from_secs(3), gui_conn.recv_event())
        .await
        .expect("recv_event after UpdatePreferences")
        .expect("expected HostStateChanged after UpdatePreferences");
    match prefs_event {
        HostIpcStreamItem::Event(HostIpcEvent::HostStateChanged(snap)) => {
            assert_eq!(snap.preferences.display_name, "Updated-IPC-Host");
            assert_eq!(snap.daemon_instance_id, initial_snap.daemon_instance_id);
            assert_eq!(snap.preferences_revision, 3);
        }
        other => panic!("expected HostStateChanged, got {other:?}"),
    }

    let patch_resp = gui_conn
        .request(IpcRequest::PatchPreferences {
            patch: PreferencesPatch {
                hud_pinned: Some(true),
                default_scale_mode: Some("ACTUAL".into()),
                ..Default::default()
            },
        })
        .await
        .expect("PatchPreferences RPC");
    match patch_resp {
        IpcResponsePayload::PreferencesState {
            prefs: saved,
            daemon_instance_id,
            revision,
        } => {
            assert_eq!(saved.display_name, "Updated-IPC-Host");
            assert!(!saved.accepting_connections);
            assert!(saved.hud_pinned);
            assert_eq!(saved.default_scale_mode, "actual");
            assert_eq!(daemon_instance_id, initial_snap.daemon_instance_id);
            assert_eq!(revision, 4);
        }
        other => panic!("expected PreferencesState payload, got {other:?}"),
    }

    let patch_event = tokio::time::timeout(Duration::from_secs(3), gui_conn.recv_event())
        .await
        .expect("recv_event after PatchPreferences")
        .expect("expected HostStateChanged after PatchPreferences");
    match patch_event {
        HostIpcStreamItem::Event(HostIpcEvent::HostStateChanged(snap)) => {
            assert_eq!(snap.preferences.display_name, "Updated-IPC-Host");
            assert!(!snap.preferences.accepting_connections);
            assert!(snap.preferences.hud_pinned);
            assert_eq!(snap.preferences.default_scale_mode, "actual");
            assert_eq!(snap.daemon_instance_id, initial_snap.daemon_instance_id);
            assert_eq!(snap.preferences_revision, 4);
        }
        other => panic!("expected HostStateChanged, got {other:?}"),
    }

    // Dropping GUI connection returns gui_subscriber_count() to 0.
    drop(gui_conn);
    drop(cli_conn);
    assert!(
        wait_until(Duration::from_secs(3), || server.gui_subscriber_count() == 0).await,
        "gui_subscriber_count should return to 0 after dropping connection, still {}",
        server.gui_subscriber_count()
    );

    server.shutdown().await;
    runtime.shutdown().await;
}

#[tokio::test]
async fn stale_metadata_and_dead_socket_recovery() {
    let dir = tempdir().unwrap();

    // Write stale metadata pointing to a dead endpoint.
    #[cfg(unix)]
    let stale_endpoint = {
        let sock_path = sl_host_ipc::resolve_unix_socket_path(dir.path()).expect("unix sock path");
        // Bind then drop without removing to simulate a crashed daemon leaving a dead socket file.
        let listener = std::os::unix::net::UnixListener::bind(&sock_path).expect("bind dead uds");
        drop(listener);
        assert!(sock_path.exists());
        IpcEndpoint::Unix(sock_path)
    };
    #[cfg(not(unix))]
    let stale_endpoint = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let dead_addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        IpcEndpoint::Tcp(dead_addr)
    };

    let stale_meta = IpcMetadata {
        protocol_version: IPC_PROTOCOL_VERSION,
        pid: 999_999,
        started_at_unix_ms: 1_700_000_000_000,
        endpoint: stale_endpoint,
        auth_token: "a".repeat(64),
        device_id: DeviceId::from_bytes([0x42; 32]),
        binary_version: "0.0.0-stale".into(),
    };
    write_ipc_metadata_atomic(&ipc_metadata_path(dir.path()), &stale_meta)
        .expect("write stale metadata");

    let connect_err = HostIpcConnection::connect(dir.path(), IpcClientKind::Cli, false)
        .await
        .err()
        .expect("connecting to stale metadata must fail cleanly");
    assert!(
        matches!(
            connect_err,
            HostIpcError::NotRunning | HostIpcError::Io(_) | HostIpcError::Timeout
        ),
        "unexpected error for stale metadata: {connect_err:?}"
    );

    // Starting a new HostIpcServer replaces stale metadata and dead socket cleanly.
    let (runtime, ev_rx) = start_test_host_runtime(dir.path()).await;
    let (server, _shutdown_rx) = HostIpcServer::start(
        dir.path().to_path_buf(),
        Arc::clone(&runtime),
        ev_rx,
        None,
    )
    .await
    .expect("HostIpcServer should recover from stale files");

    let (conn, snap, _, _) = HostIpcConnection::connect(dir.path(), IpcClientKind::Cli, false)
        .await
        .expect("connect to recovered HostIpcServer");
    assert_eq!(snap.local_info.device_id, server.metadata().device_id);

    drop(conn);
    server.shutdown().await;
    assert!(
        !ipc_metadata_path(dir.path()).exists(),
        "hostd-ipc.json should be removed on shutdown"
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn long_config_dir_unix_socket_path_stays_within_sun_len() {
    let short_dir = PathBuf::from("/tmp/sl-short");
    let short_sock = choose_unix_socket_path_for_test(&short_dir, 1000);
    assert_eq!(short_sock, short_dir.join("run").join("hostd.sock"));
    assert!(short_sock.as_os_str().as_encoded_bytes().len() <= 92);

    let long_segment = "a".repeat(130);
    let long_dir = PathBuf::from(format!("/tmp/{long_segment}/com.screenlink.desktop"));
    assert!(long_dir.as_os_str().as_encoded_bytes().len() > 120);

    let fallback_sock = choose_unix_socket_path_for_test(&long_dir, 1000);
    let fallback_str = fallback_sock.to_string_lossy();
    assert!(
        fallback_sock.as_os_str().as_encoded_bytes().len() < 96,
        "fallback socket path must be < 96 bytes, got {} ({fallback_str})",
        fallback_sock.as_os_str().as_encoded_bytes().len()
    );
    assert!(
        fallback_str.starts_with("/tmp/sl-1000-"),
        "expected /tmp/sl-1000-... prefix, got {fallback_str}"
    );
    assert!(
        fallback_str.ends_with("/hostd.sock"),
        "expected /hostd.sock suffix, got {fallback_str}"
    );

    let long_dir_other = PathBuf::from(format!("/tmp/{long_segment}b/com.screenlink.desktop"));
    assert_ne!(
        fallback_sock,
        choose_unix_socket_path_for_test(&long_dir_other, 1000),
        "distinct long config dirs must map to distinct fallback paths"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let base = tempdir().unwrap();
        let deep = base
            .path()
            .join("x".repeat(45))
            .join("y".repeat(45))
            .join("z".repeat(45));
        std::fs::create_dir_all(&deep).unwrap();
        assert!(deep.as_os_str().as_encoded_bytes().len() > 120);

        let (runtime, ev_rx) = start_test_host_runtime(&deep).await;
        let (server, _shutdown_rx) = HostIpcServer::start(
            deep.clone(),
            Arc::clone(&runtime),
            ev_rx,
            None,
        )
        .await
        .expect("start HostIpcServer with >120-byte config dir");

        let sock_path = match &server.metadata().endpoint {
            IpcEndpoint::Unix(p) => {
                assert!(p.as_os_str().as_encoded_bytes().len() < 96);
                assert!(p.to_string_lossy().starts_with("/tmp/sl-"));
                p.clone()
            }
            other => panic!("expected Unix endpoint on unix, got {other:?}"),
        };
        let sock_parent = sock_path
            .parent()
            .expect("fallback socket must have parent dir")
            .to_path_buf();

        struct TempDirCleanup(PathBuf);
        impl Drop for TempDirCleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = TempDirCleanup(sock_parent.clone());

        let parent_mode = std::fs::symlink_metadata(&sock_parent)
            .expect("stat fallback socket parent dir")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(parent_mode, 0o700, "fallback socket dir must be 0o700");

        let sock_mode = std::fs::symlink_metadata(&sock_path)
            .expect("stat fallback unix socket")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(sock_mode, 0o600, "unix socket must be 0o600");

        let meta_mode = std::fs::symlink_metadata(ipc_metadata_path(&deep))
            .expect("stat hostd-ipc.json")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(meta_mode, 0o600, "hostd-ipc.json must be 0o600");

        let (conn, _, _, _) = HostIpcConnection::connect(&deep, IpcClientKind::Cli, false)
            .await
            .expect("connect over fallback unix socket");
        let resp = conn.request(IpcRequest::GetSnapshot).await.unwrap();
        assert!(matches!(resp, IpcResponsePayload::Snapshot(_)));
        drop(conn);
        server.shutdown().await;
        runtime.shutdown().await;
        let _ = std::fs::remove_dir_all(&sock_parent);
    }
}

#[tokio::test]
async fn slow_subscriber_triggers_resync_without_blocking_other_clients() {
    let dir = tempdir().unwrap();
    let (runtime, _rt_ev_rx) = start_test_host_runtime(dir.path()).await;
    let (ev_tx, ev_rx) = mpsc::channel(1024);

    let (server, _shutdown_rx) = HostIpcServer::start(
        dir.path().to_path_buf(),
        Arc::clone(&runtime),
        ev_rx,
        None,
    )
    .await
    .expect("start HostIpcServer");

    let meta = server.metadata().clone();

    // Client A: raw stream authenticates with subscribe_events=true, then NEVER reads during burst.
    let mut client_a = connect_raw_endpoint(&meta.endpoint).await;
    write_ipc_frame(
        &mut client_a,
        &IpcClientFrame::Auth {
            protocol_version: IPC_PROTOCOL_VERSION,
            auth_token: meta.auth_token.clone(),
            client_kind: IpcClientKind::DesktopGui,
            subscribe_events: true,
        },
    )
    .await
    .expect("client A send auth");
    let auth_ok: IpcServerFrame = read_ipc_frame(&mut client_a)
        .await
        .expect("client A read AuthOk");
    assert!(matches!(auth_ok, IpcServerFrame::AuthOk { .. }));

    // Client B: healthy actively reading subscriber.
    let (mut client_b, _, _, _) =
        HostIpcConnection::connect(dir.path(), IpcClientKind::DesktopGui, true)
            .await
            .expect("connect healthy client B");

    const NOISY_BURST: u64 = 100;
    const CRITICAL_BURST: u64 = 320;
    const CHUNK_SIZE: u64 = 32;

    // Drain Client B concurrently while burst is emitted.
    let client_b_seen = Arc::new(AtomicU64::new(0));
    let client_b_resync_seen = Arc::new(AtomicBool::new(false));
    let client_b_progress = Arc::new(Notify::new());
    let client_b_seen_task = Arc::clone(&client_b_seen);
    let client_b_resync_task = Arc::clone(&client_b_resync_seen);
    let client_b_progress_task = Arc::clone(&client_b_progress);
    let client_b_reader = tokio::spawn(async move {
        let mut critical_seen = 0u64;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while critical_seen < CRITICAL_BURST {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, client_b.recv_event()).await {
                Ok(Some(HostIpcStreamItem::Event(HostIpcEvent::Core(ev)))) => {
                    if matches!(*ev, CoreEvent::FileDownloadRejected { .. }) {
                        critical_seen += 1;
                        client_b_seen_task.store(critical_seen, Ordering::Release);
                        client_b_progress_task.notify_waiters();
                    }
                }
                Ok(Some(HostIpcStreamItem::ResyncRequired(_))) => {
                    client_b_resync_task.store(true, Ordering::Release);
                    client_b_progress_task.notify_waiters();
                    break;
                }
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        (client_b, critical_seen)
    });

    // Emit noisy TransferProgress(Active) + >300 large critical events in flow-paced chunks so
    // an actively-reading Client B drains cleanly without overflowing its 256-slot queue even on
    // macOS Unix domain sockets (8 KiB default buffer), while non-reading Client A saturates both
    // its OS socket buffer and its 256-slot server queue.
    for i in 0..NOISY_BURST {
        ev_tx
            .send(CoreEvent::TransferProgress(TransferProgressEvent {
                session_id: Some("burst".into()),
                transfer_id: i,
                batch_id: None,
                direction: TransferDirection::Download,
                file_name: format!("file-{i}.bin"),
                bytes_transferred: i * 1024,
                total_bytes: 1_000_000,
                speed_bps: 100_000.0,
                state: TransferItemState::Active,
            }))
            .await
            .unwrap();
    }
    let padding = "x".repeat(16 * 1024);
    for i in 0..CRITICAL_BURST {
        ev_tx
            .send(CoreEvent::FileDownloadRejected {
                session_id: "burst".into(),
                request_id: i,
                reason: padding.clone(),
            })
            .await
            .unwrap();
        if (i + 1) % CHUNK_SIZE == 0 {
            let expected = i + 1;
            let chunk_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let notified = client_b_progress.notified();
                let seen = client_b_seen.load(Ordering::Acquire);
                if seen >= expected || client_b_resync_seen.load(Ordering::Acquire) {
                    break;
                }
                let rem = chunk_deadline.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() || tokio::time::timeout(rem, notified).await.is_err() {
                    panic!(
                        "healthy client B stalled while slow subscriber A was blocked (saw {seen}, expected >= {expected})"
                    );
                }
            }
        }
    }

    // Client B must receive all critical events promptly without stalling or resyncing.
    let (client_b, critical_seen) = tokio::time::timeout(Duration::from_secs(5), client_b_reader)
        .await
        .expect("client B reader task timeout")
        .expect("client B reader join");
    assert!(
        !client_b_resync_seen.load(Ordering::Acquire),
        "healthy actively-reading client B must not be forced into ResyncRequired"
    );
    assert_eq!(
        critical_seen, CRITICAL_BURST,
        "healthy client B must receive all critical events without stalling"
    );

    // Server RPCs must remain responsive while Client A is still stalled.
    let rpc_resp = tokio::time::timeout(
        Duration::from_secs(2),
        client_b.request(IpcRequest::GetSnapshot),
    )
    .await
    .expect("RPC must not hang while slow subscriber is stalled")
    .expect("GetSnapshot RPC should succeed");
    assert!(matches!(rpc_resp, IpcResponsePayload::Snapshot(_)));

    // Now drain Client A: it must transition to ResyncRequired or clean disconnect.
    let mut saw_resync_or_disconnect = false;
    let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < drain_deadline {
        let rem = drain_deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(rem, read_ipc_frame::<_, IpcServerFrame>(&mut client_a)).await {
            Ok(Ok(IpcServerFrame::ResyncRequired(_))) => {
                saw_resync_or_disconnect = true;
                break;
            }
            Ok(Ok(_)) => continue,
            Ok(Err(_)) => {
                saw_resync_or_disconnect = true;
                break;
            }
            Err(_) => break,
        }
    }
    assert!(
        saw_resync_or_disconnect,
        "slow subscriber A must transition to ResyncRequired or clean disconnect"
    );

    drop(client_a);
    drop(client_b);
    server.shutdown().await;
    runtime.shutdown().await;
}

#[tokio::test]
async fn shutdown_daemon_rpc_triggers_shutdown_watch_and_reconnect_client_recovers() {
    let dir = tempdir().unwrap();

    // Start Server #1.
    let (rt1, ev_rx1) = start_test_host_runtime(dir.path()).await;
    let (server1, mut shutdown_rx1) = HostIpcServer::start(
        dir.path().to_path_buf(),
        Arc::clone(&rt1),
        ev_rx1,
        None,
    )
    .await
    .expect("start server #1");

    // Start persistent auto-reconnecting HostIpcClient.
    let (client, mut notifs) = HostIpcClient::start(dir.path().to_path_buf());

    let connected1 = tokio::time::timeout(Duration::from_secs(3), notifs.recv())
        .await
        .expect("Connected #1 timeout")
        .expect("Connected #1 notification");
    assert!(
        matches!(connected1, HostClientNotification::Connected { .. }),
        "expected Connected #1, got {connected1:?}"
    );
    assert!(client.is_connected());
    assert_eq!(client.daemon_pid(), Some(std::process::id()));
    assert!(client.cached_snapshot().is_some());

    // Send ShutdownDaemon RPC -> triggers server #1 shutdown watch.
    let ack = client
        .request(IpcRequest::ShutdownDaemon)
        .await
        .expect("ShutdownDaemon RPC should return Ack");
    assert_eq!(ack, IpcResponsePayload::Ack);

    if !*shutdown_rx1.borrow() {
        tokio::time::timeout(Duration::from_secs(2), shutdown_rx1.changed())
            .await
            .expect("shutdown watch did not trigger")
            .expect("shutdown watch sender dropped prematurely");
    }
    assert!(*shutdown_rx1.borrow(), "shutdown watch must be true");

    // Shut down server #1 -> client emits Disconnected.
    server1.shutdown().await;
    rt1.shutdown().await;

    let disc = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match notifs.recv().await {
                Some(HostClientNotification::Disconnected) => break true,
                Some(_) => continue,
                None => break false,
            }
        }
    })
    .await
    .expect("Disconnected notification timeout");
    assert!(disc, "client must emit Disconnected when server #1 shuts down");
    assert!(!client.is_connected());
    assert!(client.daemon_pid().is_none());

    // Start server #2 on same config_dir -> client recovers and emits Connected.
    let (rt2, ev_rx2) = start_test_host_runtime(dir.path()).await;
    let (server2, _shutdown_rx2) = HostIpcServer::start(
        dir.path().to_path_buf(),
        Arc::clone(&rt2),
        ev_rx2,
        None,
    )
    .await
    .expect("start server #2");

    client.trigger_reconnect();

    let connected2 = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match notifs.recv().await {
                Some(HostClientNotification::Connected { snapshot, .. }) => break Some(snapshot),
                Some(_) => continue,
                None => break None,
            }
        }
    })
    .await
    .expect("Connected #2 timeout")
    .expect("expected Connected #2 notification");
    assert_eq!(connected2.local_info.device_id, server2.metadata().device_id);
    assert!(client.is_connected());

    let snap_resp = client
        .request(IpcRequest::GetSnapshot)
        .await
        .expect("GetSnapshot after reconnect");
    assert!(matches!(snap_resp, IpcResponsePayload::Snapshot(_)));

    client.shutdown().await;
    server2.shutdown().await;
    rt2.shutdown().await;
}

#[tokio::test]
async fn approval_wakeup_hook_and_hostd_lock_exclusion() {
    let dir = tempdir().unwrap();

    // 1. acquire_hostd_lock prevents concurrent second daemon on same config_dir.
    let lock1 = acquire_hostd_lock(dir.path()).expect("first lock acquisition");
    let err = acquire_hostd_lock(dir.path()).expect_err("second lock must fail");
    assert!(
        matches!(err, HostIpcError::AlreadyRunning),
        "expected AlreadyRunning, got {err:?}"
    );
    drop(lock1);
    let lock2 = acquire_hostd_lock(dir.path()).expect("re-acquire lock after release");
    drop(lock2);

    // 2. approval_wakeup fires ONLY when gui_subscriber_count() == 0.
    let (runtime, _rt_ev_rx) = start_test_host_runtime(dir.path()).await;
    let (ev_tx, ev_rx) = mpsc::channel(64);
    let woken_ids = Arc::new(Mutex::new(Vec::<u64>::new()));
    let wake_notify = Arc::new(Notify::new());

    let hook = {
        let woken_ids = Arc::clone(&woken_ids);
        let wake_notify = Arc::clone(&wake_notify);
        Arc::new(move |req: &HostApprovalRequest| {
            woken_ids.lock().unwrap().push(req.request_id);
            wake_notify.notify_one();
        })
    };

    let (server, _shutdown_rx) = HostIpcServer::start(
        dir.path().to_path_buf(),
        Arc::clone(&runtime),
        ev_rx,
        Some(hook),
    )
    .await
    .expect("start HostIpcServer with approval_wakeup");

    let make_req = |id: u64| HostApprovalRequest {
        request_id: id,
        device_id: DeviceId::from_bytes([id as u8; 32]),
        short_code: format!("CODE-{id}"),
        display_name: format!("Peer-{id}"),
        os_kind: OsKind::MacOS,
        remote_ip: "127.0.0.1".into(),
        expires_in_secs: 60,
        is_trusted_peer: false,
        has_active_session: false,
    };

    // Case A: 0 subscribers -> wakeup hook MUST fire.
    ev_tx
        .send(CoreEvent::HostApprovalRequested(make_req(101)))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), wake_notify.notified())
        .await
        .expect("wakeup hook should fire when gui_subscriber_count == 0");
    assert_eq!(*woken_ids.lock().unwrap(), vec![101]);

    // Case B: CLI subscriber only -> gui_subscriber_count is still 0 -> wakeup hook MUST still fire.
    let (mut cli_conn, _, _, _) =
        HostIpcConnection::connect(dir.path(), IpcClientKind::Cli, true)
            .await
            .expect("connect CLI subscriber");
    assert_eq!(server.gui_subscriber_count(), 0);
    ev_tx
        .send(CoreEvent::HostApprovalRequested(make_req(102)))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), wake_notify.notified())
        .await
        .expect("wakeup hook should still fire with only CLI subscriber");
    let cli_ev = tokio::time::timeout(Duration::from_secs(2), cli_conn.recv_event())
        .await
        .expect("CLI recv_event timeout")
        .expect("CLI should still receive event");
    assert!(matches!(
        cli_ev,
        HostIpcStreamItem::Event(HostIpcEvent::Core(ref ev))
            if matches!(**ev, CoreEvent::HostApprovalRequested(ref r) if r.request_id == 102)
    ));
    assert_eq!(*woken_ids.lock().unwrap(), vec![101, 102]);

    // Case C: DesktopGui subscriber connected -> gui_subscriber_count == 1 -> wakeup hook MUST NOT fire.
    let (mut gui_conn, _, _, _) =
        HostIpcConnection::connect(dir.path(), IpcClientKind::DesktopGui, true)
            .await
            .expect("connect GUI subscriber");
    assert_eq!(server.gui_subscriber_count(), 1);
    ev_tx
        .send(CoreEvent::HostApprovalRequested(make_req(103)))
        .await
        .unwrap();

    let gui_ev = tokio::time::timeout(Duration::from_secs(2), gui_conn.recv_event())
        .await
        .expect("GUI recv_event timeout")
        .expect("GUI should receive HostApprovalRequested");
    assert!(matches!(
        gui_ev,
        HostIpcStreamItem::Event(HostIpcEvent::Core(ref ev))
            if matches!(**ev, CoreEvent::HostApprovalRequested(ref r) if r.request_id == 103)
    ));
    // Give any stray hook invocation a brief window, then confirm it did NOT fire.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        *woken_ids.lock().unwrap(),
        vec![101, 102],
        "approval_wakeup must NOT fire when gui_subscriber_count > 0"
    );

    // Case D: Drop GUI subscriber -> gui_subscriber_count returns to 0 -> hook fires again.
    drop(gui_conn);
    assert!(
        wait_until(Duration::from_secs(2), || server.gui_subscriber_count() == 0).await,
        "gui_subscriber_count should return to 0"
    );
    ev_tx
        .send(CoreEvent::HostApprovalRequested(make_req(104)))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), wake_notify.notified())
        .await
        .expect("wakeup hook should fire again after GUI disconnects");
    assert_eq!(*woken_ids.lock().unwrap(), vec![101, 102, 104]);

    drop(cli_conn);
    server.shutdown().await;
    runtime.shutdown().await;
}

#[tokio::test]
async fn shutdown_does_not_clobber_replacement_metadata_or_socket() {
    let dir = tempdir().unwrap();
    let (runtime, ev_rx) = start_test_host_runtime(dir.path()).await;
    let (server, _shutdown_rx) = HostIpcServer::start(
        dir.path().to_path_buf(),
        Arc::clone(&runtime),
        ev_rx,
        None,
    )
    .await
    .expect("start HostIpcServer");

    // Simulate a replacement daemon having written newer hostd-ipc.json before old shutdown finishes.
    let mut replacement = server.metadata().clone();
    replacement.auth_token = "f".repeat(64);
    replacement.pid = replacement.pid.wrapping_add(1);
    let meta_path = ipc_metadata_path(dir.path());
    write_ipc_metadata_atomic(&meta_path, &replacement).expect("write replacement metadata");

    #[cfg(unix)]
    let sock_path = match &replacement.endpoint {
        IpcEndpoint::Unix(p) => p.clone(),
        other => panic!("expected Unix endpoint on unix, got {other:?}"),
    };

    server.shutdown().await;

    let on_disk = sl_host_ipc::read_ipc_metadata(&meta_path)
        .expect("replacement metadata must not be deleted by old server shutdown");
    assert_eq!(on_disk.auth_token, replacement.auth_token);

    #[cfg(unix)]
    assert!(
        sock_path.exists(),
        "old server shutdown must not unlink Unix socket when replacement owns hostd-ipc.json"
    );

    runtime.shutdown().await;
}

#[tokio::test]
async fn shutdown_daemon_rpc_fires_even_when_client_disconnects_immediately() {
    let dir = tempdir().unwrap();
    let (runtime, ev_rx) = start_test_host_runtime(dir.path()).await;
    let (server, mut shutdown_rx) = HostIpcServer::start(
        dir.path().to_path_buf(),
        Arc::clone(&runtime),
        ev_rx,
        None,
    )
    .await
    .expect("start HostIpcServer");

    let meta = server.metadata().clone();
    let mut stream = connect_raw_endpoint(&meta.endpoint).await;
    write_ipc_frame(
        &mut stream,
        &IpcClientFrame::Auth {
            protocol_version: IPC_PROTOCOL_VERSION,
            auth_token: meta.auth_token.clone(),
            client_kind: IpcClientKind::Cli,
            subscribe_events: false,
        },
    )
    .await
    .expect("send auth");
    let auth_ok: IpcServerFrame = read_ipc_frame(&mut stream)
        .await
        .expect("read AuthOk");
    assert!(matches!(auth_ok, IpcServerFrame::AuthOk { .. }));

    // Send ShutdownDaemon and immediately drop the stream without reading the Ack reply.
    write_ipc_frame(
        &mut stream,
        &IpcClientFrame::Request {
            req_id: 1,
            request: IpcRequest::ShutdownDaemon,
        },
    )
    .await
    .expect("send ShutdownDaemon");
    drop(stream);

    if !*shutdown_rx.borrow() {
        tokio::time::timeout(Duration::from_secs(2), shutdown_rx.changed())
            .await
            .expect("shutdown watch must trigger even when client disconnects immediately")
            .expect("shutdown watch sender dropped prematurely");
    }
    assert!(*shutdown_rx.borrow());

    runtime.shutdown().await;
    server.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn resolve_unix_socket_path_absolutizes_relative_dir_and_applies_sun_len_fallback() {
    use sl_host_ipc::{absolutize_config_dir, resolve_unix_socket_path};

    struct TempDirCleanup(PathBuf);
    impl Drop for TempDirCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let cwd = std::env::current_dir().expect("current_dir");
    let base = tempfile::Builder::new()
        .prefix(".sl-rel-")
        .tempdir_in(&cwd)
        .expect("create tempdir in cwd");
    let base_rel = PathBuf::from(base.path().file_name().expect("tempdir file_name"));
    assert!(!base_rel.is_absolute());

    // 1. Resolving a relative config dir always produces an absolute Unix socket path.
    let short_sock =
        resolve_unix_socket_path(&base_rel).expect("resolve relative unix socket path");
    assert!(
        short_sock.is_absolute(),
        "resolved Unix socket path must be absolute, got {}",
        short_sock.display()
    );
    let _short_cleanup = short_sock
        .to_string_lossy()
        .starts_with("/tmp/sl-")
        .then(|| TempDirCleanup(short_sock.parent().unwrap().to_path_buf()));

    // 2. Build a relative path whose relative `<rel>/run/hostd.sock` fits within 92 bytes,
    //    but whose absolutized `<cwd>/<rel>/run/hostd.sock` exceeds 92 bytes so it MUST
    //    fall back to `/tmp/sl-.../hostd.sock`.
    let mut fallback_rel = base_rel.clone();
    let abs_base_sock_len = absolutize_config_dir(&fallback_rel)
        .join("run")
        .join("hostd.sock")
        .as_os_str()
        .as_encoded_bytes()
        .len();
    if abs_base_sock_len <= 92 {
        let needed = 93 - abs_base_sock_len;
        let seg_len = needed.saturating_sub(1).max(1);
        fallback_rel = fallback_rel.join("d".repeat(seg_len));
    }

    assert!(!fallback_rel.is_absolute());
    let rel_sock_len = fallback_rel
        .join("run")
        .join("hostd.sock")
        .as_os_str()
        .as_encoded_bytes()
        .len();
    assert!(
        rel_sock_len <= 92,
        "test precondition failed: relative socket path should be <= 92 bytes, got {rel_sock_len}"
    );
    let abs_fallback_dir = absolutize_config_dir(&fallback_rel);
    let abs_sock_len = abs_fallback_dir
        .join("run")
        .join("hostd.sock")
        .as_os_str()
        .as_encoded_bytes()
        .len();
    assert!(
        abs_sock_len > 92,
        "test precondition failed: absolutized socket path should exceed 92 bytes, got {abs_sock_len}"
    );

    let fallback_sock = resolve_unix_socket_path(&fallback_rel)
        .expect("resolve relative unix socket path exceeding sun_path when absolutized");
    let _fallback_cleanup = TempDirCleanup(
        fallback_sock
            .parent()
            .expect("fallback socket parent")
            .to_path_buf(),
    );

    assert!(
        fallback_sock.is_absolute(),
        "fallback Unix socket path must be absolute, got {}",
        fallback_sock.display()
    );
    let fallback_str = fallback_sock.to_string_lossy();
    assert!(
        fallback_str.starts_with("/tmp/sl-"),
        "expected /tmp/sl-... fallback for relative path exceeding 92 bytes once absolutized, got {fallback_str}"
    );
    assert!(
        fallback_str.ends_with("/hostd.sock"),
        "expected /hostd.sock suffix, got {fallback_str}"
    );
    assert!(
        fallback_sock.as_os_str().as_encoded_bytes().len() < 96,
        "fallback socket path must be < 96 bytes, got {}",
        fallback_sock.as_os_str().as_encoded_bytes().len()
    );

    // 3. Passing the relative config dir directly to HostIpcServer::start publishes the
    //    absolute fallback endpoint in hostd-ipc.json.
    let (runtime, ev_rx) = start_test_host_runtime(&abs_fallback_dir).await;
    let (server, _shutdown_rx) =
        HostIpcServer::start(fallback_rel.clone(), Arc::clone(&runtime), ev_rx, None)
            .await
            .expect("start HostIpcServer with relative config dir");
    match &server.metadata().endpoint {
        IpcEndpoint::Unix(published) => {
            assert!(published.is_absolute());
            assert_eq!(published, &fallback_sock);
        }
        other => panic!("expected Unix endpoint on unix, got {other:?}"),
    }

    let (conn, _, _, _) = HostIpcConnection::connect(&fallback_rel, IpcClientKind::Cli, false)
        .await
        .expect("connect using relative config dir");
    assert!(matches!(
        conn.request(IpcRequest::GetSnapshot).await.unwrap(),
        IpcResponsePayload::Snapshot(_)
    ));

    drop(conn);
    server.shutdown().await;
    runtime.shutdown().await;
}
