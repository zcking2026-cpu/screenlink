use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sl_core::HostDaemonSnapshot;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tracing::debug;

use crate::paths::ipc_metadata_path;
use crate::protocol::{
    read_ipc_frame, read_ipc_metadata, write_ipc_frame, HostIpcEvent, IpcClientFrame,
    IpcClientKind, IpcEndpoint, IpcRequest, IpcResponsePayload, IpcServerFrame, IPC_AUTH_TIMEOUT,
    IPC_PROTOCOL_VERSION,
};
use crate::HostIpcError;

const CLIENT_WRITE_CHANNEL_CAPACITY: usize = 64;
const CLIENT_EVENT_CHANNEL_CAPACITY: usize = 256;
const CLIENT_NOTIFICATION_CAPACITY: usize = 256;
const IPC_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const IPC_CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const RECONNECT_POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub enum HostIpcStreamItem {
    Event(HostIpcEvent),
    ResyncRequired(Box<HostDaemonSnapshot>),
}

type PendingResponseTx = oneshot::Sender<Result<IpcResponsePayload, String>>;

struct PendingState {
    closed: bool,
    map: HashMap<u64, PendingResponseTx>,
}

struct ConnectionHandle {
    write_tx: mpsc::Sender<IpcClientFrame>,
    pending: Mutex<PendingState>,
    next_req_id: AtomicU64,
    close_tx: watch::Sender<bool>,
}

impl ConnectionHandle {
    fn mark_closed(&self) {
        {
            let mut state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            state.map.clear();
        }
        let _ = self.close_tx.send(true);
    }

    async fn request(&self, request: IpcRequest) -> Result<IpcResponsePayload, HostIpcError> {
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = oneshot::channel();

        {
            let mut state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                return Err(HostIpcError::Disconnected);
            }
            state.map.insert(req_id, resp_tx);
        }

        let frame = IpcClientFrame::Request { req_id, request };
        if self.write_tx.send(frame).await.is_err() {
            let mut state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            state.map.remove(&req_id);
            return Err(HostIpcError::Disconnected);
        }

        match tokio::time::timeout(IPC_RPC_TIMEOUT, resp_rx).await {
            Ok(Ok(Ok(payload))) => Ok(payload),
            Ok(Ok(Err(service_err))) => Err(HostIpcError::Service(service_err)),
            Ok(Err(_)) => Err(HostIpcError::Disconnected),
            Err(_) => {
                let mut state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                state.map.remove(&req_id);
                Err(HostIpcError::Timeout)
            }
        }
    }
}

/// Authenticated single-session IPC connection supporting multiplexed RPCs and optional event
/// streaming.
pub struct HostIpcConnection {
    handle: Arc<ConnectionHandle>,
    event_rx: Option<mpsc::Receiver<HostIpcStreamItem>>,
}

impl HostIpcConnection {
    pub async fn connect(
        config_dir: &Path,
        kind: IpcClientKind,
        subscribe_events: bool,
    ) -> Result<(Self, HostDaemonSnapshot, u32, String), HostIpcError> {
        let meta = read_ipc_metadata(&ipc_metadata_path(config_dir))?;
        if meta.protocol_version != IPC_PROTOCOL_VERSION {
            return Err(HostIpcError::ProtocolMismatch {
                expected: IPC_PROTOCOL_VERSION,
                actual: meta.protocol_version,
            });
        }

        match meta.endpoint {
            IpcEndpoint::Tcp(addr_str) => {
                let addr: SocketAddr = addr_str.parse().map_err(|err| {
                    HostIpcError::InvalidPath(format!("invalid IPC TCP endpoint '{addr_str}': {err}"))
                })?;
                if !addr.ip().is_loopback() {
                    return Err(HostIpcError::InvalidPath(format!(
                        "refusing non-loopback IPC TCP endpoint: {addr}"
                    )));
                }
                let stream = tokio::time::timeout(
                    IPC_AUTH_TIMEOUT,
                    tokio::net::TcpStream::connect(addr),
                )
                .await
                .map_err(|_| HostIpcError::Timeout)?
                .map_err(map_connect_err)?;
                let _ = stream.set_nodelay(true);
                handshake_and_spawn(stream, meta.auth_token, kind, subscribe_events).await
            }
            IpcEndpoint::Unix(path) => {
                #[cfg(unix)]
                {
                    let stream = tokio::time::timeout(
                        IPC_AUTH_TIMEOUT,
                        tokio::net::UnixStream::connect(&path),
                    )
                    .await
                    .map_err(|_| HostIpcError::Timeout)?
                    .map_err(map_connect_err)?;
                    handshake_and_spawn(stream, meta.auth_token, kind, subscribe_events).await
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    Err(HostIpcError::InvalidPath(
                        "Unix domain socket IPC endpoint is not supported on this platform"
                            .to_string(),
                    ))
                }
            }
        }
    }

    pub async fn request(&self, request: IpcRequest) -> Result<IpcResponsePayload, HostIpcError> {
        self.handle.request(request).await
    }

    pub async fn recv_event(&mut self) -> Option<HostIpcStreamItem> {
        match &mut self.event_rx {
            Some(rx) => rx.recv().await,
            None => None,
        }
    }

    pub fn close(&self) {
        self.handle.mark_closed();
    }

    fn rpc_handle(&self) -> Arc<ConnectionHandle> {
        Arc::clone(&self.handle)
    }
}

impl Drop for HostIpcConnection {
    fn drop(&mut self) {
        self.handle.mark_closed();
    }
}

fn map_connect_err(err: std::io::Error) -> HostIpcError {
    match err.kind() {
        ErrorKind::ConnectionRefused
        | ErrorKind::NotFound
        | ErrorKind::AddrNotAvailable
        | ErrorKind::ConnectionAborted => HostIpcError::NotRunning,
        ErrorKind::TimedOut => HostIpcError::Timeout,
        _ => HostIpcError::Io(err),
    }
}

async fn handshake_and_spawn<S>(
    stream: S,
    auth_token: String,
    kind: IpcClientKind,
    subscribe_events: bool,
) -> Result<(HostIpcConnection, HostDaemonSnapshot, u32, String), HostIpcError>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);

    let auth_frame = IpcClientFrame::Auth {
        protocol_version: IPC_PROTOCOL_VERSION,
        auth_token,
        client_kind: kind,
        subscribe_events,
    };
    tokio::time::timeout(IPC_AUTH_TIMEOUT, write_ipc_frame(&mut writer, &auth_frame))
        .await
        .map_err(|_| HostIpcError::Timeout)??;

    let reply: IpcServerFrame =
        tokio::time::timeout(IPC_AUTH_TIMEOUT, read_ipc_frame(&mut reader))
            .await
            .map_err(|_| HostIpcError::Timeout)??;

    let (daemon_pid, binary_version, snapshot) = match reply {
        IpcServerFrame::AuthOk {
            daemon_pid,
            binary_version,
            snapshot,
        } => (daemon_pid, binary_version, *snapshot),
        IpcServerFrame::AuthErr { reason } => return Err(HostIpcError::AuthFailed(reason)),
        _ => {
            return Err(HostIpcError::AuthFailed(
                "unexpected server frame during IPC authentication".to_string(),
            ));
        }
    };

    let (write_tx, mut write_rx) = mpsc::channel::<IpcClientFrame>(CLIENT_WRITE_CHANNEL_CAPACITY);
    let (event_tx, event_rx) = if subscribe_events {
        let (tx, rx) = mpsc::channel::<HostIpcStreamItem>(CLIENT_EVENT_CHANNEL_CAPACITY);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let (close_tx, close_rx) = watch::channel(false);

    let handle = Arc::new(ConnectionHandle {
        write_tx,
        pending: Mutex::new(PendingState {
            closed: false,
            map: HashMap::new(),
        }),
        next_req_id: AtomicU64::new(1),
        close_tx,
    });

    // Writer task
    let writer_handle = Arc::clone(&handle);
    let mut writer_close_rx = close_rx.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                res = writer_close_rx.changed() => {
                    if res.is_err() || *writer_close_rx.borrow() {
                        break;
                    }
                }
                maybe_frame = write_rx.recv() => {
                    let Some(frame) = maybe_frame else {
                        break;
                    };
                    let write_res = tokio::time::timeout(
                        IPC_CLIENT_WRITE_TIMEOUT,
                        write_ipc_frame(&mut writer, &frame),
                    )
                    .await;
                    if !matches!(write_res, Ok(Ok(()))) {
                        break;
                    }
                }
            }
        }
        writer_handle.mark_closed();
        let _ = writer.shutdown().await;
    });

    // Reader task
    let reader_handle = Arc::clone(&handle);
    let mut reader_close_rx = close_rx;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                res = reader_close_rx.changed() => {
                    if res.is_err() || *reader_close_rx.borrow() {
                        break;
                    }
                }
                frame_res = read_ipc_frame::<_, IpcServerFrame>(&mut reader) => {
                    match frame_res {
                        Ok(IpcServerFrame::Response { req_id, result }) => {
                            let tx = {
                                let mut state = reader_handle
                                    .pending
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                state.map.remove(&req_id)
                            };
                            if let Some(tx) = tx {
                                let _ = tx.send(result);
                            }
                        }
                        Ok(IpcServerFrame::Event(ev)) => {
                            if let Some(ref tx) = event_tx {
                                let sent = tokio::select! {
                                    biased;
                                    _ = reader_close_rx.changed() => false,
                                    res = tx.send(HostIpcStreamItem::Event(ev)) => res.is_ok(),
                                };
                                if !sent {
                                    break;
                                }
                            }
                        }
                        Ok(IpcServerFrame::ResyncRequired(snap)) => {
                            if let Some(ref tx) = event_tx {
                                let sent = tokio::select! {
                                    biased;
                                    _ = reader_close_rx.changed() => false,
                                    res = tx.send(HostIpcStreamItem::ResyncRequired(snap)) => res.is_ok(),
                                };
                                if !sent {
                                    break;
                                }
                            }
                        }
                        Ok(IpcServerFrame::AuthOk { .. } | IpcServerFrame::AuthErr { .. }) => {
                            debug!("ignoring unexpected post-handshake auth frame");
                        }
                        Err(_) => break,
                    }
                }
            }
        }
        reader_handle.mark_closed();
    });

    Ok((
        HostIpcConnection { handle, event_rx },
        snapshot,
        daemon_pid,
        binary_version,
    ))
}

#[derive(Clone, Debug)]
pub enum HostClientNotification {
    Connected {
        daemon_pid: u32,
        binary_version: String,
        snapshot: Box<HostDaemonSnapshot>,
    },
    Event(HostIpcEvent),
    Resynced(Box<HostDaemonSnapshot>),
    Disconnected,
}

#[derive(Default)]
struct ClientInner {
    connected: bool,
    daemon_pid: Option<u32>,
    cached_snapshot: Option<HostDaemonSnapshot>,
    active_conn: Option<Arc<ConnectionHandle>>,
    offline_commit_epoch: u64,
    seen_daemon_instances: Vec<u64>,
}

/// Auto-reconnecting persistent IPC client intended for desktop GUI integration.
pub struct HostIpcClient {
    inner: Arc<Mutex<ClientInner>>,
    reconnect_notify: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
    task_handle: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl HostIpcClient {
    pub fn start(config_dir: PathBuf) -> (Self, mpsc::Receiver<HostClientNotification>) {
        let (notif_tx, notif_rx) = mpsc::channel(CLIENT_NOTIFICATION_CAPACITY);
        let inner = Arc::new(Mutex::new(ClientInner::default()));
        let reconnect_notify = Arc::new(Notify::new());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let rt_handle = tokio::runtime::Handle::current();
        let task = rt_handle.spawn(run_persistent_client(
            config_dir,
            Arc::clone(&inner),
            Arc::clone(&reconnect_notify),
            shutdown_rx,
            notif_tx,
        ));

        let client = Self {
            inner,
            reconnect_notify,
            shutdown_tx,
            task_handle: tokio::sync::Mutex::new(Some(task)),
        };

        (client, notif_rx)
    }

    pub fn is_connected(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .connected
    }

    pub fn daemon_pid(&self) -> Option<u32> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .daemon_pid
    }

    pub fn cached_snapshot(&self) -> Option<HostDaemonSnapshot> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cached_snapshot
            .clone()
    }

    pub async fn request(&self, request: IpcRequest) -> Result<IpcResponsePayload, HostIpcError> {
        let handle = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.active_conn.clone()
        };
        let Some(handle) = handle else {
            return Err(HostIpcError::NotRunning);
        };
        let resp = handle.request(request).await?;
        if let IpcResponsePayload::Snapshot(ref snap) = resp {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.connected
                && guard
                    .active_conn
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, &handle))
            {
                guard.cached_snapshot = Some(snap.clone());
            }
        }
        Ok(resp)
    }

    pub fn trigger_reconnect(&self) {
        self.reconnect_notify.notify_one();
    }

    /// Records an offline preference commit performed while the caller holds `hostd.lock`.
    ///
    /// Advances the internal offline epoch so any in-flight handshake that began before the
    /// offline commit is discarded instead of publishing a stale `Connected` snapshot, closes any
    /// lingering pre-offline connection handle, and returns all previously handshaked
    /// `daemon_instance_id`s so queued `Connected` / `HostStateChanged` / `Resynced`
    /// notifications from dead pre-offline daemons can be retired cleanly.
    pub fn note_offline_commit(&self) -> Vec<u64> {
        let (seen, active) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.offline_commit_epoch = guard.offline_commit_epoch.saturating_add(1);
            guard.connected = false;
            guard.daemon_pid = None;
            guard.cached_snapshot = None;
            (guard.seen_daemon_instances.clone(), guard.active_conn.take())
        };
        if let Some(conn) = active {
            conn.mark_closed();
        }
        seen
    }

    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        self.reconnect_notify.notify_one();
        let active = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.connected = false;
            guard.daemon_pid = None;
            guard.cached_snapshot = None;
            guard.active_conn.take()
        };
        if let Some(conn) = active {
            conn.mark_closed();
        }
        let handle = self.task_handle.lock().await.take();
        if let Some(task) = handle {
            let _ = task.await;
        }
    }
}

impl Drop for HostIpcClient {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        self.reconnect_notify.notify_one();
        if let Ok(mut guard) = self.inner.lock() {
            guard.connected = false;
            guard.daemon_pid = None;
            guard.cached_snapshot = None;
            if let Some(conn) = guard.active_conn.take() {
                conn.mark_closed();
            }
        }
    }
}

async fn run_persistent_client(
    config_dir: PathBuf,
    inner: Arc<Mutex<ClientInner>>,
    reconnect_notify: Arc<Notify>,
    mut shutdown_rx: watch::Receiver<bool>,
    notif_tx: mpsc::Sender<HostClientNotification>,
) {
    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let connect_start_epoch = inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .offline_commit_epoch;

        let connect_res = tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            res = HostIpcConnection::connect(&config_dir, IpcClientKind::DesktopGui, true) => res,
        };

        match connect_res {
            Ok((mut conn, snapshot, daemon_pid, binary_version)) => {
                let superseded_by_offline_commit = {
                    let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.offline_commit_epoch != connect_start_epoch {
                        true
                    } else {
                        if snapshot.daemon_instance_id != 0
                            && !guard
                                .seen_daemon_instances
                                .contains(&snapshot.daemon_instance_id)
                        {
                            if guard.seen_daemon_instances.len() >= 256 {
                                guard.seen_daemon_instances.remove(0);
                            }
                            guard.seen_daemon_instances.push(snapshot.daemon_instance_id);
                        }
                        guard.connected = true;
                        guard.daemon_pid = Some(daemon_pid);
                        guard.cached_snapshot = Some(snapshot.clone());
                        guard.active_conn = Some(conn.rpc_handle());
                        false
                    }
                };
                if superseded_by_offline_commit {
                    conn.close();
                    continue;
                }

                if !send_notification(
                    &notif_tx,
                    &mut shutdown_rx,
                    HostClientNotification::Connected {
                        daemon_pid,
                        binary_version,
                        snapshot: Box::new(snapshot),
                    },
                )
                .await
                {
                    conn.close();
                    clear_client_inner(&inner);
                    break;
                }

                let mut receiver_dropped = false;
                loop {
                    tokio::select! {
                        biased;
                        res = shutdown_rx.changed() => {
                            if res.is_err() || *shutdown_rx.borrow() {
                                conn.close();
                                break;
                            }
                        }
                        maybe_item = conn.recv_event() => {
                            match maybe_item {
                                Some(HostIpcStreamItem::Event(ev)) => {
                                    if let HostIpcEvent::HostStateChanged(ref snap) = ev {
                                        let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                                        guard.cached_snapshot = Some(snap.as_ref().clone());
                                    }
                                    if !send_notification(
                                        &notif_tx,
                                        &mut shutdown_rx,
                                        HostClientNotification::Event(ev),
                                    )
                                    .await
                                    {
                                        receiver_dropped = true;
                                        conn.close();
                                        break;
                                    }
                                }
                                Some(HostIpcStreamItem::ResyncRequired(snap)) => {
                                    {
                                        let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
                                        guard.cached_snapshot = Some(snap.as_ref().clone());
                                    }
                                    if !send_notification(
                                        &notif_tx,
                                        &mut shutdown_rx,
                                        HostClientNotification::Resynced(snap),
                                    )
                                    .await
                                    {
                                        receiver_dropped = true;
                                        conn.close();
                                        break;
                                    }
                                }
                                None => break,
                            }
                        }
                    }
                }

                clear_client_inner(&inner);

                if receiver_dropped || *shutdown_rx.borrow() {
                    break;
                }

                if !send_notification(
                    &notif_tx,
                    &mut shutdown_rx,
                    HostClientNotification::Disconnected,
                )
                .await
                {
                    break;
                }
            }
            Err(err) => {
                debug!(%err, "HostIpcClient connect attempt failed; waiting before retry");
            }
        }

        // Wait up to RECONNECT_POLL_INTERVAL unless woken early by trigger_reconnect() or shutdown.
        tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = reconnect_notify.notified() => {}
            _ = tokio::time::sleep(RECONNECT_POLL_INTERVAL) => {}
        }
    }

    clear_client_inner(&inner);
}

fn clear_client_inner(inner: &Arc<Mutex<ClientInner>>) {
    let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
    guard.connected = false;
    guard.daemon_pid = None;
    guard.cached_snapshot = None;
    guard.active_conn = None;
}

async fn send_notification(
    tx: &mpsc::Sender<HostClientNotification>,
    shutdown_rx: &mut watch::Receiver<bool>,
    notification: HostClientNotification,
) -> bool {
    if *shutdown_rx.borrow() {
        return false;
    }
    tokio::select! {
        biased;
        changed = shutdown_rx.changed() => match changed {
            Ok(()) => !*shutdown_rx.borrow(),
            Err(_) => false,
        },
        res = tx.send(notification) => res.is_ok(),
    }
}
