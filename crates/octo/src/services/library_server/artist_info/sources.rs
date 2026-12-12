//! The sources a library artist's info comes from. None of them needs a key: the Open Music
//! Graph Octo installs (similar artists, read on disk), MusicBrainz (the artist's id and links),
//! Wikipedia through Wikidata (the biography, by the shared `wiki_summary` fetcher), Deezer
//! (biography, related artists, picture), ListenBrainz (similar artists) and Apple Music
//! (picture). Last.fm adds its biography and similar artists when a key is set.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use octo_core::common::{SongIdentity, octo_user_agent};
use octo_core::fingerprint::heart_gate::MusicBrainzFact;
use octo_core::metadata::deezer_image::is_stock_deezer_image;
use octo_core::metadata::deezer_metadata_service::ArtistHit;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::services::charts::apple_music_pages::{AppleMusicPages, LaneCell};
use crate::services::fingerprint::music_brainz_client::{Lane, MusicBrainzClient, deezer_artist_id_from_url};
use crate::services::framework::http::client_builder;
use crate::services::last_fm::last_fm_service::LastFmService;
use crate::services::metadata::{DeezerMetadataService, Searched};
use crate::services::radio::open_music_graph_store::OpenMusicGraphStore;
use crate::services::wiki_summary::{Lookup, MUSICBRAINZ_ARTIST, Summary, WIKIDATA_API, WikiSummary};

/// The most similar artists one source is asked for, and the most kept.
pub const MOST_SIMILAR: usize = 100;
/// The largest picture or page read.
const MOST_BYTES: usize = 16 * 1024 * 1024;
/// The side of the picture asked of Apple and of Deezer.
const APPLE_SIDE: u32 = 1500;
const DEEZER_PICTURE: &str = "1200x1200-000000-90-0-0.jpg";
/// Same-name MusicBrainz artists whose releases are compared with the library's albums.
const MOST_NAMESAKES: usize = 3;
/// How long Deezer's anonymous sign-in token is used.
const DEEZER_TOKEN_LIFE: Duration = Duration::from_secs(10 * 60);
/// ListenBrainz's similar-artist model, the one Navidrome asks for.
const LISTEN_BRAINZ_ALGORITHM: &str =
    "session_based_days_9000_session_300_contribution_5_threshold_15_limit_50_skip_30";

/// Where each keyless source is asked. Tests point every one at a mock server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtistInfoHosts {
    /// Wikidata's action API.
    pub wikidata_api: String,
    /// `<root>/<language>` in place of `https://<language>.wikipedia.org`; None for Wikipedia.
    pub wikipedia_root: Option<String>,
    pub listen_brainz_labs: String,
    pub itunes: String,
    pub apple_music: String,
    pub deezer_auth: String,
    pub deezer_pipe: String,
}

impl Default for ArtistInfoHosts {
    fn default() -> Self {
        Self {
            wikidata_api: WIKIDATA_API.into(),
            wikipedia_root: None,
            listen_brainz_labs: "https://labs.api.listenbrainz.org".into(),
            itunes: "https://itunes.apple.com".into(),
            apple_music: "https://music.apple.com".into(),
            deezer_auth: "https://auth.deezer.com".into(),
            deezer_pipe: "https://pipe.deezer.com".into(),
        }
    }
}

impl ArtistInfoHosts {
    /// Every source at one address: a test's mock server.
    pub fn at(base: &str) -> Self {
        let base = base.trim_end_matches('/').to_string();
        Self {
            wikidata_api: format!("{base}/w/api.php"),
            wikipedia_root: Some(base.clone()),
            listen_brainz_labs: base.clone(),
            itunes: base.clone(),
            apple_music: base.clone(),
            deezer_auth: base.clone(),
            deezer_pipe: base,
        }
    }
}

/// What one source said.
#[derive(Debug, Clone, PartialEq)]
pub enum Asked<T> {
    Found(T),
    /// The source answered and has nothing.
    Nothing,
    /// The source could not be asked or did not answer: worth asking again later.
    Busy,
}

impl<T> Asked<T> {
    pub fn found(self) -> Option<T> {
        match self {
            Asked::Found(value) => Some(value),
            Asked::Nothing | Asked::Busy => None,
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(self, Asked::Busy)
    }
}

/// A similar artist a source names, with its MusicBrainz id when the source gives one.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SimilarName {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mbid: String,
}

/// The links MusicBrainz lists for an artist, and the titles of its release groups.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtistLinks {
    pub apple_id: Option<String>,
    pub deezer_id: Option<String>,
    pub last_fm: Option<String>,
    pub release_titles: Vec<String>,
}

/// Reads [`ArtistLinks`] from MusicBrainz's answer for an artist with `inc=url-rels+release-groups`.
pub fn read_links(doc: &Value) -> ArtistLinks {
    let mut links = ArtistLinks::default();
    let relations = doc.get("relations").and_then(Value::as_array);
    for relation in relations.into_iter().flatten() {
        if relation.get("ended").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(resource) = relation
            .get("url")
            .and_then(|url| url.get("resource"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Ok(url) = url::Url::parse(resource.trim()) else {
            continue;
        };
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        let segments: Vec<String> = url
            .path_segments()
            .map(|parts| parts.filter(|p| !p.is_empty()).map(str::to_string).collect())
            .unwrap_or_default();
        if host == "music.apple.com" || host == "itunes.apple.com" {
            if links.apple_id.is_none()
                && segments.iter().any(|s| s == "artist")
                && let Some(last) = segments.last()
            {
                let id = last.trim_start_matches("id");
                if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                    links.apple_id = Some(id.to_string());
                }
            }
        } else if host.ends_with("deezer.com") {
            if links.deezer_id.is_none() {
                links.deezer_id = deezer_artist_id_from_url(resource);
            }
        } else if (host == "last.fm" || host.ends_with(".last.fm"))
            && links.last_fm.is_none()
            && segments.first().is_some_and(|first| first == "music")
            && segments.len() >= 2
        {
            links.last_fm = Some(format!("https://www.last.fm/music/{}", segments[1]));
        }
    }
    links.release_titles = doc
        .get("release-groups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|group| group.get("title").and_then(Value::as_str))
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_string)
        .collect();
    links
}

/// The artist photo of an Apple Music artist page: the header's artwork template
/// (`.../{w}x{h}{c}.{f}`). None when the page has no header artwork, which is how Apple shows an
/// artist with no photo; the page's other pictures (similar artists, albums) are never taken.
pub fn apple_header_artwork(html: &str) -> Option<String> {
    let at = html.find("id=\"serialized-server-data\"")?;
    let open = html[at..].find('>')? + at + 1;
    let close = html[open..].find("</script>")? + open;
    let doc: Value = serde_json::from_str(&html[open..close]).ok()?;
    let pages = doc.get("data").and_then(Value::as_array)?;
    pages
        .iter()
        .filter_map(|page| page.get("data")?.get("sections")?.as_array())
        .flatten()
        .find(|section| section.get("itemKind").and_then(Value::as_str) == Some("artistDetailHeader"))
        .and_then(|section| {
            section
                .get("items")?
                .get(0)?
                .get("artwork")?
                .get("dictionary")?
                .get("url")?
                .as_str()
                .map(str::to_string)
        })
        .filter(|url| url.contains("{w}"))
}

/// An Apple artwork template at `side` px, cropped square, as a JPEG.
pub fn apple_artwork_url(template: &str, side: u32) -> String {
    let side = side.to_string();
    template
        .replace("{w}", &side)
        .replace("{h}", &side)
        .replace("{c}", "cc")
        .replace("{f}", "jpg")
}

/// A Deezer artist picture address asked at 1200 px and JPEG quality 90, its softer default
/// (quality 80) being the visible blur; the address as it is when it has another shape.
pub fn deezer_picture_url(url: &str) -> String {
    match url.rsplit_once('/') {
        Some((head, last))
            if last.contains('x') && last.ends_with(".jpg") && head.contains("/images/artist/") =>
        {
            format!("{head}/{DEEZER_PICTURE}")
        }
        _ => url.to_string(),
    }
}

/// Plain text of a biography that may hold HTML: tags dropped, the common entities read, runs
/// of white space made one.
pub fn plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Text made safe to place inside HTML.
pub fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The Last.fm page of an artist by name.
pub fn last_fm_page(name: &str) -> String {
    let encoded: String = url::form_urlencoded::byte_serialize(name.trim().as_bytes()).collect();
    format!("https://www.last.fm/music/{encoded}")
}

/// The similar artists of several sources as one list, in the sources' order (every name of the
/// first source, then the ones the next adds), every name once and never the artist itself.
pub fn merge_in_order(artist: &str, lists: Vec<Vec<SimilarName>>) -> Vec<SimilarName> {
    let own = SongIdentity::key(artist);
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for similar in lists.into_iter().flatten() {
        let key = SongIdentity::key(&similar.name);
        if key.is_empty() || key == own || !seen.insert(key) {
            continue;
        }
        out.push(similar);
        if out.len() >= MOST_SIMILAR {
            break;
        }
    }
    out
}

/// The Deezer artist a name search means: one under that very name (exact case first), the one
/// with the most fans among same-name artists; `preferred` (an id MusicBrainz links) wins when it
/// is among them.
pub fn pick_deezer_artist(name: &str, hits: &[ArtistHit], preferred: Option<&str>) -> Option<ArtistHit> {
    let wanted = SongIdentity::key(name);
    let same: Vec<&ArtistHit> = hits
        .iter()
        .filter(|hit| SongIdentity::key(&hit.name) == wanted)
        .collect();
    if let Some(id) = preferred
        && let Some(hit) = hits.iter().find(|hit| hit.deezer_id == id)
    {
        return Some(hit.clone());
    }
    same.into_iter()
        .max_by_key(|hit| (hit.name == name.trim(), hit.fans))
        .cloned()
}

/// The outside sources, with the clients Octo already has for MusicBrainz, Deezer's API,
/// Last.fm and Apple's one-a-second gate.
pub struct Sources {
    http: reqwest::Client,
    hosts: ArtistInfoHosts,
    last_fm: Arc<LastFmService>,
    deezer: Arc<DeezerMetadataService>,
    music_brainz: Arc<MusicBrainzClient>,
    apple: Arc<AppleMusicPages>,
    music_graph: Arc<OpenMusicGraphStore>,
    wiki: WikiSummary,
    deezer_token: Mutex<Option<(String, Instant)>>,
}

impl Sources {
    pub fn new(
        hosts: ArtistInfoHosts,
        last_fm: Arc<LastFmService>,
        deezer: Arc<DeezerMetadataService>,
        music_brainz: Arc<MusicBrainzClient>,
        apple: Arc<AppleMusicPages>,
        music_graph: Arc<OpenMusicGraphStore>,
    ) -> Self {
        let http = client_builder()
            .gzip(true)
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(5))
            .user_agent(octo_user_agent::value())
            .build()
            .expect("the artist info client builds");
        let wiki = WikiSummary::with_bases(&hosts.wikidata_api, hosts.wikipedia_root.as_deref());
        Self {
            http,
            hosts,
            last_fm,
            deezer,
            music_brainz,
            apple,
            music_graph,
            wiki,
            deezer_token: Mutex::new(None),
        }
    }

    /// The artists the Open Music Graph links to one, strongest first; none when no graph is
    /// installed or it does not know the artist.
    pub fn graph_similar(&self, name: &str, mbid: Option<&str>) -> Vec<SimilarName> {
        self.music_graph
            .similar_artists(name, mbid, MOST_SIMILAR)
            .into_iter()
            .map(|(name, _)| SimilarName {
                name,
                mbid: String::new(),
            })
            .collect()
    }

    /// The MusicBrainz id of the artist of this name. When several artists share the name, the
    /// one whose releases include an album of the library; none when no release says which.
    pub async fn music_brainz_id(&self, name: &str, albums: &[String], lane: Lane) -> Asked<String> {
        let Ok(found) = self.music_brainz.asked_artists_named(name, lane).await else {
            return Asked::Busy;
        };
        match found.as_slice() {
            [] => Asked::Nothing,
            [only] => Asked::Found(only.id.clone()),
            several => {
                let wanted: HashSet<String> = albums
                    .iter()
                    .map(|album| SongIdentity::key(album))
                    .filter(|key| !key.is_empty())
                    .collect();
                let mut busy = false;
                for candidate in several.iter().take(MOST_NAMESAKES) {
                    match self.music_brainz.artist_links_document(&candidate.id, lane).await {
                        MusicBrainzFact::Known(doc) => {
                            let links = read_links(&doc);
                            if links
                                .release_titles
                                .iter()
                                .any(|title| wanted.contains(&SongIdentity::key(title)))
                            {
                                return Asked::Found(candidate.id.clone());
                            }
                        }
                        MusicBrainzFact::Busy => busy = true,
                        MusicBrainzFact::NotKnown | MusicBrainzFact::GaveUp => {}
                    }
                }
                if busy { Asked::Busy } else { Asked::Nothing }
            }
        }
    }

    /// The links MusicBrainz lists for an artist id.
    pub async fn links(&self, mbid: &str, lane: Lane) -> Asked<ArtistLinks> {
        match self.music_brainz.artist_links_document(mbid, lane).await {
            MusicBrainzFact::Known(doc) => Asked::Found(read_links(&doc)),
            MusicBrainzFact::Busy => Asked::Busy,
            MusicBrainzFact::NotKnown | MusicBrainzFact::GaveUp => Asked::Nothing,
        }
    }

    /// The Wikipedia summary of the article about the one Wikidata item carrying this
    /// MusicBrainz artist id, in the first of `languages` it has one in.
    pub async fn wikipedia(&self, mbid: &str, languages: &[String]) -> Asked<Summary> {
        match self.wiki.by_statement(MUSICBRAINZ_ARTIST, mbid, languages).await {
            Lookup::Found(summary) => Asked::Found(summary),
            Lookup::NotFound => Asked::Nothing,
            Lookup::Unanswered => Asked::Busy,
        }
    }

    /// The Deezer artist of this name.
    pub async fn deezer_artist(
        &self,
        name: &str,
        preferred: Option<&str>,
        background: bool,
    ) -> Asked<ArtistHit> {
        match self.deezer.search_artists_checked(name, 10, background).await {
            Searched::Answered(hits) => match pick_deezer_artist(name, &hits, preferred) {
                Some(hit) => Asked::Found(hit),
                None => Asked::Nothing,
            },
            Searched::CouldNotAsk => Asked::Busy,
        }
    }

    /// The artists Deezer relates to one, most related first.
    pub async fn deezer_similar(&self, deezer_id: &str) -> Vec<SimilarName> {
        self.deezer
            .related_artists(deezer_id, MOST_SIMILAR as i32)
            .await
            .into_iter()
            .map(|hit| SimilarName {
                name: hit.name,
                mbid: String::new(),
            })
            .collect()
    }

    /// Deezer's biography of an artist, as plain text. Asked as Deezer's own site asks, with an
    /// anonymous sign-in token, the way Navidrome reads it.
    pub async fn deezer_biography(&self, deezer_id: &str, lang: &str) -> Asked<String> {
        let token = match self.deezer_token().await {
            Asked::Found(token) => token,
            Asked::Nothing => return Asked::Nothing,
            Asked::Busy => return Asked::Busy,
        };
        let body = json!({
            "operationName": "ArtistBio",
            "variables": { "artistId": deezer_id },
            "query": "query ArtistBio($artistId: String!) { artist(artistId: $artistId) { bio { full } } }",
        });
        let address = format!("{}/api", self.hosts.deezer_pipe.trim_end_matches('/'));
        let request = self
            .http
            .post(&address)
            .bearer_auth(&token)
            .header(reqwest::header::ACCEPT_LANGUAGE, lang)
            .json(&body);
        let doc = match self.json(request).await {
            Asked::Found(doc) => doc,
            Asked::Nothing => {
                *self.deezer_token.lock() = None;
                return Asked::Nothing;
            }
            Asked::Busy => return Asked::Busy,
        };
        let full = doc
            .pointer("/data/artist/bio/full")
            .and_then(Value::as_str)
            .map(plain_text)
            .unwrap_or_default();
        if full.is_empty() {
            Asked::Nothing
        } else {
            Asked::Found(full)
        }
    }

    async fn deezer_token(&self) -> Asked<String> {
        if let Some((token, until)) = self.deezer_token.lock().clone()
            && Instant::now() < until
        {
            return Asked::Found(token);
        }
        let address = format!(
            "{}/login/anonymous?jo=p&rto=c",
            self.hosts.deezer_auth.trim_end_matches('/')
        );
        let doc = match self.json(self.http.get(&address)).await {
            Asked::Found(doc) => doc,
            other => return other.map_nothing(),
        };
        match doc.get("jwt").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            Some(token) => {
                *self.deezer_token.lock() = Some((token.to_string(), Instant::now() + DEEZER_TOKEN_LIFE));
                Asked::Found(token.to_string())
            }
            None => Asked::Nothing,
        }
    }

    /// The artists ListenBrainz finds listened to alongside one, by its MusicBrainz id.
    pub async fn listen_brainz_similar(&self, mbid: &str) -> Asked<Vec<SimilarName>> {
        let address = format!(
            "{}/similar-artists/json",
            self.hosts.listen_brainz_labs.trim_end_matches('/')
        );
        let request = self
            .http
            .get(&address)
            .query(&[("artist_mbids", mbid), ("algorithm", LISTEN_BRAINZ_ALGORITHM)]);
        let doc = match self.json(request).await {
            Asked::Found(doc) => doc,
            Asked::Nothing => return Asked::Nothing,
            Asked::Busy => return Asked::Busy,
        };
        let similar: Vec<SimilarName> = doc
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let name = item.get("name")?.as_str()?.trim();
                (!name.is_empty()).then(|| SimilarName {
                    name: name.to_string(),
                    mbid: item
                        .get("artist_mbid")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                })
            })
            .take(MOST_SIMILAR)
            .collect();
        if similar.is_empty() {
            Asked::Nothing
        } else {
            Asked::Found(similar)
        }
    }

    /// Last.fm's similar artists, when a key is set.
    pub async fn last_fm_similar(&self, name: &str) -> Vec<SimilarName> {
        self.last_fm
            .get_similar_artists(name, MOST_SIMILAR as i32)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|similar| SimilarName {
                name: similar.name,
                mbid: String::new(),
            })
            .collect()
    }

    /// Last.fm's biography, when a key is set.
    pub async fn last_fm_biography(&self, name: &str) -> Option<String> {
        self.last_fm.artist_biography(name).await
    }

    /// The artist's photo from Apple Music: the artist id MusicBrainz links, else the official
    /// iTunes search's artist of this very name, then the header photo of its public page.
    /// Every request to Apple waits its turn at the gate Apple's chart pages share.
    pub async fn apple_picture(&self, name: &str, apple_id: Option<&str>, lane: &LaneCell) -> Asked<Vec<u8>> {
        let id = match apple_id {
            Some(id) => id.to_string(),
            None => match self.itunes_artist_id(name, lane).await {
                Asked::Found(id) => id,
                Asked::Nothing => return Asked::Nothing,
                Asked::Busy => return Asked::Busy,
            },
        };
        let address = format!(
            "{}/us/artist/x/{id}",
            self.hosts.apple_music.trim_end_matches('/')
        );
        self.apple.gate().wait_in(lane, || false).await;
        let html = match self.text(self.http.get(&address)).await {
            Asked::Found(html) => html,
            Asked::Nothing => return Asked::Nothing,
            Asked::Busy => return Asked::Busy,
        };
        let Some(template) = apple_header_artwork(&html) else {
            return Asked::Nothing;
        };
        self.image(&apple_artwork_url(&template, APPLE_SIDE)).await
    }

    async fn itunes_artist_id(&self, name: &str, lane: &LaneCell) -> Asked<String> {
        let address = format!("{}/search", self.hosts.itunes.trim_end_matches('/'));
        let request = self.http.get(&address).query(&[
            ("media", "music"),
            ("entity", "musicArtist"),
            ("limit", "5"),
            ("term", name.trim()),
        ]);
        self.apple.gate().wait_in(lane, || false).await;
        let doc = match self.json(request).await {
            Asked::Found(doc) => doc,
            Asked::Nothing => return Asked::Nothing,
            Asked::Busy => return Asked::Busy,
        };
        let wanted = SongIdentity::key(name);
        doc.get("results")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|result| {
                result
                    .get("artistName")
                    .and_then(Value::as_str)
                    .is_some_and(|said| SongIdentity::key(said) == wanted)
            })
            .and_then(|result| result.get("artistId").and_then(Value::as_i64))
            .map_or(Asked::Nothing, |id| Asked::Found(id.to_string()))
    }

    /// The Deezer artist's picture at 1200 px, quality 90; never Deezer's stand-in.
    pub async fn deezer_picture(&self, hit: &ArtistHit) -> Asked<Vec<u8>> {
        let Some(url) = hit
            .picture_url
            .as_deref()
            .filter(|url| !is_stock_deezer_image(url))
        else {
            return Asked::Nothing;
        };
        let sharper = deezer_picture_url(url);
        match self.image(&sharper).await {
            Asked::Found(bytes) => Asked::Found(bytes),
            _ if sharper != url => self.image(url).await,
            other => other,
        }
    }

    /// A picture's bytes, only when they are an image.
    async fn image(&self, address: &str) -> Asked<Vec<u8>> {
        match self.bytes(self.http.get(address)).await {
            Asked::Found(bytes) if octo_media::cover::cover_image::measure(&bytes).is_some() => {
                Asked::Found(bytes)
            }
            Asked::Found(_) | Asked::Nothing => Asked::Nothing,
            Asked::Busy => Asked::Busy,
        }
    }

    async fn json(&self, request: reqwest::RequestBuilder) -> Asked<Value> {
        match self.bytes(request).await {
            Asked::Found(bytes) => match serde_json::from_slice(&bytes) {
                Ok(doc) => Asked::Found(doc),
                Err(_) => Asked::Busy,
            },
            Asked::Nothing => Asked::Nothing,
            Asked::Busy => Asked::Busy,
        }
    }

    async fn text(&self, request: reqwest::RequestBuilder) -> Asked<String> {
        match self.bytes(request).await {
            Asked::Found(bytes) => Asked::Found(String::from_utf8_lossy(&bytes).into_owned()),
            Asked::Nothing => Asked::Nothing,
            Asked::Busy => Asked::Busy,
        }
    }

    /// The body of a 2xx answer; nothing for a 4xx but 429; busy for every other answer and for
    /// none.
    async fn bytes(&self, request: reqwest::RequestBuilder) -> Asked<Vec<u8>> {
        let Ok(mut response) = request.send().await else {
            return Asked::Busy;
        };
        let status = response.status();
        if status.as_u16() == 429 || status.is_server_error() {
            return Asked::Busy;
        }
        if !status.is_success() {
            return Asked::Nothing;
        }
        if response.content_length().is_some_and(|n| n > MOST_BYTES as u64) {
            return Asked::Nothing;
        }
        let mut body = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if body.len() + chunk.len() > MOST_BYTES {
                        return Asked::Nothing;
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => return Asked::Found(body),
                Err(_) => return Asked::Busy,
            }
        }
    }
}

impl<T> Asked<T> {
    /// The same nothing or busy, for another kind of answer; a found answer reads as nothing.
    fn map_nothing<U>(self) -> Asked<U> {
        match self {
            Asked::Busy => Asked::Busy,
            Asked::Found(_) | Asked::Nothing => Asked::Nothing,
        }
    }
}
