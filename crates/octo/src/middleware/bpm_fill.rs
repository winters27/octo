//! A library song's measured tempo on every song row that has none. Navidrome sends `bpm` only
//! from a file's tag, so a song with no tag (or a tag of 0) gets octo-sonic's tempo, rounded,
//! once its transition profile trusts it. Songs found online are left to the rows Octo writes
//! for them; folders, songs that say their tempo and the apps that read no OpenSubsonic fields
//! keep what they have.
//!
//! While any song has a tempo, no request on these endpoints reaches a handler (or Navidrome)
//! with `If-None-Match` or `If-Modified-Since`, and no answer leaves with `ETag` or
//! `Last-Modified`, so an app holding an answer from before a tempo was learned is never told
//! it is still good.

use std::collections::HashMap;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{
    CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use indexmap::IndexMap;
use octo_core::json::dom::Node;
use octo_core::soulseek::row_facts::ServeShape;
use octo_subsonic::xml::XElement;
use serde_json::{Map, Value};

use super::family_gate::gate_path;
use super::serve_context;
use super::size_flag::{MAX_BODY, Read, read_whole};
use crate::app::AppState;
use crate::services::family::list_rules::{Edit, edit};

/// The rows a Subsonic answer lists songs as.
const SONG_ROWS: &[&str] = &["song", "entry", "child"];

#[cfg(test)]
thread_local! {
    /// How many answers were parsed on this thread.
    static PARSED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub async fn bpm_fill(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    let store = state.sonic_worker.transitions();
    let path = request.uri().path().to_string();
    if request.method() == Method::HEAD || !store.has_bpm() || !serve_context::covered(&path) || !full_shape()
    {
        return next.run(request).await;
    }
    // An answer an app kept from before a tempo was learned is never confirmed as current.
    request.headers_mut().remove(IF_NONE_MATCH);
    request.headers_mut().remove(IF_MODIFIED_SINCE);
    let (mut parts, body) = next.run(request).await.into_parts();
    // Nor is this one: with no validator, no app asks with one later.
    parts.headers.remove(ETAG);
    parts.headers.remove(LAST_MODIFIED);
    if !readable(parts.status, &parts.headers) {
        return Response::from_parts(parts, body);
    }
    let bytes = match read_whole(body, MAX_BODY).await {
        Read::Whole(bytes) => bytes,
        Read::Unread(body) => return Response::from_parts(parts, body),
    };
    let Some(filled) = fill(&bytes, is_native(&path), |ids| store.bpms(ids)) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    parts
        .headers
        .insert(CONTENT_LENGTH, HeaderValue::from(filled.len()));
    Response::from_parts(parts, Body::from(filled))
}

/// Whether the caller reads OpenSubsonic fields on song rows: every app but the ones Navidrome
/// gives the legacy or the minimal shape.
fn full_shape() -> bool {
    serve_context::current().is_none_or(|context| matches!(context.song_shape(), ServeShape::Full))
}

/// Navidrome's native API (`/api/...`), as the gate reads the path.
fn is_native(path: &str) -> bool {
    gate_path(path)
        .get(..5)
        .is_some_and(|head| head.eq_ignore_ascii_case("/api/"))
}

/// A plain 200 XML, JSON or JSONP answer, not compressed and not said to be past the limit.
fn readable(status: StatusCode, headers: &HeaderMap) -> bool {
    if status != StatusCode::OK || headers.contains_key(CONTENT_ENCODING) {
        return false;
    }
    let too_large = headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<usize>().ok())
        .is_some_and(|length| length > MAX_BODY);
    if too_large {
        return false;
    }
    let Some(kind) = headers.get(CONTENT_TYPE).and_then(|value| value.to_str().ok()) else {
        return false;
    };
    let essence = kind
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    essence.ends_with("/xml") || essence.ends_with("/json") || essence.ends_with("/javascript")
}

/// The answer with each library song row that has no tempo given the one `bpms` knows, or None
/// when nothing changed. The song ids are found in the bytes first, and the answer is parsed
/// only when `bpms` knows one of them.
pub(crate) fn fill(
    body: &[u8],
    native: bool,
    bpms: impl FnOnce(&[&str]) -> HashMap<String, u16>,
) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(body).ok()?;
    let ids = song_ids(text);
    if ids.is_empty() {
        return None;
    }
    let known = bpms(&ids);
    if known.is_empty() {
        return None;
    }
    #[cfg(test)]
    PARSED.with(|parsed| parsed.set(parsed.get() + 1));
    if native {
        fill_native(text, &known)
    } else {
        fill_subsonic(body, &known)
    }
}

/// The song ids an answer names, read from its bytes without parsing it: every JSON `"id"` and
/// `"mediaFileId"` string and every XML `id` attribute, sorted, each once.
fn song_ids(text: &str) -> Vec<&str> {
    let mut ids = Vec::new();
    for key in ["\"id\"", "\"mediaFileId\""] {
        for (at, _) in text.match_indices(key) {
            let rest = text[at + key.len()..].trim_start();
            if let Some(value) = rest.strip_prefix(':').and_then(|rest| quoted(rest.trim_start())) {
                ids.push(value);
            }
        }
    }
    for (at, _) in text.match_indices("id=") {
        if text[..at].ends_with(|c: char| c.is_ascii_whitespace())
            && let Some(value) = quoted(&text[at + "id=".len()..])
        {
            ids.push(value);
        }
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// The text of the `"`-quoted value `text` starts with, when it holds no escape.
fn quoted(text: &str) -> Option<&str> {
    let inner = text.strip_prefix('"')?;
    let value = &inner[..inner.find('"')?];
    (!value.is_empty() && !value.contains('\\')).then_some(value)
}

/// A Subsonic answer (XML, JSON or JSONP) with its song rows filled.
fn fill_subsonic(body: &[u8], known: &HashMap<String, u16>) -> Option<Vec<u8>> {
    let edited = edit(
        body,
        |response| {
            if response.get("status").and_then(Value::as_str) != Some("ok") {
                return false;
            }
            let mut changed = false;
            for (key, value) in response.iter_mut() {
                changed |= fill_json(value, known, is_song_row(key));
            }
            changed
        },
        |root| root.attribute("status") == Some("ok") && fill_xml(root, known),
    );
    match edited {
        Edit::Changed(bytes) => Some(bytes),
        Edit::Unchanged | Edit::Unreadable => None,
    }
}

fn is_song_row(key: &str) -> bool {
    SONG_ROWS.contains(&key)
}

/// Fills the song rows in `value`; `song_rows` says whether objects here are song rows.
fn fill_json(value: &mut Value, known: &HashMap<String, u16>, song_rows: bool) -> bool {
    match value {
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |changed, item| fill_json(item, known, song_rows) | changed),
        Value::Object(fields) => {
            let mut changed = song_rows && fill_row(fields, known, "id");
            for (key, child) in fields.iter_mut() {
                changed |= fill_json(child, known, is_song_row(key));
            }
            changed
        }
        _ => false,
    }
}

/// Gives one row its song's tempo, by the song id under `id_key`, unless it is a folder, a song
/// found online or a row that says its tempo.
fn fill_row(fields: &mut Map<String, Value>, known: &HashMap<String, u16>, id_key: &str) -> bool {
    let flagged = |name: &str| fields.get(name).and_then(Value::as_bool) == Some(true);
    if flagged("isDir") || flagged("isExternal") || !no_bpm(fields.get("bpm")) {
        return false;
    }
    let Some(bpm) = fields
        .get(id_key)
        .and_then(Value::as_str)
        .and_then(|id| known.get(id))
        .copied()
    else {
        return false;
    };
    fields.insert("bpm".to_string(), Value::from(bpm));
    true
}

/// A row's `bpm` that says no tempo: absent, null or 0.
fn no_bpm(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|bpm| bpm.abs() < 0.5),
        _ => false,
    }
}

/// Fills the song elements under `element` (`song`, `entry`, `child` that is not a folder).
fn fill_xml(element: &mut XElement, known: &HashMap<String, u16>) -> bool {
    let mut changed = false;
    if is_song_row(&element.name)
        && element.attribute("isDir") != Some("true")
        && element.attribute("isExternal") != Some("true")
        && element
            .attribute("bpm")
            .is_none_or(|bpm| bpm.trim().is_empty() || bpm.trim() == "0")
        && let Some(bpm) = element.attribute("id").and_then(|id| known.get(id)).copied()
    {
        element.set_attr("bpm", bpm);
        changed = true;
    }
    for child in element.elements_mut() {
        changed |= fill_xml(child, known);
    }
    changed
}

/// A native answer (a JSON object or list) with every row of a known song filled: a playlist
/// track by its `mediaFileId`, any other row by its `id`. Edited as a [`Node`] tree, so every
/// other number keeps the text Navidrome wrote.
fn fill_native(text: &str, known: &HashMap<String, u16>) -> Option<Vec<u8>> {
    let mut root = Node::parse(text.trim_start_matches('\u{feff}')).ok()?;
    if !fill_native_node(&mut root, known) {
        return None;
    }
    Some(root.to_json_string(false).into_bytes())
}

fn fill_native_node(node: &mut Node, known: &HashMap<String, u16>) -> bool {
    match node {
        Node::Array(items) => items
            .iter_mut()
            .fold(false, |changed, item| fill_native_node(item, known) | changed),
        Node::Object(fields) => {
            let id_key = if matches!(fields.get("mediaFileId"), Some(Node::String(_))) {
                "mediaFileId"
            } else {
                "id"
            };
            let mut changed = fill_native_row(fields, known, id_key);
            for child in fields.values_mut() {
                changed |= fill_native_node(child, known);
            }
            changed
        }
        _ => false,
    }
}

/// [`fill_row`] for a native row.
fn fill_native_row(fields: &mut IndexMap<String, Node>, known: &HashMap<String, u16>, id_key: &str) -> bool {
    let flagged = |name: &str| matches!(fields.get(name), Some(Node::Bool(true)));
    if flagged("isDir") || flagged("isExternal") || !no_native_bpm(fields.get("bpm")) {
        return false;
    }
    let Some(bpm) = fields
        .get(id_key)
        .and_then(Node::as_str)
        .and_then(|id| known.get(id))
        .copied()
    else {
        return false;
    };
    fields.insert("bpm".to_string(), Node::Number(bpm.to_string()));
    true
}

/// A native row's `bpm` that says no tempo: absent, null or 0.
fn no_native_bpm(node: Option<&Node>) -> bool {
    match node {
        None | Some(Node::Null) => true,
        Some(Node::Number(text)) => text.trim().parse::<f64>().is_ok_and(|bpm| bpm.abs() < 0.5),
        _ => false,
    }
}

#[cfg(test)]
#[path = "bpm_fill_tests.rs"]
mod tests;
