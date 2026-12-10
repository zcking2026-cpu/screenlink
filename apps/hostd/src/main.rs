#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod cli;
mod wakeup;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use sl_core::{
    ActiveIncomingSessionInfo, AppPreferences, HostApprovalDecision, HostDaemonRuntime,
    PortFallbackNotice, TrustedPeerInfo,
};
use sl_host_ipc::client::HostIpcConnection;
use sl_host_ipc::paths;
use sl_host_ipc::protocol::{IpcClientKind, IpcRequest, IpcResponsePayload};
use sl_host_ipc::server::HostIpcServer;
use sl_host_ipc::service::{ServiceManager, ServiceMechanism, ServiceStatus};
use sl_host_ipc::HostIpcError;
use sl_identity::TrustedPeerStore;
use sl_protocol::{DeviceId, PermissionReport};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::cli::{ApproveCommand, CliArgs, Command, ServiceAction, TrustCommand};
use crate::wakeup::build_approval_wakeup_hook;

type DynError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Clone, Debug, Serialize)]
struct HostdStatusOutput {
    config_dir: PathBuf,
    daemon_running: bool,
    pid: Option<u32>,
    binary_version: Option<String>,
    service_mechanism: ServiceMechanism,
    autostart_installed: bool,
    registered_binary_path: Option<PathBuf>,
    expected_binary_path: Option<PathBuf>,
    path_mismatch: bool,
    device_id: Option<DeviceId>,
    short_code: Option<String>,
    display_name: Option<String>,
    host_active: Option<bool>,
    accepting_connections: Option<bool>,
    quic_port: Option<u16>,
    discovery_port: Option<u16>,
    active_incoming_session: Option<ActiveIncomingSessionInfo>,
    pending_approvals: usize,
    trusted_peers: usize,
    permissions: Option<PermissionReport>,
    port_fallback: Option<PortFallbackNotice>,
}

#[cfg(all(windows, not(debug_assertions)))]
fn attach_parent_console_if_needed() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
    };

    // SAFETY: `GetStdHandle` and `AttachConsole` are Win32 console APIs with no pointer
    // preconditions; attaching only when `STD_OUTPUT_HANDLE` is null/invalid keeps piped or
    // redirected stdout handles untouched.
    unsafe {
        let stdout_handle = GetStdHandle(STD_OUTPUT_HANDLE);
        if stdout_handle.is_null() || stdout_handle == INVALID_HANDLE_VALUE {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn main() -> ExitCode {
    let parsed = cli::parse_os_args(std::env::args_os().skip(1));

    #[cfg(all(windows, not(debug_assertions)))]
    {
        let is_background_run = matches!(
            &parsed,
            Ok(CliArgs {
                command: Command::Run { smoke_check: false },
                ..
            })
        );
        if !is_background_run {
            attach_parent_console_if_needed();
        }
    }

    let cli = match parsed {
        Ok(cli) => cli,
        Err(msg) => {
            eprintln!("error: {msg}");
            eprintln!("Run 'screenlink-hostd --help' for usage.");
            return ExitCode::FAILURE;
        }
    };

    match cli.command {
        Command::Help => {
            println!("{}", cli::usage_text());
            let _ = std::io::stdout().flush();
            return ExitCode::SUCCESS;
        }
        Command::Version => {
            println!("screenlink-hostd {}", env!("CARGO_PKG_VERSION"));
            let _ = std::io::stdout().flush();
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    let default_log_level = if matches!(cli.command, Command::Run { .. }) {
        "info"
    } else {
        "warn"
    };
    init_tracing(default_log_level);

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error: failed to initialize async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    match rt.block_on(dispatch_cli(cli)) {
        Ok(()) => {
            let _ = std::io::stdout().flush();
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn init_tracing(default_level: &str) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_level));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn current_exe_opt() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

async fn dispatch_cli(cli: CliArgs) -> Result<(), DynError> {
    let config_dir = paths::resolve_config_dir(cli.config_dir.as_deref());
    match cli.command {
        Command::Run { smoke_check } => run_daemon(config_dir, smoke_check).await,
        Command::Status => run_status(config_dir, cli.json).await,
        Command::Service(action) => run_service(config_dir, action, cli.json).await,
        Command::Trust(cmd) => run_trust(config_dir, cmd, cli.json).await,
        Command::Approve(cmd) => run_approve(config_dir, cmd, cli.json).await,
        Command::SetAccepting { accepting } => run_set_accepting(config_dir, accepting, cli.json).await,
        Command::RecheckPermissions => run_recheck_permissions(config_dir, cli.json).await,
        Command::Stop => run_stop(config_dir, cli.json).await,
        Command::Help | Command::Version => Ok(()),
    }
}

async fn run_daemon(config_dir: PathBuf, smoke_check: bool) -> Result<(), DynError> {
    // Hold `_lock` across the entire daemon lifecycle and drop it only after runtime sockets
    // and IPC metadata have been completely shut down.
    let _lock = paths::acquire_hostd_lock(&config_dir)?;

    let prefs_path = config_dir.join("preferences.json");
    let prefs = AppPreferences::load_or_default(&prefs_path)?;

    let (runtime, event_rx) = HostDaemonRuntime::start(config_dir.clone(), prefs).await?;
    let runtime = Arc::new(runtime);

    let wakeup_hook = build_approval_wakeup_hook(config_dir.clone());
    let (ipc_server, mut shutdown_rx) = match HostIpcServer::start(
        config_dir.clone(),
        Arc::clone(&runtime),
        event_rx,
        Some(wakeup_hook),
    )
    .await
    {
        Ok(pair) => pair,
        Err(err) => {
            runtime.shutdown().await;
            drop(_lock);
            return Err(err.into());
        }
    };

    let info = runtime.local_device_info();
    info!(
        pid = std::process::id(),
        short_code = %info.short_code,
        quic_port = info.quic_port,
        discovery_port = info.discovery_port,
        host_active = info.host_active,
        accepting_connections = info.accepting_connections,
        config_dir = %config_dir.display(),
        "screenlink-hostd started"
    );

    if smoke_check {
        let smoke_res = async {
            let (conn, _snapshot, daemon_pid, _version) =
                HostIpcConnection::connect(&config_dir, IpcClientKind::Cli, false).await?;
            if daemon_pid != std::process::id() {
                conn.close();
                return Err(format!(
                    "smoke check connected to unexpected daemon pid {daemon_pid} (expected {})",
                    std::process::id()
                )
                .into());
            }
            let reply = conn.request(IpcRequest::GetSnapshot).await?;
            conn.close();
            if !matches!(reply, IpcResponsePayload::Snapshot(_)) {
                return Err("smoke check received unexpected IPC response payload".into());
            }
            Ok::<(), DynError>(())
        }
        .await;

        runtime.shutdown().await;
        ipc_server.shutdown().await;
        drop(_lock);

        smoke_res?;
        println!("SCREENLINK_HOSTD_SMOKE_OK");
        std::io::stdout().flush()?;
        return Ok(());
    }

    wait_for_shutdown_signal(&mut shutdown_rx).await;

    info!("shutting down screenlink-hostd");
    runtime.shutdown().await;
    ipc_server.shutdown().await;
    drop(_lock);
    Ok(())
}

async fn wait_for_shutdown_signal(shutdown_rx: &mut watch::Receiver<bool>) {
    let wait_ipc = async {
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            if shutdown_rx.changed().await.is_err() {
                break;
            }
        }
    };

    let wait_ctrl_c = async {
        match tokio::signal::ctrl_c().await {
            Ok(()) => {}
            Err(err) => {
                warn!(%err, "failed to install Ctrl+C handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(unix)]
    let wait_sigterm = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                let _ = sig.recv().await;
            }
            Err(err) => {
                warn!(%err, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let wait_sigterm = std::future::pending::<()>();

    tokio::select! {
        _ = wait_ipc => {
            info!("received IPC shutdown request");
        }
        _ = wait_ctrl_c => {
            info!("received Ctrl+C shutdown signal");
        }
        _ = wait_sigterm => {
            info!("received SIGTERM shutdown signal");
        }
    }
}

async fn run_status(config_dir: PathBuf, json: bool) -> Result<(), DynError> {
    let live = match tokio::time::timeout(
        Duration::from_secs(2),
        HostIpcConnection::connect(&config_dir, IpcClientKind::Cli, false),
    )
    .await
    {
        Ok(Ok((conn, snapshot, pid, binary_version))) => {
            conn.close();
            Some((snapshot, pid, binary_version))
        }
        Ok(Err(HostIpcError::NotRunning)) => {
            if sl_host_ipc::is_hostd_lock_held(&config_dir)? {
                return Err(format!(
                    "host daemon lock is held at {}, but local IPC is unreachable (daemon may be starting, shutting down, or unhealthy)",
                    sl_host_ipc::hostd_lock_path(&config_dir).display()
                )
                .into());
            }
            None
        }
        Ok(Err(err)) => {
            return Err(format!("failed to query host daemon over local IPC: {err}").into());
        }
        Err(_elapsed) => {
            return Err("timed out connecting to host daemon over local IPC".into());
        }
    };

    let service_status = ServiceManager::new(config_dir.clone(), current_exe_opt())
        .status()
        .await;

    let output = match live {
        Some((snapshot, pid, binary_version)) => HostdStatusOutput {
            config_dir,
            daemon_running: true,
            pid: Some(pid),
            binary_version: Some(binary_version),
            service_mechanism: service_status.mechanism,
            autostart_installed: service_status.autostart_installed,
            registered_binary_path: service_status.registered_binary_path,
            expected_binary_path: service_status.expected_binary_path,
            path_mismatch: service_status.path_mismatch,
            device_id: Some(snapshot.local_info.device_id),
            short_code: Some(snapshot.local_info.short_code),
            display_name: Some(snapshot.local_info.display_name),
            host_active: Some(snapshot.local_info.host_active),
            accepting_connections: Some(snapshot.local_info.accepting_connections),
            quic_port: Some(snapshot.local_info.quic_port),
            discovery_port: Some(snapshot.local_info.discovery_port),
            active_incoming_session: snapshot.active_incoming,
            pending_approvals: snapshot.pending_approvals.len(),
            trusted_peers: snapshot.trusted_peers.len(),
            permissions: Some(snapshot.permissions),
            port_fallback: snapshot.port_fallback,
        },
        None => HostdStatusOutput {
            config_dir,
            daemon_running: false,
            pid: None,
            binary_version: None,
            service_mechanism: service_status.mechanism,
            autostart_installed: service_status.autostart_installed,
            registered_binary_path: service_status.registered_binary_path,
            expected_binary_path: service_status.expected_binary_path,
            path_mismatch: service_status.path_mismatch,
            device_id: None,
            short_code: None,
            display_name: None,
            host_active: None,
            accepting_connections: None,
            quic_port: None,
            discovery_port: None,
            active_incoming_session: None,
            pending_approvals: 0,
            trusted_peers: 0,
            permissions: None,
            port_fallback: None,
        },
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        print_human_status(&output);
    }
    Ok(())
}

fn print_human_status(status: &HostdStatusOutput) {
    if status.daemon_running {
        println!(
            "Daemon: running (pid {}, version {})",
            status.pid.unwrap_or_default(),
            status.binary_version.as_deref().unwrap_or("unknown")
        );
    } else {
        println!("Daemon: stopped");
    }
    println!("Config dir: {}", status.config_dir.display());
    println!(
        "Service: {:?} (autostart {})",
        status.service_mechanism,
        if status.autostart_installed {
            "installed"
        } else {
            "not installed"
        }
    );
    if status.path_mismatch {
        println!(
            "Warning: registered autostart binary ({}) differs from current binary ({})",
            status
                .registered_binary_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<none>".to_string()),
            status
                .expected_binary_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<none>".to_string()),
        );
    }
    if status.daemon_running {
        println!(
            "Device: {} (code {})",
            status.display_name.as_deref().unwrap_or("unknown"),
            status.short_code.as_deref().unwrap_or("unknown")
        );
        println!(
            "Host: {} | accepting: {} | quic_port: {} | discovery_port: {}",
            if status.host_active.unwrap_or(false) {
                "active"
            } else {
                "inactive"
            },
            if status.accepting_connections.unwrap_or(false) {
                "on"
            } else {
                "off"
            },
            status.quic_port.unwrap_or_default(),
            status.discovery_port.unwrap_or_default(),
        );
        if let Some(ref session) = status.active_incoming_session {
            println!(
                "Active session: {} ({}) from {}",
                session.display_name, session.device_id, session.remote_ip
            );
        } else {
            println!("Active session: none");
        }
        println!(
            "Pending approvals: {} | Trusted peers: {}",
            status.pending_approvals, status.trusted_peers
        );
        if let Some(ref perms) = status.permissions {
            if let Some(ref guidance) = perms.guidance {
                println!("Permissions guidance: {guidance}");
            }
        }
    }
}

async fn run_service(
    config_dir: PathBuf,
    action: ServiceAction,
    json: bool,
) -> Result<(), DynError> {
    let manager = ServiceManager::new(config_dir, current_exe_opt());
    let status = match action {
        ServiceAction::Install => manager.install().await?,
        ServiceAction::Uninstall => manager.uninstall().await?,
        ServiceAction::Start => manager.start().await?,
        ServiceAction::Stop => manager.stop().await?,
        ServiceAction::Restart => manager.restart().await?,
        ServiceAction::Status => manager.status_checked().await?,
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        print_human_service_status(&status);
    }
    Ok(())
}

fn print_human_service_status(status: &ServiceStatus) {
    println!("Mechanism: {:?}", status.mechanism);
    println!(
        "Autostart: {}",
        if status.autostart_installed {
            "installed"
        } else {
            "not installed"
        }
    );
    if status.daemon_running {
        println!(
            "Daemon: running (pid {})",
            status.daemon_pid.unwrap_or_default()
        );
    } else {
        println!("Daemon: stopped");
    }
    if let Some(ref path) = status.registered_binary_path {
        println!("Registered binary: {}", path.display());
    }
    if let Some(ref path) = status.expected_binary_path {
        println!("Expected binary: {}", path.display());
    }
    if status.path_mismatch {
        println!("Warning: registered autostart binary path does not match current binary");
    }
}

async fn run_trust(config_dir: PathBuf, cmd: TrustCommand, json: bool) -> Result<(), DynError> {
    match cmd {
        TrustCommand::List => {
            let peers = match HostIpcConnection::connect(&config_dir, IpcClientKind::Cli, false)
                .await
            {
                Ok((conn, ..)) => {
                    let reply = conn.request(IpcRequest::ListTrustedPeers).await?;
                    conn.close();
                    match reply {
                        IpcResponsePayload::TrustedPeers(peers) => peers,
                        other => {
                            return Err(
                                format!("unexpected IPC response for trust list: {other:?}").into()
                            );
                        }
                    }
                }
                Err(HostIpcError::NotRunning) => {
                    let store = TrustedPeerStore::load(config_dir.join("trusted_peers.json"))?;
                    store
                        .list()
                        .into_iter()
                        .map(TrustedPeerInfo::from)
                        .collect()
                }
                Err(err) => return Err(err.into()),
            };

            if json {
                println!("{}", serde_json::to_string_pretty(&peers)?);
            } else if peers.is_empty() {
                println!("No trusted peers.");
            } else {
                for peer in peers {
                    println!(
                        "{}  {}  {}  {}",
                        peer.short_code, peer.display_name, peer.device_id, peer.last_ip
                    );
                }
            }
            Ok(())
        }
        TrustCommand::Revoke { device_id } => {
            let revoked = match HostIpcConnection::connect(&config_dir, IpcClientKind::Cli, false)
                .await
            {
                Ok((conn, ..)) => revoke_trusted_peer_via_ipc(conn, device_id.clone()).await?,
                Err(HostIpcError::NotRunning) => match paths::acquire_hostd_lock(&config_dir) {
                    Ok(lock) => {
                        let mut store =
                            TrustedPeerStore::load(config_dir.join("trusted_peers.json"))?;
                        let revoked = store.revoke(&device_id)?;
                        drop(lock);
                        revoked
                    }
                    Err(HostIpcError::AlreadyRunning) => {
                        match HostIpcConnection::connect(&config_dir, IpcClientKind::Cli, false)
                            .await
                        {
                            Ok((conn, ..)) => {
                                revoke_trusted_peer_via_ipc(conn, device_id.clone()).await?
                            }
                            Err(
                                HostIpcError::NotRunning
                                | HostIpcError::Disconnected
                                | HostIpcError::Timeout,
                            ) => {
                                return Err(
                                    "host daemon is starting or shutting down (hostd.lock is held); retry shortly"
                                        .into(),
                                );
                            }
                            Err(err) => return Err(err.into()),
                        }
                    }
                    Err(err) => return Err(err.into()),
                },
                Err(err) => return Err(err.into()),
            };

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "device_id": device_id,
                        "revoked": revoked,
                    }))?
                );
            } else if revoked {
                println!("Revoked trusted peer {device_id}.");
            } else {
                println!("Trusted peer not found: {device_id}.");
            }
            Ok(())
        }
    }
}

async fn revoke_trusted_peer_via_ipc(
    conn: HostIpcConnection,
    device_id: DeviceId,
) -> Result<bool, DynError> {
    let reply = conn
        .request(IpcRequest::RevokeTrustedPeer { device_id })
        .await;
    conn.close();
    match reply? {
        IpcResponsePayload::Revoked(revoked) => Ok(revoked),
        other => Err(format!("unexpected IPC response for trust revoke: {other:?}").into()),
    }
}

async fn run_approve(
    config_dir: PathBuf,
    cmd: ApproveCommand,
    json: bool,
) -> Result<(), DynError> {
    let (conn, ..) = HostIpcConnection::connect(&config_dir, IpcClientKind::Cli, false).await?;
    match cmd {
        ApproveCommand::List => {
            let reply = conn.request(IpcRequest::GetSnapshot).await?;
            conn.close();
            let pending = match reply {
                IpcResponsePayload::Snapshot(snapshot) => snapshot.pending_approvals,
                other => {
                    return Err(
                        format!("unexpected IPC response for approve list: {other:?}").into()
                    );
                }
            };

            if json {
                println!("{}", serde_json::to_string_pretty(&pending)?);
            } else if pending.is_empty() {
                println!("No pending approval requests.");
            } else {
                for req in pending {
                    println!(
                        "#{}  {} ({})  from {}  expires={}s{}",
                        req.request_id,
                        req.display_name,
                        req.short_code,
                        req.remote_ip,
                        req.expires_in_secs,
                        if req.has_active_session {
                            "  [replaces active session]"
                        } else {
                            ""
                        }
                    );
                }
            }
            Ok(())
        }
        ApproveCommand::Respond {
            request_id,
            decision,
        } => {
            let reply = conn
                .request(IpcRequest::SubmitApproval {
                    request_id,
                    decision,
                })
                .await?;
            conn.close();
            if !matches!(reply, IpcResponsePayload::Ack) {
                return Err(format!("unexpected IPC response for approve: {reply:?}").into());
            }

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "request_id": request_id,
                        "decision": decision,
                        "ok": true,
                    }))?
                );
            } else {
                let label = match decision {
                    HostApprovalDecision::Reject => "rejected",
                    HostApprovalDecision::AllowOnce => "allowed once",
                    HostApprovalDecision::AllowAndTrust => "allowed and trusted",
                    HostApprovalDecision::ReplaceActive => "allowed (replacing active session)",
                    HostApprovalDecision::ReplaceActiveAndTrust => {
                        "allowed and trusted (replacing active session)"
                    }
                };
                println!("Approval request #{request_id} {label}.");
            }
            Ok(())
        }
    }
}

async fn run_set_accepting(
    config_dir: PathBuf,
    accepting: bool,
    json: bool,
) -> Result<(), DynError> {
    let (conn, ..) = HostIpcConnection::connect(&config_dir, IpcClientKind::Cli, false).await?;
    let reply = conn
        .request(IpcRequest::SetAcceptingConnections { accepting })
        .await?;
    conn.close();

    if !matches!(reply, IpcResponsePayload::Ack) {
        return Err(format!("unexpected IPC response for set-accepting: {reply:?}").into());
    }

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "accepting_connections": accepting,
                "ok": true,
            }))?
        );
    } else {
        println!(
            "Accepting incoming connections: {}.",
            if accepting { "on" } else { "off" }
        );
    }
    Ok(())
}

async fn run_recheck_permissions(config_dir: PathBuf, json: bool) -> Result<(), DynError> {
    let (conn, ..) = match HostIpcConnection::connect(&config_dir, IpcClientKind::Cli, false).await
    {
        Ok(tuple) => tuple,
        Err(HostIpcError::NotRunning) => {
            return Err(
                "host daemon is not running; start it first before rechecking permissions".into(),
            );
        }
        Err(err) => return Err(err.into()),
    };
    let reply = conn.request(IpcRequest::RecheckPermissions).await;
    conn.close();

    let report = match reply? {
        IpcResponsePayload::Permissions(report) => report,
        other => {
            return Err(
                format!("unexpected IPC response for recheck-permissions: {other:?}").into(),
            );
        }
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "Screen Recording: {}",
            if report.screen_recording_granted {
                "granted"
            } else {
                "missing"
            }
        );
        println!(
            "Accessibility: {}",
            if report.accessibility_granted {
                "granted"
            } else {
                "missing"
            }
        );
        if report.wayland_host_blocked {
            println!("Wayland host capture: blocked (use an X11 session to host)");
        }
        if let Some(ref guidance) = report.guidance {
            println!("Guidance: {guidance}");
        }
    }
    Ok(())
}

async fn run_stop(config_dir: PathBuf, json: bool) -> Result<(), DynError> {
    let manager = ServiceManager::new(config_dir, current_exe_opt());
    let status = manager.stop().await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        println!("Host daemon stopped.");
    }
    Ok(())
}
