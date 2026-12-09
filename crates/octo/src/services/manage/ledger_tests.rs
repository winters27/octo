//! The run ledger's queries on a v3 library database.

use rusqlite::{Connection, params};
use serde_json::json;

use super::ledger::{
    self, Counts, ItemEnd, LISTED, Listing, NewItem, RunRow, error_kind, role, run_kind, run_state,
};
use crate::services::own_library::schema::test_db;

fn db() -> Connection {
    let conn = Connection::open_in_memory().expect("memory db");
    test_db::apply(&conn);
    conn.execute(
        "INSERT INTO library (lib, name, root, created_utc) VALUES (1, 'Music', ?1, 0)",
        [b"/music".as_slice()],
    )
    .expect("library");
    conn
}

fn song(conn: &Connection, sk: i64) {
    conn.execute(
        "INSERT INTO song (sk, id, id_source, lib, rel_path, last_rel_path, birth_utc, created_utc, \
         created_source, updated_utc, suffix, size, mtime_ns) \
         VALUES (?1, ?2, 'minted', 1, ?3, ?3, 0, 0, 'birth', 0, 'flac', 100, 5)",
        params![sk, format!("so-{sk}"), format!("a/{sk}.flac").as_bytes()],
    )
    .expect("song");
}

fn run_row(run: &str, kind: &str, total: i64) -> RunRow {
    RunRow {
        run: run.to_string(),
        kind: kind.to_string(),
        state: run_state::QUEUED.to_string(),
        label: "Change".to_string(),
        started_by: "admin".to_string(),
        target_run: None,
        set_json: None,
        total,
        big: false,
        stop: false,
        created_at: 10,
        started_at: None,
        finished_at: None,
        undone_by: None,
    }
}

fn song_item(sk: i64) -> NewItem {
    NewItem {
        role: role::SONG,
        sk: Some(sk),
        song_id: Some(format!("so-{sk}")),
        lib: Some(1),
        rel_path: Some(format!("a/{sk}.flac").into_bytes()),
        target: "library",
        ..NewItem::default()
    }
}

/// A run of songs 1 to `count`, frozen; answers its item keys.
fn frozen(conn: &Connection, run: &str, count: i64) -> Vec<i64> {
    let items: Vec<NewItem> = (1..=count)
        .map(|sk| {
            song(conn, sk);
            song_item(sk)
        })
        .collect();
    ledger::insert_run(conn, &run_row(run, run_kind::EDIT, count), &items).expect("frozen")
}

fn done(conn: &Connection, pk: i64, changed: bool) {
    let end = ItemEnd::Done {
        changed,
        before: Some(json!({"album": "Alpha"})),
        after: Some(json!({"album": "Beta"})),
        message: None,
        error_kind: None,
        trash_path: None,
    };
    ledger::finish_item(conn, pk, &end, 20).expect("done");
}

fn pks_of(items: &[ledger::ItemRow]) -> Vec<i64> {
    items.iter().map(|item| item.pk).collect()
}

#[test]
fn freeze_keeps_order_and_ties_copies_to_their_pool_item() {
    let conn = db();
    song(&conn, 1);
    let items = vec![
        NewItem {
            role: role::POOL,
            sk: Some(1),
            rel_path: Some(b"/pool/a.flac".to_vec()),
            target: "pool",
            ..NewItem::default()
        },
        NewItem {
            role: role::MEMBER_COPY,
            rel_path: Some(b"/members/alice/a.flac".to_vec()),
            target: "library",
            group: Some(0),
            ..NewItem::default()
        },
    ];
    let pks = ledger::insert_run(&conn, &run_row("r1", run_kind::EDIT, 2), &items).expect("frozen");
    assert!(pks[0] < pks[1], "freeze order is key order");
    assert_eq!(
        pks_of(&ledger::group_copies(&conn, pks[0]).expect("copies")),
        vec![pks[1]]
    );
    assert_eq!(
        ledger::next_queued(&conn, "r1")
            .expect("next")
            .map(|item| item.pk),
        Some(pks[0])
    );
    // A put back of the copy alone names the pool item by key.
    let copy = NewItem {
        role: role::MEMBER_COPY,
        rel_path: Some(b"/members/alice/a.flac".to_vec()),
        target: "library",
        group_pk: Some(pks[0]),
        undo_of: Some(pks[1]),
        ..NewItem::default()
    };
    let undo = ledger::insert_run(&conn, &run_row("r2", run_kind::UNDO, 1), &[copy]).expect("a copy alone");
    let row = ledger::item(&conn, undo[0]).expect("reads").expect("an item");
    assert_eq!((row.group_item, row.undo_of), (Some(pks[0]), Some(pks[1])));
}

#[test]
fn stop_spares_the_file_being_written_and_finish_requeues_the_rest() {
    let conn = db();
    let pks = frozen(&conn, "r1", 5);
    done(&conn, pks[0], true);
    done(&conn, pks[1], false);
    let failed = ItemEnd::Failed {
        message: "Disk full".to_string(),
        error_kind: error_kind::WRITE,
    };
    ledger::finish_item(&conn, pks[2], &failed, 20).expect("failed");
    // Item 4 is being checked, not yet written; item 5 waits.
    assert_eq!(
        ledger::cancel_remaining(&conn, "r1", Some(pks[3]), 30).expect("stops"),
        1
    );
    assert_eq!(
        ledger::counts(&conn, "r1").expect("counts"),
        Counts {
            total: 5,
            done: 2,
            changed: 1,
            failed: 1,
            cancelled: 1,
            skipped: 0,
            changed_since: 0,
            open: 1,
        }
    );
    assert_eq!(
        ledger::requeue(&conn, "r1", 40).expect("requeues"),
        2,
        "item 4 and item 5 wait again"
    );
    assert_eq!(ledger::keep(&conn, "r1", 50).expect("keeps"), 2);
    assert_eq!(ledger::counts(&conn, "r1").expect("counts").open, 0);
}

#[test]
fn put_back_targets_skip_files_already_put_back_and_purged() {
    let conn = db();
    let pks = frozen(&conn, "r1", 3);
    for pk in &pks {
        done(&conn, *pk, true);
    }
    assert_eq!(
        pks_of(&ledger::undo_targets(&conn, "r1", None).expect("targets")),
        pks
    );
    assert_eq!(
        pks_of(&ledger::undo_targets(&conn, "r1", Some(&[pks[1]][..])).expect("targets")),
        vec![pks[1]]
    );
    // A put back wrote item 1 and left item 2 (changed since).
    let items: Vec<NewItem> = pks[..2]
        .iter()
        .enumerate()
        .map(|(at, pk)| NewItem {
            undo_of: Some(*pk),
            ..song_item(at as i64 + 1)
        })
        .collect();
    let undo = ledger::insert_run(&conn, &run_row("r2", run_kind::UNDO, 2), &items).expect("frozen");
    done(&conn, undo[0], true);
    let left = ItemEnd::Skipped {
        message: "Changed since".to_string(),
        error_kind: error_kind::CHANGED_SINCE,
    };
    ledger::finish_item(&conn, undo[1], &left, 30).expect("skipped");
    assert_eq!(
        pks_of(&ledger::undo_targets(&conn, "r1", None).expect("targets")),
        vec![pks[1], pks[2]]
    );
    ledger::mark_purged(&conn, pks[2], 40).expect("purged");
    assert_eq!(
        pks_of(&ledger::undo_targets(&conn, "r1", None).expect("targets")),
        vec![pks[1]]
    );
    assert_eq!(ledger::counts(&conn, "r2").expect("counts").changed_since, 1);
}

#[test]
fn a_view_lists_at_most_a_hundred_files() {
    let conn = db();
    let pks = frozen(&conn, "r1", 120);
    let failed = ItemEnd::Failed {
        message: "Disk full".to_string(),
        error_kind: error_kind::WRITE,
    };
    for pk in &pks {
        ledger::finish_item(&conn, *pk, &failed, 20).expect("failed");
    }
    let listed = ledger::listed(&conn, "r1", Listing::Failed).expect("listed");
    assert_eq!(listed.len(), LISTED);
    assert_eq!(
        listed[0],
        json!({"id": "so-1", "path": "a/1.flac", "message": "Disk full"})
    );
    assert_eq!(
        ledger::counts(&conn, "r1").expect("counts").failed,
        120,
        "the count is whole"
    );
    assert!(
        ledger::listed(&conn, "r1", Listing::Skipped)
            .expect("listed")
            .is_empty()
    );
}

#[test]
fn a_stamp_names_the_row_and_the_file() {
    assert_eq!(ledger::stamp_file("3-1700-4096"), Some((4_096, 1_700)));
    assert_eq!(ledger::stamp_of(3, 1_700, 4_096), "3-1700-4096");
    assert_eq!(ledger::stamp_file("3-x-4096"), None);
    let conn = db();
    song(&conn, 1);
    let now = ledger::song_now(&conn, 1).expect("reads").expect("a row");
    assert_eq!(ledger::stamp_file(&now.stamp()), Some((100, 5)));
    assert!(!now.missing && !now.read_error);
}
