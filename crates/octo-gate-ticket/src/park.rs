//! Waker-backed park tickets: a parked item cannot exist without its release cell.

use core::fmt;
use core::marker::PhantomData;
use core::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::Notify;

enum HookState {
    Empty,
    Armed(Box<dyn FnOnce() + Send>),
    Fired,
}

/// Shared release cell owned by both a waker registry and a [`WakeTicket`].
///
/// Releasing flips `released` once and notifies any waiter or registered hook outside the
/// cell's internal lock.
pub struct TicketCell {
    released: AtomicBool,
    wake: Notify,
    hook: StdMutex<HookState>,
}

impl fmt::Debug for TicketCell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TicketCell")
            .field("released", &self.is_released())
            .finish()
    }
}

impl TicketCell {
    /// Creates an unreleased cell.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            released: AtomicBool::new(false),
            wake: Notify::new(),
            hook: StdMutex::new(HookState::Empty),
        })
    }

    /// Creates a cell that is already released (the waker already moved past the edge).
    pub fn new_released() -> Arc<Self> {
        Arc::new(Self {
            released: AtomicBool::new(true),
            wake: Notify::new(),
            hook: StdMutex::new(HookState::Fired),
        })
    }

    /// Marks the cell released and wakes any waiter or hook.
    ///
    /// Returns `true` on the first release and `false` if this cell was already released.
    pub fn release(&self) -> bool {
        let hook = {
            let mut guard = match self.hook.lock() {
                Ok(guard) => guard,
                Err(poisoned) => {
                    self.hook.clear_poison();
                    poisoned.into_inner()
                }
            };
            if matches!(*guard, HookState::Fired) {
                return false;
            }
            let prev = core::mem::replace(&mut *guard, HookState::Fired);
            self.released.store(true, Ordering::Release);
            match prev {
                HookState::Armed(callback) => Some(callback),
                HookState::Empty | HookState::Fired => None,
            }
        };
        self.wake.notify_one();
        if let Some(callback) = hook {
            callback();
        }
        true
    }

    /// Reports whether this cell has already been released.
    pub fn is_released(&self) -> bool {
        self.released.load(Ordering::Acquire)
    }

    /// Registers a one-shot hook to run when this cell is released.
    ///
    /// Returns `true` if the hook was armed, or `false` if the cell was already released
    /// (in which case the hook is dropped without running so the caller can act inline).
    fn register_hook(&self, callback: Box<dyn FnOnce() + Send>) -> bool {
        let mut guard = match self.hook.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                self.hook.clear_poison();
                poisoned.into_inner()
            }
        };
        if matches!(*guard, HookState::Fired) {
            return false;
        }
        *guard = HookState::Armed(callback);
        true
    }

    async fn wait(&self) {
        loop {
            if self.released.load(Ordering::Acquire) {
                return;
            }
            let mut notified = pin!(self.wake.notified());
            notified.as_mut().enable();
            if self.released.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}

/// Non-`Clone` release token required to construct a [`Park`].
///
/// Minting requires a value of the key type `K`. Dropping an unreleased ticket runs its
/// deregistration callback once so unparked or canceled tickets leave no stale entry in
/// the waker's registry.
pub struct WakeTicket<K> {
    cell: Arc<TicketCell>,
    on_drop: StdMutex<Option<Box<dyn FnOnce() + Send>>>,
    _key: PhantomData<fn(K) -> K>,
}

impl<K> fmt::Debug for WakeTicket<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WakeTicket")
            .field("released", &self.is_released())
            .finish()
    }
}

impl<K> WakeTicket<K> {
    /// Mints a wake ticket bound to `cell` using a key value `K`.
    pub fn new(cell: Arc<TicketCell>, on_drop: Option<Box<dyn FnOnce() + Send>>, _key: K) -> Self {
        Self {
            cell,
            on_drop: StdMutex::new(on_drop),
            _key: PhantomData,
        }
    }

    /// Reports whether this ticket's release cell has already fired.
    pub fn is_released(&self) -> bool {
        self.cell.is_released()
    }
}

impl<K> Drop for WakeTicket<K> {
    fn drop(&mut self) {
        let deregister = self
            .on_drop
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(callback) = deregister
            && !self.cell.is_released()
        {
            callback();
        }
    }
}

/// A parked item paired with the [`WakeTicket`] that will wake it.
pub struct Park<T, K> {
    item: T,
    ticket: WakeTicket<K>,
}

impl<T: fmt::Debug, K> fmt::Debug for Park<T, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Park")
            .field("item", &self.item)
            .field("released", &self.is_released())
            .finish()
    }
}

impl<T, K> Park<T, K> {
    /// Pairs `item` with its wake ticket. This is the only constructor for `Park`.
    pub fn new(item: T, ticket: WakeTicket<K>) -> Self {
        Self { item, ticket }
    }

    /// Borrows the parked item.
    pub fn item(&self) -> &T {
        &self.item
    }

    /// Mutably borrows the parked item.
    pub fn item_mut(&mut self) -> &mut T {
        &mut self.item
    }

    /// Unwraps the parked item and drops the ticket.
    pub fn into_item(self) -> T {
        self.item
    }

    /// Reports whether the park's wake ticket has already been released.
    pub fn is_released(&self) -> bool {
        self.ticket.is_released()
    }

    /// Registers a one-shot callback to run when the ticket releases.
    ///
    /// Returns `true` if the callback was armed, or `false` if the ticket was already
    /// released (so the caller can handle the released entry immediately).
    pub fn on_release(&self, f: impl FnOnce() + Send + 'static) -> bool {
        self.ticket.cell.register_hook(Box::new(f))
    }

    /// Waits until the park's wake ticket is released.
    pub async fn wait(&self) {
        self.ticket.cell.wait().await;
    }

    /// Waits until the park's wake ticket is released, then returns the parked item.
    pub async fn wait_and_take(self) -> T {
        self.ticket.cell.wait().await;
        self.item
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{Park, TicketCell, WakeTicket};

    struct TestKey;

    #[test]
    fn release_returns_true_once_and_false_on_second_call() {
        let cell = TicketCell::new();
        assert!(!cell.is_released());
        assert!(cell.release());
        assert!(cell.is_released());
        assert!(!cell.release());
    }

    #[test]
    fn born_released_cell_is_released_at_once_and_refuses_hook() {
        let cell = TicketCell::new_released();
        let ticket = WakeTicket::new(cell, None, TestKey);
        let park = Park::new(42u32, ticket);
        assert!(park.is_released());
        let called = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&called);
        assert!(!park.on_release(move || {
            c.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(called.load(Ordering::SeqCst), 0);
        assert_eq!(park.into_item(), 42);
    }

    #[test]
    fn armed_hook_runs_on_release_and_not_twice() {
        let cell = TicketCell::new();
        let ticket = WakeTicket::new(Arc::clone(&cell), None, TestKey);
        let park = Park::new("item", ticket);
        let called = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&called);
        assert!(park.on_release(move || {
            c.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(called.load(Ordering::SeqCst), 0);
        assert!(cell.release());
        assert_eq!(called.load(Ordering::SeqCst), 1);
        assert!(!cell.release());
        assert_eq!(called.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unparked_ticket_deregisters_on_drop_and_released_ticket_does_not() {
        let deregistered = Arc::new(AtomicUsize::new(0));

        let cell1 = TicketCell::new();
        let d1 = Arc::clone(&deregistered);
        let ticket1 = WakeTicket::new(
            cell1,
            Some(Box::new(move || {
                d1.fetch_add(1, Ordering::SeqCst);
            })),
            TestKey,
        );
        drop(ticket1);
        assert_eq!(deregistered.load(Ordering::SeqCst), 1);

        let cell2 = TicketCell::new();
        let d2 = Arc::clone(&deregistered);
        let ticket2 = WakeTicket::new(
            Arc::clone(&cell2),
            Some(Box::new(move || {
                d2.fetch_add(1, Ordering::SeqCst);
            })),
            TestKey,
        );
        let park = Park::new(7u32, ticket2);
        assert!(cell2.release());
        drop(park);
        assert_eq!(deregistered.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn park_wait_completes_both_before_and_after_release() {
        let already = TicketCell::new();
        assert!(already.release());
        let p1 = Park::new(1u32, WakeTicket::new(already, None, TestKey));
        assert_eq!(p1.wait_and_take().await, 1);

        let cell = TicketCell::new();
        let p2 = Park::new(2u32, WakeTicket::new(Arc::clone(&cell), None, TestKey));
        let waiter = tokio::spawn(async move { p2.wait_and_take().await });
        tokio::task::yield_now().await;
        assert!(cell.release());
        assert_eq!(waiter.await.expect("waiter completed"), 2);
    }
}
