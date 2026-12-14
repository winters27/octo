//! Hearted albums Lidarr keeps (`Lidarr:KeepsAlbums`). A heart is handed over once: Lidarr has the
//! album added when it lacks it, the album monitored, and a search started, and from then on the
//! files, their names and their quality are Lidarr's. Octo only watches, on one worker over the
//! saved hearts (`lidarr_kept_albums.rs`), so the person sees where it stands, the music becomes
//! their favorite when it arrives, and a restart of Octo or Lidarr or a webhook that never came
//! changes nothing. Octo follows no grab, checks no file and deletes nothing here.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use octo_core::common::dotnet;
use octo_core::fingerprint::heart_gate::AcquisitionOrigin;
use octo_core::lidarr::lidarr_client::{LidarrAlbum, LidarrHistoryEvent, LidarrQueueItem};
use octo_core::lidarr::lidarr_heart_acquisition_service::{IndexerHealth, indexer_health, match_song};
use octo_core::lidarr::{LidarrAlbumCandidate, LidarrAlbumImportState, LidarrError, LidarrImportedTrack};
use octo_core::notifications::{NotificationEvent, NotificationEventType};
use octo_subsonic::SubsonicCredential;
use parking_lot::Mutex;
use serde_json::Value;
#[allow(
    clippy::disallowed_types,
    reason = "a worker's wake for new work, awaited at its own top"
)]
use tokio::sync::Notify;
use tracing::{info, warn};

use super::album::AlbumFind;
use super::{Inner, WalkStart, artist_of, lidarr_identity};
use crate::services::common::AcquisitionState;
use crate::services::lidarr::lidarr_client::TrackListWait;
use crate::services::lidarr::lidarr_kept_albums::KeptSong;
use crate::services::lidarr::{
    KeptAlbum, KeptFile, KeptKind, KeptPerson, KeptStep, LidarrFiles, LidarrKeptAlbums,
};
use crate::services::local::ILocalLibraryService;
use crate::services::outside_music::outside_saves;

pub(super) mod lines {
    pub const HANDED: &str = "Handed to Lidarr, which gets the album and keeps it.";
    pub const SONG_HANDED: &str = "Lidarr gets the album this song is on and keeps it.";
    pub const NOT_ANSWERING: &str = "Lidarr isn't answering. Octo asks it again by itself.";
    pub const NO_ROOT_OR_PROFILES: &str =
        "Pick a Lidarr root folder and profiles on the Lidarr page so Octo can add this artist.";
    pub const INVALID_CONFIG: &str = "Lidarr couldn't accept this album. Check your Lidarr settings and log.";
    pub const NOT_CONNECTED: &str = "Lidarr isn't connected. This waits until it is.";
    pub const SAVES_OFF: &str = "Saving music found online is off. This waits until it is on.";
    pub const NOT_FOUND_YET: &str =
        "Octo couldn't look up which album Lidarr needs to get. It tries again by itself.";
    pub const SEARCHING: &str = "Lidarr is searching for this album.";
    pub const DOWNLOADING: &str = "Lidarr is downloading this album.";
    pub const IMPORTING: &str = "Lidarr is putting this album in your library.";
    pub const DELAYED: &str = "Lidarr found a copy and waits out its delay profile before taking it.";
    pub const CLIENT_DOWN: &str = "Lidarr found a copy, but its download client isn't answering.";
    pub const NEEDS_YOU: &str = "Lidarr has this album but couldn't finish on its own. Open Lidarr's Activity page to see what it needs.";
    pub const NO_INDEXER: &str = "Lidarr has no indexer that can search. Add one in Lidarr.";
    pub const INDEXERS_DOWN: &str = "Lidarr's indexers aren't answering. Octo asks again later.";
    pub const NOTHING_YET: &str =
        "Lidarr found no copy yet. Octo asks it again each day for a week, then once a week.";
    pub const LOST_COPY: &str = "A copy Lidarr took didn't work out. Octo asks it to look again.";
    pub const PART: &str = "Lidarr brought part of this album, without this song yet.";
    pub const REMOVED: &str = "This album was removed from Lidarr, so Octo stopped waiting for it.";
    pub const SWITCHED_OFF: &str = "This album was switched off in Lidarr, so Octo stopped asking for it.";
    pub const UNKNOWN: &str = "Lidarr doesn't know this album.";
    pub const GONE: &str = "The music catalog no longer has this, so Lidarr couldn't be asked for it.";
    pub const NOT_ON_IT: &str = "Lidarr has the whole album, but this song isn't on its version.";
    pub const NOT_SAVED: &str = "Octo couldn't save this heart, so Lidarr wasn't asked.";
    pub const HAD_ALBUM: &str = "Lidarr already had this whole album.";
    pub const HAD_SONG: &str = "Lidarr already had this song.";
    pub const WHOLE: &str = "Lidarr brought the whole album.";
    pub const SONG: &str = "Lidarr brought it.";
    pub const NO_TRACKS: &str = "Waiting for Lidarr to read this album's songs.";
}

const SEARCH_AGAIN: TimeDelta = TimeDelta::days(1);
const DAILY_SEARCHES: u32 = 7;
const SEARCH_LATER: TimeDelta = TimeDelta::weeks(1);
/// Another heart's search of the same album this recent is not repeated.
const JUST_SEARCHED: TimeDelta = TimeDelta::minutes(10);
/// How long a landed heart waits for a person's sign-in to favorite it with.
const FAVORITE_OWED: TimeDelta = TimeDelta::days(30);
/// How soon Lidarr is asked to read an album's songs again when it lists none.
const REFRESH_AGAIN: Duration = Duration::from_secs(120);
/// How long a heart waits at most for Lidarr's first look at an artist it did not have.
const FIRST_LOOK: TimeDelta = TimeDelta::minutes(30);
/// How many times the library is looked at closely for a landed file before the pace slows.
const CLOSE_LOOKS: u32 = 40;
/// How often a person's calls may try the favorites owed to them.
const FAVORITE_TRY: Duration = Duration::from_secs(60);
/// How often a landed heart whose library song cannot be resolved yet logs a warning.
const STUCK_WARN_EVERY: Duration = Duration::from_secs(900);
const IDLE_PACE: Duration = Duration::from_secs(300);

/// A landed heart waiting to be favorited because its song could not be resolved in the library yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StuckKeptFavorite {
    pub artist: String,
    pub title: String,
    pub reason: String,
}

/// Runs a handed heart again because Lidarr turned out not to know its album, so the sources after
/// Lidarr get their turn.
pub type KeptBack = Arc<dyn Fn(&KeptAlbum) + Send + Sync>;

/// Makes the music Lidarr brought a favorite of the people who hearted it.
#[async_trait]
pub trait KeptFavorites: Send + Sync {
    /// Whether the person's app asked for a favorite, rather than only for a copy.
    fn wanted(&self, kind: KeptKind, provider: &str, external_id: &str, user: &str) -> bool;

    /// Holds on to the person's star past the end of the row it waits on.
    fn keep(&self, kind: KeptKind, provider: &str, external_id: &str, user: &str);

    /// The library's id of a file Lidarr brought, once the library shows it.
    async fn library_song(&self, file: &KeptFile) -> Option<String>;

    /// Makes the heart's song, or the album `library_song` is on, a favorite of `user`, with
    /// `sign_in` or the one held since the heart. None when there is neither.
    async fn give(
        &self,
        heart: &KeptAlbum,
        user: &str,
        library_song: &str,
        sign_in: Option<&SubsonicCredential>,
    ) -> Option<bool>;

    /// Why a landed heart's files could not be found in the library yet, when known.
    fn diagnostic(&self, _files: &[KeptFile]) -> Option<&'static str> {
        None
    }
}

/// What the worker remembers of each heart between looks.
#[derive(Default)]
struct Watched {
    next_look: HashMap<String, Instant>,
    refreshed_at: HashMap<String, Instant>,
    files_seen: HashMap<String, Vec<i32>>,
    library_looks: HashMap<String, u32>,
    library_warns: HashMap<String, Instant>,
    stuck_favorites: HashMap<String, StuckKeptFavorite>,
    favorite_tries: HashMap<String, Instant>,
}

impl Watched {
    fn keep_only(&mut self, keys: &HashSet<String>) {
        self.next_look.retain(|key, _| keys.contains(key));
        self.refreshed_at.retain(|key, _| keys.contains(key));
        self.files_seen.retain(|key, _| keys.contains(key));
        self.library_looks.retain(|key, _| keys.contains(key));
        self.library_warns.retain(|key, _| keys.contains(key));
        self.stuck_favorites.retain(|key, _| keys.contains(key));
    }

    fn clear_library_stuck(&mut self, key: &str) {
        self.library_looks.remove(key);
        self.library_warns.remove(key);
        self.stuck_favorites.remove(key);
    }
}

/// The hearts handed to Lidarr and the worker that watches them.
pub(super) struct Keeping {
    pub(super) albums: Arc<LidarrKeptAlbums>,
    pub(super) favorites: Option<Arc<dyn KeptFavorites>>,
    pub(super) library: Option<Arc<dyn ILocalLibraryService>>,
    pub(super) files: Mutex<Option<Arc<LidarrFiles>>>,
    pub(super) back: Mutex<Option<KeptBack>>,
    watched: Mutex<Watched>,
    running: AtomicBool,
    #[allow(
        clippy::disallowed_types,
        reason = "a worker's wake for new work, awaited at its own top"
    )]
    woken: Notify,
}

impl Keeping {
    #[allow(
        clippy::disallowed_types,
        clippy::disallowed_methods,
        reason = "a worker's wake for new work, awaited at its own top"
    )]
    pub(super) fn new(
        albums: Arc<LidarrKeptAlbums>,
        favorites: Option<Arc<dyn KeptFavorites>>,
        library: Option<Arc<dyn ILocalLibraryService>>,
    ) -> Self {
        Keeping {
            albums,
            favorites,
            library,
            files: Mutex::new(None),
            back: Mutex::new(None),
            watched: Mutex::new(Watched::default()),
            running: AtomicBool::new(false),
            woken: Notify::new(),
        }
    }

    /// Something happened that may move a heart on: every one is looked at now.
    pub(super) fn wake(&self) {
        self.watched.lock().next_look.clear();
        self.woken.notify_one();
    }

    fn wants_favorite(&self, kind: KeptKind, provider: &str, external_id: &str, user: &str) -> bool {
        self.favorites
            .as_ref()
            .is_some_and(|favorites| favorites.wanted(kind, provider, external_id, user))
    }
}

/// When a heart is looked at again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pace {
    Soon,
    Later,
    Over,
}

/// Where Lidarr finds a hearted album.
enum Found {
    Candidate(Box<LidarrAlbumCandidate>),
    Unknown,
    Unanswered(String),
}

/// How a heart's album stands in Lidarr's queue.
#[derive(Debug, PartialEq, Eq)]
enum Queued {
    Moving { done: Option<i64>, total: Option<i64> },
    Importing,
    Held(&'static str),
}

/// Whether Lidarr's answer says it has no single match, rather than that it failed.
fn no_match(error: &LidarrError) -> bool {
    matches!(error, LidarrError::InvalidOperation(text) if text.contains("could not unambiguously match"))
}

fn is_one_of(value: &Option<String>, wanted: &[&str]) -> bool {
    value
        .as_deref()
        .is_some_and(|value| wanted.iter().any(|w| dotnet::eq_ignore_case(value, w)))
}

fn needs_person(item: &LidarrQueueItem) -> bool {
    is_one_of(&item.tracked_download_state, &["importBlocked", "importFailed"])
        || (is_one_of(&item.tracked_download_state, &["importPending"])
            && is_one_of(&item.tracked_download_status, &["warning", "error"]))
}

fn queued(items: &[LidarrQueueItem], album_id: i32) -> Option<Queued> {
    let items: Vec<&LidarrQueueItem> = items
        .iter()
        .filter(|item| item.album_id == Some(album_id))
        .filter(|item| {
            !is_one_of(
                &item.tracked_download_state,
                &["imported", "ignored", "downloadFailed"],
            )
        })
        .collect();
    if items.is_empty() {
        return None;
    }
    if items
        .iter()
        .any(|item| is_one_of(&item.tracked_download_state, &["importing"]))
    {
        return Some(Queued::Importing);
    }
    let moving: Vec<&&LidarrQueueItem> = items
        .iter()
        .filter(|item| !needs_person(item))
        .filter(|item| {
            is_one_of(
                &item.tracked_download_state,
                &["downloading", "downloadFailedPending"],
            ) || is_one_of(&item.status, &["downloading", "queued", "paused", "warning"])
        })
        .collect();
    if !moving.is_empty() {
        let total: i64 = moving.iter().filter_map(|item| item.size_bytes).sum();
        let left: i64 = moving.iter().filter_map(|item| item.size_left_bytes).sum();
        return Some(Queued::Moving {
            done: (total > 0).then(|| (total - left).max(0)),
            total: (total > 0).then_some(total),
        });
    }
    if items.iter().any(|item| needs_person(item)) {
        return Some(Queued::Held(lines::NEEDS_YOU));
    }
    let held_back = |states: &[&str]| items.iter().any(|item| is_one_of(&item.status, states));
    if held_back(&["downloadClientUnavailable"]) {
        return Some(Queued::Held(lines::CLIENT_DOWN));
    }
    if held_back(&["delay", "fallback"]) {
        return Some(Queued::Held(lines::DELAYED));
    }
    Some(Queued::Importing)
}

/// A day between searches for a week, then a week.
fn search_due(entry: &KeptAlbum, now: DateTime<Utc>) -> bool {
    let wait = if entry.searches <= DAILY_SEARCHES {
        SEARCH_AGAIN
    } else {
        SEARCH_LATER
    };
    entry.searched_at.is_none_or(|searched| now - searched >= wait)
}

fn file_ids(state: &LidarrAlbumImportState) -> Vec<i32> {
    let mut ids: Vec<i32> = state
        .tracks
        .iter()
        .filter(|track| track.has_file && track.track_file_id > 0)
        .map(|track| track.track_file_id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn brought_new(entry: &KeptAlbum, state: &LidarrAlbumImportState) -> bool {
    let before = entry.files_before.as_deref().unwrap_or_default();
    file_ids(state).iter().any(|id| !before.contains(id))
}

/// The line a finished heart's row keeps.
fn landed_line(kind: KeptKind, new: bool, state: &LidarrAlbumImportState) -> String {
    match (kind, new) {
        (KeptKind::Album, false) => lines::HAD_ALBUM.to_string(),
        (KeptKind::Song, false) => lines::HAD_SONG.to_string(),
        (KeptKind::Song, true) => lines::SONG.to_string(),
        (KeptKind::Album, true) if state.is_complete() => lines::WHOLE.to_string(),
        (KeptKind::Album, true) => format!(
            "Lidarr brought {} of {} songs.",
            state.track_file_count, state.track_count
        ),
    }
}

impl Inner {
    /// Whether hearted albums are left to Lidarr now.
    pub(super) fn keeps_albums(&self) -> bool {
        self.settings.current().lidarr.keeps_hearted_albums()
    }

    /// Hands the heart to Lidarr. True once it is Lidarr's to bring, whenever that is; false when
    /// Lidarr does not know the album, so the heart's next source tries, or with `last` the row
    /// says why.
    pub(super) async fn hand_over(
        self: &Arc<Self>,
        kind: KeptKind,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        origin: AcquisitionOrigin,
        last: bool,
    ) -> bool {
        let user = requested_by.map(str::trim).filter(|user| !user.is_empty());
        let known = self.heart_of(kind, provider, external_id).await;
        let gone = known.is_none();
        let mut entry = known.unwrap_or_else(|| KeptAlbum {
            provider: provider.to_string(),
            external_id: external_id.to_string(),
            kind,
            ..Default::default()
        });
        entry.quiet = origin == AcquisitionOrigin::Play || user.is_none();
        entry.people = user
            .map(|user| KeptPerson {
                user: user.to_string(),
                favorite: self.keeping.wants_favorite(kind, provider, external_id, user),
            })
            .into_iter()
            .collect();
        if gone {
            if last {
                self.end_row(&entry, lines::GONE);
            }
            return false;
        }
        match self.find_kept(&entry).await {
            Found::Candidate(candidate) => {
                entry.foreign_album_id = Some(candidate.foreign_album_id.clone());
            }
            Found::Unknown => {
                info!("Lidarr does not know '{} - {}'", entry.artist, entry.title);
                if last {
                    self.end_row(&entry, lines::UNKNOWN);
                }
                return false;
            }
            Found::Unanswered(why) => {
                warn!(
                    "Lidarr could not be asked for '{} - {}' yet: {why}",
                    entry.artist, entry.title
                );
            }
        }
        let Ok(entry) = self.keeping.albums.hand_over(entry.clone()) else {
            if last {
                self.end_row(&entry, lines::NOT_SAVED);
            }
            return false;
        };
        info!(
            "Handed '{} - {}' to Lidarr, which keeps it",
            entry.artist, entry.title
        );
        self.open_row(
            &entry,
            match kind {
                KeptKind::Album => lines::HANDED,
                KeptKind::Song => lines::SONG_HANDED,
            },
        );
        self.watch_kept();
        true
    }

    /// The song joins the hearted album Lidarr already gets: nothing else fetches it, and it is
    /// done when Lidarr brings it. False when no such album is under way.
    pub(super) fn joins_kept(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        origin: AcquisitionOrigin,
    ) -> bool {
        if origin == AcquisitionOrigin::Replacement {
            return false;
        }
        let Some((album, song)) = self.keeping.albums.all().into_iter().find_map(|entry| {
            let song = entry
                .song(provider, external_id)
                .filter(|_| entry.open())?
                .clone();
            Some((entry, song))
        }) else {
            return false;
        };
        let user = requested_by.map(str::trim).filter(|user| !user.is_empty());
        let (Some(user), true) = (user, origin != AcquisitionOrigin::Play) else {
            return true;
        };
        let entry = KeptAlbum {
            provider: provider.to_string(),
            external_id: external_id.to_string(),
            kind: KeptKind::Song,
            artist: song.artist.clone(),
            title: song.title.clone(),
            songs: vec![song],
            people: vec![KeptPerson {
                user: user.to_string(),
                favorite: self
                    .keeping
                    .wants_favorite(KeptKind::Song, provider, external_id, user),
            }],
            foreign_album_id: album.foreign_album_id.clone(),
            lidarr_url: album.lidarr_url.clone(),
            ..Default::default()
        };
        let Ok(entry) = self.keeping.albums.hand_over(entry) else {
            return false;
        };
        self.open_row(&entry, lines::SONG_HANDED);
        self.watch_kept();
        true
    }

    /// What was hearted, read from the catalog.
    async fn heart_of(&self, kind: KeptKind, provider: &str, external_id: &str) -> Option<KeptAlbum> {
        let base = KeptAlbum {
            provider: provider.to_string(),
            external_id: external_id.to_string(),
            kind,
            lidarr_url: lidarr_identity(&self.settings.current().lidarr),
            ..Default::default()
        };
        match kind {
            KeptKind::Album => {
                let album = self.metadata.get_album(provider, external_id).await?;
                Some(KeptAlbum {
                    artist: album.artist.clone(),
                    title: album.title.clone(),
                    year: album.year,
                    songs: album
                        .songs
                        .iter()
                        .filter_map(|song| KeptSong::of(song, provider))
                        .collect(),
                    ..base
                })
            }
            KeptKind::Song => {
                let song = self.metadata.get_song(provider, external_id).await?;
                Some(KeptAlbum {
                    artist: song.artist.clone(),
                    title: song.title.clone(),
                    songs: vec![KeptSong {
                        provider: provider.to_string(),
                        external_id: external_id.to_string(),
                        artist: song.artist.clone(),
                        title: song.title.clone(),
                        track: None,
                    }],
                    ..base
                })
            }
        }
    }

    /// Where Lidarr finds the hearted album, or the album the hearted song is on.
    async fn find_kept(&self, entry: &KeptAlbum) -> Found {
        match entry.kind {
            KeptKind::Album => self.find_kept_album(entry).await,
            KeptKind::Song => self.find_kept_song(entry).await,
        }
    }

    async fn find_kept_album(&self, entry: &KeptAlbum) -> Found {
        let Some(album) = self.metadata.get_album(&entry.provider, &entry.external_id).await else {
            return Found::Unanswered("the catalog did not answer for the album".into());
        };
        match self
            .album_find(&entry.external_id, &album, AcquisitionOrigin::AlbumHeart)
            .await
        {
            AlbumFind::Group { group, .. } => self.find_by_group(&group).await,
            AlbumFind::ByName => self.find_by_name(&album.artist, &album.title, album.year).await,
            AlbumFind::Busy(busy) => Found::Unanswered(format!("{busy:?} did not answer")),
        }
    }

    async fn find_by_group(&self, group: &str) -> Found {
        match self.client.resolve_album_by_foreign_id(group).await {
            Ok(Some(candidate)) => Found::Candidate(Box::new(candidate)),
            Ok(None) => Found::Unknown,
            Err(e) => Found::Unanswered(e.to_string()),
        }
    }

    async fn find_by_name(&self, artist: &str, title: &str, year: Option<i32>) -> Found {
        match self.client.resolve_album(artist, title, year).await {
            Ok(candidate) => Found::Candidate(Box::new(candidate)),
            Err(e) if no_match(&e) => Found::Unknown,
            Err(e) => Found::Unanswered(e.to_string()),
        }
    }

    async fn find_kept_song(&self, entry: &KeptAlbum) -> Found {
        let asked_by = entry.people.first().map(|person| person.user.as_str());
        match self
            .walk(&entry.external_id, AcquisitionOrigin::Heart, &[], asked_by)
            .await
        {
            WalkStart::Picks(mut walk) => {
                while let Some(pick) = walk.next().await {
                    match self.find_by_group(&pick).await {
                        Found::Unknown => {}
                        found => return found,
                    }
                }
                match walk.busy.take() {
                    Some(busy) => Found::Unanswered(format!("{busy:?} did not answer")),
                    None => Found::Unknown,
                }
            }
            WalkStart::Busy(busy) => Found::Unanswered(format!("{busy:?} did not answer")),
            WalkStart::NoIdentity => {
                let Some(song) = self.metadata.get_song(&entry.provider, &entry.external_id).await else {
                    return Found::Unanswered("the catalog did not answer for the song".into());
                };
                match self.album_by_name(song).await {
                    Ok((album, _)) => self.find_by_name(&album.artist, &album.title, album.year).await,
                    Err(_) => Found::Unknown,
                }
            }
        }
    }

    /// Starts the worker when it does not run yet, and has it look now.
    pub(super) fn watch_kept(self: &Arc<Self>) {
        self.keeping.wake();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if !self.keeping.running.swap(true, Ordering::SeqCst) {
            runtime.spawn(self.clone().keep_watch());
        }
    }

    /// The worker: looks at every handed heart when it is due, until the server stops.
    #[allow(
        clippy::disallowed_methods,
        reason = "a worker's own wake, awaited at its top holding nothing"
    )]
    async fn keep_watch(self: Arc<Self>) {
        loop {
            self.look_at_kept().await;
            let next = {
                let watched = self.keeping.watched.lock();
                let keys: Vec<String> = self.keeping.albums.all().iter().map(KeptAlbum::key).collect();
                keys.iter()
                    .map(|key| watched.next_look.get(key).copied().unwrap_or_else(Instant::now))
                    .min()
            };
            let due = async {
                match next {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = due => {}
                () = self.keeping.woken.notified() => {}
                () = self.stopping.cancelled() => return,
            }
        }
    }

    /// One round: each due heart looked at, over one read of Lidarr's queue.
    pub(super) async fn look_at_kept(self: &Arc<Self>) {
        let entries = self.keeping.albums.all();
        let due: Vec<KeptAlbum> = {
            let mut watched = self.keeping.watched.lock();
            watched.keep_only(&entries.iter().map(KeptAlbum::key).collect());
            let now = Instant::now();
            entries
                .into_iter()
                .filter(|entry| watched.next_look.get(&entry.key()).is_none_or(|at| *at <= now))
                .collect()
        };
        let connected = lidarr_identity(&self.settings.current().lidarr).is_some();
        let queue = if connected && due.iter().any(|entry| entry.step != KeptStep::Landed) {
            Some(self.client.queue().await)
        } else {
            None
        };
        for entry in due {
            if self.stopping.is_cancelled() {
                return;
            }
            let pace = if entry.step == KeptStep::Landed {
                self.look_at_landed(&entry).await
            } else {
                match &queue {
                    None => {
                        self.say(&entry, AcquisitionState::Searching, lines::NOT_CONNECTED);
                        Pace::Later
                    }
                    Some(Err(e)) => self.not_answering(&entry, e),
                    Some(Ok(queue)) => match self.look_at_open(&entry, queue).await {
                        Ok(pace) => pace,
                        Err(e) => self.not_answering(&entry, &e),
                    },
                }
            };
            let wait = match pace {
                Pace::Soon => self.poll(&self.settings.current().lidarr),
                Pace::Later => self.idle_pace(),
                Pace::Over => continue,
            };
            self.keeping
                .watched
                .lock()
                .next_look
                .insert(entry.key(), Instant::now() + wait);
        }
    }

    fn not_answering(&self, entry: &KeptAlbum, error: &LidarrError) -> Pace {
        if let LidarrError::InvalidOperation(why) = error {
            warn!(
                "Lidarr settings stopped '{} - {}': {why}",
                entry.artist, entry.title
            );
            let lidarr = &self.settings.current().lidarr;
            let missing_choices = lidarr.root_folder_path.as_deref().is_none_or(dotnet::is_blank)
                || lidarr.quality_profile_id <= 0
                || lidarr.metadata_profile_id <= 0;
            let line = if missing_choices {
                lines::NO_ROOT_OR_PROFILES
            } else {
                lines::INVALID_CONFIG
            };
            self.say(entry, AcquisitionState::Searching, line);
            return Pace::Later;
        }
        warn!(
            "Lidarr did not answer about '{} - {}': {error}",
            entry.artist, entry.title
        );
        self.say(entry, AcquisitionState::Searching, lines::NOT_ANSWERING);
        Pace::Later
    }

    fn idle_pace(&self) -> Duration {
        self.timing.lock().poll_override.unwrap_or(IDLE_PACE)
    }

    async fn look_at_open(
        self: &Arc<Self>,
        entry: &KeptAlbum,
        queue: &[LidarrQueueItem],
    ) -> Result<Pace, LidarrError> {
        let entry = &self.in_this_lidarr(entry);
        match entry.step {
            KeptStep::Leaving => self.leave_lidarr(entry, queue).await,
            KeptStep::Asking => self.ask_lidarr(entry, queue).await,
            KeptStep::Waiting | KeptStep::Landed => self.wait_for_lidarr(entry, queue).await,
        }
    }

    /// The heart as it stands in the Lidarr Octo uses now: one handed to another Lidarr is asked
    /// of this one from the start.
    fn in_this_lidarr(&self, entry: &KeptAlbum) -> KeptAlbum {
        let here = lidarr_identity(&self.settings.current().lidarr);
        if entry.lidarr_url == here {
            return entry.clone();
        }
        info!(
            "'{} - {}' is asked of the Lidarr Octo uses now",
            entry.artist, entry.title
        );
        self.change(entry, |entry| {
            entry.lidarr_url = here;
            entry.lidarr_album_id = 0;
            entry.monitored_by_octo = false;
            entry.files_before = None;
            entry.searched_at = None;
            entry.search_command = None;
            entry.searches = 0;
            if entry.step == KeptStep::Waiting {
                entry.step = KeptStep::Asking;
            }
        })
        .unwrap_or_else(|| entry.clone())
    }

    /// Changes the saved heart. The heart as it is now, or None when it is gone or could not be
    /// saved: nothing that depends on the change is done then, and the next look tries again.
    fn change(&self, entry: &KeptAlbum, change: impl FnOnce(&mut KeptAlbum)) -> Option<KeptAlbum> {
        self.keeping.albums.change(&entry.key(), change).ok().flatten()
    }

    /// Gets the album into Lidarr, monitored, and searched for.
    async fn ask_lidarr(
        self: &Arc<Self>,
        entry: &KeptAlbum,
        queue: &[LidarrQueueItem],
    ) -> Result<Pace, LidarrError> {
        if outside_saves(&self.settings.current()).is_err() {
            self.say(entry, AcquisitionState::Searching, lines::SAVES_OFF);
            return Ok(Pace::Later);
        }
        let Some((album, entry)) = self.album_in_lidarr(entry).await? else {
            return Ok(if self.keeping.albums.get(&entry.key()).is_some() {
                Pace::Later
            } else {
                Pace::Over
            });
        };
        match self.client.waiting_on_refresh(album.id, album.artist_id).await? {
            TrackListWait::Ready => {}
            TrackListWait::Refreshing => {
                self.say(&entry, AcquisitionState::Searching, lines::NO_TRACKS);
                return Ok(Pace::Soon);
            }
            TrackListWait::Idle => {
                self.say(&entry, AcquisitionState::Searching, lines::NO_TRACKS);
                self.refresh_again(&entry, album.id).await?;
                return Ok(Pace::Soon);
            }
        }
        if entry.files_before.is_none() && self.still_reading(&entry, &album).await? {
            self.say(&entry, AcquisitionState::Searching, lines::NO_TRACKS);
            return Ok(Pace::Soon);
        }
        let state = self.client.get_album_import_state(album.id).await?;
        let Some(entry) = self.change(&entry, |entry| {
            entry.lidarr_album_id = album.id;
            if entry.files_before.is_none() {
                entry.files_before = Some(file_ids(&state));
            }
        }) else {
            return Ok(Pace::Later);
        };
        if let Some(pace) = self.land_if_here(&entry, &state, true).await {
            return Ok(pace);
        }
        if !album.monitored {
            if self
                .change(&entry, |entry| entry.monitored_by_octo = true)
                .is_none()
            {
                return Ok(Pace::Later);
            }
            self.client.set_album_monitored(album.id, true).await?;
        }
        if queued(queue, album.id).is_some() || self.just_searched(&entry) {
            let now = self.keeping.albums.now();
            self.change(&entry, |entry| {
                entry.step = KeptStep::Waiting;
                entry.searched_at = Some(now);
            });
            self.say(&entry, AcquisitionState::Searching, lines::SEARCHING);
            return Ok(Pace::Soon);
        }
        self.search_lidarr(&entry).await
    }

    /// Whether Lidarr still refreshes the album's artist or links the files in its folder, so what
    /// it lists of the album is not yet what it had before this heart. A new artist keeps its add
    /// options until Lidarr's first look at it ends, and that end switches every album of the
    /// artist off, so an album monitored sooner would not stay monitored.
    async fn still_reading(&self, entry: &KeptAlbum, album: &LidarrAlbum) -> Result<bool, LidarrError> {
        let artist = self.client.artist(album.artist_id).await?;
        let first_look = artist
            .as_ref()
            .is_some_and(|artist| artist.resource.get("addOptions").is_some_and(Value::is_object));
        if first_look && self.keeping.albums.now() - entry.asked_at < FIRST_LOOK {
            return Ok(true);
        }
        let folder = artist.as_ref().and_then(|artist| artist.path.as_deref());
        for command in self.client.commands().await? {
            if command.is_active()
                && (command.refreshes(album.id, album.artist_id)?
                    || command.rescans_artist(album.artist_id, folder))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether another heart had Lidarr search for the same album moments ago.
    fn just_searched(&self, entry: &KeptAlbum) -> bool {
        let now = self.keeping.albums.now();
        let key = entry.key();
        self.keeping.albums.any(|other| {
            other.key() != key
                && other.open()
                && other.lidarr_album_id == entry.lidarr_album_id
                && other.searched_at.is_some_and(|at| now - at < JUST_SEARCHED)
        })
    }

    /// The hearted album as Lidarr has it, added when Lidarr lacks it. None when Lidarr could not
    /// be asked which album it is yet, or does not know it (the heart then goes back).
    async fn album_in_lidarr(
        self: &Arc<Self>,
        entry: &KeptAlbum,
    ) -> Result<Option<(LidarrAlbum, KeptAlbum)>, LidarrError> {
        if let Some(foreign) = &entry.foreign_album_id
            && let Some(album) = self.client.album_by_foreign_id(foreign).await?
        {
            return Ok(Some((album, entry.clone())));
        }
        let found = match &entry.foreign_album_id {
            Some(foreign) => match self.client.resolve_album_by_foreign_id(foreign).await? {
                Some(candidate) => Found::Candidate(Box::new(candidate)),
                None => Found::Unknown,
            },
            None => self.find_kept(entry).await,
        };
        let candidate = match found {
            Found::Candidate(candidate) => candidate,
            Found::Unknown => {
                self.give_back(entry);
                return Ok(None);
            }
            Found::Unanswered(why) => {
                warn!(
                    "'{} - {}' could not be found in Lidarr yet: {why}",
                    entry.artist, entry.title
                );
                self.say(entry, AcquisitionState::Searching, lines::NOT_FOUND_YET);
                return Ok(None);
            }
        };
        let Some(entry) = self.change(entry, |entry| {
            entry.foreign_album_id = Some(candidate.foreign_album_id.clone());
        }) else {
            return Ok(None);
        };
        if let Some(album) = self
            .client
            .album_by_foreign_id(&candidate.foreign_album_id)
            .await?
        {
            return Ok(Some((album, entry)));
        }
        let artist = match artist_of(&candidate) {
            Some(artist) => self.client.find_artist(&artist).await?,
            None => None,
        };
        info!(
            "Adding '{} - {}' to Lidarr for a heart{}",
            candidate.artist,
            candidate.title,
            if artist.is_none() { ", with its artist" } else { "" }
        );
        self.client.add_album_to_keep(&candidate, artist.as_ref()).await?;
        if artist.is_none()
            && let Some(files) = self.keeping.files.lock().as_ref()
        {
            files.read_soon();
        }
        let album = self
            .client
            .album_by_foreign_id(&candidate.foreign_album_id)
            .await?;
        Ok(album.map(|album| (album, entry)))
    }

    async fn refresh_again(&self, entry: &KeptAlbum, album_id: i32) -> Result<(), LidarrError> {
        {
            let mut watched = self.keeping.watched.lock();
            let recent = watched
                .refreshed_at
                .get(&entry.key())
                .is_some_and(|at| at.elapsed() < REFRESH_AGAIN);
            if recent {
                return Ok(());
            }
            watched.refreshed_at.insert(entry.key(), Instant::now());
        }
        self.client.refresh_album(album_id).await.map(|_| ())
    }

    /// Asks Lidarr to search for the album, saved first so a restart never asks twice. A search
    /// Lidarr may have taken without answering counts as asked.
    async fn search_lidarr(&self, entry: &KeptAlbum) -> Result<Pace, LidarrError> {
        let grabs = self
            .client
            .album_history_count(entry.lidarr_album_id, LidarrHistoryEvent::Grabbed)
            .await?;
        let before = entry.clone();
        let now = self.keeping.albums.now();
        let Some(entry) = self.change(entry, |entry| {
            entry.step = KeptStep::Waiting;
            entry.searched_at = Some(now);
            entry.searches += 1;
            entry.search_command = None;
            entry.grabs_before = grabs;
        }) else {
            return Ok(Pace::Later);
        };
        match self.client.album_search(entry.lidarr_album_id).await {
            Ok(command) => {
                self.change(&entry, |entry| entry.search_command = Some(command.id));
            }
            Err(LidarrError::MaybeSent(why) | LidarrError::Canceled(why)) => {
                warn!(
                    "Lidarr may not have heard the search for '{}': {why}",
                    entry.title
                );
            }
            Err(e) => {
                self.change(&entry, |entry| {
                    entry.step = before.step;
                    entry.searched_at = before.searched_at;
                    entry.searches = before.searches;
                });
                return Err(e);
            }
        }
        self.say(&entry, AcquisitionState::Searching, lines::SEARCHING);
        Ok(Pace::Soon)
    }

    /// Reads where Lidarr is with an album it was asked for.
    async fn wait_for_lidarr(
        self: &Arc<Self>,
        entry: &KeptAlbum,
        queue: &[LidarrQueueItem],
    ) -> Result<Pace, LidarrError> {
        let foreign = entry.foreign_album_id.clone().unwrap_or_default();
        let Some(album) = self.client.album_by_foreign_id(&foreign).await? else {
            self.drop_kept(entry, lines::REMOVED);
            return Ok(Pace::Over);
        };
        if album.id != entry.lidarr_album_id {
            self.change(entry, |entry| {
                entry.lidarr_album_id = 0;
                entry.files_before = None;
                entry.step = KeptStep::Asking;
            });
            return Ok(Pace::Soon);
        }
        let state = self.client.get_album_import_state(album.id).await?;
        let moving = queued(queue, album.id);
        if let Some(pace) = self.land_if_here(entry, &state, moving.is_none()).await {
            return Ok(pace);
        }
        match moving {
            Some(Queued::Moving { done, total }) => {
                self.say(entry, AcquisitionState::Downloading, lines::DOWNLOADING);
                if let (Some(tracker), false) = (&self.tracker, entry.quiet) {
                    let (provider, id) = (&entry.provider, &entry.external_id);
                    tracker.transfer(provider, id, done, total, None, Some("Lidarr"));
                }
                return Ok(Pace::Soon);
            }
            Some(Queued::Importing) => {
                self.say(entry, AcquisitionState::Importing, lines::IMPORTING);
                return Ok(Pace::Soon);
            }
            Some(Queued::Held(line)) => {
                self.say(entry, AcquisitionState::Searching, line);
                return Ok(Pace::Later);
            }
            None => {}
        }
        if !album.monitored {
            self.drop_kept(entry, lines::SWITCHED_OFF);
            return Ok(Pace::Over);
        }
        if let Some(command) = entry.search_command
            && self
                .client
                .command(command)
                .await?
                .is_some_and(|command| command.is_active())
        {
            self.say(entry, AcquisitionState::Searching, lines::SEARCHING);
            return Ok(Pace::Soon);
        }
        if search_due(entry, self.keeping.albums.now()) && outside_saves(&self.settings.current()).is_ok() {
            return self.search_lidarr(entry).await;
        }
        let line = self.nothing_moves(entry, &state).await?;
        self.say(entry, AcquisitionState::Searching, line);
        Ok(Pace::Later)
    }

    /// Why nothing of the album is on its way.
    async fn nothing_moves(
        &self,
        entry: &KeptAlbum,
        state: &LidarrAlbumImportState,
    ) -> Result<&'static str, LidarrError> {
        Ok(match indexer_health(&self.client.health().await?) {
            IndexerHealth::NoneCanSearch => lines::NO_INDEXER,
            IndexerHealth::Failing => lines::INDEXERS_DOWN,
            IndexerHealth::Healthy => {
                let grabs = self
                    .client
                    .album_history_count(entry.lidarr_album_id, LidarrHistoryEvent::Grabbed)
                    .await?;
                if entry.kind == KeptKind::Song && brought_new(entry, state) {
                    lines::PART
                } else if grabs > entry.grabs_before {
                    lines::LOST_COPY
                } else {
                    lines::NOTHING_YET
                }
            }
        })
    }

    /// The heart is done when its music is here: the whole album, or what Lidarr brought of it
    /// once it stopped bringing more, or the hearted song. None while it is not.
    async fn land_if_here(
        self: &Arc<Self>,
        entry: &KeptAlbum,
        state: &LidarrAlbumImportState,
        nothing_queued: bool,
    ) -> Option<Pace> {
        let new = brought_new(entry, state);
        let here: Vec<&LidarrImportedTrack> = match entry.kind {
            KeptKind::Album if state.is_complete() => state.tracks.iter().collect(),
            KeptKind::Album if new && nothing_queued && entry.step == KeptStep::Waiting => {
                if !self.files_settled(entry, state) {
                    self.say(entry, AcquisitionState::Importing, lines::IMPORTING);
                    return Some(Pace::Soon);
                }
                state.tracks.iter().collect()
            }
            KeptKind::Album => return None,
            KeptKind::Song => {
                let wanted = entry.album();
                let song = state
                    .tracks
                    .iter()
                    .find(|track| track.has_file && match_song(&wanted, track, false).is_some());
                match song {
                    Some(song) => vec![song],
                    None if state.is_complete() => {
                        self.drop_kept(entry, lines::NOT_ON_IT);
                        return Some(Pace::Over);
                    }
                    None => return None,
                }
            }
        };
        let files: Vec<KeptFile> = here
            .iter()
            .filter(|track| track.has_file)
            .filter_map(|track| {
                let path = self.music.local(track.path.as_deref()?)?;
                Some(KeptFile {
                    artist: track.artist.clone().unwrap_or_else(|| entry.artist.clone()),
                    title: track.title.clone(),
                    path: path.to_string_lossy().into_owned(),
                })
            })
            .take(3)
            .collect();
        Some(self.landed(entry, files, state, new).await)
    }

    /// Lidarr imported files for itself: one Octo had at the same place before is Lidarr's now.
    pub(super) fn lidarrs_own_import(&self, lidarr_paths: Vec<String>) {
        let files = self.keeping.files.lock().clone();
        let (Some(files), true) = (files, self.keeps_albums()) else {
            return;
        };
        let paths: Vec<String> = lidarr_paths
            .iter()
            .filter_map(|path| self.music.local(path))
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        tokio::spawn(async move { files.lidarr_placed(&paths).await });
    }

    /// Whether the album's files are the ones the last look found, so no import of it still runs.
    fn files_settled(&self, entry: &KeptAlbum, state: &LidarrAlbumImportState) -> bool {
        let files = file_ids(state);
        self.keeping
            .watched
            .lock()
            .files_seen
            .insert(entry.key(), files.clone())
            .is_some_and(|seen| seen == files)
    }

    async fn landed(
        self: &Arc<Self>,
        entry: &KeptAlbum,
        files: Vec<KeptFile>,
        state: &LidarrAlbumImportState,
        new: bool,
    ) -> Pace {
        let now = self.keeping.albums.now();
        let Some(entry) = self.change(entry, |entry| {
            entry.step = KeptStep::Landed;
            entry.files = files;
            entry.landed_at = Some(now);
        }) else {
            return Pace::Soon;
        };
        let line = landed_line(entry.kind, new, state);
        info!("'{} - {}': {line}", entry.artist, entry.title);
        if let Some(favorites) = &self.keeping.favorites {
            for person in entry.people.iter().filter(|person| person.favorite) {
                favorites.keep(entry.kind, &entry.provider, &entry.external_id, &person.user);
            }
        }
        self.finish_row(&entry, &line);
        if new && !entry.quiet && entry.kind == KeptKind::Album {
            self.notifications.notify(NotificationEvent {
                artist: Some(entry.artist.clone()),
                title: Some(entry.title.clone()),
                track_count: Some(state.track_file_count),
                failed_count: Some((state.track_count - state.track_file_count).max(0)),
                source: Some("Lidarr".into()),
                ..NotificationEvent::new(NotificationEventType::AlbumCompleted)
            });
        }
        let placed = self.keeping.files.lock().clone();
        if let Some(placed) = placed.filter(|_| new) {
            let before = entry.files_before.clone().unwrap_or_default();
            let paths: Vec<String> = state
                .tracks
                .iter()
                .filter(|track| track.has_file && !before.contains(&track.track_file_id))
                .filter_map(|track| self.music.local(track.path.as_deref()?))
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            placed.lidarr_placed(&paths).await;
        }
        if let Some(library) = &self.keeping.library {
            library.trigger_library_scan(true).await;
        }
        self.look_at_landed(&entry).await
    }

    fn finish_row(&self, entry: &KeptAlbum, line: &str) {
        let (Some(tracker), false) = (&self.tracker, entry.quiet) else {
            return;
        };
        let (provider, id) = (entry.provider.as_str(), entry.external_id.as_str());
        tracker.done_line(provider, id, line);
        tracker.let_row_go(provider, id);
        match (entry.kind, entry.files.first()) {
            (KeptKind::Album, _) => tracker.album_done(provider, id),
            (KeptKind::Song, Some(file)) => tracker.imported(
                provider,
                id,
                Some(&entry.artist),
                Some(&entry.title),
                Some(&file.path),
            ),
            (KeptKind::Song, None) => tracker.complete(provider, id, None),
        }
    }

    /// Gives the favorites a landed heart still owes: once the library shows the music, with the
    /// sign-in held since the heart, else at the person's next call ([`Self::give_owed`]).
    async fn look_at_landed(&self, entry: &KeptAlbum) -> Pace {
        let owed: Vec<&KeptPerson> = entry.people.iter().filter(|person| person.favorite).collect();
        let late = entry
            .landed_at
            .is_none_or(|landed| self.keeping.albums.now() - landed > FAVORITE_OWED);
        let (Some(favorites), false, false) = (&self.keeping.favorites, owed.is_empty(), late) else {
            self.keeping.watched.lock().clear_library_stuck(&entry.key());
            self.keeping.albums.remove(&entry.key());
            return Pace::Over;
        };
        let song = match &entry.library_song {
            Some(song) => song.clone(),
            None => {
                let mut found = None;
                for file in &entry.files {
                    found = favorites.library_song(file).await;
                    if found.is_some() {
                        break;
                    }
                }
                let Some(song) = found else {
                    return self.look_in_library_again(entry, favorites.as_ref());
                };
                self.keeping.watched.lock().clear_library_stuck(&entry.key());
                self.change(entry, |entry| entry.library_song = Some(song.clone()));
                song
            }
        };
        for person in owed {
            if favorites.give(entry, &person.user, &song, None).await == Some(true) {
                self.favorite_given(entry, &person.user);
            }
        }
        match self.keeping.albums.get(&entry.key()) {
            Some(_) => Pace::Later,
            None => Pace::Over,
        }
    }

    fn look_in_library_again(&self, entry: &KeptAlbum, favorites: &dyn KeptFavorites) -> Pace {
        let key = entry.key();
        let reason = if entry.files.is_empty() {
            "Octo couldn't map Lidarr's artist folder to its music folder"
        } else {
            favorites
                .diagnostic(&entry.files)
                .unwrap_or("Waiting for the library to list Lidarr's imported songs")
        };
        let (looks, should_warn) = {
            let mut watched = self.keeping.watched.lock();
            let looks = watched.library_looks.entry(key.clone()).or_insert(0);
            *looks += 1;
            let count = *looks;
            let structural = entry.files.is_empty()
                || favorites
                    .diagnostic(&entry.files)
                    .is_some_and(|msg| !msg.starts_with("Waiting"));
            if count >= 2 || structural {
                watched.stuck_favorites.insert(
                    key.clone(),
                    StuckKeptFavorite {
                        artist: entry.artist.clone(),
                        title: entry.title.clone(),
                        reason: reason.to_string(),
                    },
                );
            }
            let due = watched
                .library_warns
                .get(&key)
                .is_none_or(|at| at.elapsed() >= STUCK_WARN_EVERY);
            let should_warn = (count >= 2 || structural) && due;
            if should_warn {
                watched.library_warns.insert(key, Instant::now());
            }
            (count, should_warn)
        };
        if should_warn {
            let sample = entry.files.first().map(|f| f.path.as_str()).unwrap_or("<none>");
            warn!(
                "'{} - {}' landed in Lidarr, but Octo has not starred it after {} look(s): {reason} (sample path: {sample})",
                entry.artist, entry.title, looks
            );
        }
        if looks < CLOSE_LOOKS {
            Pace::Soon
        } else {
            Pace::Later
        }
    }

    pub(super) fn stuck_favorites(&self) -> Vec<StuckKeptFavorite> {
        let open_keys: HashSet<String> = self.keeping.albums.all().into_iter().map(|e| e.key()).collect();
        let mut watched = self.keeping.watched.lock();
        watched.stuck_favorites.retain(|key, _| open_keys.contains(key));
        let mut out: Vec<StuckKeptFavorite> = watched.stuck_favorites.values().cloned().collect();
        out.sort_by(|a, b| a.artist.cmp(&b.artist).then_with(|| a.title.cmp(&b.title)));
        out
    }

    fn favorite_given(&self, entry: &KeptAlbum, user: &str) {
        let left = self.change(entry, |entry| {
            for person in &mut entry.people {
                if dotnet::eq_ignore_case(&person.user, user) {
                    person.favorite = false;
                }
            }
        });
        if left.is_some_and(|entry| !entry.people.iter().any(|person| person.favorite)) {
            self.keeping.albums.remove(&entry.key());
        }
    }

    /// Whether music Lidarr brought waits for `user`'s own sign-in to become their favorite, and
    /// none of their calls tried it lately.
    pub(super) fn owes_favorite(&self, user: &str) -> bool {
        let owed = self
            .keeping
            .albums
            .any(|entry| entry.library_song.is_some() && entry.owes(user));
        if !owed {
            return false;
        }
        let mut watched = self.keeping.watched.lock();
        watched.favorite_tries.retain(|_, at| at.elapsed() < FAVORITE_TRY);
        let key = dotnet::ordinal_ignore_case_key(user.trim());
        if watched.favorite_tries.contains_key(&key) {
            return false;
        }
        watched.favorite_tries.insert(key, Instant::now());
        true
    }

    /// Makes everything `user` is owed a favorite, with the sign-in of a call of theirs.
    pub(super) async fn give_owed(&self, user: &str, sign_in: &SubsonicCredential) {
        let Some(favorites) = &self.keeping.favorites else {
            return;
        };
        for entry in self.keeping.albums.all() {
            let Some(song) = entry.library_song.as_deref().filter(|_| entry.owes(user)) else {
                continue;
            };
            if favorites.give(&entry, user, song, Some(sign_in)).await != Some(true) {
                return;
            }
            self.favorite_given(&entry, user);
        }
    }

    /// `user` took their heart back. Lidarr keeps the album; with nobody left on it, Octo stops
    /// asking for it and turns off the monitoring it turned on.
    pub(super) fn leave_kept(self: &Arc<Self>, provider: &str, external_id: &str, user: &str) {
        let Some(left) = self.keeping.albums.leave(provider, external_id, user) else {
            return;
        };
        if let Some(tracker) = &self.tracker {
            tracker.leave_owner(provider, external_id, user);
        }
        if left.people.is_empty() {
            info!(
                "Nobody wants '{} - {}' from Lidarr any more",
                left.artist, left.title
            );
            self.watch_kept();
        }
    }

    /// Turns off the monitoring Octo turned on for a heart taken back, unless Lidarr already has
    /// or gets some of it or another heart still wants it.
    async fn leave_lidarr(&self, entry: &KeptAlbum, queue: &[LidarrQueueItem]) -> Result<Pace, LidarrError> {
        let key = entry.key();
        let wanted = self.keeping.albums.any(|other| {
            other.key() != key && other.open() && other.foreign_album_id == entry.foreign_album_id
        });
        if !wanted
            && entry.monitored_by_octo
            && entry.lidarr_album_id > 0
            && queued(queue, entry.lidarr_album_id).is_none()
            && let Some(album) = self.client.album(entry.lidarr_album_id).await?
            && album.monitored
            && !brought_new(entry, &self.client.get_album_import_state(album.id).await?)
        {
            self.client.set_album_monitored(album.id, false).await?;
            info!("Lidarr no longer monitors '{} - {}'", entry.artist, entry.title);
        }
        self.keeping.albums.remove(&key);
        Ok(Pace::Over)
    }

    /// Lidarr turned out not to know the album: the heart runs again, so the sources after Lidarr
    /// get their turn.
    fn give_back(&self, entry: &KeptAlbum) {
        if entry.quiet {
            info!(
                "Lidarr does not know '{} - {}'; quiet request stops here",
                entry.artist, entry.title
            );
            self.keeping.albums.remove(&entry.key());
            return;
        }
        let back = self.keeping.back.lock().clone();
        let Some(back) = back else {
            self.drop_kept(entry, lines::UNKNOWN);
            return;
        };
        info!(
            "Lidarr does not know '{} - {}'; the heart goes on without it",
            entry.artist, entry.title
        );
        self.keeping.albums.remove(&entry.key());
        if let Some(tracker) = &self.tracker {
            if entry.kind == KeptKind::Album {
                for user in entry.users() {
                    tracker.leave_owner(&entry.provider, &entry.external_id, &user);
                }
            } else {
                tracker.let_row_go(&entry.provider, &entry.external_id);
            }
        }
        back(entry);
    }

    /// Octo stops waiting for the heart, and its row says why.
    fn drop_kept(&self, entry: &KeptAlbum, line: &str) {
        info!("'{} - {}': {line}", entry.artist, entry.title);
        self.keeping.albums.remove(&entry.key());
        self.end_row(entry, line);
    }

    fn end_row(&self, entry: &KeptAlbum, line: &str) {
        let (Some(tracker), false) = (&self.tracker, entry.quiet) else {
            return;
        };
        let (provider, id) = (entry.provider.as_str(), entry.external_id.as_str());
        self.say(entry, AcquisitionState::Searching, line);
        tracker.let_row_go(provider, id);
        match entry.kind {
            KeptKind::Album => tracker.album_failed(provider, id, Some(line)),
            KeptKind::Song => tracker.fail_wants(provider, id, &entry.users(), Some(line)),
        }
    }

    /// Opens the heart's row for everyone it is for; it stays while Lidarr works on it.
    fn open_row(&self, entry: &KeptAlbum, line: &str) {
        let (Some(tracker), false, false) = (&self.tracker, entry.quiet, entry.people.is_empty()) else {
            return;
        };
        let (provider, id) = (entry.provider.as_str(), entry.external_id.as_str());
        let album = match entry.kind {
            KeptKind::Album => {
                tracker.hold_album_row(provider, id, &entry.users(), line, false);
                Some(entry.title.as_str())
            }
            KeptKind::Song => {
                tracker.hold_row(provider, id, &entry.users(), line, false);
                None
            }
        };
        tracker.describe(provider, id, Some(&entry.artist), Some(&entry.title), album);
    }

    /// Puts `line` on the heart's row.
    fn say(&self, entry: &KeptAlbum, state: AcquisitionState, line: &str) {
        let (Some(tracker), false, false) = (&self.tracker, entry.quiet, entry.people.is_empty()) else {
            return;
        };
        let (provider, id) = (entry.provider.as_str(), entry.external_id.as_str());
        if !tracker.is_held(provider, id) {
            self.open_row(entry, line);
        }
        tracker.stage(provider, id, state, Some("Lidarr"), Some(line));
    }

    /// Whether a handed heart of the song or album is still on its way or waits to be a favorite,
    /// for `user` when one is named.
    pub(super) fn keeps_heart(&self, provider: &str, external_id: &str, user: Option<&str>) -> bool {
        self.keeping.albums.any(|entry| {
            entry.step != KeptStep::Leaving
                && entry.is_heart(provider, external_id)
                && user.is_none_or(|user| entry.is_for(user))
        })
    }

    /// Whether a handed heart still brings the song for `person`.
    pub(super) fn keeps_want(&self, provider: &str, external_id: &str, person: &str) -> bool {
        self.keeping.albums.any(|entry| {
            entry.open()
                && entry.kind == KeptKind::Song
                && entry.is_heart(provider, external_id)
                && (person.trim().is_empty() || entry.is_for(person))
        })
    }
}

#[cfg(test)]
#[path = "lidarr_keeping_tests.rs"]
mod tests;
