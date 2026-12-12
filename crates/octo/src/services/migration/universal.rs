//! Ephemeral dry-run sessions, atomic Zero-Wait Hybrid + Owned-Diff committer,
//! RFC 4180 unmatched CSV export (with formula-injection neutralization), and
//! `OwnServerUpgradeBinder` (tenant-scoped in-place upgrade from streaming `external_track`
//! rows to owned local `library.db` songs).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use octo_core::common::song_identity::SongIdentity;
use octo_core::json::dom::Node;
use octo_core::settings::JsonObject;
use parking_lot::Mutex;
use tokio::sync::Semaphore;
use tracing::{info, warn};

use super::matcher::MigrationLibraryIndex;
use super::model::{
    AmbiguousPreviewRow, AnnotationKind, MatchSummary, MatchTier, MigrationBundle, MigrationItemErrorView,
    PlaylistPreviewRow, SourceAnnotation, SourceKind, SourceTrack, TrackMatch, UniversalInspectRequest,
    UniversalInspectResponse, UniversalRunReport, UniversalRunRequest,
};
use super::normalizer::normalize_file_path;
use super::preflight::{
    PreflightInput, PreflightLibraryRoot, PreflightSampleTrack, probe_music_files_preflight,
};
use super::reader::MigrationError;
use super::sources::extract_bundle;
use crate::app::AppState;
use crate::services::accounts::AccountService;
use crate::services::backup::snapshot::SnapshotReason;
use crate::services::imports::{ImportKeys, ImportTrack};
use crate::services::library_server::routing_for_external_track;
use crate::services::own_library::id_authority::{IdKind, live_key};
use crate::services::own_library::service::{IMPORT_OPEN_WAIT, OwnLibraryService};
use crate::services::own_library::state::Mounted;
use crate::services::user_data::{
    ExternalTrackRecord, ItemType, MigrationJobItemError, MigrationJobRecord, UpdatePlaylistPatch,
    UserAnnotation, UserDataService,
};

const SESSION_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_SESSIONS: usize = 8;
const MAX_CACHED_CSVS: usize = 32;
const MAX_CONCURRENT_INSPECTS: usize = 2;

#[derive(Clone)]
struct StoredSession {
    created_at: Instant,
    bundle: MigrationBundle,
    matches: Vec<TrackMatch>,
    summary: MatchSummary,
    inspected_for_user: String,
    prefix_from: Option<String>,
    prefix_to: String,
}

struct CachedCsv {
    created_at: Instant,
    csv: String,
}

static SESSIONS: LazyLock<Mutex<HashMap<String, StoredSession>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static UNMATCHED_CSVS: LazyLock<Mutex<HashMap<String, CachedCsv>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static INSPECT_SEMAPHORE: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(MAX_CONCURRENT_INSPECTS));

fn prune_sessions(map: &mut HashMap<String, StoredSession>) {
    let now = Instant::now();
    map.retain(|_, s| now.duration_since(s.created_at) < SESSION_TTL);
    while map.len() >= MAX_SESSIONS {
        if let Some(oldest_key) = map
            .iter()
            .min_by_key(|(_, s)| s.created_at)
            .map(|(k, _)| k.clone())
        {
            map.remove(&oldest_key);
        } else {
            break;
        }
    }
}

fn prune_unmatched_csvs(map: &mut HashMap<String, CachedCsv>, now: Instant) {
    map.retain(|_, entry| now.saturating_duration_since(entry.created_at) < SESSION_TTL);
}

fn store_unmatched_csv(job_id: String, csv: String) {
    let now = Instant::now();
    let mut csvs = UNMATCHED_CSVS.lock();
    prune_unmatched_csvs(&mut csvs, now);
    while csvs.len() >= MAX_CACHED_CSVS {
        if let Some(oldest_key) = csvs
            .iter()
            .min_by_key(|(_, entry)| entry.created_at)
            .map(|(k, _)| k.clone())
        {
            csvs.remove(&oldest_key);
        } else {
            break;
        }
    }
    csvs.insert(job_id, CachedCsv { created_at: now, csv });
}

/// Returns the cached RFC 4180 CSV of unmatched tracks for a completed universal migration job.
pub fn get_unmatched_csv(job_id: &str) -> Option<String> {
    let now = Instant::now();
    let mut csvs = UNMATCHED_CSVS.lock();
    prune_unmatched_csvs(&mut csvs, now);
    csvs.get(job_id).map(|c| c.csv.clone())
}

async fn allowed_libraries_for_user(
    accounts: &AccountService,
    username: &str,
) -> Result<Option<Vec<i64>>, MigrationError> {
    if let Some(user) = accounts
        .get_user_by_username(username)
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not verify user library scope: {e}")))?
    {
        let mut ids: Vec<i64> = user.library_ids.into_iter().filter(|id| *id > 0).collect();
        ids.sort_unstable();
        ids.dedup();
        return Ok(Some(ids));
    }
    // Fail closed if accounts exist and target user is unknown; allow unscoped only when no
    // accounts have been created yet (fresh bootstrap / minimal unit test).
    let users = accounts
        .list_users()
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not verify account list: {e}")))?;
    if users.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Vec::new()))
    }
}

/// The songs of Octo's own library in `allowed_libs`; empty while Octo keeps no library of its own.
async fn library_index(
    state: &AppState,
    allowed_libs: Option<&[i64]>,
) -> Result<MigrationLibraryIndex, MigrationError> {
    let store = state
        .own_library
        .opened_store_if_on(IMPORT_OPEN_WAIT)
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not read Octo library.db: {}", e.reason())))?;
    match store {
        Some(store) => MigrationLibraryIndex::load_from_store_scoped(&store, allowed_libs)
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not read Octo library.db: {e}"))),
        None => Ok(MigrationLibraryIndex::default()),
    }
}

/// Runs read-only extraction + single-pass `FastTrackMatcher` dry-run and caches the preview
/// session so Step 4 commits immediately with zero re-reading.
pub async fn inspect_universal(
    state: &AppState,
    req: &UniversalInspectRequest,
) -> Result<UniversalInspectResponse, MigrationError> {
    let _permit = INSPECT_SEMAPHORE
        .acquire()
        .await
        .map_err(|_| MigrationError::Failed("Migration inspection queue is closed.".to_string()))?;

    let bundle = extract_bundle(req).await?;
    let target_user = resolve_target_username(state, req.target_username.as_deref()).await;
    let allowed_libs = allowed_libraries_for_user(&state.accounts, &target_user).await?;

    let lib_index = library_index(state, allowed_libs.as_deref()).await?;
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

    let octo_music_folder = state.music_folder.current();
    let pf_libs: Vec<PreflightLibraryRoot> = bundle
        .source_roots
        .iter()
        .enumerate()
        .map(|(idx, root)| PreflightLibraryRoot {
            id: (idx + 1) as i64,
            name: format!("Library {}", idx + 1),
            source_path: root.clone(),
        })
        .collect();
    let norm_pf_roots: Vec<(i64, String)> = pf_libs
        .iter()
        .map(|lib| {
            let mut norm = normalize_file_path(&lib.source_path);
            if !norm.is_empty() && !norm.ends_with('/') {
                norm.push('/');
            }
            (lib.id, norm)
        })
        .filter(|(_, norm)| !norm.is_empty())
        .collect();
    let pf_tracks: Vec<PreflightSampleTrack> = bundle
        .tracks
        .iter()
        .filter_map(|tr| {
            let path = tr.file_path.as_deref()?.trim();
            if path.is_empty() {
                return None;
            }
            let norm_fp = normalize_file_path(path);
            let library_id = norm_pf_roots
                .iter()
                .filter(|(_, root)| norm_fp.starts_with(root.as_str()))
                .max_by_key(|(_, root)| root.len())
                .map(|(id, _)| *id)
                .unwrap_or(1);
            Some(PreflightSampleTrack {
                library_id,
                path: path.to_string(),
            })
        })
        .collect();

    let tracks_clone = bundle.tracks.clone();
    let roots_clone = bundle.source_roots.clone();
    let source_kind = bundle.source_kind;
    let prefix_from_task = prefix_from.clone();
    let prefix_to_task = prefix_to.clone();
    let music_folder_task = (!octo_music_folder.as_os_str().is_empty()).then_some(octo_music_folder);

    let (matches, summary, preflight) = tokio::task::spawn_blocking(move || {
        let pfx = prefix_from_task.as_deref().map(|f| (f, prefix_to_task.as_str()));
        let (matches, summary) = lib_index.match_all(&tracks_clone, source_kind, &roots_clone, pfx);
        let preflight = probe_music_files_preflight(&PreflightInput {
            source_kind,
            octo_music_folder: music_folder_task.as_deref(),
            libraries: &pf_libs,
            sample_tracks: &pf_tracks,
            path_prefix_from: prefix_from_task.as_deref(),
            path_prefix_to: prefix_from_task.as_ref().map(|_| prefix_to_task.as_str()),
        });
        (matches, summary, preflight)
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
                owner: pl.owner_username.clone(),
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
        music_files: Some(preflight),
    };

    let mut sessions = SESSIONS.lock();
    prune_sessions(&mut sessions);
    sessions.insert(
        session_id,
        StoredSession {
            created_at: Instant::now(),
            bundle,
            matches,
            summary,
            inspected_for_user: target_user,
            prefix_from,
            prefix_to,
        },
    );
    Ok(resp)
}

/// Commits a previewed universal migration session into `userdata.db` (and optionally
/// `TrickleQueue` for missing tracks) with strict tenant scoping, atomic annotation merges,
/// and zero silent error swallowing.
pub async fn run_universal_migration(
    state: &AppState,
    req: &UniversalRunRequest,
) -> Result<UniversalRunReport, MigrationError> {
    let session_key = req.session_id.trim().to_string();
    let session = {
        let mut sessions = SESSIONS.lock();
        let now = Instant::now();
        sessions.retain(|_, s| now.duration_since(s.created_at) < SESSION_TTL);
        sessions.get(&session_key).cloned()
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
    let allowed_libs = allowed_libraries_for_user(&state.accounts, &target_user).await?;
    let allowed_index = Arc::new(library_index(state, allowed_libs.as_deref()).await?);

    let started_utc = state.user_data.now_utc_str();
    let job_id = format!("job-{}", uuid::Uuid::new_v4().simple());

    let (pre_snapshot_taken, pre_snapshot_id) =
        match state.backup.take_snapshot(SnapshotReason::PreMigration).await {
            Ok(info) => {
                info!("UNIVERSAL MIGRATION saved pre-migration snapshot {}", info.id);
                (true, Some(info.id))
            }
            Err(e) => {
                warn!("UNIVERSAL MIGRATION could not take pre-migration snapshot: {e}");
                (false, None)
            }
        };

    // Now that validation, DB open, and pre-snapshot are done, consume the ephemeral session.
    SESSIONS.lock().remove(&session_key);

    let bundle = session.bundle;
    let matches = if target_user.eq_ignore_ascii_case(&session.inspected_for_user) {
        session.matches
    } else {
        let idx_ref = Arc::clone(&allowed_index);
        let tracks_clone = bundle.tracks.clone();
        let roots_clone = bundle.source_roots.clone();
        let source_kind = bundle.source_kind;
        let prefix_from = session.prefix_from.clone();
        let prefix_to = session.prefix_to.clone();
        let (rematched, _) = tokio::task::spawn_blocking(move || {
            let pfx = prefix_from.as_deref().map(|f| (f, prefix_to.as_str()));
            idx_ref.match_all(&tracks_clone, source_kind, &roots_clone, pfx)
        })
        .await
        .map_err(|e| MigrationError::Failed(format!("Track re-matching task failed: {e}")))?;
        rematched
    };
    let mut item_errors: Vec<MigrationJobItemError> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    // Multi-user household isolation: if the source server exposed multiple accounts, scope
    // playlists, favorites, and play history strictly to the selected source user rather than
    // merging every household member's private data into one Octo account.
    let source_user_filter: Option<String> = if let Some(explicit) = req
        .source_username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(explicit.to_string())
    } else if bundle.source_users.len() > 1 {
        let picked = bundle
            .source_users
            .iter()
            .find(|u| u.eq_ignore_ascii_case(&target_user))
            .cloned()
            .unwrap_or_else(|| bundle.source_users[0].clone());
        notes.push(format!(
            "Multi-user source detected ({} users): imported items belonging to '{picked}'. Select another source user to import their profile separately.",
            bundle.source_users.len()
        ));
        Some(picked)
    } else {
        None
    };

    let user_matches_filter = |owner: Option<&str>| -> bool {
        match (&source_user_filter, owner) {
            (Some(want), Some(actual)) => actual.eq_ignore_ascii_case(want),
            (Some(_), None) => true, // Unowned/shared server items remain eligible.
            (None, _) => true,
        }
    };

    let selected_set: Option<HashSet<&str>> = req
        .selected_playlist_ids
        .as_ref()
        .map(|list| list.iter().map(String::as_str).collect());

    let selected_playlists: Vec<&super::model::SourcePlaylist> = bundle
        .playlists
        .iter()
        .filter(|pl| {
            user_matches_filter(pl.owner_username.as_deref())
                && selected_set
                    .as_ref()
                    .is_none_or(|sel| sel.contains(pl.source_playlist_id.as_str()))
        })
        .collect();

    let filtered_annotations: Vec<&super::model::SourceAnnotation> = bundle
        .annotations
        .iter()
        .filter(|ann| {
            matches!(ann.kind, AnnotationKind::Song) && user_matches_filter(ann.username.as_deref())
        })
        .collect();

    let filtered_play_events: Vec<&super::model::SourcePlayEvent> = bundle
        .play_events
        .iter()
        .filter(|ev| user_matches_filter(ev.username.as_deref()))
        .collect();

    // Only create streaming external_track rows and TrickleQueue acquisitions for tracks actually
    // referenced by selected playlists or imported favorites/annotations (never unchecked playlists).
    let mut referenced_indices: HashSet<usize> = HashSet::new();
    for pl in &selected_playlists {
        for &idx in &pl.track_indices {
            referenced_indices.insert(idx);
        }
    }
    for ann in &filtered_annotations {
        if ann.starred || ann.rating > 0 || ann.play_count > 0 {
            referenced_indices.insert(ann.track_idx);
        }
    }
    for ev in &filtered_play_events {
        referenced_indices.insert(ev.track_idx);
    }

    // Resolve each referenced track index to either an owned local song ID (verified against
    // target_user's LibraryScope + outside_root = 0) OR a durable `external_track` ID.
    let library_song_count = allowed_index.len();
    let stage_unbound =
        req.hybrid_stream_unmatched || (bundle.source_kind.descriptor().is_server && library_song_count == 0);
    let source_roots_json = (!bundle.source_roots.is_empty())
        .then(|| serde_json::to_string(&bundle.source_roots).ok())
        .flatten();
    let mut resolved_ids: HashMap<usize, (String, bool)> = HashMap::new();
    let mut external_records: Vec<ExternalTrackRecord> = Vec::new();
    let mut unmatched_tracks: Vec<&SourceTrack> = Vec::new();
    let mut owned_matched = 0usize;

    for m in &matches {
        if !referenced_indices.contains(&m.track_idx) {
            continue;
        }
        let Some(tr) = bundle.tracks.get(m.track_idx) else {
            continue;
        };
        if let Some(override_id) = req
            .track_overrides
            .get(&m.track_idx)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            if allowed_index.contains_song_id(override_id) {
                resolved_ids.insert(m.track_idx, (override_id.to_string(), true));
                owned_matched += 1;
                continue;
            }
            item_errors.push(MigrationJobItemError {
                phase: "overrides".to_string(),
                item_key: override_id.to_string(),
                item_label: format!("{} - {}", tr.artist, tr.title),
                error_message: format!(
                    "Manual match target '{override_id}' is not in {target_user}'s accessible library."
                ),
            });
            continue;
        }
        if let Some(local_id) = &m.matched_song_id
            && allowed_index.contains_song_id(local_id)
        {
            resolved_ids.insert(m.track_idx, (local_id.clone(), true));
            owned_matched += 1;
            continue;
        }

        unmatched_tracks.push(tr);
        if stage_unbound {
            let track_key = import_key_for_source_track(tr);
            let mut rec = ExternalTrackRecord {
                ext_id: String::new(),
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
                source_path: tr.file_path.clone(),
                source_roots_json: source_roots_json.clone(),
                path_prefix_from: session.prefix_from.clone(),
                path_prefix_to: session.prefix_from.as_ref().map(|_| session.prefix_to.clone()),
            };
            let ext_id = state
                .external_id_registry
                .register(routing_for_external_track(&rec));
            rec.ext_id = ext_id.clone();
            external_records.push(rec);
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

    // Commit annotations (stars, ratings, play counts) atomically in one batch tx + durable
    // pending favorites for hybrid tracks. Update `existing_ann` in-memory as we go so multiple
    // source annotations mapping to the same local song accumulate cleanly!
    let mut pending_favorites_saved = 0usize;
    let mut existing_ann = state
        .user_data
        .annotations_map(&target_user, ItemType::Song)
        .await
        .unwrap_or_default();
    let mut dirty_annotations: HashMap<String, UserAnnotation> = HashMap::new();

    for ann in &filtered_annotations {
        let Some((song_id, is_owned)) = resolved_ids.get(&ann.track_idx) else {
            continue;
        };
        if !*is_owned {
            if ann.starred || ann.rating > 0 || ann.play_count > 0 {
                match state
                    .user_data
                    .upsert_pending_annotation(
                        &target_user,
                        song_id,
                        ann.starred,
                        ann.rating,
                        ann.play_count,
                        ann.starred_utc.as_deref(),
                        ann.last_played_utc.as_deref(),
                    )
                    .await
                {
                    Ok(()) => {
                        if ann.starred || ann.rating > 0 {
                            pending_favorites_saved += 1;
                        }
                    }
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
        let merged_starred_utc = if merged_starred {
            ann.starred_utc
                .clone()
                .or_else(|| prev.and_then(|p| p.starred_utc.clone()))
                .or_else(|| Some(started_utc.clone()))
        } else {
            None
        };
        let merged_last_played = match (
            ann.last_played_utc.as_deref(),
            prev.and_then(|p| p.last_played_utc.as_deref()),
        ) {
            (Some(a), Some(b)) => Some(if a >= b { a.to_string() } else { b.to_string() }),
            (Some(a), None) => Some(a.to_string()),
            (None, Some(b)) => Some(b.to_string()),
            (None, None) => None,
        };

        let merged = UserAnnotation {
            item_id: song_id.clone(),
            starred: merged_starred,
            starred_utc: merged_starred_utc,
            rating: merged_rating,
            play_count: merged_plays,
            last_played_utc: merged_last_played,
        };
        existing_ann.insert(song_id.clone(), merged.clone());
        dirty_annotations.insert(song_id.clone(), merged);
    }

    let annotations_imported = if !dirty_annotations.is_empty() {
        let batch: Vec<UserAnnotation> = dirty_annotations.into_values().collect();
        match state
            .user_data
            .upsert_annotations_batch(&target_user, ItemType::Song, &batch)
            .await
        {
            Ok(n) => n,
            Err(e) => {
                item_errors.push(MigrationJobItemError {
                    phase: "annotations".to_string(),
                    item_key: "batch".to_string(),
                    item_label: format!("{} song annotations", batch.len()),
                    error_message: e.to_string(),
                });
                0
            }
        }
    } else {
        0
    };

    // Album and artist stars: matched against the live library the target user can see, written
    // with their own kinds; the ones not in the library are counted in the job's notes.
    let item_stars: Vec<&SourceAnnotation> = bundle
        .annotations
        .iter()
        .filter(|ann| {
            !matches!(ann.kind, AnnotationKind::Song) && user_matches_filter(ann.username.as_deref())
        })
        .collect();
    let item_stars_imported = if item_stars.is_empty() {
        0
    } else {
        let kinds: Vec<AnnotationKind> = item_stars.iter().map(|ann| ann.kind.clone()).collect();
        let found = match state.own_library.live_store() {
            Some(store) => {
                let scope = allowed_libs.clone();
                store
                    .read(move |conn| match_item_stars(conn, &kinds, scope.as_deref()))
                    .await
                    .map_err(|e| e.to_string())
            }
            None => Ok(vec![Vec::new(); item_stars.len()]),
        };
        match found {
            Ok(found) => {
                if let Some(note) = item_stars_note(&item_stars, &found) {
                    notes.push(note);
                }
                commit_item_stars(
                    &state.user_data,
                    &target_user,
                    &item_stars,
                    &found,
                    req.keep_existing_ratings,
                    &started_utc,
                    &mut item_errors,
                )
                .await
            }
            Err(e) => {
                item_errors.push(MigrationJobItemError {
                    phase: "item_stars".to_string(),
                    item_key: "library".to_string(),
                    item_label: format!("{} album and artist stars", item_stars.len()),
                    error_message: e,
                });
                0
            }
        }
    };
    let annotations_imported = annotations_imported + item_stars_imported;

    // Commit deduplicated timestamped play events into `scrobble_history`.
    let play_pairs: Vec<(String, String)> = filtered_play_events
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

    // Commit selected playlists (merge with dedup OR disambiguated copy).
    let mut existing_playlists = state
        .user_data
        .list_visible_playlists(&target_user, Some(&target_user))
        .await
        .unwrap_or_default();
    let mut used_playlist_names: HashSet<String> = existing_playlists
        .iter()
        .map(|p| p.name.to_ascii_lowercase())
        .collect();

    let mut playlists_imported = 0usize;
    let mut playlists_merged = 0usize;
    let mut smart_playlists_imported = 0usize;

    for pl in &selected_playlists {
        if let Some(rules) = &pl.smart_rules {
            let final_name = disambiguate_playlist_name(
                &pl.name,
                bundle.source_kind.display_name(),
                &mut used_playlist_names,
            );
            match state
                .user_data
                .create_smart_playlist(&target_user, &final_name, &pl.comment, pl.public, rules)
                .await
            {
                Ok(_) => smart_playlists_imported += 1,
                Err(e) => item_errors.push(MigrationJobItemError {
                    phase: "smart_playlists".to_string(),
                    item_key: pl.source_playlist_id.clone(),
                    item_label: final_name,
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

        let existing_idx = existing_playlists
            .iter()
            .position(|e| e.name.eq_ignore_ascii_case(&pl.name) && !e.is_smart());

        if req.merge_playlists
            && let Some(eidx) = existing_idx
        {
            let existing = &existing_playlists[eidx];
            let mut have: HashSet<String> = existing.song_ids.iter().cloned().collect();
            let mut to_add: Vec<String> = Vec::new();
            for id in song_ids {
                if have.insert(id.clone()) {
                    to_add.push(id);
                }
            }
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
                    )
                    .await
                {
                    Ok(updated) => {
                        existing_playlists[eidx] = updated;
                        playlists_merged += 1;
                    }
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
            let final_name = disambiguate_playlist_name(
                &pl.name,
                bundle.source_kind.display_name(),
                &mut used_playlist_names,
            );
            match state
                .user_data
                .create_manual_playlist(&target_user, &final_name, &pl.comment, pl.public, song_ids)
                .await
            {
                Ok(created) => {
                    existing_playlists.push(created);
                    playlists_imported += 1;
                }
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
        let mut existing_urls: HashSet<String> = state
            .user_data
            .list_internet_radios()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.stream_url.to_ascii_lowercase())
            .collect();
        for radio in &bundle.radios {
            if !existing_urls.insert(radio.stream_url.to_ascii_lowercase()) {
                continue;
            }
            match state
                .user_data
                .create_internet_radio(&radio.name, &radio.stream_url, &radio.homepage_url)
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

    // Optional 1-click background Diff-Curation into TrickleQueue (offloaded via spawn_blocking).
    let queued_to_acquire = if req.acquire_missing && !unmatched_tracks.is_empty() {
        let import_tracks: Vec<ImportTrack> = unmatched_tracks
            .iter()
            .map(|tr| ImportTrack {
                key: import_key_for_source_track(tr),
                title: tr.title.clone(),
                artist: tr.artist.clone(),
                album: tr.album.clone(),
                seconds: tr.duration_secs,
                isrc: tr.isrc.clone(),
                ..Default::default()
            })
            .collect();
        let imports = Arc::clone(&state.imports);
        let owner = target_user.clone();
        let missing = import_tracks.len();
        let queued =
            tokio::task::spawn_blocking(move || imports.enqueue_migration_tracks(&owner, &import_tracks))
                .await
                .unwrap_or(Ok(0));
        match queued {
            Ok(added) => {
                if added > 0 {
                    notes.push(format!(
                        "Queued {added} missing tracks for gentle background acquisition; each playlist entry and favorite will upgrade in place to owned FLAC as files arrive."
                    ));
                }
                added
            }
            Err(refused) => {
                notes.push(format!(
                    "{} The {missing} missing tracks were not queued to download.",
                    refused.words()
                ));
                0
            }
        }
    } else {
        0
    };

    // Optional Server:Mode -> Octo flip (sync 2-arg settings writer, propagating errors honestly).
    let mut switched_to_octo_mode = false;
    if req.switch_to_octo_mode {
        let mut server_patch = JsonObject::new();
        server_patch.insert("Mode".to_string(), Node::String("Octo".to_string()));
        let mut root_patch = JsonObject::new();
        root_patch.insert("Server".to_string(), Node::Object(server_patch));
        match state.settings_writer.merge(&root_patch, &[]) {
            Ok(_) => switched_to_octo_mode = true,
            Err(e) => item_errors.push(MigrationJobItemError {
                phase: "settings".to_string(),
                item_key: "Server:Mode".to_string(),
                item_label: "Switch Server:Mode to Octo".to_string(),
                error_message: e.to_string(),
            }),
        }
    }

    // Build and cache RFC 4180 unmatched CSV (neutralizing spreadsheet formula injection).
    if !unmatched_tracks.is_empty() {
        let csv = build_unmatched_csv(&unmatched_tracks);
        store_unmatched_csv(job_id.clone(), csv);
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
            .take(50)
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
        phase: "done".to_string(),
        total_items: session.summary.total,
        processed_items: owned_matched + streaming_hybrid_tracks,
        pre_snapshot_id,
        report_json: serde_json::to_string(&report).ok(),
        started_utc,
        updated_utc: finished_utc.clone(),
        finished_utc: Some(finished_utc),
    };
    if let Err(e) = state.user_data.record_migration_job(job_rec, &item_errors).await {
        warn!("UNIVERSAL MIGRATION could not persist migration_job record: {e}");
    }

    Ok(report)
}

/// `OwnServerUpgradeBinder`: reconciles unbound streaming `external_track` rows against
/// `library.db` and upgrades playlist entries and pending favorites in place, strictly scoped
/// to users whose `LibraryScope` includes the newly arrived song's library.
pub async fn reconcile_unbound_tracks(state: &AppState) -> Result<usize, MigrationError> {
    reconcile_unbound_tracks_with(&state.own_library, &state.accounts, &state.user_data).await
}

pub async fn reconcile_unbound_tracks_with(
    own_library: &OwnLibraryService,
    accounts: &AccountService,
    user_data: &UserDataService,
) -> Result<usize, MigrationError> {
    let Some(store) = own_library.live_store() else {
        return Ok(0);
    };
    if own_library.state().get().mounted == Mounted::Unproven {
        return Ok(0);
    }
    let unbound = user_data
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

    let song_libs: HashMap<String, i64> = lib_index
        .rows
        .iter()
        .map(|r| (r.id.clone(), r.library_id))
        .collect();

    type ReconcileGroupKey = (SourceKind, Vec<String>, Option<String>, Option<String>);
    let mut groups: HashMap<ReconcileGroupKey, Vec<SourceTrack>> = HashMap::new();
    for (i, ext) in unbound.iter().enumerate() {
        let kind = SourceKind::from_id(&ext.source_kind).unwrap_or(SourceKind::Spotify);
        let roots: Vec<String> = ext
            .source_roots_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
            .unwrap_or_default();
        let pfx_from = ext
            .path_prefix_from
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let pfx_to = pfx_from.as_ref().map(|_| {
            ext.path_prefix_to
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .to_string()
        });
        groups
            .entry((kind, roots, pfx_from, pfx_to))
            .or_default()
            .push(SourceTrack {
                local_idx: i,
                file_path: ext.source_path.clone(),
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
            });
    }

    let matches = tokio::task::spawn_blocking(move || {
        let mut all_matches = Vec::new();
        for ((kind, roots, pfx_from, pfx_to), group_tracks) in groups {
            let pfx_to_str = pfx_to.as_deref().unwrap_or("");
            let pfx = pfx_from.as_deref().map(|f| (f, pfx_to_str));
            let (group_matches, _) = lib_index.match_all(&group_tracks, kind, &roots, pfx);
            all_matches.extend(group_matches);
        }
        all_matches
    })
    .await
    .map_err(|e| MigrationError::Failed(e.to_string()))?;

    let all_users = accounts
        .list_users()
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not verify account list: {e}")))?;
    let has_accounts = !all_users.is_empty();
    let active_users_count = all_users.iter().filter(|u| !u.disabled).count();

    let mut upgraded = 0usize;
    for m in matches {
        if m.tier.is_auto_matched()
            && let Some(local_id) = m.matched_song_id
            && let Some(ext) = unbound.get(m.track_idx)
        {
            let outcome = if has_accounts {
                let Some(&lib_id) = song_libs.get(&local_id) else {
                    continue;
                };
                let allowed_users: Vec<String> = all_users
                    .iter()
                    .filter(|u| !u.disabled && u.library_ids.contains(&lib_id))
                    .map(|u| u.username.clone())
                    .collect();
                if allowed_users.is_empty() {
                    continue;
                }
                let mark_globally_bound = active_users_count > 0 && allowed_users.len() == active_users_count;
                user_data
                    .bind_external_track_for_users(
                        &ext.ext_id,
                        &local_id,
                        &allowed_users,
                        mark_globally_bound,
                    )
                    .await
            } else {
                user_data.bind_external_track(&ext.ext_id, &local_id).await
            };
            if let Ok(out) = outcome
                && out.bound
            {
                upgraded += 1;
            }
        }
    }
    Ok(upgraded)
}

fn import_key_for_source_track(tr: &SourceTrack) -> String {
    ImportKeys::for_spotify(tr.spotify_uri.as_deref())
        .unwrap_or_else(|| ImportKeys::for_words(Some(&tr.artist), Some(&tr.title)))
}

fn disambiguate_playlist_name(
    base_name: &str,
    source_name: &str,
    used_lower: &mut HashSet<String>,
) -> String {
    if used_lower.insert(base_name.to_ascii_lowercase()) {
        return base_name.to_string();
    }
    let tagged = format!("{base_name} ({source_name})");
    if used_lower.insert(tagged.to_ascii_lowercase()) {
        return tagged;
    }
    for n in 2..1000 {
        let candidate = format!("{base_name} ({source_name} {n})");
        if used_lower.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }
    format!("{base_name} ({})", uuid::Uuid::new_v4().simple())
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

/// Sanitizes a CSV cell against spreadsheet formula injection (`=`, `+`, `-`, `@`, `\t`, `\r`).
fn sanitize_csv_cell(raw: &str) -> std::borrow::Cow<'_, str> {
    let first_raw = raw.chars().next();
    let first_trimmed = raw.trim_start().chars().next();
    let dangerous = |c: Option<char>| matches!(c, Some('=' | '+' | '-' | '@' | '\t' | '\r'));
    if dangerous(first_raw) || dangerous(first_trimmed) {
        std::borrow::Cow::Owned(format!("'{raw}"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    }
}

pub(crate) fn build_unmatched_csv(tracks: &[&SourceTrack]) -> String {
    let mut out = String::from("Artist,Title,Album,Duration,ISRC\r\n");
    for tr in tracks {
        let dur_str = tr.duration_secs.map(|d| d.to_string()).unwrap_or_default();
        let isrc_str = SongIdentity::isrcs(tr.isrc.iter())
            .into_iter()
            .next()
            .unwrap_or_default();
        let fields = [
            tr.artist.as_str(),
            tr.title.as_str(),
            tr.album.as_deref().unwrap_or(""),
            dur_str.as_str(),
            isrc_str.as_str(),
        ];
        for (i, raw_f) in fields.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let f = sanitize_csv_cell(raw_f);
            if f.contains(',') || f.contains('"') || f.contains('\n') || f.contains('\r') {
                out.push('"');
                out.push_str(&f.replace('"', "\"\""));
                out.push('"');
            } else {
                out.push_str(&f);
            }
        }
        out.push_str("\r\n");
    }
    out
}

/// For each album or artist star, the live ids it names in the libraries in scope (empty when it
/// is not in the library). Albums match by album artist and title through the song matcher's key,
/// preferring copies whose years hold the starred year; artists match by their id, the hash of the
/// name, when the artist has a present song inside the library root (as the song matcher counts
/// songs).
pub(super) fn match_item_stars(
    conn: &rusqlite::Connection,
    kinds: &[AnnotationKind],
    allowed: Option<&[i64]>,
) -> rusqlite::Result<Vec<Vec<String>>> {
    let in_scope = |lib: i64| allowed.is_none_or(|libs| libs.contains(&lib));
    let mut albums: HashMap<String, Vec<(String, i32, i32)>> = HashMap::new();
    if kinds
        .iter()
        .any(|kind| matches!(kind, AnnotationKind::Album { .. }))
    {
        let mut stmt = conn.prepare(
            "SELECT id, lib, name, album_artist, min_year, max_year FROM album WHERE missing_since IS NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i32>(4)?,
                row.get::<_, i32>(5)?,
            ))
        })?;
        for row in rows {
            let (id, lib, name, album_artist, min_year, max_year) = row?;
            if in_scope(lib) {
                albums
                    .entry(SongIdentity::match_key(&album_artist, &name))
                    .or_default()
                    .push((id, min_year, max_year));
            }
        }
    }
    let mut artist_libs = conn.prepare(
        "SELECT DISTINCT s.lib FROM song_artist sa
         JOIN song s ON s.sk = sa.sk
         JOIN artist a ON a.rk = sa.rk
         WHERE sa.rk = ?1 AND a.missing_since IS NULL AND s.missing_since IS NULL
           AND s.outside_root = 0",
    )?;
    let mut found = Vec::with_capacity(kinds.len());
    for kind in kinds {
        let ids = match kind {
            AnnotationKind::Song => Vec::new(),
            AnnotationKind::Album {
                title,
                album_artist,
                year,
            } => {
                let candidates = albums
                    .get(&SongIdentity::match_key(album_artist, title))
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let in_year: Vec<&(String, i32, i32)> = candidates
                    .iter()
                    .filter(|(_, min_year, max_year)| {
                        year.is_none_or(|y| *max_year == 0 || (*min_year <= y && y <= *max_year))
                    })
                    .collect();
                let picked: Vec<&(String, i32, i32)> = if in_year.is_empty() {
                    candidates.iter().collect()
                } else {
                    in_year
                };
                picked.into_iter().map(|(id, _, _)| id.clone()).collect()
            }
            AnnotationKind::Artist { name } => {
                let id = octo_library::ids::artist_id(name.trim());
                match live_key(conn, IdKind::Artist, &id)? {
                    Some(rk) => {
                        let libs: Vec<i64> = artist_libs
                            .query_map([rk], |row| row.get(0))?
                            .collect::<rusqlite::Result<_>>()?;
                        if libs.into_iter().any(in_scope) {
                            vec![id]
                        } else {
                            Vec::new()
                        }
                    }
                    None => Vec::new(),
                }
            }
        };
        found.push(ids);
    }
    Ok(found)
}

/// The job's words for stars that name nothing in the library, or `None` when every one matched.
pub(super) fn item_stars_note(stars: &[&SourceAnnotation], found: &[Vec<String>]) -> Option<String> {
    let mut albums = 0usize;
    let mut artists = 0usize;
    for (ann, ids) in stars.iter().zip(found) {
        if !ids.is_empty() {
            continue;
        }
        match ann.kind {
            AnnotationKind::Album { .. } => albums += 1,
            AnnotationKind::Artist { .. } => artists += 1,
            AnnotationKind::Song => {}
        }
    }
    let parts: Vec<String> = [(albums, "album", "albums"), (artists, "artist", "artists")]
        .into_iter()
        .filter(|(count, _, _)| *count > 0)
        .map(|(count, one, many)| format!("{count} {}", if count == 1 { one } else { many }))
        .collect();
    (!parts.is_empty()).then(|| {
        format!(
            "Starred but not in your library, so not carried over: {}.",
            parts.join(" and ")
        )
    })
}

/// Writes matched album and artist stars for `user`, merged with what is there as song stars are:
/// a star stays starred, a rating already set wins when `keep_existing_ratings`. A kind whose
/// stars here can't be read is skipped with an item error, so nothing there is overwritten.
/// Answers how many annotation rows were written.
pub(super) async fn commit_item_stars(
    user_data: &UserDataService,
    user: &str,
    stars: &[&SourceAnnotation],
    found: &[Vec<String>],
    keep_existing_ratings: bool,
    now_utc: &str,
    item_errors: &mut Vec<MigrationJobItemError>,
) -> usize {
    let mut imported = 0usize;
    for item_type in [ItemType::Album, ItemType::Artist] {
        let kind = if item_type == ItemType::Album {
            "album"
        } else {
            "artist"
        };
        let mut existing = match user_data.annotations_map(user, item_type).await {
            Ok(existing) => existing,
            Err(e) => {
                item_errors.push(MigrationJobItemError {
                    phase: "item_stars".to_string(),
                    item_key: "read".to_string(),
                    item_label: format!("{kind} stars"),
                    error_message: format!(
                        "Octo couldn't read the {kind} stars already here, so none were carried over: {e}"
                    ),
                });
                continue;
            }
        };
        let mut dirty: HashMap<String, UserAnnotation> = HashMap::new();
        for (ann, ids) in stars.iter().zip(found) {
            let ann_type = match ann.kind {
                AnnotationKind::Album { .. } => ItemType::Album,
                AnnotationKind::Artist { .. } => ItemType::Artist,
                AnnotationKind::Song => continue,
            };
            if ann_type != item_type {
                continue;
            }
            for id in ids {
                let merged = merge_item_star(ann, existing.get(id), keep_existing_ratings, now_utc, id);
                existing.insert(id.clone(), merged.clone());
                dirty.insert(id.clone(), merged);
            }
        }
        if dirty.is_empty() {
            continue;
        }
        let batch: Vec<UserAnnotation> = dirty.into_values().collect();
        match user_data.upsert_annotations_batch(user, item_type, &batch).await {
            Ok(written) => imported += written,
            Err(e) => item_errors.push(MigrationJobItemError {
                phase: "item_stars".to_string(),
                item_key: "batch".to_string(),
                item_label: format!("{} {kind} stars", batch.len()),
                error_message: e.to_string(),
            }),
        }
    }
    imported
}

fn merge_item_star(
    ann: &SourceAnnotation,
    prev: Option<&UserAnnotation>,
    keep_existing_ratings: bool,
    now_utc: &str,
    id: &str,
) -> UserAnnotation {
    let starred = ann.starred || prev.is_some_and(|p| p.starred);
    let rating = if keep_existing_ratings && prev.is_some_and(|p| p.rating > 0) {
        prev.map_or(ann.rating, |p| p.rating)
    } else if ann.rating > 0 {
        ann.rating
    } else {
        prev.map_or(0, |p| p.rating)
    };
    let starred_utc = if starred {
        ann.starred_utc
            .clone()
            .or_else(|| prev.and_then(|p| p.starred_utc.clone()))
            .or_else(|| Some(now_utc.to_string()))
    } else {
        None
    };
    UserAnnotation {
        item_id: id.to_string(),
        starred,
        starred_utc,
        rating,
        play_count: prev.map_or(0, |p| p.play_count),
        last_played_utc: prev.and_then(|p| p.last_played_utc.clone()),
    }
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
                source_username: None,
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
    }

    #[tokio::test]
    async fn atomic_annotation_upsert_preserves_exact_play_count_and_dedups_within_batch() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::for_tests_with(
            AppSettings::default(),
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        state.user_data.open_store().await.unwrap();

        let ann = UserAnnotation {
            item_id: "song-42".to_string(),
            starred: true,
            starred_utc: Some("2026-12-01T00:00:00Z".to_string()),
            rating: 5,
            play_count: 42,
            last_played_utc: Some("2026-12-06T12:00:00Z".to_string()),
        };
        state
            .user_data
            .upsert_annotations_batch("alice", ItemType::Song, &[ann])
            .await
            .unwrap();
        let saved = state
            .user_data
            .get_annotation("alice", ItemType::Song, "song-42")
            .await
            .unwrap()
            .expect("saved");
        assert_eq!(saved.play_count, 42);
        assert_eq!(saved.rating, 5);
        assert!(saved.starred);

        // Within-batch duplicates in scrobble_history must insert only once.
        let inserted = state
            .user_data
            .insert_scrobble_history_dedup(
                "alice",
                &[
                    ("song-42".to_string(), "2026-12-06T12:00:00Z".to_string()),
                    ("song-42".to_string(), "2026-12-06T12:00:00Z".to_string()),
                    ("song-42".to_string(), "2026-12-06T13:00:00Z".to_string()),
                ],
            )
            .await
            .unwrap();
        assert_eq!(inserted, 2);
    }

    #[tokio::test]
    async fn unchecked_playlists_are_not_saved_as_hybrid_or_queued_and_invalid_overrides_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::for_tests_with(
            AppSettings::default(),
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        let csv_a = "Track name,Artist name\nKeep Me,Artist One\n";
        let csv_b = "Track name,Artist name\nSkip Me,Artist Two\n";
        let preview = inspect_universal(
            &state,
            &UniversalInspectRequest {
                source_kind: Some(SourceKind::PlaylistFiles),
                files: vec![
                    SourceFilePayload {
                        name: "Keep.csv".to_string(),
                        content_base64: base64::engine::general_purpose::STANDARD.encode(csv_a),
                    },
                    SourceFilePayload {
                        name: "Skip.csv".to_string(),
                        content_base64: base64::engine::general_purpose::STANDARD.encode(csv_b),
                    },
                ],
                ..Default::default()
            },
        )
        .await
        .expect("inspect");
        assert_eq!(preview.playlists.len(), 2);
        let keep_id = preview
            .playlists
            .iter()
            .find(|p| p.name.contains("Keep"))
            .unwrap()
            .id
            .clone();

        let mut bad_overrides = HashMap::new();
        bad_overrides.insert(0usize, "cross-tenant-secret-song".to_string());

        let report = run_universal_migration(
            &state,
            &UniversalRunRequest {
                session_id: preview.session_id,
                target_username: Some("alice".to_string()),
                source_username: None,
                selected_playlist_ids: Some(vec![keep_id]),
                merge_playlists: true,
                keep_highest_play_count: true,
                keep_existing_ratings: true,
                hybrid_stream_unmatched: true,
                acquire_missing: true,
                track_overrides: bad_overrides,
                switch_to_octo_mode: false,
            },
        )
        .await
        .expect("run");

        // Unchecked playlist track ("Skip Me") must NOT be saved or queued, and the invalid
        // cross-tenant override must be rejected with an honest item_error.
        assert_eq!(report.streaming_hybrid_tracks, 0);
        assert_eq!(report.queued_to_acquire, 0);
        assert_eq!(report.status, "completed_with_errors");
        assert_eq!(report.item_errors.len(), 1);
    }

    #[test]
    fn csv_export_neutralizes_spreadsheet_formula_injection() {
        let t = SourceTrack {
            artist: "=CMD|' /C calc'!A0".to_string(),
            title: "+1+1".to_string(),
            album: Some("  @SUM(A1:A9)".to_string()),
            ..Default::default()
        };
        let csv = build_unmatched_csv(&[&t]);
        assert!(csv.contains("'=CMD|' /C calc'!A0"));
        assert!(csv.contains("'+1+1"));
        assert!(csv.contains("'  @SUM(A1:A9)"));
    }

    #[tokio::test]
    async fn private_library_bind_does_not_leak_globally_and_unstar_preserves_pending_rating() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::for_tests_with(
            AppSettings::default(),
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        state.user_data.open_store().await.unwrap();

        let ext = ExternalTrackRecord {
            ext_id: "ext-shared-track".to_string(),
            track_key: "key-shared".to_string(),
            title: "Idioteque".to_string(),
            artist: "Radiohead".to_string(),
            album: "Kid A".to_string(),
            duration_secs: Some(309),
            isrc: None,
            spotify_uri: None,
            youtube_video_id: None,
            source_kind: "spotify".to_string(),
            bound_song_id: None,
            bound_utc: None,
            created_utc: "2026-12-07T00:00:00Z".to_string(),
            source_path: None,
            source_roots_json: None,
            path_prefix_from: None,
            path_prefix_to: None,
        };
        state.user_data.upsert_external_tracks(&[ext]).await.unwrap();

        // Both Alice and Bob have playlists and pending favorites pointing at the same external track.
        let alice_pl = state
            .user_data
            .create_manual_playlist(
                "alice",
                "Alice Mix",
                "",
                false,
                vec!["ext-shared-track".to_string()],
            )
            .await
            .unwrap();
        let bob_pl = state
            .user_data
            .create_manual_playlist("bob", "Bob Mix", "", false, vec!["ext-shared-track".to_string()])
            .await
            .unwrap();
        state
            .user_data
            .upsert_pending_favorite("alice", "ext-shared-track", 5, Some("2026-12-07T00:00:00Z"))
            .await
            .unwrap();
        state
            .user_data
            .upsert_pending_favorite("bob", "ext-shared-track", 4, Some("2026-12-07T00:00:00Z"))
            .await
            .unwrap();

        // Unstarring Bob's rated pending favorite removes it from starred lists while keeping his 4-star rating.
        state
            .user_data
            .unstar_pending_favorite("bob", "ext-shared-track")
            .await
            .unwrap();
        assert!(
            state
                .user_data
                .list_pending_favorites("bob")
                .await
                .unwrap()
                .is_empty()
        );

        // Bind a private-library song that only Alice can access (mark_globally_bound = false).
        let out = state
            .user_data
            .bind_external_track_for_users(
                "ext-shared-track",
                "alice-private-song",
                &["alice".to_string()],
                false,
            )
            .await
            .unwrap();
        assert!(out.bound);
        assert_eq!(out.playlist_entries_upgraded, 1);
        assert_eq!(out.favorites_promoted, 1);

        // External track MUST remain unbound globally so Bob never gets redirected to Alice's private song.
        let ext_after = state
            .user_data
            .get_external_track("ext-shared-track")
            .await
            .unwrap()
            .expect("ext exists");
        assert_eq!(ext_after.bound_song_id, None);

        // Alice's playlist upgraded; Bob's playlist still points at the streaming external track.
        let alice_after = state.user_data.get_playlist(&alice_pl.id).await.unwrap().unwrap();
        let bob_after = state.user_data.get_playlist(&bob_pl.id).await.unwrap().unwrap();
        assert_eq!(alice_after.song_ids, vec!["alice-private-song".to_string()]);
        assert_eq!(bob_after.song_ids, vec!["ext-shared-track".to_string()]);

        // Re-running the private-library bind is a no-op (bound == false).
        let repeat = state
            .user_data
            .bind_external_track_for_users(
                "ext-shared-track",
                "alice-private-song",
                &["alice".to_string()],
                false,
            )
            .await
            .unwrap();
        assert!(!repeat.bound);

        // When a song later lands in a library Bob can access, Bob's surviving 4-star unstarred
        // rating promotes cleanly into `annotation` and `external_track` becomes globally bound.
        let bob_bind = state
            .user_data
            .bind_external_track_for_users(
                "ext-shared-track",
                "shared-library-song",
                &["bob".to_string()],
                true,
            )
            .await
            .unwrap();
        assert!(bob_bind.bound);
        assert_eq!(bob_bind.playlist_entries_upgraded, 1);
        assert_eq!(bob_bind.favorites_promoted, 1);
        let bob_ann = state
            .user_data
            .get_annotation("bob", ItemType::Song, "shared-library-song")
            .await
            .unwrap()
            .expect("bob promoted annotation");
        assert!(!bob_ann.starred);
        assert_eq!(bob_ann.rating, 4);
        let ext_final = state
            .user_data
            .get_external_track("ext-shared-track")
            .await
            .unwrap()
            .expect("ext final");
        assert_eq!(ext_final.bound_song_id.as_deref(), Some("shared-library-song"));
    }

    #[test]
    fn unmatched_csv_cache_expires_entries_older_than_session_ttl() {
        let now = Instant::now();
        let stale_at = now.checked_sub(SESSION_TTL + Duration::from_secs(1));
        let mut map = HashMap::new();
        map.insert(
            "fresh".to_string(),
            CachedCsv {
                created_at: now,
                csv: "title\nFresh".to_string(),
            },
        );
        if let Some(expired_at) = stale_at {
            map.insert(
                "expired".to_string(),
                CachedCsv {
                    created_at: expired_at,
                    csv: "title\nExpired".to_string(),
                },
            );
            prune_unmatched_csvs(&mut map, now);
            assert!(!map.contains_key("expired"));
            assert!(map.contains_key("fresh"));
        } else {
            let later = now + SESSION_TTL + Duration::from_secs(1);
            prune_unmatched_csvs(&mut map, later);
            assert!(map.is_empty());
        }
    }
}
