//! The catalog album that fills in a library album's missing songs, remembered per album. An album
//! page waits for it at most `WAIT` and otherwise goes out with the library's songs at once; the
//! lookup carries on in the background, and the next ask has it. Albums the catalog has no match
//! for are remembered too, so an offline server or an album the catalog lacks costs one lookup.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::FutureExt;
use octo_core::models::domain::Album;
use parking_lot::Mutex;

/// The longest an album page waits for the catalog before it answers with the library's songs:
/// enough for an answer already in memory, never a network round trip. The page says the
/// fill-in is still coming (`octoFillInPending`), and the web player asks again for it.
pub const WAIT: Duration = Duration::from_millis(15);
/// How long a found catalog album is reused.
pub const FOUND_FOR: Duration = Duration::from_secs(24 * 60 * 60);
/// How long "the catalog has no match" (or could not be reached) is reused.
pub const MISSING_FOR: Duration = Duration::from_secs(30 * 60);
/// Albums remembered at most; the stalest go first.
pub const KEEP: usize = 4096;

struct Known {
    album: Option<Album>,
    until: Instant,
}

#[derive(Default)]
struct Inner {
    known: HashMap<String, Known>,
    running: HashSet<String>,
}

/// Remembered fill-ins and the lookups still running, shared by every request.
#[derive(Clone, Default)]
pub struct AlbumFillIns {
    inner: Arc<Mutex<Inner>>,
}

/// What an album page gets for its fill-in.
#[derive(Debug, Clone)]
pub enum FillIn {
    /// Remembered, or found within the wait.
    Ready(Option<Album>),
    /// Still looking after the wait; the page goes out with the library's songs.
    Pending,
}

impl AlbumFillIns {
    pub fn new() -> Self {
        Self::default()
    }

    /// The key an album is remembered under: its library id, or its names when it has none.
    pub fn key(album_id: Option<&str>, artist: &str, album: &str) -> String {
        match album_id.filter(|id| !id.is_empty()) {
            Some(id) => format!("id:{id}"),
            None => format!("name:{}\u{1f}{}", artist.to_lowercase(), album.to_lowercase()),
        }
    }

    /// The remembered fill-in for `key`, when one has not run out.
    pub fn known(&self, key: &str, now: Instant) -> Option<Option<Album>> {
        let mut inner = self.inner.lock();
        match inner.known.get(key) {
            Some(known) if known.until > now => Some(known.album.clone()),
            Some(_) => {
                inner.known.remove(key);
                None
            }
            None => None,
        }
    }

    /// The fill-in for `key`: remembered, or looked up once however many pages ask, the page that
    /// starts the lookup waiting at most `wait` for it. A page that finds the lookup already
    /// running does not wait at all: that lookup has outlasted a wait once. `look` runs only when
    /// no lookup for `key` is running.
    pub async fn get<F, Fut>(&self, key: String, wait: Duration, look: F) -> FillIn
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Option<Album>> + Send + 'static,
    {
        if let Some(album) = self.known(&key, Instant::now()) {
            return FillIn::Ready(album);
        }
        let Some(lookup) = self.start(key, look) else {
            return FillIn::Pending;
        };
        match tokio::time::timeout(wait, lookup).await {
            Ok(album) => FillIn::Ready(album),
            Err(_) => FillIn::Pending,
        }
    }

    /// Starts the lookup for `key`, or `None` when one is already running.
    fn start<F, Fut>(&self, key: String, look: F) -> Option<impl Future<Output = Option<Album>>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Option<Album>> + Send + 'static,
    {
        let mut inner = self.inner.lock();
        if !inner.running.insert(key.clone()) {
            return None;
        }
        let this = self.clone();
        let work = look();
        let task = tokio::spawn(async move {
            let album = AssertUnwindSafe(work).catch_unwind().await.ok().flatten();
            this.remember(key, album.clone(), Instant::now());
            album
        });
        Some(async move { task.await.ok().flatten() })
    }

    fn remember(&self, key: String, album: Option<Album>, now: Instant) {
        let mut inner = self.inner.lock();
        inner.running.remove(&key);
        let until = now + if album.is_some() { FOUND_FOR } else { MISSING_FOR };
        inner.known.insert(key, Known { album, until });
        if inner.known.len() > KEEP {
            inner.known.retain(|_, known| known.until > now);
        }
        while inner.known.len() > KEEP {
            let Some(stalest) = inner
                .known
                .iter()
                .min_by_key(|(_, known)| known.until)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            inner.known.remove(&stalest);
        }
    }

    #[cfg(test)]
    pub(crate) fn remember_at(&self, key: &str, album: Option<Album>, now: Instant) {
        self.remember(key.to_string(), album, now);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().known.len()
    }
}
