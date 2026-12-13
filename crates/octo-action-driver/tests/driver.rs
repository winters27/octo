#![allow(clippy::disallowed_methods)]

use std::sync::Arc;
use std::time::Duration;

use octo_action_driver::{
    ACTION_STOPPED_LINE, AckAnswer, ActionAnswer, ActionEvent, ActionKey, ActionKind, Anomaly, Answer, Asks,
    BUSY_LINE, BusyKey, Driver, DriverKey, DriverMsg, DriverParts, EntryState, Facts, Finish, LedgerEntry,
    LedgerHandle, OpenKey, OpenRow, Outcome, OutcomeState, Query, RecordEdit, RerunAsked, RerunReply,
    Resolution, Root, SaveLink, Saved, Step, Times, TouchKind, UNRECORDED_LINE, UNSAVED_AFTER_TOUCH_LINE,
    Verdict, VerdictGo, WorkerId, WorkerInput,
};
use octo_gate_ticket::{
    DriverThread, MailboxSend, RootHandle, RootMailbox, RootSend, RootSignal, ThreadWait, TimerSeam,
    Unlocked, root_channel, root_mailbox, want_channel,
};

struct TestKey;

struct Harness {
    drivers: DriverThread<DriverKey>,
    seam: TimerSeam,
    ledger: LedgerHandle,
    saved_tx: Arc<RootSend<Saved>>,
    want_rx: ThreadWait<u64>,
    inbox_tx: MailboxSend<DriverMsg>,
    answer_rx: RootSignal<ActionAnswer>,
    asks_tx: Arc<RootSend<Asks>>,
    worker_input_rx: RootSignal<WorkerInput>,
    rerun_rx: RootMailbox<RerunAsked>,
    anomaly_rx: RootMailbox<Anomaly>,
    handle: RootHandle<()>,
    id: ActionKey,
}

fn make_entry(id: &str, song_id: &str, promised: bool) -> LedgerEntry {
    LedgerEntry {
        id: ActionKey::new(id.to_string()),
        key: id.to_string(),
        action: ActionKind::Delete,
        navidrome_id: song_id.to_string(),
        username: "alice".to_string(),
        asker: "alice".to_string(),
        title: "Track".to_string(),
        artist: "Artist".to_string(),
        album: "Album".to_string(),
        match_key: "artist|track".to_string(),
        state: EntryState::Pending,
        promised,
        at_ms: 1_000,
        ..LedgerEntry::default()
    }
}

fn make_facts(song_id: &str, path: &str) -> Facts {
    Facts {
        key: format!("Delete|{song_id}|100:200"),
        source_path: Some(path.to_string()),
        title: "Track".to_string(),
        artist: "Artist".to_string(),
        album: "Album".to_string(),
        match_key: "artist|track".to_string(),
        resolution: Some(Resolution::NativeApi),
    }
}

fn start_harness(
    id_str: &str,
    song_id: &str,
    adopted: bool,
    promised: bool,
    with_guard: bool,
    initial_path: Option<&str>,
    patience: Option<Duration>,
    pathless: bool,
) -> Harness {
    start_harness_with(
        id_str,
        song_id,
        adopted,
        promised,
        with_guard,
        initial_path,
        patience,
        pathless,
        |_, _| {},
    )
}

/// Runs `before_start` before the driver exists, so what it sends is waiting at the first turn.
fn start_harness_with(
    id_str: &str,
    song_id: &str,
    adopted: bool,
    promised: bool,
    with_guard: bool,
    initial_path: Option<&str>,
    patience: Option<Duration>,
    pathless: bool,
    before_start: impl FnOnce(&TimerSeam, &MailboxSend<DriverMsg>),
) -> Harness {
    let seam = TimerSeam::new();
    let drivers = DriverThread::<DriverKey>::start_with_timer(seam.clone()).expect("drivers");
    let ledger = LedgerHandle::new();
    let id = ActionKey::new(id_str.to_string());
    let open_key = OpenKey {
        action: ActionKind::Delete,
        navidrome_id: song_id.to_string(),
        picked_id: None,
        anyway: None,
        only_source: None,
    };

    let (answer_tx, answer_rx) = root_channel(ActionAnswer::Deciding);
    let answer = Arc::new(answer_tx);
    let asks_tx = Arc::new(RootSend::new(Asks::default()));
    let asks = asks_tx.subscribe();
    let row = OpenRow {
        id: id.clone(),
        answer: answer_rx.clone(),
        asks: Arc::clone(&asks_tx),
    };
    let entry = make_entry(id_str, song_id, promised);
    let _ = ledger.open(open_key.clone(), entry, row);

    let (saved_tx, saved_rx) = root_channel(Saved::default());
    let (want_tx, want_rx) = want_channel();
    let saved_tx = Arc::new(saved_tx);
    let save = if pathless {
        SaveLink::Pathless(Arc::clone(&saved_tx))
    } else {
        SaveLink::Flusher(want_tx)
    };

    let (inbox_tx, inbox) = root_mailbox();
    let (to_worker, worker_input_rx) = root_channel(WorkerInput::default());
    let (to_executor, rerun_rx) = root_mailbox();
    let (report, anomaly_rx) = root_mailbox();

    let guard = if with_guard {
        let mut keys = vec![BusyKey::Song(song_id.to_string())];
        if let Some(p) = initial_path {
            keys.push(BusyKey::Path(p.to_string()));
        }
        Some(ledger.take(&keys).expect("take initial guard"))
    } else {
        None
    };
    let freed = guard.as_ref().map(|g| g.freed());
    before_start(&seam, &inbox_tx);

    let handle = Driver::start(
        &drivers,
        DriverParts {
            id: id.clone(),
            open_key: open_key.clone(),
            inbox,
            answer,
            asks,
            to_worker,
            to_executor,
            report,
            ledger: ledger.clone(),
            saved: saved_rx,
            save,
            guard,
            freed,
            adopted,
            times: Times {
                patience,
                promise_save: Duration::from_millis(5_000),
                ack: Duration::from_millis(60_000),
            },
        },
    );

    Harness {
        drivers,
        seam,
        ledger,
        saved_tx,
        want_rx,
        inbox_tx,
        answer_rx,
        asks_tx,
        worker_input_rx,
        rerun_rx,
        anomaly_rx,
        handle,
        id,
    }
}

#[tokio::test]
async fn same_turn_park_before_touch_closes_over_patience() {
    let h = start_harness_with(
        "act-1",
        "s1",
        false,
        false,
        true,
        None,
        Some(Duration::from_millis(50)),
        false,
        |seam, inbox_tx| {
            seam.fire_when_armed("patience");
            inbox_tx
                .send(DriverMsg::Event {
                    worker: WorkerId::FIRST,
                    event: ActionEvent::Parked {
                        target: Root::Music,
                        step: Some(Step::new(1)),
                    },
                })
                .expect("send park");
        },
    );
    let mut unlocked = Unlocked::new((), TestKey);

    let input = tokio::time::timeout(
        Duration::from_secs(10),
        h.worker_input_rx.wait_for(&mut unlocked, |i| i.verdict.is_some()),
    )
    .await
    .expect("the park is read before the patience that ended in the same turn")
    .expect("verdict");
    assert_eq!(h.seam.fired().len(), 1, "patience was over at that turn");
    assert_eq!(
        input.verdict,
        Some(Verdict {
            step: Step::new(1),
            go: VerdictGo::Close,
        })
    );
    assert!(matches!(
        h.ledger.query(Query::Entry(h.id.clone())),
        Answer::Entry(None)
    ));
    // Answer stays non-final until WorkerEnded.
    assert!(!h.answer_rx.current().is_final());

    h.inbox_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        })
        .expect("worker ended");
    let ans = h
        .answer_rx
        .wait_for(&mut unlocked, ActionAnswer::is_final)
        .await
        .expect("final answer");
    assert_eq!(ans, ActionAnswer::Closed { target: Root::Music });
    assert_eq!(h.ledger.busy_count(), 0);

    h.handle.wait(&mut unlocked).await.expect("driver ended");
    h.drivers.shutdown();
}

#[tokio::test]
async fn patience_saves_promise_before_publishing_pending_then_wait_parks() {
    let h = start_harness(
        "act-2",
        "s2",
        false,
        false,
        true,
        None,
        Some(Duration::from_millis(50)),
        false,
    );
    let mut unlocked = Unlocked::new((), TestKey);
    let _ = h.seam.wait_armed("patience").await;
    assert!(h.seam.fire_label("patience"));
    let _ = h.seam.wait_armed("promise").await;

    // Entry is promised in ledger, want raised, and answer stays Deciding until save lands.
    let seq = h.want_rx.current();
    assert!(seq >= 2);
    assert_eq!(h.answer_rx.current(), ActionAnswer::Deciding);

    h.saved_tx.send(Saved {
        through: seq,
        maybe_through: 0,
        failed_through: 0,
    });
    let ans = h
        .answer_rx
        .wait_for(&mut unlocked, |a| matches!(a, ActionAnswer::Pending { .. }))
        .await
        .expect("pending");
    assert_eq!(
        ans,
        ActionAnswer::Pending {
            action_id: h.id.clone(),
            line: None,
        }
    );

    // A Wait after Pending parks and flags waiting_for_folder.
    h.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Parked {
                target: Root::Music,
                step: Some(Step::new(1)),
            },
        })
        .expect("send park");
    let input = h
        .worker_input_rx
        .wait_for(&mut unlocked, |i| i.verdict.is_some())
        .await
        .expect("verdict");
    assert_eq!(
        input.verdict,
        Some(Verdict {
            step: Step::new(1),
            go: VerdictGo::Park,
        })
    );
    match h.ledger.query(Query::Entry(h.id.clone())) {
        Answer::Entry(Some(entry)) => {
            assert!(entry.promised);
            assert_eq!(entry.waiting_for_folder, Some(Root::Music));
        }
        _ => panic!("expected entry"),
    }

    h.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Done {
                outcome: Outcome {
                    state: OutcomeState::Applied,
                    ..Outcome::default()
                },
                finish: Finish::Complete {
                    state: EntryState::Applied,
                    detail: Some("removed".to_string()),
                    quarantine_path: None,
                },
                at_ms: Some(9_000),
            },
        })
        .expect("done");
    h.inbox_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        })
        .expect("ended");
    let final_ans = h
        .answer_rx
        .wait_for(&mut unlocked, ActionAnswer::is_final)
        .await
        .expect("final");
    assert!(matches!(final_ans, ActionAnswer::Done(_)));
    h.handle.wait(&mut unlocked).await.expect("driver done");
    h.drivers.shutdown();
}

#[tokio::test]
async fn refusal_before_touch_stops_held_file_touch_in_same_turn() {
    let h = start_harness(
        "act-3",
        "s3",
        false,
        false,
        true,
        None,
        Some(Duration::from_millis(50)),
        false,
    );
    let mut unlocked = Unlocked::new((), TestKey);
    let _ = h.seam.wait_armed("patience").await;

    // Worker reaches Touched { File }; its save T is held.
    h.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Touched {
                facts: make_facts("s3", "/music/s3.flac"),
                kind: TouchKind::File,
                step: Step::new(1),
            },
        })
        .expect("send touch");
    let _ = h.seam.wait_armed("ack").await;
    let touch_seq = h.want_rx.current();

    // Patience fires, then promise deadline fires before save T or P lands.
    assert!(h.seam.fire_label("patience"));
    let _ = h.seam.wait_armed("promise").await;
    assert!(h.seam.fire_label("promise"));

    // Held touch is answered Stop immediately without releasing any save.
    let input = h
        .worker_input_rx
        .wait_for(&mut unlocked, |i| i.verdict.is_some())
        .await
        .expect("verdict");
    assert_eq!(
        input.verdict,
        Some(Verdict {
            step: Step::new(1),
            go: VerdictGo::Stop(UNRECORDED_LINE.to_string()),
        })
    );
    assert_eq!(
        h.answer_rx.current(),
        ActionAnswer::Unsaved {
            line: UNRECORDED_LINE.to_string(),
        }
    );

    // Releasing save T afterward must never send Go.
    h.saved_tx.send(Saved {
        through: touch_seq,
        maybe_through: 0,
        failed_through: 0,
    });
    h.inbox_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        })
        .expect("ended");
    let final_ans = h
        .answer_rx
        .wait_for(&mut unlocked, ActionAnswer::is_final)
        .await
        .expect("final");
    assert_eq!(
        final_ans,
        ActionAnswer::Done(Outcome {
            state: OutcomeState::Failed,
            detail: Some(UNRECORDED_LINE.to_string()),
            ..Outcome::default()
        })
    );
    assert_eq!(
        h.worker_input_rx.current().verdict,
        Some(Verdict {
            step: Step::new(1),
            go: VerdictGo::Stop(UNRECORDED_LINE.to_string()),
        })
    );
    h.handle.wait(&mut unlocked).await.expect("driver done");
    h.drivers.shutdown();
}

#[tokio::test]
async fn refusal_with_held_park_closes_and_keeps_tombstone() {
    let h = start_harness(
        "act-4",
        "s4",
        false,
        false,
        true,
        None,
        Some(Duration::from_millis(50)),
        false,
    );
    let mut unlocked = Unlocked::new((), TestKey);
    let _ = h.seam.wait_armed("patience").await;
    assert!(h.seam.fire_label("patience"));
    let _ = h.seam.wait_armed("promise").await;
    let snap_with_promise = h.ledger.snapshot();

    // Parked arrives while promise is Saving; it waits for the save outcome.
    h.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Parked {
                target: Root::Music,
                step: Some(Step::new(1)),
            },
        })
        .expect("park");
    assert!(h.worker_input_rx.current().verdict.is_none());

    // Promise times out and refuses -> Close verdict, Forget entry, tombstone blocks stale snapshot.
    assert!(h.seam.fire_label("promise"));
    let input = h
        .worker_input_rx
        .wait_for(&mut unlocked, |i| i.verdict.is_some())
        .await
        .expect("verdict");
    assert_eq!(
        input.verdict,
        Some(Verdict {
            step: Step::new(1),
            go: VerdictGo::Close,
        })
    );
    assert!(matches!(
        h.ledger.query(Query::Entry(h.id.clone())),
        Answer::Entry(None)
    ));
    assert_eq!(h.ledger.tombstone_count(), 1);
    assert!(!h.ledger.license(&snap_with_promise));

    h.inbox_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        })
        .expect("ended");
    let final_ans = h
        .answer_rx
        .wait_for(&mut unlocked, ActionAnswer::is_final)
        .await
        .expect("final");
    assert_eq!(final_ans, ActionAnswer::Closed { target: Root::Music });
    h.handle.wait(&mut unlocked).await.expect("driver done");
    h.drivers.shutdown();
}

#[tokio::test]
async fn promise_may_be_saved_after_rename_started_or_after_touch_publishes_pending_with_line() {
    // Branch A: rename started before failed_through >= P -> MayBeSaved -> Pending with line.
    let h = start_harness(
        "act-5a",
        "s5a",
        false,
        false,
        true,
        None,
        Some(Duration::from_millis(50)),
        false,
    );
    let mut unlocked = Unlocked::new((), TestKey);
    let _ = h.seam.wait_armed("patience").await;
    assert!(h.seam.fire_label("patience"));
    let _ = h.seam.wait_armed("promise").await;
    let p_seq = h.want_rx.current();
    let snap = h.ledger.snapshot();
    assert!(h.ledger.license(&snap));

    // Even when an earlier save publishes failed_through >= p_seq, rename_started_through wins.
    h.saved_tx.send(Saved {
        through: 0,
        maybe_through: 0,
        failed_through: p_seq,
    });
    let ans = h
        .answer_rx
        .wait_for(&mut unlocked, |a| matches!(a, ActionAnswer::Pending { .. }))
        .await
        .expect("pending with line");
    assert_eq!(
        ans,
        ActionAnswer::Pending {
            action_id: h.id.clone(),
            line: Some(UNSAVED_AFTER_TOUCH_LINE.to_string()),
        }
    );
    match h.ledger.query(Query::Entry(h.id.clone())) {
        Answer::Entry(Some(entry)) => {
            assert!(!entry.promised);
            assert!(!entry.refused);
        }
        _ => panic!("expected unpromised entry"),
    }

    // Subsequent Touched still receives Go (stop_at_touch was not set).
    h.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Touched {
                facts: make_facts("s5a", "/music/s5a.flac"),
                kind: TouchKind::Answer,
                step: Step::new(1),
            },
        })
        .expect("touch");
    let input = h
        .worker_input_rx
        .wait_for(&mut unlocked, |i| i.verdict.is_some())
        .await
        .expect("verdict");
    assert_eq!(
        input.verdict,
        Some(Verdict {
            step: Step::new(1),
            go: VerdictGo::Go,
        })
    );
    h.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Done {
                outcome: Outcome {
                    state: OutcomeState::Applied,
                    ..Outcome::default()
                },
                finish: Finish::Complete {
                    state: EntryState::Applied,
                    detail: None,
                    quarantine_path: None,
                },
                at_ms: None,
            },
        })
        .expect("done");
    h.inbox_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        })
        .expect("ended");
    h.handle.wait(&mut unlocked).await.expect("driver done");
    h.drivers.shutdown();

    // Branch B: promise timeout after touch publishes Pending with line and Unpromise.
    let h2 = start_harness(
        "act-5b",
        "s5b",
        false,
        false,
        true,
        None,
        Some(Duration::from_millis(50)),
        false,
    );
    let _ = h2.seam.wait_armed("patience").await;
    h2.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Touched {
                facts: make_facts("s5b", "/music/s5b.flac"),
                kind: TouchKind::Answer,
                step: Step::new(1),
            },
        })
        .expect("touch");
    let _ = h2
        .worker_input_rx
        .wait_for(&mut unlocked, |i| {
            matches!(
                i.verdict,
                Some(Verdict {
                    go: VerdictGo::Go,
                    ..
                })
            )
        })
        .await
        .expect("go");
    assert!(h2.seam.fire_label("patience"));
    let _ = h2.seam.wait_armed("promise").await;
    assert!(h2.seam.fire_label("promise"));

    let ans2 = h2
        .answer_rx
        .wait_for(&mut unlocked, |a| matches!(a, ActionAnswer::Pending { .. }))
        .await
        .expect("pending after touch");
    assert_eq!(
        ans2,
        ActionAnswer::Pending {
            action_id: h2.id.clone(),
            line: Some(UNSAVED_AFTER_TOUCH_LINE.to_string()),
        }
    );
    h2.inbox_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        })
        .expect("ended");
    h2.handle.wait(&mut unlocked).await.expect("driver done");
    h2.drivers.shutdown();
}

#[tokio::test]
async fn pathless_save_link_acknowledges_immediately_and_ack_wait_handles_drop() {
    let h = start_harness("act-6", "s6", false, false, true, None, None, true);
    let mut unlocked = Unlocked::new((), TestKey);

    h.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Touched {
                facts: make_facts("s6", "/music/s6.flac"),
                kind: TouchKind::File,
                step: Step::new(1),
            },
        })
        .expect("touch");
    let input = h
        .worker_input_rx
        .wait_for(&mut unlocked, |i| i.verdict.is_some())
        .await
        .expect("go");
    assert_eq!(
        input.verdict,
        Some(Verdict {
            step: Step::new(1),
            go: VerdictGo::Go,
        })
    );

    let (ev, ack_wait) = ActionEvent::with_ack(RecordEdit::Quarantined("/trash/s6.flac".to_string()));
    h.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ev,
        })
        .expect("record");
    assert_eq!(ack_wait.wait().await, AckAnswer::Saved);

    h.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Done {
                outcome: Outcome {
                    state: OutcomeState::Applied,
                    ..Outcome::default()
                },
                finish: Finish::Complete {
                    state: EntryState::Applied,
                    detail: None,
                    quarantine_path: None,
                },
                at_ms: None,
            },
        })
        .expect("done");
    h.inbox_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        })
        .expect("ended");
    h.handle.wait(&mut unlocked).await.expect("driver done");
    h.drivers.shutdown();

    // Dropped AckSend (for instance, mailbox closed) returns NotSaved immediately.
    let (dropped_ev, dead_wait) =
        ActionEvent::with_ack(RecordEdit::Quarantined("/trash/lost.flac".to_string()));
    drop(dropped_ev);
    assert_eq!(dead_wait.wait().await, AckAnswer::NotSaved);
}

#[tokio::test]
async fn final_answer_waits_for_worker_ended_and_freed_and_rerun_flow() {
    let mut h = start_harness(
        "act-7",
        "s7",
        true,
        true,
        true,
        Some("/music/old.flac"),
        None,
        true,
    );
    let mut unlocked = Unlocked::new((), TestKey);

    // Adopted driver with promised entry and guard sets WorkerInput.rerun = true.
    let initial = h
        .worker_input_rx
        .wait_for(&mut unlocked, |i| i.rerun)
        .await
        .expect("rerun flag");
    assert!(initial.rerun);

    // Worker 1 finishes with Rerun, then WorkerEnded -> driver asks desk with worker 2's share.
    h.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Done {
                outcome: Outcome::default(),
                finish: Finish::Rerun,
                at_ms: None,
            },
        })
        .expect("rerun done");
    h.inbox_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        })
        .expect("worker 1 ended");

    let asked = h.rerun_rx.recv(&mut unlocked).await.expect("rerun asked");
    assert_eq!(asked.id, h.id);
    assert_eq!(asked.worker, WorkerId::new(2));
    let worker2_share = asked.share;
    let worker2_input = asked.input;
    assert!(!worker2_input.current().rerun);
    asked
        .reply
        .send(RerunReply::Go {
            worker: WorkerId::new(2),
        })
        .expect("send Go");

    // Worker 2 touches moved path /music/new.flac -> extend swaps old.flac for new.flac.
    h.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::new(2),
            event: ActionEvent::Touched {
                facts: make_facts("s7", "/music/new.flac"),
                kind: TouchKind::File,
                step: Step::new(1),
            },
        })
        .expect("worker 2 touch");
    let v2 = worker2_input
        .wait_for(&mut unlocked, |i| i.verdict.is_some())
        .await
        .expect("worker 2 go");
    assert_eq!(
        v2.verdict,
        Some(Verdict {
            step: Step::new(1),
            go: VerdictGo::Go,
        })
    );
    assert!(
        !h.ledger
            .busy_contains(&BusyKey::Path("/music/old.flac".to_string()))
    );
    assert!(
        h.ledger
            .busy_contains(&BusyKey::Path("/music/new.flac".to_string()))
    );

    // Worker 2 sends Done, then WorkerEnded while worker2_share is still alive.
    h.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::new(2),
            event: ActionEvent::Done {
                outcome: Outcome {
                    state: OutcomeState::Applied,
                    ..Outcome::default()
                },
                finish: Finish::Complete {
                    state: EntryState::Applied,
                    detail: Some("replaced".to_string()),
                    quarantine_path: None,
                },
                at_ms: None,
            },
        })
        .expect("worker 2 done");
    h.inbox_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::new(2),
            panicked: false,
        })
        .expect("worker 2 ended");

    // While worker2_share is still held, the final answer must NOT be published yet.
    assert!(!h.answer_rx.current().is_final());

    // Dropping worker2_share frees the keys and releases the final answer.
    drop(worker2_share);
    let final_ans = h
        .answer_rx
        .wait_for(&mut unlocked, ActionAnswer::is_final)
        .await
        .expect("final");
    assert_eq!(
        final_ans,
        ActionAnswer::Done(Outcome {
            state: OutcomeState::Applied,
            ..Outcome::default()
        })
    );
    assert_eq!(h.ledger.busy_count(), 0);
    h.handle.wait(&mut unlocked).await.expect("driver done");
    h.drivers.shutdown();

    // Lost re-run reply (OnceSend dropped unsent) closes the row, keeps entry Pending, and
    // publishes Errored(ACTION_STOPPED_LINE) only after freed.
    let mut h2 = start_harness("act-7b", "s7b", true, true, true, None, None, true);
    h2.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Done {
                outcome: Outcome::default(),
                finish: Finish::Rerun,
                at_ms: None,
            },
        })
        .expect("rerun");
    h2.inbox_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        })
        .expect("ended");
    let asked2 = h2.rerun_rx.recv(&mut unlocked).await.expect("asked");
    drop(asked2);
    let err_ans = h2
        .answer_rx
        .wait_for(&mut unlocked, ActionAnswer::is_final)
        .await
        .expect("errored");
    assert_eq!(err_ans, ActionAnswer::Errored(ACTION_STOPPED_LINE.to_string()));
    assert_eq!(h2.ledger.busy_count(), 0);
    assert_eq!(h2.ledger.open_count(), 0);
    match h2.ledger.query(Query::Entry(h2.id.clone())) {
        Answer::Entry(Some(entry)) => assert_eq!(entry.state, EntryState::Pending),
        _ => panic!("entry must remain Pending after lost reply"),
    }
    h2.handle.wait(&mut unlocked).await.expect("driver done");
    h2.drivers.shutdown();
}

#[tokio::test]
async fn anomalies_reported_without_logging_and_no_guard_refuses_rerun() {
    let mut unlocked = Unlocked::new((), TestKey);

    // 1. Adopted driver with guard: None keeps rerun = false and completes Skipped on Rerun.
    let mut h = start_harness("act-8a", "s8a", true, true, false, None, None, true);
    assert!(!h.worker_input_rx.current().rerun);
    h.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Done {
                outcome: Outcome::default(),
                finish: Finish::Rerun,
                at_ms: None,
            },
        })
        .expect("rerun");
    h.inbox_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        })
        .expect("ended");
    let ans = h
        .answer_rx
        .wait_for(&mut unlocked, ActionAnswer::is_final)
        .await
        .expect("final");
    assert_eq!(
        ans,
        ActionAnswer::Done(Outcome {
            state: OutcomeState::Skipped,
            detail: Some(BUSY_LINE.to_string()),
            ..Outcome::default()
        })
    );
    assert_eq!(
        h.anomaly_rx.recv(&mut unlocked).await.expect("anomaly"),
        Anomaly::RerunWithoutGuard
    );
    assert!(!matches!(h.rerun_rx.try_recv(), Some(Ok(_))));
    h.handle.wait(&mut unlocked).await.expect("driver done");
    h.drivers.shutdown();

    // 2. Non-adopted driver receiving Rerun + stale worker event emits both anomalies.
    let mut h2 = start_harness("act-8b", "s8b", false, false, true, None, None, true);
    h2.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::new(9),
            event: ActionEvent::Failed("stale".to_string()),
        })
        .expect("stale");
    h2.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Done {
                outcome: Outcome::default(),
                finish: Finish::Rerun,
                at_ms: None,
            },
        })
        .expect("disallowed rerun");
    h2.inbox_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        })
        .expect("ended");

    let a1 = h2.anomaly_rx.recv(&mut unlocked).await.expect("a1");
    let a2 = h2.anomaly_rx.recv(&mut unlocked).await.expect("a2");
    assert_eq!(
        a1,
        Anomaly::StaleEvent {
            worker: WorkerId::new(9),
            current: WorkerId::FIRST,
        }
    );
    assert_eq!(
        a2,
        Anomaly::RerunNotAllowed {
            worker: WorkerId::FIRST,
        }
    );
    h2.handle.wait(&mut unlocked).await.expect("driver done");
    h2.drivers.shutdown();
}

#[tokio::test]
async fn joined_press_asks_for_promise_and_triggers_adopted_rerun() {
    let h = start_harness("act-9", "s9", true, false, true, None, None, true);
    let mut unlocked = Unlocked::new((), TestKey);

    // Unpromised adopted entry starts with rerun = false.
    assert!(!h.worker_input_rx.current().rerun);

    // A joiner bumps joined and promise -> rerun flips true and Pending is published via pathless save.
    h.asks_tx.send_modify(|asks| {
        asks.joined += 1;
        asks.promise += 1;
    });
    let input = h
        .worker_input_rx
        .wait_for(&mut unlocked, |i| i.rerun)
        .await
        .expect("rerun set");
    assert!(input.rerun);
    let ans = h
        .answer_rx
        .wait_for(&mut unlocked, |a| matches!(a, ActionAnswer::Pending { .. }))
        .await
        .expect("pending");
    assert_eq!(
        ans,
        ActionAnswer::Pending {
            action_id: h.id.clone(),
            line: None,
        }
    );

    h.inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Done {
                outcome: Outcome {
                    state: OutcomeState::Applied,
                    ..Outcome::default()
                },
                finish: Finish::Complete {
                    state: EntryState::Applied,
                    detail: None,
                    quarantine_path: None,
                },
                at_ms: None,
            },
        })
        .expect("done");
    h.inbox_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        })
        .expect("ended");
    h.handle.wait(&mut unlocked).await.expect("driver done");
    h.drivers.shutdown();
}

#[tokio::test]
async fn two_drivers_on_one_thread_never_delay_each_other() {
    let seam = TimerSeam::new();
    let drivers = DriverThread::<DriverKey>::start_with_timer(seam.clone()).expect("drivers");
    let ledger = LedgerHandle::new();
    let mut unlocked = Unlocked::new((), TestKey);

    let (saved_tx, saved_rx) = root_channel(Saved::default());
    let (want_tx, want_rx) = want_channel();

    // Driver A: starts with Touched { File } whose save is held.
    let id_a = ActionKey::new("act-a".to_string());
    let key_a = OpenKey {
        action: ActionKind::Delete,
        navidrome_id: "sa".to_string(),
        picked_id: None,
        anyway: None,
        only_source: None,
    };
    let (ans_a_tx, ans_a_rx) = root_channel(ActionAnswer::Deciding);
    let asks_a = Arc::new(RootSend::new(Asks::default()));
    ledger.open(
        key_a.clone(),
        make_entry("act-a", "sa", false),
        OpenRow {
            id: id_a.clone(),
            answer: ans_a_rx.clone(),
            asks: Arc::clone(&asks_a),
        },
    );
    let (inbox_a_tx, inbox_a) = root_mailbox();
    let (to_worker_a, _w_a) = root_channel(WorkerInput::default());
    let (to_exec_a, _exec_a) = root_mailbox();
    let (rep_a, _rep_a) = root_mailbox();
    let guard_a = ledger.take(&[BusyKey::Song("sa".to_string())]).expect("ga");
    let freed_a = guard_a.freed();
    let handle_a = Driver::start(
        &drivers,
        DriverParts {
            id: id_a.clone(),
            open_key: key_a,
            inbox: inbox_a,
            answer: Arc::new(ans_a_tx),
            asks: asks_a.subscribe(),
            to_worker: to_worker_a,
            to_executor: to_exec_a,
            report: rep_a,
            ledger: ledger.clone(),
            saved: saved_rx.clone(),
            save: SaveLink::Flusher(want_tx.clone()),
            guard: Some(guard_a),
            freed: Some(freed_a),
            adopted: false,
            times: Times {
                patience: Some(Duration::from_millis(50)),
                promise_save: Duration::from_millis(5_000),
                ack: Duration::from_millis(60_000),
            },
        },
    );

    // Driver B on the same thread.
    let id_b = ActionKey::new("act-b".to_string());
    let key_b = OpenKey {
        action: ActionKind::Delete,
        navidrome_id: "sb".to_string(),
        picked_id: None,
        anyway: None,
        only_source: None,
    };
    let (ans_b_tx, ans_b_rx) = root_channel(ActionAnswer::Deciding);
    let asks_b = Arc::new(RootSend::new(Asks::default()));
    ledger.open(
        key_b.clone(),
        make_entry("act-b", "sb", false),
        OpenRow {
            id: id_b.clone(),
            answer: ans_b_rx.clone(),
            asks: Arc::clone(&asks_b),
        },
    );
    let (inbox_b_tx, inbox_b) = root_mailbox();
    let (to_worker_b, _w_b) = root_channel(WorkerInput::default());
    let (to_exec_b, _exec_b) = root_mailbox();
    let (rep_b, _rep_b) = root_mailbox();
    let guard_b = ledger.take(&[BusyKey::Song("sb".to_string())]).expect("gb");
    let freed_b = guard_b.freed();
    let handle_b = Driver::start(
        &drivers,
        DriverParts {
            id: id_b.clone(),
            open_key: key_b,
            inbox: inbox_b,
            answer: Arc::new(ans_b_tx),
            asks: asks_b.subscribe(),
            to_worker: to_worker_b,
            to_executor: to_exec_b,
            report: rep_b,
            ledger: ledger.clone(),
            saved: saved_rx,
            save: SaveLink::Flusher(want_tx),
            guard: Some(guard_b),
            freed: Some(freed_b),
            adopted: false,
            times: Times {
                patience: Some(Duration::from_millis(60)),
                promise_save: Duration::from_millis(5_000),
                ack: Duration::from_millis(60_000),
            },
        },
    );

    // Hold A at Touched { File }.
    inbox_a_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Touched {
                facts: make_facts("sa", "/music/sa.flac"),
                kind: TouchKind::File,
                step: Step::new(1),
            },
        })
        .expect("touch a");
    let _ = seam.wait_armed("ack").await;

    // Wait for B's 60 ms patience, fire it, and confirm its save while A's worker stays stalled.
    loop {
        if seam
            .armed()
            .iter()
            .any(|t| t.label == "patience" && t.duration == Duration::from_millis(60))
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(seam.fire_all_with_duration(Duration::from_millis(60)), 1);
    let _ = seam.wait_armed("promise").await;
    let seq_b = want_rx.current();
    saved_tx.send(Saved {
        through: seq_b,
        maybe_through: 0,
        failed_through: 0,
    });
    let ans_b = ans_b_rx
        .wait_for(&mut unlocked, |a| matches!(a, ActionAnswer::Pending { .. }))
        .await
        .expect("b pending");
    assert_eq!(
        ans_b,
        ActionAnswer::Pending {
            action_id: id_b,
            line: None,
        }
    );

    // Now fire A's 50 ms patience and confirm its save too.
    assert_eq!(seam.fire_all_with_duration(Duration::from_millis(50)), 1);
    let _ = seam.wait_armed("promise").await;
    let seq_a = want_rx.current();
    saved_tx.send(Saved {
        through: seq_a,
        maybe_through: 0,
        failed_through: 0,
    });
    let ans_a = ans_a_rx
        .wait_for(&mut unlocked, |a| matches!(a, ActionAnswer::Pending { .. }))
        .await
        .expect("a pending");
    assert_eq!(
        ans_a,
        ActionAnswer::Pending {
            action_id: id_a,
            line: None,
        }
    );

    inbox_a_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        })
        .expect("end a");
    inbox_b_tx
        .send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        })
        .expect("end b");
    handle_a.wait(&mut unlocked).await.expect("a done");
    handle_b.wait(&mut unlocked).await.expect("b done");
    drivers.shutdown();
}
