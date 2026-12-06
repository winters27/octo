//! Lint canaries proving that the workspace `clippy.toml` waker rules resolve and fire.
//!
//! Each item carries `#[expect(...)]`, so if a path in `clippy.toml` stops resolving or a lint
//! stops firing on that form, `cargo clippy --all-targets -- -D warnings` fails with an unmet
//! expectation.

use std::sync::Arc;

#[expect(clippy::disallowed_types, reason = "canary")]
fn raw_waker_canary() -> Option<std::task::RawWaker> {
    None
}

#[expect(clippy::disallowed_types, reason = "canary")]
fn raw_waker_vtable_canary() -> Option<std::task::RawWakerVTable> {
    None
}

// Helper type used only to supply a value to the `futures::task::waker` and `waker_ref` canaries.
// Trait impls of `Wake` / `LocalWake` / `ArcWake` outside lint canary files are rejected by the
// workspace AST test in `octo-gate-ticket/tests/waker_impls.rs`.
struct ArcWakeCanary;

impl futures::task::ArcWake for ArcWakeCanary {
    fn wake_by_ref(_arc_self: &Arc<Self>) {}
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn futures_waker_canary() {
    let _waker = futures::task::waker(Arc::new(ArcWakeCanary));
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn futures_waker_ref_canary() {
    let canary = Arc::new(ArcWakeCanary);
    let _waker = futures::task::waker_ref(&canary);
}

#[expect(clippy::disallowed_types, reason = "canary")]
fn oneshot_receiver_type_canary() -> Option<tokio::sync::oneshot::Receiver<()>> {
    None
}

#[expect(clippy::disallowed_types, reason = "canary")]
fn watch_receiver_type_canary() -> Option<tokio::sync::watch::Receiver<bool>> {
    None
}

#[expect(clippy::disallowed_types, reason = "canary")]
fn notify_type_canary() -> Option<tokio::sync::Notify> {
    None
}

#[expect(clippy::disallowed_types, reason = "canary")]
fn mpsc_receiver_type_canary() -> Option<tokio::sync::mpsc::Receiver<()>> {
    None
}

#[expect(clippy::disallowed_types, reason = "canary")]
fn mpsc_unbounded_receiver_type_canary() -> Option<tokio::sync::mpsc::UnboundedReceiver<()>> {
    None
}

#[expect(clippy::disallowed_types, reason = "canary")]
fn broadcast_receiver_type_canary() -> Option<tokio::sync::broadcast::Receiver<()>> {
    None
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn oneshot_channel_ctor_canary() {
    let (_tx, _rx) = tokio::sync::oneshot::channel::<()>();
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn watch_channel_ctor_canary() {
    let (_tx, _rx) = tokio::sync::watch::channel(false);
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn watch_subscribe_ctor_canary(tx: &tokio::sync::watch::Sender<bool>) {
    let _rx = tx.subscribe();
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn mpsc_channel_ctor_canary() {
    let (_tx, _rx) = tokio::sync::mpsc::channel::<()>(1);
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn mpsc_unbounded_channel_ctor_canary() {
    let (_tx, _rx) = tokio::sync::mpsc::unbounded_channel::<()>();
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn broadcast_channel_ctor_canary() {
    let (_tx, _rx) = tokio::sync::broadcast::channel::<()>(1);
}

#[expect(clippy::disallowed_methods, reason = "canary")]
fn broadcast_subscribe_ctor_canary(tx: &tokio::sync::broadcast::Sender<()>) {
    let _rx = tx.subscribe();
}

#[expect(clippy::disallowed_types, reason = "canary")]
async fn watch_changed_wait_canary(rx: &mut tokio::sync::watch::Receiver<bool>) {
    #[expect(clippy::disallowed_methods, reason = "canary")]
    let _ = rx.changed().await;
}

#[expect(clippy::disallowed_types, reason = "canary")]
async fn watch_wait_for_wait_canary(rx: &mut tokio::sync::watch::Receiver<bool>) {
    #[expect(clippy::disallowed_methods, reason = "canary")]
    let _ = rx.wait_for(|v| *v).await;
}

#[expect(clippy::disallowed_types, reason = "canary")]
async fn notify_notified_wait_canary(notify: &tokio::sync::Notify) {
    #[expect(clippy::disallowed_methods, reason = "canary")]
    notify.notified().await;
}

#[expect(clippy::disallowed_types, reason = "canary")]
async fn notify_notified_owned_wait_canary(notify: Arc<tokio::sync::Notify>) {
    #[expect(clippy::disallowed_methods, reason = "canary")]
    notify.notified_owned().await;
}

#[expect(clippy::disallowed_types, reason = "canary")]
async fn mpsc_recv_wait_canary(rx: &mut tokio::sync::mpsc::Receiver<()>) {
    #[expect(clippy::disallowed_methods, reason = "canary")]
    let _ = rx.recv().await;
}

#[expect(clippy::disallowed_types, reason = "canary")]
async fn mpsc_unbounded_recv_wait_canary(rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>) {
    #[expect(clippy::disallowed_methods, reason = "canary")]
    let _ = rx.recv().await;
}

#[expect(clippy::disallowed_types, reason = "canary")]
async fn broadcast_recv_wait_canary(rx: &mut tokio::sync::broadcast::Receiver<()>) {
    #[expect(clippy::disallowed_methods, reason = "canary")]
    let _ = rx.recv().await;
}

#[test]
fn waker_canaries_compile_and_run() {
    assert!(raw_waker_canary().is_none());
    assert!(raw_waker_vtable_canary().is_none());
    futures_waker_canary();
    futures_waker_ref_canary();
}

#[test]
fn receiver_and_notify_canaries_compile_and_run() {
    assert!(oneshot_receiver_type_canary().is_none());
    assert!(watch_receiver_type_canary().is_none());
    assert!(notify_type_canary().is_none());
    assert!(mpsc_receiver_type_canary().is_none());
    assert!(mpsc_unbounded_receiver_type_canary().is_none());
    assert!(broadcast_receiver_type_canary().is_none());
    oneshot_channel_ctor_canary();
    watch_channel_ctor_canary();
    let wtx = tokio::sync::watch::Sender::new(false);
    watch_subscribe_ctor_canary(&wtx);
    mpsc_channel_ctor_canary();
    mpsc_unbounded_channel_ctor_canary();
    broadcast_channel_ctor_canary();
    let (btx, _) = {
        #[allow(clippy::disallowed_methods, reason = "canary setup")]
        tokio::sync::broadcast::channel::<()>(1)
    };
    broadcast_subscribe_ctor_canary(&btx);
    // Keep async wait canaries referenced without blocking a runtime.
    let _ = (
        watch_changed_wait_canary,
        watch_wait_for_wait_canary,
        notify_notified_wait_canary,
        notify_notified_owned_wait_canary,
        mpsc_recv_wait_canary,
        mpsc_unbounded_recv_wait_canary,
        broadcast_recv_wait_canary,
    );
}
