use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sl_core::ControllerSession;
use sl_protocol::{
    decode_ws_client_packet, SessionCloseReason, VideoPipelineKind, WsClientPacket,
    SLVF_HEADER_BYTES,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Notify};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, warn};

/// Maximum number of unacknowledged `SLVF` binary frames allowed in flight over the localhost WS.
pub const MAX_WS_INFLIGHT: usize = 2;

/// Maximum number of unacknowledged `SLHV` hardware H.264 access units allowed in flight per generation.
pub const MAX_HW_WS_INFLIGHT: usize = 8;

/// Default orphan deadline after session creation or WS disconnect without an attached WS upgrade.
pub const DEFAULT_ORPHAN_TIMEOUT: Duration = Duration::from_secs(10);

/// Subprotocol prefix accepted in `Sec-WebSocket-Protocol` as an alternative to `?token=<hex>`.
pub const WS_TOKEN_SUBPROTOCOL_PREFIX: &str = "screenlink.token.";

const WS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const WS_CLOSE_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_CLIENT_WS_MESSAGE_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("session not registered in ws bridge: {0}")]
    SessionNotFound(String),
    #[error("window '{caller}' is not authorized to access session '{session_id}'")]
    UnauthorizedWindow { session_id: String, caller: String },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Bridge connection parameters returned to the owning session window via Tauri IPC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBridgeInfo {
    pub session_id: String,
    pub ws_url: String,
    pub ws_token: String,
    pub max_inflight: usize,
}

#[derive(Clone, Debug)]
pub struct WsBridgeConfig {
    pub orphan_timeout: Duration,
    pub allow_dev_origin: bool,
}

impl Default for WsBridgeConfig {
    fn default() -> Self {
        Self {
            orphan_timeout: DEFAULT_ORPHAN_TIMEOUT,
            allow_dev_origin: cfg!(debug_assertions),
        }
    }
}

pub type TeardownCallback = Arc<dyn Fn(String, SessionCloseReason) + Send + Sync>;

/// Session backend abstraction allowing `WsBridgeServer` to drive either a live
/// `sl_core::ControllerSession` or a lightweight mock framebuffer in tests.
pub trait BridgeSessionBackend: Send + Sync {
    fn framebuffer_notify(&self) -> Arc<Notify>;
    fn take_slvf_packet(&self) -> Option<Vec<u8>>;
    fn mark_framebuffer_all_dirty(&self);
    fn record_ws_present_ms(&self, present_ms: f32);
    fn handle_ws_client_packet(
        &self,
        packet: WsClientPacket,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;
    fn is_closed(&self) -> bool;

    fn peek_slhv_generation(&self) -> Option<u32> {
        None
    }

    fn take_slhv_packet(&self) -> Option<(u32, u64, Vec<u8>)> {
        None
    }

    fn on_hw_frame_acked(
        &self,
        _generation: u32,
        _frame_seq: u64,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }

    fn on_hw_bridge_reattach(&self) {}

    fn media_generation_state(&self) -> (u32, Option<u32>, VideoPipelineKind) {
        (0, None, VideoPipelineKind::Tile)
    }

    fn record_present_stats(
        &self,
        _submitted_draw_fps: f32,
        _dropped_frames: u32,
        _decode_ms: f32,
        _present_ms: f32,
    ) {
    }
}

impl BridgeSessionBackend for ControllerSession {
    fn framebuffer_notify(&self) -> Arc<Notify> {
        ControllerSession::framebuffer_notify(self)
    }

    fn take_slvf_packet(&self) -> Option<Vec<u8>> {
        ControllerSession::take_slvf_packet(self)
    }

    fn mark_framebuffer_all_dirty(&self) {
        ControllerSession::mark_framebuffer_all_dirty(self)
    }

    fn record_ws_present_ms(&self, present_ms: f32) {
        ControllerSession::record_ws_present_ms(self, present_ms)
    }

    fn handle_ws_client_packet(
        &self,
        packet: WsClientPacket,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            ControllerSession::handle_ws_client_packet(self, packet)
                .await
                .map_err(|err| err.to_string())
        })
    }

    fn is_closed(&self) -> bool {
        ControllerSession::is_closed(self)
    }

    fn peek_slhv_generation(&self) -> Option<u32> {
        ControllerSession::peek_slhv_generation(self)
    }

    fn take_slhv_packet(&self) -> Option<(u32, u64, Vec<u8>)> {
        ControllerSession::take_slhv_packet(self)
    }

    fn on_hw_frame_acked(
        &self,
        generation: u32,
        frame_seq: u64,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            ControllerSession::on_hw_frame_acked(self, generation, frame_seq)
                .await
                .map_err(|err| err.to_string())
        })
    }

    fn on_hw_bridge_reattach(&self) {
        ControllerSession::on_hw_bridge_reattach(self)
    }

    fn media_generation_state(&self) -> (u32, Option<u32>, VideoPipelineKind) {
        ControllerSession::media_generation_state(self)
    }

    fn record_present_stats(
        &self,
        submitted_draw_fps: f32,
        dropped_frames: u32,
        decode_ms: f32,
        present_ms: f32,
    ) {
        ControllerSession::record_present_stats(
            self,
            submitted_draw_fps,
            dropped_frames,
            decode_ms,
            present_ms,
        )
    }
}

/// Validates the HTTP `Origin` header for the `127.0.0.1` binary WebSocket bridge.
///
/// Accepts Tauri application origins in all builds; accepts the Vite dev origin
/// (`http://localhost:1420`) ONLY when `is_dev == true`.
pub fn is_allowed_origin(origin: &str, is_dev: bool) -> bool {
    match origin {
        "tauri://localhost" | "http://tauri.localhost" | "https://tauri.localhost" => true,
        "http://localhost:1420" => is_dev,
        _ => false,
    }
}

struct ActiveWsConn {
    conn_id: u64,
    shutdown_tx: oneshot::Sender<()>,
}

struct SessionBridgeEntry {
    session_id: String,
    owner_window_label: String,
    backend: Arc<dyn BridgeSessionBackend>,
    on_orphan_teardown: TeardownCallback,
    pending_token: Option<String>,
    token_gen: u64,
    active_conn: Option<ActiveWsConn>,
    orphan_timer: Option<JoinHandle<()>>,
    orphan_gen: u64,
}

struct WsBridgeInner {
    local_addr: SocketAddr,
    orphan_timeout: Duration,
    allow_dev_origin: bool,
    sessions: Mutex<HashMap<String, SessionBridgeEntry>>,
    next_conn_id: AtomicU64,
    next_token_gen: AtomicU64,
    shutdown_flag: AtomicBool,
    shutdown_notify: Notify,
}

/// Authenticated `127.0.0.1` binary WebSocket bridge connecting Rust framebuffers and
/// binary input forwarding to standalone Tauri session windows.
pub struct WsBridgeServer {
    inner: Arc<WsBridgeInner>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl WsBridgeServer {
    /// Start the bridge on an ephemeral `127.0.0.1:0` port using build-appropriate defaults.
    pub async fn start() -> Result<Self, BridgeError> {
        Self::start_with_config(WsBridgeConfig::default()).await
    }

    /// Start the bridge with explicit orphan timeout and dev-origin gate settings.
    pub async fn start_with_config(config: WsBridgeConfig) -> Result<Self, BridgeError> {
        let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;

        let inner = Arc::new(WsBridgeInner {
            local_addr,
            orphan_timeout: config.orphan_timeout,
            allow_dev_origin: config.allow_dev_origin,
            sessions: Mutex::new(HashMap::new()),
            next_conn_id: AtomicU64::new(1),
            next_token_gen: AtomicU64::new(1),
            shutdown_flag: AtomicBool::new(false),
            shutdown_notify: Notify::new(),
        });

        let accept_inner = Arc::clone(&inner);
        let accept_task = tokio::spawn(async move {
            run_accept_loop(listener, accept_inner).await;
        });

        Ok(Self {
            inner,
            accept_task: Mutex::new(Some(accept_task)),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.inner.local_addr
    }

    pub fn port(&self) -> u16 {
        self.inner.local_addr.port()
    }

    /// Register a newly created controller session owned by `owner_window_label`.
    /// Immediately arms the orphan teardown timer until an authenticated WS upgrades.
    pub fn register_session(
        &self,
        session_id: String,
        owner_window_label: String,
        backend: Arc<dyn BridgeSessionBackend>,
        on_orphan_teardown: TeardownCallback,
    ) {
        let old_entry = {
            let mut sessions = self
                .inner
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let old = sessions.remove(&session_id);
            let mut entry = SessionBridgeEntry {
                session_id: session_id.clone(),
                owner_window_label,
                backend,
                on_orphan_teardown,
                pending_token: None,
                token_gen: 0,
                active_conn: None,
                orphan_timer: None,
                orphan_gen: 0,
            };
            arm_orphan_timer_locked(&self.inner, &mut entry);
            sessions.insert(session_id, entry);
            old
        };
        if let Some(old) = old_entry {
            cancel_entry_handles(old);
        }
    }

    /// Issue a fresh 256-bit crypto-random single-use token for `session_id`.
    ///
    /// Enforces `caller_window_label == owner_window_label` BEFORE mutating any state or
    /// revoking any existing socket. Calling this does NOT cancel or reset an already-armed
    /// orphan timer; only a completed authenticated WS upgrade cancels the orphan timer.
    pub fn issue_session_token(
        &self,
        session_id: &str,
        caller_window_label: &str,
    ) -> Result<SessionBridgeInfo, BridgeError> {
        let token = generate_ws_token();
        let kicked_conn = {
            let mut sessions = self
                .inner
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let entry = sessions
                .get_mut(session_id)
                .ok_or_else(|| BridgeError::SessionNotFound(session_id.to_string()))?;

            // Enforce owner window authorization strictly BEFORE mutating state or revoking WS.
            if entry.owner_window_label != caller_window_label {
                return Err(BridgeError::UnauthorizedWindow {
                    session_id: session_id.to_string(),
                    caller: caller_window_label.to_string(),
                });
            }

            entry.pending_token = Some(token.clone());
            entry.token_gen = self.inner.next_token_gen.fetch_add(1, Ordering::Relaxed);
            let old_conn = entry.active_conn.take();
            // If an active WS existed, revoking it leaves no attached WS -> arm orphan timer.
            // If no WS was attached, keep the existing orphan timer untouched (never postpone!).
            arm_orphan_timer_locked(&self.inner, entry);
            old_conn
        };

        if let Some(conn) = kicked_conn {
            let _ = conn.shutdown_tx.send(());
        }

        Ok(SessionBridgeInfo {
            session_id: session_id.to_string(),
            ws_url: format!("ws://127.0.0.1:{}/ws/{}", self.port(), session_id),
            ws_token: token,
            max_inflight: MAX_WS_INFLIGHT,
        })
    }

    /// Verifies that `caller_window_label` strictly matches the registered owner window of `session_id`.
    pub fn verify_session_owner(
        &self,
        session_id: &str,
        caller_window_label: &str,
    ) -> Result<(), BridgeError> {
        let sessions = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = sessions
            .get(session_id)
            .ok_or_else(|| BridgeError::SessionNotFound(session_id.to_string()))?;
        if entry.owner_window_label != caller_window_label {
            return Err(BridgeError::UnauthorizedWindow {
                session_id: session_id.to_string(),
                caller: caller_window_label.to_string(),
            });
        }
        Ok(())
    }

    /// Deregister a session, cancelling its orphan timer and closing any attached WS cleanly.
    pub fn unregister_session(&self, session_id: &str) {
        let removed = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        if let Some(entry) = removed {
            cancel_entry_handles(entry);
        }
    }

    /// Serve a single WebSocket bridge connection over an arbitrary bidirectional async stream.
    ///
    /// Runs the exact same handshake authentication, post-upgrade attachment, and frame/input loop
    /// used for accepted TCP connections.
    pub async fn handle_stream<S>(&self, stream: S)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        handle_ws_stream(stream, Arc::clone(&self.inner)).await;
    }

    /// Shut down the accept loop and disconnect all registered bridge sessions.
    pub fn shutdown(&self) {
        if self.inner.shutdown_flag.swap(true, Ordering::SeqCst) {
            return;
        }
        self.inner.shutdown_notify.notify_waiters();
        if let Some(handle) = self
            .accept_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }

        let entries: Vec<SessionBridgeEntry> = {
            let mut sessions = self
                .inner
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            sessions.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            cancel_entry_handles(entry);
        }
    }
}

impl Drop for WsBridgeServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn cancel_entry_handles(entry: SessionBridgeEntry) {
    if let Some(timer) = entry.orphan_timer {
        timer.abort();
    }
    if let Some(conn) = entry.active_conn {
        let _ = conn.shutdown_tx.send(());
    }
}

fn arm_orphan_timer_locked(inner: &Arc<WsBridgeInner>, entry: &mut SessionBridgeEntry) {
    if entry.active_conn.is_some() || entry.orphan_timer.is_some() {
        return;
    }
    entry.orphan_gen = entry.orphan_gen.wrapping_add(1);
    let expected_gen = entry.orphan_gen;
    let session_id = entry.session_id.clone();
    let timeout = inner.orphan_timeout;
    let inner_ref = Arc::clone(inner);

    let handle = tokio::spawn(async move {
        tokio::time::sleep(timeout).await;
        if inner_ref.shutdown_flag.load(Ordering::SeqCst) {
            return;
        }
        let (removed, backend_closed) = {
            let mut sessions = inner_ref.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let should_remove = sessions
                .get(&session_id)
                .is_some_and(|e| e.active_conn.is_none() && e.orphan_gen == expected_gen);
            if should_remove {
                let entry = sessions.remove(&session_id);
                let closed = entry.as_ref().is_some_and(|e| e.backend.is_closed());
                (entry, closed)
            } else {
                (None, false)
            }
        };
        if let Some(expired_entry) = removed {
            if !backend_closed {
                (expired_entry.on_orphan_teardown)(
                    expired_entry.session_id,
                    SessionCloseReason::OrphanBridgeTimeout,
                );
            }
        }
    });
    entry.orphan_timer = Some(handle);
}

fn detach_conn(inner: &Arc<WsBridgeInner>, session_id: &str, conn_id: u64) {
    if inner.shutdown_flag.load(Ordering::SeqCst) {
        return;
    }
    let removed_closed = {
        let mut sessions = inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let is_closed_match = sessions.get(session_id).is_some_and(|entry| {
            entry
                .active_conn
                .as_ref()
                .is_some_and(|c| c.conn_id == conn_id)
                && entry.backend.is_closed()
        });
        if is_closed_match {
            sessions.remove(session_id)
        } else {
            if let Some(entry) = sessions.get_mut(session_id) {
                if entry
                    .active_conn
                    .as_ref()
                    .is_some_and(|c| c.conn_id == conn_id)
                {
                    entry.active_conn = None;
                    arm_orphan_timer_locked(inner, entry);
                }
            }
            None
        }
    };
    if let Some(entry) = removed_closed {
        if let Some(timer) = entry.orphan_timer {
            timer.abort();
        }
    }
}

async fn run_accept_loop(listener: TcpListener, inner: Arc<WsBridgeInner>) {
    loop {
        if inner.shutdown_flag.load(Ordering::SeqCst) {
            break;
        }
        let accepted = tokio::select! {
            biased;
            _ = inner.shutdown_notify.notified() => break,
            res = listener.accept() => res,
        };
        match accepted {
            Ok((stream, _peer_addr)) => {
                let _ = stream.set_nodelay(true);
                let conn_inner = Arc::clone(&inner);
                tokio::spawn(async move {
                    handle_ws_stream(stream, conn_inner).await;
                });
            }
            Err(err) => {
                if inner.shutdown_flag.load(Ordering::SeqCst) {
                    break;
                }
                warn!(%err, "ws bridge accept failed");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

struct ValidatedSession {
    session_id: String,
    conn_id: u64,
    token_gen: u64,
}

struct AttachedSession {
    backend: Arc<dyn BridgeSessionBackend>,
    shutdown_rx: oneshot::Receiver<()>,
}

/// Activates an authenticated, fully upgraded WebSocket connection for `session_id`.
///
/// Must ONLY be called after `accept_hdr_async_with_config` has written HTTP 101 and
/// returned `Ok(ws_stream)`, so failed or timed-out handshakes never cancel or extend
/// the session's original orphan deadline.
fn attach_upgraded_conn(
    inner: &Arc<WsBridgeInner>,
    session_id: &str,
    conn_id: u64,
    expected_token_gen: u64,
) -> Option<AttachedSession> {
    let (backend, shutdown_rx, kicked_old, old_timer) = {
        let mut sessions = inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if inner.shutdown_flag.load(Ordering::SeqCst) {
            return None;
        }
        let entry = sessions.get_mut(session_id)?;
        if entry.backend.is_closed() || entry.token_gen != expected_token_gen {
            return None;
        }

        let old_conn = entry.active_conn.take();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        entry.active_conn = Some(ActiveWsConn {
            conn_id,
            shutdown_tx,
        });
        let old_timer = entry.orphan_timer.take();
        if old_timer.is_some() {
            entry.orphan_gen = entry.orphan_gen.wrapping_add(1);
        }

        (Arc::clone(&entry.backend), shutdown_rx, old_conn, old_timer)
    };

    if let Some(timer) = old_timer {
        timer.abort();
    }
    if let Some(old) = kicked_old {
        let _ = old.shutdown_tx.send(());
    }

    // Reattachment / initial attach contract: trigger full-dirty snapshot for Tile mode AND
    // request an explicit HW rollover IDR if currently streaming hardware H.264.
    backend.mark_framebuffer_all_dirty();
    backend.on_hw_bridge_reattach();

    Some(AttachedSession {
        backend,
        shutdown_rx,
    })
}

async fn handle_ws_stream<S>(stream: S, inner: Arc<WsBridgeInner>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let validated_slot: Arc<Mutex<Option<ValidatedSession>>> = Arc::new(Mutex::new(None));
    let callback_slot = Arc::clone(&validated_slot);
    let callback_inner = Arc::clone(&inner);

    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(MAX_CLIENT_WS_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_CLIENT_WS_MESSAGE_BYTES));

    let handshake_res = tokio::time::timeout(
        WS_HANDSHAKE_TIMEOUT,
        tokio_tungstenite::accept_hdr_async_with_config(
            stream,
            move |req: &Request, mut res: Response| {
                // 1. Validate single Origin header strictly BEFORE checking/consuming any token.
                let mut origins = req.headers().get_all("origin").iter();
                let Some(first_origin) = origins.next() else {
                    return Err(http_error_response(
                        StatusCode::FORBIDDEN,
                        "forbidden origin",
                    ));
                };
                if origins.next().is_some() {
                    return Err(http_error_response(
                        StatusCode::FORBIDDEN,
                        "duplicate origin header",
                    ));
                }
                let origin = first_origin.to_str().unwrap_or("");
                if !is_allowed_origin(origin, callback_inner.allow_dev_origin) {
                    return Err(http_error_response(
                        StatusCode::FORBIDDEN,
                        "forbidden origin",
                    ));
                }

                // 2. Parse session_id & auth token from query or Sec-WebSocket-Protocol.
                let Some((session_id, token, matched_subprotocol)) = extract_session_and_token(req)
                else {
                    return Err(http_error_response(
                        StatusCode::UNAUTHORIZED,
                        "missing session or token",
                    ));
                };

                // 3. Atomically verify and consume the single-use token WITHOUT modifying
                //    `active_conn`, kicking any prior WS, or aborting `orphan_timer` yet.
                let (conn_id, token_gen) = {
                    let mut sessions = callback_inner
                        .sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let Some(entry) = sessions.get_mut(&session_id) else {
                        return Err(http_error_response(
                            StatusCode::UNAUTHORIZED,
                            "unknown session",
                        ));
                    };
                    let token_ok = entry.pending_token.as_deref().is_some_and(|expected| {
                        constant_time_eq(expected.as_bytes(), token.as_bytes())
                    });
                    if !token_ok {
                        // Wrong/reused token: reject without disturbing an existing valid pending token.
                        return Err(http_error_response(
                            StatusCode::UNAUTHORIZED,
                            "invalid or already-consumed token",
                        ));
                    }

                    // Consume token atomically on successful authentication.
                    entry.pending_token = None;
                    let conn_id = callback_inner.next_conn_id.fetch_add(1, Ordering::Relaxed);
                    (conn_id, entry.token_gen)
                };

                if let Some(proto) = matched_subprotocol {
                    if let Ok(val) = HeaderValue::from_str(&proto) {
                        res.headers_mut().insert("Sec-WebSocket-Protocol", val);
                    }
                }

                *callback_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(ValidatedSession {
                    session_id,
                    conn_id,
                    token_gen,
                });

                Ok(res)
            },
            Some(ws_config),
        ),
    )
    .await;

    let mut ws_stream = match handshake_res {
        Ok(Ok(ws)) => ws,
        Ok(Err(err)) => {
            debug!(%err, "ws bridge handshake did not upgrade");
            return;
        }
        Err(_) => {
            debug!("ws bridge handshake timed out");
            return;
        }
    };

    let Some(ValidatedSession {
        session_id,
        conn_id,
        token_gen,
    }) = validated_slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    else {
        send_close_bounded(&mut ws_stream).await;
        return;
    };

    let Some(AttachedSession {
        backend,
        mut shutdown_rx,
    }) = attach_upgraded_conn(&inner, &session_id, conn_id, token_gen)
    else {
        send_close_bounded(&mut ws_stream).await;
        return;
    };

    let (mut ws_tx, mut ws_rx) = ws_stream.split();
    let notify = backend.framebuffer_notify();

    // Reattachment / initial attach contract: reset BOTH Tile and HW credit ledgers cleanly
    // and reconcile against the backend's authoritative generation state.
    let mut credits = BridgeCreditState::new();
    let (init_committed, init_pending, init_pipeline) = backend.media_generation_state();
    credits.reconcile(init_committed, init_pending, init_pipeline);

    loop {
        if backend.is_closed() || inner.shutdown_flag.load(Ordering::SeqCst) {
            send_close_bounded(&mut ws_tx).await;
            break;
        }

        // Register notification interest BEFORE checking `take_slvf_packet()` / `take_slhv_packet()`
        // to avoid missed wakeups.
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let (auth_committed, auth_pending, auth_pipeline) = backend.media_generation_state();
        credits.reconcile(auth_committed, auth_pending, auth_pipeline);

        let mut send_failed = false;
        while credits.has_tile_credit() {
            let Some(pkt) = backend.take_slvf_packet() else {
                break;
            };
            let (frame_seq, tile_gen) = if pkt.len() >= SLVF_HEADER_BYTES {
                let seq = u64::from_le_bytes(pkt[4..12].try_into().unwrap_or([0u8; 8]));
                let gen = u32::from_le_bytes(pkt[16..20].try_into().unwrap_or([0u8; 4]));
                (seq, gen)
            } else {
                (0, 0)
            };
            if credits.should_suppress_tile(tile_gen) {
                continue;
            }
            let sent = tokio::select! {
                biased;
                _ = &mut shutdown_rx => {
                    send_failed = true;
                    false
                }
                res = ws_tx.send(Message::Binary(pkt.into())) => {
                    if res.is_err() {
                        send_failed = true;
                        false
                    } else {
                        true
                    }
                }
            };
            if !sent {
                break;
            }
            credits.on_tile_sent(tile_gen, frame_seq);
        }

        while !send_failed && credits.can_dequeue_next_hw(backend.peek_slhv_generation()) {
            let Some((generation, frame_seq, pkt)) = backend.take_slhv_packet() else {
                break;
            };
            if generation < credits.committed_gen {
                continue;
            }
            let sent = tokio::select! {
                biased;
                _ = &mut shutdown_rx => {
                    send_failed = true;
                    false
                }
                res = ws_tx.send(Message::Binary(pkt.into())) => {
                    if res.is_err() {
                        send_failed = true;
                        false
                    } else {
                        true
                    }
                }
            };
            if !sent {
                break;
            }
            credits.on_hw_sent(generation, frame_seq);
        }

        if send_failed {
            break;
        }

        tokio::select! {
            biased;
            _ = &mut shutdown_rx => {
                send_close_bounded(&mut ws_tx).await;
                break;
            }
            msg = ws_rx.next() => {
                if !handle_incoming_ws_msg(
                    msg,
                    &mut ws_tx,
                    &backend,
                    &mut credits,
                )
                .await
                {
                    break;
                }
            }
            _ = &mut notified => {}
        }
    }

    detach_conn(&inner, &session_id, conn_id);
}

struct BridgeCreditState {
    committed_gen: u32,
    pending_gen: Option<u32>,
    active_pipeline: VideoPipelineKind,
    inflight_tile: VecDeque<(u32, u64, Instant)>,
    inflight_hw: HashSet<(u32, u64)>,
}

impl BridgeCreditState {
    fn new() -> Self {
        Self {
            committed_gen: 0,
            pending_gen: None,
            active_pipeline: VideoPipelineKind::Tile,
            inflight_tile: VecDeque::with_capacity(MAX_WS_INFLIGHT),
            inflight_hw: HashSet::with_capacity(MAX_HW_WS_INFLIGHT * 2),
        }
    }

    fn reconcile(
        &mut self,
        auth_committed_gen: u32,
        auth_pending_gen: Option<u32>,
        auth_pipeline: VideoPipelineKind,
    ) {
        let has_authoritative = auth_committed_gen > 0
            || auth_pending_gen.is_some()
            || auth_pipeline == VideoPipelineKind::HwH264;
        if !has_authoritative {
            return;
        }

        let prev_committed = self.committed_gen;
        let prev_pipeline = self.active_pipeline;

        if auth_committed_gen > self.committed_gen {
            self.committed_gen = auth_committed_gen;
        }
        self.active_pipeline = auth_pipeline;

        let committed = self.committed_gen;
        let new_pending = auth_pending_gen.filter(|&pg| pg > committed);
        if let Some(old_pg) = self.pending_gen {
            if Some(old_pg) != new_pending && old_pg != committed {
                self.inflight_hw.retain(|(g, _)| *g != old_pg);
            }
        }
        self.pending_gen = new_pending;

        if committed > prev_committed || auth_pipeline != prev_pipeline {
            self.inflight_tile.retain(|(g, _, _)| *g >= committed);
            self.inflight_hw.retain(|(g, _)| *g >= committed);
        }
        if auth_pipeline == VideoPipelineKind::HwH264 {
            self.inflight_tile.retain(|(g, _, _)| *g > committed);
        } else if new_pending.is_none() {
            self.inflight_hw.retain(|(g, _)| *g > committed);
        }
    }

    fn has_tile_credit(&self) -> bool {
        self.inflight_tile.len() < MAX_WS_INFLIGHT
    }

    fn should_suppress_tile(&self, tile_gen: u32) -> bool {
        if self.committed_gen == 0 {
            return false;
        }
        tile_gen < self.committed_gen
            || (self.active_pipeline == VideoPipelineKind::HwH264
                && tile_gen <= self.committed_gen)
    }

    fn on_tile_sent(&mut self, gen: u32, frame_seq: u64) {
        self.inflight_tile
            .push_back((gen, frame_seq, Instant::now()));
    }

    fn on_tile_ack(&mut self, frame_seq: u64) -> Option<Instant> {
        let pos = self
            .inflight_tile
            .iter()
            .position(|(_, seq, _)| *seq == frame_seq)?;
        self.inflight_tile.remove(pos).map(|(_, _, sent_at)| sent_at)
    }

    fn active_hw_send_gen(&self) -> u32 {
        self.pending_gen.unwrap_or(self.committed_gen)
    }

    fn inflight_hw_for_gen(&self, gen: u32) -> usize {
        self.inflight_hw.iter().filter(|(g, _)| *g == gen).count()
    }

    fn can_dequeue_next_hw(&self, peeked_gen: Option<u32>) -> bool {
        match peeked_gen {
            Some(g) => {
                if g < self.committed_gen || g > self.active_hw_send_gen() {
                    true
                } else {
                    self.inflight_hw_for_gen(g) < MAX_HW_WS_INFLIGHT
                }
            }
            None => {
                let active = self.active_hw_send_gen();
                active == 0 || self.inflight_hw_for_gen(active) < MAX_HW_WS_INFLIGHT
            }
        }
    }

    fn on_hw_sent(&mut self, gen: u32, frame_seq: u64) {
        if gen > self.committed_gen && self.pending_gen != Some(gen) {
            if let Some(old_pg) = self.pending_gen {
                if old_pg < gen {
                    self.inflight_hw.retain(|(g, _)| *g != old_pg);
                }
            }
            self.pending_gen = Some(gen);
        }
        self.inflight_hw.insert((gen, frame_seq));
    }

    fn on_hw_ack(&mut self, gen: u32, frame_seq: u64, authoritative_backend: bool) -> bool {
        if !self.inflight_hw.remove(&(gen, frame_seq)) {
            return false;
        }
        if !authoritative_backend && gen >= self.committed_gen {
            self.committed_gen = gen;
            if self.pending_gen.is_some_and(|pg| pg <= gen) {
                self.pending_gen = None;
            }
            self.inflight_hw.retain(|(g, _)| *g >= gen);
            self.inflight_tile.retain(|(g, _, _)| *g >= gen);
        }
        true
    }
}

async fn send_close_bounded<S>(ws_tx: &mut S)
where
    S: SinkExt<Message> + Unpin,
{
    let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, ws_tx.send(Message::Close(None))).await;
}

async fn handle_incoming_ws_msg<S>(
    msg: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    ws_tx: &mut S,
    backend: &Arc<dyn BridgeSessionBackend>,
    credits: &mut BridgeCreditState,
) -> bool
where
    S: SinkExt<Message> + Unpin,
{
    let (auth_committed, auth_pending, auth_pipeline) = backend.media_generation_state();
    credits.reconcile(auth_committed, auth_pending, auth_pipeline);
    let authoritative = auth_committed > 0
        || auth_pending.is_some()
        || auth_pipeline == VideoPipelineKind::HwH264;

    match msg {
        Some(Ok(Message::Binary(bytes))) => match decode_ws_client_packet(&bytes) {
            Ok(WsClientPacket::WsAck { frame_seq }) => {
                if let Some(sent_at) = credits.on_tile_ack(frame_seq) {
                    backend.record_ws_present_ms(sent_at.elapsed().as_secs_f32() * 1000.0);
                }
                let _ = backend
                    .handle_ws_client_packet(WsClientPacket::WsAck { frame_seq })
                    .await;
                true
            }
            Ok(WsClientPacket::HwAck {
                generation,
                frame_seq,
            }) => {
                if credits.on_hw_ack(generation, frame_seq, authoritative) {
                    let _ = backend.on_hw_frame_acked(generation, frame_seq).await;
                    let (c, p, pipe) = backend.media_generation_state();
                    credits.reconcile(c, p, pipe);
                }
                true
            }
            Ok(WsClientPacket::PresentStats {
                submitted_draw_fps,
                dropped_frames,
                decode_ms,
                present_ms,
            }) => {
                backend.record_present_stats(
                    submitted_draw_fps,
                    dropped_frames,
                    decode_ms,
                    present_ms,
                );
                true
            }
            Ok(packet) => {
                let _ = backend.handle_ws_client_packet(packet).await;
                true
            }
            Err(err) => {
                warn!(%err, "dropping malformed binary ws bridge packet");
                true
            }
        },
        Some(Ok(Message::Ping(payload))) => {
            matches!(
                tokio::time::timeout(WS_CLOSE_TIMEOUT, ws_tx.send(Message::Pong(payload))).await,
                Ok(Ok(()))
            )
        }
        Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => true,
        Some(Ok(Message::Text(_))) => {
            warn!("ignoring unexpected text frame on binary ws bridge");
            true
        }
        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => false,
    }
}

fn extract_session_and_token(req: &Request) -> Option<(String, String, Option<String>)> {
    let path = req.uri().path();
    let mut session_id = path
        .strip_prefix("/ws/")
        .or_else(|| path.strip_prefix("/session/"))
        .filter(|s| !s.is_empty() && !s.contains('/'))
        .map(ToOwned::to_owned);

    let mut query_token: Option<String> = None;
    if let Some(query) = req.uri().query() {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "token" && !v.is_empty() {
                    query_token = Some(v.to_string());
                } else if k == "session_id" && session_id.is_none() && !v.is_empty() {
                    session_id = Some(v.to_string());
                }
            }
        }
    }

    let mut proto_token: Option<String> = None;
    let mut matched_subprotocol: Option<String> = None;
    for header_val in req.headers().get_all("sec-websocket-protocol") {
        if let Ok(raw) = header_val.to_str() {
            for candidate in raw.split(',').map(str::trim) {
                if let Some(suffix) = candidate.strip_prefix(WS_TOKEN_SUBPROTOCOL_PREFIX) {
                    if !suffix.is_empty() {
                        proto_token = Some(suffix.to_string());
                        matched_subprotocol = Some(candidate.to_string());
                        break;
                    }
                }
            }
        }
        if proto_token.is_some() {
            break;
        }
    }

    let token = match (query_token, proto_token) {
        (Some(qt), Some(pt)) => {
            if !constant_time_eq(qt.as_bytes(), pt.as_bytes()) {
                return None;
            }
            qt
        }
        (Some(qt), None) => qt,
        (None, Some(pt)) => pt,
        (None, None) => return None,
    };

    Some((session_id?, token, matched_subprotocol))
}

fn http_error_response(status: StatusCode, body: &str) -> ErrorResponse {
    let mut resp = ErrorResponse::new(Some(body.to_string()));
    *resp.status_mut() = status;
    resp
}

fn generate_ws_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
