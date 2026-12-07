//! Navidrome-to-Octo read-only migration engine: inspects `navidrome.db`, decrypts Navidrome
//! AES-256-GCM passwords with default or custom `PasswordEncryptionKey`, transfers users,
//! libraries, ID aliases, annotations, playlists, smart rules, queues, bookmarks, shares,
//! internet radio, per-player caps, and scrobbler links idempotently into Octo's own stores.

pub mod aes_gcm;
pub mod importer;
pub mod matcher;
pub mod model;
pub mod normalizer;
pub mod reader;
pub mod sources;
pub mod universal;

pub use importer::{MigrationReport, run_navidrome_migration};
pub use model::{
    ConnectionProbeRequest, ConnectionProbeResponse, DetectedSourcePath, SourceDescriptor, SourceKind,
    SourcesCatalogResponse, UniversalInspectRequest, UniversalInspectResponse, UniversalRunReport,
    UniversalRunRequest,
};
pub use reader::{
    MIN_NAVIDROME_MIGRATION, MigrationCounts, MigrationError, MigrationOptions, MigrationPreview,
    inspect_navidrome_db,
};
pub use sources::{detect_local_sources, probe_connection};
pub use universal::{
    get_unmatched_csv, inspect_universal, reconcile_unbound_tracks, reconcile_unbound_tracks_with,
    run_universal_migration,
};

#[cfg(test)]
mod tests {
    use std::path::Path;

    use octo_core::settings::{AppSettings, ServerMode};
    use rusqlite::{Connection, params};
    use tokio_util::sync::CancellationToken;

    use super::aes_gcm::{DEFAULT_NAVIDROME_KEY, encode_navidrome_password};
    use super::*;
    use crate::app::{AppState, TestServices};

    fn build_fixture_navidrome_db(path: &Path, goose_version: i64, password_key: &str) {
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
}
