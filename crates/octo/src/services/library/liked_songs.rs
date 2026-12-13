//! Each listener's liked songs, ready to be asked "do they already like this one?" about a song
//! found online: the library copy they like is another file under another id, so the question is
//! whether the two are one recording. One read of their hearts answers it for every row of every
//! list, and no row asks the music server anything.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use octo_core::common::song_identity::{SongIdentity, SongRef};
use octo_core::json::dom::Node;
use octo_core::library::generated_playlist_service::user_key;
use parking_lot::Mutex;
use tokio::time::Instant;

use super::library_ownership::LibraryOwnership;

/// How long a listener's likes are used before they are read again: a heart given or taken back
/// through Octo has them read at once, so only one given elsewhere waits. Once older, they still
/// answer while the next read runs.
const FRESH_FOR: Duration = Duration::from_secs(5 * 60);
/// How long likes are kept at all.
const KEPT_FOR: Duration = Duration::from_secs(60 * 60);
const LISTENERS_KEPT: usize = 64;
const CLEAN: &str = "clean";

/// A song as a list names it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Listed {
    pub title: String,
    pub artist: String,
    pub seconds: Option<f64>,
    pub isrcs: Vec<String>,
    /// OpenSubsonic's `explicitStatus`: "explicit", "clean", or empty when nobody knows.
    pub words: String,
}

#[derive(Debug)]
pub struct Liked {
    pub id: String,
    /// When it was liked, as the server says it.
    pub starred: String,
    song: SongRef,
    words: String,
}

#[derive(Debug, Default)]
pub struct LikedIndex {
    songs: Vec<Liked>,
    by_id: HashMap<String, usize>,
    by_title: HashMap<String, Vec<usize>>,
    by_isrc: HashMap<String, Vec<usize>>,
}

impl LikedIndex {
    /// Over the songs of a `getStarred2` answer.
    pub fn new(rows: &[Node]) -> Self {
        let mut index = Self::default();
        for row in rows {
            let text = |name: &str| row.get(name).and_then(Node::as_str).unwrap_or("").to_string();
            let (id, starred) = (text("id"), text("starred"));
            if id.is_empty() || starred.is_empty() {
                continue;
            }
            let (title, artist) = (text("title"), text("artist"));
            let isrcs: Vec<String> = match row.get("isrc") {
                Some(Node::Array(codes)) => codes
                    .iter()
                    .filter_map(Node::as_str)
                    .map(str::to_string)
                    .collect(),
                Some(code) => code.as_str().map(str::to_string).into_iter().collect(),
                None => Vec::new(),
            };
            let at = index.songs.len();
            index.by_id.insert(id.clone(), at);
            let key = SongIdentity::parse_title(&title, Some(&artist)).key;
            if !key.is_empty() {
                index.by_title.entry(key).or_default().push(at);
            }
            for code in SongIdentity::isrcs(&isrcs) {
                index.by_isrc.entry(code).or_default().push(at);
            }
            let seconds = row.get("duration").and_then(|node| match node {
                Node::Number(text) | Node::String(text) => text.parse::<f64>().ok(),
                _ => None,
            });
            index.songs.push(Liked {
                id,
                starred,
                song: SongRef::new(title, artist)
                    .with_seconds(seconds.filter(|seconds| *seconds > 0.0))
                    .with_isrcs(isrcs),
                words: text("explicitStatus"),
            });
        }
        index
    }

    pub fn is_empty(&self) -> bool {
        self.songs.is_empty()
    }

    pub fn by_id(&self, id: &str) -> Option<&Liked> {
        self.by_id.get(id).map(|&at| &self.songs[at])
    }

    /// The liked song that is this very recording, judged as Octo judges whether a song is in the
    /// library: one ISRC, or one title, artist and version at the same length. A clean edit is
    /// never the explicit original.
    pub fn same_recording(&self, listed: &Listed) -> Option<&Liked> {
        let wanted = SongRef::new(listed.title.as_str(), listed.artist.as_str())
            .with_seconds(listed.seconds.filter(|seconds| *seconds > 0.0))
            .with_isrcs(listed.isrcs.iter().cloned());
        let options = SongIdentity::owned(LibraryOwnership::DURATION_TOLERANCE_SECONDS);
        let title = SongIdentity::parse_title(&listed.title, Some(&listed.artist)).key;
        let coded = SongIdentity::isrcs(&listed.isrcs)
            .into_iter()
            .filter_map(|code| self.by_isrc.get(&code));
        coded
            .chain(self.by_title.get(&title))
            .flatten()
            .map(|&at| &self.songs[at])
            .filter(|liked| (liked.words == CLEAN) == (listed.words == CLEAN))
            .filter(|liked| SongIdentity::same(&wanted, &liked.song, Some(&options)).is_same())
            .min_by(|a, b| apart(&wanted, &a.song).total_cmp(&apart(&wanted, &b.song)))
    }
}

fn apart(a: &SongRef, b: &SongRef) -> f64 {
    match (a.seconds, b.seconds) {
        (Some(a), Some(b)) => (a - b).abs(),
        _ => f64::MAX,
    }
}

pub type Reading = Shared<BoxFuture<'static, Option<Arc<LikedIndex>>>>;

struct Kept {
    index: Arc<LikedIndex>,
    at: Instant,
}

#[derive(Default)]
struct Listener {
    kept: Option<Kept>,
    /// The read running now, by its number, which everyone who asks meanwhile waits for. A heart
    /// given or taken back drops it, so a read that began before one is never kept.
    reading: Option<(u64, Reading)>,
}

/// The likes kept for the listeners who searched lately.
#[derive(Default)]
pub struct LikedSongs {
    listeners: Mutex<HashMap<String, Listener>>,
    reads: AtomicU64,
}

impl LikedSongs {
    /// The listener's likes as they are kept, whatever their age, and a read of them when there
    /// are none or they are old. `read` is asked at most once at a time for each listener.
    pub fn look<F>(self: &Arc<Self>, username: &str, read: F) -> (Option<Arc<LikedIndex>>, Option<Reading>)
    where
        F: FnOnce() -> BoxFuture<'static, Option<Arc<Vec<Node>>>>,
    {
        let key = user_key(username);
        let now = Instant::now();
        let mut listeners = self.listeners.lock();
        listeners.retain(|_, listener| {
            listener.reading.is_some()
                || listener
                    .kept
                    .as_ref()
                    .is_some_and(|kept| now - kept.at < KEPT_FOR)
        });
        let listener = listeners.entry(key.clone()).or_default();
        let kept = listener.kept.as_ref().map(|kept| Arc::clone(&kept.index));
        if listener
            .kept
            .as_ref()
            .is_some_and(|kept| now - kept.at < FRESH_FOR)
        {
            return (kept, None);
        }
        if let Some((_, reading)) = &listener.reading {
            return (kept, Some(reading.clone()));
        }
        let number = self.reads.fetch_add(1, Ordering::Relaxed);
        let (likes, rows) = (Arc::clone(self), read());
        let task = tokio::spawn(async move {
            let index = match rows.await {
                Some(rows) => tokio::task::spawn_blocking(move || Arc::new(LikedIndex::new(&rows)))
                    .await
                    .ok(),
                None => None,
            };
            likes.finished(&key, number, index.clone());
            index
        });
        let reading: Reading = task.map(|read| read.ok().flatten()).boxed().shared();
        listener.reading = Some((number, reading.clone()));
        (kept, Some(reading))
    }

    fn finished(&self, key: &str, number: u64, index: Option<Arc<LikedIndex>>) {
        let mut listeners = self.listeners.lock();
        let Some(listener) = listeners.get_mut(key).filter(|listener| {
            listener
                .reading
                .as_ref()
                .is_some_and(|(running, _)| *running == number)
        }) else {
            return;
        };
        listener.reading = None;
        if let Some(index) = index {
            listener.kept = Some(Kept {
                index,
                at: Instant::now(),
            });
        }
        while listeners.values().filter(|l| l.kept.is_some()).count() > LISTENERS_KEPT {
            let oldest = listeners
                .iter()
                .filter_map(|(key, listener)| Some((listener.kept.as_ref()?.at, key.clone())))
                .min();
            let Some((_, oldest)) = oldest else { break };
            listeners.remove(&oldest);
        }
    }

    /// The listener hearted or unhearted something.
    pub fn forget(&self, username: &str) {
        self.listeners.lock().remove(&user_key(username));
    }
}

#[cfg(test)]
#[path = "liked_songs_tests.rs"]
mod tests;
