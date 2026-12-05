//! The store's close at shutdown: once the server's requests have drained, or a margin before the
//! shutdown deadline, whichever comes first. The close releases the lock and the owner file.

use std::future::Future;
use std::time::Duration;

use octo_store::Store;

use super::timer::Timer;

/// How long before the shutdown deadline the store closes while requests still run. The store's
/// own close interrupts running SQLite work after `close_grace_ms` (1.5 s), so it ends inside it.
pub const LIBRARY_CLOSE_MARGIN: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closed {
    /// Every request had ended.
    Drained,
    /// Requests still ran at `close_in`.
    Deadline,
}

/// Waits for `drained` or `close_in` on `timer`, then closes `store` (every clone sees it closed).
pub async fn close_after_drain(
    store: &Store,
    timer: &dyn Timer,
    drained: impl Future<Output = ()>,
    close_in: Duration,
) -> Closed {
    let at = timer.now() + close_in;
    let closed = tokio::select! {
        biased;
        () = drained => Closed::Drained,
        () = timer.sleep_until(at) => Closed::Deadline,
    };
    store.close().await;
    closed
}

#[cfg(test)]
#[path = "drain_tests.rs"]
mod tests;
