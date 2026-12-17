//! The Family page's playlists kept ready: a member chooses their own.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use octo_core::i18n::words::Words;
use octo_core::key;
use serde_json::{Value, json};

use super::{Web, ok};
use crate::app::AppState;
use crate::services::prefetch::{KeepReadyChoice, UnknownList};

/// `GET /api/family/me/keep-ready`: the member's playlists that can hold outside songs, which are
/// kept ready, and how much of each is ready.
pub async fn my_keep_ready(State(state): State<AppState>, web: Web) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let view = state.keep_ready.view(signed.user()).await;
    ok(&serde_json::to_value(view).unwrap_or(Value::Null))
}

/// `PUT /api/family/me/keep-ready` with `{"lists", "mostPlayed"}`: saves what the member keeps
/// ready. Every list must be one of theirs; a `user` in the body is ignored.
pub async fn set_my_keep_ready(State(state): State<AppState>, web: Web, body: Bytes) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let choice: KeepReadyChoice = match web.body(&body) {
        Ok(choice) => choice,
        Err(refused) => return refused,
    };
    let user = signed.user().to_string();
    if let Err(UnknownList(id)) = state
        .keep_ready
        .choose(&user, choice.lists, choice.most_played)
        .await
    {
        return web.refuse(
            StatusCode::BAD_REQUEST,
            Words::new(key!("family.page.keep_ready.not_yours")).arg("id", id),
        );
    }
    let view = state.keep_ready.view(&user).await;
    ok(&json!(view))
}
