//! The id move rules on a bare store: before/after units, episodes, the emptied rule, and the
//! queue rows they write.

use std::collections::BTreeSet;

use rusqlite::{Connection, params};

use super::*;
use crate::services::own_library::schema::test_db;

const NOW: i64 = 5_000;

fn album(conn: &Connection, lib: i64, id: &str, created: i64) -> i64 {
    let ak = test_db::add_album(conn, lib, id);
    conn.execute(
        "UPDATE album SET created_utc = ?1 WHERE ak = ?2",
        params![created, ak],
    )
    .expect("dated");
    ak
}

fn song_in(conn: &Connection, lib: i64, id: &str, ak: i64) -> i64 {
    let sk = test_db::add_song(conn, lib, id, &format!("{id}.flac"));
    conn.execute("UPDATE song SET album_fk = ?1 WHERE sk = ?2", params![ak, sk])
        .expect("filed");
    sk
}

fn credit(conn: &Connection, sk: i64, rk: i64, role: &str, position: i64) {
    conn.execute(
        "INSERT INTO song_artist (sk, rk, role, sub_role, position) VALUES (?1, ?2, ?3, '', ?4)",
        params![sk, rk, role, position],
    )
    .expect("credited");
}

fn uncredit(conn: &Connection, sk: i64, rk: i64, role: &str) {
    conn.execute(
        "DELETE FROM song_artist WHERE sk = ?1 AND rk = ?2 AND role = ?3",
        params![sk, rk, role],
    )
    .expect("uncredited");
}

/// One commit unit that moves these songs to `to`.
fn move_songs(conn: &Connection, sks: &[i64], to: i64) -> Recorded {
    let mut unit = Unit::new();
    unit.add(conn, sks).expect("snapshot");
    for sk in sks {
        conn.execute("UPDATE song SET album_fk = ?1 WHERE sk = ?2", params![to, sk])
            .expect("moved");
    }
    record(conn, &unit, NOW).expect("recorded")
}

fn go_missing(conn: &Connection, sks: &[i64], kind: MissingKind) {
    let mut unit = Unit::new();
    unit.add(conn, sks).expect("snapshot");
    for sk in sks {
        rows::mark_missing_as(conn, *sk, NOW, kind).expect("missing");
    }
    record(conn, &unit, NOW).expect("recorded");
}

fn leaving(conn: &Connection) -> Vec<(String, i64, i64, i64)> {
    let mut statement = conn
        .prepare("SELECT kind, from_key, to_key, n FROM id_leaving ORDER BY kind, from_key, to_key")
        .expect("prepares");
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
        .expect("reads")
        .collect::<rusqlite::Result<_>>()
        .expect("rows")
}

fn merges(conn: &Connection) -> Vec<(String, String, String, String)> {
    let mut statement = conn
        .prepare("SELECT kind, old_id, new_id, origin FROM id_merge ORDER BY seq")
        .expect("prepares");
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
        .expect("reads")
        .collect::<rusqlite::Result<_>>()
        .expect("rows")
}

fn keys(set: &[i64]) -> BTreeSet<i64> {
    set.iter().copied().collect()
}

use crate::services::own_library::kinds::MissingKind;

#[test]
fn a_move_then_trash_of_the_rest_never_merges() {
    for kind in [MissingKind::Trashed, MissingKind::Gone] {
        let conn = test_db::conn();
        let lib = test_db::add_library(&conn);
        let a = album(&conn, lib, "al-a", 1_000);
        let b = album(&conn, lib, "al-b", 2_000);
        let songs: Vec<i64> = (0..12)
            .map(|i| song_in(&conn, lib, &format!("s{i}"), a))
            .collect();
        song_in(&conn, lib, "b0", b);
        let recorded = move_songs(&conn, &songs[..1], b);
        assert_eq!(leaving(&conn), vec![("album".to_owned(), a, b, 1)]);
        assert_eq!(recorded.album_from, keys(&[a]));
        go_missing(&conn, &songs[1..], kind);
        assert!(leaving(&conn).is_empty(), "the loss ends A's episode ({kind:?})");
        let queued = emptied_albums(&conn, &keys(&[a]), &Origin::scan(), NOW).expect("rule runs");
        assert!(queued.is_empty());
        assert_eq!(
            test_db::count(&conn, "SELECT COUNT(*) FROM album WHERE id = 'al-a'"),
            1
        );
        assert_eq!(
            test_db::count(&conn, "SELECT COUNT(*) FROM song WHERE missing_kind IS NOT NULL"),
            11
        );
    }
}

#[test]
fn chains_and_swaps_merge_into_live_targets() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let a = album(&conn, lib, "al-a", 1_000);
    let b = album(&conn, lib, "al-b", 2_000);
    let c = album(&conn, lib, "al-c", 3_000);
    let a_songs: Vec<i64> = (0..4).map(|i| song_in(&conn, lib, &format!("a{i}"), a)).collect();
    let b_songs: Vec<i64> = (0..2).map(|i| song_in(&conn, lib, &format!("b{i}"), b)).collect();
    song_in(&conn, lib, "c0", c);
    // One of A to B.
    move_songs(&conn, &a_songs[..1], b);
    // All of B (its own two and the one from A) to C: B empties and merges into C, and A's move
    // to B now points at C.
    let mut all_b = b_songs.clone();
    all_b.push(a_songs[0]);
    let recorded = move_songs(&conn, &all_b, c);
    let queued = emptied_albums(&conn, &recorded.album_from, &Origin::scan(), NOW).expect("B merges");
    assert_eq!(queued.len(), 1);
    assert_eq!(leaving(&conn), vec![("album".to_owned(), a, c, 1)]);
    // The rest of A to C: A empties and merges into C, never into the gone B.
    let recorded = move_songs(&conn, &a_songs[1..], c);
    let queued = emptied_albums(&conn, &recorded.album_from, &Origin::scan(), NOW).expect("A merges");
    assert_eq!(queued.len(), 1);
    assert_eq!(
        merges(&conn),
        vec![
            (
                "album".to_owned(),
                "al-b".to_owned(),
                "al-c".to_owned(),
                "scan".to_owned()
            ),
            (
                "album".to_owned(),
                "al-a".to_owned(),
                "al-c".to_owned(),
                "scan".to_owned()
            ),
        ]
    );
    assert!(leaving(&conn).is_empty());

    // A swap in one unit: nothing is empty, nothing merges, the commit succeeds.
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let x = album(&conn, lib, "al-x", 1_000);
    let y = album(&conn, lib, "al-y", 2_000);
    let sx = song_in(&conn, lib, "x0", x);
    let sy = song_in(&conn, lib, "y0", y);
    let mut unit = Unit::new();
    unit.add(&conn, &[sx, sy]).expect("snapshot");
    conn.execute("UPDATE song SET album_fk = ?1 WHERE sk = ?2", params![y, sx])
        .expect("x to y");
    conn.execute("UPDATE song SET album_fk = ?1 WHERE sk = ?2", params![x, sy])
        .expect("y to x");
    let recorded = record(&conn, &unit, NOW).expect("recorded");
    assert!(
        emptied_albums(&conn, &recorded.album_from, &Origin::scan(), NOW)
            .expect("runs")
            .is_empty()
    );
    assert_eq!(leaving(&conn).len(), 2);
}

#[test]
fn a_chain_emptied_in_key_order_merges_to_its_end() {
    // A's songs went to B and then all of B's to C, and the rule runs over both at once with A's
    // key first: A's only target is B, which is empty too, until B merges into C.
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let a = album(&conn, lib, "al-a", 1_000);
    let b = album(&conn, lib, "al-b", 2_000);
    let c = album(&conn, lib, "al-c", 3_000);
    assert!(a < b, "A is read first");
    let a_songs: Vec<i64> = (0..2).map(|i| song_in(&conn, lib, &format!("a{i}"), a)).collect();
    let b0 = song_in(&conn, lib, "b0", b);
    song_in(&conn, lib, "c0", c);
    move_songs(&conn, &a_songs, b);
    let mut all_b = a_songs.clone();
    all_b.push(b0);
    move_songs(&conn, &all_b, c);
    let queued = emptied_albums(&conn, &keys(&[a, b]), &Origin::scan(), NOW).expect("rule runs");
    assert_eq!(queued.len(), 2);
    assert_eq!(
        merges(&conn),
        vec![
            (
                "album".to_owned(),
                "al-b".to_owned(),
                "al-c".to_owned(),
                "scan".to_owned()
            ),
            (
                "album".to_owned(),
                "al-a".to_owned(),
                "al-c".to_owned(),
                "scan".to_owned()
            ),
        ]
    );
    assert!(leaving(&conn).is_empty());
}

#[test]
fn credit_sets_by_role_decide_moves() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let ak = album(&conn, lib, "al", 1_000);
    let a = test_db::add_artist(&conn, "ar-a", "A");
    let b = test_db::add_artist(&conn, "ar-b", "B");
    let c = test_db::add_artist(&conn, "ar-c", "C");
    let d = test_db::add_artist(&conn, "ar-d", "D");
    let beyonce = test_db::add_artist(&conn, "ar-beyonce", "Beyonce");
    let beyonce2 = test_db::add_artist(&conn, "ar-beyonce2", "Beyoncé");
    let writer = test_db::add_artist(&conn, "ar-w", "Writer");
    // Keep every artist present elsewhere so only episodes and moves are read.
    let keeper = song_in(&conn, lib, "keeper", ak);
    for (i, rk) in [a, b, c, d, beyonce, beyonce2, writer].into_iter().enumerate() {
        credit(&conn, keeper, rk, "performer", i as i64);
    }

    // (A, B) to (B): A's credit removed with no replacement. Seed a stale A move first.
    let s1 = song_in(&conn, lib, "s1", ak);
    credit(&conn, s1, a, "artist", 0);
    credit(&conn, s1, b, "artist", 1);
    conn.execute(
        "INSERT INTO id_leaving (kind, from_key, to_key, n, at) VALUES ('artist', ?1, ?2, 3, 1)",
        params![a, c],
    )
    .expect("seeded");
    let mut unit = Unit::new();
    unit.add(&conn, &[s1]).expect("snapshot");
    uncredit(&conn, s1, a, "artist");
    conn.execute("UPDATE song_artist SET position = 0 WHERE sk = ?1", [s1])
        .expect("shifted");
    record(&conn, &unit, NOW).expect("recorded");
    assert!(
        leaving(&conn).is_empty(),
        "a shift is no move and A's episode ended"
    );

    // A composer credit added before the artist credits: positions shift, nothing moves.
    let s2 = song_in(&conn, lib, "s2", ak);
    credit(&conn, s2, a, "artist", 0);
    let mut unit = Unit::new();
    unit.add(&conn, &[s2]).expect("snapshot");
    conn.execute("UPDATE song_artist SET position = 1 WHERE sk = ?1", [s2])
        .expect("shifted");
    credit(&conn, s2, writer, "composer", 0);
    record(&conn, &unit, NOW).expect("recorded");
    assert!(leaving(&conn).is_empty());

    // (Beyonce) to (Beyoncé) in `artist` with a composer credit beside it: one move.
    let s3 = song_in(&conn, lib, "s3", ak);
    credit(&conn, s3, writer, "composer", 0);
    credit(&conn, s3, beyonce, "artist", 1);
    let mut unit = Unit::new();
    unit.add(&conn, &[s3]).expect("snapshot");
    uncredit(&conn, s3, beyonce, "artist");
    credit(&conn, s3, beyonce2, "artist", 1);
    let recorded = record(&conn, &unit, NOW).expect("recorded");
    assert_eq!(leaving(&conn), vec![("artist".to_owned(), beyonce, beyonce2, 1)]);
    assert_eq!(recorded.artist_from, keys(&[beyonce]));

    // (A, B) to (C, D): no move, and A's and B's episodes end.
    conn.execute(
        "INSERT INTO id_leaving (kind, from_key, to_key, n, at) VALUES ('artist', ?1, ?2, 1, 1), ('artist', ?3, ?2, 1, 1)",
        params![a, d, b],
    )
    .expect("seeded");
    let s4 = song_in(&conn, lib, "s4", ak);
    credit(&conn, s4, a, "artist", 0);
    credit(&conn, s4, b, "artist", 1);
    let mut unit = Unit::new();
    unit.add(&conn, &[s4]).expect("snapshot");
    uncredit(&conn, s4, a, "artist");
    uncredit(&conn, s4, b, "artist");
    credit(&conn, s4, c, "artist", 0);
    credit(&conn, s4, d, "artist", 1);
    record(&conn, &unit, NOW).expect("recorded");
    assert_eq!(
        leaving(&conn),
        vec![("artist".to_owned(), beyonce, beyonce2, 1)],
        "only the Beyonce move is left"
    );
}

#[test]
fn an_artist_that_changes_place_beside_a_swap_is_no_move() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let ak = album(&conn, lib, "al", 1_000);
    let a = test_db::add_artist(&conn, "ar-a", "A");
    let c = test_db::add_artist(&conn, "ar-c", "C");
    let d = test_db::add_artist(&conn, "ar-d", "D");
    let keeper = song_in(&conn, lib, "keeper", ak);
    for (i, rk) in [a, c, d].into_iter().enumerate() {
        credit(&conn, keeper, rk, "performer", i as i64);
    }
    let song = song_in(&conn, lib, "s1", ak);
    credit(&conn, song, a, "artist", 0);
    credit(&conn, song, c, "artist", 1);
    let mut unit = Unit::new();
    unit.add(&conn, &[song]).expect("snapshot");
    uncredit(&conn, song, a, "artist");
    conn.execute(
        "UPDATE song_artist SET position = 0 WHERE sk = ?1 AND rk = ?2",
        params![song, c],
    )
    .expect("shifted");
    credit(&conn, song, d, "artist", 1);
    let recorded = record(&conn, &unit, NOW).expect("recorded");
    assert_eq!(
        leaving(&conn),
        vec![("artist".to_owned(), a, d, 1)],
        "A went to D; C only changed place"
    );
    assert_eq!(recorded.artist_from, keys(&[a]));
}

#[test]
fn one_song_moves_nothing_until_the_last() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let a = album(&conn, lib, "al-a", 1_000);
    let b = album(&conn, lib, "al-b", 2_000);
    let songs: Vec<i64> = (0..12)
        .map(|i| song_in(&conn, lib, &format!("s{i}"), a))
        .collect();
    for (i, sk) in songs.iter().enumerate() {
        let recorded = move_songs(&conn, &[*sk], b);
        let queued = emptied_albums(&conn, &recorded.album_from, &Origin::run("run-1"), NOW).expect("runs");
        if i < 11 {
            assert!(queued.is_empty(), "song {i} of 12 merges nothing");
        } else {
            assert_eq!(queued.len(), 1, "the last song merges A once");
        }
    }
    assert_eq!(
        merges(&conn),
        vec![(
            "album".to_owned(),
            "al-a".to_owned(),
            "al-b".to_owned(),
            "run-1".to_owned()
        )]
    );
    let created: i64 = conn
        .query_row("SELECT created_utc FROM album WHERE ak = ?1", [b], |row| {
            row.get(0)
        })
        .expect("B");
    assert_eq!(created, 1_000, "B takes A's earlier date");
}

#[test]
fn a_split_merges_into_the_larger_piece() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let a = album(&conn, lib, "al-a", 1_000);
    let small = album(&conn, lib, "al-small", 2_000);
    let large = album(&conn, lib, "al-large", 3_000);
    let songs: Vec<i64> = (0..10)
        .map(|i| song_in(&conn, lib, &format!("s{i}"), a))
        .collect();
    move_songs(&conn, &songs[..3], small);
    let recorded = move_songs(&conn, &songs[3..], large);
    emptied_albums(&conn, &recorded.album_from, &Origin::scan(), NOW).expect("merges");
    assert_eq!(
        merges(&conn),
        vec![(
            "album".to_owned(),
            "al-a".to_owned(),
            "al-large".to_owned(),
            "scan".to_owned()
        )]
    );
}

#[test]
fn a_missing_song_follows_the_merge() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let a = album(&conn, lib, "al-a", 1_000);
    let b = album(&conn, lib, "al-b", 2_000);
    let present: Vec<i64> = (0..3).map(|i| song_in(&conn, lib, &format!("s{i}"), a)).collect();
    let gone = test_db::add_missing_song(&conn, lib, "gone", "gone.flac");
    conn.execute("UPDATE song SET album_fk = ?1 WHERE sk = ?2", params![a, gone])
        .expect("filed");
    let recorded = move_songs(&conn, &present, b);
    emptied_albums(&conn, &recorded.album_from, &Origin::scan(), NOW).expect("merges without an FK error");
    let album_fk: i64 = conn
        .query_row("SELECT album_fk FROM song WHERE sk = ?1", [gone], |row| {
            row.get(0)
        })
        .expect("the missing song");
    assert_eq!(album_fk, b);
}

#[test]
fn an_imported_alias_follows_the_merge() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let a = album(&conn, lib, "al-a", 1_000);
    let b = album(&conn, lib, "al-b", 2_000);
    conn.execute("INSERT INTO album_alias (id, ak) VALUES ('nd-old', ?1)", [a])
        .expect("imported alias");
    let songs: Vec<i64> = (0..2).map(|i| song_in(&conn, lib, &format!("s{i}"), a)).collect();
    let recorded = move_songs(&conn, &songs, b);
    emptied_albums(&conn, &recorded.album_from, &Origin::scan(), NOW).expect("merges");
    let target: i64 = conn
        .query_row("SELECT ak FROM album_alias WHERE id = 'nd-old'", [], |row| {
            row.get(0)
        })
        .expect("the imported alias stays");
    assert_eq!(target, b);
}

#[test]
fn various_artists_never_merges() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let ak = album(&conn, lib, "al", 1_000);
    let various = test_db::add_artist(&conn, "ar-va", VARIOUS_ARTISTS);
    let real = test_db::add_artist(&conn, "ar-real", "Real Name");
    let songs: Vec<i64> = (0..4)
        .map(|i| song_in(&conn, lib, &format!("s{i}"), ak))
        .collect();
    for sk in &songs {
        credit(&conn, *sk, various, "albumartist", 0);
    }
    let mut unit = Unit::new();
    unit.add(&conn, &songs).expect("snapshot");
    for sk in &songs {
        uncredit(&conn, *sk, various, "albumartist");
        credit(&conn, *sk, real, "albumartist", 0);
    }
    record(&conn, &unit, NOW).expect("recorded");
    assert!(leaving(&conn).is_empty(), "a placeholder credit never moves");
    assert!(
        emptied_artists(&conn, None, &Origin::scan(), NOW)
            .expect("runs")
            .is_empty()
    );
    assert!(
        emptied_artists(&conn, Some(&keys(&[various])), &Origin::scan(), NOW)
            .expect("runs")
            .is_empty()
    );
    assert_eq!(
        test_db::count(&conn, "SELECT COUNT(*) FROM artist WHERE id = 'ar-va'"),
        1
    );
}

#[test]
fn the_scoped_prune_reads_only_named_artists() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let ak = album(&conn, lib, "al", 1_000);
    let named = test_db::add_artist(&conn, "ar-named", "Named");
    let back = test_db::add_artist(&conn, "ar-back", "Back");
    // 30,000 artists with no present songs and no missing mark: a full prune marks them all.
    {
        let mut insert = conn
            .prepare(
                "INSERT INTO artist (id, name_key, name, created_utc, updated_utc) VALUES (?1, ?1, ?1, 1, 1)",
            )
            .expect("prepares");
        for i in 0..30_000 {
            insert.execute([format!("ar-{i}")]).expect("artist");
        }
    }
    let sk = song_in(&conn, lib, "s", ak);
    credit(&conn, sk, back, "artist", 0);
    conn.execute("UPDATE artist SET missing_since = 1 WHERE rk = ?1", [back])
        .expect("marked");
    rows::prune_missing_artists_for(&conn, &keys(&[named, back]), NOW).expect("prunes");
    assert_eq!(
        test_db::count(
            &conn,
            "SELECT COUNT(*) FROM artist WHERE missing_since IS NOT NULL"
        ),
        1,
        "only the named artist with no songs is marked"
    );
    let back_missing: Option<i64> = conn
        .query_row("SELECT missing_since FROM artist WHERE rk = ?1", [back], |row| {
            row.get(0)
        })
        .expect("back");
    assert_eq!(
        back_missing, None,
        "a named artist with a present song is restored"
    );
    rows::prune_missing_artists(&conn, NOW).expect("full prune");
    assert_eq!(
        test_db::count(
            &conn,
            "SELECT COUNT(*) FROM artist WHERE missing_since IS NOT NULL"
        ),
        30_001,
        "a full pass still prunes every artist"
    );
}

#[test]
fn fts_rows_change_only_with_search_text() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    for i in 0..12_000 {
        let sk = test_db::add_song(&conn, lib, &format!("s{i}"), &format!("{i}.flac"));
        conn.execute(
            "UPDATE song SET title = ?1, album = 'Album', artist = 'Artist', album_artist = 'Artist' WHERE sk = ?2",
            params![format!("Song {i}"), sk],
        )
        .expect("titled");
    }
    let shape = |conn: &Connection| -> (i64, i64, i64) {
        conn.query_row(
            "SELECT COUNT(*), coalesce(sum(length(block)), 0), coalesce(max(id), 0) FROM song_fts_data",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("fts data")
    };
    let before = shape(&conn);
    // A genre-style edit rewrites every searched column with the same value, as `take_file` does.
    conn.execute(
        "UPDATE song SET title = title, album = album, artist = artist, album_artist = album_artist,
             updated_utc = updated_utc + 1",
        [],
    )
    .expect("edited");
    assert_eq!(
        shape(&conn),
        before,
        "no song_fts writes for unchanged search text"
    );
    conn.execute("UPDATE song SET title = 'Renamed' WHERE id = 's7'", [])
        .expect("retitled");
    let hits = test_db::count(
        &conn,
        "SELECT COUNT(*) FROM song_fts WHERE song_fts MATCH 'renamed'",
    );
    assert_eq!(hits, 1, "a title edit rewrites that song's row");
}

#[test]
fn a_purge_logs_every_id_and_its_moves_go() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let a = album(&conn, lib, "al-a", 1_000);
    let b = album(&conn, lib, "al-b", 2_000);
    let sk = test_db::add_missing_song(&conn, lib, "s-live", "s.flac");
    conn.execute("INSERT INTO song_alias (id, sk) VALUES ('s-old', ?1)", [sk])
        .expect("alias");
    log_purge(&conn, sk, NOW).expect("logged");
    let mut ids: Vec<String> = conn
        .prepare("SELECT song_id FROM purge_log WHERE cleaned = 0 ORDER BY song_id")
        .expect("prepares")
        .query_map([], |row| row.get(0))
        .expect("reads")
        .collect::<rusqlite::Result<_>>()
        .expect("rows");
    ids.sort();
    assert_eq!(ids, vec!["s-live".to_owned(), "s-old".to_owned()]);
    conn.execute(
        "INSERT INTO id_leaving (kind, from_key, to_key, n, at) VALUES ('album', ?1, ?2, 2, 1), ('album', ?2, ?1, 1, 1)",
        params![a, b],
    )
    .expect("seeded");
    purged_key(&conn, IdKind::Album, a).expect("cleared");
    assert!(leaving(&conn).is_empty());
}

#[test]
fn an_undo_origin_suppresses_only_its_reverse_merge() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let ak = album(&conn, lib, "al", 1_000);
    let future = test_db::add_artist(&conn, "ar-future", "Future");
    let drake = test_db::add_artist(&conn, "ar-drake", "Drake");
    let songs: Vec<i64> = (0..2)
        .map(|i| song_in(&conn, lib, &format!("s{i}"), ak))
        .collect();
    for sk in &songs {
        credit(&conn, *sk, future, "artist", 0);
    }
    let mut unit = Unit::new();
    unit.add(&conn, &songs).expect("snapshot");
    for sk in &songs {
        uncredit(&conn, *sk, future, "artist");
        credit(&conn, *sk, drake, "artist", 0);
    }
    let origin = Origin {
        label: "undo-1".to_owned(),
        suppress: vec![Suppressed {
            kind: IdKind::Artist,
            old_id: "ar-future".to_owned(),
            new_id: "ar-drake".to_owned(),
        }],
    };
    let recorded = finish_door(&conn, &unit, &origin, NOW).expect("door ends");
    assert_eq!(recorded.artist_from, keys(&[future]));
    assert!(
        merges(&conn).is_empty(),
        "the suppressed reverse merge is not queued"
    );
    assert_eq!(
        test_db::count(&conn, "SELECT COUNT(*) FROM artist WHERE id = 'ar-future'"),
        0
    );
    let alias = test_db::count(&conn, "SELECT COUNT(*) FROM artist_alias WHERE id = 'ar-future'");
    assert_eq!(alias, 1, "the rows still merge and the alias is written");
}
