//! The handler for failures handlers do not return: a panic anywhere in a handler becomes the
//! same 500 JSON envelope an unclassified failure produces, instead of a dropped connection.
//!
//! Handlers that fail on purpose return `Err(AppError)`, which renders itself (`http::error`).
//! This layer only catches panics while the response is being produced; a panic while a streaming
//! body is being written cannot be turned into a status any more, since the response has already
//! started.
//!
//! It sits inside the CORS layer, so the 500 still carries the CORS headers like every other
//! error response.

use std::panic::AssertUnwindSafe;

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use futures::FutureExt;

use crate::http::error::panic_response;
use crate::workers::supervisor::panic_message;

pub async fn catch_panic(req: Request, next: Next) -> Response {
    match AssertUnwindSafe(next.run(req)).catch_unwind().await {
        Ok(res) => res,
        Err(payload) => {
            // In test builds the serve context's guard is a failed test, never a 500.
            #[cfg(test)]
            if guard_stopped(payload.as_ref()) {
                std::panic::resume_unwind(payload);
            }
            panic_response(&panic_message(payload))
        }
    }
}

/// Whether a panic is the serve context's guard stopping a row read outside any serve context.
#[cfg(test)]
fn guard_stopped(payload: &(dyn std::any::Any + Send)) -> bool {
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("");
    message.contains(crate::services::you_tube::stream_size_warmer::NO_SERVE_CONTEXT)
}
