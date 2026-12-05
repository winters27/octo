use std::path::Path;

use octo_library::{LibPath, SongFacts};
use octo_store::StoreError;
use rusqlite::{Connection, params};

use super::*;
use crate::services::own_library::id_authority::{self, IdKind};
use crate::services::own_library::kinds::PairingOutcome;
use crate::services::own_library::meta;
use crate::services::own_library::reports;
use crate::services::own_library::schema::test_db;

fn nd(id: &str, path: &str) -> NdSong {
    NdSong {
        id: id.to_owned(),
        rel_path: LibPath::from_text(path),
        missing: false,
        updated_ms: 1_000,
        birth_ms: None,
        created_ms: None,
        insert: None,
    }
}

fn nd_missing(id: &str, path: &str) -> NdSong {
    NdSong {
        missing: true,
        insert: Some(Box::new(NewMissing {
            facts: SongFacts {
                title: format!("title of {id}"),
                ..SongFacts::default()
            },
            size: 4_096,
        })),
        ..nd(id, path)
    }
}

fn input(lib: i64, songs: Vec<NdSong>) -> AdoptInput {
    AdoptInput {
        lib,
        walk: 1,
        now_ms: 50_000,
        first: false,
        path_only: false,
        songs,
        albums: Vec::new(),
        album_aliases: Vec::new(),
        artist_aliases: Vec::new(),
        album_mark: Some(0),
    }
}

fn run(conn: &Connection, input: &AdoptInput) -> AdoptOutcome {
    adopt(conn, input, &mut || Ok(())).expect("adopted")
}

fn id_of(conn: &Connection, sk: i64) -> String {
    conn.query_row("SELECT id FROM song WHERE sk = ?1", [sk], |row| row.get(0))
        .expect("the row")
}

fn row_of(conn: &Connection, id: &str) -> Option<i64> {
    id_authority::resolve(conn, IdKind::Song, id)
        .expect("resolves")
        .map(|found| found.key)
}

fn no_alias_is_live(conn: &Connection) {
    assert_eq!(
        test_db::count(
            conn,
            "SELECT count(*) FROM song_alias a JOIN song s ON s.id = a.id"
        ),
        0
    );
}

fn adopted(conn: &Connection, sk: i64) {
    conn.execute("UPDATE song SET id_source = 'adopted' WHERE sk = ?1", [sk])
        .expect("marked");
}

fn pairing(conn: &Connection, lib: i64, sk: i64, to: &str, octo_id: &str) {
    conn.execute(
        "INSERT INTO pairing (lib, sk, to_path, octo_id, pass, at_utc) VALUES (?1, ?2, ?3, ?4, 1, 1000)",
        params![lib, sk, to.as_bytes(), octo_id],
    )
    .expect("a pairing row");
}

fn outcome_of(conn: &Connection, sk: i64) -> Option<PairingOutcome> {
    conn.query_row(
        "SELECT outcome FROM pairing WHERE sk = ?1 ORDER BY pk DESC LIMIT 1",
        [sk],
        |row| row.get(0),
    )
    .expect("a pairing row")
}

#[test]
fn a_two_cycle_and_a_three_cycle_trade_ids_with_no_alias_live() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let a = test_db::add_song(&conn, lib, "x", "a.flac");
    let b = test_db::add_song(&conn, lib, "y", "b.flac");
    let c = test_db::add_song(&conn, lib, "p", "c.flac");
    let d = test_db::add_song(&conn, lib, "q", "d.flac");
    let e = test_db::add_song(&conn, lib, "r", "e.flac");
    let f = test_db::add_song(&conn, lib, "f1", "f.flac");
    let songs = vec![
        nd("y", "a.flac"),
        nd("x", "b.flac"),
        nd("q", "c.flac"),
        nd("r", "d.flac"),
        nd("p", "e.flac"),
        nd("nf", "f.flac"),
    ];
    let outcome = run(&conn, &input(lib, songs));
    assert_eq!(
        [a, b, c, d, e, f].map(|sk| id_of(&conn, sk)),
        ["y", "x", "q", "r", "p", "nf"]
    );
    assert_eq!(outcome.report.ids_taken, 6);
    no_alias_is_live(&conn);
    assert_eq!(row_of(&conn, "f1"), Some(f), "a given-up id stays an alias");
}

#[test]
fn a_second_adoption_moves_the_same_ids_again() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let song = test_db::add_song(&conn, lib, "A", "a.flac");
    for (walk, id) in ["B", "A", "C"].into_iter().enumerate() {
        let mut walk_input = input(lib, vec![nd(id, "a.flac")]);
        walk_input.walk = walk as i64 + 1;
        run(&conn, &walk_input);
        assert_eq!(id_of(&conn, song), id);
        for earlier in ["A", "B", "C"].iter().take(walk + 1) {
            assert_eq!(row_of(&conn, earlier), Some(song), "{earlier} after {id}");
        }
        no_alias_is_live(&conn);
    }
}

#[test]
fn a_target_id_that_is_another_rows_alias_moves_to_the_taker() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let first = test_db::add_song(&conn, lib, "x1", "a.flac");
    let second = test_db::add_song(&conn, lib, "y", "b.flac");
    id_authority::add_alias(&conn, IdKind::Song, first, "t").expect("an alias");
    run(&conn, &input(lib, vec![nd("x1", "a.flac"), nd("t", "b.flac")]));
    assert_eq!(id_of(&conn, second), "t");
    assert_eq!(row_of(&conn, "t"), Some(second));
    assert_eq!(row_of(&conn, "x1"), Some(first));
    assert_eq!(row_of(&conn, "y"), Some(second));
    no_alias_is_live(&conn);
}

#[test]
fn outcomes_are_recorded_before_ids_change() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let other = meta::create_library(
        &conn,
        "Alex",
        Path::new("/members/alex"),
        2,
        &LibPath::root(),
        1_000,
    )
    .expect("the second library");
    let songs: Vec<i64> = [
        ("k1", "a.flac"),
        ("k2", "b.flac"),
        ("k3", "c.flac"),
        ("k4", "d.flac"),
        ("k5", "e.flac"),
    ]
    .into_iter()
    .map(|(id, path)| test_db::add_song(&conn, lib, id, path))
    .collect();
    for sk in &songs {
        adopted(&conn, *sk);
    }
    let elsewhere = test_db::add_song(&conn, other, "k6", "x.flac");
    pairing(&conn, lib, songs[0], "a.flac", "k1");
    pairing(&conn, lib, songs[1], "b.flac", "k2");
    pairing(&conn, lib, songs[2], "c.flac", "k3");
    pairing(&conn, lib, songs[4], "e.flac", "k5");
    pairing(&conn, other, elsewhere, "x.flac", "k6");
    let walk = input(
        lib,
        vec![
            nd("k1", "a.flac"),
            nd("n2", "b.flac"),
            nd("k4", "c.flac"),
            nd("n4", "d.flac"),
        ],
    );
    let outcome = run(&conn, &walk);
    assert_eq!(outcome_of(&conn, songs[0]), Some(PairingOutcome::Same));
    assert_eq!(
        outcome_of(&conn, songs[1]),
        Some(PairingOutcome::OctoKeptNavidromeLost)
    );
    assert_eq!(outcome_of(&conn, songs[2]), Some(PairingOutcome::OrderDiffers));
    assert_eq!(
        outcome_of(&conn, songs[4]),
        None,
        "Navidrome has not scanned e.flac"
    );
    assert_eq!(
        outcome_of(&conn, elsewhere),
        None,
        "another library's change is not judged"
    );
    assert_eq!(outcome.waiting, 1);
    assert_eq!(outcome.checked.values().sum::<u64>(), 3);
    let navidrome_id: Option<String> = conn
        .query_row(
            "SELECT navidrome_id FROM pairing WHERE sk = ?1",
            [songs[1]],
            |row| row.get(0),
        )
        .expect("the row");
    assert_eq!(navidrome_id.as_deref(), Some("n2"));
    assert_eq!(id_of(&conn, songs[2]), "k4");
    assert_eq!(id_of(&conn, songs[3]), "n4");

    // A later walk leaves the recorded divergences in the history.
    let mut later = input(lib, vec![nd("k1", "a.flac")]);
    later.walk = 2;
    run(&conn, &later);
    let report = reports::continuity(&conn, lib, 2, BTreeMap::new(), 0).expect("built");
    let paths: Vec<&str> = report.divergences.iter().map(|d| d.path.as_str()).collect();
    assert_eq!(paths, ["c.flac", "b.flac"]);
}

#[test]
fn minted_rows_record_octo_lost_or_both_new_after_the_first_adoption() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let gone = test_db::add_missing_song(&conn, lib, "old", "gone.flac");
    let kept = test_db::add_song(&conn, lib, "m1", "a.flac");
    let fresh = test_db::add_song(&conn, lib, "m2", "b.flac");
    let outcome = run(
        &conn,
        &input(lib, vec![nd("old", "a.flac"), nd("fresh", "b.flac")]),
    );
    assert_eq!(
        outcome_of(&conn, kept),
        Some(PairingOutcome::OctoLostNavidromeKept)
    );
    assert_eq!(outcome_of(&conn, fresh), Some(PairingOutcome::BothNew));
    assert_eq!(id_of(&conn, kept), "old");
    assert_eq!(row_of(&conn, "m1"), Some(kept));
    assert_eq!(
        test_db::count(&conn, &format!("SELECT count(*) FROM song WHERE sk = {gone}")),
        0
    );
    assert_eq!(outcome.report.merged.count, 1);

    let first = test_db::conn();
    let lib = test_db::add_library(&first);
    test_db::add_song(&first, lib, "m1", "a.flac");
    let mut first_input = input(lib, vec![nd("n1", "a.flac")]);
    first_input.first = true;
    run(&first, &first_input);
    assert_eq!(test_db::count(&first, "SELECT count(*) FROM pairing"), 0);
}

#[test]
fn navidromes_missing_rows_follow_their_paths() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let present = test_db::add_song(&conn, lib, "o1", "a.flac");
    let missing = test_db::add_missing_song(&conn, lib, "o2", "b.flac");
    let twice = test_db::add_song(&conn, lib, "o4", "d.flac");
    let newer_missing = NdSong {
        updated_ms: 2_000,
        ..nd_missing("n5", "d.flac")
    };
    let walk = input(
        lib,
        vec![
            nd_missing("n1", "a.flac"),
            nd_missing("n2", "b.flac"),
            nd_missing("n3", "c.flac"),
            nd("n4", "d.flac"),
            newer_missing,
        ],
    );
    let outcome = run(&conn, &walk);
    assert_eq!(id_of(&conn, present), "n1");
    assert_eq!(outcome.report.missing_file_present.count, 1);
    assert_eq!(id_of(&conn, missing), "n2");
    assert_eq!(outcome.report.adopted_missing, 1);
    let inserted = row_of(&conn, "n3").expect("inserted");
    let (rel_path, last, source, title): (Option<Vec<u8>>, Vec<u8>, String, String) = conn
        .query_row(
            "SELECT rel_path, last_rel_path, id_source, title FROM song WHERE sk = ?1",
            [inserted],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("the row");
    assert_eq!(
        (rel_path, last.as_slice(), source.as_str(), title.as_str()),
        (None, b"c.flac".as_slice(), "adopted", "title of n3")
    );
    assert_eq!(outcome_of(&conn, inserted), Some(PairingOutcome::NotComparable));
    assert_eq!(outcome.report.inserted_missing.count, 1);
    assert_eq!(id_of(&conn, twice), "n4");
    assert_eq!(row_of(&conn, "n5"), Some(twice));
    assert_eq!(outcome.report.duplicate_paths.count, 1);
    no_alias_is_live(&conn);
}

#[test]
fn a_missing_holder_merges_into_the_row_at_the_path() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let gone = test_db::add_missing_song(&conn, lib, "x", "old.flac");
    pairing(&conn, lib, gone, "old.flac", "x");
    let here = test_db::add_song(&conn, lib, "p", "new.flac");
    let outcome = run(&conn, &input(lib, vec![nd("x", "new.flac")]));
    assert_eq!(id_of(&conn, here), "x");
    assert_eq!(row_of(&conn, "p"), Some(here));
    assert_eq!(
        test_db::count(&conn, &format!("SELECT count(*) FROM song WHERE sk = {gone}")),
        0
    );
    // The merged row's history follows it: its own unchecked change and this adoption's record.
    assert_eq!(
        test_db::count(&conn, &format!("SELECT count(*) FROM pairing WHERE sk = {here}")),
        2
    );
    assert_eq!(outcome.report.merged.count, 1);
}

#[test]
fn a_present_holder_elsewhere_keeps_its_id_and_is_reported() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let holder = test_db::add_song(&conn, lib, "x", "a.flac");
    let here = test_db::add_song(&conn, lib, "p", "b.flac");
    let outcome = run(&conn, &input(lib, vec![nd("x", "b.flac")]));
    assert_eq!(id_of(&conn, holder), "x");
    assert_eq!(id_of(&conn, here), "p");
    assert_eq!(outcome.report.navidrome_behind.count, 1);
    assert_eq!(outcome.report.ids_taken, 0);
    let source: String = conn
        .query_row("SELECT id_source FROM song WHERE sk = ?1", [here], |row| {
            row.get(0)
        })
        .expect("the row");
    assert_eq!(source, "minted", "nothing of a row left behind is adopted");
}

#[test]
fn dates_are_adopted_and_unchanged_rows_keep_their_generation() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let song = test_db::add_song(&conn, lib, "x", "a.flac");
    let dated = NdSong {
        birth_ms: Some(5_000),
        created_ms: Some(6_000),
        ..nd("x", "a.flac")
    };
    let walk = input(lib, vec![dated]);
    let outcome = run(&conn, &walk);
    assert_eq!(outcome.report.dates_adopted, 1);
    let read = |conn: &Connection| -> (i64, i64, String, String, i64) {
        conn.query_row(
            "SELECT birth_utc, created_utc, created_source, id_source, generation FROM song WHERE sk = ?1",
            [song],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .expect("the row")
    };
    let after = read(&conn);
    assert_eq!(
        (after.0, after.1, after.2.as_str(), after.3.as_str()),
        (5_000, 6_000, "adopted", "adopted")
    );
    let again = run(&conn, &walk);
    assert_eq!(again.report.dates_adopted, 0);
    assert_eq!(
        read(&conn).4,
        after.4,
        "a row with nothing new keeps its generation"
    );
}

#[test]
fn an_alias_for_a_live_id_is_skipped_and_reported() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let album = test_db::add_album(&conn, lib, "a1");
    test_db::add_album(&conn, lib, "a2");
    let artist = test_db::add_artist(&conn, "r1", "Ann");
    let present = test_db::add_song(&conn, lib, "s1", "a.flac");
    test_db::add_song(&conn, lib, "s2", "b.flac");
    let mut walk = input(
        lib,
        vec![
            nd("s1", "a.flac"),
            NdSong {
                updated_ms: 0,
                ..nd("s2", "a.flac")
            },
        ],
    );
    walk.album_aliases = vec![("a2".to_owned(), album), ("nd-album".to_owned(), album)];
    walk.artist_aliases = vec![("nd-artist".to_owned(), artist)];
    let outcome = run(&conn, &walk);
    assert_eq!(
        outcome.report.skipped_aliases.count, 2,
        "{:?}",
        outcome.report.skipped_aliases
    );
    assert_eq!(outcome.report.album_aliases, 1);
    assert_eq!(outcome.report.artist_aliases, 1);
    assert_eq!(
        id_authority::resolve(&conn, IdKind::Album, "nd-album")
            .expect("resolves")
            .map(|r| r.key),
        Some(album)
    );
    assert_eq!(id_of(&conn, present), "s1");
}

#[test]
fn album_created_is_compared_above_the_mark_then_adopted() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let old = test_db::add_album(&conn, lib, "al1");
    test_db::add_album(&conn, lib, "al2");
    test_db::add_album(&conn, lib, "al3");
    let mut walk = input(lib, Vec::new());
    walk.album_mark = Some(old);
    walk.albums = vec![
        NdAlbum {
            id: "al1".to_owned(),
            created_ms: Some(9_000),
        },
        NdAlbum {
            id: "al2".to_owned(),
            created_ms: Some(1_000),
        },
        NdAlbum {
            id: "al3".to_owned(),
            created_ms: Some(2_000),
        },
        NdAlbum {
            id: "unknown".to_owned(),
            created_ms: Some(2_000),
        },
    ];
    let outcome = run(&conn, &walk);
    assert_eq!(outcome.album_created.compared, 2);
    assert_eq!(outcome.album_created.differ.count, 1);
    assert_eq!(outcome.report.albums_dated, 3);
    assert_eq!(outcome.report.albums_unmatched.count, 1);
    assert_eq!(
        test_db::count(
            &conn,
            "SELECT count(*) FROM album WHERE created_source = 'adopted'"
        ),
        3
    );
    let created: i64 = conn
        .query_row("SELECT created_utc FROM album WHERE ak = ?1", [old], |row| {
            row.get(0)
        })
        .expect("the album");
    assert_eq!(created, 9_000);
    let again = run(&conn, &walk);
    assert_eq!(
        again.album_created.compared, 0,
        "adopted albums are not compared again"
    );

    let mut path_only = input(lib, Vec::new());
    path_only.path_only = true;
    path_only.albums = vec![NdAlbum {
        id: "al1".to_owned(),
        created_ms: Some(1),
    }];
    assert_eq!(run(&conn, &path_only).report.albums_dated, 0);
}

#[test]
fn a_failed_checkpoint_stops_the_adoption_and_nothing_commits() {
    let mut conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let mut songs = Vec::new();
    for n in 0..600 {
        test_db::add_song(&conn, lib, &format!("o{n}"), &format!("{n}.flac"));
        songs.push(nd(&format!("n{n}"), &format!("{n}.flac")));
    }
    let walk = input(lib, songs);
    let transaction = conn.transaction().expect("a transaction");
    let mut calls = 0;
    let result = adopt(&transaction, &walk, &mut || {
        calls += 1;
        Err(StoreError::Fenced)
    });
    assert!(matches!(result, Err(AdoptError::Store(StoreError::Fenced))));
    assert_eq!(calls, 1);
    drop(transaction);
    assert_eq!(
        test_db::count(&conn, "SELECT count(*) FROM song WHERE id LIKE 'o%'"),
        600
    );
}
