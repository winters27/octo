//! Navidrome-to-Octo read-only migration engine: inspects `navidrome.db`, decrypts Navidrome
//! AES-256-GCM passwords with default or custom `PasswordEncryptionKey`, transfers users,
//! libraries, ID aliases, added dates, annotations, playlists, smart rules, queues, bookmarks,
//! shares, internet radio, per-player caps, and scrobbler links idempotently into Octo's own stores.

pub mod added_dates;
pub mod aes_gcm;
mod artist_pictures;
pub mod binder;
mod editions;
pub mod importer;
pub mod library_map;
pub mod matcher;
mod merge;
pub mod model;
mod nd_tables;
pub mod normalizer;
pub mod passwords;
pub mod preflight;
pub mod reader;
pub mod sources;
pub mod universal;
mod unmatched;
mod user_items;

pub use binder::{
    SourceAliasReconcileOutcome, drive_migration_reconciler_loop, reconcile_pending_source_aliases,
};
pub use importer::{MigrationReport, run_navidrome_migration, run_navidrome_migration_with};
pub use model::{
    ConnectionProbeRequest, ConnectionProbeResponse, DetectedSourcePath, SourceDescriptor, SourceKind,
    SourcesCatalogResponse, UniversalInspectRequest, UniversalInspectResponse, UniversalRunReport,
    UniversalRunRequest,
};
pub use passwords::{PasswordChoices, PasswordStatus, UserPasswordOutcome, inspect_navidrome_move};
pub use preflight::{
    LibraryRootPreflight, MusicFilesPreflight, MusicFilesStatus, PreflightInput, PreflightLibraryRoot,
    PreflightSampleTrack, probe_music_files_preflight,
};
pub use reader::{
    MIN_NAVIDROME_MIGRATION, MigrationCounts, MigrationError, MigrationOptions, MigrationPreview,
    inspect_navidrome_db, inspect_navidrome_db_with_music_folder,
};
pub use sources::{detect_local_sources, probe_connection};
pub use universal::{
    get_unmatched_csv, inspect_universal, reconcile_unbound_tracks, reconcile_unbound_tracks_with,
    run_universal_migration,
};
pub use unmatched::{Unmatched, UnmatchedSong, unmatched, unmatched_songs_csv};

#[cfg(test)]
mod move_tests;

#[cfg(test)]
mod tests {
    use std::path::Path;

    use octo_core::settings::{AppSettings, ServerMode};
    use rusqlite::{Connection, params};
    use tokio_util::sync::CancellationToken;

    use super::aes_gcm::{DEFAULT_NAVIDROME_KEY, encode_navidrome_password};
    use super::*;
    use crate::app::{AppState, TestServices};
    use crate::services::own_library::service::opening_kit::{Ending, LOCK_FAILED, OpeningKit};

    pub(super) fn build_fixture_navidrome_db(path: &Path, goose_version: i64, password_key: &str) {
        let conn = Connection::open(path).expect("create fixture navidrome.db");
        conn.execute_batch(
            "
            CREATE TABLE goose_db_version (id INTEGER PRIMARY KEY, version_id INTEGER NOT NULL, is_applied INTEGER NOT NULL);
            CREATE TABLE library (id INTEGER PRIMARY KEY, name TEXT, path TEXT, pid_album TEXT, pid_track TEXT);
            CREATE TABLE user (id TEXT PRIMARY KEY, user_name TEXT, name TEXT, email TEXT, is_admin INTEGER, password TEXT);
            CREATE TABLE library_user (user_id TEXT, library_id INTEGER);
            CREATE TABLE media_file (id TEXT PRIMARY KEY, library_id INTEGER, path TEXT, album_id TEXT, artist_id TEXT);
            CREATE TABLE album (id TEXT PRIMARY KEY, name TEXT, album_artist TEXT);
            CREATE TABLE artist (id TEXT PRIMARY KEY, name TEXT);
            CREATE TABLE annotation (user_id TEXT, item_type TEXT, item_id TEXT, starred INTEGER, starred_at TEXT, rating INTEGER, play_count INTEGER, play_date TEXT);
            CREATE TABLE playlist (id TEXT PRIMARY KEY, owner_id TEXT, name TEXT, comment TEXT, public INTEGER, rules TEXT);
            CREATE TABLE playlist_tracks (id INTEGER PRIMARY KEY, playlist_id TEXT, media_file_id TEXT);
            CREATE TABLE playqueue (user_id TEXT PRIMARY KEY, current TEXT, position INTEGER, changed_by TEXT, items TEXT);
            CREATE TABLE bookmark (user_id TEXT, item_id TEXT, position INTEGER, comment TEXT);
            CREATE TABLE share (id TEXT PRIMARY KEY, user_id TEXT, description TEXT, resource_ids TEXT, expires_at TEXT, visit_count INTEGER, downloadable INTEGER);
            CREATE TABLE radio (id TEXT PRIMARY KEY, name TEXT, stream_url TEXT, home_page_url TEXT);
            CREATE TABLE player (id TEXT PRIMARY KEY, user_id TEXT, client TEXT, max_bit_rate INTEGER);
            CREATE TABLE user_props (user_id TEXT, key TEXT, value TEXT);
            ",
        )
        .expect("create tables");

        conn.execute(
            "INSERT INTO goose_db_version (version_id, is_applied) VALUES (?1, 1)",
            params![goose_version],
        )
        .expect("goose");
        conn.execute(
            "INSERT INTO library (id, name, path, pid_album, pid_track) VALUES (1, 'Music Library', '/music', 'default', 'default')",
            [],
        )
        .expect("lib");

        let nonce1 = [1u8; 12];
        let nonce2 = [2u8; 12];
        let admin_pw = encode_navidrome_password("AdminPass123!", password_key, &nonce1);
        let listener_pw = encode_navidrome_password("ListenerPass123!", password_key, &nonce2);

        conn.execute(
            "INSERT INTO user (id, user_name, name, email, is_admin, password) VALUES ('u-1', 'brandon', 'Brandon', 'b@octo.local', 1, ?1)",
            params![admin_pw],
        )
        .expect("admin user");
        conn.execute(
            "INSERT INTO user (id, user_name, name, email, is_admin, password) VALUES ('u-2', 'alex', 'Alex', 'a@octo.local', 0, ?1)",
            params![listener_pw],
        )
        .expect("listener user");
        conn.execute(
            "INSERT INTO library_user (user_id, library_id) VALUES ('u-1', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO library_user (user_id, library_id) VALUES ('u-2', 1)",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO artist (id, name) VALUES ('nd-ar-1', 'Radiohead')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO album (id, name, album_artist) VALUES ('nd-al-1', 'Kid A', 'Radiohead')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO media_file (id, library_id, path, album_id, artist_id) VALUES ('nd-song-1', 1, 'Radiohead/Kid A/01.flac', 'nd-al-1', 'nd-ar-1')",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO annotation (user_id, item_type, item_id, starred, starred_at, rating, play_count, play_date)
             VALUES ('u-1', 'media_file', 'nd-song-1', 1, '2026-12-01T10:00:00Z', 5, 14, '2026-12-05T18:00:00Z')",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO playlist (id, owner_id, name, comment, public, rules) VALUES ('pl-manual', 'u-1', 'Roadtrip', 'Good vibes', 1, NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO playlist_tracks (id, playlist_id, media_file_id) VALUES (1, 'pl-manual', 'nd-song-1')",
            [],
        )
        .unwrap();
        conn.execute(
            r#"INSERT INTO playlist (id, owner_id, name, comment, public, rules) VALUES ('pl-smart', 'u-1', 'Loved Songs', 'Auto', 0, '{"all":[{"is":{"loved":true}}],"sort":"rating","order":"desc","limit":100}')"#,
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO playqueue (user_id, current, position, changed_by, items) VALUES ('u-1', 'nd-song-1', 42000, 'Symfonium', 'nd-song-1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bookmark (user_id, item_id, position, comment) VALUES ('u-1', 'nd-song-1', 15000, 'Drop')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO share (id, user_id, description, resource_ids, expires_at, visit_count, downloadable)
             VALUES ('sh-1', 'u-1', 'Check this', 'nd-song-1', NULL, 3, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO radio (id, name, stream_url, home_page_url) VALUES ('rad-1', 'Groove Salad', 'https://ice.somafm.com/groovesalad', 'https://somafm.com')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO player (id, user_id, client, max_bit_rate) VALUES ('p-1', 'u-2', 'Symfonium', 192)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO user_props (user_id, key, value) VALUES ('u-1', 'lastfm_session_key', 'lfm-sess-abc')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO user_props (user_id, key, value) VALUES ('u-1', 'listenbrainz_token', 'lb-tok-xyz')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn inspector_refuses_ancient_navidrome_schema_and_detects_custom_password_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let old_db = dir.path().join("old.db");
        build_fixture_navidrome_db(&old_db, 20210101000000, DEFAULT_NAVIDROME_KEY);
        let err = inspect_navidrome_db(&MigrationOptions {
            db_path: old_db.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .expect_err("ancient schema must be refused");
        assert!(matches!(err, MigrationError::UnsupportedVersion(_)));

        let custom_db = dir.path().join("custom.db");
        build_fixture_navidrome_db(&custom_db, 20250501000000, "my-secret-nd-key");

        // Without custom key -> detects custom_password_key_required
        let preview_no_key = inspect_navidrome_db(&MigrationOptions {
            db_path: custom_db.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .expect("inspect without key");
        assert!(preview_no_key.custom_password_key_required);
        assert_eq!(preview_no_key.users_needing_password_reset.len(), 2);

        // With custom key + admin password verification -> verified cleanly!
        let preview_with_key = inspect_navidrome_db(&MigrationOptions {
            db_path: custom_db.to_string_lossy().into_owned(),
            password_key: Some("my-secret-nd-key".to_string()),
            admin_username: Some("brandon".to_string()),
            admin_password: Some("AdminPass123!".to_string()),
            ..Default::default()
        })
        .expect("inspect with key");
        assert!(!preview_with_key.custom_password_key_required);
        assert!(preview_with_key.password_key_verified);
        assert!(preview_with_key.users_needing_password_reset.is_empty());
        assert_eq!(preview_with_key.counts.users, 2);
        assert_eq!(preview_with_key.counts.playlists, 2);
        assert_eq!(preview_with_key.counts.smart_playlists, 1);
        assert_eq!(preview_with_key.counts.last_fm_sessions, 1);
        assert_eq!(preview_with_key.counts.listen_brainz_tokens, 1);
        // Zero WAL/SHM sidecars created in Navidrome's directory!
        assert!(!dir.path().join("custom.db-wal").exists());
        assert!(!dir.path().join("custom.db-shm").exists());
    }

    fn fixture_move(kit: &OpeningKit) -> MigrationOptions {
        let nd_db = kit.dir.path().join("navidrome.db");
        build_fixture_navidrome_db(&nd_db, 20250601000000, DEFAULT_NAVIDROME_KEY);
        MigrationOptions {
            db_path: nd_db.to_string_lossy().into_owned(),
            switch_to_octo_mode: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_move_started_while_the_library_opens_waits_for_it_and_comes_through() {
        let kit = OpeningKit::start().await;
        let opts = fixture_move(&kit);
        let report = kit
            .while_waiting(run_navidrome_migration(&kit.state, &opts), async || {
                kit.end(Ending::Open);
            })
            .await
            .expect("the move");
        assert_eq!(report.users_created, 2);
        assert_eq!(report.annotations_imported, 1);
        assert_eq!(report.playlists_imported, 2);
        assert_eq!(report.smart_playlists_imported, 1);
        assert_eq!(report.shares_imported, 1);
    }

    #[tokio::test]
    async fn a_move_into_a_library_that_cannot_open_says_why_and_writes_nothing() {
        for (ending, why) in [
            (Ending::Held, "library database is in use by "),
            (Ending::Failed, LOCK_FAILED),
        ] {
            let kit = OpeningKit::start().await;
            let opts = fixture_move(&kit);
            let refused = kit
                .while_waiting(run_navidrome_migration(&kit.state, &opts), async || {
                    kit.end(ending);
                })
                .await
                .expect_err("a library that cannot open takes no move");
            let words = refused.to_string();
            assert!(
                words.contains("Could not open library.db") && words.contains(why),
                "{words}"
            );
            assert!(
                kit.state
                    .accounts
                    .list_users()
                    .await
                    .expect("accounts")
                    .is_empty()
            );

            let again = run_navidrome_migration(&kit.state, &opts)
                .await
                .expect_err("it still cannot open");
            assert_eq!(again.to_string(), words);
        }
    }

    #[tokio::test]
    async fn full_navidrome_migration_is_readonly_idempotent_and_populates_all_octo_stores() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nd_dir = dir.path().join("navidrome");
        let config_dir = dir.path().join("config");
        let music_dir = dir.path().join("music");
        std::fs::create_dir_all(&nd_dir).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&music_dir).unwrap();

        let nd_db = nd_dir.join("navidrome.db");
        build_fixture_navidrome_db(&nd_db, 20250601000000, DEFAULT_NAVIDROME_KEY);
        let before_bytes = std::fs::read(&nd_db).expect("read before");

        let mut settings = AppSettings::default();
        settings.server.mode = ServerMode::Octo;
        settings.subsonic.url = None;

        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(config_dir.clone()),
                raw_settings: vec![(
                    "Library:DownloadPath".to_string(),
                    music_dir.to_string_lossy().into_owned(),
                )],
                ..Default::default()
            },
        );
        state.music_folder.set_for_tests(&music_dir);

        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        crate::services::common::test_fakes::until(|| state.own_library.live_store().is_some()).await;

        let opts = MigrationOptions {
            db_path: nd_db.to_string_lossy().into_owned(),
            switch_to_octo_mode: true,
            ..Default::default()
        };

        let report1 = run_navidrome_migration(&state, &opts)
            .await
            .expect("run migration 1");
        assert_eq!(report1.users_created, 2);
        assert_eq!(report1.annotations_imported, 1);
        assert_eq!(report1.playlists_imported, 2);
        assert_eq!(report1.smart_playlists_imported, 1);
        assert_eq!(report1.play_queues_imported, 1);
        assert_eq!(report1.bookmarks_imported, 1);
        assert_eq!(report1.shares_imported, 1);
        assert_eq!(report1.internet_radios_imported, 1);
        assert_eq!(report1.player_caps_imported, 1);
        assert!(report1.users_needing_password_reset.is_empty());
        assert_eq!(report1.last_fm_users_to_relink, vec!["brandon"]);
        assert_eq!(report1.listen_brainz_tokens_imported, 1);

        // Migrated user authenticates immediately with their original Navidrome password!
        let auth = state
            .accounts
            .verify_password(
                "brandon",
                "AdminPass123!",
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            )
            .await;
        assert!(matches!(
            auth,
            crate::services::accounts::AccountAuthOutcome::Accepted(u) if u.is_admin
        ));

        // Annotations, playlists, smart playlists, queues, bookmarks, shares, radio, caps all live!
        let ann = state
            .user_data
            .get_annotation("brandon", crate::services::user_data::ItemType::Song, "nd-song-1")
            .await
            .unwrap()
            .expect("migrated annotation");
        assert!(ann.starred);
        assert_eq!(ann.rating, 5);
        assert_eq!(ann.play_count, 14);
        assert_eq!(state.user_data.list_smart_playlists().await.unwrap().len(), 1);
        assert!(state.user_data.get_play_queue("brandon").await.unwrap().is_some());
        assert_eq!(state.user_data.list_bookmarks("brandon").await.unwrap().len(), 1);
        assert!(state.user_data.get_share("sh-1").await.unwrap().is_some());
        assert_eq!(state.user_data.list_internet_radios().await.unwrap().len(), 1);
        assert_eq!(
            state
                .user_data
                .get_player_cap("alex", "Symfonium")
                .await
                .unwrap()
                .expect("cap")
                .max_bit_rate,
            192
        );

        // Idempotent second run creates zero duplicate users, playlists, shares, or radios!
        let report2 = run_navidrome_migration(&state, &opts)
            .await
            .expect("run migration 2");
        assert_eq!(report2.users_created, 0);
        assert_eq!(report2.users_updated, 2);
        assert_eq!(report2.playlists_imported, 0);
        assert_eq!(report2.shares_imported, 0);
        assert_eq!(report2.internet_radios_imported, 0);

        // Source navidrome.db is byte-for-byte untouched and zero sidecar files exist!
        assert_eq!(std::fs::read(&nd_db).expect("read after"), before_bytes);
        assert!(!nd_dir.join("navidrome.db-wal").exists());
        assert!(!nd_dir.join("navidrome.db-shm").exists());

        stop.cancel();
        let _ = runner.await;
    }

    fn nd_playlist(id: &str, owner: &str, public: bool, rules: Option<&str>) -> super::reader::NdMigPlaylist {
        super::reader::NdMigPlaylist {
            id: id.to_string(),
            owner_username: owner.to_string(),
            name: id.to_string(),
            comment: String::new(),
            public,
            rules_json: rules.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn navidrome_rules_refuse_what_octo_cannot_keep_exactly() {
        use super::reader::{NdRulesContext, convert_navidrome_smart_rules, nd_playlist_refs};

        let playlists = vec![
            nd_playlist("mine", "brandon", false, None),
            nd_playlist("theirs-private", "alex", false, None),
            nd_playlist("theirs-public", "alex", true, None),
            nd_playlist(
                "smart-plain",
                "brandon",
                false,
                Some(r#"{"all":[{"is":{"loved":true}}]}"#),
            ),
            nd_playlist(
                "smart-nested",
                "brandon",
                false,
                Some(r#"{"all":[{"inPlaylist":{"id":"smart-plain"}}]}"#),
            ),
        ];
        let refs = nd_playlist_refs(&playlists);
        let ctx = NdRulesContext {
            playlist_id: "new",
            owner_username: "brandon",
            playlists: &refs,
        };
        let convert = |raw: &str| convert_navidrome_smart_rules(raw, &ctx);

        // Playlists: own or public, one level of smart playlist, never itself.
        assert!(convert(r#"{"all":[{"inPlaylist":{"id":"mine"}}]}"#).is_some());
        assert!(convert(r#"{"all":[{"notInPlaylist":{"id":"theirs-public"}}]}"#).is_some());
        assert!(convert(r#"{"all":[{"inPlaylist":{"id":"theirs-private"}}]}"#).is_none());
        assert!(convert(r#"{"all":[{"inPlaylist":{"id":"smart-plain"}}]}"#).is_some());
        assert!(convert(r#"{"all":[{"inPlaylist":{"id":"smart-nested"}}]}"#).is_none());
        assert!(convert(r#"{"all":[{"inPlaylist":{"id":"missing"}}]}"#).is_none());
        let itself = NdRulesContext {
            playlist_id: "mine",
            owner_username: "brandon",
            playlists: &refs,
        };
        assert!(
            convert_navidrome_smart_rules(r#"{"all":[{"inPlaylist":{"id":"mine"}}]}"#, &itself).is_none()
        );

        // A field with no Octo column, an unknown operator or sort, an offset, a broken range.
        assert!(convert(r#"{"all":[{"is":{"filepath":"a"}}]}"#).is_none());
        assert!(convert(r#"{"all":[{"matches":{"title":"a"}}]}"#).is_none());
        assert!(convert(r#"{"all":[],"sort":"nosuchfield"}"#).is_none());
        assert!(convert(r#"{"all":[{"is":{"album_id":"a"}}]}"#).is_none());
        assert!(convert(r#"{"all":[],"offset":10}"#).is_none());
        assert!(convert(r#"{"all":[{"inTheRange":{"year":[1990]}}]}"#).is_none());
        // A value only Octo's own rule checker refuses: a year in words.
        assert!(convert(r#"{"all":[{"is":{"year":"nineties"}}]}"#).is_none());
        assert!(convert(r#"{"all":[{"is":{"year":1999}}]}"#).is_some());

        // Four groups inside the top one convert, five do not.
        let nest = |levels: usize| {
            format!(
                "{}{}{}",
                r#"{"all":["#.repeat(levels),
                r#"{"is":{"loved":true}}"#,
                "]}".repeat(levels)
            )
        };
        assert!(convert(&nest(5)).is_some());
        assert!(convert(&nest(6)).is_none());

        // 100 rules with their values fit; 101 do not.
        let rules = |count: usize| {
            format!(
                r#"{{"all":[{}]}}"#,
                vec![r#"{"is":{"loved":true}}"#; count].join(",")
            )
        };
        assert!(convert(&rules(100)).is_some());
        assert!(convert(&rules(101)).is_none());

        // A big limit is held to the most a playlist plays; 0 percent is no limit; days as text.
        assert_eq!(
            convert(r#"{"any":[{"notInTheLast":{"lastPlayed":"90"}}],"limit":5000,"limitPercent":0}"#),
            Some(serde_json::json!({
                "matchMode": "any",
                "rules": [{"field": "lastplayed", "op": "notinthelast", "value": 90}],
                "limit": 2000
            }))
        );

        assert_eq!(
            convert(r#"{"all":[{"is":{"loved":true}}],"limit":50,"limitPercent":10}"#),
            Some(serde_json::json!({
                "matchMode": "all",
                "rules": [{"field": "loved", "op": "is", "value": true}],
                "limit": 50
            }))
        );
        assert_eq!(
            convert(r#"{"all":[{"is":{"loved":true}}],"limit":0,"limitPercent":10}"#),
            Some(serde_json::json!({
                "matchMode": "all",
                "rules": [{"field": "loved", "op": "is", "value": true}],
                "limitPercent": 10
            }))
        );
    }

    #[tokio::test]
    async fn navidrome_smart_rules_convert_and_unreadable_ones_come_in_as_regular_playlists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nd_dir = dir.path().join("navidrome");
        let config_dir = dir.path().join("config");
        let music_dir = dir.path().join("music");
        std::fs::create_dir_all(&nd_dir).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&music_dir).unwrap();

        let nd_db = nd_dir.join("navidrome.db");
        build_fixture_navidrome_db(&nd_db, 20250601000000, DEFAULT_NAVIDROME_KEY);
        {
            let conn = Connection::open(&nd_db).expect("open the fixture");
            for (id, name, rules) in [
                (
                    "pl-recent",
                    "Recent",
                    r#"{"all":[{"inTheLast":{"lastPlayed":30}}],"sort":"-lastPlayed","limit":50}"#,
                ),
                (
                    "pl-nested",
                    "Nested",
                    r#"{"any":[{"is":{"loved":true}},{"all":[{"gt":{"rating":3}},{"contains":{"genre":"jazz"}}]}]}"#,
                ),
                (
                    "pl-nineties",
                    "Nineties",
                    r#"{"all":[{"inTheRange":{"year":[1990,1999]}},{"inTheLast":{"albumdateadded":14}}],"sort":"-year,-rating,title","order":"desc","limitPercent":10}"#,
                ),
                (
                    "pl-in-roadtrip",
                    "From Roadtrip",
                    r#"{"all":[{"inPlaylist":{"id":"pl-manual"}},{"is":{"explicitstatus":"e"}},{"is":{"mood":"happy"}},{"is":{"albumloved":true}}]}"#,
                ),
                (
                    "pl-live",
                    "Live cuts",
                    r#"{"all":[{"contains":{"filepath":"/live/"}}]}"#,
                ),
                (
                    "pl-in-smart",
                    "From Loved",
                    r#"{"all":[{"inPlaylist":{"id":"pl-smart"}}]}"#,
                ),
                (
                    "pl-chain",
                    "Chain",
                    r#"{"all":[{"inPlaylist":{"id":"pl-in-smart"}}]}"#,
                ),
            ] {
                conn.execute(
                    "INSERT INTO playlist (id, owner_id, name, comment, public, rules) VALUES (?1, 'u-1', ?2, '', 0, ?3)",
                    params![id, name, rules],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO playlist_tracks (id, playlist_id, media_file_id) VALUES (2, 'pl-live', 'nd-song-1')",
                [],
            )
            .unwrap();
            conn.execute_batch(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2001)
                 INSERT INTO playlist_tracks (id, playlist_id, media_file_id)
                 SELECT 100 + i, 'pl-nested', printf('nd-big-%d', i) FROM n",
            )
            .unwrap();
        }

        let mut settings = AppSettings::default();
        settings.server.mode = ServerMode::Octo;
        settings.subsonic.url = None;
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(config_dir.clone()),
                raw_settings: vec![(
                    "Library:DownloadPath".to_string(),
                    music_dir.to_string_lossy().into_owned(),
                )],
                ..Default::default()
            },
        );
        state.music_folder.set_for_tests(&music_dir);
        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        crate::services::common::test_fakes::until(|| state.own_library.live_store().is_some()).await;

        let opts = MigrationOptions {
            db_path: nd_db.to_string_lossy().into_owned(),
            switch_to_octo_mode: true,
            ..Default::default()
        };
        let preview = inspect_navidrome_db(&opts).expect("preview");
        let words = preview
            .warnings
            .iter()
            .find(|w| w.contains("Navidrome rules Octo can't read"))
            .expect("the preview names the playlists");
        assert!(words.contains("Chain") && words.contains("Live cuts"), "{words}");
        assert!(
            preview.warnings.iter().any(|w| w
                == "A smart playlist plays up to 2,000 songs. Nested holds the first 2,000 of 2,001 songs."),
            "{:?}",
            preview.warnings
        );

        let report = run_navidrome_migration(&state, &opts)
            .await
            .expect("run migration");
        assert_eq!(report.playlists_imported, 9);
        assert_eq!(report.smart_playlists_imported, 6);
        let mut manual = report.smart_playlists_as_manual.clone();
        manual.sort();
        assert_eq!(manual, vec!["Chain".to_string(), "Live cuts".to_string()]);
        assert!(serde_json::to_value(&report).unwrap()["smartPlaylistsAsManual"].is_array());
        assert_eq!(
            report.smart_playlists_capped,
            vec!["Nested holds the first 2,000 of 2,001 songs.".to_string()]
        );
        assert_eq!(
            serde_json::to_value(&report).unwrap()["smartPlaylistsCapped"][0],
            "Nested holds the first 2,000 of 2,001 songs."
        );

        let stored = state
            .user_data
            .list_visible_playlists("brandon", Some("brandon"))
            .await
            .expect("playlists");
        let rules_of = |id: &str| -> Option<serde_json::Value> {
            let playlist = stored.iter().find(|p| p.id == id).expect("imported");
            playlist
                .rules_json
                .as_deref()
                .map(|raw| serde_json::from_str(raw).expect("JSON rules"))
        };
        assert_eq!(
            rules_of("pl-recent"),
            Some(serde_json::json!({
                "matchMode": "all",
                "rules": [{"field": "lastplayed", "op": "inthelast", "value": 30}],
                "sort": [{"field": "lastplayed", "order": "desc"}],
                "limit": 50
            }))
        );
        assert_eq!(
            rules_of("pl-nested"),
            Some(serde_json::json!({
                "matchMode": "any",
                "rules": [
                    {"field": "loved", "op": "is", "value": true},
                    {"matchMode": "all", "rules": [
                        {"field": "rating", "op": "gt", "value": 3},
                        {"field": "genre", "op": "contains", "value": "jazz"}
                    ]}
                ]
            }))
        );
        assert_eq!(
            rules_of("pl-nineties"),
            Some(serde_json::json!({
                "matchMode": "all",
                "rules": [
                    {"field": "year", "op": "between", "value": [1990, 1999]},
                    {"field": "albumadded", "op": "inthelast", "value": 14}
                ],
                "sort": [
                    {"field": "year", "order": "asc"},
                    {"field": "rating", "order": "asc"},
                    {"field": "title", "order": "desc"}
                ],
                "limitPercent": 10
            }))
        );
        assert_eq!(
            rules_of("pl-in-roadtrip"),
            Some(serde_json::json!({
                "matchMode": "all",
                "rules": [
                    {"field": "playlist", "op": "inplaylist", "value": "pl-manual"},
                    {"field": "explicitstatus", "op": "is", "value": "e"},
                    {"field": "tag:mood", "op": "is", "value": "happy"},
                    {"field": "albumloved", "op": "is", "value": true}
                ]
            }))
        );
        assert!(rules_of("pl-in-smart").is_some());
        assert_eq!(rules_of("pl-live"), None);
        assert_eq!(rules_of("pl-chain"), None);
        let live = stored.iter().find(|p| p.id == "pl-live").expect("imported");
        assert_eq!(live.song_ids, vec!["nd-song-1".to_string()]);

        stop.cancel();
        let _ = runner.await;
    }

    #[tokio::test]
    async fn navidrome_smart_playlists_sorted_by_play_count_or_last_played_stay_smart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nd_dir = dir.path().join("navidrome");
        let config_dir = dir.path().join("config");
        let music_dir = dir.path().join("music");
        std::fs::create_dir_all(&nd_dir).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&music_dir).unwrap();

        let nd_db = nd_dir.join("navidrome.db");
        build_fixture_navidrome_db(&nd_db, 20250601000000, DEFAULT_NAVIDROME_KEY);
        {
            let conn = Connection::open(&nd_db).expect("open the fixture");
            for (id, name, rules) in [
                (
                    "pl-most-played",
                    "Most played",
                    r#"{"all":[{"is":{"loved":true}}],"sort":"-play_count"}"#,
                ),
                (
                    "pl-last-played",
                    "Last played",
                    r#"{"all":[{"is":{"loved":true}}],"sort":"last_played","order":"desc"}"#,
                ),
                (
                    "pl-play-date",
                    "By play date",
                    r#"{"all":[{"is":{"loved":true}}],"sort":"playDate"}"#,
                ),
            ] {
                conn.execute(
                    "INSERT INTO playlist (id, owner_id, name, comment, public, rules) VALUES (?1, 'u-1', ?2, '', 0, ?3)",
                    params![id, name, rules],
                )
                .unwrap();
            }
        }

        let mut settings = AppSettings::default();
        settings.server.mode = ServerMode::Octo;
        settings.subsonic.url = None;
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(config_dir.clone()),
                raw_settings: vec![(
                    "Library:DownloadPath".to_string(),
                    music_dir.to_string_lossy().into_owned(),
                )],
                ..Default::default()
            },
        );
        state.music_folder.set_for_tests(&music_dir);
        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        crate::services::common::test_fakes::until(|| state.own_library.live_store().is_some()).await;

        let opts = MigrationOptions {
            db_path: nd_db.to_string_lossy().into_owned(),
            switch_to_octo_mode: true,
            ..Default::default()
        };
        let preview = inspect_navidrome_db(&opts).expect("preview");
        assert!(
            !preview
                .warnings
                .iter()
                .any(|w| w.contains("Navidrome rules Octo can't read")),
            "{:?}",
            preview.warnings
        );

        let report = run_navidrome_migration(&state, &opts)
            .await
            .expect("run migration");
        // The fixture's two playlists (one of them smart) and these three.
        assert_eq!(report.playlists_imported, 5);
        assert_eq!(report.smart_playlists_imported, 4);
        assert!(
            report.smart_playlists_as_manual.is_empty(),
            "{:?}",
            report.smart_playlists_as_manual
        );

        let stored = state
            .user_data
            .list_visible_playlists("brandon", Some("brandon"))
            .await
            .expect("playlists");
        let sort_of = |id: &str| -> serde_json::Value {
            let playlist = stored.iter().find(|p| p.id == id).expect("imported");
            let raw = playlist.rules_json.as_deref().expect("still a smart playlist");
            let rules: serde_json::Value = serde_json::from_str(raw).expect("JSON rules");
            rules["sort"].clone()
        };
        assert_eq!(
            sort_of("pl-most-played"),
            serde_json::json!([{"field": "playcount", "order": "desc"}])
        );
        assert_eq!(
            sort_of("pl-last-played"),
            serde_json::json!([{"field": "lastplayed", "order": "desc"}])
        );
        assert_eq!(
            sort_of("pl-play-date"),
            serde_json::json!([{"field": "lastplayed", "order": "asc"}])
        );

        stop.cancel();
        let _ = runner.await;
    }

    pub(super) fn write_tagged_mp3(song_path: &Path, title: &str, artist: &str, album: &str, year: u32) {
        std::fs::create_dir_all(song_path.parent().expect("album dir")).expect("create album dir");
        let mut bytes = vec![0u8; 417 * 20];
        for frame in 0..20 {
            bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
        }
        std::fs::write(song_path, bytes).expect("write mp3");
        let mut file = octo_media::tags::TagFile::open(song_path).expect("open mp3 tags");
        file.set_title(Some(title));
        file.set_performers(&[artist.to_string()]);
        file.set_album_artists(&[artist.to_string()]);
        file.set_album(Some(album));
        file.set_track(1);
        file.set_disc(1);
        file.set_year(year);
        file.save_fixture().expect("save mp3 tags");
    }

    #[tokio::test]
    async fn navidrome_migration_while_own_library_off_binds_and_rekeys_after_scan() {
        use std::time::Duration;

        use crate::services::user_data::ItemType;

        let dir = tempfile::tempdir().expect("tempdir");
        let nd_dir = dir.path().join("navidrome");
        let config_dir = dir.path().join("config");
        let music_dir = dir.path().join("music");
        std::fs::create_dir_all(&nd_dir).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&music_dir).unwrap();

        write_tagged_mp3(
            &music_dir.join("Radiohead").join("Kid A").join("01.mp3"),
            "Everything In Its Right Place",
            "Radiohead",
            "Kid A",
            2000,
        );

        let nd_db = nd_dir.join("navidrome.db");
        build_fixture_navidrome_db(&nd_db, 20250601000000, DEFAULT_NAVIDROME_KEY);
        {
            let conn = Connection::open(&nd_db).expect("open fixture");
            conn.execute(
                "UPDATE media_file SET path = 'Radiohead/Kid A/01.mp3' WHERE id = 'nd-song-1'",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO annotation (user_id, item_type, item_id, starred, starred_at, rating, play_count, play_date)
                 VALUES ('u-1', 'album', 'nd-al-1', 1, '2026-12-01T10:00:00Z', 4, 9, '2026-12-05T18:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO annotation (user_id, item_type, item_id, starred, starred_at, rating, play_count, play_date)
                 VALUES ('u-1', 'artist', 'nd-ar-1', 1, '2026-12-01T10:00:00Z', 5, 20, '2026-12-05T18:00:00Z')",
                [],
            )
            .unwrap();
        }

        let opts = MigrationOptions {
            db_path: nd_db.to_string_lossy().into_owned(),
            switch_to_octo_mode: true,
            ..Default::default()
        };
        let preview =
            inspect_navidrome_db_with_music_folder(&opts, Some(&music_dir)).expect("preflight inspect");
        let pf = preview.music_files.expect("music files preflight");
        assert_eq!(pf.status, MusicFilesStatus::Verified);

        let mut settings = AppSettings::default();
        settings.server.mode = ServerMode::Octo;
        settings.subsonic.url = None;
        settings.subsonic.auto_detect_download_path = false;
        settings.subsonic.enable_search_discovery = false;

        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(config_dir),
                deezer_base_url: Some("http://127.0.0.1:1".to_string()),
                last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
                raw_settings: vec![(
                    "Library:DownloadPath".to_string(),
                    music_dir.to_string_lossy().into_owned(),
                )],
                ..Default::default()
            },
        );
        state.music_folder.set_for_tests(&music_dir);
        assert!(state.own_library.live_store().is_none());

        let report = run_navidrome_migration(&state, &opts)
            .await
            .expect("migration while own library off");
        assert_eq!(report.pending_aliases_queued, 3);
        assert_eq!(report.aliases_recorded, 0);
        assert_eq!(
            state.user_data.list_unbound_source_aliases().await.unwrap().len(),
            3
        );

        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        tokio::time::timeout(
            Duration::from_secs(20),
            state
                .own_library
                .state()
                .wait_for(|s| s.counts.present >= 1 && s.pass.is_none()),
        )
        .await
        .expect("initial scan completes");

        let lib_store = state.own_library.live_store().expect("live library store");
        let (octo_song_id, octo_album_id, octo_artist_id): (String, String, String) = lib_store
            .read(|conn| {
                Ok((
                    conn.query_row("SELECT id FROM song LIMIT 1", [], |r| r.get(0))?,
                    conn.query_row("SELECT id FROM album LIMIT 1", [], |r| r.get(0))?,
                    conn.query_row("SELECT id FROM artist LIMIT 1", [], |r| r.get(0))?,
                ))
            })
            .await
            .expect("read scanned ids");
        assert_ne!(octo_song_id, "nd-song-1");
        assert_ne!(octo_album_id, "nd-al-1");
        assert_ne!(octo_artist_id, "nd-ar-1");

        let outcome = reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
            .await
            .expect("reconcile aliases");
        assert_eq!(outcome.songs_bound, 1);
        assert_eq!(outcome.albums_bound, 1);
        assert_eq!(outcome.artists_bound, 1);
        assert_eq!(outcome.aliases_written, 3);
        assert_eq!(outcome.rekey.annotations_rekeyed, 3);
        assert_eq!(outcome.rekey.playlist_entries_rekeyed, 1);
        assert_eq!(outcome.rekey.bookmarks_rekeyed, 1);
        assert_eq!(outcome.rekey.play_queues_rekeyed, 1);
        assert_eq!(outcome.rekey.shares_rekeyed, 1);

        let song_anns = state
            .user_data
            .annotations_map("brandon", ItemType::Song)
            .await
            .unwrap();
        let song_ann = song_anns.get(&octo_song_id).expect("rekeyed song annotation");
        assert!(song_ann.starred);
        assert_eq!(song_ann.rating, 5);
        assert_eq!(song_ann.play_count, 14);
        assert!(!song_anns.contains_key("nd-song-1"));

        let album_anns = state
            .user_data
            .annotations_map("brandon", ItemType::Album)
            .await
            .unwrap();
        assert_eq!(album_anns.get(&octo_album_id).expect("album ann").rating, 4);

        let artist_anns = state
            .user_data
            .annotations_map("brandon", ItemType::Artist)
            .await
            .unwrap();
        assert_eq!(
            artist_anns.get(&octo_artist_id).expect("artist ann").play_count,
            20
        );

        let pl = state
            .user_data
            .get_playlist("pl-manual")
            .await
            .unwrap()
            .expect("manual playlist");
        assert_eq!(pl.song_ids, vec![octo_song_id.clone()]);

        let bms = state.user_data.list_bookmarks("brandon").await.unwrap();
        assert_eq!(bms.len(), 1);
        assert_eq!(bms[0].song_id, octo_song_id);

        let pq = state
            .user_data
            .get_play_queue("brandon")
            .await
            .unwrap()
            .expect("play queue");
        assert_eq!(pq.current_id.as_deref(), Some(octo_song_id.as_str()));
        assert_eq!(pq.song_ids, vec![octo_song_id.clone()]);

        let share = state.user_data.get_share("sh-1").await.unwrap().expect("share");
        assert_eq!(share.entry_ids, vec![octo_song_id.clone()]);

        let (sa_count, aa_count, ra_count): (i64, i64, i64) = lib_store
            .read(|conn| {
                Ok((
                    conn.query_row(
                        "SELECT COUNT(*) FROM song_alias WHERE id = 'nd-song-1'",
                        [],
                        |r| r.get(0),
                    )?,
                    conn.query_row("SELECT COUNT(*) FROM album_alias WHERE id = 'nd-al-1'", [], |r| {
                        r.get(0)
                    })?,
                    conn.query_row(
                        "SELECT COUNT(*) FROM artist_alias WHERE id = 'nd-ar-1'",
                        [],
                        |r| r.get(0),
                    )?,
                ))
            })
            .await
            .expect("alias counts");
        assert_eq!((sa_count, aa_count, ra_count), (1, 1, 1));
        assert!(
            state
                .user_data
                .list_unbound_source_aliases()
                .await
                .unwrap()
                .is_empty()
        );

        let repeat = reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
            .await
            .expect("repeat reconcile");
        assert_eq!(repeat.songs_bound, 0);
        assert_eq!(repeat.aliases_written, 0);

        stop.cancel();
        let _ = runner.await;
    }

    #[tokio::test]
    async fn binder_handles_mp3_to_flac_format_upgrade_and_unicode_nfd_to_nfc_paths() {
        use std::time::Duration;

        use super::matcher::{IndexedSong, MigrationLibraryIndex};
        use super::model::{MatchTier, SourceTrack};
        use crate::services::user_data::{ItemType, PendingSourceAliasRecord, UserAnnotation};

        let dir = tempfile::tempdir().expect("tempdir");
        let config_dir = dir.path().join("config");
        let music_dir = dir.path().join("music");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&music_dir).unwrap();

        let mut settings = AppSettings::default();
        settings.server.mode = ServerMode::Octo;
        settings.subsonic.url = None;
        settings.subsonic.auto_detect_download_path = false;
        settings.subsonic.enable_search_discovery = false;

        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(config_dir),
                deezer_base_url: Some("http://127.0.0.1:1".to_string()),
                last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
                raw_settings: vec![(
                    "Library:DownloadPath".to_string(),
                    music_dir.to_string_lossy().into_owned(),
                )],
                ..Default::default()
            },
        );
        state.music_folder.set_for_tests(&music_dir);
        state.user_data.open_store().await.unwrap();

        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        tokio::time::timeout(
            Duration::from_secs(20),
            state.own_library.state().wait_for(|s| {
                s.store == crate::services::own_library::state::StoreState::Open
                    && s.last_pass.is_some()
                    && s.pass.is_none()
            }),
        )
        .await
        .expect("own library store opens");
        stop.cancel();
        let _ = runner.await;

        let lib_store = state.own_library.live_store().expect("live store");
        lib_store
            .write(|tx| {
                tx.execute(
                    "INSERT OR IGNORE INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                     VALUES (1, 1, x'', 'Music', ?1, 1000)",
                    params![b"/music".as_slice()],
                )?;
                tx.execute(
                    "INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, birth_utc, created_utc, created_source, updated_utc, title, artist, album, suffix, bit_rate, duration)
                     VALUES ('octo-ogg-low', 'minted', 1, ?1, ?1, 1000, 1000, 'first-sight', 1000, 'Everything', 'Radiohead', 'Kid A', 'ogg', 192, 251.0)",
                    params![b"Radiohead/Kid A/01 Everything.ogg".as_slice()],
                )?;
                tx.execute(
                    "INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, birth_utc, created_utc, created_source, updated_utc, title, artist, album, suffix, bit_rate, duration)
                     VALUES ('octo-flac-1', 'minted', 1, ?1, ?1, 1000, 1000, 'first-sight', 1000, 'Everything', 'Radiohead', 'Kid A', 'flac', 950, 251.0)",
                    params![b"Radiohead/Kid A/01 Everything.flac".as_slice()],
                )?;
                let nfc_path = "Bj\u{00f6}rk/Caf\u{00e9}/01 R\u{00e9}sum\u{00e9}.flac";
                tx.execute(
                    "INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, birth_utc, created_utc, created_source, updated_utc, title, artist, album, suffix, bit_rate, duration)
                     VALUES ('octo-nfc-1', 'minted', 1, ?1, ?1, 1000, 1000, 'first-sight', 1000, 'R\u{00e9}sum\u{00e9}', 'Bj\u{00f6}rk', 'Caf\u{00e9}', 'flac', 1000, 210.0)",
                    params![nfc_path.as_bytes()],
                )?;
                Ok(())
            })
            .await
            .expect("seed songs");

        state
            .user_data
            .upsert_pending_source_aliases(&[
                PendingSourceAliasRecord {
                    source_kind: "navidrome".to_string(),
                    item_type: ItemType::Song,
                    source_id: "nd-mp3-1".to_string(),
                    library_id: 1,
                    rel_path: "/music/Radiohead/Kid A/01 Everything.mp3".to_string(),
                    title: String::new(),
                    artist: String::new(),
                    album: String::new(),
                    duration_secs: None,
                    bound_id: None,
                    bound_utc: None,
                    created_utc: "2026-12-10T00:00:00Z".to_string(),
                },
                PendingSourceAliasRecord {
                    source_kind: "navidrome".to_string(),
                    item_type: ItemType::Song,
                    source_id: "nd-nfd-1".to_string(),
                    library_id: 1,
                    rel_path: "Bjo\u{0308}rk/Cafe\u{0301}/01 Re\u{0301}sume\u{0301}.flac".to_string(),
                    title: String::new(),
                    artist: String::new(),
                    album: String::new(),
                    duration_secs: None,
                    bound_id: None,
                    bound_utc: None,
                    created_utc: "2026-12-10T00:00:00Z".to_string(),
                },
            ])
            .await
            .unwrap();
        state
            .user_data
            .upsert_annotations_batch(
                "brandon",
                ItemType::Song,
                &[
                    UserAnnotation {
                        item_id: "nd-mp3-1".to_string(),
                        starred: true,
                        starred_utc: Some("2026-12-01T00:00:00Z".to_string()),
                        rating: 5,
                        play_count: 11,
                        last_played_utc: None,
                    },
                    UserAnnotation {
                        item_id: "nd-nfd-1".to_string(),
                        starred: true,
                        starred_utc: Some("2026-12-02T00:00:00Z".to_string()),
                        rating: 4,
                        play_count: 7,
                        last_played_utc: None,
                    },
                ],
            )
            .await
            .unwrap();

        let outcome = reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
            .await
            .expect("reconcile");
        assert_eq!(outcome.songs_bound, 2);
        assert_eq!(outcome.aliases_written, 2);
        assert_eq!(outcome.rekey.annotations_rekeyed, 2);

        let flac_ann = state
            .user_data
            .get_annotation("brandon", ItemType::Song, "octo-flac-1")
            .await
            .unwrap()
            .expect("flac annotation");
        assert_eq!(flac_ann.play_count, 11);
        let nfc_ann = state
            .user_data
            .get_annotation("brandon", ItemType::Song, "octo-nfc-1")
            .await
            .unwrap()
            .expect("nfc annotation");
        assert_eq!(nfc_ann.play_count, 7);

        let idx = MigrationLibraryIndex::from_rows(vec![IndexedSong {
            id: "octo-flac-1".to_string(),
            library_id: 1,
            rel_path: "Radiohead/Kid A/01 Everything.flac".to_string(),
            rel_path_norm: "radiohead/kid a/01 everything.flac".to_string(),
            title: "Everything".to_string(),
            title_clean: "Everything".to_string(),
            artist: "Radiohead".to_string(),
            album: "Kid A".to_string(),
            suffix: "flac".to_string(),
            bit_rate: 950,
            duration_secs: 251,
            isrcs: Vec::new(),
            mbz_recording_id: None,
            mbz_release_track_id: None,
        }]);
        let (matches, _) = idx.match_all(
            &[SourceTrack {
                local_idx: 0,
                file_path: Some("/data/music/Radiohead/Kid A/01 Everything.mp3".to_string()),
                title: "Different Tag".to_string(),
                artist: "Other".to_string(),
                ..Default::default()
            }],
            SourceKind::Plex,
            &["/data/music".to_string()],
            None,
        );
        assert_eq!(matches[0].tier, MatchTier::ExactFile);
        assert_eq!(matches[0].matched_song_id.as_deref(), Some("octo-flac-1"));

        state
            .own_library
            .close_after_drain(std::future::ready(()), Duration::from_secs(5))
            .await;
    }

    #[tokio::test]
    async fn mount_drop_unproven_guard_leaves_pending_aliases_and_external_tracks_untouched() {
        use std::time::Duration;

        use crate::services::own_library::state::Mounted;
        use crate::services::user_data::{ExternalTrackRecord, ItemType, PendingSourceAliasRecord};

        let dir = tempfile::tempdir().expect("tempdir");
        let config_dir = dir.path().join("config");
        let music_dir = dir.path().join("music");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&music_dir).unwrap();

        let mut settings = AppSettings::default();
        settings.server.mode = ServerMode::Octo;
        settings.subsonic.url = None;
        settings.subsonic.auto_detect_download_path = false;
        settings.subsonic.enable_search_discovery = false;

        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(config_dir),
                deezer_base_url: Some("http://127.0.0.1:1".to_string()),
                last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
                raw_settings: vec![(
                    "Library:DownloadPath".to_string(),
                    music_dir.to_string_lossy().into_owned(),
                )],
                ..Default::default()
            },
        );
        state.music_folder.set_for_tests(&music_dir);
        state.user_data.open_store().await.unwrap();

        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        tokio::time::timeout(
            Duration::from_secs(20),
            state.own_library.state().wait_for(|s| {
                s.store == crate::services::own_library::state::StoreState::Open
                    && s.last_pass.is_some()
                    && s.pass.is_none()
            }),
        )
        .await
        .expect("own library store opens");
        stop.cancel();
        let _ = runner.await;

        let lib_store = state.own_library.live_store().expect("live store");
        lib_store
            .write(|tx| {
                tx.execute(
                    "INSERT OR IGNORE INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                     VALUES (1, 1, x'', 'Music', ?1, 1000)",
                    params![b"/music".as_slice()],
                )?;
                tx.execute(
                    "INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, birth_utc, created_utc, created_source, updated_utc, title, artist, album, suffix, bit_rate, duration)
                     VALUES ('octo-song-guard', 'minted', 1, ?1, ?1, 1000, 1000, 'first-sight', 1000, 'Idioteque', 'Radiohead', 'Kid A', 'flac', 950, 309.0)",
                    params![b"Radiohead/Kid A/01.flac".as_slice()],
                )?;
                Ok(())
            })
            .await
            .expect("seed song");

        state
            .user_data
            .upsert_pending_source_aliases(&[PendingSourceAliasRecord {
                source_kind: "navidrome".to_string(),
                item_type: ItemType::Song,
                source_id: "nd-song-guard".to_string(),
                library_id: 1,
                rel_path: "Radiohead/Kid A/01.flac".to_string(),
                title: "Idioteque".to_string(),
                artist: "Radiohead".to_string(),
                album: "Kid A".to_string(),
                duration_secs: Some(309),
                bound_id: None,
                bound_utc: None,
                created_utc: "2026-12-10T00:00:00Z".to_string(),
            }])
            .await
            .unwrap();
        state
            .user_data
            .upsert_external_tracks(&[ExternalTrackRecord {
                ext_id: "ext-guard-1".to_string(),
                track_key: "key-guard-1".to_string(),
                title: "Idioteque".to_string(),
                artist: "Radiohead".to_string(),
                album: "Kid A".to_string(),
                duration_secs: Some(309),
                isrc: None,
                spotify_uri: None,
                youtube_video_id: None,
                source_kind: "plex".to_string(),
                bound_song_id: None,
                bound_utc: None,
                created_utc: "2026-12-10T00:00:00Z".to_string(),
                source_path: Some("/music/Radiohead/Kid A/01.flac".to_string()),
                source_roots_json: Some("[\"/music\"]".to_string()),
                path_prefix_from: None,
                path_prefix_to: None,
            }])
            .await
            .unwrap();

        state
            .own_library
            .state()
            .update(|s| s.mounted = Mounted::Unproven);

        let blocked_aliases =
            reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
                .await
                .expect("blocked alias reconcile");
        assert_eq!(blocked_aliases.songs_bound, 0);
        assert_eq!(blocked_aliases.aliases_written, 0);

        let blocked_ext =
            reconcile_unbound_tracks_with(&state.own_library, &state.accounts, &state.user_data)
                .await
                .expect("blocked ext reconcile");
        assert_eq!(blocked_ext, 0);

        assert_eq!(
            state.user_data.list_unbound_source_aliases().await.unwrap().len(),
            1
        );
        assert_eq!(
            state
                .user_data
                .list_unbound_external_tracks()
                .await
                .unwrap()
                .len(),
            1
        );

        state.own_library.state().update(|s| s.mounted = Mounted::Proven);

        let bound_aliases =
            reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data)
                .await
                .expect("proven alias reconcile");
        assert_eq!(bound_aliases.songs_bound, 1);
        assert_eq!(bound_aliases.aliases_written, 1);

        let bound_ext = reconcile_unbound_tracks_with(&state.own_library, &state.accounts, &state.user_data)
            .await
            .expect("proven ext reconcile");
        assert_eq!(bound_ext, 1);

        assert!(
            state
                .user_data
                .list_unbound_source_aliases()
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            state
                .user_data
                .list_unbound_external_tracks()
                .await
                .unwrap()
                .is_empty()
        );

        state
            .own_library
            .close_after_drain(std::future::ready(()), Duration::from_secs(5))
            .await;
    }

    #[tokio::test]
    async fn universal_plex_migration_before_scan_preserves_paths_and_play_count_and_binds_after_scan() {
        use std::collections::HashMap;
        use std::time::Duration;

        use crate::services::user_data::ItemType;

        let dir = tempfile::tempdir().expect("tempdir");
        let plex_dir = dir.path().join("plex");
        let config_dir = dir.path().join("config");
        let music_dir = dir.path().join("music");
        std::fs::create_dir_all(&plex_dir).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&music_dir).unwrap();

        write_tagged_mp3(
            &music_dir
                .join("Radiohead")
                .join("Kid A")
                .join("01 - Idioteque.mp3"),
            "Idioteque",
            "Radiohead",
            "Kid A",
            2000,
        );

        let plex_db = plex_dir.join("com.plexapp.plugins.library.db");
        {
            let conn = Connection::open(&plex_db).expect("create plex db");
            conn.execute_batch(
                "CREATE TABLE library_sections (id INTEGER PRIMARY KEY, section_type INTEGER);
                 CREATE TABLE section_locations (library_section_id INTEGER, root_path TEXT);
                 CREATE TABLE accounts (id INTEGER PRIMARY KEY, name TEXT);
                 CREATE TABLE metadata_items (id INTEGER PRIMARY KEY, parent_id INTEGER, metadata_type INTEGER, guid TEXT, title TEXT, duration INTEGER);
                 CREATE TABLE media_items (id INTEGER PRIMARY KEY, metadata_item_id INTEGER);
                 CREATE TABLE media_parts (id INTEGER PRIMARY KEY, media_item_id INTEGER, file TEXT);
                 CREATE TABLE metadata_item_settings (account_id INTEGER, guid TEXT, rating REAL, view_count INTEGER, last_viewed_at TEXT);
                 CREATE TABLE play_queue_generators (playlist_id INTEGER, metadata_item_id INTEGER, \"order\" REAL);
                 INSERT INTO library_sections VALUES (1, 8);
                 INSERT INTO section_locations VALUES (1, '/data/plex-music');
                 INSERT INTO accounts VALUES (1, 'brandon');
                 INSERT INTO metadata_items VALUES (10, NULL, 8, 'plex://artist/1', 'Radiohead', NULL);
                 INSERT INTO metadata_items VALUES (20, 10, 9, 'plex://album/1', 'Kid A', NULL);
                 INSERT INTO metadata_items VALUES (30, 20, 10, 'plex://track/1', 'Idioteque', 309000);
                 INSERT INTO metadata_items VALUES (40, NULL, 15, 'plex://pl/1', 'Plex Late Night', NULL);
                 INSERT INTO media_items VALUES (100, 30);
                 INSERT INTO media_parts VALUES (200, 100, '/data/plex-music/Radiohead/Kid A/01 - Idioteque.mp3');
                 INSERT INTO metadata_item_settings VALUES (1, 'plex://track/1', 10.0, 23, '2026-12-01T00:00:00Z');
                 INSERT INTO play_queue_generators VALUES (40, 30, 1.0);",
            )
            .expect("seed plex db");
        }

        let mut settings = AppSettings::default();
        settings.server.mode = ServerMode::Octo;
        settings.subsonic.url = None;
        settings.subsonic.auto_detect_download_path = false;
        settings.subsonic.enable_search_discovery = false;

        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(config_dir),
                deezer_base_url: Some("http://127.0.0.1:1".to_string()),
                last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
                raw_settings: vec![(
                    "Library:DownloadPath".to_string(),
                    music_dir.to_string_lossy().into_owned(),
                )],
                ..Default::default()
            },
        );
        state.music_folder.set_for_tests(&music_dir);
        assert!(state.own_library.live_store().is_none());

        let preview = inspect_universal(
            &state,
            &UniversalInspectRequest {
                source_kind: Some(SourceKind::Plex),
                target_username: Some("brandon".to_string()),
                db_path: Some(plex_db.to_string_lossy().into_owned()),
                path_prefix_from: Some("/data/plex-music".to_string()),
                path_prefix_to: Some(String::new()),
                treat_high_ratings_as_loved: true,
                ..Default::default()
            },
        )
        .await
        .expect("inspect plex");
        assert_eq!(preview.library_song_count, 0);
        assert_eq!(
            preview.music_files.as_ref().expect("preflight").status,
            MusicFilesStatus::Verified
        );

        let report = run_universal_migration(
            &state,
            &UniversalRunRequest {
                session_id: preview.session_id,
                target_username: Some("brandon".to_string()),
                source_username: None,
                people: Vec::new(),
                selected_playlist_ids: None,
                merge_playlists: true,
                keep_highest_play_count: true,
                keep_existing_ratings: true,
                hybrid_stream_unmatched: false,
                acquire_missing: false,
                track_overrides: HashMap::new(),
                switch_to_octo_mode: false,
            },
        )
        .await
        .expect("run plex migration");
        assert_eq!(report.streaming_hybrid_tracks, 1);
        assert_eq!(report.playlists_imported, 1);
        assert_eq!(report.pending_favorites_saved, 1);

        let unbound = state.user_data.list_unbound_external_tracks().await.unwrap();
        assert_eq!(unbound.len(), 1);
        assert_eq!(unbound[0].source_kind, "plex");
        assert_eq!(
            unbound[0].source_path.as_deref(),
            Some("/data/plex-music/Radiohead/Kid A/01 - Idioteque.mp3")
        );
        assert_eq!(
            unbound[0].source_roots_json.as_deref(),
            Some("[\"/data/plex-music\"]")
        );
        assert_eq!(unbound[0].path_prefix_from.as_deref(), Some("/data/plex-music"));
        assert_eq!(unbound[0].path_prefix_to.as_deref(), Some(""));

        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        tokio::time::timeout(
            Duration::from_secs(20),
            state
                .own_library
                .state()
                .wait_for(|s| s.counts.present >= 1 && s.pass.is_none()),
        )
        .await
        .expect("plex post-migration scan completes");

        let octo_song_id: String = state
            .own_library
            .live_store()
            .expect("live store")
            .read(|conn| conn.query_row("SELECT id FROM song LIMIT 1", [], |r| r.get(0)))
            .await
            .expect("octo song id");

        let upgraded = reconcile_unbound_tracks_with(&state.own_library, &state.accounts, &state.user_data)
            .await
            .expect("reconcile plex tracks");
        assert_eq!(upgraded, 1);

        let playlists = state
            .user_data
            .list_visible_playlists("brandon", Some("brandon"))
            .await
            .unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].song_ids, vec![octo_song_id.clone()]);

        let ann = state
            .user_data
            .get_annotation("brandon", ItemType::Song, &octo_song_id)
            .await
            .unwrap()
            .expect("promoted plex annotation");
        assert!(ann.starred);
        assert_eq!(ann.rating, 5);
        assert_eq!(ann.play_count, 23);
        assert_eq!(ann.last_played_utc.as_deref(), Some("2026-12-01T00:00:00.000Z"));

        stop.cancel();
        let _ = runner.await;
    }
}
