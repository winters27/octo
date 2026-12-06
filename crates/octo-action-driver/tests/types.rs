use core::time::Duration;

use octo_action_driver::{
    ACTION_STOPPED_LINE, ActionAnswer, ActionKey, ActionKind, Anomaly, AnywaySpec, Asks, BusyKey, DeniedPeer,
    Edit, EditKind, EntryPatch, EntryState, EntryTarget, Facts, GuardId, LedgerEntry, OpenKey, Outcome,
    OutcomeState, PICK_SUFFIX, PathMove, PauseWindow, Query, QueuedDownload, Resolution, Root, Saved,
    SourceChoice, Step, Times, WorkerId, WorkerInput,
};

#[test]
fn enum_indices_round_trip_and_reject_unknown_values() {
    for index in 0..=8 {
        let kind = ActionKind::from_index(index).expect("known action kind");
        assert_eq!(kind.as_index(), index);
    }
    assert_eq!(ActionKind::from_index(-1), None);
    assert_eq!(ActionKind::from_index(9), None);
    assert!(ActionKind::WrongLyrics.leaves_the_audio());
    assert!(ActionKind::WrongCover.leaves_the_audio());
    assert!(!ActionKind::Delete.leaves_the_audio());

    for index in 0..=6 {
        let state = EntryState::from_index(index).expect("known entry state");
        assert_eq!(state.as_index(), index);
        assert_eq!(state.is_terminal(), index != 0);
    }
    assert_eq!(EntryState::from_index(-1), None);
    assert_eq!(EntryState::from_index(7), None);

    for index in 0..=7 {
        let state = OutcomeState::from_index(index).expect("known outcome state");
        assert_eq!(state.as_index(), index);
    }
    assert_eq!(OutcomeState::from_index(8), None);

    for index in 0..=3 {
        let res = Resolution::from_index(index).expect("known resolution");
        assert_eq!(res.as_index(), index);
        let source = SourceChoice::from_index(index).expect("known source choice");
        assert_eq!(source.as_index(), index);
    }
    assert_eq!(Resolution::from_index(4), None);
    assert_eq!(SourceChoice::from_index(4), None);
}

#[test]
fn outcome_state_maps_to_entry_state_except_folder_unavailable() {
    for index in 0..=6 {
        let outcome = OutcomeState::from_index(index).expect("known");
        let stored = outcome.to_entry_state().expect("storable");
        assert_eq!(stored.as_index(), index);
    }
    assert_eq!(OutcomeState::FolderUnavailable.to_entry_state(), None);
}

#[test]
fn blocks_downloads_requires_applied_non_dry_run_non_copy_non_allowed_delete() {
    let base = LedgerEntry {
        action: ActionKind::Delete,
        state: EntryState::Applied,
        dry_run: false,
        copy: false,
        download_allowed: false,
        ..LedgerEntry::default()
    };
    assert!(base.blocks_downloads());
    assert!(
        !LedgerEntry {
            action: ActionKind::WrongSong,
            ..base.clone()
        }
        .blocks_downloads()
    );
    assert!(
        !LedgerEntry {
            state: EntryState::Pending,
            ..base.clone()
        }
        .blocks_downloads()
    );
    assert!(
        !LedgerEntry {
            dry_run: true,
            ..base.clone()
        }
        .blocks_downloads()
    );
    assert!(
        !LedgerEntry {
            copy: true,
            ..base.clone()
        }
        .blocks_downloads()
    );
    assert!(
        !LedgerEntry {
            download_allowed: true,
            ..base
        }
        .blocks_downloads()
    );
}

#[test]
fn edit_kind_matches_every_edit_variant() {
    let id = ActionKey::new("act-1".to_string());
    let key = OpenKey {
        action: ActionKind::Delete,
        navidrome_id: "song-1".to_string(),
        picked_id: None,
        anyway: Some(AnywaySpec {
            title: "Song".to_string(),
            album: Some("Album".to_string()),
            length: Some(200),
            retitle: false,
        }),
        only_source: Some(SourceChoice::Soulseek),
    };
    let cases = [
        (
            Edit::Update {
                id: id.clone(),
                patch: EntryPatch::default(),
            },
            EditKind::Update,
        ),
        (
            Edit::Rekey {
                id: id.clone(),
                facts: Facts::default(),
                state: None,
                detail: None,
                at_ms: None,
                close_row: None,
            },
            EditKind::Rekey,
        ),
        (
            Edit::Complete {
                target: EntryTarget::Id(id.clone()),
                state: EntryState::Applied,
                detail: None,
                quarantine_path: None,
                history_kept: None,
                revealed_path: None,
                at_ms: Some(1_000),
                close_row: Some(key.clone()),
            },
            EditKind::Complete,
        ),
        (
            Edit::Forget {
                id: id.clone(),
                close_row: Some(key.clone()),
            },
            EditKind::Forget,
        ),
        (
            Edit::Record {
                entry: LedgerEntry::default(),
            },
            EditKind::Record,
        ),
        (
            Edit::SetDenied {
                target: EntryTarget::Key("k".to_string()),
                denied: DeniedPeer {
                    username: "peer".to_string(),
                    filename: "song.flac".to_string(),
                    scope: None,
                },
            },
            EditKind::SetDenied,
        ),
        (
            Edit::MovePaths {
                moves: vec![PathMove {
                    from: "/music/a".to_string(),
                    to: "/music/b".to_string(),
                }],
            },
            EditKind::MovePaths,
        ),
        (
            Edit::AllowDownloads {
                key: "Delete|1|1:1".to_string(),
            },
            EditKind::AllowDownloads,
        ),
        (
            Edit::AllowSong {
                match_key: "artist|title".to_string(),
            },
            EditKind::AllowSong,
        ),
        (
            Edit::Lift {
                match_key: "artist|title".to_string(),
            },
            EditKind::Lift,
        ),
        (Edit::Promise { id: id.clone() }, EditKind::Promise),
        (Edit::Refuse { id: id.clone() }, EditKind::Refuse),
        (Edit::Unpromise { id: id.clone() }, EditKind::Unpromise),
        (
            Edit::CloseRow {
                key: key.clone(),
                id: id.clone(),
            },
            EditKind::CloseRow,
        ),
    ];
    for (edit, expected) in cases {
        assert_eq!(edit.kind(), expected);
    }

    let query = Query::Entry(id);
    assert!(matches!(query, Query::Entry(_)));
    let anomaly = Anomaly::MissingEntry {
        edit: EditKind::Promise,
    };
    assert_eq!(
        anomaly,
        Anomaly::MissingEntry {
            edit: EditKind::Promise
        }
    );
}

#[test]
fn saved_max_answered_returns_highest_watermark() {
    assert_eq!(
        Saved {
            through: 5,
            maybe_through: 3,
            failed_through: 2,
        }
        .max_answered(),
        5
    );
    assert_eq!(
        Saved {
            through: 2,
            maybe_through: 9,
            failed_through: 4,
        }
        .max_answered(),
        9
    );
    assert_eq!(
        Saved {
            through: 2,
            maybe_through: 4,
            failed_through: 11,
        }
        .max_answered(),
        11
    );
}

#[test]
fn action_answer_finality_and_defaults() {
    assert_eq!(ActionAnswer::default(), ActionAnswer::Deciding);
    assert!(!ActionAnswer::Deciding.is_final());
    assert!(
        !ActionAnswer::Pending {
            action_id: ActionKey::new("act-1".to_string()),
            line: None,
        }
        .is_final()
    );
    assert!(
        !ActionAnswer::Unsaved {
            line: "unsaved".to_string(),
        }
        .is_final()
    );
    assert!(ActionAnswer::Closed { target: Root::Music }.is_final());
    assert!(
        ActionAnswer::Done(Outcome {
            mornye_wait: Some(PauseWindow {
                until_ms: 42,
                labels: vec!["qobuz".to_string()],
                holding: vec![],
                url: "http://mornye".to_string(),
            }),
            ..Outcome::default()
        })
        .is_final()
    );
    assert!(ActionAnswer::Errored(ACTION_STOPPED_LINE.to_string()).is_final());
    assert_eq!(PICK_SUFFIX, ":pick");
    assert!(!ACTION_STOPPED_LINE.is_empty());
}

#[test]
fn worker_id_and_action_key_helpers() {
    let key = ActionKey::new("act-42".to_string());
    assert_eq!(key.as_str(), "act-42");
    assert_eq!(format!("{key}"), "act-42");
    assert!(!key.is_empty());
    assert!(ActionKey::default().is_empty());

    assert_eq!(WorkerId::FIRST.raw(), 1);
    assert_eq!(WorkerId::FIRST.next().raw(), 2);
    assert_eq!(WorkerId::new(u32::MAX).next().raw(), u32::MAX);
    assert_eq!(GuardId::new(7).raw(), 7);
    assert_eq!(Step::new(3).raw(), 3);

    let times = Times {
        patience: Some(Duration::from_millis(20_000)),
        promise_save: Duration::from_millis(5_000),
        ack: Duration::from_millis(60_000),
    };
    assert_eq!(times.promise_save, Duration::from_secs(5));
    assert_eq!(
        Asks::default(),
        Asks {
            joined: 0,
            promise: 0
        }
    );
    assert_eq!(
        WorkerInput::default(),
        WorkerInput {
            verdict: None,
            rerun: false,
        }
    );
    let busy = [
        BusyKey::Path("/music/a.flac".to_string()),
        BusyKey::Song("song-1".to_string()),
    ];
    assert_ne!(busy[0], busy[1]);
    let queued = QueuedDownload {
        provider: "soulseek".to_string(),
        id: "dl-1".to_string(),
    };
    assert_eq!(queued.provider, "soulseek");
}
