//! Integration and unit tests for on-box SQLite snapshots, encrypted backups, exclusions,
//! startup restore apply, and mid-swap rollback.

use std::io::{Cursor, Write};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::{TimeDelta, TimeZone, Utc};
use octo_core::common::Clock;
use octo_core::settings::{AppSettings, SettingsStore};
use octo_store::{Migration, Schema, Store};
use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags};

use super::archive::verify_sqlite_integrity;
use super::crypto::{ScryptParams, decrypt, encrypt};
use super::restore::{APPLYING_JOURNAL_FILE, PENDING_RESTORE_DIR, READY_MARKER_FILE, RestoreSeams};
use super::*;

const TEST_MIGRATIONS_V1: &[Migration] = &[Migration {
    to_version: 1,
    sql: "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL) STRICT;",
}];

const TEST_SCHEMA_V1: Schema = Schema {
    version: 1,
    min_reader_version: 1,
    migrations: TEST_MIGRATIONS_V1,
};

const TEST_MIGRATIONS_V2: &[Migration] = &[
    Migration {
        to_version: 1,
        sql: "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL) STRICT;",
    },
    Migration {
        to_version: 2,
        sql: "ALTER TABLE items ADD COLUMN note TEXT NOT NULL DEFAULT '';",
    },
];

const TEST_SCHEMA_V2: Schema = Schema {
    version: 2,
    min_reader_version: 1,
    migrations: TEST_MIGRATIONS_V2,
};

fn test_clock(start: chrono::DateTime<Utc>) -> (Arc<Mutex<chrono::DateTime<Utc>>>, Clock) {
    let now = Arc::new(Mutex::new(start));
    let clock = {
        let now = Arc::clone(&now);
        Clock::new(move || *now.lock())
    };
    (now, clock)
}

#[tokio::test]
async fn snapshot_during_concurrent_sqlite_writes_passes_integrity_check() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db_path = dir.path().join("library.db");
    let store = Store::open(&db_path, TEST_SCHEMA_V1).expect("opens store");
    store.opened().await.expect("store ready");

    // Seed initial rows.
    store
        .write(|ctx| {
            ctx.execute("INSERT INTO items (id, name) VALUES (1, 'seed')", [])?;
            Ok(())
        })
        .await
        .expect("seed write");

    let registry = Arc::new(BackupRegistry::empty());
    let live_store = store.clone();
    registry.register_store(
        "library",
        "library.db",
        StoreSource::Live {
            get_store: Arc::new(move || Some(live_store.clone())),
            fallback_path: db_path.clone(),
        },
    );

    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    let service = BackupService::new_with(
        dir.path().to_path_buf(),
        settings,
        registry,
        Clock::system(),
        ScryptParams::FAST_TEST,
        Arc::new(BackupSeams::default()),
    );

    // Hammer the database with concurrent writes while taking a snapshot.
    let writer_store = store.clone();
    let writer_handle = tokio::spawn(async move {
        for i in 2i64..=80 {
            writer_store
                .write(move |ctx| {
                    ctx.execute(
                        "INSERT INTO items (id, name) VALUES (?1, ?2)",
                        rusqlite::params![i, format!("song-{i}")],
                    )?;
                    Ok(())
                })
                .await
                .expect("concurrent write succeeds");
        }
    });

    tokio::time::sleep(Duration::from_millis(5)).await;
    let info = service
        .take_snapshot(SnapshotReason::Manual)
        .await
        .expect("snapshot succeeds under concurrent write load");

    writer_handle.await.expect("writer task joins");

    assert_eq!(info.database_count, 1);
    assert_eq!(info.reason, SnapshotReason::Manual);
    let snap_db = dir
        .path()
        .join(snapshot::BACKUPS_DIR_NAME)
        .join(&info.id)
        .join("library.db");
    assert!(snap_db.is_file());
    let schema_ver = verify_sqlite_integrity(&snap_db).expect("integrity_check ok");
    assert_eq!(schema_ver, 1);

    let conn = Connection::open_with_flags(&snap_db, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("opens");
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
        .expect("counts rows");
    assert!(
        count >= 1,
        "snapshot must contain at least the seeded row, got {count}"
    );

    store.close().await;
}

#[tokio::test]
async fn snapshot_retention_keeps_configured_count_and_mid_crash_leaves_existing_intact() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db_path = dir.path().join("library.db");
    let store = Store::open(&db_path, TEST_SCHEMA_V1).expect("opens store");
    store.opened().await.expect("store ready");

    let registry = Arc::new(BackupRegistry::empty());
    let live_store = store.clone();
    registry.register_store(
        "library",
        "library.db",
        StoreSource::Live {
            get_store: Arc::new(move || Some(live_store.clone())),
            fallback_path: db_path.clone(),
        },
    );

    let mut app_settings = AppSettings::default();
    app_settings.backup.keep_snapshots = 7;
    let settings = Arc::new(SettingsStore::for_tests(app_settings));

    let start = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let (now, clock) = test_clock(start);
    let seams = Arc::new(BackupSeams::default());
    let service = BackupService::new_with(
        dir.path().to_path_buf(),
        settings,
        registry,
        clock,
        ScryptParams::FAST_TEST,
        Arc::clone(&seams),
    );

    // Take 10 snapshots; retention must keep only the newest 7.
    let mut ids = Vec::new();
    for i in 0..10 {
        *now.lock() = start + TimeDelta::hours(i);
        let info = service
            .take_snapshot(SnapshotReason::Scheduled)
            .await
            .expect("snapshot");
        ids.push(info.id);
    }

    let kept = snapshot::list_snapshots(dir.path());
    assert_eq!(kept.len(), 7);
    let kept_ids: Vec<String> = kept.iter().map(|s| s.id.clone()).collect();
    let expected: Vec<String> = ids[3..].iter().rev().cloned().collect();
    assert_eq!(kept_ids, expected);

    // Simulate a crash right before atomic rename: leaves `.tmp-*`, existing 7 remain untouched!
    seams.fail_snapshot_before_rename.store(true, Ordering::SeqCst);
    *now.lock() = start + TimeDelta::hours(11);
    assert!(service.take_snapshot(SnapshotReason::Manual).await.is_err());

    let after_crash = snapshot::list_snapshots(dir.path());
    assert_eq!(after_crash.len(), 7);
    let has_tmp = std::fs::read_dir(dir.path().join("backups"))
        .expect("reads backups")
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with(".tmp-"));
    assert!(
        has_tmp,
        "simulated crash should leave a hidden .tmp-* staging dir"
    );

    // Next healthy snapshot cleans up the stale `.tmp-*` dir and prunes cleanly to 7.
    seams.fail_snapshot_before_rename.store(false, Ordering::SeqCst);
    *now.lock() = start + TimeDelta::hours(12);
    let newest = service
        .take_snapshot(SnapshotReason::Manual)
        .await
        .expect("recovery snapshot");
    let has_tmp_after = std::fs::read_dir(dir.path().join("backups"))
        .expect("reads backups")
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with(".tmp-"));
    assert!(!has_tmp_after, "stale .tmp-* staging dir must be cleaned up");
    let final_list = snapshot::list_snapshots(dir.path());
    assert_eq!(final_list.len(), 7);
    assert_eq!(final_list[0].id, newest.id);

    store.close().await;
}

#[tokio::test]
async fn post_migration_snapshot_triggers_once_after_schema_upgrade() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db_path = dir.path().join("library.db");

    // Create DB at v1 and close it cleanly.
    let v1 = Store::open(&db_path, TEST_SCHEMA_V1).expect("opens v1");
    v1.opened().await.expect("v1 ready");
    assert_eq!(v1.status().migrated_from, None, "fresh DB is not a migration");
    v1.write(|ctx| {
        ctx.execute("INSERT INTO items (id, name) VALUES (1, 'before-upgrade')", [])?;
        Ok(())
    })
    .await
    .expect("writes v1 row");
    v1.close().await;

    // Reopen at v2 -> triggers schema migration and sets migrated_from = Some(1).
    let v2 = Store::open(&db_path, TEST_SCHEMA_V2).expect("opens v2");
    v2.opened().await.expect("v2 ready");
    let status = v2.status();
    assert_eq!(status.schema_version, 2);
    assert_eq!(status.migrated_from, Some(1));

    let registry = Arc::new(BackupRegistry::empty());
    let live = v2.clone();
    registry.register_store(
        "library",
        "library.db",
        StoreSource::Live {
            get_store: Arc::new(move || Some(live.clone())),
            fallback_path: db_path.clone(),
        },
    );
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    let service = BackupService::new_with(
        dir.path().to_path_buf(),
        settings,
        registry,
        Clock::system(),
        ScryptParams::FAST_TEST,
        Arc::new(BackupSeams::default()),
    );

    assert_eq!(service.check_post_migration_snapshots().await, 1);
    let list = snapshot::list_snapshots(dir.path());
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].reason, SnapshotReason::PostMigration);
    assert_eq!(list[0].databases[0].schema_version, 2);

    // Calling again is idempotent for the same (store, schema_version).
    assert_eq!(service.check_post_migration_snapshots().await, 0);
    assert_eq!(snapshot::list_snapshots(dir.path()).len(), 1);

    v2.close().await;
}

#[tokio::test]
async fn full_backup_excludes_caches_reports_env_overrides_and_restores_atomically() {
    let src_dir = tempfile::tempdir().expect("src dir");
    let dst_dir = tempfile::tempdir().expect("dst dir");

    // Populate source config directory with durable files + excluded caches/runtime files.
    let src_settings_json = r#"{"Subsonic":{"Url":"http://source-navidrome:4533"}}"#;
    std::fs::write(src_dir.path().join("settings.json"), src_settings_json).expect("settings");
    let src_family_key = [0x42u8; 64];
    std::fs::write(src_dir.path().join("family.key"), src_family_key).expect("family.key");
    std::fs::create_dir_all(src_dir.path().join("octo-playlists")).expect("playlists dir");
    std::fs::write(
        src_dir.path().join("octo-playlists").join("roadtrip.m3u8"),
        "#EXTM3U\ntrack1.flac\n",
    )
    .expect("playlist file");
    std::fs::create_dir_all(src_dir.path().join("listening")).expect("listening dir");
    std::fs::write(
        src_dir.path().join("listening").join("2026-12.jsonl"),
        "{\"track\":\"a\"}\n",
    )
    .expect("listening file");

    // Excluded caches and runtime artifacts that must NEVER enter the archive.
    for excluded in [
        "prefetch/cached.flac",
        "cover-cache/cover.jpg",
        "covers/local.jpg",
        "preview-copies/clip.mp3",
        "heard-samples/sample.wav",
        "backups/2026-11-01-000000/library.db",
        "crash-reports/panic.json",
        "update/release.json",
        "browse-sessions.json",
        "admin-recovery-code",
        "server.log",
        "library.db-wal",
        "library.db-shm",
        "library.db.lock",
        "octo-playlists/stale.tmp",
    ] {
        let p = src_dir.path().join(excluded);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).expect("excluded parent");
        }
        std::fs::write(&p, b"excluded-content").expect("excluded file");
    }

    // Create source SQLite library DB via octo-store.
    let src_db_path = src_dir.path().join("library.db");
    let src_store = Store::open(&src_db_path, TEST_SCHEMA_V1).expect("opens src db");
    src_store.opened().await.expect("src db ready");
    src_store
        .write(|ctx| {
            ctx.execute(
                "INSERT INTO items (id, name) VALUES (101, 'restored-album-track')",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("writes src row");

    let src_registry = Arc::new(BackupRegistry::with_defaults());
    let live_src = src_store.clone();
    src_registry.register_store(
        "library",
        "library.db",
        StoreSource::Live {
            get_store: Arc::new(move || Some(live_src.clone())),
            fallback_path: src_db_path.clone(),
        },
    );

    // Configure env overrides on source SettingsStore (including a secret key to verify only key names appear).
    let src_settings = Arc::new(SettingsStore::from_env(
        vec![
            ("SUBSONIC__URL".into(), "http://env-navidrome:4533".into()),
            ("LIDARR__APIKEY".into(), "top-secret-lidarr-token".into()),
            ("UNRELATED_HOST_VAR".into(), "ignored".into()),
        ],
        Some(src_dir.path().join("settings.json")),
    ));
    let src_service = BackupService::new_with(
        src_dir.path().to_path_buf(),
        src_settings,
        src_registry,
        Clock::system(),
        ScryptParams::FAST_TEST,
        Arc::new(BackupSeams::default()),
    );

    let passphrase = "ocean breeze mountain trail";
    let (encrypted, manifest) = src_service
        .create_encrypted_backup(passphrase)
        .await
        .expect("creates encrypted backup");

    // Verify env_overridden_keys contains setting key names, never secret values or unrelated OS env vars.
    assert!(
        manifest
            .env_overridden_keys
            .iter()
            .any(|k| k.eq_ignore_ascii_case("Subsonic:Url")),
        "{:?}",
        manifest.env_overridden_keys
    );
    assert!(
        manifest
            .env_overridden_keys
            .iter()
            .any(|k| k.eq_ignore_ascii_case("Lidarr:ApiKey")),
        "{:?}",
        manifest.env_overridden_keys
    );
    assert!(
        !manifest
            .env_overridden_keys
            .iter()
            .any(|k| k.contains("top-secret") || k.contains("UNRELATED")),
        "{:?}",
        manifest.env_overridden_keys
    );

    // Verify no excluded paths entered the manifest or decrypted ZIP.
    let file_paths: Vec<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
    assert!(file_paths.contains(&"settings.json"));
    assert!(file_paths.contains(&"family.key"));
    assert!(file_paths.contains(&"octo-playlists/roadtrip.m3u8"));
    assert!(file_paths.contains(&"listening/2026-12.jsonl"));
    for forbidden in [
        "prefetch",
        "cover-cache",
        "covers",
        "preview-copies",
        "heard-samples",
        "backups",
        "browse-sessions",
        "admin-recovery-code",
        "server.log",
        "-wal",
        "-shm",
        ".lock",
        ".tmp",
    ] {
        assert!(
            !file_paths.iter().any(|p| p.contains(forbidden)),
            "forbidden entry '{forbidden}' leaked into backup: {file_paths:?}"
        );
    }
    src_store.close().await;

    // Populate destination config dir with pre-existing live files and SQLite sidecars.
    std::fs::write(
        dst_dir.path().join("settings.json"),
        r#"{"Subsonic":{"Url":"http://old-dest:4533"}}"#,
    )
    .expect("old settings");
    let old_key = [0x99u8; 64];
    std::fs::write(dst_dir.path().join("family.key"), old_key).expect("old key");
    std::fs::write(dst_dir.path().join("library.db"), b"old-db-bytes").expect("old db");
    std::fs::write(dst_dir.path().join("library.db-wal"), b"old-wal-bytes").expect("old wal");
    std::fs::write(dst_dir.path().join("library.db-shm"), b"old-shm-bytes").expect("old shm");
    std::fs::write(dst_dir.path().join("library.gen"), b"1\n").expect("old gen");
    std::fs::write(dst_dir.path().join("library.1.db"), b"old-gen-1").expect("old gen 1");

    let dst_settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    let dst_service = BackupService::new_with(
        dst_dir.path().to_path_buf(),
        dst_settings,
        Arc::new(BackupRegistry::with_defaults()),
        Clock::system(),
        ScryptParams::FAST_TEST,
        Arc::new(BackupSeams::default()),
    );

    // Wrong passphrase on preview & stage leaves live destination completely untouched.
    assert!(matches!(
        dst_service
            .preview_restore(encrypted.clone(), "wrong passphrase".into())
            .await,
        Err(BackupError::WrongPassphraseOrCorrupt)
    ));
    assert!(matches!(
        dst_service
            .stage_restore(encrypted.clone(), "wrong passphrase".into())
            .await,
        Err(BackupError::WrongPassphraseOrCorrupt)
    ));
    assert!(dst_service.status().staged_restore.is_none());
    assert_eq!(
        std::fs::read_to_string(dst_dir.path().join("settings.json")).expect("unchanged"),
        r#"{"Subsonic":{"Url":"http://old-dest:4533"}}"#
    );

    // Preview succeeds without modifying dst_dir.
    let preview = dst_service
        .preview_restore(encrypted.clone(), passphrase.into())
        .await
        .expect("preview succeeds");
    assert_eq!(preview.database_count, 1);
    assert_eq!(preview.file_count, 4);
    assert!(preview.has_family_key);
    assert!(
        preview
            .env_overridden_keys
            .iter()
            .any(|k| k.eq_ignore_ascii_case("Subsonic:Url"))
    );
    assert!(!dst_dir.path().join(PENDING_RESTORE_DIR).exists());

    // Stage restore and verify status reports it.
    let staged = dst_service
        .stage_restore(encrypted, passphrase.into())
        .await
        .expect("stage succeeds");
    assert_eq!(staged.database_count, 1);
    assert_eq!(staged.file_count, 4);
    assert!(staged.has_family_key);
    assert_eq!(dst_service.status().staged_restore, Some(staged));

    // Apply staged restore as startup does (before SettingsStore::load / store open).
    let result = apply_pending_restore_if_ready(dst_dir.path(), None).expect("restore applied");
    assert!(result.ok, "restore error: {:?}", result.error);
    assert_eq!(result.restored_databases, 1);
    assert_eq!(result.restored_files, 4);
    let before_name = result
        .before_restore_dir
        .clone()
        .expect("before-restore dir recorded");
    assert!(before_name.starts_with("before-restore-"));

    // Old files and ALL SQLite sidecars/generations were preserved in `before-restore-*`.
    let before_dir = dst_dir.path().join(&before_name);
    assert_eq!(
        std::fs::read_to_string(before_dir.join("settings.json")).expect("old settings preserved"),
        r#"{"Subsonic":{"Url":"http://old-dest:4533"}}"#
    );
    assert_eq!(
        std::fs::read(before_dir.join("family.key")).expect("old key preserved"),
        old_key
    );
    assert_eq!(
        std::fs::read(before_dir.join("library.db")).expect("old db preserved"),
        b"old-db-bytes"
    );
    assert_eq!(
        std::fs::read(before_dir.join("library.db-wal")).expect("old wal preserved"),
        b"old-wal-bytes"
    );
    assert_eq!(
        std::fs::read(before_dir.join("library.db-shm")).expect("old shm preserved"),
        b"old-shm-bytes"
    );
    assert_eq!(
        std::fs::read(before_dir.join("library.gen")).expect("old gen preserved"),
        b"1\n"
    );
    assert_eq!(
        std::fs::read(before_dir.join("library.1.db")).expect("old gen 1 preserved"),
        b"old-gen-1"
    );
    assert!(!dst_dir.path().join("library.db-wal").exists());
    assert!(!dst_dir.path().join("library.db-shm").exists());
    assert!(!dst_dir.path().join("library.gen").exists());
    assert!(!dst_dir.path().join("library.1.db").exists());

    // Restored files and DB are live and intact.
    assert_eq!(
        std::fs::read_to_string(dst_dir.path().join("settings.json")).expect("restored settings"),
        src_settings_json
    );
    assert_eq!(
        std::fs::read(dst_dir.path().join("family.key")).expect("restored key"),
        src_family_key
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dst_dir.path().join("family.key"))
            .expect("family.key meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "family.key must preserve 0600 permissions");
    }
    assert_eq!(
        std::fs::read_to_string(dst_dir.path().join("octo-playlists").join("roadtrip.m3u8"))
            .expect("restored playlist"),
        "#EXTM3U\ntrack1.flac\n"
    );
    assert_eq!(
        verify_sqlite_integrity(&dst_dir.path().join("library.db")).expect("restored DB ok"),
        1
    );
    let conn = Connection::open_with_flags(
        dst_dir.path().join("library.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("opens restored DB");
    let restored_name: String = conn
        .query_row("SELECT name FROM items WHERE id = 101", [], |row| row.get(0))
        .expect("reads restored row");
    assert_eq!(restored_name, "restored-album-track");

    // pending-restore is gone, notice is readable and dismissible.
    assert!(!dst_dir.path().join(PENDING_RESTORE_DIR).exists());
    assert_eq!(dst_service.status().last_restore_result, Some(result));
    assert!(dst_service.dismiss_restore_notice().expect("dismisses"));
    assert!(dst_service.status().last_restore_result.is_none());
}

#[tokio::test]
async fn mid_swap_restore_failure_rolls_back_every_live_file_and_sidecar() {
    let src_dir = tempfile::tempdir().expect("src dir");
    let dst_dir = tempfile::tempdir().expect("dst dir");

    std::fs::write(
        src_dir.path().join("settings.json"),
        r#"{"Backup":{"KeepSnapshots":30}}"#,
    )
    .expect("src settings");
    std::fs::write(src_dir.path().join("family.key"), [0x11u8; 64]).expect("src key");
    let src_db = src_dir.path().join("library.db");
    let store = Store::open(&src_db, TEST_SCHEMA_V1).expect("opens src");
    store.opened().await.expect("ready");
    store.close().await;

    let reg = Arc::new(BackupRegistry::with_defaults());
    reg.register_store("library", "library.db", StoreSource::PathOnly(src_db));
    let src_service = BackupService::new_with(
        src_dir.path().to_path_buf(),
        Arc::new(SettingsStore::for_tests(AppSettings::default())),
        reg,
        Clock::system(),
        ScryptParams::FAST_TEST,
        Arc::new(BackupSeams::default()),
    );

    let passphrase = "rollback-test-passphrase";
    let (encrypted, _) = src_service
        .create_encrypted_backup(passphrase)
        .await
        .expect("backup");

    // Seed destination with live data.
    std::fs::write(dst_dir.path().join("settings.json"), r#"{"Live":true}"#).expect("live settings");
    std::fs::write(dst_dir.path().join("family.key"), [0xAAu8; 64]).expect("live key");
    std::fs::write(dst_dir.path().join("library.db"), b"live-db").expect("live db");
    std::fs::write(dst_dir.path().join("library.db-wal"), b"live-wal").expect("live wal");

    let dst_service = BackupService::new_with(
        dst_dir.path().to_path_buf(),
        Arc::new(SettingsStore::for_tests(AppSettings::default())),
        Arc::new(BackupRegistry::with_defaults()),
        Clock::system(),
        ScryptParams::FAST_TEST,
        Arc::new(BackupSeams::default()),
    );
    dst_service
        .stage_restore(encrypted, passphrase.into())
        .await
        .expect("staged");

    // Inject failure right after the first restored move (DB moved, files not yet moved).
    let result = apply_pending_restore_if_ready(
        dst_dir.path(),
        Some(&RestoreSeams {
            fail_after_moves: Some(1),
        }),
    )
    .expect("returns failed result");
    assert!(!result.ok);
    assert!(result.error.as_deref().unwrap_or("").contains("rolled back"));

    // Every single live file and SQLite sidecar must be restored to its pre-swap contents!
    assert_eq!(
        std::fs::read_to_string(dst_dir.path().join("settings.json")).expect("live settings"),
        r#"{"Live":true}"#
    );
    assert_eq!(
        std::fs::read(dst_dir.path().join("family.key")).expect("live key"),
        [0xAAu8; 64]
    );
    assert_eq!(
        std::fs::read(dst_dir.path().join("library.db")).expect("live db"),
        b"live-db"
    );
    assert_eq!(
        std::fs::read(dst_dir.path().join("library.db-wal")).expect("live wal"),
        b"live-wal"
    );
    assert!(!dst_dir.path().join(PENDING_RESTORE_DIR).exists());
    let quarantined = std::fs::read_dir(dst_dir.path())
        .expect("reads dst")
        .flatten()
        .any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("pending-restore.failed-")
        });
    assert!(quarantined, "failed pending-restore must be quarantined");
}

#[tokio::test]
async fn tampered_staged_restore_and_incomplete_stage_leave_live_data_untouched() {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("settings.json"), r#"{"Keep":"me"}"#).expect("live settings");

    // 1. Incomplete pending-restore without ready.json is cleaned up silently.
    let pending = dir.path().join(PENDING_RESTORE_DIR);
    std::fs::create_dir_all(&pending).expect("pending dir");
    std::fs::write(pending.join("partial.txt"), b"partial").expect("partial");
    assert!(apply_pending_restore_if_ready(dir.path(), None).is_none());
    assert!(!pending.exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("settings.json")).expect("still intact"),
        r#"{"Keep":"me"}"#
    );

    // 2. Forged ZIP with path traversal is rejected by preview_restore and stage_restore.
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("../escape.txt", opts).expect("entry");
        zip.write_all(b"boom").expect("write");
        zip.finish().expect("finish");
    }
    let bad_backup =
        encrypt(&buf.into_inner(), "valid-passphrase-1", ScryptParams::FAST_TEST).expect("encrypts");
    // Sanity check decrypt works so we know the rejection is from archive path validation.
    assert!(decrypt(&bad_backup, "valid-passphrase-1").is_ok());

    let svc = BackupService::new_with(
        dir.path().to_path_buf(),
        Arc::new(SettingsStore::for_tests(AppSettings::default())),
        Arc::new(BackupRegistry::with_defaults()),
        Clock::system(),
        ScryptParams::FAST_TEST,
        Arc::new(BackupSeams::default()),
    );
    assert!(matches!(
        svc.preview_restore(bad_backup.clone(), "valid-passphrase-1".into())
            .await,
        Err(BackupError::InvalidArchive(_))
    ));
    assert!(matches!(
        svc.stage_restore(bad_backup, "valid-passphrase-1".into()).await,
        Err(BackupError::InvalidArchive(_))
    ));

    // 3. Staged backup whose files were tampered with on disk before restart fails re-verification.
    let (good_backup, _) = svc
        .create_encrypted_backup("valid-passphrase-1")
        .await
        .expect("good backup");
    svc.stage_restore(good_backup, "valid-passphrase-1".into())
        .await
        .expect("stages");
    assert!(pending.join(READY_MARKER_FILE).is_file());
    std::fs::write(
        pending.join("files").join("settings.json"),
        r#"{"Tampered":true}"#,
    )
    .expect("tampers staged file");

    let res = apply_pending_restore_if_ready(dir.path(), None).expect("returns failure");
    assert!(!res.ok);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("settings.json")).expect("live settings untouched"),
        r#"{"Keep":"me"}"#
    );
}

#[tokio::test]
async fn mid_phase_b_hard_kill_resumes_cleanly_on_next_boot() {
    let src_dir = tempfile::tempdir().expect("src dir");
    let dst_dir = tempfile::tempdir().expect("dst dir");

    std::fs::write(
        src_dir.path().join("settings.json"),
        r#"{"Subsonic":{"Url":"http://restored:4533"}}"#,
    )
    .expect("src settings");
    let new_key = [0x42u8; 64];
    std::fs::write(src_dir.path().join("family.key"), new_key).expect("src key");

    let src_svc = BackupService::new_with(
        src_dir.path().to_path_buf(),
        Arc::new(SettingsStore::for_tests(AppSettings::default())),
        Arc::new(BackupRegistry::with_defaults()),
        Clock::system(),
        ScryptParams::FAST_TEST,
        Arc::new(BackupSeams::default()),
    );
    let (encrypted, _) = src_svc
        .create_encrypted_backup("crash-recovery-pass")
        .await
        .expect("creates backup");

    // Populate live destination files.
    std::fs::write(
        dst_dir.path().join("settings.json"),
        r#"{"Subsonic":{"Url":"http://live-original:4533"}}"#,
    )
    .expect("dst settings");
    let old_key = [0x11u8; 64];
    std::fs::write(dst_dir.path().join("family.key"), old_key).expect("dst key");

    let dst_svc = BackupService::new_with(
        dst_dir.path().to_path_buf(),
        Arc::new(SettingsStore::for_tests(AppSettings::default())),
        Arc::new(BackupRegistry::with_defaults()),
        Clock::system(),
        ScryptParams::FAST_TEST,
        Arc::new(BackupSeams::default()),
    );
    dst_svc
        .stage_restore(encrypted, "crash-recovery-pass".into())
        .await
        .expect("stages restore");

    // Simulate a hard SIGKILL mid-Phase-B: Phase A already saved original files into
    // `before-restore-crash/`, wrote `pending-restore/applying.json`, and placed ONLY
    // `settings.json` (leaving `family.key` missing in `dst_dir` while `pending-restore/` is intact).
    let pending = dst_dir.path().join(PENDING_RESTORE_DIR);
    let before_name = "before-restore-crash";
    let before_dir = dst_dir.path().join(before_name);
    std::fs::create_dir_all(&before_dir).expect("before dir");
    std::fs::rename(
        dst_dir.path().join("settings.json"),
        before_dir.join("settings.json"),
    )
    .expect("move original settings");
    std::fs::rename(dst_dir.path().join("family.key"), before_dir.join("family.key"))
        .expect("move original key");
    std::fs::write(
        pending.join(APPLYING_JOURNAL_FILE),
        format!(r#"{{"beforeRestoreDir":"{before_name}"}}"#),
    )
    .expect("write journal");
    // Place partial Phase B file #1 only (leave file #2 absent).
    std::fs::copy(
        pending.join("files").join("settings.json"),
        dst_dir.path().join("settings.json"),
    )
    .expect("partial place");
    assert!(!dst_dir.path().join("family.key").exists());

    // Next boot resumes cleanly from intact `pending-restore/` + `applying.json`!
    let result = apply_pending_restore_if_ready(dst_dir.path(), None).expect("resumes restore");
    assert!(result.ok, "resume should succeed: {:?}", result.error);
    assert_eq!(result.before_restore_dir.as_deref(), Some(before_name));
    assert!(!pending.exists());
    assert_eq!(
        std::fs::read_to_string(dst_dir.path().join("settings.json")).expect("restored settings"),
        r#"{"Subsonic":{"Url":"http://restored:4533"}}"#
    );
    assert_eq!(
        std::fs::read(dst_dir.path().join("family.key")).expect("restored key"),
        new_key
    );
    // Original files in `before-restore-crash/` were NEVER overwritten by the partial file.
    assert_eq!(
        std::fs::read_to_string(before_dir.join("settings.json")).expect("saved original settings"),
        r#"{"Subsonic":{"Url":"http://live-original:4533"}}"#
    );
    assert_eq!(
        std::fs::read(before_dir.join("family.key")).expect("saved original key"),
        old_key
    );
}
