//! Discovery search through the yt-dlp shim for SoundCloud and Bandcamp tracks.

use std::time::Duration;

use octo_core::common::dotnet;
use octo_core::settings::SettingsStore;
use serde_json::Value;
use tracing::debug;

/// The source label shown on SoundCloud discovery rows.
pub const SOUNDCLOUD_LABEL: &str = "SoundCloud";
/// The source label shown on Bandcamp discovery rows.
pub const BANDCAMP_LABEL: &str = "Bandcamp";
/// The extra discovery source labels that carry a genre badge.
pub const EXTRA_DISCOVERY_LABELS: [&str; 2] = [SOUNDCLOUD_LABEL, BANDCAMP_LABEL];

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(8);

/// The longest base64url body a discovery reference may carry (a Bandcamp page URL encoded).
const MAX_REF_BODY: usize = 4096;

fn valid_ref_body(body: &str, digits: bool) -> bool {
    !body.is_empty()
        && body.len() <= MAX_REF_BODY
        && body.bytes().all(|b| {
            if digits {
                b.is_ascii_digit()
            } else {
                b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
            }
        })
}

/// Whether `id` is a playable SoundCloud or Bandcamp track reference. Only such ids and YouTube
/// video ids may name a copy's file.
pub fn is_extra_media_ref(id: &str) -> bool {
    if let Some(track) = id.strip_prefix("sc:") {
        return valid_ref_body(track, true);
    }
    if let Some(body) = id.strip_prefix("bc:t:") {
        return valid_ref_body(body, false);
    }
    false
}

/// Whether `ref` is a Bandcamp album page reference.
pub fn is_extra_album_ref(reference: &str) -> bool {
    reference
        .strip_prefix("bc:a:")
        .is_some_and(|body| valid_ref_body(body, false))
}

/// A deterministic, filesystem-safe file name token for a media reference. YouTube ids are
/// already safe; discovery references can be long base64 URLs, so they are hashed to a short
/// token that cannot exceed a file name limit or contain a path separator.
pub fn media_file_token(id: &str) -> String {
    if !is_extra_media_ref(id) {
        return id.to_string();
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(id.as_bytes());
    let mut token = String::from("x-");
    for byte in &digest[..8] {
        token.push_str(&format!("{byte:02x}"));
    }
    token
}

/// Whether two rows from the same source name the same recording. A source can list one release
/// on more than one artist or album page, each with a media ref of its own.
pub fn same_discovery_track(a: &DiscoveryRow, b: &DiscoveryRow) -> bool {
    if a.source != b.source {
        return false;
    }
    if a.media_ref == b.media_ref {
        return true;
    }
    let artist_key = |row: &DiscoveryRow| {
        let mut parts: Vec<String> = row
            .artists
            .iter()
            .map(|artist| {
                let parsed = octo_core::common::SongIdentity::parse_artists(artist);
                octo_core::common::SongIdentity::key(parsed.primary())
            })
            .filter(|key| !key.is_empty())
            .collect();
        parts.sort();
        parts
    };
    if artist_key(a) != artist_key(b) {
        return false;
    }
    let key = |row: &DiscoveryRow| {
        let artist = row.artists.join(", ");
        octo_core::common::SongIdentity::match_key(&artist, &row.title).to_lowercase()
    };
    if key(a) != key(b) {
        return false;
    }
    if octo_core::common::SongIdentity::key(a.album.as_deref().unwrap_or(""))
        != octo_core::common::SongIdentity::key(b.album.as_deref().unwrap_or(""))
    {
        return false;
    }
    match (a.duration_seconds, b.duration_seconds) {
        (Some(a), Some(b)) => (a - b).abs() <= 2,
        _ => true,
    }
}

/// One discovery row from a source outside the music catalogs and YouTube Music.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryRow {
    pub source: &'static str,
    pub media_ref: String,
    pub album_ref: Option<String>,
    pub title: String,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub duration_seconds: Option<i32>,
    pub track_number: Option<i32>,
}

/// A Bandcamp album as its page describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryAlbum {
    pub title: String,
    pub artist: String,
    pub cover_art_url: Option<String>,
    pub tracks: Vec<DiscoveryRow>,
}

/// Reads SoundCloud and Bandcamp rows from the shim's `/sc` and `/bc` endpoints.
pub struct DiscoverySourcesClient {
    http: reqwest::Client,
    shim_url: Option<String>,
}

impl DiscoverySourcesClient {
    pub fn new(settings: &SettingsStore) -> Self {
        Self::with_shim_url(settings.raw("YouTube:ShimUrl").as_deref())
    }

    pub fn with_shim_url(shim_url: Option<&str>) -> Self {
        Self::with_shim_url_and_timeout(shim_url, DEFAULT_TIMEOUT)
    }

    pub fn with_shim_url_and_timeout(shim_url: Option<&str>, timeout: Duration) -> Self {
        DiscoverySourcesClient {
            http: reqwest::Client::builder()
                .timeout(timeout)
                .no_gzip()
                .no_deflate()
                .build()
                .expect("a plain HTTP client builds"),
            shim_url: shim_url.map(|url| url.trim_end_matches('/').to_string()),
        }
    }

    pub fn configured(&self) -> bool {
        self.shim_url.as_deref().is_some_and(|url| !url.is_empty())
    }

    pub async fn search_soundcloud(
        &self,
        query: &str,
        limit: i32,
    ) -> anyhow::Result<Option<Vec<DiscoveryRow>>> {
        if dotnet::is_blank(query) {
            return Ok(None);
        }
        let Some(root) = self
            .get_json(&format!(
                "/sc/search?q={}&limit={limit}",
                dotnet::escape_data_string(query)
            ))
            .await
        else {
            return Ok(None);
        };
        Ok(Some(rows(&root, SOUNDCLOUD_LABEL)))
    }

    pub async fn search_bandcamp(
        &self,
        query: &str,
        limit: i32,
    ) -> anyhow::Result<Option<Vec<DiscoveryRow>>> {
        if dotnet::is_blank(query) {
            return Ok(None);
        }
        let Some(root) = self
            .get_json(&format!(
                "/bc/search?q={}&limit={limit}",
                dotnet::escape_data_string(query)
            ))
            .await
        else {
            return Ok(None);
        };
        Ok(Some(rows(&root, BANDCAMP_LABEL)))
    }

    pub async fn bandcamp_album(&self, album_ref: &str) -> anyhow::Result<Option<DiscoveryAlbum>> {
        if dotnet::is_blank(album_ref) {
            return Ok(None);
        }
        let Some(root) = self
            .get_json(&format!(
                "/bc/album?ref={}",
                dotnet::escape_data_string(album_ref)
            ))
            .await
        else {
            return Ok(None);
        };
        let title = text(&root, "title").unwrap_or_default();
        let artist = text(&root, "artist").unwrap_or_default();
        if title.is_empty() || artist.is_empty() {
            return Ok(None);
        }
        let cover_art_url = root
            .get("coverArtUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string);
        let tracks = root
            .get("tracks")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|value| {
                        let mut row = row_from(value, BANDCAMP_LABEL)?;
                        if row.album_ref.is_none() {
                            row.album_ref = Some(album_ref.to_string());
                        }
                        Some(row)
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(Some(DiscoveryAlbum {
            title,
            artist,
            cover_art_url,
            tracks,
        }))
    }

    async fn get_json(&self, path_and_query: &str) -> Option<Value> {
        let shim = self.shim_url.as_deref().filter(|url| !url.is_empty())?;
        let response = match self.http.get(format!("{shim}{path_and_query}")).send().await {
            Ok(response) => response,
            Err(e) => {
                debug!("discovery source {path_and_query} failed: {e}");
                return None;
            }
        };
        let status = response.status();
        if !status.is_success() {
            debug!("discovery source {path_and_query} answered {}", status.as_u16());
            return None;
        }
        let body = match response.text().await {
            Ok(body) => body,
            Err(e) => {
                debug!("discovery source {path_and_query} body failed: {e}");
                return None;
            }
        };
        match serde_json::from_str(&body) {
            Ok(root) => Some(root),
            Err(e) => {
                debug!("discovery source {path_and_query} returned bad JSON: {e}");
                None
            }
        }
    }
}

fn rows(root: &Value, source: &'static str) -> Vec<DiscoveryRow> {
    root.get("tracks")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(|value| row_from(value, source)).collect())
        .unwrap_or_default()
}

fn row_from(value: &Value, source: &'static str) -> Option<DiscoveryRow> {
    let media_ref = text(value, "mediaRef")?;
    let title = text(value, "title")?;
    let artists: Vec<String> = value
        .get("artists")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|artist| !artist.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if title.is_empty() || artists.is_empty() {
        return None;
    }
    let ref_fits_source = match source {
        SOUNDCLOUD_LABEL => media_ref.starts_with("sc:") && is_extra_media_ref(&media_ref),
        BANDCAMP_LABEL => media_ref.starts_with("bc:t:") && is_extra_media_ref(&media_ref),
        _ => is_extra_media_ref(&media_ref),
    };
    if !ref_fits_source {
        debug!("discovery source {source} dropped a row with a bad media ref");
        return None;
    }
    let album = value
        .get("album")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|album| !album.is_empty())
        .map(str::to_string);
    let album_ref = value
        .get("albumRef")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|album| !album.is_empty() && is_extra_album_ref(album))
        .map(str::to_string);
    let duration_seconds = value
        .get("durationSeconds")
        .and_then(Value::as_i64)
        .and_then(|seconds| i32::try_from(seconds).ok())
        .filter(|seconds| *seconds > 0);
    let track_number = value
        .get("trackNumber")
        .and_then(Value::as_i64)
        .and_then(|number| i32::try_from(number).ok())
        .filter(|number| *number > 0);
    Some(DiscoveryRow {
        source,
        media_ref,
        album_ref,
        title,
        artists,
        album,
        duration_seconds,
        track_number,
    })
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
#[path = "discovery_sources_tests.rs"]
mod tests;
