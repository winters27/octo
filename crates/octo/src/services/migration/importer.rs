//! Atomic, idempotent importer that transfers a read-only [`NavidromeSnapshot`] into Octo's
//! own `accounts.db`, `library.db`, and `userdata.db` stores.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use octo_core::common::Clock;
use octo_core::json::dom::Node;
use octo_core::settings::{JsonObject, LastFmSettings, ListeningSettings};
use serde::Serialize;
use tracing::{info, warn};
use unicode_normalization::UnicodeNormalization;

use super::added_dates::navidrome_dates;
use super::artist_pictures;
use super::binder::reconcile_pending_source_aliases;
use super::editions;
use super::library_map;
use super::merge::Moved;
use super::passwords::{
    PasswordAction, PasswordChoices, UserPasswordOutcome, check_set_here_passwords, not_carried,
    plan_passwords, stand_in_password, switch_refusal,
};
use super::reader::{MigrationError, MigrationOptions, NavidromeSnapshot, read_navidrome_snapshot};
use super::user_items::{OctoIds, PlainSettings, Written, listening_plays, playlist_files};
use crate::app::AppState;
use crate::services::accounts::{CreateUserInput, UpdateUserInput, UserRoles};
use crate::services::backup::snapshot::SnapshotReason;
use crate::services::listening::Play;
use crate::services::own_library::card::grouped;
use crate::services::own_library::service::IMPORT_OPEN_WAIT;
use crate::services::user_data::{ItemType, PendingSourceAliasRecord};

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
    /// Playlists changed or removed in Octo since the last move, left as Octo has them.
    pub playlists_kept: Vec<String>,
    pub play_queues_imported: usize,
    pub bookmarks_imported: usize,
    pub shares_imported: usize,
    /// Dated plays added to each person's history.
    pub plays_imported: usize,
    /// How many of them their Listening pages list: those within the days it keeps.
    pub plays_listed: usize,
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
    /// Admins in Navidrome whose Octo account was there before and is not one.
    pub admins_to_check: Vec<String>,
    /// What does not come across, or comes across changed, one sentence each.
    pub not_carried: Vec<String>,
    pub switched_to_octo_mode: bool,
    pub rollback_notes: Vec<String>,
}

fn strip_prefix_ascii_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    input
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &input[prefix.len()..])
}

pub(super) fn split_normalized_segments(raw: &str) -> (Vec<String>, Vec<String>, bool) {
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
    let snap: NavidromeSnapshot =
        tokio::task::spawn_blocking(move || read_navidrome_snapshot(&path_owned, key_owned.as_deref()))
            .await
            .map_err(|e| MigrationError::Failed(format!("Migration reader task failed: {e}")))??;
    let snap = Arc::new(snap);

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
    let mut library_roots: HashMap<i64, String> = snap
        .libraries
        .iter()
        .map(|library| (library.id.max(1), library.path.clone()))
        .collect();
    let configured = state.music_folder.configured_at_start_string();
    library_roots.insert(
        1,
        if Path::new(&configured).is_dir() {
            configured
        } else {
            state.music_folder.current_string()
        },
    );
    let library_open = lib_store.is_some();
    if let Some(lib_store) = lib_store {
        let nd_libs = snap.libraries.clone();
        let (added, landed, roots) = lib_store
            .write(move |tx| {
                let (added, landed) = library_map::land(tx, &nd_libs, now_ms)?;
                let mut root_of = tx.prepare("SELECT root FROM library WHERE lib = ?1")?;
                let mut roots = HashMap::new();
                for library in &nd_libs {
                    let root: Vec<u8> = root_of.query_row([landed.lib(library.id)], |row| row.get(0))?;
                    roots.insert(library.id.max(1), String::from_utf8_lossy(&root).into_owned());
                }
                drop(root_of);
                Ok((added, landed, roots))
            })
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not update library.db: {e}")))?;
        libraries_imported = added;
        library_roots.extend(roots);
        for (navidrome_id, octo_id) in landed.moved() {
            info!(
                "MIGRATION Navidrome library {navidrome_id} landed on Octo library {octo_id}, the one with its folder"
            );
        }
        landings = landed;
        if added > 0 && state.settings.startup_mode().is_octo() {
            state.own_library.sync_secondary_libraries().await;
        }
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
    let ud_store = state
        .user_data
        .live_store()
        .ok_or_else(|| MigrationError::Failed("Octo's user data is not open.".to_string()))?;
    let moved = {
        let now = now_utc.clone();
        ud_store
            .read(move |conn| Moved::read(conn, &now))
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not read the last move: {e}")))?
    };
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
    let missing_songs: Vec<String> = snap
        .songs
        .iter()
        .filter(|song| song.missing)
        .map(|song| song.id.clone())
        .collect();
    let linked = Arc::clone(&snap);
    let octo_ids = ud_store
        .write(move |tx| {
            library_map::note_missing(tx, &missing_songs)?;
            editions::stage(tx, &linked.songs)?;
            Ok(OctoIds::read(tx)?)
        })
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not read bound aliases: {e}")))?;

    // 2. Users & library grants in accounts.db
    let mut grants_by_user_id: HashMap<String, Vec<i64>> = HashMap::new();
    for (uid, lib_id) in &snap.user_libraries {
        grants_by_user_id.entry(uid.clone()).or_default().push(*lib_id);
    }
    let all_libraries: Vec<i64> = snap.libraries.iter().map(|library| library.id.max(1)).collect();
    let access: HashMap<String, Vec<i64>> = snap
        .users
        .iter()
        .map(|user| {
            let libraries = if !snap.library_access_known || snap.libraries.is_empty() {
                vec![1]
            } else if user.is_admin {
                all_libraries.clone()
            } else {
                grants_by_user_id.get(&user.id).cloned().unwrap_or_default()
            };
            (user.username.clone(), libraries)
        })
        .collect();
    let plain_settings = PlainSettings::of(&snap, &access);
    let unchanged = {
        let settings = plain_settings.clone();
        ud_store
            .read(move |conn| settings.unchanged(conn))
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not read the last move: {e}")))?
    };

    let ids_are_free = library_open || !state.own_library.db_path().exists();
    let mut users_created = 0usize;
    let mut users_updated = 0usize;
    let mut admins_to_check = Vec::new();
    let mut password_outcomes = Vec::with_capacity(planned_passwords.len());
    for (u, planned) in snap.users.iter().zip(planned_passwords) {
        let grants: Vec<i64> = access[&u.username]
            .iter()
            .filter(|id| ids_are_free || **id <= 1)
            .filter_map(|id| landings.grant(*id))
            .collect();
        password_outcomes.push(planned.outcome);

        match state.accounts.get_user_by_username(&u.username).await {
            Ok(Some(existing)) => {
                let leave = unchanged.has("user", &u.username, "") || moved.older_move.is_some();
                let promote = u.is_admin && !existing.is_admin;
                if promote && moved.older_move.is_some() {
                    admins_to_check.push(u.username.clone());
                }
                if !leave {
                    state
                        .accounts
                        .update_user_by_id(
                            &existing.id,
                            UpdateUserInput {
                                display_name: (!u.display_name.is_empty()).then(|| u.display_name.clone()),
                                email: (!u.email.is_empty()).then(|| u.email.clone()),
                                is_admin: promote.then_some(true),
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
                }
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
    {
        let waiting: Vec<_> = if library_open {
            Vec::new()
        } else {
            snap.libraries.clone()
        };
        let access = access.clone();
        ud_store
            .write(move |tx| Ok(library_map::leave_for_first_start(tx, &waiting, &access)?))
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not keep the libraries: {e}")))?;
        if !library_open {
            libraries_imported = snap.libraries.iter().filter(|library| library.id > 1).count();
        }
    }

    let listened = listening_plays(&snap, &octo_ids);
    let picture_ids = octo_ids.clone();

    // 3. Stars, ratings, play counts, playlists, queues, bookmarks and shares in userdata.db
    let written = {
        let files = playlist_files(&snap, &library_roots);
        let (snap, moved) = (Arc::clone(&snap), moved.clone());
        ud_store
            .write(move |tx| Ok(Written::write(tx, &snap, &octo_ids, &files, &moved)?))
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not import the user data: {e}")))?
    };
    if written.annotations > 0 {
        state.user_data.store().annotations_changed_for_everyone();
    }
    if !snap.playlists.is_empty() {
        state.user_data.store().playlists_changed();
    }

    let mut not_carried = snap.left_behind();
    not_carried.extend(plays_not_listed(
        &listened,
        &state.settings.current().listening,
        Utc::now(),
    ));
    let plays_listed = {
        let listening = Arc::clone(&state.listening);
        tokio::task::spawn_blocking(move || {
            listened
                .into_iter()
                .map(|(user, plays)| listening.import(&user, plays))
                .sum::<usize>()
        })
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not list the plays on the Listening page: {e}")))?
    };

    // 4. Internet radios (idempotent by matching stream_url)
    let mut internet_radios_imported = 0usize;
    let existing_radios = state
        .user_data
        .list_internet_radios()
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not read existing internet radios: {e}")))?;
    for radio in &snap.radios {
        if unchanged.has("radio", "", &radio.id)
            || existing_radios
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

    // 5. Streaming limits, one per person and app
    let mut player_caps_imported = 0usize;
    for (cap, _) in snap.player_caps() {
        if !cap.limits() || unchanged.has("player", &cap.username, &cap.client.to_lowercase()) {
            continue;
        }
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

    // 6. Scrobbler links: ListenBrainz tokens & Last.fm session keys (never overwrite existing Octo links!)
    let mut last_fm_sessions_imported = 0usize;
    let mut last_fm_users_to_relink = Vec::new();
    let mut listen_brainz_tokens_imported = 0usize;

    let current_settings = state.settings.current();
    let last_fm_pair = last_fm_pair_to_use(opts, &current_settings.last_fm);

    let mut lfm_patch = JsonObject::new();
    let mut lfm_sessions_obj = JsonObject::new();
    for (username, session_key) in &snap.last_fm_sessions {
        let already_in_octo = current_settings
            .last_fm
            .user_sessions
            .keys()
            .any(|k| k.eq_ignore_ascii_case(username));
        if already_in_octo || unchanged.has("lastfm", username, "") {
            continue;
        }
        if last_fm_pair.is_some() {
            let mut sess_obj = JsonObject::new();
            sess_obj.insert("SessionKey".to_string(), Node::String(session_key.clone()));
            lfm_sessions_obj.insert(username.clone(), Node::Object(sess_obj));
            last_fm_sessions_imported += 1;
        } else {
            last_fm_users_to_relink.push(username.clone());
        }
    }
    if !lfm_sessions_obj.is_empty()
        && let Some((api_key, api_secret)) = last_fm_pair
    {
        lfm_patch.insert("ApiKey".to_string(), Node::String(api_key));
        lfm_patch.insert("ApiSecret".to_string(), Node::String(api_secret));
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
        if already_in_octo || unchanged.has("listenbrainz", username, "") {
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

    let pictures_unreadable = {
        let (snap, data) = (Arc::clone(&snap), state.user_data.db_path());
        ud_store
            .write(move |tx| {
                let Some(data) = data.parent() else {
                    return Ok(0);
                };
                Ok(artist_pictures::carry(
                    tx,
                    data,
                    &snap.artist_pictures,
                    &picture_ids,
                )?)
            })
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not bring the artist pictures: {e}")))?
    };
    not_carried.extend(artist_pictures::unreadable_sentence(pictures_unreadable));

    let reconcile_outcome =
        reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data).await?;
    let aliases_recorded = reconcile_outcome.aliases_written;

    let not_linked = last_fm_users_to_relink.clone();
    ud_store
        .write(move |tx| Ok(plain_settings.note(tx, &not_linked)?))
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not note what was moved: {e}")))?;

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
        annotations_imported: written.annotations,
        playlists_imported: written.playlists,
        smart_playlists_imported: written.smart_playlists,
        smart_playlists_as_manual: written.smart_as_manual,
        smart_playlists_capped: written.smart_capped,
        playlists_kept: written.kept_playlists,
        play_queues_imported: written.play_queues,
        bookmarks_imported: written.bookmarks,
        shares_imported: written.shares,
        plays_imported: written.plays,
        plays_listed,
        internet_radios_imported,
        player_caps_imported,
        last_fm_sessions_imported,
        listen_brainz_tokens_imported,
        users_needing_password_reset,
        password_outcomes,
        last_fm_users_to_relink,
        admins_to_check,
        not_carried,
        switched_to_octo_mode,
        rollback_notes: vec![
            "Your navidrome.db file was read strictly read-only and was not modified.".to_string(),
            "If you later switch Server:Mode back to Navidrome, any new playlists, stars, ratings, shares, or account changes made in Octo will not appear in Navidrome.".to_string(),
        ],
    })
}

/// Why some moved plays are not on the Listening page, when some are not.
fn plays_not_listed(
    listened: &HashMap<String, Vec<Play>>,
    settings: &ListeningSettings,
    now: DateTime<Utc>,
) -> Option<String> {
    if listened.is_empty() {
        return None;
    }
    if !settings.enabled {
        return Some(
            "Listening is turned off, so its page doesn't list the plays Navidrome kept dates for. Play counts came across."
                .to_string(),
        );
    }
    let days = settings.effective_keep_days();
    let since = now - TimeDelta::days(days);
    let older = listened
        .values()
        .flatten()
        .filter(|play| play.played_at < since)
        .count();
    (older > 0).then(|| {
        let (plays, are, they) = if older == 1 {
            ("play", "is", "It counts")
        } else {
            ("plays", "are", "They count")
        };
        format!(
            "{} {plays} from Navidrome {are} older than the {days} days Listening keeps. {they} in play counts, but the Listening page doesn't list {}.",
            grouped(older as u64),
            if older == 1 { "it" } else { "them" },
        )
    })
}

/// The Last.fm API key and secret the moved sessions work with: the ones that made them. None when
/// they were not entered, or when Octo holds other people's sessions made with another key, which
/// would stop working.
fn last_fm_pair_to_use(opts: &MigrationOptions, held: &LastFmSettings) -> Option<(String, String)> {
    let entered = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let pair = (entered(&opts.last_fm_api_key)?, entered(&opts.last_fm_secret)?);
    (held.user_sessions.is_empty() || held.api_key.trim() == pair.0).then_some(pair)
}
