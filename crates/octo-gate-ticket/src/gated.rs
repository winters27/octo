//! Loan-carrying async mutex, semaphore and read-write lock wrappers.

use core::error::Error;
use core::fmt;
use core::ops::{Deref, DerefMut};
use std::sync::Arc;

use crate::unlocked::{Loan, LoanHold};

/// Error returned when acquiring a permit from a closed [`GatedSemaphore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemaphoreClosed;

impl fmt::Display for SemaphoreClosed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("semaphore closed")
    }
}

impl Error for SemaphoreClosed {}

/// Error returned by [`GatedSemaphore::try_acquire`] and [`GatedSemaphore::try_acquire_owned`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TryAcquireError {
    Closed,
    NoPermits,
}

impl fmt::Display for TryAcquireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("semaphore closed"),
            Self::NoPermits => f.write_str("no permits available"),
        }
    }
}

impl Error for TryAcquireError {}

/// Async mutex whose guards keep a [`Loan`] for their lifetime.
pub struct GatedMutex<T> {
    inner: Arc<tokio::sync::Mutex<T>>,
}

impl<T: fmt::Debug> fmt::Debug for GatedMutex<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatedMutex").field("inner", &self.inner).finish()
    }
}

impl<T: Default> Default for GatedMutex<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> GatedMutex<T> {
    /// Creates a new gated mutex holding `value`.
    pub fn new(value: T) -> Self {
        Self {
            inner: Arc::new(tokio::sync::Mutex::new(value)),
        }
    }

    /// Wraps a shared raw Tokio mutex during migration so converted and legacy callers exclude
    /// each other. Removed once all callers acquire through `GatedMutex`.
    pub fn sharing(inner: Arc<tokio::sync::Mutex<T>>) -> Self {
        Self { inner }
    }

    /// Locks the mutex, tying the guard's lifetime to `loan`.
    pub async fn lock<'a, 'l>(&'a self, loan: Loan<'l>) -> GatedMutexGuard<'a, 'l, T> {
        let guard = self.inner.lock().await;
        GatedMutexGuard {
            guard,
            _loan: loan.hold(),
        }
    }

    /// Tries to lock the mutex without waiting.
    pub fn try_lock<'a, 'l>(&'a self, loan: Loan<'l>) -> Option<GatedMutexGuard<'a, 'l, T>> {
        self.inner.try_lock().ok().map(|guard| GatedMutexGuard {
            guard,
            _loan: loan.hold(),
        })
    }

    /// Locks the mutex with an owned guard whose lifetime is bound only to `loan`.
    pub async fn lock_owned<'l>(&self, loan: Loan<'l>) -> GatedOwnedMutexGuard<'l, T> {
        let guard = Arc::clone(&self.inner).lock_owned().await;
        GatedOwnedMutexGuard {
            guard,
            _loan: loan.hold(),
        }
    }

    /// Tries to lock the mutex with an owned guard without waiting.
    pub fn try_lock_owned<'l>(&self, loan: Loan<'l>) -> Option<GatedOwnedMutexGuard<'l, T>> {
        Arc::clone(&self.inner)
            .try_lock_owned()
            .ok()
            .map(|guard| GatedOwnedMutexGuard {
                guard,
                _loan: loan.hold(),
            })
    }
}

/// Borrowed guard for [`GatedMutex`].
pub struct GatedMutexGuard<'a, 'l, T> {
    guard: tokio::sync::MutexGuard<'a, T>,
    _loan: LoanHold<'l>,
}

impl<T: fmt::Debug> fmt::Debug for GatedMutexGuard<'_, '_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.guard, f)
    }
}

impl<T> Deref for GatedMutexGuard<'_, '_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> DerefMut for GatedMutexGuard<'_, '_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

/// Owned guard for [`GatedMutex`], borrowing only the capability's [`Loan`].
pub struct GatedOwnedMutexGuard<'l, T> {
    guard: tokio::sync::OwnedMutexGuard<T>,
    _loan: LoanHold<'l>,
}

impl<T: fmt::Debug> fmt::Debug for GatedOwnedMutexGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.guard, f)
    }
}

impl<T> Deref for GatedOwnedMutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> DerefMut for GatedOwnedMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

/// Async semaphore whose permits keep a [`Loan`] for their lifetime.
#[derive(Debug)]
pub struct GatedSemaphore {
    inner: Arc<tokio::sync::Semaphore>,
}

impl GatedSemaphore {
    /// Creates a new semaphore with `permits` initial permits.
    pub fn new(permits: usize) -> Self {
        Self {
            inner: Arc::new(tokio::sync::Semaphore::new(permits)),
        }
    }

    /// Wraps a shared raw Tokio semaphore during migration so converted and legacy callers
    /// share the same permits. Removed once all callers acquire through `GatedSemaphore`.
    pub fn sharing(inner: Arc<tokio::sync::Semaphore>) -> Self {
        Self { inner }
    }

    /// Acquires one permit, tying it to `loan`.
    pub async fn acquire<'a, 'l>(
        &'a self,
        loan: Loan<'l>,
    ) -> Result<GatedSemaphorePermit<'a, 'l>, SemaphoreClosed> {
        let permit = self.inner.acquire().await.map_err(|_| SemaphoreClosed)?;
        Ok(GatedSemaphorePermit {
            _permit: permit,
            _loan: loan.hold(),
        })
    }

    /// Tries to acquire one permit without waiting.
    pub fn try_acquire<'a, 'l>(
        &'a self,
        loan: Loan<'l>,
    ) -> Result<GatedSemaphorePermit<'a, 'l>, TryAcquireError> {
        let permit = self.inner.try_acquire().map_err(map_try_acquire)?;
        Ok(GatedSemaphorePermit {
            _permit: permit,
            _loan: loan.hold(),
        })
    }

    /// Acquires one owned permit whose lifetime is bound only to `loan`.
    pub async fn acquire_owned<'l>(
        &self,
        loan: Loan<'l>,
    ) -> Result<GatedOwnedSemaphorePermit<'l>, SemaphoreClosed> {
        let permit = Arc::clone(&self.inner)
            .acquire_owned()
            .await
            .map_err(|_| SemaphoreClosed)?;
        Ok(GatedOwnedSemaphorePermit {
            _permit: permit,
            _loan: loan.hold(),
        })
    }

    /// Tries to acquire one owned permit without waiting.
    pub fn try_acquire_owned<'l>(
        &self,
        loan: Loan<'l>,
    ) -> Result<GatedOwnedSemaphorePermit<'l>, TryAcquireError> {
        let permit = Arc::clone(&self.inner)
            .try_acquire_owned()
            .map_err(map_try_acquire)?;
        Ok(GatedOwnedSemaphorePermit {
            _permit: permit,
            _loan: loan.hold(),
        })
    }

    /// Returns the number of currently available permits.
    pub fn available_permits(&self) -> usize {
        self.inner.available_permits()
    }

    /// Closes the semaphore so future acquisitions fail with [`SemaphoreClosed`].
    pub fn close(&self) {
        self.inner.close();
    }

    /// Reports whether the semaphore has been closed.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }
}

fn map_try_acquire(err: tokio::sync::TryAcquireError) -> TryAcquireError {
    match err {
        tokio::sync::TryAcquireError::Closed => TryAcquireError::Closed,
        tokio::sync::TryAcquireError::NoPermits => TryAcquireError::NoPermits,
    }
}

/// Borrowed permit for [`GatedSemaphore`].
#[derive(Debug)]
pub struct GatedSemaphorePermit<'a, 'l> {
    _permit: tokio::sync::SemaphorePermit<'a>,
    _loan: LoanHold<'l>,
}

/// Owned permit for [`GatedSemaphore`], borrowing only the capability's [`Loan`].
#[derive(Debug)]
pub struct GatedOwnedSemaphorePermit<'l> {
    _permit: tokio::sync::OwnedSemaphorePermit,
    _loan: LoanHold<'l>,
}

/// Async read-write lock whose read and write guards keep a [`Loan`] for their lifetime.
pub struct GatedRwLock<T> {
    inner: Arc<tokio::sync::RwLock<T>>,
}

impl<T: fmt::Debug> fmt::Debug for GatedRwLock<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatedRwLock").field("inner", &self.inner).finish()
    }
}

impl<T: Default> Default for GatedRwLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> GatedRwLock<T> {
    /// Creates a new gated read-write lock holding `value`.
    pub fn new(value: T) -> Self {
        Self {
            inner: Arc::new(tokio::sync::RwLock::new(value)),
        }
    }

    /// Wraps a shared raw Tokio `RwLock` during migration so converted and legacy callers
    /// exclude each other. Removed once all callers acquire through `GatedRwLock`.
    pub fn sharing(inner: Arc<tokio::sync::RwLock<T>>) -> Self {
        Self { inner }
    }

    /// Acquires a shared read guard tied to `loan`.
    pub async fn read<'a, 'l>(&'a self, loan: Loan<'l>) -> GatedRwLockReadGuard<'a, 'l, T> {
        let guard = self.inner.read().await;
        GatedRwLockReadGuard {
            guard,
            _loan: loan.hold(),
        }
    }

    /// Tries to acquire a shared read guard without waiting.
    pub fn try_read<'a, 'l>(&'a self, loan: Loan<'l>) -> Option<GatedRwLockReadGuard<'a, 'l, T>> {
        self.inner.try_read().ok().map(|guard| GatedRwLockReadGuard {
            guard,
            _loan: loan.hold(),
        })
    }

    /// Acquires an exclusive write guard tied to `loan`.
    pub async fn write<'a, 'l>(&'a self, loan: Loan<'l>) -> GatedRwLockWriteGuard<'a, 'l, T> {
        let guard = self.inner.write().await;
        GatedRwLockWriteGuard {
            guard,
            _loan: loan.hold(),
        }
    }

    /// Tries to acquire an exclusive write guard without waiting.
    pub fn try_write<'a, 'l>(&'a self, loan: Loan<'l>) -> Option<GatedRwLockWriteGuard<'a, 'l, T>> {
        self.inner.try_write().ok().map(|guard| GatedRwLockWriteGuard {
            guard,
            _loan: loan.hold(),
        })
    }

    /// Acquires an owned shared read guard whose lifetime is bound only to `loan`.
    pub async fn read_owned<'l>(&self, loan: Loan<'l>) -> GatedOwnedRwLockReadGuard<'l, T> {
        let guard = Arc::clone(&self.inner).read_owned().await;
        GatedOwnedRwLockReadGuard {
            guard,
            _loan: loan.hold(),
        }
    }

    /// Tries to acquire an owned shared read guard without waiting.
    pub fn try_read_owned<'l>(&self, loan: Loan<'l>) -> Option<GatedOwnedRwLockReadGuard<'l, T>> {
        Arc::clone(&self.inner)
            .try_read_owned()
            .ok()
            .map(|guard| GatedOwnedRwLockReadGuard {
                guard,
                _loan: loan.hold(),
            })
    }

    /// Acquires an owned exclusive write guard whose lifetime is bound only to `loan`.
    pub async fn write_owned<'l>(&self, loan: Loan<'l>) -> GatedOwnedRwLockWriteGuard<'l, T> {
        let guard = Arc::clone(&self.inner).write_owned().await;
        GatedOwnedRwLockWriteGuard {
            guard,
            _loan: loan.hold(),
        }
    }

    /// Tries to acquire an owned exclusive write guard without waiting.
    pub fn try_write_owned<'l>(&self, loan: Loan<'l>) -> Option<GatedOwnedRwLockWriteGuard<'l, T>> {
        Arc::clone(&self.inner)
            .try_write_owned()
            .ok()
            .map(|guard| GatedOwnedRwLockWriteGuard {
                guard,
                _loan: loan.hold(),
            })
    }
}

/// Borrowed read guard for [`GatedRwLock`].
pub struct GatedRwLockReadGuard<'a, 'l, T> {
    guard: tokio::sync::RwLockReadGuard<'a, T>,
    _loan: LoanHold<'l>,
}

impl<T: fmt::Debug> fmt::Debug for GatedRwLockReadGuard<'_, '_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.guard, f)
    }
}

impl<T> Deref for GatedRwLockReadGuard<'_, '_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

/// Borrowed write guard for [`GatedRwLock`].
pub struct GatedRwLockWriteGuard<'a, 'l, T> {
    guard: tokio::sync::RwLockWriteGuard<'a, T>,
    _loan: LoanHold<'l>,
}

impl<T: fmt::Debug> fmt::Debug for GatedRwLockWriteGuard<'_, '_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.guard, f)
    }
}

impl<T> Deref for GatedRwLockWriteGuard<'_, '_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> DerefMut for GatedRwLockWriteGuard<'_, '_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

/// Owned read guard for [`GatedRwLock`], borrowing only the capability's [`Loan`].
pub struct GatedOwnedRwLockReadGuard<'l, T> {
    guard: tokio::sync::OwnedRwLockReadGuard<T>,
    _loan: LoanHold<'l>,
}

impl<T: fmt::Debug> fmt::Debug for GatedOwnedRwLockReadGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.guard, f)
    }
}

impl<T> Deref for GatedOwnedRwLockReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

/// Owned write guard for [`GatedRwLock`], borrowing only the capability's [`Loan`].
pub struct GatedOwnedRwLockWriteGuard<'l, T> {
    guard: tokio::sync::OwnedRwLockWriteGuard<T>,
    _loan: LoanHold<'l>,
}

impl<T: fmt::Debug> fmt::Debug for GatedOwnedRwLockWriteGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.guard, f)
    }
}

impl<T> Deref for GatedOwnedRwLockWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> DerefMut for GatedOwnedRwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{GatedMutex, GatedRwLock, GatedSemaphore, TryAcquireError};
    use crate::unlocked::Unlocked;

    struct Key;

    #[tokio::test]
    async fn sharing_excludes_between_raw_and_gated_primitives() {
        let raw_mutex = Arc::new(tokio::sync::Mutex::new(1u32));
        let gated_mutex = GatedMutex::sharing(Arc::clone(&raw_mutex));
        let unlocked = Unlocked::new((), Key);

        let raw_guard = raw_mutex.lock().await;
        assert!(gated_mutex.try_lock(unlocked.loan()).is_none());
        assert!(gated_mutex.try_lock_owned(unlocked.loan()).is_none());
        drop(raw_guard);

        let mut g = gated_mutex.lock_owned(unlocked.loan()).await;
        *g = 2;
        assert!(raw_mutex.try_lock().is_err());
        drop(g);
        assert_eq!(*raw_mutex.lock().await, 2);

        let raw_sem = Arc::new(tokio::sync::Semaphore::new(1));
        let gated_sem = GatedSemaphore::sharing(Arc::clone(&raw_sem));
        let p = gated_sem.acquire_owned(unlocked.loan()).await.expect("permit");
        assert_eq!(gated_sem.available_permits(), 0);
        assert!(raw_sem.try_acquire().is_err());
        assert_eq!(
            gated_sem.try_acquire(unlocked.loan()).unwrap_err(),
            TryAcquireError::NoPermits
        );
        drop(p);
        assert_eq!(gated_sem.available_permits(), 1);

        let raw_rw = Arc::new(tokio::sync::RwLock::new(5u32));
        let gated_rw = GatedRwLock::sharing(Arc::clone(&raw_rw));
        let r = gated_rw.read_owned(unlocked.loan()).await;
        assert_eq!(*r, 5);
        assert!(raw_rw.try_write().is_err());
        drop(r);
        let mut w = gated_rw.write_owned(unlocked.loan()).await;
        *w = 9;
        assert!(raw_rw.try_read().is_err());
        drop(w);
        assert_eq!(*raw_rw.read().await, 9);
    }
}
