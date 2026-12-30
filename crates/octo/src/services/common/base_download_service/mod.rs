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
mod names;
pub(crate) mod placement;
mod tagging;

#[cfg(test)]
pub(crate) mod test_support;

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
#[path = "outside_music_wait_tests.rs"]
mod outside_music_wait_tests;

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

#[cfg(test)]
#[path = "download_run_tests.rs"]
mod download_run_tests;

#[cfg(test)]
#[path = "three_steps_tests.rs"]
mod three_steps_tests;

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
use octo_gate_ticket::{RootSend, RootSignal, TicketCell, root_channel};
use octo_media::audio::{ILoudnessMeter, Loudness};
use parking_lot::Mutex;
#[cfg(test)]
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::services::common::acquisition_tracker::{acquisition_event_kinds, key_of};
use crate::services::common::album_walks::{AlbumWalkRecord, AlbumWalks, WalkTakeBackHook};
use crate::services::common::download_concurrency::TransferSlot;
use crate::services::common::expected_length::{
    DownloadAsk, ExpectedOutcome, LengthCatalog, as_i32, asks_bulk_first, expected_for, settle_gates,
};
use crate::services::common::heart_acquisition_coordinator::waiting_line;
use crate::services::common::recent_placements::PlacedScope;
use crate::services::common::shown_names;
use crate::services::common::{
    AcquisitionHeld, AcquisitionPlace, AcquisitionState, AcquisitionTracker, AlbumGates, DownloadArrivals,
    DownloadConcurrency, DownloadPicks, GateLedger, LosslessMember, MusicFolder, QueueTakenBack,
    SharedWanted, SoundDeny, acquisition_key,
};
use crate::services::cover_art::DownloadCoverResolver;
use crate::services::family::FamilyPlacement;
use crate::services::fingerprint::MusicBrainzClient;
use crate::services::gate::library_read::{LockedFacts, open_tags};
use crate::services::gate::{
    CheckAbort, Exit, GateCancel, GateCancelled, GateParts, GatePass, GatedFsError, JudgeOutcome,
    JudgeWithPasses, Locks, LocksRef, PassSet, PlacementGate, PointOneOutcome, PointOnePass, ReadAnswers,
    RootFileError, RootMatch, Target, TargetSet, Unlocked, WaitAnswer, WakeTicket, gated_fs,
    is_gate_cancelled,
};
use crate::services::i_download_service::{
    Ahead, AudioStream, DirectStream, DirectStreamInfo, IDownloadService, StreamPlay,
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
use crate::services::outside_music::{outside_saves, until_saves};
#[cfg(test)]
use crate::services::prefetch::write_sidecar;
use crate::services::prefetch::{AheadSidecar, PrefetchedFiles, write_sidecar_with_pass};
use crate::services::subsonic::NavidromeIdentityService;

#[allow(unused_imports)]
pub(crate) use placement::{
    Filed, PLACEMENT, RecoveryReport, choose_loose, copy_under_way_with_pass, file_values, mapping_at,
    recover_replacements, values_from_tags,
};
pub use placement::{LayoutChoice, Placement, Placing, StorageWriteError};
use tagging::DownloadTagFailure;
pub use tagging::{CatalogBlanks, MeterPreview};

/// Once the landing file has moved, finish cannot safely retry from that path.
fn after_download_placement(error: anyhow::Error) -> anyhow::Error {
    let gate_failed = error.chain().any(|cause| {
        cause.downcast_ref::<GatedFsError>().is_some_and(|error| {
            error.is_stale()
                || error.is_needs_gate()
                || error.as_root_file().is_some_and(RootFileError::is_lost_disk)
        }) || cause
            .downcast_ref::<RootFileError>()
            .is_some_and(RootFileError::is_lost_disk)
    });
    if gate_failed {
        StorageWriteError::unreachable(error.to_string()).into()
    } else {
        error
    }
}

fn after_download_placement_exit(exit: Exit) -> anyhow::Error {
    match exit {
        Exit::Judge(error) => after_download_placement(error),
        exit => StorageWriteError::unreachable(exit.to_string()).into(),
    }
}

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

/// Outcome of an outer-loop error judgment handed back to a source loop on re-entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Judged {
    /// The gate check passed, so the candidate's file error was a disk error on a healthy root;
    /// the source loop counts that candidate once and advances to the next candidate.
    Pass,
}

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
    /// Candidate provenance for `held_files`.
    pub held_origins: Vec<crate::services::common::soulseek_hold_store::HeldFileOrigin>,
    /// Accumulated held-file refusals carried across hold resumes.
    pub hold_refusals: u32,
    /// Whether a held Mornye copy for this acquisition was already refused.
    pub mornye_refused: bool,
    /// Shared refusal progress handle across chain steps.
    pub held_progress: crate::services::common::HeldProgress,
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
    /// Verdict from an outer-loop `judge_error` call handed back to the backend's source loop.
    pub judged: Option<Judged>,
    /// Active child `PassSet` lent for the current locked turn; cleared immediately on return so
    /// no root handle is held across an outer-loop check or wait.
    pub passes: Option<PassSet>,
    /// Backend-owned candidate loop state preserved across `Judge`, `Stale`, and `NeedsGate`
    /// exits during transfer.
    pub(crate) source_state: Option<Box<dyn std::any::Any + Send + Sync>>,
    /// Whether the backend saved a failed candidate in `source_state` awaiting outer-loop judgment.
    pub(crate) pending_candidate: bool,
    /// Which lossless sources the download asks; None asks both in the placement's order.
    pub lossless_member: Option<LosslessMember>,
}

impl TrackDownload {
    /// Whether the backend recorded a candidate file error that should resume at the next
    /// candidate if outer-loop error judgment answers `Pass`.
    pub fn has_pending_candidate(&self) -> bool {
        self.pending_candidate
    }

    /// Marks whether `source_state` currently holds a candidate awaiting outer-loop judgment.
    pub fn set_pending_candidate(&mut self, pending: bool) {
        self.pending_candidate = pending;
    }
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

    /// What a direct stream from the provider CDN came to (true streaming, no disk). The default
    /// plays nothing.
    async fn get_direct_stream(
        &self,
        _base: &BaseDownloadService,
        _external_provider: &str,
        _external_id: &str,
        _range_header: Option<&str>,
        _play: Option<&StreamPlay>,
        _cancellation_token: &CancellationToken,
    ) -> anyhow::Result<DirectStream> {
        Ok(DirectStream::Unplayable)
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
    /// The Subsonic, genre, Soulseek, metadata and library action settings, all read at use.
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
    /// Where a song's names in its own language are looked up; `None` files every song under the
    /// catalog's.
    pub own_names: Option<Arc<crate::services::metadata::own_names::OwnNamesLookup>>,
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
    /// The shared music folder; built from `core.settings` and `core.navidrome_identity` when `None`.
    pub music_folder: Option<MusicFolder>,
    /// Placement gate, borrow-checked locks, and root spawner; built standalone over
    /// `music_folder` when `None`.
    pub gate_parts: Option<GateParts>,
    /// Persisted journal of Album-mode background walks; in-memory when `None`.
    pub album_walks: Option<Arc<AlbumWalks>>,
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
    /// Stable identity of the owning run across park/release and `await_free` retries.
    pub owner: Option<RunOwner>,
    /// Live signal flipped to `true` when the last asker leaves this run.
    pub taken_back: Option<RootSignal<bool>>,
    /// Skip the check of the scan account's library: an album walk for a person whose own
    /// sign-in already said which songs they have.
    pub skip_scan_ownership: bool,
}

/// Stable owner identity for a download run so a parked record distinguishes its owner from a
/// follower or a second caller eligible to re-own it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RunOwner(pub u64);

impl RunOwner {
    /// Derives a stable owner id for a queued acquisition request without mutating its arrival
    /// counter.
    pub fn from_request(request: &Arc<crate::services::common::AcquisitionRequest>) -> Self {
        let arrival = request.arrival_number();
        if arrival > 0 {
            Self(arrival)
        } else {
            let ptr = Arc::as_ptr(request) as usize as u64;
            Self(ptr | (1u64 << 63))
        }
    }
}

/// Typed gate-closed error returned across `IDownloadService` boundaries so queue workers can park
/// the request on the exact probe or follower ticket without widening trait signatures.
#[derive(thiserror::Error)]
#[error("{line}")]
pub struct DownloadGateClosed {
    pub target: Target,
    pub line: String,
    pub is_follower: bool,
    pub owns_parked_record: bool,
    pub song_id: String,
    pub owner: RunOwner,
    ticket: Mutex<Option<WakeTicket>>,
    on_drop_record: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl std::fmt::Debug for DownloadGateClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DownloadGateClosed")
            .field("target", &self.target)
            .field("line", &self.line)
            .field("is_follower", &self.is_follower)
            .field("owns_parked_record", &self.owns_parked_record)
            .field("song_id", &self.song_id)
            .field("owner", &self.owner)
            .finish()
    }
}

impl DownloadGateClosed {
    pub(crate) fn from_wait(
        wait: WaitAnswer,
        song_id: String,
        owner: RunOwner,
        owns_parked_record: bool,
        on_drop_record: Option<Box<dyn FnOnce() + Send>>,
    ) -> Self {
        Self {
            target: wait.target,
            line: wait.line,
            is_follower: false,
            owns_parked_record,
            song_id,
            owner,
            ticket: Mutex::new(Some(wait.ticket)),
            on_drop_record: Mutex::new(on_drop_record),
        }
    }

    pub(crate) fn follower(
        target: Target,
        line: String,
        song_id: String,
        owner: RunOwner,
        ticket: WakeTicket,
    ) -> Self {
        Self {
            target,
            line,
            is_follower: true,
            owns_parked_record: false,
            song_id,
            owner,
            ticket: Mutex::new(Some(ticket)),
            on_drop_record: Mutex::new(None),
        }
    }

    /// Takes the bound wake ticket once (probe ticket or follower ticket).
    pub fn take_ticket(&self) -> Option<WakeTicket> {
        self.ticket.lock().take()
    }

    /// Takes the parked-record cleanup callback once.
    pub fn take_on_drop_record(&self) -> Option<Box<dyn FnOnce() + Send>> {
        self.on_drop_record.lock().take()
    }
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

/// The songs of an album that the hearting person's own Navidrome sign-in found in a library
/// they can see: each catalog song's external id, with the Navidrome id of their copy.
pub type PersonOwned = Arc<HashMap<String, String>>;

tokio::task_local! {
    /// Set by an album heart's chain around its album walk. The walk leaves out these songs and
    /// skips the scan account's library check, which cannot see the person's other folders.
    /// Unset, the walk is as it always was.
    pub static PERSON_OWNED: PersonOwned;
}

/// A walk in [`BaseDownloadService::album_walks`]: the source, the people it walks for and the
/// songs they already have, and its answer once it ends.
struct RunningWalk {
    source: Option<DownloadSource>,
    requested_by: Option<Vec<String>>,
    /// [`PERSON_OWNED`] as the walk started, or `None` when it was unset.
    person_owned: Option<PersonOwned>,
    /// The track the walk leaves out, or empty for none.
    exclude: String,
    /// Stops the walk before its next track.
    stop: CancellationToken,
    answer: RootSignal<Option<bool>>,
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
/// its caller left). Requires `&mut Unlocked` so no gated lock is held across the cross-root wait.
async fn walk_ended(
    unlocked: &mut Unlocked,
    running: &mut RootSignal<Option<bool>>,
    stop: &CancellationToken,
    app_token: &CancellationToken,
) -> Result<Option<bool>, GateCancelled> {
    let (_u, beside) = unlocked.beside();
    tokio::select! {
        biased;
        () = app_token.cancelled() => Err(GateCancelled::new()),
        () = stop.cancelled() => Err(GateCancelled::new()),
        res = running.wait_for_beside(&beside, |answer| answer.is_some()) => {
            Ok(res.ok().flatten())
        }
    }
}

/// What a download's record reads once the download ended without saying how: it panicked, or its
/// future was dropped.
const DOWNLOAD_STOPPED: &str = "The download stopped before it finished";

/// Snapshot of a currently parked download record.
#[derive(Debug, Clone)]
struct ParkedRecordInfo {
    owner: RunOwner,
    target: Target,
    line: String,
    park_round: u64,
    #[allow(dead_code)]
    pool_only: bool,
}

/// Error returned when [`DownloadRecords::start`] is called while a `Parked` record still lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParkedRecordPresent;

/// A download's record, which download owns it, its parked state, and, once it ended, when.
struct DownloadRecord {
    info: DownloadInfo,
    /// Only the download with this number ends the record.
    number: u64,
    /// Stable owner of this record across park and release cycles.
    owner: RunOwner,
    finished: Option<tokio::time::Instant>,
    /// Whether someone who wants the file in the shared library has joined the download's request:
    /// from then on it is no download for members' own libraries alone.
    shared: SharedWanted,
    /// Target on which this record is parked while `info.status == DownloadStatus::Parked`.
    parked_on: Option<Target>,
    /// User-facing wait line associated with the parked target.
    parked_line: Option<String>,
    /// Incremented whenever the owner wakes, re-owns, or releases followers so stale follower
    /// tickets are born already released.
    park_round: u64,
    /// Followers currently parked on this record's owner.
    followers: Vec<(u64, Arc<TicketCell>)>,
    next_follower_id: u64,
}

impl DownloadRecord {
    fn release_all_followers(&mut self) {
        let cells: Vec<Arc<TicketCell>> = self.followers.drain(..).map(|(_, cell)| cell).collect();
        for cell in cells {
            cell.release();
        }
    }
}

/// The records, and the number the next one takes.
#[derive(Default)]
struct RecordMap {
    records: HashMap<String, DownloadRecord>,
    last_number: u64,
}

/// Every download in progress or parked by song id, and each finished one for a while after, so a
/// waiter and a walk can read how it ended. A finished record goes once it is older than the keep
/// time, and past [`DownloadRecords::MOST_FINISHED`] the oldest finished go first; `InProgress` and
/// `Parked` records are never pruned. Every transition pulses `ended` so cross-root waiters wake.
struct DownloadRecords {
    map: Mutex<RecordMap>,
    ended: RootSend<u64>,
    ended_signal: RootSignal<u64>,
}

impl Default for DownloadRecords {
    fn default() -> Self {
        let (ended, ended_signal) = root_channel(0u64);
        Self {
            map: Mutex::new(RecordMap::default()),
            ended,
            ended_signal,
        }
    }
}

impl DownloadRecords {
    /// How many finished records are kept at most.
    const MOST_FINISHED: usize = 1_000;

    fn pulse(&self) {
        self.ended.send_modify(|seq| {
            *seq = seq.wrapping_add(1);
        });
    }

    fn signal(&self) -> RootSignal<u64> {
        self.ended_signal.clone()
    }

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

    fn inspect_parked(&self, song_id: &str) -> Option<ParkedRecordInfo> {
        let map = self.map.lock();
        let record = map.records.get(song_id)?;
        if record.info.status != DownloadStatus::Parked {
            return None;
        }
        Some(ParkedRecordInfo {
            owner: record.owner,
            target: record.parked_on?,
            line: record
                .parked_line
                .clone()
                .unwrap_or_else(|| "Waiting for storage to return.".to_string()),
            park_round: record.park_round,
            pool_only: record.info.pool_only && !record.shared.now(),
        })
    }

    /// How many records there are.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.lock().records.len()
    }

    /// Starts the record of a download, after letting go of finished records past their time.
    /// Refuses to overwrite an active `Parked` record (callers must re-own or follow instead).
    fn start(
        self: &Arc<Self>,
        song_id: String,
        owner: RunOwner,
        info: DownloadInfo,
        shared: SharedWanted,
        now: tokio::time::Instant,
        keep_for: Duration,
    ) -> Result<DownloadGuard, ParkedRecordPresent> {
        let mut map = self.map.lock();
        if map
            .records
            .get(&song_id)
            .is_some_and(|existing| existing.info.status == DownloadStatus::Parked)
        {
            debug_assert!(
                false,
                "DownloadRecords::start must never overwrite a Parked record; re-own or follow instead"
            );
            return Err(ParkedRecordPresent);
        }
        map.prune(now, keep_for);
        map.last_number += 1;
        let number = map.last_number;
        map.records.insert(
            song_id.clone(),
            DownloadRecord {
                info,
                number,
                owner,
                finished: None,
                shared,
                parked_on: None,
                parked_line: None,
                park_round: 0,
                followers: Vec::new(),
                next_follower_id: 1,
            },
        );
        Ok(DownloadGuard {
            records: Arc::clone(self),
            song_id,
            number,
        })
    }

    /// Transfers ownership of an existing `Parked` record to `new_owner`, rewriting `pool_only`,
    /// `shared`, and `ahead`, moving status back to `InProgress`, bumping `park_round`, and
    /// releasing any followers parked on the old round.
    fn reown(
        self: &Arc<Self>,
        song_id: &str,
        new_owner: RunOwner,
        pool_only: bool,
        shared: SharedWanted,
        ahead: bool,
    ) -> Option<DownloadGuard> {
        let guard = {
            let mut map = self.map.lock();
            map.last_number += 1;
            let number = map.last_number;
            let record = map.records.get_mut(song_id)?;
            if record.info.status != DownloadStatus::Parked {
                return None;
            }
            record.number = number;
            record.owner = new_owner;
            record.finished = None;
            record.shared = shared;
            record.info.status = DownloadStatus::InProgress;
            record.info.pool_only = pool_only;
            record.info.ahead = ahead;
            record.info.error_message = None;
            record.parked_on = None;
            record.parked_line = None;
            record.park_round = record.park_round.wrapping_add(1);
            record.release_all_followers();
            DownloadGuard {
                records: Arc::clone(self),
                song_id: song_id.to_string(),
                number,
            }
        };
        self.pulse();
        Some(guard)
    }

    /// Bumps `park_round` and releases all followers waiting on `owner`'s parked record before the
    /// owner runs its next point-1 check.
    fn release_owner_followers(&self, song_id: &str, owner: RunOwner) {
        let released = {
            let mut map = self.map.lock();
            let Some(record) = map.records.get_mut(song_id) else {
                return;
            };
            if record.info.status != DownloadStatus::Parked || record.owner != owner {
                return;
            }
            record.park_round = record.park_round.wrapping_add(1);
            record.release_all_followers();
            true
        };
        if released {
            self.pulse();
        }
    }

    /// Updates a parked record's target and wait line if it is still owned by `owner`.
    #[allow(dead_code)]
    fn update_parked_target(&self, song_id: &str, owner: RunOwner, target: Target, line: String) {
        let mut map = self.map.lock();
        let Some(record) = map.records.get_mut(song_id) else {
            return;
        };
        if record.info.status == DownloadStatus::Parked && record.owner == owner {
            record.parked_on = Some(target);
            record.parked_line = Some(line);
        }
    }

    /// Ends and removes a `Parked` record if `owner` still owns it (for example when the owner's
    /// last asker took the request back), releasing all followers immediately.
    fn end_parked_if_owner(&self, song_id: &str, owner: RunOwner) -> bool {
        let removed = {
            let mut map = self.map.lock();
            let matches_owner = map
                .records
                .get(song_id)
                .is_some_and(|record| record.info.status == DownloadStatus::Parked && record.owner == owner);
            if !matches_owner {
                return false;
            }
            if let Some(mut record) = map.records.remove(song_id) {
                record.park_round = record.park_round.wrapping_add(1);
                record.release_all_followers();
                true
            } else {
                false
            }
        };
        if removed {
            self.pulse();
        }
        removed
    }

    /// Registers a follower [`WakeTicket`] against `song_id` while it remains `Parked` at
    /// `seen_round`. If the record is no longer `Parked` or `park_round != seen_round`, returns a
    /// ticket born already released so the follower never strands.
    fn follower_ticket(self: &Arc<Self>, song_id: &str, seen_round: u64) -> WakeTicket {
        let mut map = self.map.lock();
        let Some(record) = map.records.get_mut(song_id) else {
            return PlacementGate::follower_ticket(TicketCell::new_released(), None);
        };
        if record.info.status != DownloadStatus::Parked || record.park_round != seen_round {
            return PlacementGate::follower_ticket(TicketCell::new_released(), None);
        }
        let follower_id = record.next_follower_id;
        record.next_follower_id = record.next_follower_id.wrapping_add(1);
        let cell = TicketCell::new();
        record.followers.push((follower_id, Arc::clone(&cell)));
        let weak = Arc::downgrade(self);
        let key = song_id.to_string();
        let on_drop: Box<dyn FnOnce() + Send> = Box::new(move || {
            if let Some(records) = weak.upgrade() {
                let mut map = records.map.lock();
                if let Some(rec) = map.records.get_mut(&key) {
                    rec.followers.retain(|(id, _)| *id != follower_id);
                }
            }
        });
        PlacementGate::follower_ticket(cell, Some(on_drop))
    }
}

/// A download's hold on its own record. It ends that record, and no other, when the download says
/// how it ended, or else when it is dropped (the download panicked, or its future was dropped): a
/// download ahead then leaves no record, a `Parked` record stays parked for its owner, and any
/// other `InProgress` record reads as failed.
pub(crate) struct DownloadGuard {
    records: Arc<DownloadRecords>,
    song_id: String,
    number: u64,
}

impl DownloadGuard {
    /// Transitions the record directly from `InProgress` to `Parked` (never `Failed`), bumping
    /// `park_round` and waking any waiters on `InProgress`.
    fn park(self, target: Target, line: String) {
        let parked = {
            let mut map = self.records.map.lock();
            let Some(record) = map
                .records
                .get_mut(&self.song_id)
                .filter(|record| record.number == self.number)
            else {
                return;
            };
            record.finished = None;
            record.info.status = DownloadStatus::Parked;
            record.info.error_message = None;
            record.parked_on = Some(target);
            record.parked_line = Some(line);
            record.park_round = record.park_round.wrapping_add(1);
            true
        };
        if parked {
            self.records.pulse();
        }
    }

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

    /// Lets the record go: a download ahead or cancelled run leaves none behind.
    fn remove(self) {
        let removed = {
            let mut map = self.records.map.lock();
            let own = map
                .records
                .get(&self.song_id)
                .is_some_and(|record| record.number == self.number);
            if own {
                if let Some(mut record) = map.records.remove(&self.song_id) {
                    record.release_all_followers();
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if removed {
            self.records.pulse();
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
            record.parked_on = None;
            record.parked_line = None;
            record.release_all_followers();
            how(&mut record.info);
        }
        self.records.pulse();
    }
}

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        let ended = {
            let mut map = self.records.map.lock();
            let open = map.records.get(&self.song_id).and_then(|record| {
                (record.number == self.number && record.info.status == DownloadStatus::InProgress)
                    .then_some(record.info.ahead)
            });
            match open {
                Some(true) => {
                    if let Some(mut record) = map.records.remove(&self.song_id) {
                        record.release_all_followers();
                    }
                }
                Some(false) => {
                    if let Some(record) = map.records.get_mut(&self.song_id) {
                        record.finished = Some(tokio::time::Instant::now());
                        record.info.status = DownloadStatus::Failed;
                        record.info.error_message = Some(DOWNLOAD_STOPPED.to_string());
                        record.release_all_followers();
                    }
                }
                None => {}
            }
            open.is_some()
        };
        if ended {
            self.records.pulse();
        }
    }
}

impl RecordMap {
    fn prune(&mut self, now: tokio::time::Instant, keep_for: Duration) {
        self.records.retain(|_, record| {
            record.info.status == DownloadStatus::Parked
                || record
                    .finished
                    .is_none_or(|at| now.saturating_duration_since(at) < keep_for)
        });
        let finished = self
            .records
            .values()
            .filter(|record| record.info.status != DownloadStatus::Parked && record.finished.is_some())
            .count();
        if finished <= DownloadRecords::MOST_FINISHED {
            return;
        }
        let mut oldest: Vec<(tokio::time::Instant, String)> = self
            .records
            .iter()
            .filter_map(|(id, record)| {
                (record.info.status != DownloadStatus::Parked)
                    .then_some(record.finished)
                    .flatten()
                    .map(|at| (at, id.clone()))
            })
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
    history: Arc<DownloadHistoryService>,
    notifications: Arc<NotificationService>,
    services: DownloadServices,

    /// The shared music folder, fixed at start for `Library:DownloadPath` and live for
    /// Navidrome auto-detection.
    music_folder: MusicFolder,
    cache_path: String,

    /// Locked on their own because the album walk reads them WITHOUT holding the download lock
    /// while a request can be writing to them under the lock.
    active_downloads: Arc<DownloadRecords>,
    /// The albums being fetched song by song outside a walk, each by its hold number, newest
    /// last: their tracks are filed and tagged as one walk's would be.
    held_albums: Mutex<Vec<(u64, Arc<AlbumTagContext<Loudness>>)>>,
    /// The number the next hold of an album listing takes.
    next_hold: AtomicU64,
    /// Allocates unique `RunOwner` values for outside callers (walks and direct `IDownloadService`
    /// calls) in a range disjoint from queue arrival numbers.
    next_outside_owner: AtomicU64,
    /// The albums being walked, by external id, each with its walk's source, people and answer. A
    /// walk asked for while one of the same album runs waits for that one: two walks side by side
    /// would each queue a batch for the same songs, and the second would orphan the first.
    album_walks: Mutex<HashMap<String, RunningWalk>>,
    /// Persisted journal of Album-mode background walks (`album-walks.json`).
    album_walk_journal: Arc<AlbumWalks>,
    /// Optional hook wired by the heart take-back book to cancel Album-mode walks on unheart.
    walk_take_back: OnceLock<Arc<dyn WalkTakeBackHook>>,
    /// Optional acquisition queue used to park member settles for a held file when a gate closes.
    held_settle_queue: OnceLock<Arc<crate::services::common::track_acquisition_queue::TrackAcquisitionQueue>>,
    /// Placement gate, borrow-checked locks, and root spawner shared with the rest of the host.
    gate_parts: GateParts,

    identifier: OnceLock<Arc<ReleaseIdentifier>>,

    /// The library the download joins a single to when no album folder holds its album, set once
    /// the app has built it. Empty, the download never looks at the library.
    library_sources: OnceLock<library_sibling::LibrarySources>,

    /// How the albums being fetched are named, so all of an album's songs are named alike.
    album_namings: names::AlbumNamings,

    /// How long a landed song waits for its names in its own language.
    names_wait: Mutex<Duration>,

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
        let music_folder = services
            .music_folder
            .clone()
            .unwrap_or_else(|| MusicFolder::with_identity(&core.settings, core.navidrome_identity.clone()));
        let configured_download_path = music_folder.configured_at_start_string();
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

        let gate_parts = services.gate_parts.clone().unwrap_or_else(|| {
            let locks = services
                .write_gate
                .as_ref()
                .map(|gate| Locks::with_write_lock(gate.gated_lock()))
                .unwrap_or_default();
            PlacementGate::standalone_parts(
                Arc::clone(&core.settings),
                music_folder.clone(),
                locks,
                CancellationToken::new(),
            )
        });
        let album_walk_journal = services
            .album_walks
            .clone()
            .unwrap_or_else(|| Arc::new(AlbumWalks::new(None)));
        let service = Arc::new_cyclic(|me| BaseDownloadService {
            me: me.clone(),
            backend,
            settings: core.settings,
            local_library: core.local_library,
            metadata: core.metadata,
            history: core.history,
            notifications: core.notifications,
            services,
            music_folder,
            cache_path,
            active_downloads: Arc::new(DownloadRecords::default()),
            held_albums: Mutex::new(Vec::new()),
            next_hold: AtomicU64::new(1),
            next_outside_owner: AtomicU64::new(1u64 << 62),
            album_walks: Mutex::new(HashMap::new()),
            album_walk_journal,
            walk_take_back: OnceLock::new(),
            held_settle_queue: OnceLock::new(),
            gate_parts,
            identifier: OnceLock::new(),
            library_sources: OnceLock::new(),
            album_namings: names::AlbumNamings::default(),
            names_wait: Mutex::new(Self::NAMES_WAIT),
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

        // Never create the music root at start while Octo's own library is enabled: a bare mount
        // point must stay untouched until the placement gate proves the real disk is mounted.
        let own_library_on = service.settings.current().own_library.enabled;
        let startup_dirs: Vec<String> = if own_library_on {
            vec![service.cache_path.clone()]
        } else {
            vec![service.download_path(), service.cache_path.clone()]
        };
        for dir in startup_dirs {
            if !dir.is_empty()
                && !std::path::Path::new(&dir).is_dir()
                && let Err(e) = std::fs::create_dir_all(&dir)
            {
                // Not fatal: a host without its music folder still starts, and the first
                // download says why it cannot place anything.
                error!("Failed to create directory: {dir}: {e}");
            }
        }
        service
    }

    /// Puts right, once Octo starts, every replace of a library file a stop left half done, under
    /// the gate's share and the placement lock through the placement gate. Only spawns when a
    /// Tokio runtime is active and the staging folder actually holds pending replacement records.
    pub(crate) fn recover_replacements_at_start(&self) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let records = self.staging_folder().join(placement::REPLACING_FOLDER);
        let has_pending = std::fs::read_dir(&records)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.ends_with(".json") || name.ends_with(".json.tmp")
            });
        if !has_pending {
            return;
        }
        let _ = self.spawn_recover_replacements();
    }

    /// Spawns startup recovery on `gate_parts.spawner` when a Tokio runtime is active.
    ///
    /// Phase 1 checks `MusicRoot` and recovers all music-only records (skipping records that also
    /// reference an uncovered target such as `Pool` with zero disk touches on that target). If any
    /// records were skipped, Phase 2 waits for `MusicRoot` plus the skipped targets to open and
    /// recovers the remaining records.
    pub(crate) fn spawn_recover_replacements(&self) -> Option<octo_gate_ticket::RootHandle<()>> {
        if tokio::runtime::Handle::try_current().is_err() {
            return None;
        }
        let staging = self.staging_folder();
        let gate = Arc::clone(&self.gate_parts.gate);
        let spawner = self.gate_parts.spawner.clone();
        Some(spawner.spawn_top(move |mut unlocked| async move {
            let cancel = crate::services::gate::check::GateCancel::none();
            let mut targets = crate::services::gate::check::TargetSet::music_root();

            loop {
                let mut report = placement::RecoveryReport::default();
                let outcome = gate
                    .outer_loop(
                        &mut unlocked,
                        targets,
                        &cancel,
                        &mut report,
                        |locks, passes, report_out| {
                            let staging = staging.clone();
                            Box::pin(async move {
                                let _share = locks.write_share().await;
                                let _placing = PLACEMENT.placing(locks).await;
                                if !placement::replacements_pending_with_pass(&staging, passes)? {
                                    *report_out = placement::RecoveryReport::default();
                                    return Ok(());
                                }
                                *report_out = placement::recover_replacements(&staging, passes)?;
                                Ok(())
                            })
                        },
                    )
                    .await;

                match outcome {
                    crate::services::gate::outer_loop::LoopOutcome::Done(()) => {
                        if report.skipped_targets.is_empty() {
                            return;
                        }
                        for skipped in report.skipped_targets.iter() {
                            targets.insert(skipped);
                        }
                    }
                    crate::services::gate::outer_loop::LoopOutcome::GateClosed(wait) => {
                        let app_token = gate.app_token().clone();
                        let park = octo_gate_ticket::Park::new((), wait.ticket);
                        tokio::select! {
                            biased;
                            () = app_token.cancelled() => return,
                            () = park.wait() => {}
                        }
                    }
                    crate::services::gate::outer_loop::LoopOutcome::JudgedError(err) => {
                        warn!("Startup replacement recovery stopped with an error: {err}");
                        return;
                    }
                    crate::services::gate::outer_loop::LoopOutcome::GateCancelled
                    | crate::services::gate::outer_loop::LoopOutcome::TakenBack => return,
                }
            }
        }))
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
        self.music_folder.current_string()
    }

    /// The shared music folder this download service writes into.
    pub fn music_folder(&self) -> &MusicFolder {
        &self.music_folder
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

    /// Placement gate, borrow-checked locks, and root spawner used by this download service.
    pub fn gate_parts(&self) -> &GateParts {
        &self.gate_parts
    }

    /// Persisted journal of Album-mode background walks.
    pub fn album_walk_journal(&self) -> &Arc<AlbumWalks> {
        &self.album_walk_journal
    }

    /// Wires the take-back hook that cancels Album-mode walks when their trigger song's heart is
    /// taken back.
    pub fn set_walk_take_back(&self, hook: Arc<dyn WalkTakeBackHook>) {
        let _ = self.walk_take_back.set(hook);
    }

    /// Wires the acquisition queue used to park member settles for held files when a gate closes.
    pub fn set_held_settle_queue(
        &self,
        queue: Arc<crate::services::common::track_acquisition_queue::TrackAcquisitionQueue>,
    ) {
        let _ = self.held_settle_queue.set(queue);
    }

    /// Allocates a fresh owner identity for an outside caller (walk or direct download call).
    pub fn next_outside_owner(&self) -> RunOwner {
        RunOwner(self.next_outside_owner.fetch_add(1, Ordering::AcqRel))
    }

    /// Releases followers waiting on `owner`'s parked record for `song_id` before `owner` runs its
    /// next point-1 check.
    pub fn release_owner_followers(&self, song_id: &str, owner: RunOwner) {
        self.active_downloads.release_owner_followers(song_id, owner);
    }

    /// Removes a parked record owned by `owner` when that owner leaves or is taken back.
    pub fn end_parked_record(&self, song_id: &str, owner: RunOwner) {
        self.active_downloads.end_parked_if_owner(song_id, owner);
    }

    /// Computes the placement gate targets required for a download with `options`.
    pub fn targets_for(&self, options: &DownloadOptions) -> TargetSet {
        let family_active = self
            .services
            .family
            .as_ref()
            .is_some_and(|f| f.pool_root().is_some());
        let wants_pool = family_active
            && (options
                .place
                .pool_members
                .as_ref()
                .is_some_and(|members| !members.is_empty())
                || options.replacement.as_ref().is_some_and(|r| r.is_personal()));
        if options.prefetch {
            if wants_pool {
                TargetSet::both()
            } else {
                TargetSet::music_root()
            }
        } else if wants_pool {
            TargetSet::both()
        } else {
            TargetSet::music_root()
        }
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
    ///
    /// Callers must pass `&mut Unlocked` and a fresh [`PointOnePass`] obtained from
    /// `PlacementGate::point_one`. The outer loop runs each locked attempt under a `PassSet`,
    /// drops the download permit and any transfer slot before waiting on another record or running
    /// `PlacementGate::judge_error`, and turns closed-root errors into [`DownloadGateClosed`]
    /// while parking the download's record without ever marking it `Failed`.
    pub async fn download_song_internal(
        &self,
        unlocked: &mut Unlocked,
        point_one: PointOnePass,
        external_provider: &str,
        external_id: &str,
        mut options: DownloadOptions,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<String> {
        let mut point_one = Some(point_one);
        if !options.prefetch {
            if outside_saves(&self.settings.current()).is_err() {
                point_one = None;
            }
            if !until_saves(&self.settings, cancellation_token, options.wait_stop.as_ref()).await {
                return Err(OperationCanceled.into());
            }
        }
        #[cfg(test)]
        crate::services::outside_music::counted::admit();
        if external_provider != self.provider_name() {
            anyhow::bail!("Provider '{external_provider}' is not supported");
        }

        let song_id = format!("ext-{external_provider}-{external_id}");
        let owner = options.owner.unwrap_or_else(|| self.next_outside_owner());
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

        let mut cancel = GateCancel::none().with_run(cancellation_token.clone());
        if let Some(wait_stop) = &options.wait_stop {
            cancel = cancel.with_wait_stop(wait_stop.clone());
        }
        if let Some(taken_back) = &options.taken_back {
            cancel = cancel.with_taken_back(taken_back.clone());
        }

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
                origins: Vec::new(),
                hold_refusals: options.place.hold_refusals,
                mornye_refused: options.place.mornye_refused,
            }
            .into());
        };

        // A download ahead has no row of its own; its lines go only to a heart's row that runs.
        let _hushed = options
            .prefetch
            .then(|| Hushed::new(self.services.tracker.as_ref(), external_provider, external_id));

        let mut targets = self.targets_for(&options);
        let mut next_passes: Option<PassSet> = point_one.map(PointOnePass::into_passes);
        let mut record: Option<DownloadGuard> = None;
        let mut state = DownloadState::new(self, &options, is_cache, silence, expected);

        loop {
            if cancel.is_cancelled(self.gate_parts.gate.app_token()) {
                state.transfer_slot = None;
                if let Some(guard) = record.take() {
                    guard.remove();
                }
                return Err(GateCancelled::new().into());
            }
            if cancel.is_taken_back() {
                state.transfer_slot = None;
                if let Some(guard) = record.take() {
                    guard.remove();
                }
                return Err(QueueTakenBack.into());
            }

            let passes = match next_passes.take() {
                Some(passes) => passes,
                None => match self.gate_parts.gate.point_one(unlocked, targets, &cancel).await {
                    PointOneOutcome::Pass(fresh) => fresh.into_passes(),
                    PointOneOutcome::Closed(wait) => {
                        // Drop any held transfer slot before parking so queued transfers proceed first.
                        state.transfer_slot = None;
                        if options.prefetch {
                            if let Some(guard) = record.take() {
                                guard.remove();
                            }
                            return Err(
                                DownloadGateClosed::from_wait(wait, song_id, owner, false, None).into()
                            );
                        }
                        if let Some(parked_err) =
                            self.resolve_parked_record(&song_id, owner, targets, &options)
                        {
                            drop(wait);
                            return Err(parked_err);
                        }
                        return Err(self.park_or_close_on_wait(wait, &song_id, owner, record.take()));
                    }
                    PointOneOutcome::Cancelled => {
                        state.transfer_slot = None;
                        if let Some(guard) = record.take() {
                            guard.remove();
                        }
                        return Err(GateCancelled::new().into());
                    }
                    PointOneOutcome::TakenBack => {
                        state.transfer_slot = None;
                        if let Some(guard) = record.take() {
                            guard.remove();
                        }
                        return Err(QueueTakenBack.into());
                    }
                },
            };

            let step = {
                let locks = LocksRef::from_unlocked(unlocked);
                // At width above 1, re-entering Transfer while still holding the transfer limiter
                // slot skips re-taking the download permit and keeps our FIFO place in the limiter.
                let skip_permit = state.resume == DownloadStep::Transfer && state.transfer_slot.is_some();
                if skip_permit {
                    if let Some(stale) = first_stale_target(&passes, targets) {
                        LockedStep::Retry(Exit::Stale(stale))
                    } else {
                        let mut permit = None;
                        self.download_locked(
                            external_provider,
                            external_id,
                            &song_id,
                            owner,
                            &options,
                            locks,
                            &passes,
                            &mut permit,
                            &mut record,
                            &mut state,
                            cancellation_token,
                        )
                        .await
                    }
                } else {
                    let permit_res = self
                        .lock_gated(locks, cancellation_token, options.wait_stop.as_ref())
                        .await;
                    match permit_res {
                        Err(err) => LockedStep::Error(err),
                        Ok(permit) => {
                            // Atomic epoch check right after acquiring the download permit: if the
                            // root moved or dropped while we waited behind another download, drop
                            // the permit immediately and re-check holding nothing.
                            if let Some(stale) = first_stale_target(&passes, targets) {
                                drop(permit);
                                LockedStep::Retry(Exit::Stale(stale))
                            } else {
                                let mut permit = Some(permit);
                                self.download_locked(
                                    external_provider,
                                    external_id,
                                    &song_id,
                                    owner,
                                    &options,
                                    locks,
                                    &passes,
                                    &mut permit,
                                    &mut record,
                                    &mut state,
                                    cancellation_token,
                                )
                                .await
                            }
                        }
                    }
                }
            };
            // Every gated lock guard and every borrow of `passes` has dropped here.
            drop(passes);

            match step {
                LockedStep::Done(path) => return Ok(path),
                LockedStep::Retry(Exit::Stale(target)) | LockedStep::Retry(Exit::NeedsGate(target)) => {
                    targets.insert(target);
                }
                LockedStep::CandidateJudge(err) => {
                    // Judge the candidate's file error holding no gated lock. At width above 1
                    // `state.transfer_slot` stays held across `judge_error_with_passes` and drops
                    // immediately before parking or stopping if the root is closed or the run ends.
                    match self
                        .gate_parts
                        .gate
                        .judge_error_with_passes(unlocked, targets, err, &cancel)
                        .await
                    {
                        JudgeWithPasses::Pass(_, fresh_passes) => {
                            if let Some(dl) = state.download.as_mut() {
                                dl.judged = Some(Judged::Pass);
                            }
                            next_passes = Some(fresh_passes);
                        }
                        JudgeWithPasses::GateClosed(wait) => {
                            state.transfer_slot = None;
                            if options.prefetch {
                                if let Some(guard) = record.take() {
                                    guard.remove();
                                }
                                return Err(DownloadGateClosed::from_wait(
                                    wait,
                                    song_id.to_string(),
                                    owner,
                                    false,
                                    None,
                                )
                                .into());
                            }
                            return Err(self.park_or_close_on_wait(wait, &song_id, owner, record.take()));
                        }
                        JudgeWithPasses::Cancelled => {
                            state.transfer_slot = None;
                            if let Some(guard) = record.take() {
                                guard.remove();
                            }
                            return Err(GateCancelled::new().into());
                        }
                        JudgeWithPasses::TakenBack => {
                            state.transfer_slot = None;
                            if let Some(guard) = record.take() {
                                guard.remove();
                            }
                            return Err(QueueTakenBack.into());
                        }
                    }
                }
                LockedStep::Retry(Exit::Judge(err)) => {
                    state.transfer_slot = None;
                    return self
                        .handle_locked_error(
                            unlocked,
                            targets,
                            &cancel,
                            &song_id,
                            owner,
                            &options,
                            record.take(),
                            err,
                        )
                        .await;
                }
                LockedStep::WaitRecord { pool_members } => {
                    let stop = options.wait_stop.as_ref();
                    if let Err(err) = self
                        .wait_for_record(unlocked, &song_id, cancellation_token, stop)
                        .await
                    {
                        state.transfer_slot = None;
                        if let Some(guard) = record.take() {
                            guard.remove();
                        }
                        return Err(err);
                    }
                    let active = self.active_download(&song_id);
                    let members_alone = pool_members.is_none()
                        && !is_cache
                        && active.as_ref().is_some_and(|active| active.pool_only);
                    if !members_alone
                        && let Some(DownloadInfo {
                            status: DownloadStatus::Completed,
                            local_path: Some(path),
                            ..
                        }) = &active
                    {
                        return Ok(path.clone());
                    }
                    if active
                        .as_ref()
                        .is_some_and(|active| active.status == DownloadStatus::Parked)
                    {
                        if let Some(parked_err) =
                            self.resolve_parked_record(&song_id, owner, targets, &options)
                        {
                            state.transfer_slot = None;
                            return Err(parked_err);
                        }
                        // Eligible to re-own (or the parked record already cleared): loop and re-check.
                        continue;
                    }
                    let failed_for_walk = stop.is_some()
                        && active
                            .as_ref()
                            .is_some_and(|active| active.status == DownloadStatus::Failed);
                    if members_alone || failed_for_walk || active.is_none() {
                        continue;
                    }
                    let msg = active
                        .and_then(|a| a.error_message)
                        .unwrap_or_else(|| "Download failed".to_string());
                    return Err(anyhow::anyhow!("{msg}"));
                }
                LockedStep::MeetParked => {
                    if let Some(parked_err) = self.resolve_parked_record(&song_id, owner, targets, &options) {
                        state.transfer_slot = None;
                        return Err(parked_err);
                    }
                    continue;
                }
                LockedStep::Error(err) => {
                    state.transfer_slot = None;
                    return self
                        .handle_locked_error(
                            unlocked,
                            targets,
                            &cancel,
                            &song_id,
                            owner,
                            &options,
                            record.take(),
                            err,
                        )
                        .await;
                }
            }
        }
    }

    pub(crate) fn park_or_close_on_wait(
        &self,
        wait: WaitAnswer,
        song_id: &str,
        owner: RunOwner,
        record: Option<DownloadGuard>,
    ) -> anyhow::Error {
        let owns_parked_record = if let Some(guard) = record {
            guard.park(wait.target, wait.line.clone());
            true
        } else {
            self.active_downloads
                .inspect_parked(song_id)
                .is_some_and(|p| p.owner == owner)
        };
        let on_drop_record = owns_parked_record.then(|| {
            let records = Arc::clone(&self.active_downloads);
            let key = song_id.to_string();
            let cleanup: Box<dyn FnOnce() + Send> = Box::new(move || {
                records.end_parked_if_owner(&key, owner);
            });
            cleanup
        });
        DownloadGateClosed::from_wait(
            wait,
            song_id.to_string(),
            owner,
            owns_parked_record,
            on_drop_record,
        )
        .into()
    }

    /// Decides what a caller meeting a `Parked` record does:
    /// - If it is the owner, or if its own target set currently reads `Open` (for example a shared
    ///   library download meeting a member record parked on `Pool`), returns `None` so the caller
    ///   re-owns the record on its next loop turn.
    /// - If the caller's own target set reads `Closed` on a different target than the record's
    ///   parked target, returns a probe-ticket [`DownloadGateClosed`] for the caller's own closed
    ///   target.
    /// - Otherwise returns a follower-ticket [`DownloadGateClosed`] bound to the parked record's
    ///   `park_round`.
    pub(crate) fn resolve_parked_record(
        &self,
        song_id: &str,
        owner: RunOwner,
        targets: TargetSet,
        options: &DownloadOptions,
    ) -> Option<anyhow::Error> {
        let parked = self.active_downloads.inspect_parked(song_id)?;
        if parked.owner == owner {
            return None;
        }
        if options.prefetch {
            return Some(AheadBusy.into());
        }
        match self.gate_parts.gate.read_answers(targets) {
            ReadAnswers::Open => None,
            ReadAnswers::Closed(wait) if wait.target != parked.target => {
                Some(DownloadGateClosed::from_wait(wait, song_id.to_string(), owner, false, None).into())
            }
            ReadAnswers::Closed(_) => {
                let ticket = self.active_downloads.follower_ticket(song_id, parked.park_round);
                Some(
                    DownloadGateClosed::follower(
                        parked.target,
                        parked.line,
                        song_id.to_string(),
                        owner,
                        ticket,
                    )
                    .into(),
                )
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_locked_error(
        &self,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        cancel: &GateCancel,
        song_id: &str,
        owner: RunOwner,
        options: &DownloadOptions,
        record: Option<DownloadGuard>,
        err: anyhow::Error,
    ) -> anyhow::Result<String> {
        // Unchecked pass-through errors never trigger an extra gate check.
        if err.downcast_ref::<AheadBusy>().is_some() {
            return Err(err);
        }
        if err.downcast_ref::<DownloadGateClosed>().is_some() {
            return Err(err);
        }
        if is_gate_cancelled(&err) {
            if let Some(guard) = record {
                guard.remove();
            }
            return Err(err);
        }
        if err.downcast_ref::<QueueTakenBack>().is_some() {
            if let Some(guard) = record {
                guard.remove();
            }
            return Err(err);
        }
        if err.downcast_ref::<OperationCanceled>().is_some() {
            if let Some(guard) = record {
                guard.remove();
            }
            info!("Download of {song_id} stopped");
            return Err(err);
        }
        if err.downcast_ref::<AcquisitionHeld>().is_some()
            || err
                .downcast_ref::<crate::services::common::HoldRefusalLimit>()
                .is_some()
            || err.downcast_ref::<ReplacementRejectedException>().is_some()
        {
            if options.prefetch {
                if let Some(guard) = record {
                    guard.remove();
                }
            } else if let Some(guard) = record {
                guard.fail(err.to_string(), tokio::time::Instant::now());
            }
            if err.downcast_ref::<ReplacementRejectedException>().is_some() {
                info!("Replacement download {song_id} refused: {err}");
            }
            return Err(err);
        }

        // Every other error runs `judge_error` holding no locks and no transfer slot before any
        // record is marked Failed.
        match self
            .gate_parts
            .gate
            .judge_error(unlocked, targets, err, cancel)
            .await
        {
            JudgeOutcome::GateClosed(wait) => {
                if options.prefetch {
                    if let Some(guard) = record {
                        guard.remove();
                    }
                    return Err(
                        DownloadGateClosed::from_wait(wait, song_id.to_string(), owner, false, None).into(),
                    );
                }
                Err(self.park_or_close_on_wait(wait, song_id, owner, record))
            }
            JudgeOutcome::Cancelled => {
                if let Some(guard) = record {
                    guard.remove();
                }
                Err(GateCancelled::new().into())
            }
            JudgeOutcome::TakenBack => {
                if let Some(guard) = record {
                    guard.remove();
                }
                Err(QueueTakenBack.into())
            }
            JudgeOutcome::Pass(err) => {
                if options.prefetch {
                    if let Some(guard) = record {
                        guard.remove();
                    }
                    info!("Downloading {song_id} ahead failed: {err:#}");
                    return Err(err);
                }
                if let Some(guard) = record {
                    guard.fail(err.to_string(), tokio::time::Instant::now());
                }
                error!("Download failed for {song_id}: {err:#}");
                Err(err)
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
    #[allow(clippy::too_many_arguments)]
    async fn already_here(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        external_provider: &str,
        external_id: &str,
        path: String,
        pool_members: &Option<Vec<String>>,
        prefetch: bool,
        for_owner_failed: &mut HashSet<String>,
    ) -> Result<Option<String>, Exit> {
        let existing = match (&self.services.family, pool_members) {
            (Some(placement), None) if !prefetch => {
                if for_owner_failed.contains(&path) {
                    return Ok(None);
                }
                match placement.for_owner_with_pass(locks, passes, &path).await? {
                    Some(promoted) => promoted,
                    None => {
                        for_owner_failed.insert(path);
                        return Ok(None);
                    }
                }
            }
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
        Ok(Some(existing))
    }

    /// Acquires the gated download permit through `locks`, stopping on `cancellation_token`,
    /// `stop`, or app shutdown.
    async fn lock_gated<'l>(
        &self,
        locks: LocksRef<'l>,
        cancellation_token: &CancellationToken,
        stop: Option<&CancellationToken>,
    ) -> anyhow::Result<octo_gate_ticket::GatedSemaphorePermit<'l, 'l>> {
        #[cfg(test)]
        if locks.download.available_permits() == 0 {
            self.waits_on_another.send_modify(|waits| *waits += 1);
        }
        let app_token = self.gate_parts.gate.app_token();
        tokio::select! {
            biased;
            () = app_token.cancelled() => Err(GateCancelled::new().into()),
            () = cancellation_token.cancelled() => Err(OperationCanceled.into()),
            () = stopped(stop) => Err(OperationCanceled.into()),
            permit = locks.download_permit() => {
                permit.map_err(|_| anyhow::anyhow!("the download lock is closed"))
            }
        }
    }

    /// Waits holding no gated locks until the song's `InProgress` download ends or parks.
    async fn wait_for_record(
        &self,
        unlocked: &mut Unlocked,
        song_id: &str,
        cancellation_token: &CancellationToken,
        stop: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        #[cfg(test)]
        self.waits_on_another.send_modify(|waits| *waits += 1);
        let signal = self.active_downloads.signal();
        let app_token = self.gate_parts.gate.app_token().clone();
        loop {
            let seen = signal.current();
            if !self.is_in_progress(song_id) {
                return Ok(());
            }
            #[cfg(test)]
            self.at_record_wait().await;
            let (_u, beside) = unlocked.beside();
            tokio::select! {
                biased;
                () = app_token.cancelled() => return Err(GateCancelled::new().into()),
                () = cancellation_token.cancelled() => return Err(OperationCanceled.into()),
                () = stopped(stop) => return Err(OperationCanceled.into()),
                res = signal.wait_for_beside(&beside, |now| *now != seen) => {
                    if res.is_err() {
                        return Ok(());
                    }
                }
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
            return self
                .local_library
                .get_local_path_for_external_song_excluding(external_provider, external_id, exclude)
                .await;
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

    #[allow(clippy::too_many_arguments)]
    async fn download_locked<'l>(
        &self,
        external_provider: &str,
        external_id: &str,
        song_id: &str,
        owner: RunOwner,
        options: &DownloadOptions,
        locks: LocksRef<'l>,
        passes: &PassSet,
        permit: &mut Option<octo_gate_ticket::GatedSemaphorePermit<'l, 'l>>,
        record: &mut Option<DownloadGuard>,
        state: &mut DownloadState,
        cancellation_token: &CancellationToken,
    ) -> LockedStep {
        match self
            .download_locked_body(
                external_provider,
                external_id,
                song_id,
                owner,
                options,
                locks,
                passes,
                permit,
                record,
                state,
                cancellation_token,
            )
            .await
        {
            Ok(step) => step,
            Err(err) => {
                if let Some(gated) = err.downcast_ref::<GatedFsError>() {
                    match gated {
                        GatedFsError::Stale(target) => {
                            return LockedStep::Retry(Exit::Stale(*target));
                        }
                        GatedFsError::NeedsGate(target) => {
                            return LockedStep::Retry(Exit::NeedsGate(*target));
                        }
                        _ => {}
                    }
                }
                match err.downcast::<Exit>() {
                    Ok(Exit::Stale(target)) => LockedStep::Retry(Exit::Stale(target)),
                    Ok(Exit::NeedsGate(target)) => LockedStep::Retry(Exit::NeedsGate(target)),
                    Ok(Exit::Judge(inner)) => LockedStep::Error(inner),
                    Err(err) => LockedStep::Error(err),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_locked_body<'l>(
        &self,
        external_provider: &str,
        external_id: &str,
        song_id: &str,
        owner: RunOwner,
        options: &DownloadOptions,
        locks: LocksRef<'l>,
        passes: &PassSet,
        permit: &mut Option<octo_gate_ticket::GatedSemaphorePermit<'l, 'l>>,
        record: &mut Option<DownloadGuard>,
        state: &mut DownloadState,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<LockedStep> {
        if state.resume == DownloadStep::Prepare
            && let Some(step) = self
                .download_prepare(
                    external_provider,
                    external_id,
                    song_id,
                    owner,
                    options,
                    locks,
                    passes,
                    permit,
                    record,
                    state,
                )
                .await?
        {
            return Ok(step);
        }
        if state.resume == DownloadStep::Transfer
            && let Some(step) = self
                .download_transfer(
                    external_id,
                    options,
                    locks,
                    passes,
                    permit,
                    state,
                    cancellation_token,
                )
                .await?
        {
            return Ok(step);
        }
        self.download_finish(
            external_provider,
            external_id,
            song_id,
            options,
            locks,
            passes,
            permit,
            record,
            state,
            cancellation_token,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_prepare<'l>(
        &self,
        external_provider: &str,
        external_id: &str,
        song_id: &str,
        owner: RunOwner,
        options: &DownloadOptions,
        locks: LocksRef<'l>,
        passes: &PassSet,
        permit: &mut Option<octo_gate_ticket::GatedSemaphorePermit<'l, 'l>>,
        record: &mut Option<DownloadGuard>,
        state: &mut DownloadState,
    ) -> anyhow::Result<Option<LockedStep>> {
        let family = self.services.family.as_ref().filter(|f| f.pool_root().is_some());
        let is_cache = state.is_cache;
        let flac_only = state.flac_only;
        let landed_first = state.landed_first;

        if !state.warmed_library && !is_cache && !options.prefetch && options.replacement.is_none() {
            self.warm_library();
            state.warmed_library = true;
        }

        let takes = |path: &str| {
            file_exists(path)
                && (!flac_only || (is_flac_path(path) && !family.is_some_and(|f| f.made_from_lossy(path))))
        };

        // If another non-prefetch download of this song is already in progress, wait on it before
        // running `already_downloaded` / `for_owner` so racing callers never promote a pool copy
        // concurrently with the active download.
        if !is_cache && !options.prefetch && self.is_in_progress(song_id) {
            info!("Download already in progress for {song_id}, waiting...");
            *permit = None;
            return Ok(Some(LockedStep::WaitRecord {
                pool_members: state.pool_members.clone(),
            }));
        }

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
                        locks,
                        passes,
                        external_provider,
                        external_id,
                        path,
                        &state.pool_members,
                        options.prefetch,
                        &mut state.for_owner_failed,
                    )
                    .await?
            {
                return Ok(Some(LockedStep::Done(existing)));
            }
        } else if is_cache
            && let Some(cached) = self
                .get_cached_file_path(external_provider, external_id)
                .filter(|path| file_exists(path))
        {
            info!("Song found in cache: {cached}");
            touch_access_time(&cached);
            self.track(|t| t.complete(external_provider, external_id, None));
            return Ok(Some(LockedStep::Done(cached)));
        }

        // Check if another download of this song is in progress: drop the permit and let the outer
        // loop await the record holding nothing.
        if self.is_in_progress(song_id) {
            if options.prefetch {
                return Err(AheadBusy.into());
            }
            info!("Download already in progress for {song_id}, waiting...");
            *permit = None;
            return Ok(Some(LockedStep::WaitRecord {
                pool_members: state.pool_members.clone(),
            }));
        }

        // Check if a parked record exists for this song: either re-own it or return to the outer
        // loop to park as a follower or on our own closed target.
        let desired_pool_only = state.pool_members.is_some() && !options.prefetch;
        if let Some(parked) = self.active_downloads.inspect_parked(song_id) {
            let can_reown = parked.owner == owner
                || (!options.prefetch
                    && matches!(
                        self.gate_parts.gate.read_answers(self.targets_for(options)),
                        ReadAnswers::Open
                    ));
            if can_reown {
                if let Some(guard) = self.active_downloads.reown(
                    song_id,
                    owner,
                    desired_pool_only,
                    options.place.live_shared.clone(),
                    options.prefetch,
                ) {
                    *record = Some(guard);
                } else {
                    *permit = None;
                    return Ok(Some(LockedStep::MeetParked));
                }
            } else {
                *permit = None;
                return Ok(Some(LockedStep::MeetParked));
            }
        }

        // Set Searching at most once so a re-entry never regresses the tracker stage.
        if !state.stage_searching_sent {
            self.track(|t| {
                t.stage(
                    external_provider,
                    external_id,
                    AcquisitionState::Searching,
                    None,
                    None,
                )
            });
            state.stage_searching_sent = true;
        }

        // Network metadata reads run once and stay in `DownloadState` across `WaitRecord`.
        if state.song.is_none() {
            let mut song: Option<Song> = None;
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
                song = album
                    .songs
                    .iter()
                    .find(|s| s.external_id.as_deref() == Some(external_id))
                    .cloned();
                listed = Some(album);
            }
            if song.is_none() {
                song = self.metadata.get_song(external_provider, external_id).await;
            }
            let Some(mut song) = song else {
                anyhow::bail!("Song not found");
            };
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
            song.duration = as_i32(&state.expected);
            state.song = Some(song);
            state.listed = listed;
        }

        let song_snapshot = state.song.clone().expect("song populated above");
        // A file of the song that landed for someone else while this request waited behind theirs
        // is judged by this download's own gates first: one they pass is this download's, and
        // nothing is downloaded again; one they refuse is never taken as this song's copy below,
        // and the download fetches its own.
        if landed_first && !is_cache && options.replacement.is_none() && !options.upgrade_search {
            for path in options.place.landed.iter().filter(|path| takes(path)) {
                if state.passed_over.contains(path) {
                    continue;
                }
                if !state.judged_landed_paths.contains(path) {
                    let mut judged = state.make_track_download(
                        external_provider,
                        external_id,
                        options,
                        song_snapshot.clone(),
                        Some(passes.for_child()),
                    );
                    let accepted = self.backend.judge_landed(self, &mut judged, path).await;
                    judged.passes = None;
                    state.judged_landed_paths.insert(path.clone());
                    if accepted == Some(false) {
                        info!(
                            "'{} - {}' landed for someone else at {path}, and this download's own check does not pass it; it fetches its own",
                            song_snapshot.artist, song_snapshot.title
                        );
                        state.passed_over.push(path.clone());
                        continue;
                    }
                    if accepted == Some(true) {
                        info!(
                            "'{} - {}' landed for someone else at {path}, and this download's own check passes it; nothing is downloaded again",
                            song_snapshot.artist, song_snapshot.title
                        );
                    }
                }
                if let Some(existing) = self
                    .already_here(
                        locks,
                        passes,
                        external_provider,
                        external_id,
                        path.clone(),
                        &state.pool_members,
                        options.prefetch,
                        &mut state.for_owner_failed,
                    )
                    .await?
                {
                    return Ok(Some(LockedStep::Done(existing)));
                }
            }
        }

        if !is_cache
            && options.replacement.is_none()
            && !options.upgrade_search
            && !options.skip_scan_ownership
            && (self.settings.current().subsonic.skip_owned_songs || options.prefetch)
            && let Some(ownership) = &self.services.ownership
            && let Some(owned) = ownership
                .find_excluding(
                    Some(&song_snapshot.artist),
                    Some(&song_snapshot.title),
                    song_snapshot.duration,
                    Some(&song_snapshot.album),
                    offered_import.as_deref(),
                )
                .await
                .filter(|owned| !flac_only || owned.lossless || options.prefetch)
                .filter(|owned| !state.passed_over.contains(&owned.absolute_path))
                .filter(|owned| !self.is_offered_import(external_id, &owned.absolute_path))
        {
            let decision = LibraryOwnership::decide(
                Some(&owned),
                self.source_can_be_lossless(options.source_override),
                self.better_quality_for(options.requested_by.as_deref()),
            );
            if decision == OwnedDecision::KeepAndUpgrade && !options.prefetch {
                self.queue_upgrade_for(
                    &owned,
                    &song_snapshot,
                    options.requested_by.as_deref().unwrap_or_default(),
                );
            }
            info!(
                "'{} - {}' is already in your library ({}) at {}; not downloading another copy{}",
                song_snapshot.artist,
                song_snapshot.title,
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
                    Some(&song_snapshot.artist),
                    Some(&song_snapshot.title),
                    Some(&owned.absolute_path),
                )
            });
            return Ok(Some(LockedStep::Done(owned.absolute_path)));
        }

        let family_file = match family {
            Some(family) if !is_cache && options.replacement.is_none() && !options.upgrade_search => family
                .find_song(external_provider, external_id, &song_snapshot)
                .await
                .filter(|found| !flac_only || found.is_real_flac())
                .filter(|found| !state.passed_over.contains(&found.path)),
            _ => None,
        };
        let family_file = match family_file {
            Some(found) if landed_first => {
                if state.judged_landed_paths.contains(&found.path) {
                    Some(found)
                } else {
                    let mut judged = state.make_track_download(
                        external_provider,
                        external_id,
                        options,
                        song_snapshot.clone(),
                        Some(passes.for_child()),
                    );
                    let accepted = self.backend.judge_landed(self, &mut judged, &found.path).await;
                    judged.passes = None;
                    state.judged_landed_paths.insert(found.path.clone());
                    if accepted == Some(false) {
                        info!(
                            "'{} - {}' is on disk for the family at {}, and this download's own check does not pass it; it fetches its own",
                            song_snapshot.artist, song_snapshot.title, found.path
                        );
                        state.passed_over.push(found.path.clone());
                        None
                    } else {
                        Some(found)
                    }
                }
            }
            found => found,
        };
        if let Some(family) = family
            && let Some(found) = family_file
        {
            let promoted_path = match &state.pool_members {
                Some(_) => Some(found.path.clone()),
                None if options.prefetch => Some(found.path.clone()),
                None => {
                    if state.for_owner_failed.contains(&found.path) {
                        None
                    } else {
                        let res = family.for_owner_with_pass(locks, passes, &found.path).await?;
                        if res.is_none() {
                            state.for_owner_failed.insert(found.path.clone());
                        }
                        res
                    }
                }
            };
            if let Some(path) = promoted_path {
                info!(
                    "'{} - {}' is already on disk for the family at {path}; not downloading another copy",
                    song_snapshot.artist, song_snapshot.title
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
                let shown = state
                    .pool_members
                    .as_ref()
                    .and_then(|members| members.first())
                    .and_then(|first| family.link_path_for(&path, first))
                    .unwrap_or_else(|| path.clone());
                self.track(|t| {
                    t.already_in_library(
                        external_provider,
                        external_id,
                        Some(&song_snapshot.artist),
                        Some(&song_snapshot.title),
                        Some(&shown),
                    )
                });
                return Ok(Some(LockedStep::Done(path)));
            }
        }

        if record.is_none() {
            match self.active_downloads.start(
                song_id.to_string(),
                owner,
                DownloadInfo {
                    song_id: song_id.to_string(),
                    external_id: external_id.to_string(),
                    external_provider: external_provider.to_string(),
                    status: DownloadStatus::InProgress,
                    started_at: Utc::now(),
                    ahead: options.prefetch,
                    pool_only: state.pool_members.is_some() && !options.prefetch,
                    ..Default::default()
                },
                options.place.live_shared.clone(),
                tokio::time::Instant::now(),
                state.keep_for,
            ) {
                Ok(guard) => *record = Some(guard),
                Err(ParkedRecordPresent) => {
                    *permit = None;
                    return Ok(Some(LockedStep::MeetParked));
                }
            }
        }

        if let Some(journal) = &self.services.action_journal
            && journal.is_never_requested(Some(&song_snapshot.artist), Some(&song_snapshot.title))
        {
            info!(
                "Skipping '{} - {}': it was removed with Delete from disk, so it is not downloaded again. \
                 Put it back from the trash, or choose Allow downloading again beside it in the Library \
                 actions history on the dashboard.",
                song_snapshot.artist, song_snapshot.title
            );
            anyhow::bail!(
                "'{} - {}' was removed with Delete from disk, so it is not downloaded again; put it back \
                 from the trash, or allow downloading it again in the dashboard's Library actions history",
                song_snapshot.artist,
                song_snapshot.title
            );
        }

        if state.requested.is_none() {
            let requested = RequestedIdentity {
                track_id: external_id.to_string(),
                ..RequestedIdentity::new(
                    &song_snapshot.artist,
                    &song_snapshot.title,
                    &song_snapshot.album,
                    song_snapshot.track,
                )
            };
            self.start_album_pick(&song_snapshot, &requested);
            if !options.prefetch && options.replacement.is_none() {
                self.start_own_names(&song_snapshot);
            }
            state.requested = Some(requested);
        }

        let song = state.song.as_mut().expect("song populated above");
        let promoted = if options.prefetch
            || options.replacement.is_some()
            || options.upgrade_search
            || (options.place.keep_anyway && !heard_an_ahead_copy(&options.place))
        {
            None
        } else {
            self.promote_ahead(external_provider, external_id, song, &options.place, passes)?
        };

        let gated = matches!(
            options.place.origin,
            Some(AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart | AcquisitionOrigin::Play)
        ) && !options.place.gates.is_empty();
        let promoted = match promoted {
            Some((landed, fetched_from, identity)) if gated => {
                let mut judged = state.make_track_download(
                    external_provider,
                    external_id,
                    options,
                    state.song.clone().expect("song populated"),
                    Some(passes.for_child()),
                );
                let ok = self
                    .backend
                    .judge_ahead(self, &mut judged, &landed, identity)
                    .await;
                judged.passes = None;
                if ok {
                    state.song = Some(judged.song);
                    Some((landed, fetched_from))
                } else {
                    let _ = gated_fs::remove_file(passes, Path::new(&landed));
                    None
                }
            }
            Some((landed, fetched_from, identity)) => {
                let mut judged = state.make_track_download(
                    external_provider,
                    external_id,
                    options,
                    state.song.clone().expect("song populated"),
                    Some(passes.for_child()),
                );
                self.backend.judge_ahead_joiners(&judged, &landed, identity).await;
                judged.passes = None;
                Some((landed, fetched_from))
            }
            None => None,
        };

        state.promoted = promoted;
        state.resume = DownloadStep::Transfer;
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_transfer<'l>(
        &self,
        external_id: &str,
        options: &DownloadOptions,
        locks: LocksRef<'l>,
        passes: &PassSet,
        permit: &mut Option<octo_gate_ticket::GatedSemaphorePermit<'l, 'l>>,
        state: &mut DownloadState,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<Option<LockedStep>> {
        let external_provider = self.provider_name();
        let (landed_path, fetched_from, fetched_video, muted) =
            if let Some((landed, fetched_from)) = state.promoted.take() {
                (landed, fetched_from, None, false)
            } else {
                // Parallel only once slskd has proven it files each download in its own folder;
                // until then the download permit is held through the transfer. At width above 1
                // the slot stays in `DownloadState` across candidate `Judge` exits so re-entry
                // preserves its FIFO place in the limiter.
                if state.transfer_slot.is_none()
                    && let Some(concurrency) = &self.services.concurrency
                    && concurrency.current() > 1
                {
                    *permit = None;
                    let app_token = self.gate_parts.gate.app_token();
                    match concurrency
                        .transfers()
                        .enter_with_app(cancellation_token, app_token)
                        .await
                    {
                        Ok(acquired) => {
                            state.transfer_slot = Some(acquired);
                            if let Some(stale) = first_stale_target(passes, self.targets_for(options)) {
                                return Ok(Some(LockedStep::Retry(Exit::Stale(stale))));
                            }
                        }
                        Err(_) => {
                            if app_token.is_cancelled() {
                                return Err(GateCancelled::new().into());
                            }
                            return Err(OperationCanceled.into());
                        }
                    }
                }
                if state.download.is_none() {
                    let song = state.song.take().expect("song populated by prepare");
                    let dl = state.make_track_download(external_provider, external_id, options, song, None);
                    state.download = Some(dl);
                }
                let dl = state.download.as_mut().expect("download initialized");
                dl.passes = Some(passes.for_child());
                let transferred = self.backend.download_track(self, dl, cancellation_token).await;
                // Clear the child pass immediately so no root handle outlives this locked turn.
                dl.passes = None;
                match transferred {
                    Ok(landed) => {
                        // Drop the transfer slot once the transfer ends with a file.
                        state.transfer_slot = None;
                        let TrackDownload {
                            song: downloaded,
                            fetched_from,
                            fetched_video,
                            muted,
                            ..
                        } = state.download.take().expect("download initialized");
                        state.song = Some(downloaded);
                        (landed, fetched_from, fetched_video, muted)
                    }
                    Err(err) => {
                        if let Some(gated) = err.downcast_ref::<GatedFsError>()
                            && (gated.is_stale() || gated.is_needs_gate())
                        {
                            *permit = None;
                            return Err(err);
                        }
                        if err.downcast_ref::<RootFileError>().is_some() && dl.has_pending_candidate() {
                            *permit = None;
                            return Ok(Some(LockedStep::CandidateJudge(err)));
                        }
                        state.transfer_slot = None;
                        return Err(err);
                    }
                }
            };

        if let Some(context) = &options.album_context
            && let Some(song) = state.song.as_mut()
        {
            context.place(external_id, song);
        }
        if options.place.keep_anyway
            && let Some(song) = state.song.as_mut()
        {
            kept_by_you(song);
        }

        state.landed_path = Some(landed_path);
        state.landed_music_root = passes.root_for(Target::MusicRoot).map(Path::to_path_buf);
        state.fetched_from = fetched_from;
        state.fetched_video = fetched_video;
        state.muted = muted;
        state.resume = DownloadStep::Finish;

        // Placing, tagging and registering touch the library and the mapping file, and those stay
        // one at a time.
        if permit.is_none() {
            let app_token = self.gate_parts.gate.app_token();
            let acquired = tokio::select! {
                biased;
                () = app_token.cancelled() => return Err(GateCancelled::new().into()),
                () = cancellation_token.cancelled() => return Err(OperationCanceled.into()),
                res = locks.download_permit() => {
                    res.map_err(|_| anyhow::anyhow!("the download lock is closed"))?
                }
            };
            *permit = Some(acquired);
        }
        if let Some(stale) = first_stale_target(passes, self.targets_for(options)) {
            *permit = None;
            return Ok(Some(LockedStep::Retry(Exit::Stale(stale))));
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_finish<'l>(
        &self,
        external_provider: &str,
        external_id: &str,
        song_id: &str,
        options: &DownloadOptions,
        locks: LocksRef<'l>,
        passes: &PassSet,
        permit: &mut Option<octo_gate_ticket::GatedSemaphorePermit<'l, 'l>>,
        record: &mut Option<DownloadGuard>,
        state: &mut DownloadState,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<LockedStep> {
        let family = self.services.family.as_ref().filter(|f| f.pool_root().is_some());
        let is_cache = state.is_cache;
        let silence = state.silence;
        let flac_only = state.flac_only;
        let mut landed_path = state
            .landed_path
            .clone()
            .expect("finish entered with landed_path");

        // If the music root moved while the staged file was held in `DownloadState`, stop before
        // performing any file operation on the old path.
        if let Some(prev_root) = state.landed_music_root.as_deref()
            && let Err(moved) = passes.check_root_moved(Target::MusicRoot, prev_root, Path::new(&landed_path))
        {
            return Err(anyhow::Error::new(moved));
        }

        Self::ensure_on_disk_with_pass(passes, &landed_path)?;

        if !state.extension_checked {
            let extension_fix =
                self.fix_landed_extension(passes, &landed_path, external_provider, external_id)?;
            if let Some(fix) = &extension_fix {
                landed_path = fix.path.clone();
                state.landed_path = Some(landed_path.clone());
            }
            state.extension_fix = extension_fix;
            state.extension_checked = true;
        }

        let landed_unrooted = matches!(
            passes.roots().match_path(Path::new(&landed_path)),
            RootMatch::Outside { .. }
        )
        .then(|| {
            passes
                .for_child()
                .with_unrooted_paths([PathBuf::from(&landed_path)])
        });
        let finish_passes = landed_unrooted.as_ref().unwrap_or(passes);
        let discard_temp_if_cancelled = |landed: &str| {
            let shared_held =
                options.place.keep_anyway || options.place.held_files.iter().any(|held| held == landed);
            if !shared_held {
                let _ = gated_fs::remove_file(finish_passes, Path::new(landed));
            }
        };
        if cancellation_token.is_cancelled() {
            discard_temp_if_cancelled(&landed_path);
            return Err(OperationCanceled.into());
        }

        let song = state.song.as_mut().expect("song populated before finish");
        // Asked for a real FLAC copy: anything else, or a FLAC the spectrum check found was made
        // from lossy audio, is thrown away rather than kept.
        if flac_only && (!is_flac_path(&landed_path) || song.transcoded_from.is_some()) {
            warn!(
                "'{} - {}' had to be a real FLAC copy, and {landed_path} is not one; discarding it",
                song.artist, song.title
            );
            if let Err(err) = gated_fs::remove_file(finish_passes, Path::new(&landed_path))
                && (err.is_stale()
                    || err.is_needs_gate()
                    || err.as_root_file().is_some_and(RootFileError::is_lost_disk))
            {
                return Err(err.into_anyhow());
            }
            anyhow::bail!(NO_REAL_FLAC);
        }

        song.local_path = Some(landed_path.clone());
        if !state.stage_importing_sent {
            self.track(|t| {
                t.stage(
                    external_provider,
                    external_id,
                    AcquisitionState::Importing,
                    None,
                    None,
                )
            });
            state.stage_importing_sent = true;
        }
        let finalize = std::time::Instant::now();

        let loudness = self.start_loudness(&landed_path);
        let requested = state
            .requested
            .as_ref()
            .expect("requested identity captured in prepare");
        let placing_root = state.pool_root.as_deref();
        let _ = requested.placing.set(Placing {
            walk: options.album_context.is_some(),
            scope: PlacedScope::of(state.pool_members.as_deref().filter(|_| placing_root.is_some())),
            library_route: !is_cache && !options.prefetch && options.replacement.is_none(),
            ..self.placing_for(placing_root)
        });

        self.identify(song, requested, &landed_path, options.album_context.as_deref())
            .await;
        if let (Some(fix), Some(plan)) = (&state.extension_fix, song.tag_plan.as_mut()) {
            plan.notes.push(format!(
                "renamed from {} to {}: the file is {}",
                fix.from, fix.to, fix.format
            ));
        }
        self.apply_loudness(song, loudness, &landed_path).await;
        self.learn_disc_count(
            song,
            requested,
            external_provider,
            external_id,
            state.listed.as_ref(),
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

        if cancellation_token.is_cancelled() {
            discard_temp_if_cancelled(&landed_path);
            return Err(OperationCanceled.into());
        }

        let pool_root = state.pool_root.as_deref();
        let ahead_folder = state.ahead_folder.as_deref();
        let mut placement = match (&options.replacement, pool_root, ahead_folder) {
            (_, _, Some(folder)) => {
                match self.place_ahead_with_pass(
                    finish_passes,
                    &landed_path,
                    folder,
                    external_provider,
                    external_id,
                ) {
                    Ok(path) => Placement::new(path, false),
                    Err(Exit::Judge(err)) => return Err(err),
                    Err(exit) => {
                        *permit = None;
                        return Ok(LockedStep::Retry(exit));
                    }
                }
            }
            (None, None, None) => match self
                .place_or_hold_with_pass(
                    locks,
                    finish_passes,
                    song,
                    requested,
                    &landed_path,
                    None,
                    options.source_override,
                    &state.waiting_for_it,
                )
                .await
            {
                Ok(placed) => placed,
                Err(Exit::Judge(err)) => return Err(err),
                Err(exit) => {
                    *permit = None;
                    return Ok(LockedStep::Retry(exit));
                }
            },
            (None, Some(root), None) => match self
                .place_or_hold_with_pass(
                    locks,
                    finish_passes,
                    song,
                    requested,
                    &landed_path,
                    Some(root),
                    options.source_override,
                    &state.waiting_for_it,
                )
                .await
            {
                Ok(placed) => placed,
                Err(Exit::Judge(err)) => return Err(err),
                Err(exit) => {
                    *permit = None;
                    return Ok(LockedStep::Retry(exit));
                }
            },
            (Some(_), _, None) => match self.stage_replacement_with_pass(finish_passes, &landed_path) {
                Ok(placed) => placed,
                Err(Exit::Judge(err)) => return Err(err),
                Err(exit) => {
                    *permit = None;
                    return Ok(LockedStep::Retry(exit));
                }
            },
        };
        if let Some(storage) = placement.storage_error {
            return Err(anyhow::Error::new(storage));
        }
        if let Some(why) = placement.failed.as_deref() {
            anyhow::bail!("The song could not be filed in the library: {why}");
        }
        let mut local_path = placement.path.clone();
        song.local_path = Some(local_path.clone());
        song.layout_values = placement.values.clone().map(Box::new);
        if let Some(sibling) = placement.pinned.as_ref() {
            self.pin_to_folder(song, sibling);
        }
        Self::ensure_on_disk(Some(&local_path)).map_err(|error| {
            StorageWriteError::from(DownloadTagFailure::SongUnconfirmed(error.to_string()))
        })?;
        let writing = std::time::Instant::now();
        let replacing = options.replacement.as_ref().map(|r| r.original_path.clone());
        let tagged = self
            .write_metadata_replacing(
                Some(finish_passes),
                &local_path,
                song,
                replacing.as_deref(),
                ahead_folder.is_some(),
            )
            .await;
        let cover = match tagged {
            Ok(cover) => cover,
            Err(failure) => {
                // Only normal library placement supplies layout values. Held files and staged
                // replacements are not library copies, and the Family pool has not been filed
                // into anyone's library yet.
                if matches!(&failure, DownloadTagFailure::OriginalKept(_))
                    && placement.values.is_some()
                    && !is_cache
                    && ahead_folder.is_none()
                    && replacing.is_none()
                    && pool_root.is_none()
                    && !Self::is_staged_upload(&local_path)
                    && !family.is_some_and(|family| family.is_member_root_path(&local_path))
                    && passes.roots().target_of(Path::new(&local_path)) == Some(Target::MusicRoot)
                    && let Err(error) = self
                        .local_library
                        .register_downloaded_song_with_pass(
                            song,
                            &local_path,
                            kept_heart(&options.place, song),
                            passes,
                        )
                        .await
                {
                    warn!("Could not register the kept download at {local_path}: {error:#}");
                }
                let storage = StorageWriteError::from(failure);
                debug!("Tagging did not finish for {local_path}: {}", storage.detail);
                return Err(storage.into());
            }
        };
        if let (Some(context), Some(plan)) = (&options.album_context, &song.tag_plan) {
            context.set_loudness(
                &local_path,
                plan.integrated_lufs
                    .map(|lufs| Loudness::new(lufs, 0.0, plan.true_peak_dbfs.unwrap_or(0.0))),
            );
        }

        if let Some(mut values) = song.layout_values.take() {
            let written = open_tags(&local_path)
                .ok()
                .map(|file| crate::services::common::album_identity::LayoutTags::read(&file));
            values.tags = Some(
                written
                    .map(|tags| tags.snapshot())
                    .unwrap_or_else(|| TagSnapshot::of_song(song)),
            );
            song.layout_values = Some(values);
        }
        if ahead_folder.is_some() {
            let kept = self.keep_ahead(
                external_provider,
                external_id,
                &local_path,
                song.clone(),
                (state.fetched_from.as_deref(), state.fetched_video.as_deref()),
                passes,
            );
            if let Some(record) = record.take() {
                record.remove();
            }
            return Ok(LockedStep::Done(kept));
        }
        if let Some(replacement) = &options.replacement {
            placement = match self
                .reveal_replacement_with_pass(locks, passes, song, requested, &local_path, replacement)
                .await
            {
                Ok(placed) => placed,
                Err(exit) => return Err(after_download_placement_exit(exit)),
            };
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
            context.set_placed(&local_path, song);
        }
        if !is_cache {
            self.write_sidecars_with_pass(finish_passes, song, &placement, cover.as_deref());
        }
        if let Some(plan) = song.tag_plan.as_deref_mut() {
            plan.stage_seconds
                .insert("write".to_string(), writing.elapsed().as_secs_f64());
            plan.stage_seconds
                .insert("total".to_string(), finalize.elapsed().as_secs_f64());
        }
        if let Some(plan) = song.tag_plan.as_deref() {
            info!("{}", plan.describe_song(song));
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

        if let Some(seconds) = open_tags(&local_path)
            .ok()
            .map(|file| file.duration_seconds())
            .filter(|&seconds| seconds > 0)
        {
            self.metadata.remember_file_length(external_id, seconds);
        }
        if !is_cache && let Some(arrivals) = &self.services.arrivals {
            arrivals.arrived(&key_of(external_provider, external_id), &local_path);
        }
        if !is_cache
            && options.replacement.is_none()
            && let Some(values) = song.layout_values.as_deref()
        {
            let scope = PlacedScope::of(state.pool_members.as_deref().filter(|_| pool_root.is_some()));
            let album_id = song
                .joins_album
                .as_ref()
                .and_then(|grouping| grouping.album_id.as_deref());
            self.note_placed(values, &local_path, scope, album_id);
        }

        if let Some(playlists) = &self.services.playlist_sync
            && let Some(playlist_id) = playlists.get_playlist_id_for_track(song_id)
        {
            info!("Track {song_id} belongs to playlist {playlist_id}, adding to M3U");
            let _playlists = PLAYLISTS.lock().await;
            if let Err(e) = playlists
                .add_track_to_m3u(&playlist_id, song, &local_path, false)
                .await
            {
                warn!("Failed to update playlist M3U for track {song_id}: {e}");
            }
        }

        if !is_cache {
            self.local_library
                .register_downloaded_song_with_pass(
                    song,
                    &local_path,
                    kept_heart(&options.place, song),
                    passes,
                )
                .await
                .map_err(after_download_placement)?;
            let personal = judged_by_own(&options.place) || options.place.keep_anyway;
            let pooled = match (family, &state.pool_members, pool_root) {
                (Some(family), Some(members), Some(_)) if options.replacement.is_none() => Some(
                    family
                        .placed_with_pass(
                            locks,
                            passes,
                            &local_path,
                            song,
                            external_provider,
                            external_id,
                            members,
                            personal,
                        )
                        .await
                        .map_err(after_download_placement_exit)?
                        .unwrap_or_else(|| local_path.clone()),
                ),
                _ => None,
            };
            self.record_history(
                song,
                &local_path,
                silence || state.muted,
                state.fetched_from.as_deref(),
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
                self.ask_for_review(song, &local_path, options.requested_by.as_deref());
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

            let personal_library_id = options
                .replacement
                .as_ref()
                .and_then(|replacement| replacement.personal_library_id());
            if let Some(library_id) = personal_library_id {
                if let Some(family) = self.services.family.as_ref() {
                    let family = Arc::clone(family);
                    tokio::spawn(async move {
                        family.trigger_library_scan_of(library_id).await;
                    });
                } else {
                    let library = Arc::clone(&self.local_library);
                    tokio::spawn(async move {
                        library.trigger_library_scan_of(library_id).await;
                    });
                }
            } else if pooled.is_none() {
                let library = Arc::clone(&self.local_library);
                tokio::spawn(async move {
                    library.trigger_library_scan(false).await;
                });
            }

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
                self.spawn_album_mode_walk(
                    album_external_id,
                    external_id.to_string(),
                    options.source_override,
                    options.requested_by.clone(),
                    options.place.origin,
                );
            }
        } else {
            info!("Cache mode: skipping library registration and scan");
            self.track(|t| t.complete(external_provider, external_id, None));
        }

        if let Some(record) = record.as_ref() {
            record.complete(&local_path, tokio::time::Instant::now());
        }
        info!("Download completed: {local_path}");
        Ok(LockedStep::Done(local_path))
    }

    /// Pass-gated counterpart of [`Self::ensure_on_disk`]: when `path` lies under a gated root,
    /// stats it through `passes`'s root handle so lost-disk and stale-pass errors propagate instead
    /// of turning into a missing-file error on a bare mount point.
    fn ensure_on_disk_with_pass(passes: &PassSet, path: &str) -> anyhow::Result<()> {
        if path.is_empty() {
            return Err(Self::ensure_on_disk(None).unwrap_err().into());
        }
        match passes.roots().match_path(Path::new(path)) {
            RootMatch::Under { .. } => match gated_fs::stat(passes, Path::new(path)) {
                Ok(st) if st.is_file() && !st.is_empty() => Ok(()),
                Ok(_) => Err(FileNotFoundException {
                    message: format!("The download returned {path}, but there is no audio there"),
                    path: Some(path.to_string()),
                }
                .into()),
                Err(err) if err.is_not_found() => Err(FileNotFoundException {
                    message: format!("The download returned {path}, but there is no audio there"),
                    path: Some(path.to_string()),
                }
                .into()),
                Err(err) => Err(err.into_anyhow()),
            },
            RootMatch::Outside { .. } | RootMatch::Escaped { .. } => {
                Self::ensure_on_disk(Some(path)).map_err(anyhow::Error::from)
            }
        }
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
        passes: &PassSet,
    ) -> anyhow::Result<Option<(String, Option<String>, HeardSource)>> {
        let Some(prefetched) = self.services.prefetched.as_ref() else {
            return Ok(None);
        };
        if !prefetched.has(external_provider, external_id) {
            return Ok(None);
        }
        let staging = Path::new(&self.download_path())
            .join(crate::services::soulseek::soulseek_download_service::INCOMING_FOLDER_NAME)
            .join("prefetch")
            .join(uuid::Uuid::new_v4().simple().to_string());
        if let Err(e) = gated_fs::create_dir_all(passes, &staging) {
            if e.is_stale() || e.is_needs_gate() {
                return Err(e.into());
            }
            warn!(
                "Could not make {}: {e}; downloading the song again",
                staging.display()
            );
            return Ok(None);
        }
        let name = crate::services::prefetch::file_name(external_provider, external_id, "flac");
        let Some(taken) =
            prefetched.take_with_pass(external_provider, external_id, &staging.join(name), passes)?
        else {
            let _ = gated_fs::remove_dir(passes, &staging);
            return Ok(None);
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
            let _ = gated_fs::remove_file(passes, &taken.path);
            let _ = gated_fs::remove_dir(passes, &staging);
            return Ok(None);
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
        Ok(Some((
            taken.path.to_string_lossy().into_owned(),
            taken.sidecar.fetched_from.clone(),
            identity,
        )))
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
        passes: &PassSet,
    ) -> String {
        let path = Path::new(local_path);
        if let Some(seconds) = open_tags(local_path)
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
        if let Err(e) = write_sidecar_with_pass(path, &sidecar, passes) {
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
            && self.settle_album_tags(&context, &album.title).await > 0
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

    /// Spawns an Album-mode background walk triggered by a single song heart, wiring it to the app
    /// shutdown token, `album-walks.json`, and the take-back hook.
    fn spawn_album_mode_walk(
        &self,
        album_external_id: String,
        trigger_song: String,
        source_override: Option<DownloadSource>,
        requested_by: Option<Vec<String>>,
        origin: Option<AcquisitionOrigin>,
    ) {
        let me = self.arc();
        let walk_id = self.album_walk_journal.next_walk_id();
        let person = requested_by
            .as_ref()
            .and_then(|people| people.first().cloned())
            .unwrap_or_default();
        let stop = self.gate_parts.gate.app_token().child_token();
        let hook_guard = self
            .walk_take_back
            .get()
            .map(|hook| hook.register_walk(self.provider_name(), &trigger_song, &person, stop.clone()));
        let meta = WalkJournalContext {
            walk_id,
            trigger_song: trigger_song.clone(),
            person,
            origin,
            only_tracks: None,
        };
        let _handle = self.gate_parts.spawner.spawn_top(move |mut unlocked| async move {
            let _guard = hook_guard;
            let walk = me.walk_album_with_journal(
                &mut unlocked,
                &album_external_id,
                &trigger_song,
                source_override,
                false,
                &stop,
                requested_by,
                Some(meta),
                None,
            );
            if let Err(e) = walk.await
                && !is_gate_cancelled(&e)
            {
                error!("Failed to download remaining album tracks for album {album_external_id}: {e:#}");
            }
        });
    }

    /// Resumes every unfinished Album-mode walk loaded from `album-walks.json` over only its
    /// remaining tracks.
    pub fn resume_album_walks(&self) {
        let records = self.album_walk_journal.take_loaded_for_resume();
        for rec in records {
            self.spawn_resumed_album_walk(rec);
        }
    }

    /// Resumes a single persisted [`AlbumWalkRecord`] on its own root task.
    pub fn spawn_resumed_album_walk(&self, record: AlbumWalkRecord) {
        if record.provider != self.provider_name() || record.remaining.is_empty() {
            return;
        }
        let me = self.arc();
        let stop = self.gate_parts.gate.app_token().child_token();
        let hook_guard = self.walk_take_back.get().map(|hook| {
            hook.register_walk(
                &record.provider,
                &record.trigger_song,
                &record.person,
                stop.clone(),
            )
        });
        let requested_by = (!record.person.trim().is_empty()).then(|| vec![record.person.clone()]);
        let only_tracks: HashSet<String> = record.remaining.iter().cloned().collect();
        let meta = WalkJournalContext {
            walk_id: record.id.clone(),
            trigger_song: record.trigger_song.clone(),
            person: record.person.clone(),
            origin: record.origin,
            only_tracks: Some(only_tracks),
        };
        let _handle = self.gate_parts.spawner.spawn_top(move |mut unlocked| async move {
            let _guard = hook_guard;
            let walk = me.walk_album_with_journal(
                &mut unlocked,
                &record.album_id,
                &record.trigger_song,
                record.source_override,
                false,
                &stop,
                requested_by,
                Some(meta),
                None,
            );
            if let Err(e) = walk.await
                && !is_gate_cancelled(&e)
            {
                error!(
                    "Failed to resume album walk {} for album {}: {e:#}",
                    record.id, record.album_id
                );
            }
        });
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
            self.gate_parts
                .gate
                .run_root(|mut unlocked| async move {
                    self.walk_album_with_journal(
                        &mut unlocked,
                        album_external_id,
                        exclude_track_external_id,
                        source_override,
                        suppress_summary,
                        cancellation_token,
                        requested_by,
                        None,
                        None,
                    )
                    .await
                })
                .await
        }
        .boxed()
    }

    /// One walk of an album at a time. A request that comes while one runs for the same source and
    /// the same people, and that walks every track that walk walks, answers what that walk answers,
    /// and starts no walk of its own. Any other request waits for that walk to end and then walks
    /// the album itself: its own source may find what the running one could not, its own people
    /// decide what it may upgrade, and a walk that was stopped leaves tracks out.
    #[allow(clippy::too_many_arguments)] // the walk's arguments and the lossless member
    async fn walk_album_with_journal(
        &self,
        unlocked: &mut Unlocked,
        album_external_id: &str,
        exclude_track_external_id: &str,
        source_override: Option<DownloadSource>,
        suppress_summary: bool,
        cancellation_token: &CancellationToken,
        requested_by: Option<Vec<String>>,
        journal: Option<WalkJournalContext>,
        lossless_member: Option<LosslessMember>,
    ) -> anyhow::Result<bool> {
        let app_token = self.gate_parts.gate.app_token().clone();
        let person_owned = PERSON_OWNED.try_with(Arc::clone).ok();
        let answer = loop {
            if app_token.is_cancelled() || cancellation_token.is_cancelled() {
                return Ok(false);
            }
            let running = {
                let mut walks = self.album_walks.lock();
                match walks.get(album_external_id) {
                    Some(running) => Err((
                        running.source == source_override
                            && running.member == lossless_member
                            && running.requested_by == requested_by
                            && running.person_owned == person_owned
                            && (running.exclude.is_empty() || running.exclude == exclude_track_external_id),
                        running.stop.clone(),
                        running.answer.clone(),
                    )),
                    None => {
                        let (answer, running) = root_channel(None);
                        walks.insert(
                            album_external_id.to_string(),
                            RunningWalk {
                                source: source_override,
                                requested_by: requested_by.clone(),
                                person_owned: person_owned.clone(),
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
            let ended = match walk_ended(unlocked, &mut running, cancellation_token, &app_token).await {
                Ok(ended) => ended,
                Err(_) => return Ok(false),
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
                unlocked,
                album_external_id,
                exclude_track_external_id,
                source_override,
                suppress_summary,
                cancellation_token,
                requested_by,
                journal,
                lossless_member,
            )
            .await;
        answer.send(Some(walked.as_ref().is_ok_and(|all| *all)));
        walked
    }

    #[allow(clippy::too_many_arguments)] // the walk's arguments and the lossless member
    async fn walk_album_once(
        &self,
        unlocked: &mut Unlocked,
        album_external_id: &str,
        exclude_track_external_id: &str,
        source_override: Option<DownloadSource>,
        suppress_summary: bool,
        cancellation_token: &CancellationToken,
        requested_by: Option<Vec<String>>,
        journal: Option<WalkJournalContext>,
        lossless_member: Option<LosslessMember>,
    ) -> anyhow::Result<bool> {
        if !until_saves(&self.settings, cancellation_token, None).await {
            return Ok(false);
        }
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
            if let Some(meta) = &journal {
                self.album_walk_journal.remove(&meta.walk_id);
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

        if let Some(only) = journal.as_ref().and_then(|m| m.only_tracks.as_ref()) {
            tracks_to_download.retain(|s| only.contains(external_id_of(s)));
        }

        // Tracks a hearted album already holds wait where they are: no walk fetches them again.
        let askers = requested_by.clone().unwrap_or_default();
        if let Some(gates) = &self.services.album_gates {
            tracks_to_download
                .retain(|track| !gates.settled(&provider, album_external_id, &askers, external_id_of(track)));
        }

        // Persist the Album-mode walk record before the first track begins (unless resuming an
        // already-loaded record, or empty).
        if let Some(meta) = &journal {
            if tracks_to_download.is_empty() {
                self.album_walk_journal.remove(&meta.walk_id);
            } else if meta.only_tracks.is_none() {
                let remaining: Vec<String> = tracks_to_download
                    .iter()
                    .map(|s| external_id_of(s).to_string())
                    .collect();
                self.album_walk_journal.upsert(AlbumWalkRecord {
                    id: meta.walk_id.clone(),
                    provider: provider.clone(),
                    album_id: album_external_id.to_string(),
                    trigger_song: meta.trigger_song.clone(),
                    person: meta.person.clone(),
                    origin: meta.origin,
                    source_override,
                    started_utc: Utc::now(),
                    remaining,
                });
            }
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
        let counters = Arc::new(WalkCounters::default());
        let (mut kept, mut upgrading) = (0, 0);

        // Songs already in the library stay as they are, and a lossy one is queued for a higher
        // quality copy instead of downloaded again. Only what is missing is looked for, by
        // folder or song by song.
        // With the person's own songs set (`PERSON_OWNED`), their view stands in for this one.
        if self.settings.current().subsonic.skip_owned_songs
            && PERSON_OWNED.try_with(|_| ()).is_err()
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
        // The songs the person's own sign-in found: their rows close on the person's copy and
        // nothing is fetched for them.
        if let Ok(theirs) = PERSON_OWNED.try_with(Arc::clone) {
            let before = tracks_to_download.len();
            tracks_to_download.retain(|track| {
                let Some(library_id) = theirs.get(external_id_of(track)) else {
                    return true;
                };
                self.track(|t| t.complete_in(&provider, external_id_of(track), library_id));
                kept += 1;
                false
            });
            info!(
                "Album '{}': {} songs already in the person's own library, {} to download",
                album.title,
                before - tracks_to_download.len(),
                tracks_to_download.len()
            );
        }

        // Every track of the walk is filed at its place on this album and shares the release the
        // first one settled on, and the walk measures each track so the album gain can be
        // written once it ends.
        let album_context = Arc::new(
            AlbumTagContext::<Loudness>::new(Some(album_external_id), &album.title, Some(&album.artist))
                .with_listing(&album),
        );
        let walk_id = journal.as_ref().map(|m| m.walk_id.as_str());
        let skip_scan_ownership = PERSON_OWNED.try_with(|_| ()).is_ok();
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
            walk_id,
            skip_scan_ownership,
        };

        // Ensure the local library mappings are loaded before any track checks ownership or starts.
        let _ = self.local_library.await_loaded(unlocked).await;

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
        let width = self.concurrency().map_or(1, |c| c.current()).max(1) as usize;
        if width <= 1 && from_folder.is_empty() {
            for track in &by_search {
                self.walk_track(unlocked, track, &walk).await;
            }
        } else {
            // Parallel walk lanes spawn independent root tasks so each track holds its own
            // `Unlocked` capability while awaiting the gate or download lock.
            let (_u, beside) = unlocked.beside();
            let beside_ref = &beside;
            let folder_lane = async {
                for track in &from_folder {
                    let me = self.arc();
                    let track = (*track).clone();
                    let album_title = album.title.clone();
                    let context = Arc::clone(&album_context);
                    let counters = Arc::clone(&counters);
                    let requested = requested_by.clone();
                    let cancel = cancellation_token.clone();
                    let album_id = album_external_id.to_string();
                    let jid = walk_id.map(str::to_string);
                    let handle = self.gate_parts.spawner.spawn_top(move |mut u| async move {
                        let w = Walk {
                            album_title: &album_title,
                            context: &context,
                            counters: &counters,
                            source_override,
                            lossless_member,
                            suppress_summary,
                            requested_by: &requested,
                            cancellation_token: &cancel,
                            album_external_id: &album_id,
                            walk_id: jid.as_deref(),
                            skip_scan_ownership,
                        };
                        me.walk_track(&mut u, &track, &w).await;
                    });
                    let _ = handle.wait_beside(beside_ref).await;
                }
            };
            let searches: Vec<_> = by_search
                .iter()
                .map(|track| {
                    let me = self.arc();
                    let track = (*track).clone();
                    let album_title = album.title.clone();
                    let context = Arc::clone(&album_context);
                    let counters = Arc::clone(&counters);
                    let requested = requested_by.clone();
                    let cancel = cancellation_token.clone();
                    let album_id = album_external_id.to_string();
                    let jid = walk_id.map(str::to_string);
                    async move {
                        let handle = me.gate_parts.spawner.spawn_top({
                            let me = Arc::clone(&me);
                            move |mut u| async move {
                                let w = Walk {
                                    album_title: &album_title,
                                    context: &context,
                                    counters: &counters,
                                    source_override,
                                    lossless_member,
                                    suppress_summary,
                                    requested_by: &requested,
                                    cancellation_token: &cancel,
                                    album_external_id: &album_id,
                                    walk_id: jid.as_deref(),
                                    skip_scan_ownership,
                                };
                                me.walk_track(&mut u, &track, &w).await;
                            }
                        });
                        let _ = handle.wait_beside(beside_ref).await;
                    }
                })
                .collect();
            let search_lane = futures::stream::iter(searches)
                .buffer_unordered(width)
                .collect::<Vec<()>>();
            futures::join!(folder_lane, search_lane);
        }
        self.backend.finish_album(self, &prepared).await;

        let shutting_down = self.gate_parts.gate.app_token().is_cancelled();
        if let Some(meta) = &journal
            && !shutting_down
        {
            // On normal completion or take-back cancellation, remove the journal entry. On
            // process shutdown, preserve whatever tracks remain for the next startup.
            self.album_walk_journal.remove(&meta.walk_id);
        }

        if shutting_down {
            return Ok(false);
        }

        info!("Completed background download for album '{}'", album.title);

        if self.settle_album_tags(&album_context, &album.title).await > 0 {
            self.local_library.trigger_library_scan(true).await;
        }
        if self.settings.current().metadata.replay_gain {
            self.write_album_gain(&album_context, &album.title).await;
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

    /// One track of the walk; nothing once the walk or host is stopped. Runs point 1 before each
    /// attempt and awaits the gate holding nothing when a root is closed.
    async fn walk_track(&self, unlocked: &mut Unlocked, track: &Song, walk: &Walk<'_>) {
        let app_token = self.gate_parts.gate.app_token();
        if walk.cancellation_token.is_cancelled() || app_token.is_cancelled() {
            return;
        }
        let provider = self.provider_name();
        let track_id = external_id_of(track);
        let song_id = format!("ext-{provider}-{track_id}");
        let owner = self.next_outside_owner();
        let walk_cancel = GateCancel::none().with_walk_stop(walk.cancellation_token.clone());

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

            let _ = self.local_library.await_loaded(unlocked).await;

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
            let options = DownloadOptions {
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
                owner: Some(owner),
                skip_scan_ownership: walk.skip_scan_ownership,
                ..Default::default()
            };
            let targets = self.targets_for(&options);

            let path = loop {
                if walk.cancellation_token.is_cancelled() || app_token.is_cancelled() {
                    self.end_parked_record(&song_id, owner);
                    return Err(GateCancelled::new().into());
                }
                self.release_owner_followers(&song_id, owner);
                let point_one = match self
                    .gate_parts
                    .gate
                    .point_one(unlocked, targets, &walk_cancel)
                    .await
                {
                    PointOneOutcome::Pass(pass) => pass,
                    PointOneOutcome::Closed(wait) => {
                        let wait_targets = TargetSet::single(wait.target);
                        drop(wait);
                        match self
                            .gate_parts
                            .gate
                            .await_free(unlocked, wait_targets, &walk_cancel)
                            .await
                        {
                            Ok(_) => continue,
                            Err(CheckAbort::Cancelled | CheckAbort::TakenBack) => {
                                self.end_parked_record(&song_id, owner);
                                return Err(GateCancelled::new().into());
                            }
                        }
                    }
                    PointOneOutcome::Cancelled | PointOneOutcome::TakenBack => {
                        self.end_parked_record(&song_id, owner);
                        return Err(GateCancelled::new().into());
                    }
                };

                match self
                    .download_song_internal(
                        unlocked,
                        point_one,
                        provider,
                        track_id,
                        options.clone(),
                        // A walk that stops starts no other track; this one goes on to its end once
                        // its transfer runs, since someone else may be waiting for the same download.
                        &CancellationToken::new(),
                    )
                    .await
                {
                    Ok(path) => break path,
                    Err(err) => {
                        if let Some(closed) = err.downcast_ref::<DownloadGateClosed>() {
                            if closed.is_follower
                                && let Some(ticket) = closed.take_ticket()
                            {
                                let park = octo_gate_ticket::Park::new((), ticket);
                                tokio::select! {
                                    biased;
                                    () = app_token.cancelled() => {
                                        self.end_parked_record(&song_id, owner);
                                        return Err(GateCancelled::new().into());
                                    }
                                    () = walk.cancellation_token.cancelled() => {
                                        self.end_parked_record(&song_id, owner);
                                        return Err(GateCancelled::new().into());
                                    }
                                    () = park.wait() => continue,
                                }
                            }
                            let wait_targets = TargetSet::single(closed.target);
                            let _ = closed.take_ticket();
                            match self
                                .gate_parts
                                .gate
                                .await_free(unlocked, wait_targets, &walk_cancel)
                                .await
                            {
                                Ok(_) => continue,
                                Err(CheckAbort::Cancelled | CheckAbort::TakenBack) => {
                                    self.end_parked_record(&song_id, owner);
                                    return Err(GateCancelled::new().into());
                                }
                            }
                        }
                        return Err(err);
                    }
                }
            };

            walk.counters.succeeded.fetch_add(1, Ordering::SeqCst);
            if dotnet::to_lower_invariant(&path).ends_with(".flac") {
                walk.counters.lossless.fetch_add(1, Ordering::SeqCst);
            }

            // Force a rescan per track so the album fills in progressively in the client instead
            // of appearing all at once at the end.
            self.local_library.trigger_library_scan(true).await;
            Ok(())
        }
        .await;

        let shutting_down = app_token.is_cancelled();
        match attempt {
            Ok(()) => {
                if let Some(walk_id) = walk.walk_id
                    && !shutting_down
                {
                    self.album_walk_journal.track_ended(walk_id, track_id);
                }
            }
            Err(e) => {
                if shutting_down || is_gate_cancelled(&e) {
                    return;
                }
                if walk.cancellation_token.is_cancelled() && e.downcast_ref::<OperationCanceled>().is_some() {
                    return;
                }
                if let Some(held) = e.downcast_ref::<AcquisitionHeld>()
                    && let Some(album_gates) = &self.services.album_gates
                {
                    info!(
                        "Track {track_id} '{}' waits in the hold path: {}",
                        track.title, held.line
                    );
                    album_gates.held_and_filed(
                        provider,
                        walk.album_external_id,
                        &askers,
                        track_id,
                        held.clone(),
                    );
                    if let Some(walk_id) = walk.walk_id {
                        self.album_walk_journal.track_ended(walk_id, track_id);
                    }
                    return;
                }
                warn!("Failed to download track {track_id} '{}': {e:#}", track.title);
                walk.counters.failed.fetch_add(1, Ordering::SeqCst);
                if let Some(walk_id) = walk.walk_id {
                    self.album_walk_journal.track_ended(walk_id, track_id);
                }
                if !walk.suppress_summary {
                    let message = e.to_string();
                    self.track(|t| t.fail_wants(provider, track_id, &askers, Some(&message)));
                }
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
                    Arc::new(LockedFacts),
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
    /// Journal id in `album-walks.json` when this walk is a persisted Album-mode walk.
    walk_id: Option<&'a str>,
    /// [`PERSON_OWNED`] was set as the walk started; read on the walk's own task, since the
    /// tracks of a wider walk run on tasks of their own.
    skip_scan_ownership: bool,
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

/// Sets the file's last access time to now, best-effort, strictly outside gated roots.
fn touch_access_time(path: &str) {
    let target = Path::new(path);
    let _allow = crate::services::gate::UNROOTED.allow(target);
    let _ = gated_fs::unrooted_sync(target, |p| {
        let file = std::fs::File::options().write(true).open(p)?;
        let times = std::fs::FileTimes::new().set_accessed(std::time::SystemTime::now());
        file.set_times(times)
    });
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

/// Outcome of one locked turn inside [`BaseDownloadService::download_song_internal`].
enum LockedStep {
    Done(String),
    Retry(Exit),
    CandidateJudge(anyhow::Error),
    WaitRecord { pool_members: Option<Vec<String>> },
    MeetParked,
    Error(anyhow::Error),
}

/// Which step of `download_locked` the next turn of `download_song_internal` enters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DownloadStep {
    Prepare,
    Transfer,
    Finish,
}

/// Per-run state owned by `download_song_internal`'s outer loop across retries, candidate exits,
/// and post-transfer stale-pass re-entries.
pub(crate) struct DownloadState {
    pub(crate) resume: DownloadStep,
    pub(crate) expected: ExpectedSeconds,
    pub(crate) lengths: Option<Arc<dyn LengthCatalog>>,
    pub(crate) is_cache: bool,
    pub(crate) silence: bool,
    pub(crate) flac_only: bool,
    pub(crate) landed_first: bool,
    pub(crate) pool_members: Option<Vec<String>>,
    pub(crate) pool_root: Option<String>,
    pub(crate) ahead_folder: Option<PathBuf>,
    pub(crate) waiting_for_it: Vec<String>,
    pub(crate) keep_for: Duration,
    pub(crate) warmed_library: bool,
    pub(crate) stage_searching_sent: bool,
    pub(crate) stage_importing_sent: bool,
    pub(crate) song: Option<Song>,
    pub(crate) listed: Option<Album>,
    pub(crate) passed_over: Vec<String>,
    pub(crate) judged_landed_paths: HashSet<String>,
    pub(crate) for_owner_failed: HashSet<String>,
    pub(crate) requested: Option<RequestedIdentity>,
    pub(crate) promoted: Option<(String, Option<String>)>,
    pub(crate) download: Option<TrackDownload>,
    pub(crate) transfer_slot: Option<TransferSlot>,
    pub(crate) landed_path: Option<String>,
    pub(crate) landed_music_root: Option<PathBuf>,
    pub(crate) fetched_from: Option<String>,
    pub(crate) fetched_video: Option<String>,
    pub(crate) muted: bool,
    pub(crate) extension_fix: Option<octo_media::tags::audio_container::ExtensionFix>,
    pub(crate) extension_checked: bool,
}

impl DownloadState {
    fn new(
        base: &BaseDownloadService,
        options: &DownloadOptions,
        is_cache: bool,
        silence: bool,
        expected: ExpectedSeconds,
    ) -> Self {
        let family = base.services.family.as_ref().filter(|f| f.pool_root().is_some());
        let pool_members = options.place.pool_members.clone().filter(|_| family.is_some());
        let pool_root = pool_members.as_ref().and(family).and_then(|f| f.pool_root());
        let ahead_folder = options.ahead_folder.clone().filter(|_| options.prefetch);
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
        Self {
            resume: DownloadStep::Prepare,
            expected,
            lengths: base.length_catalog(),
            is_cache,
            silence,
            flac_only: options.place.flac_only,
            landed_first: judged_by_own(&options.place),
            pool_members,
            pool_root,
            ahead_folder,
            waiting_for_it,
            keep_for: *base.finished_for.lock(),
            warmed_library: false,
            stage_searching_sent: false,
            stage_importing_sent: false,
            song: None,
            listed: None,
            passed_over: Vec::new(),
            judged_landed_paths: HashSet::new(),
            for_owner_failed: HashSet::new(),
            requested: None,
            promoted: None,
            download: None,
            transfer_slot: None,
            landed_path: None,
            landed_music_root: None,
            fetched_from: None,
            fetched_video: None,
            muted: false,
            extension_fix: None,
            extension_checked: false,
        }
    }

    fn make_track_download(
        &self,
        external_provider: &str,
        external_id: &str,
        options: &DownloadOptions,
        song: Song,
        passes: Option<PassSet>,
    ) -> TrackDownload {
        TrackDownload {
            expected_seconds: self.expected,
            lengths: self.lengths.clone(),
            track_id: external_id.to_string(),
            song,
            suppress_notify: self.silence,
            source_override: options.source_override,
            upgrade_search: options.upgrade_search,
            replacing_path: options.replacement.as_ref().map(|r| r.original_path.clone()),
            fetched_from: None,
            fetched_video: None,
            muted: false,
            flac_only: self.flac_only,
            ahead: options.prefetch,
            held_files: options.place.held_files.clone(),
            held_lidarr: options.place.held_lidarr.clone(),
            held_origins: options.place.held_origins.clone(),
            hold_refusals: options
                .place
                .hold_refusals
                .max(options.place.held_progress.hold_refusals()),
            mornye_refused: options.place.mornye_refused || options.place.held_progress.mornye_refused(),
            held_progress: options.place.held_progress.clone(),
            origin: options.place.origin,
            gates: options.place.gates.clone(),
            live_gates: options.place.live_gates.clone(),
            acquisition_key: acquisition_key(external_provider, external_id, self.flac_only),
            ledger: options.place.ledger.clone(),
            requested_by: options.requested_by.clone().unwrap_or_default(),
            deny: options.place.deny.clone(),
            keep_anyway: options.place.keep_anyway,
            keep_for: options.place.keep_for.clone(),
            held_for_others: options.place.held_for_others,
            artist_free: false,
            import_rule: options.place.import_rule,
            names_rerun: false,
            judged: None,
            passes,
            source_state: None,
            pending_candidate: false,
            lossless_member: options.place.lossless_member,
        }
    }
}

/// Metadata linking an Album-mode walk to its `album-walks.json` entry.
struct WalkJournalContext {
    walk_id: String,
    trigger_song: String,
    person: String,
    origin: Option<AcquisitionOrigin>,
    only_tracks: Option<HashSet<String>>,
}

/// Checks atomically whether any target's pass in `passes` has become stale since point 1.
fn first_stale_target(passes: &PassSet, targets: TargetSet) -> Option<Target> {
    targets
        .iter()
        .find(|&target| passes.get(target).is_some_and(GatePass::is_stale))
}

impl BaseDownloadService {
    /// Direct-caller entry (`download_song` and `download_and_stream`): awaits library load, runs
    /// point 1, and retries via `await_free` holding nothing when a required root is closed.
    async fn download_direct_with_retry(
        &self,
        external_provider: &str,
        external_id: &str,
        mut options: DownloadOptions,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<String> {
        struct EndParkedOnDrop<'a> {
            service: &'a BaseDownloadService,
            song_id: &'a str,
            owner: RunOwner,
            armed: bool,
        }

        impl Drop for EndParkedOnDrop<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.service.end_parked_record(self.song_id, self.owner);
                }
            }
        }

        let owner = options.owner.unwrap_or_else(|| self.next_outside_owner());
        options.owner = Some(owner);
        let song_id = format!("ext-{external_provider}-{external_id}");
        let targets = self.targets_for(&options);
        let cancel = GateCancel::none().with_run(cancellation_token.clone());
        let app_token = self.gate_parts.gate.app_token().clone();

        self.gate_parts
            .gate
            .run_root(|mut unlocked| async move {
                let mut parked_guard = EndParkedOnDrop {
                    service: self,
                    song_id: &song_id,
                    owner,
                    armed: false,
                };
                let _ = self.local_library.await_loaded(&mut unlocked).await;
                loop {
                    if app_token.is_cancelled() || cancellation_token.is_cancelled() {
                        self.end_parked_record(&song_id, owner);
                        parked_guard.armed = false;
                        return Err(GateCancelled::new().into());
                    }
                    self.release_owner_followers(&song_id, owner);
                    let point_one = match self
                        .gate_parts
                        .gate
                        .point_one(&mut unlocked, targets, &cancel)
                        .await
                    {
                        PointOneOutcome::Pass(pass) => pass,
                        PointOneOutcome::Closed(wait) => {
                            let wait_targets = TargetSet::single(wait.target);
                            drop(wait);
                            match self
                                .gate_parts
                                .gate
                                .await_free(&mut unlocked, wait_targets, &cancel)
                                .await
                            {
                                Ok(_) => continue,
                                Err(_) => {
                                    self.end_parked_record(&song_id, owner);
                                    parked_guard.armed = false;
                                    return Err(GateCancelled::new().into());
                                }
                            }
                        }
                        PointOneOutcome::Cancelled | PointOneOutcome::TakenBack => {
                            self.end_parked_record(&song_id, owner);
                            parked_guard.armed = false;
                            return Err(GateCancelled::new().into());
                        }
                    };

                    match self
                        .download_song_internal(
                            &mut unlocked,
                            point_one,
                            external_provider,
                            external_id,
                            options.clone(),
                            cancellation_token,
                        )
                        .await
                    {
                        Ok(path) => {
                            parked_guard.armed = false;
                            return Ok(path);
                        }
                        Err(err) => {
                            if let Some(closed) = err.downcast_ref::<DownloadGateClosed>() {
                                if closed.owns_parked_record {
                                    parked_guard.armed = true;
                                }
                                if closed.is_follower
                                    && let Some(ticket) = closed.take_ticket()
                                {
                                    let park = octo_gate_ticket::Park::new((), ticket);
                                    tokio::select! {
                                        biased;
                                        () = app_token.cancelled() => {
                                            self.end_parked_record(&song_id, owner);
                                            parked_guard.armed = false;
                                            return Err(GateCancelled::new().into());
                                        }
                                        () = cancellation_token.cancelled() => {
                                            self.end_parked_record(&song_id, owner);
                                            parked_guard.armed = false;
                                            return Err(GateCancelled::new().into());
                                        }
                                        () = park.wait() => continue,
                                    }
                                }
                                let wait_targets = TargetSet::single(closed.target);
                                let _ = closed.take_ticket();
                                match self
                                    .gate_parts
                                    .gate
                                    .await_free(&mut unlocked, wait_targets, &cancel)
                                    .await
                                {
                                    Ok(_) => continue,
                                    Err(_) => {
                                        self.end_parked_record(&song_id, owner);
                                        parked_guard.armed = false;
                                        return Err(GateCancelled::new().into());
                                    }
                                }
                            }
                            return Err(err);
                        }
                    }
                }
            })
            .await
    }

    /// Single-attempt entry (`execute_acquisition`, `execute_acquisition_to`, `download_ahead`):
    /// awaits library load, runs point 1, and returns [`DownloadGateClosed`] directly on a closed
    /// gate without awaiting recovery.
    async fn download_single_attempt(
        &self,
        external_provider: &str,
        external_id: &str,
        mut options: DownloadOptions,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<String> {
        let owner = options.owner.unwrap_or_else(|| self.next_outside_owner());
        options.owner = Some(owner);
        let song_id = format!("ext-{external_provider}-{external_id}");
        let targets = self.targets_for(&options);
        let cancel = GateCancel::none().with_run(cancellation_token.clone());

        self.gate_parts
            .gate
            .run_root(|mut unlocked| async move {
                let _ = self.local_library.await_loaded(&mut unlocked).await;
                let point_one = match self
                    .gate_parts
                    .gate
                    .point_one(&mut unlocked, targets, &cancel)
                    .await
                {
                    PointOneOutcome::Pass(pass) => pass,
                    PointOneOutcome::Closed(wait) => {
                        return Err(DownloadGateClosed::from_wait(wait, song_id, owner, false, None).into());
                    }
                    PointOneOutcome::Cancelled => return Err(GateCancelled::new().into()),
                    PointOneOutcome::TakenBack => return Err(QueueTakenBack.into()),
                };
                self.download_song_internal(
                    &mut unlocked,
                    point_one,
                    external_provider,
                    external_id,
                    options,
                    cancellation_token,
                )
                .await
            })
            .await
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
        self.download_direct_with_retry(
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
            .download_direct_with_retry(
                external_provider,
                external_id,
                DownloadOptions {
                    trigger_album_download: true,
                    ..Default::default()
                },
                cancellation_token,
            )
            .await?;
        // The landed file is a library file: counted as a stream, its tag bytes read under its lock.
        let (stream, _length) =
            crate::services::library_server::media::open_guarded_stream(Path::new(&local_path)).await?;
        Ok(stream)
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
        let token = self.gate_parts.gate.app_token().child_token();
        let _handle = self.gate_parts.spawner.spawn_top(move |mut unlocked| async move {
            let walk = me.walk_album_with_journal(
                &mut unlocked,
                &album,
                &exclude,
                None,
                false,
                &token,
                None,
                None,
                None,
            );
            if let Err(e) = walk.await
                && !is_gate_cancelled(&e)
            {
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
        self.download_single_attempt(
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
        self.download_single_attempt(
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
        self.gate_parts
            .gate
            .run_root(|mut unlocked| async move {
                self.walk_album_with_journal(
                    &mut unlocked,
                    album_external_id,
                    "",
                    Some(source),
                    suppress_summary,
                    cancellation_token,
                    requested_by,
                    None,
                    lossless_member,
                )
                .await
            })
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
            .download_single_attempt(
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
        Ok(self
            .open_direct_stream(
                external_provider,
                external_id,
                range_header,
                play,
                cancellation_token,
            )
            .await?
            .opened())
    }

    async fn open_direct_stream(
        &self,
        external_provider: &str,
        external_id: &str,
        range_header: Option<&str>,
        play: Option<&StreamPlay>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<DirectStream> {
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
