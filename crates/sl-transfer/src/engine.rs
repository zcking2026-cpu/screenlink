use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use sha2::{Digest, Sha256};
use sl_protocol::{
    read_framed_async, validate_relative_segments, write_framed_async, ControlMessage, FileAccept,
    FileFinish, FileOffer, FileRejectReason, StreamKind, TransferDirection, FILE_CHUNK_BYTES,
    MAX_CONTROL_FRAME_BYTES,
};
use sl_transport::{quinn, PeerConnection};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};

use crate::publish::AuthorizedDirHandle;
use crate::TransferError;

/// Default connection-wide maximum concurrent file streams shared across BOTH upload and download.
pub const DEFAULT_MAX_CONCURRENT_FILE_STREAMS: usize = 3;
const MAX_PENDING_REMOTE_SLOT_REQUESTS: usize = 1024;

/// Lifecycle state of an individual file transfer item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransferItemState {
    Queued,
    Active,
    Completed(PathBuf),
    Failed(String),
    Cancelled,
}

/// Progress and terminal-state telemetry emitted by [`TransferEngine`].
#[derive(Clone, Debug, PartialEq)]
pub struct TransferProgressEvent {
    pub transfer_id: u64,
    pub batch_id: Option<u64>,
    pub direction: TransferDirection,
    pub file_name: String,
    pub bytes_transferred: u64,
    pub total_bytes: u64,
    pub speed_bps: f64,
    pub state: TransferItemState,
}

#[derive(Debug)]
struct CancellationInner {
    tx: watch::Sender<bool>,
    children: Mutex<Vec<Weak<CancellationInner>>>,
}

/// Cooperative async cancellation token with hierarchical parent -> child propagation.
#[derive(Clone, Debug)]
pub struct CancellationToken {
    inner: Arc<CancellationInner>,
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self {
            inner: Arc::new(CancellationInner {
                tx,
                children: Mutex::new(Vec::new()),
            }),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        *self.inner.tx.borrow()
    }

    pub fn cancel(&self) {
        if self.inner.tx.send_replace(true) {
            return;
        }
        let children: Vec<Arc<CancellationInner>> = {
            let mut guard = self.inner.children.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain(..).filter_map(|w| w.upgrade()).collect()
        };
        for child in children {
            CancellationToken { inner: child }.cancel();
        }
    }

    pub fn child_token(&self) -> CancellationToken {
        let child = CancellationToken::new();
        if self.is_cancelled() {
            child.cancel();
            return child;
        }
        {
            let mut guard = self.inner.children.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|w| w.strong_count() > 0);
            guard.push(Arc::downgrade(&child.inner));
        }
        // Re-check in case parent was cancelled concurrently while pushing.
        if self.is_cancelled() {
            child.cancel();
        }
        child
    }

    pub async fn cancelled(&self) {
        let mut rx = self.inner.tx.subscribe();
        if *rx.borrow_and_update() {
            return;
        }
        let _ = rx.wait_for(|&cancelled| cancelled).await;
    }
}

#[derive(Debug)]
enum AuthorityWaiter {
    Local {
        transfer_id: u64,
        tx: oneshot::Sender<()>,
    },
    Remote {
        transfer_id: u64,
    },
}

#[derive(Debug)]
struct AuthorityState {
    max_slots: usize,
    closed: bool,
    local_active: HashSet<u64>,
    local_awaiting_receiver_release: HashSet<u64>,
    remote_active: HashSet<u64>,
    remote_claimed: HashSet<u64>,
    wait_queue: VecDeque<AuthorityWaiter>,
}

impl AuthorityState {
    fn active_len(&self) -> usize {
        self.local_active
            .union(&self.local_awaiting_receiver_release)
            .count()
            + self.remote_active.union(&self.remote_claimed).count()
    }

    fn remote_pending_count(&self) -> usize {
        self.wait_queue
            .iter()
            .filter(|w| matches!(w, AuthorityWaiter::Remote { .. }))
            .count()
    }

    fn contains_remote(&self, transfer_id: u64) -> bool {
        self.remote_active.contains(&transfer_id)
            || self.remote_claimed.contains(&transfer_id)
            || self.wait_queue.iter().any(|w| {
                matches!(w, AuthorityWaiter::Remote { transfer_id: tid } if *tid == transfer_id)
            })
    }

    fn grant_ready(&mut self, ctrl_tx: &mpsc::UnboundedSender<ControlMessage>) {
        if self.closed {
            return;
        }
        while self.active_len() < self.max_slots {
            let Some(waiter) = self.wait_queue.pop_front() else {
                break;
            };
            match waiter {
                AuthorityWaiter::Local { transfer_id, tx } => {
                    if tx.send(()).is_ok() {
                        self.local_active.insert(transfer_id);
                    }
                }
                AuthorityWaiter::Remote { transfer_id } => {
                    self.remote_active.insert(transfer_id);
                    let _ = ctrl_tx.send(ControlMessage::TransferSlotGrant { transfer_id });
                }
            }
        }
    }
}

#[derive(Debug)]
struct RequesterState {
    closed: bool,
    active_remote_grants: HashSet<u64>,
    incoming_claimed: HashSet<u64>,
    pending_grants: HashMap<u64, oneshot::Sender<()>>,
}

#[derive(Debug)]
enum CoordinatorRole {
    Authority {
        state: Mutex<AuthorityState>,
        ctrl_tx: mpsc::UnboundedSender<ControlMessage>,
    },
    Requester {
        state: Mutex<RequesterState>,
        ctrl_tx: mpsc::UnboundedSender<ControlMessage>,
    },
}

#[derive(Debug)]
struct CoordinatorInner {
    max_slots: usize,
    local_semaphore: Arc<Semaphore>,
    role: CoordinatorRole,
}

/// Connection-level coordinator enforcing a single shared budget of at most `max_slots` (default 3)
/// concurrent file transfer streams across BOTH upload and download directions without deadlock.
#[derive(Clone, Debug)]
pub struct TransferSlotCoordinator {
    inner: Arc<CoordinatorInner>,
}

/// RAII permit holding 1 connection-wide file stream slot. Automatically releases the slot
/// (sending `ControlMessage::TransferSlotRelease` on requester role) when dropped.
#[derive(Debug)]
pub struct TransferSlotPermit {
    transfer_id: u64,
    coordinator: TransferSlotCoordinator,
    _local_permit: OwnedSemaphorePermit,
    arm_receiver_release: Arc<AtomicBool>,
}

impl TransferSlotPermit {
    pub fn transfer_id(&self) -> u64 {
        self.transfer_id
    }

    /// Arm automatic receiver-release tracking for `send_file_stream_with_permit` on the
    /// `Authority` role so the slot stays reserved until the peer retires its `IncomingSlotClaimGuard`.
    pub fn arm_receiver_release_ack(&self) {
        self.arm_receiver_release.store(true, Ordering::SeqCst);
    }

    pub fn is_receiver_release_ack_armed(&self) -> bool {
        self.arm_receiver_release.load(Ordering::SeqCst)
    }

    /// Mark that `FileOffer` is being transmitted to the peer so the `Authority` role keeps
    /// this slot reserved across `Drop` until `TransferSlotRelease` or `clear_awaiting_receiver_release`.
    pub fn mark_offered_to_peer(&self) {
        self.coordinator
            .mark_local_offered_to_peer(self.transfer_id);
    }

    /// Clear any pending receiver-release reservation (e.g., if `FileOffer` failed to send
    /// or was rejected before the peer claimed an incoming slot).
    pub fn clear_awaiting_receiver_release(&self) {
        self.coordinator
            .clear_local_awaiting_release(self.transfer_id);
    }
}

impl Drop for TransferSlotPermit {
    fn drop(&mut self) {
        self.coordinator.release_local(self.transfer_id);
    }
}

/// RAII guard holding 1 incoming `StreamKind::FileTransfer` stream slot claim.
/// Automatically releases the claim (and wakes queued grants on the Authority role) on drop.
#[derive(Debug)]
pub struct IncomingSlotClaimGuard {
    transfer_id: u64,
    coordinator: TransferSlotCoordinator,
}

impl IncomingSlotClaimGuard {
    pub fn transfer_id(&self) -> u64 {
        self.transfer_id
    }
}

impl Drop for IncomingSlotClaimGuard {
    fn drop(&mut self) {
        self.coordinator.release_incoming_slot(self.transfer_id);
    }
}

struct PendingSlotGuard<'a> {
    coordinator: &'a TransferSlotCoordinator,
    transfer_id: u64,
    armed: bool,
}

impl<'a> PendingSlotGuard<'a> {
    fn new(coordinator: &'a TransferSlotCoordinator, transfer_id: u64) -> Self {
        Self {
            coordinator,
            transfer_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingSlotGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.coordinator.abort_local_acquire(self.transfer_id);
        }
    }
}

impl TransferSlotCoordinator {
    /// Create the authoritative (Host-side) slot coordinator owning the shared `max_slots` budget.
    pub fn new_authority(
        max_slots: usize,
        ctrl_tx: mpsc::UnboundedSender<ControlMessage>,
    ) -> Self {
        let max_slots = max_slots.max(1);
        Self {
            inner: Arc::new(CoordinatorInner {
                max_slots,
                local_semaphore: Arc::new(Semaphore::new(max_slots)),
                role: CoordinatorRole::Authority {
                    state: Mutex::new(AuthorityState {
                        max_slots,
                        closed: false,
                        local_active: HashSet::new(),
                        local_awaiting_receiver_release: HashSet::new(),
                        remote_active: HashSet::new(),
                        remote_claimed: HashSet::new(),
                        wait_queue: VecDeque::new(),
                    }),
                    ctrl_tx,
                },
            }),
        }
    }

    /// Create the peer (Controller-side) slot coordinator requesting/releasing permits via
    /// `ControlMessage::TransferSlotRequest` / `TransferSlotGrant` / `TransferSlotRelease`.
    pub fn new_requester(
        max_slots: usize,
        ctrl_tx: mpsc::UnboundedSender<ControlMessage>,
    ) -> Self {
        let max_slots = max_slots.max(1);
        Self {
            inner: Arc::new(CoordinatorInner {
                max_slots,
                local_semaphore: Arc::new(Semaphore::new(max_slots)),
                role: CoordinatorRole::Requester {
                    state: Mutex::new(RequesterState {
                        closed: false,
                        active_remote_grants: HashSet::new(),
                        incoming_claimed: HashSet::new(),
                        pending_grants: HashMap::new(),
                    }),
                    ctrl_tx,
                },
            }),
        }
    }

    pub fn max_slots(&self) -> usize {
        self.inner.max_slots
    }

    pub fn active_slots(&self) -> usize {
        match &self.inner.role {
            CoordinatorRole::Authority { state, .. } => {
                state.lock().unwrap_or_else(|e| e.into_inner()).active_len()
            }
            CoordinatorRole::Requester { state, .. } => {
                let st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.active_remote_grants.len() + st.incoming_claimed.len()
            }
        }
    }

    /// Claim an incoming file stream slot before authorizing destinations or opening staging files.
    pub fn claim_incoming_slot(&self, transfer_id: u64) -> Option<IncomingSlotClaimGuard> {
        match &self.inner.role {
            CoordinatorRole::Authority { state, .. } => {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                if st.closed
                    || !st.remote_active.contains(&transfer_id)
                    || st.remote_claimed.contains(&transfer_id)
                {
                    return None;
                }
                st.remote_claimed.insert(transfer_id);
            }
            CoordinatorRole::Requester { state, .. } => {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                if st.closed
                    || st.incoming_claimed.contains(&transfer_id)
                    || st.active_remote_grants.len() + st.incoming_claimed.len()
                        >= self.inner.max_slots
                {
                    return None;
                }
                st.incoming_claimed.insert(transfer_id);
            }
        }
        Some(IncomingSlotClaimGuard {
            transfer_id,
            coordinator: self.clone(),
        })
    }

    /// Acquire a connection-wide file stream slot for initiating a local outgoing file transfer.
    pub async fn acquire_local(
        &self,
        transfer_id: u64,
        cancel: &CancellationToken,
    ) -> Result<TransferSlotPermit, TransferError> {
        if cancel.is_cancelled() {
            return Err(TransferError::Cancelled);
        }

        let local_permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(TransferError::Cancelled),
            res = Arc::clone(&self.inner.local_semaphore).acquire_owned() => {
                res.map_err(|_| TransferError::StreamClosed("slot coordinator closed".into()))?
            }
        };

        let mut guard = match &self.inner.role {
            CoordinatorRole::Authority { state, .. } => {
                let maybe_rx = {
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.closed {
                        return Err(TransferError::StreamClosed("slot coordinator closed".into()));
                    }
                    if st.active_len() < st.max_slots && st.wait_queue.is_empty() {
                        st.local_active.insert(transfer_id);
                        None
                    } else {
                        let (tx, rx) = oneshot::channel();
                        st.wait_queue
                            .push_back(AuthorityWaiter::Local { transfer_id, tx });
                        Some(rx)
                    }
                };

                // Armed immediately after registering in `local_active` or `wait_queue` so any
                // future drop (e.g. `timeout` / `select!`) releases the slot even if `grant_ready`
                // already fired before this task resumed.
                let guard = PendingSlotGuard::new(self, transfer_id);

                if let Some(rx) = maybe_rx {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(TransferError::Cancelled),
                        res = rx => {
                            res.map_err(|_| TransferError::StreamClosed("slot coordinator closed".into()))?;
                        }
                    }
                }
                guard
            }
            CoordinatorRole::Requester { state, ctrl_tx } => {
                let rx = {
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.closed {
                        return Err(TransferError::StreamClosed("slot coordinator closed".into()));
                    }
                    let (tx, rx) = oneshot::channel();
                    if ctrl_tx
                        .send(ControlMessage::TransferSlotRequest { transfer_id })
                        .is_err()
                    {
                        return Err(TransferError::StreamClosed("control channel closed".into()));
                    }
                    st.pending_grants.insert(transfer_id, tx);
                    rx
                };

                // Armed immediately after sending `TransferSlotRequest` so any future drop
                // cleans up `pending_grants` / `active_remote_grants` and emits `TransferSlotRelease`.
                let guard = PendingSlotGuard::new(self, transfer_id);

                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(TransferError::Cancelled),
                    res = rx => {
                        res.map_err(|_| TransferError::StreamClosed("slot coordinator closed".into()))?;
                    }
                }
                guard
            }
        };

        // Atomically transfer ownership from `PendingSlotGuard` to `TransferSlotPermit` (no `.await` between).
        guard.disarm();
        Ok(TransferSlotPermit {
            transfer_id,
            coordinator: self.clone(),
            _local_permit: local_permit,
            arm_receiver_release: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Handle incoming `ControlMessage::TransferSlotRequest { transfer_id }` on the Authority side.
    pub fn on_remote_slot_request(&self, transfer_id: u64) {
        if let CoordinatorRole::Authority { state, ctrl_tx } = &self.inner.role {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed
                || st.contains_remote(transfer_id)
                || st.remote_pending_count() >= MAX_PENDING_REMOTE_SLOT_REQUESTS
            {
                return;
            }
            st.wait_queue
                .push_back(AuthorityWaiter::Remote { transfer_id });
            st.grant_ready(ctrl_tx);
        }
    }

    /// Handle incoming `ControlMessage::TransferSlotRelease { transfer_id }` on the Authority side.
    pub fn on_remote_slot_release(&self, transfer_id: u64) {
        if let CoordinatorRole::Authority { state, ctrl_tx } = &self.inner.role {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            st.remote_active.remove(&transfer_id);
            st.local_awaiting_receiver_release.remove(&transfer_id);
            st.wait_queue.retain(
                |w| !matches!(w, AuthorityWaiter::Remote { transfer_id: tid } if *tid == transfer_id),
            );
            st.grant_ready(ctrl_tx);
        }
    }

    /// Handle incoming `ControlMessage::TransferSlotGrant { transfer_id }` on the Requester side.
    pub fn on_slot_grant(&self, transfer_id: u64) {
        if let CoordinatorRole::Requester { state, ctrl_tx } = &self.inner.role {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed {
                let _ = ctrl_tx.send(ControlMessage::TransferSlotRelease { transfer_id });
                return;
            }
            if st.active_remote_grants.contains(&transfer_id) {
                return;
            }
            if let Some(tx) = st.pending_grants.remove(&transfer_id) {
                if tx.send(()).is_ok() {
                    st.active_remote_grants.insert(transfer_id);
                    return;
                }
            }
            // Waiter was already cancelled before grant arrived — immediately return the slot!
            let _ = ctrl_tx.send(ControlMessage::TransferSlotRelease { transfer_id });
        }
    }

    /// Close the coordinator on session teardown, waking any waiting callers with closed errors.
    pub fn close(&self) {
        self.inner.local_semaphore.close();
        match &self.inner.role {
            CoordinatorRole::Authority { state, .. } => {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.closed = true;
                st.wait_queue.clear();
                st.remote_active.clear();
                st.remote_claimed.clear();
                st.local_active.clear();
                st.local_awaiting_receiver_release.clear();
            }
            CoordinatorRole::Requester { state, .. } => {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.closed = true;
                st.pending_grants.clear();
                st.active_remote_grants.clear();
                st.incoming_claimed.clear();
            }
        }
    }

    fn mark_local_offered_to_peer(&self, transfer_id: u64) {
        if let CoordinatorRole::Authority { state, .. } = &self.inner.role {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.closed && st.local_active.contains(&transfer_id) {
                st.local_awaiting_receiver_release.insert(transfer_id);
            }
        }
    }

    fn clear_local_awaiting_release(&self, transfer_id: u64) {
        if let CoordinatorRole::Authority { state, ctrl_tx } = &self.inner.role {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            if st.local_awaiting_receiver_release.remove(&transfer_id) {
                st.grant_ready(ctrl_tx);
            }
        }
    }

    fn release_incoming_slot(&self, transfer_id: u64) {
        match &self.inner.role {
            CoordinatorRole::Authority { state, ctrl_tx } => {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.remote_claimed.remove(&transfer_id);
                st.grant_ready(ctrl_tx);
            }
            CoordinatorRole::Requester { state, ctrl_tx } => {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                let removed = st.incoming_claimed.remove(&transfer_id);
                if removed && !st.closed {
                    let _ = ctrl_tx.send(ControlMessage::TransferSlotRelease { transfer_id });
                }
            }
        }
    }

    fn abort_local_acquire(&self, transfer_id: u64) {
        match &self.inner.role {
            CoordinatorRole::Authority { state, ctrl_tx } => {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.wait_queue.retain(|w| {
                    !matches!(w, AuthorityWaiter::Local { transfer_id: tid, .. } if *tid == transfer_id)
                });
                let removed_active = st.local_active.remove(&transfer_id);
                let removed_awaiting = st.local_awaiting_receiver_release.remove(&transfer_id);
                if removed_active || removed_awaiting {
                    st.grant_ready(ctrl_tx);
                }
            }
            CoordinatorRole::Requester { state, ctrl_tx } => {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                let had_pending = st.pending_grants.remove(&transfer_id).is_some();
                let had_active = st.active_remote_grants.remove(&transfer_id);
                if had_pending || had_active {
                    let _ = ctrl_tx.send(ControlMessage::TransferSlotRelease { transfer_id });
                }
            }
        }
    }

    fn release_local(&self, transfer_id: u64) {
        match &self.inner.role {
            CoordinatorRole::Authority { state, ctrl_tx } => {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.local_active.remove(&transfer_id);
                st.grant_ready(ctrl_tx);
            }
            CoordinatorRole::Requester { state, ctrl_tx } => {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.active_remote_grants.remove(&transfer_id);
                let _ = ctrl_tx.send(ControlMessage::TransferSlotRelease { transfer_id });
            }
        }
    }
}

/// Helper for reading the framed [`FileOffer`] header from an incoming `StreamKind::FileTransfer` stream.
pub async fn read_file_offer(recv: &mut quinn::RecvStream) -> Result<FileOffer, TransferError> {
    Ok(read_framed_async(recv, MAX_CONTROL_FRAME_BYTES).await?)
}

/// Helper for sending a framed rejection [`FileAccept`] response on an incoming file stream.
pub async fn reject_file_offer(
    send: &mut quinn::SendStream,
    reason: FileRejectReason,
) -> Result<(), TransferError> {
    let reply = FileAccept {
        accepted: false,
        reject_reason: Some(reason),
    };
    write_framed_async(send, &reply, MAX_CONTROL_FRAME_BYTES).await?;
    let _ = send.finish();
    Ok(())
}

/// Core streaming QUIC file transfer engine with aggregate pacing, streaming SHA-256 verification,
/// exclusive staging, and atomic no-replace publication.
pub struct TransferEngine;

impl TransferEngine {
    /// Open a `StreamKind::FileTransfer` stream on `conn`, send `offer`, await `FileAccept`,
    /// stream `FILE_CHUNK_BYTES` chunks paced by `conn.pacer()` and `conn.shared_limiter()`,
    /// compute streaming SHA-256, send `FileFinish { sha256 }`, and await receiver confirmation.
    pub async fn send_file_stream(
        conn: &PeerConnection,
        offer: FileOffer,
        file: File,
        cancel: CancellationToken,
        progress_tx: Option<mpsc::Sender<TransferProgressEvent>>,
    ) -> Result<[u8; 32], TransferError> {
        Self::send_file_stream_with_permit(conn, offer, file, cancel, progress_tx, None).await
    }

    /// Variant of [`Self::send_file_stream`] that coordinates armed `Authority` receiver-release
    /// slot reservations on `slot_permit` across pre-accept errors and cancellations.
    pub async fn send_file_stream_with_permit(
        conn: &PeerConnection,
        offer: FileOffer,
        file: File,
        cancel: CancellationToken,
        progress_tx: Option<mpsc::Sender<TransferProgressEvent>>,
        slot_permit: Option<&TransferSlotPermit>,
    ) -> Result<[u8; 32], TransferError> {
        validate_relative_segments(&offer.relative_segments)?;
        let file_name = offer
            .relative_segments
            .last()
            .cloned()
            .unwrap_or_default();

        let mut bytes_sent: u64 = 0;
        let started = Instant::now();

        let result: Result<[u8; 32], TransferError> = async {
            if cancel.is_cancelled() {
                return Err(TransferError::Cancelled);
            }

            let (mut send, mut recv) = conn.open_typed_bi(StreamKind::FileTransfer).await?;
            let marked_offered = match slot_permit {
                Some(permit) if permit.is_receiver_release_ack_armed() => {
                    permit.mark_offered_to_peer();
                    true
                }
                _ => false,
            };
            if let Err(err) = write_framed_async(&mut send, &offer, MAX_CONTROL_FRAME_BYTES).await {
                if marked_offered {
                    if let Some(permit) = slot_permit {
                        permit.clear_awaiting_receiver_release();
                    }
                }
                return Err(err.into());
            }

            let accept: FileAccept = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = send.reset(1u32.into());
                    if marked_offered {
                        if let Some(permit) = slot_permit {
                            let coordinator = permit.coordinator.clone();
                            let tid = offer.transfer_id;
                            tokio::spawn(async move {
                                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                                coordinator.clear_local_awaiting_release(tid);
                            });
                        }
                    }
                    return Err(TransferError::Cancelled);
                }
                res = read_framed_async::<_, FileAccept>(&mut recv, MAX_CONTROL_FRAME_BYTES) => {
                    match res {
                        Ok(accept) => accept,
                        Err(err) => {
                            if marked_offered {
                                if let Some(permit) = slot_permit {
                                    permit.clear_awaiting_receiver_release();
                                }
                            }
                            return Err(err.into());
                        }
                    }
                }
            };

            if !accept.accepted {
                if marked_offered {
                    if let Some(permit) = slot_permit {
                        permit.clear_awaiting_receiver_release();
                    }
                }
                let reason = accept
                    .reject_reason
                    .unwrap_or(FileRejectReason::UnauthorizedTarget);
                return Err(TransferError::OfferRejected(reason));
            }

            let pacer = conn.pacer();
            let shared_limiter = conn.shared_limiter();
            let mut async_file = tokio::fs::File::from_std(file);
            let mut buf = vec![0u8; FILE_CHUNK_BYTES];
            let mut hasher = Sha256::new();

            emit_progress_nonblocking(
                &progress_tx,
                &offer,
                &file_name,
                0,
                0.0,
                TransferItemState::Active,
            );

            while bytes_sent < offer.total_size {
                let to_read = ((offer.total_size - bytes_sent) as usize).min(FILE_CHUNK_BYTES);
                let n = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = send.reset(1u32.into());
                        return Err(TransferError::Cancelled);
                    }
                    res = async_file.read(&mut buf[..to_read]) => {
                        res?
                    }
                };

                if n == 0 {
                    let _ = send.reset(2u32.into());
                    return Err(TransferError::SizeMismatch {
                        expected: offer.total_size,
                        actual: bytes_sent,
                    });
                }

                // Pace every chunk through both AggregateFilePacer and optional SharedLinkLimiter.
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = send.reset(1u32.into());
                        return Err(TransferError::Cancelled);
                    }
                    _ = async {
                        pacer.acquire(n).await;
                        if let Some(limiter) = &shared_limiter {
                            limiter.acquire(n).await;
                        }
                    } => {}
                }

                hasher.update(&buf[..n]);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = send.reset(1u32.into());
                        return Err(TransferError::Cancelled);
                    }
                    res = AsyncWriteExt::write_all(&mut send, &buf[..n]) => {
                        res?;
                    }
                }

                bytes_sent += n as u64;
                emit_progress_nonblocking(
                    &progress_tx,
                    &offer,
                    &file_name,
                    bytes_sent,
                    compute_speed(bytes_sent, started),
                    TransferItemState::Active,
                );
            }

            let sha256: [u8; 32] = hasher.finalize().into();
            let finish = FileFinish { sha256 };
            write_framed_async(&mut send, &finish, MAX_CONTROL_FRAME_BYTES).await?;
            send.finish()
                .map_err(|e| TransferError::StreamClosed(e.to_string()))?;

            // Wait for receiver to finish its send half (FIN = verified + published; Reset = error).
            let recv_fin = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(TransferError::Cancelled);
                }
                res = recv.read_to_end(64) => res,
            };

            if let Err(err) = recv_fin {
                return Err(TransferError::StreamClosed(format!(
                    "receiver aborted transfer: {err}"
                )));
            }

            Ok(sha256)
        }
        .await;

        match result {
            Ok(sha256) => {
                emit_terminal_progress(
                    &progress_tx,
                    &offer,
                    &file_name,
                    bytes_sent,
                    compute_speed(bytes_sent, started),
                    TransferItemState::Completed(PathBuf::from(&file_name)),
                )
                .await;
                Ok(sha256)
            }
            Err(TransferError::Cancelled) => {
                emit_terminal_progress(
                    &progress_tx,
                    &offer,
                    &file_name,
                    bytes_sent,
                    compute_speed(bytes_sent, started),
                    TransferItemState::Cancelled,
                )
                .await;
                Err(TransferError::Cancelled)
            }
            Err(err) => {
                emit_terminal_progress(
                    &progress_tx,
                    &offer,
                    &file_name,
                    bytes_sent,
                    compute_speed(bytes_sent, started),
                    TransferItemState::Failed(err.to_string()),
                )
                .await;
                Err(err)
            }
        }
    }

    /// Receive a file stream into an exclusive staging file bound to `dest_handle`, verify
    /// streaming SHA-256 strictly against `FileFinish.sha256` BEFORE calling `publish_no_replace`,
    /// and delete staging cleanly on mismatch, error, or cancellation.
    pub async fn receive_file_stream(
        mut send: quinn::SendStream,
        mut recv: quinn::RecvStream,
        offer: FileOffer,
        dest_handle: AuthorizedDirHandle,
        cancel: CancellationToken,
        progress_tx: Option<mpsc::Sender<TransferProgressEvent>>,
    ) -> Result<PathBuf, TransferError> {
        if let Err(err) = validate_relative_segments(&offer.relative_segments) {
            let _ = reject_file_offer(&mut send, FileRejectReason::InvalidPath).await;
            return Err(err.into());
        }

        let file_name = offer
            .relative_segments
            .last()
            .cloned()
            .ok_or_else(|| TransferError::InvalidPath("empty relative_segments".into()))?;
        let parent_segments = offer.relative_segments[..offer.relative_segments.len() - 1].to_vec();

        if cancel.is_cancelled() {
            let _ = reject_file_offer(&mut send, FileRejectReason::IoError("cancelled".into())).await;
            emit_terminal_progress(
                &progress_tx,
                &offer,
                &file_name,
                0,
                0.0,
                TransferItemState::Cancelled,
            )
            .await;
            return Err(TransferError::Cancelled);
        }

        // Resolve nested subdirectories & allocate exclusive staging strictly via handle-bound ops.
        let prep_res = tokio::task::spawn_blocking({
            let dest_handle = dest_handle.clone();
            let transfer_id = offer.transfer_id;
            move || -> Result<(AuthorizedDirHandle, crate::publish::StagedFile), TransferError> {
                let target_dir = if parent_segments.is_empty() {
                    dest_handle
                } else {
                    dest_handle.open_subdir_safe(&parent_segments)?
                };
                let staged = target_dir.create_exclusive_staging(transfer_id)?;
                Ok((target_dir, staged))
            }
        })
        .await
        .map_err(|e| TransferError::InvalidState(format!("staging task panicked: {e}")))?;

        let (target_dir, mut staged_opt) = match prep_res {
            Ok((dir, staged)) => (dir, Some(staged)),
            Err(err) => {
                let reason = match &err {
                    TransferError::InvalidPath(_) => FileRejectReason::InvalidPath,
                    TransferError::SymlinkRejected(_)
                    | TransferError::BoundaryEscape(_)
                    | TransferError::UnauthorizedPath(_) => FileRejectReason::UnauthorizedTarget,
                    _ => FileRejectReason::IoError(err.to_string()),
                };
                let _ = reject_file_offer(&mut send, reason).await;
                emit_terminal_progress(
                    &progress_tx,
                    &offer,
                    &file_name,
                    0,
                    0.0,
                    TransferItemState::Failed(err.to_string()),
                )
                .await;
                return Err(err);
            }
        };

        let accept = FileAccept {
            accepted: true,
            reject_reason: None,
        };
        if let Err(err) = write_framed_async(&mut send, &accept, MAX_CONTROL_FRAME_BYTES).await {
            if let Some(staged) = staged_opt.take() {
                target_dir.remove_staging(staged);
            }
            return Err(err.into());
        }

        let mut hasher = Sha256::new();
        let mut bytes_received: u64 = 0;
        let started = Instant::now();

        emit_progress_nonblocking(
            &progress_tx,
            &offer,
            &file_name,
            0,
            0.0,
            TransferItemState::Active,
        );

        while bytes_received < offer.total_size {
            let to_read = ((offer.total_size - bytes_received) as usize).min(FILE_CHUNK_BYTES);
            let mut chunk = vec![0u8; to_read];

            let n = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    if let Some(staged) = staged_opt.take() {
                        target_dir.remove_staging(staged);
                    }
                    let _ = recv.stop(1u32.into());
                    let _ = send.reset(1u32.into());
                    emit_terminal_progress(
                        &progress_tx,
                        &offer,
                        &file_name,
                        bytes_received,
                        compute_speed(bytes_received, started),
                        TransferItemState::Cancelled,
                    )
                    .await;
                    return Err(TransferError::Cancelled);
                }
                res = AsyncReadExt::read(&mut recv, &mut chunk) => {
                    match res {
                        Ok(n) => n,
                        Err(err) => {
                            if let Some(staged) = staged_opt.take() {
                                target_dir.remove_staging(staged);
                            }
                            let _ = send.reset(2u32.into());
                            let te = TransferError::Io(err);
                            emit_terminal_progress(
                                &progress_tx,
                                &offer,
                                &file_name,
                                bytes_received,
                                compute_speed(bytes_received, started),
                                TransferItemState::Failed(te.to_string()),
                            )
                            .await;
                            return Err(te);
                        }
                    }
                }
            };

            if n == 0 {
                if let Some(staged) = staged_opt.take() {
                    target_dir.remove_staging(staged);
                }
                let _ = send.reset(2u32.into());
                let err = TransferError::SizeMismatch {
                    expected: offer.total_size,
                    actual: bytes_received,
                };
                emit_terminal_progress(
                    &progress_tx,
                    &offer,
                    &file_name,
                    bytes_received,
                    compute_speed(bytes_received, started),
                    TransferItemState::Failed(err.to_string()),
                )
                .await;
                return Err(err);
            }

            chunk.truncate(n);
            hasher.update(&chunk);

            let mut staged = staged_opt
                .take()
                .ok_or_else(|| TransferError::InvalidState("staged file missing".into()))?;
            let (returned_staged, write_res) = tokio::task::spawn_blocking(move || {
                let res = staged.write_all(&chunk);
                (staged, res)
            })
            .await
            .map_err(|e| TransferError::InvalidState(format!("write task panicked: {e}")))?;

            if let Err(err) = write_res {
                target_dir.remove_staging(returned_staged);
                let _ = send.reset(2u32.into());
                emit_terminal_progress(
                    &progress_tx,
                    &offer,
                    &file_name,
                    bytes_received,
                    compute_speed(bytes_received, started),
                    TransferItemState::Failed(err.to_string()),
                )
                .await;
                return Err(err);
            }
            staged_opt = Some(returned_staged);

            bytes_received += n as u64;
            emit_progress_nonblocking(
                &progress_tx,
                &offer,
                &file_name,
                bytes_received,
                compute_speed(bytes_received, started),
                TransferItemState::Active,
            );
        }

        // Read trailing FileFinish { sha256 } frame BEFORE publishing.
        let finish: FileFinish = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                if let Some(staged) = staged_opt.take() {
                    target_dir.remove_staging(staged);
                }
                let _ = recv.stop(1u32.into());
                let _ = send.reset(1u32.into());
                emit_terminal_progress(
                    &progress_tx,
                    &offer,
                    &file_name,
                    bytes_received,
                    compute_speed(bytes_received, started),
                    TransferItemState::Cancelled,
                )
                .await;
                return Err(TransferError::Cancelled);
            }
            res = read_framed_async::<_, FileFinish>(&mut recv, MAX_CONTROL_FRAME_BYTES) => {
                match res {
                    Ok(f) => f,
                    Err(err) => {
                        if let Some(staged) = staged_opt.take() {
                            target_dir.remove_staging(staged);
                        }
                        let _ = send.reset(2u32.into());
                        let te = TransferError::Protocol(err);
                        emit_terminal_progress(
                            &progress_tx,
                            &offer,
                            &file_name,
                            bytes_received,
                            compute_speed(bytes_received, started),
                            TransferItemState::Failed(te.to_string()),
                        )
                        .await;
                        return Err(te);
                    }
                }
            }
        };

        let actual_sha256: [u8; 32] = hasher.finalize().into();
        let staged = staged_opt
            .take()
            .ok_or_else(|| TransferError::InvalidState("staged file missing".into()))?;

        // Strict SHA-256 precondition: NEVER publish on mismatch; remove staging immediately.
        if actual_sha256 != finish.sha256 {
            let dir_for_cleanup = target_dir.clone();
            let _ = tokio::task::spawn_blocking(move || {
                dir_for_cleanup.remove_staging(staged);
            })
            .await;
            let _ = send.reset(3u32.into());
            let err = TransferError::Sha256Mismatch {
                expected: finish.sha256,
                actual: actual_sha256,
            };
            emit_terminal_progress(
                &progress_tx,
                &offer,
                &file_name,
                bytes_received,
                compute_speed(bytes_received, started),
                TransferItemState::Failed(err.to_string()),
            )
            .await;
            return Err(err);
        }

        // SHA-256 verified! Atomically publish without ever replacing an existing file.
        let publish_res = tokio::task::spawn_blocking({
            let target_dir = target_dir.clone();
            let file_name = file_name.clone();
            move || target_dir.publish_no_replace(staged, &file_name)
        })
        .await
        .map_err(|e| TransferError::InvalidState(format!("publish task panicked: {e}")))?;

        let final_path = match publish_res {
            Ok(path) => path,
            Err(err) => {
                let _ = send.reset(4u32.into());
                emit_terminal_progress(
                    &progress_tx,
                    &offer,
                    &file_name,
                    bytes_received,
                    compute_speed(bytes_received, started),
                    TransferItemState::Failed(err.to_string()),
                )
                .await;
                return Err(err);
            }
        };

        emit_terminal_progress(
            &progress_tx,
            &offer,
            &file_name,
            bytes_received,
            compute_speed(bytes_received, started),
            TransferItemState::Completed(final_path.clone()),
        )
        .await;
        let _ = send.finish();
        Ok(final_path)
    }
}

fn compute_speed(bytes: u64, started: Instant) -> f64 {
    let secs = started.elapsed().as_secs_f64();
    if secs <= 0.0001 {
        0.0
    } else {
        bytes as f64 / secs
    }
}

fn emit_progress_nonblocking(
    tx: &Option<mpsc::Sender<TransferProgressEvent>>,
    offer: &FileOffer,
    file_name: &str,
    bytes_transferred: u64,
    speed_bps: f64,
    state: TransferItemState,
) {
    if let Some(tx) = tx {
        let _ = tx.try_send(TransferProgressEvent {
            transfer_id: offer.transfer_id,
            batch_id: offer.batch_id,
            direction: offer.direction,
            file_name: file_name.to_string(),
            bytes_transferred,
            total_bytes: offer.total_size,
            speed_bps,
            state,
        });
    }
}

async fn emit_terminal_progress(
    tx: &Option<mpsc::Sender<TransferProgressEvent>>,
    offer: &FileOffer,
    file_name: &str,
    bytes_transferred: u64,
    speed_bps: f64,
    state: TransferItemState,
) {
    if let Some(tx) = tx {
        let _ = tx
            .send(TransferProgressEvent {
                transfer_id: offer.transfer_id,
                batch_id: offer.batch_id,
                direction: offer.direction,
                file_name: file_name.to_string(),
                bytes_transferred,
                total_bytes: offer.total_size,
                speed_bps,
                state,
            })
            .await;
    }
}
