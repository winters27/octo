//! The download pipeline every source shares.
//!
//! The shared machinery is [`BaseDownloadService`], and the source-specific parts (Soulseek's
//! download service, for one) are the [`DownloadBackend`] trait it calls back into. A backend
//! gets the base on every call, so it reaches the shared members (`download_path`, `track`,
//! `notifications`, `services`, ...). `BaseDownloadService` implements [`IDownloadService`].
//!
//! The optional services a backend can reach are the fields of [`DownloadServices`], each `None`
//! when the host has no such service.
//!
//! The pipeline is split by topic: this module holds the download, the album walk and the
//! bookkeeping; `placement` where a file goes; `tagging` what it is and what is written to it.

mod library_sibling;
mod placement;
mod tagging;

#[cfg(test)]
mod test_support;

#[cfg(test)]
#[path = "placement_tests.rs"]
mod placement_tests;

#[cfg(test)]
#[path = "placement_layout_tests.rs"]
mod placement_layout_tests;

#[cfg(test)]
#[path = "tagging_tests.rs"]
mod tagging_tests;

#[cfg(test)]
#[path = "ownership_tests.rs"]
mod ownership_tests;

#[cfg(test)]
#[path = "parallel_lock_split_tests.rs"]
mod parallel_lock_split_tests;

#[cfg(test)]
#[path = "family_tests.rs"]
mod family_tests;

#[cfg(test)]
#[path = "prefetch_tests.rs"]
mod prefetch_tests;

#[cfg(test)]
#[path = "expectation_tests.rs"]
mod expectation_tests;

#[cfg(test)]
#[path = "playlists_lock_tests.rs"]
mod playlists_lock_tests;

#[cfg(test)]
#[path = "names_tests.rs"]
mod names_tests;

#[cfg(test)]
#[path = "download_sibling_tests.rs"]
mod download_sibling_tests;

#[cfg(test)]
#[path = "records_tests.rs"]
mod records_tests;

#[cfg(test)]
#[path = "record_wait_tests.rs"]
mod record_wait_tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt, TryStreamExt};
use octo_core::common::layout::Field;
use octo_core::common::{LayoutKind, PathHelper, SongIdentity, TagSnapshot, dotnet};
use octo_core::fingerprint::VerificationResult;
use octo_core::fingerprint::heart_gate::{
    AcquisitionOrigin, ExpectedSeconds, HeardSource, HeartGate, WaitingFor,
};
use octo_core::fingerprint::verification::RecordingProof;
use octo_core::models::domain::{Album, Song};
use octo_core::models::download::{AcquisitionHeard, DownloadHistoryEntry, DownloadInfo, DownloadStatus};
use octo_core::notifications::{NotificationEvent, NotificationEventType};
use octo_core::settings::{
    DownloadMode, DownloadSource, LibraryAction, SettingsStore, SoulseekSettings, StorageMode,
    SubsonicSettings,
};
use octo_core::soulseek::SoulseekRouting;
use octo_core::tagging::{AlbumTagContext, ReleaseIdentifier};
use octo_media::audio::{ILoudnessMeter, Loudness};
use octo_media::tags::TagWriterExtras;
use parking_lot::Mutex;
use tokio::sync::{Semaphore, SemaphorePermit, watch};
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::services::common::acquisition_tracker::{acquisition_event_kinds, key_of};
use crate::services::common::expected_length::{
    DownloadAsk, ExpectedOutcome, LengthCatalog, as_i32, asks_bulk_first, expected_for, settle_gates,
};
use crate::services::common::heart_acquisition_coordinator::waiting_line;
use crate::services::common::recent_placements::PlacedScope;
use crate::services::common::shown_names;
use crate::services::common::{
    AcquisitionHeld, AcquisitionPlace, AcquisitionState, AcquisitionTracker, AlbumGates, DownloadArrivals,
    DownloadConcurrency, DownloadPicks, GateLedger, LosslessMember, SharedWanted, SoundDeny, acquisition_key,
};
use crate::services::cover_art::DownloadCoverResolver;
use crate::services::family::FamilyPlacement;
use crate::services::fingerprint::MusicBrainzClient;
use crate::services::i_download_service::{
    Ahead, AudioStream, DirectStreamInfo, IDownloadService, StreamPlay,
};
use crate::services::i_music_metadata_service::IMusicMetadataService;
use crate::services::last_fm::LastFmService;
use crate::services::library::library_action_policy::{LibraryActionPolicy, RunCaller};
use crate::services::library::library_write_gate::LibraryWriteGate;
use crate::services::library::{
    LibraryActionJournal, LibraryOwnership, OwnedCopy, OwnedDecision, ReplacementHandoff,
    ReplacementRejectedException, UpgradeAsk, UpgradeQueue, UpgradeSources,
};
use crate::services::local::{DownloadHistoryService, ILocalLibraryService, KeptHeart};
use crate::services::lyrics::LyricsSidecarWriter;
use crate::services::metadata::DeezerMetadataService;
use crate::services::notifications::NotificationService;
use crate::services::prefetch::{AheadSidecar, PrefetchedFiles, write_sidecar};
use crate::services::subsonic::NavidromeIdentityService;

pub(crate) use placement::{Filed, PLACEMENT, choose_loose, file_values, mapping_at, values_from_tags};
pub use placement::{LayoutChoice, Placement, Placing};
pub use tagging::{CatalogBlanks, MeterPreview};

/// The name a download was asked for under, captured before anything corrects it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RequestedIdentity {
    pub artist: String,
    pub title: String,
    pub album: String,
    pub track: Option<i32>,
    /// For a download asked for with no album: the release group's id and title its ISRC
    /// picked, set once the pick has finished.
    pub album_pick: Arc<OnceLock<(String, String)>>,
    /// The download's layout and root, read once before identify.
    pub placing: Arc<OnceLock<Placing>>,
    /// The id the download was asked for by (the backend's own track id); empty when unknown.
    pub track_id: String,
}

impl RequestedIdentity {
    pub fn new(artist: &str, title: &str, album: &str, track: Option<i32>) -> Self {
        Self {
            artist: artist.to_string(),
            title: title.to_string(),
            album: album.to_string(),
            track,
            album_pick: Arc::default(),
            placing: Arc::default(),
            track_id: String::new(),
        }
    }
}

/// A download's file was not on disk (from `ensure_on_disk`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct FileNotFoundException {
    pub message: String,
    pub path: Option<String>,
}

/// The caller's token was canceled while the download waited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The operation was canceled.")]
pub struct OperationCanceled;

/// One transfer a backend runs: the download's arguments, the song it may correct as it goes (the
/// peer, the verdict, the transcode), and the per-song facts kept beside the `Song`.
pub struct TrackDownload {
    /// External track ID.
    pub track_id: String,
    /// Song metadata, which the backend may change; the base carries on with it.
    pub song: Song,
    /// Mute per-track notifications (album walk, cache fills).
    pub suppress_notify: bool,
    pub source_override: Option<DownloadSource>,
    pub upgrade_search: bool,
    /// The library file this download replaces, or `None` for an ordinary download. It travels
    /// with the transfer, so a backend that can use it (Lidarr reads the album from its tags)
    /// sees it without a new parameter.
    pub replacing_path: Option<String>,
    /// The source a backend fetched the song from, when the format alone does not say: a FLAC can
    /// be Lidarr's as well as Soulseek's.
    pub fetched_from: Option<String>,
    /// The YouTube video the song's file was made from, when a backend fetched it from one: a
    /// copy fetched ahead keeps it, so a check of what played can read that video's channel.
    pub fetched_video: Option<String>,
    /// The backend asked for the song to land without a notice of its own (a Lidarr album's songs
    /// that nobody hearted, and the songs of an album heart, which gets one for the album).
    pub muted: bool,
    /// Only FLAC files are candidates; the base still refuses one made from lossy audio.
    pub flac_only: bool,
    /// A download ahead of a play, which leaves an album walk's queued files to the walk.
    pub ahead: bool,
    /// The files a resumed hold held: checked first, as a fresh download's file is.
    pub held_files: Vec<String>,
    /// Those of `held_files` Lidarr brought, each with where its labels are read from.
    pub held_lidarr: Vec<crate::services::common::soulseek_hold_store::HeldLidarrFile>,
    /// Why the acquisition runs; None for one queued without an origin (the shipped checks).
    pub origin: Option<AcquisitionOrigin>,
    /// The gate of each heart or play that asked: a file is judged against each on its own.
    pub gates: Vec<HeartGate>,
    /// The request's gates as they stand now, so a heart or a play that joins while the download
    /// runs is judged by its own gate.
    pub live_gates: crate::services::common::SharedGates,
    /// The acquisition's key, which finds each person's open heard-master round.
    pub acquisition_key: String,
    /// Where each gate's verdict on the file is written.
    pub ledger: GateLedger,
    /// Everyone who asked for the song, as the request had them when it started.
    pub requested_by: Vec<String>,
    /// What a replacement refuses by its original's sound.
    pub deny: Option<SoundDeny>,
    /// A person's keep: a file the hold kept lands as it is, or the very audio they heard, and
    /// nothing is searched for.
    pub keep_anyway: bool,
    /// Whose keep it is: a file the keep lands counts as kept only for them.
    pub keep_for: Vec<String>,
    /// Other people of the hold judge the same held files on requests of their own: a held file
    /// this download's gates refuse stays for them.
    pub held_for_others: bool,
    /// The file came from a hit only the search by title alone returned, so its own artist tags
    /// are held to the song's.
    pub artist_free: bool,
    /// The import rule holds a replacement's file to its own gate's R: R is the original's own
    /// recording, or the replacement is a Wrong version.
    pub import_rule: bool,
    /// The gates' R built from names alone was asked of MusicBrainz again (once per download).
    pub names_rerun: bool,
    /// The one length this download checks files against, worked out before it took the lock.
    pub expected_seconds: octo_core::fingerprint::heart_gate::ExpectedSeconds,
    /// The catalog a joiner's gate's expectation is worked out with.
    pub lengths: Option<Arc<dyn LengthCatalog>>,
    /// Which lossless sources the download asks; None asks both in the placement's order.
    pub lossless_member: Option<LosslessMember>,
}

impl TrackDownload {
    /// Every gate of the download now: its own (a play's built inside its acquisition among them)
    /// with every gate of the request beside them, a request's newer gate for one person and origin
    /// in place of the one it started with.
    pub fn current_gates(&self) -> Vec<HeartGate> {
        let mut gates = self.gates.clone();
        if let Some(live) = self.live_gates.current() {
            merge_gates(&mut gates, live);
        }
        gates
    }

    /// Takes in the gates of everyone who joined the request since the download started, keeping
    /// every gate the download has already.
    pub fn refresh_gates(&mut self) {
        if let Some(live) = self.live_gates.current() {
            merge_gates(&mut self.gates, live);
        }
    }

    /// [`Self::refresh_gates`], each gate given its expectation when it joined without one, over
    /// the song's `routing`. A file is judged now: a catalog that cannot answer gives the bulk
    /// lane's answer.
    pub async fn refresh_settled(&mut self, routing: Option<&SoulseekRouting>) {
        self.refresh_gates();
        settle_gates(&mut self.gates, routing, self.lengths.as_deref(), false).await;
    }

    /// [`Self::current_gates`], settled as [`Self::refresh_settled`] settles them.
    pub async fn current_settled(&self, routing: Option<&SoulseekRouting>) -> Vec<HeartGate> {
        let mut gates = self.current_gates();
        settle_gates(&mut gates, routing, self.lengths.as_deref(), false).await;
        gates
    }
}

/// Adds each of `live` to `gates`: a gate of a person and origin `gates` has already takes that
/// one's place, any other joins, and a gate `live` does not list stays.
fn merge_gates(gates: &mut Vec<HeartGate>, live: Vec<HeartGate>) {
    for gate in live {
        match gates.iter_mut().find(|known| {
            known.origin == gate.origin && dotnet::eq_ignore_case(known.user.trim(), gate.user.trim())
        }) {
            // A joiner's gate of the same person, origin and R that arrives with no expectation
            // worked out keeps the one this download already worked out.
            Some(known) => {
                let kept = known.expected_seconds;
                let same_r = known.r == gate.r;
                let kept_clip = known.keyless_clip.clone();
                *known = gate;
                if same_r && kept.is_computed() && !known.expected_seconds.is_computed() {
                    known.expected_seconds = kept;
                }
                // The same R's clip, once read, is not asked for again by a joiner's gate that
                // arrives without it.
                if same_r
                    && !matches!(kept_clip, octo_core::fingerprint::keyless::KeylessClip::NotAsked)
                    && matches!(
                        known.keyless_clip,
                        octo_core::fingerprint::keyless::KeylessClip::NotAsked
                    )
                {
                    known.keyless_clip = kept_clip;
                }
            }
            None => gates.push(gate),
        }
    }
}

/// The source-specific parts of the download pipeline. Every call is handed the base, so a
/// backend reaches the shared members through it.
#[async_trait]
pub trait DownloadBackend: Send + Sync + 'static {
    /// The provider name (e.g., "deezer", "qobuz").
    fn provider_name(&self) -> &str;

    /// Checks if the service is properly configured and functional.
    async fn is_available(&self, base: &BaseDownloadService) -> bool;

    /// A direct stream from the provider CDN (true streaming, no disk). The default is not
    /// supported.
    async fn get_direct_stream(
        &self,
        _base: &BaseDownloadService,
        _external_provider: &str,
        _external_id: &str,
        _range_header: Option<&str>,
        _play: Option<&StreamPlay>,
        _cancellation_token: &CancellationToken,
    ) -> anyhow::Result<Option<DirectStreamInfo>> {
        Ok(None)
    }

    /// Downloads a track and saves it to disk. Backends implement provider-specific logic
    /// (encryption, authentication, etc.). Returns the local file path where the track landed;
    /// the base places, tags and registers it from there.
    async fn download_track(
        &self,
        base: &BaseDownloadService,
        download: &mut TrackDownload,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<String>;

    /// The external album ID from the internal album ID format.
    /// Example: "ext-deezer-album-123456" -> "123456".
    fn extract_external_id_from_album_id(&self, album_id: &str) -> Option<String>;

    /// Re-assert any routing state a long-running batch depends on. An album download can run for
    /// hours while searches keep filling the id registry, so a track's routing can be evicted
    /// before its turn comes. Ids are a pure hash of the routing fields, so re-registering the
    /// SAME fields restores the SAME id and is idempotent.
    fn ensure_routing_registered(&self, _track: &Song) {}

    /// The catalog's ids of the albums the song `external_id` was played or listed from that
    /// carry the name `album`, the most recent play first, then the most recent listing, then
    /// the album its routing was made from (whose name is not known here). The default knows
    /// none.
    fn listed_album_ids(&self, _external_id: &str, _album: &str) -> Vec<String> {
        Vec::new()
    }

    /// Queue what an album walk can take from one place in one go, before the walk starts, and
    /// say which tracks that covers. Each of those tracks still goes through its own download,
    /// which takes the queued file first. The default takes nothing, so the walk is song by song.
    async fn prepare_album(
        &self,
        _base: &BaseDownloadService,
        _album: &Album,
        _tracks: &[Song],
        _source: Option<DownloadSource>,
        _cancellation_token: &CancellationToken,
    ) -> Vec<String> {
        Vec::new()
    }

    /// Called when the walk ends, however it ends: let go of whatever was prepared and not used.
    async fn finish_album(&self, _base: &BaseDownloadService, _prepared: &[String]) {}

    /// Judges a song fetched ahead before a heart or a play keeps it, as its gates judge a fresh
    /// download: true keeps it (the song carries the verdict it is tagged by); false passes it
    /// over, and the download runs. The default keeps it, as every download always did.
    async fn judge_ahead(
        &self,
        _base: &BaseDownloadService,
        _download: &mut TrackDownload,
        _path: &str,
        _identity: HeardSource,
    ) -> bool {
        true
    }

    /// A song fetched ahead kept for a download nobody gates: each heart or play that joined it is
    /// judged by its own gate, so it counts the copy as its own only when that gate passes it. The
    /// default judges nothing.
    async fn judge_ahead_joiners(&self, _download: &TrackDownload, _path: &str, _identity: HeardSource) {}

    /// Gives each of `gates` (of the song `external_id`) its catalog clip while no AcoustID key is
    /// usable, before a file is judged by them. The default gives nothing.
    async fn settle_clips(&self, _external_id: &str, _gates: &mut [HeartGate]) {}

    /// Whether `gate` proves the library copy at `path` is the version its person heard (an
    /// album track's own recording, for a hearted album's walk). The default proves nothing.
    async fn owned_passes(&self, _path: &str, _gate: &HeartGate) -> bool {
        false
    }

    /// The file a Lidarr heart imported for this song and offered to this download, while it
    /// waits to be taken. Lidarr puts it in the library folder, so once Navidrome has scanned it,
    /// it is not a copy the library already had. The default offers none.
    fn offered_import(&self, _external_id: &str) -> Option<String> {
        None
    }

    /// Judges a file of the song another person's request landed while this download waited behind
    /// it, with this download's own gates, as a fresh file is judged, never moving or deleting it:
    /// true when one passes it, false when none does, each gate's verdict written in its ledger.
    /// None when no gate of this download can judge it, which leaves it to the checks every file of
    /// the song already here meets. The default judges nothing.
    async fn judge_landed(
        &self,
        _base: &BaseDownloadService,
        _download: &mut TrackDownload,
        _path: &str,
    ) -> Option<bool> {
        None
    }
}

/// Whether a download is judged by its own people's gates: a heart's with a gate, and a play's,
/// whose gate a backend builds inside its acquisition when it came with none.
fn judged_by_own(place: &AcquisitionPlace) -> bool {
    match place.origin {
        Some(AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart) => !place.gates.is_empty(),
        Some(AcquisitionOrigin::Play) => true,
        _ => false,
    }
}

/// The notice queue's review: ask one person about a download they can settle by listening.
/// `asker`: they asked for the download, rather than keeping the library because nobody on the
/// allowlist asked. False when it was already asked.
pub trait ReviewQueue: Send + Sync {
    fn add_review(
        &self,
        owner: &str,
        local_path: &str,
        song: &Song,
        verdict: &VerificationResult,
        asker: bool,
    ) -> bool;
}

/// Held by every change to playlist files: the library tidy's follows and its undo, and a
/// download adding its song to a playlist, so neither writes over what the other just wrote.
/// It is taken last, after the download lock or the music folder's gate, and nothing that holds
/// it waits on either.
pub(crate) static PLAYLISTS: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// The two playlist sync calls a download makes.
#[async_trait]
pub trait PlaylistTrackSync: Send + Sync {
    fn get_playlist_id_for_track(&self, song_id: &str) -> Option<String>;

    /// Adds the song to the playlist's file. Called holding [`PLAYLISTS`], so it never waits on
    /// the download lock or the music folder's gate.
    async fn add_track_to_m3u(
        &self,
        playlist_id: &str,
        song: &Song,
        local_path: &str,
        is_full_playlist_download: bool,
    ) -> anyhow::Result<()>;
}

/// The services every download needs.
pub struct DownloadCore {
    /// The Subsonic, genre, Soulseek, metadata and library action settings, all read at use;
    /// and the raw `Library:DownloadPath`.
    pub settings: Arc<SettingsStore>,
    pub local_library: Arc<dyn ILocalLibraryService>,
    pub metadata: Arc<dyn IMusicMetadataService>,
    pub navidrome_identity: NavidromeIdentityService,
    pub history: Arc<DownloadHistoryService>,
    pub notifications: Arc<NotificationService>,
}

/// The optional services. `None` is a service the host did not register, which the base copes
/// without.
#[derive(Clone, Default)]
pub struct DownloadServices {
    /// How many transfers may run at once, and the gate they share. `None` is one at a time.
    pub concurrency: Option<Arc<DownloadConcurrency>>,
    /// The live progress list.
    pub tracker: Option<Arc<AcquisitionTracker>>,
    pub ownership: Option<Arc<LibraryOwnership>>,
    pub upgrade_queue: Option<Arc<UpgradeQueue>>,
    pub upgrade_sources: Option<Arc<UpgradeSources>>,
    pub action_journal: Option<Arc<LibraryActionJournal>>,
    /// The notice queue, which asks a person to review a download.
    pub review_queue: Option<Arc<dyn ReviewQueue>>,
    /// The playlist sync.
    pub playlist_sync: Option<Arc<dyn PlaylistTrackSync>>,
    pub deezer: Option<Arc<DeezerMetadataService>>,
    pub music_brainz: Option<Arc<MusicBrainzClient>>,
    /// Built on the spot from the catalog and the music database above when `None`.
    pub release_identifier: Option<Arc<ReleaseIdentifier>>,
    pub loudness_meter: Option<Arc<dyn ILoudnessMeter>>,
    pub cover_resolver: Option<Arc<DownloadCoverResolver>>,
    pub lyrics: Option<Arc<LyricsSidecarWriter>>,
    pub last_fm: Option<Arc<LastFmService>>,
    /// Copies picked in Find songs, taken instead of a search.
    pub picks: Option<Arc<DownloadPicks>>,
    /// The music folder's one-writer gate: a placement waits while a library job holds it.
    pub write_gate: Option<LibraryWriteGate>,
    /// The music folder's kept writable answer, dropped when a placement fails to land.
    pub folder_check: Option<Arc<crate::services::admin::library_folder_check::LibraryFolderCheck>>,
    /// Octo's follows of its Lidarr searches: a file placed under Lidarr's root folders for a
    /// followed artist waits in the hold path until the follow ends.
    pub lidarr_pending: Option<Arc<crate::services::lidarr::LidarrPendingAlbums>>,
    /// The family pool, where members' downloads land. `None`, or Family off, places every
    /// download in the shared library as always.
    pub family: Option<Arc<dyn FamilyPlacement>>,
    /// Told of every song whose file lands in the music folder.
    pub arrivals: Option<Arc<DownloadArrivals>>,
    /// The files placed lately that the library server may not list yet, which the next song of
    /// the same album joins.
    pub recent_placements: Option<Arc<crate::services::common::recent_placements::RecentPlacements>>,
    /// The songs fetched ahead of their play, which a heart takes instead of downloading again.
    pub prefetched: Option<Arc<dyn PrefetchedFiles>>,
    /// The gates of the album chains that run now: a walk of a hearted album files each track by
    /// its own sound against its own recording.
    pub album_gates: Option<Arc<AlbumGates>>,
    /// What each outside song plays from: a song fetched ahead is taken only when it is the
    /// version chosen for the song.
    pub id_registry: Option<Arc<crate::services::soulseek::ExternalIdRegistry>>,
    /// The catalog a download's expectation asks; Deezer's (`deezer`) when None.
    pub lengths: Option<Arc<dyn crate::services::common::expected_length::LengthCatalog>>,
}

/// Everything a single download is asked with beyond its provider and id: the optional
/// parameters of a download.
#[derive(Clone, Default)]
pub struct DownloadOptions {
    /// Start the album walk once this track lands, in Album mode.
    pub trigger_album_download: bool,
    /// Treat this as a permanent download regardless of Cache storage mode. Cache mode
    /// otherwise skips library registration, the fetched-songs log and the rescan, which is
    /// wrong for a deliberate "keep this" gesture like hearting an album.
    pub force_permanent: bool,
    /// Mute per-track notifications. Set by the album walk, which fires one summary at the end
    /// instead of a ping per track.
    pub suppress_notify: bool,
    pub source_override: Option<DownloadSource>,
    /// The users who asked for this track; `None` or empty when nobody in particular did.
    pub requested_by: Option<Vec<String>>,
    /// The album walk this track belongs to.
    pub album_context: Option<Arc<AlbumTagContext<Loudness>>>,
    /// Search Soulseek the slow, wide way (Better quality, weekly upgrade).
    pub upgrade_search: bool,
    /// A library action's replacement, revealed in the original's place.
    pub replacement: Option<Arc<ReplacementHandoff>>,
    /// Where the file goes (the family pool for members) and whether only a real FLAC will do.
    pub place: AcquisitionPlace,
    /// Fetch the song ahead of its play into `ahead_folder`, outside the library: checked and
    /// tagged, and nothing else (no registration, fetched-songs log, notice or scan).
    pub prefetch: bool,
    pub ahead_folder: Option<PathBuf>,
    /// Stops this download's waits for the lock and for another download of the song, though not
    /// its transfer once it runs: a walk's, which starts nothing new once it is stopped.
    pub wait_stop: Option<CancellationToken>,
}

/// Ends once `stop` is canceled; never when there is none.
async fn stopped(stop: Option<&CancellationToken>) {
    match stop {
        Some(stop) => stop.cancelled().await,
        None => std::future::pending().await,
    }
}

/// A song being fetched ahead is not waited for by another download ahead of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("This song is already being downloaded")]
pub struct AheadBusy;

/// Why a download that had to be a real FLAC copy failed: no FLAC came, or the one that came
/// was made from lossy audio.
pub const NO_REAL_FLAC: &str = "No real FLAC copy found";

/// What a landed file was kept for: the people whose own gate passed it, the recording their gate
/// judged it against and what they heard, and for a file kept as heard its own print. None when
/// no gate judged it (the shipped checks kept it, as before).
fn kept_heart(place: &AcquisitionPlace, song: &Song) -> Option<KeptHeart> {
    let accepted: Vec<&HeartGate> = place
        .gates
        .iter()
        .filter(|gate| place.ledger.accepted(&gate.user))
        .collect();
    let first = accepted.first()?;
    let verification = song.verification.as_deref();
    // A file kept anyway is the heard audio itself when its person's gate heard something: the
    // keep lands nothing else for them.
    let as_heard = verification.is_some_and(|verification| match verification.proof {
        RecordingProof::AsHeard { .. } | RecordingProof::KeptByYouAsOctoPlays => true,
        RecordingProof::KeptByYou => first.heard.is_some(),
        _ => false,
    });
    let mut users: Vec<String> = Vec::new();
    for gate in &accepted {
        let user = gate.user.trim();
        if !user.is_empty() && !users.iter().any(|known| dotnet::eq_ignore_case(known, user)) {
            users.push(user.to_string());
        }
    }
    Some(KeptHeart {
        users,
        recording: first.r.clone(),
        heard: first.heard.clone(),
        as_heard,
        print: verification
            .and_then(|verification| verification.fingerprint.clone())
            .filter(|print| !print.is_empty()),
        seconds: verification
            .map(|verification| verification.duration_seconds)
            .filter(|seconds| *seconds > 0),
        server_made: first.heard.as_ref().is_some_and(|heard| heard.server_made),
    })
}

/// Whether a gate of this place heard a copy fetched ahead, which a person's keep may take as the
/// very audio they heard.
fn heard_an_ahead_copy(place: &AcquisitionPlace) -> bool {
    place.gates.iter().any(|gate| {
        matches!(
            gate.heard.as_ref().map(|heard| &heard.source),
            Some(HeardSource::Copy { .. })
        )
    })
}

/// A file the person kept anyway. What its own check proved by sound stays proven; anything less
/// is marked "kept by you, version not proven", claims no recording, no ISRC and no match, and is
/// named as the request names it.
fn kept_by_you(song: &mut Song) {
    let mut verification = song.verification.take().map(|kept| *kept).unwrap_or_default();
    if verification.proof != RecordingProof::Proven {
        // A keep of the version Octo plays says so, as Octo's own keep of it does.
        verification.proof = if matches!(verification.proof, RecordingProof::AsHeard { by_octo: true, .. }) {
            RecordingProof::KeptByYouAsOctoPlays
        } else {
            RecordingProof::KeptByYou
        };
        verification.verdict = octo_core::fingerprint::VerificationVerdict::Inconclusive;
        verification.recording_id = None;
        verification.candidate_recording_id = None;
        verification.r#match = None;
        verification.tags_authoritative = false;
        song.isrc = None;
        song.music_brainz_recording_id = None;
    }
    song.verification = Some(Box::new(verification));
}

/// Whether a path names a FLAC file.
fn is_flac_path(path: &str) -> bool {
    dotnet::eq_ignore_case(get_extension(path), ".flac")
}

/// A walk in [`BaseDownloadService::album_walks`]: the source and the people it walks for, and
/// its answer once it ends.
struct RunningWalk {
    source: Option<DownloadSource>,
    requested_by: Option<Vec<String>>,
    /// The track the walk leaves out, or empty for none.
    exclude: String,
    /// Stops the walk before its next track.
    stop: CancellationToken,
    answer: watch::Receiver<Option<bool>>,
    /// The lossless sources the walk asks.
    member: Option<LosslessMember>,
}

/// An album's place in [`BaseDownloadService::album_walks`], given up when its walk ends, however
/// it ends.
struct AlbumWalkEntry<'a> {
    walks: &'a Mutex<HashMap<String, RunningWalk>>,
    album_external_id: &'a str,
}

impl Drop for AlbumWalkEntry<'_> {
    fn drop(&mut self) {
        self.walks.lock().remove(self.album_external_id);
    }
}

/// Waits for a walk to end and gives its answer, `None` when it ended without one (it panicked or
/// its caller left). Its answer's sender goes only after its place is given up, so the album is
/// free by the time this returns.
async fn walk_ended(running: &mut watch::Receiver<Option<bool>>) -> Option<bool> {
    while running.changed().await.is_ok() {}
    *running.borrow()
}

/// What a download's record reads once the download ended without saying how: it panicked, or its
/// future was dropped.
const DOWNLOAD_STOPPED: &str = "The download stopped before it finished";

/// A download's record, which download it is, and, once it ended, when.
struct DownloadRecord {
    info: DownloadInfo,
    /// Only the download with this number ends the record.
    number: u64,
    finished: Option<tokio::time::Instant>,
    /// Whether someone who wants the file in the shared library has joined the download's request:
    /// from then on it is no download for members' own libraries alone.
    shared: SharedWanted,
}

/// The records, and the number the next one takes.
#[derive(Default)]
struct RecordMap {
    records: HashMap<String, DownloadRecord>,
    last_number: u64,
}

/// Every download in progress by song id, and each finished one for a while after, so a waiter
/// and a walk can read how it ended. A finished record goes once it is older than the keep time,
/// and past [`DownloadRecords::MOST_FINISHED`] the oldest finished go first; a download in
/// progress is never let go. Pruned as a record is added, so a server that downloads nothing
/// keeps what it had and no more. A record is ended only by its own download, through the
/// [`DownloadGuard`] its start gives, and every end wakes whoever waits on a record.
#[derive(Default)]
struct DownloadRecords {
    map: Mutex<RecordMap>,
    ended: tokio::sync::Notify,
}

impl DownloadRecords {
    /// How many finished records are kept at most.
    const MOST_FINISHED: usize = 1_000;

    /// The song's record as it reads now.
    fn get(&self, song_id: &str) -> Option<DownloadInfo> {
        let map = self.map.lock();
        let record = map.records.get(song_id)?;
        let mut info = record.info.clone();
        info.pool_only = info.pool_only && !record.shared.now();
        Some(info)
    }

    fn is_in_progress(&self, song_id: &str) -> bool {
        self.map
            .lock()
            .records
            .get(song_id)
            .is_some_and(|record| record.info.status == DownloadStatus::InProgress)
    }

    fn any_in_progress(&self) -> bool {
        self.map
            .lock()
            .records
            .values()
            .any(|record| record.info.status == DownloadStatus::InProgress)
    }

    /// How many records there are.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.lock().records.len()
    }

    /// Wakes on the next end of any record once enabled; armed before a record is read, so an end
    /// that lands after the read still wakes it.
    fn ended(&self) -> tokio::sync::futures::Notified<'_> {
        self.ended.notified()
    }

    /// Starts the record of a download, after letting go of the finished records past their time.
    /// `shared` tells the record when someone who wants the file in the shared library joins.
    fn start(
        &self,
        song_id: String,
        info: DownloadInfo,
        shared: SharedWanted,
        now: tokio::time::Instant,
        keep_for: Duration,
    ) -> DownloadGuard<'_> {
        let mut map = self.map.lock();
        map.prune(now, keep_for);
        map.last_number += 1;
        let number = map.last_number;
        map.records.insert(
            song_id.clone(),
            DownloadRecord {
                info,
                number,
                finished: None,
                shared,
            },
        );
        DownloadGuard {
            records: self,
            song_id,
            number,
        }
    }
}

/// A download's hold on its own record. It ends that record, and no other, when the download says
/// how it ended, or else when it is dropped (the download panicked, or its future was dropped): a
/// download ahead then leaves no record, and any other reads as failed.
struct DownloadGuard<'a> {
    records: &'a DownloadRecords,
    song_id: String,
    number: u64,
}

impl DownloadGuard<'_> {
    /// Ends the record as done, with its file. The guard stays: an error after this still marks
    /// the record failed.
    fn complete(&self, path: &str, now: tokio::time::Instant) {
        self.end(now, |info| {
            info.status = DownloadStatus::Completed;
            info.local_path = Some(path.to_string());
            info.completed_at = Some(Utc::now());
        });
    }

    /// Ends the record as failed, with why.
    fn fail(self, message: String, now: tokio::time::Instant) {
        self.end(now, |info| {
            info.status = DownloadStatus::Failed;
            info.error_message = Some(message);
        });
    }

    /// Lets the record go: a download ahead leaves none behind.
    fn remove(self) {
        let removed = {
            let mut map = self.records.map.lock();
            let own = map
                .records
                .get(&self.song_id)
                .is_some_and(|record| record.number == self.number);
            own && map.records.remove(&self.song_id).is_some()
        };
        if removed {
            self.records.ended.notify_waiters();
        }
    }

    fn end(&self, now: tokio::time::Instant, how: impl FnOnce(&mut DownloadInfo)) {
        {
            let mut map = self.records.map.lock();
            let Some(record) = map
                .records
                .get_mut(&self.song_id)
                .filter(|record| record.number == self.number)
            else {
                return;
            };
            record.finished = Some(now);
            how(&mut record.info);
        }
        self.records.ended.notify_waiters();
    }
}

impl Drop for DownloadGuard<'_> {
    fn drop(&mut self) {
        let ended = {
            let mut map = self.records.map.lock();
            let open = map.records.get(&self.song_id).and_then(|record| {
                (record.number == self.number && record.info.status == DownloadStatus::InProgress)
                    .then_some(record.info.ahead)
            });
            match open {
                Some(true) => {
                    map.records.remove(&self.song_id);
                }
                Some(false) => {
                    if let Some(record) = map.records.get_mut(&self.song_id) {
                        record.finished = Some(tokio::time::Instant::now());
                        record.info.status = DownloadStatus::Failed;
                        record.info.error_message = Some(DOWNLOAD_STOPPED.to_string());
                    }
                }
                None => {}
            }
            open.is_some()
        };
        if ended {
            self.records.ended.notify_waiters();
        }
    }
}

impl RecordMap {
    fn prune(&mut self, now: tokio::time::Instant, keep_for: Duration) {
        self.records.retain(|_, record| {
            record
                .finished
                .is_none_or(|at| now.saturating_duration_since(at) < keep_for)
        });
        let finished = self
            .records
            .values()
            .filter(|record| record.finished.is_some())
            .count();
        if finished <= DownloadRecords::MOST_FINISHED {
            return;
        }
        let mut oldest: Vec<(tokio::time::Instant, String)> = self
            .records
            .iter()
            .filter_map(|(id, record)| record.finished.map(|at| (at, id.clone())))
            .collect();
        oldest.sort();
        for (_, id) in oldest.into_iter().take(finished - DownloadRecords::MOST_FINISHED) {
            self.records.remove(&id);
        }
    }
}

/// Abstract base class for download services, as a struct: common download logic, tracking,
/// and metadata writing. The backend implements provider-specific download and authentication.
pub struct BaseDownloadService {
    me: Weak<BaseDownloadService>,
    backend: Arc<dyn DownloadBackend>,
    settings: Arc<SettingsStore>,
    local_library: Arc<dyn ILocalLibraryService>,
    metadata: Arc<dyn IMusicMetadataService>,
    navidrome_identity: NavidromeIdentityService,
    history: Arc<DownloadHistoryService>,
    notifications: Arc<NotificationService>,
    services: DownloadServices,

    /// The configured Library:DownloadPath. With auto-detect on this is only a fallback used
    /// until Navidrome's real music folder is detected. Read once, at construction.
    configured_download_path: String,
    cache_path: String,

    /// Locked on their own because the album walk reads them WITHOUT holding the download lock
    /// while a request can be writing to them under the lock.
    active_downloads: DownloadRecords,
    /// The albums being fetched song by song outside a walk, each by its hold number, newest
    /// last: their tracks are filed and tagged as one walk's would be.
    held_albums: Mutex<Vec<(u64, Arc<AlbumTagContext<Loudness>>)>>,
    /// The number the next hold of an album listing takes.
    next_hold: AtomicU64,
    /// The albums being walked, by external id, each with its walk's source, people and answer. A
    /// walk asked for while one of the same album runs waits for that one: two walks side by side
    /// would each queue a batch for the same songs, and the second would orphan the first.
    album_walks: Mutex<HashMap<String, RunningWalk>>,
    /// One permit: one download at a time inside the lock.
    download_lock: Semaphore,

    identifier: OnceLock<Arc<ReleaseIdentifier>>,

    /// The library the download joins a single to when no album folder holds its album, set once
    /// the app has built it. Empty, the download never looks at the library.
    library_sources: OnceLock<library_sibling::LibrarySources>,

    /// How long the catalog may take to list a song's album, when only that listing can say how
    /// many discs the album has.
    disc_count_wait: Mutex<Duration>,

    /// How long a finished download's record is kept for a waiter or a walk to read.
    finished_for: Mutex<Duration>,

    /// The cover lines written to the downloads log, for tests.
    #[cfg(test)]
    pub(crate) cover_steps: Mutex<Vec<(String, Option<String>)>>,
    /// Run by a placement once its target is settled, before anything is made or moved, for tests.
    #[cfg(test)]
    pub(crate) settle_pause: Mutex<Option<SettlePause>>,
    /// How many times a download met the lock taken or the same song's download running, for tests.
    #[cfg(test)]
    pub(crate) waits_on_another: watch::Sender<u64>,
    /// Run by a waiter on a record after it read the record and before it waits, for tests.
    #[cfg(test)]
    pub(crate) wait_pause: Mutex<Option<WaitPause>>,
}

/// What a test runs once a placement has settled its target (the path it would move to).
#[cfg(test)]
pub(crate) type SettlePause = Arc<dyn Fn(String) -> BoxFuture<'static, ()> + Send + Sync>;

/// What a test runs between a record waiter's read of the record and its wait.
#[cfg(test)]
pub(crate) type WaitPause = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

impl BaseDownloadService {
    /// The finalize phase runs under the download lock, so past this it is logged with its stage
    /// timings. Nothing is cut short beyond the per-stage caps.
    const FINALIZE_BUDGET: Duration = Duration::from_secs(20);

    /// How long the catalog may take to list an album for its disc count.
    const DISC_COUNT_WAIT: Duration = Duration::from_secs(10);

    /// How long a finished download's record is kept, unless set otherwise.
    const FINISHED_FOR: Duration = Duration::from_secs(10 * 60);

    /// Sets how long a finished download's record is kept.
    pub fn set_finished_for(&self, keep: Duration) {
        *self.finished_for.lock() = keep;
    }

    /// Sets how long the catalog may take to list an album for its disc count.
    pub fn set_disc_count_wait(&self, wait: Duration) {
        *self.disc_count_wait.lock() = wait;
    }

    /// The test's pause after a placement settles its target, when one is set.
    #[cfg(test)]
    pub(crate) async fn after_settle(&self, target: &str) {
        let pause = self.settle_pause.lock().clone();
        if let Some(pause) = pause {
            pause(target.to_string()).await;
        }
    }

    pub fn new(
        core: DownloadCore,
        services: DownloadServices,
        backend: Arc<dyn DownloadBackend>,
    ) -> Arc<Self> {
        let configured_download_path = core
            .settings
            .raw("Library:DownloadPath")
            .unwrap_or_else(|| "./downloads".to_string());
        let cache_path = PathHelper::get_cache_path();

        // A drive-letter path inside a Linux container is a config mistake the filesystem
        // hides: create_dir_all below happily makes a literal directory named "E:\Media\Music"
        // and downloads vanish into it.
        if PathHelper::looks_like_windows_drive_path(Some(&configured_download_path)) {
            warn!(
                "Library:DownloadPath is the Windows path '{configured_download_path}' but this host is not Windows. \
                 It will be treated as a literal directory name. Use the container path instead \
                 (normally /music) and move the library via the DOWNLOAD_PATH bind mount."
            );
        }

        let service = Arc::new_cyclic(|me| BaseDownloadService {
            me: me.clone(),
            backend,
            settings: core.settings,
            local_library: core.local_library,
            metadata: core.metadata,
            navidrome_identity: core.navidrome_identity,
            history: core.history,
            notifications: core.notifications,
            services,
            configured_download_path,
            cache_path,
            active_downloads: DownloadRecords::default(),
            held_albums: Mutex::new(Vec::new()),
            next_hold: AtomicU64::new(1),
            album_walks: Mutex::new(HashMap::new()),
            download_lock: Semaphore::new(1),
            identifier: OnceLock::new(),
            library_sources: OnceLock::new(),
            disc_count_wait: Mutex::new(Self::DISC_COUNT_WAIT),
            finished_for: Mutex::new(Self::FINISHED_FOR),
            #[cfg(test)]
            cover_steps: Mutex::new(Vec::new()),
            #[cfg(test)]
            settle_pause: Mutex::new(None),
            #[cfg(test)]
            waits_on_another: watch::Sender::new(0),
            #[cfg(test)]
            wait_pause: Mutex::new(None),
        });

        for dir in [service.download_path(), service.cache_path.clone()] {
            if !dir.is_empty()
                && !std::path::Path::new(&dir).is_dir()
                && let Err(e) = std::fs::create_dir_all(&dir)
            {
                // Not fatal: a host without its music folder still starts, and the first
                // download says why it cannot place anything.
                error!("Failed to create directory: {dir}: {e}");
            }
        }
        service.recover_replacements_at_start();
        service
    }

    /// Puts right, once Octo starts, every replace of a library file a stop left half done, under
    /// the gate's share and the placement lock as a placement holds them. Every placement does it
    /// too before it moves a file, for a music folder found only later.
    fn recover_replacements_at_start(&self) {
        let staging = self.staging_folder();
        if !placement::replacements_pending(&staging) {
            return;
        }
        let gate = self.services.write_gate.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    let _share = match &gate {
                        Some(gate) => Some(gate.write().await),
                        None => None,
                    };
                    let _placing = PLACEMENT.lock().await;
                    placement::recover_replacements(&staging);
                });
            }
            Err(_) => {
                if let Ok(_placing) = PLACEMENT.try_lock() {
                    placement::recover_replacements(&staging);
                }
            }
        }
    }

    // ---- what a backend reaches ----------------------------------------------------------

    /// This service as an `Arc`, for work that outlives the call (the album walk, the rescan).
    pub fn arc(&self) -> Arc<BaseDownloadService> {
        self.me
            .upgrade()
            .expect("the service is alive while it is called")
    }

    pub fn backend(&self) -> &Arc<dyn DownloadBackend> {
        &self.backend
    }

    pub fn provider_name(&self) -> &str {
        self.backend.provider_name()
    }

    /// Effective download destination. Resolves fresh each access so that once Navidrome's
    /// music folder is detected, downloads follow it without a restart.
    pub fn download_path(&self) -> String {
        self.navidrome_identity
            .effective_download_path(&self.configured_download_path)
    }

    pub fn cache_path(&self) -> &str {
        &self.cache_path
    }

    pub fn settings(&self) -> &Arc<SettingsStore> {
        &self.settings
    }

    /// `SubsonicSettings`: read through the monitor, never captured, so the admin UI's download
    /// source, storage mode and folder structure reach the download path without a restart.
    pub fn subsonic_settings(&self) -> SubsonicSettings {
        self.settings.current().subsonic.clone()
    }

    /// `CurrentSoulseekSettings`: the Soulseek settings as they are now, for switches a backend
    /// reads live.
    pub fn current_soulseek_settings(&self) -> SoulseekSettings {
        self.settings.current().soulseek.clone()
    }

    pub fn local_library(&self) -> &Arc<dyn ILocalLibraryService> {
        &self.local_library
    }

    pub fn metadata_service(&self) -> &Arc<dyn IMusicMetadataService> {
        &self.metadata
    }

    pub fn notifications(&self) -> &Arc<NotificationService> {
        &self.notifications
    }

    pub fn services(&self) -> &DownloadServices {
        &self.services
    }

    /// `Concurrency`: how many transfers may run at once, and the gate they share.
    pub fn concurrency(&self) -> Option<&Arc<DownloadConcurrency>> {
        self.services.concurrency.as_ref()
    }

    /// `DownloadLock`: placing, tagging and registering touch the library and the mapping file,
    /// and those stay one at a time.
    pub fn download_lock(&self) -> &Semaphore {
        &self.download_lock
    }

    /// Tell the live progress list where a download has got to. It only watches, and a
    /// bookkeeping step never fails or slows a download.
    pub fn track(&self, step: impl FnOnce(&Arc<AcquisitionTracker>)) {
        if let Some(tracker) = &self.services.tracker {
            step(tracker);
        }
    }

    /// One line in the downloads log of this source's row for a song. Watching only, like
    /// [`Self::track`].
    pub fn log_step(&self, external_id: &str, kind: &str, text: &str, detail: Option<&str>) {
        self.log_step_heard(external_id, kind, text, detail, Vec::new());
    }

    /// The same with the other recordings AcoustID heard in the file.
    pub fn log_step_heard(
        &self,
        external_id: &str,
        kind: &str,
        text: &str,
        detail: Option<&str>,
        heard: Vec<AcquisitionHeard>,
    ) {
        let provider = self.provider_name().to_string();
        self.track(|t| t.log_heard(&provider, external_id, kind, text, detail, heard));
    }

    /// The same for a song that carries its own outside id.
    pub(crate) fn log_song_step(&self, song: &Song, kind: &str, text: &str, detail: Option<&str>) {
        self.log_song_step_heard(song, kind, text, detail, Vec::new());
    }

    /// The same for a song that carries its own outside id, with the other recordings AcoustID
    /// heard in the file.
    pub(crate) fn log_song_step_heard(
        &self,
        song: &Song,
        kind: &str,
        text: &str,
        detail: Option<&str>,
        heard: Vec<AcquisitionHeard>,
    ) {
        if let (Some(provider), Some(id)) = (
            song.external_provider.as_deref().filter(|p| !p.is_empty()),
            song.external_id.as_deref().filter(|i| !i.is_empty()),
        ) {
            self.track(|t| t.log_heard(provider, id, kind, text, detail, heard));
        }
    }

    /// The download record of a song id, if one is active.
    pub fn active_download(&self, song_id: &str) -> Option<DownloadInfo> {
        self.active_downloads.get(song_id)
    }

    // ---- the download ---------------------------------------------------------------------

    /// The download's expectation, before its lock: the gates built or saved without one get
    /// theirs first (kept in `options`, so the download judges with them), then [`expected_for`]
    /// with the length its queuer carried. A keep, or a download of files already held or landed,
    /// judges what is here and never waits on a catalog; work nobody waits on (a download ahead,
    /// a cache fill, a replacement, an import) asks the bulk lane first. None while a catalog a
    /// gate's person would hold for could not answer.
    async fn settle_expectation(
        &self,
        external_id: &str,
        options: &mut DownloadOptions,
        is_cache: bool,
    ) -> Option<ExpectedSeconds> {
        let routing = self
            .services
            .id_registry
            .as_ref()
            .and_then(|ids| ids.peek_song(external_id))
            .map(|routing| routing.snapshot());
        let lengths = self.length_catalog();
        let catalog = lengths.as_deref();
        let may_wait = !options.place.keep_anyway
            && options.place.held_files.is_empty()
            && options.place.landed.is_empty();
        let settled = settle_gates(&mut options.place.gates, routing.as_ref(), catalog, may_wait).await?;
        let ask = DownloadAsk {
            carried: options.place.expected_seconds,
            bulk_first: options.prefetch
                || is_cache
                || options.replacement.is_some()
                || options.place.origin.is_some_and(asks_bulk_first),
            may_wait,
            first_settled: settled.contains(&0),
        };
        let outcome = expected_for(ask, &options.place.gates, routing.as_ref(), catalog).await;
        (outcome != ExpectedOutcome::Wait).then(|| outcome.stored())
    }

    /// The catalog an expectation is asked of: the one given, else Deezer.
    fn length_catalog(&self) -> Option<Arc<dyn LengthCatalog>> {
        self.services.lengths.clone().or_else(|| {
            self.services
                .deezer
                .clone()
                .map(|deezer| deezer as Arc<dyn LengthCatalog>)
        })
    }

    /// Works out the expectation of each of `gates` (of the song `external_id`) built or saved
    /// without one, before a file already here is judged by them: the bulk lane's answer when a
    /// catalog cannot answer.
    pub(crate) async fn settle_for_judging(&self, external_id: &str, gates: &mut [HeartGate]) {
        let routing = self
            .services
            .id_registry
            .as_ref()
            .and_then(|ids| ids.peek_song(external_id))
            .map(|routing| routing.snapshot());
        let lengths = self.length_catalog();
        settle_gates(gates, routing.as_ref(), lengths.as_deref(), false).await;
        self.backend.settle_clips(external_id, gates).await;
    }

    /// Internal method for downloading a song with control over album download triggering.
    pub async fn download_song_internal(
        &self,
        external_provider: &str,
        external_id: &str,
        mut options: DownloadOptions,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<String> {
        if external_provider != self.provider_name() {
            anyhow::bail!("Provider '{external_provider}' is not supported");
        }

        let song_id = format!("ext-{external_provider}-{external_id}");
        let is_cache = !options.force_permanent
            && !options.prefetch
            && self.settings.current().subsonic.storage_mode == StorageMode::Cache;
        // A track of an album being fetched song by song is one of that album's, as in a walk.
        if options.album_context.is_none()
            && !is_cache
            && !options.prefetch
            && options.replacement.is_none()
            && !options.upgrade_search
        {
            options.album_context = self.held_album(external_id);
        }
        // Cache-mode fills are background plumbing, not a user gesture: they skip the
        // fetched-songs log, so they skip notifications for the same reason. So do songs fetched
        // ahead.
        let silence = options.suppress_notify || is_cache || options.prefetch;

        // The one length this download checks its files against, worked out before the lock so a
        // slow catalog never holds the other downloads up. A catalog that could not answer holds
        // a download one of whose people would hold for Deezer, before anything else runs.
        let Some(expected) = self.settle_expectation(external_id, &mut options, is_cache).await else {
            return Err(AcquisitionHeld {
                waiting_for: WaitingFor::Deezer,
                line: waiting_line(WaitingFor::Deezer).to_string(),
                files: Vec::new(),
                lidarr: Vec::new(),
                users: Vec::new(),
            }
            .into());
        };

        // Acquire the lock BEFORE checking existence to prevent races with concurrent requests.
        // The in-progress branch lets go early so it can wait without holding it; dropping the
        // permit is the release, so it can never be released twice.
        let mut permit = Some(self.lock(cancellation_token, options.wait_stop.as_ref()).await?);
        // This download's own record once it starts one, ended by it however it ends: a panic or
        // a dropped future ends it too.
        let mut record = None;

        // A download ahead has no row of its own; its lines go only to a heart's row that runs.
        let _hushed = options
            .prefetch
            .then(|| Hushed::new(self.services.tracker.as_ref(), external_provider, external_id));
        let outcome = self
            .download_locked(
                external_provider,
                external_id,
                &song_id,
                &options,
                is_cache,
                silence,
                expected,
                &mut permit,
                &mut record,
                cancellation_token,
            )
            .await;
        match outcome {
            Ok(path) => Ok(path),
            // Another download of the song is running: it is left alone.
            Err(e) if e.downcast_ref::<AheadBusy>().is_some() => Err(e),
            Err(e) => {
                // A download ahead leaves no record behind, so a heart waiting on it goes on to
                // get the song itself.
                if options.prefetch {
                    if let Some(record) = record.take() {
                        record.remove();
                    }
                    info!("Downloading {song_id} ahead failed: {e:#}");
                    return Err(e);
                }
                // Only a record of its own says it failed: a download that failed before it
                // started one (waiting, or refused) leaves the song's record to its download.
                if let Some(record) = record.take() {
                    record.fail(e.to_string(), tokio::time::Instant::now());
                }
                if e.downcast_ref::<ReplacementRejectedException>().is_some() {
                    info!("Replacement download {song_id} refused: {e}");
                } else if e.downcast_ref::<OperationCanceled>().is_some() {
                    // Stopped, or stopped waiting: not a failure.
                    info!("Download of {song_id} stopped");
                } else {
                    error!("Download failed for {song_id}: {e:#}");
                }
                Err(e)
            }
        }
    }

    /// Whether `path` is the Lidarr import offered for this song. Lidarr puts it in the library
    /// folder, at a path an earlier download of the song or Navidrome's scan may name too; it is
    /// the import, never a copy that was already here.
    fn is_offered_import(&self, external_id: &str, path: &str) -> bool {
        self.backend.offered_import(external_id).is_some_and(|offered| {
            crate::services::lidarr::lidarr_heart_acquisition_service::same_path(path, &offered)
        })
    }

    /// A file of the song already here becomes this download's, and its row closes on it. The
    /// owner's copy is never the pool's: a member's copy (with Family on or off) moves into the
    /// shared library, still one file, or None and the owner's copy is fetched as usual. A song
    /// fetched ahead moves nothing: any copy on disk means it is there. Answers where it is now.
    async fn already_here(
        &self,
        external_provider: &str,
        external_id: &str,
        path: String,
        pool_members: &Option<Vec<String>>,
        prefetch: bool,
    ) -> Option<String> {
        let existing = match (&self.services.family, pool_members) {
            (Some(placement), None) if !prefetch => placement.for_owner(&path).await?,
            _ => path,
        };
        info!("Song already downloaded: {existing}");
        // Navidrome shows a member's song at their link, never in the pool.
        let family = self.services.family.as_ref().filter(|f| f.pool_root().is_some());
        let shown = family
            .zip(pool_members.as_ref().and_then(|members| members.first()))
            .and_then(|(family, first)| family.link_path_for(&existing, first))
            .unwrap_or_else(|| existing.clone());
        self.track(|t| t.already_in_library(external_provider, external_id, None, None, Some(&shown)));
        Some(existing)
    }

    /// The download lock, until `cancellation_token` or `stop` is canceled.
    async fn lock(
        &self,
        cancellation_token: &CancellationToken,
        stop: Option<&CancellationToken>,
    ) -> anyhow::Result<SemaphorePermit<'_>> {
        #[cfg(test)]
        if self.download_lock.available_permits() == 0 {
            self.waits_on_another.send_modify(|waits| *waits += 1);
        }
        tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => Err(OperationCanceled.into()),
            _ = stopped(stop) => Err(OperationCanceled.into()),
            permit = self.download_lock.acquire() => Ok(permit.expect("the download lock is never closed")),
        }
    }

    /// Waits until the song's download in progress ends, however it ends. The wake is armed before
    /// the record is read, so an end that lands between the read and the wait still wakes it.
    /// Canceled by `cancellation_token`, or by `stop` when the waiter has one.
    async fn wait_for_record(
        &self,
        song_id: &str,
        cancellation_token: &CancellationToken,
        stop: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        #[cfg(test)]
        self.waits_on_another.send_modify(|waits| *waits += 1);
        loop {
            let mut ended = std::pin::pin!(self.active_downloads.ended());
            ended.as_mut().enable();
            if !self.is_in_progress(song_id) {
                return Ok(());
            }
            #[cfg(test)]
            self.at_record_wait().await;
            tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => return Err(OperationCanceled.into()),
                _ = stopped(stop) => return Err(OperationCanceled.into()),
                _ = ended => {}
            }
        }
    }

    /// The test's pause between a record waiter's read and its wait, when one is set.
    #[cfg(test)]
    async fn at_record_wait(&self) {
        let pause = self.wait_pause.lock().clone();
        if let Some(pause) = pause {
            pause().await;
        }
    }

    /// The song's file already here for this download. A heart's counts only a file that is
    /// theirs: one their own gate passed before, or the very library file one of them heard,
    /// which is already theirs and is never downloaded again. Another person's version, or a file
    /// nobody proved, is never theirs: their gate judges what is fetched instead. Every other
    /// download, a play's among them (a play never downloads over a copy that is here), takes the
    /// song's file as before.
    async fn already_downloaded(
        &self,
        external_provider: &str,
        external_id: &str,
        place: &AcquisitionPlace,
        exclude: Option<&str>,
    ) -> Option<String> {
        let is_excluded = |path: &str| {
            exclude.is_some_and(|offered| {
                crate::services::lidarr::lidarr_heart_acquisition_service::same_path(path, offered)
            })
        };
        let personal = matches!(
            place.origin,
            Some(AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart)
        ) && !place.gates.is_empty();
        if !personal {
            if let Some(path) = self
                .local_library
                .get_local_path_for_external_song(external_provider, external_id)
                .await
                .filter(|path| !is_excluded(path))
            {
                return Some(path);
            }
            if exclude.is_none() {
                return None;
            }
            let mut versions: Vec<_> = self
                .local_library
                .get_mappings()
                .await
                .into_iter()
                .filter(|mapping| {
                    mapping.external_provider == external_provider
                        && mapping.external_id == external_id
                        && !mapping.local_path.is_empty()
                        && !is_excluded(&mapping.local_path)
                        && file_exists(&mapping.local_path)
                })
                .collect();
            versions.sort_by_key(|mapping| std::cmp::Reverse(mapping.downloaded_at));
            return versions.into_iter().map(|mapping| mapping.local_path).next();
        }
        let heard_file =
            place
                .gates
                .iter()
                .find_map(|gate| match gate.heard.as_ref().map(|heard| &heard.source) {
                    Some(HeardSource::Library { path } | HeardSource::Acquired { path })
                        if !is_excluded(path) && file_exists(path) =>
                    {
                        Some(path.clone())
                    }
                    _ => None,
                });
        if heard_file.is_some() {
            return heard_file;
        }
        self.local_library
            .get_mappings()
            .await
            .into_iter()
            .filter(|mapping| {
                mapping.external_provider == external_provider
                    && mapping.external_id == external_id
                    && !is_excluded(&mapping.local_path)
                    && mapping
                        .heart
                        .as_ref()
                        .is_some_and(|heart| place.gates.iter().any(|gate| heart.is_for(&gate.user)))
            })
            .map(|mapping| mapping.local_path)
            .find(|path| file_exists(path))
    }

    #[allow(clippy::too_many_arguments)] // the locked half of one download, with all its inputs
    async fn download_locked<'a>(
        &'a self,
        external_provider: &str,
        external_id: &str,
        song_id: &str,
        options: &DownloadOptions,
        is_cache: bool,
        silence: bool,
        expected: ExpectedSeconds,
        permit: &mut Option<SemaphorePermit<'a>>,
        record: &mut Option<DownloadGuard<'a>>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<String> {
        // The family pool, while Family is on. A member's download lands there and is linked
        // into their library; with no members asking, the file goes to the shared library.
        let family = self.services.family.as_ref().filter(|f| f.pool_root().is_some());
        let pool_members = options.place.pool_members.clone().filter(|_| family.is_some());
        let flac_only = options.place.flac_only;
        // The library's copy is read now, while the file is fetched, when it is old or there is
        // none: the song joins an album of it once the file has landed.
        if !is_cache && !options.prefetch && options.replacement.is_none() {
            self.warm_library();
        }
        // A member's download waits while the pool folder is not the disk Octo placed members'
        // downloads on (its disk is not mounted).
        if let Some(family) = family
            && pool_members.is_some()
            && !family.placement_ready().await
        {
            anyhow::bail!("{}", crate::services::family::pool::POOL_NOT_READY);
        }

        // A file the download may take as it is: a real FLAC one for a request that wants only that.
        let takes = |path: &str| {
            file_exists(path)
                && (!flac_only || (is_flac_path(path) && !family.is_some_and(|f| f.made_from_lossy(path))))
        };
        // A file of the song that landed for someone else while this request waited behind theirs
        // is this download's only once its own gates pass it (below).
        let landed_first = judged_by_own(&options.place);

        let offered_import = self.backend.offered_import(external_id);

        // Check if already downloaded (skipped for cache mode, which checks the cache folder).
        // A replacement is always a fresh file: an existing one is what is being replaced.
        if !is_cache && options.replacement.is_none() {
            let existing = self
                .already_downloaded(
                    external_provider,
                    external_id,
                    &options.place,
                    offered_import.as_deref(),
                )
                .await
                .filter(|path| takes(path))
                .filter(|path| !(landed_first && options.place.landed.contains(path)))
                .filter(|path| !self.is_offered_import(external_id, path));
            if let Some(path) = existing
                && let Some(existing) = self
                    .already_here(
                        external_provider,
                        external_id,
                        path,
                        &pool_members,
                        options.prefetch,
                    )
                    .await
            {
                return Ok(existing);
            }
        } else if is_cache
            && let Some(cached) = self
                .get_cached_file_path(external_provider, external_id)
                .filter(|path| file_exists(path))
        {
            info!("Song found in cache: {cached}");
            // Update file access time for cache cleanup logic.
            touch_access_time(&cached);
            self.track(|t| t.complete(external_provider, external_id, None));
            return Ok(cached);
        }

        // Check if download in progress.
        if self.is_in_progress(song_id) {
            if options.prefetch {
                return Err(AheadBusy.into());
            }
            info!("Download already in progress for {song_id}, waiting...");
            // Let go of the lock while waiting.
            *permit = None;
            let stop = options.wait_stop.as_ref();
            self.wait_for_record(song_id, cancellation_token, stop).await?;
            let active = self.active_download(song_id);
            // One into members' own libraries alone left the shared library without the song,
            // however it ended: a download for the shared library starts over, and takes the copy
            // it left or fetches its own.
            let members_alone =
                pool_members.is_none() && !is_cache && active.as_ref().is_some_and(|active| active.pool_only);
            if !members_alone
                && let Some(DownloadInfo {
                    status: DownloadStatus::Completed,
                    local_path: Some(path),
                    ..
                }) = &active
            {
                return Ok(path.clone());
            }
            // A walk's track (one with a stop of its own) that waited on a download that failed
            // gets the song itself rather than give up with that download's error.
            let failed_for_walk = stop.is_some()
                && active
                    .as_ref()
                    .is_some_and(|active| active.status == DownloadStatus::Failed);
            // A download ahead ended, leaving no record: its file (if it got one) is in the
            // folder, so this download starts over, and takes it from there.
            if members_alone || failed_for_walk || active.is_none() {
                *permit = Some(self.lock(cancellation_token, stop).await?);
                // Someone who wants the file in the shared library joined that download since:
                // its file is the shared library's.
                if members_alone
                    && let Some(DownloadInfo {
                        status: DownloadStatus::Completed,
                        local_path: Some(path),
                        pool_only: false,
                        ..
                    }) = self.active_download(song_id)
                {
                    return Ok(path);
                }
                return Box::pin(self.download_locked(
                    external_provider,
                    external_id,
                    song_id,
                    options,
                    is_cache,
                    silence,
                    expected,
                    permit,
                    record,
                    cancellation_token,
                ))
                .await;
            }
            anyhow::bail!(
                "{}",
                active
                    .and_then(|a| a.error_message)
                    .unwrap_or_else(|| "Download failed".to_string())
            );
        }

        // The worker has it now. Looking the song up is the first part of the search.
        self.track(|t| {
            t.stage(
                external_provider,
                external_id,
                AcquisitionState::Searching,
                None,
                None,
            )
        });

        // In Album mode, fetch the full album first to ensure AlbumArtist is correctly set.
        let mut song: Option<Song> = None;
        // The album Album mode fetched, kept for the disc count a disc folder needs.
        let mut listed: Option<Album> = None;
        if self.settings.current().subsonic.download_mode == DownloadMode::Album
            && let Some(temp) = self.metadata.get_song(external_provider, external_id).await
            && let Some(album_id) = temp.album_id.as_deref().filter(|id| !id.is_empty())
            && let Some(album_external_id) = self
                .backend
                .extract_external_id_from_album_id(album_id)
                .filter(|id| !id.is_empty())
            && let Some(album) = self
                .metadata
                .get_album(external_provider, &album_external_id)
                .await
        {
            // Find the track in the album.
            song = album
                .songs
                .iter()
                .find(|s| s.external_id.as_deref() == Some(external_id))
                .cloned();
            listed = Some(album);
        }

        // Fallback to individual song fetch if not in Album mode or album fetch failed.
        if song.is_none() {
            song = self.metadata.get_song(external_provider, external_id).await;
        }
        let Some(mut song) = song else {
            anyhow::bail!("Song not found");
        };
        // A track of an album being fetched whole is filed by that album: the song an id resolves
        // to names whichever album last listed its recording, and a larger edition holding the
        // same recording lists it at another place.
        if let Some(context) = &options.album_context {
            let listed_as = song.album.clone();
            if context.place(external_id, &mut song)
                && !dotnet::is_blank(&listed_as)
                && SongIdentity::key(&listed_as) != SongIdentity::key(&song.album)
            {
                info!(
                    "'{} - {}' is filed under '{}', the album being fetched, not '{listed_as}'",
                    song.artist, song.title, song.album
                );
            }
        }
        self.track(|t| {
            t.describe(
                external_provider,
                external_id,
                Some(&song.artist),
                Some(&song.title),
                Some(&song.album),
            )
        });

        // The song carries the download's expectation as its length from here on.
        song.duration = as_i32(&expected);
        let lengths = self.length_catalog();
        let new_download = |song: Song| TrackDownload {
            expected_seconds: expected,
            lengths: lengths.clone(),
            track_id: external_id.to_string(),
            song,
            suppress_notify: silence,
            source_override: options.source_override,
            upgrade_search: options.upgrade_search,
            replacing_path: options.replacement.as_ref().map(|r| r.original_path.clone()),
            fetched_from: None,
            fetched_video: None,
            muted: false,
            flac_only,
            ahead: options.prefetch,
            held_files: options.place.held_files.clone(),
            held_lidarr: options.place.held_lidarr.clone(),
            origin: options.place.origin,
            gates: options.place.gates.clone(),
            live_gates: options.place.live_gates.clone(),
            acquisition_key: acquisition_key(external_provider, external_id, flac_only),
            ledger: options.place.ledger.clone(),
            requested_by: options.requested_by.clone().unwrap_or_default(),
            deny: options.place.deny.clone(),
            keep_anyway: options.place.keep_anyway,
            keep_for: options.place.keep_for.clone(),
            held_for_others: options.place.held_for_others,
            lossless_member: options.place.lossless_member,
            artist_free: false,
            import_rule: options.place.import_rule,
            names_rerun: false,
        };

        // A file of the song that landed for someone else while this request waited behind theirs
        // is judged by this download's own gates first: one they pass is this download's, and
        // nothing is downloaded again; one they refuse is never taken as this song's copy below,
        // and the download fetches its own.
        let mut passed_over: Vec<String> = Vec::new();
        if landed_first && !is_cache && options.replacement.is_none() && !options.upgrade_search {
            for path in options.place.landed.iter().filter(|path| takes(path)) {
                let mut judged = new_download(song.clone());
                let passes = self.backend.judge_landed(self, &mut judged, path).await;
                if passes == Some(false) {
                    info!(
                        "'{} - {}' landed for someone else at {path}, and this download's own check does not pass it; it fetches its own",
                        song.artist, song.title
                    );
                    passed_over.push(path.clone());
                    continue;
                }
                if passes == Some(true) {
                    info!(
                        "'{} - {}' landed for someone else at {path}, and this download's own check passes it; nothing is downloaded again",
                        song.artist, song.title
                    );
                }
                if let Some(existing) = self
                    .already_here(
                        external_provider,
                        external_id,
                        path.clone(),
                        &pool_members,
                        options.prefetch,
                    )
                    .await
                {
                    return Ok(existing);
                }
            }
        }

        // Never a second copy of a song already in the library; a lossy one is queued for a
        // higher quality copy instead. Not for a replacement or a Better quality search, which
        // exist to download a song that is already there.
        // A song fetched ahead is never one the library has in any quality: it plays from there.
        if !is_cache
            && options.replacement.is_none()
            && !options.upgrade_search
            && (self.settings.current().subsonic.skip_owned_songs || options.prefetch)
            && let Some(ownership) = &self.services.ownership
            && let Some(owned) = ownership
                .find_excluding(
                    Some(&song.artist),
                    Some(&song.title),
                    song.duration,
                    Some(&song.album),
                    offered_import.as_deref(),
                )
                .await
                .filter(|owned| !flac_only || owned.lossless || options.prefetch)
                .filter(|owned| !passed_over.contains(&owned.absolute_path))
                .filter(|owned| !self.is_offered_import(external_id, &owned.absolute_path))
        {
            let decision = LibraryOwnership::decide(
                Some(&owned),
                self.source_can_be_lossless(options.source_override),
                self.better_quality_for(options.requested_by.as_deref()),
            );
            if decision == OwnedDecision::KeepAndUpgrade && !options.prefetch {
                self.queue_upgrade_for(&owned, &song, options.requested_by.as_deref().unwrap_or_default());
            }
            info!(
                "'{} - {}' is already in your library ({}) at {}; not downloading another copy{}",
                song.artist,
                song.title,
                owned.suffix,
                owned.absolute_path,
                if decision == OwnedDecision::KeepAndUpgrade {
                    ", looking for a higher quality one instead"
                } else {
                    ""
                }
            );
            self.track(|t| {
                t.log(
                    external_provider,
                    external_id,
                    acquisition_event_kinds::LIBRARY,
                    &format!(
                        "Already in your library as {}, so no second copy",
                        dotnet::to_upper_invariant(&owned.suffix)
                    ),
                    (decision == OwnedDecision::KeepAndUpgrade)
                        .then_some("A higher quality copy is being looked for instead"),
                )
            });
            self.track(|t| {
                t.already_in_library(
                    external_provider,
                    external_id,
                    Some(&song.artist),
                    Some(&song.title),
                    Some(&owned.absolute_path),
                )
            });
            return Ok(owned.absolute_path);
        }

        // A song a family member already has on disk is never downloaded again: another member
        // gets a link to the same file, and the shared library takes the file over. A download
        // judged by its own people's gates takes that file only as it takes one that landed for
        // someone else: their gates judge it first, and one they refuse is passed over.
        let family_file = match family {
            Some(family) if !is_cache && options.replacement.is_none() && !options.upgrade_search => family
                .find_song(external_provider, external_id, &song)
                .await
                .filter(|found| !flac_only || found.is_real_flac())
                .filter(|found| !passed_over.contains(&found.path)),
            _ => None,
        };
        let family_file = match family_file {
            Some(found) if landed_first => {
                let passes = self
                    .backend
                    .judge_landed(self, &mut new_download(song.clone()), &found.path)
                    .await;
                if passes == Some(false) {
                    info!(
                        "'{} - {}' is on disk for the family at {}, and this download's own check does not pass it; it fetches its own",
                        song.artist, song.title, found.path
                    );
                    passed_over.push(found.path.clone());
                    None
                } else {
                    Some(found)
                }
            }
            found => found,
        };
        if let Some(family) = family
            && let Some(found) = family_file
            && let Some(path) = match &pool_members {
                Some(_) => Some(found.path.clone()),
                None if options.prefetch => Some(found.path.clone()),
                None => family.for_owner(&found.path).await,
            }
        {
            info!(
                "'{} - {}' is already on disk for the family at {path}; not downloading another copy",
                song.artist, song.title
            );
            self.track(|t| {
                t.log(
                    external_provider,
                    external_id,
                    acquisition_event_kinds::LIBRARY,
                    "Already on disk for the family, so no second copy",
                    None,
                )
            });
            let shown = pool_members
                .as_ref()
                .and_then(|members| members.first())
                .and_then(|first| family.link_path_for(&path, first))
                .unwrap_or_else(|| path.clone());
            self.track(|t| {
                t.already_in_library(
                    external_provider,
                    external_id,
                    Some(&song.artist),
                    Some(&song.title),
                    Some(&shown),
                )
            });
            return Ok(path);
        }

        let keep_for = *self.finished_for.lock();
        *record = Some(self.active_downloads.start(
            song_id.to_string(),
            DownloadInfo {
                song_id: song_id.to_string(),
                external_id: external_id.to_string(),
                external_provider: external_provider.to_string(),
                status: DownloadStatus::InProgress,
                started_at: Utc::now(),
                ahead: options.prefetch,
                pool_only: pool_members.is_some() && !options.prefetch,
                ..Default::default()
            },
            options.place.live_shared.clone(),
            tokio::time::Instant::now(),
            keep_for,
        ));

        // The TRANSFER is cancellable. Everything below it is the FINALIZE phase and
        // deliberately is not: once bytes exist on disk, tagging, registration and the rescan
        // must all run or the file becomes an orphan that Octo has no record of. A client giving
        // up on a slow download used to abort exactly here, which is why a completed download
        // could never be played.
        // A user who asked for this track to be removed meant it.
        if let Some(journal) = &self.services.action_journal
            && journal.is_never_requested(Some(&song.artist), Some(&song.title))
        {
            info!(
                "Skipping '{} - {}': it was removed with Delete from disk, so it is not downloaded again. \
                 Put it back from the trash, or choose Allow downloading again beside it in the Library \
                 actions history on the dashboard.",
                song.artist, song.title
            );
            anyhow::bail!(
                "'{} - {}' was removed with Delete from disk, so it is not downloaded again; put it back \
                 from the trash, or allow downloading it again in the dashboard's Library actions history",
                song.artist,
                song.title
            );
        }

        // Snapshot before anything can correct it: with NameFromMatch off this is still what
        // names the file, which is how every existing library was built.
        let requested = RequestedIdentity {
            track_id: external_id.to_string(),
            ..RequestedIdentity::new(&song.artist, &song.title, &song.album, song.track)
        };
        self.start_album_pick(&song, &requested);

        // A song fetched ahead earlier is taken from its folder instead of downloaded again, with
        // what its download learned, and finalized exactly as a fresh download. A person's keep
        // takes it only when it is the very copy they heard.
        let promoted = if options.prefetch
            || options.replacement.is_some()
            || options.upgrade_search
            || (options.place.keep_anyway && !heard_an_ahead_copy(&options.place))
        {
            None
        } else {
            self.promote_ahead(external_provider, external_id, &mut song, &options.place)
        };

        // A heart's or a play's gates judge a song fetched ahead before it is kept; one they pass
        // over is gone, and the download runs.
        let gated = matches!(
            options.place.origin,
            Some(AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart | AcquisitionOrigin::Play)
        ) && !options.place.gates.is_empty();
        let promoted = match promoted {
            Some((landed, fetched_from, identity)) if gated => {
                let mut judged = new_download(song.clone());
                if self
                    .backend
                    .judge_ahead(self, &mut judged, &landed, identity)
                    .await
                {
                    song = judged.song;
                    Some((landed, fetched_from))
                } else {
                    let _ = std::fs::remove_file(&landed);
                    None
                }
            }
            Some((landed, fetched_from, identity)) => {
                self.backend
                    .judge_ahead_joiners(&new_download(song.clone()), &landed, identity)
                    .await;
                Some((landed, fetched_from))
            }
            None => None,
        };

        let (transferred, fetched_from, fetched_video, muted) = match promoted {
            Some((landed, fetched_from)) => (Ok(landed), fetched_from, None, false),
            None => {
                // Parallel only once slskd has proven it files each download in its own folder;
                // until then the lock is held through the transfer exactly as before. The
                // in-progress marker above keeps a second request for this song waiting either
                // way, and the limiter counts every transfer, album walks and hearts outside the
                // queue included.
                let mut slot = None;
                if let Some(concurrency) = &self.services.concurrency
                    && concurrency.current() > 1
                {
                    *permit = None;
                    slot = concurrency
                        .transfers()
                        .enter(&CancellationToken::new())
                        .await
                        .ok();
                }
                let mut download = new_download(song);
                let transferred = self
                    .backend
                    .download_track(self, &mut download, cancellation_token)
                    .await;
                drop(slot);
                let TrackDownload {
                    song: downloaded,
                    fetched_from,
                    fetched_video,
                    muted,
                    ..
                } = download;
                song = downloaded;
                (transferred, fetched_from, fetched_video, muted)
            }
        };
        // The transfer's check may have named another album holding the same recording; the
        // track stays at its place on the album being fetched.
        if let Some(context) = &options.album_context {
            context.place(external_id, &mut song);
        }
        let mut landed_path = transferred?;
        Self::ensure_on_disk(Some(&landed_path))?;
        if options.place.keep_anyway {
            kept_by_you(&mut song);
        }
        // Placing, tagging and registering touch the library and the mapping file, and those stay
        // one at a time.
        if permit.is_none() {
            *permit = Some(
                self.download_lock
                    .acquire()
                    .await
                    .expect("the download lock is never closed"),
            );
        }
        // A file named for another format than it holds is renamed before anything reads it by
        // its name: the tagger chooses how to write by the extension.
        let extension_fix = self.fix_landed_extension(&landed_path, external_provider, external_id);
        if let Some(fix) = &extension_fix {
            landed_path = fix.path.clone();
        }
        // Asked for a real FLAC copy: anything else, or a FLAC the spectrum check found was made
        // from lossy audio, is thrown away rather than kept.
        if flac_only && (!is_flac_path(&landed_path) || song.transcoded_from.is_some()) {
            warn!(
                "'{} - {}' had to be a real FLAC copy, and {landed_path} is not one; discarding it",
                song.artist, song.title
            );
            let _ = std::fs::remove_file(&landed_path);
            anyhow::bail!(NO_REAL_FLAC);
        }
        song.local_path = Some(landed_path.clone());
        self.track(|t| {
            t.stage(
                external_provider,
                external_id,
                AcquisitionState::Importing,
                None,
                None,
            )
        });
        let finalize = std::time::Instant::now();

        // The loudness is measured while the file is identified: ffmpeg works the disk and the
        // lookups work the network, so the two overlap. Both finish before the file is placed,
        // since nothing may read a file while it moves.
        let loudness = self.start_loudness(&landed_path);

        // One layout and one root for the whole download, so the album folder identify looks in
        // for a sibling is the one placement files into, whatever the settings say meanwhile.
        let placing_root = pool_members
            .as_ref()
            .and(family)
            .and_then(|family| family.pool_root());
        let _ = requested.placing.set(Placing {
            walk: options.album_context.is_some(),
            scope: PlacedScope::of(pool_members.as_deref().filter(|_| placing_root.is_some())),
            // Not for a fetch ahead, a cache fill or a replacement, which are no new song of the
            // library.
            library_route: !is_cache && !options.prefetch && options.replacement.is_none(),
            ..self.placing_for(placing_root.as_deref())
        });

        // Identify before the file is placed: the album the chooser settles on names the folder
        // (#50) and its main artist names the artist folder (#49). Reads only; nothing is written
        // to the file until it sits where it will stay.
        self.identify(
            &mut song,
            &requested,
            &landed_path,
            options.album_context.as_deref(),
        )
        .await;
        if let (Some(fix), Some(plan)) = (&extension_fix, song.tag_plan.as_mut()) {
            plan.notes.push(format!(
                "renamed from {} to {}: the file is {}",
                fix.from, fix.to, fix.format
            ));
        }
        self.apply_loudness(&mut song, loudness, &landed_path).await;
        self.learn_disc_count(
            &mut song,
            &requested,
            external_provider,
            external_id,
            listed.as_ref(),
        )
        .await;
        let identified = [
            (!dotnet::is_blank(&song.album)).then(|| match song.year.filter(|y| *y > 0) {
                Some(year) => format!("on {} ({year})", song.album),
                None => format!("on {}", song.album),
            }),
            song.tag_plan
                .as_ref()
                .map(|plan| format!("{} match", dotnet::to_lower_invariant(plan.confidence.name()))),
            song.verification
                .as_ref()
                .filter(|v| v.verdict == octo_core::fingerprint::VerificationVerdict::Confirmed)
                .map(|_| "AcoustID agrees".to_string()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("; ");
        self.track(|t| {
            t.log(
                external_provider,
                external_id,
                acquisition_event_kinds::TAGS,
                &format!("Identified as {} - {}", song.artist, song.title),
                Some(&identified),
            )
        });

        // Placed from the Song, so the path and the tags come from one decision (#48). The file
        // used to be moved inside the backend's download, before any of this was known. A
        // library action's replacement is staged where no scan looks, and moved in only once it
        // carries the original's identity and has passed.
        // A member's download is filed in the family pool by the same layout.
        let pool_root = pool_members
            .as_ref()
            .and(family)
            .and_then(|family| family.pool_root());
        let ahead_folder = options.ahead_folder.as_deref().filter(|_| options.prefetch);
        // The people a file held for a Lidarr follow waits for: those whose own gate it went
        // through, else whoever asked.
        let asked: Vec<&str> = if options.place.gates.is_empty() {
            options
                .requested_by
                .iter()
                .flatten()
                .map(|user| user.trim())
                .collect()
        } else {
            options.place.gates.iter().map(|gate| gate.user.trim()).collect()
        };
        let mut waiting_for_it: Vec<String> = Vec::new();
        for user in asked {
            if !user.is_empty()
                && !waiting_for_it
                    .iter()
                    .any(|known| dotnet::eq_ignore_case(known, user))
            {
                waiting_for_it.push(user.to_string());
            }
        }
        let mut placement = match (&options.replacement, &pool_root, ahead_folder) {
            (_, _, Some(folder)) => Placement::new(
                self.place_ahead(&landed_path, folder, external_provider, external_id)?,
                false,
            ),
            (None, None, None) => {
                self.place_or_hold(
                    &song,
                    &requested,
                    &landed_path,
                    None,
                    options.source_override,
                    &waiting_for_it,
                )
                .await
            }
            (None, Some(root), None) => {
                self.place_or_hold(
                    &song,
                    &requested,
                    &landed_path,
                    Some(root),
                    options.source_override,
                    &waiting_for_it,
                )
                .await
            }
            (Some(_), _, None) => self.stage_replacement(&landed_path)?,
        };
        if let Some(why) = placement.failed.as_deref() {
            // Kept where it landed, the file would sit where no scan looks and be swept a day
            // later, recorded as in the library: the download fails instead, and the next source
            // runs.
            anyhow::bail!("The song could not be filed in the library: {why}");
        }
        let mut local_path = placement.path.clone();
        song.local_path = Some(local_path.clone());
        song.layout_values = placement.values.clone().map(Box::new);
        // The album's facts from the file of the folder the song joined that placement read
        // under its lock (a tidy rename or a family pool promotion can have made that folder
        // since identify looked); the values it was named from already carry them. A walk's
        // placement takes none: the walk keeps the facts it settled on itself.
        if let Some(sibling) = placement.pinned.as_ref() {
            self.pin_to_folder(&mut song, sibling);
        }
        // Again after placement: identification takes seconds, and placement hands back the old
        // path when the file is missing rather than failing.
        Self::ensure_on_disk(Some(&local_path))?;
        if let (Some(context), Some(plan)) = (&options.album_context, &song.tag_plan) {
            context.set_loudness(
                &local_path,
                plan.integrated_lufs
                    .map(|lufs| Loudness::new(lufs, 0.0, plan.true_peak_dbfs.unwrap_or(0.0))),
            );
        }

        // Rich tags and real album art, written where the file will stay. Downloads otherwise
        // arrive bare (YouTube: artist/title and a video thumbnail; Soulseek: whatever the peer
        // tagged), so this is what makes every fetched song a properly-tagged library citizen.
        let writing = std::time::Instant::now();
        let replacing = options.replacement.as_ref().map(|r| r.original_path.clone());
        let cover = self
            .write_metadata_replacing(&local_path, &mut song, replacing.as_deref())
            .await;
        // The tags the names came from, as written, so the File layout task sees a later edit:
        // read back from the file the way the task reads it, since the writer leaves some of
        // them otherwise than the song says (an album artist it fills in, a release type in
        // several values, a disc count only beside a disc number).
        if let Some(mut values) = song.layout_values.take() {
            let written = octo_media::tags::TagFile::open(&local_path)
                .ok()
                .map(|file| crate::services::common::album_identity::LayoutTags::read(&file));
            values.tags = Some(
                written
                    .map(|tags| tags.snapshot())
                    .unwrap_or_else(|| TagSnapshot::of_song(&song)),
            );
            song.layout_values = Some(values);
        }
        if ahead_folder.is_some() {
            let kept = self.keep_ahead(
                external_provider,
                external_id,
                &local_path,
                song,
                (fetched_from.as_deref(), fetched_video.as_deref()),
            );
            // A download ahead leaves no record behind, so a heart waiting on it takes the file
            // from the folder.
            if let Some(record) = record.take() {
                record.remove();
            }
            return Ok(kept);
        }
        if let Some(replacement) = &options.replacement {
            placement = self
                .reveal_replacement(&song, &requested, &local_path, replacement)
                .await?;
            local_path = placement.path.clone();
            song.local_path = Some(local_path.clone());
            self.track(|t| {
                t.log(
                    external_provider,
                    external_id,
                    acquisition_event_kinds::LIBRARY,
                    "Swapped in where your old copy was",
                    Some("It keeps the old copy's place in Navidrome, so plays and favorites stay"),
                )
            });
        }
        if let Some(context) = &options.album_context {
            context.set_placed(&local_path, &song);
        }
        if !is_cache {
            self.write_sidecars(&song, &placement, cover.as_deref());
        }
        if let Some(plan) = song.tag_plan.as_deref_mut() {
            plan.stage_seconds
                .insert("write".to_string(), writing.elapsed().as_secs_f64());
            plan.stage_seconds
                .insert("total".to_string(), finalize.elapsed().as_secs_f64());
        }
        if let Some(plan) = song.tag_plan.as_deref() {
            info!("{}", plan.describe_song(&song));
            if finalize.elapsed() > Self::FINALIZE_BUDGET {
                let stages: Vec<String> = plan
                    .stage_seconds
                    .iter()
                    .map(|(stage, seconds)| {
                        format!("{stage} {}s", dotnet::format_optional_decimals(*seconds, 1))
                    })
                    .collect();
                warn!(
                    "finalizing '{} - {}' took {:.1}s; stages: {}",
                    song.artist,
                    song.title,
                    finalize.elapsed().as_secs_f64(),
                    stages.join(", ")
                );
            }
        }

        if let Some(seconds) = octo_media::tags::TagFile::open(&local_path)
            .ok()
            .map(|file| file.duration_seconds())
            .filter(|&seconds| seconds > 0)
        {
            self.metadata.remember_file_length(external_id, seconds);
        }
        if !is_cache && let Some(arrivals) = &self.services.arrivals {
            arrivals.arrived(&key_of(external_provider, external_id), &local_path);
        }
        // A file filed in the library (not one held back, which has no layout values, and not a
        // replacement, which noted its own place) is kept as placed until the library lists it.
        if !is_cache
            && options.replacement.is_none()
            && let Some(values) = song.layout_values.as_deref()
        {
            let scope = PlacedScope::of(pool_members.as_deref().filter(|_| pool_root.is_some()));
            let album_id = song
                .joins_album
                .as_ref()
                .and_then(|grouping| grouping.album_id.as_deref());
            self.note_placed(values, &local_path, scope, album_id);
        }

        if let Some(record) = record.as_ref() {
            record.complete(&local_path, tokio::time::Instant::now());
        }

        // Check if this track belongs to a playlist and update M3U.
        if let Some(playlists) = &self.services.playlist_sync
            && let Some(playlist_id) = playlists.get_playlist_id_for_track(song_id)
        {
            info!("Track {song_id} belongs to playlist {playlist_id}, adding to M3U");
            // A tidy rewriting playlist files finishes first, so neither change is lost.
            let _playlists = PLAYLISTS.lock().await;
            if let Err(e) = playlists
                .add_track_to_m3u(&playlist_id, &song, &local_path, false)
                .await
            {
                warn!("Failed to update playlist M3U for track {song_id}: {e}");
            }
        }

        // Only register and scan if NOT in cache mode.
        if !is_cache {
            self.local_library
                .register_downloaded_song_as(&song, &local_path, kept_heart(&options.place, &song))
                .await?;
            // A pool file is recorded and linked for every member who asked (their libraries
            // are scanned one by one); Navidrome shows it at the first member's link. One judged
            // by its own people's checks, or kept by its person, is theirs alone: it never
            // replaces anyone else's copy of the song.
            let personal = judged_by_own(&options.place) || options.place.keep_anyway;
            let pooled = match (family, &pool_members, &pool_root) {
                (Some(family), Some(members), Some(_)) => Some(
                    family
                        .placed(
                            &local_path,
                            &song,
                            external_provider,
                            external_id,
                            members,
                            personal,
                        )
                        .await
                        .unwrap_or_else(|| local_path.clone()),
                ),
                _ => None,
            };
            self.record_history(
                &song,
                &local_path,
                silence || muted,
                fetched_from.as_deref(),
                options.requested_by.as_deref(),
                Some(&key_of(external_provider, external_id)),
            )
            .await;
            // A keyless replacement's file the clip could not prove is the Admission's to refuse or
            // keep; it raises no Review question (a keyed install never stores `KeylessUnproven`).
            let admission_decides = (options.replacement.is_some()
                || options.place.origin
                    == Some(octo_core::fingerprint::heart_gate::AcquisitionOrigin::Replacement))
                && song.verification.as_deref().is_some_and(|verdict| {
                    verdict.reason == octo_core::fingerprint::InconclusiveReason::KeylessUnproven
                });
            if pooled.is_none() && !admission_decides {
                self.ask_for_review(&song, &local_path, options.requested_by.as_deref());
            }
            let shown = pooled.clone().unwrap_or_else(|| local_path.clone());
            self.track(|t| {
                t.imported(
                    external_provider,
                    external_id,
                    Some(&song.artist),
                    Some(&song.title),
                    Some(&shown),
                )
            });

            // Trigger a Subsonic library rescan (with debounce). The pool is no library: its
            // members' libraries were scanned when the file was linked.
            if pooled.is_none() {
                let library = Arc::clone(&self.local_library);
                tokio::spawn(async move {
                    library.trigger_library_scan(false).await;
                });
            }

            // If download mode is Album and triggering is enabled, start background download of
            // remaining tracks.
            if pooled.is_none()
                && options.trigger_album_download
                && self.settings.current().subsonic.download_mode == DownloadMode::Album
                && let Some(album_id) = song.album_id.as_deref().filter(|id| !id.is_empty())
                && let Some(album_external_id) = self
                    .backend
                    .extract_external_id_from_album_id(album_id)
                    .filter(|id| !id.is_empty())
            {
                info!("Download mode is Album, triggering background download for album {album_external_id}");
                let me = self.arc();
                let (exclude, source, requested_by) = (
                    external_id.to_string(),
                    options.source_override,
                    // The album walk is still this user's star, so every track it pulls in is
                    // attributed to them too.
                    options.requested_by.clone(),
                );
                tokio::spawn(async move {
                    let token = CancellationToken::new();
                    let walk = me.download_remaining_album_tracks(
                        &album_external_id,
                        &exclude,
                        source,
                        false,
                        &token,
                        requested_by,
                    );
                    if let Err(e) = walk.await {
                        error!(
                            "Failed to download remaining album tracks for album {album_external_id}: {e:#}"
                        );
                    }
                });
            }
        } else {
            info!("Cache mode: skipping library registration and scan");
            self.track(|t| t.complete(external_provider, external_id, None));
        }

        info!("Download completed: {local_path}");
        Ok(local_path)
    }

    /// How many discs the song's album has, for a layout that names `{Disc}`, when identification
    /// left it unknown: the most discs the album Album mode fetched lists, else the most one
    /// listing of the song's catalog album lists, waited for at most [`Self::DISC_COUNT_WAIT`].
    /// Taken only from a listing of the album the song is filed under (its title's key is the
    /// album's), and written to the song, so DISCTOTAL carries it. A listing that does not come
    /// leaves the count unknown.
    async fn learn_disc_count(
        &self,
        song: &mut Song,
        requested: &RequestedIdentity,
        provider: &str,
        external_id: &str,
        listed: Option<&Album>,
    ) {
        if song.total_discs.is_some_and(|count| count > 0) || dotnet::is_blank(&song.album) {
            return;
        }
        let layout = self.layout_of(requested);
        if ![LayoutKind::Album, LayoutKind::Single, LayoutKind::Compilation]
            .into_iter()
            .any(|kind| layout.template(kind).uses(Field::Disc))
        {
            return;
        }
        let fetched;
        let album = match listed {
            Some(album) => Some(album),
            None => {
                let Some(album_id) = song
                    .album_id
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .and_then(|id| self.backend.extract_external_id_from_album_id(id))
                    .filter(|id| !id.is_empty())
                else {
                    return;
                };
                let wait = *self.disc_count_wait.lock();
                fetched = match tokio::time::timeout(wait, self.metadata.get_album(provider, &album_id)).await
                {
                    Ok(album) => album,
                    Err(_) => {
                        info!(
                            "The catalog did not list '{}' within {}s, so its disc count stays unknown",
                            song.album,
                            wait.as_secs()
                        );
                        None
                    }
                };
                fetched.as_ref()
            }
        };
        let Some(album) =
            album.filter(|album| SongIdentity::key(&album.title) == SongIdentity::key(&song.album))
        else {
            return;
        };
        let Some(count) = album
            .songs
            .iter()
            .filter_map(|listed| listed.disc_number)
            .filter(|disc| *disc > 0)
            .max()
        else {
            return;
        };
        song.total_discs = Some(count);
        if song.disc_number.is_none() {
            song.disc_number = album
                .songs
                .iter()
                .find(|listed| listed.external_id.as_deref() == Some(external_id))
                .and_then(|listed| listed.disc_number)
                .filter(|disc| *disc > 0);
        }
        debug!(
            "'{}' has {count} disc(s), as its catalog listing says",
            song.album
        );
    }

    /// Takes a song fetched ahead into a staging folder of its own under the incoming folder (a
    /// copy, when the song is playing now), and gives the song back what its download learned.
    /// The staged path and the source that brought it, or None when there is no such song (or
    /// it could not be taken, and the song is downloaded as usual). While a person's pick stands
    /// for the song, a copy judged against another video is not taken (and goes), unless one of
    /// `place`'s gates heard that very copy.
    fn promote_ahead(
        &self,
        external_provider: &str,
        external_id: &str,
        song: &mut Song,
        place: &AcquisitionPlace,
    ) -> Option<(String, Option<String>, HeardSource)> {
        let prefetched = self.services.prefetched.as_ref()?;
        if !prefetched.has(external_provider, external_id) {
            return None;
        }
        let staging = Path::new(&self.download_path())
            .join(crate::services::soulseek::soulseek_download_service::INCOMING_FOLDER_NAME)
            .join("prefetch")
            .join(uuid::Uuid::new_v4().simple().to_string());
        if let Err(e) = std::fs::create_dir_all(&staging) {
            warn!(
                "Could not make {}: {e}; downloading the song again",
                staging.display()
            );
            return None;
        }
        let name = crate::services::prefetch::file_name(external_provider, external_id, "flac");
        let Some(taken) = prefetched.take(external_provider, external_id, &staging.join(name)) else {
            let _ = std::fs::remove_dir(&staging);
            return None;
        };
        // The copy's own identity, as a heard copy of it is recorded: the same entry under the same
        // key, made ready from the same file.
        let identity = HeardSource::Copy {
            key: format!("{external_provider}:{external_id}"),
            ready_at: taken.sidecar.ready_at,
            source_file: taken.sidecar.source_file.clone(),
        };
        let heard_it = place
            .gates
            .iter()
            .any(|gate| gate.heard.as_ref().is_some_and(|heard| heard.source == identity));
        if !heard_it
            && let Some(registry) = &self.services.id_registry
            && crate::services::you_tube::stream_versions::copy_is_another_version(
                registry,
                external_id,
                taken.sidecar.judged_video.as_deref(),
            )
        {
            info!(
                "'{} - {}' was downloaded ahead as another version than the one chosen; downloading the chosen one",
                song.artist, song.title
            );
            let _ = std::fs::remove_file(&taken.path);
            let _ = std::fs::remove_dir(&staging);
            return None;
        }
        song.transcoded_from = taken.sidecar.transcoded_from.clone();
        song.source_peer = taken.sidecar.source_peer.clone().or(song.source_peer.take());
        song.source_file = taken.sidecar.source_file.clone().or(song.source_file.take());
        song.verification = taken.verification();
        info!(
            "'{} - {}' was downloaded ahead earlier; keeping that copy",
            song.artist, song.title
        );
        self.track(|t| {
            t.log(
                external_provider,
                external_id,
                acquisition_event_kinds::LIBRARY,
                "Downloaded ahead earlier, so no second download",
                None,
            )
        });
        Some((
            taken.path.to_string_lossy().into_owned(),
            taken.sidecar.fetched_from.clone(),
            identity,
        ))
    }

    /// The end of a download ahead: its facts beside the file in the folder (with the source it
    /// came from and, for YouTube, its video) and the folder's index told, before its record goes,
    /// so a heart waiting on it takes the file from there.
    fn keep_ahead(
        &self,
        external_provider: &str,
        external_id: &str,
        local_path: &str,
        song: Song,
        (fetched_from, fetched_video): (Option<&str>, Option<&str>),
    ) -> String {
        let path = Path::new(local_path);
        if let Some(seconds) = octo_media::tags::TagFile::open(local_path)
            .ok()
            .map(|file| file.duration_seconds())
            .filter(|&seconds| seconds > 0)
        {
            self.metadata.remember_file_length(external_id, seconds);
        }
        let sidecar = AheadSidecar {
            video_id: fetched_video.map(str::to_string),
            // The song's video as its identity was checked now: a person's choice is served only
            // from a copy judged against it.
            judged_video: self.metadata.song_video(external_id),
            ..AheadSidecar::of(
                external_provider,
                external_id,
                path,
                &song,
                fetched_from,
                Utc::now(),
            )
        };
        if let Err(e) = write_sidecar(path, &sidecar) {
            warn!("Could not write what was learned beside {local_path}: {e}");
        }
        if let Some(prefetched) = &self.services.prefetched {
            prefetched.kept(external_provider, external_id, path, song.verification.clone());
        }
        info!(
            "Downloaded ahead: {} - {} ({})",
            song.artist, song.title, sidecar.format
        );
        local_path.to_string()
    }

    fn is_in_progress(&self, song_id: &str) -> bool {
        self.active_downloads.is_in_progress(song_id)
    }

    // ---- the album walk -------------------------------------------------------------------

    /// The newest album being fetched song by song that lists this track.
    fn held_album(&self, external_id: &str) -> Option<Arc<AlbumTagContext<Loudness>>> {
        self.held_albums
            .lock()
            .iter()
            .rev()
            .find(|(_, held)| held.lists(external_id))
            .map(|(_, held)| Arc::clone(held))
    }

    /// Holds an album's listing while its tracks are fetched song by song, each as one of a walk.
    /// Answers the hold's number, which ends it.
    pub fn hold_album(&self, album: &Album) -> u64 {
        let context = AlbumTagContext::<Loudness>::new(
            album.external_id.as_deref().or(Some(album.id.as_str())),
            &album.title,
            Some(&album.artist),
        )
        .with_listing(album);
        let hold = self.next_hold.fetch_add(1, Ordering::SeqCst);
        self.held_albums.lock().push((hold, Arc::new(context)));
        hold
    }

    /// Ends the hold `hold` of [`Self::hold_album`]: every track fetched under it gets the
    /// album-level tags its tracks settled on. The hold goes before anything is awaited.
    pub async fn finish_held_album(&self, album: &Album, hold: u64) {
        let context = self.take_held_album(hold);
        if let Some(context) = context
            && self.settle_album_tags(&context, &album.title) > 0
        {
            self.local_library.trigger_library_scan(true).await;
        }
    }

    /// Ends the hold `hold` of [`Self::hold_album`] with nothing settled: its run ended some other
    /// way (it failed, panicked or was dropped).
    pub fn let_go_held_album(&self, hold: u64) {
        self.take_held_album(hold);
    }

    /// Takes the hold `hold` out of the held listings.
    fn take_held_album(&self, hold: u64) -> Option<Arc<AlbumTagContext<Loudness>>> {
        let mut held = self.held_albums.lock();
        let at = held.iter().position(|(number, _)| *number == hold)?;
        Some(held.remove(at).1)
    }

    /// Every track of an album but `exclude_track_external_id`, one download each. True when
    /// none failed and none was left out because `cancellation_token` stopped the walk: it starts
    /// no track once canceled, and a track being fetched then is fetched to its end. Boxed: a
    /// download can start a walk, and a walk runs downloads.
    pub fn download_remaining_album_tracks<'a>(
        &'a self,
        album_external_id: &'a str,
        exclude_track_external_id: &'a str,
        source_override: Option<DownloadSource>,
        suppress_summary: bool,
        cancellation_token: &'a CancellationToken,
        requested_by: Option<Vec<String>>,
    ) -> BoxFuture<'a, anyhow::Result<bool>> {
        async move {
            self.walk_album(
                album_external_id,
                exclude_track_external_id,
                source_override,
                suppress_summary,
                cancellation_token,
                requested_by,
                None,
            )
            .await
        }
        .boxed()
    }

    /// One walk of an album at a time. A request that comes while one runs for the same source and
    /// the same people, and that walks every track that walk walks, answers what that walk answers,
    /// and starts no walk of its own. Any other
    /// request waits for that walk to end and then walks the album itself: its own source may find
    /// what the running one could not, its own people decide what it may upgrade, and a walk that
    /// was stopped leaves tracks out.
    #[allow(clippy::too_many_arguments)] // the walk's arguments and the lossless member
    async fn walk_album(
        &self,
        album_external_id: &str,
        exclude_track_external_id: &str,
        source_override: Option<DownloadSource>,
        suppress_summary: bool,
        cancellation_token: &CancellationToken,
        requested_by: Option<Vec<String>>,
        lossless_member: Option<LosslessMember>,
    ) -> anyhow::Result<bool> {
        let answer = loop {
            let running = {
                let mut walks = self.album_walks.lock();
                match walks.get(album_external_id) {
                    Some(running) => Err((
                        running.source == source_override
                            && running.member == lossless_member
                            && running.requested_by == requested_by
                            && (running.exclude.is_empty() || running.exclude == exclude_track_external_id),
                        running.stop.clone(),
                        running.answer.clone(),
                    )),
                    None => {
                        let (answer, running) = watch::channel(None);
                        walks.insert(
                            album_external_id.to_string(),
                            RunningWalk {
                                source: source_override,
                                requested_by: requested_by.clone(),
                                exclude: exclude_track_external_id.to_string(),
                                member: lossless_member,
                                stop: cancellation_token.clone(),
                                answer: running,
                            },
                        );
                        Ok(answer)
                    }
                }
            };
            let (shared, stopped, mut running) = match running {
                Ok(answer) => break answer,
                Err(waiting) => waiting,
            };
            if shared {
                info!("Album {album_external_id} is being walked already; this request waits for that walk");
            } else {
                info!(
                    "Album {album_external_id} is being walked for another source or person; this request walks it once that walk ends"
                );
            }
            let ended = tokio::select! {
                _ = cancellation_token.cancelled() => return Ok(false),
                ended = walk_ended(&mut running) => ended,
            };
            if shared && !stopped.is_cancelled() {
                // A walk that ended without an answer answers false.
                return Ok(ended.unwrap_or(false));
            }
        };
        // Made after `answer`, so it drops first: the album is free before the walk's waiters wake.
        let _walking = AlbumWalkEntry {
            walks: &self.album_walks,
            album_external_id,
        };
        let walked = self
            .walk_album_once(
                album_external_id,
                exclude_track_external_id,
                source_override,
                suppress_summary,
                cancellation_token,
                requested_by,
                lossless_member,
            )
            .await;
        answer.send_replace(Some(walked.as_ref().is_ok_and(|all| *all)));
        walked
    }

    #[allow(clippy::too_many_arguments)] // the walk's arguments and the lossless member
    async fn walk_album_once(
        &self,
        album_external_id: &str,
        exclude_track_external_id: &str,
        source_override: Option<DownloadSource>,
        suppress_summary: bool,
        cancellation_token: &CancellationToken,
        requested_by: Option<Vec<String>>,
        lossless_member: Option<LosslessMember>,
    ) -> anyhow::Result<bool> {
        let provider = self.provider_name().to_string();
        info!(
            "Starting background download for album {album_external_id} (excluding track {exclude_track_external_id})"
        );

        let album = self.metadata.get_album(&provider, album_external_id).await;
        if let Some(refusal) = Self::album_walk_refusal(album.as_ref()) {
            warn!("Album {album_external_id}: {refusal}");
            // Only a heart on the album itself reports this. A walk started by a track star has
            // already reported that track's own outcome, and a mid-chain source stays quiet so
            // the next source can try.
            if !suppress_summary && exclude_track_external_id.is_empty() {
                self.notifications.notify(NotificationEvent {
                    artist: album.as_ref().map(|a| a.artist.clone()),
                    title: Some(album.as_ref().map_or("album".to_string(), |a| a.title.clone())),
                    cover_art_url: album.as_ref().and_then(|a| a.cover_art_url.clone()),
                    detail: Some(refusal),
                    ..NotificationEvent::new(NotificationEventType::DownloadFailed)
                });
            }
            return Ok(false);
        }
        let album = album.expect("a walkable album is there");

        let mut tracks_to_download: Vec<Song> = album
            .songs
            .iter()
            .filter(|s| {
                s.external_id
                    .as_deref()
                    .is_some_and(|id| id != exclude_track_external_id && !id.is_empty())
            })
            .cloned()
            .collect();

        // Tracks a hearted album already holds wait where they are: no walk fetches them again.
        let askers = requested_by.clone().unwrap_or_default();
        if let Some(gates) = &self.services.album_gates {
            tracks_to_download
                .retain(|track| !gates.settled(&provider, album_external_id, &askers, external_id_of(track)));
        }

        info!(
            "Found {} additional tracks to download for album '{}'",
            tracks_to_download.len(),
            album.title
        );

        // The whole list is known now, so a hearted album shows every track it will fetch.
        let announced: Vec<(String, Option<String>, Option<String>, Option<String>)> = tracks_to_download
            .iter()
            .map(|s| {
                (
                    external_id_of(s).to_string(),
                    Some(s.artist.clone()),
                    Some(s.title.clone()),
                    Some(album.title.clone()),
                )
            })
            .collect();
        self.track(|t| {
            t.announce(
                &provider,
                Some(album_external_id),
                Some(exclude_track_external_id),
                &announced,
            )
        });

        // Per-track notifications are muted below; these feed one summary instead.
        let counters = WalkCounters::default();
        let (mut kept, mut upgrading) = (0, 0);

        // Songs already in the library stay as they are, and a lossy one is queued for a higher
        // quality copy instead of downloaded again. Only what is missing is looked for, by
        // folder or song by song.
        if self.settings.current().subsonic.skip_owned_songs
            && let Some(ownership) = &self.services.ownership
        {
            let album_title = album.title.as_str();
            // Owned songs into the closures: a closure over borrowed items does not satisfy the
            // `Send` the boxed walk asks for.
            let found: Vec<(String, Option<OwnedCopy>)> = futures::stream::iter(tracks_to_download.clone())
                .map(|track: Song| async move {
                    let album_name = if track.album.is_empty() {
                        album_title
                    } else {
                        &track.album
                    };
                    let copy = ownership
                        .find(
                            Some(&track.artist),
                            Some(&track.title),
                            track.duration,
                            Some(album_name),
                        )
                        .await;
                    Ok::<_, std::convert::Infallible>((external_id_of(&track).to_string(), copy))
                })
                .buffer_unordered(4)
                .try_collect()
                .await
                .unwrap_or_default();
            let mut owned: HashMap<String, OwnedCopy> = found
                .into_iter()
                .filter_map(|(id, copy)| copy.map(|copy| (id, copy)))
                .collect();
            // A hearted album's track counts a library copy as its own only when each person's
            // track gate proves it is the recording that track must be; otherwise it is fetched.
            if let Some(album_gates) = &self.services.album_gates {
                let mut unproven = Vec::new();
                for (id, copy) in &owned {
                    let mut gates = album_gates.track_gates(&provider, album_external_id, &askers, id);
                    self.settle_for_judging(id, &mut gates).await;
                    for gate in &gates {
                        if !self.backend.owned_passes(&copy.absolute_path, gate).await {
                            unproven.push(id.clone());
                            break;
                        }
                    }
                }
                for id in unproven {
                    owned.remove(&id);
                }
            }
            let can_be_lossless = self.source_can_be_lossless(source_override);
            let may_upgrade = self.better_quality_for(requested_by.as_deref());
            for track in tracks_to_download.iter() {
                let Some(copy) = owned.get(external_id_of(track)) else {
                    continue;
                };
                if LibraryOwnership::decide(Some(copy), can_be_lossless, may_upgrade)
                    == OwnedDecision::KeepAndUpgrade
                {
                    self.queue_upgrade_for(copy, track, requested_by.as_deref().unwrap_or_default());
                    upgrading += 1;
                } else {
                    kept += 1;
                }
                self.track(|t| {
                    t.already_in_library(
                        &provider,
                        external_id_of(track),
                        Some(&track.artist),
                        Some(&track.title),
                        Some(&copy.absolute_path),
                    )
                });
            }
            tracks_to_download.retain(|t| !owned.contains_key(external_id_of(t)));
            if !owned.is_empty() {
                info!(
                    "Album '{}': {kept} songs already yours, {upgrading} queued for a higher quality copy, {} to download",
                    album.title,
                    tracks_to_download.len()
                );
            }
        }

        // Every track of the walk is filed at its place on this album and shares the release the
        // first one settled on, and the walk measures each track so the album gain can be
        // written once it ends.
        let album_context = Arc::new(
            AlbumTagContext::<Loudness>::new(Some(album_external_id), &album.title, Some(&album.artist))
                .with_listing(&album),
        );
        let walk = Walk {
            album_title: &album.title,
            context: &album_context,
            counters: &counters,
            source_override,
            lossless_member,
            suppress_summary,
            requested_by: &requested_by,
            cancellation_token,
            album_external_id,
        };

        // Tracks whose file came from one peer's folder of the album, already queued in one
        // batch, go one at a time in album order: that peer sends them back to back, so waiting
        // on several at once would only sit in its queue and run out each wait's quiet window.
        // The rest are searched song by song, side by side when downloads may run in parallel;
        // the transfer gate keeps the total to the setting. With nothing prepared and one at a
        // time, this is the walk as it always was.
        // A walk that asks Mornye alone takes nothing from a Soulseek folder.
        let prepared = if matches!(
            lossless_member,
            Some(LosslessMember::Mornye | LosslessMember::MornyeNotAsian)
        ) {
            Vec::new()
        } else {
            self.backend
                .prepare_album(
                    self,
                    &album,
                    &tracks_to_download,
                    source_override,
                    cancellation_token,
                )
                .await
        };
        let prepared_set: HashSet<&str> = prepared.iter().map(String::as_str).collect();
        let (from_folder, by_search): (Vec<&Song>, Vec<&Song>) = tracks_to_download
            .iter()
            .partition(|t| prepared_set.contains(external_id_of(t)));
        let folder_lane = async {
            for track in &from_folder {
                self.walk_track(track, &walk).await;
            }
        };
        let width = self.concurrency().map_or(1, |c| c.current()).max(1) as usize;
        // The futures are made first and then run side by side: a closure over borrowed songs in
        // the stream does not satisfy the `Send` the boxed walk asks for.
        let searches: Vec<_> = by_search
            .iter()
            .map(|track| self.walk_track(track, &walk))
            .collect();
        let search_lane = futures::stream::iter(searches)
            .buffer_unordered(width)
            .collect::<Vec<()>>();
        futures::join!(folder_lane, search_lane);
        self.backend.finish_album(self, &prepared).await;

        info!("Completed background download for album '{}'", album.title);

        if self.settle_album_tags(&album_context, &album.title) > 0 {
            self.local_library.trigger_library_scan(true).await;
        }
        if self.settings.current().metadata.replay_gain {
            self.write_album_gain(&album_context, &album.title);
        }

        let failed = counters.failed.load(Ordering::SeqCst);
        let summary = Self::build_album_summary(
            &album,
            counters.succeeded.load(Ordering::SeqCst),
            counters.lossless.load(Ordering::SeqCst),
            failed,
            kept,
            upgrading,
        );
        // Hide an intermediate failure while another source remains, but still report success
        // when an earlier priority step completes the album acquisition.
        if (!suppress_summary || failed == 0)
            && let Some(summary) = summary
        {
            self.notifications.notify(summary);
        }
        Ok(failed == 0 && !cancellation_token.is_cancelled())
    }

    /// The library copy a walk's track counts as already had: any copy for a walk nobody gates;
    /// for a hearted album's track, only when each gated person's own copy is proven by their
    /// track's gate to be the recording it must be. None when the track is to be fetched. A walk
    /// fetches for the shared library, so a member's copy moves there, as an owner's heart moves
    /// it, or None when it could not be moved.
    async fn walk_owned_copy(&self, provider: &str, track_id: &str, gates: &[HeartGate]) -> Option<String> {
        let found = self.walk_found_copy(provider, track_id, gates).await?;
        match &self.services.family {
            Some(family) => family.for_owner(&found).await,
            None => Some(found),
        }
    }

    /// [`Self::walk_owned_copy`], wherever the copy is.
    async fn walk_found_copy(&self, provider: &str, track_id: &str, gates: &[HeartGate]) -> Option<String> {
        if gates.is_empty() {
            return self
                .local_library
                .get_local_path_for_external_song(provider, track_id)
                .await
                .filter(|path| file_exists(path));
        }
        let mut first = None;
        for gate in gates {
            let theirs = self
                .local_library
                .get_local_path_for_external_song_as(Some(&gate.user), provider, track_id)
                .await
                .filter(|path| file_exists(path))?;
            if !self.backend.owned_passes(&theirs, gate).await {
                debug!(
                    "Track {track_id} has a copy in the library ({theirs}) nothing proves is the recording {} hearted; it is fetched",
                    gate.user
                );
                return None;
            }
            first.get_or_insert(theirs);
        }
        first
    }

    /// One track of the walk; nothing once the walk is stopped. The counters are shared by both
    /// lanes, so they move atomically.
    async fn walk_track(&self, track: &Song, walk: &Walk<'_>) {
        if walk.cancellation_token.is_cancelled() {
            return;
        }
        let provider = self.provider_name();
        let track_id = external_id_of(track);
        // Each person whose heart of the album is gated judges the track's file against the
        // track's own recording, by the album's rule.
        let askers = walk.requested_by.clone().unwrap_or_default();
        let mut gates = self
            .services
            .album_gates
            .as_ref()
            .map(|gates| gates.track_gates(provider, walk.album_external_id, &askers, track_id))
            .unwrap_or_default();
        self.settle_for_judging(track_id, &mut gates).await;
        let attempt: anyhow::Result<()> = async {
            self.backend.ensure_routing_registered(track);

            if let Some(existing) = self.walk_owned_copy(provider, track_id, &gates).await {
                debug!("Track {track_id} already downloaded, skipping");
                self.track(|t| {
                    t.already_in_library(
                        provider,
                        track_id,
                        Some(&track.artist),
                        Some(&track.title),
                        Some(&existing),
                    )
                });
                return Ok(());
            }

            // A download of the track that finished for the shared library got the walk its song.
            // The download below waits for one in progress (for the shared library, ahead of a
            // play, or into members' own libraries alone) and takes the file it brought, or, for
            // one into members' own libraries alone, gets the shared library its own copy once it
            // ends; so too after such a one finished.
            let song_id = format!("ext-{provider}-{track_id}");
            if let Some(active) = self.active_download(&song_id)
                && active.status == DownloadStatus::Completed
                && !active.pool_only
            {
                debug!("Track {track_id} already downloaded in this session, skipping");
                self.track(|t| {
                    t.already_in_library(
                        provider,
                        track_id,
                        Some(&track.artist),
                        Some(&track.title),
                        active.local_path.as_deref(),
                    )
                });
                return Ok(());
            }

            info!(
                "Downloading track '{}' from album '{}'",
                track.title, walk.album_title
            );
            let path = self
                .download_song_internal(
                    provider,
                    track_id,
                    DownloadOptions {
                        trigger_album_download: false,
                        force_permanent: true,
                        suppress_notify: true,
                        source_override: walk.source_override,
                        requested_by: walk.requested_by.clone(),
                        album_context: Some(Arc::clone(walk.context)),
                        place: AcquisitionPlace {
                            origin: gates.first().map(|gate| gate.origin),
                            gates: gates.clone(),
                            lossless_member: walk.lossless_member,
                            ..Default::default()
                        },
                        // A stopped walk waits no longer for the lock or another download.
                        wait_stop: Some(walk.cancellation_token.clone()),
                        ..Default::default()
                    },
                    // A walk that stops starts no other track; this one goes on to its end once
                    // its transfer runs, since someone else may be waiting for the same download.
                    &CancellationToken::new(),
                )
                .await?;
            walk.counters.succeeded.fetch_add(1, Ordering::SeqCst);
            if dotnet::to_lower_invariant(&path).ends_with(".flac") {
                walk.counters.lossless.fetch_add(1, Ordering::SeqCst);
            }

            // Force a rescan per track so the album fills in progressively in the client instead
            // of appearing all at once at the end. The per-download scan is debounced, which
            // during a batch swallows most triggers and can strand the final tracks entirely.
            self.local_library.trigger_library_scan(true).await;
            Ok(())
        }
        .await;
        if let Err(e) = attempt {
            // Stopped while it waited: nothing, as for any track once the walk is stopped.
            if walk.cancellation_token.is_cancelled() && e.downcast_ref::<OperationCanceled>().is_some() {
                return;
            }
            // Held in the one hold path for the album's hearts: filed as their hold now, and no
            // later walk of the album fetches it again.
            if let Some(held) = e.downcast_ref::<AcquisitionHeld>()
                && let Some(album_gates) = &self.services.album_gates
            {
                info!(
                    "Track {track_id} '{}' waits in the hold path: {}",
                    track.title, held.line
                );
                album_gates.held_and_filed(provider, walk.album_external_id, &askers, track_id, held.clone());
                return;
            }
            warn!("Failed to download track {track_id} '{}': {e:#}", track.title);
            walk.counters.failed.fetch_add(1, Ordering::SeqCst);
            // Same rule as the summary: a source with another after it stays quiet, and the next
            // walk picks the track up again.
            if !walk.suppress_summary {
                let message = e.to_string();
                // Only the walk's own askers miss the track: another person's want of it, and one a
                // turn of Lidarr's follow speaks for, stays open.
                self.track(|t| t.fail_wants(provider, track_id, &askers, Some(&message)));
            }
        }
    }

    /// Why an album walk cannot start, or `None` when it can. A walk with nothing to walk used
    /// to return success, so a hearted album whose track list never loaded (the metadata
    /// provider was down or rate-limited) did nothing, said nothing, and stopped the source chain
    /// there.
    pub fn album_walk_refusal(album: Option<&Album>) -> Option<String> {
        match album {
            None => Some(
                "Octo could no longer look this album up, so nothing was downloaded. Heart it again from a fresh search."
                    .to_string(),
            ),
            Some(album)
                if !album
                    .songs
                    .iter()
                    .any(|song| song.external_id.as_deref().is_some_and(|id| !id.is_empty())) =>
            {
                Some(format!(
                    "No track list came back for \"{}\", so nothing was downloaded. The metadata provider may be down; try again later.",
                    album.title
                ))
            }
            Some(_) => None,
        }
    }

    /// `None` when the walk did no work: a re-star whose tracks are all already present must not
    /// ping the phone. Counts cover the walked tracks only; the track whose star triggered the
    /// walk got its own DownloadCompleted.
    pub fn build_album_summary(
        album: &Album,
        succeeded: i32,
        lossless: i32,
        failed: i32,
        kept: i32,
        upgrading: i32,
    ) -> Option<NotificationEvent> {
        if succeeded + failed + kept + upgrading == 0 {
            return None;
        }
        Some(NotificationEvent {
            artist: Some(album.artist.clone()),
            title: Some(album.title.clone()),
            cover_art_url: album.cover_art_url.clone(),
            track_count: Some(succeeded),
            lossless_count: Some(lossless),
            failed_count: Some(failed),
            kept_count: Some(kept),
            upgrading_count: Some(upgrading),
            ..NotificationEvent::new(NotificationEventType::AlbumCompleted)
        })
    }

    /// Whether a lossless copy can be looked for: an owned lossy copy is then queued for Better
    /// quality rather than kept as it is. That runs through the upgrade sources (Soulseek,
    /// Lidarr), whichever source this download uses. Without them, as before: this download's
    /// own source.
    fn source_can_be_lossless(&self, source_override: Option<DownloadSource>) -> bool {
        match &self.services.upgrade_sources {
            Some(sources) => sources.ready(),
            None => matches!(
                source_override.unwrap_or(self.settings.current().subsonic.download_source),
                DownloadSource::Soulseek | DownloadSource::SoulseekThenYouTube
            ),
        }
    }

    /// Whether Better quality may run for the first person who asked, by their `App` policy,
    /// with an upgrade queue here to take the job.
    fn better_quality_for(&self, requested_by: Option<&[String]>) -> bool {
        let Some(asker) = requested_by.and_then(|askers| askers.first()) else {
            return false;
        };
        if self.services.upgrade_queue.is_none() {
            return false;
        }
        LibraryActionPolicy::for_run(
            &RunCaller::App {
                user: Some(asker.clone()),
            },
            &self.settings.current().library_actions,
        )
        .acts_for_real(LibraryAction::BetterQuality)
    }

    fn queue_upgrade_for(&self, owned: &OwnedCopy, song: &Song, requested_by: &[String]) {
        if let Some(queue) = &self.services.upgrade_queue {
            queue.add(
                vec![UpgradeAsk {
                    navidrome_id: owned.navidrome_id.clone().unwrap_or_default(),
                    title: Some(song.title.clone()),
                    artist: Some(song.artist.clone()),
                    album: Some(song.album.clone()),
                    suffix: Some(owned.suffix.clone()),
                    attempt_key: None,
                    pick: None,
                }],
                requested_by.first().map(String::as_str).unwrap_or(""),
                "heart",
                None,
            );
        }
    }

    // ---- bookkeeping ----------------------------------------------------------------------

    /// Record a completed download in the fetched-songs log. Best-effort: format and source are
    /// derived from the file extension (flac -> Soulseek/lossless, otherwise -> YouTube/lossy),
    /// which matches Octo's two download sources, unless the backend named the source.
    async fn record_history(
        &self,
        song: &Song,
        local_path: &str,
        suppress_notify: bool,
        fetched_from: Option<&str>,
        requested_by: Option<&[String]>,
        key: Option<&str>,
    ) {
        let mut cover = song
            .cover_art_url_large
            .clone()
            .or_else(|| song.cover_art_url.clone());
        let mut album = (!song.album.is_empty()).then(|| song.album.clone());

        // The star path rebuilds the song from its id, so it has no artwork or album. Pull the
        // cover and album straight from Deezer for the log entry (cached, so this is cheap).
        // Best-effort: never fails a download.
        if (cover.as_deref().is_none_or(str::is_empty) || album.is_none())
            && let Some(deezer) = &self.services.deezer
            && let Some(meta) = deezer.enrich_track(&song.artist, &song.title, false, false).await
        {
            cover = cover.or(meta.album_cover_url);
            album = album.or(meta.album_title);
        }

        let ext = dotnet::to_upper_invariant(get_extension(local_path).trim_start_matches('.'));
        let format = if ext.is_empty() {
            "?".to_string()
        } else {
            ext.clone()
        };
        let source = fetched_from
            .map(str::to_string)
            .unwrap_or_else(|| if ext == "FLAC" { "Soulseek" } else { "YouTube" }.to_string());
        let size = std::fs::metadata(local_path).map(|m| m.len() as i64).unwrap_or(0);
        // Who asked, as Show who asked lets the log and the notification name them: an entry
        // written while it is off stays unnamed, also once it is turned on again.
        let requested_by: Option<Vec<String>> = Some(shown_names::shown(
            &self.settings.current(),
            requested_by.unwrap_or_default(),
        ))
        .filter(|names| !names.is_empty());
        self.history.record(DownloadHistoryEntry {
            artist: song.artist.clone(),
            title: song.title.clone(),
            album: Some(album.clone().unwrap_or_default()),
            path: local_path.to_string(),
            format: format.clone(),
            source: source.clone(),
            cover_art_url: cover.clone(),
            size_bytes: size,
            transcoded_from: song.transcoded_from.clone(),
            tagging: song.tag_plan.as_ref().map(|plan| plan.to_report()),
            downloaded_at: round_trip(&Utc::now()),
            requested_by: requested_by.clone(),
            // The live row's key, which its saved log is found by on the dashboard. The log
            // itself is saved when the row ends (DownloadLogKeeper).
            key: key.map(str::to_string),
            log: None,
        });

        // Same chokepoint as the fetched-songs log, reusing what it just assembled (the
        // Deezer-enriched cover and album included): anything worth logging is worth telling the
        // user about, with the same data.
        if !suppress_notify {
            self.notifications.notify(NotificationEvent {
                artist: Some(song.artist.clone()),
                title: Some(song.title.clone()),
                album,
                format: Some(format),
                source: Some(source),
                cover_art_url: cover,
                size_bytes: Some(size),
                // Identification and tagging ran before this, so these are the values the file
                // itself was tagged with.
                duration_seconds: song.duration,
                year: song.year,
                requested_by,
                ..NotificationEvent::new(NotificationEventType::DownloadCompleted)
            });
        }
    }

    /// A download a person can settle by listening goes to their Review playlist (#47): the ones
    /// who asked for it, or, when nobody on the allowlist did, whoever keeps the library.
    fn ask_for_review(&self, song: &Song, local_path: &str, requested_by: Option<&[String]>) {
        let Some(verdict) = song.verification.as_deref().filter(|v| v.needs_review()) else {
            return;
        };
        let actions = self.settings.current().library_actions.clone();
        let policy = LibraryActionPolicy::for_run(&RunCaller::Unattended { as_user: None }, &actions);
        if !(policy.on() && actions.review_enabled) {
            return;
        }
        let Some(roster) = policy.roster() else {
            return;
        };
        let Some(notices) = &self.services.review_queue else {
            return;
        };

        let mut owners: Vec<String> = requested_by
            .unwrap_or_default()
            .iter()
            .filter(|user| roster.lists(Some(user.as_str())))
            .cloned()
            .collect();
        // Marked on each question, so a page that hides who asked hides only the people who did.
        let asker = !owners.is_empty();
        if owners.is_empty() {
            owners = roster.people();
        }
        for owner in owners {
            if notices.add_review(&owner, local_path, song, verdict, asker) {
                info!(
                    "Asking {owner} about '{} - {}': {}",
                    song.artist, song.title, verdict.reason
                );
            }
        }
    }

    /// The release identifier: the host's, or one built on the spot from the catalog and the
    /// music database this service has, so a host that registered none still identifies.
    fn identifier(&self) -> &Arc<ReleaseIdentifier> {
        self.identifier.get_or_init(|| {
            self.services.release_identifier.clone().unwrap_or_else(|| {
                Arc::new(ReleaseIdentifier::new(
                    Arc::clone(&self.settings),
                    Arc::new(TagWriterExtras),
                    self.services
                        .music_brainz
                        .clone()
                        .map(|c| c as Arc<dyn octo_core::tagging::ReleaseLookup>),
                    self.services
                        .deezer
                        .clone()
                        .map(|c| c as Arc<dyn octo_core::tagging::CatalogLookup>),
                ))
            })
        })
    }
}

/// A row hushed for a download ahead, for as long as it runs (to its end, or until its caller
/// gives up on it).
struct Hushed {
    tracker: Option<Arc<AcquisitionTracker>>,
    provider: String,
    external_id: String,
}

impl Hushed {
    fn new(tracker: Option<&Arc<AcquisitionTracker>>, provider: &str, external_id: &str) -> Self {
        if let Some(tracker) = tracker {
            tracker.hush(provider, external_id);
        }
        Hushed {
            tracker: tracker.cloned(),
            provider: provider.to_string(),
            external_id: external_id.to_string(),
        }
    }
}

impl Drop for Hushed {
    fn drop(&mut self) {
        if let Some(tracker) = &self.tracker {
            tracker.unhush(&self.provider, &self.external_id);
        }
    }
}

/// The shared state of one album walk.
struct Walk<'a> {
    album_title: &'a str,
    context: &'a Arc<AlbumTagContext<Loudness>>,
    counters: &'a WalkCounters,
    source_override: Option<DownloadSource>,
    lossless_member: Option<LosslessMember>,
    suppress_summary: bool,
    requested_by: &'a Option<Vec<String>>,
    cancellation_token: &'a CancellationToken,
    /// The album's id, which its hearts' gates are kept under.
    album_external_id: &'a str,
}

#[derive(Default)]
struct WalkCounters {
    succeeded: AtomicI32,
    lossless: AtomicI32,
    failed: AtomicI32,
}

fn external_id_of(song: &Song) -> &str {
    song.external_id.as_deref().unwrap_or("")
}

/// Whether `path` names an existing file, not a directory.
pub(crate) fn file_exists(path: &str) -> bool {
    !path.is_empty() && std::path::Path::new(path).is_file()
}

/// A UTC instant in round-trip ISO 8601 form: seven fractional digits and a `Z`.
fn round_trip(value: &DateTime<Utc>) -> String {
    format!(
        "{}.{:07}Z",
        value.format("%Y-%m-%dT%H:%M:%S"),
        value.timestamp_subsec_nanos() / 100
    )
}

/// Sets the file's last access time to now, best-effort.
fn touch_access_time(path: &str) {
    if let Ok(file) = std::fs::File::options().write(true).open(path) {
        let times = std::fs::FileTimes::new().set_accessed(std::time::SystemTime::now());
        let _ = file.set_times(times);
    }
}

/// The extension of the file name: its last dot and what follows, or empty when the name has
/// no dot or ends with one.
pub(crate) fn get_extension(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rfind('.') {
        Some(dot) if dot + 1 < name.len() => &name[dot..],
        _ => "",
    }
}

#[async_trait]
impl IDownloadService for BaseDownloadService {
    fn held_root(&self) -> Option<std::path::PathBuf> {
        let download_path = self.download_path();
        (!download_path.trim().is_empty())
            .then(|| crate::services::common::soulseek_hold_store::held_root(Path::new(&download_path)))
    }

    async fn download_song(
        &self,
        external_provider: &str,
        external_id: &str,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<String> {
        self.download_song_internal(
            external_provider,
            external_id,
            DownloadOptions {
                trigger_album_download: true,
                ..Default::default()
            },
            cancellation_token,
        )
        .await
    }

    async fn download_and_stream(
        &self,
        external_provider: &str,
        external_id: &str,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<AudioStream> {
        let local_path = self
            .download_song_internal(
                external_provider,
                external_id,
                DownloadOptions {
                    trigger_album_download: true,
                    ..Default::default()
                },
                cancellation_token,
            )
            .await?;
        let file = tokio::fs::File::open(&local_path).await?;
        Ok(Box::pin(ReaderStream::new(file)))
    }

    fn download_remaining_album_tracks_in_background(
        &self,
        external_provider: &str,
        album_external_id: &str,
        exclude_track_external_id: &str,
    ) {
        if external_provider != self.provider_name() {
            warn!("Provider '{external_provider}' is not supported for album download");
            return;
        }
        let me = self.arc();
        let (album, exclude) = (
            album_external_id.to_string(),
            exclude_track_external_id.to_string(),
        );
        tokio::spawn(async move {
            let token = CancellationToken::new();
            let walk = me.download_remaining_album_tracks(&album, &exclude, None, false, &token, None);
            if let Err(e) = walk.await {
                error!("Failed to download remaining album tracks for album {album}: {e:#}");
            }
        });
    }

    async fn execute_acquisition(
        &self,
        external_provider: &str,
        external_id: &str,
        trigger_album_download: bool,
        force_permanent: bool,
        source_override: Option<DownloadSource>,
        cancellation_token: &CancellationToken,
        requested_by: Option<Vec<String>>,
        upgrade_search: bool,
        replacement: Option<Arc<ReplacementHandoff>>,
    ) -> anyhow::Result<String> {
        self.download_song_internal(
            external_provider,
            external_id,
            DownloadOptions {
                trigger_album_download,
                force_permanent,
                source_override,
                requested_by,
                upgrade_search,
                replacement,
                ..Default::default()
            },
            cancellation_token,
        )
        .await
    }

    async fn execute_acquisition_to(
        &self,
        external_provider: &str,
        external_id: &str,
        trigger_album_download: bool,
        force_permanent: bool,
        source_override: Option<DownloadSource>,
        cancellation_token: &CancellationToken,
        requested_by: Option<Vec<String>>,
        upgrade_search: bool,
        replacement: Option<Arc<ReplacementHandoff>>,
        place: AcquisitionPlace,
    ) -> anyhow::Result<String> {
        self.download_song_internal(
            external_provider,
            external_id,
            DownloadOptions {
                trigger_album_download,
                force_permanent,
                source_override,
                requested_by,
                upgrade_search,
                replacement,
                place,
                ..Default::default()
            },
            cancellation_token,
        )
        .await
    }

    fn hold_album_listing(&self, external_provider: &str, album: &Album) -> Option<u64> {
        (external_provider == self.provider_name()).then(|| self.hold_album(album))
    }

    async fn finish_album_listing(&self, external_provider: &str, album: &Album, hold: u64) {
        if external_provider == self.provider_name() {
            self.finish_held_album(album, hold).await;
        }
    }

    fn let_go_album_listing(&self, hold: u64) {
        self.let_go_held_album(hold);
    }

    async fn download_album_with_source(
        &self,
        external_provider: &str,
        album_external_id: &str,
        source: DownloadSource,
        suppress_summary: bool,
        cancellation_token: &CancellationToken,
        requested_by: Option<Vec<String>>,
    ) -> anyhow::Result<bool> {
        if external_provider != self.provider_name() {
            return Ok(false);
        }
        self.download_remaining_album_tracks(
            album_external_id,
            "",
            Some(source),
            suppress_summary,
            cancellation_token,
            requested_by,
        )
        .await
    }

    async fn download_album_with_member(
        &self,
        external_provider: &str,
        album_external_id: &str,
        source: DownloadSource,
        suppress_summary: bool,
        cancellation_token: &CancellationToken,
        requested_by: Option<Vec<String>>,
        lossless_member: Option<LosslessMember>,
    ) -> anyhow::Result<bool> {
        if external_provider != self.provider_name() {
            return Ok(false);
        }
        self.walk_album(
            album_external_id,
            "",
            Some(source),
            suppress_summary,
            cancellation_token,
            requested_by,
            lossless_member,
        )
        .await
    }

    async fn download_ahead(
        &self,
        external_provider: &str,
        external_id: &str,
        folder: &Path,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<Ahead> {
        let path = self
            .download_song_internal(
                external_provider,
                external_id,
                DownloadOptions {
                    suppress_notify: true,
                    // The lossless step alone: SpotiFLAC rides on it, and YouTube and Lidarr are
                    // never asked.
                    source_override: Some(DownloadSource::Soulseek),
                    place: AcquisitionPlace {
                        pool_members: None,
                        flac_only: true,
                        ..Default::default()
                    },
                    prefetch: true,
                    ahead_folder: Some(folder.to_path_buf()),
                    ..Default::default()
                },
                cancellation_token,
            )
            .await?;
        let path = PathBuf::from(path);
        Ok(if path.starts_with(folder) {
            Ahead::Kept { path }
        } else {
            Ahead::AlreadyYours { path }
        })
    }

    fn get_download_status(&self, song_id: &str) -> Option<DownloadInfo> {
        self.active_download(song_id)
    }

    fn has_library_sources(&self) -> bool {
        self.library_sources.get().is_some()
    }

    fn has_active_downloads(&self) -> bool {
        self.active_downloads.any_in_progress()
    }

    async fn place_held(
        &self,
        held: &crate::services::lidarr::HeldPlacement,
    ) -> crate::services::i_download_service::HeldEnd {
        self.place_held_file(held).await
    }

    async fn drop_held(&self, held: &crate::services::lidarr::HeldPlacement, users: &[String]) -> bool {
        self.drop_held_copy(held, users).await
    }

    async fn get_local_path_if_exists(&self, external_provider: &str, external_id: &str) -> Option<String> {
        if external_provider != self.provider_name() {
            return None;
        }

        // Check local library.
        if let Some(local) = self
            .local_library
            .get_local_path_for_external_song(external_provider, external_id)
            .await
            .filter(|path| file_exists(path))
        {
            return Some(local);
        }

        // Check cache directory.
        self.get_cached_file_path(external_provider, external_id)
            .filter(|path| file_exists(path))
    }

    async fn is_available(&self) -> bool {
        self.backend.is_available(self).await
    }

    async fn get_direct_stream(
        &self,
        external_provider: &str,
        external_id: &str,
        range_header: Option<&str>,
        play: Option<&StreamPlay>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<Option<DirectStreamInfo>> {
        self.backend
            .get_direct_stream(
                self,
                external_provider,
                external_id,
                range_header,
                play,
                cancellation_token,
            )
            .await
    }
}
