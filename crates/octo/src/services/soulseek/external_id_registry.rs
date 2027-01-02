//! The external id registry, the store behind `external-ids.json`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use indexmap::{IndexMap, IndexSet};
use octo_core::common::SongIdentity;
use octo_core::fingerprint::heart_gate::{AlbumContext, HeardRecord, PlayedMark};
use octo_core::metadata::apple_as_deezer::apple_id;
use octo_core::soulseek::catalog_length::CatalogSource;
use octo_core::soulseek::{LengthSource, ProvenIds, RoutingKind, SongLength, SoulseekRouting, StreamFacts};
use parking_lot::{Mutex, MutexGuard};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use super::SoulseekMetadataService;
use super::other_takes::{OtherTakes, Takes};
use super::song_video_pick::song_video;
use super::stream_choices::StreamChoices;
use crate::services::state_file;
use crate::services::you_tube::YouTubeHit;

/// Told of every heard record the registry stores: the registered routing's short id, the user
/// and the record.
pub type HeardListener = Arc<dyn Fn(&str, &str, &HeardRecord) + Send + Sync>;

/// Told with a song's registered short id after a video was pinned on it.
pub type PinnedListener = Arc<dyn Fn(&str) + Send + Sync>;

/// Whether YouTube confirmed a video gone, as the shim's rounds keep it.
pub type GoneCheck = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// What a background pick (a warmer's, radio's) may do with a hit on a song whose takes may mark
/// videos ([`ExternalIdRegistry::offer_background_hit`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakeOffer {
    /// No take marks a video of the song, a choice guards it, or its pin is the hit or a video no
    /// take marks: the caller offers the hit as it always did.
    AsBefore,
    /// The hit was YouTube Music's row of the song that no take marks, or the take's proven video,
    /// and went through [`ExternalIdRegistry::replace_marked`]; true when the song plays it now.
    Offered(bool),
    /// The song's takes have marks and the hit may not land: nothing changed, and a marked pin was
    /// queued for the recheck.
    Kept,
}

/// A song id resolved to its routing: the id it is (or would be) registered under, and whether
/// the registry holds it.
struct Resolved {
    id: String,
    routing: SharedRouting,
    registered: bool,
}

/// Where the video a song's next play starts on comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextFrom {
    /// A person's choice, or Octo's own pick for a routing still marked chosen.
    Choice,
    /// The video the recheck found better, taken at the next play's start.
    Pending,
    /// The pinned video.
    Pin,
}

/// The video a song's next play starts on, with its own length when the routing knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextVideo {
    pub video: String,
    pub seconds: Option<i32>,
    pub from: NextFrom,
}

/// What one song row's facts are computed from, taken from the routing under its lock and let go
/// before anything else is locked: the names, the pin, the video the next play starts on and that
/// video's own length, the pin's stream facts (only when the next play starts on the pin), the
/// catalog's length, the proven ids of the video that plays, and the served-value stamp.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RoutingFacts {
    /// The id the routing is (or would be) registered under.
    pub id: String,
    /// Whether the registry holds it.
    pub registered: bool,
    pub artist: String,
    pub title: String,
    /// The pinned video.
    pub pinned: Option<String>,
    /// The video the next play starts on.
    pub video: Option<String>,
    /// Where `video` comes from.
    pub from: Option<NextFrom>,
    /// `video`'s own length.
    pub seconds: Option<i32>,
    /// The pin's stream facts while `video` is the pin; empty otherwise.
    pub facts: StreamFacts,
    /// [`ExternalIdRegistry::catalog_of`].
    pub catalog: Option<i32>,
    /// The proven ids of `video`, only while it is the video they were proven for.
    pub proven: Option<ProvenIds>,
    pub not_provable: bool,
    pub changed_at: Option<DateTime<Utc>>,
    /// `video` is the pin and came from YouTube Music's song row.
    pub song_row: bool,
}

/// A routing the registry and its callers share. The registry keeps the very routing a caller
/// registered and hands the same one back from `lookup`, and callers change it in place
/// (pinning a video, settling a catalog artist), so it is one routing behind a mutex. The
/// mutex also guards the routing's [`SongLength`] updates.
///
/// Lock order: the registry never takes a routing's lock while holding its own, so a caller
/// may hold a routing locked and still call into the registry.
#[derive(Debug, Clone, Default)]
pub struct SharedRouting(Arc<Mutex<SoulseekRouting>>);

impl SharedRouting {
    pub fn new(routing: SoulseekRouting) -> Self {
        SharedRouting(Arc::new(Mutex::new(routing)))
    }

    /// The routing, locked for reading or changing in place.
    pub fn lock(&self) -> MutexGuard<'_, SoulseekRouting> {
        self.0.lock()
    }

    /// A copy of the routing as it is now.
    pub fn snapshot(&self) -> SoulseekRouting {
        self.0.lock().clone()
    }

    /// Whether both are the same routing, not merely equal ones.
    pub fn ptr_eq(&self, other: &SharedRouting) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// `SongLength::remember` under the routing's lock.
    pub fn remember_length(&self, seconds: Option<i32>, source: LengthSource) -> bool {
        SongLength::remember(&mut self.0.lock(), seconds, source)
    }

    /// `SongLength::shown` under the routing's lock.
    pub fn shown_length(&self) -> (Option<i32>, LengthSource) {
        SongLength::shown(&self.0.lock())
    }
}

impl From<SoulseekRouting> for SharedRouting {
    fn from(routing: SoulseekRouting) -> Self {
        SharedRouting::new(routing)
    }
}

/// Server-side registry that maps short opaque IDs (Navidrome-shaped 22-char base62)
/// to Soulseek/YouTube routing info. Subsonic clients are picky about song-id format:
/// some quietly drop entries with long pipe-delimited IDs from their play queues.
/// Translating to a short, alphabetic-looking key avoids that whole class of issue.
///
/// IDs are deterministic (sha256-derived) so the same routing always produces the
/// same id; this keeps caches/de-duplication on the client side stable across calls.
/// The dictionary is LRU-bounded so a single user can't grow it without limit.
///
/// ## Persistence
///
/// The registry is the ONLY thing that knows an id is ours: `parse_external_id` decides
/// "external" by looking it up here. So when this was memory-only, every restart made
/// every id a client still held look local, and those ids were relayed to Navidrome,
/// which has no such media and answers error 70 "data not found". Clients surface that
/// per play and per poll, which reads as a stream of errors from a working server.
///
/// Ids are deterministic, so re-running the search that minted one brings it back. That
/// is a recovery, not a design: a queue built before a restart has no reason to search
/// again. Writing the map down is what makes an id outlive the process.
///
/// Flushing: [`ExternalIdRegistry::flush`] writes when something changed. It runs every 10 s
/// from [`ExternalIdRegistry::run_flusher`] (a worker, which flushes once more on shutdown) and
/// once more on `Drop`.
///
/// ## Kept ids
///
/// Playlists keep songs found online by their registry id. Those ids are kept
/// ([`ExternalIdRegistry::set_kept`]): never trimmed, one live routing per id that every reader
/// shares, written in the same file with the keys that keep them. An id no key holds any more
/// goes back to the LRU with its own recency stamp.
pub struct ExternalIdRegistry {
    path: Option<PathBuf>,
    lru: Mutex<Lru>,
    dirty: AtomicBool,
    flush_lock: Mutex<()>,
    recovery: Mutex<Option<RoutingRecovery>>,
    /// Asked on a lookup miss before `recovery`, in order; what one answers is filed under the id
    /// asked for as it is ([`Self::restore_as`]), with no hash check.
    sources: Mutex<Vec<RoutingRecovery>>,
    /// The versions people chose for songs, and the ids each song played under.
    choices: StreamChoices,
    /// How many bodies of each bound play are streaming now, by the play's live key.
    live_plays: Arc<Mutex<HashMap<String, usize>>>,
    /// The videos found to be another recording than a song, by [`Self::song_key`], newest last:
    /// at most [`Self::MAX_REFUSED_PER_SONG`] a song and [`Self::MAX_REFUSED_SONGS`] songs, the
    /// oldest song going first. Written to `refused-videos.json` beside the registry's file.
    ///
    /// Lock order: a routing's lock may be held when this is taken; this is never held while
    /// taking a routing's lock.
    refused: Mutex<IndexMap<String, Vec<String>>>,
    refused_dirty: AtomicBool,
    /// Told after a heard record is stored, outside every lock.
    heard_listeners: Mutex<Vec<HeardListener>>,
    /// The written line of every kept id, reused by the next flush unless the id changed. Only a
    /// flush touches it, under `flush_lock`.
    kept_lines: Mutex<HashMap<String, KeptLine>>,
    /// How often [`Self::run_flusher`] writes.
    flush_interval: Duration,
    /// Kept lines written from their routing rather than from `kept_lines`.
    kept_renders: AtomicUsize,
    /// Writes of the registry's file that succeeded.
    file_writes: AtomicUsize,
    /// Songs whose stale-ranked pin a background pick disagreed with, for the recheck, oldest
    /// first; at most [`Self::MAX_RECHECKS_WANTED`].
    rechecks_wanted: Mutex<IndexSet<String>>,
    /// Told when a song joins `rechecks_wanted`.
    #[allow(
        clippy::disallowed_types,
        reason = "a worker's wake for new work, awaited at its own top"
    )]
    recheck_wake: tokio::sync::Notify,
    /// Told after a pin lands, outside the registry's locks.
    pinned_listeners: Mutex<Vec<PinnedListener>>,
    /// The other takes of catalog tracks, in `other-takes.json` beside the registry's file. Read
    /// only from a copy of a routing, with no routing or map locked.
    other_takes: OtherTakes,
    /// Asked whether YouTube confirmed a video gone; none answers no.
    gone_check: Mutex<Option<GoneCheck>>,
    #[cfg(test)]
    before_insert: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// One line of `refused-videos.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct PersistedRefusal {
    #[serde(deserialize_with = "state_file::null_as_default")]
    song: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    videos: Vec<String>,
}

/// A durable source of song routings that outlives the registry's bounded cache.
pub type RoutingRecovery = Arc<dyn Fn(&str) -> Option<SoulseekRouting> + Send + Sync>;

/// The entries and their recency: a stamp per entry and a map from stamp to id keep the
/// most-recently-used order without a linear removal from a list on every touch. Kept ids live
/// beside them under the same mutex, so an id is in exactly one of the two maps.
#[derive(Default)]
struct Lru {
    by_id: HashMap<String, (SharedRouting, u64)>,
    /// Stamp → id; the highest stamp is the most recently used.
    order: BTreeMap<u64, String>,
    next: u64,
    /// Ids a playlist keeps, never trimmed: each with the keys that hold it and its stamp.
    kept: HashMap<String, Kept>,
    /// The ids each key holds.
    holders: HashMap<String, HashSet<String>>,
    /// Each key's last applied revision, remembered after the key empties.
    revisions: HashMap<String, u64>,
    /// Keys read from the file that no `set_kept` has named since.
    unconfirmed: HashSet<String>,
    /// Kept ids whose written line is out of date.
    kept_changed: HashSet<String>,
}

/// A kept id's routing, the keys that hold it and its recency stamp.
struct Kept {
    routing: SharedRouting,
    keys: BTreeSet<String>,
    stamp: u64,
}

/// A kept id's line as the last flush wrote it, with the stamp and keys it was written with.
struct KeptLine {
    stamp: u64,
    keys: Vec<String>,
    text: String,
}

impl Lru {
    fn touch(&mut self, id: &str) {
        let stamp = self.next;
        self.next += 1;
        if let Some((_, old)) = self.by_id.get_mut(id) {
            self.order.remove(old);
            *old = stamp;
            self.order.insert(stamp, id.to_string());
        }
    }

    fn trim(&mut self) {
        while self.by_id.len() > ExternalIdRegistry::MAX_ENTRIES {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            self.by_id.remove(&oldest);
        }
    }

    /// The next stamp.
    fn stamp(&mut self) -> u64 {
        let stamp = self.next;
        self.next += 1;
        stamp
    }

    /// The routing under `id` in either map.
    fn find(&self, id: &str) -> Option<SharedRouting> {
        self.kept
            .get(id)
            .map(|kept| kept.routing.clone())
            .or_else(|| self.by_id.get(id).map(|(r, _)| r.clone()))
    }

    /// Every entry of both maps, most recently used first.
    fn recent_first(&self) -> Vec<(String, SharedRouting)> {
        let mut all: Vec<(u64, &String, &SharedRouting)> = self
            .by_id
            .iter()
            .map(|(id, (routing, stamp))| (*stamp, id, routing))
            .chain(self.kept.iter().map(|(id, kept)| (kept.stamp, id, &kept.routing)))
            .collect();
        all.sort_unstable_by_key(|(stamp, _, _)| std::cmp::Reverse(*stamp));
        all.into_iter()
            .map(|(_, id, routing)| (id.clone(), routing.clone()))
            .collect()
    }

    /// Every entry of both maps, in no order.
    fn all(&self) -> Vec<(String, SharedRouting)> {
        self.by_id
            .iter()
            .map(|(id, (routing, _))| (id.clone(), routing.clone()))
            .chain(
                self.kept
                    .iter()
                    .map(|(id, kept)| (id.clone(), kept.routing.clone())),
            )
            .collect()
    }

    /// Makes `key` hold `id`, moving it out of the LRU with its stamp. False when neither map
    /// has it.
    fn hold(&mut self, id: &str, key: &str) -> bool {
        if let Some(kept) = self.kept.get_mut(id) {
            kept.keys.insert(key.to_string());
            self.kept_changed.insert(id.to_string());
            return true;
        }
        let Some((routing, stamp)) = self.by_id.remove(id) else {
            return false;
        };
        self.order.remove(&stamp);
        self.kept.insert(
            id.to_string(),
            Kept {
                routing,
                keys: BTreeSet::from([key.to_string()]),
                stamp,
            },
        );
        self.kept_changed.insert(id.to_string());
        true
    }

    /// Takes `key` off `id`; an id no key holds goes back to the LRU with its own stamp. True
    /// when it went back.
    fn let_go(&mut self, id: &str, key: &str) -> bool {
        let Some(kept) = self.kept.get_mut(id) else {
            return false;
        };
        kept.keys.remove(key);
        if !kept.keys.is_empty() {
            self.kept_changed.insert(id.to_string());
            return false;
        }
        if let Some(Kept { routing, stamp, .. }) = self.kept.remove(id) {
            self.order.insert(stamp, id.to_string());
            self.by_id.insert(id.to_string(), (routing, stamp));
        }
        self.kept_changed.remove(id);
        true
    }
}

/// One line of `external-ids.json` (the private record `Persisted(string Id, SoulseekRouting Routing)`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Persisted {
    #[serde(deserialize_with = "state_file::null_as_default")]
    id: String,
    routing: Option<SoulseekRouting>,
    /// The keys that keep the id; left out for an id only the LRU holds.
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "state_file::null_as_default"
    )]
    kept: Vec<String>,
    /// The id's recency stamp. Files written before it carry none and are read by line order.
    #[serde(skip_serializing_if = "Option::is_none")]
    recency: Option<u64>,
}

const ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

impl ExternalIdRegistry {
    pub const MAX_ENTRIES: usize = 10_000;

    /// How many refused videos a song keeps.
    pub const MAX_REFUSED_PER_SONG: usize = SoulseekRouting::MAX_REFUSED_VIDEOS;

    /// How many songs keep refused videos.
    pub const MAX_REFUSED_SONGS: usize = 20_000;

    /// How many songs wait for the recheck at most; the oldest goes first.
    pub const MAX_RECHECKS_WANTED: usize = 1_024;

    /// A search registers well over a hundred routings, so flushing per write
    /// would turn one search into a hundred file writes. Coalesce instead: the window is
    /// short next to the restarts this exists to survive.
    pub const FLUSH_INTERVAL: Duration = Duration::from_secs(10);

    /// In memory only (`new ExternalIdRegistry()`), for tests.
    pub fn in_memory() -> Self {
        Self::new(None::<PathBuf>)
    }

    /// A registry kept in the file at `path` (loaded now), or in memory only when the path is
    /// absent or blank.
    pub fn new(path: Option<impl AsRef<Path>>) -> Self {
        let path = path
            .map(|p| p.as_ref().to_path_buf())
            .filter(|p| !p.as_os_str().to_string_lossy().trim().is_empty());
        let choices = StreamChoices::open(path.as_deref());
        let other_takes = OtherTakes::open(path.as_deref());
        let registry = ExternalIdRegistry {
            path,
            lru: Mutex::new(Lru::default()),
            dirty: AtomicBool::new(false),
            flush_lock: Mutex::new(()),
            recovery: Mutex::new(None),
            sources: Mutex::new(Vec::new()),
            choices,
            live_plays: Arc::new(Mutex::new(HashMap::new())),
            refused: Mutex::new(IndexMap::new()),
            refused_dirty: AtomicBool::new(false),
            heard_listeners: Mutex::new(Vec::new()),
            kept_lines: Mutex::new(HashMap::new()),
            flush_interval: Self::FLUSH_INTERVAL,
            kept_renders: AtomicUsize::new(0),
            file_writes: AtomicUsize::new(0),
            rechecks_wanted: Mutex::new(IndexSet::new()),
            #[allow(
                clippy::disallowed_types,
                clippy::disallowed_methods,
                reason = "a worker's wake for new work, awaited at its own top"
            )]
            recheck_wake: tokio::sync::Notify::new(),
            pinned_listeners: Mutex::new(Vec::new()),
            other_takes,
            gone_check: Mutex::new(None),
            #[cfg(test)]
            before_insert: Mutex::new(None),
        };
        if registry.path.is_some() {
            registry.load_refused();
            registry.load();
        }
        registry
    }

    /// The same registry, flushed every `every` by [`Self::run_flusher`].
    pub fn with_flush_interval(mut self, every: Duration) -> Self {
        self.flush_interval = every;
        self
    }

    pub fn register(&self, routing: impl Into<SharedRouting>) -> String {
        self.register_handle(routing).0
    }

    /// [`Self::register`], also handing back the routing the registry holds under the id now: the
    /// kept routing when the id is kept (it took what the newcomer knows), else the newcomer.
    /// Kept or LRU is decided again under the lock when the routing goes in, so a `set_kept`
    /// meanwhile never leaves two copies.
    pub fn register_handle(&self, routing: impl Into<SharedRouting>) -> (String, SharedRouting) {
        let routing = routing.into();
        let id = Self::make_short_id(&routing.lock());
        let (existing, existing_kept) = {
            let lru = self.lru.lock();
            match lru.kept.get(&id) {
                Some(kept) => (Some(kept.routing.clone()), true),
                None => (lru.by_id.get(&id).map(|(r, _)| r.clone()), false),
            }
        };
        let registered_already = existing.as_ref().is_some_and(|p| p.ptr_eq(&routing));
        let previous = existing.filter(|p| !p.ptr_eq(&routing));

        {
            let mut r = routing.lock();
            // A video a routing arrives with was named by whoever minted it, not picked by a
            // ranking.
            if !registered_already && r.has_you_tube() && r.video_pick == 0 {
                r.video_pick = SoulseekRouting::VIDEO_NAMED;
            }
            self.apply_refusals(&mut r);
        }

        // If a person explicitly clicked "Let Octo pick" on an imported playlist pin for this
        // song, downgrade incoming VIDEO_IMPORTED to VIDEO_CHOSEN (even after LRU eviction or
        // restart) so song_video / apply_choice_at_start honor Octo's pick instead of resurrecting
        // the undone playlist video.
        let imported_undone = {
            let snap = routing.snapshot();
            snap.video_pick == SoulseekRouting::VIDEO_IMPORTED && self.imported_pin_undone(&snap)
        };
        if imported_undone {
            let mut r = routing.lock();
            if r.video_pick == SoulseekRouting::VIDEO_IMPORTED {
                r.video_pick = SoulseekRouting::VIDEO_CHOSEN;
            }
        }

        let merged_into = match previous {
            Some(previous) if existing_kept => {
                let guarded = self.pin_guarded(&previous.snapshot());
                Self::merge_into_kept(&previous, &routing, guarded);
                Some(previous)
            }
            Some(previous) => {
                // A video a person chose (or one still marked chosen/imported) stays over a fresh
                // mint's; and an explicit Octo undo ("Let Octo pick") stays over a re-imported
                // playlist pin so reopening the playlist does not undo the person's reset.
                let keeps_pin = {
                    let p = previous.snapshot();
                    p.video_pick == SoulseekRouting::VIDEO_CHOSEN
                        || p.video_pick == SoulseekRouting::VIDEO_IMPORTED
                        || self.pin_guarded(&p)
                        || imported_undone
                };
                self.merge_into_newcomer(&id, &routing, &previous, keeps_pin);
                None
            }
            None => None,
        };
        let stored = self.store(id, routing, merged_into);
        // A merge or a mint that left the song on a video its takes mark is looked at again. A
        // routing with no pin needs no look: read under its own lock, let go at once, before any
        // copy of it is made.
        let pinned = stored.1.lock().has_you_tube();
        if pinned {
            self.recheck_if_marked(&stored.0);
        }
        stored
    }

    /// Files `newcomer` under `id`, deciding kept or LRU under the lock. A kept id keeps its own
    /// routing, which takes what the newcomer knows (unless `merged_into` is that routing and
    /// took it already). Otherwise the LRU holds `merged_into` when there is one, else the
    /// newcomer, at the newest end. Hands back the routing the registry holds.
    fn store(
        &self,
        id: String,
        newcomer: SharedRouting,
        merged_into: Option<SharedRouting>,
    ) -> (String, SharedRouting) {
        #[cfg(test)]
        self.pause_before_insert();
        let mut guard = self.lru.lock();
        let lru = &mut *guard;
        let stamp = lru.stamp();
        if let Some(kept) = lru.kept.get_mut(&id) {
            kept.stamp = stamp;
            let handle = kept.routing.clone();
            drop(guard);
            let took = handle.ptr_eq(&newcomer) || merged_into.as_ref().is_some_and(|m| m.ptr_eq(&handle));
            if !took {
                let guarded = self.pin_guarded(&handle.snapshot());
                Self::merge_into_kept(&handle, &newcomer, guarded);
            }
            self.mark_changed(&id);
            return (id, handle);
        }
        let stored = merged_into.unwrap_or(newcomer);
        if let Some((_, old)) = lru.by_id.insert(id.clone(), (stored.clone(), stamp)) {
            lru.order.remove(&old);
        }
        lru.order.insert(stamp, id.clone());
        lru.trim();
        drop(guard);
        self.dirty.store(true, Ordering::SeqCst);
        (id, stored)
    }

    /// What a fresh routing takes from the one it replaces in the LRU under the same id `id`. With
    /// `keeps_pin` (a person chose the previous routing's video, or it is still marked chosen),
    /// the previous video, its mark and its stream facts win over a video the newcomer was minted
    /// with. The plays bound to their videos always carry over; past the cap the least recently
    /// bound go first, a binding with a body streaming now last.
    fn merge_into_newcomer(
        &self,
        id: &str,
        routing: &SharedRouting,
        previous: &SharedRouting,
        keeps_pin: bool,
    ) {
        // The plays streaming now, read before any routing is locked.
        let live = self.live_keys();
        // Read the earlier routing under its own lock, then let it go before taking the
        // new one's, so two registrations never hold both.
        let (
            prev_album_id,
            prev_album_external_id,
            (seconds, source),
            prev_isrc,
            prev_artist_id,
            prev_explicit,
            prev_album,
        ) = {
            let p = previous.lock();
            (
                p.external_album_id.clone(),
                p.album_external_id.clone(),
                SongLength::shown(&p),
                p.isrc.clone(),
                p.external_artist_id.clone(),
                p.explicit_content,
                p.album.clone(),
            )
        };
        let (
            prev_video,
            prev_stream,
            prev_stream_ref,
            prev_album_stream_ref,
            prev_discovery_source,
            prev_refused,
            prev_pick,
            prev_contexts,
            prev_heard,
            prev_plays,
        ) = {
            let p = previous.lock();
            (
                p.you_tube_id.clone().filter(|v| !v.is_empty()),
                p.stream_facts(),
                p.stream_ref
                    .clone()
                    .filter(|r| !r.trim().is_empty())
                    .map(|r| r.trim().to_string()),
                p.album_stream_ref.clone().filter(|r| !r.trim().is_empty()),
                p.discovery_source.clone().filter(|s| !s.trim().is_empty()),
                p.refused_videos.clone(),
                p.video_pick,
                p.contexts.clone(),
                p.heard.clone(),
                p.plays.clone(),
            )
        };
        let (prev_learned, prev_pending, prev_song_row) = {
            let p = previous.lock();
            (p.clone(), p.pending.clone(), p.song_row_video)
        };
        let prev_artwork_url = previous.lock().artwork_url.clone();
        let prev_artist_ref = previous.lock().artist_ref.clone();
        let prev_proven = previous.lock().proven.clone();
        let prev_artists = previous.lock().artists.clone();
        let mut r = routing.lock();
        if r.artwork_url.is_none() {
            r.artwork_url = prev_artwork_url;
        }
        if r.artist_ref.is_none() {
            r.artist_ref = prev_artist_ref;
        }
        // A song row mints an album routing with no Deezer id (`convert_song_to_json`), and
        // it hashes to the same id as the one an album search already resolved. Registering
        // it must not erase that id. Best-effort only: this is an optimization, and losing
        // the race just sends `get_album` down its cached name-lookup fallback. A song never
        // carries the catalog's album id: the albums it was listed from are its contexts.
        if r.kind != RoutingKind::Song && r.external_album_id.is_none() && prev_album_id.is_some() {
            r.external_album_id = prev_album_id;
        }
        // The albums people listed the song from and what each person heard: a fresh mint
        // carries none, and a copy read from elsewhere may carry older ones, so each person
        // keeps the later of the two.
        if !prev_contexts.is_empty() || !prev_heard.is_empty() {
            r.merge_heard(&prev_contexts, &prev_heard);
        }
        // Every search and every station playlist mints its songs again, and each mint is a
        // fresh routing. Without this, the length a lookup found for a song lasted until the
        // next search for it, which is why a row that had a length could lose it again.
        if source > r.shown_duration_source {
            r.shown_duration = seconds;
            r.shown_duration_source = source;
        }
        // The same for the ISRC an album listing found: a search row for the same song
        // names none, and must not forget it.
        if r.isrc.is_none() {
            r.isrc = prev_isrc;
        }
        // The artists a song's source listed apart: a mint that did not list them keeps them.
        if r.artists.is_empty() {
            r.artists = prev_artists;
        }
        // And the catalog artist an artist search or page settled on: every album row
        // mints its artist again by name alone, and must not undo that choice.
        if r.external_artist_id.is_none() {
            r.external_artist_id = prev_artist_id;
        }
        // And what the catalog said of its words: a search row mints the song again before
        // the catalog is asked.
        if r.explicit_content.is_none() {
            r.explicit_content = prev_explicit;
        }
        // And the album, which a song's id leaves out: radio registers a song Last.fm named
        // without one, and it must not undo the album a search or a listing filed it under
        // (otherwise later answers lose the album until a search registers the song again).
        if r.kind == RoutingKind::Song
            && r.album.as_deref().is_none_or(|album| album.trim().is_empty())
            && prev_album
                .as_deref()
                .is_some_and(|album| !album.trim().is_empty())
        {
            r.album = prev_album;
        }
        if r.album_stream_ref
            .as_deref()
            .is_none_or(|album_ref| album_ref.trim().is_empty())
        {
            r.album_stream_ref = prev_album_stream_ref;
        }
        if r.album_external_id.is_none() {
            r.album_external_id = prev_album_external_id;
        }
        if r.discovery_source
            .as_deref()
            .is_none_or(|source| source.trim().is_empty())
        {
            r.discovery_source = prev_discovery_source;
        }
        // And the videos found to be another song: a fresh mint must not take one again.
        if !prev_refused.is_empty() {
            r.keep_refused_videos(&prev_refused);
        }
        // And the catalog's length for this track (a stronger source replaces a weaker one), the
        // mark that no copy could be proven, and the latest served-value stamp.
        r.take_learned(&prev_learned);
        // A pinned discovery row's media reference is not a YouTube video, so its stream facts
        // and wait state ride on the matching stream_ref instead.
        if r.has_stream_ref() && r.stream_ref.as_deref().map(str::trim) == prev_stream_ref.as_deref() {
            r.merge_stream_facts(&prev_stream);
            if r.pending.is_none() {
                r.pending = prev_pending.clone();
            }
            if r.video_pick == 0 {
                r.video_pick = prev_pick;
            }
            r.song_row_video |= prev_song_row;
        }
        // And the video a play or a lookup pinned, with what is known of its stream (its length
        // too) and the video the recheck found better: a search mints the song again with no
        // video, and what a client was told has to stay what the video that plays is. Facts
        // and the waiting video come along only with a pin that landed.
        if let Some(prev_video) = prev_video {
            match r.you_tube_id.as_deref().filter(|v| !v.is_empty()) {
                None => {
                    if r.pin_video(&prev_video) {
                        r.video_pick = prev_pick;
                        r.merge_stream_facts(&prev_stream);
                        r.pending = prev_pending;
                        r.song_row_video = prev_song_row;
                    }
                }
                Some(video) if video == prev_video => {
                    if r.video_pick != SoulseekRouting::VIDEO_IMPORTED
                        || prev_pick == SoulseekRouting::VIDEO_CHOSEN
                    {
                        r.video_pick = prev_pick;
                    }
                    r.fill_stream_facts(&prev_stream);
                    if r.pending.is_none() {
                        r.pending = prev_pending;
                    }
                    r.song_row_video |= prev_song_row;
                }
                Some(_) if keeps_pin => {
                    if r.pin_video(&prev_video) {
                        r.video_pick = prev_pick;
                        r.merge_stream_facts(&prev_stream);
                        r.pending = prev_pending;
                        r.song_row_video = prev_song_row;
                    }
                }
                Some(_) => {}
            }
        }
        // And the plays running on the song, each on the video it started on: a re-registration
        // must never move one to another video.
        if !prev_plays.is_empty() {
            let own = std::mem::take(&mut r.plays);
            let mut plays = prev_plays;
            for play in own {
                plays.retain(|known| {
                    !(known.key == play.key && known.token == play.token && known.address == play.address)
                });
                plays.push(play);
            }
            choices::trim_plays(&mut plays, |binding| {
                live.contains(&choices::live_key_of(id, binding))
            });
            r.plays = plays;
        }
        // And the ids a proof by sound tied to the video the song kept.
        if r.proven.is_none()
            && let Some(proven) =
                prev_proven.filter(|proven| r.you_tube_id.as_deref() == Some(proven.video.as_str()))
        {
            r.proven = Some(proven);
        }
    }

    /// What a kept routing takes from a newcomer under the same id: the stronger shown length,
    /// blank catalog facts (and Deezer's album id over Apple's), the library-file mark, refusals, album contexts and heard records,
    /// and the newcomer's video (with its stream facts and pick) only when the kept routing has
    /// none and does not refuse it. The kept routing's own video and stream facts stay; for the
    /// same video, facts it lacks are filled. Holds one routing's lock at a time.
    /// With `guarded` (a person's choice, or an earlier one, holds the kept routing's video) no
    /// video is pinned onto it.
    fn merge_into_kept(kept: &SharedRouting, newcomer: &SharedRouting, guarded: bool) {
        let n = newcomer.snapshot();
        let mut k = kept.lock();
        let (seconds, source) = SongLength::shown(&n);
        if source > k.shown_duration_source {
            k.shown_duration = seconds;
            k.shown_duration_source = source;
        }
        if k.album.as_deref().is_none_or(|album| album.trim().is_empty())
            && n.album.as_deref().is_some_and(|album| !album.trim().is_empty())
        {
            k.album = n.album.clone();
        }
        if k.album_stream_ref
            .as_deref()
            .is_none_or(|album_ref| album_ref.trim().is_empty())
        {
            k.album_stream_ref = n.album_stream_ref.clone();
        }
        if k.album_external_id.is_none() {
            k.album_external_id = n.album_external_id.clone();
        }
        if k.discovery_source
            .as_deref()
            .is_none_or(|source| source.trim().is_empty())
        {
            k.discovery_source = n.discovery_source.clone();
        }
        if k.has_stream_ref()
            && k.stream_ref.as_deref().map(str::trim) == n.stream_ref.as_deref().map(str::trim)
        {
            k.fill_stream_facts(&n.stream_facts());
            if k.video_pick == 0 {
                k.video_pick = n.video_pick;
            }
        }
        if k.isrc.is_none() {
            k.isrc = n.isrc.clone();
        }
        if k.artists.is_empty() {
            k.artists = n.artists.clone();
        }
        if k.artwork_url.is_none() {
            k.artwork_url = n.artwork_url.clone();
        }
        if k.artist_ref.is_none() {
            k.artist_ref = n.artist_ref.clone();
        }
        if k.external_artist_id.is_none() {
            k.external_artist_id = n.external_artist_id.clone();
        }
        if k.explicit_content.is_none() {
            k.explicit_content = n.explicit_content;
        }
        if k.track.is_none() {
            k.track = n.track;
        }
        if k.disc_number.is_none() {
            k.disc_number = n.disc_number;
        }
        if k.total_tracks.is_none() {
            k.total_tracks = n.total_tracks;
        }
        // An album filed with Apple's id while Deezer was quiet takes Deezer's id once a newcomer
        // carries it; Deezer's id is never given up for Apple's.
        let apples = |id: &Option<String>| id.as_deref().is_some_and(|id| apple_id(id).is_some());
        let deezers = |id: &Option<String>| id.as_deref().is_some_and(|id| apple_id(id).is_none());
        if k.kind != RoutingKind::Song
            && (k.external_album_id.is_none()
                || (apples(&k.external_album_id) && deezers(&n.external_album_id)))
        {
            k.external_album_id = n.external_album_id.clone();
        }
        k.replaces_library_file |= n.replaces_library_file;
        for video in &n.refused_videos {
            k.refuse_video(video);
        }
        if !n.contexts.is_empty() || !n.heard.is_empty() {
            k.merge_heard(&n.contexts, &n.heard);
        }
        let served = k.served_snapshot();
        k.take_learned(&n);
        if let Some(video) = n.you_tube_id.as_deref().filter(|v| !v.is_empty()) {
            match k.you_tube_id.as_deref().filter(|v| !v.is_empty()) {
                None if !guarded && !k.refuses_video(video) => {
                    if k.pin_video(video) {
                        k.video_pick = n.video_pick;
                        k.merge_stream_facts(&n.stream_facts());
                        k.song_row_video = n.song_row_video;
                    }
                }
                Some(own) if own == video => {
                    k.fill_stream_facts(&n.stream_facts());
                }
                _ => {}
            }
        }
        if k.proven.is_none()
            && let Some(proven) = n
                .proven
                .clone()
                .filter(|proven| k.you_tube_id.as_deref() == Some(proven.video.as_str()))
        {
            k.proven = Some(proven);
        }
        if k.served_snapshot() != served {
            k.stamp_facts_changed(Utc::now());
        }
    }

    pub fn lookup(&self, short_id: &str) -> Option<SharedRouting> {
        if let Some(routing) = self.get(short_id) {
            return Some(routing);
        }
        // Never call a source with the registry locked. Registering and restoring read only
        // the registry's own maps, so recovery cannot recurse, and unknown Navidrome ids still
        // pass through unchanged.
        let sources = self.sources.lock().clone();
        for source in sources {
            if let Some(routing) = source(short_id) {
                return Some(self.restore_as(short_id, routing));
            }
        }
        let recover = self.recovery.lock().clone()?;
        let routing = recover(short_id)?;
        if Self::make_short_id(&routing) != short_id {
            return None;
        }
        Some(self.register_handle(routing).1)
    }

    /// [`Self::lookup`] as a copy, for reads over whole lists: the same answer and the same marks (a
    /// registered id is marked used, a recovery source's id is restored), except that a song only the
    /// recovery hook knows (an imported list's row nobody has played) is settled as
    /// [`Self::register_handle`] settles a newcomer and not registered, so reading a long list never
    /// pushes played ids out.
    pub fn lookup_quiet(&self, short_id: &str) -> Option<SoulseekRouting> {
        if let Some(routing) = self.get(short_id) {
            return Some(routing.snapshot());
        }
        let sources = self.sources.lock().clone();
        for source in sources {
            if let Some(routing) = source(short_id) {
                return Some(self.restore_as(short_id, routing).snapshot());
            }
        }
        let recover = self.recovery.lock().clone()?;
        let mut routing = recover(short_id)?;
        if Self::make_short_id(&routing) != short_id {
            return None;
        }
        self.settle_newcomer(&mut routing);
        Some(routing)
    }

    /// Whether [`Self::lookup`] would find a song under `id`, asked through [`Self::lookup_quiet`],
    /// so an imported list's unplayed row is not registered by asking.
    pub fn knows(&self, id: &str) -> bool {
        self.lookup_quiet(id).is_some()
    }

    /// What [`Self::register_handle`] does to a routing arriving under an id the registry does not
    /// hold, on a copy: a video it arrives with counts as named, the song's refusals apply, and an
    /// imported pin a person undid yields to Octo's pick.
    fn settle_newcomer(&self, r: &mut SoulseekRouting) {
        if r.has_you_tube() && r.video_pick == 0 {
            r.video_pick = SoulseekRouting::VIDEO_NAMED;
        }
        self.apply_refusals(r);
        if r.video_pick == SoulseekRouting::VIDEO_IMPORTED && self.imported_pin_undone(r) {
            r.video_pick = SoulseekRouting::VIDEO_CHOSEN;
        }
    }

    /// The routing under `id` in either map, marked used: a kept id's stamp moves as an LRU
    /// entry's does, and its line is written again with the new stamp.
    fn get(&self, id: &str) -> Option<SharedRouting> {
        let mut guard = self.lru.lock();
        let lru = &mut *guard;
        let stamp = lru.next;
        if let Some(kept) = lru.kept.get_mut(id) {
            kept.stamp = stamp;
            let routing = kept.routing.clone();
            lru.next += 1;
            lru.kept_changed.insert(id.to_string());
            drop(guard);
            self.dirty.store(true, Ordering::SeqCst);
            return Some(routing);
        }
        let routing = lru.by_id.get(id).map(|(r, _)| r.clone())?;
        lru.touch(id);
        Some(routing)
    }

    /// The routing under `id` in either map, not marked used and with no recovery source asked:
    /// for background reads (seed refreshes, start sweeps, scans), which must not make thousands
    /// of ids recent.
    pub fn peek(&self, id: &str) -> Option<SharedRouting> {
        self.lru.lock().find(id)
    }

    /// Whether a playlist keeps `id`.
    pub fn is_kept(&self, id: &str) -> bool {
        self.lru.lock().kept.contains_key(id)
    }

    pub fn set_recovery(&self, recover: RoutingRecovery) {
        *self.recovery.lock() = Some(recover);
    }

    /// Sources a lookup miss asks, in order, before the hook of [`Self::set_recovery`]. What one
    /// answers is filed under the id asked for with [`Self::restore_as`]: no hash check, since a
    /// seed whose video was pinned after its id was minted no longer hashes to it.
    pub fn set_recovery_sources(&self, sources: Vec<RoutingRecovery>) {
        *self.sources.lock() = sources;
    }

    /// Files `routing` under `id` exactly as given: no hash check and no re-keying. Every video
    /// the song refuses (the registry's and the routing's own) is applied with the routing's own
    /// `refuse_video`, so a refused pin goes. Kept or LRU is decided under the lock, at the newest
    /// end; when the registry already holds `id`, that routing takes what `routing` knows and is
    /// the one handed back.
    pub fn restore_as(&self, id: &str, routing: SoulseekRouting) -> SharedRouting {
        let mut routing = routing;
        let refused: Vec<String> = self
            .refusals_for(&routing)
            .into_iter()
            .chain(routing.refused_videos.clone())
            .collect();
        for video in &refused {
            routing.refuse_video(video);
        }
        // A seed is a copy from any time: the plays it names are long over, a chosen mark no
        // record backs is Octo's pick, and the chooser heard nothing older than their choice.
        self.settle_restored(&mut routing);
        let newcomer = SharedRouting::new(routing);
        let existing = self.peek(id);
        if let Some(existing) = &existing {
            let guarded = self.pin_guarded(&existing.snapshot());
            Self::merge_into_kept(existing, &newcomer, guarded);
        }
        let (_, stored) = self.store(id.to_string(), newcomer, existing);
        self.dirty.store(true, Ordering::SeqCst);
        // A seed that left the song on a video its takes mark is looked at again.
        self.recheck_if_marked(id);
        stored
    }

    /// Makes `key` hold exactly the ids of `ids` as of `revision`. An id any key holds is kept:
    /// never trimmed, written with the keys that hold it. An id no key holds any more goes back
    /// to the LRU with its own recency stamp, and the LRU is trimmed. A call older than the key's
    /// last revision is ignored; the last revision is remembered after the key empties. An id the
    /// registry has lost is restored from its seed ([`Self::restore_as`]); one held without a
    /// video whose seed names one is pinned to it unless the song refuses it. Called outside
    /// every store mutex and routing lock.
    pub fn set_kept(&self, key: &str, revision: u64, ids: Vec<(String, SoulseekRouting)>) {
        if self
            .lru
            .lock()
            .revisions
            .get(key)
            .is_some_and(|&last| revision < last)
        {
            return;
        }
        let mut restored: HashMap<String, SharedRouting> = HashMap::new();
        for (id, seed) in &ids {
            if id.is_empty() {
                continue;
            }
            match self.peek(id) {
                None => {
                    restored.insert(id.clone(), self.restore_as(id, seed.clone()));
                }
                Some(routing) => {
                    let unpinned = !routing.lock().has_you_tube();
                    let seed_video = seed.you_tube_id.as_deref().filter(|v| !v.is_empty());
                    if unpinned
                        && let Some(video) = seed_video
                        && self.pin_video(id, video, false)
                        && seed.video_pick > 0
                    {
                        self.remember_pick(id, video, seed.video_pick);
                    }
                    // The seed's length of its video fills a blank, for that same video only.
                    if let Some(video) = seed_video {
                        self.fill_seconds(id, video, &seed.stream_facts());
                    }
                }
            }
        }
        let wanted: HashSet<String> = ids
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| !id.is_empty())
            .collect();
        {
            let mut guard = self.lru.lock();
            let lru = &mut *guard;
            if lru.revisions.get(key).is_some_and(|&last| revision < last) {
                return;
            }
            lru.revisions.insert(key.to_string(), revision);
            lru.unconfirmed.remove(key);
            let before = lru.holders.remove(key).unwrap_or_default();
            for id in wanted.difference(&before) {
                if !lru.hold(id, key)
                    && let Some(routing) = restored.get(id)
                {
                    // Trimmed again since it was restored: filed straight into the kept map.
                    let stamp = lru.stamp();
                    lru.kept.insert(
                        id.clone(),
                        Kept {
                            routing: routing.clone(),
                            keys: BTreeSet::from([key.to_string()]),
                            stamp,
                        },
                    );
                    lru.kept_changed.insert(id.clone());
                }
            }
            let mut released = false;
            for id in before.difference(&wanted) {
                released |= lru.let_go(id, key);
            }
            if !wanted.is_empty() {
                lru.holders.insert(key.to_string(), wanted);
            }
            if released {
                lru.trim();
            }
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Ends the start: every key read from the file that no `set_kept` named since lets its ids
    /// go (back to the LRU with their stamps), so keys a crash left behind keep nothing.
    pub fn finish_start(&self) {
        let mut guard = self.lru.lock();
        let lru = &mut *guard;
        let keys: Vec<String> = lru.unconfirmed.drain().collect();
        if keys.is_empty() {
            return;
        }
        for key in keys {
            for id in lru.holders.remove(&key).unwrap_or_default() {
                lru.let_go(&id, &key);
            }
        }
        lru.trim();
        drop(guard);
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Records that the routing under `id` changed in place, so the next flush writes it.
    /// Never called while holding a routing's lock.
    pub fn mark_changed(&self, id: &str) {
        {
            let mut lru = self.lru.lock();
            if lru.kept.contains_key(id) {
                lru.kept_changed.insert(id.to_string());
            }
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// [`Self::mark_changed`] for a routing known by its handle.
    pub fn mark_changed_routing(&self, routing: &SharedRouting) {
        {
            let mut guard = self.lru.lock();
            let lru = &mut *guard;
            let found = lru
                .kept
                .iter()
                .find(|(_, kept)| kept.routing.ptr_eq(routing))
                .map(|(id, _)| id.clone());
            if let Some(id) = found {
                lru.kept_changed.insert(id);
            }
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// [`Self::mark_changed`] for several ids at once.
    fn mark_changed_ids(&self, ids: &[String]) {
        {
            let mut guard = self.lru.lock();
            let lru = &mut *guard;
            for id in ids {
                if lru.kept.contains_key(id) {
                    lru.kept_changed.insert(id.clone());
                }
            }
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    #[cfg(test)]
    fn pause_before_insert(&self) {
        let hook = self.before_insert.lock().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Runs `hook` in every registration and restore right before it files its routing.
    #[cfg(test)]
    pub(crate) fn pause_inserts_with(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.before_insert.lock() = Some(hook);
    }

    /// The routing a song id stands for: the one registered under `id`, else the one registered
    /// under the id its decoded routing (`yt|...`) hashes to. A decoded routing found under
    /// neither is registered only with `register` (a stream or a heart); otherwise it is handed
    /// back unsaved, with the song's refused videos, so ids a client sends never fill the
    /// registry.
    pub fn resolve_song(&self, id: &str, register: bool) -> Option<SharedRouting> {
        self.resolve(id, register).map(|found| found.routing)
    }

    fn resolve(&self, id: &str, register: bool) -> Option<Resolved> {
        if id.trim().is_empty() {
            return None;
        }
        if let Some(routing) = self.lookup(id) {
            return Some(Resolved {
                id: id.to_string(),
                routing,
                registered: true,
            });
        }
        let mut decoded = SoulseekMetadataService::try_decode_external_id(Some(id))?;
        let short = Self::make_short_id(&decoded);
        if let Some(routing) = self.lookup(&short) {
            return Some(Resolved {
                id: short,
                routing,
                registered: true,
            });
        }
        if register {
            let (id, routing) = self.register_handle(decoded);
            return Some(Resolved {
                id,
                routing,
                registered: true,
            });
        }
        self.apply_refusals(&mut decoded);
        Some(Resolved {
            id: short,
            routing: SharedRouting::new(decoded),
            registered: false,
        })
    }

    /// Keeps `record` as what `user` heard of the song `id` names, resolved now (registering a
    /// decoded id), so a write that outlived the routing it started from lands on the one
    /// registered. With `played`, the user's context it names is marked played. One record per
    /// user: a later one replaces, an earlier one never does. Every [`Self::on_heard`] listener is
    /// told of a stored record. True when anything changed.
    pub fn remember_heard(
        &self,
        id: &str,
        user: &str,
        record: HeardRecord,
        played: Option<PlayedMark>,
    ) -> bool {
        if record.server_made {
            return false;
        }
        let Some(found) = self.resolve(id, true) else {
            return false;
        };
        let (stored, marked) = {
            let mut r = found.routing.lock();
            if r.kind != RoutingKind::Song {
                return false;
            }
            let stored = r.remember_heard(user, record.clone());
            let marked = played.is_some_and(|mark| r.mark_played(user, &mark, record.heard_at));
            (stored, marked)
        };
        if !stored && !marked {
            return false;
        }
        self.mark_changed(&found.id);
        if stored {
            let listeners = self.heard_listeners.lock().clone();
            for listener in listeners {
                listener(&found.id, user.trim(), &record);
            }
        }
        true
    }

    /// What `user` heard of the song `id` names, when it is kept.
    pub fn heard_by(&self, id: &str, user: &str) -> Option<HeardRecord> {
        let found = self.resolve(id, false)?;
        let r = found.routing.lock();
        r.heard_by(user).cloned()
    }

    /// Writes `proven` on the song `id` names while the video a play's start would take for it
    /// is `proven.video`: what a proof by sound tied to that very video. True when written.
    pub fn set_proven(&self, id: &str, proven: ProvenIds) -> bool {
        if proven.video.is_empty() {
            return false;
        }
        let Some(found) = self.resolve(id, false) else {
            return false;
        };
        let snapshot = found.routing.snapshot();
        if snapshot.kind != RoutingKind::Song
            || song_video(self, &snapshot).as_deref() != Some(proven.video.as_str())
            || snapshot.proven.as_ref() == Some(&proven)
        {
            return false;
        }
        {
            let mut r = found.routing.lock();
            // The song moved on to another video meanwhile: the proof is not its.
            if r.you_tube_id != snapshot.you_tube_id
                || r.pending.as_ref().map(|pending| pending.video.as_str())
                    != snapshot.pending.as_ref().map(|pending| pending.video.as_str())
            {
                return false;
            }
            r.proven = Some(proven);
        }
        self.mark_changed(&found.id);
        true
    }

    /// The ids a proof by sound tied to the video the song `id` names plays now, as a play's start
    /// would take it; None once it plays another video.
    pub fn proven_now(&self, id: &str) -> Option<ProvenIds> {
        let found = self.resolve(id, false)?;
        let routing = found.routing.snapshot();
        let proven = routing.proven.clone()?;
        (song_video(self, &routing).as_deref() == Some(proven.video.as_str())).then_some(proven)
    }

    /// The proven ids a listen of `user` carries: only while what they really heard of the song,
    /// the video the song plays now and the proven video are one.
    pub fn proven_for_listen(&self, id: &str, user: &str) -> Option<ProvenIds> {
        let proven = self.proven_now(id)?;
        let heard = self.heard_by(id, user)?;
        (heard.source.video_id() == Some(proven.video.as_str())).then_some(proven)
    }

    /// The proven ids a listen of `video`'s stream of the song `id` names carries: only while
    /// that video is the proven one.
    pub fn proven_for_stream(&self, id: &str, video: &str) -> Option<ProvenIds> {
        let found = self.resolve(id, false)?;
        let proven = found.routing.snapshot().proven?;
        (proven.video == video).then_some(proven)
    }

    /// Adds or moves a person's album context on the registered song `id`: one per person and
    /// catalog album, at most [`SoulseekRouting::MAX_CONTEXTS`]. True when anything changed.
    pub fn remember_context(&self, id: &str, context: AlbumContext) -> bool {
        let Some(found) = self.resolve(id, false).filter(|found| found.registered) else {
            return false;
        };
        let changed = {
            let mut r = found.routing.lock();
            r.kind == RoutingKind::Song && r.remember_context(context)
        };
        if changed {
            self.mark_changed(&found.id);
        }
        changed
    }

    /// The albums people listed or played the song `id` names from, the least recently listed
    /// first.
    pub fn contexts(&self, id: &str) -> Vec<AlbumContext> {
        self.resolve(id, false)
            .map(|found| found.routing.lock().contexts.clone())
            .unwrap_or_default()
    }

    /// Adds a listener told after [`Self::remember_heard`] stores a record, outside the
    /// registry's locks, with the registered routing's short id, the user and the record.
    pub fn on_heard(&self, listener: HeardListener) {
        self.heard_listeners.lock().push(listener);
    }

    /// How many ids the registry holds, kept ones included.
    pub fn count(&self) -> usize {
        let lru = self.lru.lock();
        lru.by_id.len() + lru.kept.len()
    }

    /// The songs a song row filed under the album `album` by `artist`, newest first, one per
    /// recording. A row names its album after the song's album, or after its own title when it
    /// has none (SubsonicResponseBuilder.ConvertSongFields), so this matches on the same rule,
    /// plus the title alone, for a song whose album was filled in after its row named one.
    /// For getAlbum when the catalog cannot list the album (#59). `limit` was 50 by default.
    pub fn songs_filed_under(
        &self,
        artist: Option<&str>,
        album: Option<&str>,
        limit: usize,
    ) -> Vec<(String, SharedRouting)> {
        let (Some(artist), Some(album)) = (artist.filter(|a| !a.is_empty()), album.filter(|a| !a.is_empty()))
        else {
            return Vec::new();
        };
        let order: Vec<(String, SharedRouting)> = self.lru.lock().recent_first();

        let mut found = Vec::new();
        let mut recordings = HashSet::new();
        for (id, shared) in order {
            let recording = {
                let routing = shared.lock();
                if routing.kind != RoutingKind::Song {
                    continue;
                }
                if routing.artist.as_deref() != Some(artist) {
                    continue;
                }
                let filed_under = if routing.album.as_deref().is_none_or(|a| a.trim().is_empty()) {
                    routing.title.as_deref()
                } else {
                    routing.album.as_deref()
                };
                if filed_under != Some(album) && routing.title.as_deref() != Some(album) {
                    continue;
                }
                SongIdentity::key(routing.title.as_deref().unwrap_or(""))
            };
            let recording = if recording.is_empty() {
                id.clone()
            } else {
                recording
            };
            if !recordings.insert(recording) {
                continue;
            }
            found.push((id, shared));
            if found.len() >= limit {
                break;
            }
        }
        found
    }

    /// Store a length for a song under `short_id`, by the rules in [`SongLength`]. Looked up by
    /// id at write time rather than handed a routing, because a background lookup can outlive
    /// the routing it started from: a search that ran meanwhile replaced it, and a write to the
    /// old object would be lost.
    pub fn remember_length(&self, short_id: &str, seconds: Option<i32>, source: LengthSource) -> bool {
        if short_id.is_empty() {
            return false;
        }
        let Some(routing) = self.peek(short_id) else {
            return false;
        };
        {
            let mut r = routing.lock();
            if r.kind != RoutingKind::Song {
                return false;
            }
            if !SongLength::remember(&mut r, seconds, source) {
                return false;
            }
        }
        self.mark_changed(short_id);
        true
    }

    /// Pins `video` for playback on the song under `short_id`, written down at the next flush.
    /// `replace` false keeps a different video that is already pinned; a pinned video the song's
    /// takes mark is kept whatever `replace` says (only [`Self::replace_marked`] replaces it).
    /// Pinning another video forgets the old one's stream facts. True when the song now plays
    /// `video`. False for a video the song refuses. A marked video that lands is queued for the
    /// recheck.
    pub fn pin_video(&self, short_id: &str, video: &str, replace: bool) -> bool {
        if short_id.is_empty() || video.is_empty() {
            return false;
        }
        let Some(routing) = self.peek(short_id) else {
            return false;
        };
        // A song whose video a person chose keeps it: only a play's start changes it.
        let snapshot = routing.snapshot();
        if self.pin_guarded(&snapshot) {
            return false;
        }
        // The song's takes, read from the copy with no routing locked.
        let takes = self.takes_for(&snapshot);
        let changed = {
            let mut r = routing.lock();
            if r.refuses_video(video) {
                return false;
            }
            let other = r.you_tube_id.as_deref().filter(|v| !v.is_empty() && *v != video);
            if other.is_some_and(|pinned| !replace || takes.marks(pinned)) {
                return false;
            }
            let served = r.served_snapshot();
            let changed = r.pin_video(video);
            if r.served_snapshot() != served {
                r.stamp_facts_changed(Utc::now());
            }
            changed
        };
        if changed {
            self.mark_changed(short_id);
            self.tell_pinned(short_id);
            // A landing that left the song on a video its takes mark (the song's fallback): the
            // recheck looks for its row, judged from the routing as it is now, with no lock held.
            self.recheck_if_marked(short_id);
        }
        true
    }

    /// Records that the pinned `video` on the song under `short_id` was chosen by ranking
    /// `pick`, but only while the song still plays `video`. True when the record changed.
    pub fn remember_pick(&self, short_id: &str, video: &str, pick: u8) -> bool {
        if short_id.is_empty() || video.is_empty() {
            return false;
        }
        let Some(routing) = self.peek(short_id) else {
            return false;
        };
        // The chosen/imported marks are written only by a play's start or playlist import; a
        // guarded song's mark stays.
        if pick == SoulseekRouting::VIDEO_CHOSEN
            || pick == SoulseekRouting::VIDEO_IMPORTED
            || self.pin_guarded(&routing.snapshot())
        {
            return false;
        }
        let changed = {
            let mut r = routing.lock();
            if r.you_tube_id.as_deref() != Some(video) || r.video_pick == pick {
                false
            } else {
                r.video_pick = pick;
                true
            }
        };
        if changed {
            self.mark_changed(short_id);
        }
        changed
    }

    /// The ids of the songs whose pin the recheck looks at, most recently used first: song
    /// routings with a video, an artist and a title whose `video_pick` is below
    /// [`SoulseekRouting::VIDEO_PICK`] (a video the song was named by is never listed for that),
    /// and those pinned to a video their takes mark that no choice guards, whatever picked it.
    pub fn stale_pins(&self) -> Vec<String> {
        // Every marked video, read before any routing or map is locked.
        let marked = self.other_takes.marked_videos();
        let entries: Vec<(String, SharedRouting)> = self.lru.lock().recent_first();
        entries
            .into_iter()
            .filter(|(_, routing)| {
                let (stale, maybe_marked) = {
                    let r = routing.lock();
                    let pinned = r.kind == RoutingKind::Song && r.has_you_tube() && r.has_artist_title();
                    (
                        pinned && r.video_pick < SoulseekRouting::VIDEO_PICK,
                        pinned
                            && r.you_tube_id
                                .as_deref()
                                .is_some_and(|video| marked.contains(video)),
                    )
                };
                stale || (maybe_marked && self.marked_pin(&routing.snapshot()))
            })
            .map(|(id, _)| id)
            .collect()
    }

    /// Up to `limit` videos pinned to songs, the most recently used song first, leaving out
    /// `except`.
    pub fn pinned_videos(&self, limit: usize, except: &std::collections::HashSet<String>) -> Vec<String> {
        let routings: Vec<SharedRouting> = self
            .lru
            .lock()
            .recent_first()
            .into_iter()
            .map(|(_, routing)| routing)
            .collect();
        let mut videos: Vec<String> = Vec::new();
        for routing in routings {
            if videos.len() >= limit {
                break;
            }
            let r = routing.lock();
            if r.kind != RoutingKind::Song {
                continue;
            }
            if let Some(video) = r.you_tube_id.as_deref().filter(|v| !v.is_empty())
                && !except.contains(video)
                && !videos.iter().any(|known| known == video)
            {
                videos.push(video.to_string());
            }
        }
        videos
    }

    /// Marks the video the song under `short_id` plays as picked by the current ranking, but
    /// only while it still plays `video`. True when the record changed.
    pub fn stamp_pick(&self, short_id: &str, video: &str) -> bool {
        self.remember_pick(short_id, video, SoulseekRouting::VIDEO_PICK)
    }

    /// Sets `better` (its own length `seconds`, as its listing named it) as the video the song
    /// under `short_id` switches to at a play's first byte, but only while the song still plays
    /// `current` and refuses `better` neither by the routing nor by the song. Written by the
    /// recheck alone. True when it was set.
    pub fn set_pending_video(
        &self,
        short_id: &str,
        current: &str,
        better: &str,
        seconds: Option<i32>,
    ) -> bool {
        if short_id.is_empty() || current.is_empty() || better.is_empty() || current == better {
            return false;
        }
        let Some(routing) = self.peek(short_id) else {
            return false;
        };
        let snapshot = routing.snapshot();
        if self.pin_guarded(&snapshot) || self.refusals_for(&snapshot).iter().any(|v| v == better) {
            return false;
        }
        // A marked pin is replaced only through `replace_marked`, and a marked video never waits.
        let takes = self.takes_for(&snapshot);
        if takes.marks(current) || takes.marks(better) {
            return false;
        }
        {
            let mut r = routing.lock();
            if r.you_tube_id.as_deref() != Some(current) || r.refuses_video(better) {
                return false;
            }
            let served = r.served_snapshot();
            r.pending = Some(octo_core::soulseek::soulseek_metadata_service::PendingVideo {
                video: better.to_string(),
                seconds: seconds.filter(|s| *s > 0),
            });
            if r.served_snapshot() != served {
                r.stamp_facts_changed(Utc::now());
            }
        }
        true
    }

    /// The recheck agrees with the song under `short_id`'s pin `current`: a video waiting to
    /// replace it goes. True when one went.
    pub fn clear_pending(&self, short_id: &str, current: &str) -> bool {
        let Some(routing) = self.peek(short_id) else {
            return false;
        };
        let mut r = routing.lock();
        if r.you_tube_id.as_deref() != Some(current) || r.pending.is_none() {
            return false;
        }
        let served = r.served_snapshot();
        r.pending = None;
        if r.served_snapshot() != served {
            r.stamp_facts_changed(Utc::now());
        }
        true
    }

    /// Switches `routing` to the video waiting in its `pending`, taking the old video's
    /// stream facts and a length learned from it with it, and marks the current ranking as its
    /// picker. Returns the video it left when no other routing pins that video any more, so its
    /// copy can go. None when nothing was waiting (or the waiting video is refused or already
    /// playing), or when another routing still pins the old video.
    pub fn apply_pending_video(&self, routing: &SharedRouting) -> Option<String> {
        // A ranking's video never replaces one a person chose: it is dropped.
        let snapshot = routing.snapshot();
        if self.pin_guarded(&snapshot) {
            routing.lock().pending = None;
            return None;
        }
        // Nor a pin the song's takes mark, and a marked video never takes a pin's place: dropped
        // too. The take store is read from the copy, with no routing locked.
        if let Some(pending) = &snapshot.pending {
            let takes = self.takes_for(&snapshot);
            if takes.marks(&pending.video)
                || snapshot
                    .you_tube_id
                    .as_deref()
                    .is_some_and(|pin| takes.marks(pin))
            {
                let mut r = routing.lock();
                if r.pending.as_ref().is_some_and(|now| now.video == pending.video) {
                    r.pending = None;
                }
                return None;
            }
        }
        let old = {
            let mut r = routing.lock();
            let served = r.served_snapshot();
            let pending = r.pending.take()?;
            let better = pending.video;
            let old = r.you_tube_id.clone();
            if r.refuses_video(&better) || old.as_deref() == Some(better.as_str()) {
                return None;
            }
            if let Some(old) = &old {
                r.unpin_video(old);
            }
            // The waiting video's own length, as the recheck's listing named it, is its length
            // until a stream says it exactly.
            if r.pin_video(&better) {
                r.merge_stream_facts(&StreamFacts::default().with_listed_seconds(pending.seconds));
            }
            r.video_pick = SoulseekRouting::VIDEO_PICK;
            if r.served_snapshot() != served {
                r.stamp_facts_changed(Utc::now());
            }
            old
        };
        self.mark_changed_routing(routing);
        // A video marked while it waited is looked at again, judged from the routing as it is
        // now, with no lock held.
        if let Some(id) = self.registered_id_of(routing) {
            self.recheck_if_marked(&id);
        }
        let old = old?;
        let all: Vec<SharedRouting> = self
            .lru
            .lock()
            .all()
            .into_iter()
            .map(|(_, routing)| routing)
            .collect();
        let pinned_elsewhere = all
            .into_iter()
            .filter(|other| !other.ptr_eq(routing))
            .any(|other| other.lock().you_tube_id.as_deref() == Some(old.as_str()));
        (!pinned_elsewhere).then_some(old)
    }

    /// The key a song's refused videos are filed under: its artist and title with case, accents
    /// and punctuation set aside. None when either is empty, so a song with no name records
    /// nothing.
    pub fn song_key(artist: &str, title: &str) -> Option<String> {
        let artist = SongIdentity::loose_key(artist);
        let title = SongIdentity::loose_key(title);
        if artist.is_empty() || title.is_empty() {
            return None;
        }
        Some(format!("{artist}\n{title}"))
    }

    fn key_of(routing: &SoulseekRouting) -> Option<String> {
        Self::song_key(
            routing.artist.as_deref().unwrap_or(""),
            routing.title.as_deref().unwrap_or(""),
        )
    }

    /// The videos refused for the song `routing` names, oldest first.
    pub fn refusals_for(&self, routing: &SoulseekRouting) -> Vec<String> {
        if routing.kind != RoutingKind::Song {
            return Vec::new();
        }
        Self::key_of(routing)
            .and_then(|key| self.refused.lock().get(&key).cloned())
            .unwrap_or_default()
    }

    /// Adds the videos refused for the song `routing` names to its own refused videos.
    pub fn apply_refusals(&self, routing: &mut SoulseekRouting) {
        let refused = self.refusals_for(routing);
        if !refused.is_empty() {
            routing.keep_refused_videos(&refused);
        }
    }

    /// Records `video` as another recording than `artist - title`, for every routing of the song
    /// now and later. True when it was not recorded yet.
    pub fn refuse_song_video(&self, artist: &str, title: &str, video: &str) -> bool {
        let Some(key) = Self::song_key(artist, title) else {
            return false;
        };
        if video.is_empty() {
            return false;
        }
        let mut refused = self.refused.lock();
        let videos = refused.entry(key).or_default();
        if videos.iter().any(|v| v == video) {
            return false;
        }
        videos.push(video.to_string());
        if videos.len() > Self::MAX_REFUSED_PER_SONG {
            videos.remove(0);
        }
        if refused.len() > Self::MAX_REFUSED_SONGS {
            refused.shift_remove_index(0);
        }
        drop(refused);
        self.refused_dirty.store(true, Ordering::SeqCst);
        self.other_takes.clear_proven_video(video);
        self.forget_refused_choice(artist, title, video);
        // Every routing of the song that plays, or waits to play, the refused video serves
        // something else now. Collected with no store locked, stamped after.
        let keys: Vec<(String, Option<super::stream_choices::StreamChoice>)> =
            StreamChoices::keys_for_names(artist, title)
                .into_iter()
                .map(|key| (key, None))
                .collect();
        let touched: Vec<String> = self
            .ids_for_keys(&keys)
            .into_values()
            .flatten()
            .filter(|id| {
                self.peek(id).is_some_and(|routing| {
                    let r = routing.lock();
                    r.you_tube_id.as_deref() == Some(video)
                        || r.pending.as_ref().is_some_and(|pending| pending.video == video)
                })
            })
            .collect();
        self.stamp_ids(&touched);
        true
    }

    /// Refuses `video` for the song `short_id` names (a registered id or a decoded one):
    /// unpinned with what was learned from it, and never pinned for it again, by that id or by
    /// any other routing of the same song. What each person heard stays. True when anything
    /// changed.
    pub fn refuse_video(&self, short_id: &str, video: &str) -> bool {
        if short_id.is_empty() || video.is_empty() {
            return false;
        }
        let Some(found) = self.resolve(short_id, false) else {
            return false;
        };
        let routing = found.routing;
        // Whether a routing let go of a pin Octo's own pick (or a name) put there: its saved copies
        // are another song's, so the change feed tells the apps.
        let mut unpinned_auto = false;
        let (refused_here, artist, title, is_song) = {
            let mut r = routing.lock();
            let served = r.served_snapshot();
            let auto_pin = r.you_tube_id.as_deref() == Some(video)
                && r.video_pick != SoulseekRouting::VIDEO_CHOSEN
                && r.video_pick != SoulseekRouting::VIDEO_IMPORTED;
            let refused = r.refuse_video(video);
            if r.served_snapshot() != served {
                r.stamp_facts_changed(Utc::now());
            }
            unpinned_auto |= refused && auto_pin && found.registered;
            (
                refused && found.registered,
                r.artist.clone().unwrap_or_default(),
                r.title.clone().unwrap_or_default(),
                r.kind == RoutingKind::Song,
            )
        };
        let mut changed = refused_here;
        let mut touched: Vec<String> = Vec::new();
        if refused_here {
            touched.push(found.id.clone());
        }
        if is_song && let Some(key) = Self::song_key(&artist, &title) {
            changed |= self.refuse_song_video(&artist, &title, video);
            // Collect the routings with the cache locked, then lock each one after letting the
            // cache go.
            let all = self.lru.lock().all();
            for (id, other) in all.into_iter().filter(|(_, o)| !o.ptr_eq(&routing)) {
                let (refused, auto_pin) = {
                    let mut o = other.lock();
                    let served = o.served_snapshot();
                    let auto_pin = o.you_tube_id.as_deref() == Some(video)
                        && o.video_pick != SoulseekRouting::VIDEO_CHOSEN
                        && o.video_pick != SoulseekRouting::VIDEO_IMPORTED;
                    let refused = o.kind == RoutingKind::Song
                        && Self::key_of(&o).as_deref() == Some(key.as_str())
                        && o.refuse_video(video);
                    if o.served_snapshot() != served {
                        o.stamp_facts_changed(Utc::now());
                    }
                    (refused, auto_pin)
                };
                if refused {
                    changed = true;
                    unpinned_auto |= auto_pin;
                    touched.push(id);
                }
            }
        }
        if changed {
            self.mark_changed_ids(&touched);
        }
        // Every lock is let go: the note names every id of the song.
        if unpinned_auto && let Some(key) = StreamChoices::key_of(&routing.snapshot()) {
            let mut ids = if found.registered {
                self.song_ids(&found.id)
            } else {
                Vec::new()
            };
            for id in &touched {
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
            self.choices.note_removed(&key, ids);
        }
        changed
    }

    /// Pins `video` on the song under `short_id`, replacing any other pin.
    pub fn set_you_tube_id(&self, short_id: &str, video: &str) -> bool {
        self.pin_video(short_id, video, true)
    }

    /// Stores what an answer said of `video`'s stream, but only while it is still the video the
    /// song under `short_id` plays: a re-pin meanwhile makes the facts someone else's.
    pub fn remember_stream(&self, short_id: &str, video: &str, facts: &StreamFacts) -> bool {
        if short_id.is_empty() || video.is_empty() || facts.is_empty() {
            return false;
        }
        let Some(routing) = self.peek(short_id) else {
            return false;
        };
        {
            let mut r = routing.lock();
            if r.kind != RoutingKind::Song || r.pinned_stream() != Some(video) {
                return false;
            }
            let before = r.stream_facts();
            let served = r.served_snapshot();
            r.merge_stream_facts(facts);
            if r.stream_facts() == before {
                return false;
            }
            if r.served_snapshot() != served {
                r.stamp_facts_changed(Utc::now());
            }
        }
        // A kept id's line is written again too, so a learned fact outlives a restart.
        self.mark_changed(short_id);
        true
    }

    /// What is known of the stream the song under `short_id` plays, when anything is.
    pub fn stream_facts(&self, short_id: &str) -> Option<StreamFacts> {
        if short_id.is_empty() {
            return None;
        }
        let routing = self.peek(short_id)?;
        let r = routing.lock();
        if r.kind != RoutingKind::Song || r.pinned_stream().is_none() {
            return None;
        }
        Some(r.stream_facts()).filter(|facts| !facts.is_empty())
    }

    /// One locked pin-and-facts write for a pick: pins `video` on the song under `id` when the
    /// song has no pin, or a pin it refuses (by the routing or by the song), and keeps `facts` for
    /// it; keeps `facts` when the song already plays `video`. A song pinned to another video keeps
    /// it, and one whose person's choice applies is never pinned here. True when the song now
    /// plays `video`.
    pub fn remember_hit(&self, id: &str, video: &str, facts: &StreamFacts) -> bool {
        self.remember_hit_with(id, video, facts, false)
    }

    /// [`Self::remember_hit`] for a lookup's hit: its stream facts with its listed length, and
    /// whether it is YouTube Music's song row.
    pub fn remember_hit_from(&self, id: &str, hit: &crate::services::you_tube::YouTubeHit) -> bool {
        let facts = hit.stream.clone().with_listed_seconds(hit.duration);
        self.remember_hit_with(id, &hit.video_id, &facts, hit.song_row)
    }

    /// [`Self::remember_hit`] for a video YouTube Music's song row named (a radio source's).
    pub fn remember_hit_with_row(&self, id: &str, video: &str, facts: &StreamFacts) -> bool {
        self.remember_hit_with(id, video, facts, true)
    }

    fn remember_hit_with(&self, id: &str, video: &str, facts: &StreamFacts, song_row: bool) -> bool {
        if id.is_empty() || video.is_empty() {
            return false;
        }
        let Some(routing) = self.peek(id) else {
            return false;
        };
        // The stores are read with no routing locked.
        let snapshot = routing.snapshot();
        if snapshot.kind != RoutingKind::Song {
            return false;
        }
        let song_refuses = self.refusals_for(&snapshot);
        let guarded = self.pin_guarded(&snapshot);
        let refuses =
            |r: &SoulseekRouting, v: &str| r.refuses_video(v) || song_refuses.iter().any(|x| x == v);
        let plays = {
            let mut r = routing.lock();
            if refuses(&r, video) {
                return false;
            }
            let served = r.served_snapshot();
            let current = r.you_tube_id.clone().filter(|v| !v.is_empty() && !refuses(&r, v));
            let plays = match current.as_deref() {
                Some(pinned) if pinned == video => {
                    r.merge_stream_facts(facts);
                    r.song_row_video |= song_row;
                    true
                }
                Some(_) => false,
                None if guarded => false,
                None => {
                    if let Some(refused) = r.you_tube_id.clone().filter(|v| !v.is_empty()) {
                        r.unpin_video(&refused);
                    }
                    let pinned = r.pin_video(video);
                    if pinned {
                        r.merge_stream_facts(facts);
                        r.song_row_video = song_row;
                    }
                    pinned
                }
            };
            if r.served_snapshot() != served {
                r.stamp_facts_changed(Utc::now());
            }
            plays
        };
        if plays {
            self.mark_changed(id);
            // A pin that landed here, not one the song already played.
            if snapshot.you_tube_id.as_deref() != Some(video) {
                self.tell_pinned(id);
                // A landing that left the song on a video its takes mark (the song's fallback): the
                // recheck looks for its row, judged from the routing as it is now, with no lock held.
                self.recheck_if_marked(id);
            }
        }
        plays
    }

    /// The other takes of catalog tracks.
    pub fn other_takes(&self) -> &OtherTakes {
        &self.other_takes
    }

    /// What the take store knows of the track `routing` names, whether or not a choice guards it.
    /// `routing` is a copy: the store is never asked with a routing locked.
    pub fn takes_for(&self, routing: &SoulseekRouting) -> Takes {
        self.other_takes.for_routing(routing)
    }

    /// The videos Octo's own pick of the song `routing` names leaves out first: the routing's
    /// refused videos, then the song's, then the ones its takes mark, each once. A marked video can
    /// still be the song's fallback; a refused one never is.
    pub fn octo_avoided(&self, routing: &SoulseekRouting) -> Vec<String> {
        let song = self.refusals_for(routing);
        let takes = self.takes_for(routing);
        let mut avoided: Vec<String> = Vec::new();
        for video in routing
            .refused_videos
            .iter()
            .chain(song.iter())
            .chain(takes.videos.iter())
        {
            if !video.is_empty() && !avoided.contains(video) {
                avoided.push(video.clone());
            }
        }
        avoided
    }

    /// The videos the song's takes mark, for a routing no choice guards; none for one a choice
    /// guards, which keeps today's rules (the preview check's reference).
    pub fn unguarded_marks(&self, routing: &SoulseekRouting) -> Vec<String> {
        if self.pin_guarded(routing) {
            Vec::new()
        } else {
            self.takes_for(routing).videos
        }
    }

    /// Marks `video` another take of the catalog track the song `id` names, by the routing's ISRC,
    /// with `recordings` (the ISRC's MusicBrainz recordings) on a new entry. Then every routing the
    /// take reaches lets go of a waiting video over a marked pin or naming a marked video, and each
    /// one pinned to a marked video that no choice guards is queued for the recheck. Nothing is
    /// unpinned and no choice record is touched. True when the store changed; false for a routing
    /// with no ISRC.
    pub fn mark_take(&self, id: &str, video: &str, recordings: &[String]) -> bool {
        if video.is_empty() {
            return false;
        }
        let Some(found) = self.resolve(id, false) else {
            return false;
        };
        let snapshot = found.routing.snapshot();
        if !self.other_takes.mark(&snapshot, video, recordings) {
            return false;
        }
        if let Some(isrc) = self.takes_for(&snapshot).isrc {
            self.settle_takes(&isrc);
        }
        true
    }

    /// Takes `video` off the take of the catalog track the song `id` names; every routing of the
    /// take with a pin and no choice guarding it is queued for the recheck, which reads the take as
    /// it is now. True when it was marked.
    pub fn unmark_take(&self, id: &str, video: &str) -> bool {
        if video.is_empty() {
            return false;
        }
        let Some(found) = self.resolve(id, false) else {
            return false;
        };
        let snapshot = found.routing.snapshot();
        let Some(isrc) = self.takes_for(&snapshot).isrc else {
            return false;
        };
        if !self.other_takes.unmark(&isrc, video) {
            return false;
        }
        for (routing_id, routing) in self.take_routings(&isrc) {
            if routing.has_you_tube() && !self.pin_guarded(&routing) {
                self.queue_recheck(&routing_id);
            }
        }
        true
    }

    /// The one writer over a pin the song's takes mark: pins `hit` on the song under `id` when its
    /// pin is a video the takes mark, or it has none (or one it refuses) while its takes have
    /// marks, and `hit` is YouTube Music's row of the song or the take's proven video, not marked
    /// and not refused. Never on a routing a choice guards, never over a pin no take marks. The
    /// hit's stream facts and listed length, its song-row mark and the current ranking's mark go
    /// with it, and the served-value stamp moves. True when it replaced a marked pin; the change
    /// feed then names every id of the song, written after every lock is let go.
    pub fn replace_marked(&self, id: &str, hit: &YouTubeHit) -> bool {
        let video = hit.video_id.as_str();
        if id.is_empty() || video.is_empty() {
            return false;
        }
        let Some(routing) = self.peek(id) else {
            return false;
        };
        // The stores are read with no routing locked.
        let snapshot = routing.snapshot();
        if snapshot.kind != RoutingKind::Song || self.pin_guarded(&snapshot) {
            return false;
        }
        let takes = self.takes_for(&snapshot);
        let song_refuses = self.refusals_for(&snapshot);
        let refused =
            |r: &SoulseekRouting, v: &str| r.refuses_video(v) || song_refuses.iter().any(|x| x == v);
        let from_row_or_proof = hit.song_row || takes.proven.as_deref() == Some(video);
        if takes.is_empty() || takes.marks(video) || !from_row_or_proof || refused(&snapshot, video) {
            return false;
        }
        let replaced = {
            let mut r = routing.lock();
            let current = r.you_tube_id.clone().filter(|v| !v.is_empty() && !refused(&r, v));
            let over_marked = current.as_deref().is_some_and(|pin| takes.marks(pin));
            if current.is_some() && !over_marked {
                return false;
            }
            let served = r.served_snapshot();
            if !r.pin_video(video) {
                return false;
            }
            r.merge_stream_facts(&hit.stream.clone().with_listed_seconds(hit.duration));
            r.song_row_video = hit.song_row;
            r.video_pick = SoulseekRouting::VIDEO_PICK;
            if r.served_snapshot() != served {
                r.stamp_facts_changed(Utc::now());
            }
            over_marked
        };
        self.mark_changed(id);
        self.tell_pinned(id);
        if replaced && let Some(key) = StreamChoices::key_of(&snapshot) {
            // Every saved copy of the old take goes: every id of the song, with no lock held.
            let ids = self.song_ids(id);
            self.choices.note_removed(&key, ids);
        }
        replaced
    }

    /// Keeps `video` as the proven video of the take of the catalog track the song `id` names
    /// (never a marked video), then pins it through [`Self::replace_marked`] on every routing of
    /// the take that no choice guards whose pin is marked or none. Answers how many routings play
    /// it now that did not before.
    pub fn pin_proven(&self, id: &str, video: &str) -> usize {
        if video.is_empty() {
            return 0;
        }
        let Some(found) = self.resolve(id, false) else {
            return 0;
        };
        let snapshot = found.routing.snapshot();
        let Some(isrc) = self.takes_for(&snapshot).isrc else {
            return 0;
        };
        self.other_takes.set_proven_video(&isrc, video);
        let takes = self.takes_for(&snapshot);
        if takes.proven.as_deref() != Some(video) {
            return 0;
        }
        let hit = YouTubeHit {
            duration: self.video_seconds_of(&found.id, video),
            video_id: video.to_string(),
            pick: SoulseekRouting::VIDEO_PICK,
            ..Default::default()
        };
        let mut pinned = 0;
        for (routing_id, routing) in self.take_routings(&isrc) {
            let pin = routing.you_tube_id.as_deref().filter(|v| !v.is_empty());
            if pin == Some(video) || self.pin_guarded(&routing) || !pin.is_none_or(|p| takes.marks(p)) {
                continue;
            }
            self.replace_marked(&routing_id, &hit);
            if self
                .peek(&routing_id)
                .is_some_and(|now| now.lock().you_tube_id.as_deref() == Some(video))
            {
                pinned += 1;
            }
        }
        pinned
    }

    /// What a background pick (a warmer's, radio's) may do with `hit` on the song under `id`
    /// ([`TakeOffer`]). For a song whose takes have marks and no choice guarding it:
    ///
    /// - With no pin, the take's proven video lands through [`Self::replace_marked`] whatever the
    ///   hit, while YouTube has not confirmed it gone and the song does not refuse it; else
    ///   YouTube Music's row of the song that no take marks lands the same way; anything else is
    ///   [`TakeOffer::AsBefore`], so the caller lands it as today and a marked landing is queued
    ///   for the recheck.
    /// - With a marked pin, only that row, or the take's proven video while YouTube has not
    ///   confirmed it gone, lands, through [`Self::replace_marked`]; anything else lands nothing
    ///   and the pin is queued for the recheck.
    pub fn offer_background_hit(&self, id: &str, hit: &YouTubeHit) -> TakeOffer {
        let Some(routing) = self.peek(id) else {
            return TakeOffer::AsBefore;
        };
        // The stores are read from the copy, with no routing locked.
        let snapshot = routing.snapshot();
        if snapshot.kind != RoutingKind::Song || self.pin_guarded(&snapshot) {
            return TakeOffer::AsBefore;
        }
        let takes = self.takes_for(&snapshot);
        if takes.is_empty() {
            return TakeOffer::AsBefore;
        }
        let song_refuses = self.refusals_for(&snapshot);
        let pin = snapshot
            .you_tube_id
            .clone()
            .filter(|v| !v.is_empty() && !snapshot.refuses_video(v) && !song_refuses.contains(v));
        if pin
            .as_deref()
            .is_some_and(|pinned| pinned == hit.video_id || !takes.marks(pinned))
        {
            return TakeOffer::AsBefore;
        }
        let video = hit.video_id.as_str();
        if snapshot.you_tube_id.as_deref().is_none_or(str::is_empty) {
            let usable_proof = takes.proven.clone().filter(|proven| {
                !proven.is_empty()
                    && !takes.marks(proven)
                    && !snapshot.refuses_video(proven)
                    && !song_refuses.contains(proven)
                    && !self.is_gone(proven)
            });
            if let Some(proven) = usable_proof {
                let proof = YouTubeHit {
                    duration: self.video_seconds_of(id, &proven),
                    video_id: proven.clone(),
                    pick: SoulseekRouting::VIDEO_PICK,
                    ..Default::default()
                };
                self.replace_marked(id, &proof);
                let plays = self
                    .peek(id)
                    .is_some_and(|now| now.lock().you_tube_id.as_deref() == Some(proven.as_str()));
                return TakeOffer::Offered(plays);
            }
            if video.is_empty() || takes.marks(video) || !hit.song_row {
                return TakeOffer::AsBefore;
            }
        }
        let proven = takes.proven.as_deref() == Some(video) && !self.is_gone(video);
        if !video.is_empty() && !takes.marks(video) && (hit.song_row || proven) {
            self.replace_marked(id, hit);
            let plays = self
                .peek(id)
                .is_some_and(|now| now.lock().you_tube_id.as_deref() == Some(video));
            return TakeOffer::Offered(plays);
        }
        if pin.is_some() {
            self.queue_recheck(id);
        }
        TakeOffer::Kept
    }

    /// Queues the recheck for the song `id` names (registered, decoded ids too) when it is pinned to
    /// a video its takes mark and no choice guards it. Called with no lock held. True when queued.
    pub fn recheck_if_marked(&self, id: &str) -> bool {
        let Some(found) = self.peek_resolved(id).filter(|found| found.registered) else {
            return false;
        };
        if !self.marked_pin(&found.routing.snapshot()) {
            return false;
        }
        self.queue_recheck(&found.id);
        true
    }

    /// Whether the song under `id` is pinned to a video its takes mark, with no choice guarding it.
    pub fn has_marked_pin(&self, id: &str) -> bool {
        self.peek(id)
            .is_some_and(|routing| self.marked_pin(&routing.snapshot()))
    }

    /// Whether the copy `r` is a song pinned to a video its takes mark, with no choice guarding it.
    pub(crate) fn marked_pin(&self, r: &SoulseekRouting) -> bool {
        r.kind == RoutingKind::Song
            && r.you_tube_id
                .as_deref()
                .filter(|pin| !pin.is_empty())
                .is_some_and(|pin| self.takes_for(r).marks(pin) && !self.pin_guarded(r))
    }

    /// Every song routing the take of `isrc` reaches, with a copy of each; each routing's lock is
    /// let go before the store is asked.
    fn take_routings(&self, isrc: &str) -> Vec<(String, SoulseekRouting)> {
        let all = self.lru.lock().all();
        let mut found = Vec::new();
        for (id, routing) in all {
            let snapshot = routing.snapshot();
            if snapshot.kind != RoutingKind::Song {
                continue;
            }
            // A routing with another ISRC is another track.
            if snapshot
                .isrc
                .as_deref()
                .and_then(SongIdentity::normalize_isrc)
                .is_some_and(|own| own != isrc)
            {
                continue;
            }
            if self.takes_for(&snapshot).isrc.as_deref() == Some(isrc) {
                found.push((id, snapshot));
            }
        }
        found
    }

    /// After a mark of the take of `isrc`: every routing it reaches lets go of a waiting video over
    /// a marked pin or naming a marked video, and each one pinned to a marked video that no choice
    /// guards is queued for the recheck. Nothing is unpinned and no record is touched: a routing
    /// still marked chosen under Octo's record of a marked video takes it at its next start, as
    /// every other routing of the track plays it, and is rechecked then.
    fn settle_takes(&self, isrc: &str) {
        let mut touched = Vec::new();
        for (id, snapshot) in self.take_routings(isrc) {
            let takes = self.takes_for(&snapshot);
            let marked_pin = snapshot
                .you_tube_id
                .as_deref()
                .is_some_and(|pin| takes.marks(pin));
            let waits_marked = snapshot
                .pending
                .as_ref()
                .is_some_and(|pending| marked_pin || takes.marks(&pending.video));
            if waits_marked && let Some(routing) = self.peek(&id) {
                let mut r = routing.lock();
                let unchanged = r.pending.as_ref().map(|pending| pending.video.as_str())
                    == snapshot.pending.as_ref().map(|pending| pending.video.as_str());
                if unchanged {
                    let served = r.served_snapshot();
                    r.pending = None;
                    if r.served_snapshot() != served {
                        r.stamp_facts_changed(Utc::now());
                    }
                    touched.push(id.clone());
                }
            }
            if marked_pin && !self.pin_guarded(&snapshot) {
                self.queue_recheck(&id);
            }
        }
        if !touched.is_empty() {
            self.mark_changed_ids(&touched);
        }
    }

    /// The registered id of `routing` (the very routing, kept or in the LRU).
    fn registered_id_of(&self, routing: &SharedRouting) -> Option<String> {
        let lru = self.lru.lock();
        lru.kept
            .iter()
            .find(|(_, kept)| kept.routing.ptr_eq(routing))
            .map(|(id, _)| id.clone())
            .or_else(|| {
                lru.by_id
                    .iter()
                    .find(|(_, (other, _))| other.ptr_eq(routing))
                    .map(|(id, _)| id.clone())
            })
    }

    /// Tells the registry how to ask whether YouTube confirmed a video gone (the shim's rounds).
    pub fn set_gone_check(&self, check: GoneCheck) {
        *self.gone_check.lock() = Some(check);
    }

    /// Whether YouTube confirmed `video` gone; no when nothing was set to ask.
    pub fn is_gone(&self, video: &str) -> bool {
        let check = self.gone_check.lock().clone();
        check.is_some_and(|check| check(video))
    }

    /// Adds a listener told after a video was pinned on a song (a pick's, a play's, a person's),
    /// outside the registry's locks, with the song's registered short id.
    pub fn on_pinned(&self, listener: PinnedListener) {
        self.pinned_listeners.lock().push(listener);
    }

    fn tell_pinned(&self, id: &str) {
        let listeners = self.pinned_listeners.lock().clone();
        for listener in listeners {
            listener(id);
        }
    }

    /// The video the song under `id` plays once `video` was offered as its pick: `video` when it
    /// was pinned (an empty or refused pin counts as none), else the video pinned meanwhile.
    /// None for an id that is not a song the registry holds, or a song left with no pin.
    pub fn adopt_pin(&self, id: &str, video: &str) -> Option<String> {
        self.remember_hit_with(id, video, &StreamFacts::default(), false);
        self.peek(id)
            .and_then(|routing| routing.lock().you_tube_id.clone())
            .filter(|v| !v.is_empty())
    }

    /// Fills the song under `id`'s blank stream length from `from`, while it still plays `video`.
    fn fill_seconds(&self, id: &str, video: &str, from: &StreamFacts) {
        let Some(seconds) = from.seconds.filter(|s| *s > 0) else {
            return;
        };
        let Some(routing) = self.peek(id) else {
            return;
        };
        let changed = {
            let mut r = routing.lock();
            if r.you_tube_id.as_deref() != Some(video) || r.stream_seconds.is_some() {
                false
            } else {
                let served = r.served_snapshot();
                r.merge_stream_facts(&StreamFacts {
                    seconds: Some(seconds),
                    seconds_from: from.seconds_from,
                    seconds_itag: from.seconds_itag.clone(),
                    ..Default::default()
                });
                if r.served_snapshot() != served {
                    r.stamp_facts_changed(Utc::now());
                }
                true
            }
        };
        if changed {
            self.mark_changed(id);
        }
    }

    /// The routing a song id stands for, as a play resolves it, with no recovery source asked,
    /// nothing registered and no recency touched: the registered routing, else the one the
    /// decoded id hashes to, else the decoded routing unsaved with the song's refusals.
    pub fn peek_song(&self, id: &str) -> Option<SharedRouting> {
        self.peek_resolved(id).map(|found| found.routing)
    }

    fn peek_resolved(&self, id: &str) -> Option<Resolved> {
        if id.trim().is_empty() {
            return None;
        }
        if let Some(routing) = self.peek(id) {
            return Some(Resolved {
                id: id.to_string(),
                routing,
                registered: true,
            });
        }
        let mut decoded = SoulseekMetadataService::try_decode_external_id(Some(id))?;
        let short = Self::make_short_id(&decoded);
        if let Some(routing) = self.peek(&short) {
            return Some(Resolved {
                id: short,
                routing,
                registered: true,
            });
        }
        self.apply_refusals(&mut decoded);
        Some(Resolved {
            id: short,
            routing: SharedRouting::new(decoded),
            registered: false,
        })
    }

    /// The pieces a song row's facts are computed from: the routing's snapshot, taken and let go,
    /// then the video the next play starts on (the choices and refusals read with no routing
    /// locked). None for an id that is no song.
    pub fn row_facts_raw(&self, id: &str) -> Option<RoutingFacts> {
        let found = self.peek_resolved(id)?;
        let r = found.routing.snapshot();
        if r.kind != RoutingKind::Song {
            return None;
        }
        let next = self.next_video(&r);
        let pinned = r.pinned_stream().map(str::to_string);
        let video = next.as_ref().map(|next| next.video.clone());
        let seconds = next.as_ref().and_then(|next| next.seconds);
        let from = next.as_ref().map(|next| next.from);
        let on_pin = video.is_some() && video == pinned;
        Some(RoutingFacts {
            id: found.id,
            registered: found.registered,
            artist: r.artist.clone().unwrap_or_default(),
            title: r.title.clone().unwrap_or_default(),
            facts: if on_pin {
                r.stream_facts()
            } else {
                StreamFacts::default()
            },
            catalog: Self::catalog_of(&r),
            proven: r
                .proven
                .clone()
                .filter(|proven| video.as_deref() == Some(proven.video.as_str())),
            not_provable: r.not_provable,
            changed_at: r.facts_changed_at,
            song_row: on_pin && r.song_row_video,
            pinned,
            video,
            from,
            seconds,
        })
    }

    /// The length the song under `id` knows for `video`: the pin's stream length, a binding's, a
    /// heard record's, the waiting video's, or the length a choice record names.
    pub fn video_seconds_of(&self, id: &str, video: &str) -> Option<i32> {
        if video.is_empty() {
            return None;
        }
        let r = self.peek_song(id)?.snapshot();
        if let Some(seconds) = Self::seconds_on(&r, video) {
            return Some(seconds);
        }
        match self.pick_for(&r) {
            PickState::Person(record) | PickState::Octo(record) if record.video == video => {
                record.seconds.filter(|s| *s > 0)
            }
            _ => None,
        }
    }

    /// The length a routing itself knows for `video`: the pin's stream length, else a play's
    /// binding of it, a heard record of it, or the waiting video's listed length.
    pub(crate) fn seconds_on(r: &SoulseekRouting, video: &str) -> Option<i32> {
        let positive = |seconds: Option<i32>| seconds.filter(|s| *s > 0);
        if r.pinned_stream() == Some(video)
            && let Some(seconds) = positive(r.stream_seconds)
        {
            return Some(seconds);
        }
        if let Some(seconds) = r
            .plays
            .iter()
            .rev()
            .filter(|binding| binding.video == video)
            .find_map(|binding| positive(binding.seconds))
        {
            return Some(seconds);
        }
        if let Some(seconds) = r
            .heard
            .iter()
            .rev()
            .filter(|known| {
                matches!(
                    &known.record.source,
                    octo_core::fingerprint::heart_gate::HeardSource::Video { id, .. } if id == video
                )
            })
            .find_map(|known| positive(known.record.seconds))
        {
            return Some(seconds);
        }
        r.pending
            .as_ref()
            .filter(|pending| pending.video == video)
            .and_then(|pending| positive(pending.seconds))
    }

    /// The catalog's length of the song a routing names: its `catalog_seconds`, else a shown
    /// length from Deezer, else one from Last.fm unless the routing was named by a video with that
    /// very length as its mint length. Display and pick hints only, never a download's check.
    pub fn catalog_of(r: &SoulseekRouting) -> Option<i32> {
        if let Some(seconds) = r.catalog_seconds.filter(|s| *s > 0) {
            return Some(seconds);
        }
        let shown = r.shown_duration.filter(|s| *s > 0)?;
        match r.shown_duration_source {
            LengthSource::Deezer => Some(shown),
            LengthSource::LastFm => {
                let named_by_video =
                    r.video_pick == SoulseekRouting::VIDEO_NAMED && r.duration == Some(shown);
                (!named_by_video).then_some(shown)
            }
            _ => None,
        }
    }

    /// Stamps every id of `ids` the registry holds as having changed what it serves, now.
    /// Called with no store locked, after the writer that changed them let its lock go.
    pub fn stamp_ids(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let now = Utc::now();
        let mut stamped = Vec::new();
        for id in ids {
            let Some(routing) = self.peek(id) else {
                continue;
            };
            routing.lock().stamp_facts_changed(now);
            stamped.push(id.clone());
        }
        if !stamped.is_empty() {
            self.mark_changed_ids(&stamped);
        }
    }

    /// Keeps `seconds` as the catalog's length of the song under `id` from `from` (a stronger
    /// source replaces a weaker one), with the shown length beside it for the readers of shown
    /// lengths. True when it changed.
    pub fn remember_catalog(&self, id: &str, seconds: Option<i32>, from: CatalogSource) -> bool {
        let Some(seconds) = seconds.filter(|s| *s > 0) else {
            return false;
        };
        let Some(routing) = self.peek(id) else {
            return false;
        };
        let changed = {
            let mut r = routing.lock();
            if r.kind != RoutingKind::Song {
                return false;
            }
            let served = r.served_snapshot();
            let changed = r.remember_catalog(Some(seconds), from);
            let shown_from = if matches!(from, CatalogSource::LastFm) {
                LengthSource::LastFm
            } else {
                LengthSource::Deezer
            };
            let shown = SongLength::remember(&mut r, Some(seconds), shown_from);
            if r.served_snapshot() != served {
                r.stamp_facts_changed(Utc::now());
            }
            changed || shown
        };
        if changed {
            self.mark_changed(id);
        }
        changed
    }

    /// Marks the song under `id` as one whose lossless copy could not be proven (`true`), or
    /// clears the mark once a proven copy landed (`false`).
    pub fn set_not_provable(&self, id: &str, not_provable: bool) {
        let Some(routing) = self.peek_song(id) else {
            return;
        };
        let changed = {
            let mut r = routing.lock();
            if r.not_provable == not_provable {
                false
            } else {
                let served = r.served_snapshot();
                r.not_provable = not_provable;
                if r.served_snapshot() != served {
                    r.stamp_facts_changed(Utc::now());
                }
                true
            }
        };
        if changed {
            self.mark_changed_routing(&routing);
        }
    }

    /// The ids of the songs pinned to `video`.
    pub fn ids_pinned_to(&self, video: &str) -> Vec<String> {
        if video.is_empty() {
            return Vec::new();
        }
        let all = self.lru.lock().all();
        all.into_iter()
            .filter(|(_, routing)| {
                let r = routing.lock();
                r.kind == RoutingKind::Song && r.you_tube_id.as_deref() == Some(video)
            })
            .map(|(id, _)| id)
            .collect()
    }

    /// Asks the recheck to look at the song under `id` again: a background pick disagreed with
    /// its stale-ranked pin.
    pub fn queue_recheck(&self, id: &str) {
        if id.is_empty() {
            return;
        }
        {
            let mut wanted = self.rechecks_wanted.lock();
            wanted.shift_remove(id);
            wanted.insert(id.to_string());
            while wanted.len() > Self::MAX_RECHECKS_WANTED {
                wanted.shift_remove_index(0);
            }
        }
        self.recheck_wake.notify_one();
    }

    /// The songs waiting for the recheck, oldest first, taken.
    pub fn take_rechecks(&self) -> Vec<String> {
        std::mem::take(&mut *self.rechecks_wanted.lock())
            .into_iter()
            .collect()
    }

    /// Waits until a song joins the recheck's list.
    pub async fn rechecks_wanted(&self) {
        if !self.rechecks_wanted.lock().is_empty() {
            return;
        }
        #[allow(
            clippy::disallowed_methods,
            reason = "a worker's own wake, awaited at its top holding nothing"
        )]
        self.recheck_wake.notified().await;
    }

    /// A measurement of `video` was dropped: a song still playing it as queued is back to
    /// nothing known, so it may be asked for again.
    pub fn clear_queued_loudness(&self, id: &str, video: &str) {
        let Some(routing) = self.peek(id) else {
            return;
        };
        let mut r = routing.lock();
        if r.you_tube_id.as_deref() == Some(video)
            && r.stream_loudness == octo_core::soulseek::stream_facts::LoudnessState::Queued
        {
            r.stream_loudness = octo_core::soulseek::stream_facts::LoudnessState::None;
        }
    }

    /// Every song's queued loudness mark goes: the shim started a new run, whose queue holds
    /// nothing Octo asked before, so each may be asked for again.
    pub fn clear_all_queued_loudness(&self) {
        let all = self.lru.lock().all();
        for (_, routing) in all {
            let mut r = routing.lock();
            if r.stream_loudness == octo_core::soulseek::stream_facts::LoudnessState::Queued {
                r.stream_loudness = octo_core::soulseek::stream_facts::LoudnessState::None;
            }
        }
    }

    /// Every song's failed loudness mark goes: the shim or yt-dlp changed, and may measure now.
    pub fn forget_failed_loudness(&self) {
        let all = self.lru.lock().all();
        for (_, routing) in all {
            let mut r = routing.lock();
            if r.stream_loudness == octo_core::soulseek::stream_facts::LoudnessState::Failed {
                r.stream_loudness = octo_core::soulseek::stream_facts::LoudnessState::None;
            }
        }
    }

    /// Derive 22 base62 chars from sha256 of routing fields. Same input -> same id.
    /// The Kind prefix is critical: a song "Drake - Hotline Bling" must hash to a
    /// different id than the album "Hotline Bling" or the artist "Drake", or
    /// getCoverArt would return the wrong scope's artwork.
    pub fn make_short_id(r: &SoulseekRouting) -> String {
        /// `ExplicitStatus.CleanWord`: the version a clean edit carries.
        const CLEAN_WORD: &str = "clean";
        let text = |s: &Option<String>| s.clone().unwrap_or_default();
        let stream_ref = r.stream_ref.as_deref().map(str::trim).unwrap_or_default();
        let seed = match r.kind {
            RoutingKind::Album if !stream_ref.is_empty() => format!("k:album|sr:{stream_ref}"),
            RoutingKind::Album => format!("k:album|a:{}|al:{}", text(&r.artist), text(&r.album)),
            RoutingKind::Artist if !stream_ref.is_empty() => format!("k:artist|sr:{stream_ref}"),
            RoutingKind::Artist => format!("k:artist|a:{}", text(&r.artist)),
            RoutingKind::Song if !stream_ref.is_empty() => format!("k:song|sr:{stream_ref}"),
            RoutingKind::Song => format!(
                "k:song|yt:{}|a:{}|t:{}|d:{}",
                text(&r.you_tube_id),
                text(&r.artist),
                text(&r.title),
                r.duration.map(|d| d.to_string()).unwrap_or_default()
            ),
        };
        // A clean edit shares its artist, title and often its length with the explicit original,
        // so it gets a mark of its own. Only a clean one: the explicit and the unknown keep the
        // seed they always had, and with it every id already handed out.
        let seed = if r.kind != RoutingKind::Artist && r.version.as_deref() == Some(CLEAN_WORD) {
            format!("{seed}|v:{CLEAN_WORD}")
        } else {
            seed
        };
        let hash = Sha256::digest(seed.as_bytes());
        Self::to_base62(&hash, 22)
    }

    /// Treat the first 16 bytes as a big integer and base62-encode it, least significant digit
    /// first. We don't need strict cryptographic uniqueness: just collision resistance within
    /// ~10k items.
    fn to_base62(bytes: &[u8], length: usize) -> String {
        let mut head = [0u8; 16];
        head.copy_from_slice(&bytes[..16]);
        let mut value = u128::from_be_bytes(head);
        let mut out = String::with_capacity(length);
        while out.len() < length {
            let rem = (value % 62) as usize;
            value /= 62;
            out.push(ALPHABET[rem] as char);
            if value == 0 {
                break;
            }
        }
        while out.len() < length {
            out.push('0');
        }
        out.truncate(length);
        out
    }

    fn load(&self) {
        let Some(path) = &self.path else { return };
        let result = (|| -> anyhow::Result<()> {
            let Some(text) = state_file::read_text(path)? else {
                return Ok(());
            };
            let entries: Option<Vec<Persisted>> = serde_json::from_str(&text)?;
            let Some(entries) = entries else { return Ok(()) };
            let entries: Vec<Persisted> = entries
                .into_iter()
                .filter(|e| e.routing.is_some() && !e.id.is_empty())
                .collect();

            // A file written with stamps keeps every id's recency, kept and listed alike. One
            // written before them is stored most recently used first, so replaying in line order
            // rebuilds the same eviction order rather than an arbitrary one.
            let mut seen = HashSet::new();
            let stamped = entries
                .iter()
                .all(|e| e.recency.is_some_and(|stamp| seen.insert(stamp)));
            let count = entries.len() as u64;
            let mut guard = self.lru.lock();
            let lru = &mut *guard;
            for (at, e) in entries.into_iter().enumerate() {
                let Some(mut routing) = e.routing else { continue };
                self.apply_refusals(&mut routing);
                let routing = SharedRouting::new(routing);
                let line_stamp = if stamped {
                    e.recency.unwrap_or_default()
                } else {
                    count - at as u64
                };
                // A duplicate id: the later routing wins, as `_byId[e.Id] = ...` did, at the
                // earlier (more recent) place, keeping every key either line named.
                let earlier = match lru.kept.remove(&e.id) {
                    Some(kept) => Some((kept.stamp, kept.keys)),
                    None => lru.by_id.remove(&e.id).map(|(_, stamp)| {
                        lru.order.remove(&stamp);
                        (stamp, BTreeSet::new())
                    }),
                };
                let (stamp, mut keys) = earlier.unwrap_or((line_stamp, BTreeSet::new()));
                keys.extend(e.kept.into_iter().filter(|key| !key.is_empty()));
                if keys.is_empty() {
                    lru.order.insert(stamp, e.id.clone());
                    lru.by_id.insert(e.id, (routing, stamp));
                } else {
                    for key in &keys {
                        lru.holders.entry(key.clone()).or_default().insert(e.id.clone());
                        // Unconfirmed until a store names the key again (`finish_start`).
                        lru.unconfirmed.insert(key.clone());
                    }
                    lru.kept.insert(e.id, Kept { routing, keys, stamp });
                }
            }
            let highest = lru
                .order
                .keys()
                .next_back()
                .copied()
                .into_iter()
                .chain(lru.kept.values().map(|kept| kept.stamp))
                .max();
            lru.next = highest.map_or(0, |stamp| stamp + 1);
            lru.trim();
            let (listed, kept) = (lru.by_id.len(), lru.kept.len());
            drop(guard);
            info!("external id registry restored {listed} entries and {kept} kept ones");
            Ok(())
        })();
        if let Err(e) = result {
            // A registry that will not load is a cold start, not a failure to boot.
            warn!("external id registry could not be read: {e}");
        }
    }

    /// The file the refused videos are kept in, beside the registry's own.
    fn refused_path(&self) -> Option<PathBuf> {
        self.path
            .as_ref()
            .map(|path| path.with_file_name("refused-videos.json"))
    }

    fn load_refused(&self) {
        let Some(path) = self.refused_path() else { return };
        let result = (|| -> anyhow::Result<()> {
            let Some(text) = state_file::read_text(&path)? else {
                return Ok(());
            };
            let entries: Option<Vec<PersistedRefusal>> = serde_json::from_str(&text)?;
            let mut refused = self.refused.lock();
            for e in entries.unwrap_or_default() {
                if e.song.is_empty() || e.videos.is_empty() {
                    continue;
                }
                let mut videos = e.videos;
                let excess = videos.len().saturating_sub(Self::MAX_REFUSED_PER_SONG);
                videos.drain(..excess);
                refused.insert(e.song, videos);
            }
            while refused.len() > Self::MAX_REFUSED_SONGS {
                refused.shift_remove_index(0);
            }
            Ok(())
        })();
        if let Err(e) = result {
            warn!("refused videos could not be read: {e}");
        }
    }

    fn flush_refused(&self) {
        let Some(path) = self.refused_path() else { return };
        if !self.refused_dirty.swap(false, Ordering::SeqCst) {
            return;
        }
        let entries: Vec<PersistedRefusal> = self
            .refused
            .lock()
            .iter()
            .map(|(song, videos)| PersistedRefusal {
                song: song.clone(),
                videos: videos.clone(),
            })
            .collect();
        if let Err(e) = state_file::save_atomic(&path, &octo_core::json::to_string(&entries)) {
            self.refused_dirty.store(true, Ordering::SeqCst);
            warn!("refused videos could not be written: {e}");
        }
    }

    /// Writes the registry when anything changed since the last write: the LRU first, most
    /// recently used first (an older Octo keeps the first 10,000 lines, so it keeps the live
    /// ids), then the kept ids, every line with its recency stamp. A kept line is the last
    /// flush's copy unless its id changed meanwhile or its stamp or keys moved.
    pub fn flush(&self) {
        let Some(path) = &self.path else { return };
        let _flushing = self.flush_lock.lock();
        self.flush_refused();
        self.choices.flush();
        self.other_takes.flush();
        if !self.dirty.swap(false, Ordering::SeqCst) {
            return;
        }
        type KeptRow = (String, SharedRouting, Vec<String>, u64);
        let (listed, kept, changed) = {
            let mut guard = self.lru.lock();
            let lru = &mut *guard;
            // Taken before rendering, so a change landing meanwhile is written next time.
            let changed = std::mem::take(&mut lru.kept_changed);
            let listed: Vec<(String, SharedRouting, u64)> = lru
                .order
                .iter()
                .rev()
                .filter_map(|(stamp, id)| lru.by_id.get(id).map(|(r, _)| (id.clone(), r.clone(), *stamp)))
                .collect();
            let mut kept: Vec<KeptRow> = lru
                .kept
                .iter()
                .map(|(id, k)| {
                    (
                        id.clone(),
                        k.routing.clone(),
                        k.keys.iter().cloned().collect(),
                        k.stamp,
                    )
                })
                .collect();
            kept.sort_unstable_by_key(|row| std::cmp::Reverse(row.3));
            (listed, kept, changed)
        };
        let mut text = String::from("[");
        for (id, routing, stamp) in listed {
            let line = octo_core::json::to_string(&Persisted {
                id,
                routing: Some(routing.snapshot()),
                kept: Vec::new(),
                recency: Some(stamp),
            });
            push_line(&mut text, &line);
        }
        {
            let mut lines = self.kept_lines.lock();
            let live: HashSet<&str> = kept.iter().map(|row| row.0.as_str()).collect();
            lines.retain(|id, _| live.contains(id.as_str()));
            for (id, routing, keys, stamp) in &kept {
                let fresh = !changed.contains(id)
                    && lines
                        .get(id)
                        .is_some_and(|line| line.stamp == *stamp && line.keys == *keys);
                if !fresh {
                    self.kept_renders.fetch_add(1, Ordering::Relaxed);
                    let rendered = octo_core::json::to_string(&Persisted {
                        id: id.clone(),
                        routing: Some(routing.snapshot()),
                        kept: keys.clone(),
                        recency: Some(*stamp),
                    });
                    lines.insert(
                        id.clone(),
                        KeptLine {
                            stamp: *stamp,
                            keys: keys.clone(),
                            text: rendered,
                        },
                    );
                }
                if let Some(line) = lines.get(id) {
                    push_line(&mut text, &line.text);
                }
            }
        }
        text.push(']');
        match state_file::save_atomic(path, &text) {
            Ok(()) => {
                self.file_writes.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                // Best-effort: losing a flush costs the ids minted since the last one, which
                // is the behavior we already had. It must never take a request down. The kept
                // ids taken for this write are put back, so the next one renders them again.
                self.lru.lock().kept_changed.extend(changed);
                self.dirty.store(true, Ordering::SeqCst);
                warn!("external id registry could not be written: {e}");
            }
        }
    }

    /// The flush timer, as a worker: every `flush_interval` ([`Self::FLUSH_INTERVAL`] unless
    /// [`Self::with_flush_interval`] set another), and once more on shutdown.
    pub async fn run_flusher(
        self: Arc<Self>,
        token: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()> {
        let registry = self.clone();
        let flushed =
            state_file::flush_every(self.flush_interval, token, Arc::new(move || registry.flush())).await;
        // The last write before the stop marks the played index as stopped cleanly.
        let stopping = self.clone();
        let _ = tokio::task::spawn_blocking(move || stopping.choices.stop_cleanly()).await;
        flushed
    }
}

impl Drop for ExternalIdRegistry {
    /// The last flush.
    fn drop(&mut self) {
        self.flush();
    }
}

/// Adds one JSON array element to `text`, which starts with the array's `[`.
fn push_line(text: &mut String, line: &str) {
    if text.len() > 1 {
        text.push(',');
    }
    text.push_str(line);
}

#[cfg(test)]
#[path = "external_id_registry_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "external_id_registry_kept_tests.rs"]
mod kept_tests;

#[cfg(test)]
#[path = "external_id_registry_takes_tests.rs"]
mod takes_tests;

#[path = "external_id_registry_choices.rs"]
mod choices;
pub use choices::{ChooseError, LiveGuard, PickState};

#[cfg(test)]
#[path = "external_id_registry_choice_tests.rs"]
mod choice_tests;
