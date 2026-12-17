use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::params;
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use unicode_normalization::UnicodeNormalization;

use super::added_dates::apply_source_dates;
use super::editions::{self, Correction, Links, Votes};
use super::matcher::{IndexedSong, MigrationLibraryIndex, extract_isrcs_from_tags_json};
use super::model::{SourceKind, SourceTrack};
use super::normalizer::{clean_streaming_title, normalize_file_path, path_without_extension};
use super::reader::MigrationError;
use crate::services::accounts::{AccountService, UserSummary};
use crate::services::own_library::service::OwnLibraryService;
use crate::services::own_library::state::{LibraryState, Mounted};
use crate::services::user_data::{ItemType, PendingSourceAliasRecord, RekeyOutcome, UserDataService};

const MAX_LEADING_STRIP_SEGMENTS: usize = 8;

type StateWatermark = (Option<i64>, Mounted, u64, u64);

enum ReconcilerWake {
    State(StateWatermark),
    ScanNotice,
    Trickle,
}

fn state_watermark(snap: &LibraryState) -> StateWatermark {
    (
        snap.last_pass.as_ref().map(|p| p.pass),
        snap.mounted,
        snap.counts.present,
        snap.commits,
    )
}

pub(super) fn is_reconcile_ready(snap: &LibraryState) -> bool {
    snap.pass.is_none()
        && snap.mounted != Mounted::Unproven
        && (snap.last_pass.is_some() || snap.counts.present > 0)
}

fn ready_throughout(own_library: &OwnLibraryService, began: &LibraryState) -> bool {
    is_reconcile_ready(began) && own_library.state().get().generation == began.generation
}

async fn run_reconcile_pass(
    own: &Arc<OwnLibraryService>,
    accounts: &AccountService,
    user_data: &UserDataService,
) -> bool {
    let mut ok = true;
    match super::library_map::land_waiting(own, accounts, user_data).await {
        Ok(added) if added > 0 => {
            tracing::info!("MIGRATION added {added} libraries moved before Octo's library was on");
        }
        Ok(_) => {}
        Err(e) => {
            ok = false;
            tracing::warn!("MIGRATION {e}");
        }
    }
    match reconcile_pending_source_aliases(own, accounts, user_data).await {
        Ok(out)
            if out.aliases_written > 0
                || out.songs_bound > 0
                || out.albums_bound > 0
                || out.artists_bound > 0
                || out.songs_dated > 0
                || out.albums_dated > 0 =>
        {
            tracing::info!(
                "MIGRATION AUTO-RECONCILE bound {} songs, {} albums, {} artists ({} aliases, {} annotations, {} playlist entries rekeyed); {} songs and {} albums kept the dates they were added",
                out.songs_bound,
                out.albums_bound,
                out.artists_bound,
                out.aliases_written,
                out.rekey.annotations_rekeyed,
                out.rekey.playlist_entries_rekeyed,
                out.songs_dated,
                out.albums_dated,
            );
        }
        Ok(_) => {}
        Err(e) => {
            ok = false;
            tracing::warn!("MIGRATION AUTO-RECONCILE alias bind skipped: {e}");
        }
    }
    match super::universal::reconcile_unbound_tracks_with(own, accounts, user_data).await {
        Ok(n) if n > 0 => {
            tracing::info!("MIGRATION AUTO-RECONCILE upgraded {n} streaming tracks to owned local files");
        }
        Ok(_) => {}
        Err(e) => {
            ok = false;
            tracing::warn!("MIGRATION AUTO-RECONCILE skipped: {e}");
        }
    }
    ok
}

#[allow(
    clippy::disallowed_types,
    reason = "background migration reconciler wake does not cross a write-gate root"
)]
pub async fn drive_migration_reconciler_loop(
    own_library: Arc<OwnLibraryService>,
    accounts: Arc<AccountService>,
    user_data: Arc<UserDataService>,
    trickle_reconcile: Arc<tokio::sync::Notify>,
    stopping: CancellationToken,
    debounce: Duration,
) {
    let mut state_rx = own_library.state().subscribe();
    let mut scan_rx = own_library.scan_notice().subscribe();
    let mut last_watermark: Option<StateWatermark> = None;

    if stopping.is_cancelled() {
        return;
    }

    let initial_snap = state_rx.borrow_and_update().clone();
    if own_library.live_store().is_some()
        && is_reconcile_ready(&initial_snap)
        && run_reconcile_pass(&own_library, &accounts, &user_data).await
        && ready_throughout(&own_library, &initial_snap)
    {
        last_watermark = Some(state_watermark(&initial_snap));
    }

    loop {
        let wake = loop {
            #[allow(
                clippy::disallowed_methods,
                reason = "background migration reconciler wake does not cross a write-gate root"
            )]
            let state_changed = state_rx.changed();
            #[allow(
                clippy::disallowed_methods,
                reason = "background migration reconciler wake does not cross a write-gate root"
            )]
            let scan_changed = scan_rx.changed();
            #[allow(
                clippy::disallowed_methods,
                reason = "background migration reconciler wake does not cross a write-gate root"
            )]
            let trickle_ready = trickle_reconcile.notified();

            tokio::select! {
                () = stopping.cancelled() => return,
                res = state_changed => {
                    if res.is_err() {
                        return;
                    }
                    let snap = state_rx.borrow_and_update().clone();
                    if snap.mounted == Mounted::Unproven {
                        last_watermark = None;
                        continue;
                    }
                    if own_library.live_store().is_none() || !is_reconcile_ready(&snap) {
                        continue;
                    }
                    let wm = state_watermark(&snap);
                    if last_watermark == Some(wm) {
                        continue;
                    }
                    break ReconcilerWake::State(wm);
                }
                res = scan_changed => {
                    if res.is_err() {
                        return;
                    }
                    let _ = scan_rx.borrow_and_update();
                    break ReconcilerWake::ScanNotice;
                }
                () = trickle_ready => {
                    break ReconcilerWake::Trickle;
                }
            }
        };

        if !debounce.is_zero() {
            tokio::select! {
                () = stopping.cancelled() => return,
                () = tokio::time::sleep(debounce) => {}
            }
        }

        let current = own_library.state().get();
        if current.mounted == Mounted::Unproven {
            last_watermark = None;
            continue;
        }
        if own_library.live_store().is_none() {
            continue;
        }

        let succeeded = run_reconcile_pass(&own_library, &accounts, &user_data).await;
        if succeeded
            && ready_throughout(&own_library, &current)
            && let ReconcilerWake::State(wm) = wake
        {
            last_watermark = Some(wm);
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceAliasReconcileOutcome {
    pub aliases_written: usize,
    pub songs_bound: usize,
    pub albums_bound: usize,
    pub artists_bound: usize,
    /// Albums and artists an earlier move put on the wrong one of two with the same name.
    pub corrected: usize,
    /// Songs given the date their old server added them.
    pub songs_dated: usize,
    pub albums_dated: usize,
    pub rekey: RekeyOutcome,
}

struct LibraryAccessPolicy {
    active_user_libs: Vec<HashSet<i64>>,
    /// Libraries whose own files Octo has yet to look at. Until it has, their songs match no other
    /// library's: a file at the same place in both is not the same song.
    unscanned: HashSet<i64>,
}

impl LibraryAccessPolicy {
    fn from_users(users: Vec<UserSummary>) -> Self {
        let active_user_libs = users
            .into_iter()
            .filter(|u| !u.disabled)
            .map(|u| u.library_ids.into_iter().collect())
            .collect();
        Self {
            active_user_libs,
            unscanned: HashSet::new(),
        }
    }

    fn can_bind_library(&self, source_lib: i64, target_lib: i64) -> bool {
        if target_lib == source_lib {
            return true;
        }
        if self.unscanned.contains(&source_lib) {
            return false;
        }
        if self.active_user_libs.is_empty() {
            return true;
        }
        let mut any_in_source = false;
        for libs in &self.active_user_libs {
            if libs.contains(&source_lib) {
                any_in_source = true;
                if !libs.contains(&target_lib) {
                    return false;
                }
            }
        }
        if any_in_source {
            true
        } else {
            self.active_user_libs
                .iter()
                .all(|libs| libs.contains(&target_lib))
        }
    }
}

struct LiveAlbumRow {
    ak: i64,
    id: String,
    lib: i64,
    name: String,
    album_artist: String,
}

struct LiveArtistRow {
    rk: i64,
    id: String,
    name: String,
    libs: Vec<i64>,
}

struct SongMaps {
    by_id: HashMap<String, usize>,
    by_lib_and_norm_path: HashMap<(i64, String), Vec<usize>>,
    by_norm_path: HashMap<String, Vec<usize>>,
    by_lib_and_stem: HashMap<(i64, String), Vec<usize>>,
    by_stem: HashMap<String, Vec<usize>>,
}

struct MatchPlan {
    song_aliases: Vec<(String, i64)>,
    album_aliases: Vec<(String, i64)>,
    artist_aliases: Vec<(String, i64)>,
    bindings: Vec<(String, ItemType, String, String)>,
    songs_bound: usize,
    albums_bound: usize,
    artists_bound: usize,
    corrections: Vec<Correction>,
}

/// The album and artist an Octo song is in.
struct SongHome {
    album: Option<i64>,
    artist: String,
}

struct Homes {
    /// In the order of the indexed songs.
    songs: Vec<SongHome>,
    /// Each album or artist by every id it has had.
    albums: HashMap<String, i64>,
    artists: HashMap<String, i64>,
}

/// Binds the aliases of a move that now have their Octo item, then puts the old server's added
/// dates on every bound item still waiting for its own.
pub async fn reconcile_pending_source_aliases(
    own_library: &OwnLibraryService,
    accounts: &AccountService,
    user_data: &UserDataService,
) -> Result<SourceAliasReconcileOutcome, MigrationError> {
    let scanned = super::unmatched::scanned_libraries(own_library, user_data).await?;
    let mut outcome = bind_unbound_aliases(own_library, accounts, user_data).await?;
    super::unmatched::note_tried(user_data, scanned).await?;
    let dated = apply_source_dates(own_library, user_data).await?;
    outcome.songs_dated = dated.songs;
    outcome.albums_dated = dated.albums;
    Ok(outcome)
}

async fn bind_unbound_aliases(
    own_library: &OwnLibraryService,
    accounts: &AccountService,
    user_data: &UserDataService,
) -> Result<SourceAliasReconcileOutcome, MigrationError> {
    let Some(store) = own_library.live_store() else {
        return Ok(SourceAliasReconcileOutcome::default());
    };
    if own_library.state().get().mounted == Mounted::Unproven {
        return Ok(SourceAliasReconcileOutcome::default());
    }

    let unbound = user_data
        .list_unbound_source_aliases()
        .await
        .map_err(|e| MigrationError::Failed(e.to_string()))?;
    let Some(kept) = user_data.live_store() else {
        return Ok(SourceAliasReconcileOutcome::default());
    };
    let links = kept
        .read(editions::read)
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not read the albums moved songs were in: {e}")))?;
    if unbound.is_empty() && !links.look_again {
        return Ok(SourceAliasReconcileOutcome::default());
    }
    let look_again = links.look_again;

    let all_users = accounts
        .list_users()
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not verify account list for alias bind: {e}")))?;
    let mut policy = LibraryAccessPolicy::from_users(all_users);
    let still_to_come = super::library_map::libraries_still_to_come(user_data).await?;

    let (unscanned, song_sks, indexed_songs, live_albums, live_artists, homes) = store
        .read(|conn| {
            let unscanned = super::unmatched::unscanned_libraries(conn)?;
            let mut song_sks = Vec::new();
            let mut indexed_songs = Vec::new();
            let mut song_homes = Vec::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT sk, id, lib, COALESCE(rel_path, last_rel_path), title, artist, album,
                            suffix, bit_rate, CAST(ROUND(duration) AS INTEGER), tags,
                            mbz_recording_id, mbz_release_track_id, album_fk, artist_id
                     FROM song
                     WHERE rel_path IS NOT NULL AND outside_root = 0
                     ORDER BY sk ASC",
                )?;
                let mapped = stmt.query_map([], |r| {
                    let sk: i64 = r.get(0)?;
                    let id: String = r.get(1)?;
                    let library_id: i64 = r.get(2)?;
                    let rel_path = match r.get_ref(3)? {
                        rusqlite::types::ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
                        rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                        _ => String::new(),
                    };
                    let title: String = r.get(4)?;
                    let artist: String = r.get(5)?;
                    let album: String = r.get(6)?;
                    let suffix: String = r.get(7)?;
                    let bit_rate: i32 = r.get(8)?;
                    let duration_secs: i32 = r.get::<_, Option<i32>>(9)?.unwrap_or(0).max(0);
                    let tags_json: String = r.get(10)?;
                    let mbz_recording_id: Option<String> = r.get(11)?;
                    let mbz_release_track_id: Option<String> = r.get(12)?;
                    let isrcs = extract_isrcs_from_tags_json(&tags_json);
                    Ok((
                        sk,
                        IndexedSong {
                            id,
                            library_id,
                            rel_path_norm: normalize_file_path(&rel_path),
                            rel_path,
                            title_clean: clean_streaming_title(&title),
                            title,
                            artist,
                            album,
                            suffix,
                            bit_rate,
                            duration_secs,
                            isrcs,
                            mbz_recording_id: mbz_recording_id.filter(|s| !s.trim().is_empty()),
                            mbz_release_track_id: mbz_release_track_id.filter(|s| !s.trim().is_empty()),
                        },
                        SongHome {
                            album: r.get(13)?,
                            artist: r.get::<_, Option<String>>(14)?.unwrap_or_default(),
                        },
                    ))
                })?;
                for row in mapped {
                    let (sk, song, home) = row?;
                    song_sks.push(sk);
                    song_homes.push(home);
                    indexed_songs.push(song);
                }
            }

            let mut live_albums = Vec::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT ak, id, lib, name, album_artist
                     FROM album
                     WHERE missing_since IS NULL
                     ORDER BY ak ASC",
                )?;
                let mapped = stmt.query_map([], |r| {
                    Ok(LiveAlbumRow {
                        ak: r.get(0)?,
                        id: r.get(1)?,
                        lib: r.get(2)?,
                        name: r.get(3)?,
                        album_artist: r.get(4)?,
                    })
                })?;
                for row in mapped {
                    live_albums.push(row?);
                }
            }

            let mut artist_libs: HashMap<i64, Vec<i64>> = HashMap::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT DISTINCT sa.rk, s.lib
                     FROM song_artist sa
                     JOIN song s ON s.sk = sa.sk
                     WHERE s.rel_path IS NOT NULL AND s.outside_root = 0
                     UNION
                     SELECT DISTINCT a.rk, s.lib
                     FROM artist a
                     JOIN song s ON s.artist_id = a.id OR s.album_artist_id = a.id
                     WHERE s.rel_path IS NOT NULL AND s.outside_root = 0",
                )?;
                let mapped = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
                for row in mapped {
                    let (rk, lib) = row?;
                    artist_libs.entry(rk).or_default().push(lib);
                }
            }

            let mut live_artists = Vec::new();
            {
                let mut stmt = conn
                    .prepare("SELECT rk, id, name FROM artist WHERE missing_since IS NULL ORDER BY rk ASC")?;
                let mapped = stmt.query_map([], |r| {
                    let rk: i64 = r.get(0)?;
                    Ok(LiveArtistRow {
                        rk,
                        id: r.get(1)?,
                        name: r.get(2)?,
                        libs: Vec::new(),
                    })
                })?;
                for row in mapped {
                    let mut artist = row?;
                    if let Some(libs) = artist_libs.remove(&artist.rk) {
                        artist.libs = libs;
                    }
                    live_artists.push(artist);
                }
            }

            let homes = Homes {
                songs: song_homes,
                albums: editions::keys_by_id(conn, ItemType::Album)?,
                artists: editions::keys_by_id(conn, ItemType::Artist)?,
            };
            Ok((
                unscanned,
                song_sks,
                indexed_songs,
                live_albums,
                live_artists,
                homes,
            ))
        })
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not read library.db for alias bind: {e}")))?;

    if indexed_songs.is_empty() {
        return Ok(SourceAliasReconcileOutcome::default());
    }
    policy.unscanned = unscanned.into_iter().chain(still_to_come).collect();

    let plan = tokio::task::spawn_blocking(move || {
        build_match_plan(
            unbound,
            song_sks,
            indexed_songs,
            live_albums,
            live_artists,
            &links,
            &homes,
            &policy,
        )
    })
    .await
    .map_err(|e| MigrationError::Failed(format!("Alias reconciliation matcher failed: {e}")))?;

    let aliases_written =
        if !plan.song_aliases.is_empty() || !plan.album_aliases.is_empty() || !plan.artist_aliases.is_empty()
        {
            let song_aliases = plan.song_aliases;
            let album_aliases = plan.album_aliases;
            let artist_aliases = plan.artist_aliases;
            store
                .write(move |tx| {
                    let mut written = 0usize;
                    for (old_id, sk) in &song_aliases {
                        written += tx.execute(
                            "INSERT OR IGNORE INTO song_alias (id, sk)
                         SELECT ?1, ?2 WHERE NOT EXISTS (SELECT 1 FROM song WHERE id = ?1)",
                            params![old_id, sk],
                        )?;
                    }
                    for (old_id, ak) in &album_aliases {
                        written += tx.execute(
                            "INSERT OR IGNORE INTO album_alias (id, ak)
                         SELECT ?1, ?2 WHERE NOT EXISTS (SELECT 1 FROM album WHERE id = ?1)",
                            params![old_id, ak],
                        )?;
                    }
                    for (old_id, rk) in &artist_aliases {
                        written += tx.execute(
                            "INSERT OR IGNORE INTO artist_alias (id, rk)
                         SELECT ?1, ?2 WHERE NOT EXISTS (SELECT 1 FROM artist WHERE id = ?1)",
                            params![old_id, rk],
                        )?;
                    }
                    Ok(written)
                })
                .await
                .map_err(|e| MigrationError::Failed(format!("Could not write aliases to library.db: {e}")))?
        } else {
            0
        };

    let rekey = if !plan.bindings.is_empty() {
        let now_utc = user_data.now_utc_str();
        user_data
            .rekey_migrated_entities(&plan.bindings, &now_utc)
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not rekey migrated user data: {e}")))?
    } else {
        RekeyOutcome::default()
    };

    let artists: Vec<(String, String)> = plan
        .bindings
        .iter()
        .filter(|(_, kind, _, _)| *kind == ItemType::Artist)
        .map(|(_, _, old, octo)| (old.clone(), octo.clone()))
        .collect();
    if let Some(data) = user_data.db_path().parent().map(std::path::Path::to_path_buf)
        && !artists.is_empty()
    {
        tokio::task::spawn_blocking(move || super::pictures::settle(&data, &artists))
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not place the artist pictures: {e}")))?
            .map_err(|e| MigrationError::Failed(format!("Could not place the artist pictures: {e}")))?;
    }

    if look_again || !plan.corrections.is_empty() {
        let corrections = plan.corrections.clone();
        if !corrections.is_empty() {
            store
                .write(move |tx| Ok(editions::correct_library(tx, &corrections)?))
                .await
                .map_err(|e| MigrationError::Failed(format!("Could not correct moved albums: {e}")))?;
            own_library.committed();
        }
        let corrections = plan.corrections.clone();
        kept.write(move |tx| Ok(editions::correct_user_data(tx, &corrections)?))
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not correct moved albums: {e}")))?;
        if !plan.corrections.is_empty() {
            user_data.store().annotations_changed_for_everyone();
        }
    }

    Ok(SourceAliasReconcileOutcome {
        corrected: plan.corrections.len(),
        aliases_written,
        songs_bound: plan.songs_bound,
        albums_bound: plan.albums_bound,
        artists_bound: plan.artists_bound,
        rekey,
        ..Default::default()
    })
}

fn build_match_plan(
    unbound: Vec<PendingSourceAliasRecord>,
    song_sks: Vec<i64>,
    indexed_songs: Vec<IndexedSong>,
    live_albums: Vec<LiveAlbumRow>,
    live_artists: Vec<LiveArtistRow>,
    links: &Links,
    homes: &Homes,
    policy: &LibraryAccessPolicy,
) -> MatchPlan {
    let mut song_maps = SongMaps {
        by_id: HashMap::with_capacity(indexed_songs.len()),
        by_lib_and_norm_path: HashMap::new(),
        by_norm_path: HashMap::new(),
        by_lib_and_stem: HashMap::new(),
        by_stem: HashMap::new(),
    };

    for (slot, song) in indexed_songs.iter().enumerate() {
        song_maps.by_id.insert(song.id.clone(), slot);
        if !song.rel_path_norm.is_empty() {
            song_maps
                .by_lib_and_norm_path
                .entry((song.library_id, song.rel_path_norm.clone()))
                .or_default()
                .push(slot);
            song_maps
                .by_norm_path
                .entry(song.rel_path_norm.clone())
                .or_default()
                .push(slot);
            let stem = path_without_extension(&song.rel_path_norm);
            if !stem.is_empty() {
                song_maps
                    .by_lib_and_stem
                    .entry((song.library_id, stem.to_string()))
                    .or_default()
                    .push(slot);
                song_maps.by_stem.entry(stem.to_string()).or_default().push(slot);
            }
        }
    }

    let mut album_by_id: HashMap<String, usize> = HashMap::with_capacity(live_albums.len());
    let mut album_by_norm_name_and_artist: HashMap<(String, String), Vec<usize>> = HashMap::new();
    let mut album_by_norm_name_and_primary_artist: HashMap<(String, String), Vec<usize>> = HashMap::new();
    let mut album_by_norm_name: HashMap<String, Vec<usize>> = HashMap::new();

    for (slot, album) in live_albums.iter().enumerate() {
        album_by_id.insert(album.id.clone(), slot);
        let norm_name = normalize_name(&album.name);
        if !norm_name.is_empty() {
            album_by_norm_name
                .entry(norm_name.clone())
                .or_default()
                .push(slot);
            let norm_artist = normalize_name(&album.album_artist);
            if !norm_artist.is_empty() {
                album_by_norm_name_and_artist
                    .entry((norm_name.clone(), norm_artist))
                    .or_default()
                    .push(slot);
                let primary = primary_artist_token(&album.album_artist);
                if !primary.is_empty() {
                    album_by_norm_name_and_primary_artist
                        .entry((norm_name, primary))
                        .or_default()
                        .push(slot);
                }
            }
        }
    }

    let mut artist_by_id: HashMap<String, usize> = HashMap::with_capacity(live_artists.len());
    let mut artist_by_norm_name: HashMap<String, Vec<usize>> = HashMap::with_capacity(live_artists.len());
    for (slot, artist) in live_artists.iter().enumerate() {
        artist_by_id.insert(artist.id.clone(), slot);
        let norm_name = normalize_name(&artist.name);
        if !norm_name.is_empty() {
            artist_by_norm_name.entry(norm_name).or_default().push(slot);
        }
    }

    let mut song_aliases = Vec::new();
    let mut album_aliases = Vec::new();
    let mut artist_aliases = Vec::new();
    let mut bindings = Vec::new();
    let mut songs_bound = 0usize;
    let mut albums_bound = 0usize;
    let mut artists_bound = 0usize;
    let mut fallback_song_indices: Vec<usize> = Vec::new();

    for (idx, alias) in unbound.iter().enumerate() {
        match alias.item_type {
            ItemType::Song => {
                if let Some(slot) = match_song_fast(alias, &indexed_songs, &song_maps, policy) {
                    let new_id = indexed_songs[slot].id.clone();
                    if alias.source_id != new_id && !song_maps.by_id.contains_key(&alias.source_id) {
                        song_aliases.push((alias.source_id.clone(), song_sks[slot]));
                    }
                    bindings.push((
                        alias.source_kind.clone(),
                        ItemType::Song,
                        alias.source_id.clone(),
                        new_id,
                    ));
                    songs_bound += 1;
                } else if !alias.title.trim().is_empty() && !alias.artist.trim().is_empty() {
                    fallback_song_indices.push(idx);
                }
            }
            ItemType::Album | ItemType::Artist => {}
        }
    }

    if !fallback_song_indices.is_empty() {
        let mut by_source_lib: HashMap<i64, Vec<usize>> = HashMap::new();
        for alias_idx in fallback_song_indices {
            by_source_lib
                .entry(unbound[alias_idx].library_id)
                .or_default()
                .push(alias_idx);
        }
        for (source_lib, alias_indices) in by_source_lib {
            let scoped_rows: Vec<IndexedSong> = indexed_songs
                .iter()
                .filter(|song| policy.can_bind_library(source_lib, song.library_id))
                .cloned()
                .collect();
            if scoped_rows.is_empty() {
                continue;
            }
            let lib_index = MigrationLibraryIndex::from_rows(scoped_rows);
            let mut by_kind: HashMap<SourceKind, Vec<SourceTrack>> = HashMap::new();
            for alias_idx in alias_indices {
                let alias = &unbound[alias_idx];
                let kind = SourceKind::from_id(&alias.source_kind).unwrap_or(SourceKind::Navidrome);
                by_kind.entry(kind).or_default().push(SourceTrack {
                    local_idx: alias_idx,
                    file_path: (!alias.rel_path.trim().is_empty()).then(|| alias.rel_path.clone()),
                    title: alias.title.clone(),
                    artist: alias.artist.clone(),
                    album: (!alias.album.trim().is_empty()).then(|| alias.album.clone()),
                    duration_secs: alias.duration_secs,
                    ..Default::default()
                });
            }
            for (kind, tracks) in by_kind {
                let (matches, _) = lib_index.match_all(&tracks, kind, &[], None);
                for m in matches {
                    if m.tier.is_auto_matched()
                        && let Some(new_id) = m.matched_song_id
                        && let Some(&slot) = song_maps.by_id.get(&new_id)
                    {
                        let alias = &unbound[m.track_idx];
                        if !policy.can_bind_library(alias.library_id, indexed_songs[slot].library_id) {
                            continue;
                        }
                        if alias.source_id != new_id && !song_maps.by_id.contains_key(&alias.source_id) {
                            song_aliases.push((alias.source_id.clone(), song_sks[slot]));
                        }
                        bindings.push((
                            alias.source_kind.clone(),
                            ItemType::Song,
                            alias.source_id.clone(),
                            new_id,
                        ));
                        songs_bound += 1;
                    }
                }
            }
        }
    }

    let landed: HashMap<&str, &SongHome> = {
        let found: HashMap<&str, &str> = bindings
            .iter()
            .filter(|(source, _, _, _)| source == "navidrome")
            .map(|(_, _, song, octo)| (song.as_str(), octo.as_str()))
            .collect();
        links
            .songs
            .iter()
            .filter_map(|link| {
                let octo = found
                    .get(link.song.as_str())
                    .copied()
                    .or(link.octo_song.as_deref())?;
                let slot = song_maps.by_id.get(octo)?;
                Some((link.song.as_str(), &homes.songs[*slot]))
            })
            .collect()
    };
    let album_slot_of: HashMap<i64, usize> = live_albums
        .iter()
        .enumerate()
        .map(|(slot, album)| (album.ak, slot))
        .collect();
    let artist_slot_of: HashMap<i64, usize> = live_artists
        .iter()
        .enumerate()
        .map(|(slot, artist)| (artist.rk, slot))
        .collect();
    let album_votes = Votes::count(links.songs.iter().filter_map(|link| {
        let album = landed.get(link.song.as_str())?.album?;
        Some((link.album.clone(), *album_slot_of.get(&album)?))
    }));
    let artist_votes = Votes::count(links.songs.iter().filter_map(|link| {
        let home = landed.get(link.song.as_str())?;
        Some((link.artist.clone(), *artist_by_id.get(&home.artist)?))
    }));

    for alias in &unbound {
        match alias.item_type {
            ItemType::Song => {}
            ItemType::Album => {
                let by_songs = album_votes.winner(&alias.source_id, None, |_| true).filter(|_| {
                    alias.source_kind == "navidrome" && !album_by_id.contains_key(&alias.source_id)
                });
                let by_name = || {
                    match_album(
                        alias,
                        &live_albums,
                        &album_by_id,
                        &album_by_norm_name_and_artist,
                        &album_by_norm_name_and_primary_artist,
                        &album_by_norm_name,
                        policy,
                    )
                    .filter(|slot| live_albums[*slot].id == alias.source_id || !album_votes.taken(*slot))
                };
                if let Some(slot) = by_songs.or_else(by_name) {
                    let live = &live_albums[slot];
                    if alias.source_id != live.id && !album_by_id.contains_key(&alias.source_id) {
                        album_aliases.push((alias.source_id.clone(), live.ak));
                    }
                    bindings.push((
                        alias.source_kind.clone(),
                        ItemType::Album,
                        alias.source_id.clone(),
                        live.id.clone(),
                    ));
                    albums_bound += 1;
                }
            }
            ItemType::Artist => {
                if let Some(slot) = match_artist(
                    alias,
                    &live_artists,
                    &artist_by_id,
                    &artist_by_norm_name,
                    &artist_votes,
                    policy,
                ) {
                    let live = &live_artists[slot];
                    if alias.source_id != live.id && !artist_by_id.contains_key(&alias.source_id) {
                        artist_aliases.push((alias.source_id.clone(), live.rk));
                    }
                    bindings.push((
                        alias.source_kind.clone(),
                        ItemType::Artist,
                        alias.source_id.clone(),
                        live.id.clone(),
                    ));
                    artists_bound += 1;
                }
            }
        }
    }

    let mut corrections = Vec::new();
    if links.look_again || songs_bound > 0 {
        for placed in &links.placed {
            let (from_key, now, right, live_id, key) = match placed.item_type {
                ItemType::Album => {
                    if album_by_id.contains_key(&placed.source_id) {
                        continue;
                    }
                    let from_key = homes.albums.get(&placed.octo_id).copied();
                    let now = from_key.and_then(|key| album_slot_of.get(&key).copied());
                    let Some(right) = album_votes.winner(&placed.source_id, now, |_| true) else {
                        continue;
                    };
                    (
                        from_key,
                        now,
                        right,
                        &live_albums[right].id,
                        live_albums[right].ak,
                    )
                }
                ItemType::Artist => {
                    if artist_by_id.contains_key(&placed.source_id) {
                        continue;
                    }
                    let from_key = homes.artists.get(&placed.octo_id).copied();
                    let Some(now) = from_key.and_then(|key| artist_slot_of.get(&key).copied()) else {
                        continue;
                    };
                    let name = normalize_name(&live_artists[now].name);
                    let Some(right) = artist_votes.winner(&placed.source_id, Some(now), |slot| {
                        normalize_name(&live_artists[slot].name) == name
                    }) else {
                        continue;
                    };
                    (
                        from_key,
                        Some(now),
                        right,
                        &live_artists[right].id,
                        live_artists[right].rk,
                    )
                }
                ItemType::Song => continue,
            };
            if now == Some(right) {
                continue;
            }
            let from = match (placed.item_type, now) {
                (ItemType::Album, Some(slot)) => live_albums[slot].id.clone(),
                (ItemType::Artist, Some(slot)) => live_artists[slot].id.clone(),
                _ => placed.octo_id.clone(),
            };
            corrections.push(Correction {
                item_type: placed.item_type,
                source_id: placed.source_id.clone(),
                from,
                from_key,
                to: live_id.clone(),
                to_key: key,
            });
        }
    }

    MatchPlan {
        song_aliases,
        album_aliases,
        artist_aliases,
        bindings,
        songs_bound,
        albums_bound,
        artists_bound,
        corrections,
    }
}

fn match_song_fast(
    alias: &PendingSourceAliasRecord,
    rows: &[IndexedSong],
    maps: &SongMaps,
    policy: &LibraryAccessPolicy,
) -> Option<usize> {
    if let Some(&slot) = maps.by_id.get(&alias.source_id)
        && policy.can_bind_library(alias.library_id, rows[slot].library_id)
    {
        return Some(slot);
    }

    let norm_path = normalize_file_path(&alias.rel_path);
    if norm_path.is_empty() {
        return None;
    }

    if let Some(slots) = maps
        .by_lib_and_norm_path
        .get(&(alias.library_id, norm_path.clone()))
        && let Some(best) = pick_best_song(rows, slots)
    {
        return Some(best);
    }
    if let Some(slots) = maps.by_norm_path.get(&norm_path)
        && let Some(best) = pick_unique_library_best(rows, slots, alias.library_id, policy)
    {
        return Some(best);
    }

    let segments: Vec<&str> = norm_path.split('/').filter(|s| !s.is_empty()).collect();
    for strip in 1..=MAX_LEADING_STRIP_SEGMENTS {
        if strip >= segments.len() {
            break;
        }
        let tail = segments[strip..].join("/");
        if let Some(slots) = maps.by_lib_and_norm_path.get(&(alias.library_id, tail.clone()))
            && let Some(best) = pick_best_song(rows, slots)
        {
            return Some(best);
        }
        if let Some(slots) = maps.by_norm_path.get(&tail)
            && let Some(best) = pick_unique_library_best(rows, slots, alias.library_id, policy)
        {
            return Some(best);
        }
    }

    let direct_stem = path_without_extension(&norm_path);
    if !direct_stem.is_empty() {
        if let Some(slots) = maps
            .by_lib_and_stem
            .get(&(alias.library_id, direct_stem.to_string()))
            && let Some(best) = pick_best_song(rows, slots)
        {
            return Some(best);
        }
        if let Some(slots) = maps.by_stem.get(direct_stem)
            && let Some(best) = pick_unique_library_best(rows, slots, alias.library_id, policy)
        {
            return Some(best);
        }
    }

    for strip in 1..=MAX_LEADING_STRIP_SEGMENTS {
        if strip >= segments.len() {
            break;
        }
        let tail = segments[strip..].join("/");
        let tail_stem = path_without_extension(&tail);
        if tail_stem.is_empty() {
            continue;
        }
        if let Some(slots) = maps
            .by_lib_and_stem
            .get(&(alias.library_id, tail_stem.to_string()))
            && let Some(best) = pick_best_song(rows, slots)
        {
            return Some(best);
        }
        if let Some(slots) = maps.by_stem.get(tail_stem)
            && let Some(best) = pick_unique_library_best(rows, slots, alias.library_id, policy)
        {
            return Some(best);
        }
    }

    None
}

fn pick_allowed_album_slot(
    live_albums: &[LiveAlbumRow],
    slots: &[usize],
    source_lib: i64,
    policy: &LibraryAccessPolicy,
) -> Option<usize> {
    let exact: Vec<usize> = slots
        .iter()
        .copied()
        .filter(|&slot| live_albums[slot].lib == source_lib)
        .collect();
    if !exact.is_empty() {
        return (exact.len() == 1).then_some(exact[0]);
    }
    let allowed: Vec<usize> = slots
        .iter()
        .copied()
        .filter(|&slot| policy.can_bind_library(source_lib, live_albums[slot].lib))
        .collect();
    (allowed.len() == 1).then(|| allowed[0])
}

fn match_album(
    alias: &PendingSourceAliasRecord,
    live_albums: &[LiveAlbumRow],
    by_id: &HashMap<String, usize>,
    by_norm_name_and_artist: &HashMap<(String, String), Vec<usize>>,
    by_norm_name_and_primary_artist: &HashMap<(String, String), Vec<usize>>,
    by_norm_name: &HashMap<String, Vec<usize>>,
    policy: &LibraryAccessPolicy,
) -> Option<usize> {
    let pick = |slots: &Vec<usize>| pick_allowed_album_slot(live_albums, slots, alias.library_id, policy);
    if let Some(&slot) = by_id.get(&alias.source_id)
        && policy.can_bind_library(alias.library_id, live_albums[slot].lib)
    {
        return Some(slot);
    }
    let album_name = if !alias.title.trim().is_empty() {
        alias.title.as_str()
    } else {
        alias.album.as_str()
    };
    let norm_name = normalize_name(album_name);
    if norm_name.is_empty() {
        return None;
    }
    let norm_artist = normalize_name(&alias.artist);
    if !norm_artist.is_empty() {
        if let Some(slots) = by_norm_name_and_artist.get(&(norm_name.clone(), norm_artist))
            && let Some(slot) = pick(slots)
        {
            return Some(slot);
        }
        let primary = primary_artist_token(&alias.artist);
        if !primary.is_empty()
            && let Some(slots) = by_norm_name_and_primary_artist.get(&(norm_name.clone(), primary))
            && let Some(slot) = pick(slots)
        {
            return Some(slot);
        }
    }
    let no_one_artist = |artist: &str| {
        let artist = normalize_name(artist);
        artist.is_empty() || artist == normalize_name("Various Artists")
    };
    let slots = by_norm_name.get(&norm_name)?;
    if no_one_artist(&alias.artist) {
        return pick(slots);
    }
    let unnamed: Vec<usize> = slots
        .iter()
        .copied()
        .filter(|&slot| no_one_artist(&live_albums[slot].album_artist))
        .collect();
    pick(&unnamed)
}

fn artist_allowed_for_alias(artist: &LiveArtistRow, source_lib: i64, policy: &LibraryAccessPolicy) -> bool {
    if artist.libs.is_empty() {
        policy.active_user_libs.is_empty()
    } else {
        artist
            .libs
            .iter()
            .any(|&lib| policy.can_bind_library(source_lib, lib))
    }
}

fn match_artist(
    alias: &PendingSourceAliasRecord,
    live_artists: &[LiveArtistRow],
    by_id: &HashMap<String, usize>,
    by_norm_name: &HashMap<String, Vec<usize>>,
    votes: &Votes<usize>,
    policy: &LibraryAccessPolicy,
) -> Option<usize> {
    if let Some(&slot) = by_id.get(&alias.source_id)
        && artist_allowed_for_alias(&live_artists[slot], alias.library_id, policy)
    {
        return Some(slot);
    }
    let artist_name = if !alias.artist.trim().is_empty() {
        alias.artist.as_str()
    } else {
        alias.title.as_str()
    };
    let norm_name = normalize_name(artist_name);
    if norm_name.is_empty() {
        return None;
    }
    let allowed: Vec<usize> = by_norm_name
        .get(&norm_name)?
        .iter()
        .copied()
        .filter(|&slot| artist_allowed_for_alias(&live_artists[slot], alias.library_id, policy))
        .collect();
    match allowed[..] {
        [only] => Some(only),
        _ => votes.winner(&alias.source_id, None, |slot| allowed.contains(&slot)),
    }
}

fn is_lossless(suffix: &str) -> bool {
    matches!(
        suffix.to_ascii_lowercase().as_str(),
        "flac" | "alac" | "wav" | "aiff" | "aif" | "wv" | "ape" | "dsf" | "dff"
    )
}

fn song_quality_rank(song: &IndexedSong) -> (u8, i32) {
    (u8::from(is_lossless(&song.suffix)), song.bit_rate)
}

fn pick_best_song(rows: &[IndexedSong], slots: &[usize]) -> Option<usize> {
    slots
        .iter()
        .copied()
        .max_by_key(|&slot| song_quality_rank(&rows[slot]))
}

fn pick_unique_library_best(
    rows: &[IndexedSong],
    slots: &[usize],
    source_lib: i64,
    policy: &LibraryAccessPolicy,
) -> Option<usize> {
    let allowed: Vec<usize> = slots
        .iter()
        .copied()
        .filter(|&slot| policy.can_bind_library(source_lib, rows[slot].library_id))
        .collect();
    let first = *allowed.first()?;
    let lib = rows[first].library_id;
    if allowed.iter().all(|&slot| rows[slot].library_id == lib) {
        pick_best_song(rows, &allowed)
    } else {
        None
    }
}

fn normalize_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.is_ascii() {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.nfc().collect::<String>().to_lowercase().nfc().collect()
    }
}

fn primary_artist_token(raw: &str) -> String {
    let norm = normalize_name(raw);
    if norm.is_empty() {
        return norm;
    }
    let mut cut = norm.len();
    for sep in [",", "&", "feat.", " feat ", "ft.", " ft ", " featuring "] {
        if let Some(pos) = norm.find(sep) {
            cut = cut.min(pos);
        }
    }
    let head = norm[..cut].trim().trim_end_matches(['(', '[']).trim();
    if head.is_empty() { norm } else { head.to_string() }
}
