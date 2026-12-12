//! The cover and artist picture actions. `setCover` and `setArtistImage` are POST routes of
//! their own: the headers are checked first, then the sign-in from the query alone, and only
//! then is the picture body read. `getArtistImage` needs no sign-in: its link is signed.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Query, Request, State};
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, LAST_MODIFIED};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::json;

use super::common::{ManageCall, manage_err, manage_ok};
use crate::app::AppState;
use crate::controllers::subsonic::accounts::authenticate_octo_call;
use crate::controllers::subsonic::action_helpers::SubsonicCall;
use crate::http::routes::RouteSet;
use crate::services::family::family_caller;
use crate::services::library_server::artist_info::pictures as artist_pictures;
use crate::services::library_server::cover;
use crate::services::manage::art::{COVER_MAX_PX, COVER_QUALITY};
use crate::services::manage::artist_images;
use crate::services::manage::candidates::PREVIEW_PX;
use crate::services::manage::errors::{ManageError, octo_code, words};
use crate::services::manage::image_in::{self, Branch, UploadBody};
use crate::services::own_library::service::REQUEST_OPEN_WAIT;
use crate::services::subsonic::IncomingRequest;

pub const LINK_NOT_VALID: &str = "That picture link is not valid.";

pub(crate) fn routes() -> RouteSet {
    RouteSet::new()
        .subsonic("findCovers", get(find_covers).post(find_covers))
        .subsonic("getCoverCandidate", get(get_cover_candidate))
        .subsonic("setCover", post(set_cover))
        .subsonic("removeCover", post(remove_cover))
        .subsonic("setArtistImage", post(set_artist_image))
        .subsonic("removeArtistImage", post(remove_artist_image))
        .subsonic("getArtistImage", get(get_artist_image))
}

fn required(call: &SubsonicCall, name: &str) -> Result<String, ManageError> {
    call.param(name)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(ManageError::missing)
}

/// [`ManageCall::admin`] over a call read from its query alone: the same checks in the same
/// order, with the body left unread.
#[allow(
    clippy::result_large_err,
    reason = "the error is the answer itself, sent at once"
)]
async fn upload_call(state: &AppState, call: SubsonicCall) -> Result<ManageCall, Response> {
    let Some(service) = state.manage.clone() else {
        return Err(manage_err(
            &call,
            &ManageError::new(0, octo_code::NOT_OCTO, words::NOT_OCTO),
        ));
    };
    let principal = authenticate_octo_call(state, &call)
        .await
        .map_err(|refused| *refused)?;
    let Some(username) = principal.username().map(str::to_string) else {
        return Err(manage_err(&call, &ManageError::not_owner()));
    };
    let admin = state.accounts.is_active_admin(&username).await;
    if !admin {
        return Err(manage_err(&call, &ManageError::not_admin()));
    }
    let caller = family_caller(&call.parts.extensions).cloned();
    state.own_library.wait_while_opening(REQUEST_OPEN_WAIT).await;
    Ok(ManageCall {
        call,
        principal,
        username,
        admin,
        caller,
        service,
    })
}

/// The call as its query alone names it; the body is not touched.
fn query_call(state: &AppState, parts: &Parts) -> SubsonicCall {
    let incoming = Arc::new(IncomingRequest::from_parts(parts, Bytes::new()));
    let parameters = incoming.parameters();
    let format = parameters.get("f").map_or("xml", String::as_str).to_string();
    let proxy = state.subsonic_proxy.with_request(Arc::clone(&incoming));
    SubsonicCall {
        parts: parts.clone(),
        incoming,
        parameters,
        format,
        proxy,
    }
}

pub async fn set_cover(State(state): State<AppState>, req: Request) -> Response {
    upload(state, req, true).await
}

pub async fn set_artist_image(State(state): State<AppState>, req: Request) -> Response {
    upload(state, req, false).await
}

/// `setCover` (`cover`) or `setArtistImage`: headers, then the query's sign-in, then the body.
async fn upload(state: AppState, req: Request, cover: bool) -> Response {
    let (parts, body) = req.into_parts();
    // With Family on, the gate leaves the body unread in this extension.
    let body = parts
        .extensions
        .get::<UploadBody>()
        .and_then(UploadBody::take)
        .unwrap_or(body);
    let call = query_call(&state, &parts);
    let candidate = if cover {
        call.param("candidate").map(str::to_string)
    } else {
        None
    };
    let branch = match image_in::content_gate(&parts.headers, candidate.as_deref()) {
        Ok(branch) => branch,
        Err(error) => return manage_err(&call, &error),
    };
    let manage = match upload_call(&state, call).await {
        Ok(manage) => manage,
        Err(refused) => return refused,
    };
    let answer = async {
        let id = required(&manage.call, "id")?;
        let picture = match branch {
            Branch::Candidate(token) => {
                image_in::read_empty(body).await?;
                manage
                    .service
                    .cover_candidate(&manage.username, &state.http, &token, Some(&id), COVER_MAX_PX)
                    .await?
            }
            Branch::Upload => {
                let bytes = image_in::read_upload(&parts.headers, body).await?;
                image_in::prepare(bytes, COVER_MAX_PX, COVER_QUALITY).await?
            }
        };
        if cover {
            manage
                .service
                .set_cover(&manage.principal, &manage.username, &id, picture)
                .await
        } else {
            manage
                .service
                .set_artist_image(&manage.principal, &manage.username, &id, Some(picture))
                .await
        }
    }
    .await;
    match answer {
        Ok(run) => manage_ok(&manage.call, "manageRun", json!({ "runId": run })),
        Err(error) => manage_err(&manage.call, &error),
    }
}

pub async fn find_covers(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer = async {
        let id = required(&call.call, "id")?;
        let sources = crate::services::manage::art::CoverSources {
            deezer: &state.deezer_metadata,
            archive: &state.cover_art_archive,
            music_brainz: &state.music_brainz,
        };
        call.service
            .find_covers(&call.principal, &call.username, sources, &id)
            .await
    }
    .await;
    match answer {
        Ok(found) => manage_ok(
            &call.call,
            "coverCandidates",
            json!({ "candidates": found.candidates, "unreached": found.unreached }),
        ),
        Err(error) => manage_err(&call.call, &error),
    }
}

pub async fn get_cover_candidate(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer = async {
        let token = required(&call.call, "token")?;
        call.service
            .cover_candidate(&call.username, &state.http, &token, None, PREVIEW_PX)
            .await
    }
    .await;
    match answer {
        Ok(picture) => (
            [
                (CONTENT_TYPE, "image/jpeg"),
                (CACHE_CONTROL, "private, max-age=1800"),
            ],
            picture.jpeg,
        )
            .into_response(),
        Err(error) => manage_err(&call.call, &error),
    }
}

pub async fn remove_cover(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer = async {
        let id = required(&call.call, "id")?;
        call.service
            .remove_cover(&call.principal, &call.username, &id)
            .await
    }
    .await;
    match answer {
        Ok(run) => manage_ok(&call.call, "manageRun", json!({ "runId": run })),
        Err(error) => manage_err(&call.call, &error),
    }
}

pub async fn remove_artist_image(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer = async {
        let id = required(&call.call, "id")?;
        call.service
            .set_artist_image(&call.principal, &call.username, &id, None)
            .await
    }
    .await;
    match answer {
        Ok(run) => manage_ok(&call.call, "manageRun", json!({ "runId": run })),
        Err(error) => manage_err(&call.call, &error),
    }
}

/// `getArtistImage?id&v&size&sig`: no sign-in; the signature is checked in constant time.
pub async fn get_artist_image(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let refused = || (StatusCode::FORBIDDEN, LINK_NOT_VALID).into_response();
    let missing = || StatusCode::NOT_FOUND.into_response();
    let value = |name: &str| query.get(name).map_or("", |value| value.trim());
    let (id, v, sig) = (value("id"), value("v"), value("sig"));
    let Ok(size) = value("size").parse::<u32>() else {
        return refused();
    };
    // Without `accounts.key` no link was ever signed, so none is valid.
    let Some(key) = state.accounts.image_url_key() else {
        return refused();
    };
    if !artist_images::valid_id(id) || !artist_images::check(&key, id, v, size, sig) {
        return refused();
    }
    let Some(service) = state.manage.clone() else {
        return missing();
    };
    let library = state.own_library.request_store().await;
    let Some(picture) = artist_pictures::find(&service.parts().data_dir, library, id).await else {
        return missing();
    };
    let target = picture.target();
    let requested = i32::try_from(artist_images::clamp_size(size))
        .ok()
        .filter(|size| *size > 0);
    match cover::extract_cover(target, requested).await {
        Some(found) => {
            picture.mark_served().await;
            (
                [
                    (CONTENT_TYPE, found.content_type),
                    (LAST_MODIFIED, found.last_modified),
                    (ETAG, found.etag),
                ],
                found.bytes,
            )
                .into_response()
        }
        None => missing(),
    }
}
