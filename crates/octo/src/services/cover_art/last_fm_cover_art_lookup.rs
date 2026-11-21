//! Cover art from Last.fm.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use octo_core::common::cover_names::{release_artist_fits, release_title_fits};
use octo_core::common::dotnet;
use octo_core::json::element::{enumerate_array, get_string, try_get_property};
use octo_core::metadata::accept_language_header;
use octo_core::settings::{LastFmSettings, MetadataSettings};
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use reqwest::header::{ACCEPT_LANGUAGE, HeaderMap, HeaderValue};
use serde_json::Value;
use tracing::debug;

use super::i_cover_art_source::ICoverArtSource;
use crate::services::framework::HttpAnswer;
use crate::services::framework::http::client_builder;
use crate::services::last_fm::last_fm_key::{self, KeyVerdict, LastFmKey};

/// Cover art via Last.fm's `track.getInfo` / `album.getInfo`. Uses
/// the API key Octo already has configured for radio. Coverage overlaps a lot
/// with iTunes/Deezer: included as the third fallback so we still get
/// something for tracks the other two whiffed (often live recordings, remixes,
/// or very recent releases that haven't been indexed yet by streaming APIs).
///
/// Notable wart: Last.fm *artist* images were officially deprecated in
/// 2019: the API now returns a star-shaped placeholder for `artist.getInfo`
/// images. We don't bother calling that endpoint for artist routings.
pub struct LastFmCoverArtLookup {
    client: reqwest::Client,
    /// The Last.fm API key captured at construction, used when no shared key state is given.
    api_key: String,
    /// The shared record of what Last.fm takes: the key set now, read at each lookup, and the
    /// methods it refuses, which are asked nothing.
    shared: Option<Arc<LastFmKey>>,
    base_url: String,
}

impl LastFmCoverArtLookup {
    pub const BASE_URL: &'static str = "https://ws.audioscrobbler.com/2.0/";

    pub fn new(last_fm: &LastFmSettings, metadata: &MetadataSettings) -> Self {
        Self::with_base_url(last_fm, metadata, Self::BASE_URL)
    }

    /// A lookup that asks another host: a test's mock server.
    pub fn with_base_url(last_fm: &LastFmSettings, metadata: &MetadataSettings, base_url: &str) -> Self {
        // The Accept-Language is captured once, on the client, at construction.
        let mut headers = HeaderMap::new();
        if let Some(language) = accept_language_header::header_value(metadata)
            && let Ok(value) = HeaderValue::from_str(&language)
        {
            headers.insert(ACCEPT_LANGUAGE, value);
        }
        let client = client_builder()
            .timeout(Duration::from_secs(8))
            .default_headers(headers)
            .build()
            .expect("the Last.fm cover client builds");
        Self {
            client,
            api_key: last_fm.api_key.clone(),
            shared: None,
            base_url: base_url.to_string(),
        }
    }

    /// Reads the key, and what Last.fm takes, from the shared record.
    pub fn with_shared_key(mut self, key: Arc<LastFmKey>) -> Self {
        self.shared = Some(key);
        self
    }

    fn key(&self) -> String {
        self.shared
            .as_ref()
            .map_or_else(|| self.api_key.clone(), |shared| shared.current())
    }

    fn usable(&self, method: &str) -> bool {
        self.shared
            .as_ref()
            .map_or(!self.api_key.is_empty(), |shared| shared.usable(method))
    }

    async fn fetch(&self, routing: &SoulseekRouting) -> anyhow::Result<Option<Bytes>> {
        let artist = routing.artist.as_deref().unwrap_or("").trim();
        let img_url = match routing.kind {
            RoutingKind::Album => {
                let album = routing
                    .album
                    .as_deref()
                    .or(routing.title.as_deref())
                    .unwrap_or("")
                    .trim();
                self.get_album_image_url(artist, album).await?
            }
            // Last.fm artist.getInfo returns the placeholder star, never a real image
            RoutingKind::Artist => None,
            RoutingKind::Song => {
                self.get_track_image_url(artist, routing.title.as_deref().unwrap_or("").trim())
                    .await?
            }
        };
        let Some(img_url) = img_url.filter(|u| !u.is_empty()) else {
            return Ok(None);
        };

        let answer = HttpAnswer::read(self.client.get(&img_url).send().await?).await?;
        Ok(answer.is_success().then_some(answer.body))
    }

    async fn get_track_image_url(&self, artist: &str, title: &str) -> anyhow::Result<Option<String>> {
        if title.is_empty() || !self.usable("track.getinfo") {
            return Ok(None);
        }
        let url = format!(
            "{}?method=track.getInfo&artist={}&track={}&api_key={}&format=json&autocorrect=1",
            self.base_url,
            dotnet::escape_data_string(artist),
            dotnet::escape_data_string(title),
            self.key()
        );
        self.pick_image_from_response(&url, "track", Some("album"), (title, artist))
            .await
    }

    async fn get_album_image_url(&self, artist: &str, album: &str) -> anyhow::Result<Option<String>> {
        if album.is_empty() {
            return Ok(None);
        }
        if !self.usable("album.getinfo") {
            // Singles often have no album entry anyway: the song's own lookup may still answer.
            return self.get_track_image_url(artist, album).await;
        }
        let url = format!(
            "{}?method=album.getInfo&artist={}&album={}&api_key={}&format=json&autocorrect=1",
            self.base_url,
            dotnet::escape_data_string(artist),
            dotnet::escape_data_string(album),
            self.key()
        );
        // The album response has the image array directly under <album>.
        let direct = self
            .pick_image_from_response(&url, "album", None, (album, artist))
            .await?;
        if direct.as_deref().is_some_and(|d| !d.is_empty()) {
            return Ok(direct);
        }
        // Singles often don't have an album entry: fall back to track-level lookup
        // using the album name as if it were the title.
        self.get_track_image_url(artist, album).await
    }

    /// Walks the Last.fm response to find the best image URL. Path differs
    /// depending on which endpoint we hit:
    ///   track.getInfo  → response.track.album.image[]
    ///   album.getInfo  → response.album.image[]
    /// The image[] array has entries with sizes "small"/"medium"/"large"/
    /// "extralarge"/"mega"; we pick the largest non-empty one.
    async fn pick_image_from_response(
        &self,
        url: &str,
        outer_key: &str,
        inner_key: Option<&str>,
        (title, artist): (&str, &str),
    ) -> anyhow::Result<Option<String>> {
        let seq = self.shared.as_ref().map(|shared| shared.begin());
        let sent = async { anyhow::Ok(HttpAnswer::read(self.client.get(url).send().await?).await?) }.await;
        if let (Some(shared), Some(seq), Some(key), Some(method)) = (
            self.shared.as_ref(),
            seq,
            last_fm_key::query_value(url, "api_key"),
            last_fm_key::method_of(url),
        ) {
            let verdict = sent.as_ref().map_or(KeyVerdict::NoAnswer, last_fm_key::classify);
            shared.note(key, &method, seq, verdict);
        }
        let answer = sent?;
        if !answer.is_success() {
            return Ok(None);
        }
        let doc: Value = serde_json::from_str(&answer.text())?;
        if !names_fit(&doc, outer_key, title, artist)? {
            return Ok(None);
        }
        pick_image(&doc, outer_key, inner_key)
    }
}

/// A text field, or an object's `name` or `#text`, as Last.fm writes an artist either way.
fn text_of(value: Option<&Value>) -> anyhow::Result<Option<&str>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if let Some(text) = value.as_str() {
        return Ok(Some(text));
    }
    for key in ["name", "#text"] {
        if let Some(inner) = try_get_property(value, key)? {
            return Ok(get_string(inner)?);
        }
    }
    Ok(None)
}

/// Whether the answer is the release or the track asked for, by its own artist: Last.fm's
/// autocorrect answers with whatever it thinks was meant, which can be another artist's record of
/// a near name.
fn names_fit(doc: &Value, outer_key: &str, title: &str, artist: &str) -> anyhow::Result<bool> {
    let Some(outer) = try_get_property(doc, outer_key)? else {
        return Ok(false);
    };
    let (mut titles, mut artists): (Vec<&str>, Vec<&str>) = (Vec::new(), Vec::new());
    titles.extend(text_of(try_get_property(outer, "name")?)?);
    artists.extend(text_of(try_get_property(outer, "artist")?)?);
    if let Some(album) = try_get_property(outer, "album")? {
        titles.extend(text_of(try_get_property(album, "title")?)?);
        artists.extend(text_of(try_get_property(album, "artist")?)?);
    }
    Ok(titles.iter().any(|name| release_title_fits(title, name))
        && artists.iter().any(|name| release_artist_fits(&[artist], name)))
}

fn pick_image(doc: &Value, outer_key: &str, inner_key: Option<&str>) -> anyhow::Result<Option<String>> {
    let Some(outer) = try_get_property(doc, outer_key)? else {
        return Ok(None);
    };
    let image_host = match inner_key {
        Some(inner_key) => match try_get_property(outer, inner_key)? {
            Some(inner) => inner,
            None => return Ok(None),
        },
        None => outer,
    };
    let Some(images @ Value::Array(_)) = try_get_property(image_host, "image")? else {
        return Ok(None);
    };

    let size_ranking = |size: &str| match size {
        "mega" => 5,
        "extralarge" => 4,
        "large" => 3,
        "medium" => 2,
        "small" => 1,
        _ => 0,
    };
    let mut best = None;
    let mut best_score = -1;
    for img in enumerate_array(images)? {
        let size = match try_get_property(img, "size")? {
            Some(s) => get_string(s)?.unwrap_or(""),
            None => "",
        };
        let text = match try_get_property(img, "#text")? {
            Some(t) => get_string(t)?.unwrap_or(""),
            None => "",
        };
        if text.is_empty() {
            continue;
        }
        // Last.fm's "deprecated artist image" placeholder is hosted at
        // /i/u/2a96cbd8b46e442fc41c2b86b821562f.png: explicitly skip it
        // so we don't return a star icon as cover art.
        if text.contains("2a96cbd8b46e442fc41c2b86b821562f") {
            continue;
        }
        let rank = size_ranking(size);
        if rank > best_score {
            best_score = rank;
            best = Some(text.to_string());
        }
    }
    Ok(best)
}

#[async_trait]
impl ICoverArtSource for LastFmCoverArtLookup {
    fn name(&self) -> &str {
        "lastfm"
    }

    async fn try_fetch(&self, routing: &SoulseekRouting, _background: bool) -> Option<Bytes> {
        if !self.usable("track.getinfo") && !self.usable("album.getinfo") {
            return None;
        }
        if routing.artist.as_deref().unwrap_or("").trim().is_empty() {
            return None;
        }
        match self.fetch(routing).await {
            Ok(bytes) => bytes,
            Err(e) => {
                debug!(
                    "lastfm lookup failed for {}/{}/{}: {e}",
                    routing.artist.as_deref().unwrap_or(""),
                    routing.title.as_deref().unwrap_or(""),
                    routing.album.as_deref().unwrap_or("")
                );
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{any, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    /// An album with no image of its own falls back to the track lookup, the largest
    /// real image wins, and the star placeholder never does.
    #[tokio::test]
    async fn the_largest_real_image_wins_and_an_album_falls_back_to_the_track() {
        let server = MockServer::builder().start().await;
        let img = |name: &str| format!("{}/img/{name}", server.uri());
        Mock::given(query_param("method", "album.getInfo"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"album":{"image":[]}}"#))
            .mount(&server)
            .await;
        Mock::given(query_param("method", "track.getInfo"))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                r##"{{"track":{{"name":"Sexy Boy","artist":{{"name":"Air"}},"album":{{"image":[
                    {{"size":"small","#text":"{}"}},
                    {{"size":"mega","#text":"https://x/i/u/2a96cbd8b46e442fc41c2b86b821562f.png"}},
                    {{"size":"extralarge","#text":"{}"}},
                    {{"size":"large","#text":""}}]}}}}}}"##,
                img("small.jpg"),
                img("xl.jpg")
            )))
            .mount(&server)
            .await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_string("xl-bytes"))
            .mount(&server)
            .await;
        let last_fm = LastFmSettings {
            api_key: "key".into(),
            ..Default::default()
        };
        let lookup = LastFmCoverArtLookup::with_base_url(
            &last_fm,
            &MetadataSettings::default(),
            &format!("{}/2.0/", server.uri()),
        );

        let bytes = lookup
            .try_fetch(
                &SoulseekRouting {
                    kind: RoutingKind::Album,
                    artist: Some("Air".into()),
                    album: Some("Sexy Boy".into()),
                    ..Default::default()
                },
                false,
            )
            .await
            .expect("an image");

        assert_eq!(&bytes[..], b"xl-bytes");
        let requests = server.received_requests().await.unwrap_or_default();
        assert_eq!(
            requests.last().map(|r| r.url.path().to_string()).as_deref(),
            Some("/img/xl.jpg")
        );
        assert!(
            requests[0]
                .url
                .as_str()
                .contains("api_key=key&format=json&autocorrect=1")
        );

        // No key, no lookups at all.
        let keyless = LastFmCoverArtLookup::with_base_url(
            &LastFmSettings::default(),
            &MetadataSettings::default(),
            &server.uri(),
        );
        let before = server.received_requests().await.unwrap_or_default().len();
        assert!(
            keyless
                .try_fetch(
                    &SoulseekRouting {
                        artist: Some("Air".into()),
                        title: Some("x".into()),
                        ..Default::default()
                    },
                    false
                )
                .await
                .is_none()
        );
        assert_eq!(server.received_requests().await.unwrap_or_default().len(), before);
    }
}
