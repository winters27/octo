//! Admin REST API for Smart Playlists (`/api/admin/smart-playlists/*`) and per-player
//! transcoding bitrate caps (`/api/admin/player-caps/*`).
//!
//! Protected by `admin_sign_in_gate` and `admin_guard` (deny-by-default).

use std::collections::HashMap;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::info;

use super::plumbing::{error_json, ok};
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::admin::{AdminCaller, AdminCallerKind};
use crate::services::library_server::query::{LibraryQuery, LibraryScope, SongItem};
use crate::services::user_data::{
    ItemType, PlaylistRecord, SmartPlaylistRules, UserAnnotation, UserDataError, evaluate_smart_playlist,
    validate_rules,
};

/// Maximum number of sample tracks returned by `POST /api/admin/smart-playlists/preview`.
const PREVIEW_SAMPLE_LIMIT: usize = 50;

pub fn routes() -> RouteSet {
    RouteSet::new()
        .route(
            "/api/admin/smart-playlists",
            get(list_smart_playlists).post(create_smart_playlist),
        )
        .route("/api/admin/smart-playlists/preview", post(preview_smart_playlist))
        .route(
            "/api/admin/smart-playlists/{id}",
            put(update_smart_playlist).delete(delete_smart_playlist),
        )
        .route(
            "/api/admin/player-caps",
            get(list_player_caps).put(upsert_player_cap),
        )
        .route(
            "/api/admin/player-caps/{username}/{client}",
            delete(delete_player_cap),
        )
}

fn user_data_error(err: &UserDataError) -> Response {
    error_json(err.status_code(), &err.to_string())
}

fn caller_owner(state: &AppState, caller: Option<&AdminCaller>) -> String {
    if let Some(c) = caller
        && matches!(c.kind, AdminCallerKind::Dashboard)
        && let Some(username) = c.user.as_deref()
        && !username.trim().is_empty()
    {
        return username.to_string();
    }
    state
        .accounts
        .first_active_admin_username()
        .unwrap_or_else(|| "admin".to_string())
}

async fn load_library_and_annotations(
    state: &AppState,
    username: &str,
) -> (Vec<SongItem>, HashMap<String, UserAnnotation>) {
    let songs = match state.own_library.live_store() {
        Some(store) => LibraryQuery::new(store)
            .list_all_songs(LibraryScope::All)
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let annotations = state
        .user_data
        .annotations_map(username, ItemType::Song)
        .await
        .unwrap_or_default();
    (songs, annotations)
}

fn smart_playlist_summary_json(
    pl: &PlaylistRecord,
    songs: &[SongItem],
    annotations: &HashMap<String, UserAnnotation>,
) -> Value {
    let rules = pl.parsed_rules().unwrap_or_default();
    let matched = evaluate_smart_playlist(&rules, songs, annotations);
    let duration: i64 = matched.iter().map(|s| s.duration.max(0)).sum();
    json!({
        "id": pl.id,
        "owner": pl.owner,
        "name": pl.name,
        "comment": pl.comment,
        "public": pl.public,
        "rules": rules,
        "songCount": matched.len(),
        "duration": duration,
        "createdUtc": pl.created_utc,
        "updatedUtc": pl.updated_utc,
    })
}

/// `GET /api/admin/smart-playlists`: lists all smart playlists with evaluated track count and duration.
async fn list_smart_playlists(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
) -> Response {
    let records = match state.user_data.list_smart_playlists().await {
        Ok(list) => list,
        Err(err) => return user_data_error(&err),
    };
    let fallback_owner = caller_owner(&state, caller.as_ref().map(|Extension(c)| c));
    let songs = match state.own_library.live_store() {
        Some(store) => LibraryQuery::new(store)
            .list_all_songs(LibraryScope::All)
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    };
    // Load annotations per playlist owner so each smart playlist's count reflects its owner's
    // stars/ratings/play counts rather than the viewing admin's annotations.
    let mut ann_by_owner: HashMap<String, HashMap<String, crate::services::user_data::UserAnnotation>> =
        HashMap::new();
    for pl in &records {
        let owner_key = if pl.owner.trim().is_empty() {
            fallback_owner.clone()
        } else {
            pl.owner.clone()
        };
        let norm_key = owner_key.to_ascii_lowercase();
        if let std::collections::hash_map::Entry::Vacant(entry) = ann_by_owner.entry(norm_key) {
            let map = state
                .user_data
                .annotations_map(&owner_key, ItemType::Song)
                .await
                .unwrap_or_default();
            entry.insert(map);
        }
    }
    let empty_ann = HashMap::new();
    let items: Vec<Value> = records
        .iter()
        .map(|pl| {
            let owner_key = if pl.owner.trim().is_empty() {
                fallback_owner.to_ascii_lowercase()
            } else {
                pl.owner.to_ascii_lowercase()
            };
            let anns = ann_by_owner.get(&owner_key).unwrap_or(&empty_ann);
            smart_playlist_summary_json(pl, &songs, anns)
        })
        .collect();
    ok(&json!({ "playlists": items }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateSmartPlaylistBody {
    name: String,
    #[serde(default)]
    comment: String,
    #[serde(default)]
    public: bool,
    rules: SmartPlaylistRules,
}

/// `POST /api/admin/smart-playlists`: creates a smart playlist.
async fn create_smart_playlist(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    let req: CreateSmartPlaylistBody = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return error_json(StatusCode::BAD_REQUEST, "Send JSON with name and rules fields.");
        }
    };
    let owner = caller_owner(&state, caller.as_ref().map(|Extension(c)| c));
    match state
        .user_data
        .create_smart_playlist(&owner, &req.name, &req.comment, req.public, &req.rules)
        .await
    {
        Ok(pl) => {
            info!(
                "{} created smart playlist {} ({})",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
                pl.name,
                pl.id
            );
            let (songs, annotations) = load_library_and_annotations(&state, &owner).await;
            ok(&json!({
                "playlist": smart_playlist_summary_json(&pl, &songs, &annotations)
            }))
        }
        Err(err) => user_data_error(&err),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct UpdateSmartPlaylistBody {
    name: Option<String>,
    comment: Option<String>,
    public: Option<bool>,
    rules: Option<SmartPlaylistRules>,
}

/// `PUT /api/admin/smart-playlists/{id}`: updates a smart playlist's metadata or rules.
async fn update_smart_playlist(
    State(state): State<AppState>,
    Path(id): Path<String>,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    let req: UpdateSmartPlaylistBody = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "Invalid JSON smart playlist update payload.",
            );
        }
    };
    let owner = caller_owner(&state, caller.as_ref().map(|Extension(c)| c));
    match state
        .user_data
        .update_smart_playlist(&id, req.name, req.comment, req.public, req.rules)
        .await
    {
        Ok(pl) => {
            info!(
                "{} updated smart playlist {} ({})",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
                pl.name,
                pl.id
            );
            let (songs, annotations) = load_library_and_annotations(&state, &owner).await;
            ok(&json!({
                "playlist": smart_playlist_summary_json(&pl, &songs, &annotations)
            }))
        }
        Err(err) => user_data_error(&err),
    }
}

/// `DELETE /api/admin/smart-playlists/{id}`: deletes a smart playlist.
async fn delete_smart_playlist(
    State(state): State<AppState>,
    Path(id): Path<String>,
    caller: Option<Extension<AdminCaller>>,
) -> Response {
    let owner = caller_owner(&state, caller.as_ref().map(|Extension(c)| c));
    match state.user_data.delete_playlist(&id, &owner, true).await {
        Ok(()) => {
            info!(
                "{} deleted smart playlist {id}",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c))
            );
            ok(&json!({ "ok": true }))
        }
        Err(err) => user_data_error(&err),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreviewSmartPlaylistBody {
    rules: SmartPlaylistRules,
    #[serde(default)]
    username: Option<String>,
}

/// `POST /api/admin/smart-playlists/preview`: evaluates draft smart playlist rules and returns
/// `{ total, songs }` (capped at 50 sample tracks).
async fn preview_smart_playlist(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    let req: PreviewSmartPlaylistBody = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return error_json(StatusCode::BAD_REQUEST, "Send JSON with a rules object.");
        }
    };
    if let Err(err) = validate_rules(&req.rules) {
        return user_data_error(&err);
    }
    let username = req
        .username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| caller_owner(&state, caller.as_ref().map(|Extension(c)| c)));

    let (songs, annotations) = load_library_and_annotations(&state, &username).await;
    let matched = evaluate_smart_playlist(&req.rules, &songs, &annotations);
    let total = matched.len();
    let sample: Vec<Value> = matched
        .into_iter()
        .take(PREVIEW_SAMPLE_LIMIT)
        .map(|s| {
            json!({
                "id": s.id,
                "title": s.title,
                "artist": s.artist,
                "album": s.album,
                "genre": s.genre,
                "year": s.year,
                "duration": s.duration,
                "bitRate": s.bit_rate,
                "suffix": s.suffix,
                "starred": s.starred,
                "userRating": s.user_rating,
                "playCount": s.play_count,
            })
        })
        .collect();
    ok(&json!({ "total": total, "songs": sample }))
}

// -----------------------------------------------------------------------------
// Per-player bitrate caps (`/api/admin/player-caps/*`)
// -----------------------------------------------------------------------------

/// `GET /api/admin/player-caps`: lists all configured per-player bitrate/format caps.
async fn list_player_caps(State(state): State<AppState>) -> Response {
    match state.user_data.list_player_caps().await {
        Ok(caps) => ok(&json!({ "caps": caps })),
        Err(err) => user_data_error(&err),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpsertPlayerCapBody {
    username: String,
    client_name: String,
    #[serde(default)]
    max_bit_rate: i32,
    #[serde(default)]
    format: String,
}

/// `PUT /api/admin/player-caps`: creates or updates a per-player bitrate/format cap.
async fn upsert_player_cap(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    let req: UpsertPlayerCapBody = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "Send JSON with username, clientName, maxBitRate, and optional format.",
            );
        }
    };
    match state
        .user_data
        .upsert_player_cap(&req.username, &req.client_name, req.max_bit_rate, &req.format)
        .await
    {
        Ok(cap) => {
            info!(
                "{} set player cap for {}/{} (maxBitRate={}, format='{}')",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
                cap.username,
                cap.client_name,
                cap.max_bit_rate,
                cap.format
            );
            ok(&json!({ "cap": cap }))
        }
        Err(err) => user_data_error(&err),
    }
}

/// `DELETE /api/admin/player-caps/{username}/{client}`: deletes a per-player cap.
async fn delete_player_cap(
    State(state): State<AppState>,
    Path((username, client)): Path<(String, String)>,
    caller: Option<Extension<AdminCaller>>,
) -> Response {
    match state.user_data.delete_player_cap(&username, &client).await {
        Ok(deleted) => {
            info!(
                "{} removed player cap for {username}/{client} (deleted={deleted})",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c))
            );
            ok(&json!({ "ok": true, "deleted": deleted }))
        }
        Err(err) => user_data_error(&err),
    }
}
