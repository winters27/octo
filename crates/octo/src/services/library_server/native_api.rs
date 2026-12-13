//! Navidrome's native API (`POST /auth/login` and `/api/*`) answered by Octo's own server in Octo
//! mode, for clients such as Feishin's "Navidrome" server type. Sign-in checks the person's Octo
//! password (throttled like every Octo sign-in) and hands out a token Octo signs; every answer to a
//! signed-in call carries a renewed one in `X-Nd-Authorization`, as Navidrome's `JWTRefresher`
//! does. Lists take Navidrome's `_start`, `_end`, `_sort` and `_order` and report their length in
//! `X-Total-Count`; a whole list goes out as its rows are read, [`CHUNK`] at a time. Every read
//! and write goes through the library queries, user data and permission checks the Subsonic
//! routes use.

mod account;
mod catalog;
mod playlists;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use futures::{StreamExt, stream};
use indexmap::IndexMap;
use octo_core::common::dotnet::unescape_data_string;
use serde_json::{Value, json};

use self::playlists::TrackRef;
use super::LibraryServer;
use super::query::LibraryScope;
use crate::services::accounts::{AccountAuthOutcome, AuthUser, Principal, extract_bearer_header};
use crate::services::manage::item_pictures::Shown;
use crate::services::own_library::service::REQUEST_OPEN_WAIT;
use crate::services::subsonic::subsonic_proxy_service::RawRelayResult;
use crate::services::user_data::{UserAnnotation, UserDataError};

/// How long a native token lasts: Navidrome's default `SessionTimeout`. Each answer renews it.
const SESSION: Duration = Duration::from_secs(48 * 60 * 60);
/// The largest sign-in body read, Navidrome's `MaxLoginBodySize`.
const LOGIN_BODY_LIMIT: usize = 8 * 1024;
/// The header a renewed token travels in, Navidrome's `UIAuthorizationHeader`.
pub(super) const TOKEN_HEADER: &str = "X-Nd-Authorization";
const NOT_SIGNED_IN: &str = "Not authenticated";
const WRONG_SIGN_IN: &str = "Invalid username or password";

/// What Navidrome says about the picture of a playlist or station: the file it was uploaded as, its
/// size, and the hash its web pages load it by.
fn picture_fields(value: &mut Value, id: &str, picture: Option<&Shown>) {
    let Some(fields) = value.as_object_mut() else {
        return;
    };
    if let Some(picture) = picture {
        fields.insert("uploadedImage".into(), json!(format!("{id}.jpg")));
        fields.insert("imageHash".into(), json!(picture.version));
        fields.insert("imageWidth".into(), json!(picture.width));
        fields.insert("imageHeight".into(), json!(picture.height));
    }
}

/// Which native surface a relayed endpoint names.
enum NativePath {
    Login,
    Api(Vec<String>),
}

/// Reads `auth/login` and `api/...` (segments decoded), or none for every other endpoint.
fn native_path(endpoint: &str) -> Option<NativePath> {
    let path = endpoint.split('?').next().unwrap_or("").trim_matches('/');
    let mut segments = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(unescape_data_string);
    let first = segments.next()?;
    if first.eq_ignore_ascii_case("auth") {
        let second = segments.next()?;
        return (second.eq_ignore_ascii_case("login") && segments.next().is_none())
            .then_some(NativePath::Login);
    }
    first
        .eq_ignore_ascii_case("api")
        .then(|| NativePath::Api(segments.collect()))
}

/// One signed-in native call.
pub(super) struct Call<'a> {
    pub user: &'a AuthUser,
    pub principal: Principal,
    pub method: &'a Method,
    pub path: &'a [String],
    pub params: &'a [(String, String)],
    pub headers: &'a HeaderMap,
    pub body: Option<&'a Bytes>,
}

impl Call<'_> {
    pub fn username(&self) -> &str {
        &self.user.username
    }

    pub fn is_admin(&self) -> bool {
        self.user.is_admin
    }

    /// The caller's libraries narrowed by any `library_id` filter, as `musicFolderId` narrows a
    /// Subsonic call: a library the caller can't see narrows to nothing.
    pub fn scope(&self) -> LibraryScope {
        let wanted: Vec<i64> = values(self.params, "library_id")
            .iter()
            .filter_map(|v| v.parse::<i64>().ok())
            .collect();
        match LibraryScope::for_principal(&self.principal, None) {
            LibraryScope::All if wanted.is_empty() => LibraryScope::All,
            LibraryScope::All => LibraryScope::Only(wanted),
            LibraryScope::Only(ids) if wanted.is_empty() => LibraryScope::Only(ids),
            LibraryScope::Only(ids) => {
                LibraryScope::Only(ids.into_iter().filter(|id| wanted.contains(id)).collect())
            }
        }
    }

    /// The body as JSON, or none when it is missing or not JSON.
    pub fn json_body(&self) -> Option<Value> {
        self.body.and_then(|body| serde_json::from_slice(body).ok())
    }

    /// The caller as a list written after the call returns reads for them.
    pub fn viewer(&self) -> Viewer {
        Viewer {
            principal: self.principal.clone(),
            username: self.user.username.clone(),
            scope: self.scope(),
        }
    }
}

/// Who a written list is read for: their account, name and libraries.
#[derive(Debug, Clone)]
pub(super) struct Viewer {
    pub principal: Principal,
    pub username: String,
    pub scope: LibraryScope,
}

/// What a written list reads, in its order: ids and places, never the rows themselves.
pub(super) enum RowPlan {
    Songs(Vec<String>),
    Albums {
        ids: Vec<String>,
        annotations: HashMap<String, UserAnnotation>,
    },
    Artists {
        ids: Vec<String>,
        annotations: HashMap<String, UserAnnotation>,
    },
    Tracks {
        playlist: String,
        entries: Vec<(usize, TrackRef)>,
    },
}

impl RowPlan {
    fn len(&self) -> usize {
        match self {
            RowPlan::Songs(ids) | RowPlan::Albums { ids, .. } | RowPlan::Artists { ids, .. } => ids.len(),
            RowPlan::Tracks { entries, .. } => entries.len(),
        }
    }
}

/// A list to write once the answer is on its way.
pub(super) struct Rows {
    viewer: Viewer,
    plan: RowPlan,
}

/// A reply's body, boxed: a list to write (its caller and plan) is a few hundred bytes and a JSON
/// value with ordered maps about eighty, and every refusal travels as a `Reply` in an `Err`, so
/// the reply itself stays a few words.
enum Content {
    Empty,
    Json(Box<Value>),
    Rows(Box<Rows>),
}

/// A native answer before it is written.
pub(super) struct Reply {
    status: StatusCode,
    content: Content,
    total: Option<usize>,
    retry_after: Option<u64>,
}

impl Reply {
    pub fn json(value: Value) -> Reply {
        Reply::with_status(StatusCode::OK, value)
    }

    pub fn with_status(status: StatusCode, value: Value) -> Reply {
        Reply {
            status,
            content: Content::Json(Box::new(value)),
            total: None,
            retry_after: None,
        }
    }

    /// Rows already written, with the length of the whole list in `X-Total-Count`.
    pub fn list(items: Vec<Value>, total: usize) -> Reply {
        Reply {
            status: StatusCode::OK,
            content: Content::Json(Box::new(Value::Array(items))),
            total: Some(total),
            retry_after: None,
        }
    }

    /// Rows read and written [`CHUNK`] at a time as the answer goes out, with the length of the
    /// whole list in `X-Total-Count`.
    pub fn rows(viewer: Viewer, plan: RowPlan, total: usize) -> Reply {
        Reply {
            status: StatusCode::OK,
            content: Content::Rows(Box::new(Rows { viewer, plan })),
            total: Some(total),
            retry_after: None,
        }
    }

    /// `{"error": message}`, the shape Navidrome's REST layer refuses with.
    pub fn error(status: StatusCode, message: &str) -> Reply {
        Reply::with_status(status, json!({ "error": message }))
    }

    pub fn no_content() -> Reply {
        Reply {
            status: StatusCode::NO_CONTENT,
            content: Content::Empty,
            total: None,
            retry_after: None,
        }
    }

    pub fn not_found() -> Reply {
        Reply::error(StatusCode::NOT_FOUND, "not found")
    }

    pub fn not_allowed() -> Reply {
        Reply::error(StatusCode::METHOD_NOT_ALLOWED, "405 Method Not Allowed")
    }

    pub fn forbidden() -> Reply {
        Reply::error(StatusCode::FORBIDDEN, "Permission denied")
    }

    pub fn bad_request(message: &str) -> Reply {
        Reply::error(StatusCode::BAD_REQUEST, message)
    }

    fn header_pairs(&self, token: Option<String>) -> Vec<(String, String)> {
        let mut pairs = Vec::new();
        if let Some(total) = self.total {
            pairs.push(("X-Total-Count".to_string(), total.to_string()));
        }
        if let Some(seconds) = self.retry_after {
            pairs.push(("Retry-After".to_string(), seconds.to_string()));
        }
        if let Some(token) = token {
            pairs.push((TOKEN_HEADER.to_string(), token));
        }
        pairs
    }
}

/// Adds `rows` to a JSON array being written, with a comma before every row but the first.
fn append_rows(out: &mut Vec<u8>, first: &mut bool, rows: &[Value]) {
    for row in rows {
        let Ok(written) = serde_json::to_vec(row) else {
            continue;
        };
        if *first {
            *first = false;
        } else {
            out.push(b',');
        }
        out.extend_from_slice(&written);
    }
}

/// `rows` as a JSON array sent as it is read: one chunk of [`CHUNK`] rows in memory at a time.
fn streamed_rows(server: Arc<LibraryServer>, rows: Rows) -> axum::body::Body {
    let len = rows.plan.len();
    let rows = Arc::new(rows);
    let mut first = true;
    let chunks = stream::iter((0..len).step_by(CHUNK))
        .then(move |start| {
            let (server, rows) = (Arc::clone(&server), Arc::clone(&rows));
            async move { server.row_chunk(&rows, start..(start + CHUNK).min(len)).await }
        })
        .map(move |chunk| {
            let mut out = Vec::with_capacity(chunk.len() * 1024);
            append_rows(&mut out, &mut first, &chunk);
            Ok::<Bytes, std::io::Error>(Bytes::from(out))
        });
    let open = stream::once(async { Ok::<Bytes, std::io::Error>(Bytes::from_static(b"[")) });
    let close = stream::once(async { Ok::<Bytes, std::io::Error>(Bytes::from_static(b"]")) });
    axum::body::Body::from_stream(open.chain(chunks).chain(close))
}

/// The answer as it goes out, a whole list written as its rows are read.
fn streamed(server: Arc<LibraryServer>, reply: Reply, token: Option<String>) -> Response {
    let pairs = reply.header_pairs(token);
    let body = match reply.content {
        Content::Empty => axum::body::Body::empty(),
        Content::Json(value) => axum::body::Body::from(serde_json::to_vec(&value).unwrap_or_default()),
        Content::Rows(rows) => streamed_rows(server, *rows),
    };
    let mut response = Response::new(body);
    *response.status_mut() = reply.status;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    for (name, value) in pairs {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            headers.insert(name, value);
        }
    }
    response
}

/// A user-data failure as Navidrome's playlist errors map it.
pub(super) fn user_data_reply(error: &UserDataError) -> Reply {
    match error {
        UserDataError::NotFound => Reply::not_found(),
        UserDataError::Forbidden => Reply::forbidden(),
        UserDataError::SmartPlaylistImmutable => Reply::error(StatusCode::CONFLICT, &error.to_string()),
        UserDataError::InvalidInput(message) => Reply::bad_request(message),
        UserDataError::Store(_) | UserDataError::Io(_) => {
            Reply::error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string())
        }
    }
}

/// Every non-empty value of `key` (repeated keys and comma lists alike), ignoring case.
pub(super) fn values(params: &[(String, String)], key: &str) -> Vec<String> {
    params
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(key))
        .flat_map(|(_, v)| v.split(','))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .collect()
}

/// The last non-empty value of `key`.
pub(super) fn value<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .rev()
        .find(|(k, v)| k.eq_ignore_ascii_case(key) && !v.trim().is_empty())
        .map(|(_, v)| v.trim())
}

/// A `true`/`false` filter value.
pub(super) fn flag(params: &[(String, String)], key: &str) -> Option<bool> {
    match value(params, key)?.to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// How many rows one read fills before they are written out.
pub(super) const CHUNK: usize = 1_000;

/// The most rows one `_start`/`_end` window holds. Feishin asks for windows only where it pages
/// on by `X-Total-Count` (list views, play all), in pages far below this.
pub(super) const MAX_PAGE: usize = 5_000;

/// The rows a list call asks for. Navidrome reads an `_end` that is missing or not past `_start`
/// (`_end=-1`, `_end=0`) as every row from `_start` on, and Feishin asks for a whole album,
/// playlist, artist's songs, genre list or playlist list that way and never pages it, so that
/// answer holds every row, read and written [`CHUNK`] at a time. A window holds at most
/// [`MAX_PAGE`] rows, and `X-Total-Count` always gives the whole list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    Window { offset: usize, limit: usize },
    Rest { offset: usize },
}

impl Page {
    pub fn of(params: &[(String, String)]) -> Page {
        Page::capped(params, MAX_PAGE)
    }

    /// [`Page::of`] with windows of at most `cap` rows.
    pub fn capped(params: &[(String, String)], cap: usize) -> Page {
        let number = |key: &str| value(params, key).and_then(|v| v.parse::<i64>().ok());
        let start = number("_start").unwrap_or(0).max(0);
        let offset = usize::try_from(start).unwrap_or(0);
        match number("_end") {
            Some(end) if end > start => Page::Window {
                offset,
                limit: usize::try_from(end - start).unwrap_or(usize::MAX).min(cap),
            },
            _ => Page::Rest { offset },
        }
    }

    pub fn offset(self) -> usize {
        match self {
            Page::Window { offset, .. } | Page::Rest { offset } => offset,
        }
    }

    /// The most rows the page holds, or none for every row from its offset on.
    pub fn limit(self) -> Option<usize> {
        match self {
            Page::Window { limit, .. } => Some(limit),
            Page::Rest { .. } => None,
        }
    }

    pub fn apply<T>(self, rows: Vec<T>) -> Vec<T> {
        rows.into_iter()
            .skip(self.offset())
            .take(self.limit().unwrap_or(usize::MAX))
            .collect()
    }
}

/// `_sort` in Navidrome's snake case (`songCount` is `song_count`) and whether `_order` is `DESC`.
pub(super) fn sort_of(params: &[(String, String)]) -> (String, bool) {
    let sort = value(params, "_sort").map(snake_case).unwrap_or_default();
    let desc = value(params, "_order").is_some_and(|order| order.eq_ignore_ascii_case("desc"));
    (sort, desc)
}

fn snake_case(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    for (i, c) in raw.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

impl LibraryServer {
    /// The native answer to an `auth/login` or `api/...` call as it goes out to the client, a
    /// whole list written as it is read; none for every other endpoint.
    pub(super) async fn respond_native(
        self: Arc<Self>,
        endpoint: &str,
        method: &Method,
        params: &[(String, String)],
        headers: &HeaderMap,
        body: Option<&Bytes>,
        client_ip: Option<IpAddr>,
    ) -> Option<Response> {
        let (reply, token) = self
            .native_reply(endpoint, method, params, headers, body, client_ip)
            .await?;
        Some(streamed(self, reply, token))
    }

    /// The native answer read whole, for an Octo answer in the catch-all that reads the native
    /// answer before it answers (Radio playlists, held playlists); none for every other endpoint
    /// (the Subsonic dispatch answers those).
    pub(super) async fn answer_native(
        &self,
        endpoint: &str,
        method: &Method,
        params: &[(String, String)],
        headers: &HeaderMap,
        body: Option<&Bytes>,
        client_ip: Option<IpAddr>,
    ) -> Option<RawRelayResult> {
        let (reply, token) = self
            .native_reply(endpoint, method, params, headers, body, client_ip)
            .await?;
        let response_headers = reply.header_pairs(token);
        let body = match &reply.content {
            Content::Empty => Bytes::new(),
            Content::Json(value) => Bytes::from(serde_json::to_vec(value).unwrap_or_default()),
            Content::Rows(rows) => Bytes::from(self.written_rows(rows).await),
        };
        Some(RawRelayResult {
            status: reply.status.as_u16(),
            body,
            content_type: Some("application/json".to_string()),
            response_headers,
        })
    }

    /// The answer and the renewed token it carries, before either is written.
    async fn native_reply(
        &self,
        endpoint: &str,
        method: &Method,
        params: &[(String, String)],
        headers: &HeaderMap,
        body: Option<&Bytes>,
        client_ip: Option<IpAddr>,
    ) -> Option<(Reply, Option<String>)> {
        let path = native_path(endpoint)?;
        let ip = client_ip.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let segments = match path {
            NativePath::Login => return Some((self.native_login(method, body, ip).await, None)),
            NativePath::Api(segments) => segments,
        };
        let user = match self.native_caller(params, headers, ip).await {
            Ok(user) => user,
            Err(refused) => return Some((refused, None)),
        };
        self.own_library.wait_while_opening(REQUEST_OPEN_WAIT).await;
        let call = Call {
            user: &user,
            principal: Principal::User(user.clone()),
            method,
            path: &segments,
            params,
            headers,
            body,
        };
        let reply = self.route_native(&call).await;
        let renewed = self.accounts.issue_jwt(&user, SESSION).await.ok();
        Some((reply, renewed))
    }

    /// Every row of `rows` as one JSON array, read [`CHUNK`] rows at a time.
    async fn written_rows(&self, rows: &Rows) -> Vec<u8> {
        let len = rows.plan.len();
        let mut out = vec![b'['];
        let mut first = true;
        for start in (0..len).step_by(CHUNK) {
            let chunk = self.row_chunk(rows, start..(start + CHUNK).min(len)).await;
            append_rows(&mut out, &mut first, &chunk);
        }
        out.push(b']');
        out
    }

    /// Rows `range` of a written list, read from the library and user data now.
    async fn row_chunk(&self, rows: &Rows, range: Range<usize>) -> Vec<Value> {
        let viewer = &rows.viewer;
        match &rows.plan {
            RowPlan::Songs(ids) => self.song_chunk(viewer, ids[range].to_vec()).await,
            RowPlan::Albums { ids, annotations } => {
                self.album_chunk(viewer, ids[range].to_vec(), annotations).await
            }
            RowPlan::Artists { ids, annotations } => {
                self.artist_chunk(viewer, ids[range].to_vec(), annotations).await
            }
            RowPlan::Tracks { playlist, entries } => {
                self.track_chunk(viewer, playlist, &entries[range]).await
            }
        }
    }

    /// The signed-in caller of a native call: the token in `X-Nd-Authorization` (or
    /// `Authorization`) as `Bearer <token>`, or a `jwt` parameter, as Navidrome reads it.
    async fn native_caller(
        &self,
        params: &[(String, String)],
        headers: &HeaderMap,
        ip: IpAddr,
    ) -> Result<AuthUser, Reply> {
        let token = extract_bearer_header(headers).or_else(|| value(params, "jwt").map(str::to_string));
        let Some(token) = token else {
            return Err(Reply::error(StatusCode::UNAUTHORIZED, NOT_SIGNED_IN));
        };
        let mut credentials = IndexMap::new();
        credentials.insert("jwt".to_string(), token);
        match self.accounts.authenticate_params(&credentials, None, ip).await {
            AccountAuthOutcome::Accepted(user) => Ok(user),
            AccountAuthOutcome::RateLimited(wait) => Err(rate_limited(wait)),
            _ => Err(Reply::error(StatusCode::UNAUTHORIZED, NOT_SIGNED_IN)),
        }
    }

    /// `POST /auth/login` with `{"username", "password"}`: Navidrome's sign-in answer, with a
    /// token Octo signs and a Subsonic salt and token made from the person's password.
    async fn native_login(&self, method: &Method, body: Option<&Bytes>, ip: IpAddr) -> Reply {
        if method != Method::POST {
            return Reply::not_allowed();
        }
        let body: &[u8] = body.map_or(&[], |sent| sent.as_ref());
        if body.len() > LOGIN_BODY_LIMIT {
            return Reply::error(StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
        }
        let Ok(Value::Object(sent)) = serde_json::from_slice::<Value>(body) else {
            return Reply::error(StatusCode::UNPROCESSABLE_ENTITY, "invalid request payload");
        };
        let text = |key: &str| sent.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        let (username, password) = (text("username"), text("password"));
        let user = match self.accounts.verify_password(&username, &password, ip).await {
            AccountAuthOutcome::Accepted(user) => user,
            AccountAuthOutcome::RateLimited(wait) => return rate_limited(wait),
            _ => return Reply::error(StatusCode::UNAUTHORIZED, WRONG_SIGN_IN),
        };
        let Ok(token) = self.accounts.issue_jwt(&user, SESSION).await else {
            return Reply::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Unknown error authenticating user. Please try again",
            );
        };
        let mut answer = json!({
            "id": user.id,
            "name": if user.display_name.trim().is_empty() { &user.username } else { &user.display_name },
            "username": user.username,
            "isAdmin": user.is_admin,
            "token": token,
        });
        if let Some((salt, subsonic_token)) = self.accounts.subsonic_token_for(&user).await {
            answer["subsonicSalt"] = json!(salt);
            answer["subsonicToken"] = json!(subsonic_token);
        }
        Reply::json(answer)
    }

    async fn route_native(&self, call: &Call<'_>) -> Reply {
        let Some(first) = call.path.first() else {
            return Reply::not_found();
        };
        match first.to_ascii_lowercase().as_str() {
            "song" => self.native_songs(call).await,
            "album" => self.native_albums(call).await,
            "artist" => self.native_artists(call).await,
            "genre" => self.native_genres(call).await,
            "tag" => self.native_tags(call).await,
            "playlist" => self.native_playlists(call).await,
            "queue" => self.native_queue(call).await,
            "radio" => self.native_radios(call).await,
            "user" => self.native_users(call).await,
            "share" => self.native_shares(call).await,
            "keepalive" if call.method == Method::GET => {
                Reply::json(json!({ "response": "ok", "id": "keepalive" }))
            }
            _ => Reply::not_found(),
        }
    }
}

fn rate_limited(wait: Duration) -> Reply {
    let mut reply = Reply::error(
        StatusCode::TOO_MANY_REQUESTS,
        "Too many failed sign-in attempts. Try again later.",
    );
    reply.retry_after = Some(wait.as_secs().max(1));
    reply
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn native_paths_are_read_and_others_left_alone() {
        assert!(matches!(native_path("auth/login"), Some(NativePath::Login)));
        assert!(matches!(native_path("/AUTH/Login/"), Some(NativePath::Login)));
        assert!(native_path("auth/logout").is_none());
        assert!(native_path("rest/ping.view").is_none());
        match native_path("api/playlist/p%201/tracks") {
            Some(NativePath::Api(segments)) => assert_eq!(segments, vec!["playlist", "p 1", "tracks"]),
            _ => panic!("api path"),
        }
    }

    #[test]
    fn pages_follow_start_and_end() {
        let params = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        assert_eq!(
            Page::of(&params(&[("_start", "10"), ("_end", "35")])),
            Page::Window {
                offset: 10,
                limit: 25
            }
        );
        for (whole, offset) in [
            (params(&[("_start", "0"), ("_end", "-1")]), 0),
            (params(&[("_start", "0"), ("_end", "0")]), 0),
            (params(&[("_start", "40")]), 40),
            (params(&[("_start", "7"), ("_end", "6")]), 7),
            (params(&[]), 0),
        ] {
            assert_eq!(Page::of(&whole), Page::Rest { offset });
            assert_eq!(Page::of(&whole).limit(), None);
        }
        assert_eq!(
            Page::of(&params(&[("_start", "0"), ("_end", "9999999")])).limit(),
            Some(MAX_PAGE)
        );
        let lowered = Page::capped(&params(&[("_start", "1"), ("_end", "9")]), 2);
        assert_eq!(lowered, Page::Window { offset: 1, limit: 2 });
        assert_eq!(lowered.apply(vec![1, 2, 3, 4, 5]), vec![2, 3]);
        let rest = Page::capped(&params(&[("_start", "1"), ("_end", "-1")]), 2);
        assert_eq!(rest.apply(vec![1, 2, 3, 4, 5]), vec![2, 3, 4, 5]);
        assert_eq!(
            Page::capped(&params(&[("_start", "0"), ("_end", "1")]), 2).limit(),
            Some(1)
        );
        let mut out = Vec::new();
        let mut first = true;
        append_rows(&mut out, &mut first, &[json!(1), json!({ "a": 2 })]);
        append_rows(&mut out, &mut first, &[]);
        append_rows(&mut out, &mut first, &[json!("three")]);
        assert_eq!(String::from_utf8(out).expect("utf-8"), r#"1,{"a":2},"three""#);
        assert_eq!(snake_case("songCount"), "song_count");
        assert_eq!(snake_case("starred_at"), "starred_at");
    }
}
