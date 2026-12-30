use rusqlite::Connection;

use super::run_store::{self, FileRole, FileState, FileTarget, NewFile, NewRun, RunKind, RunState};
use crate::services::own_library::schema::test_db;

fn run(id: &str, created_at: i64) -> NewRun {
    NewRun {
        run: id.to_string(),
        kind: RunKind::Edit,
        label: "Change 3 songs".to_string(),
        started_by: "ann".to_string(),
        target_run: None,
        set_json: Some(r#"{"genre":"Jazz"}"#.to_string()),
        total: 3,
        big: false,
        created_at,
    }
}

fn song(sk: i64) -> NewFile {
    NewFile {
        role: FileRole::Song,
        sk: Some(sk),
        song_id: Some(format!("s{sk}")),
        lib: Some(1),
        rel_path: Some(format!("a/{sk}.flac").into_bytes()),
        target: FileTarget::Library,
        group_of: None,
        stamp: Some(format!("0-{sk}-100")),
    }
}

fn conn_with_run(id: &str) -> (Connection, Vec<i64>) {
    let conn = test_db::conn();
    run_store::insert_run(&conn, &run(id, 1_000)).expect("the run");
    let pool = NewFile {
        role: FileRole::Pool,
        target: FileTarget::Pool,
        ..song(30)
    };
    let member = NewFile {
        role: FileRole::MemberCopy,
        group_of: Some(2),
        ..song(31)
    };
    let keys = run_store::insert_files(&conn, id, &[song(10), song(20), pool, member]).expect("the files");
    (conn, keys)
}

#[test]
fn a_run_and_its_files_go_in_and_come_back() {
    let (conn, keys) = conn_with_run("r1");
    let row = run_store::get_run(&conn, "r1").expect("reads").expect("the run");
    assert_eq!(
        (row.kind, row.state, row.total),
        (RunKind::Edit, RunState::Queued, 3)
    );
    assert_eq!(row.set_json.as_deref(), Some(r#"{"genre":"Jazz"}"#));
    let files = run_store::files_of(&conn, "r1", None, 10).expect("the files");
    assert_eq!(
        files.iter().map(|file| file.seq).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    assert_eq!(files[3].role, FileRole::MemberCopy);
    assert_eq!(
        files[3].group_item,
        Some(keys[2]),
        "a member copy names its pool row"
    );
    assert_eq!(files[2].target, FileTarget::Pool);
    assert_eq!(files[0].stamp.as_deref(), Some("0-10-100"));
    let after = run_store::files_of(&conn, "r1", Some(1), 1).expect("a page");
    assert_eq!(after.iter().map(|file| file.pk).collect::<Vec<_>>(), [keys[2]]);
    assert!(run_store::get_run(&conn, "nope").expect("reads").is_none());
    let bad = run_store::insert_files(
        &conn,
        "r1",
        &[NewFile {
            group_of: Some(5),
            ..song(40)
        }],
    );
    assert!(bad.is_err(), "a group must name an earlier entry");
}

#[test]
fn file_steps_and_counts_follow_each_file() {
    let (conn, keys) = conn_with_run("r1");
    run_store::file_intent(
        &conn,
        keys[0],
        "region",
        "begun",
        Some(r#"{"genre":"Pop"}"#),
        2_000,
    )
    .expect("intent");
    run_store::file_step(&conn, keys[0], "backed_up", 2_001).expect("step");
    let file = run_store::get_file(&conn, keys[0])
        .expect("reads")
        .expect("the file");
    assert_eq!(
        (file.state, file.tier.as_deref(), file.step.as_deref()),
        (FileState::Intent, Some("region"), Some("backed_up"))
    );
    run_store::file_done(&conn, keys[0], Some(r#"{"genre":"Jazz"}"#), true, 2_002).expect("done");
    run_store::file_failed(&conn, keys[1], "changed_outside", "This changed", 2_003).expect("failed");
    run_store::file_skipped(&conn, keys[3], "The copy differs", 2_004).expect("skipped");
    let counts = run_store::run_counts(&conn, "r1").expect("counts");
    assert_eq!(
        (
            counts.total,
            counts.done,
            counts.changed,
            counts.failed,
            counts.skipped,
            counts.queued
        ),
        (4, 1, 1, 1, 1, 1)
    );
    let cancelled = run_store::file_cancelled(&conn, "r1", 2_005).expect("cancels");
    assert_eq!(cancelled, 1, "only the file not yet started");
    let requeued = run_store::requeue_cancelled(&conn, "r1", 2_006).expect("requeues");
    assert_eq!(requeued, 1);
    assert_eq!(run_store::run_counts(&conn, "r1").expect("counts").queued, 1);
}

#[test]
fn states_set_their_times_once() {
    let (conn, _) = conn_with_run("r1");
    run_store::set_state(&conn, "r1", RunState::Running, 5_000).expect("running");
    run_store::set_state(&conn, "r1", RunState::Running, 6_000).expect("running again");
    let row = run_store::get_run(&conn, "r1").expect("reads").expect("the run");
    assert_eq!((row.started_at, row.finished_at), (Some(5_000), None));
    run_store::set_state(&conn, "r1", RunState::Done, 7_000).expect("done");
    let row = run_store::get_run(&conn, "r1").expect("reads").expect("the run");
    assert_eq!(
        (row.state, row.started_at, row.finished_at),
        (RunState::Done, Some(5_000), Some(7_000))
    );
    assert!(!run_store::set_state(&conn, "nope", RunState::Done, 7_000).expect("no row"));
    assert!(run_store::set_stop(&conn, "r1", true).expect("stop"));
    assert!(
        run_store::get_run(&conn, "r1")
            .expect("reads")
            .expect("the run")
            .stop
    );
}

#[test]
fn a_boot_moves_running_runs_to_interrupted_and_lists_open_runs() {
    let conn = test_db::conn();
    for (id, at) in [("r1", 1_000), ("r2", 2_000), ("r3", 3_000)] {
        run_store::insert_run(&conn, &run(id, at)).expect("a run");
    }
    run_store::set_state(&conn, "r1", RunState::Running, 4_000).expect("running");
    run_store::set_state(&conn, "r3", RunState::Done, 4_000).expect("done");
    assert_eq!(run_store::interrupted_at_boot(&conn).expect("boot"), 1);
    let open = run_store::open_runs(&conn).expect("open runs");
    assert_eq!(
        open.iter()
            .map(|row| (row.run.as_str(), row.state))
            .collect::<Vec<_>>(),
        [("r1", RunState::Interrupted), ("r2", RunState::Queued)]
    );
    let recent = run_store::recent_runs(&conn, 2_000, 10).expect("recent");
    assert_eq!(
        recent.iter().map(|row| row.run.as_str()).collect::<Vec<_>>(),
        ["r3", "r2"]
    );
    run_store::keep_partial(&conn, "r1", 5_000).expect("kept");
    assert_eq!(
        run_store::get_run(&conn, "r1")
            .expect("reads")
            .expect("the run")
            .state,
        RunState::Partial
    );
}

#[test]
fn history_lists_the_changes_that_reached_a_song() {
    let (conn, keys) = conn_with_run("r1");
    run_store::file_done(&conn, keys[0], Some(r#"{"genre":"Jazz"}"#), true, 3_000).expect("done");
    run_store::insert_run(&conn, &run("r2", 4_000)).expect("a later run");
    let later = run_store::insert_files(&conn, "r2", &[song(10)]).expect("its file");
    run_store::file_done(&conn, later[0], Some(r#"{"genre":"Blues"}"#), true, 5_000).expect("done");
    run_store::insert_run(&conn, &run("r3", 6_000)).expect("a no-op run");
    let noop = run_store::insert_files(&conn, "r3", &[song(10)]).expect("its file");
    run_store::file_done(&conn, noop[0], None, false, 7_000).expect("done, unchanged");
    let history = run_store::history_of(&conn, 10, 10).expect("history");
    assert_eq!(
        history.iter().map(|entry| entry.run.as_str()).collect::<Vec<_>>(),
        ["r2", "r1"]
    );
    assert_eq!(history[0].after.as_deref(), Some(r#"{"genre":"Blues"}"#));
    assert_eq!(history[0].started_by, "ann");
}

#[test]
fn purge_drops_finished_runs_older_than_the_cutoff_with_their_files() {
    let (conn, _) = conn_with_run("r1");
    run_store::insert_run(&conn, &run("r2", 1_000)).expect("a queued run");
    run_store::set_state(&conn, "r1", RunState::Done, 2_000).expect("done");
    assert_eq!(
        run_store::purge_older_than(&conn, 2_000).expect("purge"),
        0,
        "finished at the cutoff stays"
    );
    assert_eq!(run_store::purge_older_than(&conn, 2_001).expect("purge"), 1);
    assert!(run_store::get_run(&conn, "r1").expect("reads").is_none());
    assert_eq!(
        test_db::count(&conn, "SELECT count(*) FROM edit_file WHERE run = 'r1'"),
        0
    );
    assert!(
        run_store::get_run(&conn, "r2").expect("reads").is_some(),
        "an open run is never purged"
    );
}

#[test]
fn purge_keeps_a_failed_edits_run_until_recovery_closes_its_record() {
    let (conn, keys) = conn_with_run("r1");
    conn.execute(
        "UPDATE edit_file SET state = 'failed', intent = '{}' WHERE pk = ?1",
        [keys[3]],
    )
    .expect("an open record");
    run_store::set_state(&conn, "r1", RunState::Done, 2_000).expect("done");
    assert_eq!(run_store::purge_older_than(&conn, 2_001).expect("purge"), 0);
    super::edit_journal::EditJournal::finish_in(&conn, keys[3]).expect("settled");
    assert_eq!(run_store::purge_older_than(&conn, 2_001).expect("purge"), 1);
}

#[test]
fn purge_keeps_a_remove_run_whose_file_is_still_in_the_trash() {
    let (conn, _) = conn_with_run("r1");
    conn.execute_batch(
        "INSERT INTO edit_run (run, kind, state, label, started_by, created_at, finished_at)
           VALUES ('rm', 'remove', 'done', 'Move 1 song to the trash', 'ann', 1000, 1000);
         INSERT INTO edit_file (pk, run, seq, role, state, trash_path, changed, at)
           VALUES (900, 'rm', 0, 'song', 'done', X'2E6F63746F2D74726173682F726D2F612E666C6163', 1, 1000);",
    )
    .expect("a remove run");
    let day: i64 = 24 * 60 * 60 * 1000;
    let cutoff = 1000 + 31 * day;
    assert_eq!(
        run_store::purge_older_than(&conn, cutoff).expect("purge"),
        0,
        "the trashed file keeps its run"
    );
    assert!(run_store::get_run(&conn, "rm").expect("reads").is_some());
    // The put back finished after the cutoff, so only the remove run is old enough to go.
    conn.execute(
        "INSERT INTO edit_run (run, kind, state, label, started_by, created_at, finished_at, target_run)
           VALUES ('un', 'undo', 'done', 'Put back 1 song', 'ann', ?1, ?1, 'rm')",
        [cutoff],
    )
    .expect("its put back");
    conn.execute(
        "INSERT INTO edit_file (pk, run, seq, role, state, undo_of, changed, at) VALUES (901, 'un', 0, 'song', 'done', 900, 1, ?1)",
        [cutoff],
    )
    .expect("its put-back item");
    assert_eq!(
        run_store::purge_older_than(&conn, cutoff).expect("purge"),
        1,
        "put back: the remove run may go"
    );
    assert!(run_store::get_run(&conn, "rm").expect("reads").is_none());
    assert!(run_store::get_run(&conn, "un").expect("reads").is_some());
}
