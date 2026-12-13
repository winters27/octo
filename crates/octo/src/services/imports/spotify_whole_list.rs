//! Reads every song of a public Spotify playlist or album, past what its embed page shows, with
//! the visitor token that page gives everyone. Requests are spaced and bounded, and stop for a
//! while when Spotify asks for that, so a list that is read again on a schedule stays cheap.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use octo_core::common::dotnet::is_blank;
use parking_lot::Mutex;
use percent_encoding::percent_decode_str;
use reqwest::{RequestBuilder, StatusCode, header};
use serde::Deserialize;
use tokio::time::Instant;
use tracing::warn;

use super::ImportTrack;
use super::import_keys::ImportKeys;
use super::spotify_link_reader::{LinkedList, Shortfall};
use super::spotify_wire::{self, SongAnswer};

/// The most songs of one list Octo reads by its link. Spotify lets a playlist hold 10,000; a few
/// old ones hold more.
pub(super) const MAX_SONGS: usize = 15_000;
/// Songs looked up in one request.
pub(super) const SONGS_A_REQUEST: usize = 400;
/// Parts of one playlist's id list read before Octo stops asking.
const MAX_PARTS: usize = 20;
const MAX_LIST_BYTES: usize = 16 * 1024 * 1024;
const MAX_DETAILS_BYTES: usize = 8 * 1024 * 1024;
const PROTOBUF: &str = "application/x-protobuf";

/// How hard the link reader may lean on Spotify.
#[derive(Debug, Clone)]
pub(super) struct PaceConfig {
    /// The least time between two requests.
    pub spacing: Duration,
    /// The wait before asking again when Spotify says to slow down but not for how long.
    pub slow_down: Duration,
    /// The longest wait Octo sits out inside one read.
    pub longest_wait: Duration,
    /// How long whole lists are left alone after Spotify turned Octo away without a time.
    pub rest: Duration,
    /// The longest rest Octo takes on Spotify's word.
    pub longest_rest: Duration,
    /// The most time one list's read may take.
    pub one_read: Duration,
}

impl Default for PaceConfig {
    fn default() -> Self {
        PaceConfig {
            spacing: Duration::from_millis(250),
            slow_down: Duration::from_secs(5),
            longest_wait: Duration::from_secs(20),
            rest: Duration::from_secs(30 * 60),
            longest_rest: Duration::from_secs(24 * 60 * 60),
            one_read: Duration::from_secs(75),
        }
    }
}

/// One pace for every Spotify request, whoever's list it is for.
pub(super) struct SpotifyPace {
    config: PaceConfig,
    next_turn: tokio::sync::Mutex<Option<Instant>>,
    resting_until: Mutex<Option<Instant>>,
}

impl SpotifyPace {
    pub fn new(config: PaceConfig) -> Self {
        SpotifyPace {
            config,
            next_turn: tokio::sync::Mutex::new(None),
            resting_until: Mutex::new(None),
        }
    }

    pub async fn turn(&self) {
        let mut next = self.next_turn.lock().await;
        if let Some(at) = *next {
            tokio::time::sleep_until(at).await;
        }
        *next = Some(Instant::now() + self.config.spacing);
    }

    fn resting(&self) -> bool {
        self.resting_until
            .lock()
            .is_some_and(|until| Instant::now() < until)
    }

    fn rest(&self, asked: Option<Duration>) {
        let rest = asked.map_or(self.config.rest, |asked| {
            asked.max(self.config.rest).min(self.config.longest_rest)
        });
        *self.resting_until.lock() = Some(Instant::now() + rest);
    }
}

/// Why the rest of a list was not read, for the log.
#[derive(Debug, thiserror::Error)]
enum Stopped {
    #[error("Spotify answered {0}")]
    Refused(u16),
    #[error("Spotify asked Octo to slow down")]
    Resting,
    #[error("it took too long")]
    OutOfTime,
    #[error("the answer was not one Octo knows")]
    Unknown,
    #[error("{0}")]
    Connection(String),
}

pub(super) struct WholeListReader<'a> {
    pub http: &'a reqwest::Client,
    pub base: &'a str,
    pub pace: &'a SpotifyPace,
    pub token: &'a str,
}

/// One row of a list, before its details are known.
#[derive(Debug, PartialEq, Eq)]
enum Row {
    Song(String),
    /// A file from the list maker's own computer, named by the list itself.
    File(Box<ImportTrack>),
}

#[derive(Default)]
struct Rows {
    rows: Vec<Row>,
    /// Songs the list has in all, read or not.
    total: usize,
    /// Own files with no artist or title to find them by.
    unnamed: usize,
    over_limit: bool,
    /// The list's own ids ended early.
    cut_short: bool,
    stopped: Option<Stopped>,
}

impl WholeListReader<'_> {
    /// `page` with every song of the list in its order, or `page` as it was when Spotify does not
    /// give the list. `known` holds songs an earlier read named, which are not looked up again.
    pub async fn complete(&self, page: LinkedList, known: &[ImportTrack]) -> LinkedList {
        let deadline = Instant::now() + self.pace.config.one_read;
        let listed = match page.kind.as_str() {
            "album" => self.album_rows(&page.id, deadline).await,
            _ => self.playlist_rows(&page.id, deadline).await,
        };
        let listed = match listed {
            Ok(listed) => listed,
            Err(why) => {
                warn!(
                    "Read only the embed page of Spotify {} {}: {why}",
                    page.kind, page.id
                );
                return page;
            }
        };
        self.with_details(page, listed, known, deadline).await
    }

    async fn with_details(
        &self,
        page: LinkedList,
        mut listed: Rows,
        known: &[ImportTrack],
        deadline: Instant,
    ) -> LinkedList {
        let on_page = by_id(&page.tracks, |_| true);
        let known = by_id(known, |song| song.album.is_some());
        let mut answers: HashMap<String, SongAnswer> = HashMap::new();
        let named = |id: &str| known.contains_key(id) || on_page.contains_key(id);
        if !listed.rows.iter().all(|row| match row {
            Row::Song(id) => named(id),
            Row::File(_) => true,
        }) {
            let mut asked = HashSet::new();
            let wanted: Vec<&str> = listed
                .rows
                .iter()
                .filter_map(|row| match row {
                    Row::Song(id) => Some(id.as_str()),
                    Row::File(_) => None,
                })
                .filter(|id| !known.contains_key(*id) && asked.insert(*id))
                .collect();
            for ids in wanted.chunks(SONGS_A_REQUEST) {
                match self.songs(ids, deadline).await {
                    Ok(found) => {
                        answers.extend(
                            ids.iter()
                                .map(|id| ((*id).to_string(), found.get(*id).cloned()))
                                .map(|(id, answer)| (id, answer.unwrap_or(SongAnswer::Unread))),
                        );
                    }
                    Err(why) => {
                        listed.stopped = Some(why);
                        break;
                    }
                }
            }
        }

        let mut tracks = Vec::with_capacity(listed.rows.len());
        let mut gone = 0;
        let mut reached_the_end = true;
        for row in &listed.rows {
            let id = match row {
                Row::File(song) => {
                    tracks.push((**song).clone());
                    continue;
                }
                Row::Song(id) => id.as_str(),
            };
            if let Some(song) = known.get(id) {
                tracks.push(ImportTrack {
                    library_id: None,
                    ..(*song).clone()
                });
            } else if let Some(SongAnswer::Song(song)) = answers.get(id) {
                tracks.push((**song).clone());
            } else if let Some(song) = on_page.get(id) {
                tracks.push((*song).clone());
            } else if answers.contains_key(id) {
                gone += 1;
            } else {
                reached_the_end = false;
                break;
            }
        }
        if let Some(why) = &listed.stopped {
            warn!(
                "Read {} of {} songs of Spotify {} {}: {why}",
                tracks.len(),
                listed.total,
                page.kind,
                page.id
            );
        }
        let total = listed.total;
        let whole = reached_the_end && !listed.cut_short;
        let shortfall = if whole && listed.over_limit {
            Some(Shortfall::OverLimit { total })
        } else if whole {
            None
        } else {
            Some(Shortfall::Stopped { total: Some(total) })
        };
        LinkedList {
            tracks,
            shortfall,
            gone,
            unnamed: listed.unnamed,
            ..page
        }
    }

    async fn playlist_rows(&self, id: &str, deadline: Instant) -> Result<Rows, Stopped> {
        let mut uris: Vec<String> = Vec::new();
        let mut length = 0;
        let mut stopped = None;
        for part in 0..MAX_PARTS {
            let mut url = format!("{}/playlist/v2/playlist/{id}", self.base);
            if part > 0 {
                url = format!("{url}?from={}&length={}", uris.len(), length - uris.len());
            }
            let ask = || self.http.get(&url).header(header::ACCEPT, "application/json");
            let read = self
                .ask(ask, MAX_LIST_BYTES, deadline)
                .await
                .and_then(|body| serde_json::from_slice::<PlaylistPart>(&body).map_err(|_| Stopped::Unknown));
            let read = match read {
                Ok(read) => read,
                Err(why) if uris.is_empty() => return Err(why),
                Err(why) => {
                    stopped = Some(why);
                    break;
                }
            };
            length = read.length;
            let contents = read.contents.unwrap_or_default();
            if contents.items.is_empty() {
                break;
            }
            uris.extend(contents.items.into_iter().map(|item| item.uri));
            if uris.len() >= length.min(MAX_SONGS) {
                break;
            }
        }
        if uris.is_empty() && length > 0 {
            return Err(Stopped::Unknown);
        }
        Ok(rows_of(&uris, length, stopped))
    }

    async fn album_rows(&self, id: &str, deadline: Instant) -> Result<Rows, Stopped> {
        let body = self.details(spotify_wire::album_request(id), deadline).await?;
        let ids = spotify_wire::read_album(&body).ok_or(Stopped::Unknown)?;
        let uris: Vec<String> = ids.iter().map(|id| format!("spotify:track:{id}")).collect();
        Ok(rows_of(&uris, uris.len(), None))
    }

    async fn songs(&self, ids: &[&str], deadline: Instant) -> Result<HashMap<String, SongAnswer>, Stopped> {
        let body = self.details(spotify_wire::songs_request(ids), deadline).await?;
        spotify_wire::read_songs(&body).ok_or(Stopped::Unknown)
    }

    async fn details(&self, request: Vec<u8>, deadline: Instant) -> Result<Vec<u8>, Stopped> {
        let url = format!("{}/extended-metadata/v0/extended-metadata", self.base);
        let ask = || {
            self.http
                .post(&url)
                .header(header::CONTENT_TYPE, PROTOBUF)
                .header(header::ACCEPT, PROTOBUF)
                .body(request.clone())
        };
        self.ask(ask, MAX_DETAILS_BYTES, deadline).await
    }

    async fn ask(
        &self,
        request: impl Fn() -> RequestBuilder,
        most_bytes: usize,
        deadline: Instant,
    ) -> Result<Vec<u8>, Stopped> {
        let mut waited = false;
        loop {
            if self.pace.resting() {
                return Err(Stopped::Resting);
            }
            if Instant::now() >= deadline {
                return Err(Stopped::OutOfTime);
            }
            let answer = tokio::time::timeout_at(deadline, async {
                self.pace.turn().await;
                let response = request().bearer_auth(self.token).send().await?;
                let status = response.status();
                let wait = retry_after(response.headers());
                let body = if status.is_success() {
                    bounded_body(response, most_bytes).await?
                } else {
                    None
                };
                Ok::<_, reqwest::Error>((status, wait, body))
            })
            .await
            .map_err(|_| Stopped::OutOfTime)?;
            let (status, wait, body) = answer.map_err(|e| {
                Stopped::Connection(crate::services::http_client_factory::reqwest_failure_message(e))
            })?;
            if status.is_success() {
                return body.ok_or(Stopped::Unknown);
            }
            match status {
                StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
                    let pause = wait.unwrap_or(self.pace.config.slow_down);
                    if waited || pause > self.pace.config.longest_wait {
                        self.pace.rest(wait);
                        return Err(Stopped::Resting);
                    }
                    if Instant::now() + pause >= deadline {
                        return Err(Stopped::OutOfTime);
                    }
                    waited = true;
                    tokio::time::sleep(pause).await;
                }
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    self.pace.rest(None);
                    return Err(Stopped::Refused(status.as_u16()));
                }
                _ => return Err(Stopped::Refused(status.as_u16())),
            }
        }
    }
}

#[derive(Deserialize)]
struct PlaylistPart {
    #[serde(default)]
    length: usize,
    contents: Option<PlaylistContents>,
}

#[derive(Deserialize, Default)]
struct PlaylistContents {
    #[serde(default)]
    items: Vec<PlaylistItem>,
}

#[derive(Deserialize)]
struct PlaylistItem {
    #[serde(default)]
    uri: String,
}

fn rows_of(uris: &[String], length: usize, stopped: Option<Stopped>) -> Rows {
    let not_songs = uris
        .iter()
        .filter(|uri| !uri.starts_with("spotify:track:") && !uri.starts_with("spotify:local:"))
        .count();
    let mut listed = Rows {
        total: length.max(uris.len()) - not_songs,
        over_limit: length.max(uris.len()) > MAX_SONGS,
        cut_short: stopped.is_some(),
        stopped,
        ..Default::default()
    };
    for uri in uris.iter().take(MAX_SONGS) {
        if let Some(id) = uri.strip_prefix("spotify:track:") {
            listed.rows.push(Row::Song(id.to_string()));
        } else if let Some(file) = uri.strip_prefix("spotify:local:") {
            match own_file(file) {
                Some(song) => listed.rows.push(Row::File(Box::new(song))),
                None => listed.unnamed += 1,
            }
        }
    }
    listed
}

/// A file from someone's own computer, which Spotify names as artist:album:title:seconds.
fn own_file(named: &str) -> Option<ImportTrack> {
    let mut parts = named.split(':').map(|part| {
        let spaced = part.replace('+', " ");
        percent_decode_str(&spaced).decode_utf8_lossy().trim().to_string()
    });
    let artist = parts.next().filter(|artist| !is_blank(artist))?;
    let album = parts.next().filter(|album| !is_blank(album));
    let title = parts.next().filter(|title| !is_blank(title))?;
    let seconds = parts
        .next()
        .and_then(|seconds| seconds.parse().ok())
        .filter(|s| *s > 0);
    Some(ImportTrack {
        key: ImportKeys::for_words(Some(&artist), Some(&title)),
        title,
        artist,
        album,
        seconds,
        ..Default::default()
    })
}

fn by_id(songs: &[ImportTrack], wanted: impl Fn(&ImportTrack) -> bool) -> HashMap<&str, &ImportTrack> {
    songs
        .iter()
        .filter(|song| wanted(song))
        .filter_map(|song| Some((song.key.strip_prefix("spotify:")?, song)))
        .collect()
}

fn retry_after(headers: &header::HeaderMap) -> Option<Duration> {
    let seconds = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    seconds.parse().ok().map(Duration::from_secs)
}

/// The whole body, or None when it is larger than `most_bytes`.
async fn bounded_body(
    mut response: reqwest::Response,
    most_bytes: usize,
) -> Result<Option<Vec<u8>>, reqwest::Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len().saturating_add(chunk.len()) > most_bytes {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

#[cfg(test)]
#[path = "spotify_whole_list_tests.rs"]
mod tests;
