#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Notify;

use super::gated_fs::Target;
use super::locks::LocksRef;
use super::outer_loop::Exit;
use super::spawner::child;
use super::test_kit::TestGate;

#[tokio::test]
async fn root_spawner_and_child_tasks_run_and_propagate_exits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = tempfile::tempdir().expect("pool tempdir");
    let test_gate = TestGate::new(dir.path(), pool.path());
    let mut parent = test_gate.mint_unlocked();

    let handle = test_gate.spawner.spawn(&mut parent, |root_unlocked| async move {
        let lref = LocksRef::from_unlocked(&root_unlocked);
        let passes = super::gated_fs::PassSet::empty(super::gated_fs::Roots::empty());
        let child_handle = child(lref, passes, |lock_only, _child_passes| async move {
            let child_lref = LocksRef::from_lock_only(&lock_only);
            let _guard = child_lref.placement_lock().await;
            Err::<(), Exit>(Exit::NeedsGate(Target::Pool))
        });
        child_handle.await.expect("child joined")
    });

    let outcome = handle.wait(&mut parent).await.expect("root completed");
    assert!(matches!(outcome, Err(Exit::NeedsGate(Target::Pool))));
}

#[tokio::test]
async fn held_tasks_outlive_caller_and_stop_on_app_token() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = tempfile::tempdir().expect("pool tempdir");
    let test_gate = TestGate::new(dir.path(), pool.path());
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(Notify::new());

    {
        let s = Arc::clone(&started);
        let c = Arc::clone(&cancelled);
        let d = Arc::clone(&done);
        test_gate
            .gate
            .held_tasks()
            .spawn(move |_unlocked, app_token| async move {
                s.notify_one();
                app_token.cancelled().await;
                c.fetch_add(1, Ordering::SeqCst);
                d.notify_one();
            });
    }

    started.notified().await;
    assert_eq!(test_gate.gate.held_tasks().len(), 1);
    assert_eq!(cancelled.load(Ordering::SeqCst), 0);

    test_gate.app_token.cancel();
    done.notified().await;
    assert_eq!(cancelled.load(Ordering::SeqCst), 1);
}
