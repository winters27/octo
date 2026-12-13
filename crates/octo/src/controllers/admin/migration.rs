//! Admin REST API for migrating an existing Navidrome installation into Octo's own server:
//! - `POST /api/admin/migration/inspect`: read-only precheck returning counts, secret prompts, and rollback notes.
//! - `POST /api/admin/migration/run`: atomic idempotent import into `accounts.db`, `library.db`, and `userdata.db`.
//!   Takes optional `passwords` (`{ username: password }`) and `keepOctoPasswords` (usernames);
//!   refuses to switch to Octo mode while anyone's password can't be carried or set.
//!
//! Protected by `admin_sign_in_gate` and `admin_guard` (deny-by-default).

use std::sync::atomic::{AtomicBool, Ordering};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use octo_core::settings::ServerMode;
use serde::Serialize;
use tracing::info;

use super::plumbing::{error_json, ok};
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::admin::{AdminCaller, AdminCallerKind};
use crate::services::migration::{
    ConnectionProbeRequest, MigrationError, MigrationOptions, PasswordChoices, SourceKind,
    SourcesCatalogResponse, UniversalInspectRequest, UniversalRunRequest, Unmatched, UnmatchedSong,
    detect_local_sources, get_unmatched_csv, inspect_navidrome_move, inspect_universal, probe_connection,
    reconcile_pending_source_aliases, reconcile_unbound_tracks, run_navidrome_migration_with,
    run_universal_migration, unmatched, unmatched_songs_csv,
};

const MAX_INSPECT_BODY_BYTES: usize = 90 * 1024 * 1024;

static MIGRATION_RUNNING: AtomicBool = AtomicBool::new(false);

struct MigrationBusyGuard;
impl Drop for MigrationBusyGuard {
    fn drop(&mut self) {
        MIGRATION_RUNNING.store(false, Ordering::SeqCst);
    }
}

fn acquire_migration_guard() -> Result<MigrationBusyGuard, Box<Response>> {
    if MIGRATION_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err(Box::new(error_json(
            StatusCode::CONFLICT,
            "A migration is already in progress. Wait for it to finish before starting another.",
        )));
    }
    Ok(MigrationBusyGuard)
}

fn refuse_recovery(caller: Option<&Extension<AdminCaller>>) -> Option<Response> {
    if caller.is_some_and(|Extension(c)| c.kind == AdminCallerKind::Recovery) {
        return Some(error_json(
            StatusCode::UNAUTHORIZED,
            "Sign in with an administrator account to run migrations.",
        ));
    }
    None
}

pub fn routes() -> RouteSet {
    RouteSet::new()
        .route("/api/admin/migration/inspect", post(inspect_migration))
        .route("/api/admin/migration/run", post(run_migration))
        .route("/api/admin/migration/sources", get(list_sources))
        .route("/api/admin/migration/test-connection", post(test_connection))
        .route(
            "/api/admin/migration/universal/inspect",
            post(inspect_universal_route).layer(DefaultBodyLimit::max(MAX_INSPECT_BODY_BYTES)),
        )
        .route("/api/admin/migration/universal/run", post(run_universal_route))
        .route("/api/admin/migration/progress", get(migration_progress))
        .route("/api/admin/migration/reconcile", post(reconcile_hybrid))
        .route(
            "/api/admin/migration/unmatched.csv",
            get(download_unmatched_songs),
        )
        .route(
            "/api/admin/migration/jobs/{jobId}/unmatched.csv",
            get(download_unmatched_csv),
        )
}

fn migration_error(err: &MigrationError) -> Response {
    let status = match err {
        MigrationError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        MigrationError::UnsupportedVersion(_) => StatusCode::UNPROCESSABLE_ENTITY,
        MigrationError::OpenFailed(_) => StatusCode::BAD_REQUEST,
        MigrationError::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error_json(status, &err.to_string())
}

async fn inspect_migration(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    if let Some(resp) = refuse_recovery(caller.as_ref()) {
        return resp;
    }
    let opts: MigrationOptions = match serde_json::from_slice(&body) {
        Ok(opts) => opts,
        Err(_) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "Send JSON with a dbPath field pointing to navidrome.db.",
            );
        }
    };
    let music_folder = state.music_folder.current();
    let folder = (!music_folder.as_os_str().is_empty()).then_some(music_folder);
    match inspect_navidrome_move(state.accounts.clone(), opts, folder).await {
        Ok(preview) => ok(&preview),
        Err(err) => migration_error(&err),
    }
}

async fn run_migration(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    if let Some(resp) = refuse_recovery(caller.as_ref()) {
        return resp;
    }
    let _guard = match acquire_migration_guard() {
        Ok(g) => g,
        Err(resp) => return *resp,
    };

    let (opts, choices) = match (
        serde_json::from_slice::<MigrationOptions>(&body),
        serde_json::from_slice::<PasswordChoices>(&body),
    ) {
        (Ok(opts), Ok(choices)) => (opts, choices),
        _ => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "Send JSON with a dbPath field pointing to navidrome.db (and, optionally, passwords as { username: password } and keepOctoPasswords as a list of usernames).",
            );
        }
    };
    match run_navidrome_migration_with(&state, &opts, &choices).await {
        Ok(report) => {
            info!(
                "{} ran Navidrome migration from {} (users_created={}, annotations={}, songs_dated={}, playlists={}, switched_to_octo={})",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
                report.db_path,
                report.users_created,
                report.annotations_imported,
                report.songs_dated,
                report.playlists_imported,
                report.switched_to_octo_mode
            );
            ok(&report)
        }
        Err(err) => migration_error(&err),
    }
}

async fn list_sources(State(state): State<AppState>, caller: Option<Extension<AdminCaller>>) -> Response {
    if let Some(resp) = refuse_recovery(caller.as_ref()) {
        return resp;
    }
    let detected_paths = tokio::task::spawn_blocking(detect_local_sources)
        .await
        .unwrap_or_default();
    let library_song_count = match state.own_library.request_store().await {
        Some(store) => store
            .read(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM song WHERE rel_path IS NOT NULL AND outside_root = 0",
                    [],
                    |r| r.get::<_, i64>(0),
                )
            })
            .await
            .unwrap_or(0)
            .max(0) as usize,
        None => 0,
    };
    let users: Vec<String> = state
        .accounts
        .list_users()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|u| !u.disabled)
        .map(|u| u.username)
        .collect();
    let cur = state.settings.current();
    let resp = SourcesCatalogResponse {
        sources: SourceKind::ALL.iter().map(|k| k.descriptor()).collect(),
        detected_paths,
        own_server_mode: cur.server.mode == ServerMode::Octo,
        library_song_count,
        trickle_per_hour: cur.imports.songs_per_hour.max(1),
        users,
    };
    ok(&resp)
}

async fn test_connection(caller: Option<Extension<AdminCaller>>, body: Bytes) -> Response {
    if let Some(resp) = refuse_recovery(caller.as_ref()) {
        return resp;
    }
    let req: ConnectionProbeRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "Send JSON with sourceKind and connection details.",
            );
        }
    };
    let resp = probe_connection(&req).await;
    ok(&resp)
}

async fn inspect_universal_route(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    if let Some(resp) = refuse_recovery(caller.as_ref()) {
        return resp;
    }
    let req: UniversalInspectRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "Send JSON with sourceKind and files, url, dbPath, or serverUrl.",
            );
        }
    };
    match inspect_universal(&state, &req).await {
        Ok(resp) => ok(&resp),
        Err(err) => migration_error(&err),
    }
}

async fn run_universal_route(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    if let Some(resp) = refuse_recovery(caller.as_ref()) {
        return resp;
    }
    let _guard = match acquire_migration_guard() {
        Ok(g) => g,
        Err(resp) => return *resp,
    };
    let req: UniversalRunRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "Send JSON with sessionId and import options.",
            );
        }
    };
    match run_universal_migration(&state, &req).await {
        Ok(report) => {
            info!(
                "{} ran universal migration from {:?} (owned={}, hybrid_streaming={}, queued={}, playlists={})",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
                report.source_kind,
                report.owned_matched,
                report.streaming_hybrid_tracks,
                report.queued_to_acquire,
                report.playlists_imported + report.playlists_merged,
            );
            ok(&report)
        }
        Err(err) => migration_error(&err),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MigrationProgressPayload {
    hybrid: crate::services::user_data::HybridProgress,
    jobs: Vec<crate::services::user_data::MigrationJobRecord>,
    /// What a Navidrome move brought that Octo's library has no match for: the first songs, and
    /// how many there are of each.
    unmatched: UnmatchedPayload,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UnmatchedPayload {
    /// Octo still has to look for some of them, so the counts can change.
    looking: bool,
    song_count: usize,
    wanted_count: usize,
    missing_there_count: usize,
    album_count: usize,
    artist_count: usize,
    songs: Vec<UnmatchedSong>,
}

const UNMATCHED_SONGS_SHOWN: usize = 50;

impl From<Unmatched> for UnmatchedPayload {
    fn from(found: Unmatched) -> Self {
        UnmatchedPayload {
            looking: found.looking,
            song_count: found.songs.len(),
            wanted_count: found.songs.iter().filter(|song| song.wanted).count(),
            missing_there_count: found.songs.iter().filter(|song| song.missing_there).count(),
            album_count: found.albums,
            artist_count: found.artists,
            songs: found.songs.into_iter().take(UNMATCHED_SONGS_SHOWN).collect(),
        }
    }
}

async fn migration_progress(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
) -> Response {
    if let Some(resp) = refuse_recovery(caller.as_ref()) {
        return resp;
    }
    let hybrid = state.user_data.hybrid_progress().await.unwrap_or_default();
    let jobs = state.user_data.list_migration_jobs(10).await.unwrap_or_default();
    match unmatched(&state.user_data).await {
        Ok(found) => ok(&MigrationProgressPayload {
            hybrid,
            jobs,
            unmatched: found.into(),
        }),
        Err(err) => migration_error(&err),
    }
}

async fn download_unmatched_songs(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
) -> Response {
    if let Some(resp) = refuse_recovery(caller.as_ref()) {
        return resp;
    }
    match unmatched(&state.user_data).await {
        Ok(found) => csv_download(
            unmatched_songs_csv(&found.songs),
            "attachment; filename=\"octo-songs-without-a-match.csv\"",
        ),
        Err(err) => migration_error(&err),
    }
}

fn csv_download(csv: String, disposition: &'static str) -> Response {
    let mut resp = (StatusCode::OK, csv).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(header::CONTENT_DISPOSITION, HeaderValue::from_static(disposition));
    resp
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReconcilePayload {
    upgraded: usize,
    aliases_bound: usize,
    annotations_rekeyed: usize,
    playlists_rekeyed: usize,
    hybrid: crate::services::user_data::HybridProgress,
}

async fn reconcile_hybrid(State(state): State<AppState>, caller: Option<Extension<AdminCaller>>) -> Response {
    if let Some(resp) = refuse_recovery(caller.as_ref()) {
        return resp;
    }
    let alias_outcome =
        match reconcile_pending_source_aliases(&state.own_library, &state.accounts, &state.user_data).await {
            Ok(out) => out,
            Err(err) => return migration_error(&err),
        };
    match reconcile_unbound_tracks(&state).await {
        Ok(upgraded) => {
            let hybrid = state.user_data.hybrid_progress().await.unwrap_or_default();
            ok(&ReconcilePayload {
                upgraded,
                aliases_bound: alias_outcome.songs_bound
                    + alias_outcome.albums_bound
                    + alias_outcome.artists_bound,
                annotations_rekeyed: alias_outcome.rekey.annotations_rekeyed,
                playlists_rekeyed: alias_outcome.rekey.playlist_entries_rekeyed,
                hybrid,
            })
        }
        Err(err) => migration_error(&err),
    }
}

async fn download_unmatched_csv(
    caller: Option<Extension<AdminCaller>>,
    AxumPath(job_id): AxumPath<String>,
) -> Response {
    if let Some(resp) = refuse_recovery(caller.as_ref()) {
        return resp;
    }
    let Some(csv) = get_unmatched_csv(&job_id) else {
        return error_json(
            StatusCode::NOT_FOUND,
            "No unmatched track list found for that migration job.",
        );
    };
    csv_download(csv, "attachment; filename=\"octo-unmatched-tracks.csv\"")
}
