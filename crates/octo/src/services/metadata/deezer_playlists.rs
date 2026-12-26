//! Public playlist search, metadata, and tracklists from Deezer's open API.
//!
//! All endpoints used here (`/search/playlist`, `/playlist/{id}`, `/playlist/{id}/tracks`)
//! are keyless and share [`DeezerMetadataService`]'s rate limiter, in-flight coalescing, and
//! generation-scoped cache. Transient failures are never cached.

use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, Utc};
use octo_core::common::dotnet::{self, escape_data_string, is_blank};
use octo_core::common::playlist_id_helper;
use octo_core::json::element::{ElementResult, enumerate_array, get_int64, str_prop, try_get_property};
use octo_core::metadata::deezer_image::deezer_image;
use octo_core::models::subsonic::ExternalPlaylist;
use serde_json::Value;
use tracing::{debug, warn};

use super::{
    Cached, DeezerMetadataService, NEGATIVE_TTL, PARTIAL_TTL, bool_prop, catalog_explicit, data_array, int,
    is_partial,
};

/// Upper bound on playlists requested per search query.
const PLAYLIST_SEARCH_MAX: i32 = 25;

/// Upper bound on tracks read from one playlist, matching `ALBUM_TRACKS_LIMIT`.
const PLAYLIST_TRACKS_LIMIT: i32 = 300;

/// Public playlists change more often than studio albums, so keep search hits brief.
const PLAYLIST_SEARCH_TTL: Duration = Duration::from_secs(30 * 60);

/// Playlist summaries and tracklists stay fresh for an hour.
const PLAYLIST_TTL: Duration = Duration::from_secs(60 * 60);

/// One track inside a Deezer playlist.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaylistTrack {
    pub title: String,
    pub artist: String,
    pub artist_id: Option<String>,
    pub album: Option<String>,
    pub album_id: Option<String>,
    pub album_cover_url: Option<String>,
    pub duration: Option<i32>,
    pub isrc: Option<String>,
    pub explicit_content: Option<i32>,
}

impl DeezerMetadataService {
    /// Search public Deezer playlists matching `query`.
    ///
    /// Empty playlists (`nb_tracks <= 0`), private entries, and untitled rows are dropped.
    /// Every returned summary also seeds the single-playlist cache (`ps|{id}`) when absent,
    /// so immediate `getCoverArt` and `getAlbum` calls for search results avoid extra API calls.
    pub async fn search_playlists(&self, query: &str, limit: i32) -> Vec<ExternalPlaylist> {
        if is_blank(query) || limit <= 0 {
            return Vec::new();
        }
        let take = limit.clamp(1, PLAYLIST_SEARCH_MAX);
        let generation = self.generation();
        let key = dotnet::to_lower_invariant(&format!("pls|{query}|{take}"));
        if let Some(Cached::PlaylistHits(cached)) = self.get_cached(&key) {
            return cached;
        }

        let url = format!(
            "{}/search/playlist?q={}&limit={take}",
            self.base(),
            escape_data_string(query)
        );
        let r = self.get_json(&url, false).await;
        if r.transient {
            return Vec::new();
        }
        let partial = is_partial(r.doc.as_ref());
        let mut playlists = match parse_playlist_search(r.doc.as_ref()) {
            Ok(list) => list,
            Err(e) => {
                debug!("deezer playlist search '{query}' failed: {e}");
                return Vec::new();
            }
        };
        playlists.truncate(take as usize);

        for pl in &playlists {
            let summary_key = playlist_summary_key(&pl.external_id);
            if self.get_cached(&summary_key).is_none() {
                self.put(
                    generation,
                    summary_key,
                    Cached::Playlist(Some(pl.clone())),
                    PLAYLIST_TTL,
                );
            }
        }

        let ttl = if partial {
            PARTIAL_TTL
        } else if playlists.is_empty() {
            NEGATIVE_TTL
        } else {
            PLAYLIST_SEARCH_TTL
        };
        self.put(generation, key, Cached::PlaylistHits(playlists.clone()), ttl);
        playlists
    }

    /// Fetch one public Deezer playlist's metadata by numeric Deezer id.
    pub async fn get_playlist(&self, deezer_id: &str) -> Option<ExternalPlaylist> {
        if !is_numeric_deezer_id(deezer_id) {
            return None;
        }
        let generation = self.generation();
        let key = playlist_summary_key(deezer_id);
        if let Some(Cached::Playlist(cached)) = self.get_cached(&key) {
            return cached;
        }

        let url = format!("{}/playlist/{deezer_id}", self.base());
        let r = self.get_json(&url, false).await;
        if r.transient {
            return None;
        }
        let partial = is_partial(r.doc.as_ref());
        let playlist = match r.doc.as_ref() {
            Some(root) => match parse_deezer_playlist(root) {
                Ok(parsed) => parsed,
                Err(e) => {
                    debug!("deezer playlist '{deezer_id}' parse failed: {e}");
                    return None;
                }
            },
            None => None,
        };

        let ttl = if partial {
            PARTIAL_TTL
        } else if playlist.is_none() {
            NEGATIVE_TTL
        } else {
            PLAYLIST_TTL
        };
        self.put(generation, key, Cached::Playlist(playlist.clone()), ttl);
        playlist
    }

    /// Fetch the tracks of one public Deezer playlist (bounded by [`PLAYLIST_TRACKS_LIMIT`]).
    pub async fn get_playlist_tracks(&self, deezer_id: &str) -> Vec<PlaylistTrack> {
        if !is_numeric_deezer_id(deezer_id) {
            return Vec::new();
        }
        let generation = self.generation();
        let key = format!("pt|{deezer_id}");
        if let Some(Cached::PlaylistTracks(cached)) = self.get_cached(&key) {
            return cached;
        }

        let url = format!(
            "{}/playlist/{deezer_id}/tracks?limit={PLAYLIST_TRACKS_LIMIT}",
            self.base()
        );
        let r = self.get_json(&url, false).await;
        if r.transient {
            return Vec::new();
        }
        let mut partial = is_partial(r.doc.as_ref());
        let (tracks, truncated) = match parse_playlist_tracks(r.doc.as_ref(), deezer_id) {
            Ok(parsed) => parsed,
            Err(e) => {
                debug!("deezer playlist '{deezer_id}' tracks parse failed: {e}");
                return Vec::new();
            }
        };
        partial |= truncated;

        let ttl = if partial {
            PARTIAL_TTL
        } else if tracks.is_empty() {
            NEGATIVE_TTL
        } else {
            PLAYLIST_TTL
        };
        self.put(generation, key, Cached::PlaylistTracks(tracks.clone()), ttl);
        tracks
    }
}

fn playlist_summary_key(deezer_id: &str) -> String {
    format!("ps|{deezer_id}")
}

/// Only positive ASCII-digit strings are valid Deezer playlist ids; anything else is rejected
/// before interpolating into a URL path.
fn is_numeric_deezer_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

fn parse_deezer_datetime(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|dt| dt.and_utc())
        .or_else(|| {
            DateTime::parse_from_rfc3339(trimmed)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        })
}

fn parse_playlist_search(doc: Option<&Value>) -> ElementResult<Vec<ExternalPlaylist>> {
    let Some(data) = data_array(doc)? else {
        return Ok(Vec::new());
    };
    let mut playlists = Vec::new();
    for item in enumerate_array(data)? {
        if bool_prop(item, "public")? == Some(false) {
            continue;
        }
        let Some(pl) = parse_deezer_playlist(item)? else {
            continue;
        };
        if pl.track_count <= 0 {
            continue;
        }
        playlists.push(pl);
    }
    Ok(playlists)
}

fn parse_deezer_playlist(item: &Value) -> ElementResult<Option<ExternalPlaylist>> {
    let external_id = match try_get_property(item, "id")? {
        Some(id @ Value::Number(_)) => {
            let n = get_int64(id)?;
            if n <= 0 {
                return Ok(None);
            }
            n.to_string()
        }
        _ => return Ok(None),
    };
    let Some(name) = str_prop(item, "title")?.filter(|t| !is_blank(t)) else {
        return Ok(None);
    };

    // `/playlist/{id}` puts the owner under `creator.name`; `/search/playlist` puts it under `user.name`.
    let curator_name = object_str_prop(item, "creator", "name")?
        .or(object_str_prop(item, "user", "name")?)
        .map(str::to_string);

    let description = str_prop(item, "description")?
        .filter(|d| !is_blank(d))
        .map(str::to_string);
    let cover_url = deezer_image(item, &["picture_xl", "picture_big", "picture_medium"])?.map(str::to_string);
    let created_date = str_prop(item, "creation_date")?.and_then(parse_deezer_datetime);

    let Ok(id) = playlist_id_helper::create_playlist_id("deezer", &external_id) else {
        return Ok(None);
    };

    Ok(Some(ExternalPlaylist {
        id,
        name: name.to_string(),
        description,
        curator_name,
        provider: "deezer".to_string(),
        external_id,
        track_count: int(item, "nb_tracks")?.unwrap_or(0).max(0),
        duration: int(item, "duration")?.unwrap_or(0).max(0),
        cover_url,
        created_date,
    }))
}

fn object_str_prop<'a>(root: &'a Value, object_key: &str, field: &str) -> ElementResult<Option<&'a str>> {
    let Some(obj @ Value::Object(_)) = try_get_property(root, object_key)? else {
        return Ok(None);
    };
    Ok(str_prop(obj, field)?.filter(|s| !is_blank(s)))
}

fn parse_playlist_tracks(doc: Option<&Value>, deezer_id: &str) -> ElementResult<(Vec<PlaylistTrack>, bool)> {
    let Some(root) = doc else {
        return Ok((Vec::new(), false));
    };
    let Some(data) = data_array(Some(root))? else {
        return Ok((Vec::new(), false));
    };

    let mut tracks = Vec::new();
    for t in enumerate_array(data)? {
        let Some(title) = str_prop(t, "title")?.filter(|s| !is_blank(s)) else {
            continue;
        };
        let (artist, artist_id) = match try_get_property(t, "artist")? {
            Some(art @ Value::Object(_)) => (
                str_prop(art, "name")?.filter(|s| !is_blank(s)),
                positive_id_prop(art, "id")?,
            ),
            _ => (None, None),
        };
        let Some(artist) = artist else {
            continue;
        };

        let (album, album_id, album_cover_url) = match try_get_property(t, "album")? {
            Some(alb @ Value::Object(_)) => (
                str_prop(alb, "title")?
                    .filter(|s| !is_blank(s))
                    .map(str::to_string),
                positive_id_prop(alb, "id")?,
                deezer_image(alb, &["cover_xl", "cover_big", "cover_medium"])?.map(str::to_string),
            ),
            _ => (None, None, None),
        };

        tracks.push(PlaylistTrack {
            title: title.to_string(),
            artist: artist.to_string(),
            artist_id,
            album,
            album_id,
            album_cover_url,
            duration: int(t, "duration")?,
            isrc: str_prop(t, "isrc")?.filter(|s| !is_blank(s)).map(str::to_string),
            explicit_content: catalog_explicit(t)?,
        });
    }

    let mut truncated = false;
    if let Some(total) = int(root, "total")?
        && total >= 0
        && total as usize > tracks.len()
    {
        truncated = true;
        warn!(
            "deezer playlist {deezer_id} returned {} of {total} tracks; tracklist is truncated",
            tracks.len()
        );
    }

    Ok((tracks, truncated))
}

fn positive_id_prop(obj: &Value, name: &str) -> ElementResult<Option<String>> {
    match try_get_property(obj, name)? {
        Some(val @ Value::Number(_)) => {
            let n = get_int64(val)?;
            Ok((n > 0).then(|| n.to_string()))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
#[path = "deezer_playlists_tests.rs"]
mod tests;
