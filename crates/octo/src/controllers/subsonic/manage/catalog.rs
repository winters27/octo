//! The library list, bulk actions and smart playlist actions, for every signed-in person in Octo
//! mode.

use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::get;
use serde_json::Value;

use super::common::ManageCall;
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::manage::bulk::BulkAction;
use crate::services::manage::catalog::{DEFAULT_PAGE, ListAsk};
use crate::services::manage::errors::ManageError;
use crate::services::manage::paging::MAX_PAGE;
use crate::services::manage::selection::{Params, Selection, read_bool, read_kind, read_number, read_rules};
use crate::services::manage::smart::{PREVIEW_SIZE, SmartSave};

pub(super) fn routes() -> RouteSet {
    RouteSet::new()
        .subsonic("getLibraryList", get(get_library_list).post(get_library_list))
        .subsonic("libraryBulk", get(library_bulk).post(library_bulk))
        .subsonic(
            "getSmartPlaylist",
            get(get_smart_playlist).post(get_smart_playlist),
        )
        .subsonic(
            "previewSmartPlaylist",
            get(preview_smart_playlist).post(preview_smart_playlist),
        )
        .subsonic(
            "saveSmartPlaylist",
            get(save_smart_playlist).post(save_smart_playlist),
        )
        .subsonic(
            "deleteSmartPlaylist",
            get(delete_smart_playlist).post(delete_smart_playlist),
        )
}

/// `size`: `default` when not sent, at most 500.
fn page_size(call: &ManageCall, default: usize) -> Result<usize, ManageError> {
    let asked = read_number(call, "size", 1, u64::MAX)?;
    Ok(asked
        .map_or(default, |size| usize::try_from(size).unwrap_or(usize::MAX))
        .min(MAX_PAGE))
}

fn required(call: &ManageCall, name: &str) -> Result<String, ManageError> {
    call.one(name).ok_or_else(ManageError::missing)
}

async fn list_of(call: &ManageCall) -> Result<Value, ManageError> {
    let viewer = call.viewer()?;
    let ask = ListAsk {
        kind: read_kind(call)?,
        rules: call.one("rules").as_deref().map(read_rules).transpose()?,
        sort: call.one("sort"),
        cursor: call.one("cursor"),
        size: page_size(call, DEFAULT_PAGE)?,
    };
    call.service.list(&viewer, ask).await
}

async fn bulk_of(call: &ManageCall) -> Result<Value, ManageError> {
    let viewer = call.viewer()?;
    let action = BulkAction::read(call.one("action").as_deref(), call.one("playlistId"))?;
    let selection = Selection::read(call)?;
    let selection = call.service.fill_stage(&call.username, selection)?;
    call.service.bulk(&viewer, action, selection).await
}

async fn smart_of(call: &ManageCall) -> Result<Value, ManageError> {
    let viewer = call.viewer()?;
    call.service.get_smart(&viewer, &required(call, "id")?).await
}

async fn preview_of(call: &ManageCall) -> Result<Value, ManageError> {
    let viewer = call.viewer()?;
    let rules = read_rules(&required(call, "rules")?)?;
    call.service
        .preview_smart(&viewer, &rules, page_size(call, PREVIEW_SIZE)?)
        .await
}

async fn save_of(call: &ManageCall) -> Result<Value, ManageError> {
    let viewer = call.viewer()?;
    let save = SmartSave {
        id: call.one("id"),
        name: call.one("name"),
        // A sent empty comment clears it.
        comment: call.call.param("comment").map(str::to_string),
        public: read_bool(call, "public")?,
        rules: read_rules(&required(call, "rules")?)?,
    };
    call.service.save_smart(&viewer, save).await
}

async fn delete_of(call: &ManageCall) -> Result<(), ManageError> {
    let viewer = call.viewer()?;
    call.service.delete_smart(&viewer, &required(call, "id")?).await
}

pub async fn get_library_list(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::open(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    match list_of(&call).await {
        Ok(answer) => call.ok("libraryList", answer),
        Err(error) => call.err(&error),
    }
}

pub async fn library_bulk(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::open(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    match bulk_of(&call).await {
        Ok(answer) => call.ok("libraryBulk", answer),
        Err(error) => call.err(&error),
    }
}

pub async fn get_smart_playlist(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::open(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    match smart_of(&call).await {
        Ok(answer) => call.ok("smartPlaylist", answer),
        Err(error) => call.err(&error),
    }
}

pub async fn preview_smart_playlist(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::open(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    match preview_of(&call).await {
        Ok(answer) => call.ok("smartPlaylistPreview", answer),
        Err(error) => call.err(&error),
    }
}

pub async fn save_smart_playlist(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::open(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    match save_of(&call).await {
        Ok(answer) => call.ok("smartPlaylist", answer),
        Err(error) => call.err(&error),
    }
}

pub async fn delete_smart_playlist(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::open(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    match delete_of(&call).await {
        Ok(()) => call.ok_empty(),
        Err(error) => call.err(&error),
    }
}
