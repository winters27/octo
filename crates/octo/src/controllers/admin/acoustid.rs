//! The AcoustID account's routes: the account row's view, Connect, Cancel, Disconnect and Clear.
//! Admin only, under the admin gate. No answer ever carries the user key.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::Value;

use super::plumbing::{error_json, ok};
use crate::app::AppState;

/// `GET /api/admin/acoustid/link`: the AcoustID account row.
pub async fn get_link(State(state): State<AppState>) -> Response {
    ok(&state.acoust_id.link_view())
}

/// `POST /api/admin/acoustid/link`, body `{"returnUrl": "..."}` (the dashboard's address, which
/// AcoustID sends the person back to): asks AcoustID for a link the person approves on
/// acoustid.org. The view, or `{error}`: 400 for a server that cannot connect as it is set up, 503
/// for AcoustID not answering now.
pub async fn connect(State(state): State<AppState>, body: Bytes) -> Response {
    let return_url = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|body| body.get("returnUrl")?.as_str().map(str::to_string));
    match state.acoust_id.connect(return_url.as_deref()).await {
        Ok(view) => ok(&view),
        Err(refused) => error_json(
            if refused.later {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_REQUEST
            },
            refused.message,
        ),
    }
}

/// `POST /api/admin/acoustid/link/cancel`: a waiting link back to idle.
pub async fn cancel(State(state): State<AppState>) -> Response {
    ok(&state.acoust_id.cancel_link().await)
}

/// `POST /api/admin/acoustid/link/disconnect`: a connected link back to idle.
pub async fn disconnect(State(state): State<AppState>) -> Response {
    ok(&state.acoust_id.disconnect_link().await)
}

/// `POST /api/admin/acoustid/link/clear`: an ended link back to idle.
pub async fn clear(State(state): State<AppState>) -> Response {
    ok(&state.acoust_id.clear_link().await)
}
