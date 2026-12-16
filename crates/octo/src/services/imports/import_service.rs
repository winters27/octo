//! The import service: every person's imported lists, their matching and their playlists.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use indexmap::IndexMap;
use octo_core::common::Clock;
use octo_core::common::acquisition_tracker::user_safe;
use octo_core::common::dotnet::{eq_ignore_case, ordinal_ignore_case_key, to_lower_invariant};
use octo_core::family::request::{RequestKind, RequestState};
use octo_core::settings::SettingsStore;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use super::import_file_reader::{FileList, FileRead, FileReadError, ImportFileReader};
use super::import_likes::{ImportLikes, SavedBeside, Turn};
use super::import_matcher::ImportMatcher;
use super::import_models::{import_sources, import_track_states};
use super::import_playlists::ImportPlaylists;
use super::import_store::ImportStore;
use super::import_views::{
    ApprovalView, ImportActionResult, ImportOverview, ImportTotals, ListDetail, ListSummary, TrackView,
    TrickleView,
};
use super::liked_lists::is_likes_list;
use super::spotify_link_reader::{Shortfall, SpotifyException, SpotifyLinkReader};
use super::text_list::{self, TextLine, TextList};
use super::trickle_queue::TrickleQueue;
use super::trickle_worker::{TrickleWorker, trickle_states};
use super::tunemymusic::ImportServices;
use super::youtube_link_reader::{YouTubeLinkException, YouTubeLinkReader};
use super::{ImportList, ImportTrack, TrickleJob};
use crate::services::common::acquisition_tracker::{
    AcquisitionSnapshot, AcquisitionState, AcquisitionTracker, key_of,
};
use crate::services::family::library_write_gate::KeepSpace;
use crate::services::family::request_service::{RequestFacts, RequestService};
use crate::services::family::{LibraryWriteGate, WriteDecision};
use crate::services::manage::attention::plural;
use crate::services::outside_music::{OUTSIDE_OFF, OutsideMusicRefused, outside_saves};
use crate::services::own_library::card::grouped;
use crate::services::soulseek::ExternalIdRegistry;

/// What a list saved from a Spotify account says: it is kept and matched, never read again.
pub const ACCOUNT_LIST_NOTE: &str = "Octo does not read Spotify accounts, so this list stays as it was. Export it with TuneMyMusic and import the file to bring it up to date, or remove it.";

/// Importing from a public link, an exported file or a pasted list, for the dashboard and the
/// Octo apps alike: reading each list, matching each song against the library, keeping a list
/// as a Navidrome playlist, and handing missing songs to the trickle.
///
/// Also the loop that keeps it all current: links kept as playlists or fetched in full are read
/// again every few hours, a song the trickle fetched is matched and put in its playlists, and a
/// playlist that changed is written. Everything slow runs here, never inside a request.
pub struct ImportService {
    store: Arc<ImportStore>,
    likes: Arc<ImportLikes>,
    /// The round of giving likes running beside the loop, if one is.
    liker: Mutex<Option<tokio::task::JoinHandle<()>>>,
    queue: Arc<TrickleQueue>,
    trickle: Arc<TrickleWorker>,
    matcher: Arc<ImportMatcher>,
    playlists: ImportPlaylists,
    links: Arc<SpotifyLinkReader>,
    youtube_links: Option<Arc<YouTubeLinkReader>>,
    settings: Arc<SettingsStore>,
    tracker: Option<Arc<AcquisitionTracker>>,

    gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// People whose lists need matching again: the trickle brought them something.
    rematch: Mutex<Vec<String>>,
    /// People whose lists hold ISRCs the music database has not answered yet: asked about in a
    /// round beside the loop.
    learning: Mutex<Vec<String>>,
    /// The round of learning running beside the loop, if one is.
    learner: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Whether this run has looked for people to learn about yet: the first pass after a start
    /// picks up every list that still waits for answers.
    learning_seeded: AtomicBool,
    /// A song a streaming list misses landed: the next open or pass reads the library again.
    reread_library: AtomicBool,
    /// Library songs as Navidrome described them to each listener for a streaming list, by
    /// lowercased listener and song id, with when they were read.
    songs: Mutex<HashMap<(String, String), (serde_json::Value, DateTime<Utc>)>>,
    /// Lists whose playlist needs writing, as "owner\nid".
    dirty_playlists: Mutex<Vec<String>>,
    /// The back-off for a playlist that would not write: failures so far and when to try
    /// again, by "owner\nid".
    playlist_retries: Mutex<HashMap<String, (u32, DateTime<Utc>)>>,
    clock: Mutex<Clock>,
    /// Family's write gate and requests: a member who must ask first asks for a list's missing
    /// songs instead of fetching them. Unset, or with Family off, everyone fetches as always.
    family: std::sync::OnceLock<ImportFamily>,
    /// Runs between the held look and the forget in `forget_unheld_answers`. Only tests set it.
    #[cfg(test)]
    after_held_look: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// What imports use for family members.
#[derive(Clone)]
pub struct ImportFamily {
    pub gate: Arc<LibraryWriteGate>,
    pub requests: std::sync::Weak<RequestService>,
}

/// What a family member reads once their list's missing songs were asked for.
const LIST_ASKED: &str = "Asked for a copy of each song in this list that isn't on this server. You'll hear back once it's decided.";

/// What a family member reads once the songs of all their lists were asked for at once.
const ALL_ASKED: &str = "Asked for copies of the songs in your lists that aren't on this server. You'll hear back once it's decided.";

/// The target of one Import request for every list a person has: approving it keeps the songs
/// of each matched list that misses some; a list brought in later asks again.
pub const ALL_LISTS: &str = "imports:all";

/// Why an account set to clean songs only gets no songs from the web through its imports.
pub const KID_WEB: &str = "Songs from the web can’t be checked for clean words, so they don’t play on accounts set to clean songs only.";

/// What keeping every list says while nobody has checked any of them against the library yet.
const LISTS_NOT_CHECKED: &str =
    "Octo has not checked your lists against your library yet. Try again in a moment.";

/// The start of what keeping says while this server keeps no songs an hour.
const KEEPING_OFF: &str = "Keeping copies is off on this server";

/// What import lists do for this person: fetch, or a request, or a refusal.
enum ListWrite {
    Fetch,
    Ask(Option<String>),
    Refuse(String),
}

/// What the import is built over.
pub struct ImportParts {
    pub store: Arc<ImportStore>,
    pub likes: Arc<ImportLikes>,
    pub queue: Arc<TrickleQueue>,
    pub trickle: Arc<TrickleWorker>,
    pub matcher: Arc<ImportMatcher>,
    pub playlists: ImportPlaylists,
    pub links: Arc<SpotifyLinkReader>,
    pub youtube_links: Option<Arc<YouTubeLinkReader>>,
    pub settings: Arc<SettingsStore>,
    pub tracker: Option<Arc<AcquisitionTracker>>,
}

impl ImportService {
    pub const LOOP_EVERY: Duration = Duration::from_secs(30);

    /// Lists one person may keep, from files and links.
    pub const MAX_LISTS: usize = 500;

    /// Songs across one person's lists.
    pub const MAX_SONGS: usize = 250_000;

    /// The back-off for a playlist Navidrome would not take: the first try again after a minute,
    /// then twice as long each time, at most an hour, never every loop.
    pub const PLAYLIST_RETRY_FIRST: TimeDelta = TimeDelta::minutes(1);
    pub const PLAYLIST_RETRY_MOST: TimeDelta = TimeDelta::hours(1);

    pub fn new(parts: ImportParts) -> Arc<Self> {
        let service = Arc::new(ImportService {
            store: parts.store,
            likes: parts.likes,
            liker: Mutex::new(None),
            queue: parts.queue,
            trickle: parts.trickle,
            matcher: parts.matcher,
            playlists: parts.playlists,
            links: parts.links,
            youtube_links: parts.youtube_links,
            settings: parts.settings,
            tracker: parts.tracker,
            gates: Mutex::new(HashMap::new()),
            rematch: Mutex::new(Vec::new()),
            learning: Mutex::new(Vec::new()),
            learner: Mutex::new(None),
            learning_seeded: AtomicBool::new(false),
            reread_library: AtomicBool::new(false),
            songs: Mutex::new(HashMap::new()),
            dirty_playlists: Mutex::new(Vec::new()),
            playlist_retries: Mutex::new(HashMap::new()),
            clock: Mutex::new(Clock::system()),
            family: std::sync::OnceLock::new(),
            #[cfg(test)]
            after_held_look: Mutex::new(None),
        });
        let weak = Arc::downgrade(&service);
        service.trickle.on_finished(Arc::new(move |job| {
            if let Some(service) = weak.upgrade() {
                service.on_fetched(job);
            }
        }));
        // A song held for MusicBrainz puts its owner in the next learning round, whose first
        // answer ends the hold.
        let weak = Arc::downgrade(&service);
        service.trickle.on_held(Arc::new(move |owner| {
            if let Some(service) = weak.upgrade() {
                service.learn_later(owner);
            }
        }));
        // A heart can bring a song a streaming list is missing. Once Navidrome shows it, the
        // owners of the lists that miss it are matched again on the next pass, which reads the
        // library once however many songs landed in between.
        if let Some(tracker) = &service.tracker {
            let weak = Arc::downgrade(&service);
            tracker.subscribe_ended(Arc::new(move |end| {
                if !end.done || end.library_id.is_none() {
                    return;
                }
                let Some(service) = weak.upgrade() else {
                    return;
                };
                let owners = service
                    .store
                    .streaming_owners_missing(end.artist.as_deref(), end.title.as_deref());
                if owners.is_empty() {
                    return;
                }
                service.matcher.forget();
                service.reread_library.store(true, Ordering::Relaxed);
                let mut rematch = service.rematch.lock();
                for owner in owners {
                    if !rematch.iter().any(|user| eq_ignore_case(user, &owner)) {
                        rematch.push(owner);
                    }
                }
            }));
        }
        service
    }

    pub fn set_clock(&self, clock: Clock) {
        *self.clock.lock() = clock;
    }

    /// Attaches Octo's own `library.db` so `ServerMode::Octo` matches imported tracks directly
    /// against SQLite with zero Navidrome HTTP calls.
    pub fn attach_own_library(
        &self,
        own: Arc<crate::services::own_library::service::OwnLibraryService>,
        settings: Arc<SettingsStore>,
    ) {
        self.matcher.attach_own_library(own, settings);
    }

    /// Enqueues unmatched tracks from a migration into the background trickle queue for `owner`,
    /// returning how many new acquisition jobs were added after deduplication. Refused, with
    /// nothing queued, while this server does not save songs found online.
    pub fn enqueue_migration_tracks(
        &self,
        owner: &str,
        tracks: &[ImportTrack],
    ) -> Result<usize, OutsideMusicRefused> {
        if owner.trim().is_empty() || tracks.is_empty() {
            return Ok(0);
        }
        outside_saves(&self.settings.current())?;
        Ok(self.queue.add(owner, tracks.iter()).max(0) as usize)
    }

    /// The trickle this service hands songs to (tests).
    #[cfg(test)]
    pub(crate) fn trickle(&self) -> Arc<TrickleWorker> {
        self.trickle.clone()
    }

    /// The queue the trickle works through (tests).
    #[cfg(test)]
    pub(crate) fn queue(&self) -> &Arc<TrickleQueue> {
        &self.queue
    }

    /// The lock one person's imports and their forgetting take (tests).
    #[cfg(test)]
    pub(crate) fn import_gate(&self, user: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.gate(user)
    }

    /// The persistent list store (tests).
    #[cfg(test)]
    pub(crate) fn store(&self) -> &Arc<ImportStore> {
        &self.store
    }

    /// Gives this person something in every store and cache that keeps a person's import state
    /// (tests). [`Self::held_of`] names each one that still does.
    #[cfg(test)]
    pub(crate) fn hold_everything_of(&self, user: &str) {
        let song = |key: &str| ImportTrack {
            key: key.to_string(),
            title: format!("Song {key}"),
            artist: "Artist".to_string(),
            ..Default::default()
        };
        let entry = format!("{user}\nfile-held");
        self.store.save(ImportList {
            id: "file-held".to_string(),
            owner: user.to_string(),
            name: "Held".to_string(),
            source: import_sources::FILE.to_string(),
            likes: true,
            tracks: vec![song("held-1"), song("held-2")],
            ..Default::default()
        });
        self.queue.add(user, [song("held-1"), song("held-2")].iter());
        self.queue.update(user, "held-2", |job| {
            job.state = import_track_states::DONE.to_string();
        });
        self.queue.set_paused(user, true);
        self.likes.keep(
            user,
            &SavedBeside {
                albums: Vec::new(),
                artists: vec!["Artist".to_string()],
            },
        );
        self.likes.look_again_soon(user, self.now());
        self.cache_song(user, "held-song", serde_json::json!({ "id": "held-song" }));
        self.rematch_later(user);
        self.learn_later(user);
        self.mark_dirty(entry.clone());
        self.back_off(&entry);
    }

    /// The stores and caches that still keep something of this person's (tests).
    #[cfg(test)]
    pub(crate) fn held_of(&self, user: &str) -> Vec<&'static str> {
        let listener = to_lower_invariant(user);
        let theirs = |entry: &String| {
            entry
                .split_once('\n')
                .is_some_and(|(owner, _)| eq_ignore_case(owner, user))
        };
        let likes = self
            .likes
            .people_waiting_for_music()
            .iter()
            .any(|name| eq_ignore_case(name, user))
            || self.likes.turn(user, self.now()) != Turn::Give;
        [
            ("lists", self.store.count_of(user) > 0),
            ("queue", !self.queue.snapshot(Some(user)).is_empty()),
            ("paused", self.queue.is_paused(user)),
            ("likes", likes),
            (
                "songs",
                self.songs.lock().keys().any(|(name, _)| *name == listener),
            ),
            (
                "rematch",
                self.rematch.lock().iter().any(|name| eq_ignore_case(name, user)),
            ),
            (
                "learning",
                self.learning.lock().iter().any(|name| eq_ignore_case(name, user)),
            ),
            ("dirty_playlists", self.dirty_playlists.lock().iter().any(theirs)),
            (
                "playlist_retries",
                self.playlist_retries.lock().keys().any(theirs),
            ),
        ]
        .into_iter()
        .filter_map(|(store, holds)| holds.then_some(store))
        .collect()
    }

    fn now(&self) -> DateTime<Utc> {
        self.clock.lock().now()
    }

    /// Every person's lists, for the version check's look at what each song points at.
    pub fn all_lists(&self) -> Vec<super::import_models::ImportList> {
        self.store.all()
    }

    /// Matches a person's lists again from a fresh read of the library: after a file was put
    /// back or replaced, so each song points at the version it names.
    pub async fn rematch(&self, user: &str) {
        self.matcher.forget();
        self.match_and_follow(user).await;
    }

    /// A person's account is gone: their lists give nobody likes any more, so the next person of
    /// that name starts with their own.
    pub fn forget_likes_of(&self, user: &str) {
        if self.store.lists_of(user).iter().any(|list| list.likes) {
            self.store.update_all(user, |list| list.likes = false);
        }
        self.likes.forget_person(user);
    }

    /// Nothing more is fetched for this person, at once: their keeping is paused, their waiting
    /// songs are taken back, and a song of theirs still being fetched is abandoned, so when it
    /// ends it leaves no row and what it wrote is let go of.
    pub fn stop_fetching_for(&self, user: &str) {
        self.queue.set_paused(user, true);
        self.queue.cancel_queued(user, None);
        self.queue.abandon_running(user);
    }

    /// A person's account is gone: their lists, the songs waiting to be kept for them, their
    /// pause and everything held for their lists go, so nothing more is fetched for them and the
    /// next person of that name starts with nothing. A song already downloading for them
    /// finishes. An import of theirs under way finishes first.
    pub async fn forget_person(&self, user: &str) {
        let gate = self.gate(user);
        let _held = gate.lock().await;
        self.forget_likes_of(user);
        self.store.remove_all_of(user);
        self.queue.cancel_queued(user, None);
        self.queue.clear_finished(user);
        self.queue.set_paused(user, false);
        let listener = to_lower_invariant(user);
        let theirs = |entry: &String| {
            entry
                .split_once('\n')
                .is_some_and(|(owner, _)| eq_ignore_case(owner, user))
        };
        self.songs.lock().retain(|(name, _), _| *name != listener);
        self.rematch.lock().retain(|name| !eq_ignore_case(name, user));
        self.learning.lock().retain(|name| !eq_ignore_case(name, user));
        self.dirty_playlists.lock().retain(|entry| !theirs(entry));
        self.playlist_retries.lock().retain(|entry, _| !theirs(entry));
        self.forget_unheld_answers();
    }

    /// How many lists this person has, counted without copying them.
    pub fn list_count(&self, user: &str) -> usize {
        self.store.count_of(user)
    }

    /// The songs of this person's lists that cannot be heard yet: not on this server, in none of
    /// their lists that play from the web (none does for an account set to clean songs only, or
    /// while outside music is off), and not being kept, each once. A song waiting to be
    /// kept still counts while keeping cannot run for them (no songs an hour, copies not saved
    /// on this server, or an account that only saves). None while outside music is off, since
    /// nothing can be done about them then. The one count `me.songsWaiting` and the imports'
    /// totals read.
    pub fn songs_waiting(&self, user: &str) -> usize {
        if !self.settings.current().subsonic.outside_music.shows_outside() || self.store.count_of(user) == 0 {
            return 0;
        }
        let kept = if self.keeps_for(user) {
            self.queue.open_keys_of(user)
        } else {
            HashSet::new()
        };
        self.store
            .count_waiting(user, &kept, self.plays_from_web_for(user))
    }

    fn keeps_for(&self, user: &str) -> bool {
        let settings = self.settings.current();
        outside_saves(&settings).is_ok()
            && settings.imports.effective_songs_per_hour() > 0
            && self
                .family
                .get()
                .is_none_or(|family| !matches!(family.gate.decide(Some(user)), WriteDecision::Refuse { .. }))
    }

    /// The likes imports bring.
    pub fn likes(&self) -> &ImportLikes {
        &self.likes
    }

    pub fn matcher(&self) -> &Arc<ImportMatcher> {
        &self.matcher
    }

    /// How long a library song read for a streaming list is used again.
    const KEEP_SONG_FOR: TimeDelta = TimeDelta::minutes(10);
    /// The most library songs kept for streaming lists across everyone.
    const MOST_SONGS_KEPT: usize = 20_000;

    /// A library song read for this listener's streaming list in the last ten minutes.
    pub fn cached_song(&self, user: &str, id: &str) -> Option<serde_json::Value> {
        let now = self.now();
        self.songs
            .lock()
            .get(&(to_lower_invariant(user), id.to_string()))
            .filter(|(_, at)| now - *at < Self::KEEP_SONG_FOR)
            .map(|(song, _)| song.clone())
    }

    pub fn cache_song(&self, user: &str, id: &str, song: serde_json::Value) {
        let now = self.now();
        let mut songs = self.songs.lock();
        if songs.len() >= Self::MOST_SONGS_KEPT {
            songs.retain(|_, (_, at)| now - *at < Self::KEEP_SONG_FOR);
            if songs.len() >= Self::MOST_SONGS_KEPT {
                songs.clear();
            }
        }
        songs.insert((to_lower_invariant(user), id.to_string()), (song, now));
    }

    /// A heart or rating changed these songs: everyone's kept copy of them is read again.
    pub fn forget_cached_songs(&self, ids: &[String]) {
        let mut songs = self.songs.lock();
        if songs.is_empty() {
            return;
        }
        songs.retain(|(_, id), _| !ids.iter().any(|changed| changed == id));
    }

    pub fn preview_routing(&self, id: &str) -> Option<octo_core::soulseek::SoulseekRouting> {
        self.store.preview_routing(id)
    }

    /// Toggle only the virtual playlist: never starts the trickle or writes to Navidrome.
    pub fn set_streaming(&self, user: &str, id: &str, on: bool) -> ImportActionResult {
        if on && let Some(refused) = self.web_refusal(user) {
            return ImportActionResult::failed(refused);
        }
        if !self
            .store
            .update(user, id, |list| list.stream_without_downloading = on)
        {
            return ImportActionResult::failed("There is no such list.");
        }
        ImportActionResult::ok(if on {
            "Songs from this list that aren't on this server now play from the web."
        } else {
            "Songs not on this server no longer play from this list."
        })
    }

    /// Every matched list of this person's plays its songs not on this server from the web, in
    /// one write. Answers how many lists changed.
    pub fn stream_all(&self, user: &str) -> ImportActionResult {
        if let Some(refused) = self.web_refusal(user) {
            return ImportActionResult::failed(refused);
        }
        let mut ids: Vec<String> = Vec::new();
        let mut unmatched = 0;
        for list in self
            .store
            .lists_of(user)
            .into_iter()
            .filter(|list| !list.stream_without_downloading)
        {
            if list.matched_utc.is_some() {
                ids.push(list.id);
            } else {
                unmatched += 1;
            }
        }
        if ids.is_empty() {
            return if unmatched == 0 {
                ImportActionResult::ok("Every list already plays from the web.")
            } else {
                ImportActionResult::failed(self.lists_not_checked())
            };
        }
        self.store.update_all(user, |list| {
            if ids.contains(&list.id) {
                list.stream_without_downloading = true;
            }
        });
        ImportActionResult::ok(format!(
            "Songs from {} that aren't on this server now play from the web.{}",
            plural(ids.len(), "list", "lists"),
            still_unmatched(unmatched)
        ))
        .with_count(ids.len() as i32)
        .with_lists(ids)
    }

    /// Why songs from the web do not play through imports for this person, if they do not:
    /// outside music is off, or the account hears only clean songs.
    fn web_refusal(&self, user: &str) -> Option<&'static str> {
        if !self.settings.current().subsonic.outside_music.shows_outside() {
            return Some(OUTSIDE_OFF);
        }
        self.clean_only(user).then_some(KID_WEB)
    }

    /// Whether the songs of this person's lists that are not on this server play from the web
    /// for them. New lists start that way.
    pub fn plays_from_web_for(&self, user: &str) -> bool {
        self.web_refusal(user).is_none()
    }

    /// Whether this person hears only clean songs: the songs from the web an import names carry
    /// no explicit mark, so none of them is shown to them.
    pub fn clean_only(&self, user: &str) -> bool {
        self.family
            .get()
            .is_some_and(|family| family.gate.clean_only(user))
    }

    /// Re-read a public link list on the schedule even while neither keeping a Navidrome playlist
    /// nor downloading missing songs.
    pub fn set_auto_refresh(&self, user: &str, id: &str, on: bool) -> ImportActionResult {
        let Some(list) = self.store.get(user, id) else {
            return ImportActionResult::failed("There is no such list.");
        };
        if on && (!import_sources::can_refresh(&list.source) || list.source_ref.is_none()) {
            return ImportActionResult::failed(
                "Only lists imported from a public link can check for updates automatically.",
            );
        }
        self.store.update(user, id, |l| l.auto_refresh = on);
        let hours = self.settings.current().imports.refresh_hours;
        if on {
            if hours <= 0 {
                return ImportActionResult::ok(
                    "Automatic updates are on for this list, though scheduled checks are currently turned off in Import settings.",
                );
            }
            return ImportActionResult::ok(format!(
                "Octo will check this link for updates every {hours} {}.",
                if hours == 1 { "hour" } else { "hours" }
            ));
        }
        if list.keep_playlist || list.get_missing {
            if hours <= 0 {
                return ImportActionResult::ok(
                    "This list no longer updates by itself, and scheduled checks are currently turned off in Import settings.",
                );
            }
            return ImportActionResult::ok(
                "This list no longer updates by itself. It still updates on the schedule while Keep as playlist or Keep copies stays on.",
            );
        }
        ImportActionResult::ok("Stopped checking this link automatically.")
    }

    pub fn streaming_lists(&self, user: &str) -> Vec<ImportList> {
        if user.trim().is_empty() {
            return Vec::new();
        }
        self.store
            .lists_of(user)
            .into_iter()
            .filter(|list| list.stream_without_downloading)
            .collect()
    }

    /// Resolve only this authenticated listener's snapshot, including after a restart.
    pub fn streaming_list(&self, user: &str, playlist_id: &str) -> Option<ImportList> {
        self.streaming_lists(user)
            .into_iter()
            .find(|list| super::import_streaming::playlist_id(list) == playlist_id)
    }

    /// Re-match local copies on read without refreshing the source. Persist only an actual
    /// change, so the playlist's changed time is stable and an app can notice a landed copy.
    pub async fn matched_streaming_list(&self, user: &str, playlist_id: &str) -> Option<ImportList> {
        let mut list = self.streaming_list(user, playlist_id)?;
        let before = list.tracks.clone();
        let landed = self.reread_library.load(Ordering::Relaxed);
        if !self
            .matcher
            .match_streaming_tracks_for(user, &mut list.tracks, landed)
            .await
        {
            // The stored matches answer now; the next pass reads the library and matches again.
            let mut rematch = self.rematch.lock();
            if !rematch.iter().any(|u| eq_ignore_case(u, user)) {
                rematch.push(user.to_string());
            }
            return Some(list);
        }
        if list.tracks != before {
            list.matched_utc = Some(self.now());
            self.store.update(user, &list.id, |saved| {
                // A simultaneous explicit reimport must keep its new snapshot.
                if saved.tracks == before {
                    saved.tracks.clone_from(&list.tracks);
                    saved.matched_utc = list.matched_utc;
                }
            });
        }
        Some(list)
    }

    // =========================================================================================
    // Reading what there is
    // =========================================================================================

    pub fn overview(&self, user: &str) -> ImportOverview {
        let lists = self.store.lists_of(user);
        let jobs = self.jobs(user);
        let trickle = self.trickle_view(user, &jobs);
        let approval = self.approval_for(user);
        let totals = self.totals(user, &lists, &jobs, &trickle, approval.is_some());
        ImportOverview {
            lists: lists.iter().map(|list| summary(list, &jobs)).collect(),
            trickle,
            library_problem: self.matcher.problem(),
            approval,
            refresh_hours: self.settings.current().imports.refresh_hours,
            totals,
        }
    }

    /// Who approves the missing songs of `user` before they are fetched, when someone must, and
    /// when they asked for every list at once, while that ask waits.
    fn approval_for(&self, user: &str) -> Option<ApprovalView> {
        let family = self.family.get()?;
        family.gate.waits_for_approval(user).then(|| ApprovalView {
            needed: true,
            by: family.gate.approver_name(),
            asked_utc: family.requests.upgrade().and_then(|requests| {
                requests
                    .requests_of(user)
                    .into_iter()
                    .filter(|request| {
                        request.kind == RequestKind::Import
                            && request.target == ALL_LISTS
                            && request.state == RequestState::Pending
                    })
                    .map(|request| request.created)
                    .max()
            }),
        })
    }

    /// This person's songs across their lists, each once however many lists hold it: here,
    /// being kept, playing from the web, waiting; how long keeping takes; where copies go.
    fn totals(
        &self,
        user: &str,
        lists: &[ImportList],
        jobs: &IndexMap<String, TrickleJob>,
        trickle: &TrickleView,
        approval: bool,
    ) -> ImportTotals {
        let web = self.plays_from_web_for(user);
        let keeps = self.keeps_for(user);
        let mut songs: HashMap<&str, (bool, bool, bool)> = HashMap::new();
        for list in lists {
            let keep_all_takes_it = !list.gone && list.matched_utc.is_some();
            for track in &list.tracks {
                let song = songs.entry(track.key.as_str()).or_default();
                song.0 |= track.library_id.is_some();
                song.1 |= list.stream_without_downloading;
                song.2 |= keep_all_takes_it;
            }
        }
        let (mut on_server, mut plays_from_web, mut saving) = (0, 0, 0);
        let mut missing: Vec<&str> = Vec::new();
        for (key, (here, streams, keep_all_takes_it)) in &songs {
            if !*here && *keep_all_takes_it {
                missing.push(*key);
            }
            let state = jobs.get(*key).map(|job| job.state.as_str());
            if *here || state == Some(import_track_states::DONE) {
                on_server += 1;
            } else if keeps && state.is_some_and(import_track_states::open) {
                saving += 1;
            } else if web && *streams {
                plays_from_web += 1;
            }
        }
        let waiting = self.songs_waiting(user);
        let space = self.keep_space(user);
        let room_for = space.room_for();
        let held = self.keeping_held(user, &trickle.state);
        let eta = |songs: usize| {
            if held {
                None
            } else {
                self.eta_hours(user, songs, trickle.per_hour)
            }
        };
        let (keepable, no_copy) = self.queue.keepable_of(user, missing);
        ImportTotals {
            on_server,
            plays_from_web,
            waiting,
            saving,
            keepable,
            no_copy,
            eta_hours_if_all: if approval {
                None
            } else {
                eta(room_for.map_or(keepable, |room| keepable.min(room)) + saving)
            },
            eta_hours_left: eta(saving),
            destination: if space.own { "own" } else { "shared" }.to_string(),
            space_used_bytes: space.used_bytes,
            space_limit_bytes: space.limit_bytes,
            room_for,
        }
    }

    /// Where this person's kept copies go and how much room their own space has.
    fn keep_space(&self, user: &str) -> KeepSpace {
        self.family
            .get()
            .map_or_else(KeepSpace::shared, |family| family.gate.keep_space(user))
    }

    /// Whether keeping cannot move for this person now, so no wait can be told: nothing is kept
    /// for them, they paused it, or the trickle is off or waits on something outside Octo.
    fn keeping_held(&self, user: &str, state: &str) -> bool {
        !self.keeps_for(user)
            || self.queue.is_paused(user)
            || matches!(
                state,
                trickle_states::OFF | trickle_states::PAUSED | trickle_states::SAVES_OFF
            )
            || state.starts_with("waitingFor")
    }

    /// Hours until `songs` more of this person's are kept at `per_hour`: people take turns, so
    /// everyone else who has not paused gets up to as many songs in between. None while nothing
    /// is to be kept or nothing is kept an hour.
    fn eta_hours(&self, user: &str, songs: usize, per_hour: i32) -> Option<i64> {
        let per_hour = usize::try_from(per_hour).ok().filter(|n| *n > 0)?;
        if songs == 0 {
            return None;
        }
        let others: usize = self
            .queue
            .queued_by_owner()
            .into_iter()
            .filter(|(owner, _)| !eq_ignore_case(owner, user))
            .map(|(_, queued)| queued.min(songs))
            .sum();
        i64::try_from((songs + others).div_ceil(per_hour)).ok()
    }

    /// How many hours the songs being kept for this person take now, as an answer tells it.
    fn eta_left(&self, user: &str) -> Option<i64> {
        let status = self.trickle.status_for(user);
        if self.keeping_held(user, status.state) {
            return None;
        }
        self.eta_hours(user, self.queue.open_keys_of(user).len(), status.per_hour)
    }

    /// Where people can bring their music from, for the apps and pages.
    pub fn services(&self) -> ImportServices {
        ImportServices::new()
    }

    pub fn detail(&self, user: &str, id: &str) -> Option<ListDetail> {
        let list = self.store.get(user, id)?;
        let jobs = self.jobs(user);
        let rows = self.rows();
        let previews = !self.clean_only(user);
        Some(ListDetail {
            list: summary(&list, &jobs),
            tracks: list
                .tracks
                .iter()
                .map(|track| {
                    let song_id = song_id(track, list.stream_without_downloading, previews);
                    track_view(track, &jobs, &rows, song_id)
                })
                .collect(),
        })
    }

    /// One person's jobs by song, oldest first.
    fn jobs(&self, user: &str) -> IndexMap<String, TrickleJob> {
        let mut jobs = IndexMap::new();
        for job in self.queue.snapshot(Some(user)) {
            jobs.entry(job.key.clone()).or_insert(job);
        }
        jobs
    }

    fn rows(&self) -> HashMap<String, AcquisitionSnapshot> {
        let mut rows = HashMap::new();
        for row in self.tracker.as_ref().map(|t| t.all()).unwrap_or_default() {
            rows.entry(ordinal_ignore_case_key(&key_of(&row.provider, &row.external_id)))
                .or_insert(row);
        }
        rows
    }

    fn trickle_view(&self, user: &str, jobs: &IndexMap<String, TrickleJob>) -> TrickleView {
        let status = self.trickle.status_for(user);
        let rows = self.rows();
        let all: Vec<&TrickleJob> = jobs.values().collect();
        let count = |state: &str| all.iter().filter(|job| job.state == state).count() as i32;
        // MaxBy: the first of the latest.
        let mut current: Option<&TrickleJob> = None;
        for job in all
            .iter()
            .filter(|job| job.state == import_track_states::DOWNLOADING)
        {
            if current.is_none_or(|c| job.started_utc > c.started_utc) {
                current = Some(job);
            }
        }
        let current = current.map(|job| job_view(job, &rows));
        let mut recent: Vec<&&TrickleJob> = all
            .iter()
            .filter(|job| !import_track_states::open(&job.state))
            .collect();
        recent.sort_by_key(|job| std::cmp::Reverse(job.updated_utc));
        let next = all
            .iter()
            .filter(|job| job.state == import_track_states::QUEUED)
            .take(5)
            .map(|job| job_view(job, &rows))
            .collect();
        TrickleView {
            state: status.state.to_string(),
            label: super::trickle_worker::trickle_states::label(
                status.state,
                count(import_track_states::DOWNLOADING) > 0,
            )
            .to_string(),
            next_utc: status.next_utc,
            per_hour: status.per_hour,
            queued: count(import_track_states::QUEUED),
            downloading: count(import_track_states::DOWNLOADING),
            done: count(import_track_states::DONE),
            not_found: count(import_track_states::NOT_FOUND),
            skipped: count(import_track_states::SKIPPED),
            current,
            recent: recent
                .into_iter()
                .take(20)
                .map(|job| job_view(job, &rows))
                .collect(),
            next,
        }
    }

    // =========================================================================================
    // Adding lists
    // =========================================================================================

    /// A public Spotify or YouTube / YouTube Music playlist (or Spotify album), by its link. No
    /// sign-in needed. `Err` when the link could not be read for a reason other than a clear
    /// refusal from the source.
    pub async fn add_link(&self, user: &str, link: &str) -> anyhow::Result<ImportActionResult> {
        self.add_link_with_lane(user, link, false).await
    }

    async fn add_link_with_lane(
        &self,
        user: &str,
        link: &str,
        background: bool,
    ) -> anyhow::Result<ImportActionResult> {
        if let Some((kind, id)) = SpotifyLinkReader::parse(Some(link)) {
            // Read the remote page before locking the per-user gate so a slow network read never
            // blocks other actions for this user.
            let list_id = format!("link-{kind}-{id}");
            let known = self
                .store
                .get(user, &list_id)
                .map(|list| list.tracks)
                .unwrap_or_default();
            let read = match self.links.read_again(link, &known).await {
                Ok(read) => read,
                Err(e) => {
                    return match e.downcast_ref::<SpotifyException>() {
                        Some(refused) => Ok(ImportActionResult::failed(refused.message.clone())),
                        None => Err(e),
                    };
                }
            };
            let gate = self.gate(user);
            let _held = gate.lock().await;
            let held = self.store.get(user, &list_id).map_or(0, |list| list.tracks.len());
            if matches!(read.shortfall, Some(Shortfall::Stopped { .. })) && read.tracks.len() < held {
                let note = format!(
                    "Spotify showed Octo only {} songs this time, so Octo kept the {held} it read before. Use Read again later to bring the list up to date.",
                    read.tracks.len()
                );
                let now = self.now();
                self.store.update(user, &list_id, |list| {
                    list.read_utc = now;
                    list.partial = Some(note.clone());
                });
                self.match_and_follow(user).await;
                return Ok(ImportActionResult::ok(note)
                    .with_list(Some(list_id))
                    .with_count(held as i32));
            }
            if let Some(full) = self.room_for(user, &[(list_id.clone(), read.tracks.len())]) {
                return Ok(ImportActionResult::failed(full));
            }
            let count = read.tracks.len();
            let partial = read.missing_note("Use Read again later");
            self.store.save(ImportList {
                id: list_id.clone(),
                owner: user.to_string(),
                name: read.name.clone(),
                source: import_sources::LINK.to_string(),
                source_ref: Some(format!("https://open.spotify.com/{kind}/{id}")),
                image_url: read.image_url.clone(),
                total: count as i32,
                tracks: read.tracks,
                read_utc: self.now(),
                partial,
                stream_without_downloading: self.plays_from_web_for(user),
                ..Default::default()
            });
            self.forget_unheld_answers();
            self.match_and_follow(user).await;
            return Ok(ImportActionResult::ok(format!(
                "Added {}, {}.",
                read.name,
                plural(count, "song", "songs")
            ))
            .with_lists(vec![list_id.clone()])
            .with_list(Some(list_id))
            .with_count(count as i32));
        }

        if let Some(parsed) = YouTubeLinkReader::parse(Some(link)) {
            let Some(youtube) = &self.youtube_links else {
                return Ok(ImportActionResult::failed(
                    "The YouTube shim is not configured, so Octo cannot read YouTube playlists by link.",
                ));
            };
            // Read from yt-dlp-shim before taking the per-user gate.
            let read = match youtube.read_with_lane(link, background).await {
                Ok(read) => read,
                Err(e) => {
                    return match e.downcast_ref::<YouTubeLinkException>() {
                        Some(refused) => Ok(ImportActionResult::failed(refused.message.clone())),
                        None => Err(e),
                    };
                }
            };
            let gate = self.gate(user);
            let _held = gate.lock().await;
            let list_id = format!("link-youtube-{}", parsed.id);
            if let Some(full) = self.room_for(user, &[(list_id.clone(), read.tracks.len())]) {
                return Ok(ImportActionResult::failed(full));
            }
            let count = read.tracks.len();
            let mut notes = Vec::new();
            if read.capped {
                if read.total > count {
                    notes.push(format!(
                        "Read the first {count} of {} songs before reaching the limit.",
                        read.total
                    ));
                } else {
                    notes.push(format!("Read the first {count} songs before reaching the limit."));
                }
            }
            if read.skipped > 0 {
                notes.push(format!(
                    "{} unavailable {} could not be read.",
                    read.skipped,
                    if read.skipped == 1 { "video" } else { "videos" }
                ));
            }
            let partial = (!notes.is_empty()).then(|| notes.join(" "));
            self.store.save(ImportList {
                id: list_id.clone(),
                owner: user.to_string(),
                name: read.name.clone(),
                source: import_sources::LINK.to_string(),
                source_ref: Some(read.canonical_url),
                by: read.by,
                image_url: read.image_url,
                total: count as i32,
                tracks: read.tracks,
                read_utc: self.now(),
                partial,
                stream_without_downloading: self.plays_from_web_for(user),
                ..Default::default()
            });
            self.forget_unheld_answers();
            self.match_and_follow(user).await;
            return Ok(ImportActionResult::ok(format!(
                "Added {}, {}.",
                read.name,
                plural(count, "song", "songs")
            ))
            .with_lists(vec![list_id.clone()])
            .with_list(Some(list_id))
            .with_count(count as i32));
        }

        Ok(ImportActionResult::failed(
            "That is not a link to a Spotify or YouTube playlist.",
        ))
    }

    /// The lists in an exported file: CSV, Spotify's data export (JSON), its zip, or a plain list
    /// of one song a line, read whichever way round names more of the person's library.
    pub async fn add_file(&self, user: &str, file_name: &str, content: &[u8]) -> ImportActionResult {
        let lists = match ImportFileReader::read_parts(file_name, content) {
            Ok(FileRead::Lists(lists)) => lists,
            Ok(FileRead::Text(lines)) => self.oriented(user, lines).await,
            Err(e) => {
                // Octo's own words for a file it refuses; a parser's are cut to their first
                // plain sentence.
                let words = match &e {
                    FileReadError::Format(message) => message.clone(),
                    other => format!(
                        "{}.",
                        user_safe(Some(&other.to_string()))
                            .unwrap_or_else(|| "it is not a file Octo knows".to_string())
                    ),
                };
                return ImportActionResult::failed(format!("Octo could not read that file: {words}"));
            }
        };
        let beside = SavedBeside::read(file_name, content);
        if lists.is_empty() {
            return ImportActionResult::failed(
                "That file held no songs Octo could read. It needs a title and an artist for each song.",
            );
        }
        self.likes.keep(user, &beside);
        let source_ref = file_name.rsplit('/').next().unwrap_or(file_name).to_string();
        self.save_file_lists(user, &source_ref, lists).await
    }

    /// The name a pasted list gets when it is given none.
    pub const PASTED_LIST: &str = "Pasted list";

    /// A pasted list, one song a line, read whichever way round names more of the person's
    /// library. Kept as a list named `name`, like a file of that name.
    pub async fn add_text(&self, user: &str, name: Option<&str>, text: &str) -> ImportActionResult {
        let name = name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(Self::PASTED_LIST);
        if text.len() as u64 > ImportFileReader::MAX_BYTES {
            return ImportActionResult::failed(
                "That is more text than Octo reads at once. Split it into smaller lists.",
            );
        }
        let lines = match text_list::read_lines(name, text) {
            Ok(lines) => lines,
            Err(e) => return ImportActionResult::failed(e.to_string()),
        };
        let lists = self.oriented(user, lines).await;
        if lists.is_empty() {
            return ImportActionResult::failed(text_list::NO_SONGS);
        }
        self.save_file_lists(user, name, lists).await
    }

    /// A plain list's lines read the way round that names more of `user`'s library.
    async fn oriented(&self, user: &str, lists: Vec<TextList>) -> Vec<FileList> {
        let sample: Vec<TextLine> = lists
            .iter()
            .flat_map(|list| list.lines.iter())
            .filter(|line| line.right.is_some())
            .take(text_list::ORIENTATION_SAMPLE)
            .cloned()
            .collect();
        let orientation = self.matcher.orientation_for(user, &sample).await;
        text_list::to_file_lists(lists, orientation)
    }

    /// Keeps lists read from a file or pasted text, each by its name, and matches them.
    async fn save_file_lists(
        &self,
        user: &str,
        source_ref: &str,
        lists: Vec<FileList>,
    ) -> ImportActionResult {
        let gate = self.gate(user);
        let _held = gate.lock().await;
        let incoming: Vec<(String, usize)> = lists
            .iter()
            .map(|list| (format!("file-{}", hash(&list.name)), list.tracks.len()))
            .collect();
        if let Some(full) = self.room_for(user, &incoming) {
            return ImportActionResult::failed(full);
        }
        let mut first: Option<String> = None;
        let mut ids: Vec<String> = Vec::new();
        let source_ref = source_ref.to_string();
        let songs: usize = lists.iter().map(|list| list.tracks.len()).sum();
        let count = lists.len();
        let first_name = lists[0].name.clone();
        let streams = self.plays_from_web_for(user);
        let mut liked: Vec<String> = Vec::new();
        for list in lists {
            // By name, so a newer export of the same playlist updates it rather than adding a second.
            let id = format!("file-{}", hash(&list.name));
            first.get_or_insert_with(|| id.clone());
            if !ids.contains(&id) {
                ids.push(id.clone());
            }
            let likes = is_likes_list(&list.name);
            if likes {
                liked.push(id.clone());
            }
            self.store.save(ImportList {
                likes,
                id,
                owner: user.to_string(),
                name: list.name,
                source: import_sources::FILE.to_string(),
                source_ref: Some(source_ref.clone()),
                total: list.tracks.len() as i32,
                tracks: list.tracks,
                read_utc: self.now(),
                stream_without_downloading: streams,
                ..Default::default()
            });
        }
        self.forget_unheld_answers();
        self.match_and_follow(user).await;
        let song_count = plural(songs, "song", "songs");
        let added = if count == 1 {
            format!("Added {first_name}, {song_count}.")
        } else {
            format!("Added {count} lists, {song_count}.")
        };
        let landed = self.landed_words(user, &ids, streams);
        let favorites = self.favorites_note(user, &liked);
        ImportActionResult::ok(added + &landed + &favorites)
            .with_list(first)
            .with_count(songs as i32)
            .with_lists(ids)
    }

    /// What an imported Liked Songs list does for the person's favorites, after the words that it
    /// was added; nothing when it was no such list.
    fn favorites_note(&self, user: &str, liked: &[String]) -> String {
        let lists: Vec<ImportList> = liked.iter().filter_map(|id| self.store.get(user, id)).collect();
        let songs = ImportLikes::songs_of(&lists);
        let (total, have) = (
            songs.len(),
            songs.iter().filter(|song| song.library_id.is_some()).count(),
        );
        if total == 0 {
            return String::new();
        }
        if have == 0 {
            return " Each one joins your favorites once it is in your library.".to_string();
        }
        let which = match have {
            1 if total == 1 => "It".to_string(),
            _ if have == total => "They".to_string(),
            _ => format!("The {have} in your library"),
        };
        let goes = if have == 1 { "goes" } else { "go" };
        let when = if self.likes.can_give(user) {
            " now".to_string()
        } else {
            format!(" the next time {user} opens a music app connected to Octo")
        };
        let rest = if have == total {
            String::new()
        } else {
            ", and the rest join them once they arrive".to_string()
        };
        format!(" {which} {goes} into your favorites{when}{rest}.")
    }

    /// The songs of the lists just brought in, each once: how many are on this server, and how
    /// many play from the web or are not here yet (not here, and the Off words, while outside
    /// music is off, since nothing will come). Nothing while one of the lists waits for its first
    /// match, or when every song is here.
    fn landed_words(&self, user: &str, ids: &[String], previews: bool) -> String {
        let lists: Vec<ImportList> = ids.iter().filter_map(|id| self.store.get(user, id)).collect();
        if lists.iter().any(|list| list.matched_utc.is_none()) {
            return String::new();
        }
        let mut here: HashSet<&str> = HashSet::new();
        let mut web: HashSet<&str> = HashSet::new();
        let mut not_here: HashSet<&str> = HashSet::new();
        for list in &lists {
            for track in &list.tracks {
                if track.library_id.is_some() {
                    here.insert(&track.key);
                } else if previews && list.stream_without_downloading {
                    web.insert(&track.key);
                } else {
                    not_here.insert(&track.key);
                }
            }
        }
        web.retain(|key| !here.contains(key));
        not_here.retain(|key| !here.contains(key) && !web.contains(key));
        if web.is_empty() && not_here.is_empty() {
            return String::new();
        }
        let outside = self.settings.current().subsonic.outside_music.shows_outside();
        let parts: Vec<String> = [
            (here.len(), "on this server"),
            (
                web.len(),
                if web.len() == 1 {
                    "plays from the web"
                } else {
                    "play from the web"
                },
            ),
            (
                not_here.len(),
                if outside {
                    "not on this server yet"
                } else {
                    "not on this server"
                },
            ),
        ]
        .into_iter()
        .filter(|(songs, _)| *songs > 0)
        .map(|(songs, words)| format!("{} {words}", grouped(songs as u64)))
        .collect();
        if outside {
            format!(" {}.", parts.join(" · "))
        } else {
            format!(" {}. {OUTSIDE_OFF}", parts.join(" · "))
        }
    }

    /// Why these lists would not fit beside the person's others, or None. A list that takes the
    /// place of one with the same id counts once.
    fn room_for(&self, user: &str, incoming: &[(String, usize)]) -> Option<String> {
        let mut ids: Vec<&str> = Vec::new();
        for (id, _) in incoming {
            if !ids.contains(&id.as_str()) {
                ids.push(id);
            }
        }
        let kept: Vec<ImportList> = self
            .store
            .lists_of(user)
            .into_iter()
            .filter(|list| !ids.contains(&list.id.as_str()))
            .collect();
        if kept.len() + ids.len() > Self::MAX_LISTS {
            return Some(format!(
                "That would make more than {} lists, the most Octo keeps for one person. Remove some first.",
                Self::MAX_LISTS
            ));
        }
        let songs: usize = kept.iter().map(|list| list.tracks.len()).sum::<usize>()
            + incoming.iter().map(|(_, n)| n).sum::<usize>();
        if songs > Self::MAX_SONGS {
            return Some(
                "That would make more than 250,000 songs across your lists, the most Octo keeps for one person. Remove some first."
                    .to_string(),
            );
        }
        None
    }

    /// Reads one list again from where it came from: the page for a link. Any other list is
    /// matched against the library again.
    pub async fn refresh(self: &Arc<Self>, user: &str, id: &str) -> anyhow::Result<ImportActionResult> {
        let Some(list) = self.store.get(user, id) else {
            return Ok(ImportActionResult::failed("There is no such list."));
        };
        match list.source.as_str() {
            import_sources::LINK if list.source_ref.is_some() => {
                self.add_link(user, list.source_ref.as_deref().unwrap_or_default())
                    .await
            }
            _ => {
                let gate = self.gate(user);
                let _held = gate.lock().await;
                self.match_and_follow(user).await;
                Ok(ImportActionResult::ok("Matched against your library again."))
            }
        }
    }

    // =========================================================================================
    // What to do with a list
    // =========================================================================================

    /// Keep the list as a Navidrome playlist, or stop. Stopping leaves the playlist where it is.
    pub async fn set_playlist(&self, user: &str, id: &str, on: bool) -> ImportActionResult {
        if !self.store.update(user, id, |list| list.keep_playlist = on) {
            return ImportActionResult::failed("There is no such list.");
        }
        if !on {
            return ImportActionResult::ok(
                "Octo no longer changes this playlist. It stays in Navidrome as it is.",
            );
        }
        self.write_playlist(user, id).await.unwrap_or_else(|| {
            ImportActionResult::failed(
                "Navidrome could not be reached to make the playlist. Octo tries again shortly.",
            )
        })
    }

    /// Gives imports Family's write gate and requests. Once only.
    pub fn use_family(&self, family: ImportFamily) {
        let _ = self.family.set(family);
    }

    /// What a list's missing songs do for `user`: fetch (everyone outside the family, members
    /// who add songs at once, and a list an approver said yes to), become one request for the
    /// list, or nothing (an account that only saves songs).
    fn list_write(&self, user: &str, list: &ImportList) -> ListWrite {
        if let Err(refused) = outside_saves(&self.settings.current()) {
            return ListWrite::Refuse(refused.words().to_string());
        }
        let Some(family) = self.family.get() else {
            return ListWrite::Fetch;
        };
        match family.gate.decide(Some(user)) {
            WriteDecision::Shared | WriteDecision::Member(_) => ListWrite::Fetch,
            WriteDecision::Request { .. } if list.family_approved => ListWrite::Fetch,
            WriteDecision::Request { full, .. } => ListWrite::Ask(full),
            WriteDecision::Refuse { message, .. } => ListWrite::Refuse(message),
        }
    }

    /// One request for a whole list's missing songs.
    fn ask_for_list(&self, user: &str, list: &ImportList, full: Option<String>) -> ImportActionResult {
        let Some(requests) = self.family.get().and_then(|f| f.requests.upgrade()) else {
            return ImportActionResult::failed("Requests are not running.");
        };
        let facts = RequestFacts {
            title: list.name.clone(),
            artist: list.by.clone().unwrap_or_default(),
            album: String::new(),
            cover_art: list.image_url.clone().unwrap_or_default(),
        };
        match requests.create_import(user, &list.id, facts) {
            Ok(_) => ImportActionResult::ok(match full {
                Some(full) => format!("{full}. {LIST_ASKED}"),
                None => LIST_ASKED.to_string(),
            })
            .with_list(Some(list.id.clone())),
            Err(e) => ImportActionResult::failed(e.message),
        }
    }

    /// An approver said yes to a family member's list: it fetches its missing songs, and every
    /// song added to it later, like anyone's. [`ALL_LISTS`] is a yes to every list at once.
    pub fn approve_family_list(&self, user: &str, id: &str) -> ImportActionResult {
        if id == ALL_LISTS {
            return self.approve_all_lists(user);
        }
        if self.store.get(user, id).is_none() {
            return ImportActionResult::failed("That list is gone.");
        }
        self.store.update(user, id, |l| l.family_approved = true);
        self.set_get_missing(user, id, true)
    }

    /// Fetch the list's missing songs, and every song added to it later, or stop. Nothing is
    /// queued or asked while this server keeps no songs an hour, as for every list at once.
    pub fn set_get_missing(&self, user: &str, id: &str, on: bool) -> ImportActionResult {
        let Some(list) = self.store.get(user, id) else {
            return ImportActionResult::failed("There is no such list.");
        };
        if on && let Some(off) = self.keeping_off_now(user) {
            return ImportActionResult::failed(off);
        }
        if on {
            match self.list_write(user, &list) {
                ListWrite::Fetch => {}
                ListWrite::Ask(full) => return self.ask_for_list(user, &list, full),
                ListWrite::Refuse(message) => return ImportActionResult::failed(message),
            }
        }
        // Never on a guess: a list nobody could match against the library would fetch songs
        // already there.
        if on && list.matched_utc.is_none() {
            return ImportActionResult::failed(self.matcher.problem().unwrap_or_else(|| {
                "Octo has not checked this list against your library yet. Try again in a moment.".to_string()
            }));
        }
        self.store.update(user, id, |l| l.get_missing = on);
        if on {
            let queued = self.queue.add(
                user,
                list.tracks.iter().filter(|track| track.library_id.is_none()),
            );
            return ImportActionResult::ok(self.keeping_words(queued)).with_count(queued);
        }
        // Songs still waiting that no other fetching list wants go back out of the queue.
        let wanted: Vec<String> = self
            .store
            .lists_of(user)
            .into_iter()
            .filter(|l| l.get_missing)
            .flat_map(|l| l.tracks.into_iter().map(|t| t.key))
            .collect();
        let keys: Vec<String> = list
            .tracks
            .iter()
            .map(|t| t.key.clone())
            .filter(|key| !wanted.contains(key))
            .collect();
        let cancelled = self.queue.cancel_queued(user, Some(&keys));
        if cancelled == 0 {
            ImportActionResult::ok("Stopped keeping copies for this list.")
        } else {
            ImportActionResult::ok(format!(
                "Stopped keeping copies for this list; {cancelled} waiting {} taken back.",
                if cancelled == 1 { "song was" } else { "songs were" }
            ))
            .with_count(cancelled)
        }
    }

    /// Keep copies of the songs not on this server in every list of this person's that misses
    /// some, in one go, or stop keeping any. A list nobody has matched against the library yet
    /// waits; a member whose copies wait for an approver asks once for all of them. Nothing is
    /// queued or asked while this server keeps no songs an hour.
    pub fn set_get_missing_all(&self, user: &str, on: bool) -> ImportActionResult {
        if !on {
            return self.stop_keeping_all(user);
        }
        if let Some(off) = self.keeping_off_now(user) {
            return ImportActionResult::failed(off);
        }
        let lists: Vec<ImportList> = self
            .store
            .lists_of(user)
            .into_iter()
            .filter(|list| !list.gone && list.tracks.iter().any(|track| track.library_id.is_none()))
            .collect();
        let unmatched = lists.iter().filter(|list| list.matched_utc.is_none()).count();
        if unmatched > 0 && unmatched == lists.len() {
            return ImportActionResult::failed(self.lists_not_checked());
        }
        let mut fetch: Vec<&ImportList> = Vec::new();
        let mut ask: Vec<&ImportList> = Vec::new();
        let mut full: Option<String> = None;
        for list in lists.iter().filter(|list| list.matched_utc.is_some()) {
            match self.list_write(user, list) {
                ListWrite::Fetch => fetch.push(list),
                ListWrite::Ask(why) => {
                    full = full.or(why);
                    ask.push(list);
                }
                ListWrite::Refuse(message) => return ImportActionResult::failed(message),
            }
        }
        let asked = (!ask.is_empty()).then(|| self.ask_for_all(user, &ask, full));
        if fetch.is_empty() {
            return match asked {
                Some(answer) => answer,
                None => ImportActionResult::ok(self.keeping_words(0) + &still_unmatched(unmatched)),
            };
        }
        let ids: Vec<String> = fetch.iter().map(|list| list.id.clone()).collect();
        self.store.update_all(user, |list| {
            if ids.contains(&list.id) {
                list.get_missing = true;
            }
        });
        let queued = self.queue.add(
            user,
            fetch
                .iter()
                .flat_map(|list| list.tracks.iter())
                .filter(|track| track.library_id.is_none()),
        );
        let words = match asked {
            Some(answer) if queued == 0 => answer.message,
            Some(answer) => format!("{} {}", self.keeping_words(queued), answer.message),
            None => self.keeping_words(queued),
        };
        ImportActionResult::ok(words + &still_unmatched(unmatched))
            .with_count(queued)
            .with_lists(ids)
            .with_eta(self.eta_left(user))
    }

    /// Stop keeping copies for every list: each list's switch goes off in one write, the waiting
    /// songs those lists held are taken back, and an ask for every list that still waits is taken
    /// back too. Songs a move brought or picked one by one keep waiting; a song already
    /// downloading finishes.
    fn stop_keeping_all(&self, user: &str) -> ImportActionResult {
        let keeping: Vec<ImportList> = self
            .store
            .lists_of(user)
            .into_iter()
            .filter(|list| list.get_missing)
            .collect();
        if !keeping.is_empty() {
            self.store.update_all(user, |list| list.get_missing = false);
        }
        let mut held: Vec<String> = keeping
            .into_iter()
            .flat_map(|list| list.tracks.into_iter().map(|track| track.key))
            .collect();
        held.sort_unstable();
        held.dedup();
        let cancelled = self.queue.cancel_queued(user, Some(&held));
        let withdrawn = if self.withdraw_all_lists_ask(user) {
            " Your ask for copies was taken back."
        } else {
            ""
        };
        if cancelled <= 0 {
            return ImportActionResult::ok(format!("Stopped keeping copies.{withdrawn}"));
        }
        ImportActionResult::ok(format!(
            "Stopped. {} waiting {} taken back.{withdrawn}",
            grouped(u64::from(cancelled.unsigned_abs())),
            if cancelled == 1 { "song was" } else { "songs were" }
        ))
        .with_count(cancelled)
    }

    /// One request for the songs not on this server in every list of `lists`: one weekly slot
    /// and one notification however many lists there are.
    fn ask_for_all(&self, user: &str, lists: &[&ImportList], full: Option<String>) -> ImportActionResult {
        let Some(requests) = self.family.get().and_then(|f| f.requests.upgrade()) else {
            return ImportActionResult::failed("Requests are not running.");
        };
        let songs: HashSet<&str> = lists
            .iter()
            .flat_map(|list| list.tracks.iter())
            .filter(|track| track.library_id.is_none())
            .map(|track| track.key.as_str())
            .collect();
        let facts = RequestFacts {
            title: format!(
                "{} from {}",
                plural(songs.len(), "song", "songs"),
                plural(lists.len(), "list", "lists")
            ),
            ..Default::default()
        };
        match requests.create_import(user, ALL_LISTS, facts) {
            Ok(_) => ImportActionResult::ok(match full {
                Some(full) => format!("{full}. {ALL_ASKED}"),
                None => ALL_ASKED.to_string(),
            })
            .with_lists(lists.iter().map(|list| list.id.clone()).collect()),
            Err(e) => ImportActionResult::failed(e.message),
        }
    }

    /// An approver said yes to a member's ask for every list: each matched list that misses
    /// songs keeps them from now on, like anyone's. A list brought in later asks again.
    fn approve_all_lists(&self, user: &str) -> ImportActionResult {
        let ids: Vec<String> = self
            .store
            .lists_of(user)
            .into_iter()
            .filter(|list| {
                !list.gone
                    && list.matched_utc.is_some()
                    && list.tracks.iter().any(|track| track.library_id.is_none())
            })
            .map(|list| list.id)
            .collect();
        if ids.is_empty() {
            return ImportActionResult::ok(self.keeping_words(0));
        }
        self.store.update_all(user, |list| {
            if ids.contains(&list.id) {
                list.family_approved = true;
            }
        });
        self.set_get_missing_all(user, true)
    }

    /// What keeping `queued` more songs says.
    fn keeping_words(&self, queued: i32) -> String {
        match usize::try_from(queued) {
            Ok(songs) if songs > 0 => format!(
                "Octo will keep {} here, up to {} an hour.",
                plural(songs, "song", "songs"),
                self.settings.current().imports.effective_songs_per_hour()
            ),
            _ => "Nothing new to keep: every song is on this server or already waiting.".to_string(),
        }
    }

    /// What keeping one list or every list answers while copies can be saved but this server
    /// keeps no songs an hour; None while keeping can run. A server that saves no copies answers
    /// with its own refusal elsewhere.
    fn keeping_off_now(&self, user: &str) -> Option<String> {
        let settings = self.settings.current();
        (outside_saves(&settings).is_ok() && settings.imports.effective_songs_per_hour() == 0)
            .then(|| self.keeping_off(user))
    }

    /// What keeping says while this server keeps no songs an hour: the songs still play from the
    /// web where they play for this person, and a family member is told who can turn it on.
    fn keeping_off(&self, user: &str) -> String {
        let words = if self.plays_from_web_for(user) {
            format!("{KEEPING_OFF}, so songs play from the web only.")
        } else {
            format!("{KEEPING_OFF}.")
        };
        match self
            .family
            .get()
            .filter(|family| family.gate.is_member(Some(user)))
        {
            Some(family) => format!("{words} Ask {} to turn it on.", family.gate.approver_name()),
            None => words,
        }
    }

    /// Why nothing was done for lists nobody has matched against the library yet.
    fn lists_not_checked(&self) -> String {
        self.matcher
            .problem()
            .unwrap_or_else(|| LISTS_NOT_CHECKED.to_string())
    }

    /// Takes back this person's ask for every list while it still waits; true when one was.
    fn withdraw_all_lists_ask(&self, user: &str) -> bool {
        let Some(requests) = self.family.get().and_then(|family| family.requests.upgrade()) else {
            return false;
        };
        let mut withdrawn = false;
        for request in requests.requests_of(user).into_iter().filter(|request| {
            request.kind == RequestKind::Import
                && request.target == ALL_LISTS
                && request.state == RequestState::Pending
        }) {
            withdrawn |= requests.cancel(&request.id, user).is_ok();
        }
        withdrawn
    }

    /// Queue chosen songs of a list, whether or not the list fetches the rest.
    pub fn get_songs(&self, user: &str, id: &str, keys: &[String]) -> ImportActionResult {
        let Some(list) = self.store.get(user, id) else {
            return ImportActionResult::failed("There is no such list.");
        };
        match self.list_write(user, &list) {
            ListWrite::Fetch => {}
            ListWrite::Ask(full) => return self.ask_for_list(user, &list, full),
            ListWrite::Refuse(message) => return ImportActionResult::failed(message),
        }
        let songs: Vec<&ImportTrack> = list
            .tracks
            .iter()
            .filter(|track| track.library_id.is_none() && keys.contains(&track.key))
            .collect();
        let chosen: Vec<&str> = songs.iter().map(|song| song.key.as_str()).collect();
        self.queue.retry(user, &chosen);
        let queued = self.queue.add(user, songs.iter().copied());
        ImportActionResult::ok(format!(
            "Queued {} {}.",
            songs.len(),
            if songs.len() == 1 { "song" } else { "songs" }
        ))
        .with_count(queued)
    }

    pub fn remove(&self, user: &str, id: &str) -> ImportActionResult {
        let Some(list) = self.store.get(user, id) else {
            return ImportActionResult::failed("There is no such list.");
        };
        if list.get_missing {
            self.set_get_missing(user, id, false);
        }
        self.store.remove(user, id);
        if list.likes && !self.store.lists_of(user).iter().any(|list| list.likes) {
            self.likes.stop_waiting(user);
        }
        self.forget_unheld_answers();
        ImportActionResult::ok(if list.playlist_id.is_none() {
            format!("Removed {}.", list.name)
        } else {
            format!(
                "Removed {}. Its playlist stays in Navidrome; delete it there if you no longer want it.",
                list.name
            )
        })
    }

    // ---- The trickle -------------------------------------------------------------------------

    pub fn pause(&self, user: &str, paused: bool) -> ImportActionResult {
        if !paused && let Err(refused) = outside_saves(&self.settings.current()) {
            return ImportActionResult::failed(refused.words());
        }
        self.queue.set_paused(user, paused);
        ImportActionResult::ok(if paused {
            "Paused. A song already running finishes."
        } else {
            "Going again."
        })
    }

    /// Every import song no source had, for every owner (Wanted and Needs attention list them).
    pub fn not_found_all(&self) -> Vec<TrickleJob> {
        self.queue
            .snapshot(None)
            .into_iter()
            .filter(|job| job.state == import_track_states::NOT_FOUND)
            .collect()
    }

    pub fn retry(&self, user: &str, keys: Option<&[String]>) -> ImportActionResult {
        if let Err(refused) = outside_saves(&self.settings.current()) {
            return ImportActionResult::failed(refused.words());
        }
        let chosen: Vec<String> = match keys.filter(|k| !k.is_empty()) {
            Some(keys) => keys.to_vec(),
            None => self
                .queue
                .snapshot(Some(user))
                .into_iter()
                .filter(|job| job.state == import_track_states::NOT_FOUND)
                .map(|job| job.key)
                .collect(),
        };
        let count = self.queue.retry(user, &chosen);
        if count == 0 {
            ImportActionResult::ok("Nothing to try again.")
        } else {
            ImportActionResult::ok(format!(
                "Trying {count} {} again.",
                if count == 1 { "song" } else { "songs" }
            ))
            .with_count(count)
        }
    }

    pub fn skip(&self, user: &str, keys: &[String]) -> ImportActionResult {
        let count = self.queue.skip(user, keys);
        if count == 0 {
            ImportActionResult::ok("Nothing was waiting to skip.")
        } else {
            ImportActionResult::ok(format!(
                "Skipped {count} {}.",
                if count == 1 { "song" } else { "songs" }
            ))
            .with_count(count)
        }
    }

    pub fn clear_finished(&self, user: &str) -> ImportActionResult {
        let count = self.queue.clear_finished(user);
        ImportActionResult::ok(format!(
            "Cleared {count} finished {}.",
            if count == 1 { "song" } else { "songs" }
        ))
        .with_count(count)
    }

    // =========================================================================================
    // Matching and following
    // =========================================================================================

    /// Matches every list of this person, queues new missing songs of fetching lists, and
    /// writes their playlists.
    pub async fn match_and_follow(&self, user: &str) {
        let lists = self.store.lists_of(user);
        let mut tracks: Vec<ImportTrack> = lists.into_iter().flat_map(|list| list.tracks).collect();
        if !self.matcher.match_tracks_for(user, &mut tracks).await {
            self.likes.look_again_soon(user, self.now());
            return;
        }
        let mut found: HashMap<String, Option<String>> = HashMap::new();
        for track in &tracks {
            found
                .entry(track.key.clone())
                .or_insert_with(|| track.library_id.clone());
        }
        let now = self.now();
        self.store.update_all(user, |list| {
            for track in &mut list.tracks {
                if let Some(id) = found.get(&track.key) {
                    track.library_id = id.clone();
                }
            }
            list.matched_utc = Some(now);
        });
        self.likes.matched(user);
        if self.matcher.has_pending_isrcs(&tracks) {
            self.learn_later(user);
        }
        for list in self.store.lists_of(user) {
            if list.get_missing {
                self.queue.add(
                    user,
                    list.tracks.iter().filter(|track| track.library_id.is_none()),
                );
            }
            if list.keep_playlist {
                self.mark_dirty(format!("{user}\n{}", list.id));
            }
        }
        self.write_dirty_playlists().await;
    }

    /// Asks about this person's waiting ISRCs in the loop's next pass.
    fn learn_later(&self, user: &str) {
        let mut learning = self.learning.lock();
        if !learning.iter().any(|u| eq_ignore_case(u, user)) {
            learning.push(user.to_string());
        }
    }

    /// Matches this person again in the loop's next pass.
    fn rematch_later(&self, user: &str) {
        let mut rematch = self.rematch.lock();
        if !rematch.iter().any(|u| eq_ignore_case(u, user)) {
            rematch.push(user.to_string());
        }
    }

    fn mark_dirty(&self, entry: String) {
        let mut dirty = self.dirty_playlists.lock();
        if !dirty.contains(&entry) {
            dirty.push(entry);
        }
    }

    async fn write_playlist(&self, user: &str, id: &str) -> Option<ImportActionResult> {
        let list = self.store.get(user, id).filter(|list| list.keep_playlist)?;
        let result = self.playlists.sync(&list).await;
        let entry = format!("{user}\n{id}");
        if !result.ok {
            // Keep the id of a playlist the sync left in Navidrome (one it could neither fill nor
            // delete), so the next try fills it rather than making another, and wait longer each
            // time rather than every 30 seconds.
            if result.playlist_id != list.playlist_id {
                self.store.update(user, id, |l| {
                    l.playlist_id = result.playlist_id.clone();
                    l.playlist_note = result.note.clone();
                });
            }
            self.back_off(&entry);
            self.mark_dirty(entry);
            return None;
        }
        self.playlist_retries.lock().remove(&entry);
        self.store.update(user, id, |l| {
            l.playlist_id = result.playlist_id.clone();
            l.playlist_note = result.note.clone();
            if result.deleted {
                l.keep_playlist = false;
            }
        });
        Some(if result.deleted {
            ImportActionResult::ok(
                "The playlist was deleted in Navidrome, so Octo stopped keeping it. Turn it on again to make a new one.",
            )
        } else {
            ImportActionResult::ok(format!(
                "The playlist holds the {} {} in your library. Octo adds the rest as they arrive.",
                result.songs,
                if result.songs == 1 { "song" } else { "songs" }
            ))
        })
    }

    /// Notes one more failure of a playlist's write and when it may be tried again.
    fn back_off(&self, entry: &str) {
        let now = self.now();
        let mut retries = self.playlist_retries.lock();
        let failures = retries.get(entry).map_or(0, |(n, _)| *n) + 1;
        let wait = Self::PLAYLIST_RETRY_FIRST
            .checked_mul(1 << (failures - 1).min(10))
            .unwrap_or(Self::PLAYLIST_RETRY_MOST)
            .min(Self::PLAYLIST_RETRY_MOST);
        warn!(
            "Could not write the playlist for {}; trying again in {} minutes",
            entry.replace('\n', "/"),
            wait.num_minutes()
        );
        retries.insert(entry.to_string(), (failures, now + wait));
    }

    async fn write_dirty_playlists(&self) {
        let entries: Vec<String> = self.dirty_playlists.lock().clone();
        let now = self.now();
        for entry in entries {
            // Not yet: a playlist that would not write waits out its back-off, still marked.
            if self
                .playlist_retries
                .lock()
                .get(&entry)
                .is_some_and(|(_, next)| *next > now)
            {
                continue;
            }
            {
                let mut dirty = self.dirty_playlists.lock();
                let Some(at) = dirty.iter().position(|e| *e == entry) else {
                    continue;
                };
                dirty.remove(at);
            }
            let Some((user, id)) = entry.split_once('\n') else {
                continue;
            };
            self.write_playlist(user, id).await;
        }
    }

    /// A song the trickle finished: when it was fetched, the library is read again on the next
    /// pass.
    fn on_fetched(&self, job: &TrickleJob) {
        if job.state != import_track_states::DONE {
            return;
        }
        self.matcher.forget();
        let mut rematch = self.rematch.lock();
        if !rematch.iter().any(|u| eq_ignore_case(u, &job.owner)) {
            rematch.push(job.owner.clone());
        }
    }

    fn gate(&self, user: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.gates
            .lock()
            .entry(ordinal_ignore_case_key(user))
            .or_default()
            .clone()
    }

    /// Forgets what the music database said about ISRCs no list holds and no waiting song
    /// carries any more.
    fn forget_unheld_answers(&self) {
        // What was known before looking at what is held: an answer learned meanwhile, for a
        // list saved meanwhile, is not dropped.
        let known = self.matcher.known_isrcs();
        let mut held = self.store.held_isrcs();
        held.extend(self.queue.open_isrcs());
        #[cfg(test)]
        if let Some(hook) = self.after_held_look.lock().take() {
            hook();
        }
        self.matcher.forget_unheld(&known, &held);
    }

    /// One round of asking about the ISRCs of everyone whose songs wait for answers. An answer
    /// that names a recording a library file is tagged with matches that person again on the
    /// next pass. Answers for ISRCs nothing holds any more are forgotten before and after; a
    /// round stops at the first question the music database cannot answer, and that person goes
    /// behind everyone else. A person leaves the round's list only once nothing of theirs waits,
    /// so a round that stops halfway loses nobody.
    pub async fn learn_once(&self) {
        self.forget_unheld_answers();
        let waiting: Vec<String> = self.learning.lock().clone();
        for user in waiting {
            let tracks = self.learning_tracks(&user);
            let learned = self.matcher.learn_isrcs(&tracks).await;
            if learned.in_library > 0 {
                self.rematch_later(&user);
            }
            if !self.matcher.has_pending_isrcs(&tracks) {
                self.learning.lock().retain(|u| !eq_ignore_case(u, &user));
            }
            // The music database could not answer: the rest wait for the next round, this person
            // behind them, so an ISRC that never gets an answer keeps nobody else waiting.
            if learned.failed {
                let mut learning = self.learning.lock();
                if let Some(at) = learning.iter().position(|u| eq_ignore_case(u, &user)) {
                    let me = learning.remove(at);
                    learning.push(me);
                }
                break;
            }
        }
        // An answer that came in for a list removed meanwhile is not kept.
        self.forget_unheld_answers();
    }

    /// This person's songs whose ISRCs may wait for an answer: every list's, and the songs the
    /// trickle still has queued, which may carry an ISRC no list holds any more.
    fn learning_tracks(&self, user: &str) -> Vec<ImportTrack> {
        let mut tracks: Vec<ImportTrack> = self
            .store
            .lists_of(user)
            .into_iter()
            .flat_map(|list| list.tracks)
            .collect();
        tracks.extend(
            self.queue
                .snapshot(Some(user))
                .iter()
                .filter(|job| job.state == import_track_states::QUEUED)
                .map(TrickleJob::as_track),
        );
        tracks
    }

    /// Waits for the round of learning running now, if there is one.
    #[cfg(test)]
    pub async fn drain_learner(&self) {
        let task = self.learner.lock().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    /// Everyone with a Liked Songs list, or with saved albums or artists still to find.
    fn people_with_likes(&self) -> Vec<String> {
        let owners = self.store.all().into_iter().filter(|list| list.likes);
        let mut people: Vec<String> = Vec::new();
        for user in owners
            .map(|list| list.owner)
            .chain(self.likes.people_waiting_for_music())
        {
            if !people.iter().any(|known| eq_ignore_case(known, &user)) {
                people.push(user);
            }
        }
        people
    }

    /// Looks in the library again for music that came in since, then gives the likes whose turn
    /// it is beside the loop, so a long list never holds up a pass.
    async fn follow_likes(self: &Arc<Self>) {
        let mut ready: Vec<String> = Vec::new();
        for user in self.people_with_likes() {
            if self.likes.turn(&user, self.now()) == Turn::LookInLibrary {
                let gate = self.gate(&user);
                let Ok(_held) = gate.try_lock() else { continue };
                self.match_and_follow(&user).await;
            }
            if self.likes.turn(&user, self.now()) == Turn::Give {
                ready.push(user);
            }
        }
        let mut liker = self.liker.lock();
        if ready.is_empty() || liker.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let service = Arc::clone(self);
        *liker = Some(tokio::spawn(async move {
            for user in ready {
                let songs = || ImportLikes::songs_of(&service.store.lists_of(&user));
                service.likes.follow(&user, songs, service.now()).await;
                let key = to_lower_invariant(&user);
                service.songs.lock().retain(|(listener, _), _| *listener != key);
            }
        }));
    }

    /// Waits for the likes being given now, if any are.
    #[cfg(test)]
    pub async fn drain_liker(&self) {
        let task = self.liker.lock().take();
        if let Some(task) = task {
            task.await.expect("the likes were given");
        }
    }

    /// One pass of the loop: matches people the trickle brought songs, writes playlists, gives
    /// imported likes, and reads stale links again.
    pub async fn loop_once(self: &Arc<Self>) -> anyhow::Result<()> {
        if self.reread_library.swap(false, Ordering::Relaxed) {
            self.matcher.forget();
        }
        // An answer the trickle's last look learned for a list removed meanwhile goes too.
        self.forget_unheld_answers();
        // The first pass after a start picks up every list that still waits for answers.
        if !self.learning_seeded.swap(true, Ordering::Relaxed) {
            for list in self.store.all() {
                if self.matcher.has_pending_isrcs(&list.tracks) {
                    self.learn_later(&list.owner);
                }
            }
        }
        // Learning runs beside the loop: one round at a time, never holding up a pass.
        let running = self
            .learner
            .lock()
            .as_ref()
            .is_some_and(|task| !task.is_finished());
        if !running && !self.learning.lock().is_empty() {
            let service = Arc::clone(self);
            *self.learner.lock() = Some(tokio::spawn(async move { service.learn_once().await }));
        }
        let users: Vec<String> = std::mem::take(&mut *self.rematch.lock());
        for user in users {
            let gate = self.gate(&user);
            let Ok(_held) = gate.try_lock() else {
                self.rematch.lock().push(user);
                continue;
            };
            self.match_and_follow(&user).await;
        }
        self.write_dirty_playlists().await;
        self.follow_likes().await;

        let hours = self.settings.current().imports.refresh_hours;
        if hours <= 0 {
            return Ok(());
        }
        let stale = self.now() - TimeDelta::hours(i64::from(hours));
        let followed: Vec<ImportList> = self
            .store
            .all()
            .into_iter()
            .filter(|list| {
                (list.keep_playlist || list.get_missing || list.auto_refresh)
                    && !list.gone
                    && list.read_utc < stale
                    && list.source == import_sources::LINK
                    && list.source_ref.is_some()
            })
            .collect();
        for list in &followed {
            let link = list.source_ref.clone().unwrap_or_default();
            match self.add_link_with_lane(&list.owner, &link, true).await {
                Ok(read) if read.ok => {}
                Ok(read) => {
                    // A link that no longer reads is tried again next time round, not every pass.
                    // Surface a clear note when a playlist became private or disappeared.
                    debug!("Could not read {link} again: {}", read.message);
                    let now = self.now();
                    let note = (read.message.contains("private")
                        || read.message.contains("no public")
                        || read.message.contains("not configured")
                        || read.message.contains("no playable")
                        || read.message.contains("does not support"))
                    .then(|| read.message.clone());
                    self.store.update(&list.owner, &list.id, |l| {
                        l.read_utc = now;
                        if let Some(note) = note {
                            l.partial = Some(note);
                        }
                    });
                }
                Err(e) => {
                    warn!("Could not refresh link {link}: {e}");
                    let now = self.now();
                    self.store.update(&list.owner, &list.id, |l| l.read_utc = now);
                }
            }
        }
        Ok(())
    }

    /// The hosted loop: a pass every 30 seconds until Octo stops.
    pub async fn run_loop(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        while !stopping.is_cancelled() {
            // Per-pass catch: one failed pass must not stop the loop.
            let service = self.clone();
            match tokio::spawn(async move { service.loop_once().await }).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => error!("Import loop failed: {e}"),
                Err(e) => error!("Import loop failed: {e}"),
            }
            tokio::select! {
                () = stopping.cancelled() => break,
                () = tokio::time::sleep(Self::LOOP_EVERY) => {}
            }
        }
        Ok(())
    }
}

fn hash(text: &str) -> String {
    let digest = Sha256::digest(to_lower_invariant(text).as_bytes());
    hex::encode(digest)[..12].to_string()
}

fn state_of(track: &ImportTrack, jobs: &IndexMap<String, TrickleJob>) -> String {
    if track.library_id.is_some() {
        return import_track_states::HAVE.to_string();
    }
    jobs.get(&track.key).map_or_else(
        || import_track_states::MISSING.to_string(),
        |job| job.state.clone(),
    )
}

fn summary(list: &ImportList, jobs: &IndexMap<String, TrickleJob>) -> ListSummary {
    let states: Vec<String> = list.tracks.iter().map(|track| state_of(track, jobs)).collect();
    let count = |state: &str| states.iter().filter(|s| *s == state).count() as i32;
    ListSummary {
        id: list.id.clone(),
        name: list.name.clone(),
        source: list.source.clone(),
        by: list.by.clone(),
        image_url: list.image_url.clone(),
        total: list.total.max(list.tracks.len() as i32),
        have: count(import_track_states::HAVE),
        missing: count(import_track_states::MISSING),
        queued: count(import_track_states::QUEUED),
        downloading: count(import_track_states::DOWNLOADING),
        done: count(import_track_states::DONE),
        not_found: count(import_track_states::NOT_FOUND),
        skipped: count(import_track_states::SKIPPED),
        keep_playlist: list.keep_playlist,
        stream_without_downloading: list.stream_without_downloading,
        streaming_playlist_id: list
            .stream_without_downloading
            .then(|| super::import_streaming::playlist_id(list)),
        playlist_id: list.playlist_id.clone(),
        playlist_note: list.playlist_note.clone(),
        get_missing: list.get_missing,
        partial: if import_sources::from_account(&list.source) {
            Some(ACCOUNT_LIST_NOTE.to_string())
        } else {
            list.partial.clone()
        },
        gone: list.gone,
        can_refresh: import_sources::can_refresh(&list.source),
        auto_refresh: list.auto_refresh,
        read_utc: list.read_utc,
        matched_utc: list.matched_utc,
    }
}

/// The id a row of a streaming list plays as in its `oi` playlist: the library song, else the
/// preview (none for a clean-only listener, whose playlist leaves previews out). None while the
/// list does not stream. Computed, never registered.
fn song_id(track: &ImportTrack, streams: bool, previews: bool) -> Option<String> {
    if !streams {
        return None;
    }
    track.library_id.clone().or_else(|| {
        previews.then(|| ExternalIdRegistry::make_short_id(&super::import_streaming::preview_routing(track)))
    })
}

/// What a bulk keep says about the lists it left for later because nobody has matched them yet.
fn still_unmatched(lists: usize) -> String {
    match lists {
        0 => String::new(),
        1 => " 1 list waits until Octo has checked it against your library.".to_string(),
        n => format!(
            " {} lists wait until Octo has checked them against your library.",
            grouped(n as u64)
        ),
    }
}

fn track_view(
    track: &ImportTrack,
    jobs: &IndexMap<String, TrickleJob>,
    rows: &HashMap<String, AcquisitionSnapshot>,
    song_id: Option<String>,
) -> TrackView {
    let state = state_of(track, jobs);
    let job = jobs.get(&track.key);
    let (detail, progress) = if state == import_track_states::HAVE {
        (None, None)
    } else {
        words(job, rows)
    };
    TrackView {
        key: track.key.clone(),
        title: track.title.clone(),
        artist: track.artist.clone(),
        album: track.album.clone(),
        seconds: track.seconds,
        state,
        detail,
        library_id: track
            .library_id
            .clone()
            .or_else(|| job.and_then(|j| j.library_id.clone())),
        progress,
        updated_utc: job.map(|j| j.updated_utc),
        song_id,
    }
}

fn job_view(job: &TrickleJob, rows: &HashMap<String, AcquisitionSnapshot>) -> TrackView {
    let (detail, progress) = words(Some(job), rows);
    TrackView {
        key: job.key.clone(),
        title: job.title.clone(),
        artist: job.artist.clone(),
        album: job.album.clone(),
        seconds: job.seconds,
        state: job.state.clone(),
        detail,
        library_id: job.library_id.clone(),
        progress,
        updated_utc: Some(job.updated_utc),
        song_id: None,
    }
}

/// What a song is waiting for or what happened to it, from its download's own row while it
/// runs.
fn words(
    job: Option<&TrickleJob>,
    rows: &HashMap<String, AcquisitionSnapshot>,
) -> (Option<String>, Option<f64>) {
    let Some(job) = job else {
        return (None, None);
    };
    let row = (job.state == import_track_states::DOWNLOADING)
        .then_some(job.acquisition_key.as_ref())
        .flatten()
        .and_then(|key| rows.get(&ordinal_ignore_case_key(key)));
    let Some(row) = row else {
        return (
            job.detail.clone().or_else(|| {
                (job.state == import_track_states::DOWNLOADING).then(|| "Checking your library".to_string())
            }),
            None,
        );
    };
    let source = row.source.as_deref();
    let mut words = match row.state {
        AcquisitionState::Queued => Some("Waiting for a download slot".to_string()),
        AcquisitionState::Searching => {
            Some(source.map_or("Searching".to_string(), |s| format!("Searching {s}")))
        }
        AcquisitionState::Downloading => {
            Some(source.map_or("Downloading".to_string(), |s| format!("Downloading from {s}")))
        }
        AcquisitionState::Verifying => Some("Checking it is the right song".to_string()),
        AcquisitionState::Importing => Some("Waiting for Navidrome to show it".to_string()),
        _ => job.detail.clone(),
    };
    if let Some(note) = row.note.as_ref().filter(|n| !n.is_empty()) {
        words = Some(format!("{}. {note}", words.unwrap_or_default()));
    }
    (
        words,
        (row.state == AcquisitionState::Downloading)
            .then_some(row.progress)
            .flatten(),
    )
}

#[cfg(test)]
#[path = "import_service_tests.rs"]
mod tests;
