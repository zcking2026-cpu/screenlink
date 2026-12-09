use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sl_protocol::{
    validate_relative_segments, DownloadKind, FileRejectReason, SkippedEntry, TransferDirection,
};
use tokio::sync::oneshot;

use crate::engine::{CancellationToken, TransferItemState};
use crate::publish::AuthorizedDirHandle;
use crate::TransferError;

const MAX_PENDING_BATCH_WAITERS: usize = 16;

/// Returns `true` if `id` belongs to the Controller-initiated (odd) ID namespace.
pub const fn is_controller_initiated_id(id: u64) -> bool {
    id % 2 == 1
}

/// Returns `true` if `id` belongs to the Host-initiated (non-zero even) ID namespace.
pub const fn is_host_initiated_id(id: u64) -> bool {
    id > 0 && id.is_multiple_of(2)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BoundTarget {
    SingleFile(u64),
    Batch(u64),
}

#[derive(Debug)]
struct PendingDownloadEntry {
    dest_handle: AuthorizedDirHandle,
    expected_kind: DownloadKind,
    bound: Option<BoundTarget>,
}

/// Receiver-owned pending download authorization table.
///
/// Guarantees that Controller-initiated downloads always write strictly into the receiver's
/// chosen `local_dest_dir` (ignoring any remote `target_dir`), enforces single binding per
/// `request_id` matching `expected_kind`, and rejects unsolicited Host→Controller pushes.
#[derive(Debug, Default)]
pub struct PendingDownloadRegistry {
    entries: HashMap<u64, PendingDownloadEntry>,
    batch_to_request: HashMap<u64, u64>,
    transfer_to_request: HashMap<u64, u64>,
}

impl PendingDownloadRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &mut self,
        request_id: u64,
        local_dest_dir: PathBuf,
        expected_kind: DownloadKind,
    ) -> Result<(), TransferError> {
        if self.entries.contains_key(&request_id) {
            return Err(TransferError::InvalidState(format!(
                "pending download request_id {request_id} is already registered"
            )));
        }

        if let Ok(meta) = std::fs::symlink_metadata(&local_dest_dir) {
            if meta.file_type().is_symlink() {
                return Err(TransferError::SymlinkRejected(
                    local_dest_dir.display().to_string(),
                ));
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
                if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    return Err(TransferError::SymlinkRejected(
                        local_dest_dir.display().to_string(),
                    ));
                }
            }
        } else {
            std::fs::create_dir_all(&local_dest_dir)?;
        }

        let dest_handle = AuthorizedDirHandle::open_root(&local_dest_dir)?;
        self.entries.insert(
            request_id,
            PendingDownloadEntry {
                dest_handle,
                expected_kind,
                bound: None,
            },
        );
        Ok(())
    }

    pub fn bind_single_file(
        &mut self,
        request_id: u64,
        transfer_id: u64,
    ) -> Result<AuthorizedDirHandle, FileRejectReason> {
        let entry = self
            .entries
            .get_mut(&request_id)
            .ok_or(FileRejectReason::UnsolicitedPushNotAllowed)?;

        if entry.expected_kind != DownloadKind::SingleFile {
            return Err(FileRejectReason::WrongKind);
        }
        if entry.bound.is_some() {
            return Err(FileRejectReason::AlreadyBound);
        }
        if entry.dest_handle.verify_still_bound().is_err() {
            return Err(FileRejectReason::UnauthorizedTarget);
        }

        entry.bound = Some(BoundTarget::SingleFile(transfer_id));
        self.transfer_to_request.insert(transfer_id, request_id);
        Ok(entry.dest_handle.clone())
    }

    pub fn bind_batch(
        &mut self,
        request_id: u64,
        batch_id: u64,
    ) -> Result<AuthorizedDirHandle, FileRejectReason> {
        let entry = self
            .entries
            .get_mut(&request_id)
            .ok_or(FileRejectReason::UnsolicitedPushNotAllowed)?;

        if entry.expected_kind != DownloadKind::FolderBatch {
            return Err(FileRejectReason::WrongKind);
        }
        if entry.bound.is_some() {
            return Err(FileRejectReason::AlreadyBound);
        }
        if entry.dest_handle.verify_still_bound().is_err() {
            return Err(FileRejectReason::UnauthorizedTarget);
        }

        entry.bound = Some(BoundTarget::Batch(batch_id));
        self.batch_to_request.insert(batch_id, request_id);
        Ok(entry.dest_handle.clone())
    }

    pub fn retire_request(&mut self, request_id: u64) {
        if let Some(entry) = self.entries.remove(&request_id) {
            match entry.bound {
                Some(BoundTarget::Batch(batch_id)) => {
                    self.batch_to_request.remove(&batch_id);
                }
                Some(BoundTarget::SingleFile(transfer_id)) => {
                    self.transfer_to_request.remove(&transfer_id);
                }
                None => {}
            }
        }
    }

    pub fn retire_batch(&mut self, batch_id: u64) {
        if let Some(request_id) = self.batch_to_request.remove(&batch_id) {
            self.entries.remove(&request_id);
        }
    }

    pub fn retire_single_file(&mut self, transfer_id: u64) {
        if let Some(request_id) = self.transfer_to_request.remove(&transfer_id) {
            self.entries.remove(&request_id);
        }
    }

    pub fn clear_all(&mut self) {
        self.entries.clear();
        self.batch_to_request.clear();
        self.transfer_to_request.clear();
    }

    pub fn is_pending(&self, request_id: u64) -> bool {
        self.entries.contains_key(&request_id)
    }

    pub fn request_for_batch(&self, batch_id: u64) -> Option<u64> {
        self.batch_to_request.get(&batch_id).copied()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchSummary {
    pub batch_id: u64,
    pub request_id: Option<u64>,
    pub root_path: PathBuf,
    pub completed_files: u64,
    pub failed_files: u64,
    pub cancelled_files: u64,
    pub declared_dirs: u64,
    pub skipped_entries: Vec<SkippedEntry>,
}

#[derive(Debug)]
struct DeclaredBatchCompletion {
    total_offered_files: u64,
    total_declared_dirs: u64,
    skipped_entries: Vec<SkippedEntry>,
}

#[derive(Debug)]
struct BatchState {
    batch_id: u64,
    request_id: Option<u64>,
    root_handle: AuthorizedDirHandle,
    root_path: PathBuf,
    declared_dirs_applied: u64,
    completed_files: u64,
    failed_files: u64,
    cancelled_files: u64,
    terminal_transfer_ids: HashSet<u64>,
    transfer_tokens: HashMap<u64, CancellationToken>,
    batch_cancel: CancellationToken,
    completion_declared: Option<DeclaredBatchCompletion>,
}

impl BatchState {
    fn terminal_files(&self) -> u64 {
        self.completed_files + self.failed_files + self.cancelled_files
    }

    fn is_ready_to_finalize(&self) -> bool {
        let Some(decl) = &self.completion_declared else {
            return false;
        };
        self.declared_dirs_applied >= decl.total_declared_dirs
            && self.terminal_files() >= decl.total_offered_files
    }
}

#[derive(Debug)]
struct PendingWaiter {
    transfer_id: u64,
    tx: oneshot::Sender<Result<AuthorizedDirHandle, FileRejectReason>>,
}

#[derive(Debug, Default)]
struct BatchTrackerInner {
    active_batches: HashMap<u64, BatchState>,
    pending_waiters: HashMap<u64, Vec<PendingWaiter>>,
    rejected_batches: HashSet<u64>,
    completed_batches: HashSet<u64>,
    transfer_to_batch: HashMap<u64, u64>,
    standalone_tokens: HashMap<(TransferDirection, u64), CancellationToken>,
}

impl BatchTrackerInner {
    fn prune_closed_waiters(&mut self) {
        self.pending_waiters.retain(|_, waiters| {
            waiters.retain(|w| !w.tx.is_closed());
            !waiters.is_empty()
        });
    }

    fn total_pending_waiters(&self) -> usize {
        self.pending_waiters.values().map(Vec::len).sum()
    }
}

/// Session-level recursive folder completion, cross-stream early-offer waiter, and cancellation
/// coordinator. Cloneable handle safe to share across Control and FileTransfer stream tasks.
#[derive(Clone, Debug)]
pub struct BatchTracker {
    inner: Arc<Mutex<BatchTrackerInner>>,
    pending_registry: Option<Arc<Mutex<PendingDownloadRegistry>>>,
}

impl Default for BatchTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl BatchTracker {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(BatchTrackerInner::default())),
            pending_registry: None,
        }
    }

    pub fn with_registry(registry: Arc<Mutex<PendingDownloadRegistry>>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(BatchTrackerInner::default())),
            pending_registry: Some(registry),
        }
    }

    /// Handle incoming `BatchStart`: create a collision-safe root folder (`project` / `project (1)`)
    /// inside the pinned `dest_handle` and immediately admit any early `FileOffer(batch_id)` waiters.
    pub fn on_batch_start(
        &self,
        batch_id: u64,
        request_id: Option<u64>,
        root_folder_name: &str,
        dest_handle: AuthorizedDirHandle,
    ) -> Result<PathBuf, TransferError> {
        validate_relative_segments(&[root_folder_name.to_string()])?;

        {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.active_batches.contains_key(&batch_id) {
                return Err(TransferError::InvalidState(format!(
                    "batch_id {batch_id} is already active"
                )));
            }
            if inner.rejected_batches.contains(&batch_id) {
                return Err(TransferError::BatchRejected(format!(
                    "batch_id {batch_id} was already rejected or cancelled"
                )));
            }
            if inner.completed_batches.contains(&batch_id) {
                return Err(TransferError::InvalidState(format!(
                    "batch_id {batch_id} has already completed"
                )));
            }
        }

        let root_handle = dest_handle.create_collision_safe_subdir(root_folder_name)?;
        let root_path = root_handle.path().to_path_buf();

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.active_batches.contains_key(&batch_id) {
            return Err(TransferError::InvalidState(format!(
                "batch_id {batch_id} became active concurrently"
            )));
        }
        if inner.rejected_batches.contains(&batch_id) {
            return Err(TransferError::BatchRejected(format!(
                "batch_id {batch_id} was rejected concurrently"
            )));
        }
        if inner.completed_batches.contains(&batch_id) {
            return Err(TransferError::InvalidState(format!(
                "batch_id {batch_id} already completed concurrently"
            )));
        }

        let batch_cancel = CancellationToken::new();
        let mut transfer_tokens = HashMap::new();

        if let Some(waiters) = inner.pending_waiters.remove(&batch_id) {
            for waiter in waiters {
                let child_tok = batch_cancel.child_token();
                if waiter.tx.send(Ok(root_handle.clone())).is_ok() {
                    transfer_tokens.insert(waiter.transfer_id, child_tok);
                    inner.transfer_to_batch.insert(waiter.transfer_id, batch_id);
                }
            }
        }

        inner.active_batches.insert(
            batch_id,
            BatchState {
                batch_id,
                request_id,
                root_handle,
                root_path: root_path.clone(),
                declared_dirs_applied: 0,
                completed_files: 0,
                failed_files: 0,
                cancelled_files: 0,
                terminal_transfer_ids: HashSet::new(),
                transfer_tokens,
                batch_cancel,
                completion_declared: None,
            },
        );

        Ok(root_path)
    }

    /// Create a declared (possibly nested/empty) subdirectory inside the pinned batch root.
    pub fn on_batch_dir(
        &self,
        batch_id: u64,
        relative_segments: &[String],
    ) -> Result<(), TransferError> {
        validate_relative_segments(relative_segments)?;

        let root_handle = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let batch = inner
                .active_batches
                .get(&batch_id)
                .ok_or(TransferError::BatchNotFound(batch_id))?;
            if batch.batch_cancel.is_cancelled() {
                return Err(TransferError::Cancelled);
            }
            batch.root_handle.clone()
        };

        let _ = root_handle.open_subdir_safe(relative_segments)?;

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(batch) = inner.active_batches.get_mut(&batch_id) {
            batch.declared_dirs_applied += 1;
        }
        Ok(())
    }

    /// Admit a file stream belonging to `batch_id`, waiting up to `timeout` if `FileOffer(batch_id)`
    /// raced ahead of `BatchStart` across QUIC streams (bounded to 16 concurrent waiters).
    pub async fn wait_or_bind_batch_file(
        &self,
        batch_id: u64,
        transfer_id: u64,
        timeout: Duration,
    ) -> Result<AuthorizedDirHandle, FileRejectReason> {
        let mut rx = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(batch) = inner.active_batches.get_mut(&batch_id) {
                if batch.batch_cancel.is_cancelled() {
                    return Err(FileRejectReason::UnauthorizedTarget);
                }
                let child_tok = batch.batch_cancel.child_token();
                batch.transfer_tokens.insert(transfer_id, child_tok);
                let handle = batch.root_handle.clone();
                inner.transfer_to_batch.insert(transfer_id, batch_id);
                return Ok(handle);
            }
            if inner.rejected_batches.contains(&batch_id)
                || inner.completed_batches.contains(&batch_id)
            {
                return Err(FileRejectReason::UnauthorizedTarget);
            }
            inner.prune_closed_waiters();
            if inner.total_pending_waiters() >= MAX_PENDING_BATCH_WAITERS {
                return Err(FileRejectReason::CapacityExceeded);
            }

            let (tx, rx) = oneshot::channel();
            inner
                .pending_waiters
                .entry(batch_id)
                .or_default()
                .push(PendingWaiter { transfer_id, tx });
            rx
        };

        match tokio::time::timeout(timeout, &mut rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_closed)) => Err(FileRejectReason::UnauthorizedTarget),
            Err(_elapsed) => {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(waiters) = inner.pending_waiters.get_mut(&batch_id) {
                    waiters.retain(|w| w.transfer_id != transfer_id);
                    if waiters.is_empty() {
                        inner.pending_waiters.remove(&batch_id);
                    }
                }
                // If `on_batch_start` resolved this waiter right as the timeout fired,
                // honor the already-delivered result to keep active_transfers consistent.
                if let Ok(result) = rx.try_recv() {
                    return result;
                }
                Err(FileRejectReason::UnauthorizedTarget)
            }
        }
    }

    /// Record a terminal state (`Completed`, `Failed`, or `Cancelled`) for a file in `batch_id`.
    /// Returns `Some(BatchSummary)` once `BatchComplete` has been received AND all declared dirs
    /// and files have reached terminal state.
    pub fn on_batch_file_terminal(
        &self,
        batch_id: u64,
        transfer_id: u64,
        state: TransferItemState,
    ) -> Option<BatchSummary> {
        let summary = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let batch = inner.active_batches.get_mut(&batch_id)?;

            match state {
                TransferItemState::Completed(_) => {
                    if !batch.terminal_transfer_ids.insert(transfer_id) {
                        return None;
                    }
                    batch.completed_files += 1;
                }
                TransferItemState::Failed(_) => {
                    if !batch.terminal_transfer_ids.insert(transfer_id) {
                        return None;
                    }
                    batch.failed_files += 1;
                }
                TransferItemState::Cancelled => {
                    if !batch.terminal_transfer_ids.insert(transfer_id) {
                        return None;
                    }
                    batch.cancelled_files += 1;
                }
                TransferItemState::Queued | TransferItemState::Active => return None,
            }

            batch.transfer_tokens.remove(&transfer_id);
            inner.transfer_to_batch.remove(&transfer_id);

            try_finalize_batch(&mut inner, batch_id)
        };

        if let Some(ref s) = summary {
            self.retire_in_registry(s.batch_id, s.request_id);
        }
        summary
    }

    /// Record `BatchComplete` for `batch_id`. Returns `Some(BatchSummary)` immediately if all
    /// declared directories and files (including 0-file pure empty-directory trees) are already
    /// terminal, or `None` if files are still in flight.
    pub fn on_batch_complete(
        &self,
        batch_id: u64,
        total_offered_files: u64,
        total_declared_dirs: u64,
        skipped_entries: Vec<SkippedEntry>,
    ) -> Option<BatchSummary> {
        let summary = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let batch = inner.active_batches.get_mut(&batch_id)?;
            batch.completion_declared = Some(DeclaredBatchCompletion {
                total_offered_files,
                total_declared_dirs,
                skipped_entries,
            });
            try_finalize_batch(&mut inner, batch_id)
        };

        if let Some(ref s) = summary {
            self.retire_in_registry(s.batch_id, s.request_id);
        }
        summary
    }

    /// Reject `batch_id`: wakes any early pending waiters with rejection, cancels active child
    /// transfers if any, and retires pending request authorization immediately.
    pub fn on_batch_rejected(&self, batch_id: u64) {
        let request_id = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.rejected_batches.insert(batch_id);
            if let Some(waiters) = inner.pending_waiters.remove(&batch_id) {
                for waiter in waiters {
                    let _ = waiter.tx.send(Err(FileRejectReason::UnauthorizedTarget));
                }
            }
            if let Some(batch) = inner.active_batches.remove(&batch_id) {
                batch.batch_cancel.cancel();
                for tid in batch.transfer_tokens.keys() {
                    inner.transfer_to_batch.remove(tid);
                }
                batch.request_id
            } else {
                None
            }
        };
        self.retire_in_registry(batch_id, request_id);
    }

    /// Register a standalone (non-batch) transfer token scoped by direction so `cancel_transfer`
    /// cancels both standalone and batch transfers uniformly without cross-direction collisions.
    pub fn register_standalone_transfer(
        &self,
        direction: TransferDirection,
        transfer_id: u64,
        cancel: CancellationToken,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .standalone_tokens
            .insert((direction, transfer_id), cancel);
    }

    /// Remove a finished standalone transfer token for `direction`.
    pub fn remove_standalone_transfer(&self, direction: TransferDirection, transfer_id: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.standalone_tokens.remove(&(direction, transfer_id));
    }

    /// Retrieve the active standalone [`CancellationToken`] for `(direction, transfer_id)`.
    pub fn token_for_standalone(
        &self,
        direction: TransferDirection,
        transfer_id: u64,
    ) -> Option<CancellationToken> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .standalone_tokens
            .get(&(direction, transfer_id))
            .cloned()
    }

    /// Retrieve the active [`CancellationToken`] for `transfer_id` (batch or standalone).
    pub fn token_for_transfer(&self, transfer_id: u64) -> Option<CancellationToken> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&batch_id) = inner.transfer_to_batch.get(&transfer_id) {
            if let Some(batch) = inner.active_batches.get(&batch_id) {
                if let Some(tok) = batch.transfer_tokens.get(&transfer_id) {
                    return Some(tok.clone());
                }
            }
        }
        inner
            .standalone_tokens
            .get(&(TransferDirection::Upload, transfer_id))
            .or_else(|| {
                inner
                    .standalone_tokens
                    .get(&(TransferDirection::Download, transfer_id))
            })
            .cloned()
    }

    /// Cancel a standalone transfer strictly within `direction`.
    pub fn cancel_transfer_for_direction(&self, direction: TransferDirection, transfer_id: u64) {
        if let Some(tok) = self.token_for_standalone(direction, transfer_id) {
            tok.cancel();
        }
    }

    /// Cancel an individual transfer (batch member or standalone across directions).
    pub fn cancel_transfer(&self, transfer_id: u64) {
        let tokens: Vec<CancellationToken> = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            if let Some(&batch_id) = inner.transfer_to_batch.get(&transfer_id) {
                if let Some(batch) = inner.active_batches.get(&batch_id) {
                    if let Some(tok) = batch.transfer_tokens.get(&transfer_id) {
                        out.push(tok.clone());
                    }
                }
            }
            if let Some(tok) = inner
                .standalone_tokens
                .get(&(TransferDirection::Upload, transfer_id))
            {
                out.push(tok.clone());
            }
            if let Some(tok) = inner
                .standalone_tokens
                .get(&(TransferDirection::Download, transfer_id))
            {
                out.push(tok.clone());
            }
            out
        };
        for tok in tokens {
            tok.cancel();
        }
    }

    /// Cancel an entire batch: cancels its root and all child transfer tokens, wakes any waiting
    /// early offers with rejection, and retires pending request authorization.
    pub fn cancel_batch(&self, batch_id: u64) {
        let request_id = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.rejected_batches.insert(batch_id);
            if let Some(waiters) = inner.pending_waiters.remove(&batch_id) {
                for waiter in waiters {
                    let _ = waiter.tx.send(Err(FileRejectReason::UnauthorizedTarget));
                }
            }
            if let Some(batch) = inner.active_batches.remove(&batch_id) {
                batch.batch_cancel.cancel();
                for tid in batch.transfer_tokens.keys() {
                    inner.transfer_to_batch.remove(tid);
                }
                batch.request_id
            } else {
                None
            }
        };
        self.retire_in_registry(batch_id, request_id);
    }

    fn retire_in_registry(&self, batch_id: u64, request_id: Option<u64>) {
        if let Some(registry) = &self.pending_registry {
            let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.retire_batch(batch_id);
            if let Some(req_id) = request_id {
                reg.retire_request(req_id);
            }
        }
    }
}

fn try_finalize_batch(inner: &mut BatchTrackerInner, batch_id: u64) -> Option<BatchSummary> {
    let ready = inner
        .active_batches
        .get(&batch_id)
        .is_some_and(BatchState::is_ready_to_finalize);
    if !ready {
        return None;
    }

    let batch = inner.active_batches.remove(&batch_id)?;
    for tid in batch.transfer_tokens.keys() {
        inner.transfer_to_batch.remove(tid);
    }
    inner.completed_batches.insert(batch_id);
    let decl = batch.completion_declared?;

    Some(BatchSummary {
        batch_id: batch.batch_id,
        request_id: batch.request_id,
        root_path: batch.root_path,
        completed_files: batch.completed_files,
        failed_files: batch.failed_files,
        cancelled_files: batch.cancelled_files,
        declared_dirs: batch.declared_dirs_applied,
        skipped_entries: decl.skipped_entries,
    })
}
