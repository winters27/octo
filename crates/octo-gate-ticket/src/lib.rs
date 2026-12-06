//! Type-enforced synchronization primitives for the placement gate and action driver.
//!
//! Raw Tokio synchronization primitives are wrapped so that:
//! - a park cannot be constructed without a key-minted wake ticket;
//! - lock guards carry a drop-checked shared borrow of an `Unlocked` capability, so any
//!   operation taking `&mut Unlocked` fails to compile while a guard lives;
//! - cross-root waits require `&mut Unlocked` or a `Beside` borrow;
//! - the action driver's OS thread, data mutexes and quiet panic marks stay isolated from
//!   arbitrary caller types and blocking I/O.

#![allow(clippy::disallowed_types, clippy::disallowed_methods)]

mod gated;
mod guarded;
mod park;
pub mod quiet;
mod root;
mod thread;
mod unlocked;

pub use gated::{
    GatedExclusiveWrite, GatedMutex, GatedMutexGuard, GatedOwnedMutexGuard, GatedOwnedRwLockReadGuard,
    GatedOwnedRwLockWriteGuard, GatedOwnedSemaphorePermit, GatedRwLock, GatedRwLockReadGuard,
    GatedRwLockWriteGuard, GatedSemaphore, GatedSemaphorePermit, PausedExclusiveWrite, SemaphoreClosed,
    TryAcquireError,
};
pub use guarded::{Guarded, ViolationGuard, ViolationLog};
pub use park::{Park, TicketCell, WakeTicket};
pub use root::{
    MailboxSend, RootEnded, RootHandle, RootMailbox, RootRef, RootSend, RootSignal, root_channel,
    root_mailbox,
};
pub use thread::{
    ArmedSleep, DataMutex, DataMutexGuard, DriverThread, Once, OnceSend, Sleep, ThreadStartError, ThreadWait,
    TimerSeam, TimerSeamGuard, WantSend, once_channel, sleep, want_channel,
};
pub use unlocked::{Beside, Loan, LoanHold, LockOnly, Unlocked};
