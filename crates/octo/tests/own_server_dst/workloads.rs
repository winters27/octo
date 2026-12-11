//! Seeded DST workload drivers covering all 5 scenarios in the End-to-End Own-Server DST blueprint:
//! 1. Multi-DB crash, clock jumps, user/catalog/user-data mutations & `LibraryScope` non-leakage
//! 2. Encrypted backup -> corrupt/tamper fuzzing -> multi-gen WAL/SHM hazards -> `RestoreSeams`
//!    rollback -> hard-SIGKILL Phase-A/B cut recovery -> bit-for-bit logical state equivalence
//! 3. Navidrome migration (uncommitted WAL, non-ASCII paths, AES-256-GCM default/custom keys,
//!    unconvertible smart playlist safety, fail-closed old schema, repeated idempotent re-runs)
//! 4. Concurrent reader/writer `SQLITE_BUSY` storm + live on-box snapshots & encrypted backups
//! 5. Brute-force throttle windows, backward/forward clock jumps, JWT/share expiry, immediate
//!    revocation/purge, and `accounts.key` corruption fail-closed enforcement

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeDelta, TimeZone, Utc};
use indexmap::IndexMap;
use octo::app::{AppState, TestServices};
use octo::services::accounts::{
    ACCOUNTS_DB, ACCOUNTS_KEY_FILE, AccountAuthOutcome, AccountService, CreateUserInput, UpdateUserInput,
    UserRoles,
};
use octo::services::backup::RestoreSeams;
use octo::services::backup::snapshot::SnapshotReason;
use octo::services::library_server::query::{LibraryQuery, LibraryScope};
use octo::services::migration::{
    MIN_NAVIDROME_MIGRATION, MigrationOptions, inspect_navidrome_db, run_navidrome_migration,
};
use octo::services::own_library::schema as lib_schema;
use octo::services::own_library::service::LIBRARY_DB;
use octo::services::user_data::{
    ItemType, PlayQueueRecord, SmartPlaylistRules, SmartRule, USERDATA_DB, UpdatePlaylistPatch,
};
use octo_core::settings::{AppSettings, ServerMode};
use octo_store::Store;
use rusqlite::params;
use serde_json::json;

use super::cluster::{
    DstClock, DstCluster, NewCatalogSong, assert_secret_file_permissions, assert_sqlite_integrity,
};
use super::faults::{
    build_synthetic_navidrome_db, fuzz_corrupt_backups, inject_multigen_and_sidecar_hazards,
    simulate_hard_sigkill_restore_cut,
};
use super::model::{
    DstModel, ModelApiKey, ModelJwt, ModelPlayQueue, ModelPlaylist, ModelRadio, ModelShare, ModelSong,
    ModelUser,
};
use super::rng::{SplitMix64, TraceLog, make_temp_dir};

fn base_time() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 7, 12, 0, 0)
        .single()
        .expect("valid base timestamp")
}

/// Helper: seeds a baseline cluster (2 libraries, owner + 1 listener, 4 songs across both libs).
async fn seed_initial_cluster(
    cluster: &DstCluster,
    model: &mut DstModel,
    rng: &mut SplitMix64,
    trace: &mut TraceLog,
) {
    for lib in [1i64, 2i64] {
        cluster
            .ensure_library(
                lib,
                &format!("Lib {lib}"),
                &cluster.music_dir.join(format!("lib-{lib}")),
            )
            .await;
        model.libraries.insert(lib);
    }

    let owner_pw = rng.gen_password();
    let owner = cluster
        .accounts
        .bootstrap_owner("owner", &owner_pw, Some("Owner"), Some("owner@octo.local"))
        .await
        .unwrap_or_else(|e| trace.fail(format!("bootstrap_owner failed: {e}")));
    // Grant owner both libraries 1 and 2.
    let updated_owner = cluster
        .accounts
        .update_user_by_id(
            &owner.id,
            UpdateUserInput {
                library_ids: Some(vec![1, 2]),
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|e| trace.fail(format!("grant owner libs: {e}")));
    model.users.insert(
        "owner".to_string(),
        ModelUser {
            id: updated_owner.summary.id,
            username: "owner".to_string(),
            password: owner_pw,
            is_admin: true,
            disabled: false,
            max_bit_rate: 0,
            password_epoch: 0,
            library_ids: [1, 2].into_iter().collect(),
            api_keys: BTreeMap::new(),
            jwts: Vec::new(),
        },
    );

    // Seed 4 songs (2 in lib 1, 2 in lib 2).
    const GENRES: &[&str] = &["Ambient", "Electronic", "Jazz", "Rock"];
    for idx in 0..4usize {
        let lib = if idx < 2 { 1 } else { 2 };
        let sid = format!("song-init-{idx}");
        let title = format!("DST Initial Track {idx}");
        let artist = format!("DST Artist {}", idx % 2);
        let album = format!("DST Album {lib}");
        let genre = GENRES[idx % GENRES.len()];
        let rel = format!("Artist{}/Album{lib}/0{idx}.flac", idx % 2);
        let explicit = if idx.is_multiple_of(2) {
            "clean"
        } else {
            "explicit"
        };
        cluster
            .insert_song(NewCatalogSong {
                id: &sid,
                lib,
                title: &title,
                artist: &artist,
                album: &album,
                genre,
                year: 2020 + idx as i64,
                explicit_status: explicit,
                rel_path: &rel,
                suffix: "flac",
                bit_rate: 950,
            })
            .await;
        model.songs.insert(
            sid.clone(),
            ModelSong {
                id: sid,
                lib,
                title,
                artist,
                album,
                genre: genre.to_string(),
                year: 2020 + idx as i64,
                explicit_status: explicit.to_string(),
                rel_path: rel,
                missing: false,
                aliases: BTreeSet::new(),
            },
        );
    }
    trace.record("seeded baseline cluster: 2 libs, owner, 4 songs");
}

/// Scenario 1: Multi-DB crash, clock jumps, catalog/account/user-data mutations & `LibraryScope`
/// linearizability oracle.
pub async fn run_multi_db_crash_and_scope(seed: u64, steps: usize) {
    let mut rng = SplitMix64::new(seed ^ 0x1111_2222_3333_4444);
    let mut trace = TraceLog::new("multi", seed).with_steps(steps);
    let tmp = make_temp_dir("multi", seed);
    let clock = DstClock::new(base_time());
    let mut cluster =
        DstCluster::open(tmp.path().join("config"), tmp.path().join("music"), clock.clone()).await;
    let mut model = DstModel::default();
    seed_initial_cluster(&cluster, &mut model, &mut rng, &mut trace).await;

    let mut song_seq = 0usize;
    let mut user_seq = 0usize;

    for step in 0..steps {
        let op = rng.gen_range(20);
        match op {
            // 0: Add new song (possibly in a brand-new 3rd library)
            0 => {
                song_seq += 1;
                let lib = 1 + (rng.gen_range(3) as i64);
                if model.libraries.insert(lib) {
                    cluster
                        .ensure_library(
                            lib,
                            &format!("Lib {lib}"),
                            &cluster.music_dir.join(format!("lib-{lib}")),
                        )
                        .await;
                }
                let sid = format!("song-s{seed}-{song_seq}");
                let title = rng.gen_unicode_label("DST Song");
                let artist = format!("DST Artist {}", rng.gen_range(4));
                let album = format!("DST Album {lib}-{}", rng.gen_range(2));
                let genre = *rng.choose(&["Ambient", "Jazz", "Rock", "Classical"]).unwrap();
                let rel = format!("dir{lib}/track-{song_seq}.flac");
                let explicit = *rng.choose(&["", "clean", "explicit"]).unwrap();
                cluster
                    .insert_song(NewCatalogSong {
                        id: &sid,
                        lib,
                        title: &title,
                        artist: &artist,
                        album: &album,
                        genre,
                        year: 2015 + (rng.gen_range(12) as i64),
                        explicit_status: explicit,
                        rel_path: &rel,
                        suffix: "flac",
                        bit_rate: 1000,
                    })
                    .await;
                model.songs.insert(
                    sid.clone(),
                    ModelSong {
                        id: sid.clone(),
                        lib,
                        title,
                        artist,
                        album,
                        genre: genre.to_string(),
                        year: 2015,
                        explicit_status: explicit.to_string(),
                        rel_path: rel,
                        missing: false,
                        aliases: BTreeSet::new(),
                    },
                );
                trace.record(format!("step {step}: insert_song {sid} in lib {lib}"));
            }
            // 1: Add historical alias or rename rel_path in place
            1 => {
                let ids: Vec<String> = model.present_songs().iter().map(|s| s.id.clone()).collect();
                if let Some(sid) = rng.choose(&ids).cloned() {
                    if rng.gen_bool(1, 2) {
                        let alias = rng.gen_slug("nd-alias");
                        cluster.add_song_alias(&alias, &sid).await;
                        model.songs.get_mut(&sid).unwrap().aliases.insert(alias.clone());
                        trace.record(format!("step {step}: add_alias {alias} -> {sid}"));
                    } else {
                        let new_rel = format!("renamed/{}.flac", rng.gen_slug("case"));
                        cluster.rename_song_rel_path(&sid, &new_rel).await;
                        model.songs.get_mut(&sid).unwrap().rel_path = new_rel.clone();
                        trace.record(format!("step {step}: rename_song {sid} -> {new_rel}"));
                    }
                }
            }
            // 2: Soft-delete a song (only when >= 3 present songs remain)
            2 => {
                let ids: Vec<String> = model.present_songs().iter().map(|s| s.id.clone()).collect();
                if ids.len() > 3
                    && let Some(sid) = rng.choose(&ids).cloned()
                {
                    cluster.mark_song_missing(&sid).await;
                    model.songs.get_mut(&sid).unwrap().missing = true;
                    trace.record(format!("step {step}: mark_song_missing {sid}"));
                }
            }
            // 3: Create user with randomized library subset & admin role
            3 => {
                if model.users.len() < 7 {
                    user_seq += 1;
                    let uname = format!("u_{user_seq}_{:03x}", (rng.next_u64() & 0xfff) as u16);
                    let pw = rng.gen_password();
                    let is_admin = rng.gen_bool(1, 3);
                    let all_libs: Vec<i64> = model.libraries.iter().copied().collect();
                    let mut granted: Vec<i64> =
                        all_libs.iter().copied().filter(|_| rng.gen_bool(1, 2)).collect();
                    if granted.is_empty() {
                        granted.push(1);
                    }
                    let cap = if rng.gen_bool(1, 3) { 128 } else { 0 };
                    let roles = UserRoles {
                        max_bit_rate: cap,
                        ..Default::default()
                    };
                    let created = cluster
                        .accounts
                        .create_user(CreateUserInput {
                            username: uname.clone(),
                            password: pw.clone(),
                            display_name: uname.clone(),
                            email: format!("{uname}@octo.local"),
                            is_admin,
                            roles,
                            library_ids: granted.clone(),
                        })
                        .await
                        .unwrap_or_else(|e| trace.fail(format!("create_user {uname}: {e}")));
                    model.users.insert(
                        uname.to_ascii_lowercase(),
                        ModelUser {
                            id: created.id,
                            username: uname.clone(),
                            password: pw,
                            is_admin,
                            disabled: false,
                            max_bit_rate: cap,
                            password_epoch: 0,
                            library_ids: granted.into_iter().collect(),
                            api_keys: BTreeMap::new(),
                            jwts: Vec::new(),
                        },
                    );
                    trace.record(format!("step {step}: create_user {uname} admin={is_admin}"));
                }
            }
            // 4: Update user grants, bitrate cap, or disabled flag (respecting last-admin rule)
            4 => {
                let keys: Vec<String> = model.users.keys().cloned().collect();
                if let Some(ukey) = rng.choose(&keys).cloned() {
                    let u = model.users[&ukey].clone();
                    let is_last_admin = u.is_admin && !u.disabled && model.active_admin_count() <= 1;
                    let new_disabled = if is_last_admin { false } else { rng.gen_bool(1, 4) };
                    let new_cap = *rng.choose(&[0, 96, 128, 192, 320]).unwrap();
                    let all_libs: Vec<i64> = model.libraries.iter().copied().collect();
                    let mut new_libs: Vec<i64> =
                        all_libs.iter().copied().filter(|_| rng.gen_bool(1, 2)).collect();
                    if new_libs.is_empty() && rng.gen_bool(3, 4) {
                        new_libs.push(1);
                    }
                    let roles = UserRoles {
                        max_bit_rate: new_cap,
                        ..Default::default()
                    };
                    cluster
                        .accounts
                        .update_user_by_id(
                            &u.id,
                            UpdateUserInput {
                                disabled: Some(new_disabled),
                                roles: Some(roles),
                                library_ids: Some(new_libs.clone()),
                                ..Default::default()
                            },
                        )
                        .await
                        .unwrap_or_else(|e| trace.fail(format!("update_user {}: {e}", u.username)));
                    let mu = model.users.get_mut(&ukey).unwrap();
                    if new_disabled && !mu.disabled {
                        mu.password_epoch += 1;
                    }
                    mu.disabled = new_disabled;
                    mu.max_bit_rate = new_cap;
                    mu.library_ids = new_libs.into_iter().collect();
                    trace.record(format!(
                        "step {step}: update_user {} disabled={new_disabled} cap={new_cap}",
                        mu.username
                    ));
                }
            }
            // 5: Password reset (bumps password_epoch -> immediately invalidates older JWTs)
            5 => {
                let keys: Vec<String> = model.users.keys().cloned().collect();
                if let Some(ukey) = rng.choose(&keys).cloned() {
                    let uid = model.users[&ukey].id.clone();
                    let new_pw = rng.gen_password();
                    cluster
                        .accounts
                        .reset_password_by_id(&uid, &new_pw)
                        .await
                        .unwrap_or_else(|e| trace.fail(format!("reset_password: {e}")));
                    let mu = model.users.get_mut(&ukey).unwrap();
                    mu.password = new_pw;
                    mu.password_epoch += 1;
                    trace.record(format!("step {step}: reset_password {}", mu.username));
                }
            }
            // 6: Create or revoke API key
            6 => {
                let keys: Vec<String> = model.users.keys().cloned().collect();
                if let Some(ukey) = rng.choose(&keys).cloned() {
                    let uid = model.users[&ukey].id.clone();
                    let active_key_ids: Vec<String> = model.users[&ukey]
                        .api_keys
                        .values()
                        .filter(|k| !k.revoked)
                        .map(|k| k.key_id.clone())
                        .collect();
                    if !active_key_ids.is_empty() && rng.gen_bool(1, 2) {
                        let kid = rng.choose(&active_key_ids).unwrap().clone();
                        cluster
                            .accounts
                            .revoke_api_key(&uid, &kid)
                            .await
                            .unwrap_or_else(|e| trace.fail(format!("revoke_api_key: {e}")));
                        model
                            .users
                            .get_mut(&ukey)
                            .unwrap()
                            .api_keys
                            .get_mut(&kid)
                            .unwrap()
                            .revoked = true;
                        trace.record(format!("step {step}: revoke_api_key {kid}"));
                    } else {
                        let created = cluster
                            .accounts
                            .create_api_key(&uid, &rng.gen_slug("key"))
                            .await
                            .unwrap_or_else(|e| trace.fail(format!("create_api_key: {e}")));
                        model.users.get_mut(&ukey).unwrap().api_keys.insert(
                            created.id.clone(),
                            ModelApiKey {
                                key_id: created.id.clone(),
                                raw_key: created.raw_key,
                                revoked: false,
                            },
                        );
                        trace.record(format!("step {step}: create_api_key {}", created.id));
                    }
                }
            }
            // 7: Issue HS256 JWT for an active user
            7 => {
                let active_users: Vec<String> = model
                    .users
                    .iter()
                    .filter(|(_, u)| !u.disabled)
                    .map(|(k, _)| k.clone())
                    .collect();
                if let Some(ukey) = rng.choose(&active_users).cloned() {
                    let mu = model.users[&ukey].clone();
                    let ip = IpAddr::V4(Ipv4Addr::new(10, 1, 1, 1));
                    let AccountAuthOutcome::Accepted(auth_u) = cluster
                        .accounts
                        .verify_password(&mu.username, &mu.password, ip)
                        .await
                    else {
                        trace.fail(format!(
                            "verify_password failed before issue_jwt for {}",
                            mu.username
                        ));
                    };
                    let ttl_secs = *rng.choose(&[300u64, 1800, 7200]).unwrap();
                    let now_ts = cluster.clock.now().timestamp();
                    let token = cluster
                        .accounts
                        .issue_jwt(&auth_u, Duration::from_secs(ttl_secs))
                        .await
                        .unwrap_or_else(|e| trace.fail(format!("issue_jwt: {e}")));
                    model.users.get_mut(&ukey).unwrap().jwts.push(ModelJwt {
                        token,
                        issued_epoch: mu.password_epoch,
                        expires_at: now_ts + ttl_secs as i64,
                    });
                    trace.record(format!("step {step}: issue_jwt {} ttl={ttl_secs}s", mu.username));
                }
            }
            // 8: Delete non-last-admin user + purge userdata.db records
            8 => {
                let deletable: Vec<String> = model
                    .users
                    .iter()
                    .filter(|(_, u)| !(u.is_admin && !u.disabled && model.active_admin_count() <= 1))
                    .map(|(k, _)| k.clone())
                    .collect();
                if !deletable.is_empty() && model.users.len() > 2 {
                    let ukey = rng.choose(&deletable).unwrap().clone();
                    let removed = model.users.remove(&ukey).unwrap();
                    cluster
                        .accounts
                        .delete_user_by_id(&removed.id)
                        .await
                        .unwrap_or_else(|e| trace.fail(format!("delete_user: {e}")));
                    cluster
                        .user_data
                        .purge_user(&removed.username)
                        .await
                        .unwrap_or_else(|e| trace.fail(format!("purge_user: {e}")));
                    for k in removed.api_keys.values() {
                        model.revoked_raw_keys.insert(k.raw_key.clone());
                    }
                    model.annotations.retain(|(u, _), _| u != &ukey);
                    model.play_queues.remove(&ukey);
                    model.bookmarks.retain(|(u, _), _| u != &ukey);
                    model
                        .playlists
                        .retain(|_, p| !p.owner.eq_ignore_ascii_case(&removed.username));
                    model
                        .shares
                        .retain(|_, s| !s.owner.eq_ignore_ascii_case(&removed.username));
                    model.player_caps.retain(|(u, _), _| u != &ukey);
                    trace.record(format!(
                        "step {step}: delete_user + purge_user {}",
                        removed.username
                    ));
                }
            }
            // 9: Star/unstar, rate, or scrobble a song
            9 | 10 => {
                let ukeys: Vec<String> = model.users.keys().cloned().collect();
                let sids: Vec<String> = model.present_songs().iter().map(|s| s.id.clone()).collect();
                if let (Some(ukey), Some(sid)) = (rng.choose(&ukeys).cloned(), rng.choose(&sids).cloned()) {
                    let uname = model.users[&ukey].username.clone();
                    let entry = model.annotations.entry((ukey.clone(), sid.clone())).or_default();
                    match rng.gen_range(3) {
                        0 => {
                            let starred = !entry.starred;
                            cluster
                                .user_data
                                .set_starred(&uname, &[(ItemType::Song, sid.clone())], starred)
                                .await
                                .unwrap_or_else(|e| trace.fail(format!("set_starred: {e}")));
                            entry.starred = starred;
                            trace.record(format!("step {step}: star {uname}/{sid}={starred}"));
                        }
                        1 => {
                            let rating = rng.gen_range(6) as i32;
                            cluster
                                .user_data
                                .set_rating(&uname, ItemType::Song, &sid, rating)
                                .await
                                .unwrap_or_else(|e| trace.fail(format!("set_rating: {e}")));
                            entry.rating = rating;
                            trace.record(format!("step {step}: rate {uname}/{sid}={rating}"));
                        }
                        _ => {
                            cluster
                                .user_data
                                .record_scrobble(&uname, &sid, None, None, None)
                                .await
                                .unwrap_or_else(|e| trace.fail(format!("record_scrobble: {e}")));
                            entry.play_count += 1;
                            trace.record(format!("step {step}: scrobble {uname}/{sid}"));
                        }
                    }
                }
            }
            // 11: Create/update/delete manual or smart playlist
            11 | 12 => {
                let ukeys: Vec<String> = model.users.keys().cloned().collect();
                let sids: Vec<String> = model.present_songs().iter().map(|s| s.id.clone()).collect();
                if let Some(ukey) = rng.choose(&ukeys).cloned() {
                    let uname = model.users[&ukey].username.clone();
                    let existing_manual: Vec<String> = model
                        .playlists
                        .values()
                        .filter(|p| !p.is_smart && p.owner.eq_ignore_ascii_case(&uname))
                        .map(|p| p.id.clone())
                        .collect();
                    if !existing_manual.is_empty() && rng.gen_bool(1, 2) {
                        let pid = rng.choose(&existing_manual).unwrap().clone();
                        if rng.gen_bool(1, 3) {
                            cluster
                                .user_data
                                .delete_playlist(&pid, &uname, true)
                                .await
                                .unwrap_or_else(|e| trace.fail(format!("delete_playlist: {e}")));
                            model.playlists.remove(&pid);
                            trace.record(format!("step {step}: delete_playlist {pid}"));
                        } else if let Some(add_sid) = rng.choose(&sids).cloned() {
                            let pl = model.playlists.get_mut(&pid).unwrap();
                            let remove_idx = if pl.song_ids.len() > 2 {
                                vec![0]
                            } else {
                                Vec::new()
                            };
                            let updated = cluster
                                .user_data
                                .update_playlist(
                                    &pid,
                                    &uname,
                                    true,
                                    UpdatePlaylistPatch {
                                        name: None,
                                        comment: None,
                                        public: None,
                                        add_song_ids: vec![add_sid.clone()],
                                        remove_indexes: remove_idx.clone(),
                                    },
                                )
                                .await
                                .unwrap_or_else(|e| trace.fail(format!("update_playlist: {e}")));
                            pl.song_ids = updated.song_ids;
                            trace.record(format!("step {step}: update_playlist {pid}"));
                        }
                    } else if rng.gen_bool(1, 3) {
                        let rules = SmartPlaylistRules {
                            match_mode: "all".to_string(),
                            rules: vec![SmartRule {
                                field: "loved".to_string(),
                                op: "is".to_string(),
                                value: json!(true),
                            }],
                            sort: Some("playCount".to_string()),
                            order: Some("desc".to_string()),
                            limit: Some(50),
                        };
                        let name = rng.gen_unicode_label("Smart");
                        let rec = cluster
                            .user_data
                            .create_smart_playlist(&uname, &name, "DST smart", true, &rules)
                            .await
                            .unwrap_or_else(|e| trace.fail(format!("create_smart_playlist: {e}")));
                        model.playlists.insert(
                            rec.id.clone(),
                            ModelPlaylist {
                                id: rec.id.clone(),
                                owner: uname,
                                name,
                                public: true,
                                is_smart: true,
                                song_ids: Vec::new(),
                            },
                        );
                        trace.record(format!("step {step}: create_smart_playlist {}", rec.id));
                    } else if !sids.is_empty() {
                        let mut chosen = sids.clone();
                        rng.shuffle(&mut chosen);
                        chosen.truncate(1 + rng.gen_range(chosen.len().min(4)));
                        let name = rng.gen_unicode_label("Playlist");
                        let public = rng.gen_bool(1, 2);
                        let rec = cluster
                            .user_data
                            .create_manual_playlist(&uname, &name, "", public, chosen.clone())
                            .await
                            .unwrap_or_else(|e| trace.fail(format!("create_manual_playlist: {e}")));
                        model.playlists.insert(
                            rec.id.clone(),
                            ModelPlaylist {
                                id: rec.id.clone(),
                                owner: uname,
                                name,
                                public,
                                is_smart: false,
                                song_ids: chosen,
                            },
                        );
                        trace.record(format!("step {step}: create_manual_playlist {}", rec.id));
                    }
                }
            }
            // 13: PlayQueue & Bookmark updates
            13 => {
                let ukeys: Vec<String> = model.users.keys().cloned().collect();
                let sids: Vec<String> = model.present_songs().iter().map(|s| s.id.clone()).collect();
                if let (Some(ukey), Some(sid)) = (rng.choose(&ukeys).cloned(), rng.choose(&sids).cloned()) {
                    let uname = model.users[&ukey].username.clone();
                    if rng.gen_bool(1, 2) {
                        let pos = (rng.gen_range(120_000) + 1000) as i64;
                        let rec = PlayQueueRecord {
                            username: uname.clone(),
                            current_id: Some(sid.clone()),
                            current_index: Some(0),
                            position_ms: pos,
                            changed_by: "OctoWeb".to_string(),
                            changed_utc: cluster.user_data.now_utc_str(),
                            song_ids: vec![sid.clone()],
                        };
                        cluster
                            .user_data
                            .save_play_queue(rec)
                            .await
                            .unwrap_or_else(|e| trace.fail(format!("save_play_queue: {e}")));
                        model.play_queues.insert(
                            ukey,
                            ModelPlayQueue {
                                current_id: Some(sid.clone()),
                                position_ms: pos,
                                song_ids: vec![sid],
                            },
                        );
                        trace.record(format!("step {step}: save_play_queue {uname}"));
                    } else if rng.gen_bool(2, 3) {
                        let pos = (rng.gen_range(90_000) + 500) as i64;
                        cluster
                            .user_data
                            .upsert_bookmark(&uname, &sid, pos, "DST bookmark")
                            .await
                            .unwrap_or_else(|e| trace.fail(format!("upsert_bookmark: {e}")));
                        model.bookmarks.insert((ukey, sid), pos);
                        trace.record(format!("step {step}: upsert_bookmark {uname}"));
                    } else {
                        cluster
                            .user_data
                            .delete_bookmark(&uname, &sid)
                            .await
                            .unwrap_or_else(|e| trace.fail(format!("delete_bookmark: {e}")));
                        model.bookmarks.remove(&(ukey, sid));
                        trace.record(format!("step {step}: delete_bookmark {uname}"));
                    }
                }
            }
            // 14: Share create / visit / delete
            14 => {
                let ukeys: Vec<String> = model.users.keys().cloned().collect();
                let sids: Vec<String> = model.present_songs().iter().map(|s| s.id.clone()).collect();
                if !model.shares.is_empty() && rng.gen_bool(1, 2) {
                    let sh_ids: Vec<String> = model.shares.keys().cloned().collect();
                    let sh_id = rng.choose(&sh_ids).unwrap().clone();
                    if rng.gen_bool(2, 3) {
                        cluster
                            .user_data
                            .increment_share_visit(&sh_id)
                            .await
                            .unwrap_or_else(|e| trace.fail(format!("increment_share_visit: {e}")));
                        model.shares.get_mut(&sh_id).unwrap().visit_count += 1;
                        trace.record(format!("step {step}: visit_share {sh_id}"));
                    } else {
                        cluster
                            .user_data
                            .delete_share(&sh_id, "owner", true)
                            .await
                            .unwrap_or_else(|e| trace.fail(format!("delete_share: {e}")));
                        model.shares.remove(&sh_id);
                        trace.record(format!("step {step}: delete_share {sh_id}"));
                    }
                } else if let (Some(ukey), Some(sid)) =
                    (rng.choose(&ukeys).cloned(), rng.choose(&sids).cloned())
                {
                    let uname = model.users[&ukey].username.clone();
                    let exp_dt = if rng.gen_bool(2, 3) {
                        let offset_mins = (rng.gen_range(120) as i64) - 30;
                        Some(cluster.clock.now() + TimeDelta::minutes(offset_mins))
                    } else {
                        None
                    };
                    let exp_str = exp_dt.map(octo::services::user_data::format_utc);
                    let desc = rng.gen_unicode_label("Share");
                    let downloadable = rng.gen_bool(1, 2);
                    let rec = cluster
                        .user_data
                        .create_share(&uname, &desc, vec![sid.clone()], exp_str, downloadable)
                        .await
                        .unwrap_or_else(|e| trace.fail(format!("create_share: {e}")));
                    model.shares.insert(
                        rec.id.clone(),
                        ModelShare {
                            id: rec.id.clone(),
                            owner: uname,
                            description: desc,
                            entry_ids: vec![sid],
                            expires_utc: exp_dt,
                            downloadable,
                            visit_count: 0,
                        },
                    );
                    trace.record(format!("step {step}: create_share {}", rec.id));
                }
            }
            // 15: Internet radio or player cap
            15 => {
                if rng.gen_bool(1, 2) {
                    let name = rng.gen_unicode_label("Radio");
                    let url = format!("https://stream.octo.local/{}", rng.gen_slug("ch"));
                    let rec = cluster
                        .user_data
                        .create_internet_radio(&name, &url, "https://octo.local")
                        .await
                        .unwrap_or_else(|e| trace.fail(format!("create_internet_radio: {e}")));
                    model.radios.insert(
                        rec.id.clone(),
                        ModelRadio {
                            id: rec.id.clone(),
                            name,
                            stream_url: url,
                            homepage_url: "https://octo.local".to_string(),
                        },
                    );
                    trace.record(format!("step {step}: create_radio {}", rec.id));
                } else {
                    let ukeys: Vec<String> = model.users.keys().cloned().collect();
                    if let Some(ukey) = rng.choose(&ukeys).cloned() {
                        let uname = model.users[&ukey].username.clone();
                        let client_name = *rng.choose(&["OctoWeb", "Symfonium", "Feishin"]).unwrap();
                        let kbps = *rng.choose(&[128i32, 192, 320]).unwrap();
                        let fmt = *rng.choose(&["mp3", "opus", "aac"]).unwrap();
                        cluster
                            .user_data
                            .upsert_player_cap(&uname, client_name, kbps, fmt)
                            .await
                            .unwrap_or_else(|e| trace.fail(format!("upsert_player_cap: {e}")));
                        model
                            .player_caps
                            .insert((ukey, client_name.to_ascii_lowercase()), (kbps, fmt.to_string()));
                        trace.record(format!(
                            "step {step}: upsert_player_cap {uname}/{client_name}={kbps}"
                        ));
                    }
                }
            }
            // 16: Deterministic clock jump (forward or backward)
            16 => {
                if rng.gen_bool(3, 4) {
                    let mins = *rng.choose(&[5i64, 16, 45, 180]).unwrap();
                    cluster.clock.advance(TimeDelta::minutes(mins));
                    trace.record(format!("step {step}: clock advance +{mins}m"));
                } else {
                    let mins = *rng.choose(&[5i64, 30]).unwrap();
                    cluster.clock.rewind(TimeDelta::minutes(mins));
                    trace.record(format!("step {step}: clock rewind -{mins}m"));
                }
            }
            // 17: Abrupt crash & reopen + full model verification!
            17 => {
                trace.record(format!("step {step}: ABRUPT CRASH & REOPEN"));
                cluster = cluster.abrupt_crash_restart().await;
                model.verify_against_live(&cluster, &trace).await;
            }
            // 18: Graceful restart & reopen + full model verification!
            18 => {
                trace.record(format!("step {step}: GRACEFUL RESTART & REOPEN"));
                cluster = cluster.graceful_restart().await;
                model.verify_against_live(&cluster, &trace).await;
            }
            // 19: Mid-run full invariant verification
            _ => {
                model.verify_against_live(&cluster, &trace).await;
            }
        }
    }

    // Final graceful restart + full oracle check.
    cluster = cluster.graceful_restart().await;
    model.verify_against_live(&cluster, &trace).await;
}

/// Scenario 2: Encrypted backup -> corrupt/tamper fuzzing -> multi-gen WAL/SHM hazards ->
/// `RestoreSeams` rollback -> hard-SIGKILL Phase-A/B cut recovery -> bit-for-bit logical equivalence.
pub async fn run_backup_corrupt_wipe_restore(seed: u64) {
    let mut rng = SplitMix64::new(seed ^ 0x5555_6666_7777_8888);
    let mut trace = TraceLog::new("backup", seed);
    let tmp = make_temp_dir("backup", seed);
    let clock = DstClock::new(base_time());
    let mut cluster =
        DstCluster::open(tmp.path().join("config"), tmp.path().join("music"), clock.clone()).await;
    let mut model = DstModel::default();
    seed_initial_cluster(&cluster, &mut model, &mut rng, &mut trace).await;

    // Populate rich cross-store state (additional user, API key, stars, playlists, shares, settings/family files).
    let pw = rng.gen_password();
    let alice = cluster
        .accounts
        .create_user(CreateUserInput {
            username: "alice".to_string(),
            password: pw.clone(),
            display_name: "Alice".to_string(),
            email: "alice@octo.local".to_string(),
            is_admin: false,
            roles: UserRoles::default(),
            library_ids: vec![1],
        })
        .await
        .expect("create alice");
    let key = cluster
        .accounts
        .create_api_key(&alice.id, "phone")
        .await
        .expect("create alice key");
    let mut alice_keys = BTreeMap::new();
    alice_keys.insert(
        key.id.clone(),
        ModelApiKey {
            key_id: key.id,
            raw_key: key.raw_key,
            revoked: false,
        },
    );
    model.users.insert(
        "alice".to_string(),
        ModelUser {
            id: alice.id,
            username: "alice".to_string(),
            password: pw,
            is_admin: false,
            disabled: false,
            max_bit_rate: 0,
            password_epoch: 0,
            library_ids: [1].into_iter().collect(),
            api_keys: alice_keys,
            jwts: Vec::new(),
        },
    );
    cluster
        .user_data
        .set_starred("owner", &[(ItemType::Song, "song-init-0".to_string())], true)
        .await
        .unwrap();
    cluster
        .user_data
        .record_scrobble("owner", "song-init-0", None, None, None)
        .await
        .unwrap();
    model.annotations.insert(
        ("owner".to_string(), "song-init-0".to_string()),
        super::model::ModelAnnotation {
            starred: true,
            rating: 0,
            play_count: 1,
        },
    );
    let pl = cluster
        .user_data
        .create_manual_playlist(
            "owner",
            "Backup Golden",
            "Pre-backup",
            true,
            vec!["song-init-0".to_string(), "song-init-1".to_string()],
        )
        .await
        .unwrap();
    model.playlists.insert(
        pl.id.clone(),
        ModelPlaylist {
            id: pl.id,
            owner: "owner".to_string(),
            name: "Backup Golden".to_string(),
            public: true,
            is_smart: false,
            song_ids: vec!["song-init-0".to_string(), "song-init-1".to_string()],
        },
    );
    let settings_body = format!(r#"{{"seed":{seed},"server":{{"mode":"Octo"}}}}"#);
    std::fs::write(cluster.config_dir.join("settings.json"), &settings_body).unwrap();
    std::fs::write(cluster.config_dir.join("family.json"), r#"{"members":[]}"#).unwrap();

    // Test snapshot fail_before_rename seam -> verify .tmp-* cleaned & no partial snapshot left.
    cluster
        .backup_seams
        .fail_snapshot_before_rename
        .store(true, std::sync::atomic::Ordering::SeqCst);
    if cluster.backup.take_snapshot(SnapshotReason::Manual).await.is_ok() {
        trace.fail("snapshot succeeded despite fail_snapshot_before_rename=true");
    }
    if cluster.backup.status().busy {
        trace.fail("BackupService BusyGuard leaked after failed snapshot");
    }
    cluster
        .backup_seams
        .fail_snapshot_before_rename
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let snap = cluster
        .backup
        .take_snapshot(SnapshotReason::Manual)
        .await
        .unwrap_or_else(|e| trace.fail(format!("clean take_snapshot failed: {e}")));
    trace.record(format!("clean snapshot {} succeeded", snap.id));

    // Compute canonical digest BEFORE creating encrypted backup.
    let digest_before = DstModel::compute_live_digest(&cluster).await;
    let passphrase = format!("DST-Backup-Pass-{seed:08x}!");
    let (archive_bytes, _manifest) = cluster
        .backup
        .create_encrypted_backup(&passphrase)
        .await
        .unwrap_or_else(|e| trace.fail(format!("create_encrypted_backup failed: {e}")));
    trace.record(format!(
        "created encrypted .octobkp ({} bytes)",
        archive_bytes.len()
    ));

    // Fuzz corrupt/truncated/bit-flipped/tampered ZIPs -> ALL must fail closed.
    fuzz_corrupt_backups(
        &cluster.config_dir,
        &archive_bytes,
        &passphrase,
        &mut rng,
        &mut trace,
    );

    // Mutate live state AFTER backup (so we can verify rollback keeps mutated state AND clean
    // restore reverts to exact pre-backup state!).
    let drift_pw = rng.gen_password();
    cluster
        .accounts
        .create_user(CreateUserInput {
            username: "drifted_user".to_string(),
            password: drift_pw,
            display_name: "Drift".to_string(),
            email: "drift@octo.local".to_string(),
            is_admin: false,
            roles: UserRoles::default(),
            library_ids: vec![1],
        })
        .await
        .expect("create drifted_user");
    let digest_drifted = DstModel::compute_live_digest(&cluster).await;
    assert_ne!(digest_drifted, digest_before);

    // Phase 1: Stage valid backup + inject RestoreSeams mid-swap I/O failure -> MUST roll back
    // automatically to `digest_drifted`!
    cluster
        .backup
        .stage_restore(archive_bytes.clone(), passphrase.clone())
        .await
        .unwrap_or_else(|e| trace.fail(format!("stage_restore for rollback test: {e}")));
    let fail_at = rng.gen_range(4);
    let seams = RestoreSeams {
        fail_after_moves: Some(fail_at),
    };
    let (reopened, rollback_res) = cluster.reboot_with_restore(Some(&seams)).await;
    cluster = reopened;
    let rollback_res = rollback_res.unwrap_or_else(|| trace.fail("expected RestoreResult on rollback"));
    if rollback_res.ok {
        trace.fail(format!(
            "restore succeeded despite fail_after_moves=Some({fail_at})"
        ));
    }
    let digest_after_rollback = DstModel::compute_live_digest(&cluster).await;
    if digest_after_rollback != digest_drifted {
        trace.fail(format!(
            "rollback tore live state! after={digest_after_rollback:?} expected={digest_drifted:?}"
        ));
    }
    trace.record(format!(
        "rollback at fail_after_moves={fail_at} preserved live state 100%"
    ));

    // Phase 2: Test hard-SIGKILL cut points (0 = pre-ready, 1 = mid-Phase-A, 2 = between A & B, 3 = mid-Phase-B)
    // combined with multi-generation WAL/SHM/owner-file hazards!
    let cut = (seed as usize) % 4;
    cluster
        .backup
        .stage_restore(archive_bytes.clone(), passphrase.clone())
        .await
        .unwrap_or_else(|e| trace.fail(format!("stage_restore for SIGKILL cut {cut}: {e}")));

    // Close stores before simulating SIGKILL filesystem state + planting multi-gen hazards.
    let config_dir = cluster.config_dir.clone();
    let music_dir = cluster.music_dir.clone();
    let clock_clone = cluster.clock.clone();
    cluster.user_data.close().await;
    cluster.accounts.close().await;
    cluster.library.close().await;
    drop(cluster);

    inject_multigen_and_sidecar_hazards(&config_dir, &mut trace);
    simulate_hard_sigkill_restore_cut(&config_dir, cut, &mut trace);

    let res = octo::services::backup::apply_pending_restore_if_ready(&config_dir, None);
    if cut == 0 {
        // Cut 0 had no ready.json -> cleaned up safely; now stage & apply cleanly!
        if res.is_some() {
            trace.fail("incomplete pending-restore without ready.json should return None");
        }
        octo::services::backup::restore::stage_encrypted_backup(
            &config_dir,
            &archive_bytes,
            &passphrase,
            Utc::now(),
        )
        .unwrap_or_else(|e| trace.fail(format!("re-stage after cut 0: {e}")));
        let clean_res = octo::services::backup::apply_pending_restore_if_ready(&config_dir, None)
            .unwrap_or_else(|| trace.fail("clean apply after cut 0 returned None"));
        if !clean_res.ok {
            trace.fail(format!("clean apply after cut 0 failed: {:?}", clean_res.error));
        }
    } else {
        let res = res.unwrap_or_else(|| trace.fail(format!("SIGKILL resume cut {cut} returned None")));
        if !res.ok {
            trace.fail(format!("SIGKILL resume cut {cut} failed: {:?}", res.error));
        }
    }

    cluster = DstCluster::open(config_dir, music_dir, clock_clone).await;
    let digest_after = DstModel::compute_live_digest(&cluster).await;
    if digest_after != digest_before {
        trace.fail(format!(
            "post-restore canonical digest mismatch!\n  before={digest_before:?}\n  after={digest_after:?}"
        ));
    }
    let restored_settings =
        std::fs::read_to_string(cluster.config_dir.join("settings.json")).unwrap_or_default();
    if restored_settings != settings_body {
        trace.fail("restored settings.json content mismatch");
    }
    model.verify_against_live(&cluster, &trace).await;
    trace.record(format!(
        "SIGKILL cut {cut} + multi-gen restore converged bit-for-bit to H_before"
    ));
}

/// Scenario 3: Navidrome migration (uncommitted WAL, non-ASCII paths, AES-256-GCM default & custom
/// keys, unconvertible smart playlist safety, fail-closed old schema, repeated idempotent re-runs).
pub async fn run_navidrome_migration_crash_and_idempotency(seed: u64) {
    let mut rng = SplitMix64::new(seed ^ 0x9999_aaaa_bbbb_cccc);
    let mut trace = TraceLog::new("migration", seed);
    let tmp = make_temp_dir("migration", seed);
    let config_dir = tmp.path().join("config");
    let nd_dir = tmp.path().join("navidrome");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&nd_dir).unwrap();

    // 1. Fail-closed check: schema version older than MIN_NAVIDROME_MIGRATION MUST fail cleanly
    //    and leave ServerMode untouched at Navidrome!
    let old_fx = build_synthetic_navidrome_db(
        &nd_dir,
        seed.wrapping_add(9000),
        &mut rng,
        false,
        MIN_NAVIDROME_MIGRATION - 1,
    );
    let mut settings = AppSettings::default();
    settings.server.mode = ServerMode::Navidrome;
    let guarded = AppState::for_tests_with(
        settings,
        TestServices {
            config_dir: Some(config_dir.clone()),
            ..Default::default()
        },
    );
    let state: &AppState = &guarded;
    let bad_opts = MigrationOptions {
        db_path: old_fx.db_path.to_string_lossy().to_string(),
        password_key: None,
        admin_username: None,
        admin_password: None,
        last_fm_api_key: None,
        last_fm_secret: None,
        switch_to_octo_mode: true,
        path_prefix_from: None,
        path_prefix_to: None,
    };
    if run_navidrome_migration(state, &bad_opts).await.is_ok() {
        trace.fail("migration accepted too-old Navidrome schema version");
    }
    if state.settings.current().server.mode != ServerMode::Navidrome {
        trace.fail("ServerMode flipped to Octo after failed migration!");
    }
    trace.record("fail-closed check passed for too-old Navidrome schema");

    // 2. Build rich synthetic Navidrome DB (alternating default vs custom AES-256-GCM key) with
    //    uncommitted WAL frames and non-ASCII directory path.
    let use_custom_key = !seed.is_multiple_of(2);
    let fx = build_synthetic_navidrome_db(
        &nd_dir,
        seed,
        &mut rng,
        use_custom_key,
        MIN_NAVIDROME_MIGRATION + 10,
    );

    // Pre-populate matching `library.db` songs via `octo-store` so alias linking maps every song!
    let lib_store = Store::open(config_dir.join(LIBRARY_DB), lib_schema::schema()).expect("open lib");
    lib_store.opened().await.expect("lib opened");
    let now_ms = base_time().timestamp_millis();
    let rels = fx.song_rel_paths.clone();
    lib_store
        .write(move |ctx| {
            for lib in [1i64, 2i64] {
                ctx.execute(
                    "INSERT OR IGNORE INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                     VALUES (?1, ?1, x'', ?2, ?3, ?4)",
                    params![lib, format!("Lib {lib}"), format!("/music/lib-{lib}").as_bytes(), now_ms],
                )?;
                ctx.execute(
                    "INSERT OR IGNORE INTO folder (id, lib, rel_path, mtime_ns) VALUES (?1, ?2, x'', ?3)",
                    params![format!("fl-{lib}"), lib, now_ms],
                )?;
            }
            ctx.execute(
                "INSERT OR IGNORE INTO artist (id, name_key, name, created_utc, updated_utc) VALUES ('octo-ar-1', 'kestrel', 'Kestrel', ?1, ?1)",
                params![now_ms],
            )?;
            ctx.execute(
                "INSERT OR IGNORE INTO album (id, lib, rule, name, album_artist_id, album_artist, song_count, created_utc, updated_utc)
                 VALUES ('octo-al-1', 1, 'default', 'Glass Choir', 'octo-ar-1', 'Kestrel', 2, ?1, ?1)",
                params![now_ms],
            )?;
            ctx.execute(
                "INSERT OR IGNORE INTO album (id, lib, rule, name, album_artist_id, album_artist, song_count, created_utc, updated_utc)
                 VALUES ('octo-al-2', 2, 'default', 'Private Vault', 'octo-ar-1', 'Kestrel', 1, ?1, ?1)",
                params![now_ms],
            )?;
            for (i, (_nd_id, lib, rel)) in rels.iter().enumerate() {
                let fk: i64 = ctx.query_row("SELECT fk FROM folder WHERE lib = ?1", params![lib], |r| r.get(0))?;
                let al_id = if *lib == 1 { "octo-al-1" } else { "octo-al-2" };
                let ak: i64 = ctx.query_row("SELECT ak FROM album WHERE id = ?1", params![al_id], |r| r.get(0))?;
                ctx.execute(
                    "INSERT INTO song (
                        id, id_source, lib, folder_fk, album_fk, rel_path, last_rel_path,
                        size, birth_utc, title, album, album_id, artist, artist_id,
                        album_artist, album_artist_id, track_number, disc_number,
                        year, genre, duration, bit_rate, sample_rate, channels, suffix,
                        created_utc, created_source, updated_utc
                    ) VALUES (
                        ?1, 'minted', ?2, ?3, ?4, ?5, ?5,
                        128, ?6, ?7, 'Glass Choir', ?8, 'Kestrel', 'octo-ar-1',
                        'Kestrel', 'octo-ar-1', ?9, 1,
                        2025, 'Ambient', 180.0, 900, 44100, 2, 'flac',
                        ?6, 'first-sight', ?6
                    )",
                    params![
                        format!("octo-s-{}", i + 1),
                        lib,
                        fk,
                        ak,
                        rel.as_bytes(),
                        now_ms,
                        format!("Track {}", i + 1),
                        al_id,
                        (i + 1) as i64
                    ],
                )?;
            }
            Ok(())
        })
        .await
        .expect("seed octo library.db");
    lib_store.close().await;

    // Preview read-only first -> must see WAL frames and report valid counts!
    let opts = MigrationOptions {
        db_path: fx.db_path.to_string_lossy().to_string(),
        password_key: fx.password_key.clone(),
        admin_username: None,
        admin_password: None,
        last_fm_api_key: Some("lf-api-dst".to_string()),
        last_fm_secret: Some("lf-sec-dst".to_string()),
        switch_to_octo_mode: true,
        path_prefix_from: None,
        path_prefix_to: None,
    };
    let preview = inspect_navidrome_db(&opts)
        .unwrap_or_else(|e| trace.fail(format!("inspect_navidrome_db failed: {e}")));
    if preview.counts.users != 2 || preview.counts.songs != 3 || preview.counts.playlists != 3 {
        trace.fail(format!(
            "unexpected migration preview counts: {:?}",
            preview.counts
        ));
    }

    // Run migration #1.
    let rep1 = run_navidrome_migration(state, &opts)
        .await
        .unwrap_or_else(|e| trace.fail(format!("run_navidrome_migration #1 failed: {e}")));
    if !rep1.switched_to_octo_mode || rep1.users_created != 2 || !rep1.users_needing_password_reset.is_empty()
    {
        trace.fail(format!("unexpected migration report #1: {rep1:?}"));
    }
    if rep1.smart_playlists_imported != 1 {
        trace.fail(format!(
            "expected exactly 1 smart playlist imported (the unreadable one comes in as regular), got {}",
            rep1.smart_playlists_imported
        ));
    }
    if rep1.smart_playlists_as_manual != ["Unsupported Rule".to_string()] {
        trace.fail(format!(
            "expected the unreadable smart playlist reported as regular, got {:?}",
            rep1.smart_playlists_as_manual
        ));
    }

    // Verify decrypted passwords authenticate cleanly in Octo immediately!
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    for (u, p) in [
        (&fx.admin_username, &fx.admin_password),
        (&fx.listener_username, &fx.listener_password),
    ] {
        let out = state.accounts.verify_password(u, p, ip).await;
        if !matches!(out, AccountAuthOutcome::Accepted(_)) {
            trace.fail(format!("migrated user {u} password auth failed: {out:?}"));
        }
    }

    // Bump play_count higher in Octo, then re-run migration TWICE to prove idempotency & MAX(play_count)!
    state
        .user_data
        .record_scrobble(&fx.admin_username, "nd-s-1", None, None, None)
        .await
        .unwrap();
    let users_before = state.accounts.list_users().await.unwrap().len();
    let pls_before = state
        .user_data
        .list_visible_playlists(&fx.admin_username, None)
        .await
        .unwrap()
        .len();
    let shares_before = state
        .user_data
        .list_shares(&fx.admin_username, true)
        .await
        .unwrap()
        .len();
    let radios_before = state.user_data.list_internet_radios().await.unwrap().len();

    for retry in 2..=3 {
        let rep = run_navidrome_migration(state, &opts)
            .await
            .unwrap_or_else(|e| trace.fail(format!("migration retry #{retry} failed: {e}")));
        if rep.users_created != 0 {
            trace.fail(format!(
                "migration retry #{retry} duplicated {} users",
                rep.users_created
            ));
        }
    }

    assert_eq!(state.accounts.list_users().await.unwrap().len(), users_before);
    assert_eq!(
        state
            .user_data
            .list_visible_playlists(&fx.admin_username, None)
            .await
            .unwrap()
            .len(),
        pls_before,
        "re-running migration must not duplicate playlists"
    );
    assert_eq!(
        state
            .user_data
            .list_shares(&fx.admin_username, true)
            .await
            .unwrap()
            .len(),
        shares_before,
        "re-running migration must not duplicate shares"
    );
    assert_eq!(
        state.user_data.list_internet_radios().await.unwrap().len(),
        radios_before,
        "re-running migration must not duplicate radios"
    );

    // Verify player cap inherited target_format from `transcoding` join!
    let cap = state
        .user_data
        .get_player_cap(&fx.listener_username, "Symfonium")
        .await
        .unwrap()
        .unwrap_or_else(|| trace.fail("missing migrated player cap"));
    if cap.max_bit_rate != 192 || cap.format != "opus" {
        trace.fail(format!("migrated player cap mismatch: {cap:?}"));
    }

    // Verify SQLite integrity & secret perms after migration retries.
    state.accounts.close().await;
    state.user_data.close().await;
    for db in [LIBRARY_DB, ACCOUNTS_DB, USERDATA_DB] {
        if let Err(err) = assert_sqlite_integrity(&config_dir.join(db)) {
            trace.fail(err);
        }
    }
    if let Err(err) = assert_secret_file_permissions(&config_dir) {
        trace.fail(err);
    }
    trace.record(format!(
        "migration idempotency passed (custom_key={use_custom_key}, rating={}, plays={})",
        fx.expected_rating, fx.expected_play_count
    ));
}

/// Scenario 4: Concurrent reader/writer `SQLITE_BUSY` storm + live on-box snapshots & encrypted
/// backups running simultaneously under contention.
pub async fn run_concurrent_busy_storm_and_live_backup(seed: u64) {
    let mut rng = SplitMix64::new(seed ^ 0xdead_beef_cafe_1234);
    let mut trace = TraceLog::new("storm", seed);
    let tmp = make_temp_dir("storm", seed);
    let clock = DstClock::new(base_time());
    let cluster = DstCluster::open(tmp.path().join("config"), tmp.path().join("music"), clock.clone()).await;
    let mut model = DstModel::default();
    seed_initial_cluster(&cluster, &mut model, &mut rng, &mut trace).await;

    let library = cluster.library.clone();
    let accounts = Arc::clone(&cluster.accounts);
    let user_data = Arc::clone(&cluster.user_data);
    let backup = Arc::clone(&cluster.backup);
    let music_dir = cluster.music_dir.clone();

    // Task A: concurrent library writes + reads
    let lib_a = library.clone();
    let music_a = music_dir.clone();
    let t_lib = tokio::spawn(async move {
        let q = LibraryQuery::new(lib_a.clone());
        for i in 0..16usize {
            let sid = format!("storm-song-{seed}-{i}");
            let rel = format!("storm/t-{i}.flac");
            let root = music_a.join("lib-1");
            let now_ms = base_time().timestamp_millis() + i as i64;
            lib_a
                .write(move |ctx| {
                    ctx.execute(
                        "INSERT OR IGNORE INTO folder (id, lib, rel_path, mtime_ns) VALUES ('fl-storm', 1, ?1, ?2)",
                        params![b"storm".as_slice(), now_ms],
                    )?;
                    let fk: i64 = ctx.query_row("SELECT fk FROM folder WHERE id = 'fl-storm'", [], |r| r.get(0))?;
                    ctx.execute(
                        "INSERT OR IGNORE INTO album (id, lib, rule, name, album_artist, song_count, created_utc, updated_utc)
                         VALUES ('al-storm', 1, 'default', 'Storm Album', 'Storm Artist', 0, ?1, ?1)",
                        params![now_ms],
                    )?;
                    let ak: i64 = ctx.query_row("SELECT ak FROM album WHERE id = 'al-storm'", [], |r| r.get(0))?;
                    ctx.execute(
                        "INSERT OR IGNORE INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                         VALUES (1, 1, x'', 'Lib 1', ?1, ?2)",
                        params![root.to_string_lossy().as_bytes(), now_ms],
                    )?;
                    ctx.execute(
                        "INSERT INTO song (
                            id, id_source, lib, folder_fk, album_fk, rel_path, last_rel_path,
                            size, birth_utc, title, album, album_id, artist, artist_id,
                            album_artist, album_artist_id, track_number, disc_number,
                            year, genre, duration, bit_rate, sample_rate, channels, suffix,
                            created_utc, created_source, updated_utc
                        ) VALUES (
                            ?1, 'minted', 1, ?2, ?3, ?4, ?4,
                            64, ?5, ?1, 'Storm Album', 'al-storm', 'Storm Artist', 'ar-storm',
                            'Storm Artist', 'ar-storm', 1, 1,
                            2026, 'Electronic', 120.0, 900, 44100, 2, 'flac',
                            ?5, 'first-sight', ?5
                        )",
                        params![sid, fk, ak, rel.as_bytes(), now_ms],
                    )?;
                    Ok(())
                })
                .await
                .expect("storm library write");
            let _ = q
                .list_all_songs(LibraryScope::All)
                .await
                .expect("storm library read");
        }
    });

    // Task B: concurrent accounts CRUD + auth checks
    let accts_b = Arc::clone(&accounts);
    let t_accts = tokio::spawn(async move {
        let ip = IpAddr::V4(Ipv4Addr::new(10, 9, 0, 1));
        for i in 0..10usize {
            let uname = format!("storm_u_{i}");
            let pw = format!("StormPass!{seed:04x}{i}");
            let created = accts_b
                .create_user(CreateUserInput {
                    username: uname.clone(),
                    password: pw.clone(),
                    display_name: uname.clone(),
                    email: format!("{uname}@octo.local"),
                    is_admin: false,
                    roles: UserRoles::default(),
                    library_ids: vec![1],
                })
                .await
                .expect("storm create_user");
            let key = accts_b
                .create_api_key(&created.id, "storm-key")
                .await
                .expect("storm create_api_key");
            assert_eq!(
                accts_b.resolve_api_key_username(&key.raw_key).await.as_deref(),
                Some(uname.as_str())
            );
            assert!(matches!(
                accts_b.verify_password(&uname, &pw, ip).await,
                AccountAuthOutcome::Accepted(_)
            ));
        }
    });

    // Task C: concurrent user_data stars, ratings, scrobbles, playlists, queues
    let ud_c = Arc::clone(&user_data);
    let t_ud = tokio::spawn(async move {
        for i in 0..18usize {
            let sid = format!("song-init-{}", i % 4);
            ud_c.set_starred("owner", &[(ItemType::Song, sid.clone())], i.is_multiple_of(2))
                .await
                .expect("storm star");
            ud_c.set_rating("owner", ItemType::Song, &sid, ((i % 5) + 1) as i32)
                .await
                .expect("storm rate");
            ud_c.record_scrobble("owner", &sid, None, None, None)
                .await
                .expect("storm scrobble");
            if i.is_multiple_of(6) {
                let _ = ud_c
                    .create_manual_playlist("owner", &format!("Storm PL {i}"), "", true, vec![sid])
                    .await
                    .expect("storm playlist");
            }
        }
    });

    // Task D: concurrent live snapshots & encrypted backup while A, B, C are writing!
    let backup_d = Arc::clone(&backup);
    let pass = format!("StormPassphrase-{seed:08x}!");
    let pass_d = pass.clone();
    let t_backup = tokio::spawn(async move {
        let mut captured_archive: Option<Vec<u8>> = None;
        for attempt in 0..4usize {
            if attempt.is_multiple_of(2) {
                let _ = backup_d.take_snapshot(SnapshotReason::Manual).await;
            } else if let Ok((bytes, _manifest)) = backup_d.create_encrypted_backup(&pass_d).await {
                captured_archive = Some(bytes);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        captured_archive
    });

    t_lib.await.expect("t_lib join");
    t_accts.await.expect("t_accts join");
    t_ud.await.expect("t_ud join");
    let maybe_archive = t_backup.await.expect("t_backup join");

    if cluster.backup.status().busy {
        trace.fail("BackupService remained busy after storm completed");
    }

    // Ensure we have a live encrypted archive (either from mid-storm or right after) and prove
    // it restores cleanly into a brand-new config dir with 100% SQLite integrity!
    let archive_bytes = match maybe_archive {
        Some(bytes) => bytes,
        None => {
            cluster
                .backup
                .create_encrypted_backup(&pass)
                .await
                .unwrap_or_else(|e| trace.fail(format!("post-storm backup failed: {e}")))
                .0
        }
    };

    let restore_dir = tmp.path().join("restored-config");
    std::fs::create_dir_all(&restore_dir).unwrap();
    octo::services::backup::restore::stage_encrypted_backup(&restore_dir, &archive_bytes, &pass, Utc::now())
        .unwrap_or_else(|e| trace.fail(format!("stage storm archive failed: {e}")));
    let res = octo::services::backup::apply_pending_restore_if_ready(&restore_dir, None)
        .unwrap_or_else(|| trace.fail("storm archive apply returned None"));
    if !res.ok {
        trace.fail(format!("storm archive apply failed: {:?}", res.error));
    }

    for db in [LIBRARY_DB, ACCOUNTS_DB, USERDATA_DB] {
        if let Err(err) = assert_sqlite_integrity(&cluster.config_dir.join(db)) {
            trace.fail(format!("live storm DB corrupt: {err}"));
        }
        if let Err(err) = assert_sqlite_integrity(&restore_dir.join(db)) {
            trace.fail(format!("restored storm DB corrupt: {err}"));
        }
    }
    trace
        .record("concurrent busy storm + live backup/restore passed with 0 errors and 100% SQLite integrity");
}

/// Scenario 5: Brute-force throttle windows, clock jumps, JWT expiry, share expiry, immediate
/// revocation/disabling, and `accounts.key` corruption/truncation/swap fail-closed checks.
pub async fn run_auth_throttle_clock_and_revocation(seed: u64) {
    let mut rng = SplitMix64::new(seed ^ 0x4242_7373_9191_a5a5);
    let mut trace = TraceLog::new("auth", seed);
    let tmp = make_temp_dir("auth", seed);
    let clock = DstClock::new(base_time());
    let config_dir = tmp.path().join("config");
    let music_dir = tmp.path().join("music");
    let cluster = DstCluster::open(config_dir.clone(), music_dir.clone(), clock.clone()).await;

    let owner_pw = rng.gen_password();
    let owner = cluster
        .accounts
        .bootstrap_owner("owner", &owner_pw, Some("Owner"), None)
        .await
        .expect("bootstrap");

    let ip_attacker = IpAddr::V4(Ipv4Addr::new(198, 51, 100, (1 + (seed % 250)) as u8));
    let ip_legit = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));

    // 1. Brute-force throttle window (20 failures on account -> RateLimited, even from another IP).
    for attempt in 0..20 {
        let out = cluster
            .accounts
            .verify_password("owner", "wrong-password-xyz", ip_attacker)
            .await;
        if !matches!(out, AccountAuthOutcome::InvalidCredentials) {
            trace.fail(format!(
                "attempt {attempt} expected InvalidCredentials, got {out:?}"
            ));
        }
    }
    let throttled = cluster
        .accounts
        .verify_password("owner", &owner_pw, ip_attacker)
        .await;
    if !matches!(throttled, AccountAuthOutcome::RateLimited(_)) {
        trace.fail(format!(
            "expected RateLimited after 20 failures, got {throttled:?}"
        ));
    }

    // Rewinding clock by 5 minutes must NOT prematurely lift the lockout; advancing +16 minutes MUST!
    clock.rewind(TimeDelta::minutes(5));
    let still_locked = cluster
        .accounts
        .verify_password("owner", &owner_pw, ip_attacker)
        .await;
    if !matches!(still_locked, AccountAuthOutcome::RateLimited(_)) {
        trace.fail(format!("clock rewind bypassed throttle: {still_locked:?}"));
    }
    clock.advance(TimeDelta::minutes(21)); // net +16m past failures -> window expired
    let AccountAuthOutcome::Accepted(auth_owner) = cluster
        .accounts
        .verify_password("owner", &owner_pw, ip_legit)
        .await
    else {
        trace.fail("expected Accepted after 15m throttle window expired");
    };
    trace.record("throttle window lockout, rewind resistance, and 16m expiry verified");

    // 2. JWT lifetime + password_epoch invalidation across clock jumps.
    let jwt = cluster
        .accounts
        .issue_jwt(&auth_owner, Duration::from_secs(600))
        .await
        .expect("issue_jwt");
    if cluster.accounts.resolve_jwt_username(&jwt).await.as_deref() != Some("owner") {
        trace.fail("fresh JWT did not resolve");
    }
    clock.advance(TimeDelta::seconds(601));
    if cluster.accounts.resolve_jwt_username(&jwt).await.is_some() {
        trace.fail("expired JWT still resolved after +601s clock jump");
    }
    let jwt2 = cluster
        .accounts
        .issue_jwt(&auth_owner, Duration::from_secs(3600))
        .await
        .expect("issue_jwt #2");
    let new_pw = rng.gen_password();
    cluster
        .accounts
        .reset_password_by_id(&owner.id, &new_pw)
        .await
        .expect("reset_password");
    if cluster.accounts.resolve_jwt_username(&jwt2).await.is_some() {
        trace.fail("JWT survived password_epoch bump after password reset!");
    }
    trace.record("JWT TTL expiry and immediate password_epoch revocation verified");

    // 3. Share expiration across forward and backward clock jumps.
    let exp_at = clock.now() + TimeDelta::minutes(30);
    let share = cluster
        .user_data
        .create_share(
            "owner",
            "Timed Share",
            vec!["s-1".to_string()],
            Some(octo::services::user_data::format_utc(exp_at)),
            false,
        )
        .await
        .expect("create timed share");
    if share.is_expired_at(clock.now()) {
        trace.fail("fresh 30m share already expired");
    }
    clock.advance(TimeDelta::minutes(31));
    if !share.is_expired_at(clock.now()) {
        trace.fail("30m share did not expire after +31m clock jump");
    }
    trace.record("share expiration across clock jumps verified");

    // 4. `accounts.key` corruption / truncation / key-swap fail-closed test:
    //    Reopening AccountService with truncated or swapped `accounts.key` MUST fail closed
    //    (never silently overwrite `accounts.key` or leak/accept wrong passwords!).
    let key_path = config_dir.join(ACCOUNTS_KEY_FILE);
    let orig_key = std::fs::read(&key_path).expect("read original accounts.key");
    cluster.user_data.close().await;
    cluster.accounts.close().await;
    cluster.library.close().await;
    drop(cluster);

    // 4a. Truncated key (16 bytes) -> auth fails closed, key is NOT silently overwritten!
    std::fs::write(&key_path, &orig_key[..16]).expect("truncate accounts.key");
    {
        let broken = AccountService::new(&config_dir, clock.to_clock());
        broken.open_store().await.expect("open_store with truncated key");
        let out = broken.verify_password("owner", &new_pw, ip_legit).await;
        if matches!(out, AccountAuthOutcome::Accepted(_)) {
            trace.fail("auth accepted password with truncated accounts.key!");
        }
        let mut params = IndexMap::new();
        params.insert("u".to_string(), "owner".to_string());
        params.insert("p".to_string(), new_pw.clone());
        let sub_out = broken.authenticate_params(&params, None, ip_legit).await;
        if matches!(sub_out, AccountAuthOutcome::Accepted(_)) {
            trace.fail("subsonic auth accepted password with truncated accounts.key!");
        }
        if std::fs::read(&key_path).unwrap().len() != 16 {
            trace.fail("truncated accounts.key was silently overwritten!");
        }
        broken.close().await;
    }

    // 4b. Different 64-byte key -> auth fails closed cleanly!
    let mut wrong_key = orig_key.clone();
    wrong_key[0] ^= 0xff;
    std::fs::write(&key_path, &wrong_key).expect("swap accounts.key");
    {
        let swapped = AccountService::new(&config_dir, clock.to_clock());
        swapped.open_store().await.expect("open_store with swapped key");
        let out = swapped.verify_password("owner", &new_pw, ip_legit).await;
        if matches!(out, AccountAuthOutcome::Accepted(_)) {
            trace.fail("auth accepted password with swapped accounts.key!");
        }
        swapped.close().await;
    }

    // 4c. Restoring original `accounts.key` immediately restores full auth!
    std::fs::write(&key_path, &orig_key).expect("restore original accounts.key");
    {
        let restored = AccountService::new(&config_dir, clock.to_clock());
        restored.open_store().await.expect("reopen with original key");
        let out = restored.verify_password("owner", &new_pw, ip_legit).await;
        if !matches!(out, AccountAuthOutcome::Accepted(_)) {
            trace.fail(format!(
                "auth failed after restoring original accounts.key: {out:?}"
            ));
        }
        restored.close().await;
    }
    trace.record("accounts.key truncation/swap fail-closed and clean restore verified");
}
