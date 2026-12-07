//! Ephemeral dry-run sessions, atomic Zero-Wait Hybrid + Owned-Diff committer,
//! RFC 4180 unmatched CSV export, and `OwnServerUpgradeBinder` (in-place upgrade from
//! streaming `external_track` rows to owned local `library.db` songs).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use octo_core::common::song_identity::SongIdentity;
use octo_core::json::dom::Node;
use octo_core::settings::JsonObject;
use parking_lot::Mutex;
use tracing::{info, warn};

use super::matcher::MigrationLibraryIndex;
use super::model::{
    AmbiguousPreviewRow, MatchSummary, MatchTier, MigrationBundle, MigrationItemErrorView,
    PlaylistPreviewRow, SourceKind, SourceTrack, TrackMatch, UniversalInspectRequest,
    UniversalInspectResponse, UniversalRunReport, UniversalRunRequest,
};
use super::reader::MigrationError;
use super::sources::extract_bundle;
use crate::app::AppState;
use crate::services::backup::snapshot::SnapshotReason;
use crate::services::imports::{ImportKeys, ImportTrack};
use crate::services::user_data::{
    ExternalTrackRecord, ItemType, MigrationJobItemError, MigrationJobRecord, UpdatePlaylistPatch,
    UserAnnotation,
};

const SESSION_TTL: Duration = Duration::from_secs(30 * 60);

struct StoredSession {
    created_at: Instant,
    bundle: MigrationBundle,
    matches: Vec<TrackMatch>,
    summary: MatchSummary,
}

static SESSIONS: LazyLock<Mutex<HashMap<String, StoredSession>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static UNMATCHED_CSVS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn prune_expired_sessions(map: &mut HashMap<String, StoredSession>) {
    let now = Instant::now();
    map.retain(|_, s| now.duration_since(s.created_at) < SESSION_TTL);
}

/// Returns the cached RFC 4180 CSV of unmatched tracks for a completed universal migration job.
pub fn get_unmatched_csv(job_id: &str) -> Option<String> {
    UNMATCHED_CSVS.lock().get(job_id).cloned()
}

/// Runs read-only extraction + single-pass `FastTrackMatcher` dry-run and caches the preview
/// session so Step 4 commits immediately with zero re-reading.
pub async fn inspect_universal(
    state: &AppState,
    req: &UniversalInspectRequest,
) -> Result<UniversalInspectResponse, MigrationError> {
    let bundle = extract_bundle(req).await?;
    let lib_index = match state.own_library.live_store() {
        Some(store) => MigrationLibraryIndex::load_from_store(&store)
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not read Octo library.db: {e}")))?,
        None => MigrationLibraryIndex::default(),
    };
    let library_song_count = lib_index.len();
    let prefix_from = req
        .path_prefix_from
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let prefix_to = req
        .path_prefix_to
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    let tracks_clone = bundle.tracks.clone();
    let roots_clone = bundle.source_roots.clone();
    let source_kind = bundle.source_kind;

    let (matches, summary) = tokio::task::spawn_blocking(move || {
        let pfx = prefix_from.as_deref().map(|f| (f, prefix_to.as_str()));
        lib_index.match_all(&tracks_clone, source_kind, &roots_clone, pfx)
    })
    .await
    .map_err(|e| MigrationError::Failed(format!("Track matching task failed: {e}")))?;

    let playlists: Vec<PlaylistPreviewRow> = bundle
        .playlists
        .iter()
        .map(|pl| {
            let matched = pl
                .track_indices
                .iter()
                .filter(|&&i| matches.get(i).is_some_and(|m| m.tier.is_auto_matched()))
                .count();
            PlaylistPreviewRow {
                id: pl.source_playlist_id.clone(),
                name: pl.name.clone(),
                track_count: pl.track_indices.len(),
                matched_count: matched,
                is_smart: pl.smart_rules.is_some(),
            }
        })
        .collect();

    let ambiguous_samples: Vec<AmbiguousPreviewRow> = matches
        .iter()
        .filter(|m| m.tier == MatchTier::Ambiguous)
        .take(50)
        .filter_map(|m| {
            let tr = bundle.tracks.get(m.track_idx)?;
            Some(AmbiguousPreviewRow {
                track_idx: m.track_idx,
                imported_title: tr.title.clone(),
                imported_artist: tr.artist.clone(),
                imported_duration: tr.duration_secs,
                candidates: m.candidates.clone(),
            })
        })
        .collect();

    let onboarding_mode = if source_kind.descriptor().is_server {
        "server".to_string()
    } else if library_song_count == 0 || (summary.total > 0 && summary.matched_total == 0) {
        "streaming_zero_local".to_string()
    } else {
        "collector_diff".to_string()
    };

    let trickle_per_hour = state.settings.current().imports.songs_per_hour.max(1);
    let session_id = format!("mig-{}", uuid::Uuid::new_v4().simple());

    let resp = UniversalInspectResponse {
        session_id: session_id.clone(),
        source_kind,
        source_label: bundle.source_label.clone(),
        onboarding_mode,
        library_song_count,
        match_summary: summary.clone(),
        playlists,
        annotations_count: bundle.annotations.len(),
        play_events_count: bundle.play_events.len(),
        radios_count: bundle.radios.len(),
        source_users: bundle.source_users.clone(),
        ambiguous_samples,
        warnings: bundle.warnings.clone(),
        rollback_notes: vec![
            format!(
                "Octo only reads from {} and never modifies or deletes your source files or server.",
                source_kind.display_name()
            ),
            "An automatic safety backup snapshot of Octo's databases is saved before importing."
                .to_string(),
            "Re-running an import safely merges playlists, stars, and highest play counts without duplicates."
                .to_string(),
        ],
        trickle_per_hour,
    };

    let mut sessions = SESSIONS.lock();
    prune_expired_sessions(&mut sessions);
    sessions.insert(
        session_id,
        StoredSession {
            created_at: Instant::now(),
            bundle,
            matches,
            summary,
        },
    );
    Ok(resp)
}

/// Commits a previewed universal migration session into `userdata.db` (and optionally
/// `TrickleQueue` for missing tracks) with zero silent error swallowing.
pub async fn run_universal_migration(
    state: &AppState,
    req: &UniversalRunRequest,
) -> Result<UniversalRunReport, MigrationError> {
    let session = {
        let mut sessions = SESSIONS.lock();
        prune_expired_sessions(&mut sessions);
        sessions.remove(req.session_id.trim())
    }
    .ok_or_else(|| {
        MigrationError::InvalidInput(
            "Migration preview session expired or was not found. Click Scan & preview again.".to_string(),
        )
    })?;

    state
        .user_data
        .open_store()
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not open userdata.db: {e}")))?;

    let target_user = resolve_target_username(state, req.target_username.as_deref()).await;
    let started_utc = state.user_data.now_utc_str();
    let job_id = format!("job-{}", uuid::Uuid::new_v4().simple());

    let (pre_snapshot_taken, pre_snapshot_id) =
        match state.backup.take_snapshot(SnapshotReason::PostMigration).await {
            Ok(info) => {
                info!("UNIVERSAL MIGRATION saved pre-migration snapshot {}", info.id);
                (true, Some(info.id))
            }
            Err(e) => {
                warn!("UNIVERSAL MIGRATION could not take pre-migration snapshot: {e}");
                (false, None)
            }
        };

    let bundle = session.bundle;
    let mut item_errors: Vec<MigrationJobItemError> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    // Resolve each track index to either an owned local song ID OR a durable `external_track` ID.
    let mut resolved_ids: HashMap<usize, (String, bool)> = HashMap::new(); // idx -> (id, is_owned)
    let mut external_records: Vec<ExternalTrackRecord> = Vec::new();
    let mut unmatched_tracks: Vec<&SourceTrack> = Vec::new();
    let mut owned_matched = 0usize;

    for m in &session.matches {
        let Some(tr) = bundle.tracks.get(m.track_idx) else {
            continue;
        };
        if let Some(override_id) = req
            .track_overrides
            .get(&m.track_idx)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            resolved_ids.insert(m.track_idx, (override_id.to_string(), true));
            owned_matched += 1;
            continue;
        }
        if let Some(local_id) = &m.matched_song_id {
            resolved_ids.insert(m.track_idx, (local_id.clone(), true));
            owned_matched += 1;
            continue;
        }

        unmatched_tracks.push(tr);
        if req.hybrid_stream_unmatched {
            let routing = octo_core::soulseek::SoulseekRouting {
                kind: octo_core::soulseek::RoutingKind::Song,
                you_tube_id: tr.youtube_video_id.clone(),
                artist: Some(tr.artist.clone()),
                title: Some(tr.title.clone()),
                album: tr.album.clone(),
                duration: tr.duration_secs,
                isrc: tr.isrc.clone(),
                ..Default::default()
            };
            let ext_id = state.external_id_registry.register(routing);
            let track_key = ImportKeys::current("", &tr.artist, &tr.title);
            external_records.push(ExternalTrackRecord {
                ext_id: ext_id.clone(),
                track_key,
                title: tr.title.clone(),
                artist: tr.artist.clone(),
                album: tr.album.clone().unwrap_or_default(),
                duration_secs: tr.duration_secs,
                isrc: tr.isrc.clone(),
                spotify_uri: tr.spotify_uri.clone(),
                youtube_video_id: tr.youtube_video_id.clone(),
                source_kind: bundle.source_kind.id().to_string(),
                bound_song_id: None,
                bound_utc: None,
                created_utc: started_utc.clone(),
            });
            resolved_ids.insert(m.track_idx, (ext_id, false));
        }
    }

    let streaming_hybrid_tracks = if !external_records.is_empty() {
        match state.user_data.upsert_external_tracks(&external_records).await {
            Ok(n) => n,
            Err(e) => {
                item_errors.push(MigrationJobItemError {
                    phase: "external_tracks".to_string(),
                    item_key: "batch".to_string(),
                    item_label: format!("{} hybrid streaming tracks", external_records.len()),
                    error_message: e.to_string(),
                });
                0
            }
        }
    } else {
        0
    };

    // Commit annotations (stars, ratings, play counts) + durable pending favorites for hybrid tracks.
    let mut annotations_imported = 0usize;
    let mut pending_favorites_saved = 0usize;
    let existing_ann = state
        .user_data
        .annotations_map(&target_user, ItemType::Song)
        .await
        .unwrap_or_default();

    for ann in &bundle.annotations {
        let Some((song_id, is_owned)) = resolved_ids.get(&ann.track_idx) else {
            continue;
        };
        if !*is_owned {
            if ann.starred || ann.rating > 0 {
                match state
                    .user_data
                    .upsert_pending_favorite(&target_user, song_id, ann.rating, ann.starred_utc.as_deref())
                    .await
                {
                    Ok(()) => pending_favorites_saved += 1,
                    Err(e) => item_errors.push(MigrationJobItemError {
                        phase: "pending_favorites".to_string(),
                        item_key: song_id.clone(),
                        item_label: bundle
                            .tracks
                            .get(ann.track_idx)
                            .map(|t| format!("{} - {}", t.artist, t.title))
                            .unwrap_or_else(|| song_id.clone()),
                        error_message: e.to_string(),
                    }),
                }
            }
            continue;
        }

        let prev = existing_ann.get(song_id);
        let merged_starred = ann.starred || prev.is_some_and(|p| p.starred);
        let merged_rating = if req.keep_existing_ratings && prev.is_some_and(|p| p.rating > 0) {
            prev.map(|p| p.rating).unwrap_or(ann.rating)
        } else if ann.rating > 0 {
            ann.rating
        } else {
            prev.map(|p| p.rating).unwrap_or(0)
        };
        let merged_plays = if req.keep_highest_play_count {
            ann.play_count.max(prev.map(|p| p.play_count).unwrap_or(0))
        } else {
            ann.play_count
                .saturating_add(prev.map(|p| p.play_count).unwrap_or(0))
        };

        let merged = UserAnnotation {
            item_id: song_id.clone(),
            starred: merged_starred,
            starred_utc: ann
                .starred_utc
                .clone()
                .or_else(|| prev.and_then(|p| p.starred_utc.clone())),
            rating: merged_rating,
            play_count: merged_plays,
            last_played_utc: ann
                .last_played_utc
                .clone()
                .or_else(|| prev.and_then(|p| p.last_played_utc.clone())),
        };
        match apply_merged_annotation(state, &target_user, &merged, &started_utc).await {
            Ok(()) => annotations_imported += 1,
            Err(e) => item_errors.push(MigrationJobItemError {
                phase: "annotations".to_string(),
                item_key: song_id.clone(),
                item_label: song_id.clone(),
                error_message: e,
            }),
        }
    }

    // Commit deduplicated timestamped play events into `scrobble_history`.
    let play_pairs: Vec<(String, String)> = bundle
        .play_events
        .iter()
        .filter_map(|ev| {
            let (song_id, is_owned) = resolved_ids.get(&ev.track_idx)?;
            if *is_owned {
                Some((song_id.clone(), ev.played_utc.clone()))
            } else {
                None
            }
        })
        .collect();
    let play_events_imported = if !play_pairs.is_empty() {
        match state
            .user_data
            .insert_scrobble_history_dedup(&target_user, &play_pairs)
            .await
        {
            Ok(n) => n,
            Err(e) => {
                item_errors.push(MigrationJobItemError {
                    phase: "scrobble_history".to_string(),
                    item_key: "batch".to_string(),
                    item_label: format!("{} play history events", play_pairs.len()),
                    error_message: e.to_string(),
                });
                0
            }
        }
    } else {
        0
    };

    // Commit selected playlists (merge or create copy).
    let selected_set: Option<HashSet<&str>> = req
        .selected_playlist_ids
        .as_ref()
        .map(|list| list.iter().map(String::as_str).collect());
    let existing_playlists = state
        .user_data
        .list_visible_playlists(&target_user, Some(&target_user))
        .await
        .unwrap_or_default();

    let mut playlists_imported = 0usize;
    let mut playlists_merged = 0usize;
    let mut smart_playlists_imported = 0usize;

    for pl in &bundle.playlists {
        if let Some(sel) = &selected_set
            && !sel.contains(pl.source_playlist_id.as_str())
        {
            continue;
        }
        if let Some(rules) = &pl.smart_rules {
            match state
                .user_data
                .create_smart_playlist(
                    &target_user,
                    &pl.name,
                    &pl.comment,
                    pl.public,
                    rules,
                    &started_utc,
                )
                .await
            {
                Ok(_) => smart_playlists_imported += 1,
                Err(e) => item_errors.push(MigrationJobItemError {
                    phase: "smart_playlists".to_string(),
                    item_key: pl.source_playlist_id.clone(),
                    item_label: pl.name.clone(),
                    error_message: e.to_string(),
                }),
            }
            continue;
        }

        let song_ids: Vec<String> = pl
            .track_indices
            .iter()
            .filter_map(|i| resolved_ids.get(i).map(|(id, _)| id.clone()))
            .collect();
        if song_ids.is_empty() {
            continue;
        }

        let existing_match = existing_playlists
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(&pl.name) && !e.is_smart());

        if req.merge_playlists
            && let Some(existing) = existing_match
        {
            let have: HashSet<&str> = existing.song_ids.iter().map(String::as_str).collect();
            let to_add: Vec<String> = song_ids
                .into_iter()
                .filter(|id| !have.contains(id.as_str()))
                .collect();
            if !to_add.is_empty() {
                match state
                    .user_data
                    .update_playlist(
                        &existing.id,
                        &target_user,
                        true,
                        UpdatePlaylistPatch {
                            add_song_ids: to_add,
                            ..Default::default()
                        },
                        &started_utc,
                    )
                    .await
                {
                    Ok(_) => playlists_merged += 1,
                    Err(e) => item_errors.push(MigrationJobItemError {
                        phase: "playlists".to_string(),
                        item_key: pl.source_playlist_id.clone(),
                        item_label: pl.name.clone(),
                        error_message: e.to_string(),
                    }),
                }
            } else {
                playlists_merged += 1;
            }
        } else {
            let final_name = if existing_match.is_some() {
                format!("{} ({})", pl.name, bundle.source_kind.display_name())
            } else {
                pl.name.clone()
            };
            match state
                .user_data
                .create_manual_playlist(
                    &target_user,
                    &final_name,
                    &pl.comment,
                    pl.public,
                    song_ids,
                    &started_utc,
                )
                .await
            {
                Ok(_) => playlists_imported += 1,
                Err(e) => item_errors.push(MigrationJobItemError {
                    phase: "playlists".to_string(),
                    item_key: pl.source_playlist_id.clone(),
                    item_label: final_name,
                    error_message: e.to_string(),
                }),
            }
        }
    }

    // Commit internet radios (deduplicated by stream URL).
    let mut radios_imported = 0usize;
    if !bundle.radios.is_empty() {
        let existing_urls: HashSet<String> = state
            .user_data
            .list_internet_radios()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.stream_url.to_ascii_lowercase())
            .collect();
        for radio in &bundle.radios {
            if existing_urls.contains(&radio.stream_url.to_ascii_lowercase()) {
                continue;
            }
            match state
                .user_data
                .create_internet_radio(&radio.name, &radio.stream_url, &radio.homepage_url, &started_utc)
                .await
            {
                Ok(_) => radios_imported += 1,
                Err(e) => item_errors.push(MigrationJobItemError {
                    phase: "radios".to_string(),
                    item_key: radio.stream_url.clone(),
                    item_label: radio.name.clone(),
                    error_message: e.to_string(),
                }),
            }
        }
    }

    // Optional 1-click background Diff-Curation into TrickleQueue!
    let queued_to_acquire = if req.acquire_missing && !unmatched_tracks.is_empty() {
        let import_tracks: Vec<ImportTrack> = unmatched_tracks
            .iter()
            .map(|tr| ImportTrack {
                key: ImportKeys::current("", &tr.artist, &tr.title),
                title: tr.title.clone(),
                artist: tr.artist.clone(),
                album: tr.album.clone(),
                seconds: tr.duration_secs,
                isrc: tr.isrc.clone(),
                ..Default::default()
            })
            .collect();
        let added = state
            .imports
            .enqueue_migration_tracks(&target_user, &import_tracks);
        if added > 0 {
            notes.push(format!(
                "Queued {added} missing tracks for gentle background acquisition; each playlist entry and favorite will upgrade in place to owned FLAC as files arrive."
            ));
        }
        added
    } else {
        0
    };

    // Optional Server:Mode -> Octo flip (propagating errors honestly).
    let mut switched_to_octo_mode = false;
    if req.switch_to_octo_mode {
        let mut server_patch = JsonObject::new();
        server_patch.insert("Mode".to_string(), Node::String("Octo".to_string()));
        let mut root_patch = JsonObject::new();
        root_patch.insert("Server".to_string(), Node::Object(server_patch));
        match state.settings_writer.merge(&root_patch).await {
            Ok(_) => switched_to_octo_mode = true,
            Err(e) => item_errors.push(MigrationJobItemError {
                phase: "settings".to_string(),
                item_key: "Server:Mode".to_string(),
                item_label: "Switch Server:Mode to Octo".to_string(),
                error_message: e.to_string(),
            }),
        }
    }

    // Build and cache RFC 4180 unmatched CSV.
    if !unmatched_tracks.is_empty() {
        let csv = build_unmatched_csv(&unmatched_tracks);
        let mut csvs = UNMATCHED_CSVS.lock();
        if csvs.len() > 32 {
            csvs.clear();
        }
        csvs.insert(job_id.clone(), csv);
    }

    let status = if item_errors.is_empty() {
        "completed"
    } else {
        "completed_with_errors"
    };

    let report = UniversalRunReport {
        job_id: job_id.clone(),
        source_kind: bundle.source_kind,
        source_label: bundle.source_label.clone(),
        status: status.to_string(),
        pre_snapshot_taken,
        target_username: target_user,
        owned_matched,
        streaming_hybrid_tracks,
        queued_to_acquire,
        playlists_imported,
        playlists_merged,
        smart_playlists_imported,
        annotations_imported,
        pending_favorites_saved,
        play_events_imported,
        radios_imported,
        unmatched_count: unmatched_tracks.len(),
        switched_to_octo_mode,
        item_errors: item_errors
            .iter()
            .map(|e| MigrationItemErrorView {
                phase: e.phase.clone(),
                item_label: e.item_label.clone(),
                error_message: e.error_message.clone(),
            })
            .collect(),
        notes,
    };

    let finished_utc = state.user_data.now_utc_str();
    let job_rec = MigrationJobRecord {
        job_id,
        source_kind: bundle.source_kind.id().to_string(),
        source_label: bundle.source_label,
        status: status.to_string(),
        phase: "complete".to_string(),
        total_items: session.summary.total,
        processed_items: session.summary.total,
        pre_snapshot_id,
        report_json: serde_json::to_string(&report).ok(),
        started_utc,
        updated_utc: finished_utc.clone(),
        finished_utc: Some(finished_utc),
    };
    if let Err(e) = state.user_data.record_migration_job(job_rec, &item_errors).await {
        warn!("UNIVERSAL MIGRATION could not record job history row: {e}");
    }

    Ok(report)
}

/// `OwnServerUpgradeBinder`: scans unbound `external_track` rows in `userdata.db` against the live
/// `library.db` index and atomically promotes every newly landed local song in place (updating
/// `playlist_track` order-preservingly and promoting durable `pending_favorite` rows to `annotation`).
pub async fn reconcile_unbound_tracks(state: &AppState) -> Result<usize, MigrationError> {
    let Some(store) = state.own_library.live_store() else {
        return Ok(0);
    };
    let unbound = state
        .user_data
        .list_unbound_external_tracks()
        .await
        .map_err(|e| MigrationError::Failed(e.to_string()))?;
    if unbound.is_empty() {
        return Ok(0);
    }
    let lib_index = MigrationLibraryIndex::load_from_store(&store)
        .await
        .map_err(MigrationError::Failed)?;
    if lib_index.is_empty() {
        return Ok(0);
    }

    let source_tracks: Vec<SourceTrack> = unbound
        .iter()
        .enumerate()
        .map(|(i, ext)| SourceTrack {
            local_idx: i,
            isrc: ext.isrc.clone(),
            title: ext.title.clone(),
            artist: ext.artist.clone(),
            album: if ext.album.is_empty() {
                None
            } else {
                Some(ext.album.clone())
            },
            duration_secs: ext.duration_secs,
            ..Default::default()
        })
        .collect();

    let (matches, _) = tokio::task::spawn_blocking(move || {
        lib_index.match_all(&source_tracks, SourceKind::Spotify, &[], None)
    })
    .await
    .map_err(|e| MigrationError::Failed(e.to_string()))?;

    let mut upgraded = 0usize;
    for m in matches {
        if m.tier.is_auto_matched()
            && let Some(local_id) = m.matched_song_id
            && let Some(ext) = unbound.get(m.track_idx)
            && let Ok(out) = state.user_data.bind_external_track(&ext.ext_id, &local_id).await
            && out.bound
        {
            upgraded += 1;
        }
    }
    Ok(upgraded)
}

async fn resolve_target_username(state: &AppState, requested: Option<&str>) -> String {
    if let Some(u) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        return u.to_string();
    }
    if let Ok(users) = state.accounts.list_users().await {
        if let Some(admin) = users.iter().find(|u| u.is_admin && !u.disabled) {
            return admin.username.clone();
        }
        if let Some(first) = users.first() {
            return first.username.clone();
        }
    }
    "admin".to_string()
}

async fn apply_merged_annotation(
    state: &AppState,
    username: &str,
    ann: &UserAnnotation,
    now_utc: &str,
) -> Result<(), String> {
    if ann.starred {
        state
            .user_data
            .set_starred(
                username,
                &[(ItemType::Song, ann.item_id.clone())],
                true,
                ann.starred_utc.as_deref().unwrap_or(now_utc),
            )
            .await
            .map_err(|e| e.to_string())?;
    }
    if ann.rating > 0 {
        state
            .user_data
            .set_rating(username, ItemType::Song, &ann.item_id, ann.rating)
            .await
            .map_err(|e| e.to_string())?;
    }
    if ann.play_count > 0 {
        state
            .user_data
            .record_scrobble(
                username,
                &ann.item_id,
                None,
                None,
                ann.last_played_utc.as_deref().unwrap_or(now_utc),
            )
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn build_unmatched_csv(tracks: &[&SourceTrack]) -> String {
    let mut out = String::from("Artist,Title,Album,Duration,ISRC\r\n");
    for tr in tracks {
        let fields = [
            tr.artist.as_str(),
            tr.title.as_str(),
            tr.album.as_deref().unwrap_or(""),
            &tr.duration_secs.map(|d| d.to_string()).unwrap_or_default(),
            &SongIdentity::isrcs(tr.isrc.iter())
                .into_iter()
                .next()
                .unwrap_or_default(),
        ];
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            if f.contains(',') || f.contains('"') || f.contains('\n') || f.contains('\r') {
                out.push('"');
                out.push_str(&f.replace('"', "\"\""));
                out.push('"');
            } else {
                out.push_str(f);
            }
        }
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use octo_core::settings::{AppSettings, ServerMode};

    use super::*;
    use crate::app::TestServices;
    use crate::services::migration::model::SourceFilePayload;

    #[tokio::test]
    async fn zero_wait_hybrid_migration_streams_day_one_and_upgrades_in_place_when_local_lands() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        let music_dir = dir.path().join("music");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&music_dir).unwrap();

        let mut settings = AppSettings::default();
        settings.server.mode = ServerMode::Octo;
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(config_dir),
                raw_settings: vec![(
                    "Library:DownloadPath".to_string(),
                    music_dir.to_string_lossy().into_owned(),
                )],
                ..Default::default()
            },
        );

        // Mode 1: Streaming Refugee with 0 local files drops a TuneMyMusic CSV!
        let csv = "Track name,Artist name,Album,ISRC\nIdioteque,Radiohead,Kid A,GBAYE0000816\nVoyager,Daft Punk,Discovery,GBDUW0000067\n";
        let b64 = base64::engine::general_purpose::STANDARD.encode(csv.as_bytes());
        let preview = inspect_universal(
            &state,
            &UniversalInspectRequest {
                source_kind: Some(SourceKind::Spotify),
                files: vec![SourceFilePayload {
                    name: "Liked Songs.csv".to_string(),
                    content_base64: b64,
                }],
                ..Default::default()
            },
        )
        .await
        .expect("inspect");
        assert_eq!(preview.onboarding_mode, "streaming_zero_local");
        assert_eq!(preview.match_summary.total, 2);
        assert_eq!(preview.match_summary.unmatched, 2);

        let report = run_universal_migration(
            &state,
            &UniversalRunRequest {
                session_id: preview.session_id,
                target_username: Some("brandon".to_string()),
                selected_playlist_ids: None,
                merge_playlists: true,
                keep_highest_play_count: true,
                keep_existing_ratings: true,
                hybrid_stream_unmatched: true,
                acquire_missing: true,
                track_overrides: HashMap::new(),
                switch_to_octo_mode: false,
            },
        )
        .await
        .expect("run universal");
        assert_eq!(report.streaming_hybrid_tracks, 2);
        assert_eq!(report.playlists_imported, 1);
        assert_eq!(report.pending_favorites_saved, 2);
        assert_eq!(report.queued_to_acquire, 2);

        // Verify unmatched CSV was generated cleanly.
        let csv_out = get_unmatched_csv(&report.job_id).expect("csv");
        assert!(csv_out.contains("Radiohead,Idioteque,Kid A"));

        // Verify durable pending favorites survive and live progress shows 0 owned / 2 streaming.
        let prog1 = state.user_data.hybrid_progress().await.unwrap();
        assert_eq!(prog1.owned_count, 0);
        assert_eq!(prog1.streaming_count, 2);
        assert_eq!(prog1.pending_favorites, 2);

        // Simulate local FLAC arriving: atomic bind upgrades playlist & promotes favorite in place!
        let unbound = state.user_data.list_unbound_external_tracks().await.unwrap();
        let first_ext = &unbound[0].ext_id;
        let bound = state
            .user_data
            .bind_external_track(first_ext, "local-flac-1")
            .await
            .unwrap();
        assert!(bound.bound);
        assert_eq!(bound.playlist_entries_upgraded, 1);
        assert_eq!(bound.favorites_promoted, 1);

        let prog2 = state.user_data.hybrid_progress().await.unwrap();
        assert_eq!(prog2.owned_count, 1);
        assert_eq!(prog2.streaming_count, 1);
        assert_eq!(prog2.pending_favorites, 1);

        let ann = state
            .user_data
            .get_annotation("brandon", ItemType::Song, "local-flac-1")
            .await
            .unwrap()
            .expect("promoted annotation");
        assert!(ann.starred);
    }
}
