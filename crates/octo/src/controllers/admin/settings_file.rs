//! settings.json as it is on disk: `GET`/`PUT /api/admin/settings-file` and
//! `POST /api/admin/settings-file/unpin`, with the version every write checks; and what the
//! config-sources table and card saves share with them: the credential test, the compare the
//! configuration reads by, and the masking of a file that does not read.

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use octo_core::common::dotnet::{is_blank, utf16_len};
use octo_core::json::dom::{Node, offset_to_line_column};
use octo_core::settings::JsonObject;
use octo_core::settings::writer::{ReplaceWithError, VersionedFile, VersionedWriteError, to_indented_json};
use serde_json::json;
use tracing::{error, info, warn};

use super::json_body::body_text;
use super::plumbing::{SECRET_PLACEHOLDER, error_json, object_result};
use super::secrets::{
    LeftOut, SECRET_FIELDS, SECRET_MAPS, listen_token_sent_elsewhere, normalize_listen_servers,
    normalize_saved_addresses, redact_secrets, restore_secret_placeholders, running_secrets,
    secret_sent_elsewhere, secret_typed_into_placeholder, session_key_typed_into_placeholder,
};
use crate::app::AppState;
use crate::http::error::json_ok;
use crate::services::admin::AdminCaller;

const EMPTY_WORDS: &str = "The text is empty. Write {} for a settings file with no settings.";
const NOT_AN_OBJECT_WORDS: &str = "settings.json must be one JSON object, starting with { and ending with }.";
const CHANGED_WORDS: &str =
    "settings.json changed since you opened it. Reload to see the new text, or save yours over it.";
const UNPIN_CHANGED_WORDS: &str =
    "settings.json changed meanwhile. The list is up to date now; press Let .env decide again.";
const NO_VERSION_WORDS: &str = "Reload this page, then save again.";
const SAVE_FAILED_WORDS: &str =
    "Octo couldn't save settings.json. Check that Octo can write to its config folder.";
const READ_FAILED_WORDS: &str =
    "Octo couldn't read settings.json. Check that Octo can read its config folder.";
const NO_LONGER_MATCHES: &str = "Its value no longer matches the environment.";
const NOT_IN_FILE: &str = "It isn't in settings.json.";
const ENV_DOES_NOT_SET: &str = "The environment doesn't set it.";

/// settings.json as read: what it is (`file`, `missingFile` or `unreadable`), its object (empty
/// unless it is `file`), its text without a BOM, its version, and for `unreadable` the 1-based
/// line and column where reading stopped.
pub(super) struct FileRead {
    pub source: &'static str,
    pub object: JsonObject,
    pub text: String,
    pub version: String,
    pub error: Option<(usize, usize)>,
}

/// Reads settings.json under the writer's lock and sorts it with the parser Octo reads it with,
/// so a file with comments or trailing commas is `file`.
pub(super) fn read_settings_file(state: &AppState) -> std::io::Result<FileRead> {
    Ok(classify(state.settings_writer.read_versioned()?))
}

fn classify(file: VersionedFile) -> FileRead {
    let VersionedFile { bytes, version } = file;
    let Some(bytes) = bytes else {
        return FileRead {
            source: "missingFile",
            object: JsonObject::new(),
            text: String::new(),
            version,
            error: None,
        };
    };
    let text = body_text(&bytes);
    if text.trim().is_empty() {
        return FileRead {
            source: "file",
            object: JsonObject::new(),
            text,
            version,
            error: None,
        };
    }
    let (object, error) = match Node::parse_located(&text) {
        Ok(Node::Object(object)) => (Some(object), None),
        Ok(_) => (None, Some((1, 1))),
        Err(e) => (None, Some(offset_to_line_column(&text, e.offset))),
    };
    match object {
        Some(object) => FileRead {
            source: "file",
            object,
            text,
            version,
            error: None,
        },
        None => FileRead {
            source: "unreadable",
            object: JsonObject::new(),
            text,
            version,
            error,
        },
    }
}

/// `GET /api/admin/settings-file`: settings.json as it is on disk, pretty-printed with every
/// credential as the placeholder. A file that does not read comes back as its own text, masked,
/// with where reading stopped. `version` is what a save sends back in `If-Match`.
pub async fn get_settings_file(State(state): State<AppState>) -> Response {
    let read = match read_settings_file(&state) {
        Ok(read) => read,
        Err(e) => {
            error!(
                "Failed to read {}: {e}",
                state.settings_writer.file_path().display()
            );
            return error_json(StatusCode::INTERNAL_SERVER_ERROR, READ_FAILED_WORDS);
        }
    };
    let text = match read.source {
        "unreadable" => mask_unreadable(&read.text),
        _ => format!("{}\n", to_indented_json(&redact_secrets(&read.object))),
    };
    json_ok(&json!({
        "text": text,
        "source": read.source,
        "version": read.version,
        "path": state.settings_writer.file_path().display().to_string(),
        "install": state.deploy_facts().install.as_str(),
        "error": read.error.map(|(line, column)| json!({ "line": line, "column": column })),
    }))
}

/// `PUT /api/admin/settings-file`: replaces settings.json with the body, when the file is still
/// the version in `If-Match` (`*`: any version). Every hidden credential comes back as the
/// placeholder and is put back from the file, or from the running settings when the file does
/// not read (the only copy left then).
pub async fn put_settings_file(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let expected = match if_match(&headers) {
        Ok(expected) => expected,
        Err((status, message)) => return error_json(status, message),
    };
    let body = body_text(&body);
    if is_blank(&body) {
        return error_json(StatusCode::BAD_REQUEST, EMPTY_WORDS);
    }
    let parsed = match Node::parse_located(&body) {
        Ok(Node::Object(map)) => map,
        Ok(_) => return error_json(StatusCode::BAD_REQUEST, NOT_AN_OBJECT_WORDS),
        Err(e) => {
            let (line, column) = offset_to_line_column(&body, e.offset);
            return object_result(
                StatusCode::BAD_REQUEST,
                &json!({
                    "error": format!("This isn't valid JSON. Look near line {line}, column {column}."),
                    "line": line,
                    "column": column,
                }),
            );
        }
    };

    let writer = std::sync::Arc::clone(&state.settings_writer);
    let settings_store = std::sync::Arc::clone(&state.settings);
    let proof = std::sync::Arc::clone(state.subsonic_proxy.navidrome_proof());
    let state_for_fallback = state.clone();
    let written = tokio::task::spawn_blocking(move || {
        let written = writer.replace_if_with(expected.as_deref(), |file| {
            let mut next = parsed;
            octo_core::settings::writer::canonical_sections(&mut next);
            let read = classify(file.clone());
            let mut existing = if read.source != "unreadable" {
                read.object
            } else {
                running_secrets(&state_for_fallback)
            };
            octo_core::settings::writer::canonical_sections(&mut existing);
            if let Some(elsewhere) = secret_sent_elsewhere(&next, |section, name| {
                settings_store.raw(&format!("{section}:{name}"))
            }) {
                return Err(elsewhere);
            }
            normalize_listen_servers(&mut next)?;
            if let Some(elsewhere) = listen_token_sent_elsewhere(
                &next,
                &settings_store.current().listen_brainz,
                LeftOut::Goes,
            ) {
                return Err(elsewhere);
            }
            restore_secret_placeholders(&mut next, &existing);
            if let Some(typed) = secret_typed_into_placeholder(&next) {
                return Err(format!(
                    "Retype the whole {typed}; it was added to the hidden placeholder."
                ));
            }
            if let Some(user) = session_key_typed_into_placeholder(&next) {
                return Err(format!(
                    "Connect {user} to Last.fm again, or paste their whole session key; it was added to the hidden placeholder."
                ));
            }
            normalize_saved_addresses(&mut next);
            Ok(next)
        });
        if written.is_ok() {
            // As a settings save does: the next request sees the new file, not the one before it.
            let _ = settings_store.reload_now();
            proof.forget();
        }
        written
    })
    .await
    .map_err(|err| err.to_string());
    let written = match written {
        Ok(written) => written,
        Err(err) => {
            warn!("settings.json save task failed: {err}");
            return error_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Octo could not finish saving settings.json.",
            );
        }
    };
    match written {
        Ok((version, text)) => {
            let bytes = utf16_len(&text);
            info!(
                "{} saved settings.json ({bytes} bytes)",
                AdminCaller::describe(caller.as_ref().map(|Extension(caller)| caller))
            );
            json_ok(&json!({ "ok": true, "version": version, "bytes": bytes }))
        }
        Err(ReplaceWithError::Build(message)) => error_json(StatusCode::BAD_REQUEST, &message),
        Err(ReplaceWithError::Write(VersionedWriteError::Changed { version })) => object_result(
            StatusCode::CONFLICT,
            &json!({ "error": CHANGED_WORDS, "version": version }),
        ),
        Err(ReplaceWithError::Write(e)) => {
            error!(
                "Failed to write {}: {e}",
                state.settings_writer.file_path().display()
            );
            error_json(StatusCode::INTERNAL_SERVER_ERROR, SAVE_FAILED_WORDS)
        }
    }
}

/// `POST /api/admin/settings-file/unpin` with `{"keys": [...]}`: removes from settings.json
/// each named key whose file value equals the environment's (so the environment decides it
/// again), checked key by key against the file as it is under the writer's lock, when the file
/// is still the version in `If-Match`. Every other key is kept, with why.
pub async fn unpin_settings_file(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let expected = match if_match(&headers) {
        Ok(expected) => expected,
        Err((status, message)) => return error_json(status, message),
    };
    let asked = serde_json::from_str::<serde_json::Value>(&body_text(&body))
        .ok()
        .and_then(|value| {
            value["keys"].as_array().and_then(|keys| {
                keys.iter()
                    .map(|key| key.as_str().map(str::to_string))
                    .collect::<Option<Vec<String>>>()
            })
        });
    let Some(asked) = asked else {
        return error_json(
            StatusCode::BAD_REQUEST,
            r#"invalid JSON: expected {"keys": [...]}"#,
        );
    };
    let mut keys: Vec<String> = Vec::new();
    for key in asked {
        if !keys.iter().any(|seen| seen.eq_ignore_ascii_case(&key)) {
            keys.push(key);
        }
    }

    let writer = std::sync::Arc::clone(&state.settings_writer);
    let settings_store = std::sync::Arc::clone(&state.settings);
    let proof = std::sync::Arc::clone(state.subsonic_proxy.navidrome_proof());
    let unpin_result = tokio::task::spawn_blocking(move || {
        let mut kept: Vec<serde_json::Value> = Vec::new();
        let result = writer.remove_if(expected.as_deref(), |file| {
            let mut remove = Vec::new();
            for key in &keys {
                let why = match (leaf(file, key), settings_store.env_value(key)) {
                    (None, _) => Some(NOT_IN_FILE),
                    (Some(_), None) => Some(ENV_DOES_NOT_SET),
                    (Some(value), Some(env)) if same_value(key, value, &env) => None,
                    (Some(_), Some(_)) => Some(NO_LONGER_MATCHES),
                };
                match why {
                    None => remove.push(key.clone()),
                    Some(why) => kept.push(json!({ "key": key, "why": why })),
                }
            }
            remove
        });
        if let Ok((removed, _)) = &result
            && !removed.is_empty()
        {
            let _ = settings_store.reload_now();
            proof.forget();
        }
        (result, kept)
    })
    .await
    .map_err(|err| err.to_string());
    let (result, kept) = match unpin_result {
        Ok(outcome) => outcome,
        Err(err) => {
            warn!("settings.json unpin task failed: {err}");
            return error_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Octo could not finish updating settings.json.",
            );
        }
    };
    match result {
        Ok((removed, version)) => {
            if !removed.is_empty() {
                info!(
                    "{} let the environment decide {}",
                    AdminCaller::describe(caller.as_ref().map(|Extension(caller)| caller)),
                    removed.join(",")
                );
            }
            json_ok(&json!({ "removed": removed, "kept": kept, "version": version }))
        }
        Err(VersionedWriteError::Changed { version }) => object_result(
            StatusCode::CONFLICT,
            &json!({ "error": UNPIN_CHANGED_WORDS, "version": version }),
        ),
        Err(VersionedWriteError::Corrupt(e)) => {
            warn!("Refused to unpin: {} is not valid JSON", e.path.display());
            error_json(
                StatusCode::CONFLICT,
                &format!(
                    "{} Fix it in the Settings file page, or on disk at {}.",
                    e.message,
                    e.path.display()
                ),
            )
        }
        Err(VersionedWriteError::Io(e)) => {
            error!(
                "Failed to write {}: {e}",
                state.settings_writer.file_path().display()
            );
            error_json(StatusCode::INTERNAL_SERVER_ERROR, SAVE_FAILED_WORDS)
        }
    }
}

/// The version a write was made against, from `If-Match`: Some(version), or None for `*` (any
/// version). Without the header the write is refused with 428, so a page that never read a
/// version cannot write over a newer file.
pub(super) fn if_match(headers: &HeaderMap) -> Result<Option<String>, (StatusCode, &'static str)> {
    let Some(value) = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()) else {
        return Err((StatusCode::PRECONDITION_REQUIRED, NO_VERSION_WORDS));
    };
    let value = value.trim();
    if value == "*" {
        return Ok(None);
    }
    let value = value
        .strip_prefix("W/")
        .or_else(|| value.strip_prefix("w/"))
        .unwrap_or(value)
        .trim();
    let unquoted = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value)
        .trim();
    if unquoted.is_empty() {
        return Err((StatusCode::PRECONDITION_REQUIRED, NO_VERSION_WORDS));
    }
    Ok(Some(unquoted.to_string()))
}

/// The value at a two-level `Section:Key` path (`.` also separates), ignoring case; None when
/// absent or null.
pub(super) fn leaf<'a>(object: &'a JsonObject, path: &str) -> Option<&'a Node> {
    let (section, key) = path.split_once([':', '.'])?;
    let values = object
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(section))?
        .1
        .as_object()?;
    values
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value)
        .filter(|value| !matches!(value, Node::Null))
}

/// Whether a `Section:Key` path is a credential: a `SECRET_FIELDS` key or a `SECRET_MAPS` map.
pub(super) fn is_secret_key(path: &str) -> bool {
    let Some((section, key)) = path.split_once([':', '.']) else {
        return false;
    };
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    SECRET_FIELDS
        .iter()
        .any(|(s, k, _)| same(s, section) && same(k, key))
        || SECRET_MAPS
            .iter()
            .any(|(s, k, _)| same(s, section) && same(k, key))
}

/// Whether two values at `path` are the same as the configuration reads them: numbers by value
/// (a string of digits too), `true`/`false` alike as booleans or text, lists and objects item by
/// item, and other strings exactly, after the saved-address rules (`Subsonic:Url` without
/// trailing slashes, `Soulseek:WebUrl` trimmed).
pub(super) fn same_value(path: &str, a: &Node, b: &Node) -> bool {
    let path = path.replace('.', ":");
    same_node(&saved_address(&path, a), &saved_address(&path, b))
}

fn saved_address(path: &str, value: &Node) -> Node {
    match value {
        Node::String(text) if path.eq_ignore_ascii_case("Subsonic:Url") => {
            Node::String(octo_core::settings::normalize_server_url(text))
        }
        Node::String(text) if path.eq_ignore_ascii_case("Soulseek:WebUrl") => {
            Node::String(text.trim().to_string())
        }
        other => other.clone(),
    }
}

fn same_node(a: &Node, b: &Node) -> bool {
    match (a, b) {
        (Node::Null, Node::Null) => true,
        (Node::Bool(x), Node::Bool(y)) => x == y,
        (Node::Bool(on), Node::String(text)) | (Node::String(text), Node::Bool(on)) => {
            bool_text(text) == Some(*on)
        }
        (Node::Number(x), Node::Number(y)) => same_number(x, y),
        (Node::Number(x), Node::String(y)) | (Node::String(y), Node::Number(x)) => same_number(x, y.trim()),
        (Node::String(x), Node::String(y)) => x == y,
        (Node::Array(x), Node::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same_node(p, q))
        }
        (Node::Object(x), Node::Object(y)) => {
            x.len() == y.len()
                && x.iter().all(|(key, p)| {
                    y.iter()
                        .find(|(other, _)| other.eq_ignore_ascii_case(key))
                        .is_some_and(|(_, q)| same_node(p, q))
                })
                && y.iter().all(|(key, q)| {
                    x.iter()
                        .find(|(other, _)| other.eq_ignore_ascii_case(key))
                        .is_some_and(|(_, p)| same_node(p, q))
                })
        }
        _ => false,
    }
}

fn bool_text(text: &str) -> Option<bool> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("true") {
        Some(true)
    } else if text.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

fn same_number(a: &str, b: &str) -> bool {
    matches!((a.parse::<f64>(), b.parse::<f64>()), (Ok(x), Ok(y)) if x == y)
}

/// The text of a settings file that does not read, with every credential replaced by the
/// placeholder. A tolerant scan, not a parse: it walks strings, bare words and brackets, so a
/// broken file and a file on one line are masked alike. A string or bare word followed by `:` is
/// a key. A value is masked when its key names a credential in any section (`SECRET_FIELDS`),
/// and so is every value at any depth inside a `SECRET_MAPS` map. A credential string left open
/// is masked to the end of the text; an unquoted one to the next `,`, bracket or line end. A
/// comment's text is masked the same way, so a credential commented out does not show either.
pub(super) fn mask_unreadable(text: &str) -> String {
    mask_text(text, false)
}

/// [`mask_unreadable`] over `text`, every value in it a credential when `secret` is set.
fn mask_text(text: &str, secret: bool) -> String {
    /// One open object or list: the key last read in it, and whether every value in it is a
    /// credential.
    struct Frame {
        key: Option<String>,
        secret: bool,
    }
    let field = |name: &str| {
        SECRET_FIELDS
            .iter()
            .any(|(_, key, _)| key.eq_ignore_ascii_case(name))
    };
    let map = |name: &str| {
        SECRET_MAPS
            .iter()
            .any(|(_, key, _)| key.eq_ignore_ascii_case(name))
    };
    let masked = format!("\"{SECRET_PLACEHOLDER}\"");
    let chars: Vec<char> = text.chars().collect();
    let next_is_colon = |from: usize| chars[from..].iter().find(|c| !c.is_whitespace()) == Some(&':');
    let mut stack = vec![Frame { key: None, secret }];
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let top = stack.last().expect("the outermost frame is never popped");
        let secret_value = top.secret || top.key.as_deref().is_some_and(field);
        match c {
            '/' if chars.get(i + 1) == Some(&'/') => {
                let end = chars[i..]
                    .iter()
                    .position(|&c| c == '\n')
                    .map_or(chars.len(), |n| i + n);
                let inner: String = chars[i + 2..end].iter().collect();
                out.push_str("//");
                out.push_str(&mask_text(&inner, secret_value));
                i = end;
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                let close =
                    (i + 2..chars.len().saturating_sub(1)).find(|&n| chars[n] == '*' && chars[n + 1] == '/');
                let inner: String = chars[i + 2..close.unwrap_or(chars.len())].iter().collect();
                out.push_str("/*");
                out.push_str(&mask_text(&inner, secret_value));
                if close.is_some() {
                    out.push_str("*/");
                }
                i = close.map_or(chars.len(), |n| n + 2);
            }
            '{' | '[' => {
                let secret = top.secret || top.key.as_deref().is_some_and(|key| map(key) || field(key));
                stack.push(Frame { key: None, secret });
                out.push(c);
                i += 1;
            }
            '}' | ']' => {
                if stack.len() > 1 {
                    stack.pop();
                }
                if let Some(parent) = stack.last_mut() {
                    parent.key = None;
                }
                out.push(c);
                i += 1;
            }
            ',' => {
                if let Some(frame) = stack.last_mut() {
                    frame.key = None;
                }
                out.push(c);
                i += 1;
            }
            c if c == ':' || c.is_whitespace() => {
                out.push(c);
                i += 1;
            }
            '"' => {
                let mut end = i + 1;
                let mut closed = false;
                while end < chars.len() {
                    match chars[end] {
                        '\\' => end += 2,
                        '"' => {
                            closed = true;
                            break;
                        }
                        _ => end += 1,
                    }
                }
                let token_end = if closed { end + 1 } else { chars.len() };
                let inner: String = chars[i + 1..end.min(chars.len())].iter().collect();
                if closed && next_is_colon(token_end) {
                    if let Some(frame) = stack.last_mut() {
                        frame.key = Some(inner);
                    }
                    out.extend(&chars[i..token_end]);
                } else if secret_value && !inner.is_empty() {
                    out.push_str(&masked);
                } else {
                    out.extend(&chars[i..token_end]);
                }
                i = token_end;
            }
            _ => {
                let stops: &[char] = if secret_value {
                    &[',', '}', ']', '\n', '"']
                } else {
                    &['{', '}', '[', ']', ',', ':', '"', '/']
                };
                let end = chars[i + 1..]
                    .iter()
                    .position(|c| stops.contains(c) || (!secret_value && c.is_whitespace()))
                    .map_or(chars.len(), |n| i + 1 + n);
                let word: String = chars[i..end].iter().collect();
                if !secret_value && next_is_colon(end) {
                    if let Some(frame) = stack.last_mut() {
                        frame.key = Some(word.trim().to_string());
                    }
                    out.push_str(&word);
                } else if secret_value && word.trim() != "null" {
                    out.push_str(&masked);
                } else {
                    out.push_str(&word);
                }
                i = end;
            }
        }
    }
    out
}
