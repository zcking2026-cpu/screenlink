use std::fmt;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::Notify;

/// Time source abstraction supporting deterministic unit/E2E testing of cooldowns,
/// pending request expirations, and unix timestamps.
pub trait Clock: Send + Sync + fmt::Debug {
    /// Current wall-clock time as Unix epoch seconds.
    fn now_unix_secs(&self) -> i64;

    /// Monotonically increasing millisecond counter used for cooldowns and deadlines.
    fn now_millis(&self) -> u64;

    /// Optional wake-up notifier fired whenever a manual test clock advances.
    fn advance_notify(&self) -> Option<Arc<Notify>> {
        None
    }
}

/// Production clock backed by `SystemTime` (unix seconds) and `Instant` (monotonic ms).
#[derive(Debug)]
pub struct SystemClock {
    epoch: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn now_unix_secs(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
    }

    fn now_millis(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }
}

/// Deterministic clock for testing cooldowns (`10s`) and pending approval expirations (`60s`).
#[derive(Debug)]
pub struct ManualClock {
    unix_secs: AtomicI64,
    millis: AtomicU64,
    notify: Arc<Notify>,
}

impl ManualClock {
    pub fn new(initial_unix_secs: i64) -> Self {
        Self {
            unix_secs: AtomicI64::new(initial_unix_secs),
            millis: AtomicU64::new(0),
            notify: Arc::new(Notify::new()),
        }
    }

    pub fn advance(&self, delta: Duration) {
        let delta_ms = delta.as_millis() as u64;
        let prev_ms = self.millis.fetch_add(delta_ms, Ordering::SeqCst);
        let new_ms = prev_ms.saturating_add(delta_ms);
        let sec_delta = (new_ms / 1000).saturating_sub(prev_ms / 1000) as i64;
        if sec_delta > 0 {
            self.unix_secs.fetch_add(sec_delta, Ordering::SeqCst);
        }
        self.notify.notify_waiters();
    }

    pub fn advance_secs(&self, secs: u64) {
        self.advance(Duration::from_secs(secs));
    }

    pub fn advance_ms(&self, ms: u64) {
        self.advance(Duration::from_millis(ms));
    }
}

impl Clock for ManualClock {
    fn now_unix_secs(&self) -> i64 {
        self.unix_secs.load(Ordering::SeqCst)
    }

    fn now_millis(&self) -> u64 {
        self.millis.load(Ordering::SeqCst)
    }

    fn advance_notify(&self) -> Option<Arc<Notify>> {
        Some(Arc::clone(&self.notify))
    }
}
