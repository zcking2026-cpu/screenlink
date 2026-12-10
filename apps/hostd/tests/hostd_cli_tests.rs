use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use sl_capture::{evaluate_permission_report, MockCapturer, MockCursorCapturer};
use sl_clipboard::MockClipboard;
use sl_core::{AppPreferences, HostDaemonRuntime, HostRuntimeHooks, SystemClock};
use sl_host_ipc::paths::{acquire_hostd_lock, ipc_metadata_path};
use sl_host_ipc::{
    read_ipc_metadata, write_ipc_metadata_atomic, HostIpcServer, IpcEndpoint, IpcMetadata,
};
use sl_identity::{TrustedPeerRecord, TrustedPeerStore};
use sl_input::MockInjector;
use sl_protocol::{DeviceId, DisplayInfo, OsKind, PermissionReport};
use tempfile::tempdir;

fn hostd_bin() -> &'static str {
    env!("CARGO_BIN_EXE_screenlink-hostd")
}

fn hostd_cmd() -> Command {
    let mut cmd = Command::new(hostd_bin());
    cmd.env_remove("SCREENLINK_CONFIG_DIR");
    cmd.env_remove("SCREENLINK_DESKTOP_BIN");
    cmd
}

fn prepare_isolated_config_dir(dir: &Path) {
    let prefs = AppPreferences::for_test(dir);
    prefs
        .save(&dir.join("preferences.json"))
        .expect("write test preferences.json with ephemeral ports");
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn id(&self) -> u32 {
        self.child.as_ref().expect("child present").id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.as_mut().expect("child present").try_wait()
    }

    fn wait_with_timeout(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = self.try_wait().expect("try_wait child") {
                self.child = None;
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        None
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn run_with_timeout(mut cmd: Command, timeout: Duration) -> Output {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn screenlink-hostd command");
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait().expect("poll command").is_some() {
            return child.wait_with_output().expect("collect command output");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let out = child.wait_with_output().expect("collect timed-out output");
            panic!(
                "screenlink-hostd command timed out after {timeout:?}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn hostd_smoke_check_exits_zero_and_cleans_up_ipc_metadata() {
    let dir = tempdir().expect("tempdir");
    prepare_isolated_config_dir(dir.path());

    let mut cmd = hostd_cmd();
    cmd.arg("run")
        .arg("--config-dir")
        .arg(dir.path())
        .arg("--smoke-check");
    let out = run_with_timeout(cmd, Duration::from_secs(10));

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "smoke check failed (status={:?})\nstdout: {stdout}\nstderr: {stderr}",
        out.status
    );
    assert!(
        stdout.contains("SCREENLINK_HOSTD_SMOKE_OK"),
        "expected SCREENLINK_HOSTD_SMOKE_OK in stdout, got: {stdout}"
    );
    assert!(
        !ipc_metadata_path(dir.path()).exists(),
        "hostd-ipc.json must be cleaned up on exit"
    );
}

#[test]
fn hostd_lifecycle_status_set_accepting_duplicate_lock_and_stop() {
    let dir = tempdir().expect("tempdir");
    prepare_isolated_config_dir(dir.path());

    let mut daemon_cmd = hostd_cmd();
    daemon_cmd
        .arg("run")
        .arg("--config-dir")
        .arg(dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut daemon = ChildGuard::new(daemon_cmd.spawn().expect("spawn background hostd"));
    let daemon_pid = daemon.id();

    // Poll until hostd-ipc.json appears (up to 5 s).
    let meta_path = ipc_metadata_path(dir.path());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !meta_path.is_file() {
        if let Some(early_status) = daemon.try_wait().expect("poll daemon") {
            panic!("background hostd exited unexpectedly before ready: {early_status:?}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {} to appear",
            meta_path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // 1. status --json
    let mut status_cmd = hostd_cmd();
    status_cmd
        .arg("status")
        .arg("--config-dir")
        .arg(dir.path())
        .arg("--json");
    let status_out = run_with_timeout(status_cmd, Duration::from_secs(5));
    assert!(
        status_out.status.success(),
        "status --json failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_json: Value =
        serde_json::from_slice(&status_out.stdout).expect("valid status --json output");
    assert_eq!(status_json["daemon_running"], Value::Bool(true));
    assert_eq!(status_json["pid"].as_u64(), Some(daemon_pid as u64));
    assert!(
        status_json["short_code"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "expected non-empty short_code in status JSON: {status_json}"
    );
    assert!(
        status_json["autostart_installed"].is_boolean(),
        "expected boolean autostart_installed in status JSON: {status_json}"
    );
    assert!(
        status_json["service_mechanism"].is_string(),
        "expected string service_mechanism in status JSON: {status_json}"
    );
    let host_active = status_json["host_active"].as_bool().unwrap_or(false);

    // 2. Duplicate daemon invocation fails promptly due to hostd.lock.
    let mut dup_cmd = hostd_cmd();
    dup_cmd.arg("run").arg("--config-dir").arg(dir.path());
    let dup_out = run_with_timeout(dup_cmd, Duration::from_secs(5));
    assert!(
        !dup_out.status.success(),
        "second daemon instance must exit non-zero"
    );
    let dup_stderr = String::from_utf8_lossy(&dup_out.stderr).to_ascii_lowercase();
    assert!(
        dup_stderr.contains("already running"),
        "expected clear already-running message, got: {dup_stderr}"
    );

    // 3. trust list --json -> []
    let mut trust_cmd = hostd_cmd();
    trust_cmd
        .arg("trust")
        .arg("list")
        .arg("--config-dir")
        .arg(dir.path())
        .arg("--json");
    let trust_out = run_with_timeout(trust_cmd, Duration::from_secs(5));
    assert!(
        trust_out.status.success(),
        "trust list failed: {}",
        String::from_utf8_lossy(&trust_out.stderr)
    );
    let trust_json: Value = serde_json::from_slice(&trust_out.stdout).expect("valid trust JSON");
    assert_eq!(trust_json, serde_json::json!([]));

    // 4. approve list --json -> []
    let mut approve_cmd = hostd_cmd();
    approve_cmd
        .arg("approve")
        .arg("list")
        .arg("--config-dir")
        .arg(dir.path())
        .arg("--json");
    let approve_out = run_with_timeout(approve_cmd, Duration::from_secs(5));
    assert!(
        approve_out.status.success(),
        "approve list failed: {}",
        String::from_utf8_lossy(&approve_out.stderr)
    );
    let approve_json: Value =
        serde_json::from_slice(&approve_out.stdout).expect("valid approve JSON");
    assert_eq!(approve_json, serde_json::json!([]));

    // 5. set-accepting off
    let mut set_off_cmd = hostd_cmd();
    set_off_cmd
        .arg("set-accepting")
        .arg("off")
        .arg("--config-dir")
        .arg(dir.path());
    let set_off_out = run_with_timeout(set_off_cmd, Duration::from_secs(5));
    if host_active {
        assert!(
            set_off_out.status.success(),
            "set-accepting off failed when host_active=true: {}",
            String::from_utf8_lossy(&set_off_out.stderr)
        );

        let mut status2_cmd = hostd_cmd();
        status2_cmd
            .arg("status")
            .arg("--config-dir")
            .arg(dir.path())
            .arg("--json");
        let status2_out = run_with_timeout(status2_cmd, Duration::from_secs(5));
        assert!(status2_out.status.success());
        let status2_json: Value =
            serde_json::from_slice(&status2_out.stdout).expect("valid status JSON after toggle");
        assert_eq!(status2_json["accepting_connections"], Value::Bool(false));
    } else {
        assert!(
            !set_off_out.status.success(),
            "set-accepting off must exit non-zero when host_active=false"
        );
        assert!(
            daemon.try_wait().expect("poll daemon").is_none(),
            "daemon must remain running after permission-gated set-accepting error"
        );
    }

    // 6. stop -> daemon exits cleanly with code 0 within 3 s and hostd-ipc.json is deleted.
    let mut stop_cmd = hostd_cmd();
    stop_cmd.arg("stop").arg("--config-dir").arg(dir.path());
    let stop_out = run_with_timeout(stop_cmd, Duration::from_secs(5));
    assert!(
        stop_out.status.success(),
        "stop command failed: {}",
        String::from_utf8_lossy(&stop_out.stderr)
    );

    let exit_status = daemon
        .wait_with_timeout(Duration::from_secs(3))
        .expect("daemon must exit within 3 s after stop");
    assert!(
        exit_status.success(),
        "daemon must exit with code 0, got: {exit_status:?}"
    );
    assert!(
        !meta_path.exists(),
        "hostd-ipc.json must be deleted after daemon shutdown"
    );
}

#[test]
fn hostd_trust_list_and_revoke_work_offline_when_daemon_stopped() {
    let dir = tempdir().expect("tempdir");
    prepare_isolated_config_dir(dir.path());

    let peer_id = DeviceId::from_bytes([0x42; 32]);
    let mut store = TrustedPeerStore::load(dir.path().join("trusted_peers.json")).unwrap();
    store
        .trust(TrustedPeerRecord {
            device_id: peer_id.clone(),
            display_name: "Offline Peer".to_string(),
            os_kind: OsKind::Windows,
            trusted_at_unix: 1_700_000_000,
            last_connected_at_unix: 1_700_000_100,
            last_ip: "192.168.1.99".to_string(),
        })
        .unwrap();

    let mut list_cmd = hostd_cmd();
    list_cmd
        .arg("trust")
        .arg("list")
        .arg("--config-dir")
        .arg(dir.path())
        .arg("--json");
    let list_out = run_with_timeout(list_cmd, Duration::from_secs(5));
    assert!(
        list_out.status.success(),
        "offline trust list failed: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let peers: Value = serde_json::from_slice(&list_out.stdout).expect("valid trust JSON");
    assert_eq!(peers.as_array().map(|a| a.len()), Some(1));
    assert_eq!(peers[0]["device_id"].as_str(), Some(peer_id.as_str()));

    let mut revoke_cmd = hostd_cmd();
    revoke_cmd
        .arg("trust")
        .arg("revoke")
        .arg(peer_id.as_str())
        .arg("--config-dir")
        .arg(dir.path());
    let revoke_out = run_with_timeout(revoke_cmd, Duration::from_secs(5));
    assert!(
        revoke_out.status.success(),
        "offline trust revoke failed: {}",
        String::from_utf8_lossy(&revoke_out.stderr)
    );

    let mut list2_cmd = hostd_cmd();
    list2_cmd
        .arg("trust")
        .arg("list")
        .arg("--config-dir")
        .arg(dir.path())
        .arg("--json");
    let list2_out = run_with_timeout(list2_cmd, Duration::from_secs(5));
    assert!(list2_out.status.success());
    let peers_after: Value = serde_json::from_slice(&list2_out.stdout).expect("valid trust JSON");
    assert_eq!(peers_after, serde_json::json!([]));
}

#[test]
fn hostd_trust_revoke_refuses_offline_mutation_while_hostd_lock_is_held() {
    let dir = tempdir().expect("tempdir");
    prepare_isolated_config_dir(dir.path());

    let peer_id = DeviceId::from_bytes([0x55; 32]);
    let trusted_path = dir.path().join("trusted_peers.json");
    let mut store = TrustedPeerStore::load(trusted_path.clone()).expect("load trusted peers");
    store
        .trust(TrustedPeerRecord {
            device_id: peer_id.clone(),
            display_name: "Race Window Peer".to_string(),
            os_kind: OsKind::Linux,
            trusted_at_unix: 1_700_000_000,
            last_connected_at_unix: 1_700_000_200,
            last_ip: "192.168.1.120".to_string(),
        })
        .expect("trust peer");
    let before_bytes = std::fs::read(&trusted_path).expect("read trusted_peers.json before");

    // Simulate a daemon that holds hostd.lock during startup/shutdown with no hostd-ipc.json ready.
    let lock = acquire_hostd_lock(dir.path()).expect("acquire hostd.lock");
    assert!(
        !ipc_metadata_path(dir.path()).exists(),
        "hostd-ipc.json must be absent for startup/shutdown race test"
    );

    let mut revoke_cmd = hostd_cmd();
    revoke_cmd
        .arg("trust")
        .arg("revoke")
        .arg(peer_id.as_str())
        .arg("--config-dir")
        .arg(dir.path());
    let revoke_out = run_with_timeout(revoke_cmd, Duration::from_secs(5));
    assert!(
        !revoke_out.status.success(),
        "trust revoke must fail when hostd.lock is held and IPC is unreachable"
    );
    let stderr = String::from_utf8_lossy(&revoke_out.stderr);
    assert!(
        stderr.contains("hostd.lock is held") && stderr.to_ascii_lowercase().contains("retry"),
        "expected clear retryable lock error, got stderr: {stderr}"
    );

    let after_bytes = std::fs::read(&trusted_path).expect("read trusted_peers.json after");
    assert_eq!(
        after_bytes, before_bytes,
        "trusted_peers.json must remain untouched while hostd.lock is held"
    );
    let reloaded = TrustedPeerStore::load(trusted_path.clone()).expect("reload trusted peers");
    assert!(
        reloaded.is_trusted(&peer_id),
        "peer must remain trusted on disk when revoke fails due to held lock"
    );

    // Releasing the lock allows offline revoke to succeed cleanly.
    drop(lock);
    let mut retry_cmd = hostd_cmd();
    retry_cmd
        .arg("trust")
        .arg("revoke")
        .arg(peer_id.as_str())
        .arg("--config-dir")
        .arg(dir.path());
    let retry_out = run_with_timeout(retry_cmd, Duration::from_secs(5));
    assert!(
        retry_out.status.success(),
        "trust revoke should succeed once hostd.lock is released: {}",
        String::from_utf8_lossy(&retry_out.stderr)
    );
    let reloaded_after = TrustedPeerStore::load(trusted_path).expect("reload after revoke");
    assert!(!reloaded_after.is_trusted(&peer_id));
}

#[test]
fn hostd_help_version_stopped_status_and_invalid_args() {
    let dir = tempdir().expect("tempdir");

    let mut help_cmd = hostd_cmd();
    help_cmd.arg("--help");
    let help_out = run_with_timeout(help_cmd, Duration::from_secs(5));
    assert!(help_out.status.success());
    let help_text = String::from_utf8_lossy(&help_out.stdout);
    assert!(help_text.contains("screenlink-hostd"));
    assert!(help_text.contains("set-accepting"));
    assert!(help_text.contains("recheck-permissions"));

    let mut ver_cmd = hostd_cmd();
    ver_cmd.arg("--version");
    let ver_out = run_with_timeout(ver_cmd, Duration::from_secs(5));
    assert!(ver_out.status.success());
    assert!(String::from_utf8_lossy(&ver_out.stdout).starts_with("screenlink-hostd "));

    let mut bad_cmd = hostd_cmd();
    bad_cmd.arg("--not-a-valid-flag");
    let bad_out = run_with_timeout(bad_cmd, Duration::from_secs(5));
    assert!(!bad_out.status.success());
    assert!(String::from_utf8_lossy(&bad_out.stderr).contains("unknown option"));

    // status --json on an isolated stopped config dir reports daemon_running=false cleanly.
    let mut status_cmd = hostd_cmd();
    status_cmd
        .arg("--config-dir")
        .arg(dir.path())
        .arg("status")
        .arg("--json");
    let status_out = run_with_timeout(status_cmd, Duration::from_secs(5));
    assert!(status_out.status.success());
    let status_json: Value = serde_json::from_slice(&status_out.stdout).expect("valid JSON");
    assert_eq!(status_json["daemon_running"], Value::Bool(false));
    assert!(status_json["pid"].is_null());

    // approve list requires a running daemon.
    let mut approve_cmd = hostd_cmd();
    approve_cmd
        .arg("approve")
        .arg("list")
        .arg("--config-dir")
        .arg(dir.path());
    let approve_out = run_with_timeout(approve_cmd, Duration::from_secs(5));
    assert!(!approve_out.status.success());
    assert!(String::from_utf8_lossy(&approve_out.stderr)
        .to_ascii_lowercase()
        .contains("not running"));
}

#[test]
fn hostd_service_start_restart_stop_do_not_hang_redirected_stdout() {
    struct ServiceStopGuard(std::path::PathBuf);
    impl Drop for ServiceStopGuard {
        fn drop(&mut self) {
            let mut cmd = hostd_cmd();
            cmd.arg("service")
                .arg("stop")
                .arg("--config-dir")
                .arg(&self.0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = cmd.status();
        }
    }

    let dir = tempdir().expect("tempdir");
    prepare_isolated_config_dir(dir.path());
    let _guard = ServiceStopGuard(dir.path().to_path_buf());

    let mut start_cmd = hostd_cmd();
    start_cmd
        .arg("service")
        .arg("start")
        .arg("--config-dir")
        .arg(dir.path())
        .arg("--json");
    let start_out = run_with_timeout(start_cmd, Duration::from_secs(15));
    assert!(
        start_out.status.success(),
        "service start failed: stderr={}",
        String::from_utf8_lossy(&start_out.stderr)
    );
    let start_json: Value = serde_json::from_slice(&start_out.stdout).expect("start JSON");
    assert_eq!(start_json["daemon_running"], Value::Bool(true));
    let pid1 = start_json["daemon_pid"]
        .as_u64()
        .expect("daemon_pid after start");

    let mut restart_cmd = hostd_cmd();
    restart_cmd
        .arg("service")
        .arg("restart")
        .arg("--config-dir")
        .arg(dir.path())
        .arg("--json");
    let restart_out = run_with_timeout(restart_cmd, Duration::from_secs(15));
    assert!(
        restart_out.status.success(),
        "service restart failed: stderr={}",
        String::from_utf8_lossy(&restart_out.stderr)
    );
    let restart_json: Value = serde_json::from_slice(&restart_out.stdout).expect("restart JSON");
    assert_eq!(restart_json["daemon_running"], Value::Bool(true));
    let pid2 = restart_json["daemon_pid"]
        .as_u64()
        .expect("daemon_pid after restart");
    assert_ne!(pid1, pid2, "restart must launch a fresh daemon process");

    let mut stop_cmd = hostd_cmd();
    stop_cmd
        .arg("service")
        .arg("stop")
        .arg("--config-dir")
        .arg(dir.path())
        .arg("--json");
    let stop_out = run_with_timeout(stop_cmd, Duration::from_secs(15));
    assert!(
        stop_out.status.success(),
        "service stop failed: stderr={}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    let stop_json: Value = serde_json::from_slice(&stop_out.stdout).expect("stop JSON");
    assert_eq!(stop_json["daemon_running"], Value::Bool(false));
    assert!(stop_json["daemon_pid"].is_null());
    assert!(
        !ipc_metadata_path(dir.path()).exists(),
        "hostd-ipc.json must be cleaned up after service stop"
    );
}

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

async fn run_cmd_async(cmd: Command, timeout: Duration) -> Output {
    tokio::task::spawn_blocking(move || run_with_timeout(cmd, timeout))
        .await
        .expect("join blocking screenlink-hostd command")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hostd_status_and_service_status_propagate_ipc_errors_and_held_lock() {
    // 1. Confirmed absent daemon (empty dir): both `status --json` and `service status --json`
    //    exit 0 with `daemon_running: false`.
    let empty_dir = tempdir().expect("tempdir empty");

    let mut status_empty = hostd_cmd();
    status_empty
        .arg("status")
        .arg("--config-dir")
        .arg(empty_dir.path())
        .arg("--json");
    let status_empty_out = run_cmd_async(status_empty, Duration::from_secs(5)).await;
    assert!(
        status_empty_out.status.success(),
        "status --json on empty dir should exit 0: stderr={}",
        String::from_utf8_lossy(&status_empty_out.stderr)
    );
    let status_empty_json: Value =
        serde_json::from_slice(&status_empty_out.stdout).expect("valid status JSON");
    assert_eq!(status_empty_json["daemon_running"], Value::Bool(false));
    assert!(status_empty_json["pid"].is_null());

    let mut svc_empty = hostd_cmd();
    svc_empty
        .arg("service")
        .arg("status")
        .arg("--config-dir")
        .arg(empty_dir.path())
        .arg("--json");
    let svc_empty_out = run_cmd_async(svc_empty, Duration::from_secs(5)).await;
    assert!(
        svc_empty_out.status.success(),
        "service status --json on empty dir should exit 0: stderr={}",
        String::from_utf8_lossy(&svc_empty_out.stderr)
    );
    let svc_empty_json: Value =
        serde_json::from_slice(&svc_empty_out.stdout).expect("valid service status JSON");
    assert_eq!(svc_empty_json["daemon_running"], Value::Bool(false));
    assert!(svc_empty_json["daemon_pid"].is_null());

    // 2. Incompatible protocol_version in hostd-ipc.json -> both commands fail non-zero with
    //    protocol mismatch error.
    let mismatch_dir = tempdir().expect("tempdir mismatch");
    let mismatch_meta = IpcMetadata {
        protocol_version: 999,
        pid: std::process::id(),
        started_at_unix_ms: 1_700_000_000_000,
        endpoint: IpcEndpoint::Tcp("127.0.0.1:1".to_string()),
        auth_token: "test-token".to_string(),
        device_id: DeviceId::from_bytes([0x11; 32]),
        binary_version: "0.1.0".to_string(),
    };
    write_ipc_metadata_atomic(&ipc_metadata_path(mismatch_dir.path()), &mismatch_meta)
        .expect("write protocol mismatch metadata");

    let mut status_mismatch = hostd_cmd();
    status_mismatch
        .arg("status")
        .arg("--config-dir")
        .arg(mismatch_dir.path());
    let status_mismatch_out = run_cmd_async(status_mismatch, Duration::from_secs(5)).await;
    assert!(
        !status_mismatch_out.status.success(),
        "status must exit non-zero on IPC protocol mismatch"
    );
    let status_mismatch_err = String::from_utf8_lossy(&status_mismatch_out.stderr).to_ascii_lowercase();
    assert!(
        status_mismatch_err.contains("protocol version mismatch"),
        "expected protocol version mismatch in status stderr, got: {status_mismatch_err}"
    );

    let mut svc_mismatch = hostd_cmd();
    svc_mismatch
        .arg("service")
        .arg("status")
        .arg("--config-dir")
        .arg(mismatch_dir.path());
    let svc_mismatch_out = run_cmd_async(svc_mismatch, Duration::from_secs(5)).await;
    assert!(
        !svc_mismatch_out.status.success(),
        "service status must exit non-zero on IPC protocol mismatch"
    );
    let svc_mismatch_err = String::from_utf8_lossy(&svc_mismatch_out.stderr).to_ascii_lowercase();
    assert!(
        svc_mismatch_err.contains("protocol version mismatch"),
        "expected protocol version mismatch in service status stderr, got: {svc_mismatch_err}"
    );

    // 3. Real HostIpcServer with overwritten wrong auth_token -> both commands fail non-zero with
    //    authentication failure error.
    let auth_dir = tempdir().expect("tempdir auth");
    let auth_prefs = AppPreferences::for_test(auth_dir.path());
    let (runtime, ev_rx) = HostDaemonRuntime::start_with_hooks(
        auth_dir.path().to_path_buf(),
        auth_prefs,
        HostRuntimeHooks {
            os_kind: OsKind::current(),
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
                    Box::new(MockCapturer::new(default_displays())),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(MockClipboard::new()),
                ))
            }),
        },
    )
    .await
    .expect("start mock HostDaemonRuntime for auth test");
    let runtime = Arc::new(runtime);
    let (server, _shutdown_rx) = HostIpcServer::start(
        auth_dir.path().to_path_buf(),
        Arc::clone(&runtime),
        ev_rx,
        None,
    )
    .await
    .expect("start HostIpcServer for auth test");

    let meta_path = ipc_metadata_path(auth_dir.path());
    let mut bad_auth_meta = read_ipc_metadata(&meta_path).expect("read live ipc metadata");
    bad_auth_meta.auth_token = format!("{}-wrong", bad_auth_meta.auth_token);
    write_ipc_metadata_atomic(&meta_path, &bad_auth_meta)
        .expect("overwrite hostd-ipc.json with wrong auth token");

    let mut status_auth = hostd_cmd();
    status_auth
        .arg("status")
        .arg("--config-dir")
        .arg(auth_dir.path());
    let status_auth_out = run_cmd_async(status_auth, Duration::from_secs(5)).await;
    assert!(
        !status_auth_out.status.success(),
        "status must exit non-zero on IPC auth failure"
    );
    let status_auth_err = String::from_utf8_lossy(&status_auth_out.stderr).to_ascii_lowercase();
    assert!(
        status_auth_err.contains("authentication failed"),
        "expected authentication failure in status stderr, got: {status_auth_err}"
    );

    let mut svc_auth = hostd_cmd();
    svc_auth
        .arg("service")
        .arg("status")
        .arg("--config-dir")
        .arg(auth_dir.path());
    let svc_auth_out = run_cmd_async(svc_auth, Duration::from_secs(5)).await;
    assert!(
        !svc_auth_out.status.success(),
        "service status must exit non-zero on IPC auth failure"
    );
    let svc_auth_err = String::from_utf8_lossy(&svc_auth_out.stderr).to_ascii_lowercase();
    assert!(
        svc_auth_err.contains("authentication failed"),
        "expected authentication failure in service status stderr, got: {svc_auth_err}"
    );

    server.shutdown().await;
    runtime.shutdown().await;

    // 4. Held hostd.lock without reachable IPC -> both commands fail non-zero mentioning
    //    hostd.lock / unreachable IPC.
    let lock_dir = tempdir().expect("tempdir lock");
    let lock = acquire_hostd_lock(lock_dir.path()).expect("acquire hostd.lock");
    assert!(
        !ipc_metadata_path(lock_dir.path()).exists(),
        "hostd-ipc.json must be absent for held-lock test"
    );

    let mut status_lock = hostd_cmd();
    status_lock
        .arg("status")
        .arg("--config-dir")
        .arg(lock_dir.path());
    let status_lock_out = run_cmd_async(status_lock, Duration::from_secs(5)).await;
    assert!(
        !status_lock_out.status.success(),
        "status must exit non-zero when hostd.lock is held and IPC is unreachable"
    );
    let status_lock_err = String::from_utf8_lossy(&status_lock_out.stderr).to_ascii_lowercase();
    assert!(
        status_lock_err.contains("hostd.lock") && status_lock_err.contains("unreachable"),
        "expected hostd.lock + unreachable IPC error in status stderr, got: {status_lock_err}"
    );

    let mut svc_lock = hostd_cmd();
    svc_lock
        .arg("service")
        .arg("status")
        .arg("--config-dir")
        .arg(lock_dir.path());
    let svc_lock_out = run_cmd_async(svc_lock, Duration::from_secs(5)).await;
    assert!(
        !svc_lock_out.status.success(),
        "service status must exit non-zero when hostd.lock is held and IPC is unreachable"
    );
    let svc_lock_err = String::from_utf8_lossy(&svc_lock_out.stderr).to_ascii_lowercase();
    assert!(
        svc_lock_err.contains("hostd.lock")
            || (svc_lock_err.contains("lock")
                && (svc_lock_err.contains("unreachable") || svc_lock_err.contains("ipc"))),
        "expected hostd.lock / unreachable IPC error in service status stderr, got: {svc_lock_err}"
    );

    drop(lock);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hostd_recheck_permissions_hot_starts_host_in_place_via_cli() {
    // Rechecking permissions when no daemon is running fails with a clear message.
    let stopped_dir = tempdir().expect("tempdir stopped");
    let mut stopped_cmd = hostd_cmd();
    stopped_cmd
        .arg("recheck-permissions")
        .arg("--config-dir")
        .arg(stopped_dir.path());
    let stopped_out = run_cmd_async(stopped_cmd, Duration::from_secs(5)).await;
    assert!(
        !stopped_out.status.success(),
        "recheck-permissions must fail when daemon is not running"
    );
    assert!(
        String::from_utf8_lossy(&stopped_out.stderr)
            .to_ascii_lowercase()
            .contains("not running"),
        "expected clear not-running error, got: {}",
        String::from_utf8_lossy(&stopped_out.stderr)
    );

    // Start a permission-gated HostDaemonRuntime + HostIpcServer with mock backends.
    let dir = tempdir().expect("tempdir gated");
    let granted = Arc::new(AtomicBool::new(false));
    let granted_cb = Arc::clone(&granted);
    let (runtime, ev_rx) = HostDaemonRuntime::start_with_hooks(
        dir.path().to_path_buf(),
        AppPreferences::for_test(dir.path()),
        HostRuntimeHooks {
            os_kind: OsKind::MacOS,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(move || {
                let ok = granted_cb.load(Ordering::SeqCst);
                evaluate_permission_report(OsKind::MacOS, ok, ok, None)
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
    let runtime = Arc::new(runtime);
    let (server, _shutdown_rx) =
        HostIpcServer::start(dir.path().to_path_buf(), Arc::clone(&runtime), ev_rx, None)
            .await
            .expect("start HostIpcServer");

    // 1. Before granting permissions: daemon is running, host_active=false, quic_port=0.
    let mut status_before_cmd = hostd_cmd();
    status_before_cmd
        .arg("status")
        .arg("--config-dir")
        .arg(dir.path())
        .arg("--json");
    let status_before_out = run_cmd_async(status_before_cmd, Duration::from_secs(5)).await;
    assert!(
        status_before_out.status.success(),
        "status --json before recheck failed: {}",
        String::from_utf8_lossy(&status_before_out.stderr)
    );
    let status_before: Value =
        serde_json::from_slice(&status_before_out.stdout).expect("valid status JSON before");
    assert_eq!(status_before["daemon_running"], Value::Bool(true));
    assert_eq!(status_before["host_active"], Value::Bool(false));
    assert_eq!(status_before["quic_port"].as_u64(), Some(0));
    assert_eq!(
        status_before["permissions"]["screen_recording_granted"],
        Value::Bool(false)
    );
    assert_eq!(
        status_before["permissions"]["accessibility_granted"],
        Value::Bool(false)
    );
    let pid_before = status_before["pid"].as_u64().expect("daemon pid before");

    // 2. Grant permissions and trigger live in-place recovery via `recheck-permissions --json`.
    granted.store(true, Ordering::SeqCst);

    let mut recheck_json_cmd = hostd_cmd();
    recheck_json_cmd
        .arg("recheck-permissions")
        .arg("--config-dir")
        .arg(dir.path())
        .arg("--json");
    let recheck_json_out = run_cmd_async(recheck_json_cmd, Duration::from_secs(5)).await;
    assert!(
        recheck_json_out.status.success(),
        "recheck-permissions --json failed: {}",
        String::from_utf8_lossy(&recheck_json_out.stderr)
    );
    let report_json: Value =
        serde_json::from_slice(&recheck_json_out.stdout).expect("valid permissions JSON");
    assert_eq!(report_json["screen_recording_granted"], Value::Bool(true));
    assert_eq!(report_json["accessibility_granted"], Value::Bool(true));
    assert_eq!(report_json["wayland_host_blocked"], Value::Bool(false));
    assert!(report_json["guidance"].is_null());

    // Also verify human-readable output format.
    let mut recheck_human_cmd = hostd_cmd();
    recheck_human_cmd
        .arg("recheck-permissions")
        .arg("--config-dir")
        .arg(dir.path());
    let recheck_human_out = run_cmd_async(recheck_human_cmd, Duration::from_secs(5)).await;
    assert!(
        recheck_human_out.status.success(),
        "recheck-permissions human output failed: {}",
        String::from_utf8_lossy(&recheck_human_out.stderr)
    );
    let recheck_stdout = String::from_utf8_lossy(&recheck_human_out.stdout);
    assert!(
        recheck_stdout.contains("Screen Recording: granted")
            && recheck_stdout.contains("Accessibility: granted"),
        "unexpected human-readable recheck-permissions stdout: {recheck_stdout}"
    );

    // 3. Re-check status: SAME pid, now host_active=true and quic_port > 0!
    let mut status_after_cmd = hostd_cmd();
    status_after_cmd
        .arg("status")
        .arg("--config-dir")
        .arg(dir.path())
        .arg("--json");
    let status_after_out = run_cmd_async(status_after_cmd, Duration::from_secs(5)).await;
    assert!(
        status_after_out.status.success(),
        "status --json after recheck failed: {}",
        String::from_utf8_lossy(&status_after_out.stderr)
    );
    let status_after: Value =
        serde_json::from_slice(&status_after_out.stdout).expect("valid status JSON after");
    assert_eq!(status_after["daemon_running"], Value::Bool(true));
    assert_eq!(
        status_after["pid"].as_u64(),
        Some(pid_before),
        "recheck-permissions must recover in-place without changing daemon pid"
    );
    assert_eq!(status_after["host_active"], Value::Bool(true));
    assert!(
        status_after["quic_port"].as_u64().is_some_and(|p| p > 0),
        "expected bound quic_port > 0 after permission recovery, got: {status_after}"
    );
    assert_eq!(
        status_after["permissions"]["screen_recording_granted"],
        Value::Bool(true)
    );
    assert_eq!(
        status_after["permissions"]["accessibility_granted"],
        Value::Bool(true)
    );

    server.shutdown().await;
    runtime.shutdown().await;
}


