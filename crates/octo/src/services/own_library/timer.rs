//! Monotonic time for the library's own waits (the watcher's window, the quick-scan interval,
//! the probe interval, the racy window's wake-up), behind a seam the tests move by hand. The
//! seam's watchdog and parse deadline are bounds on real calls and use tokio's clock instead.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "own-library monotonic timer watch; holds no gate lock"
)]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

pub type Sleep = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

pub trait Timer: Send + Sync + 'static {
    /// Time since the timer's origin.
    fn now(&self) -> Duration;
    /// Resolves once `now()` has reached `at`.
    fn sleep_until(&self, at: Duration) -> Sleep;
}

#[derive(Debug)]
pub struct RealTimer {
    origin: tokio::time::Instant,
}

impl RealTimer {
    pub fn new() -> Arc<RealTimer> {
        Arc::new(RealTimer {
            origin: tokio::time::Instant::now(),
        })
    }
}

impl Timer for RealTimer {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }

    fn sleep_until(&self, at: Duration) -> Sleep {
        Box::pin(tokio::time::sleep_until(self.origin + at))
    }
}

/// A timer that moves only when told to; tests wait for sleepers instead of for time.
#[derive(Debug)]
pub struct ManualTimer {
    now: Arc<watch::Sender<Duration>>,
    sleepers: Arc<watch::Sender<usize>>,
    started: Arc<watch::Sender<u64>>,
}

struct SleeperGuard(Arc<watch::Sender<usize>>);

impl Drop for SleeperGuard {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

impl ManualTimer {
    pub fn new() -> Arc<ManualTimer> {
        Arc::new(ManualTimer {
            now: Arc::new(watch::channel(Duration::ZERO).0),
            sleepers: Arc::new(watch::channel(0).0),
            started: Arc::new(watch::channel(0).0),
        })
    }

    pub fn advance(&self, by: Duration) {
        self.now.send_modify(|now| *now += by);
    }

    /// How many sleeps are waiting now.
    pub fn sleepers(&self) -> usize {
        *self.sleepers.borrow()
    }

    /// How many sleeps have begun waiting since the timer was made.
    pub fn started(&self) -> u64 {
        *self.started.borrow()
    }

    /// Waits until at least `count` sleeps have begun waiting since the timer was made, so a
    /// test can wait for a sleep that replaced one it already saw.
    pub async fn wait_started(&self, count: u64) {
        let mut receiver = self.started.subscribe();
        receiver
            .wait_for(|started| *started >= count)
            .await
            .expect("the timer holds its sender");
    }

    /// Waits until at least `count` sleeps are waiting.
    pub async fn wait_sleepers(&self, count: usize) {
        let mut receiver = self.sleepers.subscribe();
        receiver
            .wait_for(|waiting| *waiting >= count)
            .await
            .expect("the timer holds its sender");
    }
}

impl Timer for ManualTimer {
    fn now(&self) -> Duration {
        *self.now.borrow()
    }

    fn sleep_until(&self, at: Duration) -> Sleep {
        let mut receiver = self.now.subscribe();
        let sleepers = Arc::clone(&self.sleepers);
        let started = Arc::clone(&self.started);
        Box::pin(async move {
            sleepers.send_modify(|count| *count += 1);
            started.send_modify(|count| *count += 1);
            let _guard = SleeperGuard(sleepers);
            receiver
                .wait_for(|now| *now >= at)
                .await
                .expect("the timer holds its sender");
        })
    }
}
