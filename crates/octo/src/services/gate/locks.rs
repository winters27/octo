//! Borrow-checked lock bundle, capability aliases, `GateParts`, and the HTTP `Unlocked` extractor.
//!
//! Every gated lock guard carries a `Loan<'l>` minted only from `Unlocked` or `LockOnly`. While
//! any guard lives, the borrow checker refuses any `&mut Unlocked` call (checks or cross-root
//! waits), and `'static` spawns cannot capture the borrowed capability.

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

/// Shared handle to the server's gated lock primitives.
#[derive(Clone, Debug)]
pub struct Locks {
    /// Serializes download preparation, placement, tagging, and mapping registration.
    pub download: Arc<GatedSemaphore>,
    /// Coordinates whole-library jobs (write) against placements and sidecar writes (read).
    pub write: Arc<GatedRwLock<()>>,
    /// Serializes directory creation and final moves into the music folder and pool.
    pub placement: Arc<GatedMutex<()>>,
}

impl Default for Locks {
    fn default() -> Self {
        Self::new()
    }
}

impl Locks {
    /// Creates an isolated set of gated locks (one download permit, fresh write gate and placement
    /// mutex).
    pub fn new() -> Self {
        Self {
            download: Arc::new(GatedSemaphore::new(1)),
            write: Arc::new(GatedRwLock::new(())),
            placement: Arc::new(GatedMutex::new(())),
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
