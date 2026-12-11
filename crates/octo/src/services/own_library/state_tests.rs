use super::*;

#[test]
fn every_update_moves_the_generation() {
    let cell = LibraryStateCell::new();
    assert_eq!(cell.get().generation, 0);
    cell.update(|state| state.held = 4);
    cell.update(|state| state.mounted = Mounted::Proven);
    let state = cell.get();
    assert_eq!(state.generation, 2);
    assert_eq!(state.held, 4);
    assert_eq!(state.mounted, Mounted::Proven);
}

#[test]
fn finished_reads_count_per_pass_and_library_without_waking_waiters() {
    let cell = LibraryStateCell::new();
    let seen = cell.subscribe();
    assert_eq!(cell.reads_finished(1, 7), 0);
    for _ in 0..3 {
        cell.note_read_finished(1, 7);
    }
    let other = cell.clone();
    other.note_read_finished(1, 7);
    assert_eq!(cell.reads_finished(1, 7), 4, "clones share one count");
    assert_eq!(cell.reads_finished(1, 6), 0, "an earlier pass reads nothing");
    assert_eq!(cell.reads_finished(2, 7), 0, "another library reads nothing");
    cell.note_read_finished(1, 8);
    assert_eq!(
        cell.reads_finished(1, 8),
        1,
        "a new pass starts again from its first read"
    );
    assert_eq!(cell.reads_finished(1, 7), 0);
    assert!(!seen.has_changed().expect("open"), "counting reads wakes no one");
    assert_eq!(cell.get().generation, 0);
}

#[tokio::test]
async fn a_waiter_wakes_on_the_update_it_waits_for() {
    let cell = LibraryStateCell::new();
    let waiter = {
        let cell = cell.clone();
        tokio::spawn(async move { cell.wait_for(|state| state.proof_epoch == 2).await })
    };
    // The test runs on one thread: each yield lets the waiter run up to its next await.
    tokio::task::yield_now().await;
    let mut seen = cell.subscribe();
    cell.update(|state| state.proof_epoch = 1);
    seen.changed().await.expect("open");
    tokio::task::yield_now().await;
    assert!(
        !waiter.is_finished(),
        "the waiter waits through an update it does not wait for"
    );
    cell.update(|state| state.proof_epoch = 2);
    let state = waiter.await.expect("waiter ends");
    assert_eq!(state.proof_epoch, 2);
    assert_eq!(state.generation, 2);
}

#[tokio::test]
async fn a_waiter_whose_state_is_already_there_returns_at_once() {
    let cell = LibraryStateCell::new();
    cell.update(|state| state.enabled = true);
    assert!(cell.wait_for(|state| state.enabled).await.enabled);
}

#[test]
fn the_scan_notice_cell_keeps_the_last_value() {
    let notice = ScanNoticeCell::new(ScanNotice::default());
    let reader = notice.subscribe();
    notice.set(ScanNotice {
        scanning: true,
        last_scan: None,
    });
    assert!(reader.has_changed().expect("open"));
    assert!(notice.get().scanning);
}

#[test]
fn the_state_serializes_for_the_dashboard() {
    let state = LibraryState {
        breaker: Breaker::Open { kind: CallKind::Read },
        ..LibraryState::default()
    };
    let text = serde_json::to_string(&state).expect("serializes");
    assert!(
        text.contains(r#""breaker":{"state":"open","kind":"read"}"#),
        "{text}"
    );
    assert!(text.contains(r#""mounted":"unknown""#), "{text}");
    assert!(text.contains(r#""lastPass":null"#), "{text}");
    assert!(text.contains(r#""proofEpoch":0"#), "{text}");
    let notice = serde_json::to_string(&ScanNotice::default()).expect("serializes");
    assert!(notice.contains(r#""lastScan":null"#), "{notice}");
}

#[test]
fn live_present_count_reflects_idle_initial_and_incremental_scans() {
    let idle = LibraryState {
        counts: Counts {
            present: 42,
            ..Counts::default()
        },
        pass: None,
        ..LibraryState::default()
    };
    assert_eq!(idle.live_present_count(), 42);

    let initial_scan = LibraryState {
        counts: Counts {
            present: 0,
            ..Counts::default()
        },
        pass: Some(PassNow {
            lib: 1,
            pass: 1,
            kind: PassKind::Whole,
            phase: PassPhase::Reading,
            started_ms: 1_000,
            listed: 200,
            to_read: 200,
            read: 120,
        }),
        ..LibraryState::default()
    };
    assert_eq!(initial_scan.live_present_count(), 120);

    let incremental_scan = LibraryState {
        counts: Counts {
            present: 2827,
            ..Counts::default()
        },
        pass: Some(PassNow {
            lib: 1,
            pass: 2,
            kind: PassKind::Watcher,
            phase: PassPhase::Reading,
            started_ms: 2_000,
            listed: 5,
            to_read: 5,
            read: 5,
        }),
        ..LibraryState::default()
    };
    assert_eq!(incremental_scan.live_present_count(), 2827);
}
