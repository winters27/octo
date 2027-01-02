//! Discovery search through the yt-dlp shim for SoundCloud, Bandcamp and YouTube Music.

use std::time::Duration;

use octo_core::common::dotnet;
use octo_core::settings::SettingsStore;
use serde_json::Value;
use tracing::debug;

use crate::services::cover_art::valid_artwork_url;

/// The source label shown on SoundCloud discovery rows.
pub const SOUNDCLOUD_LABEL: &str = "SoundCloud";
/// The source label shown on Bandcamp discovery rows.
pub const BANDCAMP_LABEL: &str = "Bandcamp";
/// The source label for YouTube Music album and artist cards.
pub const YOUTUBE_MUSIC_LABEL: &str = "YouTube Music";
/// The extra discovery source labels that carry a genre badge.
pub const EXTRA_DISCOVERY_LABELS: [&str; 2] = [SOUNDCLOUD_LABEL, BANDCAMP_LABEL];

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(8);

/// The longest base64url body a discovery reference may carry (a Bandcamp page URL encoded).
const MAX_REF_BODY: usize = 4096;
const MAX_BROWSE_ID: usize = 128;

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

fn valid_browse_id(body: &str) -> bool {
    !body.is_empty()
        && body.len() <= MAX_BROWSE_ID
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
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

/// Whether `reference` is a SoundCloud, Bandcamp or YouTube Music album page reference.
pub fn is_extra_album_ref(reference: &str) -> bool {
    if let Some(body) = reference.strip_prefix("bc:a:") {
        return valid_ref_body(body, false);
    }
    if let Some(body) = reference.strip_prefix("sc:p:") {
        return valid_ref_body(body, true);
    }
    if let Some(body) = reference.strip_prefix("sc:ua:") {
        return valid_ref_body(body, true);
    }
    if let Some(body) = reference.strip_prefix("ytm:album:") {
        return valid_browse_id(body);
    }
    if let Some(body) = reference.strip_prefix("ytm:top:") {
        return valid_browse_id(body);
    }
    false
}

/// Whether `reference` is a SoundCloud, Bandcamp or YouTube Music artist reference.
pub fn is_extra_artist_ref(reference: &str) -> bool {
    if let Some(body) = reference.strip_prefix("bc:b:") {
        return valid_ref_body(body, false);
    }
    if let Some(body) = reference.strip_prefix("sc:u:") {
        return valid_ref_body(body, true);
    }
    if let Some(body) = reference.strip_prefix("ytm:artist:") {
        return valid_browse_id(body);
    }
    false
}

fn album_ref_fits(source: &str, reference: &str) -> bool {
    match source {
        SOUNDCLOUD_LABEL => reference.starts_with("sc:p:") || reference.starts_with("sc:ua:"),
        BANDCAMP_LABEL => reference.starts_with("bc:a:"),
        YOUTUBE_MUSIC_LABEL => reference.starts_with("ytm:album:") || reference.starts_with("ytm:top:"),
        _ => false,
    }
}

fn artist_ref_fits(source: &str, reference: &str) -> bool {
    match source {
        SOUNDCLOUD_LABEL => reference.starts_with("sc:u:"),
        BANDCAMP_LABEL => reference.starts_with("bc:b:"),
        YOUTUBE_MUSIC_LABEL => reference.starts_with("ytm:artist:"),
        _ => false,
    }
}

fn media_ref_fits(source: &str, reference: &str) -> bool {
    match source {
        SOUNDCLOUD_LABEL => reference.starts_with("sc:") && is_extra_media_ref(reference),
        BANDCAMP_LABEL => reference.starts_with("bc:t:") && is_extra_media_ref(reference),
        _ => is_extra_media_ref(reference),
    }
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

/// One discovery song row from a source outside the music catalogs and YouTube Music search.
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
    pub artwork_url: Option<String>,
    pub artist_ref: Option<String>,
}

/// One album card row from a discovery search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryAlbumRow {
    pub source: &'static str,
    pub album_ref: String,
    pub title: String,
    pub artists: Vec<String>,
    pub artist_ref: Option<String>,
    pub cover_art_url: Option<String>,
    pub year: Option<i32>,
    pub release_type: Option<String>,
    pub track_count: Option<i32>,
}

/// One artist card row from a discovery search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryArtistRow {
    pub source: &'static str,
    pub artist_ref: String,
    pub name: String,
    pub image_url: Option<String>,
    pub track_count: Option<i32>,
}

/// One track on a discovery album page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryAlbumTrack {
    pub media_ref: Option<String>,
    pub you_tube_id: Option<String>,
    pub title: String,
    pub artists: Vec<String>,
    pub artist_ref: Option<String>,
    pub album: Option<String>,
    pub duration_seconds: Option<i32>,
    pub track_number: Option<i32>,
    pub artwork_url: Option<String>,
    pub video_type: Option<String>,
}

/// A discovery album page with its ordered tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryAlbum {
    pub source: &'static str,
    pub album_ref: String,
    pub title: String,
    pub artists: Vec<String>,
    pub artist_ref: Option<String>,
    pub cover_art_url: Option<String>,
    pub year: Option<i32>,
    pub release_type: Option<String>,
    pub tracks: Vec<DiscoveryAlbumTrack>,
}

impl DiscoveryAlbum {
    pub fn artist(&self) -> String {
        self.artists.join(", ")
    }
}

/// A discovery artist page with its album cards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryArtist {
    pub source: &'static str,
    pub artist_ref: String,
    pub name: String,
    pub image_url: Option<String>,
    pub albums: Vec<DiscoveryAlbumRow>,
}

/// Reads discovery search and page data from the shim's `/sc`, `/bc` and `/ytm` endpoints.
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
        let Some(root) = self.search_root(query, limit, "sc", "tracks").await else {
            return Ok(None);
        };
        Ok(Some(rows(&root, "tracks", SOUNDCLOUD_LABEL)))
    }

    pub async fn search_soundcloud_albums(
        &self,
        query: &str,
        limit: i32,
    ) -> anyhow::Result<Option<Vec<DiscoveryAlbumRow>>> {
        let Some(root) = self.search_root(query, limit, "sc", "albums").await else {
            return Ok(None);
        };
        Ok(Some(album_rows(&root, "albums", SOUNDCLOUD_LABEL)))
    }

    pub async fn search_soundcloud_artists(
        &self,
        query: &str,
        limit: i32,
    ) -> anyhow::Result<Option<Vec<DiscoveryArtistRow>>> {
        let Some(root) = self.search_root(query, limit, "sc", "artists").await else {
            return Ok(None);
        };
        Ok(Some(artist_rows(&root, "artists", SOUNDCLOUD_LABEL)))
    }

    pub async fn soundcloud_album(&self, album_ref: &str) -> anyhow::Result<Option<DiscoveryAlbum>> {
        if !is_extra_album_ref(album_ref) || !album_ref_fits(SOUNDCLOUD_LABEL, album_ref) {
            return Ok(None);
        }
        let Some(root) = self
            .get_json(&format!(
                "/sc/album?ref={}",
                dotnet::escape_data_string(album_ref)
            ))
            .await
        else {
            return Ok(None);
        };
        Ok(album_from(&root, SOUNDCLOUD_LABEL, album_ref))
    }

    pub async fn soundcloud_artist(&self, artist_ref: &str) -> anyhow::Result<Option<DiscoveryArtist>> {
        if !is_extra_artist_ref(artist_ref) || !artist_ref_fits(SOUNDCLOUD_LABEL, artist_ref) {
            return Ok(None);
        }
        let Some(root) = self
            .get_json(&format!(
                "/sc/artist?ref={}",
                dotnet::escape_data_string(artist_ref)
            ))
            .await
        else {
            return Ok(None);
        };
        Ok(artist_from(&root, SOUNDCLOUD_LABEL, artist_ref))
    }

    pub async fn search_bandcamp(
        &self,
        query: &str,
        limit: i32,
    ) -> anyhow::Result<Option<Vec<DiscoveryRow>>> {
        let Some(root) = self.search_root(query, limit, "bc", "tracks").await else {
            return Ok(None);
        };
        Ok(Some(rows(&root, "tracks", BANDCAMP_LABEL)))
    }

    pub async fn search_bandcamp_albums(
        &self,
        query: &str,
        limit: i32,
    ) -> anyhow::Result<Option<Vec<DiscoveryAlbumRow>>> {
        let Some(root) = self.search_root(query, limit, "bc", "albums").await else {
            return Ok(None);
        };
        Ok(Some(album_rows(&root, "albums", BANDCAMP_LABEL)))
    }

    pub async fn search_bandcamp_artists(
        &self,
        query: &str,
        limit: i32,
    ) -> anyhow::Result<Option<Vec<DiscoveryArtistRow>>> {
        let Some(root) = self.search_root(query, limit, "bc", "artists").await else {
            return Ok(None);
        };
        Ok(Some(artist_rows(&root, "artists", BANDCAMP_LABEL)))
    }

    pub async fn bandcamp_album(&self, album_ref: &str) -> anyhow::Result<Option<DiscoveryAlbum>> {
        if !is_extra_album_ref(album_ref) || !album_ref_fits(BANDCAMP_LABEL, album_ref) {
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
        Ok(album_from(&root, BANDCAMP_LABEL, album_ref))
    }

    pub async fn bandcamp_artist(&self, artist_ref: &str) -> anyhow::Result<Option<DiscoveryArtist>> {
        if !is_extra_artist_ref(artist_ref) || !artist_ref_fits(BANDCAMP_LABEL, artist_ref) {
            return Ok(None);
        }
        let Some(root) = self
            .get_json(&format!(
                "/bc/artist?ref={}",
                dotnet::escape_data_string(artist_ref)
            ))
            .await
        else {
            return Ok(None);
        };
        Ok(artist_from(&root, BANDCAMP_LABEL, artist_ref))
    }

    pub async fn search_youtube_music_albums(
        &self,
        query: &str,
        limit: i32,
    ) -> anyhow::Result<Option<Vec<DiscoveryAlbumRow>>> {
        if dotnet::is_blank(query) || limit <= 0 {
            return Ok(None);
        }
        let Some(root) = self
            .get_json(&format!(
                "/ytm/search?q={}&filter=albums&limit={limit}",
                dotnet::escape_data_string(query)
            ))
            .await
        else {
            return Ok(None);
        };
        Ok(Some(album_rows(&root, "albums", YOUTUBE_MUSIC_LABEL)))
    }

    pub async fn search_youtube_music_artists(
        &self,
        query: &str,
        limit: i32,
    ) -> anyhow::Result<Option<Vec<DiscoveryArtistRow>>> {
        if dotnet::is_blank(query) || limit <= 0 {
            return Ok(None);
        }
        let Some(root) = self
            .get_json(&format!(
                "/ytm/search?q={}&filter=artists&limit={limit}",
                dotnet::escape_data_string(query)
            ))
            .await
        else {
            return Ok(None);
        };
        Ok(Some(artist_rows(&root, "artists", YOUTUBE_MUSIC_LABEL)))
    }

    pub async fn youtube_music_album(&self, album_ref: &str) -> anyhow::Result<Option<DiscoveryAlbum>> {
        if !is_extra_album_ref(album_ref) || !album_ref_fits(YOUTUBE_MUSIC_LABEL, album_ref) {
            return Ok(None);
        }
        let Some(root) = self
            .get_json(&format!(
                "/ytm/album?ref={}",
                dotnet::escape_data_string(album_ref)
            ))
            .await
        else {
            return Ok(None);
        };
        Ok(album_from(&root, YOUTUBE_MUSIC_LABEL, album_ref))
    }

    pub async fn youtube_music_artist(&self, artist_ref: &str) -> anyhow::Result<Option<DiscoveryArtist>> {
        if !is_extra_artist_ref(artist_ref) || !artist_ref_fits(YOUTUBE_MUSIC_LABEL, artist_ref) {
            return Ok(None);
        }
        let Some(root) = self
            .get_json(&format!(
                "/ytm/artist?ref={}",
                dotnet::escape_data_string(artist_ref)
            ))
            .await
        else {
            return Ok(None);
        };
        Ok(artist_from(&root, YOUTUBE_MUSIC_LABEL, artist_ref))
    }

    async fn search_root(&self, query: &str, limit: i32, prefix: &str, kind: &str) -> Option<Value> {
        if dotnet::is_blank(query) || limit <= 0 {
            return None;
        }
        let kind_query = if kind == "tracks" {
            String::new()
        } else {
            format!("&kind={kind}")
        };
        self.get_json(&format!(
            "/{prefix}/search?q={}&limit={limit}{kind_query}",
            dotnet::escape_data_string(query)
        ))
        .await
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

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|artist| !artist.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn artists_from(value: &Value) -> Vec<String> {
    let artists = string_list(value.get("artists"));
    if !artists.is_empty() {
        return artists;
    }
    text(value, "artist").into_iter().collect()
}

fn int_field(value: &Value, key: &str) -> Option<i32> {
    match value.get(key) {
        Some(Value::Number(number)) => number.as_i64().and_then(|n| i32::try_from(n).ok()),
        Some(Value::String(text)) => text.trim().parse::<i32>().ok(),
        _ => None,
    }
}

fn artwork_field(value: &Value, key: &str) -> Option<String> {
    text(value, key).filter(|url| valid_artwork_url(url))
}

fn artist_ref_from(value: &Value, source: &str) -> Option<String> {
    text(value, "artistRef")
        .filter(|reference| is_extra_artist_ref(reference) && artist_ref_fits(source, reference))
}

fn track_from(value: &Value, source: &'static str) -> Option<DiscoveryRow> {
    let media_ref = text(value, "mediaRef")?;
    if !media_ref_fits(source, &media_ref) {
        debug!("discovery source {source} dropped a row with a bad media ref");
        return None;
    }
    let title = text(value, "title")?;
    let artists = artists_from(value);
    if title.is_empty() || artists.is_empty() {
        return None;
    }
    let album = text(value, "album");
    let album_ref = text(value, "albumRef")
        .filter(|reference| is_extra_album_ref(reference) && album_ref_fits(source, reference));
    let duration_seconds = int_field(value, "durationSeconds").filter(|seconds| *seconds > 0);
    let track_number = int_field(value, "trackNumber").filter(|number| *number > 0);
    Some(DiscoveryRow {
        source,
        media_ref,
        album_ref,
        title,
        artists,
        album,
        duration_seconds,
        track_number,
        artwork_url: artwork_field(value, "artworkUrl"),
        artist_ref: artist_ref_from(value, source),
    })
}

fn rows(root: &Value, key: &str, source: &'static str) -> Vec<DiscoveryRow> {
    root.get(key)
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|value| track_from(value, source))
                .collect()
        })
        .unwrap_or_default()
}

fn album_row_from(value: &Value, source: &'static str) -> Option<DiscoveryAlbumRow> {
    let album_ref = text(value, "albumRef")?;
    if !is_extra_album_ref(&album_ref) || !album_ref_fits(source, &album_ref) {
        return None;
    }
    let title = text(value, "title")?;
    let artists = artists_from(value);
    if title.is_empty() || artists.is_empty() {
        return None;
    }
    Some(DiscoveryAlbumRow {
        source,
        album_ref,
        title,
        artists,
        artist_ref: artist_ref_from(value, source),
        cover_art_url: artwork_field(value, "coverArtUrl"),
        year: int_field(value, "year").filter(|year| *year > 0),
        release_type: text(value, "releaseType").map(|value| value.to_lowercase()),
        track_count: int_field(value, "trackCount").filter(|count| *count >= 0),
    })
}

fn album_rows(root: &Value, key: &str, source: &'static str) -> Vec<DiscoveryAlbumRow> {
    root.get(key)
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|value| album_row_from(value, source))
                .collect()
        })
        .unwrap_or_default()
}

fn artist_row_from(value: &Value, source: &'static str) -> Option<DiscoveryArtistRow> {
    let artist_ref = text(value, "artistRef")?;
    if !is_extra_artist_ref(&artist_ref) || !artist_ref_fits(source, &artist_ref) {
        return None;
    }
    let name = text(value, "name")?;
    Some(DiscoveryArtistRow {
        source,
        artist_ref,
        name,
        image_url: artwork_field(value, "imageUrl"),
        track_count: int_field(value, "trackCount").filter(|count| *count >= 0),
    })
}

fn artist_rows(root: &Value, key: &str, source: &'static str) -> Vec<DiscoveryArtistRow> {
    root.get(key)
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|value| artist_row_from(value, source))
                .collect()
        })
        .unwrap_or_default()
}

fn album_track_from(value: &Value, source: &'static str) -> Option<DiscoveryAlbumTrack> {
    let title = text(value, "title")?;
    let artists = artists_from(value);
    if title.is_empty() || artists.is_empty() {
        return None;
    }
    let media_ref = text(value, "mediaRef").filter(|reference| media_ref_fits(source, reference));
    let you_tube_id = if source == YOUTUBE_MUSIC_LABEL {
        text(value, "youTubeId")
    } else {
        None
    };
    if media_ref.is_none() && you_tube_id.is_none() {
        return None;
    }
    Some(DiscoveryAlbumTrack {
        media_ref,
        you_tube_id,
        title,
        artists,
        artist_ref: artist_ref_from(value, source),
        album: text(value, "album"),
        duration_seconds: int_field(value, "durationSeconds").filter(|seconds| *seconds > 0),
        track_number: int_field(value, "trackNumber").filter(|number| *number > 0),
        artwork_url: artwork_field(value, "artworkUrl"),
        video_type: text(value, "videoType"),
    })
}

fn album_from(root: &Value, source: &'static str, album_ref: &str) -> Option<DiscoveryAlbum> {
    let title = text(root, "title")?;
    let artists = artists_from(root);
    if title.is_empty() || artists.is_empty() {
        return None;
    }
    let tracks: Vec<DiscoveryAlbumTrack> = root
        .get("tracks")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|value| album_track_from(value, source))
                .collect()
        })
        .unwrap_or_default();
    if tracks.is_empty() {
        return None;
    }
    Some(DiscoveryAlbum {
        source,
        album_ref: album_ref.to_string(),
        title,
        artists,
        artist_ref: artist_ref_from(root, source),
        cover_art_url: artwork_field(root, "coverArtUrl"),
        year: int_field(root, "year").filter(|year| *year > 0),
        release_type: text(root, "releaseType").map(|value| value.to_lowercase()),
        tracks,
    })
}

fn artist_from(root: &Value, source: &'static str, artist_ref: &str) -> Option<DiscoveryArtist> {
    let name = text(root, "name")?;
    let albums = root
        .get("albums")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|value| album_row_from(value, source))
                .collect()
        })
        .unwrap_or_default();
    Some(DiscoveryArtist {
        source,
        artist_ref: artist_ref.to_string(),
        name,
        image_url: artwork_field(root, "imageUrl"),
        albums,
    })
}

#[cfg(test)]
#[path = "discovery_sources_tests.rs"]
mod tests;
