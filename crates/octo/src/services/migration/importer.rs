//! Atomic, idempotent importer that transfers a read-only [`NavidromeSnapshot`] into Octo's
//! own `accounts.db`, `library.db`, and `userdata.db` stores.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use octo_core::common::Clock;
use octo_core::json::dom::Node;
use octo_core::settings::JsonObject;
use rusqlite::params;
use serde::Serialize;
use tracing::{info, warn};
use unicode_normalization::UnicodeNormalization;

use super::added_dates::navidrome_dates;
use super::binder::reconcile_pending_source_aliases;
use super::library_map;
use super::passwords::{
    PasswordAction, PasswordChoices, UserPasswordOutcome, check_set_here_passwords, not_carried,
    plan_passwords, stand_in_password, switch_refusal,
};
use super::reader::{
    MigrationError, MigrationOptions, NavidromeSnapshot, NdRulesContext, convert_navidrome_smart_rules,
    nd_capped_line, nd_playlist_refs, read_navidrome_snapshot,
};
use crate::app::AppState;
use crate::services::accounts::{CreateUserInput, UpdateUserInput, UserRoles};
use crate::services::backup::snapshot::SnapshotReason;
use crate::services::own_library::service::IMPORT_OPEN_WAIT;
use crate::services::user_data::{ItemType, PendingSourceAliasRecord, PlayQueueRecord};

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
    pub pending_aliases_queued: usize,
    /// Songs in Octo's library that kept the date Navidrome added them. A song Octo finds later
    /// takes its date then.
    pub songs_dated: usize,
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
    /// People Octo couldn't give a known password to. Only a run that did not switch to Octo
    /// mode can leave anyone here; a switching run refuses first.
    pub users_needing_password_reset: Vec<String>,
    /// What the move did with each person's password, by name.
    pub password_outcomes: Vec<UserPasswordOutcome>,
    pub last_fm_users_to_relink: Vec<String>,
    pub switched_to_octo_mode: bool,
    pub rollback_notes: Vec<String>,
}

fn strip_prefix_ascii_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    input
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &input[prefix.len()..])
}

fn split_normalized_segments(raw: &str) -> (Vec<String>, Vec<String>, bool) {
    let trimmed = raw.trim();
    let is_file_uri = trimmed
        .get(..7)
        .is_some_and(|head| head.eq_ignore_ascii_case("file://"));
    let decoded: Cow<'_, str> = if is_file_uri {
        let without_scheme = strip_prefix_ascii_ci(trimmed, "file://localhost/")
            .or_else(|| strip_prefix_ascii_ci(trimmed, "file:///"))
            .or_else(|| strip_prefix_ascii_ci(trimmed, "file://"))
            .unwrap_or(trimmed);
        percent_encoding::percent_decode_str(without_scheme).decode_utf8_lossy()
    } else {
        Cow::Borrowed(trimmed)
    };
    let looks_absolute = is_file_uri
        || decoded.starts_with('/')
        || decoded.starts_with('\\')
        || decoded
            .as_bytes()
            .get(1)
            .is_some_and(|&b| b == b':' && decoded.as_bytes()[0].is_ascii_alphabetic());
    let without_ext = strip_prefix_ascii_ci(&decoded, r"\\?\UNC\")
        .or_else(|| decoded.strip_prefix(r"\\?\"))
        .unwrap_or(&decoded);

    let mut raw_segs = Vec::new();
    let mut norm_segs = Vec::new();
    for seg in without_ext.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        let norm = if seg.is_ascii() {
            seg.to_ascii_lowercase()
        } else {
            seg.nfc().collect::<String>().to_lowercase().nfc().collect()
        };
        raw_segs.push(seg.to_string());
        norm_segs.push(norm);
    }
    (raw_segs, norm_segs, looks_absolute)
}

fn stage_navidrome_song_rel_path(
    raw_path: &str,
    explicit_from: Option<&[String]>,
    explicit_to: &[String],
    lib_root: Option<&(Vec<String>, bool)>,
) -> String {
    let (raw_segs, norm_segs, path_abs) = split_normalized_segments(raw_path);
    if raw_segs.is_empty() {
        return raw_path.to_string();
    }
    if let Some(from_segs) = explicit_from
        && !from_segs.is_empty()
        && norm_segs.len() > from_segs.len()
        && norm_segs.starts_with(from_segs)
    {
        let tail = &raw_segs[from_segs.len()..];
        let mut combined = Vec::with_capacity(explicit_to.len() + tail.len());
        combined.extend(explicit_to.iter().cloned());
        combined.extend(tail.iter().cloned());
        return combined.join("/");
    }
    if let Some((lib_norm_segs, lib_abs)) = lib_root
        && !lib_norm_segs.is_empty()
        && (!*lib_abs || path_abs)
        && norm_segs.len() > lib_norm_segs.len()
        && norm_segs.starts_with(lib_norm_segs)
    {
        return raw_segs[lib_norm_segs.len()..].join("/");
    }
    raw_path.to_string()
}

/// Runs a complete, idempotent migration from `opts.db_path` into Octo's own stores, with no
/// passwords set during the move.
pub async fn run_navidrome_migration(
    state: &AppState,
    opts: &MigrationOptions,
) -> Result<MigrationReport, MigrationError> {
    run_navidrome_migration_with(state, opts, &PasswordChoices::default()).await
}

/// Runs a complete, idempotent migration from `opts.db_path` into Octo's own stores. A password
/// Navidrome's key unlocks is always carried; `choices` sets or keeps passwords per person. A
/// run asked to switch to Octo mode refuses before writing anything while anyone would be left
/// without a password they know.
pub async fn run_navidrome_migration_with(
    state: &AppState,
    opts: &MigrationOptions,
    choices: &PasswordChoices,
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
    let lib_store = state
        .own_library
        .opened_store_if_on(IMPORT_OPEN_WAIT)
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not open library.db: {}", e.reason())))?;

    let planned_passwords =
        plan_passwords(&state.accounts, &snap, opts.password_key.as_deref(), choices).await?;
    check_set_here_passwords(&planned_passwords)?;
    let users_needing_password_reset = not_carried(&planned_passwords);
    if opts.switch_to_octo_mode && !users_needing_password_reset.is_empty() {
        return Err(switch_refusal(&users_needing_password_reset));
    }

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

    let lib_roots_by_id: HashMap<i64, (Vec<String>, bool)> = snap
        .libraries
        .iter()
        .map(|lib| {
            let (_, norm_segs, is_abs) = split_normalized_segments(&lib.path);
            (lib.id.max(1), (norm_segs, is_abs))
        })
        .collect();
    let explicit_from_segs: Option<Vec<String>> = opts
        .path_prefix_from
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| split_normalized_segments(raw).1)
        .filter(|segs| !segs.is_empty());
    let explicit_to_segs: Vec<String> = opts
        .path_prefix_to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| split_normalized_segments(raw).0)
        .unwrap_or_default();

    let mut libraries_imported = 0usize;
    let mut landings = library_map::Landings::same_ids();
    if let Some(lib_store) = lib_store {
        let nd_libs = std::mem::take(&mut snap.libraries);
        let (added, landed) = lib_store
            .write(move |tx| Ok(library_map::land(tx, &nd_libs, now_ms)?))
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not update library.db: {e}")))?;
        libraries_imported = added;
        for (navidrome_id, octo_id) in landed.moved() {
            info!(
                "MIGRATION Navidrome library {navidrome_id} landed on Octo library {octo_id}, the one with its folder"
            );
        }
        landings = landed;
    }

    let mut album_libs: HashMap<&str, HashSet<i64>> = HashMap::new();
    let mut artist_libs: HashMap<&str, HashSet<i64>> = HashMap::new();
    for song in &snap.songs {
        let lib_id = landings.lib(song.library_id);
        if !song.album_id.is_empty() {
            album_libs
                .entry(song.album_id.as_str())
                .or_default()
                .insert(lib_id);
        }
        if !song.artist_id.is_empty() {
            artist_libs
                .entry(song.artist_id.as_str())
                .or_default()
                .insert(lib_id);
        }
    }

    let mut pending_aliases: Vec<PendingSourceAliasRecord> =
        Vec::with_capacity(snap.songs.len() + snap.albums.len() + snap.artists.len());
    for song in &snap.songs {
        if song.id.is_empty() {
            continue;
        }
        let navidrome_lib = song.library_id.max(1);
        let staged_rel_path = stage_navidrome_song_rel_path(
            &song.path,
            explicit_from_segs.as_deref(),
            &explicit_to_segs,
            lib_roots_by_id.get(&navidrome_lib),
        );
        pending_aliases.push(PendingSourceAliasRecord {
            source_kind: "navidrome".to_string(),
            item_type: ItemType::Song,
            source_id: song.id.clone(),
            library_id: landings.lib(navidrome_lib),
            rel_path: staged_rel_path,
            title: song.title.clone(),
            artist: song.artist.clone(),
            album: song.album.clone(),
            duration_secs: song.duration_secs,
            bound_id: None,
            bound_utc: None,
            created_utc: now_utc.clone(),
        });
    }
    for album in &snap.albums {
        if album.id.is_empty() {
            continue;
        }
        let library_id = album_libs
            .get(album.id.as_str())
            .filter(|libs| libs.len() == 1)
            .and_then(|libs| libs.iter().next().copied())
            .unwrap_or(1);
        pending_aliases.push(PendingSourceAliasRecord {
            source_kind: "navidrome".to_string(),
            item_type: ItemType::Album,
            source_id: album.id.clone(),
            library_id,
            rel_path: String::new(),
            title: album.name.clone(),
            artist: album.album_artist.clone(),
            album: album.name.clone(),
            duration_secs: None,
            bound_id: None,
            bound_utc: None,
            created_utc: now_utc.clone(),
        });
    }
    for artist in &snap.artists {
        if artist.id.is_empty() {
            continue;
        }
        let library_id = artist_libs
            .get(artist.id.as_str())
            .filter(|libs| libs.len() == 1)
            .and_then(|libs| libs.iter().next().copied())
            .unwrap_or(1);
        pending_aliases.push(PendingSourceAliasRecord {
            source_kind: "navidrome".to_string(),
            item_type: ItemType::Artist,
            source_id: artist.id.clone(),
            library_id,
            rel_path: String::new(),
            title: String::new(),
            artist: artist.name.clone(),
            album: String::new(),
            duration_secs: None,
            bound_id: None,
            bound_utc: None,
            created_utc: now_utc.clone(),
        });
    }
    let pending_aliases_queued = if pending_aliases.is_empty() {
        0
    } else {
        state
            .user_data
            .upsert_pending_source_aliases(&pending_aliases)
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not stage pending source aliases: {e}")))?
    };
    state
        .user_data
        .stage_source_dates(&navidrome_dates(&snap))
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not stage the dates music was added: {e}")))?;

    if let Some(ud_store) = state.user_data.live_store() {
        let bound_rows: Vec<(String, String, String)> = ud_store
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT item_type, source_id, bound_id
                     FROM pending_source_alias
                     WHERE source_kind = 'navidrome' AND bound_id IS NOT NULL",
                )?;
                let mapped = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                mapped.collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not read bound aliases: {e}")))?;
        if !bound_rows.is_empty() {
            let mut bound_by_type: HashMap<(String, String), String> =
                HashMap::with_capacity(bound_rows.len());
            let mut bound_songs: HashMap<String, String> = HashMap::new();
            let mut bound_any: HashMap<String, String> = HashMap::with_capacity(bound_rows.len());
            for (kind, old_id, new_id) in bound_rows {
                if kind == "song" {
                    bound_songs.insert(old_id.clone(), new_id.clone());
                }
                bound_any.insert(old_id.clone(), new_id.clone());
                bound_by_type.insert((kind, old_id), new_id);
            }
            for ann in &mut snap.annotations {
                if let Some(mapped) = bound_by_type.get(&(ann.item_type.clone(), ann.item_id.clone())) {
                    ann.item_id = mapped.clone();
                }
            }
            for pl in &mut snap.playlists {
                for sid in &mut pl.song_ids {
                    if let Some(mapped) = bound_songs.get(sid.as_str()) {
                        *sid = mapped.clone();
                    }
                }
            }
            for q in &mut snap.play_queues {
                if let Some(cid) = &mut q.current_id
                    && let Some(mapped) = bound_songs.get(cid.as_str())
                {
                    *cid = mapped.clone();
                }
                for sid in &mut q.song_ids {
                    if let Some(mapped) = bound_songs.get(sid.as_str()) {
                        *sid = mapped.clone();
                    }
                }
            }
            for bm in &mut snap.bookmarks {
                if let Some(mapped) = bound_songs.get(bm.song_id.as_str()) {
                    bm.song_id = mapped.clone();
                }
            }
            for sh in &mut snap.shares {
                for rid in &mut sh.resource_ids {
                    if let Some(mapped) = bound_any.get(rid.as_str()) {
                        *rid = mapped.clone();
                    }
                }
            }
        }
    }

    // 2. Users & library grants in accounts.db (idempotent by username)
    let mut grants_by_user_id: HashMap<String, Vec<i64>> = HashMap::new();
    for (uid, lib_id) in &snap.user_libraries {
        if let Some(octo_lib) = landings.grant(*lib_id) {
            grants_by_user_id.entry(uid.clone()).or_default().push(octo_lib);
        }
    }

    let mut users_created = 0usize;
    let mut users_updated = 0usize;
    let mut password_outcomes = Vec::with_capacity(planned_passwords.len());
    for (u, planned) in snap.users.iter().zip(planned_passwords) {
        let grants = grants_by_user_id
            .get(&u.id)
            .cloned()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec![1]);
        password_outcomes.push(planned.outcome);

        match state.accounts.get_user_by_username(&u.username).await {
            Ok(Some(existing)) => {
                state
                    .accounts
                    .update_user_by_id(
                        &existing.id,
                        UpdateUserInput {
                            display_name: (!u.display_name.is_empty()).then(|| u.display_name.clone()),
                            email: (!u.email.is_empty()).then(|| u.email.clone()),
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
                if let PasswordAction::Set(password) = &planned.action {
                    state
                        .accounts
                        .set_moved_password_by_id(&existing.id, password)
                        .await
                        .map_err(|e| {
                            MigrationError::Failed(format!(
                                "Could not set the password for '{}': {e}",
                                u.username
                            ))
                        })?;
                }
                users_updated += 1;
            }
            Ok(None) => {
                let password = match planned.action {
                    PasswordAction::Set(password) => password,
                    PasswordAction::AlreadySet | PasswordAction::Keep | PasswordAction::StandIn => {
                        stand_in_password()
                    }
                };
                state
                    .accounts
                    .create_moved_user(CreateUserInput {
                        username: u.username.clone(),
                        display_name: u.display_name.clone(),
                        email: u.email.clone(),
                        is_admin: u.is_admin,
                        password,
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

    let reconcile_outcome =
        reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data).await?;
    let aliases_recorded = reconcile_outcome.aliases_written;

    Ok(MigrationReport {
        db_path: db_path.to_string(),
        schema_version: snap.schema_version,
        pre_snapshot_taken,
        libraries_imported,
        users_created,
        users_updated,
        aliases_recorded,
        pending_aliases_queued,
        songs_dated: reconcile_outcome.songs_dated,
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
        password_outcomes,
        last_fm_users_to_relink,
        switched_to_octo_mode,
        rollback_notes: vec![
            "Your navidrome.db file was read strictly read-only and was not modified.".to_string(),
            "If you later switch Server:Mode back to Navidrome, any new playlists, stars, ratings, shares, or account changes made in Octo will not appear in Navidrome.".to_string(),
        ],
    })
}
