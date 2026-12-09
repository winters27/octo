//! The inspector's actions: `getManageItem`, `previewMerge`, `mergeArtists`, `splitArtist`,
//! `manageLookup` and `manageApplyMatch`. All are for admins in Octo mode.

use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::get;
use serde_json::json;

use super::common::{ManageCall, manage_err, manage_ok};
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::manage::errors::{ManageError, octo_code};

pub(crate) fn routes() -> RouteSet {
    RouteSet::new()
        .subsonic("getManageItem", get(get_manage_item).post(get_manage_item))
        .subsonic("previewMerge", get(preview_merge).post(preview_merge))
        .subsonic("mergeArtists", get(merge_artists).post(merge_artists))
        .subsonic("splitArtist", get(split_artist).post(split_artist))
        .subsonic("manageLookup", get(manage_lookup).post(manage_lookup))
        .subsonic(
            "manageApplyMatch",
            get(manage_apply_match).post(manage_apply_match),
        )
}

fn required(call: &ManageCall, name: &str) -> Result<String, ManageError> {
    call.call
        .param(name)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ManageError::new(10, octo_code::MISSING_PARAM, "Required parameter is missing"))
}

fn repeated(call: &ManageCall, name: &str) -> Vec<String> {
    call.call
        .incoming
        .parameter_values(name)
        .into_iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect()
}

pub async fn get_manage_item(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer = async {
        let id = required(&call, "id")?;
        let kind = call.call.param_or("kind", "song").to_string();
        call.service.manage_item(&call.principal, &id, &kind).await
    }
    .await;
    match answer {
        Ok(item) => manage_ok(&call.call, "manageItem", item),
        Err(error) => manage_err(&call.call, &error),
    }
}

pub async fn preview_merge(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer = async {
        let into = required(&call, "into")?;
        call.service
            .preview_merge(&call.principal, &repeated(&call, "from"), &into)
            .await
    }
    .await;
    match answer {
        Ok(preview) => manage_ok(&call.call, "mergePreview", preview),
        Err(error) => manage_err(&call.call, &error),
    }
}

pub async fn merge_artists(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer = async {
        let into = required(&call, "into")?;
        call.service
            .merge_artists(&call.principal, &call.username, &repeated(&call, "from"), &into)
            .await
    }
    .await;
    match answer {
        Ok(run) => manage_ok(&call.call, "manageRun", json!({ "runId": run })),
        Err(error) => manage_err(&call.call, &error),
    }
}

pub async fn split_artist(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer = async {
        let name = required(&call, "name")?;
        call.service
            .split_artist(
                &call.principal,
                &call.username,
                &repeated(&call, "songIds"),
                &name,
            )
            .await
    }
    .await;
    match answer {
        Ok(run) => manage_ok(&call.call, "manageRun", json!({ "runId": run })),
        Err(error) => manage_err(&call.call, &error),
    }
}

pub async fn manage_lookup(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer = async {
        let id = required(&call, "id")?;
        let kind = call.call.param_or("kind", "album").to_string();
        call.service
            .lookup_releases(&call.principal, &state.music_brainz, &id, &kind)
            .await
    }
    .await;
    match answer {
        Ok(candidates) => manage_ok(&call.call, "manageLookup", json!({ "candidates": candidates })),
        Err(error) => manage_err(&call.call, &error),
    }
}

pub async fn manage_apply_match(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer = async {
        let id = required(&call, "id")?;
        let release = required(&call, "releaseId")?;
        let kind = call.call.param_or("kind", "album").to_string();
        call.service
            .apply_match(
                &call.principal,
                &call.username,
                &state.music_brainz,
                &id,
                &kind,
                &release,
            )
            .await
    }
    .await;
    match answer {
        Ok(run) => manage_ok(&call.call, "manageRun", json!({ "runId": run })),
        Err(error) => manage_err(&call.call, &error),
    }
}
