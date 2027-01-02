//! Hand-written fakes for the acquisition tests: the download service, the Lidarr heart
//! acquisition service and the metadata service, an offline Soulseek link, and `until`.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use octo_core::fingerprint::heart_gate::{AcquisitionOrigin, HeartGate};
use octo_core::models::domain::{Album, Artist, Song};
use octo_core::models::download::DownloadInfo;
use octo_core::models::search::SearchResult;
use octo_core::models::subsonic::ExternalPlaylist;
use octo_core::settings::DownloadSource;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use crate::services::i_download_service::{AudioStream, DirectStreamInfo, IDownloadService};
use crate::services::i_music_metadata_service::IMusicMetadataService;
use crate::services::library::ReplacementHandoff;
use crate::services::lidarr::ILidarrHeartAcquisitionService;
use crate::services::soulseek::ISoulseekLink;
use crate::services::soulseek::soulseek_link::{SoulseekLinkState, SoulseekServerReading};

/// Waits for a condition, and gives up only where it would never hold: after a minute.
pub(crate) async fn until(condition: impl Fn() -> bool) {
    for _ in 0..6000 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the condition never held");
}

type AlbumAnswer = Box<dyn FnMut(DownloadSource, bool) -> anyhow::Result<bool> + Send>;

/// One album call: provider, album, source, suppress summary, requested by.
pub(crate) type AlbumCall = (String, String, DownloadSource, bool, Option<Vec<String>>);

/// The download service: album walks answer `false` unless told otherwise, and every call is
/// recorded.
pub(crate) struct FakeDownloads {
    album: Mutex<AlbumAnswer>,
    pub album_calls: Mutex<Vec<AlbumCall>>,
    pub remaining_calls: Mutex<usize>,
    /// The album listings held (`hold <n> <album id>`), finished (`finish <n>`) and let go
    /// (`let go <n>`), in order.
    pub listings: Mutex<Vec<String>>,
    /// The lossless member of each album call made through `download_album_with_member`.
    pub album_members: Mutex<Vec<Option<crate::services::common::LosslessMember>>>,
}

impl Default for FakeDownloads {
    fn default() -> Self {
        FakeDownloads {
            album: Mutex::new(Box::new(|_, _| Ok(false))),
            album_calls: Mutex::new(Vec::new()),
            remaining_calls: Mutex::new(0),
            listings: Mutex::new(Vec::new()),
            album_members: Mutex::new(Vec::new()),
        }
    }
}

impl FakeDownloads {
    /// Answers album walks with `answer(source, suppress_summary)`.
    pub fn albums(answer: impl FnMut(DownloadSource, bool) -> anyhow::Result<bool> + Send + 'static) -> Self {
        let fake = FakeDownloads::default();
        *fake.album.lock() = Box::new(answer);
        fake
    }

    pub fn album_sources(&self) -> Vec<DownloadSource> {
        self.album_calls.lock().iter().map(|c| c.2).collect()
    }
}

#[async_trait]
impl IDownloadService for FakeDownloads {
    async fn download_song(&self, _: &str, _: &str, _: &CancellationToken) -> anyhow::Result<String> {
        anyhow::bail!("not set up")
    }

    async fn download_and_stream(
        &self,
        _: &str,
        _: &str,
        _: &CancellationToken,
    ) -> anyhow::Result<AudioStream> {
        anyhow::bail!("not set up")
    }

    fn download_remaining_album_tracks_in_background(&self, _: &str, _: &str, _: &str) {
        *self.remaining_calls.lock() += 1;
    }

    async fn execute_acquisition(
        &self,
        _: &str,
        _: &str,
        _: bool,
        _: bool,
        _: Option<DownloadSource>,
        _: &CancellationToken,
        _: Option<Vec<String>>,
        _: bool,
        _: Option<Arc<ReplacementHandoff>>,
    ) -> anyhow::Result<String> {
        anyhow::bail!("not set up")
    }

    async fn download_album_with_source(
        &self,
        provider: &str,
        album: &str,
        source: DownloadSource,
        suppress_summary: bool,
        _: &CancellationToken,
        requested_by: Option<Vec<String>>,
    ) -> anyhow::Result<bool> {
        self.album_calls.lock().push((
            provider.to_string(),
            album.to_string(),
            source,
            suppress_summary,
            requested_by,
        ));
        (self.album.lock())(source, suppress_summary)
    }

    async fn download_album_with_member(
        &self,
        provider: &str,
        album: &str,
        source: DownloadSource,
        suppress_summary: bool,
        cancellation_token: &CancellationToken,
        requested_by: Option<Vec<String>>,
        lossless_member: Option<crate::services::common::LosslessMember>,
    ) -> anyhow::Result<bool> {
        self.album_members.lock().push(lossless_member);
        self.download_album_with_source(
            provider,
            album,
            source,
            suppress_summary,
            cancellation_token,
            requested_by,
        )
        .await
    }

    fn hold_album_listing(&self, _: &str, album: &Album) -> Option<u64> {
        let mut listings = self.listings.lock();
        let hold = listings.iter().filter(|line| line.starts_with("hold ")).count() as u64 + 1;
        listings.push(format!("hold {hold} {}", album.id));
        Some(hold)
    }

    async fn finish_album_listing(&self, _: &str, _: &Album, hold: u64) {
        self.listings.lock().push(format!("finish {hold}"));
    }

    fn let_go_album_listing(&self, hold: u64) {
        self.listings.lock().push(format!("let go {hold}"));
    }

    fn get_download_status(&self, _: &str) -> Option<DownloadInfo> {
        None
    }

    async fn get_local_path_if_exists(&self, _: &str, _: &str) -> Option<String> {
        None
    }

    async fn is_available(&self) -> bool {
        true
    }

    async fn get_direct_stream(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: Option<&crate::services::i_download_service::StreamPlay>,
        _: &CancellationToken,
    ) -> anyhow::Result<Option<DirectStreamInfo>> {
        Ok(None)
    }
}

type LidarrAnswer = Box<dyn FnMut(&str, &str, bool) -> anyhow::Result<bool> + Send>;

/// One Lidarr call: provider, external id, notify on failure, requested by.
pub(crate) type LidarrCall = (String, String, bool, Option<String>);

/// The Lidarr heart acquisition service: `false` unless told otherwise, every call recorded.
pub(crate) struct FakeLidarr {
    track: Mutex<LidarrAnswer>,
    album: Mutex<LidarrAnswer>,
    pub track_calls: Mutex<Vec<LidarrCall>>,
    pub album_calls: Mutex<Vec<LidarrCall>>,
    /// Why each call ran and how many gates it carried, track and album calls in order.
    pub origins: Mutex<Vec<(AcquisitionOrigin, usize)>>,
    /// Every song's artist already has music in Lidarr, which is left alone.
    pub left_alone: Mutex<bool>,
    /// What the next track call waits on when Lidarr is last, read once.
    pub waits: Mutex<Option<crate::services::lidarr::LidarrWaits>>,
    /// Each `unhearted` call: provider, external id, user.
    pub unhearted: Mutex<Vec<(String, String, String)>>,
    /// The songs `follows_heart` answers true for, as `provider:id`.
    pub follows: Mutex<HashSet<String>>,
    /// The people `follows_for` answers true for, as `provider:id:person` in lower case. A song
    /// with none listed answers as `follows_heart` does, for everyone.
    pub follows_people: Mutex<HashSet<String>>,
    /// The wants `holds_want` answers true for, as `provider:id:person`.
    pub holds: Mutex<HashSet<String>>,
    /// When set, a track call waits until the test notifies it (after it is recorded).
    pub track_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// The next track call panics once it is let through.
    pub panic_next_track: AtomicBool,
    /// How many track calls panicked.
    pub panics: AtomicUsize,
    /// Hearted albums are left to Lidarr for good.
    pub keeps: AtomicBool,
    /// Lidarr does not know what it is handed.
    pub keeps_unknown: AtomicBool,
    /// Each hand-over: album or song, id, why, and whether no other source follows.
    pub hand_overs: Mutex<Vec<(&'static str, String, AcquisitionOrigin, bool)>>,
    /// The ids of songs on an album Lidarr already gets and keeps.
    pub on_kept_album: Mutex<HashSet<String>>,
}

impl Default for FakeLidarr {
    fn default() -> Self {
        FakeLidarr {
            track: Mutex::new(Box::new(|_, _, _| Ok(false))),
            album: Mutex::new(Box::new(|_, _, _| Ok(false))),
            track_calls: Mutex::new(Vec::new()),
            album_calls: Mutex::new(Vec::new()),
            origins: Mutex::new(Vec::new()),
            left_alone: Mutex::new(false),
            waits: Mutex::new(None),
            unhearted: Mutex::new(Vec::new()),
            follows: Mutex::new(HashSet::new()),
            follows_people: Mutex::new(HashSet::new()),
            holds: Mutex::new(HashSet::new()),
            track_gate: Mutex::new(None),
            panic_next_track: AtomicBool::new(false),
            panics: AtomicUsize::new(0),
            keeps: AtomicBool::new(false),
            keeps_unknown: AtomicBool::new(false),
            hand_overs: Mutex::new(Vec::new()),
            on_kept_album: Mutex::new(HashSet::new()),
        }
    }
}

impl FakeLidarr {
    /// A Lidarr hearted albums are left to.
    pub fn keeping() -> Self {
        let fake = FakeLidarr::default();
        fake.keeps.store(true, Ordering::SeqCst);
        fake
    }

    fn handed(&self, what: &'static str, id: &str, origin: AcquisitionOrigin, last: bool) -> bool {
        self.hand_overs.lock().push((what, id.to_string(), origin, last));
        !self.keeps_unknown.load(Ordering::SeqCst)
    }

    pub fn tracks(
        self,
        answer: impl FnMut(&str, &str, bool) -> anyhow::Result<bool> + Send + 'static,
    ) -> Self {
        *self.track.lock() = Box::new(answer);
        self
    }

    pub fn albums(
        self,
        answer: impl FnMut(&str, &str, bool) -> anyhow::Result<bool> + Send + 'static,
    ) -> Self {
        *self.album.lock() = Box::new(answer);
        self
    }

    /// Answers the album calls from now on with `answer`.
    pub fn answer_albums(
        &self,
        answer: impl FnMut(&str, &str, bool) -> anyhow::Result<bool> + Send + 'static,
    ) {
        *self.album.lock() = Box::new(answer);
    }

    /// The calls with exactly these arguments (any asker).
    pub fn track_calls_for(&self, provider: &str, id: &str, notify: bool) -> usize {
        self.track_calls
            .lock()
            .iter()
            .filter(|c| c.0 == provider && c.1 == id && c.2 == notify)
            .count()
    }

    pub fn album_calls_for(&self, provider: &str, id: &str, notify: bool) -> usize {
        self.album_calls
            .lock()
            .iter()
            .filter(|c| c.0 == provider && c.1 == id && c.2 == notify)
            .count()
    }

    pub fn calls(&self) -> usize {
        self.track_calls.lock().len() + self.album_calls.lock().len()
    }
}

#[async_trait]
impl ILidarrHeartAcquisitionService for FakeLidarr {
    async fn try_acquire_track(
        &self,
        provider: &str,
        external_id: &str,
        notify_failure: bool,
        requested_by: Option<&str>,
        origin: AcquisitionOrigin,
        gates: &[HeartGate],
    ) -> anyhow::Result<bool> {
        self.origins.lock().push((origin, gates.len()));
        self.track_calls.lock().push((
            provider.into(),
            external_id.into(),
            notify_failure,
            requested_by.map(str::to_string),
        ));
        let gate = self.track_gate.lock().clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        if self.panic_next_track.swap(false, Ordering::SeqCst) {
            self.panics.fetch_add(1, Ordering::SeqCst);
            panic!("a Lidarr track call a test asked to panic");
        }
        (self.track.lock())(provider, external_id, notify_failure)
    }

    async fn try_acquire_album(
        &self,
        provider: &str,
        external_id: &str,
        notify_failure: bool,
        requested_by: Option<&str>,
        origin: AcquisitionOrigin,
        gates: &[HeartGate],
    ) -> anyhow::Result<bool> {
        self.origins.lock().push((origin, gates.len()));
        self.album_calls.lock().push((
            provider.into(),
            external_id.into(),
            notify_failure,
            requested_by.map(str::to_string),
        ));
        (self.album.lock())(provider, external_id, notify_failure)
    }

    fn keeps_albums(&self) -> bool {
        self.keeps.load(Ordering::SeqCst)
    }

    async fn hand_over_album(
        &self,
        _: &str,
        external_id: &str,
        _: Option<&str>,
        origin: AcquisitionOrigin,
        last: bool,
    ) -> bool {
        self.handed("album", external_id, origin, last)
    }

    async fn hand_over_song(
        &self,
        _: &str,
        external_id: &str,
        _: Option<&str>,
        origin: AcquisitionOrigin,
        last: bool,
    ) -> bool {
        self.handed("song", external_id, origin, last)
    }

    fn joins_kept_album(
        &self,
        _: &str,
        external_id: &str,
        _: Option<&str>,
        origin: AcquisitionOrigin,
    ) -> bool {
        origin != AcquisitionOrigin::Replacement && self.on_kept_album.lock().contains(external_id)
    }

    fn left_alone(&self, _: &str, _: &str) -> bool {
        *self.left_alone.lock()
    }

    fn waits_on(&self, _: &str, _: &str) -> Option<crate::services::lidarr::LidarrWaits> {
        self.waits.lock().take()
    }

    fn unhearted(&self, provider: &str, external_id: &str, user: &str) {
        self.unhearted
            .lock()
            .push((provider.to_string(), external_id.to_string(), user.to_string()));
    }

    fn follows_heart(&self, provider: &str, external_id: &str) -> bool {
        self.follows.lock().contains(&format!("{provider}:{external_id}"))
    }

    fn follows_for(&self, provider: &str, external_id: &str, user: &str) -> bool {
        let song = format!("{provider}:{external_id}:");
        let people = self.follows_people.lock();
        if people.iter().any(|known| known.starts_with(&song)) {
            return people.contains(&format!("{song}{}", user.trim().to_lowercase()));
        }
        self.follows_heart(provider, external_id)
    }

    fn holds_want(&self, provider: &str, external_id: &str, person: &str) -> bool {
        self.holds
            .lock()
            .contains(&format!("{provider}:{external_id}:{}", person.to_lowercase()))
    }
}

type DurationsHook = Arc<dyn Fn(bool) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// The metadata service: songs and albums by id, a hit per (artist, title), and hooks
/// on the durations pass and the prewarm.
#[derive(Default)]
pub(crate) struct FakeMetadata {
    pub songs: Mutex<HashMap<(String, String), Song>>,
    pub albums: Mutex<HashMap<(String, String), Album>>,
    pub hits: Mutex<HashMap<(String, String), Song>>,
    pub durations: Mutex<Option<DurationsHook>>,
    pub prewarmed: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// The length the registry holds for a song now, by title, for a refresh to read.
    pub lengths_now: Mutex<HashMap<String, i32>>,
    /// What every album search answers, and how many were made.
    pub album_hits: Mutex<Vec<Album>>,
    pub album_searches: Mutex<usize>,
    pub artist_hits: Mutex<Vec<Artist>>,
    /// What the catalog's own track search answers; None is "could not answer".
    pub catalog_tracks: Mutex<Option<Vec<(String, String)>>>,
    /// How long an album listing takes to answer.
    pub album_wait: Mutex<Option<std::time::Duration>>,
}

#[async_trait]
impl IMusicMetadataService for FakeMetadata {
    async fn search_songs(&self, _: &str, _: i32) -> Vec<Song> {
        Vec::new()
    }

    async fn search_songs_by_artist_title(
        &self,
        artist: &str,
        title: &str,
        _: i32,
        _: Option<i32>,
        _: Option<(i32, octo_core::soulseek::catalog_length::CatalogSource)>,
    ) -> Vec<Song> {
        self.hits
            .lock()
            .get(&(artist.to_string(), title.to_string()))
            .cloned()
            .into_iter()
            .collect()
    }

    async fn resolve_top_durations(&self, _songs: &mut [Song], background: bool) {
        let hook = self.durations.lock().clone();
        if let Some(hook) = hook {
            hook(background).await;
        }
    }

    async fn search_catalog_tracks(
        &self,
        _: &str,
        _: i32,
    ) -> Option<Vec<crate::services::i_music_metadata_service::CatalogHit>> {
        self.catalog_tracks.lock().clone().map(|rows| {
            rows.into_iter()
                .map(
                    |(artist, title)| crate::services::i_music_metadata_service::CatalogHit {
                        artist,
                        title,
                        seconds: None,
                    },
                )
                .collect()
        })
    }

    fn refresh_outside_songs(&self, songs: &mut [Song]) {
        let lengths = self.lengths_now.lock();
        for song in songs {
            if let Some(&seconds) = lengths.get(&song.title) {
                song.duration = Some(seconds);
            }
        }
    }

    async fn prewarm_you_tube_ids(&self, _songs: &[Song], top_n: usize) {
        if top_n == 12
            && let Some(hook) = self.prewarmed.lock().clone()
        {
            hook();
        }
    }

    async fn search_albums(&self, _: &str, _: i32) -> Vec<Album> {
        *self.album_searches.lock() += 1;
        self.album_hits.lock().clone()
    }

    async fn search_artists(&self, _: &str, _: i32) -> Vec<Artist> {
        self.artist_hits.lock().clone()
    }

    async fn search_all(&self, _: &str, _: i32, _: i32, _: i32) -> SearchResult {
        SearchResult::default()
    }

    async fn get_song(&self, provider: &str, id: &str) -> Option<Song> {
        self.songs
            .lock()
            .get(&(provider.to_string(), id.to_string()))
            .cloned()
    }

    async fn get_album(&self, provider: &str, id: &str) -> Option<Album> {
        let wait = *self.album_wait.lock();
        if let Some(wait) = wait {
            tokio::time::sleep(wait).await;
        }
        self.albums
            .lock()
            .get(&(provider.to_string(), id.to_string()))
            .cloned()
    }

    async fn get_artist(&self, _: &str, _: &str) -> Option<Artist> {
        None
    }

    async fn get_artist_albums(&self, _: &str, _: &str) -> Vec<Album> {
        Vec::new()
    }

    async fn search_playlists(&self, _: &str, _: i32) -> Vec<ExternalPlaylist> {
        Vec::new()
    }

    async fn get_playlist(&self, _: &str, _: &str) -> Option<ExternalPlaylist> {
        None
    }

    async fn get_playlist_tracks(&self, _: &str, _: &str) -> Vec<Song> {
        Vec::new()
    }
}

/// slskd is offline, and a Soulseek heart would wait up to six hours.
pub(crate) struct OfflineLink;

#[async_trait]
impl ISoulseekLink for OfflineLink {
    async fn read(&self, _fresh: bool) -> Option<SoulseekServerReading> {
        Some(SoulseekServerReading::new(
            SoulseekLinkState::NotLoggedIn,
            Some("Disconnecting".into()),
            None,
            None,
        ))
    }

    fn hold_limit(&self) -> TimeDelta {
        TimeDelta::hours(6)
    }

    fn utc_now(&self) -> DateTime<Utc> {
        Utc::now()
    }

    async fn wait_for_login(&self, _deadline_utc: DateTime<Utc>) -> bool {
        std::future::pending::<()>().await;
        false
    }
}

/// slskd is logged in.
pub(crate) struct LoggedInLink;

#[async_trait]
impl ISoulseekLink for LoggedInLink {
    async fn read(&self, _fresh: bool) -> Option<SoulseekServerReading> {
        Some(SoulseekServerReading::new(
            SoulseekLinkState::LoggedIn,
            None,
            None,
            None,
        ))
    }

    fn hold_limit(&self) -> TimeDelta {
        TimeDelta::hours(6)
    }

    fn utc_now(&self) -> DateTime<Utc> {
        Utc::now()
    }

    async fn wait_for_login(&self, _deadline_utc: DateTime<Utc>) -> bool {
        true
    }
}

/// Soulseek is switched off: no step uses it.
pub(crate) struct OffLink;

#[async_trait]
impl ISoulseekLink for OffLink {
    async fn read(&self, _fresh: bool) -> Option<SoulseekServerReading> {
        None
    }

    fn hold_limit(&self) -> TimeDelta {
        TimeDelta::hours(6)
    }

    fn utc_now(&self) -> DateTime<Utc> {
        Utc::now()
    }

    async fn wait_for_login(&self, _deadline_utc: DateTime<Utc>) -> bool {
        false
    }

    fn is_off(&self) -> bool {
        true
    }
}

/// A length catalog that knows no track: a download or a walk goes on with no expectation.
pub(crate) struct NoLengths;

#[async_trait]
impl crate::services::common::expected_length::LengthCatalog for NoLengths {
    async fn isrc_track(
        &self,
        _isrc: &str,
        _bulk: bool,
    ) -> octo_core::metadata::deezer_metadata_service::CatalogTrackAnswer {
        octo_core::metadata::deezer_metadata_service::CatalogTrackAnswer::found(Vec::new())
    }

    async fn track(
        &self,
        _artist: &str,
        _title: &str,
        _bulk: bool,
    ) -> crate::services::metadata::deezer_metadata_service::TrackAnswer {
        crate::services::metadata::deezer_metadata_service::TrackAnswer::Missing
    }
}

/// A length catalog that never answers, counting every question and those on the bulk lane.
#[derive(Default)]
pub(crate) struct BusyLengths {
    pub(crate) asked: std::sync::atomic::AtomicUsize,
    pub(crate) bulk: std::sync::atomic::AtomicUsize,
}

impl BusyLengths {
    fn note(&self, bulk: bool) {
        use std::sync::atomic::Ordering;
        self.asked.fetch_add(1, Ordering::SeqCst);
        if bulk {
            self.bulk.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[async_trait]
impl crate::services::common::expected_length::LengthCatalog for BusyLengths {
    async fn isrc_track(
        &self,
        _isrc: &str,
        bulk: bool,
    ) -> octo_core::metadata::deezer_metadata_service::CatalogTrackAnswer {
        self.note(bulk);
        octo_core::metadata::deezer_metadata_service::CatalogTrackAnswer::busy()
    }

    async fn track(
        &self,
        _artist: &str,
        _title: &str,
        bulk: bool,
    ) -> crate::services::metadata::deezer_metadata_service::TrackAnswer {
        self.note(bulk);
        crate::services::metadata::deezer_metadata_service::TrackAnswer::NoAnswer
    }
}
