//! Lint canaries for `crates/octo` proving that every waker rule and every `octo-gate-ticket`
//! constructor rule in the workspace `clippy.toml` resolves and fires under `-D warnings`.

use std::sync::Arc;

use octo_gate_ticket::{LockOnly, TicketCell, Unlocked, WakeTicket};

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
}
