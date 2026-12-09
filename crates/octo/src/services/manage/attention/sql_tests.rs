use rusqlite::{Connection, params};

use super::*;
use crate::services::own_library::schema::{self, test_db};

/// A present song read with every tag the kinds look at, a length, a picture and lyrics.
fn read_song(conn: &Connection, lib: i64, id: &str, rel: &str) -> i64 {
    let sk = test_db::add_song(conn, lib, id, rel);
    conn.execute(
        r#"UPDATE song SET read_at = 1000, title = ?2, artist = 'Artist', album = 'Album',
               album_artist = 'Artist', year = 2001, genre = 'Rock', track_number = 1,
               duration = 200, has_cover_art = 1, lyrics = '[{"lang":"eng"}]'
           WHERE sk = ?1"#,
        params![sk, format!("Song {id}")],
    )
    .expect("the song reads");
    sk
}

fn gone_song(conn: &Connection, lib: i64, id: &str, rel: &str, kind: Option<&str>) -> i64 {
    let sk = test_db::add_missing_song(conn, lib, id, rel);
    conn.execute(
        "UPDATE song SET missing_kind = ?2, title = ?3 WHERE sk = ?1",
        params![sk, kind, format!("Song {id}")],
    )
    .expect("the missing kind");
    sk
}

fn kind<'a>(found: &'a LibraryFindings, name: &str) -> &'a KindRows {
    found
        .kinds
        .iter()
        .find(|rows| rows.kind == name)
        .expect("the kind is read")
}

fn keys(rows: &KindRows) -> Vec<&str> {
    rows.items.iter().map(|item| item.key.as_str()).collect()
}

fn read(conn: &Connection) -> LibraryFindings {
    read_all(conn, &[]).expect("the kinds read")
}

/// One problem of each database kind, each on its own row.
fn planted() -> (Connection, i64) {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    gone_song(&conn, lib, "gone1", "A/B/01 Gone.flac", Some("gone"));
    let bad = read_song(&conn, lib, "bad1", "A/B/02 Bad.flac");
    conn.execute(
        "UPDATE song SET read_error = 'not a FLAC header', read_error_kind = 'permanent'
         WHERE sk = ?1",
        [bad],
    )
    .expect("unreadable");
    let tags = read_song(&conn, lib, "tags1", "A/B/03 Tags.flac");
    conn.execute("UPDATE song SET genre = '', year = 0 WHERE sk = ?1", [tags])
        .expect("missing tags");
    let short = read_song(&conn, lib, "len1", "A/B/04 Short.flac");
    conn.execute("UPDATE song SET duration = 0 WHERE sk = ?1", [short])
        .expect("no length");
    let folder = test_db::add_folder(&conn, lib, "fold1", "C/D");
    conn.execute("UPDATE folder SET lyrics = '[]' WHERE fk = ?1", [folder])
        .expect("a walked folder");
    let quiet = read_song(&conn, lib, "lyr1", "C/D/01 Quiet.flac");
    conn.execute(
        "UPDATE song SET folder_fk = ?2, lyrics = '' WHERE sk = ?1",
        [quiet, folder],
    )
    .expect("no lyrics");
    let album = test_db::add_album(&conn, lib, "alb1");
    let bare = read_song(&conn, lib, "cov1", "E/F/01 Bare.flac");
    conn.execute(
        "UPDATE song SET album_fk = ?2, has_cover_art = 0 WHERE sk = ?1",
        [bare, album],
    )
    .expect("no cover");
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)",
        params![format!("held:{lib}"), r#"{"count":3,"since_pass":7,"files":[]}"#],
    )
    .expect("held absences");
    (conn, lib)
}

#[test]
fn each_database_kind_lists_its_planted_problem_and_the_fixed_row_leaves_it() {
    let (conn, lib) = planted();
    let found = read(&conn);
    let held_key = format!("held:{lib}:7");
    let expected: [(&str, &str); 7] = [
        ("missing", "song:gone1"),
        ("unreadable", "song:bad1"),
        ("missing-tags", "song:tags1"),
        ("no-length", "song:len1"),
        ("no-lyrics", "song:lyr1"),
        ("no-cover", "album:alb1"),
        ("held", held_key.as_str()),
    ];
    for (name, key) in expected {
        let rows = kind(&found, name);
        assert_eq!(keys(rows), vec![key], "{name} lists only its planted row");
        assert_eq!(rows.total, 1, "{name} counts it");
        assert!(!rows.items[0].check.is_empty(), "{name} carries a check");
    }
    assert_eq!(kind(&found, "missing-tags").items[0].why, "Missing: year, genre.");
    assert_eq!(
        kind(&found, "missing").items[0].fixes[1]
            .ask
            .as_ref()
            .map(|ask| ask.title.as_str()),
        Some("Remove Song gone1 from the library?")
    );

    // What each fix's door leaves behind
    conn.execute_batch(
        r#"DELETE FROM song WHERE id = 'gone1';
           UPDATE song SET read_error = NULL, read_error_kind = NULL WHERE id = 'bad1';
           UPDATE song SET genre = 'Rock', year = 2001 WHERE id = 'tags1';
           UPDATE song SET duration = 180 WHERE id = 'len1';
           UPDATE song SET lyrics = '[{"lang":"eng"}]' WHERE id = 'lyr1';
           UPDATE song SET has_cover_art = 1 WHERE id = 'cov1';
           DELETE FROM meta WHERE key LIKE 'held:%';"#,
    )
    .expect("the fixes land");
    let after = read(&conn);
    for rows in &after.kinds {
        assert!(rows.items.is_empty(), "{} is clear", rows.kind);
        assert_eq!(rows.total, 0, "{} counts nothing", rows.kind);
    }
}

#[test]
fn missing_lists_gone_songs_never_trashed_or_unknown_ones() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    gone_song(&conn, lib, "a-gone", "x/1.flac", Some("gone"));
    gone_song(&conn, lib, "b-trashed", "x/2.flac", Some("trashed"));
    gone_song(&conn, lib, "c-unknown", "x/3.flac", None);
    let found = read(&conn);
    assert_eq!(keys(kind(&found, "missing")), vec!["song:a-gone"]);
    assert_eq!(kind(&found, "missing").total, 1);
}

#[test]
fn an_unwalked_folder_never_lists_no_lyrics() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let folders = [
        ("never", None),
        ("walked-empty", Some("[]")),
        ("has-sidecar", Some(r#"["01 Song"]"#)),
        ("other-sidecar", Some(r#"["02 Other"]"#)),
        ("unreadable-record", Some("not json")),
    ];
    for (n, (name, lyrics)) in folders.iter().enumerate() {
        let fk = test_db::add_folder(&conn, lib, name, name);
        conn.execute("UPDATE folder SET lyrics = ?2 WHERE fk = ?1", params![fk, lyrics])
            .expect("the folder record");
        let file = if *name == "has-sidecar" {
            "01 Song.flac"
        } else {
            "03 Third.mp3"
        };
        let sk = read_song(&conn, lib, &format!("s{n}"), &format!("{name}/{file}"));
        conn.execute(
            "UPDATE song SET folder_fk = ?2, lyrics = '' WHERE sk = ?1",
            [sk, fk],
        )
        .expect("a song without lyrics");
    }
    let found = read(&conn);
    assert_eq!(
        keys(kind(&found, "no-lyrics")),
        vec!["song:s1", "song:s3"],
        "only walked folders without the song's own lyric file"
    );
}

#[test]
fn a_kind_that_needs_a_read_skips_songs_not_read_yet() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    // Present, never read: tags, length and picture are all unknown
    let sk = test_db::add_song(&conn, lib, "unread", "u/1.flac");
    let album = test_db::add_album(&conn, lib, "alb-unread");
    conn.execute("UPDATE song SET album_fk = ?2 WHERE sk = ?1", [sk, album])
        .expect("on an album");
    let found = read(&conn);
    for name in ["missing-tags", "no-length", "no-cover", "no-lyrics"] {
        assert!(kind(&found, name).items.is_empty(), "{name} waits for a read");
    }
}

#[test]
fn counts_stay_whole_past_the_cap() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    conn.execute_batch("BEGIN").expect("begins");
    for n in 0..KIND_CAP + 2 {
        gone_song(
            &conn,
            lib,
            &format!("g{n:05}"),
            &format!("g/{n}.flac"),
            Some("gone"),
        );
    }
    conn.execute_batch("COMMIT").expect("commits");
    let found = read(&conn);
    let missing = kind(&found, "missing");
    assert_eq!(missing.items.len(), KIND_CAP);
    assert_eq!(missing.total, KIND_CAP + 2);
    assert_eq!(missing.items[0].key, "song:g00000", "key order");
}

#[test]
fn a_mark_hides_its_item_and_lifting_it_brings_it_back() {
    let (conn, _) = planted();
    let mark = Dismissal {
        kind: "missing".to_string(),
        key: "song:gone1".to_string(),
        members: None,
        by: "ana".to_string(),
        at: 9,
    };
    dismiss(&conn, &mark).expect("marks");
    let found = read(&conn);
    assert!(kind(&found, "missing").items.is_empty());
    assert_eq!(kind(&found, "missing").total, 0);
    assert_eq!(found.dismissed, vec![mark.clone()]);
    assert_eq!(
        keys(kind(&found, "unreadable")),
        vec!["song:bad1"],
        "other kinds stay"
    );
    assert!(undismiss(&conn, "missing", "song:gone1").expect("lifts"));
    assert!(
        !undismiss(&conn, "missing", "song:gone1").expect("lifts"),
        "only once"
    );
    assert_eq!(keys(kind(&read(&conn), "missing")), vec!["song:gone1"]);
}

#[test]
fn facts_tell_live_trashed_and_unknown_ids_apart() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let sk = read_song(&conn, lib, "here", "h/1.flac");
    conn.execute(
        "UPDATE song SET size = 10, mtime_ns = 2000000000 WHERE sk = ?1",
        [sk],
    )
    .expect("file facts");
    gone_song(&conn, lib, "binned", "h/2.flac", Some("trashed"));
    let ids = ["here", "binned", "nobody"].map(String::from);
    let found = read_all(&conn, &ids).expect("reads");
    let here = found.facts["here"];
    assert!(here.live());
    assert_eq!((here.size, here.mtime_ns), (10, 2_000_000_000));
    assert!(found.facts["binned"].trashed && !found.facts["binned"].live());
    assert!(!found.facts.contains_key("nobody"));
}

#[tokio::test]
async fn marks_survive_a_restart() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = dir.path().join("library.db");
    let mark = Dismissal {
        kind: "duplicates".to_string(),
        key: "dup:a,b".to_string(),
        members: Some("a,b".to_string()),
        by: "ana".to_string(),
        at: 42,
    };
    let store = octo_store::Store::open(path.clone(), schema::schema()).expect("the store starts");
    store.opened().await.expect("the store opens");
    let written = mark.clone();
    store
        .write(move |ctx| {
            dismiss(ctx, &written)?;
            Ok(())
        })
        .await
        .expect("the mark is written");
    store.close().await;

    let again = octo_store::Store::open(path, schema::schema()).expect("the store starts again");
    again.opened().await.expect("the store opens again");
    let read_back = again.read(dismissed).await.expect("reads");
    assert_eq!(read_back, vec![mark]);
    again.close().await;
}

#[test]
fn held_items_stand_in_key_order_past_library_nine() {
    let conn = test_db::conn();
    conn.execute_batch(
        r#"INSERT INTO library (lib, name, root, created_utc) VALUES
               (9, 'Nine', x'2f6e696e65', 0), (10, 'Ten', x'2f74656e', 0);
           INSERT INTO meta (key, value) VALUES
               ('held:9', '{"count":1,"since_pass":7,"files":[]}'),
               ('held:10', '{"count":2,"since_pass":7,"files":[]}');"#,
    )
    .expect("two libraries hold songs");
    let found = read(&conn);
    assert_eq!(keys(kind(&found, "held")), vec!["held:10:7", "held:9:7"]);
}

#[test]
fn an_unreadable_song_with_no_error_text_still_reads_as_a_sentence() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let sk = read_song(&conn, lib, "blank", "b/1.flac");
    conn.execute(
        "UPDATE song SET read_error = '  ', read_error_kind = 'permanent' WHERE sk = ?1",
        [sk],
    )
    .expect("an empty error");
    let found = read(&conn);
    assert_eq!(kind(&found, "unreadable").items[0].why, words::UNREADABLE_WHY);
}

#[test]
fn still_listed_reads_one_song_against_its_kind() {
    let (conn, _) = planted();
    assert!(still_listed(&conn, "unreadable", "bad1").expect("reads"));
    assert!(still_listed(&conn, "no-length", "len1").expect("reads"));
    assert!(
        !still_listed(&conn, "no-length", "bad1").expect("reads"),
        "another kind's song"
    );
    conn.execute("UPDATE song SET duration = 180 WHERE id = 'len1'", [])
        .expect("a length");
    assert!(!still_listed(&conn, "no-length", "len1").expect("reads"), "fixed");
    assert!(
        !still_listed(&conn, "held", "len1").expect("reads"),
        "not a song kind"
    );
}

#[test]
fn song_paths_join_the_library_root_in_the_order_asked() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    conn.execute(
        "UPDATE library SET root = CAST('/music/' AS BLOB) WHERE lib = ?1",
        [lib],
    )
    .expect("a root");
    read_song(&conn, lib, "p1", "A/1.flac");
    read_song(&conn, lib, "p2", "B/2.flac");
    gone_song(&conn, lib, "p3", "C/3.flac", Some("gone"));
    let ids = ["p2", "p3", "p1", "nobody"].map(String::from);
    assert_eq!(
        song_paths(&conn, &ids).expect("reads"),
        vec!["/music/B/2.flac".to_string(), "/music/A/1.flac".to_string()]
    );
}
