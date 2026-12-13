use super::*;
use crate::services::own_library::schema::{self, test_db};

/// A library written before the search tables, with `songs` songs of one album and one artist.
fn older_library(songs: usize) -> Connection {
    let conn = Connection::open_in_memory().expect("opens");
    conn.execute_batch(&format!(
        "BEGIN;\n{}\n{}\n{}\n{}\n{}\n{}\n{}\nCOMMIT;",
        test_db::META_DDL,
        schema::SCHEMA_V1,
        schema::SCHEMA_V2,
        schema::SCHEMA_V3,
        schema::SCHEMA_V4,
        schema::SCHEMA_V5,
        schema::SCHEMA_V6
    ))
    .expect("the older schema");
    let lib = test_db::add_library(&conn);
    for n in 0..songs {
        let sk = test_db::add_song(&conn, lib, &format!("s{n}"), &format!("{n}.flac"));
        conn.execute(
            "UPDATE song SET title = ?1, artist = 'Beyoncé', album = 'Al' WHERE sk = ?2",
            params![format!("Song {n}"), sk],
        )
        .expect("titled");
    }
    conn.execute(
        "INSERT INTO album (id, lib, rule, name, created_utc, updated_utc) VALUES ('al', ?1, 'r', 'Al', 1, 1)",
        [lib],
    )
    .expect("the album");
    conn.execute(
        "INSERT INTO artist (id, name_key, name, created_utc, updated_utc) VALUES ('ar', 'b', 'Beyoncé', 1, 1)",
        [],
    )
    .expect("the artist");
    conn.execute_batch(&format!("BEGIN;\n{}\nCOMMIT;", schema::SCHEMA_V7.as_str()))
        .expect("the search tables are added");
    conn
}

#[test]
fn a_genre_is_named_the_way_most_of_its_songs_spell_it() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let add = |n: usize, genre: &str| {
        let sk = test_db::add_song(&conn, lib, &format!("s{n}"), &format!("{n}.flac"));
        conn.execute(
            "UPDATE song SET tags = json_object('genre', json_array(?1)) WHERE sk = ?2",
            params![genre, sk],
        )
        .expect("tagged");
        rows::ensure_genre(&conn, genre).expect("a genre row");
    };
    for (n, genre) in ["pop", "Pop", "Pop", "Jazz", "jazz"].into_iter().enumerate() {
        add(n, genre);
    }
    assert!(meta::get(&conn, GENRES_UNNAMED).expect("reads").is_some());
    let misnamed = misnamed_genres(&conn).expect("reads");
    assert_eq!(
        misnamed.into_iter().map(|(_, name)| name).collect::<Vec<_>>(),
        ["Pop"],
        "a tie keeps the name it has"
    );
}

fn titles(conn: &Connection, query: &str) -> Vec<String> {
    conn.prepare("SELECT title FROM song_fts WHERE song_fts MATCH ?1 ORDER BY rowid")
        .expect("prepares")
        .query_map([query], |row| row.get(0))
        .expect("queries")
        .collect::<rusqlite::Result<_>>()
        .expect("reads")
}

#[test]
fn an_older_library_fills_its_search_tables_in_batches_while_it_is_written() {
    let conn = older_library(4_500);
    assert!(!search_is_filled(&conn).expect("reads"));
    assert!(
        titles(&conn, "song").is_empty(),
        "the upgrade itself indexes nothing"
    );

    assert!(!fill_search_step(&conn).expect("artists"));
    assert!(!fill_search_step(&conn).expect("albums"));
    assert!(!fill_search_step(&conn).expect("the first songs"));
    assert_eq!(titles(&conn, "song").len(), 2_000);
    conn.execute("UPDATE song SET title = 'Renamed early' WHERE id = 's5'", [])
        .expect("an indexed row changes");
    conn.execute("UPDATE song SET title = 'Renamed late' WHERE id = 's4400'", [])
        .expect("a row not reached yet changes");
    conn.execute("DELETE FROM song WHERE id = 's4401'", [])
        .expect("a row not reached yet goes");
    while !fill_search_step(&conn).expect("fills") {}

    assert!(search_is_filled(&conn).expect("reads"));
    assert_eq!(titles(&conn, "song").len(), 4_500 - 3);
    assert_eq!(titles(&conn, "renamed"), ["Renamed early", "Renamed late"]);
    assert_eq!(titles(&conn, "beyonce").len(), 4_499);
    let twice: i64 = conn
        .query_row(
            "SELECT COUNT(*) - COUNT(DISTINCT rowid) FROM song_fts",
            [],
            |row| row.get(0),
        )
        .expect("counts");
    assert_eq!(twice, 0);
    for table in ["album", "artist"] {
        let rows: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}_fts"), [], |row| row.get(0))
            .expect("counts");
        assert_eq!(rows, 1, "{table}");
    }
    let left: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM meta WHERE key LIKE 'search_fill:%'",
            [],
            |row| row.get(0),
        )
        .expect("counts");
    assert_eq!(left, 0, "no progress is left behind");
}

#[test]
fn a_new_library_is_filled_from_the_start() {
    let conn = test_db::conn();
    assert!(search_is_filled(&conn).expect("reads"));
}

#[test]
fn albums_take_todays_order_of_pictures_once() {
    let conn = older_library(1);
    conn.execute_batch(
        "INSERT INTO folder (id, lib, rel_path, images, cover_v) VALUES ('f', 1, x'41', '[\"cover.jpg\"]', 'aa');
         UPDATE song SET folder_fk = last_insert_rowid(), album_fk = 1;
         UPDATE album SET cover_v = 'older';",
    )
    .expect("an album versioned under the earlier order");
    while !cover_order_step(&conn).expect("versions") {}
    let read = |sql: &str| -> Option<String> { conn.query_row(sql, [], |row| row.get(0)).expect("reads") };
    assert_eq!(read("SELECT cover_v FROM album"), cover_v::album(["aa"]));
    assert_eq!(read("SELECT cover_v FROM song").as_deref(), Some("aa"));
    conn.execute("UPDATE album SET cover_v = 'set since'", [])
        .expect("changes");
    assert!(cover_order_step(&conn).expect("is done"));
    assert_eq!(read("SELECT cover_v FROM album").as_deref(), Some("set since"));
}
