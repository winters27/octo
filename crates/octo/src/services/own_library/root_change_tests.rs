use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection;

use super::*;
use crate::services::own_library::clock::{Clock, ManualClock};
use crate::services::own_library::id_authority::{self, IdKind};
use crate::services::own_library::mem_fs::MemFs;
use crate::services::own_library::meta::Witness;
use crate::services::own_library::schema::test_db;
use crate::services::own_library::seam::{RootSeam, SeamConfig};
use crate::services::own_library::seam_types::RootFs;
use crate::services::own_library::state::LibraryStateCell;
use crate::services::own_library::test_kit::{KIT_START_MS, KitOptions, ScriptedExtractor, readers_for};

fn readers() -> ReaderSet {
    readers_for(ScriptedExtractor::new(), &KitOptions::default(), 1)
}

fn library_at(conn: &Connection, root: &str) -> i64 {
    meta::create_library(conn, "Music", Path::new(root), 1, &LibPath::root(), 1_000).expect("the library row")
}

fn songs(conn: &Connection, lib: i64) -> Vec<(String, String)> {
    let mut statement = conn
        .prepare("SELECT id, rel_path FROM song WHERE lib = ?1 AND rel_path IS NOT NULL ORDER BY rel_path")
        .expect("prepared");
    statement
        .query_map([lib], |row| {
            Ok((
                row.get(0)?,
                String::from_utf8_lossy(&row.get::<_, Vec<u8>>(1)?).into_owned(),
            ))
        })
        .expect("read")
        .collect::<rusqlite::Result<_>>()
        .expect("read")
}

fn input(lib: i64, relation: Relation, root: &str) -> RebaseInput {
    RebaseInput {
        lib,
        relation,
        root: PathBuf::from(root),
        navidrome_library_id: 1,
        prefix: LibPath::root(),
        now_ms: 5_000,
    }
}

fn seam(fs: &Arc<MemFs>) -> Arc<RootSeam> {
    RootSeam::new(
        Arc::clone(fs) as Arc<dyn RootFs>,
        ManualClock::new(KIT_START_MS) as Arc<dyn Clock>,
        LibraryStateCell::new(),
        SeamConfig {
            watchdog: Duration::from_millis(50),
            parse_deadline: Duration::from_millis(200),
            racy_window: Duration::from_millis(2_000),
        },
    )
}

#[test]
fn two_roots_relate_by_their_names() {
    assert_eq!(relation(Path::new("/music"), Path::new("/music")), Relation::Same);
    assert_eq!(
        relation(Path::new("/music/inner"), Path::new("/music")),
        Relation::OldInsideNew(LibPath::from_text("inner"))
    );
    assert_eq!(
        relation(Path::new("/music"), Path::new("/music/inner")),
        Relation::NewInsideOld(LibPath::from_text("inner"))
    );
    assert_eq!(relation(Path::new("/a"), Path::new("/b")), Relation::Unrelated);
    let down = Relation::NewInsideOld(LibPath::from_text("inner"));
    assert_eq!(
        down.map(&LibPath::from_text("inner/A/a.flac")),
        Some(LibPath::from_text("A/a.flac"))
    );
    assert_eq!(down.map(&LibPath::from_text("outer/a.flac")), None);
}

#[test]
fn up_one_level_puts_the_old_folder_in_front_of_every_path() {
    let conn = test_db::conn();
    let lib = library_at(&conn, "/music/inner");
    test_db::add_song(&conn, lib, "id-a", "A/a.flac");
    test_db::add_song(&conn, lib, "id-b", "B/b.flac");

    let outcome = apply(
        &conn,
        &input(lib, Relation::OldInsideNew(LibPath::from_text("inner")), "/music"),
        &readers(),
    )
    .expect("re-based");
    assert_eq!(outcome.moved, 2);
    assert_eq!(
        songs(&conn, lib),
        vec![
            ("id-a".to_owned(), "inner/A/a.flac".to_owned()),
            ("id-b".to_owned(), "inner/B/b.flac".to_owned())
        ]
    );
    assert_eq!(
        meta::library(&conn, lib).expect("read").expect("row").root,
        PathBuf::from("/music")
    );
}

#[test]
fn a_rebase_leaves_navidromes_art_path_as_navidrome_wrote_it() {
    let conn = test_db::conn();
    let lib = library_at(&conn, "/music/inner");
    test_db::add_song(&conn, lib, "id-a", "A/a.flac");
    let album = test_db::add_album(&conn, lib, "al-a");
    conn.execute(
        "UPDATE album SET embed_art_path = ?2 WHERE ak = ?1",
        rusqlite::params![album, b"A/a.flac".as_slice()],
    )
    .expect("the art path");

    apply(
        &conn,
        &input(lib, Relation::OldInsideNew(LibPath::from_text("inner")), "/music"),
        &readers(),
    )
    .expect("re-based");
    let art: Vec<u8> = conn
        .query_row("SELECT embed_art_path FROM album WHERE ak = ?1", [album], |row| {
            row.get(0)
        })
        .expect("read");
    assert_eq!(
        art,
        b"A/a.flac".to_vec(),
        "Navidrome's path is not Octo's root-relative path"
    );
    assert_eq!(
        songs(&conn, lib),
        vec![("id-a".to_owned(), "inner/A/a.flac".to_owned())]
    );
}

#[test]
fn down_one_level_parks_rows_outside_and_strips_the_rest() {
    let conn = test_db::conn();
    let lib = library_at(&conn, "/music");
    test_db::add_song(&conn, lib, "id-keep", "keep/a.flac");
    test_db::add_song(&conn, lib, "id-other", "other/b.flac");

    let outcome = apply(
        &conn,
        &input(
            lib,
            Relation::NewInsideOld(LibPath::from_text("keep")),
            "/music/keep",
        ),
        &readers(),
    )
    .expect("re-based");
    assert_eq!((outcome.moved, outcome.parked), (1, 1));
    let parked = outcome.parked_lib.expect("a parked library");
    assert_eq!(
        songs(&conn, lib),
        vec![("id-keep".to_owned(), "a.flac".to_owned())]
    );
    assert_eq!(
        songs(&conn, parked),
        vec![("id-other".to_owned(), "other/b.flac".to_owned())]
    );
    let outside: i64 = conn
        .query_row("SELECT outside_root FROM song WHERE id = 'id-other'", [], |row| {
            row.get(0)
        })
        .expect("read");
    assert_eq!(outside, 1);
    assert_eq!(
        meta::get_json::<Vec<i64>>(&conn, PARKED_LIBRARIES).expect("read"),
        Some(vec![parked])
    );
    let parked_row = meta::library(&conn, parked).expect("read").expect("row");
    assert_eq!(
        parked_row.root,
        PathBuf::from("/music"),
        "the parked rows keep their old root and paths"
    );
}

#[test]
fn back_up_again_takes_the_parked_rows_back_under_their_old_ids() {
    let conn = test_db::conn();
    let lib = library_at(&conn, "/music");
    test_db::add_song(&conn, lib, "id-keep", "keep/a.flac");
    test_db::add_song(&conn, lib, "id-other", "other/b.flac");
    apply(
        &conn,
        &input(
            lib,
            Relation::NewInsideOld(LibPath::from_text("keep")),
            "/music/keep",
        ),
        &readers(),
    )
    .expect("down");

    let outcome = apply(
        &conn,
        &input(lib, Relation::OldInsideNew(LibPath::from_text("keep")), "/music"),
        &readers(),
    )
    .expect("up");
    assert_eq!(outcome.unparked, 1);
    assert_eq!(
        songs(&conn, lib),
        vec![
            ("id-keep".to_owned(), "keep/a.flac".to_owned()),
            ("id-other".to_owned(), "other/b.flac".to_owned())
        ]
    );
    let outside: i64 = conn
        .query_row("SELECT outside_root FROM song WHERE id = 'id-other'", [], |row| {
            row.get(0)
        })
        .expect("read");
    assert_eq!(outside, 0);
    assert_eq!(
        meta::get_json::<Vec<i64>>(&conn, PARKED_LIBRARIES).expect("read"),
        Some(vec![])
    );
    let stale: i64 = conn
        .query_row(
            "SELECT count(*) FROM song WHERE lib = ?1 AND derive_key <> ''",
            [lib],
            |row| row.get(0),
        )
        .expect("read");
    assert_eq!(stale, 0, "rows taken back are derived again");
}

#[test]
fn a_parked_song_whose_path_the_main_library_holds_merges_and_its_id_still_resolves() {
    let conn = test_db::conn();
    let main = library_at(&conn, "/music");
    let parked = meta::create_library(
        &conn,
        "Outside: /music",
        Path::new("/music"),
        1,
        &LibPath::root(),
        1_000,
    )
    .expect("the parked row");
    meta::set_json(&conn, PARKED_LIBRARIES, &vec![parked]).expect("listed");
    test_db::add_song(&conn, main, "id-now", "other/b.flac");
    let old = test_db::add_missing_song(&conn, parked, "id-old", "other/b.flac");
    conn.execute("UPDATE song SET outside_root = 1 WHERE sk = ?1", [old])
        .expect("parked");

    let row = meta::library(&conn, main).expect("read").expect("row");
    assert_eq!(unpark(&conn, &row).expect("taken back"), 1);
    let resolved = id_authority::resolve(&conn, IdKind::Song, "id-old")
        .expect("read")
        .expect("resolves");
    assert_eq!(resolved.live_id, "id-now");
    assert!(resolved.via_alias);
    assert_eq!(
        meta::get_json::<Vec<i64>>(&conn, PARKED_LIBRARIES).expect("read"),
        Some(vec![])
    );
}

#[test]
fn a_rewrite_through_a_path_another_row_holds_keeps_both() {
    let conn = test_db::conn();
    let lib = library_at(&conn, "/music/x");
    test_db::add_song(&conn, lib, "id-1", "a.flac");
    test_db::add_song(&conn, lib, "id-2", "x/a.flac");
    let outcome = apply(
        &conn,
        &input(lib, Relation::OldInsideNew(LibPath::from_text("x")), "/music"),
        &readers(),
    )
    .expect("re-based without a uniqueness error");
    assert_eq!(outcome.moved, 2);
    assert_eq!(
        songs(&conn, lib),
        vec![
            ("id-1".to_owned(), "x/a.flac".to_owned()),
            ("id-2".to_owned(), "x/x/a.flac".to_owned())
        ]
    );
}

#[test]
fn probes_take_the_witnesses_first_and_stop_at_eight() {
    let conn = test_db::conn();
    let lib = library_at(&conn, "/music");
    for at in 0..20 {
        let sk = test_db::add_song(&conn, lib, &format!("id-{at:02}"), &format!("A/{at:02}.flac"));
        conn.execute(
            "UPDATE song SET size = 100, mtime_ns = ?1 WHERE sk = ?2",
            params![at, sk],
        )
        .expect("facts");
    }
    let witness = Witness {
        path: LibPath::from_text("A/07.flac"),
        size: 100,
        mtime_ns: 7,
    };
    meta::set_witnesses(&conn, lib, &WitnessSet::List(vec![witness])).expect("stored");
    let probes = probes(&conn, lib).expect("probes");
    assert_eq!(probes.len(), PROBES);
    assert_eq!(probes[0].path, LibPath::from_text("A/07.flac"));
    let unique: std::collections::BTreeSet<_> = probes.iter().map(|probe| probe.path.clone()).collect();
    assert_eq!(unique.len(), PROBES);
}

#[tokio::test]
async fn files_at_their_size_and_time_fit_and_others_do_not() {
    let fs = Arc::new(MemFs::new());
    let a = fs.put("inner/A/a.flac", "aaaa");
    let b = fs.put("inner/B/b.flac", "bbbbbb");
    let probes = [
        Probe {
            path: LibPath::from_text("A/a.flac"),
            size: 4,
            mtime_ns: a,
        },
        Probe {
            path: LibPath::from_text("B/b.flac"),
            size: 6,
            mtime_ns: b,
        },
    ];
    let up = Relation::OldInsideNew(LibPath::from_text("inner"));
    assert_eq!(judge(&seam(&fs), &up, &probes).await, Judged::Fits(up.clone()));

    let changed = [
        Probe {
            path: LibPath::from_text("A/a.flac"),
            size: 4,
            mtime_ns: a + 1,
        },
        Probe {
            path: LibPath::from_text("B/b.flac"),
            size: 7,
            mtime_ns: b,
        },
    ];
    assert_eq!(judge(&seam(&fs), &up, &changed).await, Judged::NoneFits);
}

#[tokio::test]
async fn an_unrelated_folder_is_tried_as_the_same_folder_moved() {
    let fs = Arc::new(MemFs::new());
    let a = fs.put("A/a.flac", "aaaa");
    let probes = [Probe {
        path: LibPath::from_text("A/a.flac"),
        size: 4,
        mtime_ns: a,
    }];
    assert_eq!(
        judge(&seam(&fs), &Relation::Unrelated, &probes).await,
        Judged::Fits(Relation::Same)
    );
    let empty = Arc::new(MemFs::new());
    assert_eq!(
        judge(&seam(&empty), &Relation::Unrelated, &probes).await,
        Judged::NoneFits
    );
    assert_eq!(
        judge(&seam(&empty), &Relation::Unrelated, &[]).await,
        Judged::Fits(Relation::Same)
    );
}

#[tokio::test]
async fn a_new_folder_that_hangs_cannot_tell() {
    let fs = Arc::new(MemFs::new());
    let a = fs.put("A/a.flac", "aaaa");
    fs.hang("A/a.flac");
    let probes = [Probe {
        path: LibPath::from_text("A/a.flac"),
        size: 4,
        mtime_ns: a,
    }];
    let judged = judge(&seam(&fs), &Relation::Unrelated, &probes).await;
    fs.release_all();
    assert!(matches!(judged, Judged::CannotTell(_)), "{judged:?}");
}

#[tokio::test]
async fn sub_second_zero_mtime_matches_same_second_with_matching_size() {
    let fs = Arc::new(MemFs::new());
    let whole_sec: i64 = 1_700_000_050_000_000_000;
    let with_ns: i64 = whole_sec + 456_000_000;
    fs.write_bytes(&LibPath::from_text("A/a.flac"), b"aaaa", whole_sec);
    let probes = [Probe {
        path: LibPath::from_text("A/a.flac"),
        size: 4,
        mtime_ns: with_ns,
    }];
    assert_eq!(
        judge(&seam(&fs), &Relation::Unrelated, &probes).await,
        Judged::Fits(Relation::Same)
    );

    // Reverse: stored probe has whole-second mtime and disk has sub-second mtime in same second.
    let fs_sub = Arc::new(MemFs::new());
    fs_sub.write_bytes(&LibPath::from_text("A/a.flac"), b"aaaa", with_ns);
    let whole_probes = [Probe {
        path: LibPath::from_text("A/a.flac"),
        size: 4,
        mtime_ns: whole_sec,
    }];
    assert_eq!(
        judge(&seam(&fs_sub), &Relation::Unrelated, &whole_probes).await,
        Judged::Fits(Relation::Same)
    );

    // Different second or different size still fails.
    let wrong_sec = [Probe {
        path: LibPath::from_text("A/a.flac"),
        size: 4,
        mtime_ns: whole_sec + 1_000_000_000,
    }];
    assert_eq!(
        judge(&seam(&fs), &Relation::Unrelated, &wrong_sec).await,
        Judged::NoneFits
    );
    let wrong_size = [Probe {
        path: LibPath::from_text("A/a.flac"),
        size: 5,
        mtime_ns: with_ns,
    }];
    assert_eq!(
        judge(&seam(&fs), &Relation::Unrelated, &wrong_size).await,
        Judged::NoneFits
    );
}
