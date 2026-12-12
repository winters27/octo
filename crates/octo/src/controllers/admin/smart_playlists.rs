//! Admin REST API for Smart Playlists (`/api/admin/smart-playlists/*`) and per-player
//! transcoding bitrate caps (`/api/admin/player-caps/*`).
//!
//! Protected by `admin_sign_in_gate` and `admin_guard` (deny-by-default). Smart playlist rules are
//! answered as they were saved, so rules the editor has no row for (nested groups, more sort
//! keys, other fields) come back unchanged. Counts and previews run through the rules compiler,
//! with the owner's stars, ratings and plays in the owner's libraries.

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use octo_store::Store;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use super::plumbing::{error_json, ok};
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::admin::{AdminCaller, AdminCallerKind};
use crate::services::manage::catalog::items_of;
use crate::services::manage::errors::ManageError;
use crate::services::manage::paging::{ListCtx, bind_playlists};
use crate::services::manage::rules::{RuleError, RuleUse, Rules, check_use, validate};
use crate::services::manage::rules_sql::ListKind;
use crate::services::manage::service::{ManageClock, SystemClock};
use crate::services::manage::smart::{SmartRead, USES_ITSELF, duration_of, matching, matching_counted};
use crate::services::user_data::{PlaylistRecord, UserDataError};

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

#[cfg(test)]
#[path = "smart_playlists_tests.rs"]
mod smart_playlists_tests;

fn user_data_error(err: &UserDataError) -> Response {
    error_json(err.status_code(), &err.to_string())
}

fn manage_error(error: &ManageError) -> Response {
    let status = match error.code {
        10 => StatusCode::BAD_REQUEST,
        50 => StatusCode::FORBIDDEN,
        70 => StatusCode::NOT_FOUND,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    error_json(status, &error.message)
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

/// Rules from a request body, checked as a saved playlist's rules are.
fn saved_rules(value: &Value) -> Result<Rules, RuleError> {
    let rules = Rules::from_value(value)?;
    validate(&rules)?;
    check_use(&rules, RuleUse::Saved)?;
    Ok(rules)
}

/// The `library.db` the counts read: the Manage service's, else the own library's.
async fn library_store(state: &AppState) -> Option<Store> {
    let own = state.own_library.request_store().await;
    state
        .manage
        .as_ref()
        .and_then(|manage| manage.library().ok())
        .or(own)
}

fn owner_of(pl: &PlaylistRecord, fallback: &str) -> String {
    if pl.owner.trim().is_empty() {
        fallback.to_string()
    } else {
        pl.owner.clone()
    }
}

/// Binds the playlists `rules` name, as `owner` sees them, before anything is saved, the way
/// `saveSmartPlaylist` does: a playlist that is gone or can't be used, or a loop through
/// another smart playlist, is refused with the rule's words. With no library to read there is
/// nothing to evaluate a smart playlist against, and the rules are saved as sent.
#[allow(
    clippy::result_large_err,
    reason = "the error is the answer itself, sent at once"
)]
async fn check_bound(
    state: &AppState,
    owner: &str,
    rules: &Rules,
    self_id: Option<&str>,
) -> Result<(), Response> {
    let Some(store) = library_store(state).await else {
        return Ok(());
    };
    let ctx = ListCtx {
        library: &store,
        user_data: &state.user_data,
        accounts: &state.accounts,
    };
    match bind_playlists(ctx, owner, rules, self_id, None, SystemClock.now_ms()).await {
        Ok(_) => Ok(()),
        Err(error) => Err(manage_error(&ManageError::from(error))),
    }
}

fn read_for<'a>(state: &'a AppState, store: &'a Store, owner: &'a str) -> SmartRead<'a> {
    SmartRead {
        library: store,
        user_data: &state.user_data,
        accounts: &state.accounts,
        owner,
        viewer_libs: None,
        clean_only: false,
        unrated_is_explicit: false,
        now_ms: SystemClock.now_ms(),
    }
}

/// One smart playlist for the list and the editor: the rules exactly as saved, and the songs they
/// hold now. Rules that can't be run show `problem` with the reason and a count of 0.
async fn smart_playlist_summary_json(state: &AppState, pl: &PlaylistRecord, owner: &str) -> Value {
    let stored = pl
        .rules_json
        .as_deref()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .unwrap_or(Value::Null);
    let mut summary = json!({
        "id": pl.id,
        "owner": pl.owner,
        "name": pl.name,
        "comment": pl.comment,
        "public": pl.public,
        "rules": stored,
        "songCount": 0,
        "duration": 0,
        "createdUtc": pl.created_utc,
        "updatedUtc": pl.updated_utc,
    });
    let counted = match (library_store(state).await, pl.rules()) {
        (Some(store), Some(Ok(rules))) => {
            match matching(&read_for(state, &store, owner), &rules, Some(&pl.id)).await {
                Ok(songs) => {
                    let keys = songs.iter().map(|(sk, _)| *sk).collect();
                    duration_of(&store, keys)
                        .await
                        .map(|duration| (songs.len(), duration))
                }
                Err(error) => Err(error),
            }
        }
        (_, Some(Err(error))) => Err(ManageError::from(error)),
        _ => Ok((0, 0)),
    };
    match counted {
        Ok((count, duration)) => {
            summary["songCount"] = count.into();
            summary["duration"] = duration.into();
        }
        Err(error) => {
            warn!("smart playlist {} could not be counted: {}", pl.id, error.message);
            summary["problem"] = error.message.into();
        }
    }
    summary
}

/// `GET /api/admin/smart-playlists`: lists all smart playlists with their track count and duration
/// for their owners.
async fn list_smart_playlists(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
) -> Response {
    let records = match state.user_data.list_smart_playlists().await {
        Ok(list) => list,
        Err(err) => return user_data_error(&err),
    };
    let fallback_owner = caller_owner(&state, caller.as_ref().map(|Extension(c)| c));
    let mut items = Vec::with_capacity(records.len());
    for pl in &records {
        let owner = owner_of(pl, &fallback_owner);
        items.push(smart_playlist_summary_json(&state, pl, &owner).await);
    }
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
    rules: Value,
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
    let rules = match saved_rules(&req.rules) {
        Ok(rules) => rules,
        Err(error) => return error_json(StatusCode::BAD_REQUEST, &error.message),
    };
    let owner = caller_owner(&state, caller.as_ref().map(|Extension(c)| c));
    if let Err(refused) = check_bound(&state, &owner, &rules, None).await {
        return refused;
    }
    match state
        .user_data
        .create_smart_playlist_rules(&owner, &req.name, &req.comment, req.public, &rules)
        .await
    {
        Ok(pl) => {
            info!(
                "{} created smart playlist {} ({})",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
                pl.name,
                pl.id
            );
            ok(&json!({
                "playlist": smart_playlist_summary_json(&state, &pl, &owner).await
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
    rules: Option<Value>,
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
    let rules = match req.rules.as_ref().map(saved_rules).transpose() {
        Ok(rules) => rules,
        Err(error) => return error_json(StatusCode::BAD_REQUEST, &error.message),
    };
    if let Some(rules) = &rules
        && rules.uses_playlists().iter().any(|used| used == &id)
    {
        return error_json(StatusCode::BAD_REQUEST, USES_ITSELF);
    }
    if let Some(rules) = &rules {
        // Bound as the playlist's owner sees them; a playlist that is not there is left to
        // the update below, which answers its own not found.
        let owner = match state.user_data.get_playlist(&id).await {
            Ok(Some(pl)) => Some(owner_of(
                &pl,
                &caller_owner(&state, caller.as_ref().map(|Extension(c)| c)),
            )),
            Ok(None) => None,
            Err(err) => return user_data_error(&err),
        };
        if let Some(owner) = owner
            && let Err(refused) = check_bound(&state, &owner, rules, Some(&id)).await
        {
            return refused;
        }
    }
    match state
        .user_data
        .update_smart_playlist_rules(&id, req.name, req.comment, req.public, rules.as_ref())
        .await
    {
        Ok(pl) => {
            info!(
                "{} updated smart playlist {} ({})",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
                pl.name,
                pl.id
            );
            let owner = owner_of(&pl, &caller_owner(&state, caller.as_ref().map(|Extension(c)| c)));
            ok(&json!({
                "playlist": smart_playlist_summary_json(&state, &pl, &owner).await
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
    rules: Value,
    #[serde(default)]
    username: Option<String>,
}

/// `POST /api/admin/smart-playlists/preview`: evaluates draft smart playlist rules and returns
/// `{ total, plays, songs }`: every match, how many of them the playlist plays, and up to 50
/// sample tracks.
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
    let rules = match saved_rules(&req.rules) {
        Ok(rules) => rules,
        Err(error) => return error_json(StatusCode::BAD_REQUEST, &error.message),
    };
    let username = req
        .username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| caller_owner(&state, caller.as_ref().map(|Extension(c)| c)));
    let Some(store) = library_store(&state).await else {
        return ok(&json!({ "total": 0, "plays": 0, "songs": [] }));
    };
    let (songs, matches) = match matching_counted(&read_for(&state, &store, &username), &rules, None).await {
        Ok(found) => found,
        Err(error) => return manage_error(&error),
    };
    let plays = songs.len();
    let keys: Vec<i64> = songs
        .iter()
        .take(PREVIEW_SAMPLE_LIMIT)
        .map(|(sk, _)| *sk)
        .collect();
    let ann = match state.user_data.ann_cache(&username).await {
        Ok(ann) => ann,
        Err(err) => return user_data_error(&err),
    };
    let sample = match store
        .read(move |conn| items_of(conn, ListKind::Song, &keys, &ann, false, &None))
        .await
    {
        Ok(items) => items,
        Err(error) => return manage_error(&ManageError::from(error)),
    };
    ok(&json!({ "total": matches, "plays": plays, "songs": sample }))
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
