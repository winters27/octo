//! `getAlbumInfo2`/`getAlbumInfo` (one answer for both, `albumInfo`, as Navidrome gives) and
//! `getArtistInfo2`/`getArtistInfo` (each answers its own element, `artistInfo2`/`artistInfo`).

use std::time::Duration;

use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use octo_subsonic::xml::{XElement, XNode};
use serde_json::Value;

use super::action_helpers::SubsonicCall;
use super::browsing::artist_artwork;
use super::caller_checks::as_json;
use crate::app::AppState;

pub async fn get_album_info2(State(state): State<AppState>, req: Request) -> Response {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return response,
    };
    let format = call.format.as_str();
    let builder = &state.subsonic_response_builder;
    let id = call.param_or("id", "");
    let (is_external, provider, external_id) = state.local_library.parse_song_id(id);

    if is_external {
        let album = state
            .metadata_service
            .get_album(
                provider.as_deref().unwrap_or(""),
                external_id.as_deref().unwrap_or(""),
            )
            .await;
        let url = album.and_then(|album| album.cover_art_url).unwrap_or_default();
        return builder
            .create_info_response(
                format,
                "albumInfo",
                &[
                    ("notes", ""),
                    ("smallImageUrl", &url),
                    ("mediumImageUrl", &url),
                    ("largeImageUrl", &url),
                ],
            )
            .into_response();
    }

    if state.settings.startup_mode().is_octo() {
        return super::library_album_info::reply(&state, &call).await;
    }

    // Always the v2 endpoint upstream, even for a v1 request.
    match call
        .proxy
        .relay_safe("rest/getAlbumInfo2", &call.parameters)
        .await
    {
        Some(relay) => call.file(&relay.body, relay.content_type.as_deref()),
        None => builder.create_response(format, "albumInfo").into_response(),
    }
}

/// Related artists an outside artist's page lists when the client names no count, and the
/// most it ever lists.
const SIMILAR_ARTISTS: i32 = 20;
const MAX_SIMILAR_ARTISTS: i32 = 50;

/// Which of the artist info pair a client called: each answers its own element and asks
/// Navidrome for its own version.
#[derive(Debug, Clone, Copy)]
enum ArtistInfoVersion {
    V1,
    V2,
}

impl ArtistInfoVersion {
    fn element(self) -> &'static str {
        match self {
            ArtistInfoVersion::V1 => "artistInfo",
            ArtistInfoVersion::V2 => "artistInfo2",
        }
    }

    fn upstream(self) -> &'static str {
        match self {
            ArtistInfoVersion::V1 => "rest/getArtistInfo",
            ArtistInfoVersion::V2 => "rest/getArtistInfo2",
        }
    }
}

pub async fn get_artist_info(State(state): State<AppState>, req: Request) -> Response {
    artist_info(state, req, ArtistInfoVersion::V1).await
}

pub async fn get_artist_info2(State(state): State<AppState>, req: Request) -> Response {
    artist_info(state, req, ArtistInfoVersion::V2).await
}

async fn artist_info(state: AppState, req: Request, version: ArtistInfoVersion) -> Response {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return response,
    };
    let format = call.format.as_str();
    let builder = &state.subsonic_response_builder;
    let id = call.param_or("id", "");
    let (is_external, provider, external_id) = state.local_library.parse_song_id(id);

    if is_external {
        let provider = provider.as_deref().unwrap_or("");
        let external_id = external_id.as_deref().unwrap_or("");
        let artist = state.metadata_service.get_artist(provider, external_id).await;
        let name = artist.as_ref().map(|a| a.name.clone()).unwrap_or_default();
        let url = artist.and_then(|artist| artist.image_url).unwrap_or_default();
        let count = call
            .param_or("count", "")
            .trim()
            .parse::<i32>()
            .ok()
            .filter(|c| *c >= 0)
            .unwrap_or(SIMILAR_ARTISTS)
            .min(MAX_SIMILAR_ARTISTS);
        let (biography, similar) = tokio::join!(
            state.last_fm.artist_biography(&name),
            state
                .metadata_service
                .get_related_artists(provider, external_id, count),
        );
        let biography = biography.unwrap_or_default();
        return builder
            .create_artist_info_response(
                format,
                version.element(),
                &[
                    ("biography", &biography),
                    ("smallImageUrl", &url),
                    ("mediumImageUrl", &url),
                    ("largeImageUrl", &url),
                ],
                &similar,
            )
            .into_response();
    }

    let Some(relay) = call.proxy.relay_safe(version.upstream(), &call.parameters).await else {
        return builder.create_response(format, version.element()).into_response();
    };
    if !state.settings.current().subsonic.outside_music.shows_outside()
        || has_artist_image(&relay.body, relay.content_type.as_deref(), version.element())
    {
        return call.file(&relay.body, relay.content_type.as_deref());
    }
    let Some(name) = relayed_artist_name(&call).await else {
        return call.file(&relay.body, relay.content_type.as_deref());
    };
    let artwork = tokio::time::timeout(Duration::from_secs(4), artist_artwork(&state, &name, None, true))
        .await
        .ok()
        .flatten();
    let Some(url) = artwork.and_then(|art| art.image_url) else {
        return call.file(&relay.body, relay.content_type.as_deref());
    };
    match with_artist_image(
        &relay.body,
        relay.content_type.as_deref(),
        version.element(),
        &url,
    ) {
        Some(bytes) => {
            let body = bytes::Bytes::from(bytes);
            call.file(&body, relay.content_type.as_deref())
        }
        None => call.file(&relay.body, relay.content_type.as_deref()),
    }
}

async fn relayed_artist_name(call: &SubsonicCall) -> Option<String> {
    let relay = call
        .proxy
        .relay_safe("rest/getArtist", &as_json(&call.parameters))
        .await?;
    let document: Value = serde_json::from_slice(&relay.body).ok()?;
    let name = document
        .pointer("/subsonic-response/artist/name")?
        .as_str()?
        .trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn is_json_result(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|kind| kind.to_ascii_lowercase().contains("json"))
}

fn find_element<'a>(element: &'a XElement, namespace: Option<&str>, name: &str) -> Option<&'a XElement> {
    if element.is(namespace, name) {
        return Some(element);
    }
    element
        .elements()
        .find_map(|child| find_element(child, namespace, name))
}

fn find_element_mut<'a>(
    element: &'a mut XElement,
    namespace: Option<&str>,
    name: &str,
) -> Option<&'a mut XElement> {
    if element.is(namespace, name) {
        return Some(element);
    }
    for node in &mut element.content {
        if let XNode::Element(child) = node
            && let Some(found) = find_element_mut(child, namespace, name)
        {
            return Some(found);
        }
    }
    None
}

fn has_artist_image(body: &[u8], content_type: Option<&str>, key: &str) -> bool {
    const FIELDS: [&str; 3] = ["smallImageUrl", "mediumImageUrl", "largeImageUrl"];
    if is_json_result(content_type) {
        let Ok(document) = serde_json::from_slice::<Value>(body) else {
            return false;
        };
        let Some(info) = document
            .get("subsonic-response")
            .and_then(|response| response.get(key))
            .and_then(Value::as_object)
        else {
            return false;
        };
        FIELDS.iter().any(|field| {
            info.get(*field)
                .and_then(Value::as_str)
                .is_some_and(|url| !url.trim().is_empty())
        })
    } else {
        let Ok(root) = XElement::parse(&String::from_utf8_lossy(body)) else {
            return false;
        };
        let namespace = root.namespace.clone();
        let Some(info) = find_element(&root, namespace.as_deref(), key) else {
            return false;
        };
        info.elements()
            .any(|child| FIELDS.contains(&child.name.as_str()) && !child.value().trim().is_empty())
    }
}

fn with_artist_image(body: &[u8], content_type: Option<&str>, key: &str, url: &str) -> Option<Vec<u8>> {
    const FIELDS: [&str; 3] = ["smallImageUrl", "mediumImageUrl", "largeImageUrl"];
    if is_json_result(content_type) {
        let mut document: Value = serde_json::from_slice(body).ok()?;
        let info = document
            .get_mut("subsonic-response")?
            .get_mut(key)?
            .as_object_mut()?;
        for field in FIELDS {
            let missing = info
                .get(field)
                .and_then(Value::as_str)
                .is_none_or(|value| value.trim().is_empty());
            if missing {
                info.insert(field.to_string(), Value::String(url.to_string()));
            }
        }
        serde_json::to_vec(&document).ok()
    } else {
        let mut root = XElement::parse(&String::from_utf8_lossy(body)).ok()?;
        let namespace = root.namespace.clone();
        let info = find_element_mut(&mut root, namespace.as_deref(), key)?;
        for field in FIELDS {
            let present = info
                .elements()
                .any(|child| child.name == field && child.namespace.as_deref() == namespace.as_deref());
            if present {
                if let Some(child) = info
                    .elements_mut()
                    .find(|child| child.name == field && child.namespace.as_deref() == namespace.as_deref())
                    && child.value().trim().is_empty()
                {
                    child.content = vec![XNode::Text(url.to_string())];
                }
            } else {
                let mut child = XElement::in_namespace(namespace.as_deref(), field);
                child.content.push(XNode::Text(url.to_string()));
                info.push(child);
            }
        }
        Some(root.to_xml_string().into_bytes())
    }
}
