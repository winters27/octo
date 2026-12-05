use std::collections::HashSet;

use octo_library::LibPath;

use super::*;
use crate::services::own_library::meta::{self, Witness, WitnessSet};
use crate::services::own_library::schema::test_db;
use crate::services::own_library::seam_types::{FsKind, FsStat};
use crate::services::own_library::test_kit::{KitOptions, ScriptedExtractor, readers_for};

fn p(text: &str) -> LibPath {
    LibPath::from_text(text)
}

fn readers() -> ReaderSet {
    readers_for(ScriptedExtractor::new(), &KitOptions::default(), 1)
}

fn stat(size: u64, mtime_ns: i64) -> FsStat {
    FsStat {
        kind: FsKind::File,
        size,
        mtime_ns,
        ctime_ns: mtime_ns,
        birth_ns: None,
        dev: 1,
        ino: 1,
    }
}

fn begun(conn: &Connection, lib: i64, kind: MoveKind, from: &str, to: &str) -> Intent {
    begin(conn, lib, kind, &p(from), &p(to), 5_000)
        .expect("writes")
        .expect("recorded")
}

#[test]
fn begin_refuses_the_root_the_same_path_a_target_inside_and_an_occupied_target() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    test_db::add_song(&conn, lib, "0000000000000000000001", "A/one.flac");
    test_db::add_song(&conn, lib, "0000000000000000000002", "B/two.flac");
    let refused =
        |kind, from: &str, to: &str| begin(&conn, lib, kind, &p(from), &p(to), 5_000).expect("writes");
    assert_eq!(refused(MoveKind::Move, "", "C"), Err(BeginRefused::Root));
    assert_eq!(refused(MoveKind::Move, "A", ""), Err(BeginRefused::Root));
    assert_eq!(refused(MoveKind::Move, "A", "A"), Err(BeginRefused::SamePath));
    assert_eq!(
        refused(MoveKind::Move, "A", "A/inner"),
        Err(BeginRefused::IntoItself)
    );
    assert_eq!(
        refused(MoveKind::Move, "A/one.flac", "B/two.flac"),
        Err(BeginRefused::Occupied)
    );
    assert_eq!(refused(MoveKind::Move, "A", "B"), Err(BeginRefused::Occupied));
    assert_eq!(
        refused(MoveKind::Replace, "A/none.mp3", "A/none.flac"),
        Err(BeginRefused::NoRow)
    );
    assert_eq!(test_db::count(&conn, "SELECT count(*) FROM pending_move"), 0);
}

#[test]
fn a_folder_intent_carries_only_rows_under_the_folder() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let one = test_db::add_song(&conn, lib, "0000000000000000000001", "A/one.flac");
    let two = test_db::add_song(&conn, lib, "0000000000000000000002", "A/disc 2/two.flac");
    test_db::add_song(&conn, lib, "0000000000000000000003", "AB/three.flac");
    test_db::add_song(&conn, lib, "0000000000000000000004", "A.flac");
    test_db::add_missing_song(&conn, lib, "0000000000000000000005", "A/gone.flac");
    let intent = begun(&conn, lib, MoveKind::Move, "A", "C");
    assert_eq!(intent.sks, vec![one, two]);
    let file = begun(&conn, lib, MoveKind::Move, "AB/three.flac", "D/three.flac");
    assert_eq!(file.sks.len(), 1);
    assert_eq!(load(&conn, intent.pk).expect("reads"), Some(intent.clone()));
    assert_eq!(load_all(&conn, lib).expect("reads"), vec![intent, file.clone()]);
    assert_eq!(max_pk(&conn, lib).expect("reads"), file.pk);
}

#[test]
fn an_intent_records_the_pass_counter() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    test_db::add_song(&conn, lib, "0000000000000000000001", "A/one.flac");
    assert_eq!(begun(&conn, lib, MoveKind::Move, "A", "B").pass_mark, 0);
    meta::next_pass(&conn).expect("counts");
    meta::next_pass(&conn).expect("counts");
    assert_eq!(begun(&conn, lib, MoveKind::Move, "A", "C").pass_mark, 2);
}

#[test]
fn rows_now_names_a_missing_row_by_its_last_path_and_leaves_out_rows_that_are_gone() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let one = test_db::add_song(&conn, lib, "0000000000000000000001", "A/one.flac");
    let two = test_db::add_song(&conn, lib, "0000000000000000000002", "A/two.flac");
    let intent = begun(&conn, lib, MoveKind::Move, "A", "B");
    conn.execute(
        "UPDATE song SET rel_path = NULL, missing_since = 6000 WHERE sk = ?1",
        [one],
    )
    .expect("goes missing");
    conn.execute("DELETE FROM song WHERE sk = ?1", [two])
        .expect("deletes");
    let rows = rows_now(&conn, &intent).expect("reads");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].sk, one);
    assert_eq!(rows[0].path, p("A/one.flac"));
}

#[test]
fn an_intent_with_rows_left_unresolved_stays_and_one_settled_goes() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    test_db::add_song(&conn, lib, "0000000000000000000001", "A/one.flac");
    let intent = begun(&conn, lib, MoveKind::Move, "A/one.flac", "B/one.flac");
    let readers = readers();
    let kept = apply(&conn, &readers, &intent, &[RowPlan::Unresolved], 6_000).expect("applies");
    assert!(kept.kept);
    assert_eq!(kept.unresolved, 1);
    assert!(load(&conn, intent.pk).expect("reads").is_some());
    let gone = apply(&conn, &readers, &intent, &[RowPlan::Stay], 6_000).expect("applies");
    assert!(!gone.kept);
    assert_eq!(gone.stayed, 1);
    assert!(load(&conn, intent.pk).expect("reads").is_none());
    let again = apply(&conn, &readers, &intent, &[RowPlan::Stay], 6_000).expect("applies");
    assert!(again.already);
}

#[test]
fn take_path_merges_a_young_row_and_sends_an_older_one_missing() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let moving = test_db::add_song(&conn, lib, "0000000000000000000001", "A/one.flac");
    meta::next_pass(&conn).expect("counts");
    let intent = begun(&conn, lib, MoveKind::Move, "A/one.flac", "B/one.flac");
    let young = test_db::add_song(&conn, lib, "0000000000000000000002", "B/one.flac");
    conn.execute(
        "UPDATE song SET created_pass = ?1 WHERE sk = ?2",
        [intent.pass_mark, young],
    )
    .expect("dates");
    take_path(&conn, &intent, moving, &p("B/one.flac"), 6_000).expect("frees");
    let resolved = id_authority::resolve(&conn, IdKind::Song, "0000000000000000000002")
        .expect("reads")
        .expect("resolves");
    assert_eq!(resolved.key, moving);
    assert!(resolved.via_alias);

    let other = begun(&conn, lib, MoveKind::Move, "A/one.flac", "C/one.flac");
    let older = test_db::add_song(&conn, lib, "0000000000000000000003", "C/one.flac");
    take_path(&conn, &other, moving, &p("C/one.flac"), 6_000).expect("frees");
    let older_now = SongRef::load(&conn, older).expect("reads").expect("kept");
    assert_eq!(older_now.id, "0000000000000000000003");
    assert_eq!(older_now.rel_path, None, "the older row went missing with its id");
    assert_eq!(
        test_db::count(
            &conn,
            "SELECT claim_released FROM song WHERE id = '0000000000000000000003'"
        ),
        1,
        "and lost its claim on the path"
    );
}

#[test]
fn a_witness_follows_an_unchanged_file_and_goes_with_a_changed_one() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let witness = |path: &str| Witness {
        path: p(path),
        size: 10,
        mtime_ns: 7,
    };
    meta::set_witnesses(
        &conn,
        lib,
        &WitnessSet::List(vec![witness("A/one.flac"), witness("A/two.flac")]),
    )
    .expect("sets");
    carry_witness(&conn, lib, &p("A/one.flac"), &p("B/one.flac"), &stat(10, 7)).expect("carries");
    carry_witness(&conn, lib, &p("A/two.flac"), &p("B/two.flac"), &stat(11, 7)).expect("drops");
    assert_eq!(
        meta::witnesses(&conn, lib).expect("reads"),
        Some(WitnessSet::List(vec![witness("B/one.flac")]))
    );
    drop_witness(&conn, lib, &p("B/one.flac")).expect("drops");
    assert_eq!(
        meta::witnesses(&conn, lib).expect("reads"),
        Some(WitnessSet::List(Vec::new()))
    );
}

#[test]
fn drop_unresolved_keeps_intents_after_the_mark_and_those_in_flight() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    test_db::add_song(&conn, lib, "0000000000000000000001", "A/one.flac");
    let first = begun(&conn, lib, MoveKind::Move, "A", "B");
    let second = begun(&conn, lib, MoveKind::Move, "A", "C");
    let mark = max_pk(&conn, lib).expect("reads");
    let third = begun(&conn, lib, MoveKind::Move, "A", "D");
    let live: HashSet<i64> = [second.pk].into_iter().collect();
    assert_eq!(drop_unresolved(&conn, lib, mark, &live).expect("drops"), 1);
    let left: Vec<i64> = load_all(&conn, lib)
        .expect("reads")
        .into_iter()
        .map(|intent| intent.pk)
        .collect();
    assert_eq!(left, vec![second.pk, third.pk]);
    assert!(load(&conn, first.pk).expect("reads").is_none());
}

#[test]
fn written_records_carry_the_proof_counter() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    meta::bump_proof_epoch(&conn, lib).expect("counts");
    mark_written(&conn, lib, &p("A/one.flac"), 6_000).expect("marks");
    mark_written(&conn, lib, &p("A/one.flac"), 7_000).expect("marks again");
    assert_eq!(test_db::count(&conn, "SELECT proof_epoch FROM octo_written"), 1);
    assert_eq!(test_db::count(&conn, "SELECT at_utc FROM octo_written"), 7_000);
    unmark_written(&conn, lib, &p("A/one.flac")).expect("unmarks");
    assert_eq!(test_db::count(&conn, "SELECT count(*) FROM octo_written"), 0);
}
