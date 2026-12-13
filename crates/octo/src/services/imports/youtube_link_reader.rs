//! Reads a public or unlisted YouTube / YouTube Music playlist from its link through
//! `yt-dlp-shim`'s `/playlist` endpoint.

use std::time::Duration;

use octo_core::common::dotnet::is_blank;
use octo_core::settings::SettingsStore;
use serde::Deserialize;
use tracing::info;

use super::ImportTrack;
use super::import_keys::ImportKeys;

/// A refusal when reading a YouTube playlist link, in words a person can act on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct YouTubeLinkException {
    pub message: String,
    pub status: Option<u16>,
}

impl YouTubeLinkException {
    pub fn new(message: impl Into<String>) -> Self {
        YouTubeLinkException {
            message: message.into(),
            status: None,
        }
    }

    pub fn with_status(message: impl Into<String>, status: u16) -> Self {
        YouTubeLinkException {
            status: Some(status),
            ..Self::new(message)
        }
    }
}

/// A parsed YouTube or YouTube Music playlist reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedYouTubePlaylist {
    pub id: String,
    pub canonical_url: String,
    pub is_music: bool,
}

/// What a YouTube playlist link held: its name, creator, cover, playable tracks, and any skips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YouTubePlaylist {
    pub id: String,
    pub canonical_url: String,
    pub name: String,
    pub by: Option<String>,
    pub image_url: Option<String>,
    pub tracks: Vec<ImportTrack>,
    pub skipped: usize,
    pub total: usize,
    pub capped: bool,
}

#[derive(Debug, Deserialize)]
struct ShimPlaylistResponse {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    by: Option<String>,
    #[serde(default)]
    thumbnail: Option<String>,
    #[serde(default)]
    entries: Vec<ShimPlaylistEntry>,
    #[serde(default)]
    skipped: usize,
    #[serde(default)]
    total: usize,
    #[serde(default)]
    capped: bool,
}

#[derive(Debug, Deserialize)]
struct ShimPlaylistEntry {
    video_id: String,
    title: String,
    #[serde(default)]
    artist: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    album: Option<String>,
    #[serde(default)]
    duration: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct ShimErrorBody {
    #[serde(default)]
    error: Option<String>,
}

/// Reads a public or unlisted YouTube / YouTube Music playlist by its link, preserving each
/// entry's video id and duration so Octo plays and verifies downloads against the exact upload
/// the person picked.
pub struct YouTubeLinkReader {
    http: reqwest::Client,
    base: String,
}

impl YouTubeLinkReader {
    /// Covers the shim's interactive semaphore wait plus single-deadline streaming run.
    pub const TIMEOUT: Duration = Duration::from_secs(240);

    /// Returns `None` when `YouTube:ShimUrl` is blank so Octo does not probe an unconfigured shim.
    pub fn from_settings(settings: &SettingsStore) -> Option<Self> {
        let configured = settings.raw("YouTube:ShimUrl")?;
        let trimmed = configured.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(Self::with_base(Self::client(), trimmed))
    }

    pub fn with_base(http: reqwest::Client, base: &str) -> Self {
        YouTubeLinkReader {
            http,
            base: base.trim_end_matches('/').to_string(),
        }
    }

    pub fn client() -> reqwest::Client {
        crate::services::http_client_factory::builder()
            .timeout(Self::TIMEOUT)
            .build()
            .expect("the youtube-playlist client builds")
    }

    /// Parses a YouTube or YouTube Music playlist URL (`?list=...` or `/browse/VL...`), or `None`
    /// if the link is not a YouTube playlist URL.
    pub fn parse(link: Option<&str>) -> Option<ParsedYouTubePlaylist> {
        let raw = link.filter(|l| !is_blank(l))?.trim();
        let parsed = url::Url::parse(raw).ok()?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        let host = parsed.host_str()?.to_ascii_lowercase();
        let is_music = host == "music.youtube.com";
        let is_youtube = is_music
            || matches!(
                host.as_str(),
                "youtube.com" | "www.youtube.com" | "m.youtube.com" | "youtu.be"
            );
        if !is_youtube {
            return None;
        }
        let raw_id = parsed
            .query_pairs()
            .find(|(k, _)| k.eq_ignore_ascii_case("list"))
            .map(|(_, v)| v.trim().to_string())
            .or_else(|| browse_playlist_id(&parsed))?;
        // Validate ASCII playlist id BEFORE slicing any prefix (prevents multi-byte UTF-8 panics).
        if !is_valid_playlist_id(&raw_id) {
            return None;
        }
        let id = strip_vl_prefix(&raw_id);
        if !is_valid_playlist_id(id) {
            return None;
        }
        let host_out = if is_music {
            "music.youtube.com"
        } else {
            "www.youtube.com"
        };
        Some(ParsedYouTubePlaylist {
            id: id.to_string(),
            canonical_url: format!("https://{host_out}/playlist?list={id}"),
            is_music,
        })
    }

    pub async fn read(&self, link: &str) -> anyhow::Result<YouTubePlaylist> {
        self.read_with_lane(link, false).await
    }

    /// Reads the playlist, passing `bg=1` for scheduled background refreshes so they yield shim
    /// gate slots to interactive playback.
    pub async fn read_with_lane(&self, link: &str, background: bool) -> anyhow::Result<YouTubePlaylist> {
        let Some(parsed) = Self::parse(Some(link)) else {
            return Err(YouTubeLinkException::new(
                "That is not a link to a YouTube or YouTube Music playlist.",
            )
            .into());
        };
        if is_radio_mix_playlist_id(&parsed.id) {
            return Err(YouTubeLinkException::new(
                "YouTube radio mixes change every time they open and cannot be imported as a playlist.",
            )
            .into());
        }
        if parsed.id.eq_ignore_ascii_case("LL")
            || parsed.id.eq_ignore_ascii_case("WL")
            || parsed.id.eq_ignore_ascii_case("LM")
        {
            return Err(YouTubeLinkException::new(
                "Your Liked Music and Watch Later playlists on YouTube are private. Make a playlist Unlisted or Public to import it by link, or export it with TuneMyMusic.",
            )
            .into());
        }
        if self.base.trim().is_empty() {
            return Err(YouTubeLinkException::new(
                "The YouTube shim is not configured, so Octo cannot read YouTube playlists by link.",
            )
            .into());
        }

        let mut url = format!("{}/playlist?id={}", self.base, parsed.id);
        if parsed.is_music {
            url.push_str("&music=1");
        }
        if background {
            url.push_str("&bg=1");
        }
        let mut response = self.http.get(&url).send().await.map_err(|err| {
            let msg = if err.is_timeout() {
                "Reading that YouTube playlist took too long. Large playlists can take a few minutes; try again shortly."
            } else {
                "Octo could not reach the YouTube shim. Check that yt-dlp-shim is running and try again."
            };
            YouTubeLinkException::new(msg)
        })?;
        const MAX_PLAYLIST_BODY_BYTES: usize = 32 * 1024 * 1024;
        let status = response.status().as_u16();
        if response
            .content_length()
            .is_some_and(|len| len > MAX_PLAYLIST_BODY_BYTES as u64)
        {
            return Err(YouTubeLinkException::with_status(
                "That YouTube playlist response was too large to read safely.",
                status,
            )
            .into());
        }
        let mut buf = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| {
            YouTubeLinkException::new(
                "The connection to the YouTube shim dropped while reading that playlist. Try again in a moment.",
            )
        })? {
            if buf.len().saturating_add(chunk.len()) > MAX_PLAYLIST_BODY_BYTES {
                return Err(YouTubeLinkException::with_status(
                    "That YouTube playlist response was too large to read safely.",
                    status,
                )
                .into());
            }
            buf.extend_from_slice(&chunk);
        }
        let body = String::from_utf8_lossy(&buf).into_owned();
        if status == 400 {
            let err = serde_json::from_str::<ShimErrorBody>(&body)
                .ok()
                .and_then(|e| e.error);
            if err.as_deref() == Some("radio_mix") {
                return Err(YouTubeLinkException::with_status(
                    "YouTube radio mixes change every time they open and cannot be imported as a playlist.",
                    status,
                )
                .into());
            }
            return Err(YouTubeLinkException::with_status(
                "That YouTube playlist link could not be read.",
                status,
            )
            .into());
        }
        if status == 404 {
            let err = serde_json::from_str::<ShimErrorBody>(&body)
                .ok()
                .and_then(|e| e.error);
            let message = match err.as_deref() {
                Some("private") => {
                    "That YouTube playlist is private. Make it Unlisted or Public to import it by link, or export it with TuneMyMusic."
                }
                Some("not_found") => {
                    "YouTube has no public playlist at that link. A private playlist can be made Unlisted, or exported with TuneMyMusic."
                }
                _ => {
                    "Your YouTube shim does not support playlist links yet. Update yt-dlp-shim and try again."
                }
            };
            return Err(YouTubeLinkException::with_status(message, status).into());
        }
        if status == 503 {
            return Err(YouTubeLinkException::with_status(
                "The YouTube shim is busy or rate-limited by YouTube right now. Try again in a moment.",
                status,
            )
            .into());
        }
        if status == 504 {
            return Err(YouTubeLinkException::with_status(
                "Reading that YouTube playlist took too long. Large playlists can take a few minutes; try again shortly.",
                status,
            )
            .into());
        }
        if !(200..300).contains(&status) {
            return Err(YouTubeLinkException::with_status(
                "The YouTube shim could not read that playlist right now. Try again in a moment.",
                status,
            )
            .into());
        }

        let payload: ShimPlaylistResponse = serde_json::from_str(&body).map_err(|_| {
            YouTubeLinkException::new(
                "Octo could not read the YouTube shim's playlist answer. Update yt-dlp-shim and try again.",
            )
        })?;

        let mut tracks = Vec::with_capacity(payload.entries.len());
        let mut skipped = payload.skipped;
        for entry in payload.entries {
            let video_id = entry.video_id.trim();
            let Some(key) = ImportKeys::for_youtube(Some(video_id)) else {
                skipped += 1;
                continue;
            };
            let (artist, title, is_catalog_length) =
                split_entry_names(&entry.title, entry.artist.as_deref(), entry.channel.as_deref());
            if title.is_empty() {
                skipped += 1;
                continue;
            }
            tracks.push(ImportTrack {
                key,
                title,
                artist,
                album: entry.album.filter(|a| !is_blank(a)).map(|a| a.trim().to_string()),
                seconds: entry.duration.filter(|d| *d > 0),
                isrc: None,
                library_id: None,
                video_id: Some(video_id.to_string()),
                video_length_only: !is_catalog_length,
                added_utc: None,
            });
        }
        if tracks.is_empty() {
            return Err(YouTubeLinkException::new(
                "That YouTube playlist had no playable videos Octo could read.",
            )
            .into());
        }

        let name = payload
            .title
            .filter(|t| !is_blank(t))
            .map(|t| t.trim().to_string())
            .unwrap_or_else(|| format!("YouTube playlist {}", parsed.id));
        let by = payload
            .by
            .filter(|b| !is_blank(b))
            .map(|b| clean_channel(b.trim()));
        let image_url = payload
            .thumbnail
            .filter(|u| !is_blank(u))
            .map(|u| u.trim().to_string());
        let total = payload.total.max(tracks.len());

        info!(
            "Read {} songs from YouTube playlist {} by its link ({} skipped)",
            tracks.len(),
            parsed.id,
            skipped
        );
        Ok(YouTubePlaylist {
            id: parsed.id,
            canonical_url: parsed.canonical_url,
            name,
            by,
            image_url,
            tracks,
            skipped,
            total,
            capped: payload.capped,
        })
    }
}

fn browse_playlist_id(parsed: &url::Url) -> Option<String> {
    let mut segs = parsed.path_segments()?;
    if !segs.next()?.eq_ignore_ascii_case("browse") {
        return None;
    }
    let id = segs.next()?.trim();
    if id.len() > 2 && id.as_bytes()[..2].eq_ignore_ascii_case(b"VL") {
        Some(id.to_string())
    } else {
        None
    }
}

fn strip_vl_prefix(id: &str) -> &str {
    if id.len() > 2 && id.as_bytes()[..2].eq_ignore_ascii_case(b"VL") {
        let rest = &id[2..];
        let upper = rest.to_ascii_uppercase();
        if upper.starts_with("PL")
            || upper.starts_with("OLAK5UY_")
            || upper.starts_with("RD")
            || upper.starts_with("UU")
            || upper.starts_with("FL")
            || upper == "LL"
            || upper == "WL"
            || upper == "LM"
        {
            return rest;
        }
    }
    id
}

fn is_radio_mix_playlist_id(id: &str) -> bool {
    let upper = id.to_ascii_uppercase();
    // YouTube Music curated editorial playlists use stable RDCLAK5uy_ / RDTMAK5uy_ ids.
    if upper.starts_with("RDCLAK5UY_") || upper.starts_with("RDTMAK5UY_") {
        return false;
    }
    if upper.starts_with("RDMM")
        || upper.starts_with("RDAMVM")
        || upper.starts_with("RDEM")
        || upper.starts_with("RDGMEM")
    {
        return true;
    }
    upper.starts_with("RD") && id.len() == 13
}

fn is_valid_playlist_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (2..=128).contains(&bytes.len())
        && bytes
            .first()
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

fn strip_topic_suffix(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    for suffix in [" - Topic", " \u{2013} Topic", " \u{2014} Topic"] {
        let sbytes = suffix.as_bytes();
        if bytes.len() > sbytes.len() && bytes[bytes.len() - sbytes.len()..].eq_ignore_ascii_case(sbytes) {
            return Some(trimmed[..bytes.len() - sbytes.len()].trim());
        }
    }
    None
}

fn clean_channel(raw: &str) -> String {
    strip_topic_suffix(raw).unwrap_or(raw.trim()).to_string()
}

/// Derives `(artist, title, is_catalog_length)` for a YouTube / YouTube Music playlist entry:
/// 1. When YouTube Music already supplied a structured `artist`, keep it and the raw title
///    (`is_catalog_length = true`).
/// 2. When the channel is a YouTube Music auto-generated `"Artist - Topic"` channel, keep the
///    cleaned channel as the artist and preserve the full title (never splitting titles like
///    `"Yesterday - Remastered 2009"`, `is_catalog_length = true`).
/// 3. Otherwise split `"Artist - Title"` (supporting ASCII hyphen, en-dash, or em-dash with
///    spaces), falling back to the uploading channel (`is_catalog_length = false`).
pub(crate) fn split_entry_names(
    raw_title: &str,
    structured_artist: Option<&str>,
    channel: Option<&str>,
) -> (String, String, bool) {
    let title = raw_title.trim();
    if let Some(artist) = structured_artist.map(str::trim).filter(|a| !a.is_empty()) {
        return (clean_channel(artist), title.to_string(), true);
    }
    if let Some(topic_artist) = channel.and_then(strip_topic_suffix).filter(|a| !a.is_empty()) {
        return (topic_artist.to_string(), title.to_string(), true);
    }
    for sep in [" - ", " \u{2013} ", " \u{2014} "] {
        if let Some((left, right)) = title.split_once(sep) {
            let left = left.trim();
            let right = right.trim();
            if !left.is_empty() && !right.is_empty() {
                return (left.to_string(), right.to_string(), false);
            }
        }
    }
    let fallback_artist = channel
        .map(clean_channel)
        .filter(|c| !c.is_empty())
        .unwrap_or_default();
    (fallback_artist, title.to_string(), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn parses_youtube_and_youtube_music_playlist_links() {
        let cases = [
            (
                "https://www.youtube.com/playlist?list=PL1234567890abcdef",
                "PL1234567890abcdef",
                "https://www.youtube.com/playlist?list=PL1234567890abcdef",
                false,
            ),
            (
                "https://music.youtube.com/playlist?list=OLAK5uy_k1234567890",
                "OLAK5uy_k1234567890",
                "https://music.youtube.com/playlist?list=OLAK5uy_k1234567890",
                true,
            ),
            (
                "https://music.youtube.com/playlist?list=VLPLabc123456&si=xyz",
                "PLabc123456",
                "https://music.youtube.com/playlist?list=PLabc123456",
                true,
            ),
            (
                "https://music.youtube.com/browse/VLPLbrowse12345",
                "PLbrowse12345",
                "https://music.youtube.com/playlist?list=PLbrowse12345",
                true,
            ),
            (
                "https://music.youtube.com/playlist?list=RDCLAK5uy_n9Fbdw7e6ap-98_A-8JYBmPv64v-Uaq1g",
                "RDCLAK5uy_n9Fbdw7e6ap-98_A-8JYBmPv64v-Uaq1g",
                "https://music.youtube.com/playlist?list=RDCLAK5uy_n9Fbdw7e6ap-98_A-8JYBmPv64v-Uaq1g",
                true,
            ),
            (
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLwatch12345&index=3",
                "PLwatch12345",
                "https://www.youtube.com/playlist?list=PLwatch12345",
                false,
            ),
            (
                "https://youtu.be/dQw4w9WgXcQ?list=PLshort12345",
                "PLshort12345",
                "https://www.youtube.com/playlist?list=PLshort12345",
                false,
            ),
        ];
        for (link, id, canonical, is_music) in cases {
            let parsed = YouTubeLinkReader::parse(Some(link)).expect(link);
            assert_eq!(parsed.id, id, "{link}");
            assert_eq!(parsed.canonical_url, canonical, "{link}");
            assert_eq!(parsed.is_music, is_music, "{link}");
        }
    }

    #[test]
    fn ignores_non_playlist_and_non_ascii_list_ids_without_panicking() {
        for link in [
            "",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M",
            "https://evil.example.com/playlist?list=PL1234567890",
            "https://www.youtube.com/playlist?list=bad/id",
            "https://www.youtube.com/playlist?list=a\u{20ac}bcd",
            "https://www.youtube.com/playlist?list=\u{7c73}\u{6d25}\u{7384}\u{5e2b}",
        ] {
            assert_eq!(YouTubeLinkReader::parse(Some(link)), None, "{link}");
        }
    }

    #[test]
    fn splits_entry_names_and_handles_topic_cjk_and_emoji_channels_safely() {
        // Fan/label upload: splits "Artist - Title", video_length_only = true (is_catalog_length = false).
        assert_eq!(
            split_entry_names("JAEGER \u{2013} Overdue", None, Some("Trap Nation")),
            ("JAEGER".into(), "Overdue".into(), false)
        );
        // Topic channel: keeps full title even with " - " (e.g. Remastered 2009), is_catalog_length = true.
        assert_eq!(
            split_entry_names("Yesterday - Remastered 2009", None, Some("The Beatles - Topic")),
            ("The Beatles".into(), "Yesterday - Remastered 2009".into(), true)
        );
        // Structured YTM artist: is_catalog_length = true.
        assert_eq!(
            split_entry_names("Holy", Some("Stradeus"), Some("Stradeus - Topic")),
            ("Stradeus".into(), "Holy".into(), true)
        );
        // CJK & emoji channels never panic on suffix slicing.
        assert_eq!(
            split_entry_names("Lemon", None, Some("米津玄師")),
            ("米津玄師".into(), "Lemon".into(), false)
        );
        assert_eq!(
            split_entry_names("Lemon", None, Some("米津玄師 - Topic")),
            ("米津玄師".into(), "Lemon".into(), true)
        );
        assert_eq!(
            split_entry_names("Chill Loop", None, Some("🎵 Beats")),
            ("🎵 Beats".into(), "Chill Loop".into(), false)
        );
    }

    #[tokio::test]
    async fn reads_playlist_from_shim_with_video_ids_music_flag_and_bg_flag() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/playlist"))
            .and(query_param("id", "RDCLAK5uy_n9Fbdw7e6ap-98_A-8JYBmPv64v-Uaq1g"))
            .and(query_param("music", "1"))
            .and(query_param("bg", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "RDCLAK5uy_n9Fbdw7e6ap-98_A-8JYBmPv64v-Uaq1g",
                "title": "Night Drive",
                "by": "米津玄師",
                "skipped": 1,
                "total": 3,
                "capped": false,
                "entries": [
                    {
                        "video_id": "dQw4w9WgXcQ",
                        "title": "JAEGER \u{2013} Overdue",
                        "channel": "Trap Nation",
                        "duration": 203
                    },
                    {
                        "video_id": "abcDEF12345",
                        "title": "Yesterday - Remastered 2009",
                        "channel": "The Beatles - Topic",
                        "duration": 125
                    }
                ]
            })))
            .mount(&server)
            .await;

        let reader = YouTubeLinkReader::with_base(YouTubeLinkReader::client(), &server.uri());
        let list = reader
            .read_with_lane(
                "https://music.youtube.com/playlist?list=RDCLAK5uy_n9Fbdw7e6ap-98_A-8JYBmPv64v-Uaq1g",
                true,
            )
            .await
            .expect("curated YTM playlist reads");
        assert_eq!(list.name, "Night Drive");
        assert_eq!(list.by.as_deref(), Some("米津玄師"));
        assert_eq!(list.skipped, 1);
        assert_eq!(list.tracks.len(), 2);
        assert_eq!(list.tracks[0].key, "yt:dQw4w9WgXcQ");
        assert_eq!(list.tracks[0].artist, "JAEGER");
        assert_eq!(list.tracks[0].title, "Overdue");
        assert_eq!(list.tracks[0].seconds, Some(203));
        assert!(list.tracks[0].video_length_only);
        assert_eq!(list.tracks[1].artist, "The Beatles");
        assert_eq!(list.tracks[1].title, "Yesterday - Remastered 2009");
        assert!(!list.tracks[1].video_length_only);
    }

    #[tokio::test]
    async fn refuses_radio_mixes_lm_private_old_shim_and_unreachable_as_user_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/playlist"))
            .and(query_param("id", "PLprivate123"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({"error": "private"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/playlist"))
            .and(query_param("id", "PLoldshim123"))
            .respond_with(ResponseTemplate::new(404).set_body_string("<html>404 Not Found</html>"))
            .mount(&server)
            .await;

        let reader = YouTubeLinkReader::with_base(YouTubeLinkReader::client(), &server.uri());
        for mix in [
            "https://music.youtube.com/playlist?list=RDAMVMdQw4w9WgXcQ",
            "https://www.youtube.com/playlist?list=RDdQw4w9WgXcQ",
        ] {
            let err = reader.read(mix).await.expect_err("radio mix refused");
            assert!(err.downcast_ref::<YouTubeLinkException>().is_some());
            assert!(err.to_string().contains("radio mixes"), "{err}");
        }

        let lm = reader
            .read("https://music.youtube.com/playlist?list=LM")
            .await
            .expect_err("LM refused");
        assert!(lm.to_string().contains("private"), "{lm}");

        assert!(
            YouTubeLinkReader::parse(Some("https://www.youtube.com/playlist?list=-PLleadingdash")).is_none(),
            "playlist ids starting with '-' must be rejected"
        );

        let private = reader
            .read("https://www.youtube.com/playlist?list=PLprivate123")
            .await
            .expect_err("private refused");
        assert!(private.to_string().contains("private"), "{private}");

        let old = reader
            .read("https://www.youtube.com/playlist?list=PLoldshim123")
            .await
            .expect_err("old shim refused");
        assert!(old.to_string().contains("Update yt-dlp-shim"), "{old}");

        let closed = format!("http://{}", crate::services::test_support::refused_address());
        let down = YouTubeLinkReader::with_base(YouTubeLinkReader::client(), &closed);
        let err = down
            .read("https://www.youtube.com/playlist?list=PLdown12345")
            .await
            .expect_err("unreachable shim maps to YouTubeLinkException");
        assert!(err.downcast_ref::<YouTubeLinkException>().is_some());
        assert!(err.to_string().contains("could not reach"), "{err}");
    }
}
