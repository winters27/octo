//! The keeper's clock. One unit is half a heartbeat interval.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, MutexGuard};

/// How a wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    Elapsed,
    /// Woken early by [`Ticker::wake`].
    Woken,
}

/// Waits for the keeper. Only the keeper thread waits on a ticker.
pub trait Ticker: Send + Sync + 'static {
    /// Waits `halves` half heartbeat intervals, or less when woken. A wake given while nobody waits ends the next
    /// wait at once.
    fn wait(&self, halves: u32) -> Waited;
    fn wake(&self);
}

/// Real time.
pub struct RealTicker {
    interval_ms: u64,
    woken: Mutex<bool>,
    cv: Condvar,
}

impl RealTicker {
    pub fn new(interval_ms: u64) -> RealTicker {
        RealTicker {
            interval_ms,
            woken: Mutex::new(false),
            cv: Condvar::new(),
        }
    }
}

impl Ticker for RealTicker {
    fn wait(&self, halves: u32) -> Waited {
        let span = Duration::from_millis(self.interval_ms.saturating_mul(u64::from(halves)) / 2);
        let deadline = Instant::now() + span;
        let mut woken = self.woken.lock();
        loop {
            if *woken {
                *woken = false;
                return Waited::Woken;
            }
            if self.cv.wait_until(&mut woken, deadline).timed_out() {
                if *woken {
                    *woken = false;
                    return Waited::Woken;
                }
                return Waited::Elapsed;
            }
        }
    }

    fn wake(&self) {
        *self.woken.lock() = true;
        self.cv.notify_all();
    }
}

/// Time a test moves by hand. Each step it lets pass also moves the shared boot clock by as many milliseconds.
pub struct ManualTicker {
    interval_ms: u64,
    boot: Arc<AtomicU64>,
    state: Mutex<ManualState>,
    cv: Condvar,
}

#[derive(Default)]
struct ManualState {
    now: u64,
    /// (wait id, deadline) of each wait in progress.
    waiters: Vec<(u64, u64)>,
    next_id: u64,
    /// Waits with this id or a later one began after the last release.
    fresh_from: u64,
    woken: bool,
}

/// How long a test call waits for the keeper to begin a wait before it fails.
const MANUAL_LIMIT: Duration = Duration::from_secs(10);

impl ManualTicker {
    pub fn new(interval_ms: u64, boot: Arc<AtomicU64>) -> Arc<ManualTicker> {
        Arc::new(ManualTicker {
            interval_ms,
            boot,
            state: Mutex::new(ManualState::default()),
            cv: Condvar::new(),
        })
    }

    /// The boot clock this ticker moves.
    pub fn boot(&self) -> &Arc<AtomicU64> {
        &self.boot
    }

    /// Blocks until a wait that began after the last release is in progress.
    pub fn wait_for_wait(&self) {
        let mut state = self.state.lock();
        self.fresh(&mut state);
    }

    /// Blocks until a wait that began after the last release is in progress, and answers how many half intervals
    /// are left of it.
    pub fn wait_length(&self) -> u64 {
        let mut state = self.state.lock();
        let deadline = self.fresh(&mut state);
        deadline.saturating_sub(state.now)
    }

    /// Lets the current wait end, and returns at once.
    pub fn release(&self) {
        let mut state = self.state.lock();
        let deadline = self.fresh(&mut state);
        let halves = deadline.saturating_sub(state.now);
        self.advance_locked(&mut state, halves);
        state.fresh_from = state.next_id;
    }

    /// Lets the current wait end, then blocks until the keeper has done its work and begun its next wait.
    pub fn tick(&self) {
        self.release();
        self.wait_for_wait();
    }

    /// Moves time by `halves` without regard to any wait.
    pub fn advance(&self, halves: u64) {
        let mut state = self.state.lock();
        self.advance_locked(&mut state, halves);
    }

    fn advance_locked(&self, state: &mut ManualState, halves: u64) {
        state.now += halves;
        self.boot
            .fetch_add(halves.saturating_mul(self.interval_ms) / 2, Ordering::SeqCst);
        self.cv.notify_all();
    }

    fn fresh(&self, state: &mut MutexGuard<'_, ManualState>) -> u64 {
        let end = Instant::now() + MANUAL_LIMIT;
        loop {
            let fresh_from = state.fresh_from;
            if let Some(&(_, deadline)) = state.waiters.iter().find(|(id, _)| *id >= fresh_from) {
                return deadline;
            }
            if self.cv.wait_until(state, end).timed_out() {
                panic!("the keeper began no wait within 10 s");
            }
        }
    }
}

impl Ticker for ManualTicker {
    fn wait(&self, halves: u32) -> Waited {
        let mut state = self.state.lock();
        let id = state.next_id;
        state.next_id += 1;
        let deadline = state.now + u64::from(halves);
        state.waiters.push((id, deadline));
        self.cv.notify_all();
        let answer = loop {
            if state.woken {
                state.woken = false;
                break Waited::Woken;
            }
            if state.now >= deadline {
                break Waited::Elapsed;
            }
            self.cv.wait(&mut state);
        };
        state.waiters.retain(|(waiter, _)| *waiter != id);
        self.cv.notify_all();
        answer
    }

    fn wake(&self) {
        self.state.lock().woken = true;
        self.cv.notify_all();
    }
}
