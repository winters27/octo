#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use octo_core::settings::{AppSettings, GateSettings};
use tokio::sync::Notify;

use super::check::{CheckAnswer, GateCancel, TargetSet};
use super::gated_fs::{self, Target};
use super::locks::{LocksRef, Park};
use super::test_kit::{ManualProbeSleeper, TestGate};

fn fast_probe_settings(start_ms: i64, cap_ms: i64) -> AppSettings {
    AppSettings {
        gate: GateSettings {
            gate_probe_start_ms: start_ms,
            gate_probe_cap_ms: cap_ms,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn probe_schedule_backoff_watch_event_and_held_clock_cap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = tempfile::tempdir().expect("pool tempdir");
    let settings = fast_probe_settings(1, 8);
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let test_gate = TestGate::with_settings(dir.path(), pool.path(), settings, Some(Arc::clone(&sleeper)));
    let test_sleeper = test_gate.sleeper.as_ref().expect("manual sleeper");
    test_gate.checker.set_wait(Target::MusicRoot, "disk down", false);

    let mut unlocked = test_gate.mint_unlocked();
    let wait = match test_gate
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check answered")
    {
        CheckAnswer::Wait(w) => w,
        other => panic!("expected Wait, got {other:?}"),
    };
    let park = Park::new("req", wait.ticket);

    // Expect exponential backoff: 1, 2, 4, 8, 8 ms.
    let expected = [1u64, 2, 4, 8, 8];
    for ms in expected {
        let dur = test_sleeper.wait_next_sleep_for(Target::MusicRoot).await;
        assert_eq!(dur, Duration::from_millis(ms));
        test_sleeper.release_one_for(Target::MusicRoot);
    }

    // Hold on the next 8 ms sleep and fire a watch event: probe runs immediately without releasing
    // the sleeper.
    let _ = test_sleeper.wait_next_sleep_for(Target::MusicRoot).await;
    let checks_before = test_gate.checker.checks_for(Target::MusicRoot);
    test_gate.checker.set_pass(Target::MusicRoot);
    test_gate.gate.watch_event(Target::MusicRoot);
    park.wait().await;
    assert!(test_gate.checker.checks_for(Target::MusicRoot) > checks_before);

    // Wait for the probe loop to exit when nothing is waiting.
    test_gate.wait_loop_idle(Target::MusicRoot).await;
    let checks_after_idle = test_gate.checker.checks_for(Target::MusicRoot);
    tokio::task::yield_now().await;
    assert_eq!(test_gate.checker.checks_for(Target::MusicRoot), checks_after_idle);

    // Register a held clock while the root is open: probes at the cap (8 ms) only.
    let clock = test_gate
        .gate
        .deadline(Target::MusicRoot, Duration::from_secs(60));
    let cap_dur = test_sleeper.wait_next_sleep_for(Target::MusicRoot).await;
    assert_eq!(cap_dur, Duration::from_millis(8));
    drop(clock);
    test_gate.wait_loop_idle(Target::MusicRoot).await;
}

#[tokio::test]
async fn passing_check_wakes_waiter_while_probe_sleeper_is_held() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = tempfile::tempdir().expect("pool tempdir");
    let settings = fast_probe_settings(50, 500);
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let test_gate = TestGate::with_settings(dir.path(), pool.path(), settings, Some(Arc::clone(&sleeper)));
    let test_sleeper = test_gate.sleeper.as_ref().expect("manual sleeper");
    test_gate.checker.set_wait(Target::MusicRoot, "unmounted", false);

    let mut unlocked = test_gate.mint_unlocked();
    let wait = match test_gate
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check")
    {
        CheckAnswer::Wait(w) => w,
        other => panic!("expected Wait, got {other:?}"),
    };
    let park = Park::new("waiter", wait.ticket);

    // Probe loop is now paused inside the sleeper; we NEVER release the sleeper.
    let _ = test_sleeper.wait_next_sleep_for(Target::MusicRoot).await;

    // Another caller (or a proof pass ending) makes a passing check.
    test_gate.checker.set_pass(Target::MusicRoot);
    let mut other = test_gate.mint_unlocked();
    let answer = test_gate
        .gate
        .check_now(&mut other, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("passing check");
    assert!(matches!(answer, CheckAnswer::Pass(_)));

    // Waiter wakes immediately without any sleeper release.
    park.wait().await;
    assert_eq!(test_sleeper.released_count_for(Target::MusicRoot), 0);
}

#[tokio::test]
async fn loop_ending_race_with_new_ticket_never_strands_ticket() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = tempfile::tempdir().expect("pool tempdir");
    let settings = fast_probe_settings(1, 4);
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let test_gate = TestGate::with_settings(dir.path(), pool.path(), settings, Some(Arc::clone(&sleeper)));
    let test_sleeper = test_gate.sleeper.as_ref().expect("manual sleeper");

    let entered_seam = Arc::new(Notify::new());
    let release_seam = Arc::new(Notify::new());
    {
        let e = Arc::clone(&entered_seam);
        let r = Arc::clone(&release_seam);
        test_gate.gate.set_before_loop_end_hook(Some(Arc::new(move || {
            let e = Arc::clone(&e);
            let r = Arc::clone(&r);
            Box::pin(async move {
                e.notify_one();
                r.notified().await;
            })
        })));
    }

    // Ticket 1 registers on Wait.
    test_gate.checker.set_wait(Target::MusicRoot, "down", false);
    let mut unlocked = test_gate.mint_unlocked();
    let w1 = match test_gate
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check 1")
    {
        CheckAnswer::Wait(w) => w,
        other => panic!("expected Wait, got {other:?}"),
    };
    let p1 = Park::new(1u32, w1.ticket);

    // Release ticket 1 by flipping to Pass and waking the probe.
    let _ = test_sleeper.wait_next_sleep_for(Target::MusicRoot).await;
    test_gate.checker.set_pass(Target::MusicRoot);
    test_sleeper.release_one_for(Target::MusicRoot);
    p1.wait().await;

    // Loop is now paused right after releasing ticket 1 and before checking whether to exit.
    entered_seam.notified().await;

    // Drop the root again and register ticket 2 during the exit race window.
    test_gate.checker.set_wait(Target::MusicRoot, "down again", false);
    let w2 = match test_gate
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check 2")
    {
        CheckAnswer::Wait(w) => w,
        other => panic!("expected Wait, got {other:?}"),
    };
    let p2 = Park::new(2u32, w2.ticket);

    // Disarm hook and release the seam.
    test_gate.gate.set_before_loop_end_hook(None);
    release_seam.notify_one();

    // The probe loop must stay alive (or a fresh loop must run) and release ticket 2 at the next
    // edge with no external check.
    let _ = test_sleeper.wait_next_sleep_for(Target::MusicRoot).await;
    test_gate.checker.set_pass(Target::MusicRoot);
    test_sleeper.release_one_for(Target::MusicRoot);
    p2.wait().await;
    assert_eq!(test_gate.gate.releases_total(Target::MusicRoot), 2);
}

#[tokio::test]
async fn unparked_tickets_deregister_and_stop_probe_loop() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = tempfile::tempdir().expect("pool tempdir");
    let settings = fast_probe_settings(5, 20);
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let test_gate = TestGate::with_settings(dir.path(), pool.path(), settings, Some(Arc::clone(&sleeper)));
    test_gate.checker.set_wait(Target::MusicRoot, "down", false);

    let mut unlocked = test_gate.mint_unlocked();
    for _ in 0..50 {
        let wait = match test_gate
            .gate
            .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
            .await
            .expect("check")
        {
            CheckAnswer::Wait(w) => w,
            other => panic!("expected Wait, got {other:?}"),
        };
        // Discard without parking.
        drop(wait);
    }

    assert_eq!(test_gate.gate.parked(Target::MusicRoot), 0);
    test_gate.wait_loop_idle(Target::MusicRoot).await;
}

#[tokio::test]
async fn leftover_cleanup_tries_locks_and_never_delays_ticket_release() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = tempfile::tempdir().expect("pool tempdir");
    let settings = fast_probe_settings(1, 4);
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let test_gate = TestGate::with_settings(dir.path(), pool.path(), settings, Some(Arc::clone(&sleeper)));
    let test_sleeper = test_gate.sleeper.as_ref().expect("manual sleeper");

    // Create an empty leftover folder inside the music root.
    let leftover_dir = dir.path().join("Artist").join("Album");
    std::fs::create_dir_all(&leftover_dir).expect("create leftover");

    // Root down, one parked ticket and one queued leftover.
    test_gate.checker.set_wait(Target::MusicRoot, "down", false);
    let mut unlocked = test_gate.mint_unlocked();
    let wait = match test_gate
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("wait")
    {
        CheckAnswer::Wait(w) => w,
        other => panic!("expected Wait, got {other:?}"),
    };
    let park = Park::new("req", wait.ticket);
    test_gate.gate.leftover(
        Target::MusicRoot,
        vec![leftover_dir.clone(), dir.path().join("Artist")],
    );

    // Hold the write lock whole (like a running Tidy): ticket must still release without waiting.
    let job_unlocked = test_gate.mint_unlocked();
    let job_lref = LocksRef::from_unlocked(&job_unlocked);
    let whole_guard = job_lref.write_whole().await;

    let released_before_unlock = Arc::new(AtomicBool::new(false));
    {
        let flag = Arc::clone(&released_before_unlock);
        test_gate.gate.set_before_release_hook(Some(Arc::new(move |_| {
            flag.store(true, Ordering::SeqCst);
        })));
    }

    let _ = test_sleeper.wait_next_sleep_for(Target::MusicRoot).await;
    test_gate.checker.set_pass(Target::MusicRoot);
    test_sleeper.release_one_for(Target::MusicRoot);

    park.wait().await;
    assert!(released_before_unlock.load(Ordering::SeqCst));
    assert!(
        leftover_dir.exists(),
        "leftover must not be deleted while whole write lock is held"
    );

    // Drop the whole write lock and notify the gate: cleanup runs and removes both empty folders.
    drop(whole_guard);
    test_gate.gate.notify_write_gate_free();
    test_gate.wait_loop_idle(Target::MusicRoot).await;
    assert!(!leftover_dir.exists(), "leftover album folder cleaned");
    assert!(
        !dir.path().join("Artist").exists(),
        "leftover artist folder cleaned"
    );
    let _ = gated_fs::Target::MusicRoot;
}

#[tokio::test]
async fn app_token_shutdown_releases_every_parked_ticket() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = tempfile::tempdir().expect("pool tempdir");
    let settings = fast_probe_settings(100, 1000);
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let test_gate = TestGate::with_settings(dir.path(), pool.path(), settings, Some(Arc::clone(&sleeper)));
    let test_sleeper = test_gate.sleeper.as_ref().expect("manual sleeper");
    test_gate.checker.set_wait(Target::MusicRoot, "down", false);

    let mut unlocked = test_gate.mint_unlocked();
    let mut parks = Vec::new();
    for i in 0..5 {
        let wait = match test_gate
            .gate
            .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
            .await
            .expect("wait")
        {
            CheckAnswer::Wait(w) => w,
            other => panic!("expected Wait, got {other:?}"),
        };
        parks.push(Park::new(i, wait.ticket));
    }

    let released = Arc::new(AtomicUsize::new(0));
    let mut waiters = Vec::new();
    for park in parks {
        let c = Arc::clone(&released);
        waiters.push(tokio::spawn(async move {
            park.wait().await;
            c.fetch_add(1, Ordering::SeqCst);
        }));
    }

    let _ = test_sleeper.wait_next_sleep_for(Target::MusicRoot).await;
    test_gate.app_token.cancel();

    for w in waiters {
        w.await.expect("waiter joined");
    }
    assert_eq!(released.load(Ordering::SeqCst), 5);

    // await_free on a cancelled app token returns Cancelled immediately.
    let res = test_gate
        .gate
        .await_free(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
        .await;
    assert!(res.is_err());
}
