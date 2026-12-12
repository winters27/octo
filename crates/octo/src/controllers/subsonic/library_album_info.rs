//! `getAlbumInfo` / `getAlbumInfo2` for a library album in Octo mode, the way Navidrome answers
//! them (`server/subsonic/browsing.go` `GetAlbumInfo`): for the album, or a song's album, that
//! the caller can see, its notes and Last.fm page from [`crate::services::album_notes`], the
//! MusicBrainz release id from its tags, and its cover at 300, 600 and 1200 pixels as public
//! links. Those links are `getAlbumImage`, which takes no sign-in: each is signed for its cover
//! id and size, as Navidrome's public image links carry a token.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, ETAG, LAST_MODIFIED};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use octo_core::family::codes::constant_time_eq;
use octo_store::Store;
use rusqlite::OptionalExtension;

use super::accounts::authenticate_octo_call;
use super::action_helpers::SubsonicCall;
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::accounts::Principal;
use crate::services::album_notes::{AlbumFacts, Sources};
use crate::services::family::web_session::hmac_sha256;
use crate::services::library_server::in_process::InProcessLibrary;
use crate::services::library_server::query::{AlbumItem, LibraryQuery, LibraryScope, QueryError};
use crate::services::library_server::response::{self, WireFormat};
use crate::services::wiki_summary;

/// The cover links an answer carries, by key, with their size: Navidrome's three.
pub const LINK_SIZES: [(&str, u32); 3] = [
    ("smallImageUrl", 300),
    ("mediumImageUrl", 600),
    ("largeImageUrl", 1200),
];
/// The largest side a link may ask for.
pub const MAX_SIZE: u32 = 2400;
pub const LINK_NOT_VALID: &str = "That picture link is not valid.";

pub(crate) fn routes() -> RouteSet {
    RouteSet::new().subsonic("getAlbumImage", get(get_album_image))
}

/// The `albumInfo` answer for a library album; error 10 without an id, 70 for an id that names
/// no album or song the caller can see.
pub async fn reply(state: &AppState, call: &SubsonicCall) -> Response {
    let fmt = WireFormat::from_params(call.param("f"), call.param("callback"));
    let principal = match authenticate_octo_call(state, call).await {
        Ok(principal) => principal,
        Err(refused) => return *refused,
    };
    let Some(id) = call.param("id").map(str::trim).filter(|id| !id.is_empty()) else {
        return response::error(&fmt, 10, "Required parameter 'id' is missing").into_response();
    };
    let Some(store) = state.own_library.request_store().await else {
        return not_found(&fmt);
    };
    let scope = LibraryScope::for_principal(&principal, None);
    let album = match album_of(&LibraryQuery::new(store.clone()), id, scope).await {
        Ok(Some(album)) => album,
        Ok(None) => return not_found(&fmt),
        Err(error) => return response::error(&fmt, 0, &error.to_string()).into_response(),
    };
    let facts = AlbumFacts {
        id: album.id.clone(),
        name: album.name.clone(),
        artist: album.artist.clone(),
        release_id: album.mbz_album_id.clone(),
        release_group_id: release_group_of(&store, &album.id).await,
    };
    let sources = Sources {
        music_brainz: Arc::clone(&state.music_brainz),
        last_fm: Arc::clone(&state.last_fm),
        languages: wiki_summary::languages(&state.settings.current().metadata),
    };
    let notes = state.album_notes.notes(&facts, &sources).await;

    let mut fields: Vec<(&str, String)> = Vec::new();
    let mut add = |name: &'static str, value: &str| {
        if !value.trim().is_empty() {
            fields.push((name, value.trim().to_string()));
        }
    };
    add("notes", &notes.notes);
    add("musicBrainzId", &album.mbz_album_id);
    add("lastFmUrl", &notes.last_fm_url);
    for (name, link) in cover_links(state, call, &principal, &album.cover_art) {
        add(name, &link);
    }
    response::artist_info(&fmt, "albumInfo", &fields).into_response()
}

fn not_found(fmt: &WireFormat) -> Response {
    response::error(fmt, 70, "Album not found").into_response()
}

/// The album `id` names, or the album of the song it names, within `scope`.
async fn album_of(
    query: &LibraryQuery,
    id: &str,
    scope: LibraryScope,
) -> Result<Option<AlbumItem>, QueryError> {
    if let Some(album) = query
        .get_albums_by_ids(vec![id.to_string()], scope.clone())
        .await?
        .pop()
    {
        return Ok(Some(album));
    }
    let Some(song) = query.get_song(id.to_string(), scope.clone()).await? else {
        return Ok(None);
    };
    Ok(query.get_albums_by_ids(vec![song.album_id], scope).await?.pop())
}

/// The release group id from the album's tags; empty when it has none or it cannot be read.
async fn release_group_of(store: &Store, album_id: &str) -> String {
    let id = album_id.to_string();
    store
        .read(move |conn| {
            conn.query_row(
                "SELECT mbz_release_group_id FROM album WHERE id = ?1",
                [id],
                |row| row.get::<_, String>(0),
            )
            .optional()
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// The signed cover links, absolute on the address the client called; none for a caller
/// without the cover art role, as `getCoverArt` refuses them.
fn cover_links(
    state: &AppState,
    call: &SubsonicCall,
    principal: &Principal,
    cover_id: &str,
) -> Vec<(&'static str, String)> {
    let may_see = match principal {
        Principal::User(user) => user.is_admin || user.roles.cover_art_role,
        Principal::System => true,
    };
    if !may_see || !valid_cover_id(cover_id) {
        return Vec::new();
    }
    let Some(key) = state.accounts.image_url_key() else {
        return Vec::new();
    };
    let base = origin(&call.scheme(), &call.host());
    LINK_SIZES
        .iter()
        .map(|(name, size)| (*name, format!("{base}{}", signed_path(&key, cover_id, *size))))
        .collect()
}

/// `scheme://host` for a Host header that is a bare host, else empty (the links stay relative).
fn origin(scheme: &str, host: &str) -> String {
    let host = host.trim();
    let bare = !host.is_empty()
        && host.len() <= 253
        && !host.bytes().any(|b| {
            b.is_ascii_control() || b.is_ascii_whitespace() || matches!(b, b'/' | b'\\' | b'@' | b'?' | b'#')
        });
    let scheme = if scheme.eq_ignore_ascii_case("https") {
        "https"
    } else {
        "http"
    };
    if bare {
        format!("{scheme}://{host}")
    } else {
        String::new()
    }
}

/// A cover id a link may carry: 1 to 128 of `[A-Za-z0-9_-]`.
pub fn valid_cover_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn signed_text(id: &str, size: u32) -> String {
    format!("album|{id}|{size}")
}

/// The link signature over `album|id|size`: lower-case hex.
pub fn signature(key: &[u8; 32], id: &str, size: u32) -> String {
    hex::encode(hmac_sha256(key, signed_text(id, size).as_bytes()))
}

/// The `getAlbumImage` path for cover `id` at `size` pixels.
pub fn signed_path(key: &[u8; 32], id: &str, size: u32) -> String {
    format!(
        "/rest/getAlbumImage?id={id}&size={size}&sig={}",
        signature(key, id, size)
    )
}

fn check(key: &[u8; 32], id: &str, size: u32, sig: &str) -> bool {
    let Ok(given) = hex::decode(sig.trim()) else {
        return false;
    };
    constant_time_eq(&given, &hmac_sha256(key, signed_text(id, size).as_bytes()))
}

/// `getAlbumImage?id&size&sig`: no sign-in; the signature is checked in constant time, and the
/// cover is read as the library server reads it.
pub async fn get_album_image(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let refused = || (StatusCode::FORBIDDEN, LINK_NOT_VALID).into_response();
    let missing = || StatusCode::NOT_FOUND.into_response();
    let value = |name: &str| query.get(name).map_or("", |value| value.trim());
    let (id, sig) = (value("id"), value("sig"));
    let Ok(size) = value("size").parse::<u32>() else {
        return refused();
    };
    let Some(key) = state.accounts.image_url_key() else {
        return refused();
    };
    if !valid_cover_id(id) || size == 0 || size > MAX_SIZE || !check(&key, id, size, sig) {
        return refused();
    }
    let Some(store) = state.own_library.request_store().await else {
        return missing();
    };
    let requested = i32::try_from(size).ok();
    match InProcessLibrary::new(store).cover(id, requested).await {
        Some(found) => (
            [
                (CONTENT_TYPE, found.content_type),
                (LAST_MODIFIED, found.last_modified),
                (ETAG, found.etag),
            ],
            found.bytes,
        )
            .into_response(),
        None => missing(),
    }
}
