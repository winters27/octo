//! Notes for a library album, the `notes` and `lastFmUrl` of `getAlbumInfo`.
//!
//! Keyless first: the album's MusicBrainz release group (from its tags, else from MusicBrainz's
//! answer for its tagged release, else from the one release group that MusicBrainz's releases of
//! the same title by the same artist all belong to) finds its Wikidata item, and that item's
//! Wikipedia article gives the notes. With a Last.fm key Last.fm takes, `album.getInfo` adds
//! Last.fm's page link, and its summary when Wikipedia has none.
//!
//! Answers are kept in the [`InfoCache`] and, like Navidrome's album info, asked again in the
//! background once they are older than [`FOUND_AGE`] ([`NOTHING_AGE`] when nothing was found or a
//! source did not answer). A first ask is waited on for at most [`FIRST_WAIT`]; past that the
//! reply goes without notes and the lookup finishes on its own, so the next ask has them.
//!
//! At most [`LOOKUPS_AT_ONCE`] lookups run at a time and at most [`MOST_WAITING`] albums wait
//! for one; an ask past that starts nothing, as Navidrome's full refresh queue drops a refresh.
//! A background refresh asks MusicBrainz on its background lane, behind download checks.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::Utc;
use futures::future::{BoxFuture, Shared};
use octo_core::common::SongIdentity;
use octo_core::fingerprint::music_brainz_client::is_mbid;
use parking_lot::{Mutex, RwLock};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Semaphore;

use crate::services::fingerprint::MusicBrainzClient;
use crate::services::framework::InFlight;
use crate::services::info_cache::InfoCache;
use crate::services::last_fm::LastFmService;
use crate::services::wiki_summary::{Lookup, MUSICBRAINZ_RELEASE_GROUP, WikiSummary};

/// The info cache kind album notes are kept under.
pub const KIND: &str = "album";
/// How long found notes are served before they are asked for again: Navidrome's
/// `AlbumInfoTimeToLive`.
pub const FOUND_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How long an answer with no notes, or one a source did not answer, is served before asking again.
pub const NOTHING_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// The longest a reply waits for a first lookup.
pub const FIRST_WAIT: Duration = Duration::from_secs(5);
/// How many lookups run at once.
pub const LOOKUPS_AT_ONCE: usize = 2;
/// The most albums with a lookup started and not finished; asks past it start nothing.
pub const MOST_WAITING: usize = 2000;

/// The album name Navidrome gives an album with no album tag: never looked up.
const UNKNOWN_ALBUM: &str = "[Unknown Album]";

/// What a lookup is asked with: the album's live id and the tag facts that pick its sources.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlbumFacts {
    pub id: String,
    pub name: String,
    pub artist: String,
    pub release_id: String,
    pub release_group_id: String,
}

impl AlbumFacts {
    /// The facts a kept answer was found with: an answer for other facts (the album was
    /// retagged) is not served.
    fn asked(&self) -> String {
        format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}",
            self.name.trim(),
            self.artist.trim(),
            self.release_id.trim().to_ascii_lowercase(),
            self.release_group_id.trim().to_ascii_lowercase()
        )
    }

    fn worth_asking(&self) -> bool {
        let name = self.name.trim();
        !name.is_empty() && name != UNKNOWN_ALBUM
    }
}

/// The notes a reply carries; empty strings when there are none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Notes {
    pub notes: String,
    pub last_fm_url: String,
}

/// The sources a lookup asks, handed in per ask so the service holds only its cache.
#[derive(Clone)]
pub struct Sources {
    pub music_brainz: Arc<MusicBrainzClient>,
    pub last_fm: Arc<LastFmService>,
    /// The article languages, best first ([`crate::services::wiki_summary::languages`]).
    pub languages: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    asked: String,
    notes: String,
    last_fm_url: String,
    /// Every source asked gave a definite answer.
    complete: bool,
}

impl Stored {
    fn age_limit(&self) -> Duration {
        if self.complete && !self.notes.is_empty() {
            FOUND_AGE
        } else {
            NOTHING_AGE
        }
    }

    fn notes(&self) -> Notes {
        Notes {
            notes: self.notes.clone(),
            last_fm_url: self.last_fm_url.clone(),
        }
    }
}

type Flight = Shared<BoxFuture<'static, Option<Notes>>>;

/// Whether a lookup is for a reply waiting on it or a background refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asker {
    Reply,
    Refresh,
}

/// Takes an album off the waiting set when its lookup ends, however it ends.
struct Leave {
    waiting: Arc<Mutex<HashSet<String>>>,
    id: String,
}

impl Drop for Leave {
    fn drop(&mut self) {
        self.waiting.lock().remove(&self.id);
    }
}

pub struct AlbumNotes {
    cache: Arc<InfoCache>,
    wiki: RwLock<Arc<WikiSummary>>,
    flights: InFlight<Option<Notes>>,
    first_wait_ms: AtomicU64,
    turns: Arc<Semaphore>,
    waiting: Arc<Mutex<HashSet<String>>>,
}

impl AlbumNotes {
    /// Album notes kept in `config_dir`'s info cache, asking the real Wikidata and Wikipedia.
    pub fn new(config_dir: &Path) -> Self {
        Self::with_cache(Arc::new(InfoCache::in_config(config_dir)))
    }

    pub fn with_cache(cache: Arc<InfoCache>) -> Self {
        Self {
            cache,
            wiki: RwLock::new(Arc::new(WikiSummary::new())),
            flights: InFlight::new(),
            first_wait_ms: AtomicU64::new(millis(FIRST_WAIT)),
            turns: Arc::new(Semaphore::new(LOOKUPS_AT_ONCE)),
            waiting: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// How many albums have a lookup started and not finished.
    pub fn waiting(&self) -> usize {
        self.waiting.lock().len()
    }

    pub fn cache(&self) -> &Arc<InfoCache> {
        &self.cache
    }

    /// Asks `wiki` in place of the real Wikidata and Wikipedia.
    pub fn use_wiki(&self, wiki: WikiSummary) {
        *self.wiki.write() = Arc::new(wiki);
    }

    /// Waits at most `wait` for a first lookup.
    pub fn set_first_wait(&self, wait: Duration) {
        self.first_wait_ms.store(millis(wait), Ordering::Relaxed);
    }

    /// The album's notes: the kept answer (asked again in the background when it is old), else a
    /// lookup waited on for at most the first wait.
    pub async fn notes(&self, facts: &AlbumFacts, sources: &Sources) -> Notes {
        if !facts.worth_asking() {
            return Notes::default();
        }
        if let Some((stored, fetched_ms)) = self.kept(facts).await {
            let age = Utc::now().timestamp_millis().saturating_sub(fetched_ms);
            if age > i64::try_from(millis(stored.age_limit())).unwrap_or(i64::MAX) {
                drop(self.start(facts, sources, Asker::Refresh));
            }
            return stored.notes();
        }
        let Some(flight) = self.start(facts, sources, Asker::Reply) else {
            return Notes::default();
        };
        let wait = Duration::from_millis(self.first_wait_ms.load(Ordering::Relaxed));
        match tokio::time::timeout(wait, flight).await {
            Ok(Some(notes)) => notes,
            Ok(None) | Err(_) => Notes::default(),
        }
    }

    /// Waits for the lookup running for `album_id`, if one is.
    pub async fn settled(&self, album_id: &str) {
        let (flight, _) = self.flights.run_joined(album_id, async { None });
        flight.await;
    }

    async fn kept(&self, facts: &AlbumFacts) -> Option<(Stored, i64)> {
        let cached = self.cache.get(KIND, &facts.id).await?;
        let stored: Stored = serde_json::from_str(&cached.body).ok()?;
        (stored.asked == facts.asked()).then_some((stored, cached.fetched_ms))
    }

    /// The lookup for `facts`: the one already running, else a new one waiting its turn; None
    /// when [`MOST_WAITING`] albums are already waiting.
    fn start(&self, facts: &AlbumFacts, sources: &Sources, asker: Asker) -> Option<Flight> {
        let leave = {
            let mut waiting = self.waiting.lock();
            if waiting.contains(&facts.id) {
                None
            } else if waiting.len() >= MOST_WAITING {
                return None;
            } else {
                waiting.insert(facts.id.clone());
                Some(Leave {
                    waiting: Arc::clone(&self.waiting),
                    id: facts.id.clone(),
                })
            }
        };
        let cache = Arc::clone(&self.cache);
        let wiki = Arc::clone(&self.wiki.read());
        let turns = Arc::clone(&self.turns);
        let facts = facts.clone();
        let sources = sources.clone();
        let flight = self.flights.run(&facts.id.clone(), async move {
            let _leave = leave;
            let _turn = turns.acquire_owned().await.ok()?;
            let stored = look_up(&facts, &sources, &wiki, asker).await;
            let found = !stored.notes.is_empty() || !stored.last_fm_url.is_empty();
            if stored.complete || found {
                let body = serde_json::to_string(&stored).ok()?;
                cache
                    .put(KIND, &facts.id, &body, Utc::now().timestamp_millis())
                    .await;
            }
            Some(stored.notes())
        });
        Some(flight)
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Asks every source at once and puts their answers together.
async fn look_up(facts: &AlbumFacts, sources: &Sources, wiki: &WikiSummary, asker: Asker) -> Stored {
    let (encyclopedia, last_fm) = tokio::join!(
        wiki_notes(facts, sources, wiki, asker),
        last_fm_album(&sources.last_fm, &facts.artist, &facts.name),
    );
    let complete = !encyclopedia.is_unanswered() && !last_fm.is_unanswered();
    let wiki_text = encyclopedia.found().map(|summary| summary.text);
    let (last_fm_notes, last_fm_url) = last_fm
        .found()
        .map(|album| (album.summary, album.url))
        .unwrap_or_default();
    Stored {
        asked: facts.asked(),
        notes: wiki_text.filter(|text| !text.is_empty()).unwrap_or(last_fm_notes),
        last_fm_url,
        complete,
    }
}

async fn wiki_notes(
    facts: &AlbumFacts,
    sources: &Sources,
    wiki: &WikiSummary,
    asker: Asker,
) -> Lookup<crate::services::wiki_summary::Summary> {
    match release_group(facts, &sources.music_brainz, asker).await {
        Lookup::Found(group) => {
            wiki.by_statement(MUSICBRAINZ_RELEASE_GROUP, &group, &sources.languages)
                .await
        }
        Lookup::NotFound => Lookup::NotFound,
        Lookup::Unanswered => Lookup::Unanswered,
    }
}

/// The album's MusicBrainz release group. MusicBrainz answering nothing for a tagged release is
/// read as not answered, since its client cannot tell "unknown" from "busy". A refresh asks for
/// a release on MusicBrainz's background lane. The title search has only the lane a reply uses,
/// so it waits its turn among [`LOOKUPS_AT_ONCE`] like everything else here.
async fn release_group(facts: &AlbumFacts, music_brainz: &MusicBrainzClient, asker: Asker) -> Lookup<String> {
    let group = facts.release_group_id.trim().to_ascii_lowercase();
    if is_mbid(&group) {
        return Lookup::Found(group);
    }
    let release = facts.release_id.trim().to_ascii_lowercase();
    if is_mbid(&release) {
        let details = match asker {
            Asker::Reply => music_brainz.lookup_release(&release).await,
            Asker::Refresh => music_brainz.lookup_release_in_background(&release).await,
        };
        return match details {
            Ok(Some(details)) => details
                .group_id
                .as_deref()
                .map(|id| id.trim().to_ascii_lowercase())
                .filter(|id| is_mbid(id))
                .map_or(Lookup::NotFound, Lookup::Found),
            Ok(None) | Err(_) => Lookup::Unanswered,
        };
    }
    match music_brainz.search_releases(&facts.artist, &facts.name).await {
        Ok(Some(doc)) => group_of_search(&doc, &facts.artist, &facts.name),
        Ok(None) | Err(_) => Lookup::Unanswered,
    }
}

/// The one release group every release with this exact title by this exact artist belongs to.
/// None, or several groups (an album and its live namesake), is [`Lookup::NotFound`]: a guess.
pub fn group_of_search(doc: &Value, artist: &str, album: &str) -> Lookup<String> {
    let Some(releases) = doc.get("releases").and_then(Value::as_array) else {
        return Lookup::Unanswered;
    };
    let (artist_key, album_key) = (SongIdentity::key(artist), SongIdentity::key(album));
    if artist_key.is_empty() || album_key.is_empty() {
        return Lookup::NotFound;
    }
    let mut groups: Vec<String> = Vec::new();
    for release in releases {
        let title = release.get("title").and_then(Value::as_str).unwrap_or_default();
        if SongIdentity::key(title) != album_key || SongIdentity::key(&credited(release)) != artist_key {
            continue;
        }
        let group = release
            .get("release-group")
            .and_then(|group| group.get("id"))
            .and_then(Value::as_str)
            .map(|id| id.trim().to_ascii_lowercase())
            .filter(|id| is_mbid(id));
        if let Some(group) = group
            && !groups.contains(&group)
        {
            groups.push(group);
        }
    }
    match groups.as_slice() {
        [group] => Lookup::Found(group.clone()),
        _ => Lookup::NotFound,
    }
}

/// A release's artist credit as it reads: each name with its join phrase.
fn credited(release: &Value) -> String {
    release
        .get("artist-credit")
        .and_then(Value::as_array)
        .map(|credits| {
            credits
                .iter()
                .map(|credit| {
                    let name = credit
                        .get("name")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            credit
                                .get("artist")
                                .and_then(|a| a.get("name"))
                                .and_then(Value::as_str)
                        })
                        .unwrap_or_default();
                    let join = credit
                        .get("joinphrase")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    format!("{name}{join}")
                })
                .collect::<String>()
        })
        .unwrap_or_default()
}

/// What Last.fm's `album.getInfo` says: its summary without the "Read more" link, and its page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LastFmAlbum {
    pub summary: String,
    pub url: String,
}

/// Last.fm's album page and summary, asked only with a key Last.fm takes for `album.getInfo`:
/// with none, Last.fm is not asked and that counts as a definite answer.
async fn last_fm_album(last_fm: &LastFmService, artist: &str, album: &str) -> Lookup<LastFmAlbum> {
    if artist.trim().is_empty() || !last_fm.key_usable_for("album.getinfo") {
        return Lookup::NotFound;
    }
    match last_fm
        .ask_document("album.getInfo", &[("artist", artist), ("album", album)])
        .await
    {
        Some(doc) => last_fm_album_from(&doc, artist, album),
        None => Lookup::Unanswered,
    }
}

static READ_MORE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\s*<a href="https://www\.last\.fm/music/[^"]*">Read more on Last\.fm</a>\.?"#)
        .expect("the Last.fm read-more pattern compiles")
});

/// An `album.getInfo` answer, only when it is about the album asked for. A summary that is only
/// Last.fm's "Read more" link (an album with no wiki) is no summary.
pub fn last_fm_album_from(doc: &Value, artist: &str, album: &str) -> Lookup<LastFmAlbum> {
    if doc.get("error").is_some() {
        return Lookup::NotFound;
    }
    let Some(found) = doc.get("album") else {
        return Lookup::Unanswered;
    };
    let answered_artist = found.get("artist").and_then(Value::as_str).unwrap_or_default();
    let answered_album = found.get("name").and_then(Value::as_str).unwrap_or_default();
    if SongIdentity::key(answered_artist) != SongIdentity::key(artist)
        || SongIdentity::key(answered_album) != SongIdentity::key(album)
    {
        return Lookup::NotFound;
    }
    let raw = found
        .get("wiki")
        .and_then(|wiki| wiki.get("summary"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let summary = if raw.starts_with("<a href=\"https://www.last.fm/music/") {
        String::new()
    } else {
        READ_MORE.replace_all(raw, "").trim().to_string()
    };
    let url = found
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    Lookup::Found(LastFmAlbum { summary, url })
}

#[cfg(test)]
#[path = "album_notes_tests.rs"]
mod tests;
