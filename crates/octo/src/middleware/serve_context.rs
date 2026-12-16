//! What every answer that lists songs knows of its caller, read once per request before the
//! handler runs: who it is, its client and User-Agent, whether it is an Octo device, its family
//! caller, and Octo's held files. Rows read it with [`current`]; a row built on a spawned task
//! re-enters it with [`scope`].
//!
//! It runs inside the family gate on every `/rest`, `/api` and `/auth` path except the
//! [`EXCLUDED`] endpoints and the paths with no songs (the dashboard, the family pages and API,
//! the radio stream), and never refuses a request.

use std::future::Future;
use std::sync::{Arc, OnceLock};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::middleware::Next;
use axum::response::Response;
use octo_core::family::endpoints::rest_endpoint_name;
use octo_core::soulseek::row_facts::ServeShape;
use octo_subsonic::SubsonicCredential;
use octo_subsonic::subsonic_request_parser::{Parameters, RequestParts, read_request};

use super::client_address::ClientAddress;
use super::family_gate::{GateReading, body_limit, gate_path};
use super::has_path_prefix;
use crate::app::AppState;
use crate::controllers::subsonic::action_helpers::native_username;
use crate::services::family::{FamilyCaller, family_caller};
use crate::services::prefetch::convert_rules::GateClient;
use crate::services::prefetch::held_files::{HeldFiles, ServeInputs};

/// The `/rest` endpoints left out, each with why: none of them answers with song rows.
pub const EXCLUDED: &[(&str, &str)] = &[
    ("stream", "answers with audio bytes"),
    ("download", "answers with audio bytes"),
    ("hls", "answers with audio bytes"),
    ("getTranscodeStream", "answers with audio bytes"),
    ("getCoverArt", "answers with a picture"),
    ("getAvatar", "answers with a picture"),
    ("scrobble", "answers with no rows"),
    ("importFile", "takes an upload"),
    ("importText", "takes an upload"),
    ("setCover", "takes a picture upload"),
    ("setArtistImage", "takes a picture upload"),
    ("getArtistImage", "answers with a picture"),
    ("getCoverCandidate", "answers with a picture"),
    ("octoConnectEvents", "answers with an event stream"),
    ("octoConnectDevices", "answers with devices, no song rows"),
    ("octoConnectState", "takes a device's playback report"),
    ("octoConnectCommand", "takes a command for another device"),
    ("octoConnectAck", "takes a command's answer"),
    ("octoConnectTransfer", "moves playback, no song rows"),
    ("octoConnectLeave", "signs a device off"),
    ("octoConnectResume", "takes playback here, no song rows"),
];

/// Paths with no song rows, or a sign-in of their own.
const LEFT_OUT: &[&str] = &[
    "/admin",
    "/dashboard",
    "/api/admin",
    "/family",
    "/api/family",
    "/assets",
    "/radio",
];

/// Navidrome's defaults for the clients that get its legacy and minimal shapes.
const LEGACY_CLIENTS: &str = "DSub";
const MINIMAL_CLIENTS: &str = "SubMusic";

tokio::task_local! {
    static SERVE: ServeContext;
}

/// One request's caller, as rows read it.
#[derive(Clone)]
pub struct ServeContext {
    /// Who asks, once known: filled before the handler runs, else by the first sign-in check.
    pub user: Arc<OnceLock<String>>,
    /// `c`.
    pub client: String,
    pub user_agent: String,
    /// The request carries `X-Octo-Device-Id`.
    pub octo_device: bool,
    pub family: Option<FamilyCaller>,
    pub held: Arc<HeldFiles>,
}

impl ServeContext {
    /// Who asks, when known.
    pub fn user(&self) -> Option<&str> {
        self.user
            .get()
            .map(String::as_str)
            .filter(|user| !user.trim().is_empty())
    }

    /// The serve inputs a row of this request is decided by, for a song whose next play starts on
    /// `next_video` (the routing snapshot's).
    pub fn inputs<'a>(&'a self, next_video: Option<&'a str>) -> ServeInputs<'a> {
        let settings = self.held.settings().current();
        let user = self.user();
        ServeInputs {
            user,
            caller: self.family.as_ref(),
            octo_app: self.client.trim().eq_ignore_ascii_case("Octo"),
            prefetch_on: settings.prefetch.enabled,
            lossless: self.held.lossless(),
            client: GateClient::of(&self.client, &self.user_agent),
            lossless_timeout_zero: settings.subsonic.lossless_wait_timeout_seconds <= 0,
            play_target: self.held.play_target(user),
            check_disk: false,
            next_video,
        }
    }

    /// The shape song rows take: Navidrome's minimal clients by exact name, its legacy clients
    /// by exact name, an app that needs a number for a song's length (by its `c` or its
    /// User-Agent) every field with a length on every row, an app that files songs by their
    /// path and date added (by its `c` or its User-Agent) every field with both on every row.
    pub fn song_shape(&self) -> ServeShape {
        if in_list(MINIMAL_CLIENTS, &self.client) {
            ServeShape::Minimal
        } else if in_list(LEGACY_CLIENTS, &self.client) {
            ServeShape::Legacy
        } else if needs_numeric_length(&self.client, &self.user_agent) {
            ServeShape::NumericLength
        } else if needs_file_facts(&self.client, &self.user_agent) {
            ServeShape::FileFacts
        } else {
            ServeShape::Full
        }
    }

    /// The shape album and artist rows take: legacy when the client's name is inside the legacy
    /// list (a request naming no client counts), as Navidrome reads it; file facts for an app
    /// that files albums by their genre too.
    pub fn album_shape(&self) -> ServeShape {
        if LEGACY_CLIENTS.contains(self.client.as_str()) {
            ServeShape::Legacy
        } else if needs_file_facts(&self.client, &self.user_agent) {
            ServeShape::FileFacts
        } else {
            ServeShape::Full
        }
    }
}

/// Whether `client` is one of the comma-separated names, exactly.
fn in_list(list: &str, client: &str) -> bool {
    !client.is_empty() && list.split(',').any(|name| name.trim() == client)
}

/// The apps that hand a song's `duration` straight to their player as a required number, so a
/// song row with no length stops them playing it: Psysonic.
const NUMERIC_LENGTH_CLIENTS: &str = "Psysonic";

/// Whether the caller is one of [`NUMERIC_LENGTH_CLIENTS`], by its `c` or its User-Agent, ignoring
/// case.
pub(crate) fn needs_numeric_length(client: &str, user_agent: &str) -> bool {
    let user_agent = user_agent.to_lowercase();
    NUMERIC_LENGTH_CLIENTS.split(',').map(str::trim).any(|name| {
        let name = name.to_lowercase();
        client.trim().eq_ignore_ascii_case(&name) || user_agent.contains(&name)
    })
}

/// The apps that file every song they list under its `path` and `created`, and stop when a row
/// has none: play:Sub, whose `c` is `play:Sub` or `playSub_<device>` and whose User-Agent starts
/// `playSub/` (issue #219).
const FILE_FACTS_CLIENTS: &[&str] = &["play:sub", "playsub"];

/// Whether the caller is one of [`FILE_FACTS_CLIENTS`]: one of its `c` values (a repeated key
/// reads as its values joined with commas) starts with the name, or its User-Agent does,
/// ignoring case.
pub(crate) fn needs_file_facts(client: &str, user_agent: &str) -> bool {
    let user_agent = user_agent.trim().to_lowercase();
    let clients: Vec<String> = client
        .split(',')
        .map(|value| value.trim().to_lowercase())
        .collect();
    FILE_FACTS_CLIENTS
        .iter()
        .any(|name| user_agent.starts_with(name) || clients.iter().any(|value| value.starts_with(name)))
}

/// The request's serve context, when it has one.
pub fn current() -> Option<ServeContext> {
    SERVE.try_with(ServeContext::clone).ok()
}

/// Runs `f` with `context` as its serve context (a row builder on a spawned task).
pub async fn scope<F: Future>(context: ServeContext, f: F) -> F::Output {
    SERVE.scope(context, f).await
}

/// Notes who the request is from, once a sign-in check named them, when nothing named them first.
pub fn note_user(user: &str) {
    let user = user.trim();
    if user.is_empty() {
        return;
    }
    let _ = SERVE.try_with(|context| {
        let _ = context.user.set(user.to_string());
    });
}

/// Whether the serve context runs for `path`.
pub fn covered(path: &str) -> bool {
    let path = gate_path(path);
    let ours = ["/rest", "/api", "/auth"]
        .iter()
        .any(|prefix| under(&path, prefix));
    if !ours || LEFT_OUT.iter().any(|prefix| under(&path, prefix)) {
        return false;
    }
    !rest_endpoint_name(&path).is_some_and(|name| {
        EXCLUDED
            .iter()
            .any(|(excluded, _)| name.eq_ignore_ascii_case(excluded))
    })
}

/// Whether `path` is `prefix` or below it, ignoring case and repeated slashes, at a segment
/// boundary.
fn under(path: &str, prefix: &str) -> bool {
    has_path_prefix(path, prefix)
}

/// Middleware: the request's serve context, inside the family gate. The parameters are the
/// gate's reading when Family is on, else the query and a form body read within the gate's own
/// limit (any other body is left unread). Who asks is filled now: the family caller, else `u`,
/// else an API key's owner, else a native token's.
pub async fn serve_context(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if !covered(request.uri().path()) {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let (parameters, body) = match GateReading::of(&parts.extensions) {
        Some(reading) => (reading.parameters().clone(), body),
        None => read_parameters(&parts, body).await,
    };
    let family = family_caller(&parts.extensions).cloned();
    let user = Arc::new(OnceLock::new());
    if let Some(name) = who(&state, &parts, &parameters, family.as_ref()).await {
        let _ = user.set(name);
    }
    let header = |name: &str| {
        parts
            .headers
            .get(name)
            .map(|value| String::from_utf8_lossy(value.as_bytes()).trim().to_string())
            .unwrap_or_default()
    };
    let context = ServeContext {
        user,
        client: parameters.get("c").cloned().unwrap_or_default(),
        user_agent: header("user-agent"),
        octo_device: !header("x-octo-device-id").is_empty(),
        family,
        held: state.held_files(),
    };
    let client = ClientAddress::of(&parts.extensions);
    // Read as the family gate reads it, so `/rest/%70ing` and `/rest/x/../ping` count too.
    let rest = rest_endpoint_name(&gate_path(parts.uri.path())).is_some();
    let request = Request::from_parts(parts, body);
    let mut response = SERVE.scope(context.clone(), next.run(request)).await;
    let caller = context.user.get().cloned();
    // The family gate's answer rules run on this answer after this layer, and the rows they
    // write are decided for the same caller: the answer carries its context out to them.
    response.extensions_mut().insert(context);
    // The lists' `changed` this answer served is on disk before the answer goes out.
    state.list_changed.flush();
    // Wanted's held "here" questions for this caller settle in the background with this call's
    // sign-in (one map lookup when there are none).
    if rest
        && response.status().is_success()
        && let Some(caller) = caller
    {
        crate::services::manage::wanted_live::settle_after_call(&state, &caller, &parameters, client);
        favorite_what_lidarr_brought(&state, &caller, &parameters);
    }
    response
}

/// Music Lidarr brought for a heart of the caller's becomes their favorite in the background, with
/// this call's sign-in (one list lookup when nothing is owed).
fn favorite_what_lidarr_brought(state: &AppState, caller: &str, parameters: &Parameters) {
    if !state.lidarr_hearts.owes_favorite(caller) {
        return;
    }
    let Some(sign_in) = SubsonicCredential::from(parameters) else {
        return;
    };
    let (hearts, caller) = (state.lidarr_hearts.clone(), caller.to_string());
    tokio::spawn(async move { hearts.give_favorites(&caller, &sign_in).await });
}

/// The query, and a url-encoded form body when its whole length is stated and within the gate's
/// limit for the path; the body goes on as it came.
async fn read_parameters(parts: &Parts, body: Body) -> (Parameters, Body) {
    let content_type = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let length = parts
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    let form = content_type.as_deref().is_some_and(|kind| {
        kind.to_ascii_lowercase()
            .starts_with("application/x-www-form-urlencoded")
    });
    let limit = body_limit(&gate_path(parts.uri.path())) as u64;
    let readable = form && length.is_some_and(|length| length > 0 && length <= limit);
    let bytes = if readable {
        match axum::body::to_bytes(body, limit as usize).await {
            Ok(bytes) => bytes,
            Err(_) => return (query_parameters(parts), Body::empty()),
        }
    } else {
        return (query_parameters(parts), body);
    };
    let reading = read_request(&RequestParts {
        query: parts.uri.query(),
        content_type: content_type.as_deref(),
        content_length: length,
        body: &bytes,
    });
    (reading.parameters(), Body::from(bytes))
}

fn query_parameters(parts: &Parts) -> Parameters {
    read_request(&RequestParts {
        query: parts.uri.query(),
        content_type: None,
        content_length: None,
        body: &[],
    })
    .parameters()
}

/// Who the request is from: the family caller, else `u`, else an API key's owner (the cached
/// answer, else Navidrome's, waited for), else a native token's name.
async fn who(
    state: &AppState,
    parts: &Parts,
    parameters: &Parameters,
    family: Option<&FamilyCaller>,
) -> Option<String> {
    if let Some(caller) = family.filter(|caller| !caller.user.trim().is_empty()) {
        return Some(caller.user.clone());
    }
    if let Some(named) = parameters.get("u").map(|u| u.trim()).filter(|u| !u.is_empty()) {
        return Some(named.to_string());
    }
    if parameters.get("apiKey").is_some_and(|key| !key.is_empty())
        && let Ok(Some(name)) = state
            .request_identity
            .username(
                parameters,
                &state
                    .subsonic_proxy
                    .for_client(ClientAddress::of(&parts.extensions)),
            )
            .await
    {
        return Some(name);
    }
    Some(native_username(state, parameters, &parts.headers)).filter(|name| !name.trim().is_empty())
}

#[cfg(test)]
#[path = "serve_context_tests.rs"]
mod tests;
