//! The Soulseek download service. The candidate matching (the searches to run, the filename,
//! length and version checks, the quality ranking) is pure and lives in
//! `octo_core::soulseek::soulseek_download_service`.
//!
//! [`SoulseekDownloadService`] is the [`DownloadBackend`] of a [`BaseDownloadService`]: the
//! Soulseek-specific members, called back by the base with itself.
//! [`SoulseekDownloadService::build`] puts the two together, and the base is what the app holds
//! as its `IDownloadService`.
//!
//! The optional services the base does not carry (the Soulseek link, Lidarr's import hand-off and
//! track fetcher) are the `Option` fields of [`SoulseekDownloadParts`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use futures::TryStreamExt;
use octo_core::common::version_gap::{self, Against};
use octo_core::common::{SongIdentity, dotnet};
use octo_core::fingerprint::heart_gate::{AcquisitionOrigin, HeardRecording, HeardSource};
use octo_core::fingerprint::name_check::{self, ArtistTest, AskedIdentity, NameDecision};
use octo_core::fingerprint::recording_identity::{RecordingKind, Takes};
use octo_core::fingerprint::{InconclusiveReason, VerificationResult, VerificationVerdict};
use octo_core::models::domain::{Album, Song};
use octo_core::notifications::{NotificationEvent, NotificationEventType};
use octo_core::settings::{DownloadSource, SoulseekSettings};
use octo_core::soulseek::catalog_length::CatalogSource;
use octo_core::soulseek::soulseek_client::{
    FIRST_BYTE_WAIT, WAITING_NOTE_AFTER, contains_ignore_case, normalize_extension,
};
use octo_core::soulseek::soulseek_download_service::{
    BROWSE_TIMEOUT, CandidateWant, PEER_FOLDERS_TO_BROWSE, adds_version, album_search_text,
    duration_plausible, filename_plausibly_matches_title, folder_of_file, from_version_folder,
    planned_queries, rank,
};
use octo_core::soulseek::stream_facts::SecondsFrom;
use octo_core::soulseek::{
    AlbumFolderPicker, AlbumTrack, RoutingKind, SearchProfile, SoulseekFileHit, SoulseekLinkState,
    SoulseekRouting, SoulseekTransferProgress, SoulseekTransferState, StreamFacts,
};
use octo_media::audio::{IntegrityVerdict, SpectrumReport};
#[cfg(test)]
use octo_media::tags::TagFile;
use parking_lot::Mutex;
use regex::Regex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::external_id_registry::{ExternalIdRegistry, LiveGuard, PickState, SharedRouting};
use super::other_takes::Takes as TakeMarks;
use super::rejected_peer_registry::{RejectedPeerRegistry, SongScope};
use super::song_video_pick::{Lane, Pin, VideoPick, VideoPicker};
use super::soulseek_candidates::{self, Judged};
use super::soulseek_client::{SoulseekClient, SoulseekClientError};
use super::soulseek_link::ISoulseekLink;
use super::soulseek_metadata_service::SoulseekMetadataService;
use crate::services::common::acquisition_tracker::acquisition_event_kinds;
use crate::services::common::base_download_service::{AheadBusy, Judged as CandidateJudged};
use crate::services::common::download_picks::{LIDARR_SOURCE, SOULSEEK_SOURCE};
use crate::services::common::soulseek_hold_store::{HeldFileOrigin, HeldLidarrFile};
use crate::services::common::{
    AcquisitionHeld, AcquisitionState, BaseDownloadService, DownloadBackend, DownloadCore, DownloadServices,
    HoldRefusalLimit, OperationCanceled, TrackDownload,
};
use crate::services::fingerprint::DownloadVerificationService;
use crate::services::fingerprint::acoust_id_rate_limiter::{AcoustIdRateLimiter, LookupClass};
use crate::services::fingerprint::download_verification_service::YOUTUBE_PEER;
use crate::services::fingerprint::download_verification_service::{
    KeylessAsk, KeylessRead, LabelSource, trustworthy,
};
use crate::services::fingerprint::preview_check::{
    self, Heard, PreviewFacts, PreviewOutcome, PreviewRequest,
};
use crate::services::gate::library_read::open_tags;
use crate::services::gate::{
    Exit, GateCancel, GatedFsError, LoopOutcome, PassSet, RootFileError, RootMatch, TargetSet, UNROOTED,
    gated_fs,
};
use crate::services::i_download_service::{AudioStream, DirectStream, DirectStreamInfo, StreamPlay};
use crate::services::library::bad_copy_registry::{
    BadCopyEntry, BadCopyRegistry, BadCopyRole, BadCopyScope, FingerprintRule,
};
use crate::services::library::library_review_sweep_worker::LibraryReviewSweepWorker;
use crate::services::library::navidrome_song_path_resolver::get_full_path;
use crate::services::library::replacement_handoff::{
    ActiveCandidateContext, CandidateCheckDeps, CandidateCheckOutcome, CandidateRejection, FixIssue,
    FixSpecStore, active_fix_specs, evaluate_better_quality_vocal_guard, evaluate_fix_candidate, sha256_file,
};
use crate::services::library::upgrade_queue::AudioSummary;
use crate::services::lidarr::{ILidarrTrackFetcher, LidarrImport, LidarrImportHandoff, LidarrTrackRequest};
use crate::services::prefetch::PreviewCopies;
use crate::services::prefetch::preview_copies::copy_after;
use crate::services::spotiflac::SpotiflacClient;
use crate::services::you_tube::ShimStream;
use crate::services::you_tube::YouTubeResolver;
use crate::services::you_tube::pin_recheck::{PlayStart, play_start, starts_at_first_byte};
use octo_core::common::acquisition_tracker::user_safe;
use octo_core::lidarr::lidarr_track_fetcher::LidarrStep;

/// Where the shim writes a download before Octo has decided its name. A dot folder, which
/// Navidrome's scanner skips (Scanner.IgnoreDotFolders, on by default), the same way it skips the
/// library-action quarantine.
pub const INCOMING_FOLDER_NAME: &str = ".octo-incoming";

/// The folders inside the incoming folder that every download of a kind shares.
const SHARED_INCOMING_FOLDERS: [&str; 7] = [
    "held",
    "lidarr",
    "lidarr-held",
    "prefetch",
    "replacing",
    "slskd",
    "spotiflac",
];

/// Whether `path` is the incoming folder or one of the folders inside it that downloads share.
/// They stay while empty: a download running beside the one that just finished has made sure of
/// them and is about to write there. The folders of one download inside them go as usual.
pub(crate) fn is_shared_incoming_folder(path: &Path) -> bool {
    let is_incoming = |folder: &Path| {
        folder
            .file_name()
            .is_some_and(|name| name == INCOMING_FOLDER_NAME)
    };
    is_incoming(path)
        || (path.parent().is_some_and(is_incoming)
            && path
                .file_name()
                .is_some_and(|name| SHARED_INCOMING_FOLDERS.iter().any(|shared| name == *shared)))
}

/// slskd's default name for the folder a transfer is written into before it is moved.
pub const DEFAULT_INCOMPLETE_FOLDER_NAME: &str = "incomplete";

/// Search Soulseek, walk the top-N peers in quality order, first successful transfer wins.
/// ~30-50% of Soulseek peer requests are rejected (queue full / overwhelmed / banned), so trying
/// just the top hit fails too often.
///
/// Each attempt is bounded by Soulseek:DownloadTimeoutSeconds, so that setting is per peer and a
/// full walk can spend it `MAX_PEER_ATTEMPTS` times over. (The ranking lives in octo-core with
/// the rest of the matching.)
pub use octo_core::soulseek::soulseek_download_service::MAX_PEER_ATTEMPTS;

/// A download that cannot be made as asked (no artist or title, no download path, no Lidarr,
/// audio YouTube could not decode). The library-action executor tries the next source on it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidOperationException(pub String);

/// No copy found, or the copy found is gone. Reported as an `io::Error` of kind `NotFound`, which
/// is how the library-action executor recognizes "no copy here".
fn file_not_found(message: String) -> anyhow::Error {
    std::io::Error::new(std::io::ErrorKind::NotFound, message).into()
}

/// The whole stream's size as a shim answer shows it: the body of a 200, or the total after the
/// slash of a partial answer's Content-Range (`bytes 0-1/12345`, or `bytes */12345` on a 416).
pub(crate) fn played_size(
    status: u16,
    content_length: Option<u64>,
    content_range: Option<&str>,
) -> Option<u64> {
    let total = content_range
        .and_then(|range| range.rsplit_once('/'))
        .and_then(|(_, total)| total.trim().parse::<u64>().ok());
    match status {
        200 => content_length.or(total),
        206 | 416 => total,
        _ => None,
    }
    .filter(|size| *size > 0)
}

/// A Soulseek call's failure, with a caller who gave up told apart as the base's
/// [`OperationCanceled`].
fn client_error(error: SoulseekClientError) -> anyhow::Error {
    match error {
        SoulseekClientError::Cancelled => OperationCanceled.into(),
        other => anyhow::anyhow!("{other}"),
    }
}

/// The future, unless the caller gives up first, which is [`OperationCanceled`].
async fn or_canceled<T>(
    ct: &CancellationToken,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::select! {
        biased;
        _ = ct.cancelled() => Err(OperationCanceled.into()),
        result = work => result,
    }
}

/// A song's file an album walk has queued already: the hit, the walk's job folder, the transfer
/// slskd gave it, and when it was queued, which says whether a rejected file is ours.
#[derive(Debug, Clone)]
pub struct PreparedTransfer {
    pub hit: SoulseekFileHit,
    pub job_dir: String,
    pub transfer_id: Option<String>,
    pub queued_utc: DateTime<Utc>,
}

/// A likely transcode held back while other peers are tried, and what it took to get it.
struct TranscodedReserve {
    path: String,
    hit: SoulseekFileHit,
    attempt: usize,
    verdict: VerificationResult,
    spectrum: SpectrumReport,
    started_utc: DateTime<Utc>,
}

/// Candidate-loop error saved when a Soulseek attempt hit a file error under a gated root and
/// exited for outer-loop judgment.
struct PendingSoulseekCandidate {
    index: usize,
    error_text: String,
}

/// Preserved Soulseek candidate walk across outer-loop `Judge`, `Stale`, and `NeedsGate` exits.
struct SoulseekResume {
    picked: Option<SoulseekFileHit>,
    picked_unmatched: bool,
    prepared: Option<PreparedTransfer>,
    searched: bool,
    prepared_arrived: bool,
    title_only: HashSet<(String, String)>,
    ranked: Vec<SoulseekFileHit>,
    ranked_is_prepared: bool,
    excluded: Vec<String>,
    last_error: Option<String>,
    last_refusal: Option<(String, String)>,
    start_announced: bool,
    reserve: Option<TranscodedReserve>,
    tried: usize,
    next_index: usize,
    pending: Option<PendingSoulseekCandidate>,
}

/// Preserved Mornye catalog pick across outer-loop retries so a closed root does not repeat search.
pub(super) struct SpotiflacResume {
    pub(super) track: octo_core::spotiflac::CatalogTrack,
    pub(super) why: String,
    pub(super) link: String,
}

/// Candidate-loop error saved when a YouTube attempt hit a file error under a gated root and
/// exited for outer-loop judgment.
struct PendingYouTubeAttempt {
    pass: usize,
    video_id: String,
    error_text: String,
}

/// Preserved YouTube candidate walk across outer-loop `Judge`, `Stale`, and `NeedsGate` exits.
struct YouTubeResume {
    chosen: Option<Vec<String>>,
    chosen_imported: bool,
    tried: Vec<String>,
    last_refusal: Option<String>,
    next_pass: usize,
    pending: Option<PendingYouTubeAttempt>,
}

/// Which primary lossless source already failed inside `download_lossless`, so an outer-loop
/// `Stale`/`NeedsGate` retry inside the second source resumes at the second source directly.
pub(super) enum FirstLosslessExhausted {
    Mornye(Option<crate::services::spotiflac::MornyeWaiting>),
    Soulseek,
}

/// Backend-owned per-source resume state carried in `TrackDownload.source_state`.
#[derive(Default)]
pub(super) struct SourceTransferState {
    soulseek: Option<SoulseekResume>,
    pub(super) spotiflac: Option<SpotiflacResume>,
    youtube: Option<YouTubeResume>,
    pub(super) lossless_exhausted: bool,
    pub(super) first_lossless_exhausted: Option<FirstLosslessExhausted>,
}

pub(super) fn take_source_state(download: &mut TrackDownload) -> SourceTransferState {
    download
        .source_state
        .take()
        .and_then(|boxed| boxed.downcast::<SourceTransferState>().ok())
        .map(|boxed| *boxed)
        .unwrap_or_default()
}

pub(super) fn store_source_state(download: &mut TrackDownload, state: SourceTransferState) {
    if state.soulseek.is_none()
        && state.spotiflac.is_none()
        && state.youtube.is_none()
        && !state.lossless_exhausted
        && state.first_lossless_exhausted.is_none()
    {
        download.source_state = None;
    } else {
        download.source_state = Some(Box::new(state));
    }
}

/// Returns whether `error` is a gated filesystem error (`RootFileError` or `GatedFsError`) that
/// must exit the source loop immediately rather than triggering peer fallback or source fallback.
pub(super) fn is_gate_fs_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<RootFileError>().is_some() || error.downcast_ref::<GatedFsError>().is_some()
}

/// What to do with a likely transcode, given the one already held back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReserveChoice {
    Hold,
    AlreadyHeld,
    DiscardNew,
}

/// What the service needs beyond the base's own services.
pub struct SoulseekDownloadParts {
    pub slskd: SoulseekClient,
    pub rejected_peers: Arc<RejectedPeerRegistry>,
    pub verification: Arc<DownloadVerificationService>,
    pub youtube: Arc<YouTubeResolver>,
    pub id_registry: Arc<ExternalIdRegistry>,
    /// The Soulseek link, when there is one.
    pub soulseek_link: Option<Arc<dyn ISoulseekLink>>,
    /// Lidarr's import hand-off, when there is one.
    pub lidarr_imports: Option<Arc<LidarrImportHandoff>>,
    /// Lidarr's track fetcher, when there is one.
    pub lidarr_fetcher: Option<Arc<dyn ILidarrTrackFetcher>>,
    /// The person's SpotiFLAC server, when one is set up. Asked only while it is on.
    pub spotiflac: Option<Arc<SpotiflacClient>>,
    /// Whole copies of previews, which a preview is served from once it has one.
    pub preview_copies: Option<Arc<PreviewCopies>>,
}

/// Hybrid download service:
///   - `get_direct_stream`  -> instant lossy preview via YouTube (yt-dlp)
///   - `download_track`     -> permanent FLAC fetch via slskd. Runs when the user
///     stars a track, and in Permanent mode when one is
///     played. Soulseek is searched here on demand using
///     the encoded artist+title.
pub struct SoulseekDownloadService {
    slskd: SoulseekClient,
    rejected_peers: Arc<RejectedPeerRegistry>,
    verification: Arc<DownloadVerificationService>,
    /// Deliberately captured at construction: the search ceilings, the preferred extension,
    /// prefer_higher_resolution, the minimum size and the per-peer timeout are restart-only settings.
    settings: SoulseekSettings,
    youtube: Arc<YouTubeResolver>,
    id_registry: Arc<ExternalIdRegistry>,
    soulseek_link: Option<Arc<dyn ISoulseekLink>>,
    lidarr_imports: Option<Arc<LidarrImportHandoff>>,
    lidarr_fetcher: Option<Arc<dyn ILidarrTrackFetcher>>,
    spotiflac: Option<Arc<SpotiflacClient>>,
    preview_copies: Option<Arc<PreviewCopies>>,
    /// Picks songs' videos; the app hands the one that reads the shim's rounds.
    picker: Mutex<Arc<VideoPicker>>,

    // Set once slskd has said where its incomplete folder is; until then each download asks again.
    excluded_folders: Mutex<Option<Vec<String>>>,

    // Songs whose file an album walk has queued already, by external id, taken by the song's own
    // download. A walk removes whatever it left here when it ends.
    prepared: Mutex<HashMap<String, PreparedTransfer>>,

    // slskd's downloads directory as Octo sees it, once slskd has said; empty when it is not a
    // path here. And roots learned from a job folder found somewhere else.
    slskd_downloads: Mutex<Option<String>>,
    learned_roots: Mutex<Vec<String>>,

    // The batches an album walk queued, by the walk's prepared track ids, so the walk's end can let
    // go of what it did not use.
    album_batches: Mutex<HashMap<String, (String, String)>>,

    // Bounded per-path backoff for stubborn stale staging entries (e.g. rclone/pCloud EIO on rmdir).
    sweep_backoff: Arc<SweepBackoff>,

    // Where a play's own pick is registered, so a settle of the same song joins it.
    pick_flights: std::sync::OnceLock<Arc<crate::services::you_tube::PickFlights>>,
    bad_copies: std::sync::OnceLock<Arc<BadCopyRegistry>>,
    fix_specs: std::sync::OnceLock<Arc<FixSpecStore>>,
    candidate_deps: std::sync::OnceLock<Arc<CandidateCheckDeps>>,
}

impl SoulseekDownloadService {
    /// `soulseek_settings` is captured here.
    pub fn new(soulseek_settings: SoulseekSettings, parts: SoulseekDownloadParts) -> Self {
        // Without the shim's rounds no pin of Octo's own is given up as gone; the app hands the
        // picker that reads them ([`Self::use_picker`]).
        let picker = VideoPicker::new(
            Arc::clone(&parts.youtube),
            Arc::clone(&parts.id_registry),
            None,
            Arc::clone(&parts.rejected_peers),
        );
        SoulseekDownloadService {
            slskd: parts.slskd,
            rejected_peers: parts.rejected_peers,
            verification: parts.verification,
            settings: soulseek_settings,
            youtube: parts.youtube,
            id_registry: parts.id_registry,
            soulseek_link: parts.soulseek_link,
            lidarr_imports: parts.lidarr_imports,
            lidarr_fetcher: parts.lidarr_fetcher,
            spotiflac: parts.spotiflac,
            preview_copies: parts.preview_copies,
            picker: Mutex::new(picker),
            excluded_folders: Mutex::new(None),
            prepared: Mutex::new(HashMap::new()),
            slskd_downloads: Mutex::new(None),
            learned_roots: Mutex::new(Vec::new()),
            album_batches: Mutex::new(HashMap::new()),
            sweep_backoff: Arc::new(SweepBackoff::new()),
            pick_flights: std::sync::OnceLock::new(),
            bad_copies: std::sync::OnceLock::new(),
            fix_specs: std::sync::OnceLock::new(),
            candidate_deps: std::sync::OnceLock::new(),
        }
    }

    /// Gives the service the pick flights a play's own pick registers with. Once only.
    pub fn use_pick_flights(&self, flights: Arc<crate::services::you_tube::PickFlights>) {
        let _ = self.pick_flights.set(flights);
    }

    pub fn use_bad_copy_registry(&self, registry: Arc<BadCopyRegistry>) {
        let _ = self.bad_copies.set(registry);
    }

    pub fn use_fix_specs(&self, store: Arc<FixSpecStore>) {
        let _ = self.fix_specs.set(store);
    }

    pub fn use_candidate_deps(&self, deps: Arc<CandidateCheckDeps>) {
        let _ = self.candidate_deps.set(deps);
    }

    fn candidate_context(&self, download: &TrackDownload) -> Option<ActiveCandidateContext> {
        let store = self.fix_specs.get().cloned().unwrap_or_else(active_fix_specs);
        store.get(&download.track_id)
    }

    fn candidate_deps(&self) -> Arc<CandidateCheckDeps> {
        self.candidate_deps
            .get()
            .cloned()
            .unwrap_or_else(|| Arc::new(CandidateCheckDeps::new()))
    }

    fn bad_copy_registry(&self, ctx: Option<&ActiveCandidateContext>) -> Option<Arc<BadCopyRegistry>> {
        ctx.and_then(|c| c.bad_copies.clone())
            .or_else(|| self.bad_copies.get().cloned())
    }

    fn record_candidate_rejection(
        &self,
        ctx: Option<&ActiveCandidateContext>,
        download: &TrackDownload,
        rejection: &CandidateRejection,
        peer: Option<&str>,
        filename: Option<&str>,
    ) {
        if !rejection.record_bad_copy {
            return;
        }
        let Some(registry) = self.bad_copy_registry(ctx) else {
            return;
        };
        let scope = ctx
            .and_then(|c| c.fix_spec.as_ref().map(|s| s.scope.clone()))
            .or_else(|| ctx.map(|c| c.scope.clone()))
            .unwrap_or(BadCopyScope::Shared);
        let fix_id = ctx
            .and_then(|c| c.fix_spec.as_ref().map(|s| s.fix_id.clone()))
            .unwrap_or_default();
        let song_id = ctx
            .map(|c| c.song_id.clone())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| download.song.id.clone());
        registry.record(BadCopyEntry {
            sha256: rejection.sha256.clone(),
            song_id,
            scope,
            role: BadCopyRole::RejectedCandidate,
            fix_id,
            issue: rejection.issue.clone(),
            fingerprint_rule: rejection.fingerprint_rule.clone(),
            peer: peer.map(str::to_string),
            filename: filename.map(str::to_string),
            recorded_utc: Utc::now(),
        });
    }

    fn reject_soulseek_peer(
        &self,
        hit: &SoulseekFileHit,
        scope: &SongScope,
        routing: &SoulseekRouting,
        reason: &str,
    ) {
        self.deny_candidate(hit, scope, routing, reason);
        if !self.verification.remembers_rejections() {
            let (artist, title) = names(routing);
            self.rejected_peers.deny_for_song(
                scope,
                Some(&hit.username),
                Some(&hit.filename),
                reason,
                &format!("{artist} - {title}"),
            );
        }
    }

    /// What is wrong with a downloaded file's audio, decoded through; None when it is sound, and
    /// when the check could not tell (ffmpeg missing or too slow, the file gone meanwhile).
    async fn damaged_audio(
        &self,
        download: &TrackDownload,
        local_path: &str,
        actual_secs: i32,
    ) -> Option<String> {
        // A replacement of a glitchy file is decoded by its own check, which remembers the copy.
        if self
            .candidate_context(download)
            .and_then(|ctx| ctx.fix_spec)
            .is_some_and(|spec| spec.issue == FixIssue::QualityGlitch)
        {
            return None;
        }
        let stated = if actual_secs > 0 {
            actual_secs
        } else {
            open_tags(local_path)
                .ok()
                .map_or(0, |file| file.duration_seconds())
        };
        match self
            .candidate_deps()
            .check_download_integrity(Path::new(local_path), (stated > 0).then_some(f64::from(stated)))
            .await
        {
            IntegrityVerdict::Corrupt { reason, .. }
                if file_exists_with_pass(download.passes.as_ref(), local_path).unwrap_or(false) =>
            {
                Some(reason)
            }
            IntegrityVerdict::Inconclusive(why) => {
                debug!("Could not check the audio of {local_path}: {why}");
                None
            }
            _ => None,
        }
    }

    async fn evaluate_downloaded_candidate(
        &self,
        routing: &SoulseekRouting,
        download: &TrackDownload,
        local_path: &str,
        source_file: Option<&str>,
        verdict: &VerificationResult,
        actual_secs: i32,
    ) -> CandidateCheckOutcome {
        let ctx = self.candidate_context(download);
        let deps = self.candidate_deps();
        let bad_copies = self.bad_copy_registry(ctx.as_ref());
        let candidate_duration_s = if actual_secs > 0 {
            f64::from(actual_secs)
        } else if verdict.duration_seconds > 0 {
            f64::from(verdict.duration_seconds)
        } else {
            f64::from(routing.duration.or(download.song.duration).unwrap_or(0).max(0))
        };

        if let Some(spec) = ctx.as_ref().and_then(|c| c.fix_spec.as_ref()) {
            return evaluate_fix_candidate(
                spec,
                Path::new(local_path),
                &download.song,
                source_file,
                verdict.matched_title.as_deref(),
                candidate_duration_s,
                verdict.fingerprint.as_deref(),
                bad_copies.as_deref(),
                &deps,
            )
            .await;
        }

        let is_auto_upgrade = match ctx.as_ref() {
            Some(c) => {
                c.is_better_quality
                    && c.fix_spec.is_none()
                    && !c.any_quality
                    && (c.original_path.is_some() || download.replacing_path.is_some())
            }
            None => download.upgrade_search,
        };
        if is_auto_upgrade {
            let original_path = ctx
                .as_ref()
                .and_then(|c| c.original_path.as_deref())
                .or(download.replacing_path.as_deref());
            let any_quality = ctx.as_ref().is_some_and(|c| c.any_quality);
            if let Some(orig_path) = original_path {
                let orig_title = ctx
                    .as_ref()
                    .map(|c| c.original_title.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(download.song.title.as_str());
                let orig_album = ctx
                    .as_ref()
                    .map(|c| c.original_album.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(download.song.album.as_str());
                let orig_dur = ctx
                    .as_ref()
                    .and_then(|c| c.original_duration_s)
                    .unwrap_or(candidate_duration_s);
                return evaluate_better_quality_vocal_guard(
                    any_quality,
                    Path::new(orig_path),
                    orig_title,
                    orig_album,
                    orig_dur,
                    Path::new(local_path),
                    candidate_duration_s,
                    None,
                    ctx.as_ref().map(ActiveCandidateContext::vocal_cache),
                    &deps,
                )
                .await;
            }
        }

        CandidateCheckOutcome::Accept
    }

    /// The download service as the app registers it (`AddSingleton<IDownloadService,
    /// SoulseekDownloadService>()`): the base over this backend. The Soulseek settings are read
    /// from the store once, here.
    pub fn build(
        core: DownloadCore,
        services: DownloadServices,
        parts: SoulseekDownloadParts,
    ) -> (Arc<BaseDownloadService>, Arc<SoulseekDownloadService>) {
        let backend = Arc::new(Self::new(core.settings.current().soulseek.clone(), parts));
        let base = BaseDownloadService::new(core, services, Arc::clone(&backend) as Arc<dyn DownloadBackend>);
        if let Some(spotiflac) = &backend.spotiflac {
            spotiflac.set_gate_parts(base.gate_parts().clone());
        }
        (base, backend)
    }

    fn routing_for(&self, external_id: &str) -> Option<SharedRouting> {
        self.id_registry.resolve_song(external_id, false)
    }

    /// Picks songs' videos with `picker` from now on: the app's, which reads the shim's rounds.
    pub fn use_picker(&self, picker: Arc<VideoPicker>) {
        *self.picker.lock() = picker;
    }

    /// The picker of songs' videos.
    fn picker(&self) -> Arc<VideoPicker> {
        self.picker.lock().clone()
    }

    // =========================================================================
    // Lidarr
    // =========================================================================

    /// A file a Lidarr heart brought in, taken into a job folder and held to the checks a Soulseek
    /// download meets (a heart's or a play's by each asker's own gate). A file they refuse is
    /// thrown away, or given back to its album's hold folder when it waits there as a track of the
    /// album: Lidarr has no second copy, so the heart's next source tries instead. A FLAC made
    /// from an MP3 is kept and marked, as Soulseek keeps its last resort.
    async fn adopt_lidarr_import(
        &self,
        base: &BaseDownloadService,
        routing: &SoulseekRouting,
        download: &mut TrackDownload,
        import: LidarrImport,
    ) -> anyhow::Result<String> {
        let (artist, title) = names(routing);
        download.fetched_from = Some("Lidarr".to_string());
        if import.quiet {
            download.muted = true;
        }
        let passes = download.passes.as_ref();
        if !file_exists_with_pass(passes, &import.path).map_err(GatedFsError::into_anyhow)? {
            return Err(file_not_found(format!(
                "Lidarr's file for '{artist} - {title}' is gone: {}",
                import.path
            )));
        }

        let job_dir = combine(
            &combine(&combine(&base.download_path(), INCOMING_FOLDER_NAME), "lidarr"),
            &new_guid(),
        );
        create_dir_all_with_pass(passes, &job_dir).map_err(GatedFsError::into_anyhow)?;
        let local = combine(&job_dir, file_name(&import.path));
        rename_or_copy_remove_with_pass(passes, &import.path, &local).map_err(GatedFsError::into_anyhow)?;
        if let Some(passes) = passes {
            BaseDownloadService::try_remove_empty_parents_with_access(
                passes,
                directory_name(&import.path).as_deref(),
                &base.download_path(),
            );
        } else {
            BaseDownloadService::try_remove_empty_parents(
                directory_name(&import.path).as_deref(),
                &base.download_path(),
            );
        }

        let refused_to = import.refused_to.clone();
        let verdict = match import.filed {
            // Filed among a hearted album's tracks by its own sound already: it is this track,
            // proven by its clear reading for everyone whose album gate it was filed by.
            Some(filed) => {
                for gate in &download.gates {
                    download.ledger.record(
                        &gate.user,
                        gate.origin,
                        crate::services::common::GateOutcome::Accepted,
                    );
                    download.ledger.record_accepted(
                        &gate.user,
                        gate.origin,
                        octo_core::fingerprint::heart_gate::Acceptance::Sound,
                    );
                }
                if let CandidateCheckOutcome::Reject(rejection) = self
                    .evaluate_downloaded_candidate(
                        routing,
                        download,
                        &local,
                        Some(file_name(&local)),
                        &filed,
                        filed.duration_seconds,
                    )
                    .await
                {
                    give_back_or_remove_with_pass(download.passes.as_ref(), &local, refused_to.as_deref());
                    let ctx = self.candidate_context(download);
                    self.record_candidate_rejection(
                        ctx.as_ref(),
                        download,
                        &rejection,
                        Some("Lidarr"),
                        Some(file_name(&local)),
                    );
                    return Err(file_not_found(format!(
                        "Lidarr's file for '{artist} - {title}' was rejected: {}",
                        rejection.reason
                    )));
                }
                self.mark_transcode(routing, download, &local).await;
                *filed
            }
            None => {
                self.check_lidarr_file(
                    base,
                    routing,
                    download,
                    &local,
                    import.labels,
                    refused_to.as_deref(),
                )
                .await?
            }
        };
        verdict.apply_tags_to(&mut download.song);
        download.song.verification = Some(Box::new(verdict));
        info!("Took Lidarr's import of '{artist} - {title}' into the pipeline: {local}");
        Ok(local)
    }

    /// The checks every file Lidarr hands over meets, whether it was imported ahead of time or
    /// fetched for this download, the same as Soulseek's and Mornye's files: a heart's or a play's
    /// file (and a replacement of a file a heart kept) is judged by each asker's own gate, never by
    /// the shipped checks or the song's YouTube preview, each acceptance recorded for its person;
    /// every other origin keeps the shipped checks, with the import rule's refusals when its R is
    /// known, a Wrong song or Wrong version replacement refused by its original's sound, a Find
    /// songs pick's own Busy line, and every joiner judged by their own gate. The file's labels are
    /// read from `labels`, never from Lidarr's own matching. Then the lossless spectrum check,
    /// which marks a transcode on the song. A file the checks refuse is removed (or moved back to
    /// `refused_to`) and an `Err` returned; one that waits is in the one hold path and its hold is
    /// the `Err`; otherwise the verdict to keep comes back, for the caller to tag the song with and
    /// record.
    async fn check_lidarr_file(
        &self,
        base: &BaseDownloadService,
        routing: &SoulseekRouting,
        download: &mut TrackDownload,
        local: &str,
        labels: LabelSource,
        refused_to: Option<&str>,
    ) -> anyhow::Result<VerificationResult> {
        let (artist, title) = names(routing);
        if let (Some(provider), Some(id)) = (
            download.song.external_provider.clone().filter(|p| !p.is_empty()),
            download.song.external_id.clone().filter(|i| !i.is_empty()),
        ) {
            base.track(|t| t.stage(&provider, &id, AcquisitionState::Verifying, Some("Lidarr"), None));
        }
        let length_known = routing.duration.is_some_and(|s| s > 0)
            && open_tags(local).is_ok_and(|file| file.duration_seconds() > 0);
        let judged = self
            .judge_file_labeled(base, routing, download, local, None, length_known, labels.clone())
            .await;
        let verdict = match judged {
            FileJudged::Keep(verdict) => verdict,
            FileJudged::GateError(err) => return Err(err),
            FileJudged::Hold(mut held) => {
                info!("Lidarr's file for '{artist} - {title}' waits: {}", held.line);
                // The hold carries the labels beside the file, so wherever it is judged again it
                // is by the same labels, and they end with the hold.
                held.lidarr = held
                    .files
                    .iter()
                    .map(|file| HeldLidarrFile::of(file, &labels))
                    .collect();
                return Err(held.into());
            }
            FileJudged::NotProven(why) => {
                info!("Lidarr's file for the play of '{artist} - {title}' is not kept: {why}");
                let _ = remove_file_with_pass(download.passes.as_ref(), local);
                return Err(not_proven());
            }
            FileJudged::Refuse {
                reason,
                shared,
                verdict,
                ..
            } => {
                give_back_or_remove_with_pass(download.passes.as_ref(), local, refused_to);
                if shared && verdict.verdict == VerificationVerdict::Mismatch {
                    warn!(
                        "Lidarr brought {} for '{artist} - {title}' (AcoustID score {}); discarding it",
                        verdict.describe(),
                        percent(verdict.score)
                    );
                    base.log_song_step_heard(
                        &download.song,
                        acquisition_event_kinds::CHECK,
                        &mismatch_text(&verdict),
                        Some("Not the song asked for; thrown away"),
                        verdict.heard(),
                    );
                    return Err(file_not_found(format!(
                        "AcoustID identified Lidarr's file as {}",
                        verdict.describe()
                    )));
                }
                return Err(file_not_found(format!(
                    "Lidarr's file for '{artist} - {title}' {reason}"
                )));
            }
        };
        let actual_secs = if verdict.duration_seconds > 0 {
            verdict.duration_seconds
        } else {
            open_tags(local).ok().map_or(0, |file| file.duration_seconds())
        };
        if let CandidateCheckOutcome::Reject(rejection) = self
            .evaluate_downloaded_candidate(
                routing,
                download,
                local,
                Some(file_name(local)),
                &verdict,
                actual_secs,
            )
            .await
        {
            give_back_or_remove_with_pass(download.passes.as_ref(), local, refused_to);
            let ctx = self.candidate_context(download);
            self.record_candidate_rejection(
                ctx.as_ref(),
                download,
                &rejection,
                Some("Lidarr"),
                Some(file_name(local)),
            );
            return Err(file_not_found(format!(
                "Lidarr's file for '{artist} - {title}' was rejected: {}",
                rejection.reason
            )));
        }
        if !gated(download)
            && let Some(said) = verdict.acoust_id_text()
        {
            base.log_song_step_heard(
                &download.song,
                acquisition_event_kinds::CHECK,
                "Checked the recording",
                Some(&sentence(&said)),
                verdict.heard(),
            );
        }
        self.mark_transcode(routing, download, local).await;
        Ok(verdict)
    }

    /// The lossless spectrum check on a Lidarr file its checks keep: a FLAC made from lossy audio
    /// is kept, marked as a transcode.
    async fn mark_transcode(&self, routing: &SoulseekRouting, download: &mut TrackDownload, local: &str) {
        let (artist, title) = names(routing);
        let spectrum = self
            .verification
            .check_lossless(local, routing.artist.as_deref(), routing.title.as_deref())
            .await;
        if spectrum.is_likely_lossy() {
            warn!(
                "Lidarr's copy of '{artist} - {title}' is {}; keeping it, marked as a transcode",
                spectrum.describe()
            );
            download.song.transcoded_from = spectrum.estimate.clone();
        }
    }

    /// One song through Lidarr, copied into a job folder under the incoming dot folder, which no
    /// scan looks at. From there it is identified, checked and swapped in like any download.
    async fn download_via_lidarr(
        &self,
        base: &BaseDownloadService,
        routing: &SoulseekRouting,
        download: &mut TrackDownload,
        lossless_only: bool,
        ct: &CancellationToken,
    ) -> anyhow::Result<String> {
        // A heart's album that Lidarr already brought in: the file is here, and only needs taking.
        if let Some(external_id) = download.song.external_id.clone().filter(|id| !id.is_empty())
            && let Some(import) = self.lidarr_imports.as_ref().and_then(|h| h.take(&external_id))
        {
            return self.adopt_lidarr_import(base, routing, download, import).await;
        }

        let Some(fetcher) = &self.lidarr_fetcher else {
            return Err(InvalidOperationException("Lidarr is not available on this server.".into()).into());
        };
        let song = &download.song;
        if let (Some(provider), Some(id)) = (
            song.external_provider.as_deref().filter(|p| !p.is_empty()),
            song.external_id.as_deref().filter(|i| !i.is_empty()),
        ) {
            base.track(|t| {
                t.stage(
                    provider,
                    id,
                    AcquisitionState::Searching,
                    Some("Lidarr"),
                    Some("Lidarr is searching the album"),
                )
            });
        }
        let job_dir = combine(
            &combine(&combine(&base.download_path(), INCOMING_FOLDER_NAME), "lidarr"),
            &new_guid(),
        );
        // A release picked in Find songs is grabbed as it is, instead of Lidarr's own search. One
        // the person said to take whatever its quality is taken in any quality.
        let external_id = song.external_id.clone().unwrap_or_default();
        let taken = song
            .external_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .and_then(|id| base.services().picks.as_ref()?.take(id, LIDARR_SOURCE));
        let lossless_only = lossless_only && taken.as_ref().is_none_or(|pick| pick.anyway.is_none());
        let picked = taken.and_then(|pick| pick.release());
        let base_arc = base.arc();
        let step_id = external_id.clone();
        // A kept file's own gate names the recording it is: the album is the walk's pick for it
        // when its tags and its album name find none, and the search is pinned to a carrier of it.
        let recordings: Vec<String> = download
            .gates
            .iter()
            .find_map(|gate| gate.r.as_ref().filter(|r| !r.ids.is_empty()))
            .map(|r| r.ids.clone())
            .unwrap_or_default();
        let mut request = LidarrTrackRequest {
            artist: routing.artist.clone().unwrap_or_default(),
            title: routing.title.clone().unwrap_or_default(),
            album: routing.album.clone(),
            duration_seconds: routing.duration,
            lossless_only,
            original_path: download.replacing_path.clone(),
            release: picked,
            step: Some(LidarrStep::new(move |text, detail| {
                base_arc.log_step(&step_id, acquisition_event_kinds::TRY, text, detail)
            })),
            song: song
                .external_provider
                .as_deref()
                .filter(|provider| !provider.is_empty() && !external_id.is_empty())
                .map(|provider| format!("{provider}:{external_id}")),
            recordings,
        };
        // Otherwise a Better quality (taken anyway too) aims at what the original is. A Wrong
        // song or a Wrong version never does: its original is the recording the person rejected.
        if request.recordings.is_empty() && download.upgrade_search {
            request.recordings = fetcher.original_recordings(&request).await;
        }
        download.fetched_from = Some("Lidarr".to_string());
        let fetched = fetcher.fetch(&request, &job_dir, ct).await?;
        let path = fetched.path;
        let (quality, _) = AudioSummary::describe(Some(&path));
        base.log_step(
            &external_id,
            acquisition_event_kinds::FOUND,
            "Lidarr brought a copy",
            quality.as_deref(),
        );
        // Lidarr's import is never a label: the file's own labels are read from the download as
        // delivered, or from the file itself only when Lidarr writes no tags.
        let verdict = self
            .check_lidarr_file(base, routing, download, &path, fetched.labels, None)
            .await?;
        verdict.apply_tags_to(&mut download.song);
        download.song.verification = Some(Box::new(verdict));
        Ok(path)
    }

    // =========================================================================
    // YouTube
    // =========================================================================

    /// [`Self::download_via_you_tube`] built on the heap, as [`Self::soulseek_boxed`].
    fn you_tube_boxed<'a>(
        &'a self,
        base: &'a BaseDownloadService,
        routing: &'a SharedRouting,
        download: &'a mut TrackDownload,
        announce_start: bool,
        ct: &'a CancellationToken,
    ) -> futures::future::BoxFuture<'a, anyhow::Result<String>> {
        Box::pin(self.download_via_you_tube(base, routing, download, announce_start, ct))
    }

    // YouTube's own audio in the server's YouTubeDownloadFormat (`you_tube_audio`), written into
    // the staging folder; the base's placement moves it once the tags are settled.
    async fn download_via_you_tube(
        &self,
        base: &BaseDownloadService,
        routing: &SharedRouting,
        download: &mut TrackDownload,
        announce_start: bool,
        ct: &CancellationToken,
    ) -> anyhow::Result<String> {
        let download_path = base.download_path();
        if download_path.is_empty() {
            return Err(InvalidOperationException("DownloadPath is not configured".into()).into());
        }

        let provider = base.provider_name().to_string();
        let track_key = download.song.external_id.clone().unwrap_or_default();
        base.track(|t| {
            t.stage(
                &provider,
                &track_key,
                AcquisitionState::Searching,
                Some("YouTube"),
                None,
            )
        });

        // Staged, not written into the library. Writing straight to the layout path let the shim
        // overwrite a different file that happened to share the name before anything could
        // protect it. Each file is named for its video and a fresh id, with its format's extension.
        // Sweep before announcing DownloadStarted so a Stale retry does not double-notify.
        let incoming = combine(&download_path, INCOMING_FOLDER_NAME);
        sweep_incoming_with_pass(download.passes.as_ref(), &incoming, &self.sweep_backoff)
            .map_err(GatedFsError::into_anyhow)?;

        let first = checked_snapshot(routing, download);
        let (artist, title) = names(&first);
        let format = base.settings().current().subsonic.you_tube_download_format;
        let resuming_youtube = download
            .source_state
            .as_ref()
            .and_then(|s| s.downcast_ref::<SourceTransferState>())
            .is_some_and(|s| s.youtube.is_some());
        if !download.suppress_notify && announce_start && !resuming_youtube {
            base.notifications().notify(NotificationEvent {
                artist: first.artist.clone(),
                title: first.title.clone(),
                album: first.album.clone(),
                source: Some("YouTube".into()),
                format: Some(format.label().into()),
                duration_seconds: first.duration,
                ..NotificationEvent::new(NotificationEventType::DownloadStarted)
            });
        }

        let mut source_state = take_source_state(download);
        let resuming = source_state.youtube.is_some();

        // A heart's or a play's own heard video first: the very stream that played, kept as it is.
        if !resuming && gated(download) {
            match self.heard_stream_copy(base, &first, download, &incoming).await {
                Some(Ok(path)) => return Ok(path),
                Some(Err(e)) => {
                    store_source_state(download, source_state);
                    return Err(e);
                }
                None => {
                    // The heard path may have reported a fetch that kept nothing; what follows
                    // looks for a video again.
                    base.track(|t| {
                        t.stage(
                            &provider,
                            &track_key,
                            AcquisitionState::Searching,
                            Some("YouTube"),
                            None,
                        )
                    });
                }
            }
            // Nothing proves which recording played: only the heard audio itself or its very master
            // may be kept, and YouTube's copies are transcodes of neither.
            if only_heard_or_master(download) {
                let detail = if download
                    .gates
                    .iter()
                    .all(|gate| gate.heard.as_ref().is_some_and(|heard| heard.server_made))
                {
                    soulseek_gate::ONLY_THE_VERSION_OCTO_PLAYS
                } else {
                    "Only the audio you heard itself, or its very master, can be kept for this song"
                };
                base.log_step(
                    &track_key,
                    acquisition_event_kinds::NOTE,
                    "YouTube's copies are not tried",
                    Some(detail),
                );
                return Err(file_not_found(format!(
                    "Only the audio heard or its master can be kept for '{artist} - {title}'; YouTube's copies are not tried"
                )));
            }
        }

        /// How many videos one download tries before it gives up.
        const MAX_VIDEOS: usize = 3;
        let mut yt = source_state.youtube.take().unwrap_or_else(|| {
            // While a person's choice of the song's version stands, the download takes the video
            // its own gates heard (another person's heart keeps what that person heard), then the
            // chosen video, and never a searched or another pinned video.
            let (chosen, chosen_imported): (Option<Vec<String>>, bool) = {
                let snapshot = routing.snapshot();
                let imported = matches!(self.id_registry.pick_for(&snapshot), PickState::Imported);
                let chosen = self.id_registry.pin_guarded(&snapshot).then(|| {
                    let heard = download
                        .gates
                        .iter()
                        .filter_map(|gate| gate.heard.as_ref())
                        .filter_map(|heard| heard.source.video_id())
                        .map(str::to_string);
                    let mut order: Vec<String> = Vec::new();
                    for video in heard.chain(self.id_registry.song_video(&snapshot)) {
                        if !order.contains(&video) {
                            order.push(video);
                        }
                    }
                    order
                });
                (chosen, imported)
            };
            YouTubeResume {
                chosen,
                chosen_imported,
                tried: Vec::new(),
                last_refusal: None,
                next_pass: 0,
                pending: None,
            }
        });

        let judged_outcome = download.judged.take();
        download.set_pending_candidate(false);
        if let Some(pending) = yt.pending.take() {
            if judged_outcome == Some(CandidateJudged::Pass) {
                yt.last_refusal = Some(pending.error_text);
                yt.next_pass = pending.pass + 1;
            } else {
                yt.tried.retain(|v| v != &pending.video_id);
                yt.next_pass = pending.pass;
            }
        }

        while yt.next_pass < MAX_VIDEOS {
            let pass = yt.next_pass;
            let r = checked_snapshot(routing, download);
            // Every video a heart's or play's gate refused for this version is skipped across runs.
            let refused_here = self.denied_filenames_for_gates(download, YOUTUBE_PEER);
            let skip: Vec<String> = r
                .refused_videos
                .iter()
                .chain(yt.tried.iter())
                .chain(refused_here.iter())
                .cloned()
                .collect();
            // The song's takes, read from the copy with no routing locked (none while a choice holds
            // the song). With marks on them a video a gate heard goes first, then a pin no take marks.
            let takes = if yt.chosen.is_none() {
                self.id_registry.takes_for(&r)
            } else {
                TakeMarks::default()
            };
            let mut video_id = match &yt.chosen {
                Some(order) => order
                    .iter()
                    .find(|v| !skip.contains(v) && !self.denied_for_gates(download, YOUTUBE_PEER, v))
                    .cloned(),
                None if !takes.is_empty() => first_with_takes(
                    &heard_videos(download),
                    r.you_tube_id.as_deref(),
                    &takes,
                    &skip,
                    |video| self.denied_for_gates(download, YOUTUBE_PEER, video),
                ),
                None => r
                    .you_tube_id
                    .clone()
                    .filter(|v| !v.is_empty() && !skip.contains(v)),
            };
            // What is known of a video looked up here; a pinned one is known by its id alone.
            let mut picked: Option<PreviewFacts> = None;
            if video_id.is_none() && yt.chosen.is_none() {
                let pinned = r.you_tube_id.clone().filter(|v| !v.is_empty());
                let pin = if pinned.as_deref().is_some_and(|v| takes.marks(v)) {
                    Pin::Fill
                } else if pinned.as_ref().is_some_and(|v| skip.contains(v)) {
                    Pin::Replace
                } else {
                    Pin::Adopt
                };
                let hit = match self
                    .picker()
                    .pick(&track_key, routing, pin, Lane::Interactive, &skip)
                    .await
                {
                    VideoPick::Picked(hit) if !skip.contains(&hit.video_id) => Some(hit),
                    _ => None,
                };
                picked = hit.as_ref().map(|hit| PreviewFacts {
                    video_id: hit.video_id.clone(),
                    title: hit.title.clone(),
                    artist: if hit.song_row {
                        Some(artist.clone())
                    } else {
                        hit.channel.clone()
                    },
                    seconds: hit.duration,
                    album: hit.album.clone(),
                });
                video_id = hit.map(|h| h.video_id);
                if video_id.is_none() {
                    video_id = pinned.filter(|v| {
                        takes.marks(v)
                            && !skip.contains(v)
                            && !self.denied_for_gates(download, YOUTUBE_PEER, v)
                    });
                }
            }
            let Some(video_id) = video_id else {
                break;
            };
            yt.tried.push(video_id.clone());
            base.log_step(
                &track_key,
                acquisition_event_kinds::FOUND,
                "Found it on YouTube",
                Some(&format!("Video {video_id}")),
            );

            // Downloading with no figure until the first bytes (or the shim's first progress
            // line) arrive; then the stream path reports bytes, the shim fallback a fraction.
            base.track(|t| t.transfer(&provider, &track_key, None, None, None, Some("YouTube")));
            let report = you_tube_audio::FetchReport {
                provider: &provider,
                key: &track_key,
                landing: you_tube_audio::landing(format),
            };
            let mut on_bytes = you_tube_audio::throttled(you_tube_audio::PROGRESS_EVERY, |done, total| {
                base.track(|t| report.bytes(t, done, total))
            });
            let mut on_fraction = |fraction: f64| base.track(|t| report.fraction(t, fraction));
            let fetched_path = or_canceled(ct, async {
                self.you_tube_file(
                    &video_id,
                    format,
                    &incoming,
                    &r,
                    download.passes.as_ref(),
                    &mut on_bytes,
                    &mut on_fraction,
                )
                .await
                .map_err(GatedFsError::into_anyhow)
            })
            .await;
            let fetched_path = match fetched_path {
                Ok(path) => path,
                Err(err) => {
                    if is_gate_fs_error(&err) {
                        if err.downcast_ref::<RootFileError>().is_some() {
                            yt.pending = Some(PendingYouTubeAttempt {
                                pass,
                                video_id,
                                error_text: err.to_string(),
                            });
                            download.set_pending_candidate(true);
                        } else {
                            yt.tried.retain(|v| v != &video_id);
                            yt.next_pass = pass;
                        }
                        source_state.youtube = Some(yt);
                        store_source_state(download, source_state);
                    }
                    return Err(err);
                }
            };
            let existing_path = match fetched_path {
                Some(ref p) if !p.is_empty() => match file_exists_with_pass(download.passes.as_ref(), p) {
                    Ok(true) => Some(p.clone()),
                    Ok(false) => None,
                    Err(gated_err) => {
                        let is_root_file = matches!(gated_err, GatedFsError::RootFile(_));
                        let err = gated_err.into_anyhow();
                        if is_root_file {
                            yt.pending = Some(PendingYouTubeAttempt {
                                pass,
                                video_id,
                                error_text: err.to_string(),
                            });
                            download.set_pending_candidate(true);
                        } else {
                            yt.tried.retain(|v| v != &video_id);
                            yt.next_pass = pass;
                        }
                        source_state.youtube = Some(yt);
                        store_source_state(download, source_state);
                        return Err(err);
                    }
                },
                _ => None,
            };
            let Some(path) = existing_path else {
                // One video that could not be saved is no reason to give up: the next is tried.
                warn!(
                    "YouTube download failed for video {video_id} of '{artist} - {title}'; trying the next video"
                );
                yt.last_refusal = Some(format!("YouTube download failed for '{artist} - {title}'"));
                if ct.is_cancelled() {
                    return Err(OperationCanceled.into());
                }
                yt.next_pass = pass + 1;
                base.track(|t| {
                    t.stage(
                        &provider,
                        &track_key,
                        AcquisitionState::Searching,
                        Some("YouTube"),
                        None,
                    )
                });
                continue;
            };

            info!("YouTube download complete: {path}");
            base.log_step(
                &track_key,
                acquisition_event_kinds::TRANSFER,
                &format!("Saved as {}", you_tube_audio::label_of(&path)),
                Some(you_tube_audio::saved_how(&path)),
            );

            // Identification. A file AcoustID firmly names as another recording is thrown away
            // and its video refused for the song, and the next video is tried; any other
            // disagreement is kept and asked about in Review.
            base.track(|t| t.stage(&provider, &track_key, AcquisitionState::Verifying, None, None));
            let takes = self.verification.takes_for_routing(&r);
            if gated(download) {
                let length_known = r.duration.is_some_and(|s| s > 0);
                match self
                    .judge_file(base, &r, download, &path, None, length_known)
                    .await
                {
                    FileJudged::Keep(verdict) => {
                        verdict.apply_tags_to(&mut download.song);
                        download.song.verification = Some(Box::new(verdict));
                        download.fetched_video = Some(video_id.clone());
                        store_source_state(download, source_state);
                        return Ok(path);
                    }
                    FileJudged::GateError(err) => {
                        if err.downcast_ref::<RootFileError>().is_some() {
                            yt.pending = Some(PendingYouTubeAttempt {
                                pass,
                                video_id,
                                error_text: err.to_string(),
                            });
                            download.set_pending_candidate(true);
                        } else {
                            yt.tried.retain(|v| v != &video_id);
                            yt.next_pass = pass;
                        }
                        source_state.youtube = Some(yt);
                        store_source_state(download, source_state);
                        return Err(err);
                    }
                    FileJudged::Hold(mut held) => {
                        for file in held.files.clone() {
                            held = held.with_origin(HeldFileOrigin::youtube(file, video_id.clone()));
                        }
                        return Err(held
                            .with_progress(download.hold_refusals, download.mornye_refused)
                            .into());
                    }
                    FileJudged::NotProven(_) => {
                        let _ = remove_file_with_pass(download.passes.as_ref(), &path);
                        return Err(not_proven());
                    }
                    FileJudged::Refuse {
                        reason,
                        verdict,
                        refused,
                        ..
                    } => {
                        let _ = remove_file_with_pass(download.passes.as_ref(), &path);
                        if !refused.is_empty()
                            && names_another_recording(&verdict, &artist, &title, r.duration, &takes)
                        {
                            // Another recording altogether: refused for the song, as for any download.
                            routing.lock().refuse_video(&video_id);
                            self.id_registry.mark_changed_routing(routing);
                            self.id_registry.refuse_video(&track_key, &video_id);
                            self.id_registry.refuse_song_video(&artist, &title, &video_id);
                        } else {
                            self.deny_for_gates(download, &refused, YOUTUBE_PEER, &video_id, &reason);
                        }
                        yt.last_refusal = Some(format!("YouTube's video for '{artist} - {title}' {reason}"));
                        if ct.is_cancelled() {
                            return Err(OperationCanceled.into());
                        }
                        yt.next_pass = pass + 1;
                        continue;
                    }
                }
            }
            // The shipped checks, on the origin's class: an import's or a replacement's only when
            // its bulk turn is free at once, else its file waits for it in the one hold path.
            let isrc = download.song.isrc.clone().or(r.isrc.clone());
            // The song the download asked for, by its own gates' R.
            let identity = self.shipped_identity(&r, download).await;
            let class = download
                .origin
                .map_or_else(AcoustIdRateLimiter::class_now, LookupClass::for_origin);
            let asked = AcoustIdRateLimiter::with_class(
                class,
                self.verification.verify_labeled_with(
                    &path,
                    &LabelSource::TheFile,
                    r.artist.as_deref(),
                    r.title.as_deref(),
                    isrc.as_deref(),
                    &takes,
                    &identity,
                ),
            );
            let (mut verdict, turned_away) = if class == LookupClass::Bulk && download.origin.is_some() {
                AcoustIdRateLimiter::if_free(asked).await
            } else {
                (asked.await, false)
            };
            if turned_away {
                match move_to_hold_with_pass(base, &download.song, &path, download.passes.as_ref()) {
                    Ok(Some(moved)) => {
                        // Judged while it is there, so it is stamped with its folder's token and a later look tells it.
                        crate::services::common::folder_token::shared()
                            .judge_known_async(vec![moved.clone()])
                            .await;
                        return Err(AcquisitionHeld {
                            waiting_for: octo_core::fingerprint::heart_gate::WaitingFor::AcoustId,
                            line: "Waiting for AcoustID".to_string(),
                            files: vec![moved.clone()],
                            lidarr: Vec::new(),
                            users: Vec::new(),
                            origins: vec![HeldFileOrigin::youtube(moved, video_id.clone())],
                            hold_refusals: download.hold_refusals,
                            mornye_refused: download.mornye_refused,
                        }
                        .into());
                    }
                    Ok(None) => {}
                    Err(gated_err) => {
                        let is_root_file = matches!(gated_err, GatedFsError::RootFile(_));
                        let err = gated_err.into_anyhow();
                        if is_root_file {
                            yt.pending = Some(PendingYouTubeAttempt {
                                pass,
                                video_id,
                                error_text: err.to_string(),
                            });
                            download.set_pending_candidate(true);
                        } else {
                            yt.tried.retain(|v| v != &video_id);
                            yt.next_pass = pass;
                        }
                        source_state.youtube = Some(yt);
                        store_source_state(download, source_state);
                        return Err(err);
                    }
                }
            }
            if verdict.verdict != VerificationVerdict::Mismatch
                && self
                    .import_refuses(base, download, &path, &mut verdict, &LabelSource::TheFile)
                    .await
            {
                let _ = remove_file_with_pass(download.passes.as_ref(), &path);
                let gates_r: Vec<HeardRecording> = soulseek_gate::shipped_gates(download)
                    .into_iter()
                    .map(|gate| gate.r.clone().unwrap_or_default())
                    .collect();
                self.deny_for_gates(
                    download,
                    &gates_r,
                    YOUTUBE_PEER,
                    &video_id,
                    "is another recording by AcoustID's reading",
                );
                yt.last_refusal = Some(format!(
                    "AcoustID's reading names another recording than '{artist} - {title}' for YouTube's video"
                ));
                if ct.is_cancelled() {
                    return Err(OperationCanceled.into());
                }
                yt.next_pass = pass + 1;
                continue;
            }
            if let Some(why) = self.denied_by_sound(base, download, &verdict) {
                let _ = remove_file_with_pass(download.passes.as_ref(), &path);
                let gates_r: Vec<HeardRecording> = soulseek_gate::shipped_gates(download)
                    .into_iter()
                    .map(|gate| gate.r.clone().unwrap_or_default())
                    .collect();
                self.deny_for_gates(download, &gates_r, YOUTUBE_PEER, &video_id, why);
                yt.last_refusal = Some(format!("YouTube's video for '{artist} - {title}' {why}"));
                if ct.is_cancelled() {
                    return Err(OperationCanceled.into());
                }
                yt.next_pass = pass + 1;
                continue;
            }
            let video_now = self.id_registry.song_video(&r);
            verdict = match settle_other_script(verdict, r.proven.as_ref(), video_now.as_deref(), r.duration)
            {
                OtherScriptSays::Settled(settled) => settled,
                OtherScriptSays::Drop(_) => {
                    let _ = remove_file_with_pass(download.passes.as_ref(), &path);
                    yt.last_refusal = Some(format!(
                        "YouTube's video for '{artist} - {title}' {OTHER_SCRIPT_UNFIT}"
                    ));
                    if ct.is_cancelled() {
                        return Err(OperationCanceled.into());
                    }
                    yt.next_pass = pass + 1;
                    continue;
                }
            };
            verdict = names_only_settled(verdict, &identity);
            if self.verification.keyless_shipped()
                && download.origin != Some(AcquisitionOrigin::SongFinderPick)
                && matches!(
                    verdict.verdict,
                    VerificationVerdict::Confirmed | VerificationVerdict::Inconclusive
                )
            {
                let kept_r = keyless_r(download.origin, download, &artist, &title);
                let read = self
                    .verification
                    .keyless_read(&KeylessAsk {
                        routing: &r,
                        expected: r.duration.filter(|seconds| *seconds > 0),
                        r: &kept_r,
                        origin: download.origin,
                        path: &path,
                        labels: &LabelSource::TheFile,
                    })
                    .await;
                match keyless_lands(read, verdict, download.origin) {
                    KeylessStep::Keep(kept) | KeylessStep::Park { unmoved: kept, .. } => {
                        keyless_note(base, &track_key, &kept);
                        self.verification.note_keyless_landed();
                        verdict = kept;
                    }
                    KeylessStep::Refuse { reason, verdict: _ } => {
                        let _ = remove_file_with_pass(download.passes.as_ref(), &path);
                        routing.lock().refuse_video(&video_id);
                        self.id_registry.mark_changed_routing(routing);
                        self.id_registry.refuse_video(&track_key, &video_id);
                        self.id_registry.refuse_song_video(&artist, &title, &video_id);
                        let gates_r: Vec<HeardRecording> = soulseek_gate::shipped_gates(download)
                            .into_iter()
                            .map(|gate| gate.r.clone().unwrap_or_default())
                            .collect();
                        self.deny_for_gates(download, &gates_r, YOUTUBE_PEER, &video_id, &reason);
                        if !soulseek_gate::gated(download) {
                            for r in &gates_r {
                                self.rejected_peers.deny_for_heart(
                                    &track_key,
                                    r,
                                    Some(YOUTUBE_PEER),
                                    Some(&video_id),
                                    &reason,
                                );
                            }
                        }
                        yt.last_refusal = Some(format!("YouTube's video for '{artist} - {title}' {reason}"));
                        if ct.is_cancelled() {
                            return Err(OperationCanceled.into());
                        }
                        yt.next_pass = pass + 1;
                        continue;
                    }
                    KeylessStep::Drop => {
                        let _ = remove_file_with_pass(download.passes.as_ref(), &path);
                        return Err(not_proven());
                    }
                }
            }
            let song = &mut download.song;
            if verdict.verdict == VerificationVerdict::Mismatch {
                if verdict.r#match.is_none() && verdict.matched_title.as_deref().is_none_or(str::is_empty) {
                    // No decodable audio at all: a broken file, not a question.
                    let _ = remove_file_with_pass(download.passes.as_ref(), &path);
                    return Err(InvalidOperationException(format!(
                        "YouTube delivered no decodable audio for '{artist} - {title}'"
                    ))
                    .into());
                }
                if yt.chosen.is_none()
                    && names_another_recording(&verdict, &artist, &title, r.duration, &takes)
                {
                    warn!(
                        "AcoustID says YouTube's video {video_id} for '{artist} - {title}' is {}; discarding it",
                        verdict.describe()
                    );
                    let last = pass + 1 == MAX_VIDEOS;
                    base.log_step_heard(
                        &track_key,
                        acquisition_event_kinds::CHECK,
                        &mismatch_text(&verdict),
                        Some(if last {
                            "Another recording, not this one; no other video to try"
                        } else {
                            "Another recording, not this one; trying the next video"
                        }),
                        verdict.heard(),
                    );
                    let _ = remove_file_with_pass(download.passes.as_ref(), &path);
                    routing.lock().refuse_video(&video_id);
                    self.id_registry.mark_changed_routing(routing);
                    self.id_registry.refuse_video(&track_key, &video_id);
                    self.id_registry.refuse_song_video(&artist, &title, &video_id);
                    yt.last_refusal = Some(format!(
                        "AcoustID identified YouTube's video for '{artist} - {title}' as {}",
                        verdict.describe()
                    ));
                    if ct.is_cancelled() {
                        return Err(OperationCanceled.into());
                    }
                    yt.next_pass = pass + 1;
                    continue;
                }
                warn!(
                    "AcoustID says the YouTube file for '{artist} - {title}' is {}; keeping it and asking about it",
                    verdict.describe()
                );
                base.log_step_heard(
                    &track_key,
                    acquisition_event_kinds::CHECK,
                    &mismatch_text(&verdict),
                    Some("YouTube has no other copy, so it is kept and goes to your Review playlist"),
                    verdict.heard(),
                );
                verdict.verdict = VerificationVerdict::Inconclusive;
                verdict.reason = InconclusiveReason::SourceDisagreed;
            } else {
                let request = PreviewRequest {
                    artist: &artist,
                    title: &title,
                    seconds: r.duration.filter(|s| *s > 0),
                    video_id: Some(video_id.as_str()),
                    trusted_video: false,
                    marked: &[],
                    background: false,
                };
                if picked
                    .as_ref()
                    .is_some_and(|facts| preview_check::trustworthy(&request, facts))
                {
                    verdict = DownloadVerificationService::confirmed_by_preview(verdict);
                }
                if let Some(said) = verdict.acoust_id_text() {
                    base.log_step_heard(
                        &track_key,
                        acquisition_event_kinds::CHECK,
                        "Checked the recording",
                        Some(&sentence(&said)),
                        verdict.heard(),
                    );
                }
                verdict.apply_tags_to(song);
            }
            song.verification = Some(Box::new(verdict));
            download.fetched_video = Some(video_id.clone());
            self.judge_joiners(download, &path, None, LabelSource::TheFile)
                .await;
            store_source_state(download, source_state);
            return Ok(path);
        }
        store_source_state(download, source_state);
        if yt.chosen.is_some() {
            let msg = if yt.chosen_imported {
                "The video from this playlist could not be fetched from YouTube, so no other copy was tried"
            } else {
                "The version chosen for this song could not be fetched from YouTube"
            };
            return Err(file_not_found(msg.to_string()));
        }
        Err(file_not_found(yt.last_refusal.unwrap_or_else(|| {
            format!("No YouTube match for '{artist} - {title}'")
        })))
    }

    // =========================================================================
    // The preview check
    // =========================================================================

    /// Holds a download AcoustID could not place against the song's YouTube preview: Refuse(the
    /// reason, for the deny list) when the file is thrown away, Keep(the verdict it is judged by)
    /// otherwise. A lone link a believed preview backs is kept as a confirmation.
    /// `length_known`: the file's length and the song's were both read, so the length check
    /// before this one had something to compare. `background`: the preview is fetched in the
    /// shim's background lane, for work nobody waits on (an import's or a replacement's file), so
    /// it never goes ahead of a heart's or a play's fetch.
    #[allow(clippy::too_many_arguments)] // the preview check's inputs and its lane
    pub(crate) async fn refused_by_preview_on(
        &self,
        base: &BaseDownloadService,
        routing: &SoulseekRouting,
        track_key: &str,
        path: &str,
        verdict: VerificationResult,
        length_known: bool,
        background: bool,
        identity: &AskedIdentity,
    ) -> PreviewSays {
        let (artist, title) = names(routing);
        // The video the song plays for new work: a person's choice when one stands. A video the
        // song's takes mark is never the reference (none for a song a choice guards).
        let video = self.id_registry.song_video(routing);
        // Only trust playlist-imported pins as preview references (existing manual version picks
        // keep their previous behavior).
        let trusted_video = matches!(self.id_registry.pick_for(routing), PickState::Imported);
        let marked = self.id_registry.unguarded_marks(routing);
        let request = PreviewRequest {
            artist: &artist,
            title: &title,
            // The download's expectation (the routing a download checks with carries it), never a
            // shown length nothing vouches for this track.
            seconds: routing.duration.filter(|s| *s > 0),
            video_id: video.as_deref(),
            trusted_video,
            marked: &marked,
            background,
        };
        let outcome = self
            .verification
            .hear_against_preview(self.youtube.as_ref(), path, &request, &verdict, length_known)
            .await;
        let PreviewOutcome::Compared {
            heard,
            comparison,
            trusted,
            preview,
        } = outcome
        else {
            match &outcome {
                PreviewOutcome::Unavailable(why) | PreviewOutcome::NotSent(why) => {
                    info!("no preview check for '{artist} - {title}': {why}");
                }
                PreviewOutcome::Busy => {
                    info!("no preview check for '{artist} - {title}': the shim is busy");
                }
                PreviewOutcome::Unreachable => {
                    info!("no preview check for '{artist} - {title}': the YouTube shim could not be asked");
                }
                PreviewOutcome::FileUnreadable => {
                    info!(
                        "no preview check for '{artist} - {title}': the download could not be fingerprinted"
                    );
                }
                PreviewOutcome::NotAsked | PreviewOutcome::Compared { .. } => {}
            }
            return PreviewSays::Keep(verdict);
        };
        let video = &preview.video_id;
        let measured = format!(
            "bit error {:.2} at {:+.0}s",
            comparison.bit_error, comparison.offset_seconds
        );
        match heard {
            Heard::Match => {
                info!("'{artist} - {title}' matched the preview {video} ({measured})");
                base.log_step(
                    track_key,
                    acquisition_event_kinds::CHECK,
                    "Sounds like its YouTube stream",
                    None,
                );
                // A file named in another script is confirmed only by a stream its sound proved is
                // one of the asked recordings, never by one believed by its names.
                let proven = (verdict.reason == InconclusiveReason::OtherScript)
                    .then(|| proven_asked(routing, video, identity))
                    .flatten();
                if let Some(recording) = proven {
                    PreviewSays::Keep(confirmed_by_proof(verdict, &recording, PROVEN_STREAM_AGREES))
                } else if trusted {
                    PreviewSays::Keep(DownloadVerificationService::confirmed_by_preview(verdict))
                } else {
                    PreviewSays::Keep(verdict)
                }
            }
            Heard::Mismatch => {
                warn!(
                    "the file did not sound like the song: '{artist} - {title}' against the preview {video} \
                     ({measured}); discarding it"
                );
                base.log_step(
                    track_key,
                    acquisition_event_kinds::CHECK,
                    "Did not sound like the song",
                    Some("Nothing in it sounds like the song's YouTube stream; thrown away"),
                );
                PreviewSays::Refuse("did not sound like the song".to_string())
            }
            Heard::Unclear => {
                info!(
                    "'{artist} - {title}' could not be told apart from the preview {video} ({measured}, {}); keeping it",
                    if trusted {
                        "a preview that names the song"
                    } else {
                        "a preview that may not be the song"
                    }
                );
                PreviewSays::Keep(verdict)
            }
        }
    }

    // =========================================================================
    // Job folders
    // =========================================================================

    /// Where a job folder can be, in order: slskd's own downloads directory when that path exists
    /// here too, the download path, /music, and any root learned from a job folder found elsewhere.
    async fn job_roots(&self, base: &BaseDownloadService) -> Vec<String> {
        let known = self.slskd_downloads.lock().is_some();
        if !known && let Some(reported) = self.slskd.get_downloads_directory().await {
            let seen = if Path::new(&reported).is_dir() {
                reported
            } else {
                String::new()
            };
            *self.slskd_downloads.lock() = Some(seen);
        }
        let mut roots: Vec<String> = Vec::new();
        let mut add = |root: Option<String>| {
            if let Some(root) = root.filter(|r| !r.is_empty())
                && !roots.contains(&root)
            {
                roots.push(root);
            }
        };
        add(self.slskd_downloads.lock().clone());
        add(Some(base.download_path()));
        add(Some("/music".to_string()));
        for learned in self.learned_roots.lock().clone() {
            add(Some(learned));
        }
        roots
    }

    /// slskd says the transfer finished, and its file is not in the job folder where Octo looks.
    /// Either slskd's downloads directory is somewhere else under the music folder, and the job
    /// folder is found and its root learned, so downloads stay parallel and exact; or slskd ignored
    /// the folder (a subdirectory pattern of {}), and the file is found by name the old way and
    /// downloads go one at a time from here on.
    fn find_outside_job_with_pass(
        &self,
        base: &BaseDownloadService,
        passes: Option<&PassSet>,
        job_dir: &str,
        hit: &SoulseekFileHit,
        require_exact_size: bool,
        excluded: &[String],
    ) -> Result<Option<String>, GatedFsError> {
        let job = job_dir.rsplit('/').next().unwrap_or(job_dir);
        let tail = combine(&combine(INCOMING_FOLDER_NAME, "slskd"), job);
        let download_path = base.download_path();
        let mut roots: Vec<&str> = Vec::new();
        for root in [download_path.as_str(), "/music"] {
            if root.is_empty() || roots.contains(&root) {
                continue;
            }
            if root == "/music"
                && let Some(passes) = passes
                && !matches!(
                    passes.roots().match_path(Path::new(root)),
                    RootMatch::Under { .. }
                )
            {
                continue;
            }
            roots.push(root);
        }
        for root in roots {
            if !is_dir_with_pass(passes, root)? {
                continue;
            }
            let Some(folder) = find_directory_with_pass(passes, root, job, |d| d.ends_with(&tail))? else {
                continue;
            };
            let learned = folder[..folder.len() - tail.len()]
                .trim_end_matches(['/', '\\'])
                .to_string();
            if let Some(found) = resolve_in_job_with_pass(
                passes,
                std::slice::from_ref(&learned),
                job_dir,
                &hit.filename,
                hit.size,
                require_exact_size,
            )? {
                {
                    let mut learned_roots = self.learned_roots.lock();
                    if !learned_roots.contains(&learned) {
                        learned_roots.push(learned.clone());
                    }
                }
                info!(
                    "slskd's downloads directory is {learned} as Octo sees it; job folders are looked for there too"
                );
                if let Some(concurrency) = base.concurrency() {
                    concurrency.prove();
                }
                return Ok(Some(found));
            }
        }

        let Some(elsewhere) = self.resolve_landed_with_pass(
            base,
            passes,
            &hit.filename,
            hit.size,
            require_exact_size,
            excluded,
        )?
        else {
            return Ok(None);
        };
        if let Some(concurrency) = base.concurrency() {
            concurrency.refuse("slskd put a download outside the folder Octo asked for");
        }
        Ok(Some(elsewhere))
    }

    /// Removes job folders a placed or discarded download left empty, after half an hour so an album
    /// batch between two files is left alone, and any job folder a day old. Only inside Octo's own
    /// slskd job folder; nothing else is touched.
    fn sweep_job_folders_with_pass(
        &self,
        base: &BaseDownloadService,
        passes: Option<&PassSet>,
    ) -> Result<(), GatedFsError> {
        let download_path = base.download_path();
        if download_path.is_empty() {
            return Ok(());
        }
        sweep_job_folders_in_with_pass(passes, &download_path, &self.sweep_backoff)
    }

    /// Drops every song still waiting on one album batch and cancels its transfers.
    async fn abandon_album_batch(&self, job_dir: &str) {
        let waiting: Vec<String> = self
            .prepared
            .lock()
            .iter()
            .filter(|(_, p)| p.job_dir == job_dir)
            .map(|(id, _)| id.clone())
            .collect();
        if waiting.is_empty() {
            return;
        }
        info!(
            "The album folder's peer did not send; {} more songs search on their own",
            waiting.len()
        );
        for id in waiting {
            let Some(dropped) = self.prepared.lock().remove(&id) else {
                continue;
            };
            // The cancel logs its own failure.
            self.slskd
                .cancel_transfer(
                    &dropped.hit.username,
                    &dropped.hit.filename,
                    dropped.transfer_id.as_deref(),
                )
                .await;
        }
    }

    // =========================================================================
    // Soulseek
    // =========================================================================

    async fn excluded_folders(&self) -> Vec<String> {
        if let Some(known) = self.excluded_folders.lock().clone() {
            return known;
        }
        let configured = self.slskd.get_incomplete_directory().await;
        let names = excluded_folder_names(configured.as_deref());
        // Kept only when slskd answered, so a failed read is tried again on the next download
        // instead of settling on the default for the life of the process.
        if configured.is_some() {
            *self.excluded_folders.lock() = Some(names.clone());
        }
        names
    }

    fn resolve_landed_with_pass(
        &self,
        base: &BaseDownloadService,
        passes: Option<&PassSet>,
        remote_filename: &str,
        expected_size: i64,
        require_exact_size: bool,
        excluded: &[String],
    ) -> Result<Option<String>, GatedFsError> {
        let mut roots: Vec<String> = Vec::new();
        let download_path = base.download_path();
        if !download_path.is_empty() {
            roots.push(download_path);
        }
        if !roots.iter().any(|r| r == "/music")
            && passes
                .is_none_or(|p| matches!(p.roots().match_path(Path::new("/music")), RootMatch::Under { .. }))
        {
            roots.push("/music".to_string());
        }
        resolve_local_path_with_pass(
            passes,
            remote_filename,
            expected_size,
            require_exact_size,
            &roots,
            excluded,
        )
    }

    fn rank_candidates(
        &self,
        hits: &[SoulseekFileHit],
        title: &str,
        expected_duration: Option<i32>,
        strict: bool,
        album: Option<&str>,
        artist: Option<&str>,
        scope: Option<&SongScope>,
    ) -> Vec<SoulseekFileHit> {
        let remembers = self.verification.remembers_rejections();
        rank(
            hits,
            &CandidateWant::new(title, expected_duration)
                .strict(strict)
                .album(album)
                .artist(artist)
                .prefer_higher_resolution(self.settings.prefer_higher_resolution),
            &self.settings.preferred_extension,
            self.settings.min_file_size_bytes,
            |h| candidate_allowed(h, Some(&self.rejected_peers), remembers, scope),
        )
    }

    /// A search that found the song only lossy (an MP3 where FLAC is preferred) looks in the
    /// folders those copies sit in: a peer often shares an album in both formats, side by side,
    /// and only one format answered the search (#70). The best few peers are asked for that one
    /// folder, and what they list is ranked exactly like search hits, so title, length, version
    /// and live folder all count, and AcoustID and the spectrum still check the download.
    async fn beside_lossy_copies(
        &self,
        hits: &[SoulseekFileHit],
        routing: &SoulseekRouting,
        scope: &SongScope,
    ) -> anyhow::Result<Vec<SoulseekFileHit>> {
        let wanted = normalize_extension(Some(&self.settings.preferred_extension), "");
        let title = routing.title.clone().unwrap_or_default();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut lossy: Vec<&SoulseekFileHit> = hits
            .iter()
            .filter(|h| !dotnet::eq_ignore_case(&h.extension, &wanted))
            .filter(|h| !folder_of_file(&h.filename).is_empty())
            .filter(|h| filename_plausibly_matches_title(&h.filename, &title, false))
            .filter(|h| duration_plausible(h.length, routing.duration, false))
            .filter(|h| !adds_version(&h.filename, &title, routing.artist.as_deref()))
            .filter(|h| {
                !from_version_folder(
                    &h.filename,
                    &title,
                    routing.album.as_deref(),
                    routing.artist.as_deref(),
                )
            })
            // One per peer folder, the first of each.
            .filter(|h| seen.insert((h.username.clone(), folder_of_file(&h.filename).to_string())))
            .collect();
        lossy.sort_by_key(|h| {
            (
                std::cmp::Reverse(h.has_free_upload_slot == Some(true)),
                h.queue_length.unwrap_or(i32::MAX),
                std::cmp::Reverse(h.upload_speed.unwrap_or(0)),
            )
        });
        lossy.truncate(PEER_FOLDERS_TO_BROWSE);
        if lossy.is_empty() {
            return Ok(Vec::new());
        }

        let mut listed: Vec<SoulseekFileHit> = Vec::new();
        // One at a time: slskd runs one peer operation at a time anyway.
        for hit in &lossy {
            listed.extend(
                self.slskd
                    .browse_folder(hit, folder_of_file(&hit.filename), BROWSE_TIMEOUT)
                    .await?,
            );
        }
        let found = self.rank_candidates(
            &listed,
            &title,
            routing.duration,
            false,
            routing.album.as_deref(),
            routing.artist.as_deref(),
            Some(scope),
        );
        info!(
            "Soulseek: no {} of '{} - {title}' in the search; looked in {} peers' folders beside their lossy copy and found {}",
            dotnet::to_upper_invariant(&wanted),
            routing.artist.as_deref().unwrap_or(""),
            lossy.len(),
            found.len()
        );
        Ok(found)
    }

    /// The song's searches in order, ranked; the first that finds a usable candidate ends them.
    /// `pass_over` is a file already tried (the album folder's copy), never offered again. With
    /// them, the files only the search by title alone returned (see [`title_only_hits`]).
    async fn search_ranked(
        &self,
        base: &BaseDownloadService,
        track_key: &str,
        routing: &SoulseekRouting,
        scope: &SongScope,
        profile: &SearchProfile,
        pass_over: Option<&SoulseekFileHit>,
        ct: &CancellationToken,
    ) -> anyhow::Result<(Vec<SoulseekFileHit>, HashSet<(String, String)>)> {
        let (artist, title) = names(routing);
        let queries = planned_queries(&title, &artist, routing.album.as_deref(), routing.duration);
        let not_passed_over = |h: &SoulseekFileHit| {
            pass_over.is_none_or(|p| h.username != p.username || h.filename != p.filename)
        };
        let mut hits: Vec<SoulseekFileHit> = Vec::new();
        let mut found: Vec<SoulseekFileHit> = Vec::new();
        // Every query's answers, for the folder look below.
        let mut every_hit: Vec<SoulseekFileHit> = Vec::new();
        // One wider search per song at most: each one waits seconds.
        let mut widened = false;
        // Each search's answers, with whether the search named no artist.
        let mut runs: Vec<(bool, Vec<SoulseekFileHit>)> = Vec::new();
        let ranked_of = |hits: &[SoulseekFileHit], strict: bool| -> Vec<SoulseekFileHit> {
            self.rank_candidates(
                hits,
                &title,
                routing.duration,
                strict,
                routing.album.as_deref(),
                routing.artist.as_deref(),
                Some(scope),
            )
            .into_iter()
            .filter(not_passed_over)
            .collect()
        };
        for (index, (query, strict)) in queries.iter().enumerate() {
            let text = query.text();
            if index == 0 {
                info!("Soulseek search-for-star: '{text}'");
            } else {
                info!("Soulseek query returned no usable hits; retrying with '{text}'");
            }
            // Ranked once, on the whole search: slskd hands over a search's answers only when it
            // ends, so there is nothing to stop early on.
            base.log_step(
                track_key,
                acquisition_event_kinds::SEARCH,
                &format!("Searching Soulseek for \"{text}\""),
                None,
            );
            let outcome = self
                .slskd
                .search_with_end(&text, profile, ct)
                .await
                .map_err(client_error)?;
            hits = outcome.hits;
            every_hit.extend(hits.iter().cloned());
            runs.push((query.artist.is_empty(), hits.clone()));
            found = ranked_of(&hits, *strict);
            if found.is_empty() && outcome.hit_limit && !widened {
                // The limit filled before the answers ran out, so the peers still on their way
                // were never heard. The same words once more, wider, before other words.
                widened = true;
                let wider = profile.wider();
                info!(
                    "Soulseek search '{text}' filled its limit with nothing usable; asking again for up to {} files",
                    wider.file_limit
                );
                base.log_step(
                    track_key,
                    acquisition_event_kinds::SEARCH,
                    &format!(
                        "Searching again, wider: {} files filled the limit and none fit",
                        hits.len()
                    ),
                    Some(&format!("Up to {} files this time", wider.file_limit)),
                );
                hits = self
                    .slskd
                    .search_with_end(&text, &wider, ct)
                    .await
                    .map_err(client_error)?
                    .hits;
                every_hit.extend(hits.iter().cloned());
                runs.push((query.artist.is_empty(), hits.clone()));
                found = ranked_of(&hits, *strict);
            }
            if !found.is_empty() {
                break;
            }
        }
        if found.is_empty() && !every_hit.is_empty() {
            base.log_step(
                track_key,
                acquisition_event_kinds::SEARCH,
                &format!(
                    "No {} that fits; looking in the folders beside the other copies",
                    dotnet::to_upper_invariant(&self.settings.preferred_extension)
                ),
                None,
            );
        }
        if found.is_empty() {
            found = self
                .beside_lossy_copies(&every_hit, routing, scope)
                .await?
                .into_iter()
                .filter(not_passed_over)
                .collect();
        }
        let peers = distinct_peers(&every_hit);
        let found_text = if found.is_empty() {
            format!("Nothing that fits among {} files", every_hit.len())
        } else {
            format!(
                "{} {}, best first",
                found.len(),
                if found.len() == 1 {
                    "copy fits"
                } else {
                    "copies fit"
                }
            )
        };
        let copies = found
            .iter()
            .enumerate()
            .map(|(i, h)| soulseek_candidates::of(h, Some(i as i32 + 1), None))
            .collect();
        let found_detail = format!(
            "{} files from {peers} {}",
            every_hit.len(),
            if peers == 1 { "peer" } else { "peers" }
        );
        let provider = base.provider_name().to_string();
        base.track(|t| t.found(&provider, track_key, &found_text, copies, Some(&found_detail)));

        // Logged here, once per song, rather than inside rank_candidates. This is the line that
        // explains a track that used to download and now does not.
        if self.verification.remembers_rejections() {
            let denied = hits
                .iter()
                .filter(|h| {
                    self.rejected_peers
                        .is_denied_for_song(Some(scope), Some(&h.username), Some(&h.filename))
                })
                .count();
            if denied > 0 {
                info!(
                    "Soulseek: {denied} of {} hits for '{artist} - {title}' were downloaded before and \
                     rejected as the wrong recording, so they are skipped. Use Forget rejected peers on \
                     the Download checks page.",
                    hits.len()
                );
            }
        }
        Ok((found, title_only_hits(&runs)))
    }

    /// Remember a peer and file we downloaded and rejected, so rank_candidates never offers it
    /// again. Before this, a rejection was deleted and the fact thrown away: the next star
    /// re-ran the same search, ranked the same peer first for the same reasons, and paid for
    /// the same wrong file again.
    ///
    /// Gated on VerifyDownloads so that with the flag off, which is the default, nothing about
    /// the existing behavior changes, including the memory.
    fn deny_candidate(
        &self,
        hit: &SoulseekFileHit,
        scope: &SongScope,
        routing: &SoulseekRouting,
        reason: &str,
    ) {
        self.deny_candidate_pair(&hit.username, &hit.filename, scope, routing, reason);
    }

    fn deny_candidate_pair(
        &self,
        username: &str,
        filename: &str,
        scope: &SongScope,
        routing: &SoulseekRouting,
        reason: &str,
    ) {
        if !self.verification.remembers_rejections() {
            return;
        }
        let (artist, title) = names(routing);
        self.rejected_peers.deny_for_song(
            scope,
            Some(username),
            Some(filename),
            reason,
            &format!("{artist} - {title}"),
        );
    }

    fn refuse_youtube_video(&self, track_key: &str, routing: &SoulseekRouting, video_id: &str) {
        let (artist, title) = names(routing);
        if let Some(shared) = self.id_registry.peek_song(track_key) {
            shared.lock().refuse_video(video_id);
            self.id_registry.mark_changed_routing(&shared);
        }
        self.id_registry.refuse_video(track_key, video_id);
        self.id_registry.refuse_song_video(&artist, &title, video_id);
    }

    // Lossless FLAC via Soulseek/slskd: walk the top-N peers in quality order,
    // first successful transfer wins.
    async fn download_via_soulseek(
        &self,
        base: &BaseDownloadService,
        routing: &SoulseekRouting,
        download: &mut TrackDownload,
        profile: &SearchProfile,
        ct: &CancellationToken,
    ) -> anyhow::Result<String> {
        let (artist, title) = names(routing);
        let primary_query = planned_queries(&title, &artist, routing.album.as_deref(), routing.duration)[0]
            .0
            .text();
        let provider = base.provider_name().to_string();
        let track_key = download.song.external_id.clone().unwrap_or_default();
        base.track(|t| {
            t.stage(
                &provider,
                &track_key,
                AcquisitionState::Searching,
                Some("Soulseek"),
                None,
            )
        });
        self.sweep_job_folders_with_pass(base, download.passes.as_ref())
            .map_err(GatedFsError::into_anyhow)?;
        // The song every refusal of this walk is remembered for and read by.
        let scope = SongScope::of_routing(
            download.song.external_provider.as_deref().unwrap_or(&provider),
            &track_key,
            routing,
        );

        let mut source_state = take_source_state(download);
        let mut slsk = match source_state.soulseek.take() {
            Some(existing) => existing,
            None => {
                // A download ahead leaves a file an album walk queued to the walk, which keeps the
                // song in the library.
                if download.ahead && self.prepared.lock().contains_key(&track_key) {
                    return Err(AheadBusy.into());
                }
                // A copy picked in Find songs is the only one tried: no search, and no other peer
                // after it. A download ahead leaves the pick to the download it was made for.
                let picked = base
                    .services()
                    .picks
                    .as_ref()
                    .filter(|_| !download.ahead)
                    .and_then(|picks| picks.take(&track_key, SOULSEEK_SOURCE))
                    .and_then(|pick| pick.to_hit());
                let remembers = self.verification.remembers_rejections();
                let song_judged = Judged {
                    title: &title,
                    album: routing.album.as_deref(),
                    duration: routing.duration,
                    settings: &self.settings,
                    rejected: Some(&self.rejected_peers),
                    remembers_rejections: remembers,
                    artist: routing.artist.as_deref(),
                    scope: Some(&scope),
                };
                if let Some(picked) = &picked
                    && let Some(refusal) = soulseek_candidates::pick_refusal(
                        picked,
                        song_judged,
                        download.replacing_path.is_some(),
                    )
                {
                    warn!(
                        "Soulseek: the copy picked for '{artist} - {title}' ({} -> {}) is not fetched: {refusal}",
                        picked.username, picked.filename
                    );
                    base.log_step(
                        &track_key,
                        acquisition_event_kinds::CHECK,
                        "The copy you picked was not fetched",
                        Some(&refusal),
                    );
                    return Err(file_not_found(format!(
                        "The copy you picked was not fetched: {refusal}"
                    )));
                }
                let picked_unmatched = picked
                    .as_ref()
                    .is_some_and(|picked| soulseek_candidates::judge(picked, song_judged).1 >= 2);
                let prepared = if picked.is_none() && !download.ahead {
                    self.prepared.lock().remove(&track_key)
                } else {
                    None
                };
                let searched = prepared.is_none();
                let mut title_only: HashSet<(String, String)> = HashSet::new();
                let mut ranked = match (&picked, &prepared) {
                    (Some(picked), _) => vec![picked.clone()],
                    (None, None) => {
                        let (found, marked) = self
                            .search_ranked(base, &track_key, routing, &scope, profile, None, ct)
                            .await?;
                        title_only = marked;
                        found
                    }
                    (None, Some(p)) => vec![p.hit.clone()],
                };
                if download.flac_only {
                    ranked.retain(|hit| normalize_extension(Some(&hit.extension), &hit.filename) == "flac");
                }
                let ranked_is_prepared = prepared.is_some();

                if ranked.is_empty() {
                    return Err(file_not_found(format!(
                        "No Soulseek {} found for '{artist} - {title}'",
                        dotnet::to_upper_invariant(&self.settings.preferred_extension)
                    )));
                }

                info!(
                    "Soulseek: {} candidate peers for '{primary_query}', trying in order",
                    ranked.len()
                );

                // Read before the first attempt: every resolve in the loop must already know which
                // folder holds slskd's unfinished copies (#69).
                let excluded = self.excluded_folders().await;
                SoulseekResume {
                    picked,
                    picked_unmatched,
                    prepared,
                    searched,
                    prepared_arrived: false,
                    title_only,
                    ranked,
                    ranked_is_prepared,
                    excluded,
                    last_error: None,
                    last_refusal: None,
                    start_announced: false,
                    reserve: None,
                    tried: 0,
                    next_index: 0,
                    pending: None,
                }
            }
        };

        let judged_outcome = download.judged.take();
        download.set_pending_candidate(false);
        if let Some(pending) = slsk.pending.take() {
            if judged_outcome == Some(CandidateJudged::Pass) {
                // Outer-loop judgment confirmed the root is healthy: count this candidate once and
                // advance to the next peer.
                slsk.last_error = Some(pending.error_text);
                slsk.next_index = pending.index + 1;
            } else {
                // Re-entered after a closed or stale root: retry the same candidate from the top.
                slsk.tried = slsk.tried.saturating_sub(1);
                slsk.next_index = pending.index;
            }
        }

        // A heart's or a play's open heard-master rounds, paused while a peer keeps the download
        // in its queue.
        let rounds = gated(download).then(|| (download.acquisition_key.clone(), download.gates.clone()));
        loop {
            while slsk.next_index < slsk.ranked.len() {
                let index = slsk.next_index;
                let hit = slsk.ranked[index].clone();
                let attempt_idx = index + 1;
                if self.denied_for_gates(download, &hit.username, &hit.filename) {
                    info!(
                        "Soulseek attempt {attempt_idx}: {} -> {} was refused for this version before; skipping",
                        hit.username, hit.filename
                    );
                    slsk.next_index = index + 1;
                    continue;
                }
                slsk.tried += 1;
                download.artist_free = slsk
                    .title_only
                    .contains(&(hit.username.clone(), hit.filename.clone()));
                info!(
                    "Soulseek attempt {attempt_idx}/{}: {} -> {} (queue={}, speed={})",
                    slsk.ranked.len(),
                    hit.username,
                    hit.filename,
                    display_option(hit.queue_length),
                    display_option(hit.upload_speed)
                );
                let trying = soulseek_candidates::trying_text(
                    attempt_idx,
                    slsk.ranked.len(),
                    slsk.ranked_is_prepared,
                    slsk.picked.is_some(),
                );
                let why = soulseek_candidates::why_chosen(&hit);
                base.track(|t| {
                    t.trying(
                        &provider,
                        &track_key,
                        soulseek_candidates::of(&hit, Some(attempt_idx as i32), None),
                        &trying,
                        Some(&why),
                    )
                });
                if let Some(ctx) = self.candidate_context(download)
                    && let Some(spec) = &ctx.fix_spec
                {
                    spec.emit_progress(attempt_idx, slsk.ranked.len(), "searching");
                }

                let from_album = slsk.ranked_is_prepared;
                let album_copy = slsk.prepared.as_ref().filter(|_| from_album);
                let job_dir = album_copy.map_or_else(new_job_dir, |p| p.job_dir.clone());
                let mut transfer_id = album_copy.and_then(|p| p.transfer_id.clone());
                let mut batched = from_album;
                let attempt_started_utc = album_copy.map_or_else(Utc::now, |p| p.queued_utc);
                let mut enqueued_here = false;

                if !from_album {
                    let enqueued = or_canceled(ct, async {
                        let batch = self
                            .slskd
                            .enqueue_batch(&hit.username, &[(hit.filename.clone(), hit.size)], &job_dir)
                            .await
                            .map_err(client_error)?;
                        if batch.supported {
                            let Some(id) = batch.transfer_ids.get(&hit.filename) else {
                                anyhow::bail!(
                                    "{}",
                                    batch
                                        .failures
                                        .iter()
                                        .map(|(_, message)| message.as_str())
                                        .find(|m| !m.is_empty())
                                        .unwrap_or("slskd queued nothing")
                                );
                            };
                            Ok(Some(id.clone()))
                        } else {
                            self.slskd
                                .enqueue_download(&hit.username, &hit.filename, hit.size)
                                .await
                                .map_err(client_error)?;
                            Ok(None)
                        }
                    })
                    .await;
                    match enqueued {
                        Ok(Some(id)) => {
                            transfer_id = Some(id);
                            batched = true;
                            enqueued_here = true;
                        }
                        Ok(None) => {
                            enqueued_here = true;
                        }
                        Err(e) => {
                            warn!(
                                "Soulseek enqueue failed for {} ({e}); trying next peer",
                                hit.username
                            );
                            base.log_step(
                                &track_key,
                                acquisition_event_kinds::NOTE,
                                &format!("{} would not take the request", hit.username),
                                user_safe(Some(&e.to_string())).as_deref(),
                            );
                            slsk.last_error = Some(e.to_string());
                            slsk.next_index = index + 1;
                            continue;
                        }
                    }
                }

                base.track(|t| {
                    t.stage(
                        &provider,
                        &track_key,
                        AcquisitionState::Searching,
                        Some("Soulseek"),
                        None,
                    )
                });

                if !download.suppress_notify && !slsk.start_announced {
                    slsk.start_announced = true;
                    base.notifications().notify(NotificationEvent {
                        artist: routing.artist.clone(),
                        title: routing.title.clone(),
                        album: routing.album.clone(),
                        source: Some("Soulseek".into()),
                        format: Some(dotnet::to_upper_invariant(&self.settings.preferred_extension)),
                        size_bytes: Some(hit.size),
                        duration_seconds: routing.duration,
                        ..NotificationEvent::new(NotificationEventType::DownloadStarted)
                    });
                }

                let promised_now = hit.has_free_upload_slot == Some(true) || hit.queue_length == Some(0);
                let first_byte = promised_now.then_some(FIRST_BYTE_WAIT);
                let asked_at = Instant::now();
                let moved = AtomicBool::new(false);
                let waiting_told = AtomicBool::new(false);
                let on_progress = |p: &SoulseekTransferProgress| {
                    if !p.is_moving()
                        && !moved.load(Ordering::Relaxed)
                        && asked_at.elapsed() >= WAITING_NOTE_AFTER
                        && !waiting_told.swap(true, Ordering::Relaxed)
                    {
                        let words = waiting_words(&hit.username, &p.state);
                        base.track(|t| {
                            t.stage(
                                &provider,
                                &track_key,
                                AcquisitionState::Searching,
                                Some("Soulseek"),
                                Some(&words),
                            )
                        });
                        if let Some((key, gates)) = &rounds {
                            self.verification.pause_rounds(key, gates);
                        }
                    }
                    if p.is_moving() {
                        moved.store(true, Ordering::Relaxed);
                        base.track(|t| {
                            t.transfer(
                                &provider,
                                &track_key,
                                p.bytes_transferred,
                                Some(p.size.unwrap_or(hit.size)),
                                p.percent_complete,
                                Some("Soulseek"),
                            )
                        });
                    }
                };
                let waited = self
                    .slskd
                    .wait_for_completion(
                        &hit.username,
                        &hit.filename,
                        Some(self.settings.download_timeout_seconds),
                        first_byte,
                        ct,
                        Some(&on_progress),
                        transfer_id.as_deref(),
                    )
                    .await;
                let (state, wait_error) = match waited {
                    Ok(state) => (Some(state), None),
                    Err(e) => (None, Some(client_error(e))),
                };

                let caller_gave_up = ct.is_cancelled();
                if caller_gave_up {
                    if enqueued_here {
                        self.slskd
                            .cancel_transfer(&hit.username, &hit.filename, transfer_id.as_deref())
                            .await;
                    }
                    if batched {
                        self.abandon_album_batch(&job_dir).await;
                    }
                    if let Some(held) = slsk.reserve.take() {
                        discard_rejected_download_with_pass(
                            download.passes.as_ref(),
                            &held.path,
                            held.started_utc,
                        );
                    }
                    return Err(OperationCanceled.into());
                }

                let max_wait = if state == Some(SoulseekTransferState::Succeeded) {
                    Duration::from_secs(15)
                } else {
                    Duration::from_secs(5)
                };
                let job_roots = if batched {
                    self.job_roots(base).await
                } else {
                    Vec::new()
                };
                let find_own_file = |passes: Option<&PassSet>| -> Result<Option<String>, GatedFsError> {
                    if batched {
                        resolve_in_job_with_pass(
                            passes,
                            &job_roots,
                            &job_dir,
                            &hit.filename,
                            hit.size,
                            caller_gave_up,
                        )
                    } else {
                        self.resolve_landed_with_pass(
                            base,
                            passes,
                            &hit.filename,
                            hit.size,
                            caller_gave_up,
                            &slsk.excluded,
                        )
                    }
                };
                let resolved = retry_resolve_res(
                    || find_own_file(download.passes.as_ref()),
                    max_wait,
                    Duration::from_secs(1),
                    ct,
                )
                .await;
                let mut local_path = match resolved {
                    Ok(path) => path,
                    Err(gated_err) => {
                        if enqueued_here {
                            self.slskd
                                .remove_transfer(&hit.username, &hit.filename, transfer_id.as_deref())
                                .await;
                        }
                        let is_root_file = matches!(gated_err, GatedFsError::RootFile(_));
                        let err = gated_err.into_anyhow();
                        if is_root_file {
                            slsk.pending = Some(PendingSoulseekCandidate {
                                index,
                                error_text: err.to_string(),
                            });
                            download.set_pending_candidate(true);
                        } else {
                            slsk.tried = slsk.tried.saturating_sub(1);
                            slsk.next_index = index;
                        }
                        source_state.soulseek = Some(slsk);
                        store_source_state(download, source_state);
                        return Err(err);
                    }
                };
                if batched && local_path.is_none() && state == Some(SoulseekTransferState::Succeeded) {
                    match self.find_outside_job_with_pass(
                        base,
                        download.passes.as_ref(),
                        &job_dir,
                        &hit,
                        caller_gave_up,
                        &slsk.excluded,
                    ) {
                        Ok(found) => local_path = found,
                        Err(gated_err) => {
                            if enqueued_here {
                                self.slskd
                                    .remove_transfer(&hit.username, &hit.filename, transfer_id.as_deref())
                                    .await;
                            }
                            let is_root_file = matches!(gated_err, GatedFsError::RootFile(_));
                            let err = gated_err.into_anyhow();
                            if is_root_file {
                                slsk.pending = Some(PendingSoulseekCandidate {
                                    index,
                                    error_text: err.to_string(),
                                });
                                download.set_pending_candidate(true);
                            } else {
                                slsk.tried = slsk.tried.saturating_sub(1);
                                slsk.next_index = index;
                            }
                            source_state.soulseek = Some(slsk);
                            store_source_state(download, source_state);
                            return Err(err);
                        }
                    }
                } else if batched
                    && local_path.is_some()
                    && let Some(concurrency) = base.concurrency()
                {
                    concurrency.prove();
                }
                if from_album && local_path.is_some() {
                    slsk.prepared_arrived = true;
                }
                let local_path = local_path.filter(|p| !p.is_empty());
                if let (Some(path), Some(held)) = (&local_path, &slsk.reserve)
                    && same_path(&held.path, path)
                {
                    info!(
                        "Soulseek attempt {attempt_idx} resolved to the copy already held back, not a new file; advancing"
                    );
                    slsk.last_error = Some("the file found is the copy already held back".into());
                    slsk.next_index = index + 1;
                    if caller_gave_up {
                        break;
                    }
                    continue;
                }

                if let Some(mut local_path) = local_path {
                    base.track(|t| t.stage(&provider, &track_key, AcquisitionState::Verifying, None, None));
                    if let Some(ctx) = self.candidate_context(download)
                        && let Some(spec) = &ctx.fix_spec
                    {
                        spec.emit_progress(attempt_idx, slsk.ranked.len(), "checking");
                        if !spec.bad_sha256.is_empty()
                            && let Ok(hash) = sha256_file(Path::new(&local_path)).await
                            && hash.eq_ignore_ascii_case(&spec.bad_sha256)
                        {
                            let rejection = CandidateRejection {
                                reason: "This copy is identical to the file being replaced.".to_string(),
                                sha256: hash,
                                fingerprint_rule: FingerprintRule::HashOnly,
                                issue: spec.issue.as_str().to_string(),
                                record_bad_copy: true,
                            };
                            discard_rejected_download_with_pass(
                                download.passes.as_ref(),
                                &local_path,
                                attempt_started_utc,
                            );
                            self.reject_soulseek_peer(&hit, &scope, routing, &rejection.reason);
                            self.record_candidate_rejection(
                                Some(&ctx),
                                download,
                                &rejection,
                                Some(&hit.username),
                                Some(&hit.filename),
                            );
                            slsk.last_refusal = Some((rejection.reason.clone(), rejection.reason.clone()));
                            slsk.last_error = Some(rejection.reason);
                            slsk.next_index = index + 1;
                            if caller_gave_up {
                                break;
                            }
                            continue;
                        }
                    }

                    let (matches, actual_secs) = downloaded_duration_matches(&local_path, routing.duration);
                    if !matches {
                        let expected = display_option(routing.duration);
                        warn!(
                            "Soulseek attempt {attempt_idx} delivered the wrong recording for '{artist} - {title}': \
                             {actual_secs}s against an expected {expected}s; discarding and advancing"
                        );
                        discard_rejected_download_with_pass(
                            download.passes.as_ref(),
                            &local_path,
                            attempt_started_utc,
                        );
                        self.deny_candidate(
                            &hit,
                            &scope,
                            routing,
                            &format!("delivered {actual_secs}s for a {expected}s track"),
                        );
                        base.log_step(
                            &track_key,
                            acquisition_event_kinds::CHECK,
                            &format!(
                                "Wrong length: {} for a {} song",
                                soulseek_candidates::length_text(actual_secs),
                                soulseek_candidates::length_text(routing.duration.unwrap_or(0))
                            ),
                            Some("Thrown away; the peer will not be asked for it again"),
                        );
                        slsk.last_error = Some(format!(
                            "peer delivered a {actual_secs}s file for a {expected}s track"
                        ));
                        slsk.next_index = index + 1;
                        continue;
                    }

                    if let Some(damage) = self.damaged_audio(download, &local_path, actual_secs).await {
                        warn!(
                            "Soulseek attempt {attempt_idx} delivered damaged audio for '{artist} - {title}' \
                             ({damage}); discarding and advancing"
                        );
                        discard_rejected_download_with_pass(
                            download.passes.as_ref(),
                            &local_path,
                            attempt_started_utc,
                        );
                        self.deny_candidate(&hit, &scope, routing, "delivered damaged audio");
                        base.log_step(
                            &track_key,
                            acquisition_event_kinds::CHECK,
                            "The file's audio is damaged",
                            Some("Thrown away; another copy is tried"),
                        );
                        slsk.last_error = Some("the peer delivered a file with damaged audio".into());
                        slsk.next_index = index + 1;
                        continue;
                    }

                    let length_known = routing.duration.is_some_and(|s| s > 0) && actual_secs > 0;
                    let mut judged = self
                        .judge_file(base, routing, download, &local_path, None, length_known)
                        .await;
                    if matches!(judged, FileJudged::Refuse { .. }) {
                        let still_there = match file_exists_with_pass(download.passes.as_ref(), &local_path) {
                            Ok(exists) => exists,
                            Err(gated_err) => {
                                let is_root_file = matches!(gated_err, GatedFsError::RootFile(_));
                                let err = gated_err.into_anyhow();
                                if is_root_file {
                                    slsk.pending = Some(PendingSoulseekCandidate {
                                        index,
                                        error_text: err.to_string(),
                                    });
                                    download.set_pending_candidate(true);
                                } else {
                                    slsk.tried = slsk.tried.saturating_sub(1);
                                    slsk.next_index = index;
                                }
                                source_state.soulseek = Some(slsk);
                                store_source_state(download, source_state);
                                return Err(err);
                            }
                        };
                        if !still_there {
                            match find_own_file(download.passes.as_ref()) {
                                Ok(Some(moved_to)) => {
                                    local_path = moved_to;
                                    judged = self
                                        .judge_file(base, routing, download, &local_path, None, length_known)
                                        .await;
                                }
                                Ok(None) => {}
                                Err(gated_err) => {
                                    let is_root_file = matches!(gated_err, GatedFsError::RootFile(_));
                                    let err = gated_err.into_anyhow();
                                    if is_root_file {
                                        slsk.pending = Some(PendingSoulseekCandidate {
                                            index,
                                            error_text: err.to_string(),
                                        });
                                        download.set_pending_candidate(true);
                                    } else {
                                        slsk.tried = slsk.tried.saturating_sub(1);
                                        slsk.next_index = index;
                                    }
                                    source_state.soulseek = Some(slsk);
                                    store_source_state(download, source_state);
                                    return Err(err);
                                }
                            }
                        }
                    }
                    let verdict = match judged {
                        FileJudged::Keep(verdict) => verdict,
                        FileJudged::GateError(err) => {
                            if err.downcast_ref::<RootFileError>().is_some() {
                                slsk.pending = Some(PendingSoulseekCandidate {
                                    index,
                                    error_text: err.to_string(),
                                });
                                download.set_pending_candidate(true);
                            } else {
                                slsk.tried = slsk.tried.saturating_sub(1);
                                slsk.next_index = index;
                            }
                            source_state.soulseek = Some(slsk);
                            store_source_state(download, source_state);
                            return Err(err);
                        }
                        FileJudged::Hold(mut held) => {
                            info!(
                                "Soulseek attempt {attempt_idx} for '{artist} - {title}' waits: {}",
                                held.line
                            );
                            if let Some(kept) = &slsk.reserve {
                                discard_rejected_download_with_pass(
                                    download.passes.as_ref(),
                                    &kept.path,
                                    kept.started_utc,
                                );
                            }
                            for file in held.files.clone() {
                                held = held.with_origin(HeldFileOrigin::soulseek(
                                    file,
                                    hit.username.clone(),
                                    hit.filename.clone(),
                                ));
                            }
                            return Err(held
                                .with_progress(download.hold_refusals, download.mornye_refused)
                                .into());
                        }
                        FileJudged::NotProven(why) => {
                            info!(
                                "Soulseek attempt {attempt_idx} for the play of '{artist} - {title}' is not kept: {why}"
                            );
                            discard_rejected_download_with_pass(
                                download.passes.as_ref(),
                                &local_path,
                                attempt_started_utc,
                            );
                            if let Some(kept) = &slsk.reserve {
                                discard_rejected_download_with_pass(
                                    download.passes.as_ref(),
                                    &kept.path,
                                    kept.started_utc,
                                );
                            }
                            return Err(not_proven());
                        }
                        FileJudged::Refuse {
                            reason,
                            shared,
                            verdict,
                            refused,
                        } => {
                            let still_there =
                                match file_exists_with_pass(download.passes.as_ref(), &local_path) {
                                    Ok(exists) => exists,
                                    Err(gated_err) => {
                                        let is_root_file = matches!(gated_err, GatedFsError::RootFile(_));
                                        let err = gated_err.into_anyhow();
                                        if is_root_file {
                                            slsk.pending = Some(PendingSoulseekCandidate {
                                                index,
                                                error_text: err.to_string(),
                                            });
                                            download.set_pending_candidate(true);
                                        } else {
                                            slsk.tried = slsk.tried.saturating_sub(1);
                                            slsk.next_index = index;
                                        }
                                        source_state.soulseek = Some(slsk);
                                        store_source_state(download, source_state);
                                        return Err(err);
                                    }
                                };
                            if !still_there {
                                warn!(
                                    "Soulseek attempt {attempt_idx}: {local_path} disappeared while it was being identified; \
                                     advancing without blaming {}",
                                    hit.username
                                );
                                slsk.last_error = Some(
                                    "the downloaded file disappeared while it was being identified".into(),
                                );
                                slsk.next_index = index + 1;
                                if caller_gave_up {
                                    break;
                                }
                                continue;
                            }
                            discard_rejected_download_with_pass(
                                download.passes.as_ref(),
                                &local_path,
                                attempt_started_utc,
                            );
                            if shared || is_keyless_refusal(&verdict) {
                                self.deny_candidate(&hit, &scope, routing, &reason);
                            }
                            if !shared {
                                self.deny_for_gates(
                                    download,
                                    &refused,
                                    &hit.username,
                                    &hit.filename,
                                    &reason,
                                );
                                if is_keyless_refusal(&verdict) && !soulseek_gate::gated(download) {
                                    for r in &refused {
                                        self.rejected_peers.deny_for_heart(
                                            &track_key,
                                            r,
                                            Some(&hit.username),
                                            Some(&hit.filename),
                                            &reason,
                                        );
                                    }
                                }
                            }
                            if shared && verdict.verdict == VerificationVerdict::Mismatch {
                                warn!(
                                    "Soulseek attempt {attempt_idx} delivered {} for a request of '{artist} - {title}' \
                                     (AcoustID score {}); discarding, remembering the peer and advancing",
                                    verdict.describe(),
                                    percent(verdict.score)
                                );
                                base.log_step_heard(
                                    &track_key,
                                    acquisition_event_kinds::CHECK,
                                    &mismatch_text(&verdict),
                                    Some(
                                        if verdict.kind.is_some_and(|kind| kind != RecordingKind::Studio) {
                                            "Not the take asked for; thrown away"
                                        } else {
                                            "Not the song asked for; thrown away"
                                        },
                                    ),
                                    verdict.heard(),
                                );
                                let identified =
                                    format!("AcoustID identified the file as {}", verdict.describe());
                                if !verdict.deny_reason.is_empty() {
                                    slsk.last_refusal =
                                        Some((identified.clone(), verdict.deny_reason.clone()));
                                }
                                slsk.last_error = Some(identified);
                            } else {
                                warn!(
                                    "Soulseek attempt {attempt_idx} for '{artist} - {title}' is not kept: {reason}; advancing"
                                );
                                let refused = format!("the file {reason}");
                                slsk.last_refusal = Some((refused.clone(), reason));
                                slsk.last_error = Some(refused);
                            }
                            slsk.next_index = index + 1;
                            continue;
                        }
                    };

                    if let CandidateCheckOutcome::Reject(rejection) = self
                        .evaluate_downloaded_candidate(
                            routing,
                            download,
                            &local_path,
                            Some(&hit.filename),
                            &verdict,
                            actual_secs,
                        )
                        .await
                    {
                        warn!(
                            "Soulseek attempt {attempt_idx} for '{artist} - {title}' failed candidate gate: {}; advancing",
                            rejection.reason
                        );
                        discard_rejected_download_with_pass(
                            download.passes.as_ref(),
                            &local_path,
                            attempt_started_utc,
                        );
                        if rejection.record_bad_copy {
                            self.reject_soulseek_peer(&hit, &scope, routing, &rejection.reason);
                        }
                        let ctx = self.candidate_context(download);
                        self.record_candidate_rejection(
                            ctx.as_ref(),
                            download,
                            &rejection,
                            Some(&hit.username),
                            Some(&hit.filename),
                        );
                        slsk.last_refusal = Some((rejection.reason.clone(), rejection.reason.clone()));
                        slsk.last_error = Some(rejection.reason);
                        slsk.next_index = index + 1;
                        if caller_gave_up {
                            break;
                        }
                        continue;
                    }

                    let spectrum = self
                        .verification
                        .check_lossless(&local_path, routing.artist.as_deref(), routing.title.as_deref())
                        .await;
                    if spectrum.is_likely_lossy() {
                        match weigh_transcode(
                            slsk.reserve.as_ref().map(|r| r.path.as_str()),
                            slsk.reserve.as_ref().and_then(|r| r.spectrum.cutoff_hz),
                            &local_path,
                            spectrum.cutoff_hz,
                        ) {
                            ReserveChoice::AlreadyHeld => {
                                info!(
                                    "Soulseek attempt {attempt_idx} resolved to the copy already held back; advancing"
                                );
                            }
                            ReserveChoice::Hold => {
                                if let Some(held) = &slsk.reserve {
                                    discard_rejected_download_with_pass(
                                        download.passes.as_ref(),
                                        &held.path,
                                        held.started_utc,
                                    );
                                }
                                slsk.reserve = Some(TranscodedReserve {
                                    path: local_path.clone(),
                                    hit: hit.clone(),
                                    attempt: attempt_idx,
                                    verdict,
                                    spectrum: spectrum.clone(),
                                    started_utc: attempt_started_utc,
                                });
                            }
                            ReserveChoice::DiscardNew => {
                                discard_rejected_download_with_pass(
                                    download.passes.as_ref(),
                                    &local_path,
                                    attempt_started_utc,
                                );
                            }
                        }

                        warn!(
                            "Soulseek attempt {attempt_idx} for '{artist} - {title}' is {}; {}",
                            spectrum.describe(),
                            if caller_gave_up {
                                "the caller has left, so no other copy is tried"
                            } else {
                                "holding it back and trying the next lossless copy"
                            }
                        );
                        slsk.last_error = Some(format!("the file is {}", spectrum.describe()));
                        base.log_step(
                            &track_key,
                            acquisition_event_kinds::CHECK,
                            "Looks made from a lossy file",
                            Some(&format!(
                                "{}; held back while another copy is tried",
                                spectrum.describe()
                            )),
                        );
                        slsk.next_index = index + 1;
                        if caller_gave_up {
                            break;
                        }
                        continue;
                    }

                    let still_matches = match file_matches_with_pass(
                        download.passes.as_ref(),
                        &local_path,
                        hit.size,
                        caller_gave_up,
                    ) {
                        Ok(ok) => ok,
                        Err(gated_err) => {
                            let is_root_file = matches!(gated_err, GatedFsError::RootFile(_));
                            let err = gated_err.into_anyhow();
                            if is_root_file {
                                slsk.pending = Some(PendingSoulseekCandidate {
                                    index,
                                    error_text: err.to_string(),
                                });
                                download.set_pending_candidate(true);
                            } else {
                                slsk.tried = slsk.tried.saturating_sub(1);
                                slsk.next_index = index;
                            }
                            source_state.soulseek = Some(slsk);
                            store_source_state(download, source_state);
                            return Err(err);
                        }
                    };
                    if !still_matches {
                        let found_again = match find_own_file(download.passes.as_ref()) {
                            Ok(found) => found,
                            Err(gated_err) => {
                                let is_root_file = matches!(gated_err, GatedFsError::RootFile(_));
                                let err = gated_err.into_anyhow();
                                if is_root_file {
                                    slsk.pending = Some(PendingSoulseekCandidate {
                                        index,
                                        error_text: err.to_string(),
                                    });
                                    download.set_pending_candidate(true);
                                } else {
                                    slsk.tried = slsk.tried.saturating_sub(1);
                                    slsk.next_index = index;
                                }
                                source_state.soulseek = Some(slsk);
                                store_source_state(download, source_state);
                                return Err(err);
                            }
                        };
                        let Some(found_again) = found_again else {
                            warn!(
                                "Soulseek attempt {attempt_idx}: {local_path} is gone since it was checked; advancing"
                            );
                            slsk.last_error =
                                Some("the downloaded file disappeared before it could be kept".into());
                            slsk.next_index = index + 1;
                            if caller_gave_up {
                                break;
                            }
                            continue;
                        };
                        local_path = found_again;
                    }

                    if let Some(held) = &slsk.reserve
                        && !same_path(&held.path, &local_path)
                    {
                        info!(
                            "Soulseek attempt {attempt_idx} is a genuine copy; it replaces the transcoded one from attempt {}",
                            held.attempt
                        );
                        discard_rejected_download_with_pass(
                            download.passes.as_ref(),
                            &held.path,
                            held.started_utc,
                        );
                    }

                    info!(
                        "Soulseek download complete (attempt {attempt_idx}, slskd state={}{}): {local_path}",
                        state.map_or_else(|| "interrupted".to_string(), |s| format!("{s:?}")),
                        if caller_gave_up {
                            ", caller had already left"
                        } else {
                            ""
                        }
                    );
                    base.log_step_heard(
                        &track_key,
                        acquisition_event_kinds::CHECK,
                        "Passed the checks",
                        Some(&checks_passed_text(
                            &verdict,
                            !spectrum.is_likely_lossy() && self.settings.detect_transcodes,
                            slsk.picked_unmatched,
                        )),
                        verdict.heard(),
                    );
                    store_source_state(download, source_state);
                    return Ok(accept(&mut download.song, local_path, &hit, verdict, None));
                }

                if let Some(wait_error) = wait_error {
                    if caller_gave_up {
                        if slsk.reserve.is_some() {
                            break;
                        }
                        return Err(wait_error);
                    }
                    warn!("Soulseek attempt {attempt_idx} wait failed ({wait_error}); advancing");
                    base.log_step(
                        &track_key,
                        acquisition_event_kinds::NOTE,
                        &format!("{} did not send it", hit.username),
                        user_safe(Some(&wait_error.to_string())).as_deref(),
                    );
                    slsk.last_error = Some(wait_error.to_string());
                    slsk.next_index = index + 1;
                    continue;
                }

                let state_text = state.map(|s| format!("{s:?}")).unwrap_or_default();
                info!(
                    "Soulseek attempt {attempt_idx} failed (state={state_text}, no file on disk), advancing"
                );
                let silent = !moved.load(Ordering::Relaxed)
                    && first_byte.is_some_and(|wait| asked_at.elapsed() >= wait);
                if silent {
                    let words = format!("{} never started sending, so Octo moved on", hit.username);
                    base.track(|t| {
                        t.stage(
                            &provider,
                            &track_key,
                            AcquisitionState::Searching,
                            Some("Soulseek"),
                            Some(&words),
                        )
                    });
                    slsk.last_error = Some("the peer never started sending".into());
                    slsk.next_index = index + 1;
                    continue;
                }
                base.log_step(
                    &track_key,
                    acquisition_event_kinds::NOTE,
                    &format!("{} did not send it", hit.username),
                    state
                        .map(|s| {
                            format!(
                                "The transfer ended as {}",
                                dotnet::to_lower_invariant(&format!("{s:?}"))
                            )
                        })
                        .as_deref(),
                );
                slsk.last_error = Some(format!(
                    "transfer ended in state {state_text} with no resulting file"
                ));
                slsk.next_index = index + 1;
            }

            if slsk.searched || ct.is_cancelled() {
                break;
            }
            let album_copy = slsk
                .prepared
                .as_ref()
                .expect("a song not searched yet has a prepared file");
            if !slsk.prepared_arrived {
                self.abandon_album_batch(&album_copy.job_dir).await;
            }
            slsk.searched = true;
            let (found, marked) = self
                .search_ranked(
                    base,
                    &track_key,
                    routing,
                    &scope,
                    profile,
                    Some(&album_copy.hit),
                    ct,
                )
                .await?;
            slsk.ranked = found;
            slsk.title_only = marked;
            slsk.ranked_is_prepared = false;
            slsk.next_index = 0;
            if slsk.ranked.is_empty() {
                break;
            }
            info!(
                "Soulseek: the album folder's copy of '{artist} - {title}' did not work out; {} other peers to try",
                slsk.ranked.len()
            );
        }

        if ct.is_cancelled() {
            if let Some(held) = slsk.reserve.take() {
                discard_rejected_download_with_pass(download.passes.as_ref(), &held.path, held.started_utc);
            }
            return Err(OperationCanceled.into());
        }

        if let Some(kept) = slsk.reserve.take() {
            let kept_exists = match file_exists_with_pass(download.passes.as_ref(), &kept.path) {
                Ok(exists) => exists,
                Err(gated_err) => {
                    slsk.reserve = Some(kept);
                    source_state.soulseek = Some(slsk);
                    store_source_state(download, source_state);
                    return Err(gated_err.into_anyhow());
                }
            };
            if kept_exists {
                warn!(
                    "Soulseek: no genuine lossless copy of '{artist} - {title}' among {} candidates; keeping attempt {} \
                     from {}, which is {}: {}",
                    slsk.ranked.len(),
                    kept.attempt,
                    kept.hit.username,
                    kept.spectrum.describe(),
                    kept.path
                );
                base.log_step(
                    &track_key,
                    acquisition_event_kinds::CHECK,
                    &format!("Keeping the copy from {}", kept.hit.username),
                    Some(&format!(
                        "No genuine lossless copy was found; this one is {}",
                        kept.spectrum.describe()
                    )),
                );
                let estimate = kept.spectrum.estimate.clone();
                store_source_state(download, source_state);
                return Ok(accept(
                    &mut download.song,
                    kept.path,
                    &kept.hit,
                    kept.verdict,
                    estimate,
                ));
            }
            warn!(
                "Soulseek: the copy held back from attempt {} is no longer at {}",
                kept.attempt, kept.path
            );
            slsk.last_error = Some("the copy held back is no longer on disk".into());
        }

        store_source_state(download, source_state);
        let refused = slsk
            .last_refusal
            .filter(|(error, _)| slsk.last_error.as_deref() == Some(error.as_str()))
            .map(|(_, reason)| reason);
        let lead = match (refused, slsk.tried) {
            (Some(reason), 1) => format!("The Soulseek copy of '{artist} - {title}' {reason}"),
            (Some(reason), _) => {
                format!(
                    "All {} Soulseek copies of '{artist} - {title}' failed; the last one {reason}",
                    slsk.tried
                )
            }
            (None, _) => format!(
                "All {} Soulseek peer attempts failed for '{artist} - {title}'",
                slsk.tried
            ),
        };
        anyhow::bail!(
            "{lead}. Last error: {}. \
             If slskd shows these transfers as Completed, slskd's downloads directory is not the directory Octo watches ({}); \
             set SLSKD_DOWNLOADS_DIR=/music on the slskd container (see issue #17).",
            slsk.last_error.unwrap_or_default(),
            base.download_path()
        )
    }
}

/// The checks a kept file passed, in words, with AcoustID's numbers when it answered. Without
/// AcoustID's word, the file's name and length are what stand behind it, except for a copy
/// someone picked whose name or folder did not match the song: then it is their pick, and the
/// log says so rather than claim a check that never passed. A file kept on its ISRC says so.
pub fn checks_passed_text(
    verdict: &VerificationResult,
    really_lossless: bool,
    picked_unmatched: bool,
) -> String {
    let said = verdict.acoust_id_text();
    let acoust_id = if verdict.verdict == VerificationVerdict::Confirmed {
        said.unwrap_or_else(|| "AcoustID: the same recording".to_string())
    } else {
        let said = said.unwrap_or_else(|| "AcoustID could not say".to_string());
        if verdict.evidence.as_deref().is_some_and(|e| !e.is_empty()) {
            said
        } else if picked_unmatched {
            format!("{said}, and its name or folder did not fit the song: kept because you picked it")
        } else {
            format!("{said}, so the name and length decide")
        }
    };
    let mut parts = vec!["the right length".to_string(), acoust_id];
    if really_lossless {
        parts.push("the spectrum: really lossless".to_string());
    }
    parts.join("; ")
}

/// The line for a file AcoustID named as another recording, with how sure it was.
pub fn mismatch_text(verdict: &VerificationResult) -> String {
    verdict
        .acoust_id_text()
        .unwrap_or_else(|| format!("AcoustID says this is {}", verdict.describe()))
}

/// The words with their first letter upper-cased, for a line of their own.
fn sentence(words: &str) -> String {
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// How many peers a list of files comes from, any case.
pub fn distinct_peers(hits: &[SoulseekFileHit]) -> usize {
    let mut seen: Vec<String> = Vec::new();
    for hit in hits {
        let key = dotnet::ordinal_ignore_case_key(&hit.username);
        if !seen.contains(&key) {
            seen.push(key);
        }
    }
    seen.len()
}

/// What Find songs got from Soulseek: every file, the ones the download would try in order, and
/// the searches run.
#[derive(Debug, Clone, Default)]
pub struct SoulseekFind {
    pub hits: Vec<SoulseekFileHit>,
    pub ranked: Vec<SoulseekFileHit>,
    pub queries: Vec<String>,
}

impl SoulseekDownloadService {
    /// Find songs: every file the song's searches turn up, and the ones the download would try,
    /// in its order. The same searches a download runs, stopping at the first that finds a copy
    /// that fits; nothing is downloaded.
    pub async fn find_copies(
        &self,
        artist: &str,
        title: &str,
        album: Option<&str>,
        duration: Option<i32>,
        scope: Option<&SongScope>,
        ct: &CancellationToken,
    ) -> anyhow::Result<SoulseekFind> {
        let mut all: Vec<SoulseekFileHit> = Vec::new();
        let mut asked: Vec<String> = Vec::new();
        let mut ranked: Vec<SoulseekFileHit> = Vec::new();
        let profile = SearchProfile::interactive(&self.settings);
        let mut widened = false;
        for (query, strict) in planned_queries(title, artist, album, duration) {
            let text = query.text();
            asked.push(text.clone());
            let outcome = self
                .slskd
                .search_with_end(&text, &profile, ct)
                .await
                .map_err(client_error)?;
            all.extend(outcome.hits.iter().cloned());
            ranked = self.rank_candidates(&outcome.hits, title, duration, strict, album, Some(artist), scope);
            if ranked.is_empty() && outcome.hit_limit && !widened {
                // As a download does: once, wider, when the limit filled with nothing usable.
                widened = true;
                let hits = self
                    .slskd
                    .search_with_end(&text, &profile.wider(), ct)
                    .await
                    .map_err(client_error)?
                    .hits;
                all.extend(hits.iter().cloned());
                ranked = self.rank_candidates(&hits, title, duration, strict, album, Some(artist), scope);
            }
            if !ranked.is_empty() {
                break;
            }
        }
        // GroupBy(Username, Filename).First(), in order.
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let distinct = all
            .into_iter()
            .filter(|h| seen.insert((h.username.clone(), h.filename.clone())))
            .collect();
        Ok(SoulseekFind {
            hits: distinct,
            ranked,
            queries: asked,
        })
    }

    /// What take a file already in the library is, by its audio: the studio take, a live take,
    /// an instrumental. None when fingerprinting is off or nothing was decided. A link to the song
    /// one person's submissions make still says which take the file is. Its lookup is work nobody
    /// waits on, so it never goes ahead of a heart's.
    pub async fn take_of_file(&self, path: &str, artist: &str, title: &str) -> Option<RecordingKind> {
        if !self.verification.is_fingerprinting_enabled() {
            return None;
        }
        let verdict = AcoustIdRateLimiter::with_class(
            LookupClass::Bulk,
            self.verification
                .verify_in_background(path, Some(artist), Some(title)),
        )
        .await;
        take_of(&verdict)
    }

    /// The rejected-peer list Find songs judges copies against.
    pub fn rejected_peers(&self) -> &Arc<RejectedPeerRegistry> {
        &self.rejected_peers
    }

    /// Whether downloads remember a rejected peer's file (`RemembersRejections`).
    pub fn remembers_rejections(&self) -> bool {
        self.verification.remembers_rejections()
    }

    /// The Soulseek settings the downloads run with.
    pub fn soulseek_settings(&self) -> &SoulseekSettings {
        &self.settings
    }
}

impl SoulseekDownloadService {
    /// A play judged inside its own acquisition (Wait for lossless) gets its own gate when the
    /// download has none for its asker yet, whatever gates of others' joined it: built from what
    /// they heard of the song, which is held under a run of its own from before the gate is built
    /// (the returned hold, kept until the download returns) so no sweep or cap takes it meanwhile.
    /// False when nothing at all can prove a copy for the download: no gate could be built for the
    /// play and it carries no other.
    pub(crate) async fn own_play_gate(
        &self,
        download: &mut TrackDownload,
    ) -> (bool, Option<crate::services::prefetch::heard_samples::RunHold>) {
        use octo_core::fingerprint::heart_gate::AcquisitionOrigin;
        if download.origin != Some(AcquisitionOrigin::Play) || !self.verification.heart_ready() {
            return (true, None);
        }
        let user = download.requested_by.first().cloned().unwrap_or_default();
        let has_own = download.gates.iter().any(|gate| {
            gate.origin == AcquisitionOrigin::Play
                && octo_core::common::dotnet::eq_ignore_case(gate.user.trim(), user.trim())
        });
        if has_own {
            return (true, None);
        }
        let external_id = download.track_id.clone();
        let heard = Some(user.trim())
            .filter(|user| !user.is_empty())
            .and_then(|user| self.id_registry.heard_by(&external_id, user));
        let held = match (&heard, self.verification.heard_samples()) {
            (Some(record), Some(samples)) => {
                let song = crate::services::common::HeldAcquisition {
                    kind: crate::services::common::HeldKind::Track,
                    provider: self.provider_name().to_string(),
                    external_id: external_id.clone(),
                    ..Default::default()
                };
                samples.hold_for_run(&song.base_key(), &[(user.trim(), record)], true)
            }
            _ => None,
        };
        let built = self
            .verification
            .build_heart_gate(
                self.provider_name(),
                &external_id,
                &user,
                AcquisitionOrigin::Play,
                heard,
                &mut Default::default(),
            )
            .await;
        match built {
            crate::services::fingerprint::download_verification_service::GateBuild::Ready(gate)
                if !self.verification.has_api_key() || gate.r.as_ref().is_some_and(|r| !r.ids.is_empty()) =>
            {
                download.gates.push(gate);
                (true, held)
            }
            _ => (!download.gates.is_empty(), held),
        }
    }

    /// The first of a resumed hold's files that is still there and passes the checks a fresh
    /// download's file meets (a heart's or a play's by its askers' own gates); each one that fails
    /// is thrown away. A file Lidarr brought meets the check every Lidarr file meets, its labels
    /// read as the hold carried them from delivery, never from the tags Lidarr wrote. None when
    /// none is left; an error when one holds again, still in the hold path with the labels of the
    /// files waiting with it, or when Lidarr's own check refused the file of a download from
    /// Lidarr, which is the end of that download as it is in time.
    async fn take_held_file(
        &self,
        base: &BaseDownloadService,
        routing: &SoulseekRouting,
        download: &mut TrackDownload,
    ) -> anyhow::Result<Option<String>> {
        const MAX_HELD_REFUSALS: u32 = 5;
        let held = std::mem::take(&mut download.held_files);
        let lidarr = std::mem::take(&mut download.held_lidarr);
        let origins = std::mem::take(&mut download.held_origins);
        if held.is_empty() {
            return Ok(None);
        }
        let provider = base.provider_name().to_string();
        let track_key = download.song.external_id.clone().unwrap_or_default();
        let scope = SongScope::of_routing(&provider, &track_key, routing);
        // The files that wait on with a hold, with the labels and origins of every file kept in
        // `again.files` (including the current re-held file as well as `rest`).
        let waiting_on =
            |mut again: AcquisitionHeld, rest: Vec<String>, refusals: u32, mornye_refused: bool| {
                again.files.extend(rest);
                for file in &lidarr {
                    if again.files.contains(&file.path)
                        && !again.lidarr.iter().any(|known| known.path == file.path)
                    {
                        again.lidarr.push(file.clone());
                    }
                }
                for origin in &origins {
                    if again.files.contains(&origin.path)
                        && !again.origins.iter().any(|known| known.path == origin.path)
                    {
                        again.origins.push(origin.clone());
                    }
                }
                again.with_progress(refusals, mornye_refused)
            };
        let length_known = routing.duration.is_some_and(|s| s > 0);
        let mut refused_by_lidarr = None;
        // Each held file judged by its folder's token. One that cannot be told (its folder unreachable: a share not
        // mounted, a dead mount) holds the download again with every file, label, and origin, nothing thrown away
        // or searched for; the holds park until the folder is back.
        let judged = crate::services::common::folder_token::shared()
            .judge_known_async(held.clone())
            .await;
        if judged.contains(&crate::services::common::folder_token::FileState::CannotTell) {
            return Err(AcquisitionHeld {
                waiting_for: octo_core::fingerprint::heart_gate::WaitingFor::SoundUnread,
                line: crate::services::common::soulseek_hold_store::FOLDER_LINE.to_string(),
                files: held,
                lidarr,
                users: Vec::new(),
                origins,
                hold_refusals: download.hold_refusals,
                mornye_refused: download.mornye_refused,
            }
            .into());
        }
        let mut left = held
            .into_iter()
            .zip(judged)
            .filter(|(_, state)| *state == crate::services::common::folder_token::FileState::Present)
            .map(|(file, _)| file);
        // Other people of the hold judge the same files on their own requests: a file this download
        // does not take stays held for them.
        let for_others = download.held_for_others;
        while let Some(file) = left.next() {
            if let Some(brought) = lidarr.iter().find(|known| known.path == file) {
                let refused_to = for_others.then_some(file.as_str());
                match self
                    .check_lidarr_file(base, routing, download, &file, brought.labels(), refused_to)
                    .await
                {
                    Ok(verdict) => {
                        info!("Resumed with Lidarr's held file: {file}");
                        download.fetched_from = Some("Lidarr".to_string());
                        verdict.apply_tags_to(&mut download.song);
                        download.song.verification = Some(Box::new(verdict));
                        if !for_others {
                            for other in left {
                                let _ = remove_file_with_pass(download.passes.as_ref(), &other);
                            }
                        }
                        return Ok(Some(file));
                    }
                    Err(e) if is_gate_fs_error(&e) => return Err(e),
                    Err(e) => match e.downcast::<AcquisitionHeld>() {
                        Ok(again) => {
                            return Err(waiting_on(
                                again,
                                left.collect(),
                                download.hold_refusals,
                                download.mornye_refused,
                            )
                            .into());
                        }
                        Err(e) => {
                            info!(
                                "Lidarr's held file of '{}' failed its checks again ({e}); thrown away: {file}",
                                download.song.title
                            );
                            refused_by_lidarr = Some(e);
                            continue;
                        }
                    },
                }
            }
            match self
                .judge_file(base, routing, download, &file, None, length_known)
                .await
            {
                FileJudged::Keep(verdict) => {
                    info!("Resumed with its held file: {file}");
                    if let Some(origin) = origins.iter().find(|origin| origin.path == file) {
                        soulseek_gate::apply_held_origin(download, origin);
                    }
                    verdict.apply_tags_to(&mut download.song);
                    download.song.verification = Some(Box::new(verdict));
                    if !for_others {
                        for other in left {
                            let _ = remove_file_with_pass(download.passes.as_ref(), &other);
                        }
                    }
                    return Ok(Some(file));
                }
                FileJudged::GateError(err) => return Err(err),
                FileJudged::Hold(again) => {
                    // Still waiting: the rest wait with it.
                    return Err(waiting_on(
                        again,
                        left.collect(),
                        download.hold_refusals,
                        download.mornye_refused,
                    )
                    .into());
                }
                FileJudged::NotProven(why) => {
                    if download.held_for_others {
                        info!(
                            "A held file of '{}' is not this download's; it stays held for the others: {file}",
                            download.song.title
                        );
                    } else {
                        info!(
                            "A held file of '{}' failed its checks again ({why}); thrown away: {file}",
                            download.song.title
                        );
                        let _ = remove_file_with_pass(download.passes.as_ref(), &file);
                    }
                    if let Some(origin) = origins.iter().find(|origin| origin.path == file)
                        && origin.source == "mornye"
                    {
                        download.mornye_refused = true;
                        download.held_progress.mark_mornye_refused();
                    }
                    download.hold_refusals = download.hold_refusals.saturating_add(1);
                    download.held_progress.record_refusals(download.hold_refusals);
                    if download.hold_refusals >= MAX_HELD_REFUSALS {
                        if !for_others {
                            for other in left {
                                let _ = remove_file_with_pass(download.passes.as_ref(), &other);
                            }
                        }
                        return Err(HoldRefusalLimit {
                            message: format!(
                                "Stopped retrying '{}' after {} held copies failed verification ({why})",
                                download.song.title, download.hold_refusals
                            ),
                        }
                        .into());
                    }
                }
                FileJudged::Refuse {
                    reason,
                    shared,
                    verdict,
                    refused,
                } => {
                    if download.held_for_others {
                        info!(
                            "A held file of '{}' is not this download's; it stays held for the others: {file}",
                            download.song.title
                        );
                    } else {
                        info!(
                            "A held file of '{}' failed its checks again ({reason}); thrown away: {file}",
                            download.song.title
                        );
                        let _ = remove_file_with_pass(download.passes.as_ref(), &file);
                    }
                    if let Some(origin) = origins.iter().find(|origin| origin.path == file) {
                        match origin.source.as_str() {
                            "soulseek" => {
                                if let (Some(peer), Some(filename)) =
                                    (origin.peer.as_deref(), origin.candidate.as_deref())
                                {
                                    if shared || is_keyless_refusal(&verdict) {
                                        self.deny_candidate_pair(peer, filename, &scope, routing, &reason);
                                    }
                                    if !shared {
                                        self.deny_for_gates(download, &refused, peer, filename, &reason);
                                        if is_keyless_refusal(&verdict) && !soulseek_gate::gated(download) {
                                            for r in &refused {
                                                self.rejected_peers.deny_for_heart(
                                                    &track_key,
                                                    r,
                                                    Some(peer),
                                                    Some(filename),
                                                    &reason,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            "youtube" => {
                                if let Some(video_id) = origin.candidate.as_deref() {
                                    if shared || is_keyless_refusal(&verdict) {
                                        self.refuse_youtube_video(&track_key, routing, video_id);
                                    }
                                    if !shared {
                                        self.deny_for_gates(
                                            download,
                                            &refused,
                                            YOUTUBE_PEER,
                                            video_id,
                                            &reason,
                                        );
                                        if is_keyless_refusal(&verdict) && !soulseek_gate::gated(download) {
                                            for r in &refused {
                                                self.rejected_peers.deny_for_heart(
                                                    &track_key,
                                                    r,
                                                    Some(YOUTUBE_PEER),
                                                    Some(video_id),
                                                    &reason,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            "mornye" => {
                                download.mornye_refused = true;
                                download.held_progress.mark_mornye_refused();
                            }
                            _ => {}
                        }
                    }
                    download.hold_refusals = download.hold_refusals.saturating_add(1);
                    download.held_progress.record_refusals(download.hold_refusals);
                    if download.hold_refusals >= MAX_HELD_REFUSALS {
                        if !for_others {
                            for other in left {
                                let _ = remove_file_with_pass(download.passes.as_ref(), &other);
                            }
                        }
                        return Err(HoldRefusalLimit {
                            message: format!(
                                "Stopped retrying '{}' after {} held copies failed verification ({reason})",
                                download.song.title, download.hold_refusals
                            ),
                        }
                        .into());
                    }
                }
            }
        }
        // Lidarr is not searched again for a download its own copy failed.
        if download.source_override == Some(DownloadSource::Lidarr)
            && let Some(refused) = refused_by_lidarr
        {
            return Err(refused);
        }
        Ok(None)
    }
}

/// Records the ids of a confirmed match, and its name too when tagging from MusicBrainz is on.
/// Reads and writes the Song, never the routing. It reaches the tagger and the placement because
/// the base passes ONE Song through the download, the identification, placement and tagging.
///
/// Also writes down who delivered the file. It is the only chance: after the transfer ends
/// nothing else in Octo remembers, and "Wrong song" needs it to blacklist the peer rather than
/// re-rolling the same search.
fn accept(
    song: &mut Song,
    path: String,
    source: &SoulseekFileHit,
    verdict: VerificationResult,
    transcoded_from: Option<String>,
) -> String {
    verdict.apply_tags_to(song);
    song.verification = Some(Box::new(verdict));
    song.source_peer = Some(source.username.clone());
    song.source_file = Some(source.filename.clone());
    song.transcoded_from = transcoded_from;
    path
}

/// The catalog's ids of the albums named `album` the song was played or listed from, the most
/// recent play first, then the most recent listing, then the album its routing was made from.
fn listed_album_ids_of(routing: &SoulseekRouting, album: &str) -> Vec<String> {
    let album_key = SongIdentity::key(album);
    let mut contexts: Vec<_> = routing
        .contexts
        .iter()
        .filter(|c| {
            c.album
                .as_deref()
                .is_some_and(|name| SongIdentity::key(name) == album_key)
        })
        .collect();
    contexts.sort_by_key(|c| std::cmp::Reverse((c.played_at, c.listed_at)));
    let mut ids: Vec<String> = Vec::new();
    for id in contexts
        .iter()
        .map(|c| c.catalog_album_id.as_str())
        .chain(routing.external_album_id.as_deref())
    {
        let id = id.trim();
        if !id.is_empty() && !ids.iter().any(|known| known == id) {
            ids.push(id.to_string());
        }
    }
    ids
}

/// The song's routing as a download checks its files against it: the mint length set aside for
/// the download's one expectation (none when nothing vouches for one). A snapshot only, never
/// written back.
fn checked_snapshot(routing: &SharedRouting, download: &TrackDownload) -> SoulseekRouting {
    SoulseekRouting {
        duration: crate::services::common::expected_length::as_i32(&download.expected_seconds),
        ..routing.snapshot()
    }
}

/// The videos a download's gates heard, each once, in the gates' order.
fn heard_videos(download: &TrackDownload) -> Vec<String> {
    let mut heard: Vec<String> = Vec::new();
    for video in download
        .gates
        .iter()
        .filter_map(|gate| gate.heard.as_ref())
        .filter_map(|record| record.source.video_id())
    {
        if !heard.iter().any(|known| known == video) {
            heard.push(video.to_string());
        }
    }
    heard
}

/// The first video a YouTube download of a song whose takes mark videos tries before any pick: a
/// video a gate heard (what a person heard is kept, marked or not), else the pin when no take marks
/// it. A video in `skip`, or one `denied` for the download's gates, is never it.
fn first_with_takes(
    heard: &[String],
    pinned: Option<&str>,
    takes: &TakeMarks,
    skip: &[String],
    denied: impl Fn(&str) -> bool,
) -> Option<String> {
    let open = |video: &str| !video.is_empty() && !skip.iter().any(|v| v == video) && !denied(video);
    heard.iter().find(|video| open(video)).cloned().or_else(|| {
        pinned
            .filter(|video| open(video) && !takes.marks(video))
            .map(str::to_string)
    })
}

impl SoulseekDownloadService {
    /// The song's own pick for a routing with no video ([`VideoPicker::pick`] with
    /// [`Pin::Adopt`]): a video pinned meanwhile is adopted and is what plays. A video refused for
    /// the song is never taken.
    async fn pick_video(&self, external_id: &str, routing: &SharedRouting) -> Option<String> {
        // The play's own pick, registered so a settle of this song joins it; a settle's pick
        // running meanwhile meets this one in the adopting write. Keyed by the id the song is
        // registered under, as settle keys its own.
        let registered = self
            .id_registry
            .row_facts_raw(external_id)
            .map_or_else(|| external_id.to_string(), |raw| raw.id);
        let flight = self.pick_flights.get().map(|flights| flights.play(&registered));
        let picked = self
            .picker()
            .pick(external_id, routing, Pin::Adopt, Lane::Interactive, &[])
            .await;
        if let Some(flight) = flight {
            flight.land(crate::services::you_tube::stream_size_warmer::FlightEnd::of(
                &picked,
            ));
        }
        match picked {
            VideoPick::Picked(hit) => Some(hit.video_id),
            VideoPick::None | VideoPick::Busy => None,
        }
    }

    /// What a play that found no stream from the web comes to while the shim's last rate-limited
    /// answer's wait runs ([`YouTubeResolver::rate_limited_for`]): blocked when that answer said
    /// YouTube blocks the shim ([`YouTubeResolver::web_blocked`]), else rate limited with the wait
    /// left. Nothing playable when no such wait runs.
    fn unplayable(&self) -> DirectStream {
        if self.youtube.web_blocked() {
            return DirectStream::Blocked;
        }
        match self.youtube.rate_limited_for() {
            Some(retry_after) => DirectStream::RateLimited { retry_after },
            None => DirectStream::Unplayable,
        }
    }

    /// The video a play starts on would not open. When YouTube says it is gone (a person's choice
    /// at once, Octo's own pin once confirmed), the song's own pick is found and opened in its
    /// place, for this very request ([`VideoPicker::after_dead`]). When an auto-pin fails with
    /// HTTP 410 before background confirmation finishes, this immediately falls back inline to a
    /// working alternate via [`VideoPicker::pick_fallback`] without mutating the stored pin. None
    /// otherwise, and for requests that cannot safely switch videos.
    async fn after_dead_pick(
        &self,
        external_id: &str,
        routing: &SharedRouting,
        video: &str,
        can_mutate: bool,
        can_fallback: bool,
        gone: bool,
        range_header: Option<&str>,
    ) -> Option<(String, ShimStream)> {
        const MAX_DEAD_FALLBACKS: usize = 2;

        if !can_fallback {
            return None;
        }
        let mut tried = vec![video.to_string()];
        let mut last_gone = gone;
        if can_mutate
            && let Some(found) = self.picker().after_dead(external_id, routing, video).await
            && !tried.iter().any(|v| v == &found)
        {
            match self.youtube.try_open_stream_at(&found, range_header).await {
                Ok(opened) => return Some((found, opened)),
                Err(refused)
                    if refused.busy || self.youtube.rate_limited_for().is_some() || !refused.gone =>
                {
                    return None;
                }
                Err(_) => {
                    tried.push(found.clone());
                    last_gone = true;
                    let _ = self.picker().after_dead(external_id, routing, &found).await;
                }
            }
        }
        if !last_gone || self.youtube.rate_limited_for().is_some() {
            return None;
        }
        for _ in 0..MAX_DEAD_FALLBACKS {
            if self.youtube.rate_limited_for().is_some() {
                return None;
            }
            let candidate = match self.picker().pick_fallback(external_id, routing, &tried).await {
                VideoPick::Picked(hit) if !tried.iter().any(|v| v == &hit.video_id) => hit.video_id,
                _ => return None,
            };
            match self.youtube.try_open_stream_at(&candidate, range_header).await {
                Ok(opened) => return Some((candidate, opened)),
                Err(refused)
                    if refused.busy || self.youtube.rate_limited_for().is_some() || !refused.gone =>
                {
                    return None;
                }
                Err(_) => {
                    tried.push(candidate);
                }
            }
        }
        None
    }

    /// The answer of an opened shim stream: its true size kept for the song's video, a whole copy
    /// started for a player that reads in pieces, and the format when the song is pinned to the
    /// video that played. The response owns the shim's connection: dropping the stream closes it.
    fn answer_opened(
        &self,
        external_id: &str,
        routing: &SharedRouting,
        r: &SoulseekRouting,
        video_id: String,
        opened: ShimStream,
        range_header: Option<&str>,
    ) -> DirectStreamInfo {
        // The bytes on their way are the last word on the size, and the shim's own word on the
        // length of this video (for the format it streams) is a stream length.
        let size = played_size(
            opened.status_code,
            opened.content_length,
            opened.content_range.as_deref(),
        );
        // A listed length (the shim named no stream length) stays a listed one, with no format.
        let streamed = opened.seconds_from == Some(SecondsFrom::Stream);
        if size.is_some() || opened.seconds.is_some() {
            self.id_registry.remember_stream(
                external_id,
                &video_id,
                &StreamFacts {
                    size,
                    size_confirmed: size.is_some(),
                    seconds: opened.seconds,
                    seconds_from: opened.seconds_from,
                    seconds_itag: opened
                        .itag
                        .clone()
                        .filter(|_| streamed && opened.seconds.is_some()),
                    ..Default::default()
                },
            );
        }

        info!(
            "YouTube preview '{} - {}' (vid={video_id}, status={}, {} bytes{})",
            r.artist.as_deref().unwrap_or(""),
            r.title.as_deref().unwrap_or(""),
            opened.status_code,
            opened.content_length.map(|l| l.to_string()).unwrap_or_default(),
            opened
                .content_range
                .as_deref()
                .map(|range| format!(", range={range}"))
                .unwrap_or_default()
        );

        // A player that reads the preview in pieces (a probe of its first bytes, or a range past
        // its start) gets a whole copy made once, and its next pieces come from there.
        if let Some(copies) = &self.preview_copies
            && copy_after(opened.status_code, range_header)
        {
            let total = played_size(
                opened.status_code,
                opened.content_length,
                opened.content_range.as_deref(),
            );
            copies.start(&video_id, total);
        }

        // The format is the pinned video's, when the song is pinned to the video that played.
        let itag = {
            let now = routing.snapshot();
            now.you_tube_id
                .as_deref()
                .filter(|pinned| *pinned == video_id)
                .and(now.stream_itag.as_deref())
                .and_then(|itag| itag.trim().parse::<u32>().ok())
        };
        DirectStreamInfo {
            audio_stream: Box::pin(opened.response.bytes_stream().map_err(std::io::Error::other)),
            content_type: opened.content_type,
            content_length: opened.content_length,
            quality: Some("youtube-m4a".to_string()),
            status_code: opened.status_code,
            content_range: opened.content_range,
            video_id: Some(video_id),
            itag,
            // Only the stream's own length confirms a play's binding.
            seconds: opened.seconds.filter(|_| streamed),
        }
    }

    /// A player's answer: its body counted as streaming while it is sent, the play bound to the
    /// answer's video when it starts here (`binds`, for a 200 or 206), the video's whole size kept
    /// on the play's binding, and the binding marked finished once a body reached the file's last
    /// byte. A look at the song, and Octo's own reads, get the answer as it is.
    fn bound_answer(
        &self,
        external_id: &str,
        play: Option<&StreamPlay>,
        binds: bool,
        info: DirectStreamInfo,
    ) -> DirectStreamInfo {
        let Some(play) = play.filter(|play| !play.peeks()) else {
            return info;
        };
        let Some(video) = info.video_id.clone() else {
            return info;
        };
        let live = self.id_registry.live_play(external_id, play);
        if binds && matches!(info.status_code, 200 | 206) {
            self.id_registry.bind_play(external_id, play, &video);
        }
        if let Some(size) = played_size(
            info.status_code,
            info.content_length,
            info.content_range.as_deref(),
        ) {
            self.id_registry.confirm_play_size(external_id, play, size);
        }
        if let Some(seconds) = info.seconds {
            self.id_registry.confirm_play_seconds(external_id, play, seconds);
        }
        let finish = reaches_end(info.status_code, info.content_range.as_deref()).then(|| {
            let registry = Arc::clone(&self.id_registry);
            let (id, play) = (external_id.to_string(), play.clone());
            Box::new(move || registry.finish_play(&id, &play)) as Box<dyn FnOnce() + Send>
        });
        DirectStreamInfo {
            audio_stream: bound_body(info.audio_stream, live, finish),
            ..info
        }
    }
}

/// Whether an answer's body ends at the file's last byte: a whole file, or a range that runs to
/// its end.
fn reaches_end(status: u16, content_range: Option<&str>) -> bool {
    match status {
        200 => true,
        206 => content_range
            .and_then(|range| range.trim().strip_prefix("bytes "))
            .and_then(|spec| spec.split_once('/'))
            .and_then(|(span, total)| {
                let end = span.split_once('-')?.1.trim().parse::<u64>().ok()?;
                let total = total.trim().parse::<u64>().ok()?;
                Some(end + 1 == total)
            })
            .unwrap_or(false),
        _ => false,
    }
}

/// `body`, counted as streaming by `live` until it is dropped, calling `finish` once it ended
/// with no error.
fn bound_body(body: AudioStream, live: LiveGuard, finish: Option<Box<dyn FnOnce() + Send>>) -> AudioStream {
    use futures::StreamExt;
    let failed = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&failed);
    let end = futures::stream::once(async move {
        let _live = live;
        if !seen.load(Ordering::SeqCst)
            && let Some(finish) = finish
        {
            finish();
        }
        None::<std::io::Result<bytes::Bytes>>
    })
    .filter_map(futures::future::ready);
    Box::pin(
        body.inspect(move |item| {
            if item.is_err() {
                failed.store(true, Ordering::SeqCst);
            }
        })
        .chain(end),
    )
}

#[async_trait]
impl DownloadBackend for SoulseekDownloadService {
    fn provider_name(&self) -> &str {
        SoulseekMetadataService::PROVIDER_NAME
    }

    async fn is_available(&self, _base: &BaseDownloadService) -> bool {
        self.slskd.is_reachable().await
    }

    async fn settle_clips(
        &self,
        external_id: &str,
        gates: &mut [octo_core::fingerprint::heart_gate::HeartGate],
    ) {
        if self.verification.has_api_key() {
            return;
        }
        self.verification.fill_clips(external_id, gates).await;
    }

    // Octo's album ids ARE the external id, so this is identity plus a kind check that
    // stops a song or artist id being walked as if it were an album.
    fn extract_external_id_from_album_id(&self, album_id: &str) -> Option<String> {
        self.id_registry
            .lookup(album_id)
            .filter(|routing| routing.lock().kind == RoutingKind::Album)
            .map(|_| album_id.to_string())
    }

    /// Restore an album track's routing if the registry evicted it mid-download.
    /// The fields here MUST match what SoulseekMetadataService's get_album registered
    /// (YouTubeId left None, the Song's own Duration) or this hashes to a different id and
    /// fails to restore anything. Routings are mutated in place elsewhere, so rebuild from
    /// the Song, which still carries the values used at registration time.
    fn ensure_routing_registered(&self, track: &Song) {
        let Some(external_id) = track.external_id.as_deref().filter(|id| !id.is_empty()) else {
            return;
        };
        if self.id_registry.lookup(external_id).is_some() {
            return;
        }

        let id = self.id_registry.register(SoulseekRouting {
            kind: RoutingKind::Song,
            artist: Some(track.artist.clone()),
            title: Some(track.title.clone()),
            album: Some(track.album.clone()),
            duration: track.duration,
            track: track.track,
            disc_number: track.disc_number,
            total_tracks: track.total_tracks,
            isrc: track.isrc.clone(),
            ..Default::default()
        });
        // The catalog song's own length (an album listing's track), never its mint length.
        self.id_registry
            .remember_catalog(&id, track.catalog_seconds, CatalogSource::Deezer);
    }

    fn listed_album_ids(&self, external_id: &str, album: &str) -> Vec<String> {
        self.routing_for(external_id)
            .map(|routing| listed_album_ids_of(&routing.snapshot(), album))
            .unwrap_or_default()
    }

    // =========================================================================
    // Streaming path (every play of an unowned radio track)
    // =========================================================================
    async fn get_direct_stream(
        &self,
        _base: &BaseDownloadService,
        external_provider: &str,
        external_id: &str,
        range_header: Option<&str>,
        play: Option<&StreamPlay>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<DirectStream> {
        if cancellation_token.is_cancelled() {
            return Ok(DirectStream::Unplayable);
        }
        if !dotnet::eq_ignore_case(external_provider, SoulseekMetadataService::PROVIDER_NAME) {
            return Ok(DirectStream::Unplayable);
        }

        let Some(routing) = self.routing_for(external_id) else {
            return Ok(DirectStream::Unplayable);
        };

        // What the request is to its play. Octo's own reads (no play) start one only from the
        // first byte, as before, and are never bound.
        let binding = play.and_then(|play| self.id_registry.bound_play(external_id, play));
        let decision = match play {
            Some(play) => play_start(play, range_header, binding.as_ref()),
            None if starts_at_first_byte(range_header) => PlayStart::Start { switch: true },
            None => PlayStart::Continue,
        };
        // A device that sends no token and starts the song while a body of its own play streams
        // is two devices the server cannot tell apart: it is served that play's video and starts
        // nothing.
        let shared = match (play, decision) {
            (Some(play), PlayStart::Start { .. }) => self.id_registry.live_binding(external_id, play),
            _ => None,
        };
        let held = match decision {
            PlayStart::Continue | PlayStart::Peek => binding,
            PlayStart::Start { .. } => shared.clone(),
        };
        let switches = matches!(decision, PlayStart::Start { switch: true }) && shared.is_none();
        let starts = matches!(decision, PlayStart::Start { .. }) && shared.is_none();

        // A chosen version is taken at a play's start from the first byte, at a look at the song,
        // and by a song with no video yet; a video the current ranking prefers only at a play's
        // start from the first byte. A play already bound keeps its video either way, so no player
        // is ever given bytes of two videos.
        let unpinned = !routing.lock().has_you_tube();
        let left = self.picker().apply_start(
            &routing,
            switches || decision == PlayStart::Peek || unpinned,
            switches,
        );
        if let Some(copies) = &self.preview_copies {
            for video in &left {
                copies.drop_copy_background(video);
            }
        }
        if starts && play.is_some() {
            self.id_registry.note_play(external_id);
            // A play of a pin a take marks: the recheck looks for the song's row.
            self.id_registry.recheck_if_marked(external_id);
        }

        let r = routing.snapshot();
        let video_id = match &held {
            Some(bound) => Some(bound.video.clone()),
            None => match r
                .you_tube_id
                .clone()
                .filter(|v| !v.is_empty() && !r.refuses_video(v))
            {
                Some(video) => Some(video),
                None => tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => return Ok(DirectStream::Unplayable),
                    picked = self.pick_video(external_id, &routing) => picked,
                },
            },
        };
        let Some(video_id) = video_id else {
            return Ok(self.unplayable());
        };
        if cancellation_token.is_cancelled() {
            return Ok(DirectStream::Unplayable);
        }

        // A whole copy answers on its own, as long as it is the size the play knows its video to be.
        let confirmed = match &held {
            Some(bound) => bound.size,
            None => self
                .id_registry
                .stream_facts(external_id)
                .filter(|facts| facts.size_confirmed)
                .and_then(|facts| facts.size),
        };
        let copy = match &self.preview_copies {
            Some(copies) => tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => return Ok(DirectStream::Unplayable),
                served = copies.serve(&video_id, range_header, confirmed) => served,
            },
            None => None,
        };
        let info = match copy {
            Some(copy) => copy,
            None => {
                let opened = tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => return Ok(DirectStream::Unplayable),
                    opened = self.youtube.try_open_stream_at(&video_id, range_header) => opened,
                };
                let can_mutate = held.is_none() && switches;
                let head_peek = decision == PlayStart::Peek
                    && held.is_none()
                    && play.is_some_and(|p| p.method.eq_ignore_ascii_case("HEAD"));
                let opened = match opened {
                    Ok(opened) => Some((video_id.clone(), opened)),
                    Err(refused) if refused.busy || self.youtube.rate_limited_for().is_some() => None,
                    Err(refused) => tokio::select! {
                        biased;
                        _ = cancellation_token.cancelled() => return Ok(DirectStream::Unplayable),
                        fallback = self.after_dead_pick(
                            external_id,
                            &routing,
                            &video_id,
                            can_mutate,
                            can_mutate || head_peek,
                            refused.gone,
                            range_header,
                        ) => fallback,
                    },
                };
                let Some((video_id, opened)) = opened else {
                    warn!("yt-dlp shim failed to open stream for vid={video_id}");
                    return Ok(self.unplayable());
                };
                self.answer_opened(external_id, &routing, &r, video_id, opened, range_header)
            }
        };
        Ok(DirectStream::Opened(self.bound_answer(
            external_id,
            play,
            starts,
            info,
        )))
    }

    async fn judge_ahead(
        &self,
        _base: &BaseDownloadService,
        download: &mut TrackDownload,
        path: &str,
        identity: HeardSource,
    ) -> bool {
        self.judge_ahead_copy(download, path, identity).await
    }

    async fn judge_ahead_joiners(&self, download: &TrackDownload, path: &str, identity: HeardSource) {
        self.judge_joiners(download, path, Some(identity), LabelSource::TheFile)
            .await;
    }

    async fn owned_passes(&self, path: &str, gate: &octo_core::fingerprint::heart_gate::HeartGate) -> bool {
        use crate::services::common::heart_acquisition_coordinator::HeartGates;
        self.verification.heart_ready()
            && HeartGates::owned_passes(self.verification.as_ref(), path, gate).await
    }

    async fn judge_landed(
        &self,
        base: &BaseDownloadService,
        download: &mut TrackDownload,
        path: &str,
    ) -> Option<bool> {
        self.judge_landed_file(base, download, path).await
    }

    fn offered_import(&self, external_id: &str) -> Option<String> {
        self.lidarr_imports
            .as_ref()
            .and_then(|handoff| handoff.offered_path(external_id))
    }

    // =========================================================================
    // Permanent download path (a star, or a play while in Permanent mode)
    // =========================================================================
    async fn download_track(
        &self,
        base: &BaseDownloadService,
        download: &mut TrackDownload,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<String> {
        let external_id = download.song.external_id.clone().unwrap_or_default();
        let routing = self
            .routing_for(&external_id)
            .filter(|routing| routing.lock().has_artist_title());
        let Some(routing) = routing else {
            return Err(InvalidOperationException(format!(
                "Cannot download '{} - {}': missing artist/title in external id",
                download.song.artist, download.song.title
            ))
            .into());
        };
        // A person's keep lands a file its hold kept, as it is, or else only the audio they heard
        // (YouTube's own copy of it): nothing is searched for.
        if download.keep_anyway {
            match self.keep_held_file(base, download).await {
                soulseek_gate::KeptHeld::File(path) => return Ok(path),
                // Its files' folder cannot be read now: the keep holds again with them, waiting for it.
                soulseek_gate::KeptHeld::CannotTell => {
                    return Err(AcquisitionHeld {
                        waiting_for: octo_core::fingerprint::heart_gate::WaitingFor::SoundUnread,
                        line: crate::services::common::soulseek_hold_store::FOLDER_LINE.to_string(),
                        files: std::mem::take(&mut download.held_files),
                        lidarr: std::mem::take(&mut download.held_lidarr),
                        users: Vec::new(),
                        origins: std::mem::take(&mut download.held_origins),
                        hold_refusals: download.hold_refusals,
                        mornye_refused: download.mornye_refused,
                    }
                    .into());
                }
                soulseek_gate::KeptHeld::NoneLeft => {}
            }
            if download.source_override != Some(DownloadSource::YouTube) {
                anyhow::bail!("Nothing this download held is left to keep");
            }
        }
        // A resumed hold brings back the files it held: the first still there that passes the
        // checks is the download, before any source is asked.
        let held_track = download.origin
            == Some(octo_core::fingerprint::heart_gate::AcquisitionOrigin::AlbumHeart)
            && !download.held_files.is_empty();
        if let Some(path) = self
            .take_held_file(base, &checked_snapshot(&routing, download), download)
            .await?
        {
            return Ok(path);
        }
        // A hearted album's held track is checked by its own held files alone: nothing else is
        // fetched for it.
        if held_track {
            anyhow::bail!("The held copy of this album track is not its recording");
        }
        // A play judged inside its own acquisition (Wait for lossless, queued with no gate of its
        // own) gets its gate now, what its asker heard held until the download returns; one with
        // nothing to prove anything by, and no other gate, is not proven at once.
        let (proven_somehow, _heard) = self.own_play_gate(download).await;
        if !proven_somehow {
            info!("The play of {external_id} has nothing to prove its copy by; it keeps none");
            self.id_registry.set_not_provable(&external_id, true);
            return Err(not_proven());
        }
        let profile = if download.upgrade_search {
            SearchProfile::upgrade(&self.settings)
        } else {
            SearchProfile::interactive(&self.settings)
        };

        // Only ever asked for by name: a library action's replacement. DownloadSource set to
        // Lidarr means hearts go to Lidarr, and every other download still uses Soulseek below.
        if download.source_override == Some(DownloadSource::Lidarr) {
            let snapshot = checked_snapshot(&routing, download);
            let lossless_only = download.upgrade_search;
            return self
                .download_via_lidarr(base, &snapshot, download, lossless_only, cancellation_token)
                .await;
        }

        // DownloadOnStar decides WHETHER to download; DownloadSource decides FROM WHERE.
        let source = download
            .source_override
            .unwrap_or(base.subsonic_settings().download_source);
        // Soulseek switched off, and SpotiFLAC too: the combined source is YouTube alone, and
        // Soulseek alone has nothing to try. With SpotiFLAC on, it stands in for Soulseek.
        let lossless = self.slskd.is_on() || self.spotiflac_on().is_some();
        let source = match source {
            DownloadSource::SoulseekThenYouTube if !lossless => DownloadSource::YouTube,
            DownloadSource::SoulseekThenYouTube
                if matches!(
                    self.id_registry.pick_for(&checked_snapshot(&routing, download)),
                    PickState::Imported
                ) && is_fan_edit_title(&download.song.title) =>
            {
                DownloadSource::YouTube
            }
            DownloadSource::YouTube => DownloadSource::YouTube,
            _ if !lossless => {
                return Err(
                    InvalidOperationException(super::soulseek_client::SOULSEEK_OFF.to_string()).into(),
                );
            }
            source => source,
        };
        // Whether the file this download keeps is a lossless one (no YouTube fallback).
        let mut lossless = source != DownloadSource::YouTube;
        let fetched = match source {
            DownloadSource::YouTube => {
                self.you_tube_boxed(base, &routing, download, true, cancellation_token)
                    .await
            }
            DownloadSource::SoulseekThenYouTube => {
                // If an earlier attempt already exhausted lossless and hit a retryable Stale/
                // NeedsGate exit inside YouTube (for example, during staging sweep), resume
                // directly at YouTube without re-running Soulseek/Mornye or double-notifying.
                let lossless_already_exhausted = download
                    .source_state
                    .as_ref()
                    .and_then(|s| s.downcast_ref::<SourceTransferState>())
                    .is_some_and(|s| s.lossless_exhausted);
                if lossless_already_exhausted {
                    lossless = false;
                    self.you_tube_boxed(base, &routing, download, false, cancellation_token)
                        .await
                } else {
                    // The filter matters: a canceled token means nobody is waiting for this any more,
                    // so falling back would start a second download only to have it throw on the same
                    // token.
                    let snapshot = checked_snapshot(&routing, download);
                    match self
                        .lossless_boxed(base, &snapshot, download, &profile, cancellation_token)
                        .await
                    {
                        Ok(path) => Ok(path),
                        // A file that waits in the hold path, a play nothing proved, or a gated
                        // filesystem failure on the root is no reason to fetch YouTube's copy.
                        Err(e)
                            if !cancellation_token.is_cancelled()
                                && !is_gate_fs_error(&e)
                                && e.downcast_ref::<AcquisitionHeld>().is_none()
                                && e.downcast_ref::<crate::services::common::PlayOutcome>().is_none() =>
                        {
                            let format = base.settings().current().subsonic.you_tube_download_format;
                            warn!(
                                "Lossless download failed ({e}); falling back to YouTube ({})",
                                format.label()
                            );
                            if !download.suppress_notify {
                                let why = match crate::services::spotiflac::mornye_waited(&e) {
                                    Some(wait) if self.slskd.is_on() => format!(
                                        "Soulseek brought no FLAC and Mornye could not pass its check for {}",
                                        octo_core::spotiflac::check::names_list(wait.pause.shared())
                                    ),
                                    _ => e.to_string(),
                                };
                                base.notifications().notify(NotificationEvent {
                                    artist: snapshot.artist.clone(),
                                    title: snapshot.title.clone(),
                                    album: snapshot.album.clone(),
                                    source: Some("YouTube".into()),
                                    format: Some(format.label().into()),
                                    detail: Some(why),
                                    ..NotificationEvent::new(NotificationEventType::LosslessFallback)
                                });
                            }
                            let mut state = take_source_state(download);
                            state.soulseek = None;
                            state.spotiflac = None;
                            state.first_lossless_exhausted = None;
                            state.lossless_exhausted = true;
                            store_source_state(download, state);
                            // announce_start false: the fallback event above already announces
                            // YouTube's copy, and one gesture should never ping twice.
                            lossless = false;
                            self.you_tube_boxed(base, &routing, download, false, cancellation_token)
                                .await
                        }
                        Err(e) => Err(e),
                    }
                }
            }
            _ => {
                let snapshot = checked_snapshot(&routing, download);
                self.lossless_boxed(base, &snapshot, download, &profile, cancellation_token)
                    .await
            }
        };
        // A play's download that no gate passed resolves "not proven", so a play waiting on it
        // serves its stand-in.
        let plays_only = gated(download)
            && download
                .gates
                .iter()
                .all(|gate| gate.origin == octo_core::fingerprint::heart_gate::AcquisitionOrigin::Play);
        match fetched {
            Err(e)
                if plays_only
                    && !is_gate_fs_error(&e)
                    && e.downcast_ref::<OperationCanceled>().is_none()
                    && e.downcast_ref::<AcquisitionHeld>().is_none() =>
            {
                info!("The play of {external_id} keeps no copy: {e}");
                self.id_registry.set_not_provable(&external_id, true);
                Err(not_proven())
            }
            Ok(path) if plays_only && lossless => {
                // A play's gate accepted a proven lossless file: it serves the song again.
                self.id_registry.set_not_provable(&external_id, false);
                Ok(path)
            }
            other => other,
        }
    }

    /// One search for the whole album, and the one peer folder that covers most of it queued in one
    /// batch into one job folder. Each covered track then takes its file without a search. Nothing
    /// is prepared (the walk is song by song, as before) when album folders are off, the source has
    /// no Soulseek in it, slskd is not logged in, there are fewer than three tracks, too few lengths
    /// are known, no folder covers half the album, or slskd takes no batches.
    async fn prepare_album(
        &self,
        base: &BaseDownloadService,
        album: &Album,
        tracks: &[Song],
        source: Option<DownloadSource>,
        cancellation_token: &CancellationToken,
    ) -> Vec<String> {
        let none = Vec::new();
        let settings = base.current_soulseek_settings();
        if !settings.album_folders || tracks.len() < 3 || !self.slskd.is_on() {
            return none;
        }
        if !matches!(
            source.unwrap_or(base.subsonic_settings().download_source),
            DownloadSource::Soulseek | DownloadSource::SoulseekThenYouTube
        ) {
            return none;
        }
        if let Some(link) = &self.soulseek_link
            && link.read(false).await.map(|r| r.link) == Some(SoulseekLinkState::NotLoggedIn)
        {
            return none;
        }
        let Some(text) = album_search_text(Some(&album.artist), Some(&album.title)) else {
            return none;
        };

        let wanted: Vec<AlbumTrack> = tracks
            .iter()
            .filter(|t| {
                t.external_id.as_deref().is_some_and(|id| !id.is_empty()) && !dotnet::is_blank(&t.title)
            })
            .map(|t| {
                AlbumTrack::new(
                    t.external_id.clone().unwrap_or_default(),
                    t.title.clone(),
                    t.duration,
                    t.track,
                )
            })
            .collect();
        info!("Soulseek album search: '{text}' for {} tracks", wanted.len());
        let attempt = async {
            let hits = self
                .slskd
                .search(&text, &SearchProfile::album(&self.settings), cancellation_token)
                .await
                .map_err(client_error)?;
            let wanted_ext = normalize_extension(Some(&self.settings.preferred_extension), "");
            let remembers = self.verification.remembers_rejections();
            let choice = choose_album_folder_with_quality(
                &hits,
                &wanted,
                tracks,
                &self.rejected_peers,
                remembers,
                self.settings.prefer_higher_resolution,
                |hit| {
                    dotnet::eq_ignore_case(&hit.extension, &wanted_ext)
                    && hit.size >= self.settings.min_file_size_bytes
                    // A studio album is never taken from a live album's folder, nor from a remix or
                    // radio edit compilation's.
                    && !from_version_folder(&hit.filename, "", Some(&album.title), Some(&album.artist))
                },
            );
            let Some(choice) = choice else {
                info!(
                    "Album '{}': no one folder covers enough of it; searching song by song",
                    album.title
                );
                return anyhow::Ok(Vec::new());
            };

            let job_dir = new_job_dir();
            let files: Vec<(String, i64)> = choice
                .files
                .iter()
                .map(|(_, file)| (file.filename.clone(), file.size))
                .collect();
            let batch = or_canceled(cancellation_token, async {
                self.slskd
                    .enqueue_batch(&choice.username, &files, &job_dir)
                    .await
                    .map_err(client_error)
            })
            .await?;
            if !batch.supported {
                return Ok(Vec::new());
            }

            let queued = Utc::now();
            let mut prepared = Vec::new();
            for (track, file) in &choice.files {
                let Some(transfer_id) = batch.transfer_ids.get(&file.filename) else {
                    continue;
                };
                self.prepared.lock().insert(
                    track.external_id.clone(),
                    PreparedTransfer {
                        hit: file.clone(),
                        job_dir: job_dir.clone(),
                        transfer_id: Some(transfer_id.clone()),
                        queued_utc: queued,
                    },
                );
                self.album_batches.lock().insert(
                    track.external_id.clone(),
                    (choice.username.clone(), job_dir.clone()),
                );
                prepared.push(track.external_id.clone());
            }
            info!(
                "Album '{}': {} of {} tracks from {}'s folder '{}' in one batch",
                album.title,
                prepared.len(),
                wanted.len(),
                choice.username,
                choice.folder
            );
            Ok(prepared)
        };
        match attempt.await {
            Ok(prepared) => prepared,
            // The trait answers a list, so a walk whose caller left goes on with nothing
            // prepared, and each of its downloads stops on the same token.
            Err(e) if e.downcast_ref::<OperationCanceled>().is_some() => none,
            Err(e) => {
                warn!(
                    "Album '{}': the album search failed ({e}); searching song by song",
                    album.title
                );
                none
            }
        }
    }

    /// The walk is over: cancel in slskd every prepared transfer no track took, so a folder that did
    /// not work out stops downloading files nobody will use, and remove the walk's job folder once
    /// it is empty.
    async fn finish_album(&self, base: &BaseDownloadService, prepared: &[String]) {
        let mut folders: Vec<String> = Vec::new();
        for id in prepared {
            if let Some((_, job_dir)) = self.album_batches.lock().remove(id)
                && !folders.contains(&job_dir)
            {
                folders.push(job_dir);
            }
            let Some(unused) = self.prepared.lock().remove(id) else {
                continue;
            };
            // The cancel logs its own failure.
            self.slskd
                .cancel_transfer(
                    &unused.hit.username,
                    &unused.hit.filename,
                    unused.transfer_id.as_deref(),
                )
                .await;
        }
        if folders.is_empty() {
            return;
        }
        let job_roots = self.job_roots(base).await;
        let gate = Arc::clone(&base.gate_parts().gate);
        let backoff = Arc::clone(&self.sweep_backoff);
        clean_album_job_folders_in(&gate, folders, job_roots, &backoff).await;
    }
}

// =========================================================================
// The statics: candidates, job folders and finding a landed file
// =========================================================================

/// Is this candidate still allowed, given what a previous download proved about it?
///
/// Static and separate so the deny-list can be driven in tests without a download
/// service. The failure it guards against is invisible from outside: a filter that denies
/// everything leaves every track unfetchable and looks exactly like Soulseek having no
/// copies.
///
/// `song` is the song the hit would be: a refusal for that song, or for every song, stands. None
/// reads only the refusals for every song.
pub fn candidate_allowed(
    hit: &SoulseekFileHit,
    deny_list: Option<&RejectedPeerRegistry>,
    enabled: bool,
    song: Option<&SongScope>,
) -> bool {
    match deny_list {
        Some(deny_list) if enabled => {
            !deny_list.is_denied_for_song(song, Some(&hit.username), Some(&hit.filename))
        }
        _ => true,
    }
}

/// The album folder to take. `usable` and a refusal for every song pass a file over for every
/// track; a file refused for a track's own song never counts toward its folder for that track, so
/// a folder is counted only by the files it can give.
#[cfg(test)]
pub(crate) fn choose_album_folder(
    hits: &[SoulseekFileHit],
    wanted: &[AlbumTrack],
    tracks: &[Song],
    rejected: &RejectedPeerRegistry,
    remembers: bool,
    usable: impl Fn(&SoulseekFileHit) -> bool,
) -> Option<octo_core::soulseek::AlbumFolderChoice> {
    choose_album_folder_with_quality(hits, wanted, tracks, rejected, remembers, false, usable)
}

pub(crate) fn choose_album_folder_with_quality(
    hits: &[SoulseekFileHit],
    wanted: &[AlbumTrack],
    tracks: &[Song],
    rejected: &RejectedPeerRegistry,
    remembers: bool,
    prefer_higher_resolution: bool,
    usable: impl Fn(&SoulseekFileHit) -> bool,
) -> Option<octo_core::soulseek::AlbumFolderChoice> {
    let scopes = track_scopes(tracks);
    AlbumFolderPicker::choose_pairs_with_quality(
        hits,
        wanted,
        prefer_higher_resolution,
        |hit| candidate_allowed(hit, Some(rejected), remembers, None) && usable(hit),
        |track, hit| file_allowed(&scopes, rejected, remembers, track, hit),
    )
}

/// Each album track's refusal scope, by its id.
pub(crate) fn track_scopes(tracks: &[Song]) -> HashMap<String, SongScope> {
    tracks
        .iter()
        .filter_map(|song| {
            let id = song.external_id.as_deref().filter(|id| !id.is_empty())?;
            let scope = SongScope::of(
                song.external_provider
                    .as_deref()
                    .unwrap_or(SoulseekMetadataService::PROVIDER_NAME),
                id,
                &song.artist,
                &song.title,
                Some(&song.album),
                song.duration,
            );
            Some((id.to_string(), scope))
        })
        .collect()
}

/// Whether an album folder's file may stand for `track`: a refusal for the track's own song, or
/// for every song, passes it over. Every file stands while refusals are not remembered.
pub(crate) fn file_allowed(
    scopes: &HashMap<String, SongScope>,
    rejected: &RejectedPeerRegistry,
    remembers: bool,
    track: &AlbumTrack,
    hit: &SoulseekFileHit,
) -> bool {
    !remembers
        || !rejected.is_denied_for_song(
            scopes.get(&track.external_id),
            Some(&hit.username),
            Some(&hit.filename),
        )
}

/// The files only a search that named no artist returned, by peer and file: one a search with
/// the artist also returned is not among them. `runs` is each search's answers, with whether it
/// named no artist.
pub(crate) fn title_only_hits(runs: &[(bool, Vec<SoulseekFileHit>)]) -> HashSet<(String, String)> {
    let key = |hit: &SoulseekFileHit| (hit.username.clone(), hit.filename.clone());
    let with_artist: HashSet<(String, String)> = runs
        .iter()
        .filter(|(artist_free, _)| !artist_free)
        .flat_map(|(_, hits)| hits.iter().map(key))
        .collect();
    runs.iter()
        .filter(|(artist_free, _)| *artist_free)
        .flat_map(|(_, hits)| hits.iter().map(key))
        .filter(|hit| !with_artist.contains(hit))
        .collect()
}

/// Whom a transfer that has not started waits on, in words: in the peer's queue, or for
/// the peer to start.
pub fn waiting_words(peer: &str, state: &str) -> String {
    if contains_ignore_case(state, "Queued") && contains_ignore_case(state, "Remotely") {
        format!("Waiting in {peer}'s queue")
    } else {
        format!("Waiting for {peer} to start sending")
    }
}

/// slskd marks a transfer Succeeded before moving the file out of its incomplete directory, and
/// on bind mounts that move is a copy that can take seconds for a FLAC. Without this window the
/// attempt fails on "no file on disk" and the next peer re-downloads the same track. The
/// incomplete folder is never searched (#69), so a full-size copy that slskd has not moved yet
/// cannot end the wait early. A canceled caller gets one final check instead of a wait.
pub async fn retry_resolve(
    mut resolve: impl FnMut() -> Option<String>,
    max_wait: Duration,
    poll_interval: Duration,
    ct: &CancellationToken,
) -> Option<String> {
    retry_resolve_res(|| Ok(resolve()), max_wait, poll_interval, ct)
        .await
        .ok()
        .flatten()
}

/// Fallible counterpart of [`retry_resolve`]: exits immediately on any gated filesystem error
/// instead of continuing to poll a lost or stale root.
pub(super) async fn retry_resolve_res(
    mut resolve: impl FnMut() -> Result<Option<String>, GatedFsError>,
    max_wait: Duration,
    poll_interval: Duration,
    ct: &CancellationToken,
) -> Result<Option<String>, GatedFsError> {
    let deadline = Instant::now() + max_wait;
    loop {
        let path = resolve()?;
        if path.is_some() || Instant::now() >= deadline {
            return Ok(path);
        }
        tokio::select! {
            biased;
            _ = ct.cancelled() => {
                // Caller left: no point waiting out the window, but the file may
                // have just landed, so look once more before giving up.
                return resolve();
            }
            _ = tokio::time::sleep(poll_interval) => {}
        }
    }
}

/// A new job folder, relative to slskd's downloads directory. A dot folder, so Navidrome's scan
/// never sees a download before Octo has placed it.
pub fn new_job_dir() -> String {
    format!("{INCOMING_FOLDER_NAME}/slskd/{}", new_guid())
}

/// What to do with a likely transcode, given the one already held back, if any. The first is
/// held. A later one replaces it only with a higher cutoff, which is the higher bitrate it
/// was made from. And the resolver matches on leaf name and size, so a later peer offering
/// the same rip can resolve to the very file already held back: that is not a new file, and
/// deleting it as one would lose the only copy.
pub fn weigh_transcode(
    held_path: Option<&str>,
    held_cutoff_hz: Option<f64>,
    path: &str,
    cutoff_hz: Option<f64>,
) -> ReserveChoice {
    match held_path {
        Some(held) if same_path(held, path) => ReserveChoice::AlreadyHeld,
        None => ReserveChoice::Hold,
        Some(_) if cutoff_hz.unwrap_or(0.0) > held_cutoff_hz.unwrap_or(0.0) => ReserveChoice::Hold,
        Some(_) => ReserveChoice::DiscardNew,
    }
}

fn same_path(a: &str, b: &str) -> bool {
    get_full_path(a) == get_full_path(b)
}

/// The folder names a finished download is never taken from. The default is always in the
/// list, so the usual layout stays safe even when slskd's options cannot be read.
pub fn excluded_folder_names(slskd_incomplete_dir: Option<&str>) -> Vec<String> {
    let normalized = slskd_incomplete_dir.unwrap_or("").replace('\\', "/");
    let last = normalized.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    // Octo's own staging, slskd job folders included: a file there belongs to one download,
    // and a search by name must never hand it to another.
    if dotnet::is_blank(last) || dotnet::eq_ignore_case(last, DEFAULT_INCOMPLETE_FOLDER_NAME) {
        vec![DEFAULT_INCOMPLETE_FOLDER_NAME.into(), INCOMING_FOLDER_NAME.into()]
    } else {
        vec![
            DEFAULT_INCOMPLETE_FOLDER_NAME.into(),
            last.to_string(),
            INCOMING_FOLDER_NAME.into(),
        ]
    }
}

/// The file an attempt asked slskd to put in its own folder. In that folder only: the leaf
/// itself, slskd's renamed copy of it, or, since slskd may clean a name up, the one file of
/// exactly this size, then the one within the usual size drift. Never anything outside it.
pub fn resolve_in_job(
    roots: &[String],
    job_dir: &str,
    remote_filename: &str,
    expected_size: i64,
    require_exact_size: bool,
) -> Option<String> {
    let normalized = remote_filename.replace('\\', "/");
    let leaf = normalized.split('/').rfind(|s| !s.is_empty())?;
    let renamed = renamed_pattern(leaf);

    for root in roots {
        let folder = combine(root, job_dir);
        let look = || -> std::io::Result<Option<String>> {
            if !Path::new(&folder).is_dir() {
                return Ok(None);
            }
            let exact = combine(&folder, leaf);
            if file_matches(&exact, expected_size, require_exact_size) {
                return Ok(Some(exact));
            }
            let files = files_in(&folder)?;
            let mut renamed_copies: Vec<&String> = files
                .iter()
                .filter(|f| {
                    renamed.is_match(file_name(f)) && file_matches(f, expected_size, require_exact_size)
                })
                .collect();
            renamed_copies.sort_by_key(|f| std::cmp::Reverse(creation_time(f)));
            if let Some(pick) = renamed_copies.first() {
                return Ok(Some((*pick).clone()));
            }
            let same_size: Vec<&String> = files
                .iter()
                .filter(|f| file_length(f) == Some(expected_size))
                .collect();
            if same_size.len() == 1 {
                return Ok(Some(same_size[0].clone()));
            }
            if !require_exact_size {
                let near: Vec<&String> = files
                    .iter()
                    .filter(|f| file_matches(f, expected_size, false))
                    .collect();
                if near.len() == 1 {
                    return Ok(Some(near[0].clone()));
                }
            }
            Ok(None)
        };
        // A folder that cannot be read holds nothing this attempt can use.
        if let Ok(Some(found)) = look() {
            return Some(found);
        }
    }
    None
}

/// `require_exact_size`: drop the usual near-miss tolerance. Used when a transfer was interrupted,
/// where a slightly-short file is more likely truncated than size drift.
///
/// `excluded_folders`: slskd's incomplete folder names. A full-size copy there is one slskd is
/// about to move and delete; taking it is how a song was tagged at a path that was gone a second
/// later (#69).
pub fn resolve_local_path(
    remote_filename: &str,
    expected_size: i64,
    require_exact_size: bool,
    roots: &[String],
    excluded_folders: &[String],
    on_scan_error: Option<&dyn Fn(&str, &str)>,
) -> Option<String> {
    let normalized = remote_filename.replace('\\', "/");
    let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    let leaf = *segments.last()?;
    let parent = (segments.len() >= 2).then(|| segments[segments.len() - 2]);

    let usable = |root: &str, path: &str| {
        !in_excluded_folder(root, path, parent, excluded_folders)
            && file_matches(path, expected_size, require_exact_size)
    };

    for root in roots {
        if let Some(parent) = parent {
            let candidate = combine(&combine(root, parent), leaf);
            if usable(root, &candidate) {
                return Some(candidate);
            }
        }
        let flat = combine(root, leaf);
        if usable(root, &flat) {
            return Some(flat);
        }
    }

    // slskd never overwrites: when the name is taken it saves the new file as
    // <name>_<UTC ticks><ext> in the same folder. Ticks are 18 digits today, so
    // demanding 15 keeps a peer's own "Song_2.flac" out. Only a fallback, behind any exact name.
    let (stem, ext) = split_extension(leaf);
    let renamed = renamed_pattern(leaf);

    for root in roots {
        if !Path::new(root).is_dir() {
            continue;
        }
        // Every file under the root is looked at, and kept when its name starts with the stem
        // and ends with the extension.
        let found = files_under(root).map(|files| {
            files
                .into_iter()
                .filter(|p| {
                    let name = file_name(p);
                    name.starts_with(stem) && name.ends_with(ext) && usable(root, p)
                })
                .collect::<Vec<String>>()
        });
        match found {
            Ok(found) => {
                let pick = newest(found.iter().filter(|p| file_name(p) == leaf)).or_else(|| {
                    newest(found.iter().filter(|p| {
                        parent.is_some()
                            && renamed.is_match(file_name(p))
                            && directory_name(p).as_deref().map(file_name) == parent
                    }))
                });
                if pick.is_some() {
                    return pick;
                }
            }
            Err(e) => {
                if let Some(report) = on_scan_error {
                    report(root, &e.to_string());
                }
            }
        }
    }

    None
}

/// Whether a path sits in one of slskd's incomplete folders below the root. The file's own
/// folder is exempt when it is the peer's folder name, which slskd keeps when it files a
/// finished download: a peer who named a folder "incomplete" is not slskd's work area.
pub fn in_excluded_folder(
    root: &str,
    path: &str,
    remote_parent: Option<&str>,
    excluded_folders: &[String],
) -> bool {
    if excluded_folders.is_empty() {
        return false;
    }
    let relative = relative_path(root, path);
    let parts: Vec<&str> = relative.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    for i in 0..parts.len().saturating_sub(1) {
        if !excluded_folders
            .iter()
            .any(|e| dotnet::eq_ignore_case(e, parts[i]))
        {
            continue;
        }
        if i == parts.len() - 2 && remote_parent.is_some_and(|p| dotnet::eq_ignore_case(parts[i], p)) {
            continue;
        }
        return true;
    }
    false
}

pub(super) fn resolve_in_job_with_pass(
    passes: Option<&PassSet>,
    roots: &[String],
    job_dir: &str,
    remote_filename: &str,
    expected_size: i64,
    require_exact_size: bool,
) -> Result<Option<String>, GatedFsError> {
    let normalized = remote_filename.replace('\\', "/");
    let Some(leaf) = normalized.split('/').rfind(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let renamed = renamed_pattern(leaf);

    for root in roots {
        let folder = combine(root, job_dir);
        if !is_dir_with_pass(passes, &folder)? {
            continue;
        }
        let exact = combine(&folder, leaf);
        if file_matches_with_pass(passes, &exact, expected_size, require_exact_size)? {
            return Ok(Some(exact));
        }
        let files = match files_in_with_pass(passes, &folder) {
            Ok(files) => files,
            Err(err) if err.is_not_found() => continue,
            Err(err) => return Err(err),
        };
        let mut renamed_copies: Vec<(String, SystemTime)> = Vec::new();
        for f in &files {
            if renamed.is_match(file_name(f))
                && file_matches_with_pass(passes, f, expected_size, require_exact_size)?
            {
                let stamp = creation_time_with_pass(passes, f)?;
                renamed_copies.push((f.clone(), stamp));
            }
        }
        renamed_copies.sort_by_key(|(_, stamp)| std::cmp::Reverse(*stamp));
        if let Some((pick, _)) = renamed_copies.into_iter().next() {
            return Ok(Some(pick));
        }
        let mut same_size: Vec<&String> = Vec::new();
        for f in &files {
            if file_length_with_pass(passes, f)? == Some(expected_size) {
                same_size.push(f);
            }
        }
        if same_size.len() == 1 {
            return Ok(Some(same_size[0].clone()));
        }
        if !require_exact_size {
            let mut near: Vec<&String> = Vec::new();
            for f in &files {
                if file_matches_with_pass(passes, f, expected_size, false)? {
                    near.push(f);
                }
            }
            if near.len() == 1 {
                return Ok(Some(near[0].clone()));
            }
        }
    }
    Ok(None)
}

pub(super) fn resolve_local_path_with_pass(
    passes: Option<&PassSet>,
    remote_filename: &str,
    expected_size: i64,
    require_exact_size: bool,
    roots: &[String],
    excluded_folders: &[String],
) -> Result<Option<String>, GatedFsError> {
    let normalized = remote_filename.replace('\\', "/");
    let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    let Some(&leaf) = segments.last() else {
        return Ok(None);
    };
    let parent = (segments.len() >= 2).then(|| segments[segments.len() - 2]);

    for root in roots {
        if let Some(parent) = parent {
            let candidate = combine(&combine(root, parent), leaf);
            if !in_excluded_folder(root, &candidate, Some(parent), excluded_folders)
                && file_matches_with_pass(passes, &candidate, expected_size, require_exact_size)?
            {
                return Ok(Some(candidate));
            }
        }
        let flat = combine(root, leaf);
        if !in_excluded_folder(root, &flat, parent, excluded_folders)
            && file_matches_with_pass(passes, &flat, expected_size, require_exact_size)?
        {
            return Ok(Some(flat));
        }
    }

    let (stem, ext) = split_extension(leaf);
    let renamed = renamed_pattern(leaf);

    for root in roots {
        if !is_dir_with_pass(passes, root)? {
            continue;
        }
        let files = match files_under_with_pass(passes, root) {
            Ok(files) => files,
            Err(err) if err.is_not_found() => continue,
            Err(err) => return Err(err),
        };
        let mut matched: Vec<String> = Vec::new();
        for p in files {
            let name = file_name(&p);
            if name.starts_with(stem)
                && name.ends_with(ext)
                && !in_excluded_folder(root, &p, parent, excluded_folders)
                && file_matches_with_pass(passes, &p, expected_size, require_exact_size)?
            {
                matched.push(p);
            }
        }
        let exact_pick = newest_with_pass(passes, matched.iter().filter(|p| file_name(p) == leaf))?;
        if exact_pick.is_some() {
            return Ok(exact_pick);
        }
        let renamed_pick = newest_with_pass(
            passes,
            matched.iter().filter(|p| {
                parent.is_some()
                    && renamed.is_match(file_name(p))
                    && directory_name(p).as_deref().map(file_name) == parent
            }),
        )?;
        if renamed_pick.is_some() {
            return Ok(renamed_pick);
        }
    }

    Ok(None)
}

fn file_matches(path: &str, expected_size: i64, require_exact_size: bool) -> bool {
    match file_length(path) {
        None => false,
        Some(actual) if actual == expected_size => true,
        Some(actual) => !require_exact_size && (actual - expected_size).abs() < 64 * 1024,
    }
}

pub(super) fn file_matches_with_pass(
    passes: Option<&PassSet>,
    path: &str,
    expected_size: i64,
    require_exact_size: bool,
) -> Result<bool, GatedFsError> {
    match file_length_with_pass(passes, path)? {
        None => Ok(false),
        Some(actual) if actual == expected_size => Ok(true),
        Some(actual) => Ok(!require_exact_size && (actual - expected_size).abs() < 64 * 1024),
    }
}

/// Read the real duration off the downloaded file and compare it against what the
/// catalog says the track should be. Anything unknown or unreadable passes: this
/// exists to catch a confidently wrong file, not to reject an unusual one.
fn downloaded_duration_matches(path: &str, expected_seconds: Option<i32>) -> (bool, i32) {
    let Some(expected) = expected_seconds.filter(|&e| e > 0) else {
        return (true, 0);
    };

    let actual_seconds = match open_tags(path) {
        Ok(file) => file.duration_seconds(),
        Err(e) => {
            debug!("Could not read duration of {path}: {e}");
            return (true, 0);
        }
    };

    if actual_seconds <= 0 {
        return (true, actual_seconds);
    }
    (
        (actual_seconds - expected).abs()
            <= octo_core::soulseek::soulseek_download_service::DURATION_TOLERANCE_SECONDS,
        actual_seconds,
    )
}

/// Remove a file we have judged to be the wrong recording, so it does not sit in the
/// music folder waiting to be scanned or matched by a later resolve.
///
/// Only deletes what this attempt actually created. The resolver matches on leaf
/// name and approximate size across the whole library, so without that guard a bad
/// match could delete a file the user already owned.
#[cfg(test)]
fn discard_rejected_download(path: &str, attempt_started_utc: DateTime<Utc>) {
    discard_rejected_download_with_pass(None, path, attempt_started_utc);
}

pub(super) fn discard_rejected_download_with_pass(
    passes: Option<&PassSet>,
    path: &str,
    attempt_started_utc: DateTime<Utc>,
) {
    if !file_exists_with_pass(passes, path).unwrap_or(false) {
        return;
    }
    let created: DateTime<Utc> = creation_time_with_pass(passes, path)
        .unwrap_or(SystemTime::UNIX_EPOCH)
        .into();
    if created < attempt_started_utc - TimeDelta::seconds(5) {
        warn!("Leaving {path} in place: it predates this download, so it is not ours to delete");
        return;
    }
    match remove_file_with_pass(passes, path) {
        Ok(()) => info!("Deleted rejected download {path}"),
        Err(e) => warn!("Could not delete mismatched download {path}: {e}"),
    }
}

/// A refused file moved back to `back` (where it waits as a track of its album), else removed;
/// swept with the job folders when neither can be done now.
fn give_back_or_remove_with_pass(passes: Option<&PassSet>, path: &str, back: Option<&str>) {
    // Given back to where it already is: it stays as it is.
    if back == Some(path) {
        return;
    }
    if let Some(back) = back.filter(|back| !back.is_empty()) {
        // Taking the file out may have left its folder empty, and so removed it.
        if let Some(folder) = Path::new(back).parent() {
            let _ = create_dir_all_with_pass(passes, &folder.to_string_lossy());
        }
        if rename_or_copy_remove_with_pass(passes, path, back).is_ok() {
            info!("Gave the refused {path} back to {back}");
            return;
        }
        warn!("Could not give the refused {path} back to {back}; deleting it");
    }
    let _ = remove_file_with_pass(passes, path);
}

fn sweep_job_folders_in_with_pass(
    passes: Option<&PassSet>,
    download_path: &str,
    backoff: &SweepBackoff,
) -> Result<(), GatedFsError> {
    let jobs = combine(&combine(download_path, INCOMING_FOLDER_NAME), "slskd");
    if backoff.is_parent_backed_off(&jobs) {
        return Ok(());
    }
    let has_pass = passes.is_some();
    let sweep = || -> Result<(), GatedFsError> {
        if !is_dir_with_pass(passes, &jobs)? {
            return Ok(());
        }
        for (dir, kind) in read_dir_entries_with_pass(passes, &jobs)? {
            if backoff.is_backed_off(&dir) {
                continue;
            }
            let is_dir = match kind {
                Some(crate::services::gate::gated_fs::EntryKind::Dir) => true,
                Some(_) => false,
                None => match is_dir_with_pass(passes, &dir) {
                    Ok(v) => v,
                    Err(err) => {
                        backoff.handle_entry_error(&jobs, &dir, "download folder", has_pass, err)?;
                        continue;
                    }
                },
            };
            if !is_dir {
                continue;
            }
            let empty = match read_dir_entries_with_pass(passes, &dir) {
                Ok(entries) => entries.is_empty(),
                Err(err) => {
                    backoff.handle_entry_error(&jobs, &dir, "download folder", has_pass, err)?;
                    continue;
                }
            };
            let modified = match modified_time_with_pass(passes, &dir) {
                Ok(Some(t)) => t,
                Ok(None) => continue,
                Err(err) => {
                    backoff.handle_entry_error(&jobs, &dir, "download folder", has_pass, err)?;
                    continue;
                }
            };
            let age = age_of(&modified);
            let young = if empty {
                age < Duration::from_secs(30 * 60)
            } else {
                age < Duration::from_secs(24 * 3600)
            };
            if young {
                continue;
            }
            if empty {
                if let Err(err) = remove_dir_with_pass(passes, &dir) {
                    backoff.handle_entry_error(&jobs, &dir, "download folder", has_pass, err)?;
                }
            } else {
                match remove_dir_all_with_pass(passes, &dir) {
                    Ok(()) => info!("Removed a stale download folder {dir}"),
                    Err(err) => {
                        backoff.handle_entry_error(&jobs, &dir, "download folder", has_pass, err)?;
                    }
                }
            }
        }
        Ok(())
    };
    match sweep() {
        Ok(()) => Ok(()),
        Err(err)
            if err.is_stale()
                || err.is_needs_gate()
                || err.as_root_file().is_some_and(RootFileError::is_lost_disk) =>
        {
            Err(err)
        }
        Err(err) => {
            debug!("Could not sweep {jobs}: {err}");
            Ok(())
        }
    }
}

async fn clean_album_job_folders_in(
    gate: &Arc<crate::services::gate::PlacementGate>,
    folders: Vec<String>,
    job_roots: Vec<String>,
    backoff: &Arc<SweepBackoff>,
) {
    let gate_inner = Arc::clone(gate);
    let backoff = Arc::clone(backoff);
    let cancel = GateCancel::none();
    let outcome = gate
        .run_root(|mut unlocked| async move {
            let mut state = (folders, job_roots, backoff);
            gate_inner
                .outer_loop(
                    &mut unlocked,
                    TargetSet::music_root(),
                    &cancel,
                    &mut state,
                    |_locks, passes, (folders, job_roots, backoff)| {
                        Box::pin(async move {
                            for root in job_roots.iter() {
                                if backoff.is_parent_backed_off(root) {
                                    continue;
                                }
                                for job_dir in folders.iter() {
                                    let folder = combine(root, job_dir);
                                    if backoff.is_backed_off(&folder) {
                                        continue;
                                    }
                                    let path = Path::new(&folder);
                                    if !matches!(passes.roots().match_path(path), RootMatch::Under { .. }) {
                                        continue;
                                    }
                                    let is_dir = match gated_fs::is_dir(passes, path) {
                                        Ok(v) => v,
                                        Err(err) => {
                                            backoff
                                                .handle_entry_error(
                                                    root,
                                                    &folder,
                                                    "album job folder",
                                                    true,
                                                    err,
                                                )
                                                .map_err(Exit::from)?;
                                            continue;
                                        }
                                    };
                                    if !is_dir {
                                        continue;
                                    }
                                    let empty = match gated_fs::read_dir(passes, path) {
                                        Ok(entries) => entries.is_empty(),
                                        Err(err) => {
                                            backoff
                                                .handle_entry_error(
                                                    root,
                                                    &folder,
                                                    "album job folder",
                                                    true,
                                                    err,
                                                )
                                                .map_err(Exit::from)?;
                                            continue;
                                        }
                                    };
                                    if empty && let Err(err) = gated_fs::remove_dir(passes, path) {
                                        backoff
                                            .handle_entry_error(root, &folder, "album job folder", true, err)
                                            .map_err(Exit::from)?;
                                    }
                                }
                            }
                            Ok(())
                        })
                    },
                )
                .await
        })
        .await;
    if let LoopOutcome::GateClosed(wait) = outcome {
        debug!(
            "Skipping album job folder cleanup while {} is closed: {}",
            wait.target, wait.line
        );
    }
}

#[cfg(test)]
fn sweep_incoming(incoming: &str) {
    let _ = sweep_incoming_with_pass(None, incoming, &SweepBackoff::new());
}

/// Clear what a crash or a failed download left in the staging folder. A day old is long past
/// any download still in flight, and nothing outside this one folder is touched.
fn sweep_incoming_with_pass(
    passes: Option<&PassSet>,
    incoming: &str,
    backoff: &SweepBackoff,
) -> Result<(), GatedFsError> {
    if backoff.is_parent_backed_off(incoming) {
        return Ok(());
    }
    let has_pass = passes.is_some();
    let sweep = || -> Result<(), GatedFsError> {
        if !is_dir_with_pass(passes, incoming)? {
            return Ok(());
        }
        let root = format!("{}/", get_full_path(incoming).trim_end_matches('/'));
        for (file, kind) in read_dir_entries_with_pass(passes, incoming)? {
            if !get_full_path(&file).starts_with(&root) || backoff.is_backed_off(&file) {
                continue;
            }
            let is_file = match kind {
                Some(crate::services::gate::gated_fs::EntryKind::File) => true,
                Some(crate::services::gate::gated_fs::EntryKind::Dir) => false,
                _ => match file_exists_with_pass(passes, &file) {
                    Ok(v) => v,
                    Err(err) => {
                        backoff.handle_entry_error(incoming, &file, "staged download", has_pass, err)?;
                        continue;
                    }
                },
            };
            if !is_file {
                continue;
            }
            let modified = match modified_time_with_pass(passes, &file) {
                Ok(Some(t)) => t,
                Ok(None) => continue,
                Err(err) => {
                    backoff.handle_entry_error(incoming, &file, "staged download", has_pass, err)?;
                    continue;
                }
            };
            if age_of(&modified) < Duration::from_secs(24 * 3600) {
                continue;
            }
            match remove_file_with_pass(passes, &file) {
                Ok(()) => info!("Removed a stale staged download {file}"),
                Err(err) => {
                    backoff.handle_entry_error(incoming, &file, "staged download", has_pass, err)?;
                }
            }
        }
        Ok(())
    };
    match sweep() {
        Ok(()) => Ok(()),
        Err(err)
            if err.is_stale()
                || err.is_needs_gate()
                || err.as_root_file().is_some_and(RootFileError::is_lost_disk) =>
        {
            Err(err)
        }
        Err(err) => {
            debug!("Could not sweep {incoming}: {err}");
            Ok(())
        }
    }
}

// ---- small helpers -------------------------------------------------------------------------

/// Whether AcoustID named another recording than the one asked for firmly enough to throw the
/// file away. The verdict must be a mismatch that names both a title and an artist in the
/// request's scripts, and the recording it named must be believed (its length known and the
/// file's, and no other song's recording dwarfs it). Then the file is another recording when
/// the title and the artist both differ; when one of them differs and the file's length is
/// apart from the catalog's by more than 7% (at least 10 s); when a take is certain that the
/// takes refuse or the title does not ask for (any non-studio take, when it asks for none); or
/// when the title heard is another version of the title asked for. A same-artist other title
/// or a same-title other artist at the song's own length stays a question, since an alias or
/// a title variant reads that way. A name in another script and a verdict that names nothing
/// are kept and asked about too.
pub(crate) fn names_another_recording(
    verdict: &VerificationResult,
    artist: &str,
    title: &str,
    catalog_seconds: Option<i32>,
    takes: &Takes,
) -> bool {
    if verdict.verdict != VerificationVerdict::Mismatch {
        return false;
    }
    let heard_title = verdict.matched_title.as_deref().unwrap_or_default().trim();
    let heard_artist = verdict.matched_artist.as_deref().unwrap_or_default().trim();
    if heard_title.is_empty() || heard_artist.is_empty() {
        return false;
    }
    // Names that cannot be compared (another script, characters written two ways) name no other
    // recording: the file is kept and asked about.
    let none = AskedIdentity::default();
    if name_check::title_decision(&none, title, heard_title, Against::Recording) == NameDecision::CantTell
        || name_check::artist_decision(&none, artist, title, heard_artist, &[], &[], ArtistTest::Shipped)
            == NameDecision::CantTell
    {
        return false;
    }
    if !named_recording_believed(verdict) {
        return false;
    }
    let same_title = LibraryReviewSweepWorker::same_title(heard_title, title);
    let shared = LibraryReviewSweepWorker::shares_artist(verdict, artist);
    let length_apart = catalog_seconds.is_some_and(|catalog| {
        catalog > 0
            && verdict.duration_seconds > 0
            && (verdict.duration_seconds - catalog).abs() > (catalog * 7 / 100).max(10)
    });
    let asked = RecordingKind::requested_by(title);
    let other_take = verdict.kind_certain
        && verdict.kind.is_some_and(|k| {
            takes.refuses(k)
                || if asked.is_empty() {
                    k != RecordingKind::Studio
                } else {
                    !asked.contains(&k)
                }
        });
    let another_version = version_gap::other_version(title, heard_title, Against::Recording);
    (!same_title && !shared) || ((!same_title || !shared) && length_apart) || other_take || another_version
}

/// The recording `verdict` names, found in its lookup, has a known length and is
/// [`trustworthy`] against the file's.
fn named_recording_believed(verdict: &VerificationResult) -> bool {
    let Some(id) = verdict.recording_id.as_deref() else {
        return false;
    };
    verdict.duration_seconds > 0
        && verdict.lookup.as_ref().is_some_and(|lookup| {
            lookup.results.iter().any(|result| {
                result.recordings.iter().any(|r| {
                    dotnet::eq_ignore_case(id, &r.recording_id)
                        && r.duration_seconds.is_some_and(|s| s > 0)
                        && trustworthy(r, result, verdict.duration_seconds)
                })
            })
        })
}

/// The take a verdict says a file is: a confirmation's, or a lone link's to the song asked for.
pub(crate) fn take_of(verdict: &VerificationResult) -> Option<RecordingKind> {
    let lone_to_the_song = verdict.verdict == VerificationVerdict::Inconclusive
        && verdict.reason == InconclusiveReason::LoneLink
        && verdict.recording_id.as_deref().is_some_and(|id| !id.is_empty());
    (verdict.verdict == VerificationVerdict::Confirmed || lone_to_the_song)
        .then_some(verdict.kind)
        .flatten()
}

/// What the preview said of a download.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PreviewSays {
    /// Keep the file, judged by this verdict (a lone link the preview backs is confirmed by it).
    Keep(VerificationResult),
    /// Throw it away, for this reason.
    Refuse(String),
}

/// The routing's artist and title, for messages.
fn names(routing: &SoulseekRouting) -> (String, String) {
    (
        routing.artist.clone().unwrap_or_default(),
        routing.title.clone().unwrap_or_default(),
    )
}

/// An optional value as a message shows it: empty when None.
fn display_option(value: Option<i32>) -> String {
    value.map(|v| v.to_string()).unwrap_or_default()
}

/// A whole percentage, for the log.
fn percent(fraction: f64) -> String {
    format!("{}%", dotnet::round(fraction * 100.0, 0))
}

/// A new random UUID as 32 hex digits, no dashes.
fn new_guid() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// `b` under `a`, or `b` alone when it is absolute or `a` is empty.
fn combine(a: &str, b: &str) -> String {
    if b.starts_with('/') || a.is_empty() {
        b.to_string()
    } else if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// The last segment of a path.
fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The folder a path is in; None when it has no slash.
fn directory_name(path: &str) -> Option<String> {
    let slash = path.rfind('/')?;
    Some(if slash == 0 {
        "/".to_string()
    } else {
        path[..slash].to_string()
    })
}

/// A file name's stem and extension (the extension with its dot, empty when there is none).
fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot + 1 < name.len() => (&name[..dot], &name[dot..]),
        Some(dot) => (&name[..dot], ""),
        None => (name, ""),
    }
}

/// slskd's name for a newcomer whose name was taken: `<stem>_<15+ digits><ext>`.
fn renamed_pattern(leaf: &str) -> Regex {
    let (stem, ext) = split_extension(leaf);
    Regex::new(&format!(
        "^{}_[0-9]{{15,}}{}$",
        regex::escape(stem),
        regex::escape(ext)
    ))
    .expect("an escaped pattern compiles")
}

pub(super) fn file_exists_with_pass(passes: Option<&PassSet>, path: &str) -> Result<bool, GatedFsError> {
    if path.is_empty() {
        return Ok(false);
    }
    match passes {
        Some(passes) => gated_fs::is_file(passes, Path::new(path)),
        None => {
            let _allow = UNROOTED.allow(Path::new(path));
            gated_fs::unrooted_sync(Path::new(path), |p| match std::fs::metadata(p) {
                Ok(m) => Ok(m.is_file()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(err) => Err(err),
            })
        }
    }
}

pub(super) fn is_dir_with_pass(passes: Option<&PassSet>, path: &str) -> Result<bool, GatedFsError> {
    if path.is_empty() {
        return Ok(false);
    }
    match passes {
        Some(passes) => gated_fs::is_dir(passes, Path::new(path)),
        None => {
            let _allow = UNROOTED.allow(Path::new(path));
            gated_fs::unrooted_sync(Path::new(path), |p| match std::fs::metadata(p) {
                Ok(m) => Ok(m.is_dir()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(err) => Err(err),
            })
        }
    }
}

fn file_length(path: &str) -> Option<i64> {
    let metadata = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    i64::try_from(metadata.len()).ok()
}

pub(super) fn file_length_with_pass(
    passes: Option<&PassSet>,
    path: &str,
) -> Result<Option<i64>, GatedFsError> {
    match passes {
        Some(passes) => match gated_fs::stat(passes, Path::new(path)) {
            Ok(stat) if stat.is_file() => Ok(i64::try_from(stat.len()).ok()),
            Ok(_) => Ok(None),
            Err(err) if err.is_not_found() => Ok(None),
            Err(err) => Err(err),
        },
        None => {
            let _allow = UNROOTED.allow(Path::new(path));
            gated_fs::unrooted_sync(Path::new(path), |p| match std::fs::metadata(p) {
                Ok(m) if m.is_file() => Ok(i64::try_from(m.len()).ok()),
                Ok(_) => Ok(None),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            })
        }
    }
}

pub(super) fn file_size_u64_with_pass(
    passes: Option<&PassSet>,
    path: &str,
) -> Result<Option<u64>, GatedFsError> {
    match passes {
        Some(passes) => match gated_fs::stat(passes, Path::new(path)) {
            Ok(stat) if stat.is_file() => Ok(Some(stat.len())),
            Ok(_) => Ok(None),
            Err(err) if err.is_not_found() => Ok(None),
            Err(err) => Err(err),
        },
        None => {
            let _allow = UNROOTED.allow(Path::new(path));
            gated_fs::unrooted_sync(Path::new(path), |p| match std::fs::metadata(p) {
                Ok(m) if m.is_file() => Ok(Some(m.len())),
                Ok(_) => Ok(None),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            })
        }
    }
}

pub(super) fn modified_time_with_pass(
    passes: Option<&PassSet>,
    path: &str,
) -> Result<Option<SystemTime>, GatedFsError> {
    match passes {
        Some(passes) => match gated_fs::stat(passes, Path::new(path)) {
            Ok(stat) => Ok(stat.modified_system_time()),
            Err(err) if err.is_not_found() => Ok(None),
            Err(err) => Err(err),
        },
        None => {
            let _allow = UNROOTED.allow(Path::new(path));
            gated_fs::unrooted_sync(Path::new(path), |p| match std::fs::metadata(p) {
                Ok(m) => Ok(m.modified().ok()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            })
        }
    }
}

/// The file's creation time: the birth time where the file system keeps one, the last write
/// otherwise.
fn creation_time(path: &str) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.created().or_else(|_| m.modified()))
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

pub(super) fn creation_time_with_pass(
    passes: Option<&PassSet>,
    path: &str,
) -> Result<SystemTime, GatedFsError> {
    match passes {
        Some(passes) => match gated_fs::stat(passes, Path::new(path)) {
            Ok(stat) => Ok(stat.modified_system_time().unwrap_or(SystemTime::UNIX_EPOCH)),
            Err(err) if err.is_not_found() => Ok(SystemTime::UNIX_EPOCH),
            Err(err) => Err(err),
        },
        None => Ok(creation_time(path)),
    }
}

fn age_of(time: &SystemTime) -> Duration {
    SystemTime::now().duration_since(*time).unwrap_or(Duration::ZERO)
}

fn newest<'a>(paths: impl Iterator<Item = &'a String>) -> Option<String> {
    let mut paths: Vec<&String> = paths.collect();
    paths.sort_by_key(|p| std::cmp::Reverse(creation_time(p)));
    paths.first().map(|p| (*p).clone())
}

fn newest_with_pass<'a>(
    passes: Option<&PassSet>,
    paths: impl Iterator<Item = &'a String>,
) -> Result<Option<String>, GatedFsError> {
    let mut stamped: Vec<(String, SystemTime)> = Vec::new();
    for p in paths {
        let stamp = creation_time_with_pass(passes, p)?;
        stamped.push((p.clone(), stamp));
    }
    stamped.sort_by_key(|(_, stamp)| std::cmp::Reverse(*stamp));
    Ok(stamped.into_iter().next().map(|(p, _)| p))
}

/// The path relative to `root` for a path under the root; the path itself otherwise.
fn relative_path(root: &str, path: &str) -> String {
    let root = get_full_path(root);
    let path = get_full_path(path);
    let prefix = format!("{}/", root.trim_end_matches('/'));
    path.strip_prefix(&prefix).map(str::to_string).unwrap_or(path)
}

pub(super) fn create_dir_all_with_pass(passes: Option<&PassSet>, path: &str) -> Result<(), GatedFsError> {
    match passes {
        Some(passes) => gated_fs::create_dir_all(passes, Path::new(path)).map(|_| ()),
        None => {
            let _allow = UNROOTED.allow(Path::new(path));
            gated_fs::unrooted_create_dir_all(Path::new(path))
        }
    }
}

pub(super) fn remove_file_with_pass(passes: Option<&PassSet>, path: &str) -> Result<(), GatedFsError> {
    match passes {
        Some(passes) => {
            let p = Path::new(path);
            if matches!(passes.roots().match_path(p), RootMatch::Outside { .. }) {
                let scoped = passes.for_child().with_unrooted_paths([p.to_path_buf()]);
                gated_fs::remove_file(&scoped, p)
            } else {
                gated_fs::remove_file(passes, p)
            }
        }
        None => {
            let _allow = UNROOTED.allow(Path::new(path));
            gated_fs::unrooted_remove_file(Path::new(path))
        }
    }
}

pub(super) fn remove_dir_with_pass(passes: Option<&PassSet>, path: &str) -> Result<(), GatedFsError> {
    match passes {
        Some(passes) => gated_fs::remove_dir(passes, Path::new(path)),
        None => {
            let _allow = UNROOTED.allow(Path::new(path));
            gated_fs::unrooted_remove_dir(Path::new(path))
        }
    }
}

pub(super) fn remove_dir_all_with_pass(passes: Option<&PassSet>, path: &str) -> Result<(), GatedFsError> {
    match passes {
        Some(passes) => gated_fs::remove_dir_all(passes, Path::new(path)),
        None => {
            let _allow = UNROOTED.allow(Path::new(path));
            gated_fs::unrooted_sync(Path::new(path), |p| std::fs::remove_dir_all(p))
        }
    }
}

pub(super) fn rename_or_copy_remove_with_pass(
    passes: Option<&PassSet>,
    from: &str,
    to: &str,
) -> Result<(), GatedFsError> {
    match passes {
        Some(passes) => match gated_fs::rename(passes, Path::new(from), Path::new(to)) {
            Ok(_) => Ok(()),
            Err(err) if err.is_stale() || err.is_needs_gate() => Err(err),
            Err(err) if err.as_root_file().is_some_and(RootFileError::is_lost_disk) => Err(err),
            Err(_) => {
                gated_fs::copy(passes, Path::new(from), Path::new(to))?;
                gated_fs::remove_file(passes, Path::new(from))?;
                Ok(())
            }
        },
        None => {
            let _allow_from = UNROOTED.allow(Path::new(from));
            let _allow_to = UNROOTED.allow(Path::new(to));
            if gated_fs::unrooted_rename(Path::new(from), Path::new(to)).is_err() {
                gated_fs::unrooted_copy(Path::new(from), Path::new(to))?;
                gated_fs::unrooted_remove_file(Path::new(from))?;
            }
            Ok(())
        }
    }
}

pub(super) fn read_dir_entries_with_pass(
    passes: Option<&PassSet>,
    folder: &str,
) -> Result<Vec<(String, Option<crate::services::gate::gated_fs::EntryKind>)>, GatedFsError> {
    match passes {
        Some(passes) => Ok(gated_fs::read_dir(passes, Path::new(folder))?
            .into_iter()
            .map(|entry| {
                let name = entry.name.to_string_lossy();
                (combine(folder, &name), entry.kind)
            })
            .collect()),
        None => {
            let _allow = UNROOTED.allow(Path::new(folder));
            gated_fs::unrooted_sync(Path::new(folder), |p| {
                let mut out = Vec::new();
                for entry in std::fs::read_dir(p)? {
                    let entry = entry?;
                    let path = entry.path();
                    let kind = entry.file_type().ok().map(|ft| {
                        if ft.is_dir() {
                            crate::services::gate::gated_fs::EntryKind::Dir
                        } else if ft.is_file() {
                            crate::services::gate::gated_fs::EntryKind::File
                        } else if ft.is_symlink() {
                            crate::services::gate::gated_fs::EntryKind::Symlink
                        } else {
                            crate::services::gate::gated_fs::EntryKind::Other
                        }
                    });
                    out.push((path.to_string_lossy().into_owned(), kind));
                }
                Ok(out)
            })
        }
    }
}

/// The files directly in a folder.
fn files_in(folder: &str) -> std::io::Result<Vec<String>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_file() {
            files.push(path.to_string_lossy().into_owned());
        }
    }
    Ok(files)
}

pub(super) fn files_in_with_pass(
    passes: Option<&PassSet>,
    folder: &str,
) -> Result<Vec<String>, GatedFsError> {
    let mut files = Vec::new();
    for (path, kind) in read_dir_entries_with_pass(passes, folder)? {
        let is_file = match kind {
            Some(crate::services::gate::gated_fs::EntryKind::File) => true,
            Some(crate::services::gate::gated_fs::EntryKind::Dir) => false,
            _ => file_exists_with_pass(passes, &path)?,
        };
        if is_file {
            files.push(path);
        }
    }
    Ok(files)
}

/// Every file under a folder, any depth. A folder that cannot be read fails the whole walk.
fn files_under(root: &str) -> std::io::Result<Vec<String>> {
    let mut files = Vec::new();
    let mut folders = VecDeque::from([root.to_string()]);
    while let Some(folder) = folders.pop_front() {
        for entry in std::fs::read_dir(&folder)? {
            let path = entry?.path();
            if path.is_dir() {
                folders.push_back(path.to_string_lossy().into_owned());
            } else if path.is_file() {
                files.push(path.to_string_lossy().into_owned());
            }
        }
    }
    Ok(files)
}

pub(super) fn files_under_with_pass(
    passes: Option<&PassSet>,
    root: &str,
) -> Result<Vec<String>, GatedFsError> {
    let mut files = Vec::new();
    let mut folders = VecDeque::from([root.to_string()]);
    while let Some(folder) = folders.pop_front() {
        for (path, kind) in read_dir_entries_with_pass(passes, &folder)? {
            let is_dir = match kind {
                Some(crate::services::gate::gated_fs::EntryKind::Dir) => true,
                Some(crate::services::gate::gated_fs::EntryKind::File) => false,
                _ => is_dir_with_pass(passes, &path)?,
            };
            if is_dir {
                folders.push_back(path);
            } else if matches!(kind, Some(crate::services::gate::gated_fs::EntryKind::File))
                || file_exists_with_pass(passes, &path)?
            {
                files.push(path);
            }
        }
    }
    Ok(files)
}

fn find_directory_with_pass(
    passes: Option<&PassSet>,
    root: &str,
    name: &str,
    accept: impl Fn(&str) -> bool,
) -> Result<Option<String>, GatedFsError> {
    let mut folders = VecDeque::from([root.to_string()]);
    while let Some(folder) = folders.pop_front() {
        for (text, kind) in read_dir_entries_with_pass(passes, &folder)? {
            let is_dir = match kind {
                Some(crate::services::gate::gated_fs::EntryKind::Dir) => true,
                Some(_) => false,
                None => is_dir_with_pass(passes, &text)?,
            };
            if !is_dir {
                continue;
            }
            if file_name(&text) == name && accept(&text) {
                return Ok(Some(text));
            }
            folders.push_back(text);
        }
    }
    Ok(None)
}

/// Whether a YouTube playlist title names a fan edit (slowed, sped up, nightcore, reverb, bass
/// boosted, 8D audio, chopped and screwed) inside parentheses, brackets, or after a separator so
/// regular titles like "Reverberation" or "Slowed Down" are not misclassified.
pub(crate) fn is_fan_edit_title(title: &str) -> bool {
    static FAN_EDIT: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(
            r"(?i)(?:[\(\[]\s*[^\)\]]*|(?:\s+[-–—|]\s+).*?)\b(?:slowed|sped\s+up|speed\s+up|nightcore|reverb|bass\s+boosted|8d\s+audio|chopped\s+and\s+screwed)\b",
        )
        .expect("fan edit regex compiles")
    });
    FAN_EDIT.is_match(title)
}

#[path = "spotiflac_download.rs"]
mod spotiflac_download;

#[path = "sweep_backoff.rs"]
mod sweep_backoff;

use sweep_backoff::SweepBackoff;

#[path = "soulseek_gate.rs"]
mod soulseek_gate;

#[path = "you_tube_audio.rs"]
mod you_tube_audio;

pub(crate) use soulseek_gate::record_joiner;
use soulseek_gate::{
    FileJudged, KeylessStep, OTHER_SCRIPT_UNFIT, OtherScriptSays, PROVEN_STREAM_AGREES, confirmed_by_proof,
    gated, is_keyless_refusal, keyless_lands, keyless_note, keyless_r, move_to_hold_with_pass,
    names_only_settled, not_proven, only_heard_or_master, proven_asked, settle_other_script,
};
pub use spotiflac_download::SPOTIFLAC_SOURCE;

#[cfg(test)]
#[path = "soulseek_download_service_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "download_matching_tests.rs"]
pub(crate) mod download_matching_tests;

#[cfg(test)]
#[path = "source_gate_tests.rs"]
mod source_gate_tests;

#[cfg(test)]
mod card13_candidate_tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use futures::FutureExt;
    use octo_core::fingerprint::heart_gate::ExpectedSeconds;
    use octo_core::settings::{AppSettings, SettingsStore, SubsonicSettings};
    use octo_media::audio::{AudioFingerprinter, IntegrityVerdict, VocalProfile, VocalVerdict, WindowSource};
    use serde_json::{Value, json};
    use sha2::Digest;
    use wiremock::matchers::any;
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::*;
    use crate::services::common::test_fakes::FakeMetadata;
    use crate::services::common::{DownloadConcurrency, DownloadCore, DownloadServices, SharedGates};
    use crate::services::fingerprint::{AcoustIdClient, AcoustIdRateLimitHandler, AcoustIdRateLimiter};
    use crate::services::library::replacement_handoff::{
        FixIssue, FixSpec, WrongVersionKind, is_explicit_instrumental_song,
    };
    use crate::services::local::DownloadHistoryService;
    use crate::services::local::test_support::FakeLocalLibrary;
    use crate::services::notifications::NotificationService;
    use crate::services::soulseek::soulseek_client::Timings;
    use crate::services::subsonic::NavidromeIdentityService;

    fn make_tagged_flac(seconds: u64, seed: u8, comments: &[(&str, &str)]) -> Vec<u8> {
        let mut bytes = b"fLaC".to_vec();
        let streaminfo_header = if comments.is_empty() { 0x80 } else { 0x00 };
        bytes.extend_from_slice(&[streaminfo_header, 0x00, 0x00, 0x22]);
        bytes.extend_from_slice(&[0x10, 0x00, 0x10, 0x00]);
        bytes.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        let (sample_rate, channels_minus_one, bits_minus_one): (u64, u64, u64) = (44100, 1, 15);
        let total_samples = 44100u64 * seconds;
        let packed =
            (sample_rate << 44) | (channels_minus_one << 41) | (bits_minus_one << 36) | total_samples;
        bytes.extend_from_slice(&packed.to_be_bytes());
        bytes.extend_from_slice(&[seed; 16]);

        if !comments.is_empty() {
            let mut body = Vec::new();
            let vendor = b"octo";
            body.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
            body.extend_from_slice(vendor);
            body.extend_from_slice(&(comments.len() as u32).to_le_bytes());
            for (key, value) in comments {
                let entry = format!("{key}={value}");
                body.extend_from_slice(&(entry.len() as u32).to_le_bytes());
                body.extend_from_slice(entry.as_bytes());
            }
            let len = body.len();
            bytes.push(0x84);
            bytes.push(((len >> 16) & 0xFF) as u8);
            bytes.push(((len >> 8) & 0xFF) as u8);
            bytes.push((len & 0xFF) as u8);
            bytes.extend_from_slice(&body);
        }
        bytes
    }

    fn vocal_profile(score: f64, mod_3_8: f64) -> VocalProfile {
        VocalProfile {
            score,
            mod_3_8,
            formant_flux: 0.4,
            mid_excess: 0.3,
            voiced_ratio: 0.5,
            bass_norm_db: -2.0,
            is_mono: false,
            window_source: WindowSource::Body,
        }
    }

    fn compress_test_print(items: &[u32]) -> String {
        const MAX_NORMAL: u8 = 7;
        let mut steps: Vec<u8> = Vec::new();
        let mut exceptions: Vec<u8> = Vec::new();
        for (at, item) in items.iter().enumerate() {
            let mut x = if at == 0 { *item } else { item ^ items[at - 1] };
            let (mut bit, mut last) = (1u8, 0u8);
            while x != 0 {
                if x & 1 == 1 {
                    let step = bit - last;
                    if step >= MAX_NORMAL {
                        steps.push(MAX_NORMAL);
                        exceptions.push(step - MAX_NORMAL);
                    } else {
                        steps.push(step);
                    }
                    last = bit;
                }
                x >>= 1;
                bit += 1;
            }
            steps.push(0);
        }
        let pack = |values: &[u8], width: usize| -> Vec<u8> {
            let mut out = vec![0u8; (values.len() * width).div_ceil(8)];
            for (index, value) in values.iter().enumerate() {
                for offset in 0..width {
                    if (value >> offset) & 1 == 1 {
                        let at = index * width + offset;
                        out[at / 8] |= 1 << (at % 8);
                    }
                }
            }
            out
        };
        let count = items.len();
        let mut bytes = vec![1, (count >> 16) as u8, (count >> 8) as u8, count as u8];
        bytes.extend(pack(&steps, 3));
        bytes.extend(pack(&exceptions, 5));
        URL_SAFE_NO_PAD.encode(bytes)
    }

    fn synthetic_print(seed_init: u32, len: usize) -> Vec<u32> {
        let mut seed = seed_init;
        (0..len)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed
            })
            .collect()
    }

    #[derive(Clone)]
    struct PeerSpec {
        username: String,
        filename: String,
        upload_speed: i64,
        bytes: Vec<u8>,
        seconds: i32,
    }

    #[derive(Clone)]
    struct MiniSlskd {
        root: PathBuf,
        peers: Vec<PeerSpec>,
        state: Arc<Mutex<MiniSlskdState>>,
    }

    #[derive(Default)]
    struct MiniSlskdState {
        ids: usize,
        requested: Vec<(String, String)>,
        transfers: HashMap<String, Vec<Value>>,
    }

    impl Respond for MiniSlskd {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let path = request.url.path().to_string();
            let segments: Vec<&str> = path.split('/').collect();
            let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            let method = request.method.as_str();
            let json_ok = |val: Value, status: u16| {
                ResponseTemplate::new(status).set_body_raw(val.to_string().into_bytes(), "application/json")
            };
            if path == "/api/v0/session" {
                return json_ok(json!({"token": "jwt", "expires": 4102444800i64}), 200);
            }
            if path == "/api/v0/options" {
                return json_ok(
                    json!({
                        "directories": {
                            "downloads": self.root.to_string_lossy(),
                            "incomplete": "/app/incomplete"
                        }
                    }),
                    200,
                );
            }
            if path == "/api/v0/searches" && method == "POST" {
                return json_ok(json!({}), 200);
            }
            if path.starts_with("/api/v0/searches/") && path.ends_with("/responses") {
                let responses: Vec<Value> = self
                    .peers
                    .iter()
                    .map(|peer| {
                        json!({
                            "username": peer.username,
                            "uploadSpeed": peer.upload_speed,
                            "queueLength": 0,
                            "hasFreeUploadSlot": true,
                            "files": [{
                                "filename": peer.filename,
                                "size": peer.bytes.len() as i64,
                                "length": peer.seconds,
                                "extension": "flac",
                            }]
                        })
                    })
                    .collect();
                return json_ok(Value::Array(responses), 200);
            }
            if path.starts_with("/api/v0/searches/") {
                return json_ok(
                    json!({
                        "state": "Completed, ResponseLimitReached",
                        "endedAt": "2026-12-10T12:00:00Z",
                        "responseCount": self.peers.len()
                    }),
                    200,
                );
            }
            if path == "/api/v0/transfers/downloads/batches" && method == "POST" {
                let user = body["username"].as_str().unwrap_or_default().to_string();
                let destination = body["options"]["destination"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let files: Vec<String> = body["files"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .map(|f| f["filename"].as_str().unwrap_or_default().to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                let mut state = self.state.lock();
                let mut queued = Vec::new();
                for file in files {
                    state.requested.push((user.clone(), file.clone()));
                    let bytes = self
                        .peers
                        .iter()
                        .find(|p| p.username == user && p.filename == file)
                        .map(|p| p.bytes.clone())
                        .unwrap_or_default();
                    let leaf = file
                        .replace('\\', "/")
                        .rsplit('/')
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    let local = self.root.join(&destination).join(&leaf);
                    std::fs::create_dir_all(local.parent().expect("parent")).expect("mkdir");
                    std::fs::write(&local, &bytes).expect("write");
                    state.ids += 1;
                    let transfer = json!({
                        "id": format!("tr-{}", state.ids),
                        "filename": file,
                        "state": "Completed, Succeeded",
                        "size": bytes.len() as i64,
                        "bytesTransferred": bytes.len() as i64,
                        "percentComplete": 100.0
                    });
                    state
                        .transfers
                        .entry(user.clone())
                        .or_default()
                        .push(transfer.clone());
                    queued.push(transfer);
                }
                return json_ok(
                    json!({"batch": {"username": user, "transfers": queued}, "failures": []}),
                    201,
                );
            }
            if path.starts_with("/api/v0/transfers/downloads/") && method == "GET" {
                let user = segments.get(5).copied().unwrap_or_default();
                let transfers = self.state.lock().transfers.get(user).cloned().unwrap_or_default();
                return json_ok(
                    json!({"username": user, "directories": [{"files": transfers}]}),
                    200,
                );
            }
            if path.starts_with("/api/v0/transfers/downloads/") && method == "DELETE" {
                return ResponseTemplate::new(204);
            }
            ResponseTemplate::new(404)
        }
    }

    struct CandidateRig {
        _dir: tempfile::TempDir,
        _server: MockServer,
        base: Arc<BaseDownloadService>,
        backend: Arc<SoulseekDownloadService>,
        rejected: Arc<RejectedPeerRegistry>,
        bad_copies: Arc<BadCopyRegistry>,
        fix_specs: Arc<FixSpecStore>,
        slskd_state: Arc<Mutex<MiniSlskdState>>,
        settings: Arc<SettingsStore>,
        downloads_root: PathBuf,
    }

    async fn build_candidate_rig(peers: Vec<PeerSpec>, deps: CandidateCheckDeps) -> CandidateRig {
        let dir = tempfile::tempdir().expect("tempdir");
        let downloads_root = dir.path().join("slskd-downloads");
        let music_root = dir.path().join("music");
        std::fs::create_dir_all(&downloads_root).expect("mkdir slskd");
        std::fs::create_dir_all(&music_root).expect("mkdir music");

        let server = MockServer::start().await;
        let slskd_state = Arc::new(Mutex::new(MiniSlskdState::default()));
        Mock::given(any())
            .respond_with(MiniSlskd {
                root: downloads_root.clone(),
                peers,
                state: Arc::clone(&slskd_state),
            })
            .mount(&server)
            .await;

        let soulseek = SoulseekSettings {
            enabled: true,
            base_url: Some(server.uri()),
            username: Some("user".into()),
            password: Some("pass".into()),
            min_file_size_bytes: 0,
            detect_transcodes: false,
            verify_downloads: false,
            download_timeout_seconds: 30,
            ..Default::default()
        };
        let settings = Arc::new(SettingsStore::for_tests(AppSettings {
            soulseek: soulseek.clone(),
            subsonic: SubsonicSettings {
                auto_detect_download_path: false,
                ..Default::default()
            },
            ..Default::default()
        }));
        settings.set_raw("Library:DownloadPath", Some(&music_root.to_string_lossy()));

        let client = SoulseekClient::with_timings(
            &soulseek,
            Timings {
                search_poll_interval: Duration::from_millis(5),
                poll_interval: Duration::from_millis(5),
                min_search_spacing: Duration::ZERO,
                ..Default::default()
            },
        );
        let registry = Arc::new(ExternalIdRegistry::in_memory());
        let rejected = Arc::new(RejectedPeerRegistry::in_memory());
        let bad_copies = Arc::new(BadCopyRegistry::in_memory());
        let fix_specs = Arc::new(FixSpecStore::new());

        let core = DownloadCore {
            settings: Arc::clone(&settings),
            local_library: Arc::new(FakeLocalLibrary::default()),
            metadata: Arc::new(FakeMetadata::default()),
            navidrome_identity: NavidromeIdentityService::new(Arc::clone(&settings), reqwest::Client::new()),
            history: Arc::new(DownloadHistoryService::new(dir.path().join("history.json"))),
            notifications: Arc::new(NotificationService::new(Vec::new(), Arc::clone(&settings), None)),
        };
        let services = DownloadServices {
            concurrency: Some(Arc::new(DownloadConcurrency::new(Arc::clone(&settings)))),
            id_registry: Some(Arc::clone(&registry)),
            ..Default::default()
        };
        let acoust_id = url::Url::parse(&format!("{}/", server.uri())).expect("url");
        let verification = Arc::new(DownloadVerificationService::new(
            Arc::new(AudioFingerprinter::new()),
            Arc::new(AcoustIdClient::new(
                Arc::new(AcoustIdRateLimitHandler::with_base_url(
                    Arc::new(AcoustIdRateLimiter::new()),
                    acoust_id,
                )),
                Arc::clone(&settings),
            )),
            Arc::clone(&settings),
            None,
            None,
        ));
        let parts = SoulseekDownloadParts {
            slskd: client,
            rejected_peers: Arc::clone(&rejected),
            verification,
            youtube: Arc::new(YouTubeResolver::with_base_url(Some(&server.uri()))),
            id_registry: Arc::clone(&registry),
            soulseek_link: None,
            lidarr_imports: None,
            lidarr_fetcher: None,
            spotiflac: None,
            preview_copies: None,
        };
        let (base, backend) = SoulseekDownloadService::build(core, services, parts);
        backend.use_bad_copy_registry(Arc::clone(&bad_copies));
        backend.use_fix_specs(Arc::clone(&fix_specs));
        backend.use_candidate_deps(Arc::new(if deps.integrity_override.is_some() {
            deps
        } else {
            deps.with_sound_audio()
        }));

        CandidateRig {
            _dir: dir,
            _server: server,
            base,
            backend,
            rejected,
            bad_copies,
            fix_specs,
            slskd_state,
            settings,
            downloads_root,
        }
    }

    fn test_profile() -> SearchProfile {
        SearchProfile::new("test", 5, 5_000, 100, 500)
    }

    fn make_download(
        track_id: &str,
        artist: &str,
        title: &str,
        album: &str,
        duration: i32,
        upgrade_search: bool,
        replacing_path: Option<String>,
    ) -> (SoulseekRouting, TrackDownload) {
        let routing = SoulseekRouting {
            kind: RoutingKind::Song,
            artist: Some(artist.to_string()),
            title: Some(title.to_string()),
            album: Some(album.to_string()),
            duration: Some(duration),
            replaces_library_file: true,
            ..Default::default()
        };
        let song = Song {
            id: format!("song-{track_id}"),
            title: title.to_string(),
            artist: artist.to_string(),
            album: album.to_string(),
            duration: Some(duration),
            external_provider: Some("soulseek".to_string()),
            external_id: Some(track_id.to_string()),
            ..Default::default()
        };
        let download = TrackDownload {
            track_id: track_id.to_string(),
            song,
            suppress_notify: true,
            source_override: None,
            upgrade_search,
            replacing_path,
            fetched_from: None,
            fetched_video: None,
            muted: false,
            flac_only: false,
            ahead: false,
            held_files: Vec::new(),
            held_lidarr: Vec::new(),
            held_origins: Vec::new(),
            hold_refusals: 0,
            mornye_refused: false,
            held_progress: Default::default(),
            origin: None,
            gates: Vec::new(),
            live_gates: SharedGates::of(Vec::new()),
            acquisition_key: String::new(),
            ledger: Default::default(),
            requested_by: Vec::new(),
            deny: None,
            keep_anyway: false,
            keep_for: Vec::new(),
            held_for_others: false,
            artist_free: false,
            import_rule: false,
            names_rerun: false,
            expected_seconds: ExpectedSeconds::None,
            lengths: None,
            judged: None,
            passes: None,
            source_state: None,
            pending_candidate: false,
            lossless_member: None,
        };
        (routing, download)
    }

    #[tokio::test]
    async fn t_s4_instrumental_fix_rejects_instrumental_peer_and_lidarr_and_accepts_vocal_peer() {
        let inst_bytes = make_tagged_flac(180, 1, &[]);
        let vocal_bytes = make_tagged_flac(180, 2, &[]);
        let inst_hash = hex::encode(sha2::Sha256::digest(&inst_bytes));
        let vocal_hash = hex::encode(sha2::Sha256::digest(&vocal_bytes));
        let inst_hash_cb = inst_hash.clone();

        let mut deps = CandidateCheckDeps::new();
        deps.vocal_override = Some(Arc::new(move |path, _dur, _lrc| {
            let inst_hash = inst_hash_cb.clone();
            async move {
                let hash = sha256_file(&path).await.unwrap_or_default();
                if hash == inst_hash {
                    VocalVerdict::Absent(vocal_profile(0.24, 0.05))
                } else {
                    VocalVerdict::Present(vocal_profile(0.74, 0.32))
                }
            }
            .boxed()
        }));

        let rig = build_candidate_rig(
            vec![
                PeerSpec {
                    username: "peer-inst".into(),
                    filename: "Music\\Artist\\01 - Song.flac".into(),
                    upload_speed: 3_000_000,
                    bytes: inst_bytes.clone(),
                    seconds: 180,
                },
                PeerSpec {
                    username: "peer-vocal".into(),
                    filename: "Music\\Artist\\01 - Song.flac".into(),
                    upload_speed: 1_000_000,
                    bytes: vocal_bytes.clone(),
                    seconds: 180,
                },
            ],
            deps,
        )
        .await;

        let progress_events = Arc::new(Mutex::new(Vec::<(usize, usize, String)>::new()));
        let progress_sink = Arc::clone(&progress_events);
        let spec = Arc::new(FixSpec {
            fix_id: "fix-s4".into(),
            issue: FixIssue::Instrumental,
            mismatch: None,
            scope: BadCopyScope::Shared,
            bad_sha256: "0000".into(),
            old_vocal_profile: Some(vocal_profile(0.25, 0.05)),
            lrc_text: None,
            expected_duration_s: Some(180.0),
            progress_cb: Some(Arc::new(move |idx, total, stage| {
                progress_sink.lock().push((idx, total, stage.to_string()));
            })),
        });
        let _pin = rig.fix_specs.pin(
            "ext-s4",
            ActiveCandidateContext::new(
                "song-ext-s4",
                Some(spec),
                false,
                false,
                None,
                "Song",
                "Album",
                Some(180.0),
                BadCopyScope::Shared,
                Some(Arc::clone(&rig.bad_copies)),
            ),
        );

        let (routing, mut download) = make_download("ext-s4", "Artist", "Song", "Album", 180, false, None);
        let ct = CancellationToken::new();
        let landed = rig
            .backend
            .download_via_soulseek(&rig.base, &routing, &mut download, &test_profile(), &ct)
            .await
            .expect("peer 2 vocal copy succeeds");

        let landed_hash = sha256_file(Path::new(&landed)).await.expect("hash");
        assert_eq!(landed_hash, vocal_hash);
        assert_eq!(download.song.source_peer.as_deref(), Some("peer-vocal"));
        assert!(
            rig.bad_copies
                .is_rejected(&BadCopyScope::Shared, &inst_hash, None)
                .is_some()
        );
        let scope = SongScope::of_routing("soulseek", "ext-s4", &routing);
        assert!(rig.rejected.is_denied_for_song(
            Some(&scope),
            Some("peer-inst"),
            Some("Music\\Artist\\01 - Song.flac"),
        ));
        let events = progress_events.lock().clone();
        assert!(events.contains(&(1, 2, "searching".into())));
        assert!(events.contains(&(1, 2, "checking".into())));
        assert!(events.contains(&(2, 2, "searching".into())));
        assert!(events.contains(&(2, 2, "checking".into())));

        let lidarr_file = rig.downloads_root.join("lidarr-inst.flac");
        std::fs::write(&lidarr_file, &inst_bytes).expect("write lidarr inst");
        let lidarr_path = lidarr_file.to_string_lossy().into_owned();
        let lidarr_res = rig
            .backend
            .check_lidarr_file(
                &rig.base,
                &routing,
                &mut download,
                &lidarr_path,
                LabelSource::TheFile,
                None,
            )
            .await;
        assert!(lidarr_res.is_err());
        assert!(!lidarr_file.exists());
    }

    #[tokio::test]
    async fn t_s5_clean_fix_rejects_clean_peer_and_accepts_explicit_peer() {
        let clean_bytes = make_tagged_flac(180, 10, &[("TITLE", "Song"), ("ITUNESADVISORY", "2")]);
        let explicit_bytes = make_tagged_flac(180, 11, &[("TITLE", "Song"), ("ITUNESADVISORY", "1")]);
        let clean_hash = hex::encode(sha2::Sha256::digest(&clean_bytes));
        let explicit_hash = hex::encode(sha2::Sha256::digest(&explicit_bytes));

        let rig = build_candidate_rig(
            vec![
                PeerSpec {
                    username: "peer-clean".into(),
                    filename: "Music\\Artist\\01 - Song.flac".into(),
                    upload_speed: 3_000_000,
                    bytes: clean_bytes,
                    seconds: 180,
                },
                PeerSpec {
                    username: "peer-explicit".into(),
                    filename: "Music\\Artist\\01 - Song.flac".into(),
                    upload_speed: 1_000_000,
                    bytes: explicit_bytes,
                    seconds: 180,
                },
            ],
            CandidateCheckDeps::new(),
        )
        .await;

        let spec = Arc::new(FixSpec {
            fix_id: "fix-s5".into(),
            issue: FixIssue::WrongVersion,
            mismatch: Some(WrongVersionKind::Clean),
            scope: BadCopyScope::Shared,
            bad_sha256: "0000".into(),
            old_vocal_profile: None,
            lrc_text: None,
            expected_duration_s: Some(180.0),
            progress_cb: None,
        });
        let _pin = rig.fix_specs.pin(
            "ext-s5",
            ActiveCandidateContext::new(
                "song-ext-s5",
                Some(spec),
                false,
                false,
                None,
                "Song",
                "Album",
                Some(180.0),
                BadCopyScope::Shared,
                Some(Arc::clone(&rig.bad_copies)),
            ),
        );

        let (routing, mut download) = make_download("ext-s5", "Artist", "Song", "Album", 180, false, None);
        let ct = CancellationToken::new();
        let landed = rig
            .backend
            .download_via_soulseek(&rig.base, &routing, &mut download, &test_profile(), &ct)
            .await
            .expect("explicit peer accepted");

        assert_eq!(
            sha256_file(Path::new(&landed)).await.expect("hash"),
            explicit_hash
        );
        assert_eq!(download.song.source_peer.as_deref(), Some("peer-explicit"));
        assert!(
            rig.bad_copies
                .is_rejected(&BadCopyScope::Shared, &clean_hash, None)
                .is_some()
        );
    }

    #[tokio::test]
    async fn t_s6_quality_glitch_rejects_corrupt_peer_and_lidarr_and_accepts_clean_peer() {
        let corrupt_bytes = make_tagged_flac(180, 20, &[]);
        let clean_bytes = make_tagged_flac(180, 21, &[]);
        let corrupt_hash = hex::encode(sha2::Sha256::digest(&corrupt_bytes));
        let clean_hash = hex::encode(sha2::Sha256::digest(&clean_bytes));
        let corrupt_hash_cb = corrupt_hash.clone();

        let mut deps = CandidateCheckDeps::new();
        deps.integrity_override = Some(Arc::new(move |path, _expected| {
            let corrupt_hash = corrupt_hash_cb.clone();
            async move {
                let hash = sha256_file(&path).await.unwrap_or_default();
                if hash == corrupt_hash {
                    IntegrityVerdict::Corrupt {
                        reason: "CRC mismatch".into(),
                        decode_errors: 3,
                        decoded_seconds: 95.0,
                    }
                } else {
                    IntegrityVerdict::Clean {
                        decoded_seconds: 180.0,
                        elapsed_ms: 15,
                    }
                }
            }
            .boxed()
        }));

        let rig = build_candidate_rig(
            vec![
                PeerSpec {
                    username: "peer-corrupt".into(),
                    filename: "Music\\Artist\\01 - Song.flac".into(),
                    upload_speed: 3_000_000,
                    bytes: corrupt_bytes.clone(),
                    seconds: 180,
                },
                PeerSpec {
                    username: "peer-clean".into(),
                    filename: "Music\\Artist\\01 - Song.flac".into(),
                    upload_speed: 1_000_000,
                    bytes: clean_bytes,
                    seconds: 180,
                },
            ],
            deps,
        )
        .await;

        let spec = Arc::new(FixSpec {
            fix_id: "fix-s6".into(),
            issue: FixIssue::QualityGlitch,
            mismatch: None,
            scope: BadCopyScope::Shared,
            bad_sha256: "0000".into(),
            old_vocal_profile: None,
            lrc_text: None,
            expected_duration_s: Some(180.0),
            progress_cb: None,
        });
        let _pin = rig.fix_specs.pin(
            "ext-s6",
            ActiveCandidateContext::new(
                "song-ext-s6",
                Some(spec),
                false,
                false,
                None,
                "Song",
                "Album",
                Some(180.0),
                BadCopyScope::Shared,
                Some(Arc::clone(&rig.bad_copies)),
            ),
        );

        let (routing, mut download) = make_download("ext-s6", "Artist", "Song", "Album", 180, false, None);
        let ct = CancellationToken::new();
        let landed = rig
            .backend
            .download_via_soulseek(&rig.base, &routing, &mut download, &test_profile(), &ct)
            .await
            .expect("clean peer accepted");

        assert_eq!(sha256_file(Path::new(&landed)).await.expect("hash"), clean_hash);
        assert!(
            rig.bad_copies
                .is_rejected(&BadCopyScope::Shared, &corrupt_hash, None)
                .is_some()
        );

        let lidarr_corrupt = rig.downloads_root.join("lidarr-corrupt.flac");
        std::fs::write(&lidarr_corrupt, &corrupt_bytes).expect("write lidarr corrupt");
        let lidarr_path = lidarr_corrupt.to_string_lossy().into_owned();
        let lidarr_res = rig
            .backend
            .check_lidarr_file(
                &rig.base,
                &routing,
                &mut download,
                &lidarr_path,
                LabelSource::TheFile,
                None,
            )
            .await;
        assert!(lidarr_res.is_err());
        assert!(!lidarr_corrupt.exists());
    }

    /// An ordinary download of a song two peers have, the faster one's file answered `first` by
    /// the integrity check and the other's clean: the peer whose file was kept, whether the first
    /// peer's file is refused for the song after, and how many files wait in slskd's folder.
    async fn ordinary_download(first: IntegrityVerdict) -> (Option<String>, bool, usize) {
        // A FLAC with next to nothing after its header has no length to Octo.
        let song = |seed| {
            let mut bytes = make_tagged_flac(180, seed, &[]);
            bytes.resize(64 * 1024, 0);
            bytes
        };
        let first_bytes = song(70);
        let first_hash = hex::encode(sha2::Sha256::digest(&first_bytes));
        let mut deps = CandidateCheckDeps::new();
        deps.integrity_override = Some(Arc::new(move |path, stated| {
            assert_eq!(stated, Some(180.0), "the file's own length is what it is held to");
            let (first_hash, first) = (first_hash.clone(), first.clone());
            async move {
                if sha256_file(&path).await.unwrap_or_default() == first_hash {
                    first
                } else {
                    IntegrityVerdict::Clean {
                        decoded_seconds: 177.0,
                        elapsed_ms: 15,
                    }
                }
            }
            .boxed()
        }));
        let filename = "Music\\Artist\\01 - Song.flac";
        let peer = |username: &str, upload_speed, bytes| PeerSpec {
            username: username.into(),
            filename: filename.into(),
            upload_speed,
            bytes,
            seconds: 180,
        };
        let rig = build_candidate_rig(
            vec![
                peer("peer-first", 3_000_000, first_bytes),
                peer("peer-second", 1_000_000, song(71)),
            ],
            deps,
        )
        .await;
        // Refusals are remembered only while downloads are verified.
        let mut settings = (*rig.settings.current()).clone();
        settings.soulseek.verify_downloads = true;
        settings.soulseek.acoust_id_api_key = "off".into();
        rig.settings.set(settings);

        let (routing, mut download) = make_download("ext-plain", "Artist", "Song", "Album", 180, false, None);
        let landed = rig
            .backend
            .download_via_soulseek(
                &rig.base,
                &routing,
                &mut download,
                &test_profile(),
                &CancellationToken::new(),
            )
            .await
            .expect("a copy is kept");
        assert!(Path::new(&landed).exists());

        let scope = SongScope::of_routing("soulseek", "ext-plain", &routing);
        let refused = rig
            .rejected
            .is_denied_for_song(Some(&scope), Some("peer-first"), Some(filename));
        let files = files_under(&rig.downloads_root.to_string_lossy())
            .expect("listed")
            .len();
        (download.song.source_peer.clone(), refused, files)
    }

    #[tokio::test]
    async fn an_ordinary_download_with_damaged_audio_is_thrown_away_and_the_next_copy_taken() {
        let damaged = IntegrityVerdict::Corrupt {
            reason: "invalid residual".into(),
            decode_errors: 3,
            decoded_seconds: 95.0,
        };
        let (kept_from, refused, files) = ordinary_download(damaged).await;
        assert_eq!(kept_from.as_deref(), Some("peer-second"));
        assert!(refused, "the damaged file is not asked for again");
        assert_eq!(files, 1, "only the kept file is left");
    }

    #[tokio::test]
    async fn an_ordinary_download_with_sound_audio_is_kept() {
        let clean = IntegrityVerdict::Clean {
            decoded_seconds: 177.0,
            elapsed_ms: 15,
        };
        let (kept_from, refused, _) = ordinary_download(clean).await;
        assert_eq!(kept_from.as_deref(), Some("peer-first"));
        assert!(!refused);
    }

    #[tokio::test]
    async fn an_ordinary_download_whose_audio_could_not_be_checked_is_kept() {
        let unknown = IntegrityVerdict::Inconclusive("audio integrity check timed out".into());
        let (kept_from, refused, _) = ordinary_download(unknown).await;
        assert_eq!(kept_from.as_deref(), Some("peer-first"));
        assert!(!refused);
    }

    #[tokio::test]
    async fn t_s7_wrong_version_rejects_exact_master_and_live_and_accepts_studio() {
        let same_master_bytes = make_tagged_flac(180, 30, &[("TITLE", "Song")]);
        let live_bytes = make_tagged_flac(180, 31, &[("TITLE", "Song (Live)")]);
        let studio_bytes = make_tagged_flac(180, 32, &[("TITLE", "Song")]);
        let same_master_hash = hex::encode(sha2::Sha256::digest(&same_master_bytes));
        let live_hash = hex::encode(sha2::Sha256::digest(&live_bytes));
        let studio_hash = hex::encode(sha2::Sha256::digest(&studio_bytes));

        let bad_raw = synthetic_print(0xDEAD_BEEF, 260);
        let good_raw = synthetic_print(0x1357_9BDF, 260);
        let compressed_bad = compress_test_print(&bad_raw);

        let same_master_hash_cb = same_master_hash.clone();
        let bad_raw_cb = bad_raw.clone();
        let good_raw_cb = good_raw.clone();

        let mut deps = CandidateCheckDeps::new();
        deps.raw_print_override = Some(Arc::new(move |path| {
            let same_master_hash = same_master_hash_cb.clone();
            let bad_raw = bad_raw_cb.clone();
            let good_raw = good_raw_cb.clone();
            async move {
                let hash = sha256_file(&path).await.unwrap_or_default();
                if hash == same_master_hash {
                    Some(bad_raw)
                } else {
                    Some(good_raw)
                }
            }
            .boxed()
        }));

        let rig = build_candidate_rig(
            vec![
                PeerSpec {
                    username: "peer-master".into(),
                    filename: "Music\\Artist\\01 - Song.flac".into(),
                    upload_speed: 3_000_000,
                    bytes: same_master_bytes,
                    seconds: 180,
                },
                PeerSpec {
                    username: "peer-live".into(),
                    filename: "Music\\Artist\\01 - Song.flac".into(),
                    upload_speed: 2_000_000,
                    bytes: live_bytes,
                    seconds: 180,
                },
                PeerSpec {
                    username: "peer-studio".into(),
                    filename: "Music\\Artist\\01 - Song.flac".into(),
                    upload_speed: 1_000_000,
                    bytes: studio_bytes,
                    seconds: 180,
                },
            ],
            deps,
        )
        .await;

        rig.bad_copies.record(BadCopyEntry {
            sha256: "9999999999999999999999999999999999999999999999999999999999999999".into(),
            song_id: "song-ext-s7".into(),
            scope: BadCopyScope::Shared,
            role: BadCopyRole::FlaggedOriginal,
            fix_id: "fix-s7".into(),
            issue: "wrongVersion".into(),
            fingerprint_rule: FingerprintRule::ExactMasterOnly(compressed_bad),
            peer: None,
            filename: None,
            recorded_utc: Utc::now(),
        });

        let spec = Arc::new(FixSpec {
            fix_id: "fix-s7".into(),
            issue: FixIssue::WrongVersion,
            mismatch: Some(WrongVersionKind::LiveOrAcoustic),
            scope: BadCopyScope::Shared,
            bad_sha256: "9999999999999999999999999999999999999999999999999999999999999999".into(),
            old_vocal_profile: None,
            lrc_text: None,
            expected_duration_s: Some(180.0),
            progress_cb: None,
        });
        let _pin = rig.fix_specs.pin(
            "ext-s7",
            ActiveCandidateContext::new(
                "song-ext-s7",
                Some(spec),
                false,
                false,
                None,
                "Song",
                "Album",
                Some(180.0),
                BadCopyScope::Shared,
                Some(Arc::clone(&rig.bad_copies)),
            ),
        );

        let (routing, mut download) = make_download("ext-s7", "Artist", "Song", "Album", 180, false, None);
        let ct = CancellationToken::new();
        let landed = rig
            .backend
            .download_via_soulseek(&rig.base, &routing, &mut download, &test_profile(), &ct)
            .await
            .expect("studio peer accepted after master and live rejected");

        assert_eq!(sha256_file(Path::new(&landed)).await.expect("hash"), studio_hash);
        assert_eq!(download.song.source_peer.as_deref(), Some("peer-studio"));
        assert!(
            rig.bad_copies
                .is_rejected(&BadCopyScope::Shared, &same_master_hash, None)
                .is_some()
        );
        assert!(
            rig.bad_copies
                .is_rejected(&BadCopyScope::Shared, &live_hash, None)
                .is_some()
        );
        let requested = rig.slskd_state.lock().requested.clone();
        assert_eq!(requested.len(), 3);
    }

    #[tokio::test]
    async fn t_s8_better_quality_vocal_drop_guard_rejects_instrumental_and_skips_intentional_instrumentals() {
        let orig_bytes = make_tagged_flac(180, 40, &[]);
        let drop_bytes = make_tagged_flac(180, 41, &[]);
        let good_bytes = make_tagged_flac(180, 42, &[]);
        let drop_hash = hex::encode(sha2::Sha256::digest(&drop_bytes));
        let good_hash = hex::encode(sha2::Sha256::digest(&good_bytes));
        let drop_hash_cb = drop_hash.clone();
        let vocal_calls = Arc::new(AtomicUsize::new(0));
        let vocal_calls_cb = Arc::clone(&vocal_calls);

        let mut deps = CandidateCheckDeps::new();
        deps.vocal_override = Some(Arc::new(move |path, _dur, _lrc| {
            let drop_hash = drop_hash_cb.clone();
            let calls = Arc::clone(&vocal_calls_cb);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let hash = sha256_file(&path).await.unwrap_or_default();
                if hash == drop_hash {
                    VocalVerdict::Absent(vocal_profile(0.22, 0.04))
                } else {
                    VocalVerdict::Present(vocal_profile(0.72, 0.30))
                }
            }
            .boxed()
        }));

        let rig = build_candidate_rig(
            vec![
                PeerSpec {
                    username: "peer-inst-upgrade".into(),
                    filename: "Music\\Artist\\01 - Song.flac".into(),
                    upload_speed: 3_000_000,
                    bytes: drop_bytes.clone(),
                    seconds: 180,
                },
                PeerSpec {
                    username: "peer-vocal-upgrade".into(),
                    filename: "Music\\Artist\\01 - Song.flac".into(),
                    upload_speed: 1_000_000,
                    bytes: good_bytes,
                    seconds: 180,
                },
            ],
            deps.clone(),
        )
        .await;

        let orig_path = rig.downloads_root.join("existing-original.flac");
        std::fs::write(&orig_path, &orig_bytes).expect("write original");
        let orig_str = orig_path.to_string_lossy().into_owned();

        let _pin = rig.fix_specs.pin(
            "ext-s8",
            ActiveCandidateContext::new(
                "song-ext-s8",
                None,
                true,
                false,
                Some(orig_str.clone()),
                "Song",
                "Album",
                Some(180.0),
                BadCopyScope::Shared,
                Some(Arc::clone(&rig.bad_copies)),
            ),
        );

        let (routing, mut download) = make_download(
            "ext-s8",
            "Artist",
            "Song",
            "Album",
            180,
            true,
            Some(orig_str.clone()),
        );
        let ct = CancellationToken::new();
        let landed = rig
            .backend
            .download_via_soulseek(&rig.base, &routing, &mut download, &test_profile(), &ct)
            .await
            .expect("vocal replacement accepted");

        assert_eq!(sha256_file(Path::new(&landed)).await.expect("hash"), good_hash);
        assert_eq!(download.song.source_peer.as_deref(), Some("peer-vocal-upgrade"));
        assert!(
            rig.bad_copies
                .is_rejected(&BadCopyScope::Shared, &drop_hash, None)
                .is_some()
        );

        assert!(is_explicit_instrumental_song("Midnight (Instrumental)", "Album"));
        let calls_before = vocal_calls.load(Ordering::SeqCst);
        let drop_file = rig.downloads_root.join("drop-cand.flac");
        std::fs::write(&drop_file, &drop_bytes).expect("write drop");
        let intentional_inst = evaluate_better_quality_vocal_guard(
            false,
            &orig_path,
            "Midnight (Instrumental)",
            "Album",
            180.0,
            &drop_file,
            180.0,
            None,
            None,
            &deps,
        )
        .await;
        assert_eq!(intentional_inst, CandidateCheckOutcome::Accept);
        assert_eq!(vocal_calls.load(Ordering::SeqCst), calls_before);

        let any_quality_outcome = evaluate_better_quality_vocal_guard(
            true, &orig_path, "Song", "Album", 180.0, &drop_file, 180.0, None, None, &deps,
        )
        .await;
        assert_eq!(any_quality_outcome, CandidateCheckOutcome::Accept);
        assert_eq!(vocal_calls.load(Ordering::SeqCst), calls_before);
    }

    #[tokio::test]
    async fn instrumental_fix_rejects_inconclusive_vocal_verdict_and_advances_to_next_peer() {
        let inconclusive_bytes = make_tagged_flac(180, 50, &[]);
        let vocal_bytes = make_tagged_flac(180, 51, &[]);
        let inconclusive_hash = hex::encode(sha2::Sha256::digest(&inconclusive_bytes));
        let vocal_hash = hex::encode(sha2::Sha256::digest(&vocal_bytes));
        let inconclusive_hash_cb = inconclusive_hash.clone();

        let mut deps = CandidateCheckDeps::new();
        deps.vocal_override = Some(Arc::new(move |path, _dur, _lrc| {
            let inconclusive_hash = inconclusive_hash_cb.clone();
            async move {
                let hash = sha256_file(&path).await.unwrap_or_default();
                if hash == inconclusive_hash {
                    VocalVerdict::Inconclusive("ffmpeg timed out".into())
                } else {
                    VocalVerdict::Present(vocal_profile(0.75, 0.30))
                }
            }
            .boxed()
        }));

        let rig = build_candidate_rig(
            vec![
                PeerSpec {
                    username: "peer-timeout".into(),
                    filename: "Music\\Artist\\01 - Song.flac".into(),
                    upload_speed: 3_000_000,
                    bytes: inconclusive_bytes,
                    seconds: 180,
                },
                PeerSpec {
                    username: "peer-vocal-ok".into(),
                    filename: "Music\\Artist\\01 - Song.flac".into(),
                    upload_speed: 1_000_000,
                    bytes: vocal_bytes,
                    seconds: 180,
                },
            ],
            deps,
        )
        .await;

        let spec = Arc::new(FixSpec {
            fix_id: "fix-inconclusive".into(),
            issue: FixIssue::Instrumental,
            mismatch: None,
            scope: BadCopyScope::Shared,
            bad_sha256: "0000".into(),
            old_vocal_profile: Some(vocal_profile(0.24, 0.04)),
            lrc_text: None,
            expected_duration_s: Some(180.0),
            progress_cb: None,
        });
        let _pin = rig.fix_specs.pin(
            "ext-inconclusive",
            ActiveCandidateContext::new(
                "song-inconclusive",
                Some(spec),
                false,
                false,
                None,
                "Song",
                "Album",
                Some(180.0),
                BadCopyScope::Shared,
                Some(Arc::clone(&rig.bad_copies)),
            ),
        );

        let (routing, mut download) =
            make_download("ext-inconclusive", "Artist", "Song", "Album", 180, false, None);
        let ct = CancellationToken::new();
        let landed = rig
            .backend
            .download_via_soulseek(&rig.base, &routing, &mut download, &test_profile(), &ct)
            .await
            .expect("peer 2 vocal copy succeeds after peer 1 inconclusive rejection");

        assert_eq!(sha256_file(Path::new(&landed)).await.expect("hash"), vocal_hash);
        assert_eq!(download.song.source_peer.as_deref(), Some("peer-vocal-ok"));
        assert!(
            rig.bad_copies
                .is_rejected(&BadCopyScope::Shared, &inconclusive_hash, None)
                .is_none(),
            "inconclusive vocal verdict must not permanently poison sha256 in bad_copies"
        );
        let scope = SongScope::of_routing("soulseek", "ext-inconclusive", &routing);
        assert!(
            !rig.rejected.is_denied_for_song(
                Some(&scope),
                Some("peer-timeout"),
                Some("Music\\Artist\\01 - Song.flac"),
            ),
            "inconclusive vocal verdict must not permanently deny the peer"
        );
    }

    #[tokio::test]
    async fn wrong_song_and_manual_pick_do_not_trigger_better_quality_vocal_drop_guard() {
        let orig_bytes = make_tagged_flac(180, 60, &[]);
        let cand_bytes = make_tagged_flac(180, 61, &[]);
        let cand_hash = hex::encode(sha2::Sha256::digest(&cand_bytes));
        let vocal_calls = Arc::new(AtomicUsize::new(0));
        let vocal_calls_cb = Arc::clone(&vocal_calls);

        let mut deps = CandidateCheckDeps::new();
        deps.vocal_override = Some(Arc::new(move |_path, _dur, _lrc| {
            let calls = Arc::clone(&vocal_calls_cb);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                VocalVerdict::Absent(vocal_profile(0.20, 0.03))
            }
            .boxed()
        }));

        let rig = build_candidate_rig(
            vec![PeerSpec {
                username: "peer-picked".into(),
                filename: "Music\\Artist\\01 - Song.flac".into(),
                upload_speed: 2_000_000,
                bytes: cand_bytes.clone(),
                seconds: 180,
            }],
            deps,
        )
        .await;

        let orig_path = rig.downloads_root.join("orig-wrong-song.flac");
        std::fs::write(&orig_path, &orig_bytes).expect("write original");
        let orig_str = orig_path.to_string_lossy().into_owned();

        let _pin_wrong = rig.fix_specs.pin(
            "ext-wrong-song",
            ActiveCandidateContext::new(
                "song-wrong",
                None,
                false,
                false,
                Some(orig_str.clone()),
                "Song",
                "Album",
                Some(180.0),
                BadCopyScope::Shared,
                Some(Arc::clone(&rig.bad_copies)),
            ),
        );
        let (routing_wrong, mut dl_wrong) = make_download(
            "ext-wrong-song",
            "Artist",
            "Song",
            "Album",
            180,
            false,
            Some(orig_str.clone()),
        );
        let landed_wrong = rig
            .backend
            .download_via_soulseek(
                &rig.base,
                &routing_wrong,
                &mut dl_wrong,
                &test_profile(),
                &CancellationToken::new(),
            )
            .await
            .expect("wrong song bypasses better quality vocal guard");
        assert_eq!(
            sha256_file(Path::new(&landed_wrong)).await.expect("hash"),
            cand_hash
        );
        assert_eq!(vocal_calls.load(Ordering::SeqCst), 0);

        let _pin_pick = rig.fix_specs.pin(
            "ext-manual-pick",
            ActiveCandidateContext::new(
                "song-manual-pick",
                None,
                false,
                false,
                Some(orig_str.clone()),
                "Song",
                "Album",
                Some(180.0),
                BadCopyScope::Shared,
                Some(Arc::clone(&rig.bad_copies)),
            ),
        );
        let (routing_pick, mut dl_pick) = make_download(
            "ext-manual-pick",
            "Artist",
            "Song",
            "Album",
            180,
            true,
            Some(orig_str),
        );
        let landed_pick = rig
            .backend
            .download_via_soulseek(
                &rig.base,
                &routing_pick,
                &mut dl_pick,
                &test_profile(),
                &CancellationToken::new(),
            )
            .await
            .expect("manual pickFoundSong bypasses better quality vocal guard");
        assert_eq!(
            sha256_file(Path::new(&landed_pick)).await.expect("hash"),
            cand_hash
        );
        assert_eq!(vocal_calls.load(Ordering::SeqCst), 0);
    }
}
