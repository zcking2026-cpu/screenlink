use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

const INTERACTIVE_WINDOW: Duration = Duration::from_millis(300);
const INTERACTIVE_BUDGET_FACTOR: f64 = 0.25;
const RTT_INFLATION_THRESHOLD_MS: f64 = 15.0;
const RTT_DECREASE_FACTOR: f64 = 0.5;
const MAX_SLEEP_QUANTUM_SECS: f64 = 0.05;
const MIN_SLEEP_QUANTUM_SECS: f64 = 0.0005;
const BURST_WINDOW_SECS: f64 = 0.15;

#[derive(Debug)]
struct PacerState {
    max_rate_bps: u64,
    min_rate_bps: u64,
    current_ceiling_bps: u64,
    base_rtt_ms: Option<f64>,
    interactive_until: Option<Instant>,
    tokens: f64,
    last_refill: Instant,
}

impl PacerState {
    fn new(max_rate_bytes_per_sec: u64) -> Self {
        let max_rate_bps = max_rate_bytes_per_sec.max(1);
        let min_rate_bps = (max_rate_bps / 20).max(1);
        Self {
            max_rate_bps,
            min_rate_bps,
            current_ceiling_bps: max_rate_bps,
            base_rtt_ms: None,
            interactive_until: None,
            tokens: 0.0,
            last_refill: Instant::now(),
        }
    }

    fn effective_rate_at(&self, now: Instant) -> u64 {
        let ceiling = self.current_ceiling_bps.max(1);
        if self.interactive_until.is_some_and(|until| now < until) {
            ((ceiling as f64 * INTERACTIVE_BUDGET_FACTOR).round() as u64).max(1)
        } else {
            ceiling
        }
    }

    fn burst_cap_for(rate_bps: u64) -> f64 {
        (rate_bps as f64 * BURST_WINDOW_SECS).max(1.0)
    }

    fn refill(&mut self, now: Instant) -> u64 {
        let rate = self.effective_rate_at(now);
        let elapsed = now.saturating_duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        let cap = Self::burst_cap_for(rate);
        self.tokens = (self.tokens + elapsed * rate as f64).min(cap);
        rate
    }
}

#[derive(Debug)]
pub struct AggregateFilePacer {
    state: Mutex<PacerState>,
    acquire_gate: tokio::sync::Mutex<()>,
}

impl AggregateFilePacer {
    pub fn new(initial_rate_bytes_per_sec: u64) -> Self {
        Self {
            state: Mutex::new(PacerState::new(initial_rate_bytes_per_sec)),
            acquire_gate: tokio::sync::Mutex::new(()),
        }
    }

    pub fn with_max_rate(max_rate_bytes_per_sec: u64) -> Self {
        Self::new(max_rate_bytes_per_sec)
    }

    pub fn notify_interactive_activity(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        state.refill(now);
        state.interactive_until = Some(now + INTERACTIVE_WINDOW);
        let new_rate = state.effective_rate_at(now);
        state.tokens = state.tokens.min(PacerState::burst_cap_for(new_rate));
    }

    pub fn update_rtt_sample(&self, rtt_ms: f64) {
        if !rtt_ms.is_finite() || rtt_ms < 0.0 {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        state.refill(now);

        let base = match state.base_rtt_ms {
            Some(existing) if existing <= rtt_ms => existing,
            _ => {
                state.base_rtt_ms = Some(rtt_ms);
                rtt_ms
            }
        };

        if rtt_ms > base + RTT_INFLATION_THRESHOLD_MS {
            let reduced = (state.current_ceiling_bps as f64 * RTT_DECREASE_FACTOR).round() as u64;
            state.current_ceiling_bps = reduced.max(state.min_rate_bps);
        } else {
            let recovery_step = (state.max_rate_bps / 10).max(1);
            state.current_ceiling_bps = state
                .current_ceiling_bps
                .saturating_add(recovery_step)
                .min(state.max_rate_bps);
        }

        let new_rate = state.effective_rate_at(now);
        state.tokens = state.tokens.min(PacerState::burst_cap_for(new_rate));
    }

    pub fn effective_rate_bps(&self) -> u64 {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.effective_rate_at(Instant::now())
    }

    pub async fn acquire(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let _gate = self.acquire_gate.lock().await;
        let mut remaining = bytes as f64;

        while remaining > 0.0 {
            let sleep_dur = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                let rate = state.refill(now) as f64;

                if state.tokens >= remaining {
                    state.tokens -= remaining;
                    remaining = 0.0;
                    None
                } else {
                    if state.tokens > 0.0 {
                        remaining -= state.tokens;
                        state.tokens = 0.0;
                    }
                    let needed_secs = (remaining / rate)
                        .clamp(MIN_SLEEP_QUANTUM_SECS, MAX_SLEEP_QUANTUM_SECS);
                    Some(Duration::from_secs_f64(needed_secs))
                }
            };

            if let Some(dur) = sleep_dur {
                tokio::time::sleep(dur).await;
            }
        }
    }
}

#[derive(Debug)]
struct LimiterWaiter {
    id: u64,
    notify: Arc<Notify>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum LimiterTier {
    Control,
    Video,
    File,
}

#[derive(Debug)]
struct LimiterState {
    rate_bps: u64,
    burst_cap: f64,
    tokens: f64,
    last_refill: Instant,
    next_waiter_id: u64,
    control_queue: VecDeque<LimiterWaiter>,
    video_queue: VecDeque<LimiterWaiter>,
    file_queue: VecDeque<LimiterWaiter>,
}

impl LimiterState {
    fn new(bytes_per_sec: u64) -> Self {
        let rate_bps = bytes_per_sec.max(1);
        let burst_cap = (rate_bps as f64 * BURST_WINDOW_SECS).max(1.0);
        Self {
            rate_bps,
            burst_cap,
            tokens: 0.0,
            last_refill: Instant::now(),
            next_waiter_id: 1,
            control_queue: VecDeque::new(),
            video_queue: VecDeque::new(),
            file_queue: VecDeque::new(),
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        self.tokens = (self.tokens + elapsed * self.rate_bps as f64).min(self.burst_cap);
    }

    fn is_eligible(&self, id: u64, tier: LimiterTier) -> bool {
        match tier {
            LimiterTier::Control => self.control_queue.front().is_some_and(|w| w.id == id),
            LimiterTier::Video => {
                self.control_queue.is_empty()
                    && self.video_queue.front().is_some_and(|w| w.id == id)
            }
            LimiterTier::File => {
                self.control_queue.is_empty()
                    && self.video_queue.is_empty()
                    && self.file_queue.front().is_some_and(|w| w.id == id)
            }
        }
    }

    fn remove_and_wake_next(&mut self, id: u64, tier: LimiterTier) {
        let queue = match tier {
            LimiterTier::Control => &mut self.control_queue,
            LimiterTier::Video => &mut self.video_queue,
            LimiterTier::File => &mut self.file_queue,
        };
        if let Some(pos) = queue.iter().position(|w| w.id == id) {
            queue.remove(pos);
        }
        if let Some(next) = self.control_queue.front() {
            next.notify.notify_one();
        } else if let Some(next) = self.video_queue.front() {
            next.notify.notify_one();
        } else if let Some(next) = self.file_queue.front() {
            next.notify.notify_one();
        }
    }
}

struct QueueGuard<'a> {
    state: &'a Mutex<LimiterState>,
    id: u64,
    tier: LimiterTier,
    active: bool,
}

impl<'a> QueueGuard<'a> {
    fn complete(mut self) {
        self.active = false;
    }
}

impl Drop for QueueGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.remove_and_wake_next(self.id, self.tier);
        }
    }
}

#[derive(Debug)]
pub struct SharedLinkLimiter {
    state: Mutex<LimiterState>,
}

impl SharedLinkLimiter {
    pub fn new(bytes_per_sec: u64) -> Self {
        Self {
            state: Mutex::new(LimiterState::new(bytes_per_sec)),
        }
    }

    pub fn rate_bps(&self) -> u64 {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.rate_bps
    }

    pub async fn acquire(&self, bytes: usize) {
        self.acquire_tier(bytes, LimiterTier::File).await;
    }

    pub async fn acquire_video(&self, bytes: usize) {
        self.acquire_tier(bytes, LimiterTier::Video).await;
    }

    pub async fn acquire_priority(&self, bytes: usize, high_priority: bool) {
        let tier = if high_priority {
            LimiterTier::Control
        } else {
            LimiterTier::File
        };
        self.acquire_tier(bytes, tier).await;
    }

    async fn acquire_tier(&self, bytes: usize, tier: LimiterTier) {
        if bytes == 0 {
            return;
        }

        let notify = Arc::new(Notify::new());
        let id = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let id = state.next_waiter_id;
            state.next_waiter_id = state.next_waiter_id.wrapping_add(1).max(1);
            let waiter = LimiterWaiter {
                id,
                notify: Arc::clone(&notify),
            };
            match tier {
                LimiterTier::Control => state.control_queue.push_back(waiter),
                LimiterTier::Video => state.video_queue.push_back(waiter),
                LimiterTier::File => state.file_queue.push_back(waiter),
            }
            id
        };

        let guard = QueueGuard {
            state: &self.state,
            id,
            tier,
            active: true,
        };

        let mut remaining = bytes as f64;

        loop {
            enum Step {
                Done,
                WaitTurn,
                Sleep(Duration),
            }

            let step = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                state.refill(now);

                if !state.is_eligible(id, tier) {
                    Step::WaitTurn
                } else if state.tokens >= remaining {
                    state.tokens -= remaining;
                    state.remove_and_wake_next(id, tier);
                    Step::Done
                } else {
                    if state.tokens > 0.0 {
                        remaining -= state.tokens;
                        state.tokens = 0.0;
                    }
                    let needed_secs = (remaining / state.rate_bps as f64)
                        .clamp(MIN_SLEEP_QUANTUM_SECS, MAX_SLEEP_QUANTUM_SECS);
                    Step::Sleep(Duration::from_secs_f64(needed_secs))
                }
            };

            match step {
                Step::Done => {
                    guard.complete();
                    return;
                }
                Step::WaitTurn => {
                    notify.notified().await;
                }
                Step::Sleep(dur) => {
                    tokio::time::sleep(dur).await;
                }
            }
        }
    }
}
