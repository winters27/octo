//! Try another version on the dashboard: the YouTube videos a song found online can play from,
//! choosing the one it plays for everyone on the server, or going back to Octo's own pick. The
//! same listing and the same rules as the apps' getStreamVersions and setStreamVersion, for
//! admins whose listeners use other Subsonic apps.
//!
//! A pick changes what every listener hears, so both routes need a Navidrome admin's own
//! dashboard sign-in (never the recovery code), and the pick is that admin's.

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use octo_core::common::dotnet::is_blank;
use serde::Deserialize;
use serde_json::Value;

use super::downloads::admin;
use super::json_body::{FromBody, Shape, bind_optional_body, text_record};
use super::request_binding::{error, ok, query, sign_in, split};
use crate::app::AppState;
use crate::controllers::subsonic::stream_versions::{Refused, choose_version, list_versions};
use crate::http::routes::RouteSet;
use crate::services::subsonic::subsonic_response_builder::stream_versions_json;
use crate::services::you_tube::stream_versions::VersionsAnswer;

pub fn routes() -> RouteSet {
    RouteSet::new().route("/api/admin/versions", get(versions).post(choose))
}

/// `{ id, video }`: the song and the video to play, or `auto` for Octo's own pick.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ChooseRequest {
    id: Option<String>,
    video: Option<String>,
}

impl FromBody for ChooseRequest {
    const SHAPE: &'static Shape = text_record!(
        "Octo.Controllers.AdminSongVersionsController+ChooseRequest",
        "id",
        "video"
    );
}

/// The answer the apps get, as plain JSON, or the apps' words for a refusal: 400 for a missing
/// id, 403 for an account that may not pick, 409 for every other refusal.
fn answered(result: Result<VersionsAnswer, Refused>) -> Response {
    match result {
        Ok(answer) => ok(&Value::Object(stream_versions_json(&answer))),
        Err(refusal) => {
            let status = match refusal.code {
                10 => StatusCode::BAD_REQUEST,
                50 => StatusCode::FORBIDDEN,
                _ => StatusCode::CONFLICT,
            };
            error(status, refusal.message)
        }
    }
}

/// The video the song found online `id` plays from and the other videos it can play from.
pub async fn versions(State(state): State<AppState>, request: Request) -> Response {
    let (parts, _) = split(request).await;
    let Some(user) = admin(&state, &parts.headers) else {
        return sign_in();
    };
    let Some(id) = query(&parts.uri, "id").filter(|id| !is_blank(id)) else {
        return error(StatusCode::BAD_REQUEST, "Which song? The id is missing.");
    };
    answered(list_versions(&state, None, &user, id.trim()).await)
}

/// Makes `video` the one the song plays from for everyone, from each play's next start, or with
/// `video: "auto"` goes back to Octo's own pick. Answers like the listing.
pub async fn choose(State(state): State<AppState>, request: Request) -> Response {
    let (parts, body) = split(request).await;
    let request: Option<ChooseRequest> = match bind_optional_body(&parts.headers, &body) {
        Ok(request) => request,
        Err(answer) => return answer,
    };
    let Some(user) = admin(&state, &parts.headers) else {
        return sign_in();
    };
    let request = request.unwrap_or_default();
    let id = request.id.filter(|id| !is_blank(id));
    let video = request.video.filter(|video| !is_blank(video));
    let (Some(id), Some(video)) = (id, video) else {
        return error(
            StatusCode::BAD_REQUEST,
            "Which song and which version? The id or the video is missing.",
        );
    };
    answered(choose_version(&state, None, &user, id.trim(), video.trim()).await)
}
