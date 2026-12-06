#![allow(clippy::disallowed_methods)]

use std::collections::BTreeSet;
use std::sync::Arc;

use octo_action_driver::{
    ActionAnswer, ActionKey, ActionKind, Answer, Asks, BusyKey, DeniedPeer, DriverKey, Edit, EntryPatch,
    EntryState, EntryTarget, Facts, LedgerEntry, LedgerHandle, MAX_ENTRIES, OpenKey, OpenResult, OpenRow,
    PICK_SUFFIX, PathMove, Query, QueuedDownload, RefuseOutcome, Resolution, Root,
};
use octo_gate_ticket::{DriverThread, RootSend, Unlocked, root_channel};

struct TestKey;

fn sample_open_key(action: ActionKind, song_id: &str) -> OpenKey {
    OpenKey {
        action,
        navidrome_id: song_id.to_string(),
        picked_id: None,
        anyway: None,
        only_source: None,
    }
}

fn sample_open_row(id: &str) -> OpenRow {
    let (_answer_tx, answer_rx) = root_channel(ActionAnswer::Deciding);
    let asks = Arc::new(RootSend::new(Asks::default()));
    OpenRow {
        id: ActionKey::new(id.to_string()),
        answer: answer_rx,
        asks,
    }
}

fn sample_entry(id: &str, key: &str, action: ActionKind, song_id: &str) -> LedgerEntry {
    LedgerEntry {
        id: ActionKey::new(id.to_string()),
        key: key.to_string(),
        action,
        navidrome_id: song_id.to_string(),
        username: "alice".to_string(),
        asker: "alice".to_string(),
        title: "Track".to_string(),
        artist: "Artist".to_string(),
        album: "Album".to_string(),
        match_key: "artist|track".to_string(),
        state: EntryState::Pending,
        at_ms: 1_000,
        ..LedgerEntry::default()
    }
}

#[test]
fn open_dedupes_on_open_key_and_close_row_matches_id() {
    let ledger = LedgerHandle::new();
    let key = sample_open_key(ActionKind::Delete, "song-1");

    let row1 = sample_open_row("act-1");
    let opened = ledger.open(
        key.clone(),
        sample_entry("act-1", "act-1", ActionKind::Delete, "song-1"),
        row1,
    );
    assert!(matches!(opened, OpenResult::Opened { seq: 1 }));
    assert_eq!(ledger.open_count(), 1);

    // Second open on the same OpenKey joins the first row without bumping seq.
    let row2 = sample_open_row("act-2");
    let joined = ledger.open(
        key.clone(),
        sample_entry("act-2", "act-2", ActionKind::Delete, "song-1"),
        row2,
    );
    match joined {
        OpenResult::Joined(row) => assert_eq!(row.id.as_str(), "act-1"),
        OpenResult::Opened { .. } => panic!("expected Joined"),
    }
    assert_eq!(ledger.seq(), 1);

    // CloseRow with a different id leaves the row untouched.
    let mismatch = ledger.apply(Edit::CloseRow {
        key: key.clone(),
        id: ActionKey::new("act-other".to_string()),
    });
    assert_eq!(mismatch.changed, 0);
    assert_eq!(ledger.open_count(), 1);

    // CloseRow with matching id closes it, allowing a fresh open under act-3.
    let closed = ledger.apply(Edit::CloseRow {
        key: key.clone(),
        id: ActionKey::new("act-1".to_string()),
    });
    assert_eq!(closed.changed, 1);
    assert_eq!(ledger.open_count(), 0);

    let opened3 = ledger.open(
        key.clone(),
        sample_entry("act-3", "act-3", ActionKind::Delete, "song-1"),
        sample_open_row("act-3"),
    );
    assert!(matches!(opened3, OpenResult::Opened { .. }));

    // A stale CloseRow for act-1 leaves act-3's open row in place.
    let stale_close = ledger.apply(Edit::CloseRow {
        key: key.clone(),
        id: ActionKey::new("act-1".to_string()),
    });
    assert_eq!(stale_close.changed, 0);
    match ledger.query(Query::Open { key }) {
        Answer::Open(Some(row)) => assert_eq!(row.id.as_str(), "act-3"),
        _ => panic!("expected act-3 row to remain open"),
    }
}

#[test]
fn every_edit_variant_and_query_variant_works_and_missing_id_is_noop() {
    let ledger = LedgerHandle::new();
    let open_key = sample_open_key(ActionKind::Delete, "s1");
    let id = ActionKey::new("act-1".to_string());

    // Edit::Open
    let r = ledger.apply(Edit::Open {
        key: open_key.clone(),
        entry: sample_entry("act-1", "act-1", ActionKind::Delete, "s1"),
        row: sample_open_row("act-1"),
    });
    assert_eq!(r.changed, 1);

    // Missing id is a validated no-op that returns the current seq.
    let seq_before = ledger.seq();
    let noop = ledger.apply(Edit::Promise {
        id: ActionKey::new("act-missing".to_string()),
    });
    assert_eq!(noop.changed, 0);
    assert_eq!(noop.seq, seq_before);

    // Edit::Update
    let r = ledger.apply(Edit::Update {
        id: id.clone(),
        patch: EntryPatch {
            waiting_for_folder: Some(Some(Root::Music)),
            queued: Some(QueuedDownload {
                provider: "soulseek".to_string(),
                id: "dl-1".to_string(),
            }),
            ..EntryPatch::default()
        },
    });
    assert_eq!(r.changed, 1);

    // Edit::Rekey
    let fp_key = "Delete|s1|100:200".to_string();
    let r = ledger.apply(Edit::Rekey {
        id: id.clone(),
        facts: Facts {
            key: fp_key.clone(),
            source_path: Some("/music/old/song.flac".to_string()),
            title: "Track".to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            match_key: "artist|track".to_string(),
            resolution: Some(Resolution::NativeApi),
        },
        state: None,
        detail: None,
        at_ms: Some(2_000),
        close_row: None,
    });
    assert_eq!(r.changed, 1);

    // Query::Pending sees act-1.
    match ledger.query(Query::Pending) {
        Answer::Entries(list) => assert_eq!(list.len(), 1),
        _ => panic!("expected Entries"),
    }

    // Edit::Promise, Edit::Unpromise, Edit::Complete
    assert_eq!(ledger.apply(Edit::Promise { id: id.clone() }).changed, 1);
    assert_eq!(ledger.apply(Edit::Unpromise { id: id.clone() }).changed, 1);
    let r = ledger.apply(Edit::Complete {
        target: EntryTarget::Id(id.clone()),
        state: EntryState::Applied,
        detail: Some("done".to_string()),
        quarantine_path: Some("/music/trash/song.flac".to_string()),
        history_kept: Some(true),
        revealed_path: Some("/music/old/new.flac".to_string()),
        at_ms: Some(3_000),
        close_row: Some(open_key.clone()),
    });
    assert_eq!(r.changed, 1);
    assert_eq!(ledger.open_count(), 0);

    // Query::AlreadyApplied and Query::NeverRequested
    assert!(matches!(
        ledger.query(Query::AlreadyApplied { key: fp_key.clone() }),
        Answer::Bool(true)
    ));
    assert!(matches!(
        ledger.query(Query::NeverRequested {
            match_key: "artist|track".to_string()
        }),
        Answer::Bool(true)
    ));

    // Edit::MovePaths chains a -> b -> c and respects boundary (/music/old vs /music/older).
    let moved = ledger.apply(Edit::MovePaths {
        moves: vec![
            PathMove {
                from: "/music/old".to_string(),
                to: "/music/mid".to_string(),
            },
            PathMove {
                from: "/music/mid".to_string(),
                to: "/music/new".to_string(),
            },
        ],
    });
    assert_eq!(moved.changed, 2);
    match ledger.query(Query::Entry(id.clone())) {
        Answer::Entry(Some(entry)) => {
            assert_eq!(entry.source_path.as_deref(), Some("/music/new/song.flac"));
            assert_eq!(entry.revealed_path.as_deref(), Some("/music/new/new.flac"));
            assert_eq!(entry.waiting_for_folder, None);
        }
        _ => panic!("expected entry"),
    }

    // Edit::SetDenied
    let denied = DeniedPeer {
        username: "peer".to_string(),
        filename: "bad.flac".to_string(),
        scope: Some("s1".to_string()),
    };
    assert_eq!(
        ledger
            .apply(Edit::SetDenied {
                target: EntryTarget::Key(fp_key.clone()),
                denied: denied.clone(),
            })
            .changed,
        1
    );

    // Edit::AllowDownloads lifts blocks_downloads for the song.
    assert_eq!(
        ledger.apply(Edit::AllowDownloads { key: fp_key.clone() }).changed,
        1
    );
    assert!(matches!(
        ledger.query(Query::NeverRequested {
            match_key: "artist|track".to_string()
        }),
        Answer::Bool(false)
    ));

    // Edit::Record + Edit::AllowSong + Edit::Lift + Query::WrongVersionAsked + Query::Recent
    let mut del2 = sample_entry("act-d2", "Delete|s2|1:1", ActionKind::Delete, "s2");
    del2.state = EntryState::Applied;
    del2.match_key = "artist|other".to_string();
    assert_eq!(ledger.apply(Edit::Record { entry: del2 }).changed, 1);
    assert_eq!(
        ledger
            .apply(Edit::AllowSong {
                match_key: "artist|other".to_string(),
            })
            .changed,
        1
    );

    let mut del3 = sample_entry("act-d3", "Delete|s3|1:1", ActionKind::Delete, "s3");
    del3.state = EntryState::Applied;
    del3.match_key = "artist|third".to_string();
    assert_eq!(ledger.apply(Edit::Record { entry: del3 }).changed, 1);
    assert_eq!(
        ledger
            .apply(Edit::Lift {
                match_key: "artist|third".to_string(),
            })
            .changed,
        1
    );

    // WrongVersionAsked ignores non-Applied :pick entries.
    let mut wv = sample_entry("act-wv", "WrongVersion|s4|1:1", ActionKind::WrongVersion, "s4");
    wv.state = EntryState::Skipped;
    wv.detail = Some("Pick one".to_string());
    wv.at_ms = 5_000;
    ledger.apply(Edit::Record { entry: wv });

    let mut pick_failed = sample_entry(
        "act-pick",
        &format!("WrongVersion|s4|1:1{PICK_SUFFIX}"),
        ActionKind::WrongVersion,
        "s4",
    );
    pick_failed.state = EntryState::Failed;
    pick_failed.at_ms = 6_000;
    ledger.apply(Edit::Record { entry: pick_failed });

    assert!(matches!(
        ledger.query(Query::WrongVersionAsked {
            navidrome_id: "s4".to_string(),
            asked: "Pick one".to_string(),
        }),
        Answer::Bool(true)
    ));

    // Edit::Refuse blocks subsequent Edit::Promise on the same entry; Edit::Forget removes it.
    let id_ref = ActionKey::new("act-ref".to_string());
    ledger.apply(Edit::Record {
        entry: sample_entry("act-ref", "act-ref", ActionKind::Delete, "s5"),
    });
    assert_eq!(ledger.apply(Edit::Refuse { id: id_ref.clone() }).changed, 1);
    assert_eq!(ledger.apply(Edit::Promise { id: id_ref.clone() }).changed, 0);
    assert_eq!(
        ledger
            .apply(Edit::Forget {
                id: id_ref.clone(),
                close_row: None,
            })
            .changed,
        1
    );
    assert!(matches!(ledger.query(Query::Entry(id_ref)), Answer::Entry(None)));

    match ledger.query(Query::Recent { limit: 2 }) {
        Answer::Entries(list) => assert_eq!(list.len(), 2),
        _ => panic!("expected Entries"),
    }
}

#[test]
fn trim_spares_pending_entries_and_just_written_record() {
    let ledger = LedgerHandle::new();
    let total_pending = MAX_ENTRIES + 5;
    let mut loaded = Vec::with_capacity(total_pending);
    for idx in 0..total_pending {
        loaded.push(sample_entry(
            &format!("act-p-{idx}"),
            &format!("act-p-{idx}"),
            ActionKind::Delete,
            &format!("song-{idx}"),
        ));
    }
    ledger.load_entries(loaded);
    assert_eq!(ledger.snapshot().entries.len(), total_pending);

    // Recording a new Applied Delete spares both all Pending entries and the new record itself.
    let mut fresh = sample_entry("act-fresh", "Delete|fresh|9:9", ActionKind::Delete, "fresh");
    fresh.state = EntryState::Applied;
    fresh.match_key = "artist|fresh".to_string();
    ledger.apply(Edit::Record { entry: fresh });
    assert_eq!(ledger.snapshot().entries.len(), total_pending + 1);
    assert!(matches!(
        ledger.query(Query::NeverRequested {
            match_key: "artist|fresh".to_string(),
        }),
        Answer::Bool(true)
    ));

    // Once 10 Pending entries complete, the next Record trims oldest finished entries down toward MAX_ENTRIES.
    for idx in 0..10 {
        ledger.apply(Edit::Complete {
            target: EntryTarget::Id(ActionKey::new(format!("act-p-{idx}"))),
            state: EntryState::Applied,
            detail: None,
            quarantine_path: None,
            history_kept: None,
            revealed_path: None,
            at_ms: None,
            close_row: None,
        });
    }
    let mut another = sample_entry("act-another", "Delete|another|1:2", ActionKind::Delete, "another");
    another.state = EntryState::Applied;
    another.match_key = "artist|another".to_string();
    ledger.apply(Edit::Record { entry: another });
    let snap = ledger.snapshot();
    assert_eq!(snap.entries.len(), MAX_ENTRIES);
    assert!(matches!(
        ledger.query(Query::NeverRequested {
            match_key: "artist|another".to_string(),
        }),
        Answer::Bool(true)
    ));
}

#[tokio::test]
async fn busy_guard_take_extend_share_and_freed_order() {
    let ledger = LedgerHandle::new();
    let song_x = BusyKey::Song("song-x".to_string());
    let path_p = BusyKey::Path("/music/p.flac".to_string());
    let path_q = BusyKey::Path("/music/q.flac".to_string());
    let path_r = BusyKey::Path("/music/r.flac".to_string());

    let mut guard1 = ledger
        .take(&[song_x.clone(), path_p.clone()])
        .expect("initial take succeeds");
    assert_eq!(ledger.busy_count(), 2);

    // Partial overlap fails atomically and inserts nothing.
    assert!(ledger.take(&[path_r.clone(), song_x.clone()]).is_none());
    assert!(!ledger.busy_contains(&path_r));

    // Another guard takes path_r.
    let guard2 = ledger
        .take(std::slice::from_ref(&path_r))
        .expect("path_r is free");

    // Extending with already-held path_p takes 0 new keys and succeeds.
    assert!(guard1.extend(std::slice::from_ref(&path_p)));
    assert_eq!(
        ledger.busy_snapshot(),
        BTreeSet::from([song_x.clone(), path_p.clone(), path_r.clone()])
    );

    // Extending with occupied path_r fails atomically without dropping path_p.
    assert!(!guard1.extend(std::slice::from_ref(&path_r)));
    assert!(ledger.busy_contains(&path_p));

    // Extending with free path_q swaps path_p -> path_q in one hold, keeping song_x.
    assert!(guard1.extend(std::slice::from_ref(&path_q)));
    assert!(!ledger.busy_contains(&path_p));
    assert!(ledger.busy_contains(&path_q));
    assert!(ledger.busy_contains(&song_x));

    // Sharing keeps keys busy until the final share drops, and keys are removed before freed fires.
    let share = guard1.share();
    let freed = guard1.freed();
    assert!(!freed.current());
    drop(guard1);
    assert!(!freed.current());
    assert!(ledger.busy_contains(&song_x));

    let drivers = DriverThread::<DriverKey>::start().expect("drivers thread");
    let ledger_for_check = ledger.clone();
    drop(share);
    let mut unlocked = Unlocked::new((), TestKey);
    let seen = freed
        .wait_for(&mut unlocked, |done| *done)
        .await
        .expect("freed signal");
    assert!(seen);
    assert!(!ledger_for_check.busy_contains(&song_x));
    assert!(!ledger_for_check.busy_contains(&path_q));
    assert!(ledger_for_check.busy_contains(&path_r));
    drop(guard2);
    assert_eq!(ledger_for_check.busy_count(), 0);
    drivers.shutdown();
}

#[test]
fn rename_license_tombstones_and_refuse_unless_renaming() {
    let ledger = LedgerHandle::new();
    let id1 = ActionKey::new("act-1".to_string());
    ledger.apply(Edit::Record {
        entry: sample_entry("act-1", "act-1", ActionKind::Delete, "s1"),
    });
    let p1 = ledger.apply(Edit::Promise { id: id1.clone() }).seq;
    let stale_snap = ledger.snapshot();

    // Refuse before any rename started: sets refused, adds tombstone, rejects stale snapshot.
    let refused_seq = match ledger.refuse_unless_renaming(&id1, p1) {
        RefuseOutcome::Refused { seq } => seq,
        RefuseOutcome::MayBeSaved => panic!("expected Refused"),
    };
    assert_eq!(ledger.tombstone_count(), 1);
    assert!(!ledger.license(&stale_snap));

    // Even after Edit::Forget removes the entry, the tombstone still refuses the stale snapshot.
    ledger.apply(Edit::Forget {
        id: id1.clone(),
        close_row: None,
    });
    assert!(!ledger.license(&stale_snap));

    // A fresh snapshot without the refused promise is licensed, and saved_through drops the tombstone.
    let clean_snap = ledger.snapshot();
    assert!(ledger.license(&clean_snap));
    ledger.saved_through(refused_seq);
    assert_eq!(ledger.tombstone_count(), 0);

    // When a snapshot holding a promise is already licensed, rename_started_through prevents refusal.
    let id2 = ActionKey::new("act-2".to_string());
    ledger.apply(Edit::Record {
        entry: sample_entry("act-2", "act-2", ActionKind::Delete, "s2"),
    });
    let p2 = ledger.apply(Edit::Promise { id: id2.clone() }).seq;
    let snap_with_p2 = ledger.snapshot();
    assert!(ledger.license(&snap_with_p2));
    assert!(ledger.rename_started_through() >= p2);
    assert_eq!(ledger.refuse_unless_renaming(&id2, p2), RefuseOutcome::MayBeSaved);
}

#[test]
fn adopt_entry_migrates_legacy_entry_without_id() {
    let ledger = LedgerHandle::new();
    let legacy = sample_entry("", "Delete|s-old|1:2", ActionKind::Delete, "s-old");
    ledger.load_entries(vec![legacy]);

    let minted = ActionKey::new("act-adopted".to_string());
    let open_key = sample_open_key(ActionKind::Delete, "s-old");
    assert!(ledger.adopt_entry(
        EntryTarget::Key("Delete|s-old|1:2".to_string()),
        minted.clone(),
        open_key.clone(),
        sample_open_row("act-adopted"),
    ));

    match ledger.query(Query::Entry(minted.clone())) {
        Answer::Entry(Some(entry)) => {
            assert_eq!(entry.id, minted);
            assert_eq!(entry.key, "Delete|s-old|1:2");
        }
        _ => panic!("expected adopted entry by minted id"),
    }
    assert_eq!(ledger.open_count(), 1);

    ledger.apply(Edit::Complete {
        target: EntryTarget::Id(minted),
        state: EntryState::Applied,
        detail: None,
        quarantine_path: None,
        history_kept: None,
        revealed_path: None,
        at_ms: None,
        close_row: Some(open_key),
    });
    assert!(matches!(
        ledger.query(Query::AlreadyApplied {
            key: "Delete|s-old|1:2".to_string(),
        }),
        Answer::Bool(true)
    ));
}

#[test]
fn refused_waiting_for_folder_without_promise_is_rejected_by_license() {
    let ledger = LedgerHandle::new();
    let id = ActionKey::new("act-parked-none".to_string());
    ledger.apply(Edit::Record {
        entry: sample_entry("act-parked-none", "act-parked-none", ActionKind::Delete, "s-park"),
    });
    let seq = ledger
        .apply(Edit::Update {
            id: id.clone(),
            patch: EntryPatch {
                waiting_for_folder: Some(Some(Root::Music)),
                ..EntryPatch::default()
            },
        })
        .seq;
    let parked_snap = ledger.snapshot();
    assert_eq!(parked_snap.entries.len(), 1);
    assert!(!parked_snap.entries[0].promised);
    assert_eq!(parked_snap.entries[0].waiting_for_folder, Some(Root::Music));

    // Refusing before rename starts clears waiting_for_folder, tombstones the id, and blocks the
    // stale waiting_for_folder snapshot from being licensed onto disk.
    let refused_seq = match ledger.refuse_unless_renaming(&id, seq) {
        RefuseOutcome::Refused { seq } => seq,
        RefuseOutcome::MayBeSaved => panic!("expected Refused"),
    };
    match ledger.query(Query::Entry(id.clone())) {
        Answer::Entry(Some(entry)) => {
            assert!(!entry.promised);
            assert!(entry.refused);
            assert_eq!(entry.waiting_for_folder, None);
        }
        _ => panic!("expected refused entry"),
    }
    assert!(!ledger.license(&parked_snap));

    // A fresh snapshot taken after refusal is licensed and clears the tombstone on saved_through.
    let clean_snap = ledger.snapshot();
    assert!(ledger.license(&clean_snap));
    ledger.saved_through(refused_seq);
    assert_eq!(ledger.tombstone_count(), 0);
}
