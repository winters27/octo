//! The catch-all `/{**endpoint}`: every method, every path no route claims, in this order.
//!
//! - `/` has no `endpoint`: a GET or HEAD is a 302 to `app/`, Navidrome's web app (#80), or to
//!   `player/`, Octo's own, when there is no Navidrome behind it; any other method goes on with
//!   an empty endpoint;
//! - Octo-owned paths (lower-cased path starting with `admin` (which also matches
//!   `administrator`...) or `api/admin`, starting with `assets/`, or equal to `favicon.ico`)
//!   get the ProblemDetails 404 and are never relayed;
//! - native radio, the external-id safety net, the native catalog answers and the native
//!   search injections are `controllers::subsonic::native`;
//! - Navidrome's event stream (`api/events`) is streamed through as it arrives;
//! - everything else is relayed faithfully to Navidrome.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use octo_core::settings::ServerMode;
use octo_subsonic::subsonic_request_parser::unescape_data_string;

use super::error::problem;
use crate::app::AppState;
use crate::controllers::subsonic::action_helpers::is_successful_subsonic_response;
use crate::controllers::subsonic::native::{self, NativeRequest};
use crate::services::subsonic::{
    CredentialVerdict, IncomingRequest, RawRelayResult, StreamedRelay, SubsonicProxyService,
};
use octo_subsonic::SubsonicResponseBuilder;

/// The largest request body read for a relay outside `/rest` (Navidrome's own web app and native
/// API): 30 MB. A `/rest` body is held to `rest_body::REST_BODY_LIMIT`.
const MAX_REQUEST_BODY: usize = 30_000_000;

pub async fn catch_all(State(state): State<AppState>, req: Request) -> Response {
    let endpoint = endpoint_of(req.uri().path());
    // The bare address binds no endpoint at all, and Amperfy checks the server address before
    // signing in (#80). In Octo mode it sends to Octo's own web player (`player/`); in Navidrome
    // mode it sends to Navidrome's web app (`app/`), or, while no Navidrome address is saved, to
    // the player, whose first screen says what is missing. Relative, so a reverse proxy's path
    // prefix is preserved. Other methods go on with an empty endpoint.
    if endpoint.is_empty() && (req.method() == Method::GET || req.method() == Method::HEAD) {
        return match state.settings.startup_mode().mode() {
            ServerMode::Navidrome if state.settings.current().subsonic.url_set() => redirect_relative("app/"),
            ServerMode::Navidrome | ServerMode::Octo => redirect_relative("player/"),
        };
    }
    if is_octo_owned(&endpoint) {
        return problem(StatusCode::NOT_FOUND);
    }

    let (parts, body) = req.into_parts();
    let body = if endpoint.to_ascii_lowercase().starts_with("rest/") {
        let limit = crate::http::rest_body::REST_BODY_LIMIT;
        match crate::http::rest_body::read_rest_body(&state, &parts, body, limit).await {
            Ok(body) => body,
            Err(refused) => return refused,
        }
    } else {
        match crate::http::body_budget::read(body, MAX_REQUEST_BODY).await {
            Ok(body) => body,
            Err(unread) => return unread.into_response(),
        }
    };
    let incoming = Arc::new(IncomingRequest::from_parts(&parts, body));
    let parameters = incoming.parameters();
    let format = parameters.get("f").map_or("xml", String::as_str).to_string();

    // Native radio, the external-id safety net, and the native answers.
    let relay = state.subsonic_proxy.with_request(Arc::clone(&incoming));
    if endpoint.eq_ignore_ascii_case("api/events") {
        return relay.relay_events(&endpoint, &parameters).await;
    }
    // A saved play queue is the order the player plays next, for the songs fetched ahead. Read
    // here, before the native answers (one of which swallows a queue that holds an outside id),
    // and the request goes on exactly as it came.
    observe_saved_queue(&state, &endpoint, &incoming, &parameters, &relay);
    let native_request = NativeRequest {
        endpoint: &endpoint,
        method: &parts.method,
        headers: &parts.headers,
        parameters: &parameters,
        format: &format,
        proxy: &relay,
        body: &incoming.body,
    };
    match native::answer(&state, &native_request).await {
        Ok(Some(response)) => return response,
        Ok(None) => {}
        Err(error) => return error.into_response(),
    }

    // A library download, stream or transcode goes through as it arrives, never read whole: an
    // album zip or a long transcode reaches the client before Navidrome finishes it.
    if is_streamed(&endpoint) {
        return match relay.relay_streamed(&endpoint, &parameters).await {
            Ok(streamed) => write_streamed_relay(streamed, &format, &state.subsonic_response_builder),
            Err(error) => state
                .subsonic_response_builder
                .create_error(
                    &format,
                    0,
                    &format!("Error connecting to Subsonic server: {error}"),
                )
                .into_response(),
        };
    }

    if let Some(native) = relay.relay_native(&endpoint, &parameters).await {
        return native;
    }

    // Faithful relay: forward the caller's method + body + status so native Navidrome
    // endpoints (e.g. the POST /auth/login some clients use) work, not just GET-shaped
    // Subsonic calls.
    match relay.relay_raw(&endpoint, &parameters).await {
        Ok(raw) => {
            // Learn Octo's own Navidrome identity from a client's native sign-in as it passes
            // through, so background work (music-folder detection, an authenticated rescan)
            // has an admin token without any extra config.
            if raw.status == 200 && endpoint.eq_ignore_ascii_case("auth/login") {
                state.navidrome_identity.capture_login(&raw.body);
            }
            // An unheart reaches Navidrome through here: once Navidrome took it, the listener's
            // lists read their hearts again. A refusal is HTTP 200 too, so the envelope decides,
            // and an API key sign-in names its listener the way every request's identity does.
            if raw.status == 200
                && is_unstar(&endpoint)
                && is_successful_subsonic_response(&raw.body, &format)
                && let Ok(Some(username)) = state.request_identity.username(&parameters, &relay).await
                && !username.is_empty()
            {
                state.generated_playlists.forget_marks(&username);
            }
            write_raw_relay(raw, &format, &state.subsonic_response_builder)
        }
        Err(error) => state
            .subsonic_response_builder
            .create_error(
                &format,
                0,
                &format!("Error connecting to Subsonic server: {error}"),
            )
            .into_response(),
    }
}

/// `savePlayQueue` or `savePlayQueueByIndex`, with or without `.view`, in any case.
fn saves_play_queue(endpoint: &str) -> bool {
    let lower = octo_core::common::dotnet::to_lower_invariant(endpoint);
    let name = lower.strip_suffix(".view").unwrap_or(&lower);
    name == "rest/saveplayqueue" || name == "rest/saveplayqueuebyindex"
}

/// Records a saved play queue for the songs fetched ahead, in the background, once Navidrome
/// accepts the sign-in it came with. Nothing about the request or its answer changes.
fn observe_saved_queue(
    state: &AppState,
    endpoint: &str,
    incoming: &IncomingRequest,
    parameters: &octo_subsonic::Parameters,
    relay: &SubsonicProxyService,
) {
    if !saves_play_queue(endpoint) || !state.settings.current().prefetch.enabled {
        return;
    }
    let ids: Vec<String> = incoming
        .parameter_values("id")
        .into_iter()
        .filter(|id| !id.is_empty())
        .collect();
    let current_index = parameters
        .get("currentIndex")
        .and_then(|index| index.trim().parse::<usize>().ok());
    let current = parameters
        .get("current")
        .filter(|id| !id.is_empty())
        .cloned()
        .or_else(|| current_index.and_then(|at| ids.get(at).cloned()));
    let (state, parameters, relay) = (state.clone(), parameters.clone(), relay.clone());
    tokio::spawn(async move {
        let credential = octo_subsonic::SubsonicCredential::from(&parameters);
        if !matches!(
            state.credential_check.check(credential.as_ref(), &relay).await,
            Ok(CredentialVerdict::Accepted)
        ) {
            return;
        }
        if let Ok(Some(user)) = state.request_identity.username(&parameters, &relay).await
            && !user.is_empty()
        {
            state.prefetch.saved_queue(&user, ids, current, current_index);
        }
    });
}

fn is_unstar(endpoint: &str) -> bool {
    endpoint.eq_ignore_ascii_case("rest/unstar") || endpoint.eq_ignore_ascii_case("rest/unstar.view")
}

/// `download`, `stream` or `getTranscodeStream`, with or without `.view`, in any case: the
/// endpoints whose answer is audio or a zip, relayed as it arrives.
fn is_streamed(endpoint: &str) -> bool {
    let lower = octo_core::common::dotnet::to_lower_invariant(endpoint);
    let name = lower.strip_suffix(".view").unwrap_or(&lower);
    name == "rest/download" || name == "rest/stream" || name == "rest/gettranscodestream"
}

/// A 302 with an empty body to a relative web app path beside this address (`app/` or `player/`).
fn redirect_relative(location: &'static str) -> Response {
    let mut res = Response::new(Body::empty());
    *res.status_mut() = StatusCode::FOUND;
    res.headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static(location));
    res
}

/// The route value `{**endpoint}` holds: the path without its leading `/`, decoded (every
/// `%XX` but `%2F`, which stays encoded), in the client's casing.
pub fn endpoint_of(path: &str) -> String {
    let path = path.strip_prefix('/').unwrap_or(path);
    let mut out = String::with_capacity(path.len());
    let mut rest = path;
    while let Some(at) = find_encoded_slash(rest) {
        out.push_str(&unescape_data_string(&rest[..at]));
        out.push_str(&rest[at..at + 3]);
        rest = &rest[at + 3..];
    }
    out.push_str(&unescape_data_string(rest));
    out
}

fn find_encoded_slash(text: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    lower.find("%2f")
}

/// Paths Octo answers itself and never relays.
pub fn is_octo_owned(endpoint: &str) -> bool {
    let lower = octo_core::common::dotnet::to_lower_invariant(endpoint);
    if lower.starts_with("admin")
        || lower.starts_with("api/admin")
        || lower.starts_with("assets/")
        || lower == "favicon.ico"
        || lower == "family"
        || lower.starts_with("family/")
        || lower == "api/family"
        || lower.starts_with("api/family/")
        || lower == "player"
        || lower.starts_with("player/")
        || lower == "dashboard"
        || lower.starts_with("dashboard/")
    {
        return true;
    }
    let mut segments = lower.split('/').filter(|segment| !segment.is_empty());
    let Some(first) = segments.next() else {
        return false;
    };
    let second = segments.next();
    match (first, second) {
        (first, _) if first.starts_with("admin") => true,
        ("api", Some(second)) if second.starts_with("admin") => true,
        ("api", Some("family")) => true,
        ("dashboard" | "family" | "player", _) => true,
        ("assets", Some(_)) => true,
        ("assets", None) => lower.contains('/'),
        ("favicon.ico", None) => true,
        _ => false,
    }
}

/// The answer to a faithful relay: the upstream status, the allowlisted headers (the last value
/// of a name wins), the upstream content type or `application/{f}`, and the body, sent chunked.
pub(crate) fn write_raw_relay(
    raw: RawRelayResult,
    format: &str,
    builder: &SubsonicResponseBuilder,
) -> Response {
    let status = StatusCode::from_u16(raw.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = raw
        .content_type
        .clone()
        .unwrap_or_else(|| format!("application/{format}"));
    let mut headers = axum::http::HeaderMap::new();
    for (name, value) in &raw.response_headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            headers.insert(name, value);
        }
    }
    let Ok(content_type) = HeaderValue::from_str(&content_type) else {
        // A content type that is not a valid header value: the error envelope goes out with
        // the upstream status and headers already set.
        let mut response = builder
            .create_error(
                format,
                0,
                "Error connecting to Subsonic server: Invalid non-ASCII or control character in header.",
            )
            .into_response();
        *response.status_mut() = status;
        response.headers_mut().extend(headers);
        return response;
    };
    headers.insert(header::CONTENT_TYPE, content_type);

    let body = if status == StatusCode::NO_CONTENT || status == StatusCode::NOT_MODIFIED {
        Body::empty()
    } else {
        // A stream, so hyper frames it chunked, without a Content-Length.
        let chunk: Result<Bytes, std::io::Error> = Ok(raw.body);
        Body::from_stream(futures::stream::iter([chunk]))
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

/// The answer to a streamed relay, framed as [`write_raw_relay`] frames a faithful one: the
/// upstream status, the allowlisted headers (the last value of a name wins), the upstream content
/// type or `application/{f}`, and the body as it arrives (none for a 204 or a 304, which the relay
/// already left empty).
pub(crate) fn write_streamed_relay(
    streamed: StreamedRelay,
    format: &str,
    builder: &SubsonicResponseBuilder,
) -> Response {
    let status = StatusCode::from_u16(streamed.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = streamed
        .content_type
        .clone()
        .unwrap_or_else(|| format!("application/{format}"));
    let mut headers = axum::http::HeaderMap::new();
    for (name, value) in &streamed.response_headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            headers.insert(name, value);
        }
    }
    let Ok(content_type) = HeaderValue::from_str(&content_type) else {
        let mut response = builder
            .create_error(
                format,
                0,
                "Error connecting to Subsonic server: Invalid non-ASCII or control character in header.",
            )
            .into_response();
        *response.status_mut() = status;
        response.headers_mut().extend(headers);
        return response;
    };
    headers.insert(header::CONTENT_TYPE, content_type);
    let mut response = Response::new(streamed.body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

#[cfg(test)]
#[path = "catch_all_tests.rs"]
mod tests;
