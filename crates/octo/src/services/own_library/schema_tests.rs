use std::path::Path;

use octo_library::ids::encode;
use octo_library::{ArtistCredit, LibPath, SongFacts};
use rusqlite::{Connection, params, params_from_iter};

use super::*;
use crate::services::own_library::facts_sql::{
    SONG_FACT_COLUMNS, assignments_sql, columns_sql, song_fact_values, song_facts_from_row,
};
use crate::services::own_library::kinds::{
    CreatedSource, IdOrigin, MoveKind, PairingOutcome, PassKind, ReadErrorKind, Taint, WrittenKind,
};
use crate::services::own_library::meta::{self, NONE_FLAG_TEXT, WitnessSet, keys};

fn id(n: u8) -> String {
    let mut bytes = [0u8; 16];
    bytes[15] = n;
    encode(bytes)
}

fn hits(conn: &Connection, query: &str) -> Vec<i64> {
    let mut statement = conn
        .prepare("SELECT rowid FROM song_fts WHERE song_fts MATCH ?1 ORDER BY rowid")
        .expect("prepares");
    statement
        .query_map([query], |row| row.get(0))
        .expect("queries")
        .collect::<Result<_, _>>()
        .expect("reads")
}

/// FTS5's own check that the index matches the song table.
fn index_matches(conn: &Connection) {
    conn.execute(
        "INSERT INTO song_fts(song_fts, rank) VALUES ('integrity-check', 1)",
        [],
    )
    .expect("the search index matches the song table");
}

#[test]
fn the_search_index_follows_inserts_renames_and_deletes() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let sk = test_db::add_song(&conn, lib, &id(1), "Beyoncé/Halo.flac");
    conn.execute(
        "UPDATE song SET title = 'Halo', artist = 'Beyoncé', album = 'I Am... Sasha Fierce'
         WHERE sk = ?1",
        [sk],
    )
    .expect("tags");
    index_matches(&conn);
    assert_eq!(hits(&conn, "halo"), vec![sk]);
    assert_eq!(hits(&conn, "beyonce"), vec![sk]);
    assert_eq!(hits(&conn, "BEYONCÉ"), vec![sk]);
    assert_eq!(hits(&conn, "sasha"), vec![sk]);

    conn.execute("UPDATE song SET title = 'Crazy in Love' WHERE sk = ?1", [sk])
        .expect("renames");
    index_matches(&conn);
    assert!(hits(&conn, "halo").is_empty());
    assert_eq!(hits(&conn, "crazy"), vec![sk]);

    conn.execute(
        "UPDATE song SET rel_path = ?1, last_rel_path = ?1, size = 9 WHERE sk = ?2",
        params![b"Beyonce/Crazy.flac".as_slice(), sk],
    )
    .expect("moves");
    index_matches(&conn);
    assert_eq!(hits(&conn, "crazy"), vec![sk]);

    let other = test_db::add_song(&conn, lib, &id(2), "x.flac");
    conn.execute("UPDATE song SET album_artist = 'Beyoncé' WHERE sk = ?1", [other])
        .expect("tags");
    assert_eq!(hits(&conn, "beyonce"), vec![sk, other]);

    conn.execute("DELETE FROM song WHERE sk = ?1", [sk])
        .expect("deletes");
    index_matches(&conn);
    assert!(hits(&conn, "crazy").is_empty());
    assert_eq!(hits(&conn, "beyonce"), vec![other]);
}

fn sample_facts() -> SongFacts {
    SongFacts {
        title: "Halo".to_owned(),
        album: "I Am... Sasha Fierce".to_owned(),
        artist: "Beyoncé".to_owned(),
        artist_id: id(3),
        album_artist: "Beyoncé".to_owned(),
        album_artist_id: id(3),
        has_cover_art: true,
        track_number: 3,
        disc_number: 1,
        disc_subtitle: "I Am".to_owned(),
        year: 2008,
        date: "2008-11-12".to_owned(),
        original_year: 2008,
        original_date: "2008".to_owned(),
        release_year: 2009,
        release_date: "2009-01-01".to_owned(),
        suffix: "flac".to_owned(),
        duration: 261.4,
        bit_rate: 1011,
        sample_rate: 44_100,
        bit_depth: Some(16),
        channels: 2,
        codec: "FLAC".to_owned(),
        genre: "Pop".to_owned(),
        sort_title: "Halo".to_owned(),
        order_title: "halo".to_owned(),
        order_album_name: "i am sasha fierce".to_owned(),
        compilation: false,
        comment: "c".to_owned(),
        lyrics: r#"[{"lang":"eng","line":[{"value":"x"}],"synced":false}]"#.to_owned(),
        bpm: None,
        explicit_status: "c".to_owned(),
        mbz_recording_id: "rec".to_owned(),
        rg_track_gain: Some(-7.25),
        rg_track_peak: Some(0.988),
        tags: [("genre".to_owned(), vec!["Pop".to_owned(), "R&B".to_owned()])].into(),
        track_pid: id(4),
        album_id: id(5),
        genres: vec!["Pop".to_owned()],
        credits: vec![ArtistCredit {
            role: "artist".to_owned(),
            name: "Beyoncé".to_owned(),
            ..ArtistCredit::default()
        }],
        ..SongFacts::default()
    }
}

#[test]
fn the_schema_applies_in_one_transaction_and_reopens_clean() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library.db");
    let facts = sample_facts();
    let sk = {
        let conn = Connection::open(&path).expect("opens");
        test_db::apply(&conn);
        let lib = test_db::add_library(&conn);
        let sk = test_db::add_song(&conn, lib, &id(1), "Beyoncé/Halo.flac");
        let mut values = song_fact_values(&facts);
        assert_eq!(values.len(), SONG_FACT_COLUMNS.len());
        values.push(rusqlite::types::Value::Integer(sk));
        let sql = format!(
            "UPDATE song SET {} WHERE sk = ?{}",
            assignments_sql(SONG_FACT_COLUMNS, 1),
            SONG_FACT_COLUMNS.len() + 1
        );
        conn.execute(&sql, params_from_iter(values))
            .expect("writes facts");
        conn.close().map_err(|(_, error)| error).expect("closes");
        sk
    };
    let conn = Connection::open(&path).expect("reopens");
    conn.pragma_update(None, "foreign_keys", true)
        .expect("foreign keys on");
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .expect("checks");
    assert_eq!(check, "ok");
    let dangling: i64 = conn
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .expect("checks");
    assert_eq!(dangling, 0);
    for table in [
        "library",
        "folder",
        "artist",
        "album",
        "song",
        "song_alias",
        "album_alias",
        "artist_alias",
        "album_moved",
        "song_artist",
        "genre",
        "song_genre",
        "album_genre",
        "pass_open",
        "pass_pending",
        "octo_written",
        "pairing",
        "pending_move",
        "report",
        "song_fts",
        "album_fts",
        "artist_fts",
        "smart_playlist_seen",
    ] {
        let found: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get(0),
            )
            .expect("looks");
        assert_eq!(found, 1, "{table}");
    }
    let triggers: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'trigger'",
            [],
            |row| row.get(0),
        )
        .expect("counts");
    assert_eq!(triggers, 27);
    let sql = format!(
        "SELECT {} FROM song WHERE sk = ?1",
        columns_sql(SONG_FACT_COLUMNS)
    );
    let back = conn
        .query_row(&sql, [sk], |row| song_facts_from_row(row, 0))
        .expect("reads facts");
    let mut expected = facts;
    expected.genres.clear();
    expected.credits.clear();
    assert_eq!(back, expected);
    assert_eq!(
        meta::get(&conn, &keys::witnesses(1)).expect("reads").as_deref(),
        Some("[]")
    );
    conn.close().map_err(|(_, error)| error).expect("closes");
    assert_eq!(schema().version, SCHEMA_VERSION);
    assert_eq!(schema().migrations.len(), SCHEMA_VERSION as usize);
}

#[test]
fn every_update_moves_a_rows_generation_unless_it_sets_one() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let sk = test_db::add_song(&conn, lib, &id(1), "a.flac");
    let generation = |conn: &Connection| -> i64 {
        conn.query_row("SELECT generation FROM song WHERE sk = ?1", [sk], |row| {
            row.get(0)
        })
        .expect("reads")
    };
    assert_eq!(generation(&conn), 0);
    conn.execute("UPDATE song SET size = 10 WHERE sk = ?1", [sk])
        .expect("updates");
    assert_eq!(generation(&conn), 1);
    conn.execute(
        "UPDATE song SET taint = 'seen', taint_pass = 3 WHERE sk = ?1",
        [sk],
    )
    .expect("taints");
    assert_eq!(generation(&conn), 2);
    conn.execute("UPDATE song SET generation = 7 WHERE sk = ?1", [sk])
        .expect("sets");
    assert_eq!(generation(&conn), 7);
}

#[test]
fn the_none_flag_clears_on_the_first_present_row_only() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let flag = |conn: &Connection| meta::get(conn, &keys::witnesses(lib)).expect("reads");
    assert_eq!(flag(&conn).as_deref(), Some(NONE_FLAG_TEXT));
    let gone = test_db::add_missing_song(&conn, lib, &id(1), "old.flac");
    assert_eq!(flag(&conn).as_deref(), Some(NONE_FLAG_TEXT));
    test_db::add_song(&conn, lib, &id(2), "a.flac");
    assert_eq!(flag(&conn).as_deref(), Some("[]"));
    meta::set_witnesses(&conn, lib, &WitnessSet::NoneFlag).expect("sets");
    conn.execute(
        "UPDATE song SET missing_since = NULL, rel_path = last_rel_path WHERE sk = ?1",
        [gone],
    )
    .expect("revives");
    assert_eq!(flag(&conn).as_deref(), Some("[]"));
    meta::set(
        &conn,
        &keys::witnesses(lib),
        r#"[{"path":"a.flac","size":1,"mtime_ns":2}]"#,
    )
    .expect("sets");
    test_db::add_song(&conn, lib, &id(3), "b.flac");
    assert_eq!(
        flag(&conn).as_deref(),
        Some(r#"[{"path":"a.flac","size":1,"mtime_ns":2}]"#)
    );
}

#[test]
fn reports_keep_the_last_fifty_of_each_kind() {
    let conn = test_db::conn();
    for n in 0..55 {
        conn.execute(
            "INSERT INTO report (kind, created_utc, body) VALUES ('parity', ?1, '{}')",
            [n],
        )
        .expect("reports");
    }
    for n in 0..3 {
        conn.execute(
            "INSERT INTO report (kind, created_utc, body) VALUES ('version', ?1, '{}')",
            [n],
        )
        .expect("reports");
    }
    assert_eq!(
        test_db::count(&conn, "SELECT COUNT(*) FROM report WHERE kind = 'parity'"),
        50
    );
    assert_eq!(
        test_db::count(&conn, "SELECT MIN(created_utc) FROM report WHERE kind = 'parity'"),
        5
    );
    assert_eq!(
        test_db::count(&conn, "SELECT COUNT(*) FROM report WHERE kind = 'version'"),
        3
    );
}

#[test]
fn paths_and_states_are_checked_by_the_schema() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let sk = test_db::add_song(&conn, lib, &id(1), "a.flac");
    let duplicate = conn.execute(
        "INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, birth_utc, created_utc,
             created_source, updated_utc)
         VALUES (?1, 'minted', ?2, ?3, ?3, 1, 1, 'birth', 1)",
        params![id(2), lib, b"a.flac".as_slice()],
    );
    assert!(duplicate.is_err(), "two present rows on one path");
    test_db::add_missing_song(&conn, lib, &id(3), "a.flac");
    test_db::add_missing_song(&conn, lib, &id(4), "a.flac");
    for bad in [
        "UPDATE song SET taint = 'bogus', taint_pass = 1 WHERE sk = ?1",
        "UPDATE song SET taint = 'seen' WHERE sk = ?1",
        "UPDATE song SET missing_since = 5 WHERE sk = ?1",
        "UPDATE song SET read_error = 'x' WHERE sk = ?1",
        "UPDATE song SET racy = 2 WHERE sk = ?1",
        "UPDATE song SET size = 'big' WHERE sk = ?1",
    ] {
        assert!(conn.execute(bad, [sk]).is_err(), "{bad}");
    }
}

#[test]
fn released_claims_pass_marks_and_pairing_libraries_are_checked_by_the_schema() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let sk = test_db::add_missing_song(&conn, lib, &id(1), "a.flac");
    let released: i64 = conn
        .query_row("SELECT claim_released FROM song WHERE sk = ?1", [sk], |row| {
            row.get(0)
        })
        .expect("reads");
    assert_eq!(
        released, 0,
        "a missing row holds its claim until a move releases it"
    );
    conn.execute("UPDATE song SET claim_released = 1 WHERE sk = ?1", [sk])
        .expect("releases");
    assert!(
        conn.execute("UPDATE song SET claim_released = 2 WHERE sk = ?1", [sk])
            .is_err()
    );
    let no_mark = conn.execute(
        "INSERT INTO pending_move (lib, sks, from_path, to_path, kind, at_utc)
         VALUES (?1, '[1]', x'61', x'62', 'move', 1)",
        [lib],
    );
    assert!(no_mark.is_err(), "an intent records its pass mark");
    conn.execute(
        "INSERT INTO pending_move (lib, sks, from_path, to_path, kind, pass_mark, at_utc)
         VALUES (?1, '[1]', x'61', x'62', 'move', 0, 1)",
        [lib],
    )
    .expect("an intent with its mark");
    let no_lib = conn.execute(
        "INSERT INTO pairing (sk, octo_id, pass, at_utc) VALUES (?1, ?2, 1, 1)",
        params![sk, id(1)],
    );
    assert!(no_lib.is_err(), "a pairing row names its library");
    let other_lib = conn.execute(
        "INSERT INTO pairing (lib, sk, octo_id, pass, at_utc) VALUES (?1, ?2, ?3, 1, 1)",
        params![lib + 1, sk, id(1)],
    );
    assert!(other_lib.is_err(), "a pairing row's library exists");
    conn.execute(
        "INSERT INTO pairing (lib, sk, octo_id, pass, at_utc) VALUES (?1, ?2, ?3, 1, 1)",
        params![lib, sk, id(1)],
    )
    .expect("a pairing row under its library");
}

#[test]
fn every_named_value_is_one_its_column_allows() {
    let mut conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let sk = test_db::add_song(&conn, lib, &id(1), "a.flac");
    test_db::add_album(&conn, lib, &id(2));
    conn.execute(
        "INSERT INTO pass_open (lib, pass, kind, started_utc) VALUES (?1, 1, 'whole', 1)",
        [lib],
    )
    .expect("a pass");
    conn.execute(
        "INSERT INTO octo_written (lib, rel_path, proof_epoch, kind, at_utc)
         VALUES (?1, x'61', 1, 'placed', 1)",
        [lib],
    )
    .expect("a placement");
    conn.execute(
        "INSERT INTO pairing (lib, sk, octo_id, pass, at_utc) VALUES (?1, ?2, ?3, 1, 1)",
        params![lib, sk, id(1)],
    )
    .expect("a pairing row");
    conn.execute(
        "INSERT INTO pending_move (lib, sks, from_path, to_path, kind, pass_mark, at_utc)
         VALUES (?1, '[1]', x'61', x'62', 'move', 0, 1)",
        [lib],
    )
    .expect("an intent");
    let checks: [(&str, Vec<&str>); 9] = [
        (
            "UPDATE song SET taint = ?1, taint_pass = 1",
            Taint::ALL.iter().map(|value| value.name()).collect(),
        ),
        (
            "UPDATE song SET read_error = 'x', read_error_kind = ?1",
            ReadErrorKind::ALL.iter().map(|value| value.name()).collect(),
        ),
        (
            "UPDATE song SET created_source = ?1",
            CreatedSource::ALL.iter().map(|value| value.name()).collect(),
        ),
        (
            "UPDATE song SET id_source = ?1",
            IdOrigin::ALL.iter().map(|value| value.name()).collect(),
        ),
        (
            "UPDATE album SET created_source = ?1",
            CreatedSource::ALL.iter().map(|value| value.name()).collect(),
        ),
        (
            "UPDATE pass_open SET kind = ?1",
            PassKind::ALL.iter().map(|value| value.name()).collect(),
        ),
        (
            "UPDATE octo_written SET kind = ?1",
            WrittenKind::ALL.iter().map(|value| value.name()).collect(),
        ),
        (
            "UPDATE pairing SET outcome = ?1",
            PairingOutcome::ALL.iter().map(|value| value.name()).collect(),
        ),
        (
            "UPDATE pending_move SET kind = ?1",
            MoveKind::ALL.iter().map(|value| value.name()).collect(),
        ),
    ];
    for (sql, names) in checks {
        // Each value goes into its own column in a savepoint, rolled back when it drops; a value
        // the column does not name is refused.
        for name in names.into_iter().chain(["not-a-named-value"]) {
            let savepoint = conn.savepoint().expect("a savepoint");
            let written = savepoint.execute(sql, [name]);
            assert_eq!(
                written.is_ok(),
                name != "not-a-named-value",
                "{sql} with {name}: {written:?}"
            );
            drop(savepoint);
        }
    }
}

#[test]
fn a_present_row_that_changes_library_clears_the_none_flag() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let other = meta::create_library(&conn, "Parked", Path::new("/old"), 1, &LibPath::root(), 1_000)
        .expect("the second library");
    let flag = |lib: i64| meta::get(&conn, &keys::witnesses(lib)).expect("reads");
    let present = test_db::add_song(&conn, lib, &id(1), "a.flac");
    let gone = test_db::add_missing_song(&conn, lib, &id(2), "b.flac");
    assert_eq!(flag(other).as_deref(), Some(NONE_FLAG_TEXT));
    conn.execute("UPDATE song SET lib = ?1 WHERE sk = ?2", params![other, gone])
        .expect("moves a missing row");
    assert_eq!(
        flag(other).as_deref(),
        Some(NONE_FLAG_TEXT),
        "a missing row is no present row"
    );
    conn.execute("UPDATE song SET lib = ?1 WHERE sk = ?2", params![other, present])
        .expect("moves a present row");
    assert_eq!(flag(other).as_deref(), Some("[]"));
}

/// The plan SQLite picks for `sql`, one detail line per step. Every parameter is bound to 1, since the plan needs a
/// value for each and does not depend on which.
fn plan(conn: &Connection, sql: &str) -> String {
    let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).expect("plans");
    let values = std::iter::repeat_n(1_i64, statement.parameter_count());
    statement
        .query_map(params_from_iter(values), |row| row.get::<_, String>(3))
        .expect("plans")
        .collect::<Result<Vec<_>, _>>()
        .expect("reads")
        .join("; ")
}

#[test]
fn an_artists_album_count_reads_only_its_own_albums_and_songs() {
    let conn = test_db::conn();
    let count =
        crate::services::library_server::query::artist_album_count_sql("a.lib IN (1)", "s.lib IN (1)");
    let found = plan(
        &conn,
        &format!("SELECT ar.id, {count} FROM artist ar WHERE ar.missing_since IS NULL"),
    );
    assert!(
        found.contains("album_album_artist"),
        "album artists are not read by index: {found}"
    );
    assert!(
        found.contains("song_artist_artist"),
        "an artist's songs are not read by index: {found}"
    );
    assert!(
        !found
            .split("; ")
            .any(|step| step == "SCAN a" || step.starts_with("SCAN a ")),
        "every album is walked per artist: {found}"
    );
}

#[test]
fn the_scheduler_and_reconcile_queries_use_their_partial_indexes() {
    let conn = test_db::conn();
    let cases: [(&str, &[&str]); 5] = [
        (
            "SELECT mtime_ns, read_at FROM song
             WHERE lib = ?1 AND rel_path IS NOT NULL AND racy = 1 AND read_at IS NOT NULL",
            &["song_racy"],
        ),
        (
            "SELECT EXISTS (SELECT 1 FROM song WHERE lib = ?1 AND rel_path IS NOT NULL
                 AND read_error_kind = 'deadline')",
            &["song_deadline"],
        ),
        (
            "SELECT sk FROM song WHERE lib = ?1 AND rel_path IS NULL AND track_pid != '' ORDER BY sk",
            &["song_gone"],
        ),
        (
            "SELECT sk FROM song WHERE lib = ?1 AND rel_path IS NULL ORDER BY sk",
            &["song_gone"],
        ),
        (
            "SELECT sk FROM song WHERE lib = ?1 AND rel_path IS NULL AND track_pid = ?2 ORDER BY sk",
            &["song_gone", "song_track_pid"],
        ),
    ];
    for (sql, indexes) in cases {
        let plan = plan(&conn, sql);
        assert!(
            indexes
                .iter()
                .any(|index| plan.contains(&format!("INDEX {index}"))),
            "{sql}: {plan}"
        );
    }
}

#[test]
fn pairing_rows_stay_bounded_when_nothing_reads_them() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let sk = test_db::add_song(&conn, lib, &id(1), "a.flac");
    let rows = |conn: &Connection| test_db::count(conn, "SELECT COUNT(*) FROM pairing");
    assert!(
        meta::pairing_followed(&conn).expect("reads"),
        "a new store writes pairing rows"
    );
    for pass in 1..=3 {
        conn.execute(
            "INSERT INTO pairing (lib, sk, octo_id, pass, at_utc) VALUES (?1, ?2, ?3, ?4, 1)",
            params![lib, sk, id(1), pass],
        )
        .expect("a pairing row");
    }
    assert_eq!(rows(&conn), 3);
    meta::set_pairing_followed(&conn, false).expect("turns off");
    assert!(!meta::pairing_followed(&conn).expect("reads"));
    assert_eq!(rows(&conn), 0, "the rows nothing will read are dropped");
    meta::set_pairing_followed(&conn, false).expect("stays off");
    assert_eq!(rows(&conn), 0);
    meta::set_pairing_followed(&conn, true).expect("turns on");
    assert!(meta::pairing_followed(&conn).expect("reads"));
    assert_eq!(meta::get(&conn, keys::PAIRING_OFF).expect("reads"), None);
}

fn index_count(conn: &Connection, name: &str) -> i64 {
    conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
        [name],
        |row| row.get(0),
    )
    .expect("counts")
}

fn column_names(conn: &Connection, table: &str) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT name FROM pragma_table_info(?1)")
        .expect("prepares");
    stmt.query_map([table], |row| row.get::<_, String>(0))
        .expect("reads")
        .collect::<Result<Vec<_>, _>>()
        .expect("names")
}

fn query_plan(conn: &Connection, sql: &str) -> String {
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).expect("plans");
    stmt.query_map([], |row| row.get::<_, String>(3))
        .expect("reads")
        .collect::<Result<Vec<_>, _>>()
        .expect("details")
        .join("\n")
}

#[test]
fn v2_adds_its_tables_columns_and_indexes() {
    let conn = test_db::conn();
    for (table, column) in [
        ("pending_move", "to_lib"),
        ("pending_move", "sources"),
        ("song", "missing_kind"),
        ("song", "cover_v"),
        ("album", "cover_v"),
        ("folder", "lyrics"),
        ("folder", "cover_v"),
        ("id_leaving", "n"),
        ("id_merge", "target_seq"),
        ("id_merge", "carried"),
        ("purge_log", "cleaned"),
    ] {
        assert!(
            column_names(&conn, table).iter().any(|name| name == column),
            "{table}.{column} is missing"
        );
    }
    for index in [
        "id_leaving_to",
        "id_merge_open",
        "purge_log_open",
        "song_title_lower",
        "song_album_lower",
        "song_artist_lower",
        "song_albumartist_lower",
        "song_year",
        "song_created",
        "song_duration",
        "album_name_lower",
        "album_artist_lower",
        "album_year",
        "album_created",
        "album_duration",
        "artist_name_lower",
        "artist_created",
        "song_inode",
    ] {
        assert_eq!(index_count(&conn, index), 1, "{index} is missing");
    }
    assert!(
        schema()
            .migrations
            .iter()
            .any(|migration| migration.to_version == 2)
    );
}

#[test]
fn v2_sorted_pages_read_their_index_and_never_sort_in_memory() {
    let conn = test_db::conn();
    for (sql, index) in [
        (
            "SELECT id FROM song ORDER BY lower(title), id LIMIT 50",
            "song_title_lower",
        ),
        (
            "SELECT id FROM song ORDER BY lower(album), id LIMIT 50",
            "song_album_lower",
        ),
        (
            "SELECT id FROM song ORDER BY lower(artist), id LIMIT 50",
            "song_artist_lower",
        ),
        (
            "SELECT id FROM song ORDER BY lower(album_artist), id LIMIT 50",
            "song_albumartist_lower",
        ),
        ("SELECT id FROM song ORDER BY year, id LIMIT 50", "song_year"),
        (
            "SELECT id FROM song ORDER BY created_utc, id LIMIT 50",
            "song_created",
        ),
        (
            "SELECT id FROM song ORDER BY duration, id LIMIT 50",
            "song_duration",
        ),
        (
            "SELECT id FROM album ORDER BY lower(name), id LIMIT 50",
            "album_name_lower",
        ),
        (
            "SELECT id FROM album ORDER BY lower(album_artist), id LIMIT 50",
            "album_artist_lower",
        ),
        (
            "SELECT id FROM album ORDER BY max_year, id LIMIT 50",
            "album_year",
        ),
        (
            "SELECT id FROM album ORDER BY created_utc, id LIMIT 50",
            "album_created",
        ),
        (
            "SELECT id FROM album ORDER BY duration, id LIMIT 50",
            "album_duration",
        ),
        (
            "SELECT id FROM artist ORDER BY lower(name), id LIMIT 50",
            "artist_name_lower",
        ),
        (
            "SELECT id FROM artist ORDER BY created_utc, id LIMIT 50",
            "artist_created",
        ),
    ] {
        let found = query_plan(&conn, sql);
        assert!(found.contains(index), "{sql} does not read {index}: {found}");
        assert!(!found.contains("TEMP B-TREE"), "{sql} sorts in memory: {found}");
    }
}

#[test]
fn v2_present_rows_with_one_file_id_are_found_by_the_inode_index() {
    let conn = test_db::conn();
    let found = query_plan(
        &conn,
        "SELECT lib, rel_path FROM song WHERE dev = 7 AND ino = 9 AND rel_path IS NOT NULL",
    );
    assert!(
        found.contains("song_inode"),
        "the file id lookup does not read song_inode: {found}"
    );
    assert!(
        found.contains("SEARCH"),
        "the file id lookup scans the table: {found}"
    );
}

#[test]
fn v2_fts_update_runs_only_when_its_text_changes_and_still_indexes_new_text() {
    let conn = test_db::conn();
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'song_fts_update'",
            [],
            |row| row.get(0),
        )
        .expect("the trigger");
    assert!(sql.contains("WHEN OLD.title IS NOT NEW.title"), "{sql}");
    assert!(sql.contains("OLD.album_artist IS NOT NEW.album_artist"), "{sql}");
    let lib = test_db::add_library(&conn);
    let sk = test_db::add_song(&conn, lib, &id(1), "a/one.flac");
    conn.execute("UPDATE song SET title = 'Blue Moon' WHERE sk = ?1", [sk])
        .expect("titled");
    conn.execute(
        "UPDATE song SET title = 'Blue Moon', size = 10 WHERE sk = ?1",
        [sk],
    )
    .expect("same title, new size");
    conn.execute("UPDATE song SET title = 'Red Sun' WHERE sk = ?1", [sk])
        .expect("renamed");
    let hits = |term: &str| {
        conn.query_row(
            "SELECT count(*) FROM song_fts WHERE song_fts MATCH ?1",
            [term],
            |row| row.get::<_, i64>(0),
        )
        .expect("searches")
    };
    assert_eq!(hits("red"), 1);
    assert_eq!(hits("blue"), 0);
}

#[test]
fn v2_upgrades_a_v1_library_and_keeps_its_rows() {
    let conn = Connection::open_in_memory().expect("opens");
    conn.pragma_update(None, "foreign_keys", true)
        .expect("foreign keys on");
    conn.execute_batch(&format!("BEGIN;\n{}\n{SCHEMA_V1}\nCOMMIT;", test_db::META_DDL))
        .expect("v1 applies");
    let lib = test_db::add_library(&conn);
    test_db::add_song(&conn, lib, &id(1), "a/one.flac");
    test_db::add_folder(&conn, lib, &id(2), "a");
    conn.execute(
        "INSERT INTO pending_move (lib, sks, from_path, to_path, kind, pass_mark, at_utc)
         VALUES (?1, '[1]', x'61', x'62', 'move', 1, 1)",
        [lib],
    )
    .expect("an intent");
    conn.execute_batch(&format!("BEGIN;\n{SCHEMA_V2}\nCOMMIT;"))
        .expect("v2 applies over v1");
    assert_eq!(
        test_db::count(
            &conn,
            "SELECT count(*) FROM song WHERE missing_kind IS NULL AND cover_v IS NULL"
        ),
        1
    );
    assert_eq!(
        test_db::count(&conn, "SELECT count(*) FROM folder WHERE lyrics IS NULL"),
        1
    );
    assert_eq!(
        test_db::count(
            &conn,
            "SELECT count(*) FROM pending_move WHERE to_lib IS NULL AND sources IS NULL"
        ),
        1
    );
    let refused = conn.execute("UPDATE song SET missing_kind = 'lost' WHERE lib = ?1", [lib]);
    assert!(refused.is_err(), "missing_kind takes only gone or trashed");
}

#[test]
fn v3_adds_the_run_tables_and_their_indexes() {
    let conn = test_db::conn();
    assert_eq!(
        column_names(&conn, "edit_run"),
        [
            "run",
            "kind",
            "state",
            "label",
            "started_by",
            "target_run",
            "set_json",
            "total",
            "big",
            "stop",
            "created_at",
            "started_at",
            "finished_at",
            "undone_by",
        ]
    );
    assert_eq!(
        column_names(&conn, "edit_file"),
        [
            "pk",
            "run",
            "seq",
            "role",
            "sk",
            "song_id",
            "lib",
            "rel_path",
            "target",
            "group_item",
            "stamp",
            "state",
            "tier",
            "step",
            "old_dev",
            "old_ino",
            "new_dev",
            "new_ino",
            "size",
            "repoint",
            "notify",
            "before",
            "after",
            "message",
            "error_kind",
            "trash_path",
            "changed",
            "at",
            "intent",
            "undo_of",
        ]
    );
    for index in [
        "edit_run_recent",
        "edit_run_open",
        "edit_file_run",
        "edit_file_open",
        "edit_file_song",
        "edit_file_undo_of",
    ] {
        assert_eq!(index_count(&conn, index), 1, "{index} is missing");
    }
    assert!(schema().version >= 3);
    assert!(
        schema()
            .migrations
            .iter()
            .any(|migration| migration.to_version == 3 && migration.sql == SCHEMA_V3)
    );
    let triggers = test_db::count(&conn, "SELECT count(*) FROM sqlite_schema WHERE type = 'trigger'");
    assert_eq!(
        triggers, 27,
        "v3 adds no trigger: 21 before it, and v7's six for album and artist search"
    );
}

fn v3_run(conn: &Connection, run: &str) {
    conn.execute(
        "INSERT INTO edit_run (run, kind, state, label, started_by, created_at)
         VALUES (?1, 'edit', 'queued', 'Change 2 songs', 'ann', 1000)",
        [run],
    )
    .expect("the run row");
}

#[test]
fn v3_refuses_unknown_kinds_states_roles_and_tiers() {
    let conn = test_db::conn();
    let bad_runs = [
        "INSERT INTO edit_run (run, kind, state, label, started_by, created_at)
         VALUES ('r1', 'rename', 'queued', 'x', 'ann', 1)",
        "INSERT INTO edit_run (run, kind, state, label, started_by, created_at)
         VALUES ('r1', 'edit', 'paused', 'x', 'ann', 1)",
        "INSERT INTO edit_run (run, kind, state, label, started_by, big, created_at)
         VALUES ('r1', 'edit', 'queued', 'x', 'ann', 2, 1)",
    ];
    for sql in bad_runs {
        assert!(conn.execute(sql, []).is_err(), "accepted: {sql}");
    }
    v3_run(&conn, "r1");
    let bad_files = [
        "INSERT INTO edit_file (run, seq, role, state) VALUES ('r1', 0, 'copy', 'queued')",
        "INSERT INTO edit_file (run, seq, role, state) VALUES ('r1', 0, 'song', 'waiting')",
        "INSERT INTO edit_file (run, seq, role, state, tier) VALUES ('r1', 0, 'song', 'intent', 'fast')",
        "INSERT INTO edit_file (run, seq, role, state, step) VALUES ('r1', 0, 'song', 'intent', 'written')",
        "INSERT INTO edit_file (run, seq, role, state, target) VALUES ('r1', 0, 'song', 'queued', 'disk')",
        "INSERT INTO edit_file (run, seq, role, state) VALUES ('r1', 0, 'member_copy', 'queued')",
        "INSERT INTO edit_file (run, seq, role, state) VALUES ('nobody', 0, 'song', 'queued')",
    ];
    for sql in bad_files {
        assert!(conn.execute(sql, []).is_err(), "accepted: {sql}");
    }
    conn.execute(
        "INSERT INTO edit_file (run, seq, role, state, tier, step) VALUES ('r1', 0, 'song', 'intent', 'region', 'begun')",
        [],
    )
    .expect("a good file row");
}

#[test]
fn v3_files_go_with_their_run() {
    let conn = test_db::conn();
    v3_run(&conn, "r1");
    v3_run(&conn, "r2");
    conn.execute(
        "INSERT INTO edit_file (run, seq, role, state, target) VALUES ('r1', 0, 'pool', 'queued', 'pool')",
        [],
    )
    .expect("the pool row");
    let pool = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO edit_file (run, seq, role, state, group_item) VALUES ('r1', 1, 'member_copy', 'queued', ?1)",
        [pool],
    )
    .expect("the member copy row");
    conn.execute(
        "INSERT INTO edit_file (run, seq, role, state) VALUES ('r2', 0, 'song', 'queued')",
        [],
    )
    .expect("the other run's row");
    conn.execute("DELETE FROM edit_run WHERE run = 'r1'", [])
        .expect("the run goes");
    assert_eq!(
        test_db::count(&conn, "SELECT count(*) FROM edit_file WHERE run = 'r1'"),
        0
    );
    assert_eq!(
        test_db::count(&conn, "SELECT count(*) FROM edit_file WHERE run = 'r2'"),
        1
    );
}

#[test]
fn v3_an_undo_row_outlives_the_run_it_put_back() {
    let conn = test_db::conn();
    let on: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .expect("reads the pragma");
    assert_eq!(on, 1, "the test library opens with foreign keys on");
    v3_run(&conn, "r1");
    v3_run(&conn, "r2");
    conn.execute(
        "INSERT INTO edit_file (run, seq, role, state) VALUES ('r1', 0, 'song', 'done')",
        [],
    )
    .expect("the edited row");
    let edited = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO edit_file (run, seq, role, state, undo_of) VALUES ('r2', 0, 'song', 'done', ?1)",
        [edited],
    )
    .expect("the undo row");
    let undo = conn.last_insert_rowid();
    conn.execute("DELETE FROM edit_run WHERE run = 'r1'", [])
        .expect("the run an undo points at can go");
    let undo_of: Option<i64> = conn
        .query_row("SELECT undo_of FROM edit_file WHERE pk = ?1", [undo], |row| {
            row.get(0)
        })
        .expect("the undo row stays");
    assert_eq!(undo_of, None);
}

#[test]
fn v3_the_put_back_lookup_reads_its_index() {
    let conn = test_db::conn();
    let found = plan(&conn, "SELECT pk FROM edit_file WHERE undo_of = ?1");
    assert!(
        found.contains("edit_file_undo_of"),
        "the put-back lookup does not read edit_file_undo_of: {found}"
    );
}

#[test]
fn v3_upgrades_a_v2_library_and_keeps_its_rows() {
    let conn = Connection::open_in_memory().expect("opens");
    conn.pragma_update(None, "foreign_keys", true)
        .expect("foreign keys on");
    conn.execute_batch(&format!(
        "BEGIN;\n{}\n{SCHEMA_V1}\n{SCHEMA_V2}\nCOMMIT;",
        test_db::META_DDL
    ))
    .expect("v2 applies");
    let lib = test_db::add_library(&conn);
    let sk = test_db::add_song(&conn, lib, &id(1), "a/one.flac");
    conn.execute_batch(&format!("BEGIN;\n{SCHEMA_V3}\nCOMMIT;"))
        .expect("v3 applies over v2");
    assert_eq!(test_db::count(&conn, "SELECT count(*) FROM song"), 1);
    v3_run(&conn, "r1");
    conn.execute(
        "INSERT INTO edit_file (run, seq, role, sk, song_id, lib, rel_path, state)
         VALUES ('r1', 0, 'song', ?1, ?2, ?3, x'612f6f6e652e666c6163', 'queued')",
        params![sk, id(1), lib],
    )
    .expect("a file row over the old song");
    assert_eq!(
        test_db::count(&conn, "SELECT count(*) FROM edit_file WHERE sk IS NOT NULL"),
        1
    );
}

#[test]
fn v3_open_runs_and_open_files_read_their_partial_indexes() {
    let conn = test_db::conn();
    for sql in [
        "SELECT run FROM edit_run INDEXED BY edit_run_open WHERE state IN ('queued', 'running', 'interrupted')",
        "SELECT pk FROM edit_file INDEXED BY edit_file_open WHERE run = 'r1' AND state IN ('queued', 'intent')",
        "SELECT pk FROM edit_file INDEXED BY edit_file_song WHERE sk = 5 AND sk IS NOT NULL",
    ] {
        conn.prepare(sql)
            .unwrap_or_else(|error| panic!("{sql} cannot use its index: {error}"));
    }
    let found = plan(&conn, "SELECT pk FROM edit_file WHERE run = 'r1' ORDER BY seq");
    assert!(
        found.contains("edit_file_run"),
        "a run's files do not read edit_file_run: {found}"
    );
    assert!(
        !found.contains("TEMP B-TREE"),
        "a run's files sort in memory: {found}"
    );
}

#[test]
fn version_4_keeps_one_mark_per_kind_and_key() {
    let conn = test_db::conn();
    conn.execute(
        "INSERT INTO attention_dismissed (kind, key, members, dismissed_by, dismissed_at)
         VALUES ('missing', 'song:a', NULL, 'ana', 5)",
        [],
    )
    .expect("a mark");
    let twice = conn.execute(
        "INSERT INTO attention_dismissed (kind, key, members, dismissed_by, dismissed_at)
         VALUES ('missing', 'song:a', NULL, 'bo', 6)",
        [],
    );
    assert!(twice.is_err(), "one mark per kind and key");
    let other_kind = conn.execute(
        "INSERT INTO attention_dismissed (kind, key, members, dismissed_by, dismissed_at)
         VALUES ('no-length', 'song:a', NULL, 'bo', 6)",
        [],
    );
    assert!(
        other_kind.is_ok(),
        "the same song may be marked under another kind"
    );
    let text_time = conn.execute(
        "INSERT INTO attention_dismissed (kind, key, dismissed_by, dismissed_at)
         VALUES ('missing', 'song:b', 'ana', 'soon')",
        [],
    );
    assert!(text_time.is_err(), "a strict table keeps the time a number");
}

#[test]
fn version_4_applies_over_a_version_3_database_with_rows() {
    let conn = rusqlite::Connection::open_in_memory().expect("opens");
    conn.pragma_update(None, "foreign_keys", true)
        .expect("foreign keys on");
    conn.execute_batch(&format!(
        "BEGIN;\n{}\n{}\n{}\n{}\nCOMMIT;",
        test_db::META_DDL,
        super::SCHEMA_V1,
        super::SCHEMA_V2,
        super::SCHEMA_V3
    ))
    .expect("version 3");
    let lib = test_db::add_library(&conn);
    test_db::add_song(&conn, lib, "s1", "a/b.flac");
    conn.execute_batch(&format!("BEGIN;\n{}\nCOMMIT;", super::SCHEMA_V4))
        .expect("version 4 applies over rows");
    assert_eq!(test_db::count(&conn, "SELECT count(*) FROM song"), 1);
    assert_eq!(
        test_db::count(&conn, "SELECT count(*) FROM attention_dismissed"),
        0
    );
}
