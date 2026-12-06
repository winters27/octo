use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use octo_gate_ticket::root_channel;
use tokio_util::sync::CancellationToken;

use super::check::{GateCancel, TargetSet};
use super::gated_fs::Target;
use super::outer_loop::{Exit, LoopOutcome};
use super::test_kit::TestGate;

#[tokio::test]
async fn stale_and_needs_gate_recheck_holding_nothing_and_rerun() {
    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let tg = TestGate::new(music.path(), pool.path());
    let mut u = tg.mint_unlocked();

    let attempts = Arc::new(AtomicUsize::new(0));
    let mut state = Vec::<&'static str>::new();

    let outcome = tg
        .gate
        .outer_loop(
            &mut u,
            TargetSet::music_root(),
            &GateCancel::none(),
            &mut state,
            |locks, passes, log| {
                let attempts = Arc::clone(&attempts);
                Box::pin(async move {
                    let n = attempts.fetch_add(1, Ordering::AcqRel) + 1;
                    // Hold a gated lock inside the part; outer_loop must drop it before re-checking.
                    let _guard = locks.placement_lock().await;
                    match n {
                        1 => {
                            assert!(passes.get(Target::MusicRoot).is_some());
                            assert!(passes.get(Target::Pool).is_none());
                            log.push("attempt1-stale");
                            Err(Exit::Stale(Target::MusicRoot))
                        }
                        2 => {
                            assert!(passes.get(Target::MusicRoot).is_some());
                            assert!(passes.get(Target::Pool).is_none());
                            log.push("attempt2-needs-pool");
                            Err(Exit::NeedsGate(Target::Pool))
                        }
                        3 => {
                            assert!(passes.get(Target::MusicRoot).is_some());
                            assert!(
                                passes.get(Target::Pool).is_some(),
                                "Pool pass added after NeedsGate"
                            );
                            log.push("attempt3-done");
                            Ok(42usize)
                        }
                        _ => unreachable!("unexpected attempt {n}"),
                    }
                })
            },
        )
        .await;

    assert!(matches!(outcome, LoopOutcome::Done(42)));
    assert_eq!(
        state,
        vec!["attempt1-stale", "attempt2-needs-pool", "attempt3-done"]
    );
    assert_eq!(attempts.load(Ordering::Acquire), 3);
    // MusicRoot checked 3 times (attempts 1, 2, 3), Pool checked once (attempt 3).
    assert_eq!(tg.checker.checks_for(Target::MusicRoot), 3);
    assert_eq!(tg.checker.checks_for(Target::Pool), 1);
}

#[tokio::test]
async fn judge_error_runs_once_and_never_loops_on_healthy_disk() {
    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let tg = TestGate::new(music.path(), pool.path());
    let mut u = tg.mint_unlocked();

    // 1. Healthy disk: Exit::Judge runs one fresh check, passes, and returns JudgedError without
    // retrying the part.
    let runs = Arc::new(AtomicUsize::new(0));
    let mut unused_state = ();
    let healthy = tg
        .gate
        .outer_loop(
            &mut u,
            TargetSet::music_root(),
            &GateCancel::none(),
            &mut unused_state,
            |_locks, _passes, _| {
                let runs = Arc::clone(&runs);
                Box::pin(async move {
                    runs.fetch_add(1, Ordering::AcqRel);
                    Err::<(), Exit>(Exit::Judge(anyhow::anyhow!("corrupt audio tag")))
                })
            },
        )
        .await;

    assert_eq!(runs.load(Ordering::Acquire), 1, "healthy disk error never loops");
    match healthy {
        LoopOutcome::JudgedError(err) => assert!(err.to_string().contains("corrupt audio tag")),
        other => panic!("expected JudgedError, got {other:?}"),
    }

    // 2. Closed disk: Exit::Judge runs one fresh check, sees Wait, and returns GateClosed.
    let checker = Arc::clone(&tg.checker);
    let closed = tg
        .gate
        .outer_loop(
            &mut u,
            TargetSet::music_root(),
            &GateCancel::none(),
            &mut unused_state,
            |_locks, _passes, _| {
                let checker = Arc::clone(&checker);
                Box::pin(async move {
                    checker.set_wait(Target::MusicRoot, "Disk vanished mid-write.", false);
                    Err::<(), Exit>(Exit::Judge(anyhow::anyhow!("EIO")))
                })
            },
        )
        .await;

    match closed {
        LoopOutcome::GateClosed(wait) => {
            assert_eq!(wait.target, Target::MusicRoot);
            assert!(wait.line.contains("Disk vanished mid-write."));
        }
        other => panic!("expected GateClosed, got {other:?}"),
    }
}

#[tokio::test]
async fn outer_loop_honors_cancel_and_taken_back_separately() {
    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let tg = TestGate::new(music.path(), pool.path());
    let mut u = tg.mint_unlocked();
    let mut state = ();

    // 1. Run cancellation produces GateCancelled.
    let run_cancel = CancellationToken::new();
    run_cancel.cancel();
    let cancelled = tg
        .gate
        .outer_loop(
            &mut u,
            TargetSet::music_root(),
            &GateCancel::none().with_run(run_cancel),
            &mut state,
            |_locks, _passes, _| Box::pin(async { Ok::<(), Exit>(()) }),
        )
        .await;
    assert!(matches!(cancelled, LoopOutcome::GateCancelled));

    // 2. Take-back signal firing while a check is in flight produces TakenBack (distinct from
    // GateCancelled).
    let (tb_send, tb_sig) = root_channel(false);
    let hold = tg.checker.hold_next(Target::MusicRoot);
    let gate = Arc::clone(&tg.gate);
    let mut u2 = tg.mint_unlocked();
    let handle = tokio::spawn(async move {
        let mut s = ();
        gate.outer_loop(
            &mut u2,
            TargetSet::music_root(),
            &GateCancel::none().with_taken_back(tb_sig),
            &mut s,
            |_locks, _passes, _| Box::pin(async { Ok::<(), Exit>(()) }),
        )
        .await
    });

    hold.wait_entered().await;
    tb_send.send(true);
    let taken = handle.await.expect("join");
    assert!(matches!(taken, LoopOutcome::TakenBack));
    hold.release();
}
