//! Borrow-checked lock bundle, capability aliases, `GateParts`, and the HTTP `Unlocked` extractor.
//!
//! Every gated lock guard carries a `Loan<'l>` minted only from `Unlocked` or `LockOnly`. While
//! any guard lives, the borrow checker refuses any `&mut Unlocked` call (checks or cross-root
//! waits), and `'static` spawns cannot capture the borrowed capability.

use std::collections::HashSet;
use std::ops::Deref;
use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::request::Parts;
use octo_gate_ticket::{
    GatedMutex, GatedMutexGuard, GatedOwnedMutexGuard, GatedOwnedRwLockReadGuard, GatedOwnedRwLockWriteGuard,
    GatedOwnedSemaphorePermit, GatedRwLock, GatedRwLockReadGuard, GatedRwLockWriteGuard, GatedSemaphore,
    GatedSemaphorePermit, Loan, SemaphoreClosed, TryAcquireError, ViolationLog,
};
use parking_lot::Mutex as SyncMutex;
#[allow(
    clippy::disallowed_types,
    reason = "internal wake primitive for Claims; every Claim borrows a Loan and never checks while held"
)]
use tokio::sync::Notify;
use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock, Semaphore as TokioSemaphore};

use super::check::PlacementGate;
use super::spawner::RootSpawner;
use crate::app::AppState;

/// Private capability key allowing only `services::gate` to construct `Unlocked`, `LockOnly`, and
/// `WakeTicket`.
#[derive(Debug)]
pub struct GateKey {
    _sealed: (),
}

impl GateKey {
    pub(in crate::services::gate) const fn new() -> Self {
        Self { _sealed: () }
    }
}

/// Per-path exclusion table for family pool moves.
///
/// Every active claim holds a [`Loan`] borrowed from [`Unlocked`] or [`LockOnly`], so the borrow
/// checker refuses any gate check or cross-root wait while a pool claim is held.
pub struct Claims {
    held: SyncMutex<HashSet<String>>,
    #[allow(
        clippy::disallowed_types,
        reason = "a pool claim's own wake primitive; holders borrow a Loan and never check while held"
    )]
    freed: Notify,
}

impl std::fmt::Debug for Claims {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Claims")
            .field("held_count", &self.held.lock().len())
            .finish()
    }
}

impl Default for Claims {
    fn default() -> Self {
        Self::new()
    }
}

impl Claims {
    /// Creates an empty pool claims table.
    pub fn new() -> Self {
        #[allow(
            clippy::disallowed_methods,
            reason = "a pool claim's own wake primitive; holders borrow a Loan and never check while held"
        )]
        let freed = Notify::new();
        Self {
            held: SyncMutex::new(HashSet::new()),
            freed,
        }
    }

    /// Attempts to claim every path in `paths` at once without waiting, tying the returned
    /// [`Claim`] to `loan`. Returns `None` if any path is currently held.
    pub fn try_claim<'l>(self: &Arc<Self>, loan: Loan<'l>, paths: &[&str]) -> Option<Claim<'l>> {
        let paths = self.try_hold_paths(paths)?;
        Some(Claim {
            claims: Arc::clone(self),
            paths,
            _loan: loan,
        })
    }

    /// Waits until none of `paths` is held, then claims all of them atomically so two tasks
    /// claiming overlapping sets in opposite orders never deadlock.
    pub async fn claim<'l>(self: &Arc<Self>, loan: Loan<'l>, paths: &[&str]) -> Claim<'l> {
        let mut sorted: Vec<String> = paths.iter().map(|path| (*path).to_string()).collect();
        sorted.sort();
        sorted.dedup();
        loop {
            #[allow(
                clippy::disallowed_methods,
                reason = "a pool claim's own wait inside lock entry; holders borrow a Loan and never check while held"
            )]
            let freed = self.freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            {
                let mut held = self.held.lock();
                if sorted.iter().all(|path| !held.contains(path)) {
                    held.extend(sorted.iter().cloned());
                    return Claim {
                        claims: Arc::clone(self),
                        paths: sorted,
                        _loan: loan,
                    };
                }
            }
            freed.await;
        }
    }

    /// Non-blocking path hold for whole-library tidy jobs that already hold the exclusive write
    /// lock and must never wait on a pool claim.
    pub(crate) fn try_hold_paths(&self, paths: &[&str]) -> Option<Vec<String>> {
        let mut sorted: Vec<String> = paths.iter().map(|path| (*path).to_string()).collect();
        sorted.sort();
        sorted.dedup();
        let mut held = self.held.lock();
        if sorted.iter().any(|path| held.contains(path)) {
            return None;
        }
        held.extend(sorted.iter().cloned());
        Some(sorted)
    }

    /// Releases a previously held set of paths and wakes waiting claimers.
    pub(crate) fn release_paths(&self, paths: &[String]) {
        {
            let mut held = self.held.lock();
            for path in paths {
                held.remove(path);
            }
        }
        self.freed.notify_waiters();
    }
}

/// Active hold on a set of family pool paths, tied to a capability [`Loan`].
#[derive(Debug)]
pub struct Claim<'l> {
    claims: Arc<Claims>,
    paths: Vec<String>,
    _loan: Loan<'l>,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.claims.release_paths(&self.paths);
    }
}

/// Shared handle to the server's gated lock primitives.
#[derive(Clone, Debug)]
pub struct Locks {
    /// Serializes download preparation, placement, tagging, and mapping registration.
    pub download: Arc<GatedSemaphore>,
    /// Coordinates whole-library jobs (write) against placements and sidecar writes (read).
    pub write: Arc<GatedRwLock<()>>,
    /// Serializes directory creation and final moves into the music folder and pool.
    pub placement: Arc<GatedMutex<()>>,
    /// Per-path exclusion table for family pool file operations.
    pub claims: Arc<Claims>,
    /// Serializes pool target-name settlement alongside the write share and placement mutex.
    pub naming: Arc<GatedMutex<()>>,
}

impl Default for Locks {
    fn default() -> Self {
        Self::new()
    }
}

impl Locks {
    /// Creates an isolated set of gated locks (one download permit, fresh write gate, placement
    /// mutex, pool claims table, and naming mutex).
    pub fn new() -> Self {
        Self {
            download: Arc::new(GatedSemaphore::new(1)),
            write: Arc::new(GatedRwLock::new(())),
            placement: Arc::new(GatedMutex::new(())),
            claims: Arc::new(Claims::new()),
            naming: Arc::new(GatedMutex::new(())),
        }
    }

    /// Builds `Locks` sharing existing Tokio synchronization primitives so converted callers and
    /// not-yet-converted legacy callers mutually exclude each other during migration.
    pub fn sharing(
        download: Arc<TokioSemaphore>,
        write: Arc<TokioRwLock<()>>,
        placement: Arc<TokioMutex<()>>,
    ) -> Self {
        Self {
            download: Arc::new(GatedSemaphore::sharing(download)),
            write: Arc::new(GatedRwLock::sharing(write)),
            placement: Arc::new(GatedMutex::sharing(placement)),
            claims: Arc::new(Claims::new()),
            naming: Arc::new(GatedMutex::new(())),
        }
    }
}

/// Proof that the current root task holds no gated lock guard.
pub type Unlocked = octo_gate_ticket::Unlocked<Locks, GateKey>;

/// Lock-taking capability handed to awaited child tasks that cannot run gate checks or wait on
/// other roots.
pub type LockOnly = octo_gate_ticket::LockOnly<Locks, GateKey>;

/// Release token minted by a waker and required to construct a [`Park`].
pub type WakeTicket = octo_gate_ticket::WakeTicket<GateKey>;

/// Parked item paired with the [`WakeTicket`] that releases it.
pub type Park<T> = octo_gate_ticket::Park<T, GateKey>;

/// Copyable borrow pairing `&'l Locks` with a `Loan<'l>` derived from `Unlocked` or `LockOnly`.
///
/// Passed into an outer loop's part and into lock-taking helpers so guards keep the capability
/// borrowed shared until they drop while allowing multiple guards to nest.
#[derive(Clone, Copy, Debug)]
pub struct LocksRef<'l> {
    locks: &'l Locks,
    loan: Loan<'l>,
}

impl<'l> Deref for LocksRef<'l> {
    type Target = Locks;

    fn deref(&self) -> &Self::Target {
        self.locks
    }
}

impl<'l> LocksRef<'l> {
    /// Borrows `unlocked` shared for taking gated guards.
    pub fn from_unlocked(unlocked: &'l Unlocked) -> Self {
        Self {
            locks: unlocked.locks(),
            loan: unlocked.loan(),
        }
    }

    /// Borrows `lock_only` shared for taking gated guards inside an awaited child task.
    pub fn from_lock_only(lock_only: &'l LockOnly) -> Self {
        Self {
            locks: lock_only.locks(),
            loan: lock_only.loan(),
        }
    }

    /// Returns the underlying lock bundle reference.
    pub fn locks(self) -> &'l Locks {
        self.locks
    }

    /// Returns the shared borrow token for custom gated guards.
    pub fn loan(self) -> Loan<'l> {
        self.loan
    }

    /// Acquires the download permit, borrowing the capability until the permit drops.
    pub async fn download_permit(self) -> Result<GatedSemaphorePermit<'l, 'l>, SemaphoreClosed> {
        self.locks.download.acquire(self.loan).await
    }

    /// Tries to acquire the download permit without waiting.
    pub fn try_download_permit(self) -> Result<GatedSemaphorePermit<'l, 'l>, TryAcquireError> {
        self.locks.download.try_acquire(self.loan)
    }

    /// Acquires an owned download permit tied only to the capability borrow `'l`.
    pub async fn download_permit_owned(self) -> Result<GatedOwnedSemaphorePermit<'l>, SemaphoreClosed> {
        self.locks.download.acquire_owned(self.loan).await
    }

    /// Acquires a shared read guard on the library write gate.
    pub async fn write_share(self) -> GatedRwLockReadGuard<'l, 'l, ()> {
        self.locks.write.read(self.loan).await
    }

    /// Tries to acquire a shared read guard on the library write gate without waiting.
    pub fn try_write_share(self) -> Option<GatedRwLockReadGuard<'l, 'l, ()>> {
        self.locks.write.try_read(self.loan)
    }

    /// Acquires an owned shared read guard on the library write gate.
    pub async fn write_share_owned(self) -> GatedOwnedRwLockReadGuard<'l, ()> {
        self.locks.write.read_owned(self.loan).await
    }

    /// Acquires an exclusive write guard on the library write gate for whole-library jobs.
    pub async fn write_whole(self) -> GatedRwLockWriteGuard<'l, 'l, ()> {
        self.locks.write.write(self.loan).await
    }

    /// Acquires an owned exclusive write guard on the library write gate.
    pub async fn write_whole_owned(self) -> GatedOwnedRwLockWriteGuard<'l, ()> {
        self.locks.write.write_owned(self.loan).await
    }

    /// Acquires the placement mutex.
    pub async fn placement_lock(self) -> GatedMutexGuard<'l, 'l, ()> {
        self.locks.placement.lock(self.loan).await
    }

    /// Tries to acquire the placement mutex without waiting.
    pub fn try_placement_lock(self) -> Option<GatedMutexGuard<'l, 'l, ()>> {
        self.locks.placement.try_lock(self.loan)
    }

    /// Acquires an owned placement mutex guard tied only to `'l`.
    pub async fn placement_lock_owned(self) -> GatedOwnedMutexGuard<'l, ()> {
        self.locks.placement.lock_owned(self.loan).await
    }

    /// Claims `paths` in the family pool, borrowing the capability until the returned [`Claim`]
    /// drops.
    pub async fn pool_claim(self, paths: &[&str]) -> Claim<'l> {
        self.locks.claims.claim(self.loan, paths).await
    }

    /// Attempts to claim `paths` in the family pool without waiting.
    pub fn try_pool_claim(self, paths: &[&str]) -> Option<Claim<'l>> {
        self.locks.claims.try_claim(self.loan, paths)
    }

    /// Acquires the family pool naming mutex.
    pub async fn naming_lock(self) -> GatedMutexGuard<'l, 'l, ()> {
        self.locks.naming.lock(self.loan).await
    }

    /// Tries to acquire the family pool naming mutex without waiting.
    pub fn try_naming_lock(self) -> Option<GatedMutexGuard<'l, 'l, ()>> {
        self.locks.naming.try_lock(self.loan)
    }

    /// Acquires an owned family pool naming mutex guard tied only to `'l`.
    pub async fn naming_lock_owned(self) -> GatedOwnedMutexGuard<'l, ()> {
        self.locks.naming.lock_owned(self.loan).await
    }
}

/// Bundle of the placement gate, lock handles, and root spawner passed into services.
#[derive(Clone)]
pub struct GateParts {
    pub gate: Arc<PlacementGate>,
    pub locks: Locks,
    pub spawner: RootSpawner,
}

impl GateParts {
    pub fn new(gate: Arc<PlacementGate>, locks: Locks, spawner: RootSpawner) -> Self {
        Self { gate, locks, spawner }
    }
}

impl std::fmt::Debug for GateParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GateParts")
            .field("locks", &self.locks)
            .field("spawner", &self.spawner)
            .finish()
    }
}

/// Extension marker recording that an HTTP request already minted its single `Unlocked`.
#[derive(Clone, Copy)]
struct UnlockedExtracted;

/// Mints at most one `Unlocked` per HTTP request. A second extraction in the same request is
/// rejected with HTTP 500 so a handler can never hold two independent `Unlocked` values.
pub(in crate::services::gate) fn extract_unlocked_for_request(
    parts: &mut Parts,
    locks: &Locks,
    violations: Option<&ViolationLog>,
) -> Result<Unlocked, (StatusCode, String)> {
    if parts.extensions.get::<UnlockedExtracted>().is_some() {
        let message = format!(
            "Unlocked extracted more than once in HTTP handler for '{}'",
            parts.uri.path()
        );
        if let Some(log) = violations {
            log.record(message.clone());
        }
        return Err((StatusCode::INTERNAL_SERVER_ERROR, message));
    }
    parts.extensions.insert(UnlockedExtracted);
    #[expect(
        clippy::disallowed_methods,
        reason = "reviewed HTTP request extractor mint site; one Unlocked per request"
    )]
    Ok(Unlocked::new(locks.clone(), GateKey::new()))
}

impl FromRequestParts<AppState> for Unlocked {
    type Rejection = (StatusCode, String);

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        extract_unlocked_for_request(parts, &state.gate_locks, state.placement_gate.violation_log())
    }
}
