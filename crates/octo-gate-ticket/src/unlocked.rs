//! Borrow-checked capabilities that forbid running checks or cross-root waits while holding guards.

use core::fmt;
use core::marker::PhantomData;
use core::ops::Deref;

/// Shared borrow token minted from an [`Unlocked`] or [`LockOnly`] capability.
///
/// Every gated lock entry accepts a `Loan<'l>` and embeds [`LoanHold<'l>`] inside its guard
/// so the shared borrow stays live until the guard drops.
#[derive(Clone, Copy, Debug)]
pub struct Loan<'l>(PhantomData<&'l ()>);

impl<'l> Loan<'l> {
    /// Converts this copyable loan into a drop-checked [`LoanHold<'l>`].
    ///
    /// Custom guard types that do not wrap one of the crate's built-in gated guards should
    /// store a `LoanHold<'l>` field so the compiler keeps `'l` live until the guard drops.
    pub fn hold(self) -> LoanHold<'l> {
        LoanHold(self.0)
    }
}

/// Non-`Copy` drop-checked borrow hold derived from a [`Loan`].
///
/// Implementing `Drop` ensures rustc's drop checker treats `'l` as live up to the guard's
/// drop point, even when the guard is never accessed again after acquisition.
#[derive(Debug)]
pub struct LoanHold<'l>(PhantomData<&'l ()>);

impl Drop for LoanHold<'_> {
    fn drop(&mut self) {}
}

/// Borrow token split from an [`Unlocked`] capability by [`Unlocked::beside`].
///
/// While a `Beside` lives, the original `Unlocked` remains exclusively borrowed so the
/// surrounding loop can watch signals without taking any lock guard on it.
#[derive(Debug)]
pub struct Beside<'l>(PhantomData<&'l ()>);

/// Capability proving the current task holds no gated guard.
///
/// Operations that must never run under a lock take `&mut Unlocked<L, K>`. Lock guards keep
/// a shared [`Loan`] derived from `&Unlocked<L, K>`, so taking a guard prevents any
/// `&mut Unlocked<L, K>` call until every guard drops.
pub struct Unlocked<L, K> {
    locks: L,
    _key: PhantomData<fn(K) -> K>,
}

impl<L: fmt::Debug, K> fmt::Debug for Unlocked<L, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Unlocked").field("locks", &self.locks).finish()
    }
}

impl<L, K> Unlocked<L, K> {
    /// Mints an `Unlocked` capability over `locks` using a key value `K`.
    pub fn new(locks: L, _key: K) -> Self {
        Self {
            locks,
            _key: PhantomData,
        }
    }

    /// Borrows `self` shared to take a gated guard.
    pub fn loan(&self) -> Loan<'_> {
        Loan(PhantomData)
    }

    /// Splits `self` into a reborrowed `&mut Unlocked` for an inner run and a [`Beside`]
    /// token for watching signals alongside that run.
    pub fn beside(&mut self) -> (&mut Self, Beside<'_>) {
        (self, Beside(PhantomData))
    }

    /// Borrows the underlying lock bundle.
    pub fn locks(&self) -> &L {
        &self.locks
    }
}

impl<L, K> Deref for Unlocked<L, K> {
    type Target = L;

    fn deref(&self) -> &Self::Target {
        &self.locks
    }
}

/// Capability for child tasks that may take gated locks but cannot run checks or cross-root waits.
pub struct LockOnly<L, K> {
    locks: L,
    _key: PhantomData<fn(K) -> K>,
}

impl<L: fmt::Debug, K> fmt::Debug for LockOnly<L, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LockOnly").field("locks", &self.locks).finish()
    }
}

impl<L, K> LockOnly<L, K> {
    /// Mints a `LockOnly` capability over `locks` using a key value `K`.
    pub fn new(locks: L, _key: K) -> Self {
        Self {
            locks,
            _key: PhantomData,
        }
    }

    /// Borrows `self` shared to take a gated guard.
    pub fn loan(&self) -> Loan<'_> {
        Loan(PhantomData)
    }

    /// Borrows the underlying lock bundle.
    pub fn locks(&self) -> &L {
        &self.locks
    }
}

impl<L, K> Deref for LockOnly<L, K> {
    type Target = L;

    fn deref(&self) -> &Self::Target {
        &self.locks
    }
}

#[cfg(test)]
mod tests {
    use super::{LockOnly, Unlocked};

    struct Key;

    #[test]
    fn deref_and_locks_expose_the_bundle() {
        let mut unlocked = Unlocked::new(10u32, Key);
        assert_eq!(*unlocked, 10);
        assert_eq!(*unlocked.locks(), 10);
        let (inner, beside) = unlocked.beside();
        assert_eq!(**inner, 10);
        let _ = beside;

        let child = LockOnly::new(20u32, Key);
        assert_eq!(*child, 20);
        assert_eq!(*child.locks(), 20);
        let _hold = child.loan().hold();
    }
}
