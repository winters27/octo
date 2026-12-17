//! Reads a public Spotify playlist or album from its link.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use octo_core::common::dotnet::{is_blank, to_lower_invariant};
use regex::Regex;
use serde_json::Value;
use tracing::info;

use super::ImportTrack;
use super::import_facts::{LinkRefusal, LinkShortfall, PartialKind};
use super::import_keys::{ImportKeys, seconds_of, str_of};
use super::spotify_whole_list::{MAX_SONGS, PaceConfig, SpotifyPace, WholeListReader};

/// A refusal from Spotify, in words a person can act on. Status is the HTTP status, when there
/// was one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct SpotifyException {
    pub message: String,
    pub status: Option<u16>,
    pub refusal: LinkRefusal,
}

impl SpotifyException {
    pub fn new(refusal: LinkRefusal) -> Self {
        SpotifyException {
            message: refusal.to_string(),
            status: None,
            refusal,
        }
    }

    pub fn with_status(refusal: LinkRefusal, status: u16) -> Self {
        SpotifyException {
            status: Some(status),
            ..Self::new(refusal)
        }
    }
}

/// Why a list is missing songs the link has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortfall {
    /// Spotify stopped answering. `total` is how many songs the list has, when it said.
    Stopped { total: Option<usize> },
    /// The list is longer than Octo reads by a link.
    OverLimit { total: usize },
}

/// What a public link held: its name, picture and songs, and what is missing from them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedList {
    pub kind: String,
    pub id: String,
    pub name: String,
    pub image_url: Option<String>,
    pub tracks: Vec<ImportTrack>,
    /// Why this is not the whole list, or None when it is.
    pub shortfall: Option<Shortfall>,
    /// Songs on the list that Spotify no longer names.
    pub gone: usize,
    /// The list maker's own files, with no artist or title to find them by.
    pub unnamed: usize,
}

impl LinkedList {
    /// What is missing and what to do about it, in words, or None when nothing is. `again` says
    /// how to try once more where the person is looking.
    pub fn missing_note(&self, again: &str) -> Option<String> {
        const EXPORT: &str = "export the list with TuneMyMusic and import the file";
        let read = self.tracks.len();
        let mut notes = Vec::new();
        match self.shortfall {
            Some(Shortfall::Stopped { total: Some(total) }) => notes.push(format!(
                "Octo read {read} of {total} songs before Spotify stopped answering. {again} for the rest, or {EXPORT}."
            )),
            Some(Shortfall::Stopped { total: None }) => notes.push(format!(
                "Spotify showed Octo only {read} songs this time, and the list may have more. {again} for the rest, or {EXPORT}."
            )),
            Some(Shortfall::OverLimit { total }) => notes.push(format!(
                "This list has {total} songs, and Octo reads the first {MAX_SONGS} of a list by its link. For the rest, {EXPORT}."
            )),
            None => {}
        }
        match self.gone {
            0 => {}
            1 => notes.push("1 song has no details on Spotify any more, so it was left out.".to_string()),
            gone => notes.push(format!(
                "{gone} songs have no details on Spotify any more, so they were left out."
            )),
        }
        match self.unnamed {
            0 => {}
            1 => notes.push(
                "1 file from the list maker's own computer names no artist, so it was left out.".to_string(),
            ),
            unnamed => notes.push(format!(
                "{unnamed} files from the list maker's own computer name no artist, so they were left out."
            )),
        }
        (!notes.is_empty()).then(|| notes.join(" "))
    }

    /// What is missing, as a list keeps it, or None when nothing is.
    pub fn partial(&self) -> Option<PartialKind> {
        let shortfall = match self.shortfall {
            Some(Shortfall::Stopped { total: Some(total) }) => LinkShortfall::Stopped { total },
            Some(Shortfall::Stopped { total: None }) => LinkShortfall::MayHaveMore,
            Some(Shortfall::OverLimit { total }) => LinkShortfall::OverLimit { total },
            None => LinkShortfall::None,
        };
        (shortfall != LinkShortfall::None || self.gone > 0 || self.unnamed > 0).then_some(
            PartialKind::SpotifyLink {
                read: self.tracks.len(),
                shortfall,
                gone: self.gone,
                unnamed: self.unnamed,
            },
        )
    }
}

static LINK_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:open\.spotify\.com/(?:intl-[a-z-]+/|embed/)?|spotify:)(playlist|album)[/:]([A-Za-z0-9]{10,40})")
        .expect("the link pattern compiles")
});

static NEXT_DATA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<script id="__NEXT_DATA__" type="application/json">(.*?)</script>"#)
        .expect("the page pattern compiles")
});

/// The pace every reader of the real Spotify shares.
static PACE: LazyLock<Arc<SpotifyPace>> = LazyLock::new(|| Arc::new(SpotifyPace::new(PaceConfig::default())));

/// Reads a public Spotify playlist or album from its link, with no sign-in, starting from the
/// page Spotify serves for embedding it in other sites. That page carries at most the first 100
/// songs and drops the list maker's own files without saying so, so the visitor token on it is
/// used to ask for the whole list. When Spotify does not give it, the page's songs stand, with a
/// note that there may be more.
pub struct SpotifyLinkReader {
    /// The named "spotify-embed" client (20 s, a browser-like user agent).
    http: reqwest::Client,
    base: String,
    lists_base: String,
    pace: Arc<SpotifyPace>,
}

impl SpotifyLinkReader {
    pub const CLIENT_NAME: &str = "spotify-embed";
    /// An embed page with this many songs may stand for a longer list. It holds 100 at most, and
    /// fewer when some of the first 100 are files of the list maker's own.
    const MAY_BE_LONGER: usize = 50;

    pub fn new(http: reqwest::Client) -> Self {
        SpotifyLinkReader {
            http,
            base: "https://open.spotify.com".to_string(),
            lists_base: "https://spclient.wg.spotify.com".to_string(),
            pace: PACE.clone(),
        }
    }

    /// The same, against another address: tests point it at a local server.
    #[cfg(test)]
    pub fn with_base(http: reqwest::Client, base: &str) -> Self {
        Self::with_pace(
            http,
            base,
            PaceConfig {
                spacing: Duration::ZERO,
                slow_down: Duration::ZERO,
                ..Default::default()
            },
        )
    }

    #[cfg(test)]
    pub(super) fn with_pace(http: reqwest::Client, base: &str, pace: PaceConfig) -> Self {
        let base = base.trim_end_matches('/').to_string();
        SpotifyLinkReader {
            http,
            lists_base: base.clone(),
            base,
            pace: Arc::new(SpotifyPace::new(pace)),
        }
    }

    /// The HTTP client: a 20 second timeout, `Mozilla/5.0 (compatible; Octo)`.
    pub fn client() -> reqwest::Client {
        crate::services::http_client_factory::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("Mozilla/5.0 (compatible; Octo)")
            .build()
            .expect("the spotify-embed client builds")
    }

    /// The kind (playlist or album) and id a link or URI names, or None.
    pub fn parse(link: Option<&str>) -> Option<(String, String)> {
        let link = link.filter(|l| !is_blank(l))?.trim();
        let found = LINK_PATTERN.captures(link)?;
        Some((to_lower_invariant(&found[1]), found[2].to_string()))
    }

    pub async fn read(&self, link: &str) -> anyhow::Result<LinkedList> {
        self.read_again(link, &[]).await
    }

    /// The list as it is now. `known` holds the songs an earlier read of it named, so only songs
    /// added since are looked up.
    pub async fn read_again(&self, link: &str, known: &[ImportTrack]) -> anyhow::Result<LinkedList> {
        let Some((kind, id)) = Self::parse(Some(link)) else {
            return Err(SpotifyException::new(LinkRefusal::NotSpotify).into());
        };
        self.pace.turn().await;
        let response = self
            .http
            .get(format!("{}/embed/{kind}/{id}", self.base))
            .send()
            .await?;
        let status = response.status().as_u16();
        let album = kind == "album";
        if status == 404 {
            let refusal = if album {
                LinkRefusal::SpotifyNoPublicAlbum
            } else {
                LinkRefusal::SpotifyNoPublicPlaylist
            };
            return Err(SpotifyException::with_status(refusal, status).into());
        }
        if !response.status().is_success() {
            return Err(SpotifyException::with_status(LinkRefusal::SpotifyStatus(status), status).into());
        }
        let page = response.text().await?;
        let state = page_state(&page);
        let shown = state
            .as_ref()
            .and_then(|state| Self::shown_list(&kind, &id, state))
            .ok_or_else(|| {
                SpotifyException::new(if album {
                    LinkRefusal::SpotifyPageAlbum
                } else {
                    LinkRefusal::SpotifyPagePlaylist
                })
            })?;
        let read = match state.as_ref().and_then(visitor_token) {
            Some(token) => {
                let whole = WholeListReader {
                    http: &self.http,
                    base: &self.lists_base,
                    pace: &self.pace,
                    token,
                };
                whole.complete(shown, known).await
            }
            None => shown,
        };
        info!(
            "Read {} songs from Spotify {kind} {id} by its link",
            read.tracks.len()
        );
        Ok(read)
    }

    /// The list the embed page describes, or None when it is not the page Octo knows.
    #[cfg(test)]
    pub fn parse_page(kind: &str, id: &str, page: &str) -> Option<LinkedList> {
        Self::shown_list(kind, id, &page_state(page)?)
    }

    fn shown_list(kind: &str, id: &str, state: &Value) -> Option<LinkedList> {
        let entity = state.get("data")?.get("entity")?;
        if !entity.is_object() {
            return None;
        }
        let name = str_of(entity, "name")
            .or_else(|| str_of(entity, "title"))
            .unwrap_or_else(|| format!("Spotify {kind}"));
        let image = entity
            .get("coverArt")
            .and_then(|cover| cover.get("sources"))
            .and_then(Value::as_array)
            .and_then(|sources| sources.iter().find_map(|source| str_of(source, "url")));
        let album = (kind == "album").then(|| name.clone());
        let mut tracks = Vec::new();
        let mut shown = 0;
        if let Some(list) = entity.get("trackList").and_then(Value::as_array) {
            shown = list.len();
            for row in list {
                let Some(title) = str_of(row, "title").filter(|t| !is_blank(t)) else {
                    continue;
                };
                if str_of(row, "entityType").is_some_and(|t| t != "track") {
                    continue;
                }
                // The subtitle is the credit, artists joined by commas (with a no-break space).
                let artist = str_of(row, "subtitle")
                    .unwrap_or_default()
                    .replace('\u{a0}', " ")
                    .trim()
                    .to_string();
                tracks.push(ImportTrack {
                    key: ImportKeys::for_spotify(str_of(row, "uri").as_deref())
                        .unwrap_or_else(|| ImportKeys::for_words(Some(&artist), Some(&title))),
                    title: title.trim().to_string(),
                    artist,
                    album: album.clone(),
                    seconds: seconds_of(row.get("duration")),
                    isrc: None,
                    library_id: None,
                    video_id: None,
                    video_length_only: false,
                    added_utc: None,
                });
            }
        }
        Some(LinkedList {
            kind: kind.to_string(),
            id: id.to_string(),
            name,
            image_url: image,
            tracks,
            shortfall: (shown >= Self::MAY_BE_LONGER).then_some(Shortfall::Stopped { total: None }),
            gone: 0,
            unnamed: 0,
        })
    }
}

/// What the embed page was drawn from.
fn page_state(page: &str) -> Option<Value> {
    let found = NEXT_DATA.captures(page)?;
    let mut root: Value = serde_json::from_str(&found[1]).ok()?;
    Some(
        root.get_mut("props")?
            .get_mut("pageProps")?
            .get_mut("state")?
            .take(),
    )
}

/// The token the page gives everyone who opens it, signed in or not.
fn visitor_token(state: &Value) -> Option<&str> {
    let session = state.get("settings")?.get("session")?;
    session
        .get("accessToken")?
        .as_str()
        .filter(|token| !is_blank(token))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn links_and_uris_are_read() {
        let cases = [
            (
                "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M?si=abc",
                "playlist",
                "37i9dQZF1DXcBWIGoYBM5M",
            ),
            (
                "https://open.spotify.com/intl-de/album/4LH4d3cOWNNsVw41Gqt2kv",
                "album",
                "4LH4d3cOWNNsVw41Gqt2kv",
            ),
            (
                "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M",
                "playlist",
                "37i9dQZF1DXcBWIGoYBM5M",
            ),
            (
                "https://open.spotify.com/embed/playlist/37i9dQZF1DXcBWIGoYBM5M",
                "playlist",
                "37i9dQZF1DXcBWIGoYBM5M",
            ),
        ];
        for (link, kind, id) in cases {
            assert_eq!(
                SpotifyLinkReader::parse(Some(link)),
                Some((kind.to_string(), id.to_string())),
                "case {link}"
            );
        }
    }

    #[test]
    fn other_links_are_not_taken() {
        for link in [
            "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC",
            "https://example.com/playlist/37i9dQZF1DXcBWIGoYBM5M",
            "",
        ] {
            assert_eq!(SpotifyLinkReader::parse(Some(link)), None, "case {link}");
        }
    }

    /// The stand-in page's visitor token.
    pub(crate) const VISITOR: &str = "visitor-token";

    /// An embed page of `count` songs that gives a visitor token, for tests.
    pub(crate) fn embed_page_with_token(count: usize, name: &str) -> String {
        embed_page(count, name).replace(
            r#""state":{"#,
            &format!(r#""state":{{"settings":{{"session":{{"accessToken":"{VISITOR}"}}}},"#),
        )
    }

    /// An embed page of `count` songs, for tests.
    pub(crate) fn embed_page(count: usize, name: &str) -> String {
        let rows = (1..=count)
            .map(|i| {
                format!(
                    r#"{{"uri":"spotify:track:{i:022}","title":"Song {i}","subtitle":"Artist {i}, Guest","duration":200000,"entityType":"track"}}"#
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let json = format!(
            r#"{{"props":{{"pageProps":{{"state":{{"data":{{"entity":{{"type":"playlist","name":"{name}","coverArt":{{"sources":[{{"url":"https://i.scdn.co/image/x"}}]}},"trackList":[{rows}]}}}}}}}}}}}}"#
        );
        format!(
            r#"<html><body><script id="__NEXT_DATA__" type="application/json">{json}</script></body></html>"#
        )
    }

    #[test]
    fn an_embed_page_gives_titles_artists_and_lengths() {
        let list = SpotifyLinkReader::parse_page("playlist", "p", &embed_page(3, "Road trip")).expect("read");
        assert_eq!(list.name, "Road trip");
        assert_eq!(list.image_url.as_deref(), Some("https://i.scdn.co/image/x"));
        assert_eq!(list.tracks.len(), 3);
        assert_eq!(list.tracks[0].artist, "Artist 1, Guest");
        assert_eq!(list.tracks[0].seconds, Some(200));
        assert_eq!(list.tracks[0].key, format!("spotify:{:022}", 1));
        assert_eq!(list.shortfall, None);
        assert_eq!(
            SpotifyLinkReader::parse_page("playlist", "p", &embed_page(100, "Road trip"))
                .expect("read")
                .shortfall,
            Some(Shortfall::Stopped { total: None })
        );
        assert!(SpotifyLinkReader::parse_page("playlist", "p", "<html>changed</html>").is_none());
    }

    #[tokio::test]
    async fn a_private_playlists_link_says_to_export_it_to_a_file() {
        let server = MockServer::builder().start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let reader = SpotifyLinkReader::with_base(SpotifyLinkReader::client(), &server.uri());
        let error = reader
            .read("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M")
            .await
            .expect_err("refused");
        assert!(error.to_string().contains("TuneMyMusic"), "{error}");
        assert_eq!(
            error.downcast_ref::<SpotifyException>().and_then(|e| e.status),
            Some(404)
        );
        let calls = server.received_requests().await.expect("recording");
        assert_eq!(calls[0].url.path(), "/embed/playlist/37i9dQZF1DXcBWIGoYBM5M");
    }
}
