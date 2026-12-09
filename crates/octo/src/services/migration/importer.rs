//! Atomic, idempotent importer that transfers a read-only [`NavidromeSnapshot`] into Octo's
//! own `accounts.db`, `library.db`, and `userdata.db` stores.

use std::collections::HashMap;
use std::path::Path;

use octo_core::common::Clock;
use octo_core::json::dom::Node;
use octo_core::settings::JsonObject;
use rusqlite::params;
use serde::Serialize;
use tracing::{info, warn};

use super::reader::{
    MigrationError, MigrationOptions, NavidromeSnapshot, NdRulesContext, convert_navidrome_smart_rules,
    nd_capped_line, nd_playlist_refs, read_navidrome_snapshot,
};
use crate::app::AppState;
use crate::services::accounts::{CreateUserInput, UpdateUserInput, UserRoles};
use crate::services::backup::snapshot::SnapshotReason;
use crate::services::user_data::{ItemType, PlayQueueRecord};

/// Detailed result returned after running `import_navidrome_db`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationReport {
    pub db_path: String,
    pub schema_version: i64,
    pub pre_snapshot_taken: bool,
    pub libraries_imported: usize,
    pub users_created: usize,
    pub users_updated: usize,
    pub aliases_recorded: usize,
    pub annotations_imported: usize,
    pub playlists_imported: usize,
    pub smart_playlists_imported: usize,
    /// Smart playlists whose rules Octo can't read, imported as regular playlists of the songs
    /// Navidrome had in them.
    pub smart_playlists_as_manual: Vec<String>,
    /// Smart playlists Navidrome held more songs in than a smart playlist plays: one line each,
    /// naming the playlist, the 2,000 it plays and the songs Navidrome had.
    pub smart_playlists_capped: Vec<String>,
    pub play_queues_imported: usize,
    pub bookmarks_imported: usize,
    pub shares_imported: usize,
    pub internet_radios_imported: usize,
    pub player_caps_imported: usize,
    pub last_fm_sessions_imported: usize,
    pub listen_brainz_tokens_imported: usize,
    pub users_needing_password_reset: Vec<String>,
    pub last_fm_users_to_relink: Vec<String>,
    pub switched_to_octo_mode: bool,
    pub rollback_notes: Vec<String>,
}

fn generate_fallback_password() -> String {
    format!("octo-reset-{}", uuid::Uuid::new_v4().simple())
}

/// Runs a complete, idempotent migration from `opts.db_path` into Octo's own stores.
pub async fn run_navidrome_migration(
    state: &AppState,
    opts: &MigrationOptions,
) -> Result<MigrationReport, MigrationError> {
    let db_path = opts.db_path.trim();
    if db_path.is_empty() {
        return Err(MigrationError::InvalidInput(
            "Enter the path to your navidrome.db file.".to_string(),
        ));
    }

    // Read Navidrome strictly read-only on a blocking thread.
    let path_owned = Path::new(db_path).to_path_buf();
    let key_owned = opts.password_key.clone();
    let mut snap: NavidromeSnapshot =
        tokio::task::spawn_blocking(move || read_navidrome_snapshot(&path_owned, key_owned.as_deref()))
            .await
            .map_err(|e| MigrationError::Failed(format!("Migration reader task failed: {e}")))??;

    // Open Octo's own stores eagerly before writing.
    state
        .accounts
        .open_store()
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not open accounts.db: {e}")))?;
    state
        .user_data
        .open_store()
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not open userdata.db: {e}")))?;

    // Take an automatic safety snapshot before mutating Octo's stores.
    let pre_snapshot_taken = match state.backup.take_snapshot(SnapshotReason::PostMigration).await {
        Ok(info) => {
            info!("MIGRATION took pre-migration backup snapshot {}", info.id);
            true
        }
        Err(e) => {
            warn!("MIGRATION could not take pre-migration snapshot (continuing): {e}");
            false
        }
    };

    let now_ms = Clock::system().now().timestamp_millis();
    let now_utc = state.user_data.now_utc_str();

    // 1. Libraries + ID aliases in library.db (if open)
    let mut libraries_imported = 0usize;
    let mut aliases_recorded = 0usize;
    if let Some(lib_store) = state.own_library.live_store() {
        let nd_libs = std::mem::take(&mut snap.libraries);
        let nd_songs = std::mem::take(&mut snap.songs);
        let nd_albums = std::mem::take(&mut snap.albums);
        let nd_artists = std::mem::take(&mut snap.artists);

        let (libs_count, alias_count) = lib_store
            .write(move |tx| {
                let mut lib_added = 0usize;
                for lib in &nd_libs {
                    let changes = tx.execute(
                        "INSERT OR IGNORE INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                         VALUES (?1, ?2, x'', ?3, ?4, ?5)",
                        params![
                            lib.id.max(1),
                            lib.id.max(1),
                            lib.name,
                            lib.path.as_bytes(),
                            now_ms,
                        ],
                    )?;
                    if changes > 0 {
                        lib_added += 1;
                    }
                }

                // Map existing Octo song/album/artist rows to Navidrome IDs via aliases when IDs differ.
                let mut aliases = 0usize;
                for song in &nd_songs {
                    if song.id.is_empty() || song.path.is_empty() {
                        continue;
                    }
                    let rel = song.path.replace('\\', "/");
                    let rel_trimmed = rel.trim_start_matches('/');
                    let target_lib = song.library_id.max(1);
                    let found_sk: Option<(i64, String)> = tx
                        .query_row(
                            "SELECT sk, id FROM song WHERE lib = ?1 AND (rel_path = ?2 OR last_rel_path = ?2) LIMIT 1",
                            params![target_lib, rel_trimmed.as_bytes()],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .ok();
                    if let Some((sk, octo_id)) = found_sk
                        && octo_id != song.id
                    {
                        let changed = tx.execute(
                            "INSERT OR IGNORE INTO song_alias (id, sk) VALUES (?1, ?2)",
                            params![song.id, sk],
                        )?;
                        aliases += changed;
                    }
                }

                for album in &nd_albums {
                    if album.id.is_empty() || album.name.is_empty() {
                        continue;
                    }
                    let found_ak: Option<(i64, String)> = tx
                        .query_row(
                            "SELECT ak, id FROM album WHERE LOWER(name) = LOWER(?1) AND LOWER(album_artist) = LOWER(?2) LIMIT 1",
                            params![album.name, album.album_artist],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .ok();
                    if let Some((ak, octo_id)) = found_ak
                        && octo_id != album.id
                    {
                        let changed = tx.execute(
                            "INSERT OR IGNORE INTO album_alias (id, ak) VALUES (?1, ?2)",
                            params![album.id, ak],
                        )?;
                        aliases += changed;
                    }
                }

                for artist in &nd_artists {
                    if artist.id.is_empty() || artist.name.is_empty() {
                        continue;
                    }
                    let found_rk: Option<(i64, String)> = tx
                        .query_row(
                            "SELECT rk, id FROM artist WHERE LOWER(name) = LOWER(?1) LIMIT 1",
                            params![artist.name],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .ok();
                    if let Some((rk, octo_id)) = found_rk
                        && octo_id != artist.id
                    {
                        let changed = tx.execute(
                            "INSERT OR IGNORE INTO artist_alias (id, rk) VALUES (?1, ?2)",
                            params![artist.id, rk],
                        )?;
                        aliases += changed;
                    }
                }

                Ok((lib_added, aliases))
            })
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not update library.db: {e}")))?;

        libraries_imported = libs_count;
        aliases_recorded = alias_count;
    }

    // 2. Users & library grants in accounts.db (idempotent by username)
    let mut grants_by_user_id: HashMap<String, Vec<i64>> = HashMap::new();
    for (uid, lib_id) in &snap.user_libraries {
        grants_by_user_id.entry(uid.clone()).or_default().push(*lib_id);
    }

    let mut users_created = 0usize;
    let mut users_updated = 0usize;
    let mut users_needing_password_reset = Vec::new();
    for u in &snap.users {
        let grants = grants_by_user_id
            .get(&u.id)
            .cloned()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec![1]);

        let decrypted_valid = u
            .decrypted_password
            .as_deref()
            .filter(|p| p.chars().count() >= 8)
            .map(str::to_string);
        let password_to_use = match &decrypted_valid {
            Some(p) => p.clone(),
            None => {
                users_needing_password_reset.push(u.username.clone());
                generate_fallback_password()
            }
        };

        let supplied_custom_key = opts
            .password_key
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());

        match state.accounts.get_user_by_username(&u.username).await {
            Ok(Some(existing)) => {
                state
                    .accounts
                    .update_user_by_id(
                        &existing.id,
                        UpdateUserInput {
                            display_name: (!u.display_name.is_empty()).then(|| u.display_name.clone()),
                            email: (!u.email.is_empty()).then(|| u.email.clone()),
                            password: if supplied_custom_key {
                                decrypted_valid.clone()
                            } else {
                                None
                            },
                            library_ids: Some(grants),
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(|e| {
                        MigrationError::Failed(format!(
                            "Could not update existing account '{}': {e}",
                            u.username
                        ))
                    })?;
                users_updated += 1;
            }
            Ok(None) => {
                state
                    .accounts
                    .create_user(CreateUserInput {
                        username: u.username.clone(),
                        display_name: u.display_name.clone(),
                        email: u.email.clone(),
                        is_admin: u.is_admin,
                        password: password_to_use,
                        roles: UserRoles::default(),
                        library_ids: grants,
                    })
                    .await
                    .map_err(|e| {
                        MigrationError::Failed(format!("Could not create account '{}': {e}", u.username))
                    })?;
                users_created += 1;
            }
            Err(e) => {
                return Err(MigrationError::Failed(format!(
                    "Could not check existing account '{}': {e}",
                    u.username
                )));
            }
        }
    }

    // 3. Annotations (stars, ratings, play counts) in userdata.db (idempotent upsert)
    let mut annotations_imported = 0usize;
    if let Some(ud_store) = state.user_data.live_store() {
        let anns = std::mem::take(&mut snap.annotations);
        annotations_imported = ud_store
            .write(move |tx| {
                let mut count = 0usize;
                for ann in &anns {
                    tx.execute(
                        "INSERT INTO annotation (
                            username, item_type, item_id, starred, starred_utc, rating, play_count, last_played_utc
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                         ON CONFLICT(username, item_type, item_id) DO UPDATE SET
                            starred = MAX(annotation.starred, excluded.starred),
                            starred_utc = COALESCE(annotation.starred_utc, excluded.starred_utc),
                            rating = CASE WHEN annotation.rating > 0 THEN annotation.rating ELSE excluded.rating END,
                            play_count = MAX(annotation.play_count, excluded.play_count),
                            last_played_utc = COALESCE(annotation.last_played_utc, excluded.last_played_utc)",
                        params![
                            ann.username,
                            ann.item_type,
                            ann.item_id,
                            if ann.starred { 1i64 } else { 0i64 },
                            ann.starred_at,
                            ann.rating,
                            ann.play_count,
                            ann.play_date,
                        ],
                    )?;
                    count += 1;
                }
                Ok(count)
            })
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not import annotations: {e}")))?;
        state.user_data.store().annotations_changed_for_everyone();
    }

    // 4. Playlists (manual + smart, idempotent by preserving Navidrome playlist ID)
    let mut playlists_imported = 0usize;
    let mut smart_playlists_imported = 0usize;
    let mut smart_playlists_as_manual: Vec<String> = Vec::new();
    let mut smart_playlists_capped: Vec<String> = Vec::new();
    if let Some(ud_store) = state.user_data.live_store() {
        let pls = std::mem::take(&mut snap.playlists);
        let refs = nd_playlist_refs(&pls);
        let now_for_pl = now_utc.clone();
        let (manual_c, smart_c, manual_names, capped_lines) = ud_store
            .write(move |tx| {
                let mut total_c = 0usize;
                let mut smart_c = 0usize;
                let mut manual_names: Vec<String> = Vec::new();
                let mut capped_lines: Vec<String> = Vec::new();
                for pl in &pls {
                    // Rules Octo can't read: the playlist comes in as a regular one holding the songs
                    // Navidrome had in it, and the report names it.
                    let converted_rules = pl.rules_json.as_deref().and_then(|raw_rules| {
                        let ctx = NdRulesContext {
                            playlist_id: &pl.id,
                            owner_username: &pl.owner_username,
                            playlists: &refs,
                        };
                        convert_navidrome_smart_rules(raw_rules, &ctx).map(|rules| rules.to_string())
                    });
                    let came_in_as_manual = pl.rules_json.is_some() && converted_rules.is_none();
                    let is_smart = converted_rules.is_some();
                    let inserted = tx.execute(
                        "INSERT OR IGNORE INTO playlist (id, owner, name, comment, public, rules_json, created_utc, updated_utc)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                        params![
                            pl.id,
                            pl.owner_username,
                            pl.name,
                            pl.comment,
                            if pl.public { 1i64 } else { 0i64 },
                            converted_rules,
                            now_for_pl,
                        ],
                    )?;
                    if inserted > 0 {
                        total_c += 1;
                        if is_smart {
                            smart_c += 1;
                            capped_lines.extend(nd_capped_line(pl));
                        } else {
                            if came_in_as_manual {
                                manual_names.push(pl.name.clone());
                            }
                            for (pos, sid) in pl.song_ids.iter().enumerate() {
                                tx.execute(
                                    "INSERT OR IGNORE INTO playlist_track (playlist_id, position, song_id, added_utc)
                                     VALUES (?1, ?2, ?3, ?4)",
                                    params![pl.id, pos as i64, sid, now_for_pl],
                                )?;
                            }
                        }
                    }
                }
                Ok((total_c, smart_c, manual_names, capped_lines))
            })
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not import playlists: {e}")))?;
        playlists_imported = manual_c;
        smart_playlists_imported = smart_c;
        smart_playlists_as_manual = manual_names;
        smart_playlists_capped = capped_lines;
        state.user_data.store().playlists_changed();
    }

    // 5. Play queues
    let mut play_queues_imported = 0usize;
    for q in &snap.play_queues {
        let current_index = q
            .current_id
            .as_deref()
            .and_then(|cid| q.song_ids.iter().position(|id| id == cid))
            .map(|i| i as i64);
        let record = PlayQueueRecord {
            username: q.username.clone(),
            current_id: q.current_id.clone(),
            current_index,
            position_ms: q.position_ms,
            changed_by: if q.changed_by.is_empty() {
                "Navidrome".to_string()
            } else {
                q.changed_by.clone()
            },
            changed_utc: now_utc.clone(),
            song_ids: q.song_ids.clone(),
        };
        state.user_data.save_play_queue(record).await.map_err(|e| {
            MigrationError::Failed(format!("Could not import play queue for '{}': {e}", q.username))
        })?;
        play_queues_imported += 1;
    }

    // 6. Bookmarks
    let mut bookmarks_imported = 0usize;
    for bm in &snap.bookmarks {
        state
            .user_data
            .upsert_bookmark(&bm.username, &bm.song_id, bm.position_ms, &bm.comment)
            .await
            .map_err(|e| {
                MigrationError::Failed(format!(
                    "Could not import bookmark for '{}' ({}): {e}",
                    bm.username, bm.song_id
                ))
            })?;
        bookmarks_imported += 1;
    }

    // 7. Shares (idempotent by preserving Navidrome share ID)
    let mut shares_imported = 0usize;
    if let Some(ud_store) = state.user_data.live_store() {
        let shares = std::mem::take(&mut snap.shares);
        let now_for_sh = now_utc.clone();
        shares_imported = ud_store
            .write(move |tx| {
                let mut count = 0usize;
                for sh in &shares {
                    let ids_json = serde_json::to_string(&sh.resource_ids).unwrap_or_else(|_| "[]".to_string());
                    let inserted = tx.execute(
                        "INSERT OR IGNORE INTO share (
                            id, owner, description, entry_ids_json, expires_utc, visit_count, created_utc, updated_utc, downloadable
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8)",
                        params![
                            sh.id,
                            sh.username,
                            sh.description,
                            ids_json,
                            sh.expires_at,
                            sh.visit_count,
                            now_for_sh,
                            if sh.downloadable { 1i64 } else { 0i64 },
                        ],
                    )?;
                    if inserted > 0 {
                        count += 1;
                    }
                }
                Ok(count)
            })
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not import shares: {e}")))?;
    }

    // 8. Internet radios (idempotent by matching stream_url)
    let mut internet_radios_imported = 0usize;
    let existing_radios = state
        .user_data
        .list_internet_radios()
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not read existing internet radios: {e}")))?;
    for radio in &snap.radios {
        if existing_radios
            .iter()
            .any(|r| r.stream_url.eq_ignore_ascii_case(&radio.stream_url))
        {
            continue;
        }
        state
            .user_data
            .create_internet_radio(&radio.name, &radio.stream_url, &radio.home_page_url)
            .await
            .map_err(|e| {
                MigrationError::Failed(format!("Could not import internet radio '{}': {e}", radio.name))
            })?;
        internet_radios_imported += 1;
    }

    // 9. Per-player bitrate caps
    let mut player_caps_imported = 0usize;
    for cap in &snap.player_caps {
        state
            .user_data
            .upsert_player_cap(
                &cap.username,
                &cap.client,
                cap.max_bit_rate,
                &cap.transcoding_format,
            )
            .await
            .map_err(|e| {
                MigrationError::Failed(format!(
                    "Could not import player cap for '{}' ({}): {e}",
                    cap.username, cap.client
                ))
            })?;
        player_caps_imported += 1;
    }

    // 10. Scrobbler links: ListenBrainz tokens & Last.fm session keys (never overwrite existing Octo links!)
    let mut last_fm_sessions_imported = 0usize;
    let mut last_fm_users_to_relink = Vec::new();
    let mut listen_brainz_tokens_imported = 0usize;

    let current_settings = state.settings.current();
    let has_last_fm_pair = (!current_settings.last_fm.api_key.trim().is_empty()
        && !current_settings.last_fm.api_secret.trim().is_empty())
        || (opts
            .last_fm_api_key
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
            && opts
                .last_fm_secret
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty()));

    let mut lfm_patch = JsonObject::new();
    let mut lfm_sessions_obj = JsonObject::new();
    for (username, session_key) in &snap.last_fm_sessions {
        let already_in_octo = current_settings
            .last_fm
            .user_sessions
            .keys()
            .any(|k| k.eq_ignore_ascii_case(username));
        if already_in_octo {
            continue;
        }
        if has_last_fm_pair {
            let mut sess_obj = JsonObject::new();
            sess_obj.insert("SessionKey".to_string(), Node::String(session_key.clone()));
            lfm_sessions_obj.insert(username.clone(), Node::Object(sess_obj));
            last_fm_sessions_imported += 1;
        } else {
            last_fm_users_to_relink.push(username.clone());
        }
    }
    if !lfm_sessions_obj.is_empty() {
        if let (Some(api_key), Some(api_secret)) = (
            opts.last_fm_api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            opts.last_fm_secret
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            lfm_patch.insert("ApiKey".to_string(), Node::String(api_key.to_string()));
            lfm_patch.insert("ApiSecret".to_string(), Node::String(api_secret.to_string()));
        }
        lfm_patch.insert("UserSessions".to_string(), Node::Object(lfm_sessions_obj));
    }

    let mut lb_patch = JsonObject::new();
    let mut lb_tokens_obj = JsonObject::new();
    for (username, token) in &snap.listen_brainz_tokens {
        let already_in_octo = current_settings
            .listen_brainz
            .user_tokens
            .keys()
            .any(|k| k.eq_ignore_ascii_case(username));
        if already_in_octo {
            continue;
        }
        lb_tokens_obj.insert(username.clone(), Node::String(token.clone()));
        listen_brainz_tokens_imported += 1;
    }
    if !lb_tokens_obj.is_empty() {
        lb_patch.insert("UserTokens".to_string(), Node::Object(lb_tokens_obj));
    }

    let mut root_patch = JsonObject::new();
    if !lfm_patch.is_empty() {
        root_patch.insert("LastFm".to_string(), Node::Object(lfm_patch));
    }
    if !lb_patch.is_empty() {
        root_patch.insert("ListenBrainz".to_string(), Node::Object(lb_patch));
    }

    let mut switched_to_octo_mode = false;
    if opts.switch_to_octo_mode {
        let mut server_patch = JsonObject::new();
        server_patch.insert("Mode".to_string(), Node::String("Octo".to_string()));
        root_patch.insert("Server".to_string(), Node::Object(server_patch));
    }

    if !root_patch.is_empty() {
        state
            .settings_writer
            .merge(&root_patch, &[])
            .map_err(|e| MigrationError::Failed(format!("Could not write settings.json updates: {e}")))?;
        if opts.switch_to_octo_mode {
            switched_to_octo_mode = true;
        }
    }

    // Silence unused-item warning on ItemType when compiled without tests.
    let _ = ItemType::Song;

    Ok(MigrationReport {
        db_path: db_path.to_string(),
        schema_version: snap.schema_version,
        pre_snapshot_taken,
        libraries_imported,
        users_created,
        users_updated,
        aliases_recorded,
        annotations_imported,
        playlists_imported,
        smart_playlists_imported,
        smart_playlists_as_manual,
        smart_playlists_capped,
        play_queues_imported,
        bookmarks_imported,
        shares_imported,
        internet_radios_imported,
        player_caps_imported,
        last_fm_sessions_imported,
        listen_brainz_tokens_imported,
        users_needing_password_reset,
        last_fm_users_to_relink,
        switched_to_octo_mode,
        rollback_notes: vec![
            "Your navidrome.db file was read strictly read-only and was not modified.".to_string(),
            "If you later switch Server:Mode back to Navidrome, any new playlists, stars, ratings, shares, or account changes made in Octo will not appear in Navidrome.".to_string(),
        ],
    })
}
