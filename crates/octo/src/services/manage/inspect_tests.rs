//! The inspector's reads: stamp, writable words, year-only files, lyrics source, versions and
//! history.

use std::io::Write;
use std::path::PathBuf;

use rusqlite::{Connection, params};

use super::inspect::{
    FILE_MISSING, FILE_TOO_LARGE, FILE_TRASHED, LINKED_OUTSIDE, NOT_EDITABLE, cover_source, history,
    lyrics_source, song_by_id, stamp_of, versions, writable, year_only,
};
use crate::services::own_library::schema::test_db;

fn db() -> Connection {
    let conn = Connection::open_in_memory().expect("memory db");
    test_db::apply(&conn);
    // `root` and `rel_path` are BLOB columns of STRICT tables: they take bytes only.
    conn.execute(
        "INSERT INTO library (lib, name, root, created_utc) VALUES (1, 'Music', ?1, 0)",
        [b"/music".as_slice()],
    )
    .expect("library");
    conn
}

fn song(conn: &Connection, sk: i64, path: &str, suffix: &str, pid: &str) {
    conn.execute(
        "INSERT INTO song (sk, id, id_source, lib, rel_path, last_rel_path, birth_utc, created_utc, \
         created_source, updated_utc, suffix, track_pid, size, mtime_ns) \
         VALUES (?1, ?2, 'minted', 1, ?3, ?3, 0, 0, 'birth', 0, ?4, ?5, 100, 5)",
        params![sk, format!("so-{sk}"), path.as_bytes(), suffix, pid],
    )
    .expect("song");
}

#[test]
fn the_stamp_names_generation_time_and_size() {
    assert_eq!(stamp_of(3, 1_700_000_000_123, 4096), "3-1700000000123-4096");
    let conn = db();
    song(&conn, 1, "a/one.flac", "flac", "");
    let row = song_by_id(&conn, "so-1", &None).expect("read").expect("found");
    assert_eq!(row.stamp(), format!("{}-5-100", row.generation));
}

#[test]
fn writable_says_why_for_missing_trashed_unsupported_and_large_files() {
    let conn = db();
    song(&conn, 1, "a/one.wv", "wv", "");
    let mut row = song_by_id(&conn, "so-1", &None).expect("read").expect("found");
    assert_eq!(writable(&row, &[]), Err(NOT_EDITABLE));
    row.suffix = "flac".into();
    row.size = (1 << 30) + 1;
    assert_eq!(writable(&row, &[]), Err(FILE_TOO_LARGE));
    row.missing = true;
    assert_eq!(writable(&row, &[]), Err(FILE_MISSING));
    row.missing_kind = Some("trashed".into());
    assert_eq!(writable(&row, &[]), Err(FILE_TRASHED));
}

#[cfg(unix)]
#[test]
fn a_link_to_a_file_outside_every_root_is_not_writable() {
    let outside = tempfile::tempdir().expect("outside");
    let root = tempfile::tempdir().expect("root");
    let target = outside.path().join("song.flac");
    std::fs::write(&target, b"fLaC").expect("target");
    std::os::unix::fs::symlink(&target, root.path().join("song.flac")).expect("link");
    let conn = Connection::open_in_memory().expect("memory db");
    test_db::apply(&conn);
    conn.execute(
        "INSERT INTO library (lib, name, root, created_utc) VALUES (1, 'Music', ?1, 0)",
        [root.path().to_string_lossy().as_bytes()],
    )
    .expect("library");
    song(&conn, 1, "song.flac", "flac", "");
    let row = song_by_id(&conn, "so-1", &None).expect("read").expect("found");
    let roots: Vec<PathBuf> = vec![root.path().to_path_buf()];
    assert_eq!(writable(&row, &roots), Err(LINKED_OUTSIDE));
    let both: Vec<PathBuf> = vec![root.path().to_path_buf(), outside.path().to_path_buf()];
    assert_eq!(
        writable(&row, &both),
        Ok(()),
        "a link into another root is edited at its target"
    );
}

#[test]
fn an_id3v2_3_mp3_stores_the_original_date_as_a_year_only() {
    let dir = tempfile::tempdir().expect("dir");
    let v3 = dir.path().join("v3.mp3");
    std::fs::File::create(&v3)
        .and_then(|mut f| f.write_all(b"ID3\x03\x00\x00\x00\x00\x00\x00"))
        .expect("v3");
    let v4 = dir.path().join("v4.mp3");
    std::fs::File::create(&v4)
        .and_then(|mut f| f.write_all(b"ID3\x04\x00\x00\x00\x00\x00\x00"))
        .expect("v4");
    assert_eq!(year_only(&v3, "mp3"), vec!["originaldate"]);
    assert!(year_only(&v4, "mp3").is_empty());
    assert!(
        year_only(&v3, "flac").is_empty(),
        "only ID3 files store the year only"
    );
}

#[test]
fn an_id3v2_3_chunk_in_a_wav_is_found_by_walking_the_chunks() {
    let dir = tempfile::tempdir().expect("dir");
    let wav = dir.path().join("a.wav");
    let mut bytes = b"RIFF\x00\x00\x00\x00WAVE".to_vec();
    bytes.extend_from_slice(b"fmt \x04\x00\x00\x00abcd");
    bytes.extend_from_slice(b"id3 \x0a\x00\x00\x00ID3\x03\x00\x00\x00\x00\x00\x00");
    std::fs::write(&wav, &bytes).expect("wav");
    assert_eq!(year_only(&wav, "wav"), vec!["originaldate"]);
}

#[test]
fn lyrics_come_from_the_file_then_beside_it_then_the_album_lyrics_folder() {
    let conn = db();
    conn.execute(
        "INSERT INTO folder (fk, id, lib, rel_path, lyrics) VALUES (1, 'f1', 1, ?1, '[\"one\"]')",
        [b"a".as_slice()],
    )
    .expect("folder");
    conn.execute(
        "INSERT INTO folder (fk, id, lib, rel_path, parent_fk, lyrics) VALUES (2, 'f2', 1, ?1, 1, '[\"two\"]')",
        [b"a/Lyrics".as_slice()],
    )
    .expect("lyrics folder");
    song(&conn, 1, "a/one.flac", "flac", "");
    song(&conn, 2, "a/two.flac", "flac", "");
    song(&conn, 3, "a/three.flac", "flac", "");
    conn.execute("UPDATE song SET folder_fk = 1", [])
        .expect("folder link");
    conn.execute("UPDATE song SET lyrics = 'la la' WHERE sk = 3", [])
        .expect("embedded");
    let read = |id: &str| {
        let row = song_by_id(&conn, id, &None).expect("read").expect("found");
        lyrics_source(&conn, &row).expect("lyrics")
    };
    assert_eq!(read("so-1"), Some("sidecar"));
    assert_eq!(read("so-2"), Some("folder"));
    assert_eq!(read("so-3"), Some("embedded"));
    conn.execute("UPDATE song SET lyrics = '[]'", [])
        .expect("read, and none in the file");
    assert_eq!(read("so-1"), Some("sidecar"));
    assert_eq!(read("so-3"), None);
}

#[test]
fn versions_list_this_copy_first_then_the_others_and_history_lists_done_changes() {
    let conn = db();
    song(&conn, 1, "a/one.flac", "flac", "pid-1");
    song(&conn, 2, "b/one.mp3", "mp3", "pid-1");
    song(&conn, 3, "c/other.flac", "flac", "pid-2");
    let row = song_by_id(&conn, "so-1", &None).expect("read").expect("found");
    let found = versions(&conn, &row, &None).expect("versions");
    assert_eq!(found.len(), 2);
    assert_eq!(found[0]["current"], true);
    assert_eq!(found[1]["suffix"], "mp3");
    assert_eq!(cover_source(&row), "none");
    conn.execute(
        "INSERT INTO edit_run (run, kind, state, label, started_by, created_at) \
         VALUES ('r1', 'edit', 'done', 'Edit genre', 'brandon', 1000)",
        [],
    )
    .expect("run");
    conn.execute(
        "INSERT INTO edit_file (run, seq, role, sk, state, at) VALUES ('r1', 0, 'song', 1, 'done', 2000)",
        [],
    )
    .expect("file");
    conn.execute(
        "INSERT INTO edit_file (run, seq, role, sk, state, at) VALUES ('r1', 1, 'song', 1, 'failed', 3000)",
        [],
    )
    .expect("failed file");
    let changes = history(&conn, 1).expect("history");
    assert_eq!(changes.len(), 1, "only done changes are history");
    assert_eq!(changes[0]["what"], "Edit genre");
    assert_eq!(changes[0]["who"], "brandon");
    assert_eq!(changes[0]["at"], "1970-01-01T00:00:02.000Z");
}
