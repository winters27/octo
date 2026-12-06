//! Lint canaries for `crates/octo` proving that every waker rule and every `octo-gate-ticket`
//! constructor rule in the workspace `clippy.toml` resolves and fires under `-D warnings`.

use std::sync::Arc;

use std::task::{Context, Poll};

use octo_gate_ticket::{LockOnly, Once, TicketCell, Unlocked, WakeTicket};

use super::locks::{GateKey, Locks};

#[expect(clippy::disallowed_types, reason = "canary")]
fn octo_raw_waker_canary() -> Option<std::task::RawWaker> {
    None
}

#[expect(clippy::disallowed_types, reason = "canary")]
fn octo_raw_waker_vtable_canary() -> Option<std::task::RawWakerVTable> {
    None
}

// Helper type used only to supply a value to the `futures::task::waker` and `waker_ref` canaries.
// Trait impls of `Wake` / `LocalWake` / `ArcWake` outside lint canary files are rejected by the
// workspace AST test in `octo-gate-ticket/tests/waker_impls.rs`.
struct OctoArcWakeCanary;

impl futures::task::ArcWake for OctoArcWakeCanary {
    fn wake_by_ref(_arc_self: &Arc<Self>) {}
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn octo_futures_waker_canary() {
    let _waker = futures::task::waker(Arc::new(OctoArcWakeCanary));
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn octo_futures_waker_ref_canary() {
    let canary = Arc::new(OctoArcWakeCanary);
    let _waker = futures::task::waker_ref(&canary);
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn unlocked_new_canary() -> Unlocked<Locks, GateKey> {
    Unlocked::new(Locks::new(), GateKey::new())
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn lock_only_new_canary() -> LockOnly<Locks, GateKey> {
    LockOnly::new(Locks::new(), GateKey::new())
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn wake_ticket_new_canary() -> WakeTicket<GateKey> {
    WakeTicket::new(TicketCell::new_released(), None, GateKey::new())
}

#[expect(clippy::disallowed_methods, reason = "canary")]
async fn once_wait_raw_canary(once: Once<()>) {
    let _ = once.wait_raw().await;
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn once_poll_raw_canary(
    once: &mut Once<()>,
    cx: &mut Context<'_>,
) -> Poll<Result<(), octo_gate_ticket::RootEnded>> {
    once.poll_raw(cx)
}

#[expect(clippy::disallowed_types, reason = "canary")]
fn octo_oneshot_receiver_type_canary() -> Option<tokio::sync::oneshot::Receiver<()>> {
    None
}

#[expect(clippy::disallowed_types, reason = "canary")]
fn octo_watch_receiver_type_canary() -> Option<tokio::sync::watch::Receiver<bool>> {
    None
}

#[expect(clippy::disallowed_types, reason = "canary")]
fn octo_notify_type_canary() -> Option<tokio::sync::Notify> {
    None
}

#[expect(clippy::disallowed_types, reason = "canary")]
fn octo_mpsc_receiver_type_canary() -> Option<tokio::sync::mpsc::Receiver<()>> {
    None
}

#[expect(clippy::disallowed_types, reason = "canary")]
fn octo_mpsc_unbounded_receiver_type_canary() -> Option<tokio::sync::mpsc::UnboundedReceiver<()>> {
    None
}

#[expect(clippy::disallowed_types, reason = "canary")]
fn octo_broadcast_receiver_type_canary() -> Option<tokio::sync::broadcast::Receiver<()>> {
    None
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn octo_oneshot_channel_ctor_canary() {
    let (_tx, _rx) = tokio::sync::oneshot::channel::<()>();
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn octo_watch_channel_ctor_canary() {
    let (_tx, _rx) = tokio::sync::watch::channel(false);
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn octo_watch_subscribe_ctor_canary(tx: &tokio::sync::watch::Sender<bool>) {
    let _rx = tx.subscribe();
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn octo_mpsc_channel_ctor_canary() {
    let (_tx, _rx) = tokio::sync::mpsc::channel::<()>(1);
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn octo_mpsc_unbounded_channel_ctor_canary() {
    let (_tx, _rx) = tokio::sync::mpsc::unbounded_channel::<()>();
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn octo_broadcast_channel_ctor_canary() {
    let (_tx, _rx) = tokio::sync::broadcast::channel::<()>(1);
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn octo_broadcast_subscribe_ctor_canary(tx: &tokio::sync::broadcast::Sender<()>) {
    let _rx = tx.subscribe();
}

#[expect(clippy::disallowed_types, reason = "canary")]
async fn octo_watch_changed_wait_canary(rx: &mut tokio::sync::watch::Receiver<bool>) {
    #[expect(clippy::disallowed_methods, reason = "canary")]
    let _ = rx.changed().await;
}

#[expect(clippy::disallowed_types, reason = "canary")]
async fn octo_watch_wait_for_wait_canary(rx: &mut tokio::sync::watch::Receiver<bool>) {
    #[expect(clippy::disallowed_methods, reason = "canary")]
    let _ = rx.wait_for(|v| *v).await;
}

#[expect(clippy::disallowed_types, reason = "canary")]
async fn octo_notify_notified_wait_canary(notify: &tokio::sync::Notify) {
    #[expect(clippy::disallowed_methods, reason = "canary")]
    notify.notified().await;
}

#[expect(clippy::disallowed_types, reason = "canary")]
async fn octo_notify_notified_owned_wait_canary(notify: Arc<tokio::sync::Notify>) {
    #[expect(clippy::disallowed_methods, reason = "canary")]
    notify.notified_owned().await;
}

#[expect(clippy::disallowed_types, reason = "canary")]
async fn octo_mpsc_recv_wait_canary(rx: &mut tokio::sync::mpsc::Receiver<()>) {
    #[expect(clippy::disallowed_methods, reason = "canary")]
    let _ = rx.recv().await;
}

#[expect(clippy::disallowed_types, reason = "canary")]
async fn octo_mpsc_unbounded_recv_wait_canary(rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>) {
    #[expect(clippy::disallowed_methods, reason = "canary")]
    let _ = rx.recv().await;
}

#[expect(clippy::disallowed_types, reason = "canary")]
async fn octo_broadcast_recv_wait_canary(rx: &mut tokio::sync::broadcast::Receiver<()>) {
    #[expect(clippy::disallowed_methods, reason = "canary")]
    let _ = rx.recv().await;
}

#[test]
fn octo_lint_canaries_compile_and_run() {
    assert!(octo_raw_waker_canary().is_none());
    assert!(octo_raw_waker_vtable_canary().is_none());
    octo_futures_waker_canary();
    octo_futures_waker_ref_canary();
    let _unlocked = unlocked_new_canary();
    let _lock_only = lock_only_new_canary();
    let ticket = wake_ticket_new_canary();
    assert!(ticket.is_released());
    assert!(octo_oneshot_receiver_type_canary().is_none());
    assert!(octo_watch_receiver_type_canary().is_none());
    assert!(octo_notify_type_canary().is_none());
    assert!(octo_mpsc_receiver_type_canary().is_none());
    assert!(octo_mpsc_unbounded_receiver_type_canary().is_none());
    assert!(octo_broadcast_receiver_type_canary().is_none());
    octo_oneshot_channel_ctor_canary();
    octo_watch_channel_ctor_canary();
    let wtx = tokio::sync::watch::Sender::new(false);
    octo_watch_subscribe_ctor_canary(&wtx);
    octo_mpsc_channel_ctor_canary();
    octo_mpsc_unbounded_channel_ctor_canary();
    octo_broadcast_channel_ctor_canary();
    let (btx, _) = {
        #[allow(clippy::disallowed_methods, reason = "canary setup")]
        tokio::sync::broadcast::channel::<()>(1)
    };
    octo_broadcast_subscribe_ctor_canary(&btx);
    let _ = (
        once_wait_raw_canary,
        once_poll_raw_canary,
        octo_watch_changed_wait_canary,
        octo_watch_wait_for_wait_canary,
        octo_notify_notified_wait_canary,
        octo_notify_notified_owned_wait_canary,
        octo_mpsc_recv_wait_canary,
        octo_mpsc_unbounded_recv_wait_canary,
        octo_broadcast_recv_wait_canary,
    );
}
