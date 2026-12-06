//! Owned, shareable busy-key guard backed by a row inside the in-memory ledger.

use alloc::vec::Vec;

use octo_gate_ticket::RootSignal;

use crate::ledger::LedgerHandle;
use crate::types::{BusyKey, GuardId};

/// Owned handle keeping one action's busy keys reserved inside the ledger until the last share
/// drops.
///
/// Keys and share counts live in the ledger's `GuardRow`, so [`Self::share`], [`Self::extend`],
/// and [`Drop`] each run under one short hold of the ledger mutex. When the final share drops,
/// the keys are removed from the busy set first and the row's `freed` signal is set to `true`
/// after the hold is released.
#[derive(Debug)]
pub struct BusyGuard {
    ledger: LedgerHandle,
    id: GuardId,
}

impl BusyGuard {
    pub(crate) fn from_parts(ledger: LedgerHandle, id: GuardId) -> Self {
        Self { ledger, id }
    }

    /// Returns the guard row's identifier inside the ledger.
    pub const fn id(&self) -> GuardId {
        self.id
    }

    /// Creates another share of the same guard row; keys stay held until every share drops.
    pub fn share(&self) -> Self {
        self.ledger.share_guard(self.id);
        Self {
            ledger: self.ledger.clone(),
            id: self.id,
        }
    }

    /// Atomically reserves any keys in `keys` that this guard does not already hold.
    ///
    /// Returns `false` without mutating the ledger if any needed key is held by another guard.
    /// When `keys` contains at least one [`BusyKey::Path`], any older `Path` previously held by
    /// this guard that is not in `keys` is released in the same hold.
    pub fn extend(&mut self, keys: &[BusyKey]) -> bool {
        self.ledger.extend_guard(self.id, keys)
    }

    /// Subscribes to the signal that becomes `true` once every share of this guard has dropped
    /// and its keys have been removed from the busy set.
    pub fn freed(&self) -> RootSignal<bool> {
        self.ledger.guard_freed(self.id)
    }

    /// Returns a snapshot of the keys currently held by this guard row.
    pub fn keys(&self) -> Vec<BusyKey> {
        self.ledger.guard_keys(self.id)
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.ledger.release_guard_share(self.id);
    }
}
