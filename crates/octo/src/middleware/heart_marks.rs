//! An outside song someone hearted reads as their favorite in every answer that lists it: one
//! waiting for its download that becomes a favorite when it lands, one whose library copy a
//! heart made the favorite, one they keep as a saved link, and one whose recording is among the
//! songs they already like in the library. Apps that draw the heart from a song's own `starred`
//! field (an album page, the song's page, a search) keep it through a refresh. Only the caller's
//! own hearts are marked, only for a sign-in Navidrome accepts, and a song that already says when
//! it was starred keeps that.

use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{CONTENT_LENGTH, ETAG};
use axum::http::{HeaderValue, Method};
use axum::middleware::Next;
use axum::response::Response;
use chrono::{DateTime, SecondsFormat, Utc};
use octo_subsonic::SubsonicCredential;
use octo_subsonic::xml::XElement;
use serde_json::{Map, Value};

use super::family_gate::{body_limit, gate_path};
use super::size_flag::{MAX_BODY, Read, answer_format, read_whole};
use crate::app::AppState;
use crate::controllers::subsonic::caller_checks::{SubsonicCall, signed_in_user};
use crate::services::common::StarOnArrival;
use crate::services::family::list_rules::{Edit, edit};
use crate::services::library::liked_songs::{LikedIndex, Listed};
use crate::services::subsonic::CredentialVerdict;

/// Endpoints whose answers are never song lists, the hearts' own, which say it themselves, the
/// imports, whose bodies are a whole file or list, and the picture routes, whose uploads are read
/// only after their sign-in.
pub(crate) const UNMARKED: &[&str] = &[
    "stream",
    "download",
    "getcoverart",
    "getavatar",
    "hls",
    "star",
    "unstar",
    "getstarred",
    "getstarred2",
    "importfile",
    "importtext",
    "setcover",
    "setartistimage",
    "getartistimage",
    "getcovercandidate",
    "octoconnectevents",
    "octoconnectdevices",
    "octoconnectstate",
    "octoconnectcommand",
    "octoconnectack",
    "octoconnecttransfer",
    "octoconnectleave",
    "octoconnectresume",
];

/// Endpoints that list songs found online beside the library's.
const LISTS_OUTSIDE: &[&str] = &[
    "search2",
    "search3",
    "getsong",
    "getalbum",
    "getmusicdirectory",
    "getplaylist",
    "getplayqueue",
    "getplayqueuebyindex",
    "getsimilarsongs",
    "getsimilarsongs2",
    "gettopsongs",
    "gettopchart",
    "getstationsongs",
];

/// How long an answer waits for a listener's likes when none are kept yet. A search asks for them
/// as it starts, so they are nearly always there by its end.
const LIKES_WAIT: Duration = Duration::from_millis(250);

pub async fn heart_marks(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let Some(endpoint) = marked_endpoint(&request).filter(|_| request.method() != Method::HEAD) else {
        return next.run(request).await;
    };
    let lists_outside = LISTS_OUTSIDE.contains(&endpoint.as_str())
        && state.settings.current().subsonic.outside_music.shows_outside();
    if !lists_outside && !state.star_on_arrival.marks_anyone() && !state.imports.likes().want_sign_ins() {
        return next.run(request).await;
    }
    let limit = body_limit(&gate_path(request.uri().path()));
    let (parts, body) = request.into_parts();
    let body = match crate::http::rest_body::read_rest_body(&state, &parts, body, limit).await {
        Ok(body) => body,
        Err(refused) => return refused,
    };
    let call = SubsonicCall::from_parts(&state, &parts, body.clone());
    if lists_outside
        && endpoint.starts_with("search")
        && let Some(user) = call.param_opt("u")
    {
        let _started = state.generated_playlists.likes(user, &call.parameters);
    }
    let response = next.run(Request::from_parts(parts, Body::from(body))).await;
    if answer_format(response.status(), response.headers()).is_none() {
        return response;
    }
    let Some(credential) = SubsonicCredential::from(&call.parameters) else {
        return response;
    };
    let (mut parts, body) = response.into_parts();
    let bytes = match read_whole(body, MAX_BODY).await {
        Read::Whole(bytes) => bytes,
        Read::Unread(body) => return Response::from_parts(parts, body),
    };
    let unmarked = |parts, bytes| Response::from_parts(parts, Body::from(bytes));
    let names_outside = lists_outside && names_outside(&bytes);
    let wants_sign_in = call
        .param_opt("u")
        .is_some_and(|user| state.imports.likes().wants_sign_in(user));
    if !names_outside && !wants_sign_in && !state.star_on_arrival.marks_anyone() {
        return unmarked(parts, bytes);
    }
    let Ok(who) = signed_in_user(&state, &call).await else {
        return unmarked(parts, bytes);
    };
    let mut marks = state
        .star_on_arrival
        .marks(&StarOnArrival::holder_name(&credential, Some(&who)));
    let mut likes = None;
    if names_outside {
        marks.extend(saved_links(&state, &who));
        likes = likes_of(&state, &who, &call).await;
    }
    if marks.is_empty() && likes.is_none() && !wants_sign_in {
        return unmarked(parts, bytes);
    }
    let accepted = state
        .credential_check
        .check(Some(&credential), &call.proxy)
        .await
        .is_ok_and(|verdict| verdict == CredentialVerdict::Accepted);
    if !accepted {
        return unmarked(parts, bytes);
    }
    if wants_sign_in {
        state.imports.likes().signed_in(&who, &credential);
    }
    let Some(marked) = mark(&bytes, &marks, likes.as_deref()) else {
        return unmarked(parts, bytes);
    };
    parts
        .headers
        .insert(CONTENT_LENGTH, HeaderValue::from(marked.len()));
    parts.headers.remove(ETAG);
    Response::from_parts(parts, Body::from(marked))
}

/// What `who` likes: what is kept, else what a read finds within [`LIKES_WAIT`]. A read that takes
/// longer goes on, for the next answer.
async fn likes_of(state: &AppState, who: &str, call: &SubsonicCall) -> Option<std::sync::Arc<LikedIndex>> {
    let (kept, reading) = state.generated_playlists.likes(who, &call.parameters);
    let likes = match (kept, reading) {
        (Some(kept), _) => kept,
        (None, Some(reading)) => tokio::time::timeout(LIKES_WAIT, reading).await.ok()??,
        (None, None) => return None,
    };
    (!likes.is_empty()).then_some(likes)
}

/// The songs and albums found online that `who` keeps as saved links, with when they saved them.
fn saved_links(state: &AppState, who: &str) -> Vec<(String, DateTime<Utc>)> {
    if !state.family_saved.has_any(who) {
        return Vec::new();
    }
    let songs = state.family_saved.list(who).into_iter().map(|s| (s.id, s.saved));
    let albums = state
        .family_saved
        .albums(who)
        .into_iter()
        .map(|a| (a.id, a.saved));
    songs.chain(albums).collect()
}

/// The endpoint of a Subsonic call (under `/rest/`) whose answer can list songs.
fn marked_endpoint(request: &Request) -> Option<String> {
    let path = request.uri().path().to_ascii_lowercase();
    let (_, endpoint) = path.split_once("/rest/")?;
    let endpoint = endpoint.trim_end_matches('/');
    let endpoint = endpoint.strip_suffix(".view").unwrap_or(endpoint);
    (!UNMARKED.contains(&endpoint)).then(|| endpoint.to_string())
}

/// A cheap look at the bytes, so an answer of library songs alone is never taken apart.
fn names_outside(body: &[u8]) -> bool {
    const FLAG: &[u8] = b"isExternal";
    body.windows(FLAG.len()).any(|window| window == FLAG)
}

struct Hearts<'a> {
    marks: &'a [(String, DateTime<Utc>)],
    likes: Option<&'a LikedIndex>,
}

impl Hearts<'_> {
    /// When the song `id` was hearted. `outside` reads it as a song found online, or says it is
    /// none: what the library lists already carries its own heart.
    fn starred(&self, id: &str, outside: impl FnOnce() -> Option<Listed>) -> Option<String> {
        if let Some((_, at)) = self.marks.iter().find(|(marked, _)| marked == id) {
            return Some(at.to_rfc3339_opts(SecondsFormat::Millis, true));
        }
        let likes = self.likes?;
        let listed = outside()?;
        likes
            .by_id(id)
            .or_else(|| likes.same_recording(&listed))
            .map(|liked| liked.starred.clone())
    }
}

/// The answer with each listed song the caller hearted given its `starred` time, or `None` when
/// nothing changed or the answer is not a Subsonic answer.
pub fn mark(body: &[u8], marks: &[(String, DateTime<Utc>)], likes: Option<&LikedIndex>) -> Option<Vec<u8>> {
    let hearts = Hearts { marks, likes };
    let edited = edit(
        body,
        |response| {
            if response.get("status").and_then(Value::as_str) != Some("ok") {
                return false;
            }
            let mut changed = false;
            for value in response.values_mut() {
                changed |= mark_json(value, &hearts);
            }
            changed
        },
        |root| root.attribute("status") == Some("ok") && mark_xml(root, &hearts),
    );
    match edited {
        Edit::Changed(bytes) => Some(bytes),
        Edit::Unchanged | Edit::Unreadable => None,
    }
}

fn mark_json(value: &mut Value, hearts: &Hearts<'_>) -> bool {
    match value {
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |changed, item| mark_json(item, hearts) | changed),
        Value::Object(fields) => {
            let mut changed = mark_fields(fields, hearts);
            for child in fields.values_mut() {
                changed |= mark_json(child, hearts);
            }
            changed
        }
        _ => false,
    }
}

fn mark_fields(fields: &mut Map<String, Value>, hearts: &Hearts<'_>) -> bool {
    if fields.contains_key("starred") || fields.get("isDir").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    let Some(starred) = fields
        .get("id")
        .and_then(Value::as_str)
        .and_then(|id| hearts.starred(id, || outside_song_json(fields)))
    else {
        return false;
    };
    fields.insert("starred".into(), Value::String(starred));
    true
}

fn outside_song_json(fields: &Map<String, Value>) -> Option<Listed> {
    let flag = |name: &str| fields.get(name).and_then(Value::as_bool);
    if flag("isExternal") != Some(true) || flag("isDir") != Some(false) {
        return None;
    }
    let text = |name: &str| fields.get(name).and_then(Value::as_str).unwrap_or("").to_string();
    Some(Listed {
        title: text("title"),
        artist: text("artist"),
        seconds: fields.get("duration").and_then(Value::as_f64),
        isrcs: fields
            .get("isrc")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        words: text("explicitStatus"),
    })
}

fn mark_xml(element: &mut XElement, hearts: &Hearts<'_>) -> bool {
    let mut changed = false;
    if element.attribute("starred").is_none()
        && element.attribute("isDir") != Some("true")
        && let Some(starred) = element
            .attribute("id")
            .and_then(|id| hearts.starred(id, || outside_song_xml(element)))
    {
        element.set_attr("starred", starred);
        changed = true;
    }
    for child in element.elements_mut() {
        changed |= mark_xml(child, hearts);
    }
    changed
}

fn outside_song_xml(element: &XElement) -> Option<Listed> {
    if element.attribute("isExternal") != Some("true") || element.attribute("isDir") != Some("false") {
        return None;
    }
    let text = |name: &str| element.attribute(name).unwrap_or("").to_string();
    Some(Listed {
        title: text("title"),
        artist: text("artist"),
        seconds: element
            .attribute("duration")
            .and_then(|seconds| seconds.parse().ok()),
        isrcs: element
            .elements()
            .filter(|child| child.name == "isrc")
            .map(XElement::value)
            .collect(),
        words: text("explicitStatus"),
    })
}

#[cfg(test)]
#[path = "heart_marks_tests.rs"]
mod tests;
