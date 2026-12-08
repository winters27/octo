//! Cover art ids carry the stored cover version; rows scanned before it keep today's ids.

use octo_library::LibPath;
use rusqlite::{Connection, params};

use super::*;
use crate::services::own_library::meta;
use crate::services::own_library::schema::test_db;

fn seeded() -> Connection {
    let conn = test_db::conn();
    meta::create_library(
        &conn,
        "Music",
        std::path::Path::new("/music"),
        1,
        &LibPath::root(),
        1_000,
    )
    .expect("the library");
    conn.execute(
        "INSERT INTO album (id, lib, rule, created_utc, updated_utc, cover_v)
         VALUES ('al1', 1, 'r', 1000, 1000, '0123456789abcdef'), ('al2', 1, 'r', 1000, 1000, NULL)",
        [],
    )
    .expect("the albums");
    for (id, album, version) in [("s1", "al1", Some("fedcba9876543210")), ("s2", "al2", None)] {
        conn.execute(
            "INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, size, mtime_ns, title, artist,
                 album, suffix, duration, birth_utc, created_utc, created_source, updated_utc, album_fk, cover_v)
             VALUES (?1, 'minted', 1, ?2, ?2, 10, 1, ?1, 'A', 'B', 'flac', 1.0, 1000, 1000, 'first-sight',
                 1000, (SELECT ak FROM album WHERE id = ?3), ?4)",
            params![id, format!("{id}.flac").into_bytes(), album, version],
        )
        .expect("the song");
    }
    conn
}

fn song_cover(conn: &Connection, id: &str) -> String {
    conn.query_row(
        &format!("SELECT {SONG_SELECT_COLS} {SONG_FROM_SQL} WHERE s.id = ?1"),
        [id],
        read_song_row,
    )
    .expect("the song")
    .1
    .cover_art
}

fn album_cover(conn: &Connection, id: &str) -> String {
    conn.query_row(
        &format!("SELECT {ALBUM_SELECT_COLS} FROM album a WHERE a.id = ?1"),
        [id],
        read_album_row,
    )
    .expect("the album")
    .1
    .cover_art
}

#[test]
fn cover_ids_carry_the_stored_version() {
    let conn = seeded();
    assert_eq!(song_cover(&conn, "s1"), "mf-s1_fedcba9876543210");
    assert_eq!(album_cover(&conn, "al1"), "al-al1_0123456789abcdef");
}

#[test]
fn rows_scanned_before_the_version_keep_todays_ids() {
    let conn = seeded();
    assert_eq!(song_cover(&conn, "s2"), "mf-s2");
    assert_eq!(album_cover(&conn, "al2"), "al-al2");
}

#[test]
fn a_tag_change_keeps_the_cover_id() {
    let conn = seeded();
    let before = song_cover(&conn, "s1");
    conn.execute(
        "UPDATE song SET genre = 'Jazz', title = 'Renamed' WHERE id = 's1'",
        [],
    )
    .expect("a tag change");
    assert_eq!(
        song_cover(&conn, "s1"),
        before,
        "the version follows the picture, not the tags"
    );
}
