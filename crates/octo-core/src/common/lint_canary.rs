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

#[test]
fn waker_canaries_compile_and_run() {
    assert!(raw_waker_canary().is_none());
    assert!(raw_waker_vtable_canary().is_none());
    futures_waker_canary();
    futures_waker_ref_canary();
}
