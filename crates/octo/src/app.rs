//! The application's shared state: one `Arc` per service, built once at startup and shared by
//! every handler and worker.
//!
//! # Adding a service
//!
//! 1. Add a field to [`AppInner`], holding the service as `Arc<YourService>` (or a type that is
//!    already a cheap handle). Name it after the service type in snake case
//!    (`SubsonicProxyService` → `subsonic_proxy`), and put a `///` line on it saying what it
//!    is for.
//! 2. Construct it in [`AppState::build`] (production) **and** in [`AppState::for_tests`]
//!    (handler tests), in dependency order: a service is built after everything it holds.
//!    Every service is built eagerly here, which is fine unless its constructor does I/O.
//! 3. A service that also runs in the background is one `Arc` field plus a worker: register its
//!    loop with `state.workers.register("Name", ...)` in [`AppState::build`], capturing a clone
//!    of the `Arc`. Never start work from a constructor.
//! 4. Settings: services read `state.settings.current()` at the point of use (they follow
//!    changes live), or copy a value out in their constructor and say so (it applies on
//!    restart).
//!
//! Handlers take `State(state): State<AppState>` and reach services as `state.settings`,
//! `state.restart_tracker`, ... through [`Deref`](std::ops::Deref).

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use octo_core::common::Clock;
use octo_core::fingerprint::heart_gate::{HeardRecord, WaitingFor};
use octo_core::places::PlaceIndex;
use octo_core::settings::{AppSettings, RestartTracker, SettingsFileWriter, SettingsStore};
use octo_core::tagging::{CatalogLookup, FingerprintVerifier, ReleaseIdentifier, ReleaseLookup, TagPreview};
use octo_media::audio::{AudioFingerprinter, ILoudnessMeter, LoudnessMeter, SpectrumAnalyzer};
use octo_subsonic::SubsonicResponseBuilder;
use tokio_util::sync::CancellationToken;

use crate::services::accounts::{ACCOUNTS_DB, AccountService};
use crate::services::admin::{
    AdminRecoveryCode, AdminRoleCheck, BrowseSessionStore, DirectoryBrowser, SignInThrottle,
};
use crate::services::common::{
    AcquisitionActivity, AcquisitionTracker, AcquisitionWorker, AlbumWalks, CacheCleanupService,
    CatalogBlanks, DownloadArrivals, DownloadConcurrency, DownloadCore, DownloadLogKeeper, DownloadPicks,
    DownloadServices, ExternalSearchService, FamilyHooks, GateParkedStore, HeartAcquisitionCoordinator,
    HeartCoordinatorExtras, MeterPreview, MusicFolder, SongFinder, SongFinderServices, SoulseekHoldResumer,
    SoulseekHoldStore, StarNavidrome, StarOnArrival, TrackAcquisitionQueue, TrackerServices,
    member_visibility,
};
use crate::services::cover_art::{
    AlbumCoverFinder, CoverArtAggregator, CoverArtArchiveLookup, CoverUpgradeJournal, CoverUpgradeServices,
    CoverUpgradeStore, CoverUpgradeWorker, DeezerCoverArtLookup, DownloadCoverResolver, IAlbumCoverFinder,
    ICoverArtSource, ITunesCoverArtLookup, LastFmCoverArtLookup, LocalCoverCache,
};
use octo_media::cover::CoverArtService;

use crate::services::apple::{AppleCatalog, ApplePace, PaceConfig, ServerStore};
use crate::services::backup::{BackupRegistry, BackupSeams, BackupService, ScryptParams, StoreSource};
use crate::services::charts::{AppleMusicPages, ChartCountryStore, ChartsWarmWorker, GenreNames};
use crate::services::common::HeartGates;
use crate::services::common::IAcquisitionActivity;
use crate::services::common::TopSongsService;
use crate::services::common::album_gates::AlbumGates;
use crate::services::config_folder::ConfigFolder;
use crate::services::cover_art::{AnimatedArt, ArtworkHints, HintedArtwork, SourceArtworkLookup};
use crate::services::family::LibraryWriteGate as FamilyWriteGate;
use crate::services::family::family_playlist_store::FamilyKept;
use crate::services::family::pool::MemberStars;
use crate::services::family::request_service::{
    FamilyEvents, FixRequestRunner, LiveRequestCatalog, LiveRequestFetcher, RequestParts, RequestService,
};
use crate::services::family::{
    AnswerRules, AudioGate, DeviceRegistry, FamilyPlacement, FamilyPlaylistStore, FamilyPool,
    FamilyPoolStore, FamilyStore, FamilyVault, LibraryIndex, MemberBridge, MemberCopies, MemberCredentials,
    NavidromeAdmin, NavidromeMemberStars, PersonalLibrary, PlayerCaps, PoolParts, RequestStore, SavedStore,
    ScopeResolver, family_service::FamilyService,
};
use crate::services::fingerprint::acoust_id_link::link_file;
use crate::services::fingerprint::catalog_clip::CatalogClip;
use crate::services::fingerprint::download_verification_service::HeartParts;
use crate::services::fingerprint::heard_master_check::HeardMasterCheck;
use crate::services::fingerprint::preview_check::PreviewSource;
use crate::services::fingerprint::{
    AcoustIdClient, AcoustIdRateLimitHandler, AcoustIdRateLimiter, DownloadVerificationService,
    MusicBrainzClient,
};
use crate::services::gate::KeeperSlot;
use crate::services::gate::file_lock::{file_locks, streams};
use crate::services::gate::library_read::LockedFacts;
use crate::services::gate::tag_journal::FileTagJournal;
use crate::services::gate::tag_journal::TagJournal;
use crate::services::gate::{
    GateOptions, GateParts, Locks, PlacementGate, RootSpawner, TargetChecker, UNROOTED,
};
use crate::services::health::keep_marks::MemberMarks;
use crate::services::health::keep_marks::{KeepMarks, KeepMarksParts};
use crate::services::health::library_health_service::HealthDuplicateFixer;
use crate::services::health::member_marks::NavidromeMemberMarks;
use crate::services::health::member_marks::{OwnMemberMarks, OwnMemberStars};
use crate::services::health::{HealthServices, LibraryHealthService};
use crate::services::http_client_factory;
use crate::services::i_download_service::IDownloadService;
use crate::services::i_music_metadata_service::IMusicMetadataService;
use crate::services::imports::import_likes::LikeKeeper;
use crate::services::imports::like_keeper::{NavidromeLikeKeeper, OwnLikeKeeper};
use crate::services::last_fm::last_fm_key::LastFmKey;
use crate::services::last_fm::{
    FfmpegLastFmRadioAudioTranscoder, LastFmRadioRecommendationService, LastFmRadioRefreshQueue,
    LastFmRadioRefreshWorker, LastFmRadioStateStore, LastFmRadioStreamService, LastFmRadioStreamServiceParts,
    LastFmRadioStreamSessionStore, LastFmRadioTrackCache, LastFmRadioWarmupService, LastFmScrobbleService,
    LastFmService, RandomRadioTuneInSelector,
};
use crate::services::last_fm::{ILastFmRadioAudioTranscoder, IRadioTuneInSelector};
use crate::services::library::album_rule::{
    DEFAULT_ALBUM_PID, LibraryRule, NavidromeRuleSettings, RuleSource, ServerInfoFn, classify,
};
use crate::services::library::artist_country::{self, ArtistCountryLookup, CountryLibrary};
use crate::services::library::bad_copy_registry::{BAD_COPIES_FILENAME, BadCopyRegistry};
use crate::services::library::edit_written::{EditWritten, LibraryWrittenSources};
use crate::services::library::explicit_backfill::{
    ExplicitBackfill, ExplicitBackfillServices, ExplicitBackfillStore,
};
use crate::services::library::for_you_lists::NewReleasesBuilder;
use crate::services::library::generated_playlist_service::ForYouServices;
use crate::services::library::join_evidence::JournalJoins;
use crate::services::library::library_api::{LibraryApi, LibraryApiSlot, LibraryKind, NavidromeLibraryApi};
use crate::services::library::library_edit_service::{
    LibraryEditService, LibraryEditServices, LibraryRescan,
};
use crate::services::library::library_review_sweep_worker::SweepVerification;
use crate::services::library::library_review_sweep_worker::{CatalogSweepClip, KeylessSweep};
use crate::services::library::library_review_sweep_worker::{OtherListeners, OwnOtherListeners};
use crate::services::library::library_snapshot::{ScanMark, ScanProbe};
use crate::services::library::library_tag_edits::TagEditJournal;
use crate::services::library::library_write_gate::LibraryWriteGate;
use crate::services::library::library_youtube_check::{
    AppYoutubeChecker, LibraryYoutubeCheck, YoutubeCheckStore,
};
use crate::services::library::navidrome_song_list;
use crate::services::library::own_library_api::LibraryStore;
use crate::services::library::own_library_api::{OwnLibraryApi, OwnLibraryParts};
use crate::services::library::tidy::worker::ListSongs;
use crate::services::library::tidy::{TidyJournal, TidyServices, TidyStore, TidyWorker};
use crate::services::library::upgrade_queue::{KeptRechecks, UpgradeAsk};
use crate::services::library::{
    ActionDrivers, CandidateCheckDeps, FixJobObserver, FixSpecStore, HeartOwnership, LibraryActionExecutor,
    LibraryActionExecutorParts, LibraryActionJournal, LibraryActionPlaylistWorker, LibraryActionQuarantine,
    LibraryActionRatingWorker, LibraryOwnership, MissingRows, NavidromePlaylistApi,
    NavidromeSongPathResolver, NoticeQueue, OwnershipNavidrome, RejectionStore, SongAnswers, SongFixParts,
    SongFixService, UpgradeQueue, UpgradeSources,
};
use crate::services::library::{AlbumOwnership, AlbumRuleReader, GeneratedPlaylistService, LibrarySnapshot};
use crate::services::library::{ChartPlaylistService, LibraryMatchCache};
use crate::services::library::{
    DuplicateScanWorker, EditServiceSweepEdits, ExecutorSweepReplacer, FingerprintSweepVerifier,
    IdentitySweepStore, LibraryIdentitySweep, LibraryIdentitySweepParts, LibraryReviewSweepParts,
    LibraryReviewSweepWorker, MusicBrainzRecordingFacts, MusicBrainzReleaseTracks, NavidromeOtherListeners,
    NoticePlaylistWorker, QualityUpgradeStore, QualityUpgradeWorker, ReviewSweepStore, SnapshotSweepLibrary,
    UpgradeWorker, UpgradeWorkerParts,
};
use crate::services::lidarr::{
    ILidarrHeartAcquisitionService, ILidarrTrackFetcher, KeptAlbum, KeptKind, LidarrAlbumClaims,
    LidarrClient, LidarrFiles, LidarrHeartAcquisitionService, LidarrHeartExtras, LidarrImportHandoff,
    LidarrKeptAlbums, LidarrPendingAlbums, LidarrTrackFetcher,
};
use crate::services::listen_brainz::{ListenBrainzRadioClient, ListenBrainzService};
use crate::services::local::DownloadHistoryService;
use crate::services::local::{ILocalLibraryService, LocalLibraryService, LocalSongMapping};
use crate::services::lyrics::{
    LyricsChoiceService, LyricsChoiceStore, LyricsLibraryStore, LyricsLibraryWorker, LyricsPathRemap,
    LyricsService, LyricsSidecarWriter, LyricsUndoJournal, lyrics_http,
};
use crate::services::manage::edit_journal::EditJournal;
use crate::services::manage::service::{
    ManageClock, ManageParts, ManageService, SystemClock as ManageSystemClock,
};
use crate::services::metadata::own_names::OwnNamesLookup;
use crate::services::metadata::{
    DeezerExplicitCatalog, DeezerMetadataService, DeezerPublishedTempo, DeezerRateLimitHandler,
    DeezerRateLimiter, DeezerReach, DeezerStandIn, DoorInfos,
};
use crate::services::metadata::{GenreBackfillJournal, GenreBackfillStore, GenreBackfillWorker};
use crate::services::notifications::{DiscordSink, INotificationSink, NotificationService, NtfySink};
use crate::services::own_library::carry::{CarryWake, CarryWorker};
use crate::services::own_library::clock::SystemClock;
use crate::services::own_library::service::{KnownReplacements, WriteParts, missing_kind};
use crate::services::own_library::service::{NavidromeParts, OwnLibraryService, Seams, ServiceParts};
use crate::services::own_library::state::StoreState;
use crate::services::playlists::caps::PlaylistCaps;
use crate::services::playlists::held_playlists::{
    AdminNavidrome, AppHeldLibrary, HeldParts, HeldPlaylists, HeldSlot, HeldTiming,
};
use crate::services::playlists::held_store::HeldStore;
use crate::services::playlists::seed_index::SeedIndex;
use crate::services::prefetch::converted_copies::ConvertedCopies;
use crate::services::prefetch::{
    AppKeepReadySources, HeardSampleParts, HeardSamples, KeepReadyService, KeepReadyStore, PrefetchParts,
    PrefetchService, PrefetchStore, PrefetchedFiles, PreviewCopies,
};
use crate::services::radio::song_radio_service::SWEEP_EVERY;
use crate::services::radio::{
    IRadioSource, LastFmRadioSource, LibraryRadio, ListenBrainzRadioSource, OpenMusicGraphRadioSource,
    OpenMusicGraphStore, OpenMusicGraphUpdater, RadioOutcomeStore, RadioSourceSet, SongRadioService,
    SoundsAlikeRadioSource, YouTubeMusicRadioSource, build_graph_http_client,
};
use crate::services::sonic::{
    BackfillOn, BackfillPace, ISonicClient, NavidromeSonicLibrary, SonicAnalysisWorker, SonicClient,
    SonicStore, TransitionStore, outside_keys,
};
use crate::services::soulseek::song_video_pick::VideoPicker;
use crate::services::soulseek::soulseek_download_service::{SoulseekDownloadParts, SoulseekDownloadService};
use crate::services::soulseek::soulseek_metadata_service::LastFmTrackLengths;
use crate::services::soulseek::{
    ExternalIdRegistry, ISlskdShares, ISoulseekLink, RadioQueueStore, RejectedPeerRegistry, SoulseekClient,
    SoulseekLink, SoulseekMetadataService, SoulseekPortCheck, SoulseekShareSwitch, SoulseekSharing,
    SoulseekStartupValidator,
};
use crate::services::spotiflac::{CheckTimes, MornyeCheck, MornyeCheckStore, SpotiflacClient};
use crate::services::subsonic::{
    CredentialCheck, NavidromeIdentityService, RecentScrobbles, RequestIdentity, SearchSongOrderCache,
    SubsonicDiscoveryService, SubsonicProxyService, SyncCatalogService,
};
use crate::services::updates::ReleaseCheck;
use crate::services::updates::UpdateHost;
use crate::services::user_data::{USERDATA_DB, UserDataService};
use crate::services::validation::{
    IStartupValidator, StartupValidationOrchestrator, SubsonicStartupValidator,
};
use crate::services::you_tube::stream_size_warmer::ShimSource;
use crate::services::you_tube::stream_versions::{ListCaps, StreamVersions};
use crate::services::you_tube::{PinRecheck, StreamSizeWarmer, YouTubeMusicClient, YouTubeResolver};
use crate::workers::WorkerSupervisor;
use octo_core::notifications::{NotificationEvent, NotificationEventType};

/// Cheap to clone; handlers and workers receive it by value.
///
/// The services are held as a trait object, so that `AppState` is `Send` by that object alone.
/// Held as `Arc<AppInner>`, the compiler walks every service again for each handler, worker and
/// trait object that holds a state, and a build of this crate needs gigabytes more memory.
#[derive(Clone)]
pub struct AppState {
    inner: Arc<dyn Services>,
}

const _: () = assert!(
    size_of::<AppState>() == size_of::<Arc<dyn Services>>(),
    "AppState must hold its services as a trait object only"
);

trait Services: Send + Sync {
    fn get(&self) -> &AppInner;

    #[cfg(test)]
    fn get_mut(&mut self) -> &mut AppInner;

    #[cfg(test)]
    fn take(self: Arc<Self>) -> Option<AppInner>;
}

impl Services for AppInner {
    fn get(&self) -> &AppInner {
        self
    }

    #[cfg(test)]
    fn get_mut(&mut self) -> &mut AppInner {
        self
    }

    #[cfg(test)]
    fn take(self: Arc<Self>) -> Option<AppInner> {
        Arc::into_inner(self)
    }
}

impl Deref for AppState {
    type Target = AppInner;

    fn deref(&self) -> &AppInner {
        self.inner.get()
    }
}

/// An [`AppState`] held weakly, for work that must not keep the server's services alive.
#[derive(Clone)]
pub struct WeakAppState {
    inner: Weak<dyn Services>,
}

impl WeakAppState {
    pub fn upgrade(&self) -> Option<AppState> {
        self.inner.upgrade().map(|inner| AppState { inner })
    }
}

/// The services.
pub struct AppInner {
    /// The live settings: every section typed, and the raw configuration by key.
    pub settings: Arc<SettingsStore>,
    /// `RestartTracker`, snapshotted when the state is built, before anything can change a
    /// setting, so it holds the values this process actually started with.
    pub restart_tracker: Arc<RestartTracker>,
    /// `SettingsFileWriter`, writing the store's settings.json.
    pub settings_writer: Arc<SettingsFileWriter>,
    /// The background workers.
    pub workers: Arc<WorkerSupervisor>,
    /// `LyricsChoiceStore`: the lyrics pins, `<config>/lyrics-choices.json`.
    pub lyrics_choice_store: Arc<LyricsChoiceStore>,
    /// `LyricsService`, over the `ILyricsSource`s (KuGou on the `kugou` client; LRCLIB,
    /// NetEase and lyrics.ovh on the `lyrics` client).
    pub lyrics_service: Arc<LyricsService>,
    /// `LyricsChoiceService`: choosing lyrics by hand, over the pins.
    pub lyrics_choice_service: Arc<LyricsChoiceService>,
    /// `LyricsSidecarWriter`: its queue is the "LyricsSidecarWriter" worker.
    pub lyrics_sidecar_writer: Arc<LyricsSidecarWriter>,
    /// `LyricsUndoJournal`: what the lyrics page's Save wrote over, `<config>/lyrics-undo.jsonl`.
    pub lyrics_undo_journal: Arc<LyricsUndoJournal>,
    /// `LyricsLibraryStore`: the "find lyrics for the library" run,
    /// `<config>/lyrics-library.json`. Its coalescing flush is the "LyricsLibraryStore" worker.
    pub lyrics_library_store: Arc<LyricsLibraryStore>,
    /// `LyricsLibraryWorker`: its queue is the "LyricsLibraryWorker" worker.
    pub lyrics_library_worker: Arc<LyricsLibraryWorker>,
    /// `GenreBackfillStore`: the genre backfill run, `<config>/genre-backfill.json`. Its
    /// coalescing flush is the "GenreBackfillStore" worker.
    pub genre_backfill_store: Arc<GenreBackfillStore>,
    /// `GenreBackfillJournal`: the genre undo log, `<config>/genre-backfill-journal.jsonl`.
    pub genre_backfill_journal: Arc<GenreBackfillJournal>,
    /// `GenreBackfillWorker`: its queue is the "GenreBackfillWorker" worker.
    pub genre_backfill_worker: Arc<GenreBackfillWorker>,
    /// "Tidy artists": its run and plan beside the settings (`tidy-run.json`, `tidy-plan.json`)
    /// and its undo journal (`tidy-journal.jsonl`); singleton and hosted.
    pub tidy_worker: Arc<TidyWorker>,
    /// `AlbumCoverFinder`: the largest cover of an album.
    pub album_cover_finder: Arc<dyn IAlbumCoverFinder>,
    /// `CoverUpgradeStore`: the cover upgrade run, `<config>/cover-upgrade.json`, and the found
    /// covers in `<config>/cover-upgrade-found/`. Its coalescing flush is the "CoverUpgradeStore"
    /// worker.
    pub cover_upgrade_store: Arc<CoverUpgradeStore>,
    /// `CoverUpgradeJournal`: the cover undo log, `<config>/cover-upgrade-journal.jsonl`, with the
    /// old pictures in `<config>/cover-backups/`.
    pub cover_upgrade_journal: Arc<CoverUpgradeJournal>,
    /// `CoverUpgradeWorker`: its queue is the "CoverUpgradeWorker" worker.
    pub cover_upgrade_worker: Arc<CoverUpgradeWorker>,
    /// `ExplicitBackfill` ("Mark explicit songs"): its queue is the "ExplicitBackfill" worker,
    /// and its store's coalescing flush the "ExplicitBackfillStore" worker,
    /// `<config>/explicit-backfill.json`.
    pub explicit_backfill: Arc<ExplicitBackfill>,
    /// `UpdateHost`: the handshake files with the host updater, `<config>/update/`.
    pub update_host: Arc<UpdateHost>,
    /// The process lifetime: cancel it (see [`AppInner::stop_application`]) to shut the
    /// process down gracefully.
    pub lifetime: CancellationToken,
    /// The default HTTP client.
    pub http: reqwest::Client,
    /// `SubsonicProxyService`. This one has no request (background work); handlers make their
    /// request's own with `with_request`.
    pub subsonic_proxy: SubsonicProxyService,
    /// `NavidromeIdentityService` (a cheap handle).
    pub navidrome_identity: NavidromeIdentityService,
    /// `MusicFolder`: the music folder Octo writes into and reads from, built once at start and
    /// resolved live through `navidrome_identity`.
    pub music_folder: MusicFolder,
    /// `PlacementGate`: checks whether the music folder and family pool are on their real disks.
    pub placement_gate: Arc<PlacementGate>,
    /// Borrow-checked lock bundle shared across gated services.
    pub gate_locks: Locks,
    /// Spawns root tasks carrying fresh `Unlocked` capabilities bound to `gate_locks`.
    pub root_spawner: RootSpawner,
    /// Dedicated OS thread running all in-flight library action drivers.
    pub action_drivers: Arc<ActionDrivers>,
    /// `SubsonicDiscoveryService`.
    pub subsonic_discovery: Arc<SubsonicDiscoveryService>,
    /// `CredentialCheck`.
    pub credential_check: Arc<CredentialCheck>,
    /// `RequestIdentity`.
    pub request_identity: Arc<RequestIdentity>,
    /// `SearchSongOrderCache`.
    pub search_song_order_cache: Arc<SearchSongOrderCache>,
    /// `LocalLibraryService`: `.mappings.json` in the configured download directory, and the
    /// scan trigger.
    pub local_library: Arc<dyn ILocalLibraryService>,
    /// The library's songs and files: Navidrome's resolver, or Octo's own library.
    pub navidrome_song_path_resolver: Arc<dyn LibraryApi>,
    /// The library's playlists and marks: Navidrome's native API, or Octo's own library. The same
    /// object as `navidrome_song_path_resolver`.
    pub navidrome_playlist_api: Arc<dyn LibraryApi>,
    /// `LibrarySnapshot`: the whole library through Navidrome's song list, kept 5 minutes.
    pub library_snapshot: Arc<LibrarySnapshot>,
    /// `AlbumRuleReader`: how the library server groups songs into albums.
    pub album_rule: Arc<AlbumRuleReader>,
    /// `EditWritten`: the files Octo wrote that Navidrome has not read yet, `<config>/edit-written-v2.json` and its log.
    /// Its 2-second flush is the "EditWrittenStore" worker.
    pub edit_written: Arc<EditWritten>,
    /// `AlbumOwnership`: how much of an outside album the library holds.
    pub album_ownership: Arc<AlbumOwnership>,
    /// `StartupValidationOrchestrator` over the `IStartupValidator`s (`SubsonicStartupValidator`,
    /// then `SoulseekStartupValidator`). Run by
    /// [`crate::host::run`] before the listener binds.
    pub startup_validation: Arc<StartupValidationOrchestrator>,

    /// `DeezerRateLimiter`: the budget every Deezer call spends.
    pub deezer_rate_limiter: Arc<DeezerRateLimiter>,
    /// The "deezer" HTTP client with `DeezerRateLimitHandler` in its chain. Every Deezer
    /// caller goes through it.
    pub deezer_client: Arc<DeezerRateLimitHandler>,
    /// Whether Deezer serves this server, and so which catalog answers its searches. None in test
    /// builds, which wire no stand-in.
    pub deezer_reach: Option<Arc<DeezerReach>>,
    /// Apple's catalog, the stand-in's, for the admin status's memory figures. None in test
    /// builds, which wire no stand-in.
    pub apple_catalog: Option<Arc<AppleCatalog>>,
    /// `DeezerMetadataService`.
    pub deezer_metadata: Arc<DeezerMetadataService>,
    /// `MusicBrainzClient` with its own HTTP client.
    pub music_brainz: Arc<MusicBrainzClient>,
    /// `AcoustIdRateLimiter`.
    pub acoust_id_rate_limiter: Arc<AcoustIdRateLimiter>,
    /// `AcoustIdClient`, over the "acoustid" HTTP client and its handler.
    pub acoust_id: Arc<AcoustIdClient>,
    /// `ITunesCoverArtLookup`, also held on its own: downloads and the cover upgrade ask it
    /// for an album's master. Its matches persist to itunes-masters.json beside settings.json.
    pub itunes_cover_art: Arc<ITunesCoverArtLookup>,
    /// `CoverArtAggregator` over the `ICoverArtSource`s in the order they are asked: Deezer,
    /// iTunes, Last.fm.
    pub cover_art_aggregator: Arc<CoverArtAggregator>,
    /// `CoverArtArchiveLookup` with its own HTTP client.
    pub cover_art_archive: Arc<CoverArtArchiveLookup>,
    /// `CoverArtService`: list covers, the placeholder and the Octo badge. Pictures in
    /// `<config>/covers` replace the generated cover of the playlist they are named after.
    /// Warmed in the background at startup by the "CoverArtService" worker.
    pub cover_art_service: Arc<CoverArtService>,
    /// `AmbientPaletteService`: the colors of the fetched songs' covers, the dashboard's light.
    pub ambient_palettes: Arc<crate::services::admin::AmbientPaletteService>,
    /// `FetchedCovers` (its own 6 s client): every cover the dashboard draws, served from Octo,
    /// read from the song's file first.
    pub fetched_covers: Arc<crate::services::admin::FetchedCovers>,
    /// `DownloadHistoryService`: the fetched-songs log, `downloads-history.json` beside settings.json.
    pub download_history: Arc<DownloadHistoryService>,
    /// `DownloadConcurrency`: how many downloads transfer at once.
    pub download_concurrency: Arc<DownloadConcurrency>,
    /// `DownloadPicks`: copies picked in Find songs, waiting for their download.
    pub download_picks: Arc<DownloadPicks>,
    /// `SoulseekHoldStore`: hearts waiting out a Soulseek outage, `soulseek-holds.json`.
    pub soulseek_holds: Arc<SoulseekHoldStore>,
    /// `YouTubeResolver`: the yt-dlp shim client (its address captured at startup).
    pub you_tube_resolver: Arc<YouTubeResolver>,
    /// `ExternalIdRegistry`: short external ids, `external-ids.json` (flushed by a worker).
    pub external_id_registry: Arc<ExternalIdRegistry>,
    /// `StreamVersions`: the videos an outside song can stream from, listed for choosing one, and
    /// what each answer offered.
    pub stream_versions: Arc<StreamVersions>,
    /// `StreamSizeWarmer`: learns the true size of outside songs listed without one; a worker.
    pub stream_size_warmer: Arc<StreamSizeWarmer>,
    /// What the next play of each outside song serves from a file Octo holds, built once from the
    /// stores here ([`AppState::held_files`]).
    pub held_files: std::sync::OnceLock<Arc<crate::services::prefetch::held_files::HeldFiles>>,
    /// The last `changed` served for each Octo list, `list-changed.json`.
    pub list_changed: Arc<crate::services::subsonic::list_changed::ListChanged>,
    /// The lists a listener opened that are not radio lists, which the next songs after a play
    /// are read from too.
    pub next_up_lists: Arc<crate::services::soulseek::next_up_lists::NextUpLists>,
    /// The catalog albums that fill in library albums' missing songs, remembered per album.
    pub album_fill_ins: crate::services::metadata::AlbumFillIns,
    /// How long pages wait for the outside catalogs: shortened for a while after they missed one.
    pub outside_wait: crate::services::metadata::OutsideWait,
    /// `LocalCoverCache`: library covers kept on disk in `<config>/cover-cache/`, each size cut
    /// from one copy.
    pub local_cover_cache: Arc<LocalCoverCache>,
    /// `RadioQueueStore`: recent search and radio queues for prewarming, in memory.
    pub radio_queues: Arc<RadioQueueStore>,
    /// `PrefetchService`: upcoming songs fetched ahead into the prefetch folder
    /// (`Prefetch:Folder`, or `<config>/prefetch`); its loop is the "PrefetchService" worker.
    pub prefetch: Arc<PrefetchService>,
    /// `OwnLibraryService`: Octo's own index of the music folder (`OwnLibrary:Enabled`), in
    /// `<config>/library.db` (`Store::path` names the live file); its loop is the "OwnLibrary" worker, and the host closes its
    /// store after the shutdown drain.
    pub own_library: Arc<OwnLibraryService>,
    /// `BackupService`: on-box SQLite snapshots (`<config>/backups/`), encrypted backup downloads,
    /// and staged startup restores (`<config>/pending-restore/`); its loop is the "BackupSnapshots" worker.
    pub backup: Arc<BackupService>,
    /// `AccountService`: independent Octo user accounts, sealed passwords (`accounts.key`),
    /// API keys, JWTs, and Subsonic/OpenSubsonic authentication (`accounts.db`).
    pub accounts: Arc<AccountService>,
    /// `UserDataService`: per-user stars, ratings, play counts, playlists, smart playlists,
    /// play queues, bookmarks, shares, internet radio stations, per-player caps (`userdata.db`),
    /// and ephemeral Now Playing sessions.
    pub user_data: Arc<UserDataService>,
    /// `ManageService`: the library manager's lists, smart playlists, edit runs and art, over
    /// `library.db`. Octo mode only; None in Navidrome mode.
    pub manage: Option<Arc<ManageService>>,
    /// `PreviewCopies`: whole copies of outside songs' previews, `<config>/preview-copies`.
    pub preview_copies: Arc<PreviewCopies>,
    /// `ConvertedCopies`: songs found online made in the format a client asks for,
    /// `<config>/preview-copies/converted`.
    pub converted_copies: Arc<ConvertedCopies>,
    /// The time seeks of songs found online running now, one per play.
    pub seek_runs: Arc<crate::controllers::subsonic::media_convert::SeekRuns>,
    /// Octo Connect: each person's open devices, their playback and their event streams.
    pub connect: Arc<crate::services::connect::ConnectHub>,
    /// `HeardSamples`: the prints of what each person heard, `<config>/heard-samples`, with
    /// scratch files under `<config>/preview-copies/scratch`; the `fpcalc` queue and the shim's
    /// rounds.
    pub heard_samples: Arc<HeardSamples>,
    /// `KeepReadyService`: each listener's playlists kept ready, `keep-ready.json`; its loop is the
    /// "KeepReady" worker.
    pub keep_ready: Arc<KeepReadyService>,
    /// `DirectoryBrowser`: the dashboard's folder picker.
    pub directory_browser: Arc<DirectoryBrowser>,
    /// `BrowseSessionStore`: dashboard sign-ins, `browse-sessions.json`.
    pub browse_sessions: Arc<BrowseSessionStore>,
    /// `SignInThrottle`: ten wrong sign-ins per address per fifteen minutes, then a wait.
    pub sign_in_throttle: Arc<SignInThrottle>,
    /// Wrong Lidarr webhook passwords, throttled per address like sign-ins (apart from them).
    pub lidarr_webhook_throttle: Arc<SignInThrottle>,
    /// `AdminRecoveryCode`: the one-time way in when Navidrome cannot vouch for anyone,
    /// `<config>/admin-recovery-code`.
    pub admin_recovery_code: Arc<AdminRecoveryCode>,
    /// `AdminRoleCheck`: ends the sign-ins of someone Navidrome no longer counts as an admin.
    pub admin_role_check: Arc<AdminRoleCheck>,
    /// The signed-out `GET /api/admin/status` answer, kept ten seconds.
    pub anonymous_status: crate::controllers::admin::system::AnonymousStatusCache,
    /// Mornye's row of the admin status, kept between answers.
    pub mornye_row: crate::controllers::admin::system::MornyeRowKeeper,
    /// Whether Octo can write to the music folder, kept between status reads and dropped when a
    /// placement fails to land.
    pub library_folder_check: Arc<crate::services::admin::library_folder_check::LibraryFolderCheck>,
    /// `RejectedPeerRegistry`: peer files that proved wrong, `rejected-peers.json` (flushed by
    /// a worker), with `Soulseek:RejectedPeerTtlDays` read live.
    pub rejected_peers: Arc<RejectedPeerRegistry>,
    /// `ReleaseCheck`: whether a newer release is out, `update/release.json`; also a worker.
    pub release_check: Arc<ReleaseCheck>,
    /// `LastFmService`, with its own HTTP client: the web service the radio and the search bar
    /// read, its Accept-Language captured at startup.
    pub last_fm: Arc<LastFmService>,
    /// Album notes for Octo mode's `getAlbumInfo`, kept in `info-cache.db`.
    pub album_notes: Arc<crate::services::album_notes::AlbumNotes>,
    /// `LastFmScrobbleService` ("lastfm-scrobble" client): the scrobble queue and the
    /// dashboard's Connect flow, saving sessions through `settings_writer`.
    pub last_fm_scrobbles: Arc<LastFmScrobbleService>,
    /// `ListenBrainzService` ("listenbrainz" client).
    pub listen_brainz: Arc<ListenBrainzService>,
    /// `NotificationService` over the `INotificationSink`s in send order (ntfy, then
    /// Discord), sharing the "notifications" client, with Deezer for missing covers.
    pub notifications: Arc<NotificationService>,
    /// `RecentScrobbles`: completed plays reported lately, so one sent twice is learned from once.
    pub recent_scrobbles: Arc<RecentScrobbles>,
    /// `SubsonicResponseBuilder`: every Subsonic answer Octo writes itself, over the external id
    /// registry, with `Subsonic:WaitForLosslessOnPlay` captured at startup. The app-type answers
    /// come with `services::subsonic::SubsonicResponseBuilderExt`.
    pub subsonic_response_builder: Arc<SubsonicResponseBuilder>,
    /// `SoulseekClient`: slskd's REST client (a cheap handle), its address and login captured
    /// at startup.
    pub soulseek_client: SoulseekClient,
    /// `SoulseekLink`, also used as `ISoulseekLink`: slskd's Soulseek login, read live, for the
    /// dashboard and for downloads that wait out an outage.
    pub soulseek_link: Arc<SoulseekLink>,
    /// `SoulseekPortCheck`: Soulseek's port test for the Sharing card, one answer kept six hours.
    pub soulseek_port_check: Arc<SoulseekPortCheck>,
    /// `SoulseekShareSwitch`, also a worker: the Share my library switch, which keeps
    /// slskd.yml's share list to it and checks every 10 minutes.
    pub soulseek_share_switch: Arc<SoulseekShareSwitch>,
    /// `SoulseekSharing`: what this server shares back with Soulseek, and whether people can
    /// connect to it, for the dashboard.
    pub soulseek_sharing: Arc<SoulseekSharing>,
    /// `SoulseekMetadataService`, the music metadata service.
    pub music_metadata: Arc<SoulseekMetadataService>,
    /// `IMusicMetadataService` as the controllers use it: `music_metadata` in production,
    /// a test's fake in handler tests.
    pub metadata_service: Arc<dyn IMusicMetadataService>,
    /// `SoulseekDownloadService`: the download base over the Soulseek backend, which hearts,
    /// plays, upgrades, Lidarr and library actions all go through (a test's fake in handler
    /// tests that swap it).
    pub download_service: Arc<dyn IDownloadService>,
    /// `LidarrClient`: the Lidarr v1 client, its address and key read live.
    pub lidarr_client: Arc<LidarrClient>,
    /// The person's own SpotiFLAC server, its address and token read live.
    pub spotiflac: Arc<SpotiflacClient>,
    /// `LidarrAlbumClaims`: which Lidarr albums a heart or an upgrade is working on.
    pub lidarr_album_claims: Arc<LidarrAlbumClaims>,
    /// `LidarrImportHandoff`: the files a Lidarr heart brought in, waiting for the pipeline.
    pub lidarr_import_handoff: Arc<LidarrImportHandoff>,
    /// `ILidarrTrackFetcher` (`LidarrTrackFetcher`): one song through Lidarr, for a replacement.
    pub lidarr_track_fetcher: Arc<dyn ILidarrTrackFetcher>,
    /// `ILidarrHeartAcquisitionService` (`LidarrHeartAcquisitionService`): hearts through Lidarr.
    pub lidarr_hearts: Arc<dyn ILidarrHeartAcquisitionService>,
    /// `TrackAcquisitionQueue`: permanent-copy fetches, drained by the "AcquisitionWorker" worker.
    pub track_acquisition_queue: Arc<TrackAcquisitionQueue>,
    /// `GateParkedStore`: parked requests, pending member settles, and leftover move folders,
    /// `<config>/gate-parked.json`.
    pub gate_parked_store: Arc<GateParkedStore>,
    /// `AlbumWalks`: persisted Album-mode background walks, `<config>/album-walks.json`.
    pub album_walks: Arc<AlbumWalks>,
    /// `AcquisitionActivity`: whether anything is downloading.
    pub acquisition_activity: Arc<AcquisitionActivity>,
    /// `AcquisitionTracker`: where each hearted download has got to, in memory.
    pub acquisition_tracker: Arc<AcquisitionTracker>,
    /// `SongFinder`: Find songs, a song's search run again by hand and a copy picked from it.
    pub song_finder: Arc<SongFinder>,
    /// `StarOnArrival`, built with the state so it is listening when the first download
    /// finishes.
    pub star_on_arrival: Arc<StarOnArrival>,
    /// `UpgradeQueue`: songs asked to be found in higher quality, `upgrades.json`.
    pub upgrade_queue: Arc<UpgradeQueue>,
    /// `UpgradeSources`: where Better quality looks, over the Soulseek link.
    pub upgrade_sources: Arc<UpgradeSources>,
    /// `LibraryOwnership`: whether a song is already in the library.
    pub library_ownership: Arc<LibraryOwnership>,
    /// `HeartOwnership`: asked before a heart goes anywhere.
    pub heart_ownership: Arc<HeartOwnership>,
    /// `HeartAcquisitionCoordinator`; `SoulseekHoldResumer` is its "SoulseekHoldResumer" worker.
    pub heart_acquisition_coordinator: Arc<HeartAcquisitionCoordinator>,
    /// `ExternalSearchService`: the discovery half of a search, once per query.
    pub external_search: Arc<ExternalSearchService>,
    /// `LastFmRadioStateStore`: per-listener plays and stations, `lastfm-radio-state.json`.
    pub last_fm_radio_state: Arc<LastFmRadioStateStore>,
    /// `LastFmRadioRefreshQueue`: the rebuilds waiting for the refresh worker.
    pub last_fm_radio_refresh_queue: Arc<LastFmRadioRefreshQueue>,
    /// `LastFmRadioStreamSessionStore`: the radio stream tokens, in memory.
    pub last_fm_radio_stream_sessions: Arc<LastFmRadioStreamSessionStore>,
    /// `LastFmRadioTrackCache`: `<temp>/octo-cache/radio`.
    pub last_fm_radio_track_cache: Arc<LastFmRadioTrackCache>,
    /// `LastFmRadioRecommendationService` (it holds nothing between builds).
    pub last_fm_radio_recommendations: Arc<LastFmRadioRecommendationService>,
    /// `LastFmRadioStreamService` over the background proxy, with the shared transcoder
    /// (`FfmpegLastFmRadioAudioTranscoder`) and tune-in selector (`RandomRadioTuneInSelector`).
    /// A handler makes its request's own with `scoped(proxy)`.
    pub last_fm_radio_streams: LastFmRadioStreamService,
    /// `LastFmRadioWarmupService`: its loop is the "LastFmRadioWarmupService" worker.
    pub last_fm_radio_warmup: Arc<LastFmRadioWarmupService>,
    /// `LastFmRadioRefreshWorker`: the "LastFmRadioRefreshWorker" worker, and the only
    /// subscriber to settings changes.
    pub last_fm_radio_refresh_worker: Arc<LastFmRadioRefreshWorker>,
    /// `RadioSourceSet`: every radio source (`IRadioSource`), asked together.
    pub radio_sources: Arc<RadioSourceSet>,
    pub music_graph: Arc<OpenMusicGraphUpdater>,
    /// `SongRadioService`: getSimilarSongs over the sources; each request hands it its own
    /// resolver.
    pub song_radio: Arc<SongRadioService>,
    /// `RadioOutcomeStore`: what radio learns from listening, `radio-outcomes.json`. Its flush on
    /// the way out is the "RadioOutcomeStore" worker.
    pub radio_outcomes: Arc<RadioOutcomeStore>,
    /// `SonicStore`: what every library song sounds like, `sonic-features.json`.
    pub sonic_store: Arc<SonicStore>,
    /// `SonicAnalysisWorker`: the "SonicAnalysisWorker" worker.
    pub sonic_worker: Arc<SonicAnalysisWorker>,
    /// `GeneratedPlaylistService`: the genre and decade mixes, `generated-playlists.json`.
    pub generated_playlists: Arc<GeneratedPlaylistService>,
    /// `PlaceIndex`: postal codes and cities as coordinates (getPlace), read from the place data
    /// a block at a time.
    pub places: Arc<PlaceIndex>,
    /// `TopSongsService`: an artist's top songs and every chart (Apple Music's pages, Deezer and
    /// Last.fm behind Popular right now).
    pub top_songs: TopSongsService,
    /// The chart lists as read-only playlists for every listener.
    pub chart_playlists: Arc<ChartPlaylistService>,
    /// What each listener's library has already said it lacks, shared by the chart lists and the
    /// top songs answers.
    pub library_matches: Arc<LibraryMatchCache>,
    /// Apple Music's animated album art for the Octo apps, kept in `animated-art.json`.
    pub animated_art: Arc<AnimatedArt>,
    /// `SyncCatalogService`: the discovery catalog appended to a syncing client's library walk,
    /// built over the background proxy.
    pub sync_catalog: Arc<SyncCatalogService>,
    /// `LibraryActionJournal`: the write-ahead journal, `<config>/library-actions.json`. Its
    /// 10-second flush is the "LibraryActionJournal" worker.
    pub library_action_journal: Arc<LibraryActionJournal>,
    /// `TagEditJournal`: the tag edits made from the apps and by the explicit marking,
    /// `<config>/tag-edits.json`.
    pub tag_edit_journal: Arc<TagEditJournal>,
    /// The music folder's one-writer gate, shared by every job and placement that writes it.
    pub library_write_gate: LibraryWriteGate,
    /// `LibraryActionQuarantine`.
    pub library_action_quarantine: Arc<LibraryActionQuarantine>,
    /// `LibraryActionExecutor`: the only code in library actions that touches a file.
    pub library_action_executor: Arc<LibraryActionExecutor>,
    /// `LibraryActionRatingWorker`: the controller enqueues into the "LibraryActionRatingWorker"
    /// worker. (`LibraryActionPlaylistWorker` is a worker only, and
    /// `LibraryActionPlaylistProvisioner` is built per request over its proxy.)
    pub library_action_rating_worker: Arc<LibraryActionRatingWorker>,
    /// `NoticeQueue`: what Octo asked each person, `notice-queue.json`. Its 5-second flush is
    /// the "NoticeQueue" worker.
    pub notice_queue: Arc<NoticeQueue>,
    /// `ILoudnessMeter` (`LoudnessMeter`): ReplayGain for downloads and the tag preview.
    pub loudness_meter: Arc<dyn ILoudnessMeter>,
    /// `AudioFingerprinter`: fpcalc, for download verification.
    pub audio_fingerprinter: Arc<AudioFingerprinter>,
    /// `SpectrumAnalyzer`: the transcode check.
    pub spectrum_analyzer: Arc<SpectrumAnalyzer>,
    /// `ReleaseIdentifier`: what a downloaded file is, for the download base and the preview.
    pub release_identifier: Arc<ReleaseIdentifier>,
    /// `TagPreview`: "Try it on a song".
    pub tag_preview: Arc<TagPreview>,
    /// `DownloadVerificationService`: the fingerprint and ISRC checks of a finished download.
    pub download_verification: Arc<DownloadVerificationService>,
    /// `DownloadCoverResolver`: the download-time cover chain (#51).
    pub download_cover_resolver: Arc<DownloadCoverResolver>,
    /// `UpgradeWorker`: the "UpgradeWorker" worker.
    pub upgrade_worker: Arc<UpgradeWorker>,
    /// `QualityUpgradeStore`: what the weekly upgrade tried, `quality-upgrade.json`.
    pub quality_upgrade_store: Arc<QualityUpgradeStore>,
    /// `QualityUpgradeWorker`: the "QualityUpgradeWorker" worker.
    pub quality_upgrade_worker: Arc<QualityUpgradeWorker>,
    /// `DuplicateScanWorker`, one instance held here and run as a worker, so "Scan now" reaches
    /// the running instance: the "DuplicateScanWorker" worker.
    pub duplicate_scan_worker: Arc<DuplicateScanWorker>,
    /// `ReviewSweepStore`: the library sweep's cursor, `review-sweep.json`. Its 5-second flush
    /// is the "ReviewSweepStore" worker.
    pub review_sweep_store: Arc<ReviewSweepStore>,
    /// `LibraryReviewSweepWorker`: the "LibraryReviewSweepWorker" worker.
    pub library_review_sweep_worker: Arc<LibraryReviewSweepWorker>,
    /// `LibraryYoutubeCheck`: the one-time comparison of every library song with its YouTube
    /// preview; its state is `youtube-check.json`. The "LibraryYoutubeCheck" worker.
    pub library_youtube_check: Arc<LibraryYoutubeCheck>,
    /// `IdentitySweepStore`: the library tag check's place and answers, `identity-sweep.json`.
    /// Its 5-second flush is the "IdentitySweepStore" worker.
    pub identity_sweep_store: Arc<IdentitySweepStore>,
    /// `LibraryIdentitySweep`: every library song's tags held against its audio, for Library
    /// health: the "LibraryIdentitySweep" worker.
    pub library_identity_sweep: Arc<LibraryIdentitySweep>,
    /// `FingerprintSweepVerifier`: the sweep's check, over the download verification service.
    pub fingerprint_sweep_verifier: Arc<FingerprintSweepVerifier>,
    /// `LibraryRescan`: one normal Navidrome scan a few seconds after a run of library changes.
    pub library_rescan: Arc<LibraryRescan>,
    /// `LibraryEditService`: the apps' Library health fixes, tags written in place, albums
    /// joined, covers added, and a removed song put back.
    pub library_edits: Arc<LibraryEditService>,
    pub bad_copies: Arc<BadCopyRegistry>,
    pub song_fix: Arc<SongFixService>,
    /// `LibraryHealthService`: Library health for the dashboard, the app's checks and fixes run
    /// on the server.
    pub library_health: Arc<LibraryHealthService>,
    /// `AttentionHub`: the Needs attention list, built on demand and rebuilt when what it reads
    /// moves.
    pub attention: Arc<crate::services::manage::attention::hub::AttentionHub>,
    /// `ImportService`, over the import stores (`imports.json`, `imports-trickle.json`) and the
    /// trickle (`TrickleWorker`): the "ImportService" and "TrickleWorker" workers.
    pub imports: Arc<crate::services::imports::ImportService>,
    /// `family.key`: seals members' device secrets and hidden Navidrome passwords, and signs
    /// their browser tokens.
    pub family_vault: Arc<FamilyVault>,
    /// `family.json`: the owner, members, devices, invites and pairing codes.
    pub family_store: Arc<FamilyStore>,
    /// `family-requests.json`: members' requests for a copy.
    pub family_requests: Arc<RequestStore>,
    /// `family-saved.json`: outside songs and albums members saved.
    pub family_saved: Arc<SavedStore>,
    /// `family-playlists.json`: playlists every member can add to.
    pub family_playlists: Arc<FamilyPlaylistStore>,
    /// Where family playlist additions that wait for approval are reported.
    pub family_playlist_requests: crate::services::family::family_playlists::PlaylistAddHook,
    /// `octo-playlists/`: playlists that hold songs found online, and every writer's lock.
    pub held_playlists: Arc<HeldPlaylists>,
    /// `playlist-folders.json`: each person's playlist folders and which playlists sit in them.
    pub playlist_folders: Arc<crate::services::playlists::PlaylistFolderStore>,
    /// `family-pool.json`: the one copy of each member download and who links it.
    pub family_pool: Arc<FamilyPoolStore>,
    /// `listening/`: each person's completed plays, for their Listening page.
    pub listening: Arc<crate::services::listening::ListeningLog>,
    /// `crash-reports/`: what the apps upload when they crash, grouped by signature.
    pub crash_reports: Arc<crate::services::crash_reports::store::CrashStore>,
    /// The server's own panics: the slot table and the group each location belongs to.
    pub server_panics: Arc<crate::services::crash_reports::server_panic::ServerPanics>,
    /// The server's own log file; read through [`AppState::log_file`].
    log_file: parking_lot::RwLock<crate::logging::LogFile>,
    /// How this Octo is deployed, set once by `host::run` before the listener starts; read
    /// through [`AppState::deploy_facts`].
    pub deploy: Arc<std::sync::OnceLock<crate::services::admin::deploy_facts::DeployFacts>>,
    /// Octo's admin calls to Navidrome for the family (accounts, libraries, players, scans).
    pub navidrome_admin: Arc<NavidromeAdmin>,
    /// Which library every song is in, read from Navidrome while Family is on.
    pub library_index: Arc<LibraryIndex>,
    /// Whether a song is shared or a member's own, for work that must keep to one or the other.
    pub library_scope: ScopeResolver,
    /// The family pool: one file per member download, linked into each member's library.
    pub family_pool_service: Arc<FamilyPool>,
    /// Members' own libraries: their folders, their storage, removing a song.
    pub personal_library: Arc<PersonalLibrary>,
    /// What becomes of a family member's library writes (add now, request, or save only).
    pub family_write_gate: Arc<FamilyWriteGate>,
    /// Members' requests for a copy.
    pub family_request_service: Arc<RequestService>,
    /// Wakes the Wanted release worker and carries download ends and Retry asks to it.
    pub wanted_wake: Arc<crate::services::manage::release_worker::ReleaseWake>,
    /// Request events, for pushes and the apps.
    pub family_events: Arc<FamilyEvents>,
    /// Sign-ins made from members' current hidden passwords, for work done later as a member.
    pub family_credentials: Arc<MemberCredentials>,
    /// Members' devices and the devices seen for everyone else.
    pub family_devices: Arc<DeviceRegistry>,
    /// The family gate's failure throttle and password repairs.
    pub family_bridge: Arc<MemberBridge>,
    /// The rules that rewrite answers for the family, by endpoint.
    pub family_answer_rules: Arc<AnswerRules>,
    /// The rules about audio while Family is on, and the live streams.
    pub family_audio: Arc<AudioGate>,
    /// The Family page's and the apps' family actions, and the hooks they reach other work by.
    pub family: Arc<FamilyService>,
    /// Whether Family's background work has been started (see [`AppInner::start_family`]).
    family_started: AtomicBool,
    /// Whether the library index is being read (see [`AppInner::start_library_index`]).
    library_index_started: AtomicBool,
}

/// The library server's scan status, as the snapshot brackets its reads with.
fn scan_probe(local: Arc<dyn ILocalLibraryService>) -> ScanProbe {
    Arc::new(move || -> futures::future::BoxFuture<'static, Option<ScanMark>> {
        let local = Arc::clone(&local);
        Box::pin(async move {
            let status = local.get_scan_status().await?;
            Some(ScanMark {
                scanning: status.scanning,
                last_scan: status.last_scan,
                folder_count: status.folder_count,
            })
        })
    })
}

/// How the library server groups albums: its setting read from Navidrome, and what the library
/// has shown (`album-rules.json`). The snapshot hands it each still read and tells it when a
/// fresh read is asked for.
fn album_rules(
    navidrome: &NavidromeServices,
    config_dir: &ConfigFolder,
    snapshot: &Arc<LibrarySnapshot>,
) -> Arc<AlbumRuleReader> {
    let local = Arc::clone(&navidrome.local_library);
    let server: ServerInfoFn = Arc::new(move || {
        let local = Arc::clone(&local);
        Box::pin(async move { local.get_server_info().await })
    });
    let reader = Arc::new(AlbumRuleReader::new(
        Arc::new(NavidromeRuleSettings::new(
            navidrome.navidrome_identity.clone(),
            Arc::clone(&navidrome.navidrome_admin),
            server,
        )),
        Clock::system(),
        Some(config_dir.join("album-rules.json")),
    ));
    snapshot.on_still_read({
        let reader = Arc::clone(&reader);
        Arc::new(move |index| reader.observe(index))
    });
    snapshot.on_refresh({
        let reader = Arc::clone(&reader);
        Arc::new(move || reader.refresh_on_fresh_read())
    });
    reader
}

/// AcoustID turning on or off runs the holds that wait on it again ([`acoust_id_turned`]).
pub(crate) fn rerun_holds_when_acoust_id_turns(
    acoust_id: &AcoustIdClient,
    coordinator: &Arc<HeartAcquisitionCoordinator>,
) {
    let coordinator = Arc::downgrade(coordinator);
    acoust_id.subscribe_on(Arc::new(move |on: bool| {
        if let Some(coordinator) = coordinator.upgrade() {
            acoust_id_turned(&coordinator, on);
        }
    }));
}

/// What AcoustID turning on or off runs. Off: every hold waiting for AcoustID, kept as AcoustID being
/// off, or not yet proven, goes through the catalog's clip, oldest first, one at a time
/// ([`HeartAcquisitionCoordinator::recheck_after_acoust_id_off`]). On: every hold the clip check left
/// goes through the heard answer again, and
/// every hold a person waits on ("not yet proven" hearts, held album tracks: some were held
/// because AcoustID could not be used) is checked again once, oldest first, at the lane's lowest
/// place, as at Octo's start.
pub(crate) fn acoust_id_turned(coordinator: &Arc<HeartAcquisitionCoordinator>, on: bool) {
    if !on {
        coordinator.recheck_after_acoust_id_off();
        return;
    }
    coordinator.resume_waiting(WaitingFor::AcoustIdOff);
    let mut holds = coordinator.rechecked_holds();
    holds.sort_by_key(|(_, since)| *since);
    let keys: Vec<String> = holds.into_iter().map(|(key, _)| key).collect();
    if keys.is_empty() {
        return;
    }
    let chain = coordinator.clone();
    coordinator.spawn_chain(Vec::new(), Vec::new(), async move {
        chain.recheck_at_start(keys).await
    });
}

/// AcoustID turning on starts the review sweep's keyed work again ([`LibraryReviewSweepWorker::acoust_id_turned_on`]).
/// A second listener on the client, because the sweep is built after the heart's coordinator is
/// wired. The sweep is held weakly, as the coordinator is.
pub(crate) fn recheck_when_acoust_id_turns_on(
    acoust_id: &AcoustIdClient,
    sweep: &Arc<LibraryReviewSweepWorker>,
) {
    let sweep = Arc::downgrade(sweep);
    acoust_id.subscribe_on(Arc::new(move |on: bool| {
        if !on {
            return;
        }
        let (Some(sweep), Ok(runtime)) = (sweep.upgrade(), tokio::runtime::Handle::try_current()) else {
            return;
        };
        runtime.spawn(async move {
            sweep.acoust_id_turned_on().await;
        });
    }));
}

/// Octo's memory of the files it wrote: told where the library is, handed every still read of it,
/// and the join journal given to the album rule as evidence.
fn wire_written_files(
    stores: &Stores,
    navidrome: &NavidromeServices,
    snapshot: &Arc<LibrarySnapshot>,
    album_rule: &Arc<AlbumRuleReader>,
) {
    stores.edit_written.bind(Arc::new(LibraryWrittenSources::new(
        Arc::clone(snapshot),
        navidrome.navidrome_song_path_resolver.clone(),
        navidrome.song_path_roots.clone(),
    )));
    // Members' own songs are written too, so the memory settles them by their rows as well. It reads
    // the snapshot, so the snapshot holds it weakly: neither keeps the other alive.
    snapshot.on_still_read_whole({
        let written = Arc::downgrade(&stores.edit_written);
        Arc::new(move |index| {
            if let Some(written) = written.upgrade() {
                written.settle(index);
            }
        })
    });
    album_rule.use_joins(Arc::new(JournalJoins::new(stores.tag_edit_journal.clone())));
}

/// Library health for the dashboard: the app's checks over the library snapshot, and its fixes
/// through the edit service and the library actions executor.
#[allow(clippy::too_many_arguments)]
fn library_health(
    settings: &Arc<SettingsStore>,
    snapshot: &Arc<LibrarySnapshot>,
    rescan: &Arc<LibraryRescan>,
    edits: &Arc<LibraryEditService>,
    executor: &Arc<LibraryActionExecutor>,
    upgrade_sources: &Arc<UpgradeSources>,
    navidrome: &NavidromeServices,
    stores: &Stores,
    quarantine: &Arc<LibraryActionQuarantine>,
    scope: &ScopeResolver,
    config_dir: Option<&ConfigFolder>,
) -> Arc<LibraryHealthService> {
    // The admin's (in Octo mode the keeper's) marks come through the library; every other
    // listener's through the member marks.
    let members = Arc::clone(&navidrome.member_marks);
    let keep_marks = Arc::new(KeepMarks::new(KeepMarksParts {
        api: navidrome.navidrome_playlist_api.clone(),
        resolver: navidrome.navidrome_song_path_resolver.clone(),
        quarantine: Arc::clone(quarantine),
        journal: stores.library_action_journal.clone(),
        library: navidrome.local_library.clone(),
        executor: Arc::clone(executor),
        settings: Arc::clone(settings),
        members: Some(members),
        write_gate: Some(stores.library_write_gate.clone()),
    }));
    keep_marks.use_edit_written(stores.edit_written.clone());
    keep_marks.use_family_pool(navidrome.family_pool_service.clone());
    // Every way out of the trash reaches a duplicate fix's undo through keep-marks.
    edits.use_kept_undo(keep_marks.kept_undo());
    let health = LibraryHealthService::new(
        Arc::clone(snapshot),
        Arc::clone(rescan),
        Arc::clone(settings),
        HealthServices {
            edits: Some(Arc::clone(edits)),
            executor: Some(Arc::clone(executor)),
            upgrade_sources: Some(Arc::clone(upgrade_sources)),
            keep_marks: Some(keep_marks),
            scope: Some(scope.clone()),
        },
        Clock::system(),
    );
    // The page's Undo the last change survives a restart; a test state keeps it in memory only.
    let health = Arc::new(match config_dir {
        Some(dir) => health.with_undo_file(dir.join("health-undo.json")),
        None => health,
    });
    // Fix duplicates, from a star or its action playlist, runs Library health's duplicate fix.
    executor.use_duplicate_fixer(Arc::new(HealthDuplicateFixer::new(&health)));
    health
}

/// The library tag check: Navidrome's song list from the snapshot, the sweep's fingerprint
/// check, the edit path stray spaces go through, and MusicBrainz for a release's tracks and what a
/// recording is.
#[allow(clippy::too_many_arguments)]
fn library_identity_sweep(
    settings: &Arc<SettingsStore>,
    stores: &Stores,
    navidrome: &NavidromeServices,
    music_brainz: &Arc<MusicBrainzClient>,
    activity: Arc<dyn IAcquisitionActivity>,
    verifier: Arc<FingerprintSweepVerifier>,
    snapshot: &Arc<LibrarySnapshot>,
    edits: &Arc<LibraryEditService>,
    scope: &ScopeResolver,
    versions: Option<Arc<dyn crate::services::library::version_check::VersionSources>>,
) -> Arc<LibraryIdentitySweep> {
    Arc::new(LibraryIdentitySweep::new(
        LibraryIdentitySweepParts {
            store: stores.identity_sweep_store.clone(),
            verifier,
            activity,
            library: Arc::new(SnapshotSweepLibrary {
                snapshot: Arc::clone(snapshot),
                resolver: navidrome.navidrome_song_path_resolver.clone(),
                scope: Some(scope.clone()),
            }),
            edits: Some(Arc::new(EditServiceSweepEdits(Arc::clone(edits)))),
            releases: Some(Arc::new(MusicBrainzReleaseTracks(Arc::clone(music_brainz)))),
            recordings: Some(Arc::new(MusicBrainzRecordingFacts(Arc::clone(music_brainz)))),
            versions,
            settings: Arc::clone(settings),
        },
        Clock::system(),
    ))
}

/// The apps' Library health fixes: the rescan and the edit service, over the resolver, the
/// quarantine, both journals and the services a lookup and a cover ask.
#[allow(clippy::too_many_arguments)]
fn library_edits(
    settings: &Arc<SettingsStore>,
    stores: &Stores,
    navidrome: &NavidromeServices,
    quarantine: &Arc<LibraryActionQuarantine>,
    tagging: &Tagging,
    cover_finder: Arc<dyn IAlbumCoverFinder>,
    album_rule: &Arc<AlbumRuleReader>,
    snapshot: &Arc<LibrarySnapshot>,
) -> (Arc<LibraryRescan>, Arc<LibraryEditService>) {
    let rescan = Arc::new(LibraryRescan::new(Some(navidrome.local_library.clone())));
    let edits = Arc::new(LibraryEditService::new(
        navidrome.navidrome_song_path_resolver.clone(),
        quarantine.clone(),
        stores.library_action_journal.clone(),
        stores.tag_edit_journal.clone(),
        rescan.clone(),
        settings.clone(),
        LibraryEditServices {
            library: Some(navidrome.local_library.clone()),
            identifier: Some(tagging.release_identifier.clone()),
            verification: Some(tagging.download_verification.clone()),
            cover_finder: Some(cover_finder),
            write_gate: Some(stores.library_write_gate.clone()),
            rejected_peers: Some(stores.rejected_peers.clone()),
            notices: Some(stores.notice_queue.clone()),
            rules: Some(Arc::clone(album_rule)),
            snapshot: Some(Arc::clone(snapshot)),
            edit_written: Some(stores.edit_written.clone()),
        },
    ));
    edits.use_family_pool(Arc::clone(&navidrome.family_pool_service));
    edits.use_bad_copy_registry(Arc::clone(&stores.bad_copies));
    edits.use_id_registry(Arc::clone(&stores.external_id_registry));
    (rescan, edits)
}

/// Getting upcoming songs ahead, over the acquisition pipeline: the download service fetches them,
/// the heart queue goes first, and the coordinator starts them as plays with DownloadOnPlay on.
fn prefetch_service(
    settings: &Arc<SettingsStore>,
    stores: &Stores,
    navidrome: &NavidromeServices,
    acquisition: &Acquisition,
    soulseek_link: Arc<dyn ISoulseekLink>,
) -> Arc<PrefetchService> {
    PrefetchService::new(PrefetchParts {
        settings: settings.clone(),
        store: stores.prefetch_store.clone(),
        downloads: acquisition.download_service.clone(),
        queue: acquisition.track_acquisition_queue.clone(),
        coordinator: acquisition.heart_acquisition_coordinator.clone(),
        radio_queues: stores.radio_queues.clone(),
        write_gate: navidrome.family_write_gate.clone(),
        library: navidrome.local_library.clone(),
        concurrency: Some(stores.download_concurrency.clone()),
        names: Some(stores.external_id_registry.clone()),
        soulseek: Some(soulseek_link),
        spotiflac: Some(acquisition.spotiflac.clone()),
        clock: Clock::system(),
    })
}

/// Playlists kept ready, over the lists, the plays and getting songs ahead.
#[allow(clippy::too_many_arguments)]
fn keep_ready_service(
    settings: &Arc<SettingsStore>,
    config_dir: &ConfigFolder,
    stores: &Stores,
    imports: &Arc<crate::services::imports::ImportService>,
    mixes: &Arc<GeneratedPlaylistService>,
    charts: &Arc<ChartPlaylistService>,
    metadata: &Arc<dyn IMusicMetadataService>,
    library: &Arc<dyn ILocalLibraryService>,
    prefetch: &Arc<PrefetchService>,
    held: &crate::services::playlists::held_playlists::HeldSlot,
    playlists: &Arc<dyn LibraryApi>,
) -> Arc<KeepReadyService> {
    let sources = AppKeepReadySources {
        settings: settings.clone(),
        imports: imports.clone(),
        registry: stores.external_id_registry.clone(),
        mixes: mixes.clone(),
        charts: charts.clone(),
        family: stores.family_store.clone(),
        family_playlists: stores.family_playlists.clone(),
        listening: stores.listening.clone(),
        metadata: metadata.clone(),
        library: library.clone(),
        held: Arc::clone(held),
        playlists: Arc::clone(playlists),
    };
    KeepReadyService::new(
        settings.clone(),
        Arc::new(KeepReadyStore::new(Some(config_dir.join("keep-ready.json")))),
        Arc::new(sources),
        prefetch.clone(),
        stores.preview_copies.clone(),
        Clock::system(),
    )
}

/// The tagging and verification services, which the download base
/// (`services::common::BaseDownloadService`) and the tag preview are built over.
struct Tagging {
    loudness_meter: Arc<dyn ILoudnessMeter>,
    audio_fingerprinter: Arc<AudioFingerprinter>,
    spectrum_analyzer: Arc<SpectrumAnalyzer>,
    release_identifier: Arc<ReleaseIdentifier>,
    tag_preview: Arc<TagPreview>,
    download_verification: Arc<DownloadVerificationService>,
    download_cover_resolver: Arc<DownloadCoverResolver>,
    candidate_deps: Arc<CandidateCheckDeps>,
}

impl Tagging {
    fn build(settings: &Arc<SettingsStore>, clients: &MetadataClients) -> Tagging {
        let loudness_meter: Arc<dyn ILoudnessMeter> = Arc::new(LoudnessMeter::new());
        let audio_fingerprinter = Arc::new(AudioFingerprinter::new());
        let spectrum_analyzer = Arc::new(SpectrumAnalyzer::new());
        let release_identifier = Arc::new(ReleaseIdentifier::new(
            Arc::clone(settings),
            Arc::new(LockedFacts),
            Some(Arc::clone(&clients.music_brainz) as Arc<dyn ReleaseLookup>),
            Some(Arc::clone(&clients.deezer_metadata) as Arc<dyn CatalogLookup>),
        ));
        let download_verification = Arc::new(DownloadVerificationService::new(
            Arc::clone(&audio_fingerprinter),
            Arc::clone(&clients.acoust_id),
            Arc::clone(settings),
            Some(Arc::clone(&clients.music_brainz)),
            Some(Arc::clone(&spectrum_analyzer)),
        ));
        let tag_preview = Arc::new(TagPreview::new(
            Arc::clone(settings),
            Arc::clone(&release_identifier),
            Arc::new(LockedFacts),
            Some(Arc::clone(&download_verification) as Arc<dyn FingerprintVerifier>),
            Some(Arc::new(MeterPreview(Arc::clone(&loudness_meter)))),
            Arc::new(CatalogBlanks),
        ));
        let download_cover_resolver = Arc::new(DownloadCoverResolver::new(
            Arc::clone(&clients.cover_art_archive),
            Arc::clone(&clients.cover_art_aggregator),
            http_client_factory::default_client(),
            Arc::clone(settings),
            Some(Arc::clone(&clients.itunes_cover_art)),
        ));
        let candidate_deps = Arc::new(CandidateCheckDeps {
            fingerprinter: Arc::clone(&audio_fingerprinter),
            ..CandidateCheckDeps::new()
        });
        Tagging {
            loudness_meter,
            audio_fingerprinter,
            spectrum_analyzer,
            release_identifier,
            tag_preview,
            download_verification,
            download_cover_resolver,
            candidate_deps,
        }
    }
}

/// What the download service is built over beyond the acquisition pipeline's own services: the
/// tagging and verification services, the lyrics writer and slskd's client.
struct DownloadDeps<'a> {
    tagging: &'a Tagging,
    lyrics: &'a Arc<LyricsSidecarWriter>,
    soulseek_client: &'a SoulseekClient,
    gate_parts: &'a GateParts,
    /// Whether hearts and plays are judged by the heart gate.
    heart_gate: bool,
}

/// The acquisition pipeline, over the services it routes to. Two links would close a cycle, so
/// they are weak: `AcquisitionActivity` holds the download service weakly, set once it exists,
/// and `StarOnArrival` listens to the tracker through a weak reference. The tracker's own
/// services (the song path resolver, the identity, the library service) depend on nothing of
/// this, so they are handed over at construction.
struct Acquisition {
    download_service: Arc<dyn IDownloadService>,
    /// The base of the Soulseek download service, once the library it joins a single to exists.
    /// None when a test swapped in its own service.
    base_download: Option<Arc<crate::services::common::BaseDownloadService>>,
    lidarr_client: Arc<LidarrClient>,
    spotiflac: Arc<SpotiflacClient>,
    lidarr_album_claims: Arc<LidarrAlbumClaims>,
    lidarr_import_handoff: Arc<LidarrImportHandoff>,
    lidarr_track_fetcher: Arc<dyn ILidarrTrackFetcher>,
    lidarr_hearts: Arc<dyn ILidarrHeartAcquisitionService>,
    lidarr_files: Arc<LidarrFiles>,
    lidarr_keeper: KeeperSlot,
    track_acquisition_queue: Arc<TrackAcquisitionQueue>,
    acquisition_activity: Arc<AcquisitionActivity>,
    acquisition_tracker: Arc<AcquisitionTracker>,
    song_finder: Arc<SongFinder>,
    star_on_arrival: Arc<StarOnArrival>,
    upgrade_queue: Arc<UpgradeQueue>,
    upgrade_sources: Arc<UpgradeSources>,
    library_ownership: Arc<LibraryOwnership>,
    heart_ownership: Arc<HeartOwnership>,
    heart_acquisition_coordinator: Arc<HeartAcquisitionCoordinator>,
    external_search: Arc<ExternalSearchService>,
    family_pool_service: Arc<FamilyPool>,
    kept_rechecks: Arc<KeptRechecks>,
    /// The catalog's clip, one for the heart's checks and the review sweep, so a clip fetched for one
    /// is not fetched for the other.
    catalog_clip: Arc<CatalogClip>,
}

impl Acquisition {
    fn build(
        settings: &Arc<SettingsStore>,
        stores: &Stores,
        navidrome: &NavidromeServices,
        integrations: &Integrations,
        clients: &MetadataClients,
        music_metadata: Arc<dyn IMusicMetadataService>,
        soulseek_link: Arc<dyn ISoulseekLink>,
        downloads: DownloadDeps<'_>,
        download_service: Option<Arc<dyn IDownloadService>>,
    ) -> Acquisition {
        // Stars take turns per person while Family is on, and keep their order otherwise.
        let family_on = Arc::clone(settings);
        let track_acquisition_queue = Arc::new(
            TrackAcquisitionQueue::new()
                .with_fair_turns(Arc::new(move || family_on.current().family.enabled))
                .with_settings(Arc::clone(settings))
                .with_gate_parts(downloads.gate_parts.clone())
                .with_parked_store(Arc::clone(&stores.gate_parked))
                .with_picks(Arc::clone(&stores.download_picks)),
        );
        track_acquisition_queue.prepare_startup_parked();
        let acquisition_activity = Arc::new(AcquisitionActivity::new(track_acquisition_queue.clone()));
        let acquisition_tracker = Arc::new(AcquisitionTracker::new(
            Some(TrackerServices {
                identity: navidrome.navidrome_identity.clone(),
                resolver: navidrome.navidrome_song_path_resolver.clone(),
                library: navidrome.local_library.clone(),
            }),
            Clock::system(),
        ));
        // A download's lyrics look reports to its row in the downloads log, and each finished
        // download's log is saved with its fetched-songs entry, for the dashboard.
        downloads.lyrics.set_tracker(acquisition_tracker.clone());
        DownloadLogKeeper::attach(&acquisition_tracker, stores.download_history.clone());
        let star_on_arrival = StarOnArrival::new(
            acquisition_tracker.clone(),
            Some(StarNavidrome {
                proxy: navidrome.subsonic_proxy.clone(),
                identity: navidrome.navidrome_identity.clone(),
                resolver: navidrome.navidrome_song_path_resolver.clone(),
            }),
            settings.clone(),
            Clock::system(),
        );
        let upgrade_queue = stores.upgrade_queue.clone();
        // Mornye: its check is kept in mornye-check.json and pushes once per stretch of failing.
        let check_notifications = integrations.notifications.clone();
        let spotiflac = Arc::new(
            SpotiflacClient::new(settings.clone())
                .with_slskd(soulseek_link.clone())
                .with_check(MornyeCheck::new(
                    stores.mornye_check.clone(),
                    CheckTimes::default(),
                    Some(Arc::new(move |words: String| {
                        check_notifications.notify(NotificationEvent {
                            detail: Some(words),
                            ..NotificationEvent::new(NotificationEventType::MornyeCheck)
                        });
                    })),
                )),
        );
        let upgrade_sources = Arc::new(
            UpgradeSources::new(settings.clone(), Some(soulseek_link.clone()))
                .with_spotiflac(spotiflac.clone()),
        );
        let library_ownership = Arc::new(LibraryOwnership::new(
            settings.clone(),
            Some(OwnershipNavidrome {
                identity: navidrome.navidrome_identity.clone(),
                http: navidrome.http.clone(),
                resolver: navidrome.navidrome_song_path_resolver.clone(),
            }),
            navidrome.local_library.clone(),
        ));
        // With Family on, a member's own songs are never the shared library's copy.
        library_ownership.set_scope(navidrome.library_scope.clone());

        // Lidarr. What the heart service needs besides (the download pipeline, the journal, the
        // ownership check, the upgrade queue) is built by the time it is.
        let lidarr_client = Arc::new(LidarrClient::new(settings.clone()));
        let lidarr_album_claims = Arc::new(LidarrAlbumClaims::new());
        let lidarr_import_handoff = Arc::new(LidarrImportHandoff::new());
        let lidarr_fetcher = Arc::new(LidarrTrackFetcher::with_music_folder(
            lidarr_client.clone(),
            settings.clone(),
            lidarr_album_claims.clone(),
            navidrome.music_folder.clone(),
        ));
        let lidarr_track_fetcher: Arc<dyn ILidarrTrackFetcher> = lidarr_fetcher.clone();

        // The gates of hearted albums' chains, which every source's check point files tracks by.
        let album_gates = Arc::new(AlbumGates::new());

        // The download service: the base is built over the services above, and the Soulseek
        // backend's optional ones are the link and Lidarr's two. A handler test may swap in its
        // own.
        let (download_service, soulseek_backend, base_download) = match download_service {
            Some(fake) => (fake, None, None),
            None => {
                let (download_base, backend) = SoulseekDownloadService::build(
                    DownloadCore {
                        settings: settings.clone(),
                        local_library: navidrome.local_library.clone(),
                        metadata: music_metadata.clone(),
                        navidrome_identity: navidrome.navidrome_identity.clone(),
                        history: stores.download_history.clone(),
                        notifications: integrations.notifications.clone(),
                    },
                    DownloadServices {
                        concurrency: Some(stores.download_concurrency.clone()),
                        tracker: Some(acquisition_tracker.clone()),
                        ownership: Some(library_ownership.clone()),
                        upgrade_queue: Some(upgrade_queue.clone()),
                        upgrade_sources: Some(upgrade_sources.clone()),
                        action_journal: Some(stores.library_action_journal.clone()),
                        review_queue: Some(stores.notice_queue.clone()),
                        // No playlist sync service is built.
                        playlist_sync: None,
                        deezer: Some(clients.deezer_metadata.clone()),
                        music_brainz: Some(clients.music_brainz.clone()),
                        own_names: Some(OwnNamesLookup::new(
                            clients.deezer_metadata.clone(),
                            clients.music_brainz.clone(),
                        )),
                        release_identifier: Some(downloads.tagging.release_identifier.clone()),
                        loudness_meter: Some(downloads.tagging.loudness_meter.clone()),
                        cover_resolver: Some(downloads.tagging.download_cover_resolver.clone()),
                        lyrics: Some(downloads.lyrics.clone()),
                        last_fm: Some(integrations.last_fm.clone()),
                        picks: Some(stores.download_picks.clone()),
                        write_gate: Some(stores.library_write_gate.clone()),
                        folder_check: Some(stores.library_folder_check.clone()),
                        lidarr_pending: Some(stores.lidarr_pending.clone()),
                        family: Some(navidrome.family_pool_service.clone() as Arc<dyn FamilyPlacement>),
                        arrivals: Some(stores.download_arrivals.clone()),
                        recent_placements: Some(stores.recent_placements.clone()),
                        prefetched: Some(stores.prefetch_store.clone() as Arc<dyn PrefetchedFiles>),
                        album_gates: Some(album_gates.clone()),
                        id_registry: Some(stores.external_id_registry.clone()),
                        lengths: clients.lengths.clone(),
                        music_folder: Some(navidrome.music_folder.clone()),
                        gate_parts: Some(downloads.gate_parts.clone()),
                        album_walks: Some(Arc::clone(&stores.album_walks)),
                    },
                    SoulseekDownloadParts {
                        slskd: downloads.soulseek_client.clone(),
                        rejected_peers: stores.rejected_peers.clone(),
                        verification: downloads.tagging.download_verification.clone(),
                        youtube: stores.you_tube_resolver.clone(),
                        id_registry: stores.external_id_registry.clone(),
                        soulseek_link: Some(soulseek_link.clone()),
                        lidarr_imports: Some(lidarr_import_handoff.clone()),
                        lidarr_fetcher: Some(lidarr_track_fetcher.clone()),
                        spotiflac: Some(spotiflac.clone()),
                        preview_copies: Some(stores.preview_copies.clone()),
                    },
                );
                // A play's own pick registers as a flight a settle joins.
                backend.use_pick_flights(stores.stream_size_warmer.flights());
                backend.use_bad_copy_registry(Arc::clone(&stores.bad_copies));
                backend.use_fix_specs(Arc::clone(&stores.fix_specs));
                backend.use_candidate_deps(Arc::clone(&downloads.tagging.candidate_deps));
                (
                    download_base.clone() as Arc<dyn IDownloadService>,
                    Some(backend),
                    Some(download_base),
                )
            }
        };
        acquisition_activity.set_downloads(&download_service);
        // The heart gate's expectation asks the catalog (Deezer's, unless a test build named its
        // own, E21e); its heard lengths ask the shim.
        downloads
            .tagging
            .download_verification
            .use_length_catalog(clients.lengths.clone().unwrap_or_else(|| {
                clients.deezer_metadata.clone()
                    as Arc<dyn crate::services::common::expected_length::LengthCatalog>
            }));
        downloads
            .tagging
            .download_verification
            .use_resolver(stores.you_tube_resolver.clone());

        let lidarr_heart_service = LidarrHeartAcquisitionService::with_music_folder(
            lidarr_client.clone(),
            music_metadata.clone(),
            clients.deezer_metadata.clone(),
            settings.clone(),
            navidrome.music_folder.clone(),
            integrations.notifications.clone(),
            LidarrHeartExtras {
                tracker: Some(acquisition_tracker.clone()),
                music_brainz: Some(clients.music_brainz.clone()),
                claims: Some(lidarr_album_claims.clone()),
                imports: Some(lidarr_import_handoff.clone()),
                ids: Some(stores.external_id_registry.clone()),
                downloads: Some(download_service.clone()),
                journal: Some(stores.library_action_journal.clone()),
                ownership: Some(library_ownership.clone()),
                upgrades: Some(upgrade_queue.clone()),
                pending: Some(stores.lidarr_pending.clone()),
                catalog: None,
                lengths: clients.lengths.clone(),
                rounds: Some({
                    let verification = downloads.tagging.download_verification.clone();
                    let pause: crate::services::lidarr::PauseRounds = Arc::new(
                        move |key: &str, gates: &[octo_core::fingerprint::heart_gate::HeartGate]| {
                            verification.pause_rounds(key, gates)
                        },
                    );
                    pause
                }),
                // A hearted album's import is filed track by track by its own sound.
                album_gates: Some(album_gates.clone()),
                gates: downloads
                    .heart_gate
                    .then(|| downloads.tagging.download_verification.clone() as Arc<dyn HeartGates>),
                gate_parts: Some(downloads.gate_parts.clone()),
                kept: Some(stores.lidarr_kept.clone()),
                favorites: Some(star_on_arrival.clone()),
                library: Some(navidrome.local_library.clone()),
            },
        );
        // A replacement's fetch is picked and followed as a heart's search is.
        lidarr_fetcher.use_replacements(lidarr_heart_service.replacements());
        // A pick a restart cut short before its search is put back, and every search a restart
        // cut short is followed on.
        lidarr_heart_service.resume_after_restart();
        let lidarr_music = lidarr_heart_service.artist_music();
        // While hearted albums are left to Lidarr, the gate asks here which songs are Lidarr's
        // before any worker changes one.
        let lidarr_files = LidarrFiles::new(
            lidarr_client.clone(),
            settings.clone(),
            lidarr_music.clone(),
            Arc::downgrade(&navidrome.local_library),
            stores.lidarr_pending.clone(),
            stores.lidarr_kept.clone(),
        );
        lidarr_heart_service.use_files(lidarr_files.clone());
        downloads.gate_parts.gate.set_file_keeper(lidarr_files.clone());
        let lidarr_keeper = downloads.gate_parts.gate.keeper();
        library_ownership.use_keeper(lidarr_keeper.clone());
        let lidarr_indexers = lidarr_heart_service.clone();
        let lidarr_hearts: Arc<dyn ILidarrHeartAcquisitionService> = Arc::new(lidarr_heart_service);
        let heart_ownership = Arc::new(HeartOwnership::new(
            library_ownership.clone(),
            music_metadata.clone(),
            settings.clone(),
            Some(upgrade_queue.clone()),
            Some(upgrade_sources.clone()),
        ));
        // The pick of each song's video, which a play, the warmer, the shim's rounds and the heart
        // gate share.
        let video_picker = stores.video_picker.clone();
        if let Some(backend) = &soulseek_backend {
            backend.use_picker(video_picker.clone());
        }
        // The notes of each song heart's final clip check, which its gate writes and the coordinator
        // reads: a replay of the same video is not checked again while one holds.
        let checked_videos = {
            use crate::services::fingerprint::checked_videos::{CheckedFacts, CheckedVideos};
            let (acoust_id, resolver, rejected) = (
                clients.acoust_id.clone(),
                stores.you_tube_resolver.clone(),
                stores.rejected_peers.clone(),
            );
            Arc::new(CheckedVideos::new(CheckedFacts {
                acoust_id_off: Arc::new(move || !acoust_id.is_on()),
                shim_channels: Arc::new(move || resolver.answers_channels()),
                refused: Arc::new(move |song: &str, video: &str| {
                    rejected.is_denied_for_song_hearts(
                        song,
                        Some(crate::services::fingerprint::download_verification_service::YOUTUBE_PEER),
                        Some(video),
                    )
                }),
            }))
        };
        // The heart gate: what each person heard, the heard-master runner and the catalog's clip,
        // over the verification service every source's check point asks.
        let verification = downloads.tagging.download_verification.clone();
        let catalog_clip = Arc::new(
            CatalogClip::new(
                clients.deezer_metadata.clone(),
                stores.heard_samples.clone(),
                stores.you_tube_resolver.clone(),
            )
            .with_music_brainz(Some(clients.music_brainz.clone())),
        );
        // A download kept on its sound alone (no AcoustID account) is re-checked once an account is
        // connected: the review sweep keeps the note.
        verification.on_keyless_landed(Arc::new({
            let store = stores.review_sweep_store.clone();
            move || store.note_keyless_landed()
        }));
        if downloads.heart_gate {
            verification.use_heart(HeartParts {
                registry: stores.external_id_registry.clone(),
                samples: stores.heard_samples.clone(),
                master: Arc::new(HeardMasterCheck::new(stores.heard_samples.clone())),
                clip: catalog_clip.clone(),
                catalog: clients.deezer_metadata.clone(),
                holds: stores.soulseek_holds.clone(),
                rejected: stores.rejected_peers.clone(),
                picker: video_picker.clone(),
                copies: stores.preview_copies.clone(),
                lane: Arc::new(crate::services::fingerprint::imitation_play::ImitationLane::new()),
                checked: checked_videos.clone(),
            });
        }
        // A replacement's file that waits for AcoustID's bulk turn goes on once the lane gives
        // turns again.
        {
            let acoust_id = clients.acoust_id.clone();
            track_acquisition_queue.use_turns(Arc::new(move |wake| {
                acoust_id.hold_lookup_for(
                    crate::services::fingerprint::acoust_id_rate_limiter::LookupClass::Bulk,
                    wake,
                )
            }));
        }
        // Files kept as heard are checked again on a play or a heart of their song and after each
        // heart a gate proves; a check that could now prove a better copy queues its upgrade.
        let kept_rechecks = Arc::new(KeptRechecks::new(
            navidrome.local_library.clone(),
            clients.acoust_id.clone(),
            settings.clone(),
            stores.external_id_registry.clone(),
        ));
        {
            let (resolver, upgrades) = (
                navidrome.navidrome_song_path_resolver.clone(),
                upgrade_queue.clone(),
            );
            kept_rechecks.use_upgrade(Arc::new(move |kept: LocalSongMapping| {
                let (resolver, upgrades) = (resolver.clone(), upgrades.clone());
                Box::pin(async move {
                    let Some(navidrome_id) = resolver
                        .find_id_by_path(&kept.artist, &kept.title, &kept.local_path)
                        .await
                    else {
                        tracing::info!(
                            "Navidrome does not show {} yet; its upgrade waits for the next check",
                            kept.local_path
                        );
                        return;
                    };
                    let requester = kept
                        .heart
                        .as_ref()
                        .and_then(|heart| heart.users.first().cloned())
                        .unwrap_or_default();
                    upgrades.add(
                        vec![UpgradeAsk {
                            title: Some(kept.title.clone()),
                            artist: Some(kept.artist.clone()),
                            album: Some(kept.album.clone()),
                            ..UpgradeAsk::new(navidrome_id)
                        }],
                        &requester,
                        "recheck",
                        None,
                    );
                })
            }));
            let kept = Arc::downgrade(&kept_rechecks);
            stores
                .external_id_registry
                .on_heard(Arc::new(move |id: &str, _: &str, _: &HeardRecord| {
                    if let Some(kept) = kept.upgrade() {
                        let id = id.to_string();
                        tokio::spawn(async move {
                            kept.song_event(SoulseekMetadataService::PROVIDER_NAME, &id).await
                        });
                    }
                }));
        }
        let heart_acquisition_coordinator = HeartAcquisitionCoordinator::new(
            settings.clone(),
            track_acquisition_queue.clone(),
            download_service.clone(),
            lidarr_hearts.clone(),
            HeartCoordinatorExtras {
                kept: Some(kept_rechecks.clone()),
                tracker: Some(acquisition_tracker.clone()),
                id_registry: Some(stores.external_id_registry.clone()),
                frozen_lossless: Some(stores.subsonic_response_builder.serves_lossless()),
                soulseek: Some(soulseek_link.clone()),
                holds: Some(stores.soulseek_holds.clone()),
                owned: Some(heart_ownership.clone()),
                stars: Some(star_on_arrival.clone()),
                ahead: Some(stores.prefetch_store.clone() as Arc<dyn PrefetchedFiles>),
                gates: downloads
                    .heart_gate
                    .then(|| verification.clone() as Arc<dyn HeartGates>),
                music_brainz: Some(clients.music_brainz.clone()),
                heard: Some(stores.heard_samples.clone()),
                acoust_id_on: Some({
                    let acoust_id = clients.acoust_id.clone();
                    Arc::new(move || acoust_id.is_on())
                }),
                album_gates: Some(album_gates.clone()),
                metadata: Some(music_metadata.clone()),
                library: Some(navidrome.local_library.clone()),
                deezer_answering: Some({
                    let deezer = clients.deezer_metadata.clone();
                    Arc::new(move || deezer.answering())
                }),
                checked: Some(checked_videos.clone()),
            },
        );
        // Held files no hold names go before any worker runs.
        heart_acquisition_coordinator.sweep_held_files();
        // The shim's rounds resume a held heart once the shim answers for it, and show a hold
        // they moved on its row.
        {
            let coordinator = Arc::downgrade(&heart_acquisition_coordinator);
            stores.heard_samples.on_resume(Arc::new(move |key: &str| {
                if let Some(coordinator) = coordinator.upgrade() {
                    coordinator.resume_held(key);
                }
            }));
            let coordinator = Arc::downgrade(&heart_acquisition_coordinator);
            stores.heard_samples.on_hold_row(Arc::new(
                move |record: &crate::services::common::HeldAcquisition| {
                    if let Some(coordinator) = coordinator.upgrade() {
                        coordinator.hold_row_for(record);
                    }
                },
            ));
            // What the rounds say on the rows that wait on the shim, over each row's own line.
            let coordinator = Arc::downgrade(&heart_acquisition_coordinator);
            stores.heard_samples.on_shim_note(Arc::new(
                move |record: &crate::services::common::HeldAcquisition, note: Option<&str>| {
                    if let Some(coordinator) = coordinator.upgrade() {
                        coordinator.shim_note_for(record, note);
                    }
                },
            ));
            // A video the rounds find gone is given up by its song, which picks again.
            let picker = Arc::downgrade(&video_picker);
            stores
                .heard_samples
                .on_gone(Arc::new(move |id: &str, video: &str| {
                    if let Some(picker) = picker.upgrade() {
                        let (id, video) = (id.to_string(), video.to_string());
                        tokio::spawn(async move { picker.after_gone(&id, &video).await });
                    }
                }));
            // A hold waiting for AcoustID resumes when its held lookup's turn comes.
            let coordinator = Arc::downgrade(&heart_acquisition_coordinator);
            verification.on_resume(Arc::new(move |key: &str| {
                if let Some(coordinator) = coordinator.upgrade() {
                    coordinator.resume_held(key);
                }
            }));
            rerun_holds_when_acoust_id_turns(&clients.acoust_id, &heart_acquisition_coordinator);
            // Deezer answering again after a call it did not answer runs every hold waiting for it.
            let coordinator = Arc::downgrade(&heart_acquisition_coordinator);
            clients.deezer_metadata.on_answered_again(Arc::new(move || {
                if let Some(coordinator) = coordinator.upgrade() {
                    coordinator.resume_waiting(WaitingFor::Deezer);
                }
            }));
            // Lidarr's indexers searching again runs every heart waiting for them; their health is
            // read only while one waits.
            let coordinator = Arc::downgrade(&heart_acquisition_coordinator);
            let holds = stores.soulseek_holds.clone();
            lidarr_indexers.on_indexers_back(
                Arc::new(move || {
                    if let Some(coordinator) = coordinator.upgrade() {
                        coordinator.resume_waiting(WaitingFor::LidarrIndexers);
                    }
                }),
                Some(Arc::new(move || {
                    holds
                        .snapshot()
                        .iter()
                        .any(|record| record.waiting_for == Some(WaitingFor::LidarrIndexers))
                })),
            );
            // The tracks a hearted album's Lidarr import held wait as held album tracks of the
            // heart, whenever the import comes.
            let coordinator = Arc::downgrade(&heart_acquisition_coordinator);
            lidarr_indexers.on_album_holds(Arc::new(
                move |provider: &str,
                      album: &str,
                      user: &str,
                      origin: octo_core::fingerprint::heart_gate::AcquisitionOrigin| {
                    if let Some(coordinator) = coordinator.upgrade() {
                        coordinator.file_album_holds(provider, album, user, origin);
                    }
                },
            ));
            // A follow of Lidarr that ended ends the saved album hearts whose chain was over
            // while it still brought the album.
            let coordinator = Arc::downgrade(&heart_acquisition_coordinator);
            lidarr_indexers.on_follow_ended(Arc::new(move |provider: &str, album: &str| {
                if let Some(coordinator) = coordinator.upgrade() {
                    coordinator.lidarr_follow_ended(provider, album);
                }
            }));
            // A heart handed to Lidarr for good before Lidarr could say it does not know the album
            // runs again, so the sources after Lidarr get their turn.
            let coordinator = Arc::downgrade(&heart_acquisition_coordinator);
            lidarr_indexers.on_kept_back(Arc::new(move |heart: &KeptAlbum| {
                if heart.quiet {
                    return;
                }
                let Some(coordinator) = coordinator.upgrade() else {
                    return;
                };
                let (provider, id) = (heart.provider.as_str(), heart.external_id.as_str());
                for user in heart.users() {
                    match heart.kind {
                        KeptKind::Album => {
                            coordinator.begin_album(provider, id, Some(&user));
                            coordinator.queue_album_after_lidarr(provider, id, Some(&user));
                        }
                        KeptKind::Song => coordinator.queue_track_after_lidarr(provider, id, Some(&user)),
                    }
                }
            }));
            // A want a source after Lidarr still fetches is left to that source when the follow ends.
            lidarr_indexers.on_still_fetched(heart_acquisition_coordinator.still_fetched_hook());
            // A turn withdrawn after the chain that failed has gone asks the same of the tracker.
            acquisition_tracker.use_fetches(heart_acquisition_coordinator.still_fetched_hook());
            acquisition_tracker.use_settings(settings.clone());
            // A held song streamed again brings a new heard source to the holds that wait on one.
            let coordinator = Arc::downgrade(&heart_acquisition_coordinator);
            stores.external_id_registry.on_heard(Arc::new(
                move |id: &str, user: &str, record: &HeardRecord| {
                    if let Some(coordinator) = coordinator.upgrade() {
                        coordinator.heard_again(id, user, record);
                    }
                },
            ));
            // A kept file that a check finds is another song holds its heart for a play.
            let coordinator = Arc::downgrade(&heart_acquisition_coordinator);
            kept_rechecks.use_hold(Arc::new(
                move |provider: &str, id: &str, users: &[String], line: &str| {
                    if let Some(coordinator) = coordinator.upgrade() {
                        coordinator.hold_not_yet_proven(provider, id, users, line);
                    }
                },
            ));
            // The holds a person waits on join kept files in the one order a heart's proof checks
            // items in.
            let (waiting, recheck) = (
                Arc::downgrade(&heart_acquisition_coordinator),
                Arc::downgrade(&heart_acquisition_coordinator),
            );
            kept_rechecks.use_holds(
                Arc::new(move || {
                    waiting
                        .upgrade()
                        .map(|coordinator| coordinator.rechecked_holds())
                        .unwrap_or_default()
                }),
                Arc::new(move |key: &str| {
                    if let Some(coordinator) = recheck.upgrade() {
                        coordinator.resume_held(key);
                    }
                }),
            );
        }
        // A kept file's checks ask MusicBrainz as the heart's gate does, and its replacements are
        // compared with its own print.
        kept_rechecks.use_music_brainz(clients.music_brainz.clone(), clients.deezer_metadata.clone());
        kept_rechecks.use_samples(stores.heard_samples.clone());
        // What a replacement's original is by its own sound, which Lidarr's walk picks an album
        // for when the original's tags and its album name find none.
        {
            let kept = kept_rechecks.clone();
            lidarr_fetcher.use_original_sound(Arc::new(move |path: String, seconds: Option<i32>| {
                let kept = kept.clone();
                Box::pin(async move {
                    match kept
                        .original_sound(
                            &path,
                            seconds,
                            crate::services::fingerprint::acoust_id_rate_limiter::LookupClass::Bulk,
                        )
                        .await
                    {
                        crate::services::library::upgrade_queue::OriginalSound::Clear(r) => r.ids,
                        _ => Vec::new(),
                    }
                })
            }));
        }
        heart_acquisition_coordinator.use_family(FamilyHooks {
            gate: navidrome.family_write_gate.clone(),
            pool: navidrome.family_pool_service.clone(),
            metadata: music_metadata.clone(),
        });
        // The album hearts a restart interrupted start again (the owners' with the resumer, the
        // members' once Family's places are ready), and their albums are known to the registry.
        heart_acquisition_coordinator.use_album_hearts(stores.album_hearts.clone());
        // Check family request approval before re-entering parked request settles after restart.
        {
            let family_requests = Arc::clone(&stores.family_requests);
            heart_acquisition_coordinator.use_request_approval_check(Arc::new(move |id: &str| {
                family_requests
                    .get(id)
                    .is_some_and(|r| r.state == octo_core::family::request::RequestState::Approved)
            }));
        }
        // Connect Album-mode background walks to heart take-back and late-load journal recovery.
        if let Some(base) = &base_download {
            struct CoordinatorWalkTakeBackHook(std::sync::Weak<HeartAcquisitionCoordinator>);
            impl crate::services::common::WalkTakeBackHook for CoordinatorWalkTakeBackHook {
                fn register_walk(
                    &self,
                    provider: &str,
                    trigger_song: &str,
                    person: &str,
                    stop: CancellationToken,
                ) -> Box<dyn Send + Sync> {
                    Box::new(self.0.upgrade().map(|coordinator| {
                        coordinator.register_walk_run(provider, trigger_song, person, stop)
                    }))
                }
            }
            base.set_walk_take_back(Arc::new(CoordinatorWalkTakeBackHook(Arc::downgrade(
                &heart_acquisition_coordinator,
            ))));
            base.set_held_settle_queue(Arc::clone(&track_acquisition_queue));
            let weak_base = Arc::downgrade(base);
            stores.album_walks.set_late_load_handler(Arc::new(move |records| {
                if let Some(base) = weak_base.upgrade() {
                    for rec in records {
                        base.spawn_resumed_album_walk(rec);
                    }
                }
            }));
        }
        let song_finder = Arc::new(SongFinder::new(SongFinderServices {
            settings: Some(settings.clone()),
            upgrade_queue: Some(upgrade_queue.clone()),
            upgrade_sources: Some(upgrade_sources.clone()),
            executor: true,
            tracker: Some(acquisition_tracker.clone()),
            acquisitions: Some(track_acquisition_queue.clone()),
            picks: Some(stores.download_picks.clone()),
            local_library: Some(navidrome.local_library.clone()),
            id_registry: Some(stores.external_id_registry.clone()),
            resolver: Some(navidrome.navidrome_song_path_resolver.clone()),
            soulseek: soulseek_backend,
            soulseek_link: Some(soulseek_link.clone()),
            lidarr_fetcher: Some(lidarr_fetcher),
            lidarr_client: Some(lidarr_client.clone()),
            lidarr_music: Some(lidarr_music),
            family: Default::default(),
            // A pick's file is held to the recording its song is, by the import rule.
            gates: downloads
                .heart_gate
                .then(|| verification.clone() as Arc<dyn HeartGates>),
            journal: Some(stores.library_action_journal.clone()),
        }));
        song_finder.use_family(navidrome.family_write_gate.clone());
        let external_search = Arc::new(ExternalSearchService::new(
            music_metadata,
            Some(integrations.last_fm.clone()),
            Some(settings.clone()),
            clients.you_tube_music.clone(),
            clients.discovery_sources.clone(),
            stores.external_id_registry.clone(),
        ));
        Acquisition {
            download_service,
            base_download,
            lidarr_client,
            spotiflac,
            lidarr_album_claims,
            lidarr_import_handoff,
            lidarr_track_fetcher,
            lidarr_hearts,
            lidarr_files,
            lidarr_keeper,
            track_acquisition_queue,
            acquisition_activity,
            acquisition_tracker,
            song_finder,
            star_on_arrival,
            upgrade_queue,
            upgrade_sources,
            library_ownership,
            heart_ownership,
            heart_acquisition_coordinator,
            external_search,
            family_pool_service: navidrome.family_pool_service.clone(),
            kept_rechecks,
            catalog_clip,
        }
    }

    /// Says which songs Lidarr keeps.
    fn library_ownership_keeper(&self) -> KeeperSlot {
        self.lidarr_keeper.clone()
    }

    /// `AcquisitionWorker`, `SoulseekHoldResumer`, `ShimRechecks`, `CacheCleanupService` and
    /// `MornyeLeftPassJobs`, as workers.
    fn register_workers(
        &self,
        workers: &WorkerSupervisor,
        settings: &Arc<SettingsStore>,
        stores: &Stores,
        notifications: &Arc<NotificationService>,
        verification: &Arc<DownloadVerificationService>,
    ) {
        let rounds = Arc::clone(verification);
        let mut worker = AcquisitionWorker::new(
            self.track_acquisition_queue.clone(),
            self.download_service.clone(),
            stores.external_id_registry.clone(),
            notifications.clone(),
            Some(stores.download_concurrency.clone()),
            settings.clone(),
        )
        .with_family(self.family_pool_service.clone() as Arc<dyn FamilyPlacement>)
        .with_tracker(self.acquisition_tracker.clone())
        .with_end_rounds(Arc::new(move |key: &str| rounds.pause_acquisition(key)));
        if let Some(base) = &self.base_download {
            worker = worker.with_base_download(Arc::clone(base));
        }
        let worker = Arc::new(worker);
        workers.register("AcquisitionWorker", move |stopping| worker.clone().run(stopping));
        let lidarr_files = self.lidarr_files.clone();
        workers.register("LidarrFiles", move |stopping| lidarr_files.clone().run(stopping));
        let resumer = Arc::new(
            SoulseekHoldResumer::new(
                stores.soulseek_holds.clone(),
                self.heart_acquisition_coordinator.clone(),
            )
            .with_heard(stores.heard_samples.clone())
            // With no AcoustID account, its start pass checks the holds that wait for one by the
            // catalog's clip.
            .with_keyless_start({
                let verification = Arc::clone(verification);
                Arc::new(move || !verification.has_api_key())
            }),
        );
        workers.register("SoulseekHoldResumer", move |stopping| {
            resumer.clone().run(stopping)
        });
        // The loop that owes the shim's waits a look every ten minutes, whatever else happens.
        let rechecks = Arc::downgrade(&stores.heard_samples);
        workers.register("ShimRechecks", move |stopping| {
            HeardSamples::recheck_loop(rechecks.clone(), stopping)
        });
        let cleanup = Arc::new(CacheCleanupService::new(settings.clone()));
        workers.register("CacheCleanupService", move |stopping| {
            cleanup.clone().run(stopping)
        });
        let spotiflac = self.spotiflac.clone();
        workers.register("MornyeLeftPassJobs", move |stopping| {
            spotiflac.clone().clean_left_pass_jobs(stopping)
        });
    }
}

/// The Last.fm, ListenBrainz and notification services. None runs in the background until it is
/// used: the scrobble queue drains on a task of its own while plays wait.
struct Integrations {
    last_fm: Arc<LastFmService>,
    last_fm_scrobbles: Arc<LastFmScrobbleService>,
    listen_brainz: Arc<ListenBrainzService>,
    notifications: Arc<NotificationService>,
    recent_scrobbles: Arc<RecentScrobbles>,
}

impl Integrations {
    fn build(
        settings: &Arc<SettingsStore>,
        settings_writer: &Arc<SettingsFileWriter>,
        deezer: &Arc<DeezerMetadataService>,
        last_fm_base_url: Option<&str>,
        last_fm_key: &Arc<LastFmKey>,
    ) -> Self {
        let notifications_client = NotificationService::client();
        // A list of sinks, so adding a transport is one line here.
        let sinks: Vec<Arc<dyn INotificationSink>> = vec![
            Arc::new(NtfySink::new(notifications_client.clone(), Arc::clone(settings))),
            Arc::new(DiscordSink::new(notifications_client, Arc::clone(settings))),
        ];
        Self {
            last_fm: Arc::new(LastFmService::with_key(
                Arc::clone(settings),
                last_fm_base_url.unwrap_or(LastFmService::BASE_URL),
                Arc::clone(last_fm_key),
            )),
            last_fm_scrobbles: Arc::new(LastFmScrobbleService::new(
                Arc::clone(settings),
                Arc::clone(settings_writer),
            )),
            listen_brainz: Arc::new(ListenBrainzService::new(Arc::clone(settings))),
            notifications: Arc::new(NotificationService::new(
                sinks,
                Arc::clone(settings),
                Some(Arc::clone(deezer)),
            )),
            recent_scrobbles: Arc::new(RecentScrobbles::new()),
        }
    }
}

/// The Navidrome-facing services, built in dependency order.
struct NavidromeServices {
    http: reqwest::Client,
    subsonic_proxy: SubsonicProxyService,
    navidrome_identity: NavidromeIdentityService,
    music_folder: MusicFolder,
    local_library_impl: Arc<LocalLibraryService>,
    local_library: Arc<dyn ILocalLibraryService>,
    navidrome_song_path_resolver: Arc<dyn LibraryApi>,
    navidrome_playlist_api: Arc<dyn LibraryApi>,
    /// The music folder's allowed roots, the Family members folder among them, in both modes: the
    /// Navidrome library's path resolver, and what a member's own library trashes against.
    song_path_roots: Arc<NavidromeSongPathResolver>,
    /// The library the two fields above answer from; filled with Octo's own library after it is
    /// built (Octo mode).
    library_slot: Arc<LibraryApiSlot>,
    /// Navidrome's native API, for the own library's Navidrome follower. None in Octo mode.
    navidrome_api: Option<Arc<NavidromePlaylistApi>>,
    member_stars: Arc<dyn MemberStars>,
    member_marks: Arc<dyn MemberMarks>,
    other_listeners: Arc<dyn OtherListeners>,
    startup_validation: Arc<StartupValidationOrchestrator>,
    navidrome_admin: Arc<NavidromeAdmin>,
    library_index: Arc<LibraryIndex>,
    /// Told whenever Octo starts a Navidrome scan, for the own library's scan follow.
    #[allow(
        clippy::disallowed_types,
        reason = "a scan notice; the own-library scan follower reads Navidrome over HTTP"
    )]
    own_library_scan: Arc<tokio::sync::Notify>,
    library_scope: ScopeResolver,
    family_pool_service: Arc<FamilyPool>,
    personal_library: Arc<PersonalLibrary>,
    family_write_gate: Arc<FamilyWriteGate>,
}

impl NavidromeServices {
    /// `create_download_directory`: whether to create the download directory (not for handler
    /// tests). `more_validators` run after Subsonic's, in the order given.
    fn build(
        settings: &Arc<SettingsStore>,
        stores: &Stores,
        music_folder: MusicFolder,
        create_download_directory: bool,
        more_validators: Vec<Arc<dyn IStartupValidator>>,
        accounts: &Arc<AccountService>,
        user_data: &Arc<UserDataService>,
    ) -> Self {
        let http = http_client_factory::default_client();
        let navidrome_identity = NavidromeIdentityService::new(Arc::clone(settings), http.clone());
        music_folder.attach_identity(navidrome_identity.clone());
        #[allow(
            clippy::disallowed_types,
            reason = "a scan notice; the index reads Navidrome over HTTP"
        )]
        let index_scan_notify = Arc::new(tokio::sync::Notify::new());
        let library_index = Arc::new(
            LibraryIndex::new(
                navidrome_identity.clone(),
                http.clone(),
                Arc::clone(settings),
                index_scan_notify,
            )
            .with_music_folder(music_folder.clone()),
        );
        let family_store = Arc::clone(&stores.family_store);
        library_index.keep_reading_while(move || family_store.has_personal_libraries());
        let library_scope = ScopeResolver::new(
            Arc::clone(settings),
            Arc::clone(&stores.family_store),
            Arc::clone(&library_index),
        );
        #[allow(
            clippy::disallowed_types,
            reason = "a scan notice; the own-library scan follower reads Navidrome over HTTP"
        )]
        let own_library_scan = Arc::new(tokio::sync::Notify::new());
        let library = LocalLibraryService::with_music_folder(
            Arc::clone(settings),
            http.clone(),
            Arc::clone(&stores.external_id_registry),
            navidrome_identity.clone(),
            music_folder.clone(),
        )
        .with_scan_notice(library_index.scan_notice())
        .with_scan_notice(Arc::clone(&own_library_scan));
        if create_download_directory {
            library.create_download_directory();
        }
        let local_library_impl = Arc::new(library);
        let local_library: Arc<dyn ILocalLibraryService> = local_library_impl.clone();
        let mut validators: Vec<Arc<dyn IStartupValidator>> = Vec::new();
        if !settings.startup_mode().is_octo() {
            validators.push(Arc::new(SubsonicStartupValidator::new(
                // Deliberately the URL Octo started with, not the live one.
                settings.current().subsonic.url.clone(),
                http.clone(),
            )));
        }
        validators.extend(more_validators);
        let octo = settings.startup_mode().is_octo();
        let library_slot = LibraryApiSlot::new(if octo {
            LibraryKind::Octo
        } else {
            LibraryKind::Navidrome
        });
        let navidrome_api = (!octo).then(|| {
            Arc::new(NavidromePlaylistApi::new(
                http.clone(),
                navidrome_identity.clone(),
                Arc::clone(settings),
            ))
        });
        let song_path_roots = Arc::new(
            NavidromeSongPathResolver::new(
                navidrome_identity.clone(),
                Arc::clone(&local_library),
                http.clone(),
                Arc::clone(settings),
            )
            .with_music_folder(music_folder.clone()),
        );
        song_path_roots.set_scope(Arc::new(library_scope.clone()));
        if let Some(api) = &navidrome_api {
            library_slot.fill(NavidromeLibraryApi::both(
                Arc::clone(api),
                Arc::clone(&song_path_roots),
            ));
        }
        let library: Arc<dyn LibraryApi> = library_slot.clone();
        let member_credentials = Arc::new(MemberCredentials::new(
            Arc::clone(&stores.family_store),
            Arc::clone(&stores.family_vault),
            Arc::clone(settings),
        ));
        let member_stars: Arc<dyn MemberStars> = if octo {
            Arc::new(OwnMemberStars::new(Arc::clone(user_data)))
        } else {
            Arc::new(NavidromeMemberStars::new(
                Arc::clone(settings),
                http.clone(),
                Arc::clone(&member_credentials),
            ))
        };
        let member_marks: Arc<dyn MemberMarks> = if octo {
            Arc::new(OwnMemberMarks::new(
                Arc::clone(settings),
                Arc::clone(accounts),
                Arc::clone(user_data),
            ))
        } else {
            Arc::new(NavidromeMemberMarks::new(
                Arc::clone(settings),
                http.clone(),
                Arc::clone(&stores.family_store),
                Arc::clone(&member_credentials),
            ))
        };
        let other_listeners: Arc<dyn OtherListeners> = if octo {
            Arc::new(OwnOtherListeners::new(Arc::clone(accounts), Arc::clone(settings)))
        } else {
            Arc::new(NavidromeOtherListeners::new(
                Arc::new(NavidromeAdmin::new(
                    navidrome_identity.clone(),
                    http.clone(),
                    Arc::clone(settings),
                )),
                Arc::clone(&stores.family_store),
            ))
        };
        // The family pool and members' own libraries. Nothing of it acts while Family is off.
        let shared_music_folder = music_folder.clone();
        let family_pool_service = FamilyPool::new(PoolParts {
            settings: Arc::clone(settings),
            store: Arc::clone(&stores.family_pool),
            family: Arc::clone(&stores.family_store),
            index: Arc::clone(&library_index),
            library: Arc::clone(&local_library),
            playlists: Arc::clone(&stores.family_playlists),
            stars: Arc::clone(&member_stars),
            shared_root: Box::new(move || shared_music_folder.current_string()),
        });
        // Promotions, shared copies and relayouts take the music folder gate's share, so none of
        // them names a file while a library job moves folders.
        family_pool_service.set_write_gate(stores.library_write_gate.clone());
        let personal_library = Arc::new(PersonalLibrary::new(
            Arc::clone(settings),
            Arc::clone(&stores.family_store),
            Arc::clone(&library_index),
            Arc::clone(&family_pool_service),
        ));
        let family_write_gate = Arc::new(FamilyWriteGate::new(
            Arc::clone(settings),
            Arc::clone(&stores.family_store),
            Arc::clone(&personal_library),
        ));
        NavidromeServices {
            family_pool_service,
            personal_library,
            family_write_gate,
            subsonic_proxy: SubsonicProxyService::new(Arc::clone(settings)),
            navidrome_song_path_resolver: Arc::clone(&library),
            navidrome_playlist_api: library,
            song_path_roots,
            library_slot,
            navidrome_api,
            member_stars,
            member_marks,
            other_listeners,
            startup_validation: Arc::new(StartupValidationOrchestrator::new(validators)),
            navidrome_admin: Arc::new(NavidromeAdmin::new(
                navidrome_identity.clone(),
                http.clone(),
                Arc::clone(settings),
            )),
            library_index,
            own_library_scan,
            library_scope,
            navidrome_identity,
            music_folder,
            local_library_impl,
            local_library,
            http,
        }
    }
}

/// The own library's parts from the services built before it.
fn own_library_parts(
    settings: &Arc<SettingsStore>,
    config_dir: &ConfigFolder,
    navidrome: &NavidromeServices,
    stores: &Stores,
    gate: GateParts,
    seams: Seams,
) -> ServiceParts {
    let registry = Arc::clone(&stores.external_id_registry);
    ServiceParts {
        settings: Arc::clone(settings),
        config_dir: config_dir.to_path_buf(),
        navidrome: navidrome.navidrome_api.as_ref().map(|api| NavidromeParts {
            identity: navidrome.navidrome_identity.clone(),
            admin: Arc::clone(&navidrome.navidrome_admin),
            api: Arc::clone(api),
        }),
        reserved: Arc::new(move |id: &str| registry.peek(id).is_some()),
        kick: Arc::clone(&navidrome.own_library_scan),
        music_folder: navidrome.music_folder.clone(),
        gate,
        seams,
    }
}

/// Starts an approved fix request in `song_fix`. The fix service owns the request service this is
/// given to, so it is held weakly: neither keeps the other alive.
fn fix_runner(song_fix: &Arc<SongFixService>) -> FixRequestRunner {
    let song_fix = Arc::downgrade(song_fix);
    Arc::new(move |song_id, spec, owner| {
        let song_fix = song_fix.clone();
        Box::pin(async move {
            let could_not = || "Could not start fixing this song.".to_string();
            let service = song_fix.upgrade().ok_or_else(could_not)?;
            match service.start_approved_fix_request(&song_id, &spec, &owner).await {
                Ok(snapshot) if matches!(snapshot.state.as_str(), "failed" | "busy") => {
                    Err(snapshot.detail.unwrap_or_else(could_not))
                }
                Ok(_) => Ok(()),
                Err(err) => Err(err.message),
            }
        })
    })
}

/// Has library radio index a listener's library again once Octo's own library changes. The radio
/// holds the library weakly, so neither keeps the other alive.
fn follow_own_library(song_radio: &SongRadioService, own_library: &Arc<OwnLibraryService>) {
    if let Some(library_radio) = song_radio.library_radio() {
        let own_library = Arc::downgrade(own_library);
        library_radio.follow_library(Arc::new(move || {
            own_library.upgrade().map_or(0, |library| library.total_commits())
        }));
    }
}

/// Fills the library slot with Octo's own library when nothing filled it at build (Octo mode).
fn fill_own_library_api(
    navidrome: &NavidromeServices,
    own_library: &Arc<OwnLibraryService>,
    accounts: &Arc<AccountService>,
    user_data: &Arc<UserDataService>,
    settings: &Arc<SettingsStore>,
) {
    if navidrome.library_slot.is_filled() {
        return;
    }
    let source = Arc::clone(own_library);
    navidrome
        .library_slot
        .fill(Arc::new(OwnLibraryApi::new(OwnLibraryParts {
            library: Arc::new(move || {
                let source = Arc::clone(&source);
                Box::pin(async move { source.request_store().await })
            }),
            user_data: Arc::clone(user_data),
            accounts: Arc::clone(accounts),
            settings: Arc::clone(settings),
            music_folder: navidrome.music_folder.clone(),
        })));
}

/// Octo's library manager, in Octo mode only. It reads the own library's store as the library
/// slot does (or `library` when a test sets one), keeps its run backups under the data folder,
/// and reads files under the system root the own library reads under.
#[allow(clippy::too_many_arguments)]
fn manage_service(
    settings: &Arc<SettingsStore>,
    own_library: &Arc<OwnLibraryService>,
    accounts: &Arc<AccountService>,
    user_data: &Arc<UserDataService>,
    family: &Arc<FamilyPool>,
    config_dir: &ConfigFolder,
    library: Option<LibraryStore>,
    clock: Option<Arc<dyn ManageClock>>,
) -> Option<Arc<ManageService>> {
    if !settings.startup_mode().is_octo() {
        return None;
    }
    let library = library.unwrap_or_else(|| {
        let source = Arc::clone(own_library);
        Arc::new(move || source.live_store())
    });
    Some(ManageService::new(ManageParts {
        library,
        own_library: Arc::clone(own_library),
        user_data: Arc::clone(user_data),
        accounts: Arc::clone(accounts),
        settings: Arc::clone(settings),
        family: Some(Arc::clone(family)),
        data_dir: config_dir.to_path_buf(),
        sys_root: PathBuf::from("/"),
        clock: clock.unwrap_or_else(|| Arc::new(ManageSystemClock)),
    }))
}

/// The write funnel's journal and, in Octo mode, the same journal for the run engine: Manage's
/// edit journal over the file journal (armed runs keep their intents in `edit_file`), else the
/// file journal alone. The edit journal reads `library` when a test sets one, else the own
/// library's store, held weakly: the journal lives in the own library's write hooks, so a strong
/// hold would keep both alive for good.
fn edit_journal(
    config_dir: &ConfigFolder,
    own_library: &Arc<OwnLibraryService>,
    octo: bool,
    library: Option<LibraryStore>,
    runtime: tokio::runtime::Handle,
) -> (Arc<dyn TagJournal>, Option<Arc<EditJournal>>) {
    let files = FileTagJournal::open(config_dir).expect("the tag write journal folder");
    if !octo {
        return (Arc::new(files), None);
    }
    let library = library.unwrap_or_else(|| {
        let source = Arc::downgrade(own_library);
        Arc::new(move || source.upgrade().and_then(|own| own.live_store()))
    });
    let journal = Arc::new(
        EditJournal::open(config_dir, files, library, runtime).expect("the edit run journal folder"),
    );
    (Arc::clone(&journal) as Arc<dyn TagJournal>, Some(journal))
}

/// The dashboard sign-in's services: the throttle, the recovery code beside the settings, and
/// the hourly role check.
struct AdminSignIn {
    throttle: Arc<SignInThrottle>,
    recovery_code: Arc<AdminRecoveryCode>,
    role_check: Arc<AdminRoleCheck>,
}

impl AdminSignIn {
    fn build(
        settings: &Arc<SettingsStore>,
        stores: &Stores,
        navidrome: &NavidromeServices,
        config_dir: &ConfigFolder,
    ) -> AdminSignIn {
        AdminSignIn {
            throttle: Arc::new(SignInThrottle::new()),
            recovery_code: Arc::new(AdminRecoveryCode::new(config_dir.join("admin-recovery-code"))),
            role_check: Arc::new(AdminRoleCheck::new(
                navidrome.navidrome_identity.clone(),
                Arc::clone(navidrome.subsonic_proxy.navidrome_proof()),
                stores.browse_sessions.clone(),
                navidrome.http.clone(),
                settings.clone(),
            )),
        }
    }
}

/// The stores and clients, over the config directory every state file sits in (the directory
/// of settings.json).
struct Stores {
    download_history: Arc<DownloadHistoryService>,
    /// Told of every outside song whose file lands in the music folder.
    download_arrivals: Arc<DownloadArrivals>,
    /// The files downloads placed lately that the library server may not list yet,
    /// `recent-placements.json`.
    recent_placements: Arc<crate::services::common::recent_placements::RecentPlacements>,
    download_concurrency: Arc<DownloadConcurrency>,
    download_picks: Arc<DownloadPicks>,
    soulseek_holds: Arc<SoulseekHoldStore>,
    /// Parked downloads, pending member settles, and leftover folders, `gate-parked.json`.
    gate_parked: Arc<GateParkedStore>,
    /// Album-mode background walks, `album-walks.json`.
    album_walks: Arc<AlbumWalks>,
    /// Each person's album hearts whose chain has not run every source, `album-hearts.json`.
    album_hearts: Arc<crate::services::common::album_heart_store::AlbumHeartStore>,
    /// Mornye's check episodes and the songs it refused while paused, `mornye-check.json`.
    mornye_check: Arc<MornyeCheckStore>,
    you_tube_resolver: Arc<YouTubeResolver>,
    stream_size_warmer: Arc<StreamSizeWarmer>,
    /// The pick of each song's video, shared by a play, the warmer, the heart gate and the
    /// shim's rounds.
    video_picker: Arc<VideoPicker>,
    list_changed: Arc<crate::services::subsonic::list_changed::ListChanged>,
    local_cover_cache: Arc<LocalCoverCache>,
    external_id_registry: Arc<ExternalIdRegistry>,
    radio_queues: Arc<RadioQueueStore>,
    prefetch_store: Arc<PrefetchStore>,
    preview_copies: Arc<PreviewCopies>,
    converted_copies: Arc<ConvertedCopies>,
    library_conversions: Arc<ConvertedCopies>,
    heard_samples: Arc<HeardSamples>,
    directory_browser: Arc<DirectoryBrowser>,
    browse_sessions: Arc<BrowseSessionStore>,
    rejected_peers: Arc<RejectedPeerRegistry>,
    bad_copies: Arc<BadCopyRegistry>,
    fix_specs: Arc<FixSpecStore>,
    release_check: Arc<ReleaseCheck>,
    subsonic_response_builder: Arc<SubsonicResponseBuilder>,
    library_action_journal: Arc<LibraryActionJournal>,
    tag_edit_journal: Arc<TagEditJournal>,
    edit_written: Arc<EditWritten>,
    library_write_gate: LibraryWriteGate,
    library_folder_check: Arc<crate::services::admin::library_folder_check::LibraryFolderCheck>,
    upgrade_queue: Arc<UpgradeQueue>,
    quality_upgrade_store: Arc<QualityUpgradeStore>,
    notice_queue: Arc<NoticeQueue>,
    review_sweep_store: Arc<ReviewSweepStore>,
    youtube_check_store: Arc<YoutubeCheckStore>,
    identity_sweep_store: Arc<IdentitySweepStore>,
    lidarr_pending: Arc<LidarrPendingAlbums>,
    lidarr_kept: Arc<LidarrKeptAlbums>,
    family_vault: Arc<FamilyVault>,
    family_store: Arc<FamilyStore>,
    family_requests: Arc<RequestStore>,
    family_saved: Arc<SavedStore>,
    family_playlists: Arc<FamilyPlaylistStore>,
    family_pool: Arc<FamilyPoolStore>,
    listening: Arc<crate::services::listening::ListeningLog>,
}

impl Stores {
    fn build(settings: &Arc<SettingsStore>, config_dir: &ConfigFolder) -> Stores {
        Self::build_with(settings, config_dir, None)
    }

    /// `registry`: a test's own registry in place of the one over `external-ids.json`.
    fn build_with(
        settings: &Arc<SettingsStore>,
        config_dir: &ConfigFolder,
        registry: Option<Arc<ExternalIdRegistry>>,
    ) -> Stores {
        let ttl_settings = settings.clone();
        let external_id_registry = registry.unwrap_or_else(|| {
            Arc::new(ExternalIdRegistry::new(Some(
                config_dir.join("external-ids.json"),
            )))
        });
        let you_tube_resolver = Arc::new(YouTubeResolver::new(settings));
        // The songs fetched ahead: the Prefetch folder, or `prefetch` beside settings.json.
        let prefetch_settings = settings.clone();
        let default_prefetch = config_dir.join("prefetch");
        let prefetch_store = Arc::new(PrefetchStore::new(
            Arc::new(move || {
                prefetch_settings
                    .current()
                    .prefetch
                    .effective_folder()
                    .map_or_else(|| default_prefetch.clone(), PathBuf::from)
            }),
            Clock::system(),
        ));
        // Whole copies of previews, beside settings.json. No new copy starts while the disk has less
        // free than getting songs ahead keeps.
        let copies_settings = settings.clone();
        let preview_copies = PreviewCopies::new(
            config_dir.join("preview-copies"),
            you_tube_resolver.clone(),
            Clock::system(),
            move || copies_settings.current().prefetch.effective_min_free_bytes(),
        );
        // Songs found online made in the format a client asks for, beside the copies they are
        // made from, under the same free-space floor.
        let converted_settings = settings.clone();
        let converted_copies = ConvertedCopies::new(
            config_dir.join("preview-copies").join("converted"),
            Clock::system(),
            move || converted_settings.current().prefetch.effective_min_free_bytes(),
        );
        let library_settings = settings.clone();
        let library_conversions = ConvertedCopies::for_library(
            config_dir.join("preview-copies").join("library"),
            Clock::system(),
            move || library_settings.current().prefetch.effective_min_free_bytes(),
        );
        let cover_settings = settings.clone();
        let local_cover_cache = Arc::new(LocalCoverCache::new(
            config_dir.join("cover-cache"),
            Arc::new(move || cover_settings.current().subsonic.effective_cover_cache_bytes()),
        ));
        let soulseek_holds = Arc::new(SoulseekHoldStore::new(Some(
            config_dir.join("soulseek-holds.json"),
        )));
        let heard_samples = HeardSamples::new(HeardSampleParts {
            folder: config_dir.join("heard-samples"),
            scratch: config_dir.join("preview-copies").join("scratch"),
            settings: settings.clone(),
            registry: external_id_registry.clone(),
            youtube: you_tube_resolver.clone(),
            copies: preview_copies.clone(),
            prefetch: prefetch_store.clone(),
            holds: soulseek_holds.clone(),
            clock: Clock::system(),
        });
        let rejected_peers = Arc::new(RejectedPeerRegistry::new(
            Some(config_dir.join("rejected-peers.json")),
            // Read at every use, so changing the TTL takes effect without a restart.
            Some(Arc::new(move || {
                ttl_settings.current().soulseek.effective_rejected_peer_ttl_days()
            })),
        ));
        // The pick of each song's video, which a play, the warmer, the shim's rounds and the heart
        // gate share, so all of them pin the same video.
        let video_picker = VideoPicker::new(
            you_tube_resolver.clone(),
            external_id_registry.clone(),
            Some(heard_samples.clone()),
            rejected_peers.clone(),
        );
        // Every row the response builder sends without a size asks this to learn one.
        let warm_settings = settings.clone();
        let stream_size_warmer = StreamSizeWarmer::new(
            external_id_registry.clone(),
            Arc::new(ShimSource::new(you_tube_resolver.clone(), video_picker.clone())),
        )
        .with_per_minute(Arc::new(move || {
            warm_settings
                .current()
                .subsonic
                .effective_stream_size_warm_per_minute()
        }))
        .shared();
        let download_history = Arc::new(DownloadHistoryService::new(
            config_dir.join("downloads-history.json"),
        ));
        let notice_queue = Arc::new(NoticeQueue::with_path(Some(config_dir.join("notice-queue.json"))));
        // Download questions saved before each said whether it went to someone who asked are
        // marked once, from the download log.
        notice_queue.fill_askers(|path, asked_at| download_history.entry_for_path_by(path, asked_at));
        Stores {
            download_history,
            download_arrivals: Arc::new(DownloadArrivals::default()),
            recent_placements: Arc::new(crate::services::common::recent_placements::RecentPlacements::new(
                Some(config_dir.join("recent-placements.json")),
            )),
            download_concurrency: Arc::new(DownloadConcurrency::new(settings.clone())),
            download_picks: Arc::new(DownloadPicks::default()),
            soulseek_holds,
            gate_parked: Arc::new(GateParkedStore::new(Some(config_dir.join("gate-parked.json")))),
            album_walks: Arc::new(AlbumWalks::new(Some(config_dir.join("album-walks.json")))),
            album_hearts: Arc::new(crate::services::common::album_heart_store::AlbumHeartStore::new(
                Some(config_dir.join("album-hearts.json")),
            )),
            mornye_check: Arc::new(MornyeCheckStore::new(Some(config_dir.join("mornye-check.json")))),
            you_tube_resolver,
            subsonic_response_builder: Arc::new(SubsonicResponseBuilder::new(
                stream_size_warmer.clone(),
                &settings.current().subsonic,
            )),
            stream_size_warmer,
            video_picker,
            list_changed: Arc::new(crate::services::subsonic::list_changed::ListChanged::new(
                Some(config_dir.join("list-changed.json")),
                external_id_registry.clone(),
            )),
            local_cover_cache,
            external_id_registry,
            radio_queues: Arc::new(RadioQueueStore::new()),
            prefetch_store,
            preview_copies,
            converted_copies,
            library_conversions,
            heard_samples,
            directory_browser: Arc::new(DirectoryBrowser::new()),
            browse_sessions: Arc::new(BrowseSessionStore::new(Some(
                config_dir.join("browse-sessions.json"),
            ))),
            rejected_peers,
            bad_copies: Arc::new(BadCopyRegistry::new(Some(config_dir.join(BAD_COPIES_FILENAME)))),
            fix_specs: Arc::new(FixSpecStore::new()),
            release_check: Arc::new(ReleaseCheck::new(
                config_dir.join("update").join("release.json"),
                settings.clone(),
            )),
            library_action_journal: Arc::new(LibraryActionJournal::with_path_and_settings(
                Some(config_dir.join("library-actions.json")),
                &settings.current().gate,
            )),
            tag_edit_journal: Arc::new(TagEditJournal::new(Some(config_dir.join("tag-edits.json")))),
            edit_written: EditWritten::load(Some(config_dir.join("edit-written-v2.json"))),
            library_write_gate: LibraryWriteGate::new(),
            library_folder_check: Arc::default(),
            upgrade_queue: Arc::new(UpgradeQueue::with_path(Some(config_dir.join("upgrades.json")))),
            quality_upgrade_store: Arc::new(QualityUpgradeStore::with_path(Some(
                config_dir.join("quality-upgrade.json"),
            ))),
            notice_queue,
            review_sweep_store: Arc::new(ReviewSweepStore::new(Some(config_dir.join("review-sweep.json")))),
            youtube_check_store: Arc::new(YoutubeCheckStore::new(Some(
                config_dir.join("youtube-check.json"),
            ))),
            identity_sweep_store: Arc::new(IdentitySweepStore::new(Some(
                config_dir.join("identity-sweep.json"),
            ))),
            lidarr_pending: Arc::new(LidarrPendingAlbums::new(Some(
                config_dir.join("lidarr-pending.json"),
            ))),
            lidarr_kept: Arc::new(LidarrKeptAlbums::new(Some(config_dir.join("lidarr-albums.json")))),
            family_vault: Arc::new(FamilyVault::open(config_dir)),
            family_store: Arc::new(FamilyStore::new(Some(config_dir.join("family.json")))),
            family_requests: Arc::new(RequestStore::new(Some(config_dir.join("family-requests.json")))),
            family_saved: Arc::new(SavedStore::new(Some(config_dir.join("family-saved.json")))),
            family_playlists: Arc::new(FamilyPlaylistStore::new(Some(
                config_dir.join("family-playlists.json"),
            ))),
            family_pool: Arc::new(FamilyPoolStore::new(Some(config_dir.join("family-pool.json")))),
            listening: Arc::new(crate::services::listening::ListeningLog::new(
                config_dir.join("listening"),
                settings.clone(),
            )),
        }
    }

    /// The flushers of the registries, journals and queues (each flushes on a timer and once
    /// more on shutdown), and the release check.
    fn register_workers(&self, workers: &WorkerSupervisor) {
        let registry = self.external_id_registry.clone();
        workers.register("ExternalIdRegistry", move |token| {
            registry.clone().run_flusher(token)
        });
        let warmer = self.stream_size_warmer.clone();
        workers.register("StreamSizeWarmer", move |token| warmer.clone().run(token));
        // The shim's loudness completions, one held request at a time.
        let feed = self.stream_size_warmer.clone();
        workers.register("LoudnessFeed", move |token| feed.clone().run_loudness_feed(token));
        let pin_recheck = Arc::new(PinRecheck::new(
            self.external_id_registry.clone(),
            self.you_tube_resolver.clone(),
        ));
        workers.register("PinRecheck", move |token| pin_recheck.clone().run(token));
        let rejected = self.rejected_peers.clone();
        workers.register("RejectedPeerRegistry", move |token| {
            rejected.clone().run_flusher(token)
        });
        let release_check = self.release_check.clone();
        workers.register("ReleaseCheck", move |token| release_check.clone().run(token));
        let written = self.edit_written.clone();
        workers.register("EditWrittenStore", move |token| {
            written.clone().run_flusher(token)
        });
        let notices = self.notice_queue.clone();
        workers.register("NoticeQueue", move |token| notices.clone().run_flusher(token));
        let sweep = self.review_sweep_store.clone();
        workers.register("ReviewSweepStore", move |token| sweep.clone().run_flusher(token));
        let youtube_check = self.youtube_check_store.clone();
        workers.register("YoutubeCheckStore", move |token| {
            youtube_check.clone().run_flusher(token)
        });
        let identities = self.identity_sweep_store.clone();
        workers.register("IdentitySweepStore", move |token| {
            identities.clone().run_flusher(token)
        });
    }
}

/// The metadata clients, built in dependency order: each rate limiter before the client that
/// spends it, and the cover sources before the aggregator that asks them.
struct MetadataClients {
    deezer_rate_limiter: Arc<DeezerRateLimiter>,
    deezer_client: Arc<DeezerRateLimitHandler>,
    deezer_metadata: Arc<DeezerMetadataService>,
    music_brainz: Arc<MusicBrainzClient>,
    acoust_id_rate_limiter: Arc<AcoustIdRateLimiter>,
    acoust_id: Arc<AcoustIdClient>,
    itunes_cover_art: Arc<ITunesCoverArtLookup>,
    cover_art_aggregator: Arc<CoverArtAggregator>,
    cover_art_archive: Arc<CoverArtArchiveLookup>,
    /// The covers the charts named for their songs, served first by the aggregator.
    artwork_hints: Arc<ArtworkHints>,
    /// `YouTubeMusicClient`: the one client both the external search and the radio's YouTube
    /// Music source use, so the two spend one shim.
    you_tube_music: Arc<YouTubeMusicClient>,
    /// SoundCloud and Bandcamp discovery through the shim.
    discovery_sources: Arc<crate::services::discovery_sources::DiscoverySourcesClient>,
    /// The catalog the expected lengths are asked of: None is Deezer's (`deezer_metadata`).
    lengths: Option<Arc<dyn crate::services::common::expected_length::LengthCatalog>>,
    /// What Last.fm takes, method by method: shared by the Last.fm reads, the cover-art lookup
    /// and the status.
    last_fm_key: Arc<LastFmKey>,
}

impl MetadataClients {
    /// `itunes_cache`: where the iTunes matches persist, or None to keep them in memory only.
    fn build(settings: &Arc<SettingsStore>, itunes_cache: Option<PathBuf>) -> Self {
        Self::build_with(settings, itunes_cache, None, None)
    }

    /// `deezer_base_url`: a test's mock server in place of api.deezer.com; `deezer_api_host`: the
    /// host the door treats as Deezer's API (the mock's, when a test wires the catalog stand-in).
    fn build_with(
        settings: &Arc<SettingsStore>,
        itunes_cache: Option<PathBuf>,
        deezer_base_url: Option<&str>,
        deezer_api_host: Option<&str>,
    ) -> Self {
        let deezer_rate_limiter = Arc::new(DeezerRateLimiter::new());
        let deezer_client = Arc::new(match deezer_api_host {
            Some(host) => DeezerRateLimitHandler::with_api_host(Arc::clone(&deezer_rate_limiter), host),
            None => DeezerRateLimitHandler::new(Arc::clone(&deezer_rate_limiter)),
        });
        let deezer_metadata = Arc::new(match deezer_base_url {
            Some(base) => {
                DeezerMetadataService::with_base_url(Arc::clone(&deezer_client), Arc::clone(settings), base)
            }
            None => DeezerMetadataService::new(Arc::clone(&deezer_client), Arc::clone(settings)),
        });
        let acoust_id_rate_limiter = Arc::new(AcoustIdRateLimiter::new());
        let acoust_id = Arc::new(AcoustIdClient::new(
            Arc::new(AcoustIdRateLimitHandler::new(Arc::clone(&acoust_id_rate_limiter))),
            Arc::clone(settings),
        ));

        // The cover sources take their settings once: captured here, at construction.
        let current = settings.current();
        let itunes_cover_art = Arc::new(ITunesCoverArtLookup::new(itunes_cache));
        // Cover-art sources, in fallback order. The aggregator queries them sequentially; adding
        // or removing a source is a one-line change here.
        let artwork_hints = Arc::new(ArtworkHints::new());
        let last_fm_key = Arc::new(LastFmKey::new(Arc::clone(settings)));
        let sources: Vec<Arc<dyn ICoverArtSource>> = vec![
            // A discovery row's own source artwork first: it names the exact cover.
            Arc::new(SourceArtworkLookup::new()) as Arc<dyn ICoverArtSource>,
            // A chart's own artwork next: it names the cover exactly; the rest search by name.
            Arc::new(HintedArtwork::new(Arc::clone(&artwork_hints))) as Arc<dyn ICoverArtSource>,
            Arc::new(DeezerCoverArtLookup::new(
                Arc::clone(&deezer_client),
                &current.metadata,
            )),
            Arc::clone(&itunes_cover_art) as Arc<dyn ICoverArtSource>,
            Arc::new(
                LastFmCoverArtLookup::new(&current.last_fm, &current.metadata)
                    .with_shared_key(Arc::clone(&last_fm_key)),
            ),
        ];

        Self {
            deezer_rate_limiter,
            deezer_client,
            deezer_metadata,
            music_brainz: Arc::new(MusicBrainzClient::new()),
            acoust_id_rate_limiter,
            acoust_id,
            itunes_cover_art,
            cover_art_aggregator: Arc::new(CoverArtAggregator::new(sources)),
            cover_art_archive: Arc::new(CoverArtArchiveLookup::new()),
            artwork_hints,
            you_tube_music: Arc::new(YouTubeMusicClient::new(settings)),
            discovery_sources: Arc::new(crate::services::discovery_sources::DiscoverySourcesClient::new(
                settings,
            )),
            lengths: None,
            last_fm_key,
        }
    }
}

/// Apple's catalog standing in for Deezer's where Deezer does not serve this server, wired into
/// the Deezer client before any worker or request uses it. Test builds wire none.
struct CatalogStandIn {
    reach: Arc<DeezerReach>,
    apple: Arc<AppleCatalog>,
    stand_in: Arc<DeezerStandIn>,
}

impl CatalogStandIn {
    fn wire(clients: &MetadataClients, config_dir: &ConfigFolder) -> Self {
        let pace = ApplePace::shared();
        let apple = Arc::new(AppleCatalog::new(
            Arc::clone(&pace),
            Some(config_dir.join("apple-store.json")),
        ));
        Self::wire_with(clients, pace, apple, DeezerMetadataService::BASE)
    }

    /// A test's stand-in: Apple at its mock server on a pace that never waits, and `/infos` read
    /// from the test's mock Deezer.
    fn wire_for_tests(clients: &MetadataClients, apple_base: &str, deezer_base: &str) -> Self {
        let pace = Arc::new(ApplePace::new(PaceConfig::unpaced()));
        let apple = Arc::new(AppleCatalog::with_bases(
            Arc::clone(&pace),
            apple_base,
            apple_base,
            None,
        ));
        let wired = Self::wire_with(clients, pace, apple, deezer_base);
        clients.deezer_metadata.follow_switches();
        wired.stand_in.follow_switches();
        wired
    }

    fn wire_with(
        clients: &MetadataClients,
        pace: Arc<ApplePace>,
        apple: Arc<AppleCatalog>,
        infos_origin: &str,
    ) -> Self {
        let reach = Arc::new(DeezerReach::new(Arc::clone(&pace)));
        let stand_in = Arc::new(DeezerStandIn::new(Arc::clone(&reach), Arc::clone(&apple)));
        stand_in.set_door(Arc::downgrade(&clients.deezer_client));
        stand_in.set_hints(Arc::clone(&clients.artwork_hints));
        clients.itunes_cover_art.set_apple_catalog(Arc::clone(&apple));
        clients.deezer_client.set_stand_in(Arc::clone(&stand_in));
        reach.set_reader(Arc::new(DoorInfos::new(
            Arc::downgrade(&clients.deezer_client),
            infos_origin,
        )));
        Self {
            reach,
            apple,
            stand_in,
        }
    }

    /// Which Apple store to ask: the server's own country, once the charts can tell it.
    fn use_store_of(&self, settings: &Arc<SettingsStore>, top_songs: &TopSongsService) {
        let (pages, apple_has) = (top_songs.clone(), top_songs.clone());
        self.apple.set_store_source(Arc::new(ServerStore::new(
            Arc::clone(settings),
            Arc::new(move || pages.known_country()),
            Arc::new(move |code: &str| apple_has.has_country(code)),
            Arc::clone(&self.reach),
        )));
    }

    /// At start: Deezer's `/infos` is read once, and the Deezer service's caches and what the
    /// stand-in learned are cleared at every catalog switch from then on.
    fn register_workers(&self, workers: &WorkerSupervisor, deezer: &Arc<DeezerMetadataService>) {
        let (reach, stand_in, deezer) = (
            Arc::clone(&self.reach),
            Arc::clone(&self.stand_in),
            Arc::clone(deezer),
        );
        workers.register("DeezerReach", move |_stopping| {
            let (reach, stand_in, deezer) = (Arc::clone(&reach), Arc::clone(&stand_in), Arc::clone(&deezer));
            async move {
                deezer.follow_switches();
                stand_in.follow_switches();
                reach.read_at_start();
                Ok(())
            }
        });
    }
}

/// The lyrics services. `config_dir` None keeps the pins and the undo journal in memory (handler
/// tests).
struct Lyrics {
    choice_store: Arc<LyricsChoiceStore>,
    service: Arc<LyricsService>,
    choice_service: Arc<LyricsChoiceService>,
    sidecar_writer: Arc<LyricsSidecarWriter>,
    undo_journal: Arc<LyricsUndoJournal>,
    /// The lyrics and covers people turned down, `<config>/rejections.json`.
    rejections: Arc<RejectionStore>,
}

impl Lyrics {
    fn build(settings: &Arc<SettingsStore>, config_dir: Option<&ConfigFolder>) -> Lyrics {
        let sources = LyricsService::default_sources(
            lyrics_http::lyrics_http_client(),
            lyrics_http::kugou_http_client(),
        );
        let service = Arc::new(LyricsService::new(sources, settings.clone()));
        let choice_store = Arc::new(LyricsChoiceStore::new(
            config_dir.map(|dir| dir.join("lyrics-choices.json")),
        ));
        // The writer is given the library service (for the scan after writing inside songs)
        // with `set_library` once that is built.
        let sidecar_writer = Arc::new(LyricsSidecarWriter::new(service.clone(), settings.clone()));
        let undo_journal = Arc::new(LyricsUndoJournal::new(
            config_dir.map(|dir| dir.join("lyrics-undo.jsonl")),
        ));
        sidecar_writer.set_undo_journal(undo_journal.clone());
        Lyrics {
            choice_service: Arc::new(LyricsChoiceService::new(service.clone(), choice_store.clone())),
            choice_store,
            service,
            sidecar_writer,
            undo_journal,
            rejections: Arc::new(RejectionStore::new(
                config_dir.map(|dir| dir.join("rejections.json")),
            )),
        }
    }

    /// What Wrong lyrics and Wrong cover work with.
    fn song_answers(&self, covers: &Arc<CoverUpgradeWorker>) -> SongAnswers {
        SongAnswers {
            lyrics: self.service.clone(),
            choices: self.choice_service.clone(),
            sidecars: self.sidecar_writer.clone(),
            covers: covers.clone(),
            rejections: self.rejections.clone(),
        }
    }

    /// The writer held in the state is the same instance the worker runs, so downloads enqueue
    /// into the running worker.
    fn register_workers(&self, workers: &WorkerSupervisor) {
        let writer = self.sidecar_writer.clone();
        workers.register("LyricsSidecarWriter", move |stopping| {
            writer.clone().run(stopping)
        });
    }

    /// The library job, over the library service and the music folder, which exist only once
    /// Navidrome's services are built. `config_dir` None keeps the run in memory.
    fn library_job(
        &self,
        settings: &Arc<SettingsStore>,
        config_dir: Option<&ConfigFolder>,
        navidrome: &NavidromeServices,
    ) -> LyricsLibraryJob {
        let store = Arc::new(LyricsLibraryStore::new(
            config_dir.map(|dir| dir.join("lyrics-library.json")),
        ));
        let resolver = navidrome.navidrome_song_path_resolver.clone();
        let worker = Arc::new(
            LyricsLibraryWorker::new(
                store.clone(),
                self.sidecar_writer.clone(),
                settings.clone(),
                navidrome.local_library.clone(),
                move || resolver.music_root(),
                self.undo_journal.clone(),
            )
            .with_navidrome(
                Arc::new(navidrome.navidrome_identity.clone()),
                navidrome.http.clone(),
            ),
        );
        LyricsLibraryJob { store, worker }
    }
}

/// `LyricsLibraryStore` and `LyricsLibraryWorker`.
struct LyricsLibraryJob {
    store: Arc<LyricsLibraryStore>,
    worker: Arc<LyricsLibraryWorker>,
}

impl LyricsLibraryJob {
    /// The store's flusher (on a timer and once more on shutdown), and the worker, the same
    /// instance the state holds: the dashboard enqueues into the running loop.
    fn register_workers(&self, workers: &WorkerSupervisor) {
        let store = self.store.clone();
        workers.register("LyricsLibraryStore", move |stopping| {
            store.clone().run_flusher(stopping)
        });
        let worker = self.worker.clone();
        workers.register("LyricsLibraryWorker", move |stopping| {
            worker.clone().run(stopping)
        });
    }
}

/// "Tidy artists", over the same services the downloads and the other library jobs use, so the
/// records of a moved file follow it. `config_dir` None keeps its run, plan and journal in
/// memory (handler tests).
fn build_tidy(
    settings: &Arc<SettingsStore>,
    config_dir: Option<&ConfigFolder>,
    navidrome: &NavidromeServices,
    clients: &MetadataClients,
    stores: &Stores,
    jobs: &GenreAndCoverJobs,
    lyrics_undo: &Arc<LyricsUndoJournal>,
    lyrics_remap: LyricsPathRemap,
    quarantine: &Arc<LibraryActionQuarantine>,
) -> Arc<TidyWorker> {
    let (identity, http, list_settings, music_folder, local_library) = (
        navidrome.navidrome_identity.clone(),
        navidrome.http.clone(),
        settings.clone(),
        navidrome.music_folder.clone(),
        navidrome.local_library.clone(),
    );
    let list_songs: ListSongs = Arc::new(move || {
        let (identity, http, settings, music_folder, local_library) = (
            identity.clone(),
            http.clone(),
            list_settings.clone(),
            music_folder.clone(),
            local_library.clone(),
        );
        Box::pin(async move {
            let root = music_folder.current_string();
            let own = local_library.own_store();
            navidrome_song_list::list_for(&settings, own, Some(&identity), Some(&http), &root).await
        })
    });
    Arc::new(
        TidyWorker::new(
            Arc::new(TidyStore::new(
                config_dir.map(|dir| dir.join("tidy-run.json")),
                config_dir.map(|dir| dir.join("tidy-plan.json")),
            )),
            Arc::new(TidyJournal::new(
                config_dir.map(|dir| dir.join("tidy-journal.jsonl")),
            )),
            settings.clone(),
            TidyServices {
                library: Some(navidrome.local_library.clone()),
                music_brainz: Some(clients.music_brainz.clone()),
                notices: Some(stores.notice_queue.clone()),
                genre_journal: Some(jobs.genre_backfill_journal.clone()),
                tag_edits: Some(stores.tag_edit_journal.clone()),
                actions: Some(stores.library_action_journal.clone()),
                history: Some(stores.download_history.clone()),
                list_songs: Some(list_songs),
                cover_journal: Some(jobs.cover_upgrade_journal.clone()),
                lyrics_undo: Some(lyrics_undo.clone()),
                explicit: Some(jobs.explicit_backfill_store.clone()),
                // The same trash the library actions write, so a tidy's note rewrites share their
                // lock and their note index.
                quarantine: Some(Arc::clone(quarantine)),
                // Its own client: Lidarr's address and key are read from the settings at each
                // request, as every client of Octo's reads them.
                lidarr: Some(Arc::new(LidarrClient::new(settings.clone()))),
                lidarr_pending: Some(stores.lidarr_pending.clone()),
                identity: Some(Arc::new(navidrome.navidrome_identity.clone())),
                family_pool: Some(navidrome.family_pool_service.clone()),
                lyrics_remap: Some(lyrics_remap),
            },
        )
        .with_write_gate(stores.library_write_gate.clone())
        .with_music_folder(navidrome.music_folder.clone()),
    )
}

/// The genre backfill and the cover upgrade. `config_dir` None keeps their runs and journals in
/// memory (handler tests).
struct GenreAndCoverJobs {
    genre_backfill_store: Arc<GenreBackfillStore>,
    genre_backfill_journal: Arc<GenreBackfillJournal>,
    genre_backfill_worker: Arc<GenreBackfillWorker>,
    album_cover_finder: Arc<dyn IAlbumCoverFinder>,
    cover_upgrade_store: Arc<CoverUpgradeStore>,
    cover_upgrade_journal: Arc<CoverUpgradeJournal>,
    cover_upgrade_worker: Arc<CoverUpgradeWorker>,
    explicit_backfill_store: Arc<ExplicitBackfillStore>,
    explicit_backfill: Arc<ExplicitBackfill>,
}

impl GenreAndCoverJobs {
    fn build(
        settings: &Arc<SettingsStore>,
        config_dir: Option<&ConfigFolder>,
        navidrome: &NavidromeServices,
        clients: &MetadataClients,
        tag_edit_journal: &Arc<TagEditJournal>,
        edit_written: &Arc<EditWritten>,
        write_gate: &LibraryWriteGate,
    ) -> GenreAndCoverJobs {
        // Genre backfill state lives beside the other config-dir files so a run survives a
        // restart and can be resumed deliberately rather than silently restarting.
        let genre_backfill_store = Arc::new(GenreBackfillStore::new(
            config_dir.map(|dir| dir.join("genre-backfill.json")),
        ));
        let genre_backfill_journal = Arc::new(GenreBackfillJournal::new(
            config_dir.map(|dir| dir.join("genre-backfill-journal.jsonl")),
        ));
        let genre_backfill_worker = Arc::new(
            GenreBackfillWorker::new(
                genre_backfill_store.clone(),
                genre_backfill_journal.clone(),
                settings.clone(),
                Some(navidrome.local_library.clone()),
            )
            .with_write_gate(write_gate.clone())
            .with_music_folder(navidrome.music_folder.clone()),
        );

        // The cover upgrade: same shape as the genre backfill. Its journal keeps every replaced
        // picture (once per distinct picture, in cover-backups/) so a run can be undone.
        let cover_upgrade_store = Arc::new(CoverUpgradeStore::new(
            config_dir.map(|dir| dir.join("cover-upgrade.json")),
        ));
        let cover_upgrade_journal = Arc::new(CoverUpgradeJournal::new(
            config_dir.map(|dir| dir.join("cover-upgrade-journal.jsonl")),
        ));
        let album_cover_finder: Arc<dyn IAlbumCoverFinder> = Arc::new(AlbumCoverFinder::new(
            clients.itunes_cover_art.clone(),
            clients.cover_art_archive.clone(),
            clients.deezer_metadata.clone(),
            navidrome.http.clone(),
        ));
        let cover_upgrade_worker = Arc::new(
            CoverUpgradeWorker::new(
                cover_upgrade_store.clone(),
                cover_upgrade_journal.clone(),
                album_cover_finder.clone(),
                settings.clone(),
                CoverUpgradeServices {
                    library: Some(navidrome.local_library.clone()),
                    identity: Some(Arc::new(navidrome.navidrome_identity.clone())),
                    http: Some(navidrome.http.clone()),
                    write_gate: Some(write_gate.clone()),
                },
            )
            .with_music_folder(navidrome.music_folder.clone()),
        );
        // Marking the library explicit or clean: a preview, then the writes it found, journaled
        // in tag-edits.json like the apps' edits so a run (or one song) can be undone.
        let explicit_backfill_store = Arc::new(ExplicitBackfillStore::new(
            config_dir.map(|dir| dir.join("explicit-backfill.json")),
        ));
        let explicit_backfill = Arc::new(
            ExplicitBackfill::new(
                explicit_backfill_store.clone(),
                tag_edit_journal.clone(),
                Arc::new(DeezerExplicitCatalog::new(clients.deezer_metadata.clone())),
                settings.clone(),
                ExplicitBackfillServices {
                    identity: Some(Arc::new(navidrome.navidrome_identity.clone())),
                    http: Some(navidrome.http.clone()),
                    library: Some(navidrome.local_library.clone()),
                },
            )
            .with_write_gate(write_gate.clone())
            .with_library_scope(navidrome.library_scope.clone())
            .with_music_folder(navidrome.music_folder.clone()),
        );
        genre_backfill_worker.use_edit_written(Arc::clone(edit_written));
        cover_upgrade_worker.use_edit_written(Arc::clone(edit_written));
        explicit_backfill.use_edit_written(Arc::clone(edit_written));
        GenreAndCoverJobs {
            genre_backfill_store,
            genre_backfill_journal,
            genre_backfill_worker,
            album_cover_finder,
            cover_upgrade_store,
            cover_upgrade_journal,
            cover_upgrade_worker,
            explicit_backfill_store,
            explicit_backfill,
        }
    }

    /// The stores' flushers (on a timer and once more on shutdown), and the workers, the same
    /// instances the state holds, so the controllers enqueue into the running loops rather than
    /// a second copy of them.
    fn register_workers(&self, workers: &WorkerSupervisor) {
        let store = self.genre_backfill_store.clone();
        workers.register("GenreBackfillStore", move |stopping| {
            let store = store.clone();
            async move {
                store.run_flusher(stopping).await;
                Ok(())
            }
        });
        let worker = self.genre_backfill_worker.clone();
        workers.register("GenreBackfillWorker", move |stopping| {
            worker.clone().run(stopping)
        });
        let store = self.cover_upgrade_store.clone();
        workers.register("CoverUpgradeStore", move |stopping| {
            let store = store.clone();
            async move {
                store.run_flusher(stopping).await;
                Ok(())
            }
        });
        let worker = self.cover_upgrade_worker.clone();
        workers.register("CoverUpgradeWorker", move |stopping| worker.clone().run(stopping));
        let store = self.explicit_backfill_store.clone();
        workers.register("ExplicitBackfillStore", move |stopping| {
            let store = store.clone();
            async move {
                store.run_flusher(stopping).await;
                Ok(())
            }
        });
        let worker = self.explicit_backfill.clone();
        workers.register("ExplicitBackfill", move |stopping| worker.clone().run(stopping));
    }
}

/// Imports: the import service and the trickle that downloads into the library.
struct Imports {
    service: Arc<crate::services::imports::ImportService>,
    trickle: Arc<crate::services::imports::TrickleWorker>,
    /// Filled with the held playlists once they are built, so the keeper syncs under their locks.
    held_slot: HeldSlot,
}

impl Imports {
    /// `config_dir`: where the two files live; None keeps them in memory (endpoint tests).
    fn build(
        settings: &Arc<SettingsStore>,
        config_dir: Option<&ConfigFolder>,
        stores: &Stores,
        navidrome: &NavidromeServices,
        acquisition: &Acquisition,
        soulseek_link: Arc<dyn ISoulseekLink>,
        music_brainz: Option<Arc<MusicBrainzClient>>,
    ) -> Imports {
        use crate::services::imports::{
            ImportLikes, ImportMatcher, ImportParts, ImportPlaylists, ImportService, ImportStore,
            NavidromePlaylists, SpotifyLinkReader, TrickleQueue, TrickleServices, TrickleWorker,
            YouTubeLinkReader,
        };
        let file = |name: &str| config_dir.map(|dir| dir.join(name));
        let queue = Arc::new(TrickleQueue::new(file("imports-trickle.json")));
        let matcher = Arc::new({
            let matcher = ImportMatcher::new(navidrome.navidrome_playlist_api.clone())
                .with_library_scope(navidrome.library_scope.clone())
                .with_filed_names(Arc::clone(&navidrome.local_library))
                .with_isrc_file(file("imports-isrc.json"));
            match music_brainz {
                Some(music_brainz) => matcher.with_isrc_recordings(
                    crate::services::imports::import_matcher::isrc_recordings_from(music_brainz),
                ),
                None => matcher,
            }
        });
        let trickle = TrickleWorker::wired(
            queue.clone(),
            settings.clone(),
            TrickleServices {
                owned: acquisition.library_ownership.clone(),
                matcher: Some(matcher.clone()),
                ids: stores.external_id_registry.clone(),
                hearts: acquisition.heart_acquisition_coordinator.clone(),
                downloads: acquisition.track_acquisition_queue.clone(),
                tracker: acquisition.acquisition_tracker.clone(),
                soulseek: soulseek_link,
                spotiflac: Some(acquisition.spotiflac.clone()),
            },
        );
        trickle.on_abandoned(crate::services::imports::trickle_worker::let_go_in(
            navidrome.family_pool_service.clone(),
        ));
        let held_slot: HeldSlot = Arc::default();
        let service = ImportService::new(ImportParts {
            store: Arc::new(ImportStore::new(file("imports.json"))),
            likes: ImportLikes::new(file("imports-likes.json")),
            queue,
            trickle: trickle.clone(),
            matcher,
            playlists: ImportPlaylists::new(Arc::new(NavidromePlaylists {
                api: navidrome.navidrome_playlist_api.clone(),
                identity: navidrome.navidrome_identity.clone(),
            }))
            .with_held(Arc::clone(&held_slot)),
            links: Arc::new(SpotifyLinkReader::new(SpotifyLinkReader::client())),
            youtube_links: YouTubeLinkReader::from_settings(settings).map(Arc::new),
            settings: settings.clone(),
            tracker: Some(acquisition.acquisition_tracker.clone()),
        });
        let weak = Arc::downgrade(&service);
        stores
            .external_id_registry
            .set_recovery(Arc::new(move |id| weak.upgrade()?.preview_routing(id)));
        Imports {
            service,
            trickle,
            held_slot,
        }
    }

    fn register_workers(&self, workers: &WorkerSupervisor) {
        let trickle = self.trickle.clone();
        workers.register("TrickleWorker", move |stopping| {
            trickle.clone().run_loop(stopping)
        });
        let service = self.service.clone();
        workers.register("ImportService", move |stopping| {
            service.clone().run_loop(stopping)
        });
    }
}

/// Starts the held playlists in their order: the held store and its kept ids (held files and
/// `Replaced` records), the family seeds backfilled from the registry and their kept ids, the caps
/// counted, the registry's start finished (releasing keys nothing named again), then the recovery
/// sources (the playlists' seed index, asked before the imports hook the import group set). Then
/// binding listens to the tracker, and keep-marks and the import keeper write under the
/// playlists' locks. With `workers`, the start sweep, the attach pass and the store's flush pass
/// run as a worker.
#[allow(clippy::too_many_arguments)] // one argument per group the held playlists read from
fn start_held(
    stores: &Stores,
    navidrome: &NavidromeServices,
    acquisition: &Acquisition,
    metadata: &Arc<dyn IMusicMetadataService>,
    imports: &Imports,
    library_health: &Arc<LibraryHealthService>,
    dir: Option<PathBuf>,
    workers: Option<&WorkerSupervisor>,
) -> Arc<HeldPlaylists> {
    let registry = Arc::clone(&stores.external_id_registry);
    let seed_index = Arc::new(SeedIndex::new());
    let caps = Arc::new(PlaylistCaps::with_limits(
        PlaylistCaps::PERSON,
        PlaylistCaps::SERVER,
    ));
    let held = HeldPlaylists::start(HeldParts {
        store: HeldStore::new(dir),
        navidrome: Arc::new(AdminNavidrome {
            api: Arc::clone(&navidrome.navidrome_playlist_api),
        }),
        library: Arc::new(AppHeldLibrary {
            local: Arc::clone(&navidrome.local_library),
            resolver: Arc::clone(&navidrome.navidrome_song_path_resolver),
            scope: navidrome.library_scope.clone(),
            metadata: Arc::clone(metadata),
            history: Arc::clone(&stores.download_history),
        }),
        registry: Arc::clone(&registry),
        seed_index: Arc::clone(&seed_index),
        caps: Arc::clone(&caps),
        family: Some(Arc::clone(&stores.family_playlists)),
        timing: HeldTiming::default(),
        clock: Clock::system(),
    });
    stores.family_playlists.attach_kept(FamilyKept {
        registry: Arc::clone(&registry),
        seed_index: Arc::clone(&seed_index),
        caps: Arc::clone(&caps),
    });
    stores.family_playlists.backfill_seeds();
    stores.family_playlists.publish_kept();
    let mut counts = held.counted_by_owner();
    for (owner, n) in stores.family_playlists.counted_by_owner() {
        *counts.entry(owner).or_default() += n;
    }
    caps.reset(counts);
    registry.finish_start();
    registry.set_recovery_sources(vec![seed_index.recovery()]);
    held.listen(&acquisition.acquisition_tracker);
    if let Some(keep) = library_health.keep_marks() {
        keep.use_held(Arc::clone(&held));
    }
    *imports.held_slot.write() = Some(Arc::clone(&held));
    if let Some(workers) = workers {
        let worker = Arc::clone(&held);
        workers.register("HeldPlaylists", move |stopping| Arc::clone(&worker).run(stopping));
    }
    held
}

/// The Soulseek services, over the stores and clients they read.
struct SoulseekServices {
    client: SoulseekClient,
    link: Arc<SoulseekLink>,
    port_check: Arc<SoulseekPortCheck>,
    share_switch: Arc<SoulseekShareSwitch>,
    sharing: Arc<SoulseekSharing>,
    metadata: Arc<SoulseekMetadataService>,
    validator: Arc<dyn IStartupValidator>,
}

impl SoulseekServices {
    fn build(
        settings: &Arc<SettingsStore>,
        stores: &Stores,
        clients: &MetadataClients,
        last_fm: &Arc<LastFmService>,
        music_folder: &MusicFolder,
    ) -> Self {
        // The client deliberately keeps the address and login Octo started with.
        let client = SoulseekClient::new(&settings.current().soulseek);
        let slskd: Arc<dyn ISlskdShares> = Arc::new(client.clone());
        let port_check = Arc::new(SoulseekPortCheck::new(Arc::clone(settings)));
        let share_switch = Arc::new(SoulseekShareSwitch::new(slskd.clone(), Arc::clone(settings)));
        let metadata = Arc::new(SoulseekMetadataService::new(
            Arc::clone(&stores.you_tube_resolver),
            Arc::clone(&stores.external_id_registry),
            Arc::clone(&clients.deezer_metadata),
            Arc::clone(&clients.cover_art_aggregator),
            Some(Arc::clone(last_fm) as Arc<dyn LastFmTrackLengths>),
        ));
        metadata.use_discovery(Arc::clone(&clients.discovery_sources));
        SoulseekServices {
            sharing: Arc::new(SoulseekSharing::new(
                slskd,
                port_check.clone(),
                share_switch.clone(),
                Arc::clone(settings),
            )),
            port_check,
            share_switch,
            link: Arc::new(SoulseekLink::new(client.clone(), Arc::clone(settings))),
            metadata,
            validator: Arc::new(SoulseekStartupValidator::new(
                settings,
                client.clone(),
                music_folder.clone(),
            )),
            client,
        }
    }
}

/// Last.fm radio and the generated mixes.
struct Radio {
    state: Arc<LastFmRadioStateStore>,
    refresh_queue: Arc<LastFmRadioRefreshQueue>,
    sessions: Arc<LastFmRadioStreamSessionStore>,
    cache: Arc<LastFmRadioTrackCache>,
    recommendations: Arc<LastFmRadioRecommendationService>,
    streams: LastFmRadioStreamService,
    warmup: Arc<LastFmRadioWarmupService>,
    refresh_worker: Arc<LastFmRadioRefreshWorker>,
    generated_playlists: Arc<GeneratedPlaylistService>,
    sources: Arc<RadioSourceSet>,
    music_graph: Arc<OpenMusicGraphUpdater>,
    song_radio: Arc<SongRadioService>,
    outcomes: Arc<RadioOutcomeStore>,
    sonic_store: Arc<SonicStore>,
    sonic_worker: Arc<SonicAnalysisWorker>,
}

impl Radio {
    fn build(
        settings: &Arc<SettingsStore>,
        config_dir: &ConfigFolder,
        stores: &Stores,
        navidrome: &NavidromeServices,
        integrations: &Integrations,
        music_metadata: Arc<dyn IMusicMetadataService>,
        downloads: Arc<dyn IDownloadService>,
        overrides: &TestServices,
        deezer: &Arc<DeezerMetadataService>,
        acquisition: &Acquisition,
        music_brainz: &Arc<MusicBrainzClient>,
        you_tube_music: Arc<YouTubeMusicClient>,
    ) -> Radio {
        // Where radio's state files go: Octo:StateDirectory when set (tests point it at their own
        // folder), else beside the settings.
        let state_dir = settings
            .raw("Octo:StateDirectory")
            .filter(|dir| !dir.is_empty())
            .map(ConfigFolder::new)
            .unwrap_or_else(|| config_dir.clone());
        // What radio learns from listening: which source's songs each listener plays through or
        // skips.
        let outcomes = Arc::new(RadioOutcomeStore::new(
            state_dir.join("radio-outcomes.json"),
            settings.clone(),
        ));
        // Sounds alike (multi-source radio): what every library song sounds like, from octo-sonic.
        let sonic_store = Arc::new(SonicStore::new(state_dir.join("sonic-features.json")));
        let sonic_client: Arc<dyn ISonicClient> = overrides
            .sonic_client
            .clone()
            .unwrap_or_else(|| Arc::new(SonicClient::new(settings.clone())));
        // Each song's transition profile, made in the same reading.
        let transition_store = Arc::new(TransitionStore::new(state_dir.to_path_buf()));
        // A song found online whose measured tempo changes is a changed row in every list that
        // holds it; the store tells the ids once its own locks are let go.
        let registry = Arc::downgrade(&stores.external_id_registry);
        transition_store.stamp_with(Arc::new(move |ids: &[String]| {
            if let Some(registry) = registry.upgrade() {
                registry.stamp_ids(ids);
            }
        }));
        let sonic_library_root = std::env::var("OCTO_SONIC_LIBRARY_ROOT")
            .ok()
            .map(|raw| raw.trim().to_string())
            .filter(|trimmed| !trimmed.is_empty())
            .map(|trimmed| {
                let path = std::path::PathBuf::from(&trimmed);
                if !path.is_absolute() {
                    tracing::warn!(
                        "OCTO_SONIC_LIBRARY_ROOT ({}) is not an absolute path; Sonic analysis will stay disabled until an absolute path is set",
                        path.display()
                    );
                }
                path
            });
        let sonic_worker = SonicAnalysisWorker::new(
            sonic_store.clone(),
            transition_store,
            sonic_client,
            Arc::new(NavidromeSonicLibrary::new(
                navidrome.navidrome_playlist_api.clone(),
                navidrome.navidrome_song_path_resolver.clone(),
                sonic_library_root,
            )),
            acquisition.acquisition_activity.clone(),
            settings.clone(),
            Some(&acquisition.acquisition_tracker),
            Clock::system(),
        );
        sonic_worker.listen_to(&stores.download_arrivals);
        sonic_worker.use_published_tempo(Arc::new(DeezerPublishedTempo::new(Arc::clone(deezer))));
        // Radio's suggestion sources, asked together and blended (multi-source radio).
        let listen_brainz = Arc::new(match &overrides.listen_brainz_radio_urls {
            Some((labs, api)) => ListenBrainzRadioClient::with_urls(settings.clone(), labs, api)
                .with_pacing(std::time::Duration::ZERO, ListenBrainzRadioClient::MAX_QUEUE_WAIT),
            None => ListenBrainzRadioClient::new(settings.clone()),
        });
        let (bundled_graph, bundled_graph_source, built_in_graph_fallback, graph_named_by_env) = {
            use crate::services::radio::open_music_graph_store::{
                BUNDLED_GRAPH_FILE_ENV, GraphSource, built_in_graph_beside_binary, bundled_graph_file,
            };
            match overrides.music_graph_bundled.clone() {
                Some(bundled) => (bundled, GraphSource::BuiltIn, None, false),
                None if std::env::var(BUNDLED_GRAPH_FILE_ENV).is_ok_and(|value| !value.trim().is_empty()) => {
                    (
                        bundled_graph_file(),
                        GraphSource::Named,
                        built_in_graph_beside_binary(),
                        true,
                    )
                }
                None => (bundled_graph_file(), GraphSource::BuiltIn, None, false),
            }
        };
        let music_graph_store = Arc::new(OpenMusicGraphStore::with_bundled_as(
            config_dir,
            bundled_graph,
            bundled_graph_source,
            built_in_graph_fallback,
        ));
        if !music_graph_store.is_mounted() && !graph_named_by_env {
            tracing::warn!(
                "No Octo Music Graph beside the binary or in the config folder, so radio goes without it. Download the file named in music-graph.pin once into the config folder, then click Update now on the dashboard's Radio page."
            );
        }
        let music_graph = Arc::new(OpenMusicGraphUpdater::new(
            music_graph_store.clone(),
            settings.clone(),
            build_graph_http_client(),
        ));
        let source_list: Vec<Arc<dyn IRadioSource>> = vec![
            Arc::new(LastFmRadioSource::new(integrations.last_fm.clone())),
            Arc::new(YouTubeMusicRadioSource::new(you_tube_music, settings.clone())),
            Arc::new(ListenBrainzRadioSource::new(listen_brainz, settings.clone())),
            Arc::new(OpenMusicGraphRadioSource::new(
                music_graph_store.clone(),
                settings.clone(),
            )),
            Arc::new(SoundsAlikeRadioSource::new(sonic_store.clone(), settings.clone())),
        ];
        let sources = Arc::new(RadioSourceSet::new(
            source_list,
            settings.clone(),
            Some(outcomes.clone()),
        ));
        let library_radio = Arc::new(LibraryRadio::new(music_graph_store, settings.clone()));
        let song_radio = Arc::new(
            SongRadioService::new(
                sources.clone(),
                settings.clone(),
                Some(sonic_store.clone()),
                Some(outcomes.clone()),
            )
            .with_family(stores.family_store.clone())
            .with_library_radio(library_radio.clone()),
        );
        let state = Arc::new(LastFmRadioStateStore::new(
            config_dir.join("lastfm-radio-state.json"),
            settings.clone(),
            stores.external_id_registry.clone(),
        ));
        library_radio.use_plays(state.clone());
        let refresh_queue = Arc::new(LastFmRadioRefreshQueue::new());
        let sessions = Arc::new(LastFmRadioStreamSessionStore::new());
        let cache = Arc::new(match &overrides.radio_cache_dir {
            Some(dir) => LastFmRadioTrackCache::with_root(dir.clone()),
            None => LastFmRadioTrackCache::new(),
        });
        let recommendations = Arc::new(LastFmRadioRecommendationService::new(
            integrations.last_fm.clone(),
            state.clone(),
            settings.clone(),
            Some(sources.clone()),
        ));
        let streams = LastFmRadioStreamService::new(LastFmRadioStreamServiceParts {
            state: state.clone(),
            settings: settings.clone(),
            library: navidrome.local_library.clone(),
            proxy: navidrome.subsonic_proxy.clone(),
            downloads,
            transcoder: overrides
                .radio_transcoder
                .clone()
                .unwrap_or_else(|| Arc::new(FfmpegLastFmRadioAudioTranscoder)),
            cache: cache.clone(),
            sessions: sessions.clone(),
            registry: stores.external_id_registry.clone(),
            metadata: music_metadata,
            queues: stores.radio_queues.clone(),
            refresh_queue: refresh_queue.clone(),
            tune_in: overrides
                .radio_tune_in
                .clone()
                .unwrap_or_else(|| Arc::new(RandomRadioTuneInSelector)),
            last_fm: Some(integrations.last_fm.clone()),
            listen_brainz: Some(integrations.listen_brainz.clone()),
            last_fm_scrobbles: Some(integrations.last_fm_scrobbles.clone()),
            recommendations: Some(recommendations.clone()),
        });
        streams.use_listening(stores.listening.clone());
        let genre_sources = sources.clone();
        stores
            .listening
            .use_own_genres(move |artist| genre_sources.artist_genres(artist, 1).into_iter().next());
        let warmup = Arc::new(LastFmRadioWarmupService::new(streams.clone(), state.clone()));
        let refresh_worker = Arc::new(
            LastFmRadioRefreshWorker::new(
                refresh_queue.clone(),
                recommendations.clone(),
                state.clone(),
                settings.clone(),
                Some(warmup.clone()),
            )
            .with_last_fm_key(integrations.last_fm.key().clone()),
        );
        // Made for you's New Releases: the listener's artists found in the catalog, and their latest.
        let new_releases = Arc::new(NewReleasesBuilder::new(
            Arc::clone(deezer),
            stores.external_id_registry.clone(),
        ));
        // Country mixes: one walk of the library as the Navidrome admin, shared by every
        // listener, and where its artists are from, learned from MusicBrainz in the background.
        let identity = navidrome.navidrome_identity.clone();
        let country_library = Arc::new(CountryLibrary::new(
            Arc::new(ArtistCountryLookup::new(
                Arc::clone(music_brainz) as Arc<dyn artist_country::CountrySource>,
                Some(config_dir.join(artist_country::STORE_FILE)),
            )),
            navidrome.subsonic_proxy.clone(),
            Arc::new(move || {
                identity.get_scan_auth().map(|(user, token, salt)| {
                    [
                        ("u", user),
                        ("t", token),
                        ("s", salt),
                        ("v", "1.16.1".to_string()),
                        ("c", "octo".to_string()),
                    ]
                    .into_iter()
                    .map(|(key, value)| (key.to_string(), value))
                    .collect()
                })
            }),
        ));
        let generated_playlists = Arc::new(
            GeneratedPlaylistService::new(
                Some(config_dir.join("generated-playlists.json")),
                navidrome.subsonic_proxy.clone(),
                settings.clone(),
            )
            .with_for_you(ForYouServices {
                builder: new_releases,
                responses: stores.subsonic_response_builder.clone(),
            })
            .with_countries(country_library)
            .with_family(stores.family_store.clone())
            .with_last_fm(integrations.last_fm.clone())
            .with_library_radio(library_radio),
        );
        Radio {
            state,
            refresh_queue,
            sessions,
            cache,
            recommendations,
            streams,
            warmup,
            refresh_worker,
            generated_playlists,
            sources,
            music_graph,
            song_radio,
            outcomes,
            sonic_store,
            sonic_worker,
        }
    }

    /// The radio warmup (the instance the state holds), the refresh worker, the Sounds alike
    /// analysis and the outcome store's flusher.
    fn register_workers(&self, workers: &WorkerSupervisor) {
        let warmup = self.warmup.clone();
        workers.register("LastFmRadioWarmupService", move |stopping| {
            warmup.clone().run(stopping)
        });
        let refresh = self.refresh_worker.clone();
        workers.register("LastFmRadioRefreshWorker", move |stopping| {
            refresh.clone().run(stopping)
        });
        let sonic = self.sonic_worker.clone();
        workers.register("SonicAnalysisWorker", move |stopping| sonic.clone().run(stopping));
        // The tempo of the profiles saved before tempos were kept, read once a start, while
        // profiles are read at all.
        let transitions = self.sonic_worker.transitions().clone();
        let resumed = self.sonic_worker.resumed();
        let worker = Arc::downgrade(&self.sonic_worker);
        workers.register("TransitionBpmBackfill", move |stopping| {
            let worker = worker.clone();
            let on: BackfillOn =
                Arc::new(move || worker.upgrade().is_some_and(|worker| worker.reads_profiles()));
            transitions
                .clone()
                .run_bpm_backfill(on, resumed.clone(), BackfillPace::default(), stopping)
        });
        let outcomes = self.outcomes.clone();
        workers.register("RadioOutcomeStore", move |stopping| {
            outcomes.clone().run_flusher(stopping)
        });
        let music_graph = self.music_graph.clone();
        workers.register("OpenMusicGraphUpdater", move |stopping| {
            music_graph.clone().run_scheduler(stopping)
        });
        let song_radio = self.song_radio.clone();
        workers.register("SongRadioSweep", move |stopping| {
            song_radio.clone().run_sweeper(SWEEP_EVERY, stopping)
        });
    }
}

/// Library actions: the quarantine, the executor and its two workers, over the journal
/// the stores hold.
struct LibraryActions {
    notice_queue: Arc<NoticeQueue>,
    quarantine: Arc<LibraryActionQuarantine>,
    executor: Arc<LibraryActionExecutor>,
    rating_worker: Arc<LibraryActionRatingWorker>,
    playlist_worker: Arc<LibraryActionPlaylistWorker>,
}

impl LibraryActions {
    fn build(
        settings: &Arc<SettingsStore>,
        stores: &Stores,
        navidrome: &NavidromeServices,
        quarantine: Arc<LibraryActionQuarantine>,
        acquisition: &Acquisition,
        soulseek_link: Arc<dyn ISoulseekLink>,
        spectrum: Arc<SpectrumAnalyzer>,
        candidate_deps: Arc<CandidateCheckDeps>,
        answers: SongAnswers,
    ) -> Self {
        let notice_queue = stores.notice_queue.clone();
        let executor = Arc::new(LibraryActionExecutor::new(LibraryActionExecutorParts {
            resolver: navidrome.navidrome_song_path_resolver.clone(),
            quarantine: quarantine.clone(),
            journal: stores.library_action_journal.clone(),
            library: navidrome.local_library.clone(),
            ids: stores.external_id_registry.clone(),
            rejected_peers: stores.rejected_peers.clone(),
            acquisitions: acquisition.track_acquisition_queue.clone(),
            settings: settings.clone(),
            notices: Some(notice_queue.clone()),
            // The same spectrum analyzer the downloads use.
            spectrum: Some(spectrum),
            stars: Some(acquisition.star_on_arrival.clone()),
            soulseek_link: Some(soulseek_link),
            sources: Some(acquisition.upgrade_sources.clone()),
            answers: Some(answers),
        }));
        // Better quality of a file a heart kept is judged by that heart's own gate, and a Wrong song
        // or Wrong version by what its original's own sound says. A copy picked for a Wrong
        // version is compared with the song's own file, window by window.
        executor.use_kept_rechecks(acquisition.kept_rechecks.clone());
        executor.use_master(Arc::new(HeardMasterCheck::new(stores.heard_samples.clone())));
        executor.use_edit_written(stores.edit_written.clone());
        executor.use_family_pool(Arc::clone(&navidrome.family_pool_service));
        executor.use_bad_copy_registry(Arc::clone(&stores.bad_copies));
        executor.use_fix_specs(Arc::clone(&stores.fix_specs));
        executor.use_candidate_deps(candidate_deps);
        let rating_worker = Arc::new(LibraryActionRatingWorker::new(
            executor.clone(),
            navidrome.subsonic_proxy.clone(),
            settings.clone(),
        ));
        let playlist_worker = Arc::new(LibraryActionPlaylistWorker::new(
            executor.clone(),
            stores.library_action_journal.clone(),
            quarantine.clone(),
            navidrome.navidrome_identity.clone(),
            navidrome.navidrome_playlist_api.clone(),
            settings.clone(),
        ));
        LibraryActions {
            notice_queue,
            quarantine,
            executor,
            rating_worker,
            playlist_worker,
        }
    }

    /// The playlist worker and the rating worker, the latter the same instance the state holds.
    fn register_workers(&self, workers: &WorkerSupervisor) {
        let playlists = self.playlist_worker.clone();
        workers.register("LibraryActionPlaylistWorker", move |stopping| {
            playlists.clone().run(stopping)
        });
        let ratings = self.rating_worker.clone();
        workers.register("LibraryActionRatingWorker", move |stopping| {
            ratings.clone().run(stopping)
        });
    }
}

/// The charts: Apple Music's pages, the chart service over them, the chart playlists, and the
/// worker that fetches the charts at start and at each new period.
struct Charts {
    top_songs: TopSongsService,
    playlists: Arc<ChartPlaylistService>,
    library_matches: Arc<LibraryMatchCache>,
    warm: Arc<ChartsWarmWorker>,
    animated_art: Arc<AnimatedArt>,
}

impl Charts {
    #[allow(clippy::too_many_arguments)]
    fn build(
        settings: &Arc<SettingsStore>,
        stores: &Stores,
        clients: &MetadataClients,
        integrations: &Integrations,
        navidrome: &NavidromeServices,
        music_metadata: Arc<dyn IMusicMetadataService>,
        apple_base_url: Option<&str>,
        config_dir: &ConfigFolder,
    ) -> Charts {
        let apple = Arc::new(match apple_base_url {
            Some(base) => {
                AppleMusicPages::with_base_url(base, crate::services::charts::apple_music_pages::INTERVAL)
            }
            None => AppleMusicPages::new(),
        });
        let animated_art = Arc::new(AnimatedArt::new(
            settings.clone(),
            Arc::clone(&clients.itunes_cover_art),
            Arc::clone(&apple),
            Some(config_dir.join("animated-art.json")),
        ));
        let top_songs = TopSongsService::new(
            (*clients.deezer_metadata).clone(),
            Some(integrations.last_fm.clone()),
            music_metadata,
            stores.external_id_registry.clone(),
            apple,
            Arc::clone(&clients.artwork_hints),
            settings.clone(),
        )
        .with_listeners(Arc::new(ChartCountryStore::new(Some(
            config_dir.join("chart-countries.json"),
        ))))
        .with_genre_names(Arc::new(GenreNames::new(Some(
            config_dir.join("genre-names.json"),
        ))));
        let library_matches =
            Arc::new(LibraryMatchCache::new().with_filed_names(Arc::clone(&navidrome.local_library)));
        let playlists = ChartPlaylistService::new(
            top_songs.clone(),
            Arc::clone(&stores.subsonic_response_builder),
            stores.external_id_registry.clone(),
            navidrome.subsonic_proxy.clone(),
            settings.clone(),
            Clock::system(),
        )
        .with_family(stores.family_store.clone())
        .with_library_matches(Arc::clone(&library_matches));
        let warm = Arc::new(
            ChartsWarmWorker::new(top_songs.clone(), playlists.clone(), Clock::system())
                .with_people((*navidrome.navidrome_admin).clone())
                .with_settings(settings.clone()),
        );
        Charts {
            top_songs,
            playlists: Arc::new(playlists),
            library_matches,
            warm,
            animated_art,
        }
    }

    fn register_workers(&self, workers: &WorkerSupervisor) {
        let warm = self.warm.clone();
        workers.register("ChartsWarmWorker", move |stopping| warm.clone().run(stopping));
        let animated = self.animated_art.clone();
        workers.register("AnimatedArt", move |stopping| {
            let animated = animated.clone();
            async move { animated.run_flush_loop(stopping).await }
        });
    }
}

/// What a handler test swaps for fakes. Anything left `None` is the production service.
#[derive(Default)]
pub struct TestServices {
    /// The `library.db` the Manage service reads, in place of the own library's (Octo mode).
    pub manage_library: Option<LibraryStore>,
    /// The clock the Manage service reads (a test clock).
    pub manage_clock: Option<Arc<dyn ManageClock>>,
    /// `IMusicMetadataService` (a test's mock).
    pub metadata: Option<Arc<dyn IMusicMetadataService>>,
    /// Where `LastFmService` sends its calls (the fake `ws.audioscrobbler.com`).
    pub last_fm_base_url: Option<String>,
    /// `ILastFmRadioAudioTranscoder`.
    pub radio_transcoder: Option<Arc<dyn ILastFmRadioAudioTranscoder>>,
    /// `IRadioTuneInSelector`.
    pub radio_tune_in: Option<Arc<dyn IRadioTuneInSelector>>,
    /// `LastFmRadioTrackCache`'s folder.
    pub radio_cache_dir: Option<PathBuf>,
    /// The config folder the state files go in (a fresh temp folder when `None`).
    pub config_dir: Option<PathBuf>,
    /// Where `DeezerMetadataService` sends its calls (the fake `api.deezer.com`).
    pub deezer_base_url: Option<String>,
    /// `ExternalIdRegistry`, when a test's own metadata service shares it.
    pub external_id_registry: Option<Arc<ExternalIdRegistry>>,
    /// Raw configuration keys, such as `YouTube:ShimUrl`.
    pub raw_settings: Vec<(String, String)>,
    /// The environment the settings read as set outside settings.json, as `KEY=value` pairs.
    pub environment: Vec<(String, String)>,
    /// `IDownloadService` (the real one is `SoulseekDownloadService`).
    pub download_service: Option<Arc<dyn IDownloadService>>,
    /// `LibrarySnapshot`, with the test's own song pages.
    pub library_snapshot: Option<Arc<LibrarySnapshot>>,
    /// `AlbumRuleReader`, fixed to one rule (the default one when a test names none) so no
    /// test asks Navidrome how it groups albums.
    pub album_rule: Option<Arc<AlbumRuleReader>>,
    /// `EditWritten`, in memory only (and with no saver) when a test names none.
    pub edit_written: Option<Arc<EditWritten>>,
    /// `IAlbumCoverFinder` as the library edits ask it (a fixed finder).
    pub album_cover_finder: Option<Arc<dyn IAlbumCoverFinder>>,
    /// octo-sonic (a fake sidecar).
    pub sonic_client: Option<Arc<dyn ISonicClient>>,
    /// Where `ListenBrainzRadioClient` sends its labs and API calls, unpaced.
    pub listen_brainz_radio_urls: Option<(String, String)>,
    /// The music graph the install carries, in place of `data/music-graph/` beside the binary
    /// and `OCTO_MUSIC_GRAPH_FILE`. Handler tests set `Some(None)` when they name none, so the
    /// shell's environment never reaches them; only production leaves it `None`.
    pub music_graph_bundled: Option<Option<PathBuf>>,
    /// Where `ListenBrainzService` sends token checks and listen submissions (a test's mock server).
    pub listen_brainz_api_base: Option<String>,
    /// `Admin:SignIn`. None runs the test with the sign-in off, for the tests of what an
    /// endpoint does rather than who may call it; the sign-in tests set it.
    pub sign_in: Option<String>,
    /// Where Apple Music's pages are read from (a test's mock server). None in a handler test
    /// is an address that refuses at once, so no test reaches music.apple.com.
    pub apple_music_base_url: Option<String>,
    /// The heart gate on hearts and plays. Off by default, so a test of what an endpoint does
    /// never asks the real AcoustID, MusicBrainz or Deezer hosts; a test of the gate turns it on.
    pub heart_gate: bool,
    /// Where MusicBrainz is asked (a test's mock server, `<base>/ws/2/`), at a test's pace.
    pub music_brainz_base_url: Option<String>,
    /// Where AcoustID is asked (a test's mock server).
    pub acoust_id_base_url: Option<String>,
    /// Where the catalog stand-in asks Apple (a test's mock server), with `deezer_base_url` as
    /// Deezer's API and its `/infos`. None wires no stand-in: a mock Deezer answers as Deezer and
    /// no test asks Apple.
    pub apple_catalog_base_url: Option<String>,
    /// The clock the crash report store reads (the system's when `None`), so a test moves time.
    pub crash_clock: Option<Clock>,
    /// Where library artist info is looked up (a test's mock server); None attaches no lookups.
    pub artist_info_hosts: Option<crate::services::library_server::artist_info::ArtistInfoHosts>,
    /// The clock the browse session store reads (the system's when `None`), so a test moves time.
    pub browse_sessions_clock: Option<Clock>,
    /// The server's log file (a file beside the test's config folder when `None`).
    pub log_file: Option<crate::logging::LogFile>,
    /// The own library's seams (production's when `None`); a test that turns the library on
    /// gives its music folder, extractor and clocks here and starts the worker itself.
    pub own_library: Option<Arc<dyn Fn() -> Seams + Send + Sync>>,
    /// Custom placement-gate checker (production's default checker when `None`).
    pub gate_checker: Option<Arc<dyn TargetChecker>>,
    /// When `true`, skips calling `library_action_executor.start_runtime()` during test setup so
    /// a test can assert behavior before startup adoption publishes `reconciled`.
    pub hold_action_reconcile: bool,
    pub candidate_deps: Option<Arc<CandidateCheckDeps>>,
}

/// MusicBrainz at a test's mock server, paced for a test that runs in seconds.
fn test_music_brainz(base: &str) -> MusicBrainzClient {
    let client =
        MusicBrainzClient::with_base_url(url::Url::parse(base).expect("a test's MusicBrainz address"));
    #[cfg(test)]
    let client = client.with_pace(
        Duration::from_millis(5),
        Duration::from_secs(5),
        Duration::from_millis(5),
    );
    client
}

/// The queues and sweeps: the upgrade queue's worker, the weekly quality upgrade, the
/// notice playlists, the duplicate scan and the library Review sweep, over the stores the
/// [`Stores`] hold.
struct LibraryJobs {
    upgrade_worker: Arc<UpgradeWorker>,
    quality_upgrade_worker: Arc<QualityUpgradeWorker>,
    notice_playlist_worker: Arc<NoticePlaylistWorker>,
    duplicate_scan_worker: Arc<DuplicateScanWorker>,
    fingerprint_sweep_verifier: Arc<FingerprintSweepVerifier>,
    library_review_sweep_worker: Arc<LibraryReviewSweepWorker>,
    library_youtube_check: Arc<LibraryYoutubeCheck>,
}

impl LibraryJobs {
    fn build(
        settings: &Arc<SettingsStore>,
        stores: &Stores,
        navidrome: &NavidromeServices,
        clients: &MetadataClients,
        acquisition: &Acquisition,
        executor: &Arc<LibraryActionExecutor>,
        soulseek_link: Arc<dyn ISoulseekLink>,
    ) -> LibraryJobs {
        let upgrade_worker = Arc::new(UpgradeWorker::new(
            stores.upgrade_queue.clone(),
            UpgradeWorkerParts {
                executor: executor.clone(),
                resolver: navidrome.navidrome_song_path_resolver.clone(),
                concurrency: Some(stores.download_concurrency.clone()),
                soulseek: Some(soulseek_link.clone()),
                tracker: Some(acquisition.acquisition_tracker.clone()),
                attempts: Some(stores.quality_upgrade_store.clone()),
                settings: Some(settings.clone()),
                sources: Some(acquisition.upgrade_sources.clone()),
                picks: Some(stores.download_picks.clone()),
                acoust_id: Some(clients.acoust_id.clone()),
            },
        ));
        let quality_upgrade_worker = Arc::new(
            QualityUpgradeWorker::new(
                stores.quality_upgrade_store.clone(),
                executor.clone(),
                acquisition.acquisition_activity.clone(),
                navidrome.navidrome_playlist_api.clone(),
                navidrome.navidrome_identity.clone(),
                settings.clone(),
                Some(soulseek_link),
                Some(stores.upgrade_queue.clone()),
                Some(acquisition.upgrade_sources.clone()),
            )
            .with_library_scope(navidrome.library_scope.clone()),
        );
        let notice_playlist_worker = Arc::new(NoticePlaylistWorker::new(
            stores.notice_queue.clone(),
            navidrome.navidrome_playlist_api.clone(),
            navidrome.navidrome_song_path_resolver.clone(),
            navidrome.navidrome_identity.clone(),
            clients.acoust_id.clone(),
            clients.music_brainz.clone(),
            settings.clone(),
        ));
        let duplicate_scan_worker = Arc::new(
            DuplicateScanWorker::new(
                stores.notice_queue.clone(),
                navidrome.navidrome_identity.clone(),
                navidrome.http.clone(),
                settings.clone(),
                Some(navidrome.navidrome_song_path_resolver.clone()),
                Some(Arc::new(SpectrumAnalyzer::new())),
            )
            .with_library_scope(navidrome.library_scope.clone()),
        );
        let fingerprint_sweep_verifier = Arc::new(FingerprintSweepVerifier::new());
        let resolver = navidrome.navidrome_song_path_resolver.clone();
        let library_review_sweep_worker = Arc::new(
            LibraryReviewSweepWorker::new(
                LibraryReviewSweepParts {
                    store: stores.review_sweep_store.clone(),
                    notices: stores.notice_queue.clone(),
                    verifier: fingerprint_sweep_verifier.clone(),
                    activity: acquisition.acquisition_activity.clone(),
                    library: navidrome.local_library.clone(),
                    settings: settings.clone(),
                    // The resolver's root, the same one review actions resolve inside.
                    music_root: Box::new(move || resolver.music_root()),
                },
                Clock::system(),
            )
            .with_library_scope(navidrome.library_scope.clone())
            // Without an AcoustID account the sweep checks each song's sound against the catalog's
            // clip, the same clip the downloads' checks use.
            .with_keyless(KeylessSweep::new(
                Arc::new(CatalogSweepClip::new(
                    acquisition.catalog_clip.clone(),
                    stores.heard_samples.clone(),
                )),
                {
                    let acoust_id = clients.acoust_id.clone();
                    Arc::new(move || acoust_id.is_on())
                },
            ))
            // The admin's marks are read with Octo's admin sign-in and each Family member's with
            // their own. Anyone else on the server, or a member whose marks cannot be read, keeps
            // the song a question.
            .with_replacer(Arc::new(ExecutorSweepReplacer::new(
                navidrome.navidrome_song_path_resolver.clone(),
                executor.clone(),
                navidrome.navidrome_playlist_api.clone(),
                Some(Arc::clone(&navidrome.member_marks)),
                Arc::clone(&navidrome.other_listeners),
            ))),
        );
        recheck_when_acoust_id_turns_on(&clients.acoust_id, &library_review_sweep_worker);
        // Walks the library once, when a person starts it, and keeps to the shared library. A song
        // AcoustID confirms, by the tag check's answer or the review sweep's lookup, is passed over.
        let resolver = navidrome.navidrome_song_path_resolver.clone();
        let library_youtube_check = Arc::new(
            LibraryYoutubeCheck::new(
                stores.youtube_check_store.clone(),
                stores.notice_queue.clone(),
                Arc::new(AppYoutubeChecker {
                    fingerprinter: Arc::new(AudioFingerprinter::new()),
                    youtube: stores.you_tube_resolver.clone(),
                    settings: settings.clone(),
                    takes: Some(stores.external_id_registry.clone()),
                }),
                acquisition.acquisition_activity.clone(),
                settings.clone(),
                Box::new(move || resolver.music_root()),
                Clock::system(),
            )
            .with_keeper(acquisition.library_ownership_keeper())
            .with_library_scope(navidrome.library_scope.clone())
            .with_acoustid(
                stores.identity_sweep_store.clone(),
                fingerprint_sweep_verifier.clone(),
            ),
        );
        LibraryJobs {
            upgrade_worker,
            quality_upgrade_worker,
            notice_playlist_worker,
            duplicate_scan_worker,
            fingerprint_sweep_verifier,
            library_review_sweep_worker,
            library_youtube_check,
        }
    }

    /// The notice playlists, and the duplicate scan, the upgrade worker, the weekly upgrade and
    /// the review sweep, each the same instance the state holds.
    fn register_workers(&self, workers: &WorkerSupervisor) {
        let notices = self.notice_playlist_worker.clone();
        workers.register("NoticePlaylistWorker", move |stopping| {
            notices.clone().run(stopping)
        });
        let duplicates = self.duplicate_scan_worker.clone();
        workers.register("DuplicateScanWorker", move |stopping| {
            duplicates.clone().run(stopping)
        });
        let upgrades = self.upgrade_worker.clone();
        workers.register("UpgradeWorker", move |stopping| upgrades.clone().run(stopping));
        let weekly = self.quality_upgrade_worker.clone();
        workers.register("QualityUpgradeWorker", move |stopping| {
            weekly.clone().run(stopping)
        });
        let sweep = self.library_review_sweep_worker.clone();
        workers.register("LibraryReviewSweepWorker", move |stopping| {
            sweep.clone().run(stopping)
        });
        let youtube_check = self.library_youtube_check.clone();
        workers.register("LibraryYoutubeCheck", move |stopping| {
            youtube_check.clone().run(stopping)
        });
    }
}

/// Members' requests, over the acquisition services and the imports (which ask for a list's
/// missing songs through them).
struct FamilyRequests {
    service: Arc<RequestService>,
    events: Arc<FamilyEvents>,
}

impl FamilyRequests {
    fn build(
        settings: &Arc<SettingsStore>,
        stores: &Stores,
        navidrome: &NavidromeServices,
        acquisition: &Acquisition,
        metadata: Arc<dyn IMusicMetadataService>,
        imports: &Arc<crate::services::imports::ImportService>,
    ) -> FamilyRequests {
        let events = Arc::new(FamilyEvents::new());
        let fetcher = Arc::new(LiveRequestFetcher::new(
            acquisition.track_acquisition_queue.clone(),
            acquisition.heart_acquisition_coordinator.clone(),
            acquisition.acquisition_tracker.clone(),
            acquisition.upgrade_queue.clone(),
        ));
        fetcher.use_imports(imports);
        let service = RequestService::new(RequestParts {
            settings: Arc::clone(settings),
            family: Arc::clone(&stores.family_store),
            requests: Arc::clone(&stores.family_requests),
            personal: navidrome.personal_library.clone(),
            catalog: Arc::new(LiveRequestCatalog {
                metadata,
                ownership: acquisition.library_ownership.clone(),
                library: navidrome.local_library.clone(),
                registry: stores.external_id_registry.clone(),
            }),
            fetcher,
            stars: Arc::clone(&navidrome.member_stars),
            events: Arc::clone(&events),
            playlists: Arc::clone(&stores.family_playlists),
        });
        imports.use_family(crate::services::imports::ImportFamily {
            gate: navidrome.family_write_gate.clone(),
            requests: Arc::downgrade(&service),
            languages: Arc::clone(&stores.family_store),
        });
        FamilyRequests { service, events }
    }
}

/// What the family gate works with, built from the family stores.
struct FamilyEdge {
    credentials: Arc<MemberCredentials>,
    devices: Arc<DeviceRegistry>,
    bridge: Arc<MemberBridge>,
    answer_rules: Arc<AnswerRules>,
    audio: Arc<AudioGate>,
}

impl FamilyEdge {
    fn build(
        settings: &Arc<SettingsStore>,
        store: &Arc<FamilyStore>,
        vault: &Arc<FamilyVault>,
        index: &Arc<LibraryIndex>,
    ) -> Self {
        FamilyEdge {
            credentials: Arc::new(MemberCredentials::new(
                Arc::clone(store),
                Arc::clone(vault),
                Arc::clone(settings),
            )),
            devices: Arc::new(DeviceRegistry::new(Arc::clone(store))),
            bridge: Arc::new(MemberBridge::default()),
            answer_rules: Arc::new(AnswerRules::standard()),
            audio: Arc::new(AudioGate::new(
                Arc::clone(settings),
                Arc::clone(store),
                Arc::clone(index),
            )),
        }
    }
}

impl AppInner {
    /// Hands the member sign-ins to everything that keeps a sign-in for later, so each asks
    /// for a fresh one when it uses it. Favorites on arrival also go on a member's own copy of
    /// a download that landed where they cannot see it.
    fn use_member_credentials(&self) {
        let credentials = &self.family_credentials;
        self.star_on_arrival
            .use_member_credentials(Arc::clone(credentials));
        self.star_on_arrival
            .use_member_copies(self.family_pool_service.clone() as Arc<dyn MemberCopies>);
        // A download lands the want of a person only in a library they see.
        self.acquisition_tracker.use_visibility(member_visibility(
            self.family_pool_service.clone() as Arc<dyn MemberCopies>
        ));
        self.last_fm_radio_stream_sessions
            .use_member_credentials(Arc::clone(credentials));
        self.library_action_rating_worker
            .use_member_credentials(Arc::clone(credentials));
        self.credential_check
            .use_member_credentials(Arc::clone(credentials));
        self.listen_brainz.use_member_credentials(Arc::clone(credentials));
        self.last_fm_radio_streams
            .use_audio_gate(Arc::clone(&self.family_audio));
        self.admin_role_check.use_accounts(Arc::clone(&self.accounts));
        self.credential_check
            .use_accounts(Arc::clone(&self.accounts), Arc::clone(&self.settings));
        self.request_identity
            .use_accounts(Arc::clone(&self.accounts), Arc::clone(&self.settings));
        self.navidrome_identity.use_accounts(Arc::clone(&self.accounts));
        self.imports.likes().use_keeper(self.like_keeper());
    }

    /// Where the likes an import brings are given.
    fn like_keeper(&self) -> Arc<dyn LikeKeeper> {
        if self.settings.startup_mode().is_octo() {
            Arc::new(OwnLikeKeeper {
                user_data: Arc::clone(&self.user_data),
                own_library: Arc::clone(&self.own_library),
                accounts: Arc::clone(&self.accounts),
                playlists: Arc::clone(&self.generated_playlists),
                local_library: Some(Arc::clone(&self.local_library)),
            })
        } else {
            Arc::new(
                NavidromeLikeKeeper::new(
                    self.subsonic_proxy.clone(),
                    self.navidrome_identity.clone(),
                    Arc::clone(&self.family_credentials),
                    Arc::clone(&self.album_ownership),
                    Arc::clone(&self.generated_playlists),
                )
                .with_filed_names(Arc::clone(&self.local_library)),
            )
        }
    }

    /// Begins a graceful shutdown.
    pub fn stop_application(&self) {
        self.lifetime.cancel();
    }

    /// Starts Family's background work once Family is on: makes `family.key` when there is
    /// none and nothing sealed is waiting for an old one, and writes devices' last-seen details
    /// every 30 seconds (and once more on the way out), and keeps members' Navidrome players at
    /// their family limit ([`PlayerCaps`]). Does nothing while Family is off, so an
    /// install that never turns it on runs no extra worker; turning it on later calls this
    /// again, and only the first call after that does anything.
    /// Answers whether it started the work now.
    pub fn start_family(&self) -> bool {
        if !self.settings.current().family.enabled || self.family_started.swap(true, Ordering::AcqRel) {
            return false;
        }
        if !self.family_vault.has_key()
            && !self.family_store.has_sealed_secrets()
            && let Err(e) = self.family_vault.create_key_if_missing()
        {
            tracing::warn!("FAMILY family.key could not be made: {e}");
        }
        self.start_library_index();
        let caps = Arc::new(
            PlayerCaps::new(
                self.settings.clone(),
                self.family_store.clone(),
                self.navidrome_admin.clone(),
                self.family_devices.clone(),
            )
            .with_accounts(self.accounts.clone()),
        );
        self.workers
            .register("FamilyPlayerCaps", move |token| caps.clone().run(token));
        let store = self.family_store.clone();
        self.workers.register("FamilyStore", move |token| {
            let store = store.clone();
            crate::services::state_file::flush_every(
                Duration::from_secs(30),
                token,
                Arc::new(move || store.flush_if_dirty()),
            )
        });
        // Sign-in hand-overs, and boxes nobody fetched, leave memory once their time is up.
        let family = self.family.clone();
        self.workers.register("FamilyHandover", move |token| {
            let family = family.clone();
            crate::services::state_file::flush_every(
                crate::services::family::handover::SWEEP_EVERY,
                token,
                Arc::new(move || family.handover.sweep()),
            )
        });
        true
    }

    /// Starts reading the library index (once): while Family is on, and while members' own
    /// libraries are still there after it was turned off, since library-wide work keeps to the
    /// shared library as long as they are and tells songs apart by the index.
    pub fn start_library_index(&self) {
        if self.library_index_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let index = self.library_index.clone();
        let library = self.local_library.clone();
        self.workers.register("LibraryIndex", move |token| {
            index.clone().run(token, library.clone())
        });
    }
}

/// Waits until Family is on (its setting changed by any means: the Family page, the dashboard,
/// or `settings.json` edited by hand), then starts its work. Ends then, when the state is gone,
/// or on shutdown.
async fn watch_for_family(state: WeakAppState, token: CancellationToken) -> anyhow::Result<()> {
    #[allow(
        clippy::disallowed_types,
        clippy::disallowed_methods,
        reason = "a settings or lookup broadcast"
    )]
    let Some(mut changes) = state.upgrade().map(|state| state.settings.subscribe()) else {
        return Ok(());
    };
    loop {
        match state.upgrade() {
            None => return Ok(()),
            Some(state) if state.settings.current().family.enabled => {
                state.start_family();
                return Ok(());
            }
            Some(_) => {}
        }
        #[allow(clippy::disallowed_methods, reason = "a settings or lookup broadcast")]
        let changed_fut = changes.changed();
        tokio::select! {
            () = token.cancelled() => return Ok(()),
            changed = changed_fut => {
                if changed.is_err() {
                    return Ok(());
                }
            }
        }
    }
}

impl AppState {
    /// The state over `services`.
    pub(crate) fn over(services: AppInner) -> AppState {
        AppState {
            inner: Arc::new(services),
        }
    }

    /// A weak hold on this state.
    pub fn downgrade(&self) -> WeakAppState {
        WeakAppState {
            inner: Arc::downgrade(&self.inner),
        }
    }

    /// The services, to swap some, while nothing else holds this state.
    #[cfg(test)]
    pub(crate) fn services_mut(&mut self) -> Option<&mut AppInner> {
        Arc::get_mut(&mut self.inner).map(Services::get_mut)
    }

    /// The services themselves, when nothing else holds this state.
    #[cfg(test)]
    pub(crate) fn into_services(self) -> Option<AppInner> {
        self.inner.take()
    }

    /// Returns the server's placement gate, borrow-checked locks, and root spawner as one bundle.
    pub fn gate_parts(&self) -> GateParts {
        GateParts::new(
            Arc::clone(&self.placement_gate),
            self.gate_locks.clone(),
            self.root_spawner.clone(),
        )
    }

    /// How this Octo is deployed, as `host::run` read it at startup, or an `other` install on
    /// port 8080 for a state nothing set facts on.
    pub fn deploy_facts(&self) -> crate::services::admin::deploy_facts::DeployFacts {
        self.deploy
            .get()
            .cloned()
            .unwrap_or_else(crate::services::admin::deploy_facts::DeployFacts::unset)
    }

    /// The server's own log file (the one `host::run` opened, or a test's).
    pub fn log_file(&self) -> crate::logging::LogFile {
        self.log_file.read().clone()
    }

    /// Hands the state the log file `logging::init` opened.
    pub fn set_log_file(&self, log: crate::logging::LogFile) {
        *self.log_file.write() = log;
    }

    /// Frees a server group's panic slots when the store drops the group, and (in `build` only)
    /// registers the worker that reads the last notes while the server stops. The worker holds
    /// the state weakly, so the supervisor inside the state never keeps the state alive.
    fn wire_crash_reports(&self, with_worker: bool) {
        use crate::services::crash_reports::server_panic::{IngestMode, register_stop_worker};
        let panics = Arc::clone(&self.server_panics);
        self.crash_reports
            .set_removed_hook(Arc::new(move |removed| panics.release_removed(removed)));
        if with_worker {
            let weak = self.downgrade();
            register_stop_worker(&self.workers, move || {
                let weak = weak.clone();
                async move {
                    if let Some(state) = weak.upgrade() {
                        let _ = crate::controllers::crash_reports::panics::ingest_pending(
                            &state,
                            IngestMode::Stop,
                        )
                        .await;
                    }
                }
            });
        }
    }

    /// Wait for lossless on play as the response builder froze it at startup: the one value rows,
    /// the stream path, native answers, the versions sheet and the heart coordinator read.
    pub fn serve_lossless(&self) -> bool {
        self.subsonic_response_builder.serves_lossless()
    }

    /// What the next play of each outside song serves from a file Octo holds, built once.
    pub fn held_files(&self) -> Arc<crate::services::prefetch::held_files::HeldFiles> {
        use crate::services::prefetch::held_files::{AppSources, HeldFiles, HeldFilesParts};
        self.held_files
            .get_or_init(|| {
                Arc::new(HeldFiles::new(HeldFilesParts {
                    sources: Arc::new(AppSources {
                        prefetch: self.prefetch.clone(),
                        local: self.local_library.clone(),
                        index: self.library_index.clone(),
                        scope: self.library_scope.clone(),
                        registry: self.external_id_registry.clone(),
                        write_gate: self.family_write_gate.clone(),
                    }),
                    settings: self.settings.clone(),
                    lossless: self.serve_lossless(),
                }))
            })
            .clone()
    }

    /// What the next play of the outside song under `id` serves this request's caller.
    pub fn row_facts(&self, id: &str) -> octo_core::soulseek::row_facts::RowFacts {
        octo_subsonic::subsonic_response_builder::IdRegistry::row_facts(self.stream_size_warmer.as_ref(), id)
    }

    /// [`Self::row_facts`]'s length, else the catalog's, for a list's total; nothing is asked for.
    pub fn served_seconds(&self, id: &str) -> Option<i32> {
        self.subsonic_response_builder.served_seconds(id)
    }

    /// The `changed` to serve for the list `list` of `user`: the newest of `own`, a served value
    /// of one of its `songs` changing and the serve rules changing, never lower than served
    /// before.
    pub fn list_changed_at(
        &self,
        user: &str,
        list: &str,
        own: chrono::DateTime<chrono::Utc>,
        songs: &[String],
    ) -> chrono::DateTime<chrono::Utc> {
        self.list_changed
            .served(&self.list_rule(), user, list, own, songs)
    }

    /// The serve rules' fingerprint the lists' `changed` follows.
    fn list_rule(&self) -> String {
        let settings = self.settings.current();
        // `rows=` names the rows' own version: a release that changes what rows say changes it,
        // so every list's `changed` moves once.
        format!(
            "rows=153;prefetch={};acoustid={};lossless={};wait={}",
            settings.prefetch.enabled,
            self.acoust_id.is_on(),
            self.serve_lossless(),
            settings.subsonic.lossless_wait_timeout_seconds
        )
    }

    /// Takes the serve rules in force now as in force since `at`, as the saved file of a server
    /// that served them before says: a list then serves its own `changed` and its songs' stamps.
    #[cfg(test)]
    pub(crate) fn list_rules_in_force_since(&self, at: chrono::DateTime<chrono::Utc>) {
        self.list_changed.rule_since(&self.list_rule(), at);
    }

    /// Starts Family's background work once Family is on ([`AppInner::start_family`]), and the
    /// family work that needs the whole state: the link probe, the new-device notices and
    /// keeping members' libraries in step with Navidrome's.
    pub fn start_family(&self) {
        if !AppInner::start_family(self) {
            return;
        }
        let weak = self.downgrade();
        self.workers.register("FamilyWork", move |token| {
            crate::services::family::family_service::run_family_work(weak.clone(), token)
        });
    }

    /// While Family is off: reads the library index when members' own libraries are still
    /// there from a time it was on, and watches the settings, so Family turned on in
    /// `settings.json` by hand starts its work ([`Self::start_family`]) the moment Octo reads
    /// the file again. The watch ends once Family is on.
    pub fn watch_family_switch(&self) {
        if self.settings.current().family.enabled {
            return;
        }
        if self.family_store.has_personal_libraries() {
            self.start_library_index();
        }
        let weak = self.downgrade();
        self.workers
            .register("FamilySwitch", move |token| watch_for_family(weak.clone(), token));
    }

    /// Gives the services the parts of the answers they read once the state exists: the metadata
    /// service the warmer its length lookups hand songs to, the songs fetched ahead the opened
    /// lists, the store of copies fetched ahead the stamp of the songs whose copy came or went,
    /// the mixes the hook that stamps a list when its draw is kept, and the local mappings the
    /// held files' tag lengths to forget when a mapping changes.
    pub fn wire_answers(&self) {
        self.music_metadata.use_warmer(self.stream_size_warmer.clone());
        self.prefetch.use_next_up_lists(self.next_up_lists.clone());
        let registry = self.external_id_registry.clone();
        self.prefetch
            .store()
            .on_changed(Arc::new(move |ids: &[String]| registry.stamp_ids(ids)));
        let lists = self.list_changed.clone();
        self.generated_playlists
            .on_late_draw(Arc::new(move |user: &str, list: &str| {
                lists.raise(user, list, chrono::Utc::now())
            }));
        let lists = self.list_changed.clone();
        self.generated_playlists
            .on_draws_saved(Arc::new(move || lists.flush()));
        self.wire_mapping_paths();
        if let Some(manage) = self.manage.as_ref() {
            let attention = Arc::clone(&self.attention);
            manage.on_change(Arc::new(move || attention.bump()));
        }
    }

    /// Has the held files forget the lengths of files whose mapping changed. They read the local
    /// library, so its hook holds them weakly: neither keeps the other alive.
    fn wire_mapping_paths(&self) {
        let held = Arc::downgrade(&self.held_files());
        self.local_library
            .on_mapping_paths(Arc::new(move |paths: &[String]| {
                if let Some(held) = held.upgrade() {
                    held.forget_lengths(paths);
                }
            }));
    }

    /// Wires the held files as [`Self::wire_answers`] and [`Self::wire_bpm`] wire them, for a test
    /// state whose stores were swapped after it was built and whose held files were let go, so
    /// they are built again over the stores it holds now.
    #[cfg(test)]
    pub(crate) fn rewire_held_files(&self) {
        self.wire_mapping_paths();
        self.held_files().set_bpm(self.sonic_worker.transitions().clone());
    }

    /// Rows' measured tempo, once the state is built: outside rows read it through the held
    /// files, and every list's `changed` reads when a song's tempo last changed (an outside id by
    /// its two keys, a library id by itself).
    fn wire_bpm(&self) {
        let transitions = self.sonic_worker.transitions().clone();
        self.held_files().set_bpm(transitions.clone());
        let local = self.local_library.clone();
        self.list_changed
            .set_bpm_at(Arc::new(move |id: &str| match local.parse_song_id(id) {
                (true, Some(provider), Some(external)) => outside_keys(&provider, &external)
                    .iter()
                    .filter_map(|key| transitions.bpm_at(key))
                    .max(),
                _ => transitions.bpm_at(id),
            }));
    }

    /// Connects the family service to the services that do its work, once the state is built:
    /// its hooks ([`crate::services::family::FamilyHooks::standard`]), and family playlist
    /// additions that wait for approval to the request service.
    fn wire_family(&self) {
        self.family.wire(self, |_| {});
        self.family_playlist_requests.set(Arc::new(
            crate::services::family::hooks::RequestPlaylistAdditions {
                service: Arc::downgrade(&self.family_request_service),
            },
        ));
    }

    /// The production state over a loaded settings store. Workers are registered here but not
    /// started; [`crate::host::run`] starts them once the listener is bound.
    ///
    /// Built in dependency order, each group over the ones before it: the stores and the
    /// metadata clients (every state file and outside lookup), the tagging and lyrics services,
    /// the Last.fm, ListenBrainz and notification services, the Soulseek services (the metadata
    /// service everything searches through), Navidrome's services (whose startup validation
    /// checks Subsonic, then Soulseek), the lyrics, genre and cover jobs (over the library
    /// service), the acquisition pipeline (over all of those), library actions and the queues and
    /// sweeps (over its executor and queues), radio and the charts, and last the library
    /// snapshot, the sign-in, the Library health services and the import, which read from the
    /// rest. Each group's workers are registered as it is built.
    pub fn build(settings: SettingsStore) -> AppState {
        let settings_path = settings
            .settings_path()
            .map(PathBuf::from)
            .unwrap_or_else(SettingsStore::default_settings_path);
        let restart_tracker = RestartTracker::new(&settings);
        let config_dir = ConfigFolder::new(settings_path.parent().unwrap_or(Path::new(".")));
        UNROOTED.allow_permanent(&config_dir);
        UNROOTED.allow_permanent(std::env::temp_dir().join("octo-cache"));
        UNROOTED.allow_permanent(std::env::temp_dir().join("octo-staging"));
        UNROOTED.allow_permanent(std::env::temp_dir().join("octo-prefetch"));
        let settings = Arc::new(settings);
        let stores = Stores::build(&settings, &config_dir);
        // Matches survive a restart, so a library is not sent back to Apple album by album.
        let clients = MetadataClients::build(&settings, Some(config_dir.join("itunes-masters.json")));
        // What Last.fm refused survives a restart, so a refused key is not asked again at start.
        clients.last_fm_key.persist_to(config_dir.join("lastfm-key.json"));
        // The AcoustID account link, and what AcoustID said of lookups with no user key, survive a
        // restart.
        clients.acoust_id.keep_link_in(link_file(&config_dir));
        let catalog_stand_in = CatalogStandIn::wire(&clients, &config_dir);
        let tagging = Tagging::build(&settings, &clients);
        let lyrics = Lyrics::build(&settings, Some(&config_dir));
        let workers = Arc::new(WorkerSupervisor::new());
        stores.register_workers(&workers);
        lyrics.register_workers(&workers);
        catalog_stand_in.register_workers(&workers, &clients.deezer_metadata);

        // The iTunes matches flush every 15 seconds, and once more on shutdown.
        let itunes = Arc::clone(&clients.itunes_cover_art);
        workers.register("ITunesCoverArtLookup", move |stopping| {
            let itunes = Arc::clone(&itunes);
            async move { itunes.run_flush_loop(stopping).await }
        });
        let settings_writer = Arc::new(SettingsFileWriter::new(settings_path));
        let cover_art_service = Arc::new(CoverArtService::new(Some(config_dir.join("covers"))));
        // The first list cover loads the fonts and finds the system's fallbacks, which takes a
        // second or two; done here in the background so no client waits for it.
        let warmed = Arc::clone(&cover_art_service);
        workers.register("CoverArtService", move |_stopping| {
            let service = Arc::clone(&warmed);
            async move {
                let _ = tokio::task::spawn_blocking(move || service.warm()).await;
                Ok(())
            }
        });
        let integrations = Integrations::build(
            &settings,
            &settings_writer,
            &clients.deezer_metadata,
            None,
            &clients.last_fm_key,
        );
        // One background probe asks Last.fm again, at intervals, for each method it refused.
        let probe = integrations.last_fm.clone();
        workers.register("LastFmKeyProbe", move |stopping| {
            probe.clone().run_key_probe(stopping)
        });
        // The AcoustID account link's questions, and the check of whether lookups need a user key.
        let acoust_id = clients.acoust_id.clone();
        workers.register("AcoustIdLinkPoller", move |stopping| {
            acoust_id.clone().run_link_poller(stopping)
        });
        let music_folder = MusicFolder::new(&settings);
        let soulseek =
            SoulseekServices::build(&settings, &stores, &clients, &integrations.last_fm, &music_folder);
        let metadata_service: Arc<dyn IMusicMetadataService> = soulseek.metadata.clone();
        // The Share my library switch: keeps slskd.yml's share list to it, and checks every 10
        // minutes.
        let share_switch = soulseek.share_switch.clone();
        workers.register("SoulseekShareSwitch", move |stopping| {
            share_switch.clone().run(stopping)
        });
        // Built before the library services: in Octo mode the member marks, member stars and
        // other listeners read them.
        let accounts = AccountService::new(&config_dir, Clock::system());
        let user_data = UserDataService::new(&config_dir, Clock::system());
        let navidrome = NavidromeServices::build(
            &settings,
            &stores,
            music_folder,
            true,
            vec![soulseek.validator],
            &accounts,
            &user_data,
        );
        // The app's own stop, shared by the placement gate, root spawner, and downloads tracker.
        let lifetime = CancellationToken::new();
        let gate_locks = Locks::new();
        let gate_spawner = RootSpawner::new(gate_locks.clone(), lifetime.clone());
        let placement_gate = PlacementGate::new(
            Arc::clone(&settings),
            navidrome.music_folder.clone(),
            gate_locks.clone(),
            gate_spawner.clone(),
            lifetime.clone(),
        );
        let gate_parts = GateParts::new(
            Arc::clone(&placement_gate),
            gate_locks.clone(),
            gate_spawner.clone(),
        );
        stores.library_write_gate.set_gate_parts(gate_parts.clone());
        navidrome.family_pool_service.set_gate_parts(gate_parts.clone());
        navidrome.local_library.start_initial_load(gate_parts.clone());
        let action_drivers = Arc::new(ActionDrivers::start().expect("octo-action-drivers thread"));
        let family_navidrome = (
            navidrome.navidrome_admin.clone(),
            navidrome.library_index.clone(),
            navidrome.library_scope.clone(),
        );
        lyrics.sidecar_writer.set_library(navidrome.local_library.clone());
        lyrics
            .sidecar_writer
            .set_write_gate(stores.library_write_gate.clone());
        let lyrics_library = lyrics.library_job(&settings, Some(&config_dir), &navidrome);
        lyrics_library.register_workers(&workers);
        let genre_cover_jobs = GenreAndCoverJobs::build(
            &settings,
            Some(&config_dir),
            &navidrome,
            &clients,
            &stores.tag_edit_journal,
            &stores.edit_written,
            &stores.library_write_gate,
        );
        genre_cover_jobs.register_workers(&workers);
        // One trash for the music folder: the tidy, the library actions, keep-marks, the edits and
        // the trash sweep all write its notes through this one, under one lock and one note index.
        // It keeps every trash folder name it has used, so trash left under an older name still
        // expires and is listed.
        let library_action_quarantine = Arc::new(
            LibraryActionQuarantine::new(settings.clone())
                .with_trash_folders_file(config_dir.join("trash-folders.json")),
        );
        navidrome.personal_library.set_quarantine_services(
            Arc::clone(&library_action_quarantine),
            navidrome.song_path_roots.clone(),
            stores.library_write_gate.clone(),
        );
        let tidy_worker = build_tidy(
            &settings,
            Some(&config_dir),
            &navidrome,
            &clients,
            &stores,
            &genre_cover_jobs,
            &lyrics.undo_journal,
            lyrics.sidecar_writer.path_remap(),
            &library_action_quarantine,
        );
        {
            let worker = tidy_worker.clone();
            workers.register("TidyWorker", move |stopping| worker.clone().run(stopping));
        }
        let acquisition = Acquisition::build(
            &settings,
            &stores,
            &navidrome,
            &integrations,
            &clients,
            metadata_service.clone(),
            soulseek.link.clone(),
            DownloadDeps {
                tagging: &tagging,
                lyrics: &lyrics.sidecar_writer,
                soulseek_client: &soulseek.client,
                gate_parts: &gate_parts,
                heart_gate: true,
            },
            None,
        );
        acquisition.register_workers(
            &workers,
            &settings,
            &stores,
            &integrations.notifications,
            &tagging.download_verification,
        );
        if let Some(base) = &acquisition.base_download {
            base.resume_album_walks();
            base.recover_replacements_at_start();
        }
        let library_actions = LibraryActions::build(
            &settings,
            &stores,
            &navidrome,
            Arc::clone(&library_action_quarantine),
            &acquisition,
            soulseek.link.clone(),
            tagging.spectrum_analyzer.clone(),
            tagging.candidate_deps.clone(),
            lyrics.song_answers(&genre_cover_jobs.cover_upgrade_worker),
        );
        library_actions.executor.set_gate_parts(gate_parts.clone());
        library_actions
            .executor
            .set_action_drivers(Arc::clone(&action_drivers));
        library_actions
            .executor
            .use_replacement_r(tagging.download_verification.clone());
        library_actions.executor.start_runtime();
        library_actions.register_workers(&workers);
        let library_jobs = LibraryJobs::build(
            &settings,
            &stores,
            &navidrome,
            &clients,
            &acquisition,
            &library_actions.executor,
            soulseek.link.clone(),
        );
        library_jobs.register_workers(&workers);
        let radio = Radio::build(
            &settings,
            &config_dir,
            &stores,
            &navidrome,
            &integrations,
            metadata_service.clone(),
            acquisition.download_service.clone(),
            &TestServices::default(),
            &clients.deezer_metadata,
            &acquisition,
            &clients.music_brainz,
            clients.you_tube_music.clone(),
        );
        radio.register_workers(&workers);
        let prefetch = prefetch_service(
            &settings,
            &stores,
            &navidrome,
            &acquisition,
            soulseek.link.clone(),
        );
        prefetch.use_mixes(radio.generated_playlists.clone());
        prefetch.use_preview_copies(stores.preview_copies.clone());
        prefetch.use_converted_copies(stores.converted_copies.clone());
        {
            let prefetch = prefetch.clone();
            workers.register("PrefetchService", move |stopping| prefetch.clone().run(stopping));
        }
        // Listening: the radio history copied in once, then old plays pruned once a day.
        let listening = stores.listening.clone();
        let history = radio.state.clone();
        let listening_last_fm = integrations.last_fm.clone();
        workers.register("ListeningLog", move |stopping| {
            listening
                .clone()
                .run(history.clone(), listening_last_fm.clone(), stopping)
        });
        let charts = Charts::build(
            &settings,
            &stores,
            &clients,
            &integrations,
            &navidrome,
            metadata_service.clone(),
            None,
            &config_dir,
        );
        charts.register_workers(&workers);
        catalog_stand_in.use_store_of(&settings, &charts.top_songs);
        let deezer_reach = Some(Arc::clone(&catalog_stand_in.reach));
        let apple_catalog = Some(Arc::clone(&catalog_stand_in.apple));
        let sync_catalog = Arc::new(SyncCatalogService::new(
            navidrome.subsonic_proxy.clone(),
            metadata_service.clone(),
            stores.external_id_registry.clone(),
            settings.clone(),
            Clock::system(),
        ));
        sync_catalog.use_library_scope(navidrome.library_scope.clone());
        // The sweep's verifier and the download verification service are built in different
        // groups; the service is handed over once both exist.
        library_jobs
            .fingerprint_sweep_verifier
            .set_service(tagging.download_verification.clone() as Arc<dyn SweepVerification>);
        library_jobs
            .fingerprint_sweep_verifier
            .set_preview(stores.you_tube_resolver.clone() as Arc<dyn PreviewSource>);
        library_jobs
            .fingerprint_sweep_verifier
            .set_takes(stores.external_id_registry.clone());
        let library_snapshot = Arc::new(
            LibrarySnapshot::new(Arc::clone(&navidrome.navidrome_playlist_api))
                .with_scope(navidrome.library_scope.clone())
                .with_own_named({
                    let local = Arc::clone(&navidrome.local_library);
                    Arc::new(move || local.mappings_in_their_own_language())
                })
                .with_scan_probe(scan_probe(Arc::clone(&navidrome.local_library))),
        );
        let album_rule = album_rules(&navidrome, &config_dir, &library_snapshot);
        wire_written_files(&stores, &navidrome, &library_snapshot, &album_rule);
        // How the server groups albums is read once at boot, so getLibraryActions never waits.
        {
            let album_rule = Arc::clone(&album_rule);
            workers.register("AlbumRuleBootRead", move |stopping| {
                Arc::clone(&album_rule).read_at_boot(stopping)
            });
        }
        // The animated art sweep reads the library from the same snapshot, at Apple's pace.
        let art_albums: crate::services::cover_art::animated_art::LibraryAlbums = {
            let snapshot = Arc::clone(&library_snapshot);
            Arc::new(move || {
                let snapshot = Arc::clone(&snapshot);
                Box::pin(async move {
                    let index = snapshot.current().await?;
                    Some(
                        index
                            .albums()
                            .filter_map(|album| {
                                let artist = album
                                    .album_artist
                                    .clone()
                                    .or_else(|| album.songs.first().map(|song| song.artist.clone()))?;
                                Some((artist, album.name.clone()))
                            })
                            .collect(),
                    )
                })
            })
        };
        let animated = Arc::clone(&charts.animated_art);
        workers.register("AnimatedArtSweep", move |stopping| {
            Arc::clone(&animated).run_sweep_loop(Arc::clone(&art_albums), stopping)
        });
        let album_ownership = Arc::new(AlbumOwnership::over(
            Arc::clone(&library_snapshot),
            Arc::clone(&clients.deezer_metadata),
            Arc::clone(&stores.external_id_registry),
        ));
        let admin_sign_in = AdminSignIn::build(&settings, &stores, &navidrome, &config_dir);
        let (library_rescan, library_edits) = library_edits(
            &settings,
            &stores,
            &navidrome,
            &library_actions.quarantine,
            &tagging,
            genre_cover_jobs.album_cover_finder.clone(),
            &album_rule,
            &library_snapshot,
        );
        library_actions.executor.use_rescan(Arc::clone(&library_rescan));
        let library_health = library_health(
            &settings,
            &library_snapshot,
            &library_rescan,
            &library_edits,
            &library_actions.executor,
            &acquisition.upgrade_sources,
            &navidrome,
            &stores,
            &library_actions.quarantine,
            &family_navidrome.2,
            Some(&config_dir),
        );
        // The download service joins a single to the library's own album once the library's copy,
        // the files its edits wrote and the song resolver all exist.
        if let Some(base) = &acquisition.base_download {
            base.set_library_sources(
                Arc::clone(&library_snapshot),
                Arc::clone(&stores.edit_written),
                navidrome.navidrome_song_path_resolver.clone(),
            );
        }
        if let Some(keep) = library_health.keep_marks().cloned() {
            // After the staging leftovers go, the start pass finishes, hands back or undoes what
            // a stopped server left in the trash notes, until the server stops.
            workers.register("KeepMarksStagingSweep", move |stopping| {
                let keep = Arc::clone(&keep);
                async move {
                    keep.sweep_staging().await;
                    keep.start_pass(stopping).await;
                    Ok(())
                }
            });
        }
        let library_identity_sweep = library_identity_sweep(
            &settings,
            &stores,
            &navidrome,
            &clients.music_brainz,
            acquisition.acquisition_activity.clone(),
            library_jobs.fingerprint_sweep_verifier.clone(),
            &library_snapshot,
            &library_edits,
            &family_navidrome.2,
            Some(Arc::new(
                crate::services::library::version_check::OnlineVersionSources {
                    http: reqwest::Client::builder()
                        .timeout(std::time::Duration::from_secs(15))
                        .build()
                        .unwrap_or_default(),
                    music_brainz: clients.music_brainz.clone(),
                    deezer: Some(clients.deezer_metadata.clone()),
                    acoust_id: clients.acoust_id.clone(),
                    fingerprinter: Arc::new(AudioFingerprinter::new()),
                    settings: settings.clone(),
                },
            )),
        );
        library_actions.executor.use_version_checker(
            &(library_identity_sweep.clone()
                as Arc<dyn crate::services::library::version_check::VersionChecker>),
        );
        let identity_sweep = library_identity_sweep.clone();
        workers.register("LibraryIdentitySweep", move |stopping| {
            identity_sweep.clone().run(stopping)
        });
        // Handed to Needs attention once the state is built, for its Empty trash.
        let trash_sweep;
        {
            use crate::services::library::quarantine_sweep_worker::{
                QuarantineSweepParts, QuarantineSweepWorker, TrashRoots, TrashRootsFn, after_sweep_step,
            };

            // The trash is emptied by its retention setting in Navidrome mode, whatever library
            // actions, action playlists or Family are set to: the music folder's trash and the
            // members' folder's, wherever each is at the tick. In Octo mode the timed sweep
            // deletes nothing; only Empty trash does. Registered here only, never in a test
            // state.
            let roots: TrashRootsFn = {
                let resolver = navidrome.navidrome_song_path_resolver.clone();
                let pool = navidrome.family_pool_service.clone();
                Arc::new(move || TrashRoots {
                    music: resolver.music_root(),
                    members: Some(pool.members_root()),
                })
            };
            let mut sweep = QuarantineSweepWorker::new(QuarantineSweepParts {
                quarantine: Arc::clone(&library_actions.quarantine),
                journal: stores.library_action_journal.clone(),
                missing_rows: Arc::new(MissingRows::new(navidrome.navidrome_admin.clone())),
                settings: settings.clone(),
                roots,
                placement_gate: Arc::clone(&placement_gate),
            });
            if let Some(keep) = library_health.keep_marks().cloned() {
                sweep = sweep.with_after_sweep(after_sweep_step(move |folders, stop| {
                    let keep = Arc::clone(&keep);
                    async move { keep.after_sweep(folders, stop).await }
                }));
            }
            let sweep = Arc::new(sweep);
            trash_sweep = Some(Arc::clone(&sweep));
            workers.register("QuarantineSweep", move |stopping| {
                Arc::clone(&sweep).run(stopping)
            });
        }
        let imports = Imports::build(
            &settings,
            Some(&config_dir),
            &stores,
            &navidrome,
            &acquisition,
            soulseek.link.clone(),
            Some(clients.music_brainz.clone()),
        );
        imports.register_workers(&workers);
        let held_playlists = start_held(
            &stores,
            &navidrome,
            &acquisition,
            &metadata_service,
            &imports,
            &library_health,
            Some(config_dir.join("octo-playlists")),
            Some(workers.as_ref()),
        );
        let family_requests = FamilyRequests::build(
            &settings,
            &stores,
            &navidrome,
            &acquisition,
            metadata_service.clone(),
            &imports.service,
        );
        let family_edge = FamilyEdge::build(
            &settings,
            &stores.family_store,
            &stores.family_vault,
            &family_navidrome.1,
        );
        let keep_ready = keep_ready_service(
            &settings,
            &config_dir,
            &stores,
            &imports.service,
            &radio.generated_playlists,
            &charts.playlists,
            &metadata_service,
            &navidrome.local_library,
            &prefetch,
            &imports.held_slot,
            &navidrome.navidrome_playlist_api,
        );
        {
            let keep_ready = keep_ready.clone();
            workers.register("KeepReady", move |stopping| keep_ready.clone().run(stopping));
        }
        let own_library_seams = if settings.startup_mode().is_octo() {
            Seams {
                mode: crate::services::own_library::service::Mode::Octo,
                folder_known: true,
                ..Seams::real()
            }
        } else {
            Seams::real()
        };
        let own_library = OwnLibraryService::new(own_library_parts(
            &settings,
            &config_dir,
            &navidrome,
            &stores,
            gate_parts,
            own_library_seams,
        ));
        navidrome
            .local_library_impl
            .use_own_library(Arc::clone(&own_library));
        navidrome
            .library_index
            .attach_own_library(Arc::clone(&own_library));
        own_library.set_trash_notes(missing_kind::trash_notes(
            Arc::clone(&library_actions.quarantine),
            Arc::clone(&stores.library_action_journal),
        ));
        navidrome
            .family_pool_service
            .set_known_replacements(Arc::clone(&own_library) as Arc<dyn KnownReplacements>);
        library_actions
            .executor
            .set_known_replacements(Arc::clone(&own_library) as Arc<dyn KnownReplacements>);
        library_edits.use_own_library(Arc::clone(&own_library));
        library_actions.executor.use_own_library(Arc::clone(&own_library));
        let song_fix = Arc::new(SongFixService::new(SongFixParts {
            settings: Arc::clone(&settings),
            resolver: navidrome.navidrome_song_path_resolver.clone(),
            local_library: navidrome.local_library.clone(),
            library_edits: Arc::clone(&library_edits),
            personal_library: navidrome.personal_library.clone(),
            family_request_service: Arc::clone(&family_requests.service),
            upgrade_queue: Arc::clone(&acquisition.upgrade_queue),
            upgrade_sources: Arc::clone(&acquisition.upgrade_sources),
            action_journal: Arc::clone(&stores.library_action_journal),
            bad_copies: Arc::clone(&stores.bad_copies),
            rejected_peers: Arc::clone(&stores.rejected_peers),
            id_registry: Arc::clone(&stores.external_id_registry),
            song_finder: Arc::clone(&acquisition.song_finder),
            lyrics_service: Arc::clone(&lyrics.service),
            lyrics_choices: Arc::clone(&lyrics.choice_store),
            candidate_deps: Arc::clone(&tagging.candidate_deps),
            keeper: acquisition.library_ownership_keeper(),
        }));
        library_jobs
            .upgrade_worker
            .use_fix_observer(Arc::clone(&song_fix) as Arc<dyn FixJobObserver>);
        family_requests.service.use_fix_runner(fix_runner(&song_fix));
        let (journal, run_journal) = edit_journal(
            &config_dir,
            &own_library,
            settings.startup_mode().is_octo(),
            None,
            tokio::runtime::Handle::current(),
        );
        let writes = own_library.install_write_hooks(WriteParts {
            journal,
            locks: file_locks(),
            streams: streams(),
            stream_wait: Duration::from_secs(10 * 60),
            cancel: lifetime.clone(),
            rescan: Arc::clone(&library_rescan),
            runtime: tokio::runtime::Handle::current(),
        });
        // Octo mode repairs torn tag writes in the "ManageRuns" worker, right before Manage settles
        // its runs.
        if !settings.startup_mode().is_octo() {
            let (own_library, env) = (own_library.clone(), Arc::clone(&writes.env));
            workers.register("TagWriteRecovery", move |stopping| {
                let (own_library, env) = (own_library.clone(), Arc::clone(&env));
                async move {
                    own_library.recover_tag_writes(env, &stopping).await;
                    Ok(())
                }
            });
        }
        if let Some(sink) = writes.sink.clone() {
            workers.register("MusicWriteReports", move |stopping| {
                let sink = Arc::clone(&sink);
                async move {
                    sink.run(stopping).await;
                    Ok(())
                }
            });
        }
        let carry_wake = CarryWake::new();
        own_library.set_carry_wake(Arc::clone(&carry_wake));
        {
            let own_library = own_library.clone();
            workers.register("OwnLibrary", move |stopping| own_library.clone().run(stopping));
        }
        fill_own_library_api(&navidrome, &own_library, &accounts, &user_data, &settings);
        charts.warm.attach_accounts(Arc::clone(&accounts));
        if settings.startup_mode().is_octo() {
            let (own_library, user_data, carry_wake) = (
                own_library.clone(),
                Arc::clone(&user_data),
                Arc::clone(&carry_wake),
            );
            workers.register("CarryWorker", move |stopping| {
                let (own_library, user_data, carry_wake) = (
                    own_library.clone(),
                    Arc::clone(&user_data),
                    Arc::clone(&carry_wake),
                );
                async move {
                    // The library store opens when the own library starts; the worker reads it.
                    let state = own_library.state();
                    tokio::select! {
                        _ = state.wait_for(|now| now.store == StoreState::Open) => {}
                        () = stopping.cancelled() => return Ok(()),
                    }
                    let Some(library) = own_library.live_store() else {
                        anyhow::bail!("the library store closed before the carry worker began");
                    };
                    CarryWorker::new(library, user_data, carry_wake, Arc::new(SystemClock))
                        .run(stopping)
                        .await
                }
            });
        }
        if settings.startup_mode().is_octo() {
            crate::services::playlist_files::register(
                &workers,
                own_library.clone(),
                Arc::clone(&user_data),
                Arc::clone(&accounts),
                Arc::clone(&settings),
            );
        }
        imports
            .service
            .attach_own_library(Arc::clone(&own_library), Arc::clone(&settings));
        {
            #[allow(
                clippy::disallowed_types,
                reason = "background auto-reconcile trigger on trickle landing"
            )]
            let trickle_reconcile = Arc::new(tokio::sync::Notify::new());
            let notify_on_trickle = Arc::clone(&trickle_reconcile);
            imports.trickle.on_finished(Arc::new(move |job| {
                if job.state == crate::services::imports::import_models::import_track_states::DONE {
                    notify_on_trickle.notify_one();
                }
            }));
            let rec_own = Arc::clone(&own_library);
            let rec_accounts = Arc::clone(&accounts);
            let rec_user_data = Arc::clone(&user_data);
            workers.register("MigrationAutoReconciler", move |stopping| {
                let rec_own = Arc::clone(&rec_own);
                let rec_accounts = Arc::clone(&rec_accounts);
                let rec_user_data = Arc::clone(&rec_user_data);
                let trickle_reconcile = Arc::clone(&trickle_reconcile);
                async move {
                    crate::services::migration::drive_migration_reconciler_loop(
                        rec_own,
                        rec_accounts,
                        rec_user_data,
                        trickle_reconcile,
                        stopping,
                        Duration::from_millis(400),
                    )
                    .await;
                    Ok(())
                }
            });
        }
        let library_server = crate::services::library_server::LibraryServer::new_with_external_ids(
            Arc::clone(&own_library),
            Arc::clone(&accounts),
            Arc::clone(&user_data),
            Arc::clone(&settings),
            Arc::clone(&stores.external_id_registry),
        );
        library_server.set_artist_images(crate::services::manage::artist_images::images_dir(&config_dir));
        library_server.set_converted_copies(Arc::clone(&stores.library_conversions));
        library_server.set_family_store(Arc::clone(&stores.family_store));
        follow_own_library(&radio.song_radio, &own_library);
        {
            use crate::services::library_server::artist_info::{ArtistInfoParts, ArtistInfoService};
            let artist_info = ArtistInfoService::new(ArtistInfoParts {
                config_dir: config_dir.to_path_buf(),
                settings: Arc::clone(&settings),
                own_library: Arc::clone(&own_library),
                last_fm: Arc::clone(&integrations.last_fm),
                deezer: Arc::clone(&clients.deezer_metadata),
                music_brainz: Arc::clone(&clients.music_brainz),
                apple: Arc::clone(charts.top_songs.apple()),
                music_graph: Arc::clone(radio.music_graph.store()),
                hosts: Default::default(),
            });
            library_server.set_artist_info(Arc::clone(&artist_info));
            workers.register("ArtistInfo", move |stopping| artist_info.clone().run(stopping));
        }
        navidrome.subsonic_proxy.set_local_upstream(library_server);
        let backup_registry = Arc::new(BackupRegistry::with_defaults());
        {
            let lib = own_library.clone();
            let fallback_path = own_library.db_path();
            backup_registry.register_store(
                "library",
                crate::services::own_library::service::LIBRARY_DB,
                StoreSource::Live {
                    get_store: Arc::new(move || lib.live_store()),
                    fallback_path,
                },
            );
        }
        {
            let accts = accounts.clone();
            let fallback_path = accounts.db_path();
            backup_registry.register_store(
                "accounts",
                ACCOUNTS_DB,
                StoreSource::Live {
                    get_store: Arc::new(move || accts.live_store()),
                    fallback_path,
                },
            );
        }
        {
            let ud = user_data.clone();
            let fallback_path = user_data.db_path();
            backup_registry.register_store(
                "userdata",
                USERDATA_DB,
                StoreSource::Live {
                    get_store: Arc::new(move || ud.live_store()),
                    fallback_path,
                },
            );
        }
        let backup = BackupService::new(
            config_dir.to_path_buf(),
            settings.clone(),
            backup_registry,
            Clock::system(),
        );
        {
            let backup = backup.clone();
            workers.register("BackupSnapshots", move |stopping| {
                backup.clone().run_snapshot_worker(stopping)
            });
        }
        acquisition.acquisition_tracker.use_stop(lifetime.clone());
        let manage = manage_service(
            &settings,
            &own_library,
            &accounts,
            &user_data,
            &navidrome.family_pool_service,
            &config_dir,
            None,
            None,
        );
        let connect = Arc::new(crate::services::connect::ConnectHub::with_places(
            crate::services::connect::ConnectHub::max_streams_from_env(),
            Arc::new(crate::services::connect::SqlitePlaceStore::new(
                Arc::clone(&user_data),
                settings.startup_mode().is_octo(),
            )),
            crate::services::connect::wall_clock(),
        ));
        {
            let connect = Arc::clone(&connect);
            user_data.set_on_places_purge(Arc::new(move |user| connect.purge_user(user)));
        }
        if let Some(manage) = &manage {
            manage
                .engine
                .set_plan_sets(Arc::new(crate::services::manage::merge::file_set));
            manage.set_action_history(
                stores.library_action_journal.clone(),
                crate::services::manage::app_trash::shown_trash(&library_edits),
            );
        }
        if let (Some(manage), Some(journal)) = (&manage, &run_journal) {
            let own_library = own_library.clone();
            let (manage, journal, env) = (Arc::clone(manage), Arc::clone(journal), Arc::clone(&writes.env));
            workers.register("ManageRuns", move |stopping| {
                let own_library = own_library.clone();
                let (manage, journal, env) = (Arc::clone(&manage), Arc::clone(&journal), Arc::clone(&env));
                async move {
                    // Recovery reads the library store, which opens when the own library starts.
                    let state = own_library.state();
                    tokio::select! {
                        _ = state.wait_for(|now| now.store == StoreState::Open) => {}
                        () = stopping.cancelled() => return Ok(()),
                    }
                    manage.start_runs(journal, env, stopping.clone());
                    stopping.cancelled().await;
                    Ok(())
                }
            });
        }
        let inner = AppInner {
            settings_writer,
            restart_tracker: Arc::new(restart_tracker),
            settings,
            workers,
            album_rule,
            edit_written: stores.edit_written.clone(),
            lyrics_choice_store: lyrics.choice_store,
            lyrics_service: lyrics.service,
            lyrics_choice_service: lyrics.choice_service,
            lyrics_sidecar_writer: lyrics.sidecar_writer,
            lyrics_undo_journal: lyrics.undo_journal,
            lyrics_library_store: lyrics_library.store,
            lyrics_library_worker: lyrics_library.worker,
            genre_backfill_store: genre_cover_jobs.genre_backfill_store,
            genre_backfill_journal: genre_cover_jobs.genre_backfill_journal,
            genre_backfill_worker: genre_cover_jobs.genre_backfill_worker,
            tidy_worker,
            album_cover_finder: genre_cover_jobs.album_cover_finder,
            cover_upgrade_store: genre_cover_jobs.cover_upgrade_store,
            cover_upgrade_journal: genre_cover_jobs.cover_upgrade_journal,
            cover_upgrade_worker: genre_cover_jobs.cover_upgrade_worker,
            explicit_backfill: genre_cover_jobs.explicit_backfill,
            update_host: Arc::new(UpdateHost::new(config_dir.join("update"), Clock::system())),
            places: Arc::new(PlaceIndex::new(
                crate::controllers::subsonic::places::places_file(&config_dir),
            )),
            manage,
            lifetime,
            download_history: stores.download_history,
            download_concurrency: stores.download_concurrency,
            download_picks: stores.download_picks,
            soulseek_holds: stores.soulseek_holds,
            stream_versions: Arc::new(StreamVersions::new(
                stores.you_tube_resolver.clone(),
                Clock::system(),
                ListCaps::default(),
            )),
            you_tube_resolver: stores.you_tube_resolver,
            external_id_registry: stores.external_id_registry,
            stream_size_warmer: stores.stream_size_warmer,
            held_files: std::sync::OnceLock::new(),
            list_changed: stores.list_changed.clone(),
            next_up_lists: Arc::new(crate::services::soulseek::next_up_lists::NextUpLists::new()),
            album_fill_ins: crate::services::metadata::AlbumFillIns::new(),
            outside_wait: crate::services::metadata::OutsideWait::new(),
            local_cover_cache: stores.local_cover_cache,
            radio_queues: stores.radio_queues,
            prefetch,
            preview_copies: stores.preview_copies,
            converted_copies: stores.converted_copies,
            seek_runs: Default::default(),
            connect,
            heard_samples: stores.heard_samples,
            own_library,
            backup,
            accounts,
            user_data,
            keep_ready,
            directory_browser: stores.directory_browser,
            browse_sessions: stores.browse_sessions,
            sign_in_throttle: admin_sign_in.throttle,
            lidarr_webhook_throttle: Arc::new(SignInThrottle::new()),
            admin_recovery_code: admin_sign_in.recovery_code,
            admin_role_check: admin_sign_in.role_check,
            anonymous_status: Default::default(),
            mornye_row: Default::default(),
            library_folder_check: stores.library_folder_check.clone(),
            rejected_peers: stores.rejected_peers,
            release_check: stores.release_check,
            http: navidrome.http,
            subsonic_proxy: navidrome.subsonic_proxy,
            navidrome_identity: navidrome.navidrome_identity,
            music_folder: navidrome.music_folder,
            placement_gate,
            gate_locks,
            root_spawner: gate_spawner,
            action_drivers,
            subsonic_discovery: Arc::new(SubsonicDiscoveryService::new()),
            credential_check: Arc::new(CredentialCheck::new()),
            request_identity: Arc::new(RequestIdentity::new()),
            search_song_order_cache: Arc::new(SearchSongOrderCache::new()),
            local_library: navidrome.local_library,
            navidrome_song_path_resolver: navidrome.navidrome_song_path_resolver,
            navidrome_playlist_api: navidrome.navidrome_playlist_api,
            library_snapshot,
            album_ownership,
            startup_validation: navidrome.startup_validation,
            deezer_rate_limiter: clients.deezer_rate_limiter,
            deezer_client: clients.deezer_client,
            deezer_reach,
            apple_catalog,
            deezer_metadata: clients.deezer_metadata,
            music_brainz: clients.music_brainz,
            acoust_id_rate_limiter: clients.acoust_id_rate_limiter,
            acoust_id: clients.acoust_id,
            itunes_cover_art: clients.itunes_cover_art,
            cover_art_aggregator: clients.cover_art_aggregator,
            cover_art_archive: clients.cover_art_archive,
            cover_art_service,
            ambient_palettes: Arc::new(crate::services::admin::AmbientPaletteService::new()),
            fetched_covers: Arc::new(crate::services::admin::FetchedCovers::new()),
            last_fm: integrations.last_fm,
            album_notes: Arc::new(crate::services::album_notes::AlbumNotes::new(&config_dir)),
            last_fm_scrobbles: integrations.last_fm_scrobbles,
            listen_brainz: integrations.listen_brainz,
            notifications: integrations.notifications,
            recent_scrobbles: integrations.recent_scrobbles,
            subsonic_response_builder: stores.subsonic_response_builder,
            soulseek_client: soulseek.client,
            soulseek_link: soulseek.link,
            soulseek_port_check: soulseek.port_check,
            soulseek_share_switch: soulseek.share_switch,
            soulseek_sharing: soulseek.sharing,
            music_metadata: soulseek.metadata,
            metadata_service,
            download_service: acquisition.download_service,
            lidarr_client: acquisition.lidarr_client,
            spotiflac: acquisition.spotiflac,
            lidarr_album_claims: acquisition.lidarr_album_claims,
            lidarr_import_handoff: acquisition.lidarr_import_handoff,
            lidarr_track_fetcher: acquisition.lidarr_track_fetcher,
            lidarr_hearts: acquisition.lidarr_hearts,
            track_acquisition_queue: acquisition.track_acquisition_queue,
            gate_parked_store: stores.gate_parked,
            album_walks: stores.album_walks,
            acquisition_activity: acquisition.acquisition_activity,
            acquisition_tracker: acquisition.acquisition_tracker,
            song_finder: acquisition.song_finder,
            star_on_arrival: acquisition.star_on_arrival,
            upgrade_queue: acquisition.upgrade_queue,
            upgrade_sources: acquisition.upgrade_sources,
            library_ownership: acquisition.library_ownership,
            heart_ownership: acquisition.heart_ownership,
            heart_acquisition_coordinator: acquisition.heart_acquisition_coordinator,
            external_search: acquisition.external_search,
            last_fm_radio_state: radio.state,
            last_fm_radio_refresh_queue: radio.refresh_queue,
            last_fm_radio_stream_sessions: radio.sessions,
            last_fm_radio_track_cache: radio.cache,
            last_fm_radio_recommendations: radio.recommendations,
            last_fm_radio_streams: radio.streams,
            last_fm_radio_warmup: radio.warmup,
            last_fm_radio_refresh_worker: radio.refresh_worker,
            radio_sources: radio.sources,
            music_graph: radio.music_graph,
            song_radio: radio.song_radio,
            radio_outcomes: radio.outcomes,
            sonic_store: radio.sonic_store,
            sonic_worker: radio.sonic_worker,
            generated_playlists: radio.generated_playlists,
            top_songs: charts.top_songs,
            chart_playlists: charts.playlists,
            library_matches: charts.library_matches,
            animated_art: charts.animated_art,
            sync_catalog,
            library_action_journal: stores.library_action_journal,
            tag_edit_journal: stores.tag_edit_journal,
            library_write_gate: stores.library_write_gate,
            library_action_quarantine: library_actions.quarantine,
            library_action_executor: library_actions.executor,
            library_action_rating_worker: library_actions.rating_worker,
            notice_queue: library_actions.notice_queue,
            loudness_meter: tagging.loudness_meter,
            audio_fingerprinter: tagging.audio_fingerprinter,
            spectrum_analyzer: tagging.spectrum_analyzer,
            release_identifier: tagging.release_identifier,
            tag_preview: tagging.tag_preview,
            download_verification: tagging.download_verification,
            download_cover_resolver: tagging.download_cover_resolver,
            upgrade_worker: library_jobs.upgrade_worker,
            quality_upgrade_store: stores.quality_upgrade_store,
            quality_upgrade_worker: library_jobs.quality_upgrade_worker,
            duplicate_scan_worker: library_jobs.duplicate_scan_worker,
            review_sweep_store: stores.review_sweep_store,
            identity_sweep_store: stores.identity_sweep_store,
            library_identity_sweep,
            library_review_sweep_worker: library_jobs.library_review_sweep_worker,
            library_youtube_check: library_jobs.library_youtube_check,
            fingerprint_sweep_verifier: library_jobs.fingerprint_sweep_verifier,
            library_rescan,
            library_edits,
            bad_copies: stores.bad_copies,
            song_fix,
            library_health,
            attention: Arc::new(crate::services::manage::attention::hub::AttentionHub::new()),
            imports: imports.service,
            family_vault: stores.family_vault,
            family_store: stores.family_store,
            family_requests: stores.family_requests,
            family_saved: stores.family_saved,
            family_playlists: stores.family_playlists,
            family_playlist_requests: Default::default(),
            held_playlists,
            playlist_folders: Arc::new(crate::services::playlists::PlaylistFolderStore::new(Some(
                config_dir.join("playlist-folders.json"),
            ))),
            family_pool: stores.family_pool,
            listening: stores.listening,
            navidrome_admin: family_navidrome.0,
            library_index: family_navidrome.1,
            library_scope: family_navidrome.2,
            family_credentials: family_edge.credentials,
            family_devices: family_edge.devices,
            family_bridge: family_edge.bridge,
            family_answer_rules: family_edge.answer_rules,
            family_audio: family_edge.audio,
            family: Arc::new(FamilyService::default()),
            family_pool_service: navidrome.family_pool_service.clone(),
            personal_library: navidrome.personal_library.clone(),
            family_write_gate: navidrome.family_write_gate.clone(),
            family_request_service: family_requests.service,
            wanted_wake: crate::services::manage::release_worker::ReleaseWake::new(),
            family_events: family_requests.events,
            crash_reports: Arc::new(crate::services::crash_reports::store::CrashStore::open(
                config_dir.join("crash-reports"),
                Clock::system(),
            )),
            server_panics: Arc::new(crate::services::crash_reports::server_panic::ServerPanics::new(
                crate::services::crash_reports::server_panic::global_table(),
            )),
            log_file: parking_lot::RwLock::new(crate::logging::LogFile::off()),
            deploy: Arc::new(std::sync::OnceLock::new()),
            family_started: AtomicBool::new(false),
            library_index_started: AtomicBool::new(false),
        };
        inner.use_member_credentials();
        let state = AppState::over(inner);
        state.wire_family();
        state.wire_answers();
        state.wire_bpm();
        state.start_family();
        state.watch_family_switch();
        {
            // A song the trickle finished, fetched or not, can move the import kinds.
            let attention = Arc::clone(&state.attention);
            imports
                .trickle
                .on_finished(Arc::new(move |_job| attention.bump()));
        }
        if let Some(sweep) = trash_sweep {
            state.attention.set_trash_sweep(sweep);
        }
        state.wire_crash_reports(true);
        crate::services::manage::wanted_live::wire(&state, true);
        crate::services::manage::wanted_attention::wire(&state);
        state
    }

    /// A state for handler tests: `settings` as the live snapshot, no configuration behind it,
    /// and a settings writer, the update folder and the state files pointed at a fresh directory in the temp
    /// directory that nothing creates until a test writes. No workers are registered.
    ///
    /// Returned inside [`octo_gate_ticket::Guarded`] so any gate invariant violation recorded on
    /// any task fails the test on drop.
    pub fn for_tests(settings: AppSettings) -> octo_gate_ticket::Guarded<AppState> {
        Self::for_tests_with(settings, TestServices::default())
    }

    /// [`AppState::for_tests`] with some services swapped for a test's fakes, wrapped in
    /// [`octo_gate_ticket::Guarded`] so recorded violations fail the test on drop.
    pub fn for_tests_with(
        settings: AppSettings,
        overrides: TestServices,
    ) -> octo_gate_ticket::Guarded<AppState> {
        let (state, guard) = Self::for_tests_with_inner(settings, overrides);
        octo_gate_ticket::Guarded::new(state, guard)
    }

    fn for_tests_with_inner(
        settings: AppSettings,
        mut overrides: TestServices,
    ) -> (AppState, octo_gate_ticket::ViolationGuard) {
        #[cfg(test)]
        crate::services::test_support::open_as_many_files_as_allowed();
        overrides.music_graph_bundled.get_or_insert(None);
        let mut settings = settings;
        settings.admin.sign_in = overrides.sign_in.clone().unwrap_or_else(|| "off".to_string());
        let store = if overrides.environment.is_empty() {
            SettingsStore::for_tests(settings)
        } else {
            SettingsStore::for_tests_in(settings, &overrides.environment)
        };
        for (key, value) in &overrides.raw_settings {
            store.set_raw(key, Some(value));
        }
        let config_dir = ConfigFolder::new(overrides.config_dir.clone().unwrap_or_else(|| {
            std::env::temp_dir().join(format!("octo-test-{}", uuid::Uuid::new_v4().simple()))
        }));
        UNROOTED.allow_permanent(&config_dir);
        // The download service makes its music folder when it is built. Without a configured one
        // that is "./downloads" beside the test binary's working directory, so a handler test's
        // goes in its own temp folder instead.
        if store.raw("Library:DownloadPath").is_none() {
            store.set_raw(
                "Library:DownloadPath",
                Some(&Path::join(&config_dir, "music").to_string_lossy()),
            );
        }
        let restart_tracker = Arc::new(RestartTracker::new(&store));
        let settings = Arc::new(store);
        let stores = Stores::build_with(&settings, &config_dir, overrides.external_id_registry.clone());
        // The memory of written files stays in memory: no test waits for it to be saved.
        let stores = Stores {
            edit_written: overrides
                .edit_written
                .clone()
                .unwrap_or_else(|| EditWritten::load(None)),
            browse_sessions: match overrides.browse_sessions_clock.clone() {
                Some(clock) => Arc::new(
                    BrowseSessionStore::new(Some(config_dir.join("browse-sessions.json"))).with_clock(clock),
                ),
                None => stores.browse_sessions,
            },
            ..stores
        };
        // The clients point at the real hosts but ask nothing until a test calls them, and
        // the iTunes matches stay in memory.
        // Test builds wire no stand-in unless a test asks for one: a mock Deezer answers as Deezer,
        // and no test asks Apple.
        let stand_in_bases = overrides
            .apple_catalog_base_url
            .as_deref()
            .zip(overrides.deezer_base_url.as_deref());
        let deezer_api_host = stand_in_bases
            .and_then(|(_, deezer)| url::Url::parse(deezer).ok())
            .and_then(|deezer| deezer.host_str().map(str::to_string));
        let mut clients = MetadataClients::build_with(
            &settings,
            None,
            overrides.deezer_base_url.as_deref(),
            deezer_api_host.as_deref(),
        );
        // A test with no mock Deezer never reaches api.deezer.com: the expected lengths are asked
        // of a catalog that answers nothing.
        #[cfg(test)]
        if overrides.deezer_base_url.is_none() {
            clients.lengths = Some(Arc::new(crate::services::common::test_fakes::NoLengths));
        }
        let catalog_stand_in =
            stand_in_bases.map(|(apple, deezer)| CatalogStandIn::wire_for_tests(&clients, apple, deezer));
        let deezer_reach: Option<Arc<DeezerReach>> =
            catalog_stand_in.as_ref().map(|wired| Arc::clone(&wired.reach));
        let apple_catalog: Option<Arc<AppleCatalog>> =
            catalog_stand_in.as_ref().map(|wired| Arc::clone(&wired.apple));
        if let Some(base) = overrides.music_brainz_base_url.as_deref() {
            clients.music_brainz = Arc::new(test_music_brainz(base));
        }
        if let Some(base) = overrides.acoust_id_base_url.as_deref() {
            let base = url::Url::parse(base).expect("a test's AcoustID address");
            clients.acoust_id = Arc::new(AcoustIdClient::new(
                Arc::new(AcoustIdRateLimitHandler::with_base_url(
                    Arc::clone(&clients.acoust_id_rate_limiter),
                    base,
                )),
                Arc::clone(&settings),
            ));
        }
        // The link file in the test's own config folder; no worker asks AcoustID about it.
        clients.acoust_id.keep_link_in(link_file(&config_dir));
        let mut tagging = Tagging::build(&settings, &clients);
        if let Some(deps) = overrides.candidate_deps.clone() {
            tagging.candidate_deps = deps;
        }
        let lyrics = Lyrics::build(&settings, None);
        // The Last.fm, ListenBrainz and notification clients point at the real hosts too, and
        // the default settings give none of them a key, token or URL to use.
        let settings_writer = Arc::new(SettingsFileWriter::new(config_dir.join("settings.json")));
        let cover_art_service = Arc::new(CoverArtService::new(Some(config_dir.join("covers"))));
        let mut integrations = Integrations::build(
            &settings,
            &settings_writer,
            &clients.deezer_metadata,
            overrides.last_fm_base_url.as_deref(),
            &clients.last_fm_key,
        );
        if let Some(base) = overrides.listen_brainz_api_base.as_deref() {
            integrations.listen_brainz = Arc::new(ListenBrainzService::with_parts(
                reqwest::Client::new(),
                base,
                Arc::clone(&settings),
            ));
        }
        let music_folder = MusicFolder::new(&settings);
        let soulseek =
            SoulseekServices::build(&settings, &stores, &clients, &integrations.last_fm, &music_folder);
        let metadata_service: Arc<dyn IMusicMetadataService> = overrides
            .metadata
            .clone()
            .unwrap_or_else(|| soulseek.metadata.clone());
        let accounts = AccountService::new(&config_dir, Clock::system());
        let user_data = UserDataService::new(&config_dir, Clock::system());
        let navidrome = NavidromeServices::build(
            &settings,
            &stores,
            music_folder,
            false,
            vec![soulseek.validator],
            &accounts,
            &user_data,
        );
        let lifetime = CancellationToken::new();
        let (violations, violation_guard) = octo_gate_ticket::ViolationGuard::pair();
        let gate_locks = Locks::new();
        let gate_spawner =
            RootSpawner::with_violations(gate_locks.clone(), lifetime.clone(), violations.clone());
        let placement_gate = PlacementGate::with_options(
            Arc::clone(&settings),
            navidrome.music_folder.clone(),
            gate_locks.clone(),
            gate_spawner.clone(),
            lifetime.clone(),
            GateOptions {
                checker: overrides.gate_checker.clone(),
                violations: Some(violations),
                ..GateOptions::default()
            },
        );
        let gate_parts = GateParts::new(
            Arc::clone(&placement_gate),
            gate_locks.clone(),
            gate_spawner.clone(),
        );
        stores.library_write_gate.set_gate_parts(gate_parts.clone());
        navidrome.family_pool_service.set_gate_parts(gate_parts.clone());
        let action_drivers = Arc::new(ActionDrivers::start().expect("octo-action-drivers thread"));
        let family_navidrome = (
            navidrome.navidrome_admin.clone(),
            navidrome.library_index.clone(),
            navidrome.library_scope.clone(),
        );
        lyrics.sidecar_writer.set_library(navidrome.local_library.clone());
        lyrics
            .sidecar_writer
            .set_write_gate(stores.library_write_gate.clone());
        let lyrics_library = lyrics.library_job(&settings, None, &navidrome);
        // The genre backfill and the cover upgrade keep their runs in memory.
        let genre_cover_jobs = GenreAndCoverJobs::build(
            &settings,
            None,
            &navidrome,
            &clients,
            &stores.tag_edit_journal,
            &stores.edit_written,
            &stores.library_write_gate,
        );
        // One trash for the music folder, as in `build`; a test state keeps its trash folder names
        // in memory.
        let library_action_quarantine = Arc::new(LibraryActionQuarantine::new(settings.clone()));
        navidrome.personal_library.set_quarantine_services(
            Arc::clone(&library_action_quarantine),
            navidrome.song_path_roots.clone(),
            stores.library_write_gate.clone(),
        );
        let tidy_worker = build_tidy(
            &settings,
            None,
            &navidrome,
            &clients,
            &stores,
            &genre_cover_jobs,
            &lyrics.undo_journal,
            lyrics.sidecar_writer.path_remap(),
            &library_action_quarantine,
        );
        // No workers: the acquisition worker, the resumer and the cache cleanup are not run.
        let acquisition = Acquisition::build(
            &settings,
            &stores,
            &navidrome,
            &integrations,
            &clients,
            metadata_service.clone(),
            soulseek.link.clone(),
            DownloadDeps {
                tagging: &tagging,
                lyrics: &lyrics.sidecar_writer,
                soulseek_client: &soulseek.client,
                gate_parts: &gate_parts,
                heart_gate: overrides.heart_gate,
            },
            overrides.download_service.clone(),
        );
        // Library actions keep their journal in the test's config directory; no worker is run.
        let library_actions = LibraryActions::build(
            &settings,
            &stores,
            &navidrome,
            Arc::clone(&library_action_quarantine),
            &acquisition,
            soulseek.link.clone(),
            tagging.spectrum_analyzer.clone(),
            tagging.candidate_deps.clone(),
            lyrics.song_answers(&genre_cover_jobs.cover_upgrade_worker),
        );
        library_actions.executor.set_gate_parts(gate_parts.clone());
        library_actions
            .executor
            .set_action_drivers(Arc::clone(&action_drivers));
        library_actions
            .executor
            .use_replacement_r(tagging.download_verification.clone());
        if !overrides.hold_action_reconcile {
            library_actions.executor.start_runtime();
        }
        // The queues and sweeps keep their files in the test's config directory; no worker is
        // run.
        let library_jobs = LibraryJobs::build(
            &settings,
            &stores,
            &navidrome,
            &clients,
            &acquisition,
            &library_actions.executor,
            soulseek.link.clone(),
        );
        // The radio's state files sit in the test's config directory; its workers are not run.
        let radio = Radio::build(
            &settings,
            &config_dir,
            &stores,
            &navidrome,
            &integrations,
            metadata_service.clone(),
            acquisition.download_service.clone(),
            &overrides,
            &clients.deezer_metadata,
            &acquisition,
            &clients.music_brainz,
            clients.you_tube_music.clone(),
        );
        let prefetch = prefetch_service(
            &settings,
            &stores,
            &navidrome,
            &acquisition,
            soulseek.link.clone(),
        );
        prefetch.use_mixes(radio.generated_playlists.clone());
        prefetch.use_preview_copies(stores.preview_copies.clone());
        prefetch.use_converted_copies(stores.converted_copies.clone());
        // Apple's pages from the test's mock server, else an address that refuses at once (a
        // port the system handed out and let go: never port 1, which WSL's mirrored networking
        // lets time out). The warm worker is not run.
        let apple_base = overrides.apple_music_base_url.clone().unwrap_or_else(|| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free loopback port");
            let address = listener.local_addr().expect("its address");
            format!("http://{address}")
        });
        let charts = Charts::build(
            &settings,
            &stores,
            &clients,
            &integrations,
            &navidrome,
            metadata_service.clone(),
            Some(&apple_base),
            &config_dir,
        );
        if let Some(wired) = &catalog_stand_in {
            wired.use_store_of(&settings, &charts.top_songs);
        }
        let sync_catalog = Arc::new(SyncCatalogService::new(
            navidrome.subsonic_proxy.clone(),
            metadata_service.clone(),
            stores.external_id_registry.clone(),
            settings.clone(),
            Clock::system(),
        ));
        sync_catalog.use_library_scope(navidrome.library_scope.clone());
        // The sweep's verifier and the download verification service are built in different
        // groups; the service is handed over once both exist.
        library_jobs
            .fingerprint_sweep_verifier
            .set_service(tagging.download_verification.clone() as Arc<dyn SweepVerification>);
        library_jobs
            .fingerprint_sweep_verifier
            .set_preview(stores.you_tube_resolver.clone() as Arc<dyn PreviewSource>);
        library_jobs
            .fingerprint_sweep_verifier
            .set_takes(stores.external_id_registry.clone());
        let library_snapshot = overrides.library_snapshot.clone().unwrap_or_else(|| {
            Arc::new(
                LibrarySnapshot::new(Arc::clone(&navidrome.navidrome_playlist_api))
                    .with_scope(navidrome.library_scope.clone())
                    .with_own_named({
                        let local = Arc::clone(&navidrome.local_library);
                        Arc::new(move || local.mappings_in_their_own_language())
                    }),
            )
        });
        let album_rule = overrides.album_rule.clone().unwrap_or_else(|| {
            Arc::new(AlbumRuleReader::fixed(
                LibraryRule::Spec(classify(DEFAULT_ALBUM_PID)),
                RuleSource::Setting,
            ))
        });
        wire_written_files(&stores, &navidrome, &library_snapshot, &album_rule);
        let album_ownership = Arc::new(AlbumOwnership::over(
            Arc::clone(&library_snapshot),
            Arc::clone(&clients.deezer_metadata),
            Arc::clone(&stores.external_id_registry),
        ));
        let admin_sign_in = AdminSignIn::build(&settings, &stores, &navidrome, &config_dir);
        let (library_rescan, library_edits) = library_edits(
            &settings,
            &stores,
            &navidrome,
            &library_actions.quarantine,
            &tagging,
            overrides
                .album_cover_finder
                .clone()
                .unwrap_or_else(|| genre_cover_jobs.album_cover_finder.clone()),
            &album_rule,
            &library_snapshot,
        );
        library_actions.executor.use_rescan(Arc::clone(&library_rescan));
        let library_health = library_health(
            &settings,
            &library_snapshot,
            &library_rescan,
            &library_edits,
            &library_actions.executor,
            &acquisition.upgrade_sources,
            &navidrome,
            &stores,
            &library_actions.quarantine,
            &family_navidrome.2,
            None,
        );
        let library_identity_sweep = library_identity_sweep(
            &settings,
            &stores,
            &navidrome,
            &clients.music_brainz,
            acquisition.acquisition_activity.clone(),
            library_jobs.fingerprint_sweep_verifier.clone(),
            &library_snapshot,
            &library_edits,
            &family_navidrome.2,
            None,
        );
        library_actions.executor.use_version_checker(
            &(library_identity_sweep.clone()
                as Arc<dyn crate::services::library::version_check::VersionChecker>),
        );
        // The download service joins a single to the library's own album, as the app's does.
        if let Some(base) = &acquisition.base_download {
            base.set_library_sources(
                Arc::clone(&library_snapshot),
                Arc::clone(&stores.edit_written),
                navidrome.navidrome_song_path_resolver.clone(),
            );
        }
        // The import's files stay in memory; no worker is run.
        let imports = Imports::build(
            &settings,
            None,
            &stores,
            &navidrome,
            &acquisition,
            soulseek.link.clone(),
            None,
        );
        let held_playlists = start_held(
            &stores,
            &navidrome,
            &acquisition,
            &metadata_service,
            &imports,
            &library_health,
            None,
            None,
        );
        let family_requests = FamilyRequests::build(
            &settings,
            &stores,
            &navidrome,
            &acquisition,
            metadata_service.clone(),
            &imports.service,
        );
        let family_edge = FamilyEdge::build(
            &settings,
            &stores.family_store,
            &stores.family_vault,
            &family_navidrome.1,
        );
        let keep_ready = keep_ready_service(
            &settings,
            &config_dir,
            &stores,
            &imports.service,
            &radio.generated_playlists,
            &charts.playlists,
            &metadata_service,
            &navidrome.local_library,
            &prefetch,
            &imports.held_slot,
            &navidrome.navidrome_playlist_api,
        );
        let own_library_seams = overrides.own_library.as_ref().map_or_else(
            || {
                if settings.startup_mode().is_octo() {
                    Seams {
                        mode: crate::services::own_library::service::Mode::Octo,
                        folder_known: true,
                        ..Seams::real()
                    }
                } else {
                    Seams::real()
                }
            },
            |seams| seams(),
        );
        let own_library = OwnLibraryService::new(own_library_parts(
            &settings,
            &config_dir,
            &navidrome,
            &stores,
            gate_parts,
            own_library_seams,
        ));
        navidrome
            .local_library_impl
            .use_own_library(Arc::clone(&own_library));
        navidrome
            .library_index
            .attach_own_library(Arc::clone(&own_library));
        navidrome
            .family_pool_service
            .set_known_replacements(Arc::clone(&own_library) as Arc<dyn KnownReplacements>);
        library_actions
            .executor
            .set_known_replacements(Arc::clone(&own_library) as Arc<dyn KnownReplacements>);
        library_edits.use_own_library(Arc::clone(&own_library));
        library_actions.executor.use_own_library(Arc::clone(&own_library));
        let song_fix = Arc::new(SongFixService::new(SongFixParts {
            settings: Arc::clone(&settings),
            resolver: navidrome.navidrome_song_path_resolver.clone(),
            local_library: navidrome.local_library.clone(),
            library_edits: Arc::clone(&library_edits),
            personal_library: navidrome.personal_library.clone(),
            family_request_service: Arc::clone(&family_requests.service),
            upgrade_queue: Arc::clone(&acquisition.upgrade_queue),
            upgrade_sources: Arc::clone(&acquisition.upgrade_sources),
            action_journal: Arc::clone(&stores.library_action_journal),
            bad_copies: Arc::clone(&stores.bad_copies),
            rejected_peers: Arc::clone(&stores.rejected_peers),
            id_registry: Arc::clone(&stores.external_id_registry),
            song_finder: Arc::clone(&acquisition.song_finder),
            lyrics_service: Arc::clone(&lyrics.service),
            lyrics_choices: Arc::clone(&lyrics.choice_store),
            candidate_deps: Arc::clone(&tagging.candidate_deps),
            keeper: acquisition.library_ownership_keeper(),
        }));
        library_jobs
            .upgrade_worker
            .use_fix_observer(Arc::clone(&song_fix) as Arc<dyn FixJobObserver>);
        family_requests.service.use_fix_runner(fix_runner(&song_fix));
        // Synchronous tests build this state outside a runtime; they make no music writes.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (journal, _run_journal) = edit_journal(
                &config_dir,
                &own_library,
                settings.startup_mode().is_octo(),
                overrides.manage_library.clone(),
                runtime.clone(),
            );
            let _writes = own_library.install_write_hooks(WriteParts {
                journal,
                locks: file_locks(),
                streams: streams(),
                stream_wait: Duration::from_secs(10 * 60),
                cancel: lifetime.clone(),
                rescan: Arc::clone(&library_rescan),
                runtime,
            });
        }
        own_library.set_carry_wake(CarryWake::new());
        fill_own_library_api(&navidrome, &own_library, &accounts, &user_data, &settings);
        charts.warm.attach_accounts(Arc::clone(&accounts));
        imports
            .service
            .attach_own_library(Arc::clone(&own_library), Arc::clone(&settings));
        let library_server = crate::services::library_server::LibraryServer::new_with_external_ids(
            Arc::clone(&own_library),
            Arc::clone(&accounts),
            Arc::clone(&user_data),
            Arc::clone(&settings),
            Arc::clone(&stores.external_id_registry),
        );
        library_server.set_artist_images(crate::services::manage::artist_images::images_dir(&config_dir));
        library_server.set_converted_copies(Arc::clone(&stores.library_conversions));
        library_server.set_family_store(Arc::clone(&stores.family_store));
        follow_own_library(&radio.song_radio, &own_library);
        if let Some(hosts) = overrides.artist_info_hosts.clone() {
            use crate::services::library_server::artist_info::{ArtistInfoParts, ArtistInfoService};
            library_server.set_artist_info(ArtistInfoService::new(ArtistInfoParts {
                config_dir: config_dir.to_path_buf(),
                settings: Arc::clone(&settings),
                own_library: Arc::clone(&own_library),
                last_fm: Arc::clone(&integrations.last_fm),
                deezer: Arc::clone(&clients.deezer_metadata),
                music_brainz: Arc::clone(&clients.music_brainz),
                apple: Arc::clone(charts.top_songs.apple()),
                music_graph: Arc::clone(radio.music_graph.store()),
                hosts,
            }));
        }
        navidrome.subsonic_proxy.set_local_upstream(library_server);
        let backup_registry = Arc::new(BackupRegistry::with_defaults());
        {
            let lib = own_library.clone();
            let fallback_path = own_library.db_path();
            backup_registry.register_store(
                "library",
                crate::services::own_library::service::LIBRARY_DB,
                StoreSource::Live {
                    get_store: Arc::new(move || lib.live_store()),
                    fallback_path,
                },
            );
        }
        {
            let accts = accounts.clone();
            let fallback_path = accounts.db_path();
            backup_registry.register_store(
                "accounts",
                ACCOUNTS_DB,
                StoreSource::Live {
                    get_store: Arc::new(move || accts.live_store()),
                    fallback_path,
                },
            );
        }
        {
            let ud = user_data.clone();
            let fallback_path = user_data.db_path();
            backup_registry.register_store(
                "userdata",
                USERDATA_DB,
                StoreSource::Live {
                    get_store: Arc::new(move || ud.live_store()),
                    fallback_path,
                },
            );
        }
        #[cfg(test)]
        let backup_kdf = ScryptParams::FAST_TEST;
        #[cfg(not(test))]
        let backup_kdf = ScryptParams::PRODUCTION;
        let backup = BackupService::new_with(
            config_dir.to_path_buf(),
            settings.clone(),
            backup_registry,
            Clock::system(),
            backup_kdf,
            Arc::new(BackupSeams::default()),
        );
        acquisition.acquisition_tracker.use_stop(lifetime.clone());
        let manage = manage_service(
            &settings,
            &own_library,
            &accounts,
            &user_data,
            &navidrome.family_pool_service,
            &config_dir,
            overrides.manage_library.clone(),
            overrides.manage_clock.clone(),
        );
        let connect = Arc::new(crate::services::connect::ConnectHub::with_places(
            crate::services::connect::ConnectHub::max_streams_from_env(),
            crate::services::connect::MemoryPlaceStore::new(),
            crate::services::connect::wall_clock(),
        ));
        {
            let connect = Arc::clone(&connect);
            user_data.set_on_places_purge(Arc::new(move |user| connect.purge_user(user)));
        }
        if let Some(manage) = &manage {
            manage
                .engine
                .set_plan_sets(Arc::new(crate::services::manage::merge::file_set));
            manage.set_action_history(
                stores.library_action_journal.clone(),
                crate::services::manage::app_trash::shown_trash(&library_edits),
            );
        }
        let inner = AppInner {
            restart_tracker,
            settings,
            settings_writer,
            workers: Arc::new(WorkerSupervisor::new()),
            album_rule,
            edit_written: stores.edit_written.clone(),
            lyrics_choice_store: lyrics.choice_store,
            lyrics_service: lyrics.service,
            lyrics_choice_service: lyrics.choice_service,
            lyrics_sidecar_writer: lyrics.sidecar_writer,
            lyrics_undo_journal: lyrics.undo_journal,
            lyrics_library_store: lyrics_library.store,
            lyrics_library_worker: lyrics_library.worker,
            genre_backfill_store: genre_cover_jobs.genre_backfill_store,
            genre_backfill_journal: genre_cover_jobs.genre_backfill_journal,
            genre_backfill_worker: genre_cover_jobs.genre_backfill_worker,
            tidy_worker,
            album_cover_finder: genre_cover_jobs.album_cover_finder,
            cover_upgrade_store: genre_cover_jobs.cover_upgrade_store,
            cover_upgrade_journal: genre_cover_jobs.cover_upgrade_journal,
            cover_upgrade_worker: genre_cover_jobs.cover_upgrade_worker,
            explicit_backfill: genre_cover_jobs.explicit_backfill,
            update_host: Arc::new(UpdateHost::new(config_dir.join("update"), Clock::system())),
            places: Arc::new(PlaceIndex::new(config_dir.join("places.bin"))),
            manage,
            lifetime,
            download_history: stores.download_history,
            download_concurrency: stores.download_concurrency,
            download_picks: stores.download_picks,
            soulseek_holds: stores.soulseek_holds,
            stream_versions: Arc::new(StreamVersions::new(
                stores.you_tube_resolver.clone(),
                Clock::system(),
                ListCaps::default(),
            )),
            you_tube_resolver: stores.you_tube_resolver,
            external_id_registry: stores.external_id_registry,
            stream_size_warmer: stores.stream_size_warmer,
            held_files: std::sync::OnceLock::new(),
            list_changed: stores.list_changed.clone(),
            next_up_lists: Arc::new(crate::services::soulseek::next_up_lists::NextUpLists::new()),
            album_fill_ins: crate::services::metadata::AlbumFillIns::new(),
            outside_wait: crate::services::metadata::OutsideWait::new(),
            local_cover_cache: stores.local_cover_cache,
            radio_queues: stores.radio_queues,
            prefetch,
            preview_copies: stores.preview_copies,
            converted_copies: stores.converted_copies,
            seek_runs: Default::default(),
            connect,
            heard_samples: stores.heard_samples,
            own_library,
            backup,
            accounts,
            user_data,
            keep_ready,
            directory_browser: stores.directory_browser,
            browse_sessions: stores.browse_sessions,
            sign_in_throttle: admin_sign_in.throttle,
            lidarr_webhook_throttle: Arc::new(SignInThrottle::new()),
            admin_recovery_code: admin_sign_in.recovery_code,
            admin_role_check: admin_sign_in.role_check,
            anonymous_status: Default::default(),
            mornye_row: Default::default(),
            library_folder_check: stores.library_folder_check.clone(),
            rejected_peers: stores.rejected_peers,
            release_check: stores.release_check,
            http: navidrome.http,
            subsonic_proxy: navidrome.subsonic_proxy,
            navidrome_identity: navidrome.navidrome_identity,
            music_folder: navidrome.music_folder,
            placement_gate,
            gate_locks,
            root_spawner: gate_spawner,
            action_drivers,
            subsonic_discovery: Arc::new(SubsonicDiscoveryService::new()),
            credential_check: Arc::new(CredentialCheck::new()),
            request_identity: Arc::new(RequestIdentity::new()),
            search_song_order_cache: Arc::new(SearchSongOrderCache::new()),
            local_library: navidrome.local_library,
            navidrome_song_path_resolver: navidrome.navidrome_song_path_resolver,
            navidrome_playlist_api: navidrome.navidrome_playlist_api,
            library_snapshot,
            album_ownership,
            startup_validation: navidrome.startup_validation,
            deezer_rate_limiter: clients.deezer_rate_limiter,
            deezer_client: clients.deezer_client,
            deezer_reach,
            apple_catalog,
            deezer_metadata: clients.deezer_metadata,
            music_brainz: clients.music_brainz,
            acoust_id_rate_limiter: clients.acoust_id_rate_limiter,
            acoust_id: clients.acoust_id,
            itunes_cover_art: clients.itunes_cover_art,
            cover_art_aggregator: clients.cover_art_aggregator,
            cover_art_archive: clients.cover_art_archive,
            cover_art_service,
            ambient_palettes: Arc::new(crate::services::admin::AmbientPaletteService::new()),
            fetched_covers: Arc::new(crate::services::admin::FetchedCovers::new()),
            last_fm: integrations.last_fm,
            album_notes: Arc::new(crate::services::album_notes::AlbumNotes::new(&config_dir)),
            last_fm_scrobbles: integrations.last_fm_scrobbles,
            listen_brainz: integrations.listen_brainz,
            notifications: integrations.notifications,
            recent_scrobbles: integrations.recent_scrobbles,
            subsonic_response_builder: stores.subsonic_response_builder,
            soulseek_client: soulseek.client,
            soulseek_link: soulseek.link,
            soulseek_port_check: soulseek.port_check,
            soulseek_share_switch: soulseek.share_switch,
            soulseek_sharing: soulseek.sharing,
            music_metadata: soulseek.metadata,
            metadata_service,
            download_service: acquisition.download_service,
            lidarr_client: acquisition.lidarr_client,
            spotiflac: acquisition.spotiflac,
            lidarr_album_claims: acquisition.lidarr_album_claims,
            lidarr_import_handoff: acquisition.lidarr_import_handoff,
            lidarr_track_fetcher: acquisition.lidarr_track_fetcher,
            lidarr_hearts: acquisition.lidarr_hearts,
            track_acquisition_queue: acquisition.track_acquisition_queue,
            gate_parked_store: stores.gate_parked,
            album_walks: stores.album_walks,
            acquisition_activity: acquisition.acquisition_activity,
            acquisition_tracker: acquisition.acquisition_tracker,
            song_finder: acquisition.song_finder,
            star_on_arrival: acquisition.star_on_arrival,
            upgrade_queue: acquisition.upgrade_queue,
            upgrade_sources: acquisition.upgrade_sources,
            library_ownership: acquisition.library_ownership,
            heart_ownership: acquisition.heart_ownership,
            heart_acquisition_coordinator: acquisition.heart_acquisition_coordinator,
            external_search: acquisition.external_search,
            last_fm_radio_state: radio.state,
            last_fm_radio_refresh_queue: radio.refresh_queue,
            last_fm_radio_stream_sessions: radio.sessions,
            last_fm_radio_track_cache: radio.cache,
            last_fm_radio_recommendations: radio.recommendations,
            last_fm_radio_streams: radio.streams,
            last_fm_radio_warmup: radio.warmup,
            last_fm_radio_refresh_worker: radio.refresh_worker,
            radio_sources: radio.sources,
            music_graph: radio.music_graph,
            song_radio: radio.song_radio,
            radio_outcomes: radio.outcomes,
            sonic_store: radio.sonic_store,
            sonic_worker: radio.sonic_worker,
            generated_playlists: radio.generated_playlists,
            top_songs: charts.top_songs,
            chart_playlists: charts.playlists,
            library_matches: charts.library_matches,
            animated_art: charts.animated_art,
            sync_catalog,
            library_action_journal: stores.library_action_journal,
            tag_edit_journal: stores.tag_edit_journal,
            library_write_gate: stores.library_write_gate,
            library_action_quarantine: library_actions.quarantine,
            library_action_executor: library_actions.executor,
            library_action_rating_worker: library_actions.rating_worker,
            notice_queue: library_actions.notice_queue,
            loudness_meter: tagging.loudness_meter,
            audio_fingerprinter: tagging.audio_fingerprinter,
            spectrum_analyzer: tagging.spectrum_analyzer,
            release_identifier: tagging.release_identifier,
            tag_preview: tagging.tag_preview,
            download_verification: tagging.download_verification,
            download_cover_resolver: tagging.download_cover_resolver,
            upgrade_worker: library_jobs.upgrade_worker,
            quality_upgrade_store: stores.quality_upgrade_store,
            quality_upgrade_worker: library_jobs.quality_upgrade_worker,
            duplicate_scan_worker: library_jobs.duplicate_scan_worker,
            review_sweep_store: stores.review_sweep_store,
            identity_sweep_store: stores.identity_sweep_store,
            library_identity_sweep,
            library_review_sweep_worker: library_jobs.library_review_sweep_worker,
            library_youtube_check: library_jobs.library_youtube_check,
            fingerprint_sweep_verifier: library_jobs.fingerprint_sweep_verifier,
            library_rescan,
            library_edits,
            bad_copies: stores.bad_copies,
            song_fix,
            library_health,
            attention: Arc::new(crate::services::manage::attention::hub::AttentionHub::new()),
            imports: imports.service,
            family_vault: stores.family_vault,
            family_store: stores.family_store,
            family_requests: stores.family_requests,
            family_saved: stores.family_saved,
            family_playlists: stores.family_playlists,
            family_playlist_requests: Default::default(),
            held_playlists,
            playlist_folders: Arc::new(crate::services::playlists::PlaylistFolderStore::new(Some(
                config_dir.join("playlist-folders.json"),
            ))),
            family_pool: stores.family_pool,
            listening: stores.listening,
            navidrome_admin: family_navidrome.0,
            library_index: family_navidrome.1,
            library_scope: family_navidrome.2,
            family_credentials: family_edge.credentials,
            family_devices: family_edge.devices,
            family_bridge: family_edge.bridge,
            family_answer_rules: family_edge.answer_rules,
            family_audio: family_edge.audio,
            family: Arc::new(FamilyService::default()),
            family_pool_service: navidrome.family_pool_service.clone(),
            personal_library: navidrome.personal_library.clone(),
            family_write_gate: navidrome.family_write_gate.clone(),
            family_request_service: family_requests.service,
            wanted_wake: crate::services::manage::release_worker::ReleaseWake::new(),
            family_events: family_requests.events,
            crash_reports: Arc::new(crate::services::crash_reports::store::CrashStore::open(
                config_dir.join("crash-reports"),
                overrides.crash_clock.clone().unwrap_or_else(Clock::system),
            )),
            server_panics: Arc::new(crate::services::crash_reports::server_panic::ServerPanics::new(
                Arc::new(crate::services::crash_reports::server_panic::SlotTable::new()),
            )),
            log_file: parking_lot::RwLock::new(
                overrides
                    .log_file
                    .clone()
                    .unwrap_or_else(|| crate::logging::LogFile::at(config_dir.join("server.log"))),
            ),
            deploy: Arc::new(std::sync::OnceLock::new()),
            family_started: AtomicBool::new(false),
            library_index_started: AtomicBool::new(false),
        };
        inner.use_member_credentials();
        let state = AppState::over(inner);
        state.wire_family();
        state.wire_answers();
        state.wire_bpm();
        state.wire_crash_reports(false);
        crate::services::manage::wanted_live::wire(&state, false);
        (state, violation_guard)
    }
}

#[cfg(test)]
#[path = "app_octo_mode_tests.rs"]
mod octo_mode_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// The library sweep's verifier reads the take store of the state's own registry.
    #[test]
    fn the_library_sweep_reads_the_take_store_of_the_states_registry() {
        use octo_core::soulseek::{RoutingKind, SoulseekRouting};

        use crate::services::library::IReviewSweepVerifier;

        let dir = tempfile::tempdir().expect("a temp dir");
        let state = AppState::for_tests_with(
            AppSettings::default(),
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        let registry = &state.external_id_registry;
        let id = registry.register(SoulseekRouting {
            kind: RoutingKind::Song,
            artist: Some("Massive Attack".into()),
            title: Some("Teardrop".into()),
            isrc: Some("GBAAA9800001".into()),
            ..Default::default()
        });
        assert!(registry.mark_take(&id, "markedtake1", &["rec-teardrop".to_string()]));

        assert_eq!(
            state.fingerprint_sweep_verifier.marked_for(Some("GBAAA9800001")),
            vec!["markedtake1".to_string()]
        );
    }

    /// The library YouTube check's checker reads the takes of the state's own registry: its search
    /// is told to skip the video a take marks for the song's ISRC.
    #[tokio::test]
    async fn the_library_youtube_check_reads_the_marks_of_the_states_registry() {
        use octo_core::models::domain::Song;
        use octo_core::soulseek::{RoutingKind, SoulseekRouting};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let shim = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ytm/search"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"tracks":[]}"#))
            .mount(&shim)
            .await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&shim)
            .await;
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = AppState::for_tests_with(
            AppSettings::default(),
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                raw_settings: vec![("YouTube:ShimUrl".into(), shim.uri())],
                ..Default::default()
            },
        );
        let registry = &state.external_id_registry;
        let id = registry.register(SoulseekRouting {
            kind: RoutingKind::Song,
            artist: Some("Massive Attack".into()),
            title: Some("Teardrop".into()),
            isrc: Some("GBAAA9800001".into()),
            ..Default::default()
        });
        assert!(registry.mark_take(&id, "markedtake1", &["rec-teardrop".to_string()]));
        let song = Song {
            artist: "Massive Attack".into(),
            title: "Teardrop".into(),
            isrc: Some("GBAAA9800001".into()),
            ..Default::default()
        };

        state
            .library_youtube_check
            .checker()
            .check(&dir.path().join("Teardrop.flac"), &song)
            .await;

        let searched: Vec<String> = shim
            .received_requests()
            .await
            .expect("recorded")
            .iter()
            .filter(|r| r.url.path() == "/search")
            .map(|r| r.url.query().unwrap_or("").to_string())
            .collect();
        assert_eq!(searched.len(), 1, "{searched:?}");
        assert!(searched[0].contains("skip=markedtake1"), "{searched:?}");
    }

    /// Every hook the answers read is set on a built state: a hook left unset makes a part of the
    /// answers silently read nothing.
    #[test]
    fn the_answers_are_wired_with_every_hook() {
        let state = AppState::for_tests(AppSettings::default());
        assert!(state.music_metadata.has_warmer(), "the metadata service's warmer");
        assert!(state.prefetch.has_next_up_lists(), "the opened lists");
        assert!(state.prefetch.store().has_on_changed(), "the copies' stamp");
        assert!(
            state.download_service.has_library_sources(),
            "the library the download joins a single to"
        );
        assert!(
            state.download_verification.has_length_catalog(),
            "the heart gate's catalog"
        );
        assert!(
            state.download_verification.has_resolver(),
            "the heart gate's shim"
        );
        assert!(state.generated_playlists.has_late_draw(), "the kept draws' stamp");
        assert!(
            state.generated_playlists.has_draws_saved(),
            "the kept draws' stamps written"
        );
        assert!(
            state.local_library.has_mapping_paths(),
            "the held files' tag lengths"
        );
        // The download service holds the warmer's flights: the warmer, the download service and
        // this read.
        assert!(
            Arc::strong_count(&state.stream_size_warmer.flights()) >= 3,
            "the play's pick registers its flights"
        );
    }

    /// The state a server builds, with its config folder at `config` in place of `/app/config`.
    fn built_in(config: &Path) -> AppState {
        AppState::build(SettingsStore::from_env(
            Vec::new(),
            Some(config.join("settings.json")),
        ))
    }

    /// The restart tracker is built with the state, so it holds the values the process started
    /// with; a later change shows as pending.
    #[tokio::test]
    async fn the_restart_tracker_snapshots_the_settings_the_state_was_built_with() {
        let env = vec![("Subsonic__Url".to_string(), "http://navidrome:4533".to_string())];
        let config = tempfile::tempdir().expect("a temp dir");
        let settings_path = config.path().join("settings.json");
        let store = SettingsStore::from_env(env, Some(settings_path.clone()));
        let state = AppState::build(store);
        assert!(state.restart_tracker.pending(&*state.settings).is_empty());
        state
            .settings
            .set_raw("Subsonic:Url", Some("http://elsewhere:4533"));
        assert_eq!(
            state.restart_tracker.pending(&*state.settings),
            vec!["Subsonic:Url".to_string()]
        );
        assert_eq!(state.settings_writer.file_path(), settings_path);
    }

    /// The iTunes matches are flushed by a worker, and the Deezer metadata service and cover
    /// lookup share one client, and so one budget.
    #[tokio::test]
    async fn the_metadata_clients_share_one_deezer_budget() {
        let config = tempfile::tempdir().expect("a temp dir");
        let state = built_in(config.path());
        assert!(
            state
                .workers
                .status()
                .iter()
                .any(|w| w.name == "ITunesCoverArtLookup")
        );
        // The Last.fm key probe runs, and it shares one record with the Last.fm reads.
        assert!(state.workers.status().iter().any(|w| w.name == "LastFmKeyProbe"));
        // The AcoustID account link's worker runs on a built server, and never in a test state,
        // which must not ask AcoustID on a timer.
        assert!(
            state
                .workers
                .status()
                .iter()
                .any(|w| w.name == "AcoustIdLinkPoller")
        );
        let test_state = AppState::for_tests(AppSettings::default());
        assert!(
            !test_state
                .workers
                .status()
                .iter()
                .any(|w| w.name == "AcoustIdLinkPoller")
        );
        assert!(Arc::ptr_eq(
            state.deezer_client.limiter(),
            &state.deezer_rate_limiter
        ));
    }

    /// The trash is emptied by its retention setting on every server: its sweep is registered with
    /// library actions off, and a test state, which must never delete trash on a timer, has none.
    #[tokio::test]
    async fn the_trash_is_swept_on_every_server_and_never_by_a_test_state() {
        let config = tempfile::tempdir().expect("a temp dir");
        let state = built_in(config.path());
        assert!(
            !state.settings.current().library_actions.enabled,
            "library actions are off"
        );
        assert!(state.workers.status().iter().any(|w| w.name == "QuarantineSweep"));
        let harness = AppState::for_tests(AppSettings::default());
        assert!(
            !harness
                .workers
                .status()
                .iter()
                .any(|w| w.name == "QuarantineSweep")
        );
    }

    /// A held file no hold names (a hold that ended before its files went) is gone once the state
    /// is built, before any worker runs, when a live hold carries the folder's marker token; the
    /// live hold's file stays.
    #[tokio::test]
    async fn held_files_no_hold_names_go_while_the_state_is_built() {
        let config = tempfile::tempdir().expect("a temp dir");
        let folder = crate::services::common::soulseek_hold_store::held_root(&config.path().join("music"))
            .join("Track_soulseek_x");
        std::fs::create_dir_all(&folder).expect("made");
        let live = folder.join("live.flac");
        std::fs::write(&live, b"x").expect("written");
        let holds = SoulseekHoldStore::new(Some(config.path().join("soulseek-holds.json")));
        holds.hold(crate::services::common::HeldAcquisition {
            kind: crate::services::common::HeldKind::Track,
            provider: "soulseek".into(),
            external_id: "x".into(),
            held_files: vec![live.to_string_lossy().into_owned()],
            ..Default::default()
        });
        holds.stamps_done().await;
        holds.stamp_now();
        drop(holds);
        let stray = folder.join("stray.flac");
        std::fs::write(&stray, b"x").expect("written");
        let _state = AppState::for_tests_with(
            AppSettings::default(),
            TestServices {
                config_dir: Some(config.path().to_path_buf()),
                ..Default::default()
            },
        );
        assert!(!stray.exists());
        assert!(live.is_file(), "the live hold names it");
    }

    /// The sinks in send order, ntfy then Discord, and nothing from the notification, Last.fm or
    /// ListenBrainz services sent anywhere with the default settings.
    #[tokio::test]
    async fn the_notification_sinks_and_scrobblers_send_nothing_by_default() {
        let state = AppState::for_tests(AppSettings::default());
        let results = state.notifications.send_test().await;
        let sinks: Vec<(&str, bool)> = results.iter().map(|r| (r.sink.as_str(), r.configured)).collect();
        assert_eq!(sinks, [("ntfy", false), ("discord", false)]);
        assert!(!state.last_fm.has_api_key());
        assert!(!state.last_fm_scrobbles.is_ready());
        assert!(!state.listen_brainz.is_enabled_for("alice"));
        assert!(
            state
                .recent_scrobbles
                .first_report("alice", "1", None, chrono::Utc::now())
        );
    }

    #[tokio::test]
    async fn the_store_flushers_and_the_release_check_run_as_workers() {
        let config = tempfile::tempdir().expect("a temp dir");
        let state = built_in(config.path());
        let names: Vec<String> = state.workers.status().into_iter().map(|s| s.name).collect();
        for name in [
            "ExternalIdRegistry",
            "RejectedPeerRegistry",
            "ReleaseCheck",
            "LyricsSidecarWriter",
            "LyricsLibraryStore",
            "LyricsLibraryWorker",
        ] {
            assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
        }
        assert!(
            AppState::for_tests(AppSettings::default())
                .workers
                .status()
                .is_empty()
        );
    }

    /// The acquisition pipeline: its background services run as workers, the activity
    /// sees the download service, and StarOnArrival is already listening to the tracker.
    #[tokio::test]
    async fn the_acquisition_pipeline_is_wired_with_its_workers() {
        let config = tempfile::tempdir().expect("a temp dir");
        let state = built_in(config.path());
        let names: Vec<String> = state.workers.status().into_iter().map(|s| s.name).collect();
        for name in [
            "AcquisitionWorker",
            "SoulseekHoldResumer",
            "ShimRechecks",
            "CacheCleanupService",
            "PrefetchService",
            "MornyeLeftPassJobs",
            "LidarrFiles",
        ] {
            assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
        }

        let state = AppState::for_tests(AppSettings::default());
        use crate::services::common::IAcquisitionActivity;
        assert!(!state.acquisition_activity.is_busy());
        state
            .acquisition_tracker
            .begin("soulseek", "abc", None, Some("alice"), None, None, None);
        assert_eq!(state.acquisition_tracker.for_user("alice").len(), 1);
        assert_eq!(state.star_on_arrival.held(), 0);
        assert!(state.local_library.parse_song_id("ext-deezer-1").0);
    }

    /// SoulseekClient reads its settings once: the address it started with stays, and the
    /// metadata service shares the registry the stores hold.
    #[tokio::test]
    async fn the_soulseek_client_keeps_the_address_it_started_with() {
        use crate::services::i_music_metadata_service::IMusicMetadataService;
        use octo_core::settings::SoulseekSettings;

        let state = AppState::for_tests(AppSettings {
            soulseek: SoulseekSettings {
                base_url: Some("http://slskd:5030/".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        state.settings.set(AppSettings::default());
        assert_eq!(state.soulseek_client.base_url(), "http://slskd:5030");

        let songs = state
            .music_metadata
            .search_songs_by_artist_title("Justice", "Genesis", 1, None, None)
            .await;
        assert!(state.external_id_registry.lookup(&songs[0].id).is_some());
    }

    /// Lidarr: the client reads the live settings, so with none saved nothing is asked and
    /// the track fetcher refuses before any lookup.
    #[tokio::test]
    async fn the_lidarr_services_refuse_until_lidarr_is_set_up() {
        use crate::services::lidarr::{LidarrError, LidarrTrackRequest};

        let state = AppState::for_tests(AppSettings::default());
        assert!(!state.lidarr_client.is_reachable().await);
        let request = LidarrTrackRequest {
            artist: "Massive Attack".into(),
            title: "Teardrop".into(),
            album: None,
            duration_seconds: None,
            lossless_only: true,
            original_path: None,
            release: None,
            step: None,
            song: None,
            recordings: Vec::new(),
        };
        let refused = state
            .lidarr_track_fetcher
            .fetch(&request, "/nonexistent", &CancellationToken::new())
            .await;
        assert!(
            matches!(refused, Err(LidarrError::InvalidOperation(_))),
            "{refused:?}"
        );
        assert!(!state.lidarr_album_claims.upgrade_busy("anything"));
        assert!(state.lidarr_import_handoff.take("anything").is_none());
    }

    /// Last.fm radio: the warmup and the refresh worker run as workers, the refresh worker
    /// hands its rebuilds to the warmup, and the stores share the external id registry.
    #[tokio::test]
    async fn the_radio_is_wired_with_its_workers() {
        let config = tempfile::tempdir().expect("a temp dir");
        let state = built_in(config.path());
        let names: Vec<String> = state.workers.status().into_iter().map(|s| s.name).collect();
        for name in [
            "LastFmRadioWarmupService",
            "LastFmRadioRefreshWorker",
            "SonicAnalysisWorker",
            "TransitionBpmBackfill",
            "RadioOutcomeStore",
            "OpenMusicGraphUpdater",
        ] {
            assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
        }

        let state = AppState::for_tests(AppSettings::default());
        assert!(state.last_fm_radio_state.known_users().is_empty());
        assert!(state.last_fm_radio_refresh_queue.enqueue("alice", None));
        assert!(state.last_fm_radio_warmup.queue_user("alice"));
        assert!(!state.last_fm_radio_warmup.queue_user("ALICE"));
        assert!(
            state
                .last_fm_radio_state
                .path()
                .ends_with("lastfm-radio-state.json")
        );
        assert!(state.generated_playlists.find("alice", "og1").is_none());
        // Radio's other state files sit beside the radio state, and every source has a weight.
        assert!(state.radio_outcomes.path().ends_with("radio-outcomes.json"));
        assert!(state.sonic_store.path().ends_with("sonic-features.json"));
        assert!(state.sonic_worker.transitions().stamps_ids());
        assert_eq!(state.sonic_worker.status().state, "Waiting");
        assert_eq!(state.radio_sources.weights(None, false).len(), 6);
        let token = state
            .last_fm_radio_stream_sessions
            .issue("alice", "or1", [("u", "alice")], None);
        let session = state.last_fm_radio_stream_sessions.get(&token, None).unwrap();
        assert!(state.last_fm_radio_streams.resolve(&session).is_none());
    }

    /// A library song's new tempo moves the `changed` of a list that holds it.
    #[test]
    fn a_songs_new_tempo_moves_the_lists_that_hold_it() {
        let state = AppState::for_tests(AppSettings::default());
        let own = chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).expect("the epoch");
        let songs = ["nd-1".to_string()];
        // The first serve of this state's rule fingerprint (`rows=153;..`) stamps the rule; a list
        // with nothing else to move it serves exactly that.
        let rule_at = state.list_changed_at("alex", "l-0", own, &[]);
        assert_eq!(state.list_changed_at("alex", "l-1", own, &songs), rule_at);
        let store = state.sonic_worker.transitions();
        store.set_current_version(1);
        let profile = serde_json::json!({ "version": 1, "tempo": { "bpm": 120.0, "trusted": true } });
        assert!(store.put("nd-1", "1:1", None, &profile));
        let at = store.bpm_at("nd-1").expect("a tempo time");
        // The song's tempo stamp is read through the hook: the list serves the later of the two.
        assert_eq!(state.list_changed_at("alex", "l-1", own, &songs), rule_at.max(at));
        // A list without the song is not moved by it.
        assert_eq!(state.list_changed_at("alex", "l-0", own, &[]), rule_at);
    }

    /// The sync catalog is one shared instance; nothing is built or pinned until a walk asks.
    #[test]
    fn the_sync_catalog_is_a_singleton_with_nothing_built() {
        use crate::services::subsonic::SyncCatalogKind;
        let state = AppState::for_tests(AppSettings::default());
        assert!(state.sync_catalog.try_get_song("alice", "ph-1").is_none());
        assert!(
            state
                .sync_catalog
                .pinned_catalog("alice", SyncCatalogKind::Song)
                .is_none()
        );
    }

    /// Library actions: the action workers run, the journal uses its dedicated flusher thread
    /// rather than a supervisor task, the journal sits beside settings.json, and the Lidarr heart
    /// shares it.
    #[tokio::test]
    async fn library_actions_are_wired_with_their_workers() {
        let config = tempfile::tempdir().expect("a temp dir");
        let state = built_in(config.path());
        let names: Vec<String> = state.workers.status().into_iter().map(|s| s.name).collect();
        assert!(
            !names.iter().any(|n| n == "LibraryActionJournal"),
            "journal flusher runs on its own thread, not WorkerSupervisor: {names:?}"
        );
        for name in [
            "EditWrittenStore",
            "LibraryActionPlaylistWorker",
            "LibraryActionRatingWorker",
            "AlbumRuleBootRead",
        ] {
            assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
        }
        // The handler tests' app reads no setting at boot.
        let harness = AppState::for_tests(AppSettings::default());
        let harnessed: Vec<String> = harness.workers.status().into_iter().map(|s| s.name).collect();
        assert!(
            !harnessed.iter().any(|n| n == "AlbumRuleBootRead"),
            "{harnessed:?}"
        );

        let state = AppState::for_tests(AppSettings::default());
        assert!(
            state
                .library_action_journal
                .path()
                .is_some_and(|p| p.ends_with("library-actions.json"))
        );
        assert!(Arc::ptr_eq(
            state.library_action_executor.journal(),
            &state.library_action_journal
        ));
        let off = state
            .library_action_executor
            .apply_app(crate::services::library::LibraryActionRequest::app(
                octo_core::settings::LibraryAction::Delete,
                "nd-1",
                "alice",
            ))
            .await
            .expect("an outcome");
        assert_eq!(off.detail.as_deref(), Some("Library actions are off."));
        assert_eq!(state.library_action_rating_worker.pending(), 0);
        assert!(!state.upgrade_sources.ready());
    }

    /// A state that is dropped takes its services with it. One kept alive by a loop of strong holds
    /// keeps its threads and the runtime it was built on, and so their open files, for good.
    #[test]
    fn a_dropped_state_leaves_no_service_behind() {
        use octo_core::settings::ServerMode;

        fn holders<T: ?Sized + Send + Sync + 'static>(service: &Arc<T>) -> Box<dyn Fn() -> usize> {
            let service = Arc::downgrade(service);
            Box::new(move || service.strong_count())
        }

        macro_rules! services_of {
            ($state:expr, $($service:ident)+) => {
                vec![$((stringify!($service), holders(&$state.$service))),+]
            };
        }

        let mut left: Vec<String> = Vec::new();
        for mode in [ServerMode::Navidrome, ServerMode::Octo] {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime");
            let services = runtime.block_on(async {
                let mut settings = AppSettings::default();
                settings.server.mode = mode;
                let state = AppState::for_tests(settings);
                services_of!(
                    state,
                    settings own_library placement_gate accounts user_data action_drivers
                    library_action_executor library_action_journal library_identity_sweep library_edits
                    library_health local_library library_index family_pool_service family_request_service
                    song_fix external_id_registry download_service lidarr_track_fetcher lidarr_hearts
                    track_acquisition_queue heart_acquisition_coordinator upgrade_queue upgrade_worker
                    song_finder imports prefetch music_metadata library_snapshot edit_written
                    album_rule library_rescan attention song_radio generated_playlists last_fm_radio_state
                )
            });
            drop(runtime);
            left.extend(
                services
                    .iter()
                    .filter(|(_, holders)| holders() > 0)
                    .map(|(name, holders)| format!("{mode:?} {name} ({})", holders())),
            );
        }
        assert!(left.is_empty(), "still held: {left:?}");
    }

    /// The genre backfill and the cover upgrade: their stores flush and their workers run
    /// as workers, and the handler-test state keeps their runs in memory.
    #[tokio::test]
    async fn the_genre_backfill_and_the_cover_upgrade_are_wired_with_their_workers() {
        let config = tempfile::tempdir().expect("a temp dir");
        let state = built_in(config.path());
        let names: Vec<String> = state.workers.status().into_iter().map(|s| s.name).collect();
        for name in [
            "GenreBackfillStore",
            "GenreBackfillWorker",
            "CoverUpgradeStore",
            "CoverUpgradeWorker",
        ] {
            assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
        }

        let state = AppState::for_tests(AppSettings::default());
        assert!(!state.genre_backfill_worker.is_running());
        assert!(!state.genre_backfill_worker.journal().exists());
        assert!(!state.cover_upgrade_worker.is_busy());
        assert!(!state.cover_upgrade_worker.can_undo());
        assert_eq!(
            state.cover_upgrade_worker.current().status,
            crate::services::cover_art::CoverUpgradeStatus::Idle
        );
    }

    /// The queues and sweeps: the stores sit beside settings.json, their flushers and the five
    /// background services run as workers, and the queues are the ones library actions and
    /// hearts already use.
    #[tokio::test]
    async fn the_queues_and_sweeps_are_wired_with_their_workers() {
        let config = tempfile::tempdir().expect("a temp dir");
        let state = built_in(config.path());
        let names: Vec<String> = state.workers.status().into_iter().map(|s| s.name).collect();
        for name in [
            "NoticeQueue",
            "ReviewSweepStore",
            "NoticePlaylistWorker",
            "DuplicateScanWorker",
            "UpgradeWorker",
            "QualityUpgradeWorker",
            "LibraryReviewSweepWorker",
            "YoutubeCheckStore",
            "LibraryYoutubeCheck",
            "IdentitySweepStore",
            "LibraryIdentitySweep",
        ] {
            assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
        }

        let state = AppState::for_tests(AppSettings::default());
        assert!(
            state
                .notice_queue
                .path()
                .is_some_and(|p| p.ends_with("notice-queue.json"))
        );
        assert!(
            state
                .upgrade_queue
                .path()
                .is_some_and(|p| p.ends_with("upgrades.json"))
        );
        assert!(
            state
                .review_sweep_store
                .path()
                .is_some_and(|p| p.ends_with("review-sweep.json"))
        );
        assert!(
            state
                .identity_sweep_store
                .path()
                .is_some_and(|p| p.ends_with("identity-sweep.json"))
        );
        assert!(state.upgrade_queue.snapshot().is_empty());
        assert_eq!(
            state.quality_upgrade_worker.tick().await,
            crate::services::library::quality_upgrade_worker::Tick::Off
        );
        assert_eq!(state.library_review_sweep_worker.status().state, "Off");
        // The one-time YouTube check waits for a person to start it.
        assert_eq!(state.library_youtube_check.status().state, "Idle");
        assert!(!state.library_youtube_check.store().read(|s| s.running));
        assert!(state.duplicate_scan_worker.last_result().is_none());
        // The verification service is set, but with no AcoustID key the sweep is not set up.
        use crate::services::library::IReviewSweepVerifier;
        assert!(!state.fingerprint_sweep_verifier.is_ready());
        assert_eq!(state.upgrade_worker.running(), 0);
    }

    /// The production build hands the own library's one-time `missing_kind` fill the real trash
    /// notes; the test build leaves that first-set-wins slot to the test.
    #[tokio::test]
    async fn the_production_build_wires_the_trash_notes_and_the_test_build_leaves_them() {
        let config = tempfile::tempdir().expect("a temp dir");
        let state = built_in(config.path());
        assert!(
            state.own_library.has_trash_notes(),
            "the one-time missing kind fill reads the real trash notes"
        );
        assert!(
            !AppState::for_tests(AppSettings::default())
                .own_library
                .has_trash_notes(),
            "a test state leaves the slot for its test"
        );
    }

    /// A download Octo kept on its sound alone is told to the review sweep, which re-checks Octo's
    /// downloads once an account is connected.
    #[tokio::test]
    async fn a_download_kept_on_its_sound_alone_reaches_the_review_sweep() {
        let state = AppState::for_tests(AppSettings::default());
        assert!(!state.library_review_sweep_worker.keyless_landed());
        state.download_verification.note_keyless_landed();
        assert!(state.library_review_sweep_worker.keyless_landed());
    }

    /// With Family off nothing of it runs: no worker, no key file, no family file written.
    #[tokio::test]
    async fn family_off_starts_nothing() {
        let config = tempfile::tempdir().expect("a temp dir");
        let state = built_in(config.path());
        let names: Vec<String> = state.workers.status().into_iter().map(|s| s.name).collect();
        assert!(!names.iter().any(|n| n == "FamilyStore"), "{names:?}");

        let dir = tempfile::tempdir().expect("a temp dir");
        let state = AppState::for_tests_with(
            AppSettings::default(),
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        state.start_family();
        assert!(state.workers.status().is_empty());
        assert!(!state.family_vault.has_key());
        assert!(!dir.path().join("family.key").exists());
        assert!(!dir.path().join("family.json").exists());
    }

    /// Turning Family on makes the key, the store's flush worker and the library index worker, once.
    #[test]
    fn family_on_makes_the_key_and_the_flush_worker_once() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let mut settings = AppSettings::default();
        settings.family.enabled = true;
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        state.start_family();
        state.start_family();
        let flushers = state
            .workers
            .status()
            .into_iter()
            .filter(|s| s.name == "FamilyStore")
            .count();
        assert_eq!(flushers, 1);
        let sweepers = state
            .workers
            .status()
            .into_iter()
            .filter(|s| s.name == "FamilyHandover")
            .count();
        assert_eq!(sweepers, 1, "hand-overs are swept once Family is on");
        let indexes = state
            .workers
            .status()
            .into_iter()
            .filter(|s| s.name == "LibraryIndex")
            .count();
        assert_eq!(indexes, 1);
        assert!(state.family_vault.has_key());
        assert_eq!(
            std::fs::read(dir.path().join("family.key")).expect("made").len(),
            64
        );
        let sealed = state.family_vault.seal("hidden").expect("a key");
        assert_eq!(state.family_vault.open_sealed(&sealed).as_deref(), Some("hidden"));
    }

    fn worker_count(state: &AppState, name: &str) -> usize {
        state
            .workers
            .status()
            .into_iter()
            .filter(|s| s.name == name)
            .count()
    }

    /// Family turned on by editing `settings.json` (read again by the settings watcher) starts
    /// its work as the Family page's switch does.
    #[tokio::test]
    async fn family_turned_on_in_the_settings_file_starts_its_work() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = AppState::for_tests_with(
            AppSettings::default(),
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        let watching = tokio::spawn(watch_for_family(state.downgrade(), CancellationToken::new()));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(worker_count(&state, "FamilyStore"), 0);
        let mut on = state.settings.current().as_ref().clone();
        on.family.enabled = true;
        state.settings.set(on);
        tokio::time::timeout(Duration::from_secs(2), watching)
            .await
            .expect("the watch ends")
            .expect("joins")
            .expect("ok");
        assert_eq!(worker_count(&state, "FamilyStore"), 1);
        assert_eq!(worker_count(&state, "LibraryIndex"), 1);
        assert_eq!(worker_count(&state, "FamilyWork"), 1);
        assert!(state.family_vault.has_key());
    }

    /// With Family off, members' libraries kept from a time it was on keep the library index
    /// read, and Family being turned on is watched for.
    #[test]
    fn family_off_with_members_libraries_reads_the_index_and_watches_the_switch() {
        let state = AppState::for_tests(AppSettings::default());
        state.watch_family_switch();
        assert_eq!(worker_count(&state, "LibraryIndex"), 0, "nobody has a library");
        assert_eq!(worker_count(&state, "FamilySwitch"), 1);

        let state = AppState::for_tests(AppSettings::default());
        state
            .family_store
            .upsert_member(crate::services::family::test_support::member(
                "alex",
                octo_core::family::abilities::Preset::Member,
                3,
            ));
        state.watch_family_switch();
        assert_eq!(worker_count(&state, "LibraryIndex"), 1);
        state.start_library_index();
        assert_eq!(worker_count(&state, "LibraryIndex"), 1, "read once");
    }

    #[test]
    fn stop_application_cancels_the_lifetime() {
        let state = AppState::for_tests(AppSettings::default());
        assert!(!state.lifetime.is_cancelled());
        state.stop_application();
        assert!(state.lifetime.is_cancelled());
    }

    /// A download question saved before questions said whether they went to someone who asked is
    /// marked when the state is built, from the download log entry written by the time it was
    /// asked: a later download of the same file, which named nobody, never settles it.
    #[test]
    fn old_download_questions_are_marked_from_the_download_log_at_startup() {
        use chrono::{TimeDelta, Utc};
        use octo_core::fingerprint::{InconclusiveReason, VerificationResult};
        use octo_core::models::domain::Song;
        use octo_core::models::download::DownloadHistoryEntry;
        use octo_core::settings::NoticeKind;

        use crate::services::library::NoticeQueue;
        use crate::services::local::DownloadHistoryService;

        let dir = tempfile::tempdir().expect("a temp dir");
        let saved = NoticeQueue::with_path(Some(dir.path().join("notice-queue.json")));
        let unsure = VerificationResult {
            reason: InconclusiveReason::NoEntry,
            ..Default::default()
        };
        assert!(saved.add_review("alice", "/music/a.flac", &Song::default(), &unsure));
        assert!(saved.flush());
        drop(saved);
        let history = DownloadHistoryService::new(dir.path().join("downloads-history.json"));
        let logged = |askers: Option<Vec<String>>, written: chrono::DateTime<Utc>| DownloadHistoryEntry {
            path: "/music/a.flac".into(),
            requested_by: askers,
            downloaded_at: written.to_rfc3339(),
            ..Default::default()
        };
        history.record(logged(
            Some(vec!["alice".into()]),
            Utc::now() - TimeDelta::hours(1),
        ));
        history.record(logged(None, Utc::now() + TimeDelta::hours(1)));
        drop(history);

        let state = AppState::for_tests_with(
            AppSettings::default(),
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        let questions = state.notice_queue.for_user("alice", NoticeKind::Review);
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].asker, Some(true));
    }
}
