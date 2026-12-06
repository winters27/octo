use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use octo_core::settings::{AppSettings, GateSettings};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::check::{
    CheckAbort, CheckAnswer, DeadlineEnd, GateCancel, LastAnswer, PlayAnswer, PlayResolved, PointOneOutcome,
    ReadAnswers, TargetSet,
};
use super::gated_fs::{self, GatedFsError, RootMoved, Target};
use super::locks::Park;
use super::test_kit::{ManualProbeSleeper, ScriptedChecker, TestGate};

#[tokio::test]
async fn proven_root_dropped_between_passes_refuses_writes_and_parks() {
    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let tg = TestGate::new(music.path(), pool.path());
    let mut u = tg.mint_unlocked();

    // First check passes while the proven root is healthy.
    let first = tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("not cancelled");
    let pass1 = match first {
        CheckAnswer::Pass(p) => p,
        other => panic!("expected Pass, got {other:?}"),
    };
    let epoch_open = tg.gate.lease_epoch(Target::MusicRoot);
    assert_eq!(tg.gate.last_answer(Target::MusicRoot), LastAnswer::Pass);

    // Root drops between passes; next fresh check answers Wait and moves lease_epoch.
    tg.checker
        .set_wait(Target::MusicRoot, "The music folder is offline.", true);
    let second = tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("not cancelled");
    let wait = match second {
        CheckAnswer::Wait(w) => w,
        other => panic!("expected Wait, got {other:?}"),
    };
    assert_eq!(wait.target, Target::MusicRoot);
    assert!(tg.gate.lease_epoch(Target::MusicRoot) > epoch_open);
    assert_eq!(tg.checker.proof_asks_for(Target::MusicRoot), 1);

    // The earlier pass is now stale; gated_fs refuses writes before any file call runs.
    assert!(pass1.is_stale());
    let write_res = gated_fs::write(&pass1, music.path().join("should_not_exist.txt"), b"x");
    assert!(matches!(write_res, Err(GatedFsError::Stale(Target::MusicRoot))));
    assert!(!music.path().join("should_not_exist.txt").exists());

    // Subsequent read_answers reports Closed without extra I/O, and parking waits until the root
    // returns.
    let checks_before_read = tg.checker.checks_for(Target::MusicRoot);
    let read = tg.gate.read_answers(TargetSet::music_root());
    assert!(matches!(read, ReadAnswers::Closed(_)));
    assert_eq!(tg.checker.checks_for(Target::MusicRoot), checks_before_read);

    let park = Park::new("job", wait.ticket);
    assert!(!park.is_released());
    assert!(tg.gate.parked(Target::MusicRoot) >= 1);

    // Root returns; probe or check wakes the parked ticket.
    tg.checker.set_pass(Target::MusicRoot);
    let third = tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("not cancelled");
    assert!(matches!(third, CheckAnswer::Pass(_)));

    tokio::time::timeout(Duration::from_secs(2), park.wait())
        .await
        .expect("parked ticket released on open");
    assert_eq!(tg.gate.last_answer(Target::MusicRoot), LastAnswer::Pass);
}

#[tokio::test]
async fn unproven_pass_keeps_wait_until_root_returns() {
    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let tg = TestGate::new(music.path(), pool.path());
    let mut u = tg.mint_unlocked();

    // Start with an unproven root answering Wait (ask_proof = false since not a fresh drop).
    tg.checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder proof.", false);
    let first = tg
        .gate
        .point_one(&mut u, TargetSet::music_root(), &GateCancel::none())
        .await;
    let park = match first {
        PointOneOutcome::Closed(wait) => Park::new("download", wait.ticket),
        other => panic!("expected Closed, got {other:?}"),
    };
    assert!(!park.is_released());

    // A second unproven check keeps Wait and does not wake parked work.
    let second = tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("not cancelled");
    assert!(matches!(second, CheckAnswer::Wait(_)));
    assert!(!park.is_released());

    // Once the root is proven again, the next check opens the gate and wakes the parked work.
    tg.checker.set_pass(Target::MusicRoot);
    let third = tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("not cancelled");
    assert!(matches!(third, CheckAnswer::Pass(_)));

    tokio::time::timeout(Duration::from_secs(2), park.wait())
        .await
        .expect("parked work woken once root returns");
}

#[tokio::test]
async fn burst_of_fifty_waiters_runs_one_check_and_late_waiter_waits_for_next() {
    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let tg = TestGate::new(music.path(), pool.path());

    // Hold the first check's I/O so we can observe both the burst coalescing and a late arrival.
    let hold1 = tg.checker.hold_next(Target::MusicRoot);

    let mut handles = Vec::with_capacity(50);
    for _ in 0..50 {
        let gate = Arc::clone(&tg.gate);
        let mut u = tg.mint_unlocked();
        handles.push(tokio::spawn(async move {
            gate.check_now(&mut u, Target::MusicRoot, &GateCancel::none())
                .await
        }));
    }

    // Wait until the first check enters I/O.
    hold1.wait_entered().await;
    let checks_during_first = tg.checker.checks_for(Target::MusicRoot);
    assert_eq!(checks_during_first, 1, "burst of 50 coalesces into one check");

    // A 51st caller arriving after the first check's I/O began must wait for a second check,
    // never taking the answer of the check that started before it asked.
    let hold2 = tg.checker.hold_next(Target::MusicRoot);
    let late_done = Arc::new(AtomicBool::new(false));
    let late_flag = Arc::clone(&late_done);
    let late_gate = Arc::clone(&tg.gate);
    let mut late_u = tg.mint_unlocked();
    let late_handle = tokio::spawn(async move {
        let res = late_gate
            .check_now(&mut late_u, Target::MusicRoot, &GateCancel::none())
            .await;
        late_flag.store(true, Ordering::Release);
        res
    });

    // Give the late task a chance to enqueue onto the queued flight.
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    // Release check 1; all 50 burst waiters finish, while the late waiter waits on check 2.
    hold1.release();
    for h in handles {
        let ans = h.await.expect("join").expect("not cancelled");
        assert!(matches!(ans, CheckAnswer::Pass(_)));
    }

    hold2.wait_entered().await;
    assert!(
        !late_done.load(Ordering::Acquire),
        "late waiter must not take check 1's answer"
    );
    assert_eq!(tg.checker.checks_for(Target::MusicRoot), 2);

    hold2.release();
    let late_ans = late_handle.await.expect("join").expect("not cancelled");
    assert!(matches!(late_ans, CheckAnswer::Pass(_)));
}

#[tokio::test]
async fn await_free_cancelled_at_pass_deregisters_and_drops_pass() {
    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );

    tg.checker
        .set_wait(Target::MusicRoot, "Offline for cancel test.", false);

    let run_cancel = CancellationToken::new();
    let cancel = GateCancel::none().with_run(run_cancel.clone());

    let gate = Arc::clone(&tg.gate);
    let mut u = tg.mint_unlocked();
    let waiter = tokio::spawn(async move { gate.await_free(&mut u, TargetSet::music_root(), &cancel).await });

    // Wait until await_free has checked once and parked its ticket on the probe loop.
    sleeper.wait_next_sleep().await;
    assert_eq!(tg.gate.parked(Target::MusicRoot), 1);

    // Hold the next check, switch checker to Pass, wake via watch_event, then cancel while the
    // passing check completes so await_free sees both Pass and Cancelled at the same instant.
    let hold = tg.checker.hold_next(Target::MusicRoot);
    tg.checker.set_pass(Target::MusicRoot);
    tg.gate.watch_event(Target::MusicRoot);
    hold.wait_entered().await;
    run_cancel.cancel();
    hold.release();

    let outcome = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("await_free ends")
        .expect("join");
    assert!(
        matches!(outcome, Err(CheckAbort::Cancelled)),
        "cancel wins over a simultaneous pass and drops the pass: {outcome:?}"
    );
    assert_eq!(tg.gate.parked(Target::MusicRoot), 0);
}

#[tokio::test]
async fn pending_check_survives_dropped_play_panics_as_wait_and_short_circuits_sets() {
    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let settings = AppSettings {
        gate: GateSettings {
            placement_check_ms: 25,
            ..GateSettings::default()
        },
        ..AppSettings::default()
    };
    let tg = TestGate::with_settings(music.path(), pool.path(), settings, None);
    let mut u = tg.mint_unlocked();

    // 1. Slow play drops its PlayWait; the underlying check task still finishes and updates state.
    let hold = tg.checker.hold_next(Target::MusicRoot);
    let ans = tg
        .gate
        .play_check(&mut u, TargetSet::music_root(), &GateCancel::none())
        .await;
    hold.wait_entered().await;
    let play_wait = match ans {
        PlayAnswer::NotYet(w) => w,
        other => panic!("expected NotYet, got {other:?}"),
    };
    drop(play_wait);
    hold.release();

    // Another caller joins or runs cleanly and observes Pass.
    let after = tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("not cancelled");
    assert!(matches!(after, CheckAnswer::Pass(_)));

    // 2. A panicking check publishes Wait instead of hanging waiters.
    tg.checker.set_panic_once(Target::MusicRoot);
    let panicked = tokio::time::timeout(
        Duration::from_secs(2),
        tg.gate.check_now(&mut u, Target::MusicRoot, &GateCancel::none()),
    )
    .await
    .expect("panicking check does not hang")
    .expect("not cancelled");
    assert!(matches!(panicked, CheckAnswer::Wait(_)));

    // 3. Multi-target play_check short-circuits on the first Wait even while another target is held.
    let hold_music = tg.checker.hold_next(Target::MusicRoot);
    tg.checker.set_wait(Target::Pool, "Family pool offline.", false);
    let short = tokio::time::timeout(
        Duration::from_secs(2),
        tg.gate.play_check(&mut u, TargetSet::both(), &GateCancel::none()),
    )
    .await
    .expect("short-circuits without waiting for slow target");
    match short {
        PlayAnswer::Wait { target, line } => {
            assert_eq!(target, Target::Pool);
            assert!(line.contains("Family pool offline."));
        }
        other => panic!("expected immediate Wait for Pool, got {other:?}"),
    }
    hold_music.release();

    // 4. Short-circuiting inside PlayWait::answer when both start slow and one answers Wait first.
    let hold_m2 = tg.checker.hold_next(Target::MusicRoot);
    let hold_p2 = tg.checker.hold_next(Target::Pool);
    tg.checker
        .set_wait(Target::Pool, "Pool failed during PlayWait.", false);
    let slow_both = tg
        .gate
        .play_check(&mut u, TargetSet::both(), &GateCancel::none())
        .await;
    let pw = match slow_both {
        PlayAnswer::NotYet(w) => w,
        other => panic!("expected NotYet for both slow targets, got {other:?}"),
    };
    hold_m2.wait_entered().await;
    hold_p2.wait_entered().await;
    hold_p2.release();
    let resolved = tokio::time::timeout(Duration::from_secs(2), pw.answer(&GateCancel::none()))
        .await
        .expect("PlayWait short-circuits on Pool Wait while MusicRoot stays held");
    assert_eq!(
        resolved,
        PlayResolved::Wait {
            target: Target::Pool,
            line: "Pool failed during PlayWait.".to_string(),
        }
    );
    hold_m2.release();
}

#[tokio::test]
async fn slow_play_leaves_shared_gate_state_and_epoch_unchanged() {
    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let settings = AppSettings {
        gate: GateSettings {
            placement_check_ms: 20,
            ..GateSettings::default()
        },
        ..AppSettings::default()
    };
    let tg = TestGate::with_settings(music.path(), pool.path(), settings, None);
    let mut u = tg.mint_unlocked();

    // Establish an initial Pass so we can verify slow play does NOT flip LastAnswer, lease_epoch,
    // closed_total, or proof_asks_total.
    let init = tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("not cancelled");
    assert!(matches!(init, CheckAnswer::Pass(_)));

    let epoch_before = tg.gate.lease_epoch(Target::MusicRoot);
    let gen_before = tg.gate.generation(Target::MusicRoot);
    let closed_before = tg.gate.closed_total_now(Target::MusicRoot);
    let asks_before = tg.gate.proof_asks_total(Target::MusicRoot);

    let hold = tg.checker.hold_next(Target::MusicRoot);
    let play = tg
        .gate
        .play_check(&mut u, TargetSet::music_root(), &GateCancel::none())
        .await;
    assert!(matches!(play, PlayAnswer::NotYet(_)));

    assert_eq!(tg.gate.last_answer(Target::MusicRoot), LastAnswer::Pass);
    assert_eq!(tg.gate.lease_epoch(Target::MusicRoot), epoch_before);
    assert_eq!(tg.gate.generation(Target::MusicRoot), gen_before);
    assert_eq!(tg.gate.closed_total_now(Target::MusicRoot), closed_before);
    assert_eq!(tg.gate.proof_asks_total(Target::MusicRoot), asks_before);

    hold.release();
    if let PlayAnswer::NotYet(pw) = play {
        assert_eq!(pw.answer(&GateCancel::none()).await, PlayResolved::Pass);
    }
}

#[tokio::test(start_paused = true)]
async fn deadline_extends_by_exact_outage_and_deregisters_on_drop() {
    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let settings = AppSettings {
        gate: GateSettings {
            gate_probe_start_ms: 1_000,
            gate_probe_cap_ms: 5_000,
            ..GateSettings::default()
        },
        ..AppSettings::default()
    };
    let tg = TestGate::with_settings(music.path(), pool.path(), settings, None);
    let mut u = tg.mint_unlocked();

    // Start with an open root.
    let open = tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("not cancelled");
    assert!(matches!(open, CheckAnswer::Pass(_)));

    let start = Instant::now();
    let deadline = tg.gate.deadline(Target::MusicRoot, Duration::from_secs(60));
    assert_eq!(tg.gate.held_clocks(Target::MusicRoot), 1);

    // At t = 10 s, root drops and fails its check -> outage begins.
    tokio::time::advance(Duration::from_secs(10)).await;
    tg.checker
        .set_wait(Target::MusicRoot, "Disk dropped during wait.", false);
    let fail = tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("not cancelled");
    assert!(matches!(fail, CheckAnswer::Wait(_)));

    // Outage lasts exactly 25 s (from t = 10 s to t = 35 s), less than the 60 s base window.
    tokio::time::advance(Duration::from_secs(25)).await;
    tg.checker.set_pass(Target::MusicRoot);
    let recover = tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("not cancelled");
    assert!(matches!(recover, CheckAnswer::Pass(_)));

    // Effective deadline moved from start + 60 s to start + 85 s (exact 25 s extension).
    assert_eq!(deadline.effective_deadline(), start + Duration::from_secs(85));
    assert!(!deadline.is_expired());

    // Wait for expiration when work never arrives: ends at exactly t = 85 s.
    let end = deadline.wait(&mut u, &GateCancel::none()).await;
    assert_eq!(end, DeadlineEnd::Expired);
    assert_eq!(Instant::now(), start + Duration::from_secs(85));

    // Dropping the deadline guard deregisters held_clocks so the probe loop can exit cleanly.
    drop(deadline);
    assert_eq!(tg.gate.held_clocks(Target::MusicRoot), 0);
    tg.wait_loop_idle(Target::MusicRoot).await;
    assert!(!tg.gate.is_probe_looping(Target::MusicRoot));
}

#[tokio::test]
async fn root_moving_at_runtime_resets_to_unknown_moves_epoch_and_flags_old_paths() {
    let music_a = tempfile::tempdir().expect("music a temp dir");
    let music_b = tempfile::tempdir().expect("music b temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let tg = TestGate::new(music_a.path(), pool.path());
    let mut u = tg.mint_unlocked();

    // Check against root A: Pass at epoch E.
    let first = tg
        .gate
        .check_targets(&mut u, TargetSet::music_root(), &GateCancel::none())
        .await
        .expect("not cancelled")
        .expect("pass");
    let epoch_a = tg.gate.lease_epoch(Target::MusicRoot);
    let old_file = music_a.path().join("Artist").join("song.flac");

    // Move MusicRoot to B at runtime while holding the next check before it finishes, so we can
    // inspect the intermediate Unknown reset and epoch advance.
    let hold = tg.checker.hold_next(Target::MusicRoot);
    tg.checker
        .move_root(Target::MusicRoot, music_b.path().to_path_buf());
    let gate = Arc::clone(&tg.gate);
    let mut u2 = tg.mint_unlocked();
    let check_task = tokio::spawn(async move {
        gate.check_targets(&mut u2, TargetSet::music_root(), &GateCancel::none())
            .await
    });

    hold.wait_entered().await;
    assert_eq!(tg.gate.last_answer(Target::MusicRoot), LastAnswer::Unknown);
    assert!(
        tg.gate.lease_epoch(Target::MusicRoot) > epoch_a,
        "moving root advances lease_epoch immediately"
    );
    assert!(
        first.get(Target::MusicRoot).expect("music pass").is_stale(),
        "pass minted for old root becomes stale on root move"
    );

    hold.release();
    let second = check_task
        .await
        .expect("join")
        .expect("not cancelled")
        .expect("pass at new root");
    assert_eq!(tg.gate.last_answer(Target::MusicRoot), LastAnswer::Pass);

    // Path remembered from root A is flagged as RootMoved under the new PassSet.
    let moved = second.check_root_moved(Target::MusicRoot, music_a.path(), &old_file);
    assert!(matches!(
        moved,
        Err(RootMoved {
            target: Target::MusicRoot,
            ..
        })
    ));
}

#[tokio::test]
async fn trust_lowered_only_moves_epoch_when_recheck_fails() {
    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let tg = TestGate::new(music.path(), pool.path());
    let mut u = tg.mint_unlocked();

    // Initial check passes.
    let pass = tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("not cancelled");
    let pass = match pass {
        CheckAnswer::Pass(p) => p,
        other => panic!("expected Pass, got {other:?}"),
    };
    let epoch_before = tg.gate.lease_epoch(Target::MusicRoot);

    // Trust lowered while root is still healthy: triggers a fresh check, passes, epoch unchanged.
    let checks_before = tg.checker.checks_for(Target::MusicRoot);
    tg.gate.trust_lowered(Target::MusicRoot);
    tokio::time::timeout(Duration::from_secs(2), async {
        while tg.checker.checks_for(Target::MusicRoot) == checks_before {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("trust_lowered ran fresh check");

    // Synchronize on a follow-up check_now to ensure the triggered flight published.
    let _ = tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("not cancelled");
    assert_eq!(tg.gate.lease_epoch(Target::MusicRoot), epoch_before);
    assert!(!pass.is_stale());

    // Trust lowered when root actually fails: epoch advances and existing pass becomes stale.
    tg.checker
        .set_wait(Target::MusicRoot, "Root failed after trust lowered.", false);
    tg.gate.trust_lowered(Target::MusicRoot);
    tokio::time::timeout(Duration::from_secs(2), async {
        while tg.gate.lease_epoch(Target::MusicRoot) == epoch_before {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("failing trust_lowered moves epoch");
    assert!(pass.is_stale());
    assert!(matches!(
        tg.gate.last_answer(Target::MusicRoot),
        LastAnswer::Wait { .. }
    ));

    // Keep ScriptedChecker and AtomicUsize imported cleanly when compiling test module.
    let _checker_ref: &Arc<ScriptedChecker> = &tg.checker;
    let _counter = AtomicUsize::new(0);
    let _path = PathBuf::from(music.path());
}
