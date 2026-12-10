use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sl_core::{CoreEvent, HostApprovalRequest, HostDaemonRuntime, TransferItemState};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::paths::{absolutize_config_dir, ipc_metadata_path};
use crate::protocol::{
    constant_time_eq, read_ipc_frame, read_ipc_metadata, write_ipc_frame,
    write_ipc_metadata_atomic, HostIpcEvent, IpcClientFrame, IpcClientKind, IpcEndpoint,
    IpcMetadata, IpcRequest, IpcResponsePayload, IpcServerFrame, IPC_AUTH_TIMEOUT,
    IPC_PROTOCOL_VERSION,
};
use crate::HostIpcError;

const SUBSCRIBER_CHANNEL_CAPACITY: usize = 256;
const NOISY_EVENT_RESERVE_CAPACITY: usize = 32;
const RPC_RESPONSE_CHANNEL_CAPACITY: usize = 64;
const IPC_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_JOIN_GRACE: Duration = Duration::from_secs(2);

pub type ApprovalWakeupHook = Arc<dyn Fn(&HostApprovalRequest) + Send + Sync>;

struct OutgoingRpcFrame {
    frame: IpcServerFrame,
    flushed: Option<oneshot::Sender<()>>,
}

struct SubscriberHandle {
    event_tx: mpsc::Sender<HostIpcEvent>,
    needs_resync: Arc<AtomicBool>,
    resync_notify: Arc<Notify>,
}

struct ServerShared {
    runtime: Arc<HostDaemonRuntime>,
    auth_token: String,
    daemon_pid: u32,
    binary_version: String,
    subscribers: Mutex<HashMap<u64, SubscriberHandle>>,
    next_subscriber_id: AtomicU64,
    gui_subscriber_count: AtomicUsize,
    approval_wakeup: Option<ApprovalWakeupHook>,
    daemon_shutdown_tx: watch::Sender<bool>,
    client_tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl ServerShared {
    fn register_subscriber(
        self: &Arc<Self>,
    ) -> (
        SubscriberGuard,
        mpsc::Receiver<HostIpcEvent>,
        Arc<AtomicBool>,
        Arc<Notify>,
    ) {
        let id = self.next_subscriber_id.fetch_add(1, Ordering::Relaxed);
        let (event_tx, event_rx) = mpsc::channel(SUBSCRIBER_CHANNEL_CAPACITY);
        let needs_resync = Arc::new(AtomicBool::new(false));
        let resync_notify = Arc::new(Notify::new());

        let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subs.insert(
            id,
            SubscriberHandle {
                event_tx,
                needs_resync: Arc::clone(&needs_resync),
                resync_notify: Arc::clone(&resync_notify),
            },
        );
        drop(subs);

        let guard = SubscriberGuard {
            shared: Arc::clone(self),
            id,
        };
        (guard, event_rx, needs_resync, resync_notify)
    }

    fn broadcast_event(&self, event: HostIpcEvent) {
        let noisy = is_noisy_event(&event);
        let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        let mut dead_ids = Vec::new();

        for (&id, sub) in subs.iter() {
            if sub.needs_resync.load(Ordering::Acquire) {
                sub.resync_notify.notify_one();
                continue;
            }
            if noisy && sub.event_tx.capacity() <= NOISY_EVENT_RESERVE_CAPACITY {
                continue;
            }
            match sub.event_tx.try_send(event.clone()) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    sub.needs_resync.store(true, Ordering::Release);
                    sub.resync_notify.notify_one();
                }
                Err(TrySendError::Closed(_)) => {
                    dead_ids.push(id);
                }
            }
        }

        for id in dead_ids {
            subs.remove(&id);
        }
    }

    fn track_client_task(&self, handle: JoinHandle<()>) {
        let mut tasks = self.client_tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.retain(|h| !h.is_finished());
        tasks.push(handle);
    }
}

struct SubscriberGuard {
    shared: Arc<ServerShared>,
    id: u64,
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        let mut subs = self
            .shared
            .subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        subs.remove(&self.id);
    }
}

struct GuiSubscriberGuard {
    shared: Arc<ServerShared>,
}

impl GuiSubscriberGuard {
    fn new(shared: Arc<ServerShared>) -> Self {
        shared.gui_subscriber_count.fetch_add(1, Ordering::AcqRel);
        Self { shared }
    }
}

impl Drop for GuiSubscriberGuard {
    fn drop(&mut self) {
        self.shared
            .gui_subscriber_count
            .fetch_sub(1, Ordering::AcqRel);
    }
}

fn is_noisy_event(event: &HostIpcEvent) -> bool {
    match event {
        HostIpcEvent::Core(core_ev) => match core_ev.as_ref() {
            CoreEvent::TransferProgress(p) => matches!(
                p.state,
                TransferItemState::Queued | TransferItemState::Active
            ),
            CoreEvent::TelemetryUpdated { .. } | CoreEvent::CursorShapeUpdated(_) => true,
            _ => false,
        },
        HostIpcEvent::HostStateChanged(_) => false,
    }
}

/// Authenticated local IPC server wrapping [`HostDaemonRuntime`].
pub struct HostIpcServer {
    config_dir: PathBuf,
    metadata: IpcMetadata,
    bound_socket_id: Option<(u64, u64)>,
    shared: Arc<ServerShared>,
    stop_tx: watch::Sender<bool>,
    accept_task: Option<JoinHandle<()>>,
    broadcast_task: Option<JoinHandle<()>>,
}

impl HostIpcServer {
    pub async fn start(
        config_dir: PathBuf,
        runtime: Arc<HostDaemonRuntime>,
        event_rx: mpsc::Receiver<CoreEvent>,
        approval_wakeup: Option<ApprovalWakeupHook>,
    ) -> Result<(Self, watch::Receiver<bool>), HostIpcError> {
        let config_dir = absolutize_config_dir(&config_dir);
        std::fs::create_dir_all(&config_dir)?;

        let auth_token = hex::encode(rand::random::<[u8; 32]>());
        let daemon_pid = std::process::id();
        let binary_version = env!("CARGO_PKG_VERSION").to_string();
        let started_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let device_id = runtime.local_device_info().device_id;

        let (listener, endpoint, bound_socket_id) = bind_platform_listener(&config_dir).await?;

        let metadata = IpcMetadata {
            protocol_version: IPC_PROTOCOL_VERSION,
            pid: daemon_pid,
            started_at_unix_ms,
            endpoint: endpoint.clone(),
            auth_token: auth_token.clone(),
            device_id,
            binary_version: binary_version.clone(),
        };

        let meta_path = ipc_metadata_path(&config_dir);
        if let Err(err) = write_ipc_metadata_atomic(&meta_path, &metadata) {
            cleanup_unix_socket(&endpoint, bound_socket_id);
            return Err(err);
        }

        let (daemon_shutdown_tx, daemon_shutdown_rx) = watch::channel(false);
        let (stop_tx, stop_rx) = watch::channel(false);

        let shared = Arc::new(ServerShared {
            runtime,
            auth_token,
            daemon_pid,
            binary_version,
            subscribers: Mutex::new(HashMap::new()),
            next_subscriber_id: AtomicU64::new(1),
            gui_subscriber_count: AtomicUsize::new(0),
            approval_wakeup,
            daemon_shutdown_tx,
            client_tasks: Mutex::new(Vec::new()),
        });

        let broadcast_task = tokio::spawn(run_event_broadcaster(
            Arc::clone(&shared),
            event_rx,
            stop_rx.clone(),
        ));
        let accept_task = tokio::spawn(run_accept_loop(
            listener,
            Arc::clone(&shared),
            stop_rx,
        ));

        let server = Self {
            config_dir,
            metadata,
            bound_socket_id,
            shared,
            stop_tx,
            accept_task: Some(accept_task),
            broadcast_task: Some(broadcast_task),
        };

        Ok((server, daemon_shutdown_rx))
    }

    pub fn metadata(&self) -> &IpcMetadata {
        &self.metadata
    }

    pub fn gui_subscriber_count(&self) -> usize {
        self.shared.gui_subscriber_count.load(Ordering::Acquire)
    }

    pub async fn shutdown(mut self) {
        let _ = self.stop_tx.send(true);

        if let Some(handle) = self.accept_task.take() {
            await_or_abort(handle, SHUTDOWN_JOIN_GRACE).await;
        }
        if let Some(handle) = self.broadcast_task.take() {
            await_or_abort(handle, SHUTDOWN_JOIN_GRACE).await;
        }

        let client_handles = {
            let mut tasks = self
                .shared
                .client_tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *tasks)
        };
        for handle in client_handles {
            await_or_abort(handle, SHUTDOWN_JOIN_GRACE).await;
        }

        // Only remove hostd-ipc.json and our Unix socket if the on-disk metadata still belongs
        // to this server instance, so a replacement daemon's active metadata/socket are never
        // unlinked during shutdown.
        let meta_path = ipc_metadata_path(&self.config_dir);
        let owns_on_disk_files = read_ipc_metadata(&meta_path)
            .map(|on_disk| {
                constant_time_eq(
                    on_disk.auth_token.as_bytes(),
                    self.metadata.auth_token.as_bytes(),
                )
            })
            .unwrap_or(false);

        if owns_on_disk_files {
            let _ = std::fs::remove_file(&meta_path);
            cleanup_unix_socket(&self.metadata.endpoint, self.bound_socket_id);
        }
    }
}

impl Drop for HostIpcServer {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(true);
        if let Some(handle) = self.accept_task.take() {
            handle.abort();
        }
        if let Some(handle) = self.broadcast_task.take() {
            handle.abort();
        }
        let mut tasks = self
            .shared
            .client_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for handle in tasks.drain(..) {
            handle.abort();
        }
    }
}

async fn await_or_abort(mut handle: JoinHandle<()>, grace: Duration) {
    if tokio::time::timeout(grace, &mut handle).await.is_err() {
        handle.abort();
        let _ = handle.await;
    }
}

fn cleanup_unix_socket(endpoint: &IpcEndpoint, expected_id: Option<(u64, u64)>) {
    #[cfg(unix)]
    if let IpcEndpoint::Unix(path) = endpoint {
        use std::os::unix::fs::MetadataExt;
        if let Some((expected_dev, expected_ino)) = expected_id {
            if let Ok(meta) = std::fs::symlink_metadata(path) {
                if meta.dev() == expected_dev && meta.ino() == expected_ino {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (endpoint, expected_id);
}

#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
enum SocketProbeOutcome {
    AlreadyRunning,
    StaleDeadSocket,
}

/// Classifies the outcome of probing an existing Unix domain socket with a bounded connect.
///
/// Only definitive dead-socket errors (`ConnectionRefused`, `NotFound`) permit unlinking;
/// timeouts and `WouldBlock` are treated as an active busy daemon (`AlreadyRunning`), and
/// unexpected I/O errors (e.g. `PermissionDenied`) are propagated without touching the file.
#[cfg_attr(not(unix), allow(dead_code))]
fn classify_unix_socket_probe(
    probe_result: Result<std::io::Result<()>, tokio::time::error::Elapsed>,
) -> Result<SocketProbeOutcome, std::io::Error> {
    match probe_result {
        Ok(Ok(())) | Err(_) => Ok(SocketProbeOutcome::AlreadyRunning),
        Ok(Err(err)) => match err.kind() {
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound => {
                Ok(SocketProbeOutcome::StaleDeadSocket)
            }
            std::io::ErrorKind::WouldBlock => Ok(SocketProbeOutcome::AlreadyRunning),
            _ => Err(err),
        },
    }
}

#[cfg(unix)]
type PlatformListener = tokio::net::UnixListener;
#[cfg(not(unix))]
type PlatformListener = tokio::net::TcpListener;

#[cfg(unix)]
async fn bind_platform_listener(
    config_dir: &std::path::Path,
) -> Result<(PlatformListener, IpcEndpoint, Option<(u64, u64)>), HostIpcError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

    let sock_path = crate::paths::resolve_unix_socket_path(config_dir)?;
    if let Ok(meta) = std::fs::symlink_metadata(&sock_path) {
        if meta.file_type().is_symlink() {
            return Err(HostIpcError::InvalidPath(format!(
                "refusing to bind Unix socket over symlink: {}",
                sock_path.display()
            )));
        }
        if meta.file_type().is_socket() {
            let probe_res = tokio::time::timeout(
                Duration::from_millis(250),
                tokio::net::UnixStream::connect(&sock_path),
            )
            .await
            .map(|res| res.map(|_live_stream| ()));

            match classify_unix_socket_probe(probe_res)? {
                SocketProbeOutcome::AlreadyRunning => return Err(HostIpcError::AlreadyRunning),
                SocketProbeOutcome::StaleDeadSocket => match std::fs::remove_file(&sock_path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                },
            }
        } else {
            return Err(HostIpcError::InvalidPath(format!(
                "non-socket entry exists at {}",
                sock_path.display()
            )));
        }
    }

    let listener = tokio::net::UnixListener::bind(&sock_path)?;
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;
    let bound_meta = std::fs::symlink_metadata(&sock_path)?;
    Ok((
        listener,
        IpcEndpoint::Unix(sock_path),
        Some((bound_meta.dev(), bound_meta.ino())),
    ))
}

#[cfg(not(unix))]
async fn bind_platform_listener(
    _config_dir: &std::path::Path,
) -> Result<(PlatformListener, IpcEndpoint, Option<(u64, u64)>), HostIpcError> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    Ok((listener, IpcEndpoint::Tcp(addr.to_string()), None))
}

async fn run_accept_loop(
    listener: PlatformListener,
    shared: Arc<ServerShared>,
    mut stop_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        #[cfg(not(unix))]
                        let _ = stream.set_nodelay(true);

                        let shared_clone = Arc::clone(&shared);
                        let stop_clone = stop_rx.clone();
                        let task = tokio::spawn(async move {
                            handle_connection(stream, shared_clone, stop_clone).await;
                        });
                        shared.track_client_task(task);
                    }
                    Err(err) => {
                        warn!(%err, "IPC listener accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

async fn run_event_broadcaster(
    shared: Arc<ServerShared>,
    mut event_rx: mpsc::Receiver<CoreEvent>,
    mut stop_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            maybe_ev = event_rx.recv() => {
                let Some(ev) = maybe_ev else {
                    break;
                };
                if let CoreEvent::HostApprovalRequested(ref req) = ev {
                    if shared.gui_subscriber_count.load(Ordering::Acquire) == 0 {
                        if let Some(ref hook) = shared.approval_wakeup {
                            hook(req);
                        }
                    }
                }
                shared.broadcast_event(HostIpcEvent::Core(Box::new(ev)));
            }
        }
    }
}

async fn handle_connection<S>(
    stream: S,
    shared: Arc<ServerShared>,
    mut stop_rx: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);

    // 1. Authenticate within IPC_AUTH_TIMEOUT.
    let auth_frame = tokio::select! {
        biased;
        _ = stop_rx.changed() => return,
        res = tokio::time::timeout(IPC_AUTH_TIMEOUT, read_ipc_frame::<_, IpcClientFrame>(&mut reader)) => {
            match res {
                Ok(Ok(frame)) => frame,
                Ok(Err(err)) => {
                    debug!(%err, "IPC client disconnected or sent malformed auth frame");
                    return;
                }
                Err(_) => {
                    let _ = write_frame_with_timeout(
                        &mut writer,
                        &IpcServerFrame::AuthErr {
                            reason: "authentication timed out".to_string(),
                        },
                    )
                    .await;
                    let _ = writer.shutdown().await;
                    return;
                }
            }
        }
    };

    let (client_kind, subscribe_events) = match auth_frame {
        IpcClientFrame::Auth {
            protocol_version,
            auth_token,
            client_kind,
            subscribe_events,
        } => {
            if protocol_version != IPC_PROTOCOL_VERSION {
                let _ = write_frame_with_timeout(
                    &mut writer,
                    &IpcServerFrame::AuthErr {
                        reason: format!(
                            "protocol version mismatch: expected {IPC_PROTOCOL_VERSION}, got {protocol_version}"
                        ),
                    },
                )
                .await;
                let _ = writer.shutdown().await;
                return;
            }
            if !constant_time_eq(auth_token.as_bytes(), shared.auth_token.as_bytes()) {
                let _ = write_frame_with_timeout(
                    &mut writer,
                    &IpcServerFrame::AuthErr {
                        reason: "invalid authentication token".to_string(),
                    },
                )
                .await;
                let _ = writer.shutdown().await;
                return;
            }
            (client_kind, subscribe_events)
        }
        IpcClientFrame::Request { .. } => {
            let _ = write_frame_with_timeout(
                &mut writer,
                &IpcServerFrame::AuthErr {
                    reason: "expected Auth frame before Request".to_string(),
                },
            )
            .await;
            let _ = writer.shutdown().await;
            return;
        }
    };

    // 2. Register subscriber & RAII GUI subscriber count BEFORE taking snapshot so no events
    //    emitted during snapshot hydration are missed and gui_subscriber_count is immediately live.
    let _gui_guard = (client_kind == IpcClientKind::DesktopGui && subscribe_events)
        .then(|| GuiSubscriberGuard::new(Arc::clone(&shared)));
    let (_sub_guard, event_rx, needs_resync, resync_notify) = if subscribe_events {
        let (guard, rx, flag, notify) = shared.register_subscriber();
        (Some(guard), Some(rx), Some(flag), Some(notify))
    } else {
        (None, None, None, None)
    };

    let initial_snapshot = shared.runtime.snapshot().await;
    let auth_ok = IpcServerFrame::AuthOk {
        daemon_pid: shared.daemon_pid,
        binary_version: shared.binary_version.clone(),
        snapshot: Box::new(initial_snapshot),
    };
    if write_frame_with_timeout(&mut writer, &auth_ok)
        .await
        .is_err()
    {
        return;
    }

    // 3. Run writer task and reader loop concurrently.
    let (rpc_tx, rpc_rx) = mpsc::channel::<OutgoingRpcFrame>(RPC_RESPONSE_CHANNEL_CAPACITY);
    let (conn_close_tx, mut conn_close_rx) = watch::channel(false);

    let writer_handle = tokio::spawn(run_client_writer(
        writer,
        rpc_rx,
        event_rx,
        needs_resync,
        resync_notify,
        Arc::clone(&shared),
        stop_rx.clone(),
        conn_close_tx.clone(),
    ));

    loop {
        tokio::select! {
            biased;
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            res = conn_close_rx.changed() => {
                if res.is_err() || *conn_close_rx.borrow() {
                    break;
                }
            }
            frame_res = read_ipc_frame::<_, IpcClientFrame>(&mut reader) => {
                match frame_res {
                    Ok(IpcClientFrame::Request { req_id, request }) => {
                        let is_shutdown_daemon = matches!(request, IpcRequest::ShutdownDaemon);
                        let result = dispatch_request(&shared, request).await;
                        let (flushed_tx, flushed_rx) = if is_shutdown_daemon {
                            let (tx, rx) = oneshot::channel();
                            (Some(tx), Some(rx))
                        } else {
                            (None, None)
                        };
                        let outgoing = OutgoingRpcFrame {
                            frame: IpcServerFrame::Response { req_id, result },
                            flushed: flushed_tx,
                        };
                        let send_ok = tokio::select! {
                            biased;
                            _ = stop_rx.changed() => false,
                            _ = conn_close_rx.changed() => false,
                            res = rpc_tx.send(outgoing) => res.is_ok(),
                        };
                        if let Some(flushed_rx) = flushed_rx {
                            if send_ok {
                                // Flush the Ack frame onto the socket BEFORE notifying daemon
                                // shutdown so an immediate `server.shutdown()` cannot race ahead
                                // of the reply.
                                let _ = tokio::time::timeout(IPC_WRITE_TIMEOUT, flushed_rx).await;
                            }
                            let _ = shared.daemon_shutdown_tx.send(true);
                        }
                        if !send_ok {
                            break;
                        }
                    }
                    Ok(IpcClientFrame::Auth { .. }) => {
                        warn!("IPC client sent duplicate Auth frame; closing connection");
                        break;
                    }
                    Err(HostIpcError::Disconnected) => break,
                    Err(err) => {
                        debug!(%err, "IPC client read error; closing connection");
                        break;
                    }
                }
            }
        }
    }

    let _ = conn_close_tx.send(true);
    await_or_abort(writer_handle, Duration::from_millis(250)).await;
    // `_sub_guard` and `_gui_guard` drop here, cleanly decrementing gui_subscriber_count.
}

#[allow(clippy::too_many_arguments)]
async fn run_client_writer<W>(
    mut writer: W,
    mut rpc_rx: mpsc::Receiver<OutgoingRpcFrame>,
    mut event_rx: Option<mpsc::Receiver<HostIpcEvent>>,
    needs_resync: Option<Arc<AtomicBool>>,
    resync_notify: Option<Arc<Notify>>,
    shared: Arc<ServerShared>,
    mut stop_rx: watch::Receiver<bool>,
    conn_close_tx: watch::Sender<bool>,
) where
    W: AsyncWrite + Unpin,
{
    let mut conn_close_rx = conn_close_tx.subscribe();
    let resync_flag = needs_resync.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let resync_notifier = resync_notify.unwrap_or_else(|| Arc::new(Notify::new()));

    loop {
        if *stop_rx.borrow() || *conn_close_rx.borrow() {
            break;
        }

        // Prioritize RPC replies already queued before entering select.
        if let Ok(outgoing) = rpc_rx.try_recv() {
            if write_frame_with_timeout(&mut writer, &outgoing.frame)
                .await
                .is_err()
            {
                break;
            }
            if let Some(tx) = outgoing.flushed {
                let _ = tx.send(());
            }
            continue;
        }

        // If subscriber fell behind, drain stale queued events, reset flag, and send a fresh snapshot.
        if resync_flag.load(Ordering::Acquire) {
            if let Some(ref mut rx) = event_rx {
                while rx.try_recv().is_ok() {}
            }
            resync_flag.store(false, Ordering::SeqCst);
            let snap = shared.runtime.snapshot().await;
            let frame = IpcServerFrame::ResyncRequired(Box::new(snap));
            if write_frame_with_timeout(&mut writer, &frame).await.is_err() {
                break;
            }
            continue;
        }

        let has_events = event_rx.is_some();
        tokio::select! {
            biased;
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            res = conn_close_rx.changed() => {
                if res.is_err() || *conn_close_rx.borrow() {
                    break;
                }
            }
            maybe_rpc = rpc_rx.recv() => {
                match maybe_rpc {
                    Some(outgoing) => {
                        if write_frame_with_timeout(&mut writer, &outgoing.frame).await.is_err() {
                            break;
                        }
                        if let Some(tx) = outgoing.flushed {
                            let _ = tx.send(());
                        }
                    }
                    None => break,
                }
            }
            _ = resync_notifier.notified(), if has_events => {
                // Loop back to the top to execute the resync sequence cleanly.
            }
            maybe_ev = recv_optional_event(&mut event_rx), if has_events => {
                match maybe_ev {
                    Some(ev) => {
                        if resync_flag.load(Ordering::Acquire) {
                            // Loop back to send ResyncRequired instead of stale delta.
                            continue;
                        }
                        if write_frame_with_timeout(&mut writer, &IpcServerFrame::Event(ev))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }

    let _ = conn_close_tx.send(true);
    let _ = writer.shutdown().await;
}

async fn recv_optional_event(
    event_rx: &mut Option<mpsc::Receiver<HostIpcEvent>>,
) -> Option<HostIpcEvent> {
    match event_rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn write_frame_with_timeout<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &IpcServerFrame,
) -> Result<(), HostIpcError> {
    match tokio::time::timeout(IPC_WRITE_TIMEOUT, write_ipc_frame(writer, frame)).await {
        Ok(res) => res,
        Err(_) => Err(HostIpcError::Timeout),
    }
}

async fn dispatch_request(
    shared: &Arc<ServerShared>,
    request: IpcRequest,
) -> Result<IpcResponsePayload, String> {
    match request {
        IpcRequest::GetSnapshot => Ok(IpcResponsePayload::Snapshot(
            shared.runtime.snapshot().await,
        )),
        IpcRequest::ListDiscoveredPeers => Ok(IpcResponsePayload::DiscoveredPeers(
            shared.runtime.list_raw_discovered_peers(),
        )),
        IpcRequest::ListTrustedPeers => Ok(IpcResponsePayload::TrustedPeers(
            shared.runtime.list_trusted_peers().await,
        )),
        IpcRequest::RevokeTrustedPeer { device_id } => {
            let revoked = shared
                .runtime
                .revoke_trusted_peer(device_id)
                .await
                .map_err(|e| e.to_string())?;
            let snap = shared.runtime.snapshot().await;
            shared.broadcast_event(HostIpcEvent::HostStateChanged(Box::new(snap)));
            Ok(IpcResponsePayload::Revoked(revoked))
        }
        IpcRequest::SubmitApproval {
            request_id,
            decision,
        } => {
            shared
                .runtime
                .submit_host_approval(request_id, decision)
                .await
                .map_err(|e| e.to_string())?;
            Ok(IpcResponsePayload::Ack)
        }
        IpcRequest::DisconnectActiveSession => {
            shared
                .runtime
                .disconnect_active_host_session()
                .await
                .map_err(|e| e.to_string())?;
            Ok(IpcResponsePayload::Ack)
        }
        IpcRequest::SetAcceptingConnections { accepting } => {
            shared
                .runtime
                .set_accepting_connections(accepting)
                .await
                .map_err(|e| e.to_string())?;
            let snap = shared.runtime.snapshot().await;
            shared.broadcast_event(HostIpcEvent::HostStateChanged(Box::new(snap)));
            Ok(IpcResponsePayload::Ack)
        }
        IpcRequest::RecheckPermissions => {
            let report = shared
                .runtime
                .recheck_permissions()
                .await
                .map_err(|e| e.to_string())?;
            let snap = shared.runtime.snapshot().await;
            shared.broadcast_event(HostIpcEvent::HostStateChanged(Box::new(snap)));
            Ok(IpcResponsePayload::Permissions(report))
        }
        IpcRequest::OpenPermissionSettings => {
            shared
                .runtime
                .open_permission_settings()
                .map_err(|e| e.to_string())?;
            Ok(IpcResponsePayload::Ack)
        }
        IpcRequest::GetPreferences => Ok(IpcResponsePayload::Preferences(
            shared.runtime.get_preferences(),
        )),
        IpcRequest::UpdatePreferences { prefs } => {
            let (saved, daemon_instance_id, revision) = shared
                .runtime
                .update_preferences_versioned(prefs)
                .await
                .map_err(|e| e.to_string())?;
            let snap = shared.runtime.snapshot().await;
            shared.broadcast_event(HostIpcEvent::HostStateChanged(Box::new(snap)));
            Ok(IpcResponsePayload::PreferencesState {
                prefs: saved,
                daemon_instance_id,
                revision,
            })
        }
        IpcRequest::PatchPreferences { patch } => {
            let (saved, daemon_instance_id, revision) = shared
                .runtime
                .patch_preferences_versioned(patch)
                .await
                .map_err(|e| e.to_string())?;
            let snap = shared.runtime.snapshot().await;
            shared.broadcast_event(HostIpcEvent::HostStateChanged(Box::new(snap)));
            Ok(IpcResponsePayload::PreferencesState {
                prefs: saved,
                daemon_instance_id,
                revision,
            })
        }
        IpcRequest::ShutdownDaemon => {
            // `daemon_shutdown_tx` is triggered by `handle_connection` immediately after the Ack
            // frame has been flushed to the client socket.
            Ok(IpcResponsePayload::Ack)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[tokio::test]
    async fn classify_unix_socket_probe_only_treats_refused_or_not_found_as_stale() {
        assert_eq!(
            classify_unix_socket_probe(Ok(Ok(()))).unwrap(),
            SocketProbeOutcome::AlreadyRunning
        );

        let elapsed = tokio::time::timeout(Duration::from_nanos(1), std::future::pending::<()>())
            .await
            .unwrap_err();
        assert_eq!(
            classify_unix_socket_probe(Err(elapsed)).unwrap(),
            SocketProbeOutcome::AlreadyRunning
        );

        assert_eq!(
            classify_unix_socket_probe(Ok(Err(std::io::Error::new(
                ErrorKind::WouldBlock,
                "backlog full"
            ))))
            .unwrap(),
            SocketProbeOutcome::AlreadyRunning
        );

        assert_eq!(
            classify_unix_socket_probe(Ok(Err(std::io::Error::new(
                ErrorKind::ConnectionRefused,
                "stale socket"
            ))))
            .unwrap(),
            SocketProbeOutcome::StaleDeadSocket
        );

        assert_eq!(
            classify_unix_socket_probe(Ok(Err(std::io::Error::new(
                ErrorKind::NotFound,
                "gone"
            ))))
            .unwrap(),
            SocketProbeOutcome::StaleDeadSocket
        );

        let perm_err = classify_unix_socket_probe(Ok(Err(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "permission denied",
        ))))
        .expect_err("PermissionDenied must propagate without unlinking");
        assert_eq!(perm_err.kind(), ErrorKind::PermissionDenied);
    }
}
