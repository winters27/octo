//! Deterministic fault injectors for Own-Server DST:
//! - `.octobkp` bit-flips, truncation, wrong passphrase, and tampered ZIPs (SHA mismatch, corrupt
//!   SQLite, path traversal, excluded `.db` / `-wal` / `backups/` paths)
//! - Multi-generation + uncheckpointed WAL / stale `.owner` / garbage `-shm` hazards
//! - Hard-SIGKILL Phase-A and Phase-B startup restore cut-point simulator
//! - Synthetic Navidrome `navidrome.db` fixture generator (WAL frames, UTF-8 paths, AES-256-GCM
//!   passwords, smart playlists, shares, transcoding join, scrobbler user_props)

use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use chrono::Utc;
use octo::services::accounts::ACCOUNTS_DB;
use octo::services::backup::crypto::encrypt;
use octo::services::backup::restore::{
    APPLYING_JOURNAL_FILE, PENDING_RESTORE_DIR, READY_MARKER_FILE, preview_encrypted_backup,
    stage_encrypted_backup,
};
use octo::services::migration::aes_gcm::encode_navidrome_password;
use octo::services::own_library::service::LIBRARY_DB;
use octo::services::user_data::USERDATA_DB;
use rusqlite::{Connection, params};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::cluster::FAST_SCRYPT;
use super::rng::{SplitMix64, TraceLog};

/// Runs a seeded corruption, truncation, wrong-passphrase, and tampered-ZIP battery against
/// `preview_encrypted_backup` and `stage_encrypted_backup`, asserting EVERY attack fails closed
/// without modifying `<config_dir>`.
pub fn fuzz_corrupt_backups(
    config_dir: &Path,
    valid_archive: &[u8],
    valid_passphrase: &str,
    rng: &mut SplitMix64,
    trace: &mut TraceLog,
) {
    let pending_before = config_dir.join(PENDING_RESTORE_DIR).exists();

    // 1. Wrong passphrase and empty passphrase must be rejected.
    for bad_pw in ["", "wrong-passphrase-12345"] {
        if preview_encrypted_backup(valid_archive, bad_pw, Vec::new()).is_ok() {
            trace.fail(format!("preview accepted invalid passphrase '{bad_pw}'"));
        }
        if stage_encrypted_backup(config_dir, valid_archive, bad_pw, Utc::now()).is_ok() {
            trace.fail(format!("stage accepted invalid passphrase '{bad_pw}'"));
        }
    }

    // 2. Truncations across header, salt/nonce, ciphertext, and AEAD tag boundaries.
    let trunc_lens = [
        0usize,
        1,
        7,
        32,
        63,
        64,
        79,
        valid_archive.len().saturating_sub(1),
        valid_archive.len().saturating_sub(17),
    ];
    for len in trunc_lens {
        let slice = &valid_archive[..len.min(valid_archive.len())];
        if preview_encrypted_backup(slice, valid_passphrase, Vec::new()).is_ok() {
            trace.fail(format!("preview accepted truncated archive of {len} bytes"));
        }
    }

    // 3. Seeded random bit-flips across magic, KDF params, salt/nonce, ciphertext, and AEAD tag.
    for flip_idx in 0..8 {
        let mut mutated = valid_archive.to_vec();
        let pos = match flip_idx {
            0 => rng.gen_range(8.min(mutated.len())),                 // magic
            1 => 8 + rng.gen_range(24.min(mutated.len() - 8)),        // version/kdf/scrypt
            2 => 32 + rng.gen_range(32.min(mutated.len() - 32)),      // salt/nonce
            3 => mutated.len().saturating_sub(1 + rng.gen_range(16)), // AEAD tag
            _ => rng.gen_range(mutated.len()),                        // anywhere in payload
        };
        mutated[pos] ^= 1u8 << (rng.gen_range(8) as u8);
        if preview_encrypted_backup(&mutated, valid_passphrase, Vec::new()).is_ok() {
            trace.fail(format!("preview accepted bit-flipped archive at byte {pos}"));
        }
    }

    // 4. Valid-AEAD tampered ZIP attacks:
    //    (a) path traversal (`files/../evil.txt`)
    //    (b) forbidden DB/sidecar in `files/` (`files/library.db`, `files/accounts.db-wal`, `files/backups/x`)
    //    (c) matching SHA-256 on corrupted SQLite bytes (`PRAGMA integrity_check` gate)
    //    (d) SHA-256 mismatch on manifest database entry
    let tampered_archives = [
        build_tampered_zip_archive(
            valid_passphrase,
            "traversal",
            "../evil.txt",
            b"pwned",
            false,
            false,
        ),
        build_tampered_zip_archive(
            valid_passphrase,
            "db-in-files",
            "library.db",
            b"not-allowed-in-files",
            false,
            false,
        ),
        build_tampered_zip_archive(
            valid_passphrase,
            "wal-in-files",
            "accounts.db-wal",
            b"not-allowed-wal",
            false,
            false,
        ),
        build_tampered_zip_archive(
            valid_passphrase,
            "corrupt-sqlite",
            "settings.json",
            b"{}",
            true,
            false,
        ),
        build_tampered_zip_archive(
            valid_passphrase,
            "sha-mismatch",
            "settings.json",
            b"{}",
            false,
            true,
        ),
    ];
    for (label, bytes) in tampered_archives {
        if preview_encrypted_backup(&bytes, valid_passphrase, Vec::new()).is_ok() {
            trace.fail(format!("preview accepted tampered ZIP attack '{label}'"));
        }
        if stage_encrypted_backup(config_dir, &bytes, valid_passphrase, Utc::now()).is_ok() {
            trace.fail(format!("stage accepted tampered ZIP attack '{label}'"));
        }
    }

    let pending_after = config_dir.join(PENDING_RESTORE_DIR).exists();
    if pending_before != pending_after {
        trace.fail("rejected corrupt/tampered backups mutated pending-restore presence");
    }
    trace.record(
        "fuzz_corrupt_backups: all invalid passphrases, truncations, bit-flips, and tampered ZIPs rejected",
    );
}

fn build_tampered_zip_archive(
    passphrase: &str,
    label: &'static str,
    rel_file_path: &str,
    file_bytes: &[u8],
    corrupt_sqlite: bool,
    wrong_sha: bool,
) -> (&'static str, Vec<u8>) {
    let db_bytes = if corrupt_sqlite {
        b"SQLite format 3\0CORRUPT_GARBAGE_PAGES_NOT_A_VALID_DB".to_vec()
    } else {
        // Minimal valid SQLite DB bytes.
        let tmp = tempfile::NamedTempFile::new().expect("temp sqlite");
        let conn = Connection::open(tmp.path()).expect("open temp sqlite");
        conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1);")
            .expect("populate temp sqlite");
        drop(conn);
        std::fs::read(tmp.path()).expect("read temp sqlite")
    };
    let db_sha = if wrong_sha {
        "0".repeat(64)
    } else {
        hex::encode(Sha256::digest(&db_bytes))
    };
    let file_sha = hex::encode(Sha256::digest(file_bytes));

    let manifest = json!({
        "formatVersion": 1,
        "octoVersion": "2026.10.5",
        "createdUtc": "2026-12-07T12:00:00.0000000Z",
        "databases": [{
            "name": "library",
            "filename": "library.db",
            "sha256": db_sha,
            "sizeBytes": db_bytes.len()
        }],
        "files": [{
            "path": rel_file_path,
            "sha256": file_sha,
            "sizeBytes": file_bytes.len()
        }],
        "envOverriddenKeys": []
    });

    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut cursor);
        let opts =
            zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("manifest.json", opts).unwrap();
        zip.write_all(manifest.to_string().as_bytes()).unwrap();
        zip.start_file("databases/library.db", opts).unwrap();
        zip.write_all(&db_bytes).unwrap();
        zip.start_file(format!("files/{rel_file_path}"), opts).unwrap();
        zip.write_all(file_bytes).unwrap();
        zip.finish().unwrap();
    }
    let encrypted = encrypt(&cursor.into_inner(), passphrase, FAST_SCRYPT).expect("encrypt tampered zip");
    (label, encrypted)
}

/// Injects stale multi-generation DB files (`library.3.db` + `library.gen`, `accounts.2.db` +
/// `accounts.gen`), stale `.owner.<dead>.1` / `.lock`, and garbage `-shm` files into `config_dir`
/// right before a restore so we verify `apply_pending_restore_if_ready` evacuates EVERY generation
/// and sidecar cleanly.
pub fn inject_multigen_and_sidecar_hazards(config_dir: &Path, trace: &mut TraceLog) {
    let fake_gen = b"octo-store-gen-v1\n3\n";
    let _ = std::fs::write(config_dir.join("library.gen"), fake_gen);
    let _ = std::fs::write(config_dir.join("library.3.db"), b"stale-higher-gen-library");
    let _ = std::fs::write(config_dir.join("library.3.db-wal"), b"stale-wal");
    let _ = std::fs::write(config_dir.join("library.3.db-shm"), b"garbage-shm");
    let _ = std::fs::write(config_dir.join("library.db.owner.dead-host.99"), b"stale-owner");
    let _ = std::fs::write(config_dir.join("library.db.lock"), b"");

    let _ = std::fs::write(config_dir.join("accounts.gen"), b"octo-store-gen-v1\n2\n");
    let _ = std::fs::write(config_dir.join("accounts.2.db"), b"stale-higher-gen-accounts");
    let _ = std::fs::write(config_dir.join("userdata.gen"), b"octo-store-gen-v1\n4\n");
    let _ = std::fs::write(config_dir.join("userdata.4.db"), b"stale-higher-gen-userdata");

    trace.record("inject_multigen_and_sidecar_hazards: planted gen 2/3/4 files, .gen, .owner, .lock, -shm");
}

/// Simulates abrupt `SIGKILL` / power-loss cut points during `apply_pending_restore_if_ready`:
/// - `cut = 0`: Mid-stage before `ready.json` was written (incomplete `pending-restore/`).
/// - `cut = 1`: Mid-Phase-A (`applying.json` written, `library.db` already moved to `before-restore-crash/`,
///   `accounts.db` & `userdata.db` still in `config_dir`).
/// - `cut = 2`: Between Phase A and Phase B (`config_dir` live DBs emptied into `before-restore-crash/`,
///   `pending-restore/ready.json` + `applying.json` intact).
/// - `cut = 3`: Mid-Phase-B (`library.db` already copied from `pending-restore/databases/` into `config_dir`,
///   `accounts.db` & `userdata.db` not yet copied, `applying.json` + `ready.json` still intact).
pub fn simulate_hard_sigkill_restore_cut(config_dir: &Path, cut: usize, trace: &mut TraceLog) {
    let pending_dir = config_dir.join(PENDING_RESTORE_DIR);
    let before_name = format!("before-restore-sigkill-{cut}");
    let before_dir = config_dir.join(&before_name);

    match cut {
        0 => {
            let _ = std::fs::remove_file(pending_dir.join(READY_MARKER_FILE));
            trace.record("SIGKILL cut 0: removed ready.json (incomplete stage)");
        }
        1 => {
            std::fs::create_dir_all(&before_dir).expect("before_dir cut 1");
            std::fs::write(
                pending_dir.join(APPLYING_JOURNAL_FILE),
                format!(r#"{{"beforeRestoreDir":"{before_name}"}}"#),
            )
            .expect("write applying.json");
            let live_lib = config_dir.join(LIBRARY_DB);
            if live_lib.exists() {
                std::fs::rename(&live_lib, before_dir.join(LIBRARY_DB)).expect("move lib cut 1");
            }
            trace
                .record("SIGKILL cut 1: mid-Phase-A (1 of 3 DBs moved to before-dir, applying.json present)");
        }
        2 => {
            std::fs::create_dir_all(&before_dir).expect("before_dir cut 2");
            std::fs::write(
                pending_dir.join(APPLYING_JOURNAL_FILE),
                format!(r#"{{"beforeRestoreDir":"{before_name}"}}"#),
            )
            .expect("write applying.json");
            for db in [LIBRARY_DB, ACCOUNTS_DB, USERDATA_DB] {
                let src = config_dir.join(db);
                if src.exists() {
                    std::fs::rename(&src, before_dir.join(db)).expect("move db cut 2");
                }
            }
            trace.record("SIGKILL cut 2: between Phase A and Phase B (live DBs evacuated, pending intact)");
        }
        _ => {
            std::fs::create_dir_all(&before_dir).expect("before_dir cut 3");
            std::fs::write(
                pending_dir.join(APPLYING_JOURNAL_FILE),
                format!(r#"{{"beforeRestoreDir":"{before_name}"}}"#),
            )
            .expect("write applying.json");
            for db in [LIBRARY_DB, ACCOUNTS_DB, USERDATA_DB] {
                let src = config_dir.join(db);
                if src.exists() {
                    std::fs::rename(&src, before_dir.join(db)).expect("move db cut 3");
                }
            }
            let staged_lib = pending_dir.join("databases").join(LIBRARY_DB);
            if staged_lib.is_file() {
                std::fs::copy(&staged_lib, config_dir.join(LIBRARY_DB)).expect("partial copy lib cut 3");
            }
            trace.record("SIGKILL cut 3: mid-Phase-B (library.db copied, accounts/userdata pending)");
        }
    }
}

/// Summary of a generated synthetic Navidrome DB fixture for oracle assertions.
pub struct SyntheticNavidromeFixture {
    pub db_path: PathBuf,
    pub password_key: Option<String>,
    pub admin_username: String,
    pub admin_password: String,
    pub listener_username: String,
    pub listener_password: String,
    pub song_rel_paths: Vec<(String, i64, String)>, // (nd_song_id, lib_id, rel_path)
    pub expected_play_count: i64,
    pub expected_rating: i32,
}

/// Creates a rich synthetic `navidrome.db` with uncommitted WAL frames (`wal_autocheckpoint = 0`),
/// non-ASCII/special-character paths, AES-256-GCM passwords (default or custom key), annotations,
/// manual & smart playlists (including an unconvertible rule to verify safe skip), play queue,
/// bookmark, song/album/artist shares, radio, transcoding-joined player cap, and `user_props`.
pub fn build_synthetic_navidrome_db(
    dir: &Path,
    seed: u64,
    rng: &mut SplitMix64,
    use_custom_key: bool,
    goose_version: i64,
) -> SyntheticNavidromeFixture {
    let sub_name = if rng.gen_bool(1, 2) {
        format!("navidrome cafe 50% #{seed}")
    } else {
        format!("nd-src-{seed}")
    };
    let sub_dir = dir.join(sub_name);
    std::fs::create_dir_all(&sub_dir).expect("create nd sub_dir");
    let db_path = sub_dir.join("navidrome.db");

    let key_str = if use_custom_key {
        format!("CustomKey-{seed:08x}-Secret!")
    } else {
        octo::services::migration::aes_gcm::DEFAULT_NAVIDROME_KEY.to_string()
    };

    let conn = Connection::open(&db_path).expect("create synthetic navidrome.db");
    // Enable WAL and disable autocheckpoint so uncommitted WAL frames remain in `navidrome.db-wal`
    // to prove the read-only snapshot reader replays WAL frames without mutating Navidrome's dir!
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA wal_autocheckpoint = 0;
        CREATE TABLE goose_db_version (id INTEGER PRIMARY KEY, version_id INTEGER NOT NULL, is_applied INTEGER NOT NULL);
        CREATE TABLE library (id INTEGER PRIMARY KEY, name TEXT, path TEXT, pid_album TEXT, pid_track TEXT);
        CREATE TABLE user (id TEXT PRIMARY KEY, user_name TEXT, name TEXT, email TEXT, is_admin INTEGER, password TEXT);
        CREATE TABLE library_user (user_id TEXT, library_id INTEGER);
        CREATE TABLE media_file (id TEXT PRIMARY KEY, library_id INTEGER, path TEXT, album_id TEXT, artist_id TEXT, missing INTEGER DEFAULT 0);
        CREATE TABLE album (id TEXT PRIMARY KEY, name TEXT, album_artist TEXT);
        CREATE TABLE artist (id TEXT PRIMARY KEY, name TEXT);
        CREATE TABLE annotation (user_id TEXT, item_type TEXT, item_id TEXT, starred INTEGER, starred_at TEXT, rating INTEGER, play_count INTEGER, play_date TEXT);
        CREATE TABLE playlist (id TEXT PRIMARY KEY, owner_id TEXT, name TEXT, comment TEXT, public INTEGER, rules TEXT);
        CREATE TABLE playlist_tracks (id INTEGER PRIMARY KEY, playlist_id TEXT, media_file_id TEXT);
        CREATE TABLE playqueue (user_id TEXT PRIMARY KEY, current TEXT, position INTEGER, changed_by TEXT, items TEXT);
        CREATE TABLE bookmark (user_id TEXT, item_id TEXT, position INTEGER, comment TEXT);
        CREATE TABLE share (id TEXT PRIMARY KEY, user_id TEXT, description TEXT, resource_ids TEXT, resource_type TEXT, expires_at TEXT, visit_count INTEGER, downloadable INTEGER);
        CREATE TABLE radio (id TEXT PRIMARY KEY, name TEXT, stream_url TEXT, home_page_url TEXT);
        CREATE TABLE transcoding (id TEXT PRIMARY KEY, name TEXT, target_format TEXT);
        CREATE TABLE player (id TEXT PRIMARY KEY, user_id TEXT, client TEXT, max_bit_rate INTEGER, transcoding_id TEXT);
        CREATE TABLE user_props (user_id TEXT, key TEXT, value TEXT);
        ",
    )
    .expect("create synthetic navidrome schema");

    conn.execute(
        "INSERT INTO goose_db_version (version_id, is_applied) VALUES (?1, 1)",
        params![goose_version],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO library (id, name, path, pid_album, pid_track) VALUES (1, 'Primary Music', '/music/lib-1', 'default', 'default')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO library (id, name, path, pid_album, pid_track) VALUES (2, 'Second Library', '/music/lib-2', 'default', 'default')",
        [],
    )
    .unwrap();

    let admin_username = format!("admin_{:04x}", seed as u16);
    let admin_password = rng.gen_password();
    let listener_username = format!("alice_{:04x}", seed as u16);
    let listener_password = rng.gen_password();

    let mut nonce1 = [0u8; 12];
    nonce1[..8].copy_from_slice(&seed.to_le_bytes());
    let mut nonce2 = [0u8; 12];
    nonce2[..8].copy_from_slice(&seed.wrapping_add(1).to_le_bytes());
    let admin_pw_enc = encode_navidrome_password(&admin_password, &key_str, &nonce1);
    let listener_pw_enc = encode_navidrome_password(&listener_password, &key_str, &nonce2);

    conn.execute(
        "INSERT INTO user (id, user_name, name, email, is_admin, password) VALUES ('nd-u-1', ?1, 'Admin', 'a@octo.local', 1, ?2)",
        params![admin_username, admin_pw_enc],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO user (id, user_name, name, email, is_admin, password) VALUES ('nd-u-2', ?1, 'Alice', 'al@octo.local', 0, ?2)",
        params![listener_username, listener_pw_enc],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO library_user (user_id, library_id) VALUES ('nd-u-1', 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO library_user (user_id, library_id) VALUES ('nd-u-1', 2)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO library_user (user_id, library_id) VALUES ('nd-u-2', 1)",
        [],
    )
    .unwrap();

    conn.execute("INSERT INTO artist (id, name) VALUES ('nd-ar-1', 'Kestrel')", [])
        .unwrap();
    conn.execute(
        "INSERT INTO album (id, name, album_artist) VALUES ('nd-al-1', 'Glass Choir', 'Kestrel')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO album (id, name, album_artist) VALUES ('nd-al-2', 'Private Vault', 'Kestrel')",
        [],
    )
    .unwrap();

    let rel1 = "Kestrel/Glass Choir/01 Cafe Nocturne.flac".to_string();
    let rel2 = "Kestrel/Glass Choir/02 Signal Path.flac".to_string();
    let rel3 = "Kestrel/Private Vault/01 Secret Tape.flac".to_string();
    conn.execute(
        "INSERT INTO media_file (id, library_id, path, album_id, artist_id, missing) VALUES ('nd-s-1', 1, ?1, 'nd-al-1', 'nd-ar-1', 0)",
        params![rel1],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO media_file (id, library_id, path, album_id, artist_id, missing) VALUES ('nd-s-2', 1, ?1, 'nd-al-1', 'nd-ar-1', 0)",
        params![rel2],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO media_file (id, library_id, path, album_id, artist_id, missing) VALUES ('nd-s-3', 2, ?1, 'nd-al-2', 'nd-ar-1', 0)",
        params![rel3],
    )
    .unwrap();
    // Missing song must be skipped cleanly by importer!
    conn.execute(
        "INSERT INTO media_file (id, library_id, path, album_id, artist_id, missing) VALUES ('nd-s-missing', 1, 'Ghost/gone.flac', 'nd-al-1', 'nd-ar-1', 1)",
        [],
    )
    .unwrap();

    let expected_play_count = 5 + (rng.gen_range(20) as i64);
    let expected_rating = 1 + (rng.gen_range(5) as i32);
    conn.execute(
        "INSERT INTO annotation (user_id, item_type, item_id, starred, starred_at, rating, play_count, play_date)
         VALUES ('nd-u-1', 'media_file', 'nd-s-1', 1, '2026-12-01T10:00:00Z', ?1, ?2, '2026-12-05T18:00:00Z')",
        params![expected_rating, expected_play_count],
    )
    .unwrap();

    // Manual playlist
    conn.execute(
        "INSERT INTO playlist (id, owner_id, name, comment, public, rules) VALUES ('nd-pl-1', 'nd-u-1', 'Late Night Drive', 'Imported', 1, NULL)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO playlist_tracks (id, playlist_id, media_file_id) VALUES (1, 'nd-pl-1', 'nd-s-1'), (2, 'nd-pl-1', 'nd-s-2')",
        [],
    )
    .unwrap();
    // Valid smart playlist
    conn.execute(
        r#"INSERT INTO playlist (id, owner_id, name, comment, public, rules)
           VALUES ('nd-pl-smart', 'nd-u-1', 'Loved FLACs', 'Smart', 1, '{"all":[{"is":{"loved":true}}],"sort":"playCount","order":"desc","limit":50}')"#,
        [],
    )
    .unwrap();
    // A smart playlist whose rule names a field Octo has no column for: it comes in as a regular
    // playlist of the songs Navidrome had in it, never as a wider rule.
    conn.execute(
        r#"INSERT INTO playlist (id, owner_id, name, comment, public, rules)
           VALUES ('nd-pl-bad-smart', 'nd-u-1', 'Unsupported Rule', 'Comes in as regular', 0, '{"all":[{"contains":{"filepath":"/live/"}}]}')"#,
        [],
    )
    .unwrap();

    // Play queue + bookmark + album share + radio + transcoding-joined player cap + user_props
    conn.execute(
        "INSERT INTO playqueue (user_id, current, position, changed_by, items) VALUES ('nd-u-1', 'nd-s-1', 42000, 'OctoWeb', 'nd-s-1,nd-s-2')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO bookmark (user_id, item_id, position, comment) VALUES ('nd-u-1', 'nd-s-2', 19500, 'Great bridge')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO share (id, user_id, description, resource_ids, resource_type, expires_at, visit_count, downloadable)
         VALUES ('nd-sh-album', 'nd-u-1', 'Shared Album', 'nd-al-1', 'album', '2028-01-01T00:00:00Z', 3, 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO radio (id, name, stream_url, home_page_url) VALUES ('nd-rad-1', 'SomaFM Groove', 'https://ice1.somafm.com/groovesalad-128-mp3', 'https://somafm.com')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO transcoding (id, name, target_format) VALUES ('tc-opus', 'Opus', 'opus')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO player (id, user_id, client, max_bit_rate, transcoding_id) VALUES ('p-1', 'nd-u-2', 'Symfonium', 192, 'tc-opus')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO user_props (user_id, key, value) VALUES ('nd-u-1', 'lastfm_session_key', 'lf-key-dst'), ('nd-u-1', 'listenbrainz_token', 'lb-tok-dst')",
        [],
    )
    .unwrap();

    // Intentionally leave `conn` dropped WITHOUT checkpointing (`PRAGMA wal_autocheckpoint = 0`)
    // so `navidrome.db-wal` holds live frames during migration!
    drop(conn);

    SyntheticNavidromeFixture {
        db_path,
        password_key: use_custom_key.then_some(key_str),
        admin_username,
        admin_password,
        listener_username,
        listener_password,
        song_rel_paths: vec![
            ("nd-s-1".to_string(), 1, rel1),
            ("nd-s-2".to_string(), 1, rel2),
            ("nd-s-3".to_string(), 2, rel3),
        ],
        expected_play_count,
        expected_rating,
    }
}
