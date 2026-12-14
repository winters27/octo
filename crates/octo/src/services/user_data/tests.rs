//! Unit and persistence tests for `userdata.db`, `NowPlayingRegistry`, smart playlist rules,
//! `album_moved` annotation carry-over, and encrypted `.octobkp` backup/restore round-trip.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{TimeDelta, Utc};
use octo_core::common::Clock;
use octo_core::settings::{AppSettings, SettingsStore};
use octo_store::{Migration, Schema, Store};
use serde_json::json;

use super::*;
use crate::services::backup::{
    BackupRegistry, BackupSeams, BackupService, ScryptParams, StoreSource, apply_pending_restore_if_ready,
};
use crate::services::library_server::query::{ReplayGainItem, SongItem};

fn sample_song(id: &str, title: &str, artist: &str, genre: &str, year: i64, bit_rate: i64) -> SongItem {
    SongItem {
        id: id.to_string(),
        parent: "al-1".to_string(),
        title: title.to_string(),
        album: "Test Album".to_string(),
        artist: artist.to_string(),
        album_artist: artist.to_string(),
        track: 1,
        disc_number: 1,
        year,
        genre: genre.to_string(),
        genres: vec![genre.to_string()],
        cover_art: format!("mf-{id}"),
        size: 1024,
        content_type: "audio/mpeg".to_string(),
        suffix: "mp3".to_string(),
        duration: 200,
        bit_rate,
        bit_depth: None,
        sampling_rate: 44100,
        channel_count: 2,
        path: format!("{title}.mp3"),
        created: "2026-01-01T00:00:00Z".to_string(),
        album_id: "al-1".to_string(),
        artist_id: "ar-1".to_string(),
        explicit_status: String::new(),
        mbz_recording_id: String::new(),
        replay_gain: ReplayGainItem::default(),
        bpm: None,
        comment: String::new(),
        sort_name: String::new(),
        compilation: false,
        starred: None,
        user_rating: 0,
        play_count: 0,
        played: None,
        os: Default::default(),
    }
}

#[tokio::test]
async fn lazy_open_does_not_create_db_on_read_only_navidrome_mode() {
    let dir = tempfile::tempdir().expect("tempdir");
    let svc = UserDataService::new(dir.path(), Clock::system());

    assert!(
        svc.annotations_map("alice", ItemType::Song)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        svc.list_visible_playlists("alice", None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(svc.list_bookmarks("alice").await.unwrap().is_empty());
    assert!(svc.get_play_queue("alice").await.unwrap().is_none());
    assert!(svc.list_shares("alice", true).await.unwrap().is_empty());
    assert!(svc.list_internet_radios().await.unwrap().is_empty());
    assert!(svc.list_player_caps().await.unwrap().is_empty());

    assert!(
        !svc.db_path().exists(),
        "userdata.db must stay absent on disk when only read in Navidrome mode"
    );
}

#[tokio::test]
async fn carry_over_album_moved_merges_annotations_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let lib_schema = Schema {
        version: 1,
        min_reader_version: 1,
        migrations: &[Migration {
            to_version: 1,
            sql: "CREATE TABLE album_moved (
                from_id TEXT NOT NULL,
                to_id TEXT NOT NULL,
                pass INTEGER NOT NULL,
                at_utc INTEGER NOT NULL,
                created_utc INTEGER NOT NULL
            ) STRICT;",
        }],
    };
    let lib_store = Store::open(dir.path().join("library.db"), lib_schema).expect("open lib");
    lib_store.opened().await.expect("lib ready");
    lib_store
        .write(|tx| {
            tx.execute(
                "INSERT INTO album_moved (from_id, to_id, pass, at_utc, created_utc)
                 VALUES ('al-old', 'al-mid', 1, 1000, 1000)",
                [],
            )?;
            tx.execute(
                "INSERT INTO album_moved (from_id, to_id, pass, at_utc, created_utc)
                 VALUES ('al-mid', 'al-new', 2, 2000, 1000)",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("insert moves");

    let svc = UserDataService::new(dir.path(), Clock::system());
    // Old album: starred earlier, rating 5, 3 plays, older last_played.
    svc.set_starred("alice", &[(ItemType::Album, "al-old".into())], true)
        .await
        .expect("star old");
    svc.set_rating("alice", ItemType::Album, "al-old", 5)
        .await
        .expect("rate old");
    for _ in 0..3 {
        svc.record_scrobble("alice", "s1", Some("al-old"), &[], Some("2026-01-01T00:00:00Z"))
            .await
            .expect("scrobble old");
    }
    // New album: rating 3, 2 plays, newer last_played.
    svc.set_rating("alice", ItemType::Album, "al-new", 3)
        .await
        .expect("rate new");
    for _ in 0..2 {
        svc.record_scrobble("alice", "s2", Some("al-new"), &[], Some("2026-06-15T12:00:00Z"))
            .await
            .expect("scrobble new");
    }

    let moved = svc.carry_over_album_moved(&lib_store).await.expect("carry over");
    assert_eq!(moved, 1);

    let merged = svc
        .get_annotation("alice", ItemType::Album, "al-new")
        .await
        .expect("read merged")
        .expect("merged row exists");
    assert!(merged.starred);
    assert!(merged.starred_utc.is_some());
    assert_eq!(merged.rating, 5);
    assert_eq!(merged.play_count, 5);
    assert_eq!(
        merged.last_played_utc.as_deref(),
        Some("2026-06-15T12:00:00.000Z")
    );

    assert!(
        svc.get_annotation("alice", ItemType::Album, "al-old")
            .await
            .unwrap()
            .is_none()
    );

    // Re-running carry_over_album_moved is idempotent.
    assert_eq!(svc.carry_over_album_moved(&lib_store).await.unwrap(), 0);

    svc.close().await;
    lib_store.close().await;
}

#[test]
fn smart_playlist_rules_evaluate_fields_ops_sort_and_limit() {
    let songs = vec![
        sample_song("s1", "Sunset", "The Midnight", "Synthwave", 2016, 320),
        sample_song("s2", "Jason", "The Midnight", "Synthwave", 2016, 192),
        sample_song("s3", "Music Is Math", "Boards of Canada", "Electronic", 2002, 320),
    ];
    let mut anns = HashMap::new();
    anns.insert(
        "s1".to_string(),
        UserAnnotation {
            item_id: "s1".to_string(),
            starred: true,
            starred_utc: Some("2026-05-01T00:00:00Z".to_string()),
            rating: 5,
            play_count: 10,
            last_played_utc: Some("2026-05-02T00:00:00Z".to_string()),
        },
    );

    let rules = SmartPlaylistRules {
        match_mode: "all".to_string(),
        rules: vec![
            SmartRule {
                field: "genre".to_string(),
                op: "contains".to_string(),
                value: json!("synth"),
            },
            SmartRule {
                field: "year".to_string(),
                op: "gte".to_string(),
                value: json!(2010),
            },
        ],
        sort: Some("title".to_string()),
        order: Some("asc".to_string()),
        limit: Some(10),
    };
    validate_rules(&rules).expect("valid rules");
    let result = evaluate_smart_playlist(&rules, &songs, &anns);
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].id, "s2"); // Jason before Sunset
    assert_eq!(result[1].id, "s1");
    assert_eq!(result[1].user_rating, 5);
    assert!(result[1].starred.is_some());

    // Loved filter
    let loved_rules = SmartPlaylistRules {
        match_mode: "all".to_string(),
        rules: vec![SmartRule {
            field: "loved".to_string(),
            op: "is".to_string(),
            value: json!(true),
        }],
        ..Default::default()
    };
    let loved = evaluate_smart_playlist(&loved_rules, &songs, &anns);
    assert_eq!(loved.len(), 1);
    assert_eq!(loved[0].id, "s1");

    // Validation catches bad operator
    let bad = SmartPlaylistRules {
        match_mode: "all".to_string(),
        rules: vec![SmartRule {
            field: "year".to_string(),
            op: "contains".to_string(),
            value: json!(2010),
        }],
        ..Default::default()
    };
    assert!(validate_rules(&bad).is_err());
}

#[test]
fn now_playing_tracks_and_clears_entries() {
    let reg = NowPlayingRegistry::new();
    reg.set_playing("Owner", "Feishin", "Feishin Desktop", "song-1");
    let active = reg.list_active();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].song_id, "song-1");
    assert_eq!(active[0].username, "Owner");

    reg.clear_playing("owner", "feishin", Some("song-1"));
    assert!(reg.list_active().is_empty());
}

#[tokio::test]
async fn share_expiry_and_backup_restore_round_trip_preserve_userdata() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_dir = dir.path().to_path_buf();
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));

    let user_data = UserDataService::new(&config_dir, Clock::system());
    user_data.open_store().await.expect("open userdata");
    user_data
        .set_starred("owner", &[(ItemType::Song, "song-abc".to_string())], true)
        .await
        .expect("star song");
    user_data
        .set_rating("owner", ItemType::Song, "song-abc", 4)
        .await
        .expect("rate song");
    let pl = user_data
        .create_manual_playlist(
            "owner",
            "Backup Mix",
            "Survives restore",
            true,
            vec!["song-abc".to_string()],
        )
        .await
        .expect("create playlist");

    // Expired share check
    let past = format_utc(Utc::now() - TimeDelta::hours(1));
    let expired_share = user_data
        .create_share("owner", "Expired", vec!["song-abc".to_string()], Some(past), true)
        .await
        .expect("create expired share");
    assert!(expired_share.is_expired_at(Utc::now()));

    // Register userdata.db in BackupRegistry and create an encrypted .octobkp archive.
    let registry = Arc::new(BackupRegistry::empty());
    let ud_clone = Arc::clone(&user_data);
    registry.register_store(
        "userdata",
        USERDATA_DB,
        StoreSource::Live {
            get_store: Arc::new(move || ud_clone.live_store()),
            fallback_path: user_data.db_path(),
        },
    );
    let backup = BackupService::new_with(
        config_dir.clone(),
        settings,
        registry,
        Clock::system(),
        ScryptParams::FAST_TEST,
        Arc::new(BackupSeams::default()),
    );
    let passphrase = "userdata-backup-passphrase";
    let (archive_bytes, manifest) = backup
        .create_encrypted_backup(passphrase)
        .await
        .expect("create encrypted backup");
    assert!(
        manifest.databases.iter().any(|d| d.name == "userdata"),
        "backup manifest must include userdata.db"
    );

    // Mutate state after backup (unstar + delete playlist), then stage & apply restore!
    user_data
        .set_starred("owner", &[(ItemType::Song, "song-abc".to_string())], false)
        .await
        .expect("unstar after backup");
    user_data
        .delete_playlist(&pl.id, "owner", true)
        .await
        .expect("delete playlist after backup");

    backup
        .stage_restore(archive_bytes, passphrase.to_string())
        .await
        .expect("stage restore");

    // Close DB before startup restore swap, apply staged restore, reopen fresh service.
    user_data.close().await;
    let restore_res = apply_pending_restore_if_ready(&config_dir, None).expect("restore ran");
    assert!(restore_res.ok, "restore failed: {:?}", restore_res.error);
    assert_eq!(restore_res.restored_databases, 1);

    let restored = UserDataService::new(&config_dir, Clock::system());
    restored.open_store().await.expect("reopen restored userdata");
    let ann = restored
        .get_annotation("owner", ItemType::Song, "song-abc")
        .await
        .expect("read restored annotation")
        .expect("annotation present");
    assert!(ann.starred, "star must be restored");
    assert_eq!(ann.rating, 4, "rating must be restored");

    let restored_pl = restored
        .get_playlist(&pl.id)
        .await
        .expect("read restored playlist")
        .expect("playlist must be restored");
    assert_eq!(restored_pl.name, "Backup Mix");
    assert_eq!(restored_pl.song_ids, vec!["song-abc".to_string()]);
    restored.close().await;
}

fn rules_conn() -> rusqlite::Connection {
    let conn = rusqlite::Connection::open_in_memory().expect("opens");
    rule_fns::reader_init(&conn).expect("the functions register");
    conn
}

fn ann_of(
    conn: &rusqlite::Connection,
    kind: &str,
    id: &str,
    field: &str,
) -> rusqlite::Result<rusqlite::types::Value> {
    conn.query_row("SELECT octo_ann(?1, ?2, ?3)", [kind, id, field], |row| row.get(0))
}

#[test]
fn rule_octo_fold_matches_trim_and_unicode_lower_case() {
    let conn = rules_conn();
    for text in [
        "İstanbul",
        "ΣΊΣΥΦΟΣ",
        "Ｆｕｌｌ Ｍｏｏｎ",
        "BEYONCÉ",
        "ÆON",
        "  Trim Me  ",
        "100% Pure",
        "snake_case",
        "back\\slash",
    ] {
        let folded: String = conn
            .query_row("SELECT octo_fold(?1)", [text], |row| row.get(0))
            .expect("folds");
        assert_eq!(folded, text.trim().to_lowercase(), "{text}");
    }
    let null: Option<String> = conn
        .query_row("SELECT octo_fold(NULL)", [], |row| row.get(0))
        .expect("folds null");
    assert_eq!(null, None);
}

#[test]
fn rule_octo_ann_reads_the_scope_and_a_missing_item_is_zero() {
    let conn = rules_conn();
    let mut cache = rule_fns::AnnCache::default();
    cache.songs.insert(
        "s1".to_string(),
        rule_fns::AnnRow {
            starred: true,
            starred_utc: Some("2026-12-07T10:00:00Z".to_string()),
            rating: 4,
            play_count: 12,
            last_played_utc: None,
        },
    );
    let scope = rule_fns::AnnScope::set(Arc::new(cache));
    use rusqlite::types::Value;
    assert_eq!(
        ann_of(&conn, "song", "s1", "rating").expect("reads"),
        Value::Integer(4)
    );
    assert_eq!(
        ann_of(&conn, "song", "s1", "starred").expect("reads"),
        Value::Integer(1)
    );
    assert_eq!(
        ann_of(&conn, "song", "s1", "play_count").expect("reads"),
        Value::Integer(12)
    );
    assert_eq!(
        ann_of(&conn, "song", "s1", "last_played_utc").expect("reads"),
        Value::Null
    );
    assert_eq!(
        ann_of(&conn, "song", "s2", "rating").expect("reads"),
        Value::Integer(0)
    );
    assert_eq!(
        ann_of(&conn, "album", "s1", "starred").expect("reads"),
        Value::Integer(0)
    );
    assert!(ann_of(&conn, "song", "s1", "hue").is_err());
    drop(scope);
}

#[test]
fn rule_octo_ann_outside_a_scope_fails_with_its_words() {
    let conn = rules_conn();
    let scope = rule_fns::AnnScope::set(Arc::new(rule_fns::AnnCache::default()));
    assert!(ann_of(&conn, "song", "s1", "rating").is_ok());
    drop(scope);
    let error = ann_of(&conn, "song", "s1", "rating").expect_err("no scope");
    assert!(
        error.to_string().contains(rule_fns::OUTSIDE_A_RULES_READ),
        "{error}"
    );
    let other = std::thread::spawn(|| {
        let conn = rules_conn();
        ann_of(&conn, "song", "s1", "rating").map(|_| ())
    })
    .join()
    .expect("the thread ends");
    assert!(other.is_err(), "a scope on one thread is never seen on another");
}

#[test]
fn rule_functions_refuse_views_and_triggers() {
    let conn = rules_conn();
    conn.execute_batch(
        "CREATE TABLE t (name TEXT); CREATE VIEW v AS SELECT octo_fold(name) AS folded FROM t;",
    )
    .expect("the view is created");
    conn.execute("INSERT INTO t (name) VALUES ('A')", [])
        .expect("a row");
    let error = conn
        .query_row("SELECT folded FROM v", [], |row| row.get::<_, String>(0))
        .expect_err("a view may not call it");
    assert!(error.to_string().contains("unsafe use of octo_fold"), "{error}");
}

#[tokio::test]
async fn v3_adds_the_indexes_and_carry_log() {
    let dir = tempfile::tempdir().expect("tempdir");
    let svc = UserDataService::new(dir.path(), Clock::system());
    svc.open_store().await.expect("opens");
    let store = svc.live_store().expect("open");
    let names: Vec<String> = store
        .read(|conn| {
            let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type IN ('index', 'table')")?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .expect("reads");
    for name in [
        "idx_annotation_rating",
        "idx_annotation_play_count",
        "idx_annotation_last_played",
        "idx_annotation_starred",
        "idx_scrobble_history_song",
        "idx_playlist_track_song",
        "idx_external_track_bound_song",
        "idx_annotation_item",
        "idx_bookmark_song",
        "carry_log",
    ] {
        assert!(names.iter().any(|n| n == name), "{name} is missing");
    }
    const {
        assert!(
            USERDATA_SCHEMA.version >= 3,
            "v3 is in place; later versions add to it"
        );
    }
}

#[tokio::test]
async fn v3_every_persons_row_for_one_id_is_a_search() {
    let dir = tempfile::tempdir().expect("tempdir");
    let svc = UserDataService::new(dir.path(), Clock::system());
    svc.open_store().await.expect("opens");
    let store = svc.live_store().expect("open");
    let plans: Vec<String> = store
        .read(|conn| {
            let mut found = Vec::new();
            for sql in [
                "SELECT username FROM annotation WHERE item_type = 'song' AND item_id = 'x'",
                "SELECT username FROM bookmark WHERE song_id = 'x'",
            ] {
                let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                let detail = stmt
                    .query_map([], |row| row.get::<_, String>(3))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
                    .join("\n");
                found.push(detail);
            }
            Ok(found)
        })
        .await
        .expect("plans");
    assert!(
        plans[0].contains("idx_annotation_item"),
        "annotation by id: {}",
        plans[0]
    );
    assert!(
        plans[1].contains("idx_bookmark_song"),
        "bookmark by song: {}",
        plans[1]
    );
    for plan in &plans {
        assert!(plan.contains("SEARCH"), "a lookup by id scans the table: {plan}");
    }
}

#[tokio::test]
async fn versions_move_through_the_service_for_writes_made_around_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let svc = UserDataService::new(dir.path(), Clock::system());
    let alice = svc.annotation_version("alice");
    let bob = svc.annotation_version("bob");
    let lists = svc.playlist_version();
    svc.annotation_changed("Alice");
    assert_ne!(svc.annotation_version("alice"), alice, "the service bumps alice");
    assert_eq!(svc.annotation_version("bob"), bob, "bob's version stays");
    assert_eq!(svc.playlist_version(), lists);
    svc.playlists_changed();
    assert_ne!(svc.playlist_version(), lists);
}

#[tokio::test]
async fn versions_move_only_for_the_person_whose_rows_changed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let svc = UserDataService::new(dir.path(), Clock::system());
    let alice = svc.annotation_version("alice");
    let lists = svc.playlist_version();
    svc.store()
        .set_rating("bob", ItemType::Song, "s1", 3)
        .await
        .expect("bob rates");
    assert_eq!(
        svc.annotation_version("alice"),
        alice,
        "bob's rating leaves alice's version"
    );
    assert_ne!(svc.annotation_version("BOB"), svc.annotation_version("carol"));
    svc.store()
        .set_starred(
            "Alice",
            &[(ItemType::Song, "s1".to_string())],
            true,
            "2026-12-07T10:00:00Z",
        )
        .await
        .expect("alice stars");
    assert_ne!(svc.annotation_version("alice"), alice);
    assert_eq!(svc.playlist_version(), lists, "annotation writes leave playlists");
    svc.store()
        .create_playlist_for("alice", "Road", "", "2026-12-07T10:00:00Z")
        .await
        .expect("a playlist");
    assert_ne!(svc.playlist_version(), lists);
}

#[tokio::test]
async fn versions_keep_a_snapshot_until_its_person_changes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let svc = UserDataService::new(dir.path(), Clock::system());
    svc.store()
        .set_rating("alice", ItemType::Song, "s1", 5)
        .await
        .expect("alice rates");
    let first = svc.ann_cache("alice").await.expect("loads");
    assert_eq!(first.songs.get("s1").map(|row| row.rating), Some(5));
    svc.store()
        .set_rating("bob", ItemType::Song, "s1", 1)
        .await
        .expect("bob rates");
    let again = svc.ann_cache("alice").await.expect("loads");
    assert!(Arc::ptr_eq(&first, &again), "bob's write keeps alice's snapshot");
    svc.store()
        .set_rating("alice", ItemType::Song, "s1", 2)
        .await
        .expect("alice rates again");
    let fresh = svc.ann_cache("alice").await.expect("loads");
    assert!(!Arc::ptr_eq(&first, &fresh));
    assert_eq!(fresh.songs.get("s1").map(|row| row.rating), Some(2));
}

#[tokio::test]
async fn playlist_positions_remove_and_move_in_one_write() {
    let dir = tempfile::tempdir().expect("tempdir");
    let svc = UserDataService::new(dir.path(), Clock::system());
    let store = svc.store();
    let list = store
        .create_playlist_for("alice", "Mix", "", "2026-12-07T10:00:00Z")
        .await
        .expect("a playlist");
    let ids = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    assert!(
        store
            .append_playlist_tracks(&list.id, ids(&["a", "b", "c", "d", "e"]), "2026-12-07T10:00:01Z")
            .await
            .expect("adds")
    );
    assert!(
        store
            .remove_playlist_positions(&list.id, &[1, 3], "t")
            .await
            .expect("removes")
    );
    assert_eq!(
        store.playlist_entries(&list.id).await.expect("reads"),
        Some(ids(&["a", "c", "e"]))
    );
    assert!(
        store
            .move_playlist_track(&list.id, 0, 3, "t")
            .await
            .expect("moves")
    );
    assert_eq!(
        store.playlist_entries(&list.id).await.expect("reads"),
        Some(ids(&["c", "e", "a"]))
    );
    assert!(
        store
            .move_playlist_track(&list.id, 2, 0, "t")
            .await
            .expect("moves")
    );
    assert_eq!(
        store.playlist_entries(&list.id).await.expect("reads"),
        Some(ids(&["a", "c", "e"]))
    );
    assert!(
        !store
            .remove_playlist_positions(&list.id, &[9], "t")
            .await
            .expect("refuses")
    );
    assert_eq!(
        store.playlist_entries(&list.id).await.expect("reads"),
        Some(ids(&["a", "c", "e"]))
    );
    let all = store.list_all_playlists().await.expect("lists");
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].song_count, 3);
    assert!(!all[0].smart);
}

#[tokio::test]
async fn playlist_positions_leave_a_smart_playlist_as_its_rules_make_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let svc = UserDataService::new(dir.path(), Clock::system());
    let store = svc.store();
    let smart = store
        .create_smart_playlist(
            "alice",
            "Loved",
            "",
            false,
            &SmartPlaylistRules::default(),
            "2026-12-07T10:00:00Z",
        )
        .await
        .expect("a smart playlist");
    let ids = vec!["a".to_string(), "b".to_string()];
    assert!(
        !store
            .append_playlist_tracks(&smart.id, ids, "t")
            .await
            .expect("refuses")
    );
    assert!(
        !store
            .remove_playlist_positions(&smart.id, &[0], "t")
            .await
            .expect("refuses")
    );
    assert!(
        !store
            .move_playlist_track(&smart.id, 0, 1, "t")
            .await
            .expect("refuses")
    );
    assert_eq!(
        store.playlist_entries(&smart.id).await.expect("reads"),
        Some(Vec::new())
    );
}

#[tokio::test]
async fn a_play_counts_once_for_every_artist_on_the_song() {
    let dir = tempfile::tempdir().expect("tempdir");
    let svc = UserDataService::new(dir.path(), Clock::system());
    let singers = ["main", "guest", "main", ""].map(str::to_string);
    svc.record_scrobble("alice", "s1", Some("al"), &singers, Some("2026-06-15T12:00:00Z"))
        .await
        .expect("play");

    let played = svc
        .annotations_map("alice", ItemType::Artist)
        .await
        .expect("artists");
    assert_eq!(played.len(), 2, "no row for an artist without an id");
    for artist in ["main", "guest"] {
        assert_eq!(played[artist].play_count, 1, "{artist}");
        assert_eq!(
            played[artist].last_played_utc.as_deref(),
            Some("2026-06-15T12:00:00.000Z"),
            "{artist}"
        );
    }
}

#[tokio::test]
async fn opening_a_share_link_counts_the_visit_and_its_time() {
    let dir = tempfile::tempdir().expect("tempdir");
    let svc = UserDataService::new(dir.path(), Clock::system());
    let share = svc
        .create_share("alice", "Two songs", vec!["s1".to_string()], None, true)
        .await
        .expect("share");
    assert_eq!(share.last_visited_utc, None);
    svc.increment_share_visit(&share.id).await.expect("visit");
    let share = svc.get_share(&share.id).await.expect("read").expect("share");
    assert_eq!(share.visit_count, 1);
    assert!(share.last_visited_utc.is_some_and(|at| at >= share.created_utc));
}

#[tokio::test]
async fn song_on_public_playlist_matches_manual_direct_and_bound_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let svc = UserDataService::new(dir.path(), Clock::system());

    // Direct manual public playlist.
    svc.create_manual_playlist(
        "alice",
        "Alice Public",
        "",
        true,
        vec!["song-pub".to_string(), "ext-bound".to_string()],
    )
    .await
    .expect("public playlist");

    // Manual private playlist.
    svc.create_manual_playlist("alice", "Alice Private", "", false, vec!["song-priv".to_string()])
        .await
        .expect("private playlist");

    // Smart public playlist (never grants cross-member song access).
    let smart_rules = SmartPlaylistRules::default();
    let smart = svc
        .store()
        .create_smart_playlist(
            "alice",
            "Smart Public",
            "",
            true,
            &smart_rules,
            &svc.now_utc_str(),
        )
        .await
        .expect("smart playlist");
    // Even if a stray row existed in playlist_track for a smart playlist, rules_json IS NULL excludes it.
    svc.live_store()
        .expect("open")
        .write({
            let smart_id = smart.id.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO playlist_track (playlist_id, position, song_id, added_utc)
                     VALUES (?1, 0, 'song-smart', '2026-12-14T00:00:00Z')",
                    [smart_id],
                )?;
                conn.execute(
                    "INSERT INTO external_track (ext_id, track_key, title, artist, album, source_kind, bound_song_id, created_utc)
                     VALUES ('ext-bound', 'k', 'T', 'A', 'Al', 'spotify', 'song-bound', '2026-12-14T00:00:00Z')",
                    [],
                )?;
                Ok(())
            }
        })
        .await
        .expect("seed rows");

    let store = svc.store();
    assert_eq!(
        store
            .public_playlist_owners_for_songs(&["song-pub".to_string()])
            .await
            .expect("direct owners"),
        vec!["alice".to_string()]
    );
    assert_eq!(
        store
            .public_playlist_owners_for_songs(&["song-bound".to_string()])
            .await
            .expect("bound owners"),
        vec!["alice".to_string()]
    );
    assert!(
        store
            .public_playlist_owners_for_songs(&["song-priv".to_string()])
            .await
            .expect("private owners")
            .is_empty()
    );
    assert!(
        store
            .public_playlist_owners_for_songs(&["song-smart".to_string()])
            .await
            .expect("smart owners")
            .is_empty()
    );
    assert!(
        store
            .song_on_public_playlist(&["song-pub".to_string()])
            .await
            .expect("direct")
    );
    assert!(
        store
            .song_on_public_playlist(&["song-bound".to_string()])
            .await
            .expect("bound")
    );
    assert!(
        !store
            .song_on_public_playlist(&["song-priv".to_string()])
            .await
            .expect("private denied")
    );
    assert!(
        !store
            .song_on_public_playlist(&["song-smart".to_string()])
            .await
            .expect("smart denied")
    );
    assert!(
        !store
            .song_on_public_playlist(&["song-none".to_string()])
            .await
            .expect("missing denied")
    );
    assert!(!store.song_on_public_playlist(&[]).await.expect("empty"));
}
