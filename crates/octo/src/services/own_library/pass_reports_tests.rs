use super::*;
use crate::services::own_library::scanner::PassRequest;
use crate::services::own_library::schema::test_db;
use crate::services::own_library::test_kit::{Kit, song};

fn unreadable_at(conn: &Connection, lib: i64, id: &str, path: &str, error: &str) {
    let sk = test_db::add_song(conn, lib, id, path);
    conn.execute(
        "UPDATE song SET read_error_kind = 'permanent', read_error = ?1 WHERE sk = ?2",
        params![error, sk],
    )
    .expect("marked");
}

#[test]
fn each_report_is_written_when_it_changes_and_only_then() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    unreadable_at(&conn, lib, "id-a", "A/bad.flac", "not a FLAC stream");
    let cut = test_db::add_song(&conn, lib, "id-b", "B/long.flac");
    conn.execute("UPDATE song SET raw_cut = 1 WHERE sk = ?1", [cut])
        .expect("cut");
    meta::set_json(
        &conn,
        &meta::keys::held(lib),
        &HeldAbsences {
            count: 3,
            since_pass: 1,
            files: vec!["A/one.flac".to_owned(), "B/two.flac".to_owned()],
        },
    )
    .expect("held");

    let first = write(&conn, lib, 10).expect("written");
    assert_eq!((first.unreadable, first.raw_cut, first.held), (1, 1, 3));
    assert_eq!(
        first.new,
        vec![ReportKind::Unreadable, ReportKind::RawCut, ReportKind::Held]
    );
    let again = write(&conn, lib, 20).expect("written");
    assert!(again.new.is_empty(), "the same state writes nothing");

    unreadable_at(&conn, lib, "id-c", "C/bad.flac", "truncated");
    let third = write(&conn, lib, 30).expect("written");
    assert_eq!(third.new, vec![ReportKind::Unreadable]);
    let body = reports::latest(&conn, ReportKind::Unreadable)
        .expect("read")
        .expect("a report")
        .body;
    assert_eq!(body["count"], 2);
    assert_eq!(body["files"][0]["path"], "A/bad.flac");
    assert_eq!(body["files"][0]["error"], "not a FLAC stream");
}

#[test]
fn missing_rows_are_not_reported_and_a_long_list_is_cut_with_its_count() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    for at in 0..(REPORT_FILES + 5) {
        unreadable_at(
            &conn,
            lib,
            &format!("id-{at:04}"),
            &format!("A/{at:04}.flac"),
            "bad",
        );
    }
    let gone = test_db::add_missing_song(&conn, lib, "id-gone", "Z/gone.flac");
    conn.execute(
        "UPDATE song SET read_error_kind = 'permanent', read_error = 'bad' WHERE sk = ?1",
        [gone],
    )
    .expect("marked");
    let written = write(&conn, lib, 10).expect("written");
    assert_eq!(written.unreadable, (REPORT_FILES + 5) as u64);
    let body = reports::latest(&conn, ReportKind::Unreadable)
        .expect("read")
        .expect("a report")
        .body;
    assert_eq!(body["files"].as_array().expect("a list").len(), REPORT_FILES);
}

#[tokio::test]
async fn a_whole_pass_is_worth_writing_and_a_pass_that_touched_nothing_is_not() {
    let kit = Kit::new().await;
    kit.fs.put("A/a.flac", &song("a", "A", "X", 1));
    let whole = kit.whole_pass().await;
    assert!(worth_writing(&whole));
    let reread = kit.pass(PassRequest::Reread).await.expect("the pass ends");
    assert!(!worth_writing(&reread));
    kit.close().await;
}

#[test]
fn unreadable_new_files_from_passes_merge_with_known_rows_and_clear_on_whole_pass() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    unreadable_at(&conn, lib, "id-known", "B/known.flac", "known error");

    let new_bad = LibPath::from_text("A/new_bad.flac");
    let first = write_pass(
        &conn,
        lib,
        10,
        PassKind::Whole,
        &[(new_bad.clone(), "the file is damaged".to_owned())],
    )
    .expect("written");
    assert_eq!(first.unreadable, 2);
    assert_eq!(
        first.new,
        vec![ReportKind::Unreadable, ReportKind::RawCut, ReportKind::Held]
    );
    let body = reports::latest(&conn, ReportKind::Unreadable)
        .expect("read")
        .expect("a report")
        .body;
    assert_eq!(body["count"], 2);
    assert_eq!(body["files"][0]["path"], "A/new_bad.flac");
    assert_eq!(body["files"][1]["path"], "B/known.flac");

    // A reread or watcher pass that didn't touch A/new_bad.flac keeps it; a whole pass without it clears it.
    let reread = write_pass(&conn, lib, 20, PassKind::Reread, &[]).expect("written");
    assert_eq!(reread.unreadable, 2);
    assert!(reread.new.is_empty());

    let cleared = write_pass(&conn, lib, 30, PassKind::Whole, &[]).expect("written");
    assert_eq!(cleared.unreadable, 1);
    assert_eq!(cleared.new, vec![ReportKind::Unreadable]);
}

#[test]
fn held_report_stores_sample_file_paths_capped_at_examples_and_exact_total() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let files: Vec<String> = (0..(reports::EXAMPLES + 5))
        .map(|i| format!("Artist/Album/{i:02} Song.flac"))
        .collect();
    meta::set_json(
        &conn,
        &meta::keys::held(lib),
        &HeldAbsences {
            count: (reports::EXAMPLES + 5) as i64,
            since_pass: 2,
            files,
        },
    )
    .expect("held");

    let written = write(&conn, lib, 40).expect("written");
    assert_eq!(written.held, (reports::EXAMPLES + 5) as u64);
    let body = reports::latest(&conn, ReportKind::Held)
        .expect("read")
        .expect("held report")
        .body;
    assert_eq!(body["held"], (reports::EXAMPLES + 5) as u64);
    let listed = body["files"].as_array().expect("files array");
    assert_eq!(listed.len(), reports::EXAMPLES);
    assert_eq!(listed[0], "Artist/Album/00 Song.flac");
    assert_eq!(listed[1], "Artist/Album/01 Song.flac");
}
