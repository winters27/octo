//! Cross-root signals, task handles and unbounded mailboxes.
//!
//! Every waiting method takes `&mut Unlocked` or `&Beside` so a task cannot wait on another
//! root while holding a gated guard.

use core::error::Error;
use core::fmt;
use core::future::Future;
use core::ops::Deref;
use core::pin::Pin;
use core::task::{Context, Poll};
use std::sync::Mutex as StdMutex;

use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::{mpsc, watch};

use crate::unlocked::{Beside, Unlocked};

/// Error returned when a cross-root handle or sender ends before producing a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootEnded {
    /// `true` when a [`RootHandle`]'s task panicked; `false` on cancellation or sender drop.
    pub panicked: bool,
}

impl fmt::Display for RootEnded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.panicked {
            f.write_str("root task panicked")
        } else {
            f.write_str("root ended")
        }
    }
}

impl Error for RootEnded {}

/// Shared borrow of the current value held by a [`RootSend`] or [`RootSignal`].
pub struct RootRef<'a, T>(watch::Ref<'a, T>);

impl<T: fmt::Debug> fmt::Debug for RootRef<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl<T> Deref for RootRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Creates a paired [`RootSend`] and [`RootSignal`] initialized to `initial`.
pub fn root_channel<T: 'static>(initial: T) -> (RootSend<T>, RootSignal<T>) {
    let (tx, rx) = watch::channel(initial);
    (RootSend { tx }, RootSignal::from_rx(rx))
}

/// Sending half of a cross-root state signal.
pub struct RootSend<T: 'static> {
    tx: watch::Sender<T>,
}

impl<T: fmt::Debug + 'static> fmt::Debug for RootSend<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RootSend")
            .field("value", &*self.tx.borrow())
            .finish()
    }
}

impl<T: 'static> RootSend<T> {
    /// Creates a new sender holding `initial` with no subscribers yet.
    pub fn new(initial: T) -> Self {
        Self {
            tx: watch::Sender::new(initial),
        }
    }

    /// Creates a new [`RootSignal`] subscribed to this sender's current value.
    pub fn subscribe(&self) -> RootSignal<T> {
        RootSignal::from_rx(self.tx.subscribe())
    }

    /// Replaces the stored value and wakes all subscribers, even if none exist right now.
    pub fn send(&self, value: T) {
        let _ = self.tx.send_replace(value);
    }

    /// Replaces the stored value, wakes all subscribers and returns the previous value.
    pub fn send_replace(&self, value: T) -> T {
        self.tx.send_replace(value)
    }

    /// Mutates the stored value in place and wakes all subscribers.
    pub fn send_modify(&self, modify: impl FnOnce(&mut T)) {
        self.tx.send_modify(modify);
    }

    /// Mutates the stored value in place and wakes subscribers only when `modify` returns `true`.
    pub fn send_if_modified(&self, modify: impl FnOnce(&mut T) -> bool) -> bool {
        self.tx.send_if_modified(modify)
    }

    /// Returns a clone of the currently stored value without waiting.
    pub fn current(&self) -> T
    where
        T: Clone,
    {
        self.tx.borrow().clone()
    }

    /// Borrows the currently stored value without waiting.
    pub fn borrow(&self) -> RootRef<'_, T> {
        RootRef(self.tx.borrow())
    }

    /// Returns the number of active [`RootSignal`] subscribers.
    pub fn receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }

    /// Reports whether all subscribers have been dropped.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

type ChangedFut<T> = Pin<Box<dyn Future<Output = Result<watch::Receiver<T>, ()>> + Send + 'static>>;

/// Receiving half of a cross-root state signal.
///
/// Cloning creates a sibling subscriber starting at the receiver's current seen version.
pub struct RootSignal<T: 'static> {
    rx: watch::Receiver<T>,
    waiter: StdMutex<Option<ChangedFut<T>>>,
}

impl<T: 'static> Clone for RootSignal<T> {
    fn clone(&self) -> Self {
        Self::from_rx(self.rx.clone())
    }
}

impl<T: fmt::Debug + 'static> fmt::Debug for RootSignal<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RootSignal")
            .field("value", &*self.rx.borrow())
            .finish()
    }
}

impl<T: 'static> RootSignal<T> {
    fn from_rx(rx: watch::Receiver<T>) -> Self {
        Self {
            rx,
            waiter: StdMutex::new(None),
        }
    }

    fn clear_waiter(&mut self) {
        *self
            .waiter
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// Returns a clone of the current value without marking it seen or waiting.
    pub fn current(&self) -> T
    where
        T: Clone,
    {
        self.rx.borrow().clone()
    }

    /// Returns a clone of the current value and marks it seen on this receiver.
    pub fn current_and_mark(&mut self) -> T
    where
        T: Clone,
    {
        self.clear_waiter();
        self.rx.borrow_and_update().clone()
    }

    /// Borrows the current value without marking it seen or waiting.
    pub fn borrow(&self) -> RootRef<'_, T> {
        RootRef(self.rx.borrow())
    }

    /// Borrows the current value and marks it seen on this receiver.
    pub fn borrow_and_update(&mut self) -> RootRef<'_, T> {
        self.clear_waiter();
        RootRef(self.rx.borrow_and_update())
    }

    /// Reports whether the value has changed since this receiver last marked it seen.
    pub fn has_changed(&self) -> Result<bool, RootEnded> {
        self.rx.has_changed().map_err(|_| RootEnded { panicked: false })
    }

    /// Marks the current value as seen on this receiver.
    pub fn mark_unchanged(&mut self) {
        self.clear_waiter();
        self.rx.mark_unchanged();
    }

    /// Waits for the next value change, requiring `&mut Unlocked`.
    pub async fn changed<L, K>(&mut self, _unlocked: &mut Unlocked<L, K>) -> Result<(), RootEnded> {
        self.clear_waiter();
        self.rx.changed().await.map_err(|_| RootEnded { panicked: false })
    }

    /// Waits until `pred` returns `true` for the stored value, requiring `&mut Unlocked`.
    ///
    /// Checks the current value first, so a sender that already published a matching value
    /// and dropped still resolves to `Ok(value)`.
    pub async fn wait_for<L, K, F>(&self, _unlocked: &mut Unlocked<L, K>, mut pred: F) -> Result<T, RootEnded>
    where
        T: Clone,
        F: FnMut(&T) -> bool,
    {
        let mut rx = self.rx.clone();
        loop {
            {
                let current = rx.borrow_and_update();
                if pred(&*current) {
                    return Ok(current.clone());
                }
            }
            rx.changed().await.map_err(|_| RootEnded { panicked: false })?;
        }
    }

    /// Waits for the next value change while holding a [`Beside`] borrow.
    pub async fn changed_beside(&mut self, _beside: &Beside<'_>) -> Result<(), RootEnded> {
        self.clear_waiter();
        self.rx.changed().await.map_err(|_| RootEnded { panicked: false })
    }

    /// Waits until `pred` returns `true` for the stored value while holding a [`Beside`] borrow.
    pub async fn wait_for_beside<F>(&self, _beside: &Beside<'_>, mut pred: F) -> Result<T, RootEnded>
    where
        T: Clone,
        F: FnMut(&T) -> bool,
    {
        let mut rx = self.rx.clone();
        loop {
            {
                let current = rx.borrow_and_update();
                if pred(&*current) {
                    return Ok(current.clone());
                }
            }
            rx.changed().await.map_err(|_| RootEnded { panicked: false })?;
        }
    }

    /// Polls for the next value change inside a manual `poll_fn` loop while holding [`Beside`].
    ///
    /// When `Poll::Ready(Ok(()))` is returned, the new value has been marked seen and can be
    /// read immediately via [`Self::current`] or [`Self::borrow`].
    pub fn poll_changed_beside(
        &mut self,
        cx: &mut Context<'_>,
        _beside: &Beside<'_>,
    ) -> Poll<Result<(), RootEnded>>
    where
        T: Send + Sync,
    {
        let slot = self
            .waiter
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let fut = if let Some(fut) = slot.as_mut() {
            fut
        } else {
            match self.rx.has_changed() {
                Ok(true) => {
                    let _ = self.rx.borrow_and_update();
                    return Poll::Ready(Ok(()));
                }
                Err(_) => return Poll::Ready(Err(RootEnded { panicked: false })),
                Ok(false) => {
                    let mut rx = self.rx.clone();
                    slot.insert(Box::pin(async move {
                        rx.changed().await.map_err(|_| ())?;
                        Ok(rx)
                    }))
                }
            }
        };
        match fut.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(rx)) => {
                *slot = None;
                self.rx = rx;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(())) => {
                *slot = None;
                Poll::Ready(Err(RootEnded { panicked: false }))
            }
        }
    }
}

/// Handle to a spawned root task whose completion can only be awaited via `&mut Unlocked` or
/// `&Beside`. Dropping a `RootHandle` detaches the task without aborting it.
#[derive(Debug)]
pub struct RootHandle<T> {
    handle: tokio::task::JoinHandle<T>,
}

impl<T> RootHandle<T> {
    pub(crate) fn from_raw(handle: tokio::task::JoinHandle<T>) -> Self {
        Self { handle }
    }

    /// Spawns `fut` on the current Tokio runtime and returns its `RootHandle`.
    pub fn spawn<Fut>(fut: Fut) -> Self
    where
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        Self {
            handle: tokio::spawn(fut),
        }
    }

    /// Awaits the task's output, requiring `&mut Unlocked`.
    pub async fn wait<L, K>(self, _unlocked: &mut Unlocked<L, K>) -> Result<T, RootEnded> {
        self.handle.await.map_err(|err| RootEnded {
            panicked: err.is_panic(),
        })
    }

    /// Awaits the task's output while holding a [`Beside`] borrow.
    pub async fn wait_beside(self, _beside: &Beside<'_>) -> Result<T, RootEnded> {
        self.handle.await.map_err(|err| RootEnded {
            panicked: err.is_panic(),
        })
    }

    /// Requests cancellation of the spawned task.
    pub fn abort(&self) {
        self.handle.abort();
    }

    /// Reports whether the spawned task has finished.
    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }
}

/// Creates a paired unbounded [`MailboxSend`] and [`RootMailbox`].
pub fn root_mailbox<T>() -> (MailboxSend<T>, RootMailbox<T>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (MailboxSend { tx }, RootMailbox { rx })
}

/// Unbounded, non-waiting sender half of a [`RootMailbox`].
pub struct MailboxSend<T> {
    tx: mpsc::UnboundedSender<T>,
}

impl<T> Clone for MailboxSend<T> {
    fn clone(&self) -> Self {
        Self { tx: self.tx.clone() }
    }
}

impl<T> fmt::Debug for MailboxSend<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MailboxSend")
            .field("closed", &self.tx.is_closed())
            .finish()
    }
}

impl<T> MailboxSend<T> {
    /// Pushes `item` without waiting. Returns `Err(item)` if the receiver has closed.
    pub fn send(&self, item: T) -> Result<(), T> {
        self.tx.send(item).map_err(|err| err.0)
    }

    /// Reports whether the matching [`RootMailbox`] has closed or been dropped.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// Unbounded receiving half of a cross-root mailbox.
pub struct RootMailbox<T> {
    rx: mpsc::UnboundedReceiver<T>,
}

impl<T> fmt::Debug for RootMailbox<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RootMailbox").finish()
    }
}

impl<T> RootMailbox<T> {
    /// Receives the next item, requiring `&mut Unlocked`.
    pub async fn recv<L, K>(&mut self, _unlocked: &mut Unlocked<L, K>) -> Result<T, RootEnded> {
        self.rx.recv().await.ok_or(RootEnded { panicked: false })
    }

    /// Receives the next item while holding a [`Beside`] borrow.
    pub async fn recv_beside(&mut self, _beside: &Beside<'_>) -> Result<T, RootEnded> {
        self.rx.recv().await.ok_or(RootEnded { panicked: false })
    }

    /// Attempts to receive an already queued item without waiting.
    ///
    /// Returns `None` when empty and open, `Some(Ok(item))` when an item was ready, and
    /// `Some(Err(RootEnded { panicked: false }))` when empty and closed.
    pub fn try_recv(&mut self) -> Option<Result<T, RootEnded>> {
        match self.rx.try_recv() {
            Ok(item) => Some(Ok(item)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(RootEnded { panicked: false })),
        }
    }

    /// Polls for the next item inside a manual `poll_fn` loop while holding [`Beside`].
    pub fn poll_recv_beside(
        &mut self,
        cx: &mut Context<'_>,
        _beside: &Beside<'_>,
    ) -> Poll<Result<T, RootEnded>> {
        match self.rx.poll_recv(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(item)) => Poll::Ready(Ok(item)),
            Poll::Ready(None) => Poll::Ready(Err(RootEnded { panicked: false })),
        }
    }

    /// Prevents further sends while allowing buffered items to be drained.
    pub fn close(&mut self) {
        self.rx.close();
    }
}

#[cfg(test)]
mod tests {
    use core::future::poll_fn;
    use core::task::Poll;

    use super::{RootEnded, RootHandle, root_channel, root_mailbox};
    use crate::unlocked::Unlocked;

    struct Key;

    #[tokio::test]
    async fn root_signal_wait_for_reads_shared_ref_and_survives_sender_drop_after_match() {
        let (tx, sig) = root_channel(0u32);
        let shared = sig.clone();
        let mut unlocked = Unlocked::new((), Key);

        let sender = tokio::spawn(async move {
            tx.send_modify(|v| *v += 1);
            tx.send(5);
        });
        let seen = shared
            .wait_for(&mut unlocked, |v| *v == 5)
            .await
            .expect("matched");
        assert_eq!(seen, 5);
        sender.await.expect("sender done");

        // Sender is already dropped, yet a matching final value still resolves to Ok.
        let again = sig
            .wait_for(&mut unlocked, |v| *v == 5)
            .await
            .expect("already matched");
        assert_eq!(again, 5);

        // An unmatched predicate after sender drop resolves to RootEnded { panicked: false }.
        assert_eq!(
            sig.wait_for(&mut unlocked, |v| *v == 99).await,
            Err(RootEnded { panicked: false })
        );
    }

    #[tokio::test]
    async fn root_signal_poll_changed_beside_delivers_updates_in_poll_fn() {
        let (tx, mut sig) = root_channel(1u32);
        let mut unlocked = Unlocked::new((), Key);
        let (_inner, beside) = unlocked.beside();

        tx.send(2);
        poll_fn(|cx| sig.poll_changed_beside(cx, &beside))
            .await
            .expect("first change");
        assert_eq!(sig.current(), 2);

        let updater = tokio::spawn(async move {
            tokio::task::yield_now().await;
            tx.send(3);
            tokio::task::yield_now().await;
            drop(tx);
        });

        poll_fn(|cx| sig.poll_changed_beside(cx, &beside))
            .await
            .expect("second change");
        assert_eq!(sig.current(), 3);

        let ended = poll_fn(|cx| sig.poll_changed_beside(cx, &beside)).await;
        assert_eq!(ended, Err(RootEnded { panicked: false }));
        updater.await.expect("updater done");
    }

    #[tokio::test]
    async fn root_handle_distinguishes_panic_from_cancel() {
        let mut unlocked = Unlocked::new((), Key);

        let ok_handle = RootHandle::spawn(async { 7u32 });
        assert_eq!(ok_handle.wait(&mut unlocked).await, Ok(7));

        let panic_handle: RootHandle<()> = RootHandle::spawn(async {
            panic!("intentional test panic");
        });
        assert_eq!(
            panic_handle.wait(&mut unlocked).await,
            Err(RootEnded { panicked: true })
        );

        let cancel_handle: RootHandle<()> = RootHandle::spawn(async {
            core::future::pending::<()>().await;
        });
        cancel_handle.abort();
        assert_eq!(
            cancel_handle.wait(&mut unlocked).await,
            Err(RootEnded { panicked: false })
        );
    }

    #[tokio::test]
    async fn root_mailbox_sends_receives_and_hands_item_back_when_closed() {
        let (tx, mut rx) = root_mailbox::<String>();
        let mut unlocked = Unlocked::new((), Key);
        let (_inner, beside) = unlocked.beside();

        assert!(rx.try_recv().is_none());
        assert_eq!(tx.send("hello".to_string()), Ok(()));

        let item = poll_fn(|cx| rx.poll_recv_beside(cx, &beside))
            .await
            .expect("received");
        assert_eq!(item, "hello");

        let mut polled_pending = false;
        let _ = poll_fn(|cx| {
            let res = rx.poll_recv_beside(cx, &beside);
            polled_pending = matches!(res, Poll::Pending);
            Poll::Ready(())
        })
        .await;
        assert!(polled_pending);

        drop(rx);
        assert_eq!(tx.send("late".to_string()), Err("late".to_string()));
    }
}
