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
        svc.record_scrobble("alice", "s1", Some("al-old"), None, Some("2026-01-01T00:00:00Z"))
            .await
            .expect("scrobble old");
    }
    // New album: rating 3, 2 plays, newer last_played.
    svc.set_rating("alice", ItemType::Album, "al-new", 3)
        .await
        .expect("rate new");
    for _ in 0..2 {
        svc.record_scrobble("alice", "s2", Some("al-new"), None, Some("2026-06-15T12:00:00Z"))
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
    assert_eq!(merged.last_played_utc.as_deref(), Some("2026-06-15T12:00:00Z"));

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
    let settings = Arc::new(SettingsStore::from_settings(
        AppSettings::default(),
        config_dir.join("settings.json"),
    ));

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
