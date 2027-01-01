//! The heart acquisition coordinator: which source a heart or a play is handed to.

use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use futures::FutureExt;
use octo_core::common::dotnet::{eq_ignore_case, to_lower_invariant};
use octo_core::fingerprint::heart_gate::{
    Acceptance, AcquisitionOrigin, GateVerdict, HeardReading, HeardRecord, HeardRecording, HeardSource,
    HeartGate, WaitingFor,
};
use octo_core::i18n::Lang;
use octo_core::models::domain::Album;
use octo_core::settings::{DownloadSource, HeartDownloadSource, SettingsStore};
use octo_gate_ticket::once_channel;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use super::TrackAcquisitionQueue;
use super::acquisition_tracker::key_of;
use super::album_gates::{
    AlbumGate, AlbumGateHold, AlbumGateTrack, AlbumGates, TrackFiling, tracks_wait_line,
};
use super::album_heart_store::{AlbumHeart, AlbumHeartStore};
use super::folder_token::FileState;
use super::gate_parked_store::{
    GateParkedRecord, ParkedRequestRecord, ParkedSettleRecord, RequestWait, SettleOrigin,
    StoredAcquisitionTarget,
};
use super::heart_take_back::{HeartBook, HeartRun, Pair};
use super::listening_plays::ListeningPlays;
use super::soulseek_hold_store::{HeldAlbumTrack, HeldLidarrFile, Holder};
use super::track_acquisition_queue::{
    AcquisitionOutcome, AcquisitionRequest, Completion, CompletionLevel, QueueCancelled, QueueGateClosed,
    QueueTakenBack, ReentryRunner,
};
use super::{
    AcquisitionHeld, AcquisitionState, AcquisitionTarget, AcquisitionTracker, HeldAcquisition, HeldFiles,
    HeldKind, LosslessMember, SoulseekHoldStore, StarOnArrival,
};
use crate::services::common::base_download_service::placement::fatal_storage_message;
use crate::services::common::base_download_service::{PERSON_OWNED, PersonOwned};
use crate::services::family::{FamilyPool, LibraryScope, LibraryWriteGate, WriteDecision};
use crate::services::fingerprint::MusicBrainzClient;
use crate::services::fingerprint::acoust_id_rate_limiter::{AcoustIdRateLimiter, LookupClass};
use crate::services::fingerprint::catalog_clip::ClipAsk;
use crate::services::fingerprint::checked_videos::{CheckedVideos, NoteKey};
use crate::services::fingerprint::download_verification_service::{
    ANOTHER_SONG_PLAYED, LabelSource, NEVER_PLAYED, SOUND_NOT_READ_BY_OCTO,
};
use crate::services::fingerprint::imitation_play::{Imitated, ImitationHold, LaneWait};
use crate::services::fingerprint::music_brainz_client::HeartBusy;
use crate::services::gate::{
    self, CheckAbort, CheckAnswer, DeadlineEnd, Exit, GateCancel, GateCancelled, GatedFsError, LoopOutcome,
    ReadAnswers, RootFileError, RootHandle, RootSend, RootSignal, Target, TargetSet, UNROOTED, Unlocked,
    gated_fs, is_gate_cancelled, root_channel,
};
use crate::services::i_download_service::IDownloadService;
use crate::services::i_music_metadata_service::IMusicMetadataService;
use crate::services::imports::trickle_worker::{CheckLaterReason, TrickleCheckLater, WAITING_FOR_ANSWER};
use crate::services::library::heart_ownership::{AlbumHeartCheck, PersonAlbum};
use crate::services::library::{HeartOwnership, OwnedCopy};
use crate::services::lidarr::{ILidarrHeartAcquisitionService, LidarrWaits, NOT_BROUGHT_YET, StillFetched};
use crate::services::prefetch::heard_samples::STUCK_ROUNDS;
use crate::services::prefetch::{HeardSamples, PrefetchedFiles};
use crate::services::soulseek::soulseek_link::SoulseekLinkState;
use crate::services::soulseek::{ExternalIdRegistry, ISoulseekLink};

/// What one heart's or play's gate came to before its sources run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateStart {
    /// Run the sources, judging every file with this gate.
    Ready(HeartGate),
    /// Hold before any source runs, with the line the downloads row shows. `question` is the
    /// MusicBrainz question that did not answer, when that is what it waits for: its answer
    /// resumes the hold.
    Hold {
        gate: HeartGate,
        waiting_for: WaitingFor,
        line: String,
        question: Option<String>,
    },
}

/// One holder's gate as the chain reads it, with what a heart's imitation of a play left on the
/// holder.
#[derive(Debug)]
pub struct HolderGate {
    pub start: GateStart,
    pub imitated: Imitated,
}

/// The ready gates of a chain, the holders they are for (with what each gate's imitation left on
/// them, in the gates' order), and the holds on the copies those imitations made.
#[derive(Debug, Default)]
struct GatesUp {
    gates: Vec<HeartGate>,
    holders: Vec<Holder>,
    copies: Vec<ImitationHold>,
}

/// Builds each heart's, play's or import's gate before its sources run, one per person who
/// asked, from what they heard. Without one every acquisition runs with no gate, which keeps
/// the shipped checks.
#[async_trait]
pub trait HeartGates: Send + Sync {
    async fn build(
        &self,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        origin: AcquisitionOrigin,
    ) -> GateStart;

    /// One holder's gate as [`Self::build`] builds it, with what a heart's imitation of a play
    /// left on the holder: the videos tried, whether YouTube did not answer, the video a first
    /// gone answer waits on, and the hold on the imitation's copy. `lane_wait` is told when the
    /// imitation waits for its turn; `ask` is what the catalog's clip may ask. Without a way of its
    /// own, the holder keeps what it had.
    async fn build_imitating(
        &self,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        origin: AcquisitionOrigin,
        lane_wait: LaneWait,
        ask: ClipAsk,
    ) -> HolderGate {
        let _ = (lane_wait, ask);
        HolderGate {
            start: self.build(provider, external_id, holder, origin).await,
            imitated: Imitated::of(holder),
        }
    }

    async fn build_imitating_with_fallback(
        &self,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        origin: AcquisitionOrigin,
        lane_wait: LaneWait,
        ask: ClipAsk,
        allow_catalog_fallback: bool,
    ) -> HolderGate {
        let _ = allow_catalog_fallback;
        self.build_imitating(provider, external_id, holder, origin, lane_wait, ask)
            .await
    }

    /// The videos `user`'s imitation of a play tried for the song join their tries in every hold
    /// of it they are in. Without a way of its own, nothing.
    fn keep_tries(&self, _provider: &str, _external_id: &str, _user: &str, _tries: &[String]) {}

    /// `user` was filed in the hold `record`: what their gate took is kept with it, and what the
    /// hold waits for is asked again until it answers.
    fn on_filed(&self, _record: &HeldAcquisition, _user: &str) {}

    /// The hold `key` runs again once `waiting_for` answers for `user` (who heard `heard`;
    /// `question` the MusicBrainz question that did not answer), whatever the hold itself waits
    /// for: a held album track whose check of a new play met a busy answer keeps that play.
    fn wake_for(
        &self,
        _key: &str,
        _waiting_for: WaitingFor,
        _user: &str,
        _heard: Option<&HeardRecord>,
        _question: Option<String>,
        _class: LookupClass,
    ) {
    }

    /// Opens one heard-master round per gate for one pass of the chain over the acquisition
    /// `acquisition_key`; the rounds end when what this returns is dropped.
    fn open_rounds(&self, _acquisition_key: &str, _gates: &[HeartGate]) -> Box<dyn Send> {
        Box::new(())
    }

    /// The open rounds of `acquisition_key` give their heard-copy places back before the chain
    /// waits in the queue; the next check makes each copy again.
    fn pause_rounds(&self, _acquisition_key: &str) {}

    /// Whether `gate` proves the person's library copy at `path` is the version they heard: its
    /// own clear reading against R, or the very master that played. Without a way to judge it,
    /// an owned copy never counts.
    async fn owned_passes(&self, _path: &str, _gate: &HeartGate) -> bool {
        false
    }

    /// Whether the song is a discovery row pinned to its own SoundCloud or Bandcamp source, whose
    /// library copy needs no catalog proof. The default says no such source.
    fn owns_pinned_track(&self, _provider: &str, _external_id: &str) -> bool {
        false
    }

    /// Works out the expectation of each of `gates` built or saved without one, over the song
    /// `external_id`'s routing, before a held or landed file is judged by them: a file is judged
    /// now, so a catalog that cannot answer gives the bulk lane's answer. Without a way of its
    /// own, nothing changes.
    async fn settle_expectations(&self, external_id: &str, gates: &mut [HeartGate]) {
        let _ = (external_id, gates);
    }

    /// The names and aliases of the artists a search by `artist`'s name found, as MusicBrainz is
    /// known to have answered it (never asked now): what a library copy in another script is
    /// searched by beside R's own names.
    fn searched_names(&self, _artist: &str) -> Vec<String> {
        Vec::new()
    }

    /// One holder's gate for a track whose recording is known (a hearted album's track): what
    /// they heard is read against `r`, and no album context is read for it. Without a way of its
    /// own, the gate is built as any other. `track_seconds`, the catalog's length of the track, is
    /// the gate's expectation when it is above zero.
    async fn build_for_track(
        &self,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        origin: AcquisitionOrigin,
        r: &HeardRecording,
        track_seconds: Option<i32>,
    ) -> GateStart {
        let _ = (r, track_seconds);
        self.build(provider, external_id, holder, origin).await
    }

    /// Judges one held file of a hearted album's track with these gates by the album's rule, its
    /// labels read from `labels`, fetching nothing else: one verdict per gate. `acquisition_key`
    /// finds each person's open heard-master round. Without a way to judge it, no gate judges it
    /// and it stays held.
    async fn judge_held(
        &self,
        _path: &str,
        _labels: LabelSource,
        _acquisition_key: &str,
        _gates: &[HeartGate],
    ) -> Vec<GateVerdict> {
        Vec::new()
    }

    /// Judges a file with each gate as a fresh download's file is judged, its labels read from
    /// `labels`: a file another acquisition landed, which these gates' chain joined and nobody
    /// judged for them, or a held album track's file for those in it by their heart of the song.
    /// One verdict per gate. `acquisition_key` finds each person's open heard-master round.
    /// Without a way to judge it, no gate judges it.
    async fn judge_landed(
        &self,
        _path: &str,
        _labels: LabelSource,
        _acquisition_key: &str,
        _gates: &[HeartGate],
    ) -> Vec<GateVerdict> {
        Vec::new()
    }

    /// Files one file of a hearted album's whole import among the gate's `unfilled` tracks (their
    /// places in its list) by its own sound, its labels read from `labels`: where it is filed and,
    /// for a file that lands, the verdict it is tagged by. Without a way to judge it, nothing
    /// proves it is any of them.
    async fn file_album_file(
        &self,
        _path: &std::path::Path,
        _labels: LabelSource,
        _gate: &AlbumGate,
        _unfilled: &[usize],
        _acquisition_key: &str,
    ) -> (TrackFiling, Option<octo_core::fingerprint::VerificationResult>) {
        (
            TrackFiling::Refuse(octo_core::fingerprint::heart_gate::Refusal::Unknown),
            None,
        )
    }
}

/// The coordinator's optional collaborators, each `None` by default.
#[derive(Default, Clone)]
pub struct HeartCoordinatorExtras {
    /// The chain is the only place that knows which failure is the last, so it is the one that
    /// reports it. Without one, nothing is reported.
    pub tracker: Option<Arc<AcquisitionTracker>>,
    pub id_registry: Option<Arc<ExternalIdRegistry>>,
    /// Without one nothing waits for Soulseek, which is how it always was.
    pub soulseek: Option<Arc<dyn ISoulseekLink>>,
    pub holds: Option<Arc<SoulseekHoldStore>>,
    /// Without it every heart goes down the chain, and the download itself notices a song that
    /// is already there, as before.
    pub owned: Option<Arc<HeartOwnership>>,
    pub stars: Option<Arc<StarOnArrival>>,
    /// The songs fetched ahead: a heart on one is kept at once, without the source chain.
    pub ahead: Option<Arc<dyn PrefetchedFiles>>,
    /// Builds each asker's gate before the sources run. Without it no gate is built and nothing
    /// holds for an answer.
    pub gates: Option<Arc<dyn HeartGates>>,
    /// Asks a hold's MusicBrainz question again until it answers, which resumes the hold.
    pub music_brainz: Option<Arc<MusicBrainzClient>>,
    /// What people heard: a hold keeps their heard copies, and a heart of a song waiting on the
    /// shim starts a round.
    pub heard: Option<Arc<HeardSamples>>,
    /// Whether AcoustID is on. Without it, it counts as on.
    pub acoust_id_on: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Wait for lossless on play as the response builder froze it. Without it, off.
    pub frozen_lossless: Option<bool>,
    /// Files kept as heard, checked again when their song is hearted and after each heart a gate
    /// proves. Without it nothing is checked again.
    pub kept: Option<Arc<crate::services::library::upgrade_queue::KeptRechecks>>,
    /// The gates of the album chains that run now, which every source's check point files an
    /// album's tracks by. Without it an album heart's tracks keep the checks they had.
    pub album_gates: Option<Arc<AlbumGates>>,
    /// The catalog a hearted album's tracks are listed from; without it, Family's.
    pub metadata: Option<Arc<dyn IMusicMetadataService>>,
    /// The library's own record of each file it placed, which says whose keep a kept file is.
    /// Without it, no keep counts as landed before a restart.
    pub library: Option<Arc<dyn crate::services::local::ILocalLibraryService>>,
    /// Whether Deezer's last call answered: the count of times it answered again after a call it
    /// did not answer, or None while its last call went unanswered. Without it, a hold for Deezer
    /// waits for the next such answer.
    pub deezer_answering: Option<Arc<dyn Fn() -> Option<u64> + Send + Sync>>,
    /// The notes of each song heart's final clip check: a replay of the same video skips its run,
    /// and the row says a replay will not change it. Without it, every replay runs, as before.
    pub checked: Option<Arc<CheckedVideos>>,
}

/// How one song's heart chain ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackOutcome {
    /// A direct source got it; the file is here (a pool file for a member).
    Landed(String),
    /// The library (in the scope the chain looked in) already had it; it was favorited.
    AlreadyThere,
    /// Lidarr took it on, for the shared library.
    HandedToLidarr,
    /// Every source failed, with the last one's reason.
    Failed(String),
    /// The heart holds for this, its files in the one hold path.
    Held(WaitingFor),
    /// Nothing could be proven, so the heard audio itself was kept; the file is here.
    KeptAsHeard(String),
    /// The person took the heart back; the chain stopped before its next step.
    TakenBack,
}

/// Where a person's own heart, held or resumed, goes now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeartTarget {
    /// Into this library.
    Library(AcquisitionTarget),
    /// Nowhere for now: no chain runs for them, and their place in a hold stays. The words say
    /// what Octo waits until.
    Refused(String),
}

/// Carried by a chain re-entering from a persisted `gate-parked.json` record so its first enqueue
/// preserves its original arrival order and bypasses the bounded star channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reentry {
    pub kept: u64,
}

/// Which durability mechanism owns a chain across restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChainRestart {
    /// Persisted in `gate-parked.json` when parked or waiting at a chain gate wait.
    GateList,
    /// Owned by another canonical store (hold records, album hearts, trickle queue, or requests).
    Own,
}

/// Key indexing a pending re-entry `HeartRun` registered at startup before its record re-enters.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ReentryRunKey {
    Request {
        song_key: String,
        person: String,
        origin: AcquisitionOrigin,
    },
    Settle {
        song_key: String,
        person: String,
        pool_path: String,
    },
}

/// Optional callback checking whether a family request is still approved before linking a parked
/// settle record.
pub type RequestApprovalCheck = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Outcome of awaiting a request completion on a heart chain.
pub(super) enum ChainWait {
    Outcome(AcquisitionOutcome),
    TakenBack,
    Cancelled,
}

/// Whether a gate or a download holding for `waiting_for` files a hold record for `origin`.
/// Plays never hold, and neither does a family request, whose own state answers the member; an
/// import waiting for MusicBrainz or Deezer is put back on the trickle instead, to be asked again
/// on its next turn.
pub(crate) fn files_hold(origin: AcquisitionOrigin, waiting_for: WaitingFor) -> bool {
    match origin {
        AcquisitionOrigin::Play | AcquisitionOrigin::Request => false,
        AcquisitionOrigin::Import => !trickle_waits(waiting_for),
        _ => true,
    }
}

/// Whether a chain waiting out a Soulseek outage files a hold record for `origin`, so a restart
/// runs it again. A play never holds; a family request and an import wait in memory, since the
/// approved request and the import's job each start again after a restart by their own way.
fn files_outage_hold(origin: AcquisitionOrigin) -> bool {
    !matches!(
        origin,
        AcquisitionOrigin::Play | AcquisitionOrigin::Request | AcquisitionOrigin::Import
    )
}

/// The line of a hold place whose person's music may not be fetched until `until`.
fn refused_wait_line(until: &str) -> String {
    format!("Octo is waiting until {until}")
}

/// Who a hold that runs as one runs for: the person it is requested by while they are still in
/// it, else the first person left in it.
fn requester(record: &HeldAcquisition) -> Option<String> {
    let still_in = |user: &str| {
        record.holders.is_empty()
            || record
                .holders
                .iter()
                .any(|holder| eq_ignore_case(holder.user.trim(), user))
    };
    record
        .requested_by
        .as_deref()
        .map(str::trim)
        .filter(|user| !user.is_empty() && still_in(user))
        .map(str::to_string)
        .or_else(|| {
            record
                .holders
                .first()
                .map(|holder| holder.user.trim().to_string())
        })
        .filter(|user| !user.is_empty())
}

/// Whether an import waiting for this goes back on the trickle: an answer from MusicBrainz or
/// Deezer, or a sound `fpcalc` could not read, which the trickle's next turn tries again.
fn trickle_waits(waiting_for: WaitingFor) -> bool {
    matches!(
        waiting_for,
        WaitingFor::MusicBrainz | WaitingFor::Deezer | WaitingFor::SoundUnread
    )
}

/// What a chain notes in `filed` for a holder whose gate did not pass the file that landed: they
/// stay where they were.
const STAYS: &str = "";

/// The downloads line of a heart that kept the heard audio, while a source can look for better.
pub const KEPT_AS_HEARD: &str =
    "Kept the version you heard. Octo keeps looking for a better copy it can prove";
/// The downloads line of a heart that kept the heard audio when none of its sources can search.
pub const KEPT_NO_SOURCE: &str =
    "Kept the version you heard. Add Soulseek or Mornye in your sources so Octo can look for a better copy";
/// The downloads line of a heart that kept the heard audio after a copy AcoustID could not tell
/// apart from another version.
pub const KEPT_UNDECIDED: &str =
    "Kept the version you heard: Octo could not prove which version this copy is";
/// The downloads line of a heart whose heard audio is gone with nothing proven.
pub const HEARD_GONE: &str = "Octo could not find a copy it can prove is the version you heard";
/// The downloads line of a heart over a library copy nothing proves, the heard audio kept beside it.
pub const KEPT_BESIDE_OWNED: &str = "You already had a copy; Octo kept the version you heard beside it";
/// The downloads line of a play over a library copy: nothing is downloaded.
pub const PLAY_OVER_OWNED: &str =
    "You already have this song; Octo could not check it is the version you heard";
/// The downloads line of a heart that waited for MusicBrainz, which gave up on its question, and
/// ended with nothing.
pub const MUSIC_BRAINZ_GAVE_UP: &str = "MusicBrainz could not answer for this song";
/// [`KEPT_AS_HEARD`] for a heart nobody played: the version Octo plays was kept.
pub const KEPT_AS_HEARD_BY_OCTO: &str =
    "Kept the version Octo plays for this song. Octo keeps looking for a better copy it can prove";
/// [`KEPT_NO_SOURCE`] for a heart nobody played.
pub const KEPT_NO_SOURCE_BY_OCTO: &str = "Kept the version Octo plays for this song. Add Soulseek or Mornye in your sources so Octo can look for a better copy";
/// [`KEPT_UNDECIDED`] for a heart nobody played.
pub const KEPT_UNDECIDED_BY_OCTO: &str =
    "Kept the version Octo plays for this song: Octo could not prove which version this copy is";
/// [`KEPT_BESIDE_OWNED`] for a heart nobody played.
pub const KEPT_BESIDE_OWNED_BY_OCTO: &str =
    "You already had a copy; Octo kept the version it plays for this song beside it";
/// [`HEARD_GONE`] for a heart nobody played.
pub const HEARD_GONE_BY_OCTO: &str = "Octo could not find a copy it can prove is this song";
/// The downloads line of a heart whose imitation of a play YouTube did not answer for.
pub const IMITATION_WAITS: &str = "Waiting for YouTube to check this song";
/// The downloads line of a heart nobody played whose song YouTube has no video of.
pub const NO_VIDEO_YET: &str = "YouTube has no video of this song to check it by yet";
/// The downloads line of a heart whose imitation of a play waits for its turn.
pub const GETTING_YOUTUBE_AUDIO: &str = "Getting the song's YouTube audio to check it";
/// The line of a keep of the version Octo plays whose song plays another video now: the heart
/// runs again and checks that video.
pub const VIDEO_CHANGED: &str = "The song plays another YouTube video now; Octo checks that one";
/// `waiting_line(AcoustIdOff)` for the song's YouTube audio Octo streamed itself.
pub const ACOUST_ID_OFF_BY_OCTO: &str = "AcoustID is off, so Octo cannot check the song's YouTube audio";
/// `waiting_line(NotYetProven)` for a hold whose record Octo made itself.
pub const NOT_YET_PROVEN_BY_OCTO: &str =
    "Octo could not prove a copy against the song's YouTube audio yet; it checks again later";

/// How a heart's chain ended when no source brought a file its gates passed.
struct ChainEnd<'a> {
    holders: &'a [Holder],
    gates: &'a [HeartGate],
    /// A file a gate could not tell apart from another version was passed over.
    undecided: bool,
    /// The library already had a copy nothing proved is the version heard.
    beside_owned: bool,
    /// The sources the chain ran.
    steps: &'a [HeartDownloadSource],
    /// The last source's reason.
    reason: String,
}

/// The gates that keep the heard audio itself: each judges only the very audio its person heard,
/// by its identity, so nothing but that copy can pass, and no other video is tried for it.
fn keep_gates(gates: &[HeartGate]) -> Vec<HeartGate> {
    gates
        .iter()
        .filter(|gate| gate.heard.is_some())
        .map(|gate| HeartGate {
            reading: HeardReading::OnlyHeardOrMaster,
            ..gate.clone()
        })
        .collect()
}

/// What a running heart chain or play holds of what its people heard, for as long as it runs: each
/// heard copy under an id of the run's own (a hold keeps the same copy under the person's id, which
/// no run's end frees) and each heard sample, so no sweep, cap or re-pin takes them meanwhile.
type HeldWhileRunning = crate::services::prefetch::heard_samples::RunHold;

/// The line of a hold waiting on AcoustID's answer to which take a file is, while no AcoustID key
/// is usable.
pub(crate) const KEYLESS_ACOUST_ID_OFF_LINE: &str =
    "Waiting: an AcoustID account can tell which take this is";

/// The line a held row shows when its hold kept none of its own.
pub(crate) fn waiting_line(waiting_for: WaitingFor) -> &'static str {
    match waiting_for {
        WaitingFor::MusicBrainz => "Waiting for MusicBrainz",
        WaitingFor::LidarrIndexers => "Waiting for Lidarr's indexers",
        WaitingFor::AcoustId => "Waiting for AcoustID",
        WaitingFor::AcoustIdOff => "AcoustID is off, so Octo cannot check what played",
        WaitingFor::Deezer => "Waiting for the music catalog",
        WaitingFor::Shim => "Waiting for YouTube",
        WaitingFor::NotYetProven => "Play it once so Octo can keep the version you hear",
        WaitingFor::SoundUnread => {
            crate::services::fingerprint::download_verification_service::SOUND_NOT_READ
        }
    }
}

/// [`waiting_line`] in the words of a record Octo made itself (`server_made`), which nobody heard.
pub(crate) fn waiting_line_for(waiting_for: WaitingFor, server_made: bool) -> &'static str {
    match (waiting_for, server_made) {
        (WaitingFor::NotYetProven, true) => NOT_YET_PROVEN_BY_OCTO,
        (WaitingFor::AcoustIdOff, true) => ACOUST_ID_OFF_BY_OCTO,
        (WaitingFor::SoundUnread, true) => SOUND_NOT_READ_BY_OCTO,
        _ => waiting_line(waiting_for),
    }
}

/// The downloads line of a held album track whose file Octo found was not the track's recording.
pub(crate) const HELD_FILE_REFUSED: &str = "The file Octo held was not this track's recording.";
/// The downloads line of a held album track whose file is gone.
pub(crate) const HELD_FILE_GONE: &str = "The file Octo held for this track is gone.";
/// The downloads line of a song whose heart chain panicked or ended with an error.
pub(crate) const SONG_ERROR_LINE: &str = super::acquisition_tracker::UNSAID_LINE;
/// The downloads line of a hearted album, resumed from a hold taken before any song was fetched,
/// that brought none of its songs.
pub(crate) const NO_ALBUM_SOURCE: &str = "No download source could get this album";

/// Whether a holder's record is one Octo made itself.
fn made_by_octo(holder: &Holder) -> bool {
    holder.heard.as_ref().is_some_and(|heard| heard.server_made)
}

/// Maximum unproven verification rounds before automatic rechecks stop until the person plays
/// the song.
pub const MAX_UNPROVEN_TRIES: u32 = 3;

/// `known` takes what `filed`'s imitation of a play left, unless a real play is kept for them:
/// the record Octo made or dropped, the videos tried (with those tried before), whether YouTube
/// did not answer, the video a first gone answer waits on, and the busy rounds counted for it.
fn settle_imitation(known: &mut Holder, filed: &Holder) {
    let imitating = filed.heard.as_ref().is_some_and(|heard| heard.server_made)
        || !filed.imitation_tries.is_empty()
        || filed.imitation_busy
        || filed.imitation_video.is_some()
        || filed.unproven_tries > 0
        || made_by_octo(known);
    if !imitating
        || known.heard.as_ref().is_some_and(|heard| !heard.server_made)
        || filed.heard.as_ref().is_some_and(|heard| !heard.server_made)
    {
        return;
    }
    known.heard = filed.heard.clone();
    for video in &filed.imitation_tries {
        if !known.imitation_tries.contains(video) {
            known.imitation_tries.push(video.clone());
        }
    }
    known.imitation_busy = filed.imitation_busy;
    known.imitation_video = filed.imitation_video.clone();
    known.shim_tries = filed.shim_tries;
    known.unproven_tries = known.unproven_tries.max(filed.unproven_tries);
}

/// The key of a track's holds, whatever they wait for.
pub(crate) fn track_base_key(provider: &str, external_id: &str) -> String {
    HeldAcquisition {
        kind: HeldKind::Track,
        provider: provider.to_string(),
        external_id: external_id.to_string(),
        ..Default::default()
    }
    .base_key()
}

/// The key of an album's holds, whatever they wait for.
pub(crate) fn album_base_key(provider: &str, external_id: &str) -> String {
    HeldAcquisition {
        kind: HeldKind::Album,
        provider: provider.to_string(),
        external_id: external_id.to_string(),
        ..Default::default()
    }
    .base_key()
}

/// What the coordinator uses for family members: the write gate (where a member's play goes),
/// the family pool (members' album songs are starred where they land) and the catalog (an
/// album heart for a member is fetched song by song).
#[derive(Clone)]
pub struct FamilyHooks {
    pub gate: Arc<LibraryWriteGate>,
    pub pool: Arc<FamilyPool>,
    pub metadata: Arc<dyn IMusicMetadataService>,
}

/// Routes explicit heart gestures, and plays when DownloadOnPlay or LidarrAlbumOnPlay ask
/// for it.
pub struct HeartAcquisitionCoordinator {
    /// The chain is read at every heart.
    settings: Arc<SettingsStore>,
    direct_queue: Arc<TrackAcquisitionQueue>,
    direct_downloads: Arc<dyn IDownloadService>,
    lidarr: Arc<dyn ILidarrHeartAcquisitionService>,
    extras: HeartCoordinatorExtras,

    // Plays waiting for Soulseek, one per song however often it is played meanwhile.
    held_plays: Mutex<HashSet<String>>,

    // Track ids handed to Lidarr on play, so a replay does not search every indexer again.
    // Cleared when full rather than aged: forgetting costs at most one more search.
    lidarr_plays: Mutex<HashSet<String>>,

    // Set once Family's services exist; without them every heart and play goes to the shared
    // library, as always.
    family: OnceLock<FamilyHooks>,

    // How long a song heart's album waits for the hearted song to show in the library.
    landed_wait: Mutex<LandedSongWait>,

    // The coordinator itself, so an answer that arrives later can resume a hold.
    me: Weak<Self>,

    // The holds whose acquisition is running again now, by key: a second resume waits for it.
    resuming: Mutex<HashSet<String>>,

    // The holds woken again while they ran (a joiner, a new heard source, an answer): each runs
    // once more when its run ends, so no wake is lost.
    again: Mutex<HashSet<String>>,
    // The holds whose MusicBrainz question was given up on, each with its song's provider and id:
    // the run that serves that wake says so on the song's row, by what its last pass came to.
    gave_up: Mutex<std::collections::HashMap<String, (String, String)>>,

    // Pulsed each time a hold's run lets go of it, so a recheck that found one going waits for it.
    run_ended: RootSend<u64>,

    // Held album tracks whose recheck waits for Deezer's next answer.
    deezer_waits: Mutex<HashSet<String>>,

    // The hold whose turn it is to run once Deezer answers again: holds waiting for Deezer run one
    // at a time, the one served longest ago first, the next once this one gets past Deezer or
    // Deezer answers another call while this one still fails.
    deezer_turn: Mutex<Option<String>>,

    // For each hold waiting for Deezer, Deezer's answer count when its last turn began: a hold has
    // one turn per count, so one that keeps failing for its own reason never starves the rest.
    deezer_turns: Mutex<HashMap<String, u64>>,

    // A hold waiting for Deezer was left out of a turn because its run runs: the end of a run
    // hands the turn out again.
    deezer_skipped: std::sync::atomic::AtomicBool,

    // How many times Deezer was said to answer again, the count read without a way to ask Deezer.
    deezer_events: std::sync::atomic::AtomicU64,

    // For each hold filed while Deezer was answering, how many times Deezer had answered again
    // then: one that answered since runs it once more, and no more until it answers again.
    deezer_seen: Mutex<HashMap<String, u64>>,

    // Plays whose download waits until they have played DownloadOnPlayAfterSeconds.
    listening: Arc<ListeningPlays>,

    // The song chains running now, each under a number of its own, which choosing a song's
    // version asks whether a person's own download of it runs.
    chains: Mutex<HashMap<u64, RunningChain>>,
    next_chain: std::sync::atomic::AtomicU64,

    // The hearted albums' chains running now, which a take-back of an album heart stops.
    album_runs: Arc<Mutex<album_runs::AlbumRuns>>,

    // Hearts taken back while their download runs, and the heart runs their cleanup waits for.
    book: Arc<HeartBook>,

    // The places in a Soulseek outage's hold whose person's music may not be fetched, by the
    // hold's key and the person in lower case: no chain runs for them until a change to them
    // starts one.
    refused_outage: Mutex<HashSet<(String, String)>>,

    // The saved album hearts: each person's heart of an album stays on disk from the star until
    // its chain has run every source, so a restart starts it again.
    album_hearts: OnceLock<Arc<AlbumHeartStore>>,

    // The numbers of the saved hearts a start already ran in this process, so asking again
    // starts nothing twice.
    hearts_started: Mutex<HashSet<u64>>,

    // The saved hearts whose chain ended without the album whole (a hold, a panic, a lookup
    // nobody answered, Lidarr's follow): the record stays, nothing fetches for it until a start
    // or a change to the person runs it again.
    hearts_parked: Mutex<HashSet<u64>>,

    // The parked hearts whose chain ended because Lidarr's follow still brings the album: the
    // follow's end removes their records.
    lidarr_followed: Mutex<HashSet<u64>>,

    // Live `HeartRun`s registered for pending `gate-parked.json` records until re-entry takes them
    // over or a take-back removes them.
    pending_reentry_runs: Mutex<HashMap<ReentryRunKey, HeartRun>>,

    // Guards one-shot startup launch of loaded `gate-parked.json` re-entry tasks.
    parked_reentry_started: AtomicBool,

    // Optional check for whether a family request is still approved before linking a settle record.
    request_approval_check: OnceLock<RequestApprovalCheck>,

    // Optional test pause met inside `reenter_request` after `has_request_record` to exercise
    // unheart racing re-entry.
    #[cfg(test)]
    reentry_hold: Mutex<Option<Arc<super::heart_take_back::Pause>>>,
}

/// Which people's saved album hearts a start runs: owners and the people whose music goes to the
/// shared library, or family members (once their places are ready).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartPhase {
    Owners,
    Members,
}

/// What an album chain found before its sources.
enum AlbumKept {
    /// Every song is the person's: favorited, nothing downloads.
    Yours,
    /// Only the person's own sign-in can say and it has not: nothing downloads, the heart parks.
    Held,
    /// The sources run; the songs the person's own sign-in found, when it was asked, are left out
    /// of the album walk.
    Fetch(Option<PersonOwned>),
}

/// What starting a held album heart again did ([`HeartAcquisitionCoordinator::start_held_album`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldStart {
    /// A chain started, and it takes the answer.
    Started,
    /// The heart's chain still runs, or the heart is not parked yet: a later call asks again.
    NotYet,
    /// Nothing will take an answer: the heart was taken back, or its person may not have music
    /// fetched now.
    Gone,
}

/// What the saved hearts say of a person's place in a hold of an album.
enum HeartOf {
    /// Their heart is saved.
    Saved(AlbumHeart),
    /// Nothing is saved for them: the hold runs as it always did.
    Unsaved,
    /// They took their heart back; the place they left in the hold is no heart.
    Gone,
}

tokio::task_local! {
    /// The number of the saved album heart whose chain runs on this task: the album runs, and the
    /// waits for Soulseek, that the chain starts belong to that heart.
    static HEART: u64;
}

/// A downloads row a chain's task ends when it panics, by provider and id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChainRow {
    Song(String, String),
    /// A hearted album's own row and its songs'.
    Album(String, String),
}

/// The run claims a chain's task holds now: each hold's key, with its row.
type ChainClaims = Arc<Mutex<Vec<(String, Option<ChainRow>)>>>;

tokio::task_local! {
    /// The run claims of the chain's task running here ([`HeartAcquisitionCoordinator::spawn_chain`]).
    static CHAIN_CLAIMS: ChainClaims;
}

/// A chain's task that is dropped before it ends: its rows and run claims end as a panic leaves
/// them.
struct ChainDropped {
    coordinator: Arc<HeartAcquisitionCoordinator>,
    rows: Vec<ChainRow>,
    taken: ChainClaims,
    /// The task ran to its end (or ended its rows itself after a panic).
    ended: bool,
}

impl Drop for ChainDropped {
    fn drop(&mut self) {
        if self.ended || self.coordinator.is_shutting_down() {
            return;
        }
        let left = std::mem::take(&mut *self.taken.lock());
        let rows = std::mem::take(&mut self.rows);
        // A runtime that is going away may have nowhere left to run what the rows' ends wake.
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| self.coordinator.chain_died(rows, left)));
    }
}

/// A song chain that runs now: the song's id, the people it runs for and why it runs.
struct RunningChain {
    external_id: String,
    users: Vec<String>,
    origin: AcquisitionOrigin,
    /// The provider of the song a chain of a named provider runs for.
    provider: Option<String>,
    /// The chain said a failure of its song ([`HeartAcquisitionCoordinator::fail_song_wants`]).
    said_failure: bool,
}

/// The people a song chain runs for: each holder, then whoever asked, first spelling kept.
fn chain_people(requested_by: Option<&str>, holders: &[Holder]) -> Vec<String> {
    let mut users: Vec<String> = Vec::new();
    for user in holders
        .iter()
        .map(|holder| holder.user.trim())
        .chain(requested_by.map(str::trim))
    {
        if !user.is_empty() && !users.iter().any(|known| eq_ignore_case(known, user)) {
            users.push(user.to_string());
        }
    }
    users
}

/// Takes a running chain off the list when it ends, however it ends. A chain of a named provider
/// that said a failure then looks at the wants of its song that the failure was left to a turn for:
/// with nothing fetching the song for their people any more, they end. A chain that said none
/// (one that found the song in already, or held it) leaves them alone.
pub(crate) struct ChainRun<'a> {
    chains: &'a Mutex<HashMap<u64, RunningChain>>,
    id: u64,
    coordinator: &'a HeartAcquisitionCoordinator,
}

impl Drop for ChainRun<'_> {
    fn drop(&mut self) {
        let gone = self.chains.lock().remove(&self.id);
        if let Some(RunningChain {
            provider: Some(provider),
            external_id,
            said_failure: true,
            ..
        }) = gone
        {
            self.coordinator.settle_deferred_wants(&provider, &external_id);
        }
    }
}

/// Which of a play's acquisitions start now. A play waiting to be listened to hands its album to
/// Lidarr at once and starts its download once the wait ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlayParts {
    Both,
    LidarrOnly,
    DownloadOnly,
}

/// How long the album walk that follows a song heart waits for the hearted song to show in the
/// library, and how often it looks. The walk skips the songs the library already has, so one
/// that started while the hearted song was still on its way in would fetch that song again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LandedSongWait {
    pub poll: Duration,
    pub max_wait: Duration,
}

impl Default for LandedSongWait {
    fn default() -> Self {
        LandedSongWait {
            poll: Duration::from_secs(2),
            max_wait: Duration::from_secs(3 * 60),
        }
    }
}

/// The album listing a member's album run holds while its songs are fetched one by one: let go on
/// any way out of the run (a panic, a dropped run) unless the run finished it.
struct HeldListing {
    downloads: Arc<dyn IDownloadService>,
    hold: Option<u64>,
}

impl HeldListing {
    /// The run ended: the songs fetched under the hold settle their album-level tags.
    async fn finish(mut self, provider: &str, album: &Album) {
        if let Some(hold) = self.hold {
            self.downloads.finish_album_listing(provider, album, hold).await;
        }
        self.hold = None;
    }
}

impl Drop for HeldListing {
    fn drop(&mut self) {
        if let Some(hold) = self.hold.take() {
            self.downloads.let_go_album_listing(hold);
        }
    }
}

impl HeartAcquisitionCoordinator {
    const LIDARR_PLAY_MEMORY: usize = 10_000;

    pub fn new(
        settings: Arc<SettingsStore>,
        direct_queue: Arc<TrackAcquisitionQueue>,
        direct_downloads: Arc<dyn IDownloadService>,
        lidarr: Arc<dyn ILidarrHeartAcquisitionService>,
        extras: HeartCoordinatorExtras,
    ) -> Arc<Self> {
        let coordinator = Arc::new_cyclic(|me| HeartAcquisitionCoordinator {
            settings,
            direct_queue,
            direct_downloads,
            lidarr,
            extras,
            held_plays: Mutex::new(HashSet::new()),
            lidarr_plays: Mutex::new(HashSet::new()),
            family: OnceLock::new(),
            landed_wait: Mutex::new(LandedSongWait::default()),
            me: me.clone(),
            resuming: Mutex::new(HashSet::new()),
            again: Mutex::new(HashSet::new()),
            run_ended: RootSend::new(0),
            gave_up: Mutex::new(std::collections::HashMap::new()),
            deezer_waits: Mutex::new(HashSet::new()),
            deezer_turn: Mutex::new(None),
            deezer_turns: Mutex::new(HashMap::new()),
            deezer_skipped: std::sync::atomic::AtomicBool::new(false),
            deezer_events: std::sync::atomic::AtomicU64::new(0),
            deezer_seen: Mutex::new(HashMap::new()),
            listening: Arc::new(ListeningPlays::default()),
            chains: Mutex::new(HashMap::new()),
            next_chain: std::sync::atomic::AtomicU64::new(0),
            album_runs: Arc::default(),
            book: HeartBook::new(),
            refused_outage: Mutex::new(HashSet::new()),
            album_hearts: OnceLock::new(),
            hearts_started: Mutex::new(HashSet::new()),
            hearts_parked: Mutex::new(HashSet::new()),
            lidarr_followed: Mutex::new(HashSet::new()),
            pending_reentry_runs: Mutex::new(HashMap::new()),
            parked_reentry_started: AtomicBool::new(false),
            request_approval_check: OnceLock::new(),
            #[cfg(test)]
            reentry_hold: Mutex::new(None),
        });
        // The tracks a walk of a hearted album holds are filed as held album tracks as each is
        // held, so a walk that never reaches its end leaves none of their files without a record.
        if let Some(album_gates) = &coordinator.extras.album_gates {
            let me = Arc::downgrade(&coordinator);
            album_gates.on_held(Arc::new(
                move |provider: &str, album: &str, user: &str, origin: AcquisitionOrigin| {
                    if let Some(coordinator) = me.upgrade() {
                        coordinator.file_album_holds(provider, album, user, origin);
                    }
                },
            ));
        }
        // Register live runs for any pending parked records loaded at startup so take-back sees
        // them immediately, and install the late-load handler for memory-only recovery.
        if let Some(store) = coordinator.direct_queue.parked_store() {
            let pending = store.pending_records();
            coordinator.register_pending_reentry_runs(&pending);
            let me = Arc::downgrade(&coordinator);
            let store_for_cb = Arc::clone(&store);
            store.set_late_load_handler(Arc::new(move |merged| {
                let Some(coordinator) = me.upgrade() else {
                    return;
                };
                coordinator.register_pending_reentry_runs(&merged);
                if let Some(parts) = coordinator.direct_queue.gate_parts()
                    && tokio::runtime::Handle::try_current().is_ok()
                {
                    let runner = coordinator.reentry_runner();
                    let _ = coordinator.direct_queue.spawn_reentry_for_records(
                        &parts,
                        &store_for_cb,
                        merged,
                        runner,
                    );
                }
            }));
        }
        coordinator
    }

    /// The plays waiting to be listened to, which players' other songs and scrobbles end.
    pub fn listening(&self) -> &Arc<ListeningPlays> {
        &self.listening
    }

    /// Changes how long a song heart's album waits for the hearted song.
    #[cfg(test)]
    pub fn set_landed_song_wait(&self, wait: LandedSongWait) {
        *self.landed_wait.lock() = wait;
    }

    /// Gives the coordinator Family's services. Once only; a second call changes nothing.
    pub fn use_family(&self, hooks: FamilyHooks) {
        let _ = self.family.set(hooks);
    }

    /// Gives the coordinator the saved album hearts. Once only; a second call changes nothing.
    /// The albums the saved hearts kept the registry's knowledge of go back into the registry.
    pub fn use_album_hearts(&self, store: Arc<AlbumHeartStore>) {
        if self.album_hearts.set(store.clone()).is_ok()
            && let Some(registry) = self.extras.id_registry.as_ref()
        {
            store.restore_into(registry);
        }
    }

    /// The saved album hearts, when there are any.
    fn hearts(&self) -> Option<&Arc<AlbumHeartStore>> {
        self.album_hearts.get()
    }

    /// Registers an optional check used when re-entering `SettleOrigin::Request` records to skip
    /// linking withdrawn or denied family requests.
    pub fn use_request_approval_check(&self, check: RequestApprovalCheck) {
        let _ = self.request_approval_check.set(check);
    }

    /// Registers a live walk run carrying `stop` in the take-back book so unhearting the trigger
    /// song cancels the album-mode walk.
    #[allow(dead_code)]
    pub(crate) fn register_walk_run(
        &self,
        provider: &str,
        external_id: &str,
        person: &str,
        stop: CancellationToken,
    ) -> Option<HeartRun> {
        self.book.register_walk_run(provider, external_id, person, stop)
    }

    /// Sets a test pause reached inside `reenter_request` right before taking the pending run.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn set_reentry_hold(&self, pause: Option<Arc<super::heart_take_back::Pause>>) {
        *self.reentry_hold.lock() = pause;
    }

    /// Registers a live [`HeartRun`] in the take-back book for every person named in `records`
    /// (`Request` and `Settle`), wrapping run ids only after the book lock drops.
    fn register_pending_reentry_runs(&self, records: &[GateParkedRecord]) {
        if records.is_empty() {
            return;
        }
        let ids: Vec<(ReentryRunKey, u64)> = {
            let mut book = self.book.lock();
            let mut registered = Vec::new();
            for record in records {
                match record {
                    GateParkedRecord::Request(req) => {
                        let person = to_lower_invariant(req.person.trim());
                        if person.is_empty() || req.external_id.trim().is_empty() {
                            continue;
                        }
                        let song_key = req.song_key();
                        let run_key = ReentryRunKey::Request {
                            song_key: song_key.clone(),
                            person: person.clone(),
                            origin: req.origin,
                        };
                        let id = book.register(&song_key, vec![person]);
                        registered.push((run_key, id));
                    }
                    GateParkedRecord::Settle(settle) => {
                        let person = to_lower_invariant(settle.person.trim());
                        if person.is_empty() || settle.external_id.trim().is_empty() {
                            continue;
                        }
                        let song_key = settle.song_key();
                        let run_key = ReentryRunKey::Settle {
                            song_key: song_key.clone(),
                            person: person.clone(),
                            pool_path: settle.pool_path.clone(),
                        };
                        let id = book.register(&song_key, vec![person]);
                        registered.push((run_key, id));
                    }
                    GateParkedRecord::Leftover(_) => {}
                }
            }
            registered
        };
        let mut replaced: Vec<HeartRun> = Vec::new();
        {
            let mut map = self.pending_reentry_runs.lock();
            for (run_key, id) in ids {
                if let Some(old) = map.insert(run_key, self.book.wrap(id)) {
                    replaced.push(old);
                }
            }
        }
        // Drop any replaced runs outside both `book` and `pending_reentry_runs` locks.
        drop(replaced);
    }

    /// Collects and removes every pending re-entry [`HeartRun`] matching `pair` without dropping
    /// them (callers drop them after releasing the book lock).
    pub(super) fn take_pending_reentry_runs_for(&self, pair: &Pair) -> Vec<HeartRun> {
        let mut map = self.pending_reentry_runs.lock();
        let matching: Vec<ReentryRunKey> = map
            .keys()
            .filter(|key| match key {
                ReentryRunKey::Request { song_key, person, .. }
                | ReentryRunKey::Settle { song_key, person, .. } => song_key == &pair.0 && person == &pair.1,
            })
            .cloned()
            .collect();
        let mut removed = Vec::with_capacity(matching.len());
        for key in matching {
            if let Some(run) = map.remove(&key) {
                removed.push(run);
            }
        }
        removed
    }

    /// Takes the single pending re-entry [`HeartRun`] for `key`, if still present.
    fn take_pending_reentry_run(&self, key: &ReentryRunKey) -> Option<HeartRun> {
        self.pending_reentry_runs.lock().remove(key)
    }

    /// Returns the [`ReentryRunner`] backed by this coordinator.
    pub(crate) fn reentry_runner(self: &Arc<Self>) -> Arc<dyn ReentryRunner> {
        Arc::new(CoordinatorReentryRunner {
            coordinator: Arc::clone(self),
        })
    }

    /// Starts per-record re-entry tasks for any pending `gate-parked.json` records (once per
    /// process; idempotent on later calls).
    pub(crate) fn start_parked_reentry(self: &Arc<Self>) -> Vec<RootHandle<()>> {
        if self.parked_reentry_started.swap(true, Ordering::AcqRel) {
            return Vec::new();
        }
        if let Some(store) = self.direct_queue.parked_store() {
            let pending = store.pending_records();
            self.register_pending_reentry_runs(&pending);
        }
        self.direct_queue.start_loaded_reentry(self.reentry_runner())
    }

    /// Starts the saved album hearts of `phase`, each once in this process: owners and the people
    /// whose music goes to the shared library first, family members once their places are ready.
    /// A heart whose album a hold waits on is left to that hold, which wakes it, and so is one
    /// Lidarr follows; a person who may not have their music fetched now is left to the change
    /// that lets them.
    pub(crate) fn start_album_hearts(self: &Arc<Self>, phase: StartPhase) {
        if phase == StartPhase::Owners && tokio::runtime::Handle::try_current().is_ok() {
            let _ = self.start_parked_reentry();
        }
        let Some(store) = self.hearts().cloned() else {
            return;
        };
        let mut started: Vec<(String, String, String)> = Vec::new();
        for heart in store.records() {
            let this_phase = match self.target_for(&heart.user) {
                HeartTarget::Library(AcquisitionTarget::Member(_)) => StartPhase::Members,
                HeartTarget::Library(AcquisitionTarget::Shared) => StartPhase::Owners,
                HeartTarget::Refused(_) => continue,
            };
            if this_phase != phase || self.hearts_started.lock().contains(&heart.number) {
                continue;
            }
            // Two saved hearts of one person's album are one heart: the first starts, the other
            // goes.
            let same = (
                to_lower_invariant(heart.user.trim()),
                heart.provider.clone(),
                heart.album_id.clone(),
            );
            if started.contains(&same) {
                store.remove(heart.number);
                continue;
            }
            if self.start_unless_held(&heart) {
                self.hearts_started.lock().insert(heart.number);
                started.push(same);
            }
        }
    }

    /// Lidarr's follow of the hearted album ended: the saved hearts whose chain ended because that
    /// follow still brought the album go, each by the end of the chain they were saved for.
    /// Nothing while another follow of the album runs.
    pub(crate) fn lidarr_follow_ended(&self, provider: &str, album_id: &str) {
        let Some(store) = self.hearts() else {
            return;
        };
        let mut followed = self.lidarr_followed.lock();
        if self.lidarr.follows_heart(provider, album_id) {
            return;
        }
        for heart in store.records() {
            if heart.provider == provider && heart.album_id == album_id && followed.remove(&heart.number) {
                store.remove(heart.number);
                self.hearts_parked.lock().remove(&heart.number);
            }
        }
    }

    /// The chain of the saved heart `number` ended because Lidarr's follow still brings the album:
    /// the record stays, with nothing fetching for it, until the follow ends. A follow that ended
    /// since the chain asked ends the record here.
    fn park_for_follow(&self, store: &AlbumHeartStore, provider: &str, album_id: &str, number: u64) {
        let mut followed = self.lidarr_followed.lock();
        if self.lidarr.follows_heart(provider, album_id) {
            followed.insert(number);
            drop(followed);
            self.hearts_parked.lock().insert(number);
        } else {
            drop(followed);
            store.remove(number);
            self.hearts_parked.lock().remove(&number);
        }
    }

    /// `user`'s own sign-in answered for their held heart of the album: its chain runs again and
    /// takes that answer. A parked saved heart starts; an unsaved one (the album that follows
    /// hearted songs) is hearted again for them. Started only when a chain started; a saved heart
    /// not parked (its chain still runs) is NotYet, so the settle keeps it held.
    pub(crate) fn start_held_album(
        self: &Arc<Self>,
        user: &str,
        provider: &str,
        album_id: &str,
        saved: bool,
    ) -> HeldStart {
        let HeartTarget::Library(target) = self.target_for(user) else {
            return HeldStart::Gone;
        };
        if !saved {
            self.begin_album(provider, album_id, Some(user));
            self.queue_album_for(provider, album_id, Some(user), target);
            return HeldStart::Started;
        }
        let Some(store) = self.hearts() else {
            return HeldStart::Gone;
        };
        let hearts = store.of_person_album(user, provider, album_id);
        if hearts.is_empty() {
            return HeldStart::Gone;
        }
        let parked = hearts
            .iter()
            .find(|heart| self.hearts_parked.lock().contains(&heart.number));
        match parked {
            Some(heart) if self.start_heart(heart) => HeldStart::Started,
            _ => HeldStart::NotYet,
        }
    }

    /// [`Self::queue_album_for`] for an album Wanted found missing for `user`. Where only the
    /// person's own sign-in can say, the chain takes that answer and fetches, rather than holding
    /// the heart for their next call.
    pub fn queue_missing_album_for(
        self: &Arc<Self>,
        provider: &str,
        album_external_id: &str,
        user: &str,
        target: AcquisitionTarget,
    ) {
        if let Some(person) = self.extras.owned.as_ref().and_then(|owned| owned.person_albums()) {
            person.note(user, provider, album_external_id, PersonAlbum::Missing);
        }
        self.queue_album_for(provider, album_external_id, Some(user), target);
    }

    /// Starts the chain of `heart` unless a hold of its album wakes it later or the person already
    /// has a chain of it. An album Lidarr follows still starts: the chain's Lidarr step joins the
    /// follow that runs, and a chain with Lidarr last parks the heart again until the follow ends.
    /// Whether a chain started.
    fn start_unless_held(self: &Arc<Self>, heart: &AlbumHeart) -> bool {
        if self.album_hold_of(heart) {
            return false;
        }
        self.start_heart(heart)
    }

    /// Whether a hold that waits for an answer, a proof or the person lists `heart`'s person in
    /// the hold of its album: the hold wakes the heart.
    fn album_hold_of(&self, heart: &AlbumHeart) -> bool {
        let Some(holds) = self.extras.holds.as_ref() else {
            return false;
        };
        let album = HeldAcquisition {
            kind: HeldKind::Album,
            provider: heart.provider.clone(),
            external_id: heart.album_id.clone(),
            ..Default::default()
        };
        holds.records_for(&album.base_key()).iter().any(|record| {
            record.waiting_for.is_some()
                && Self::outage_people(record)
                    .iter()
                    .flatten()
                    .any(|person| eq_ignore_case(person.trim(), heart.user.trim()))
        })
    }

    /// Starts `heart`'s chain on a task of its own, into the library its person's music goes to,
    /// starred as the heart says, from the outage it waited out. Nothing when the heart was removed
    /// meanwhile, its person may not have their music fetched now, or the person already has a
    /// chain of the album. The place the person kept in the album's Soulseek outage hold goes with
    /// the chain's end. Whether a chain started.
    fn start_heart(self: &Arc<Self>, heart: &AlbumHeart) -> bool {
        let HeartTarget::Library(target) = self.target_for(&heart.user) else {
            return false;
        };
        let Some(run) = self.album_run_of_heart(heart) else {
            return false;
        };
        self.hearts_parked.lock().remove(&heart.number);
        // The tracker holds nothing after a restart: the album's claim is made again for the
        // person, so the songs the chain lists have rows that name them.
        self.begin_album(&heart.provider, &heart.album_id, Some(&heart.user));
        let coordinator = Arc::clone(self);
        let saved = heart.clone();
        let rows = vec![ChainRow::Album(heart.provider.clone(), heart.album_id.clone())];
        self.spawn_chain(
            rows,
            Vec::new(),
            in_heart(Some(heart.number), async move {
                coordinator.heart_chain(&saved, target, run).await;
                coordinator.outage_place_over(&saved.provider, &saved.album_id, Some(&saved.user));
            }),
        );
        true
    }

    /// The chain of a saved heart, into `target`: a member's song by song, any other person's as
    /// the album chain.
    async fn heart_chain(&self, heart: &AlbumHeart, target: AcquisitionTarget, run: AlbumRun) {
        let (provider, album_id, user) = (
            heart.provider.as_str(),
            heart.album_id.as_str(),
            heart.user.as_str(),
        );
        match &target {
            AcquisitionTarget::Member(member) => {
                self.member_album_chain(
                    provider,
                    album_id,
                    Some(user),
                    member,
                    heart.star,
                    AcquisitionOrigin::AlbumHeart,
                    run,
                )
                .await;
            }
            AcquisitionTarget::Shared => {
                if let Err(e) = self
                    .album_chain(
                        provider,
                        album_id,
                        Some(user),
                        None,
                        AcquisitionOrigin::AlbumHeart,
                        run,
                    )
                    .await
                {
                    warn!("Album {provider}:{album_id} of {user}'s saved heart failed: {e}");
                }
            }
        }
    }

    /// What a hold that lists `user` says of their heart of its album: the heart saved, none (the
    /// chain runs as it always did), or a heart that was taken back. A person with no saved heart
    /// is an old hold's when the hold was filed before the first heart was saved, and their heart
    /// is saved now; any other hold of a person with no heart is one they took back, since the
    /// places they left in a hold are not all taken off it.
    fn heart_of_holder(&self, record: &HeldAcquisition, user: Option<&str>) -> HeartOf {
        let (Some(store), Some(user)) = (self.hearts(), user.map(str::trim).filter(|user| !user.is_empty()))
        else {
            return HeartOf::Unsaved;
        };
        if record.origin() != AcquisitionOrigin::AlbumHeart {
            return HeartOf::Unsaved;
        }
        if let Some(saved) = store
            .of_person_album(user, &record.provider, &record.external_id)
            .pop()
        {
            return HeartOf::Saved(saved);
        }
        if store
            .first_written_utc()
            .is_some_and(|first| record.held_since_utc >= first)
        {
            return HeartOf::Gone;
        }
        let mut heart = AlbumHeart::new(user, &record.provider, &record.external_id);
        heart.outage_since_utc = record.waiting_for.is_none().then_some(record.held_since_utc);
        heart.catalog = self.catalog_of(&record.external_id);
        heart.number = store.add(heart.clone());
        HeartOf::Saved(heart)
    }

    /// The place `user` kept in the Soulseek outage hold of the album ends, and the album's row is
    /// no longer held for it.
    fn outage_place_over(&self, provider: &str, album_external_id: &str, user: Option<&str>) {
        let Some(holds) = self.extras.holds.as_ref() else {
            return;
        };
        let key = HeldAcquisition {
            kind: HeldKind::Album,
            provider: provider.to_string(),
            external_id: album_external_id.to_string(),
            ..Default::default()
        }
        .key();
        self.leave_outage_hold(holds, &key, user);
        if let Some(tracker) = self.tracker() {
            tracker.release_row(provider, album_external_id, holds);
        }
    }

    /// Where an import list's song goes for `user`, or the words that say why it may not be
    /// fetched now. A member who must ask first has songs queued only for a list an approver
    /// said yes to, so theirs go where their approved requests go.
    pub fn import_target(&self, user: &str) -> Result<AcquisitionTarget, String> {
        let Some(family) = self.family.get() else {
            return Ok(AcquisitionTarget::Shared);
        };
        match family.gate.decide(Some(user)) {
            WriteDecision::Shared => Ok(AcquisitionTarget::Shared),
            WriteDecision::Member(user) => Ok(AcquisitionTarget::Member(user)),
            WriteDecision::Request { user, full: None } => Ok(family.gate.request_target(&user)),
            WriteDecision::Request { full: Some(full), .. } => Err(full.render(Lang::En)),
            WriteDecision::Refuse { message, .. } => Err(message.render(Lang::En)),
        }
    }

    /// Where an approved request of `user`'s lands: their own library, or the shared library
    /// when their music goes there.
    pub fn request_target(&self, user: &str) -> AcquisitionTarget {
        match self.family.get() {
            Some(family) => family.gate.request_target(user),
            None => AcquisitionTarget::Member(user.to_string()),
        }
    }

    /// Where `user`'s own held or resumed heart goes: the shared library with Family off, for the
    /// owner, for someone outside the family and for a member whose music goes there; a member's
    /// own library when they add at once, must ask first (what runs for them was asked for
    /// already) or their library is full (they waited for it already); refused, with what Octo
    /// waits until, for a member who only saves songs.
    pub fn target_for(&self, user: &str) -> HeartTarget {
        let Some(family) = self.family.get() else {
            return HeartTarget::Library(AcquisitionTarget::Shared);
        };
        match family.gate.decide(Some(user)) {
            WriteDecision::Shared => HeartTarget::Library(AcquisitionTarget::Shared),
            WriteDecision::Member(user) => HeartTarget::Library(AcquisitionTarget::Member(user)),
            WriteDecision::Request { user, .. } => HeartTarget::Library(family.gate.request_target(&user)),
            WriteDecision::Refuse { .. } => {
                HeartTarget::Refused("adding songs is turned on for this account".to_string())
            }
        }
    }

    /// [`Self::target_for`] for a hold's person, the shared library for nobody named.
    fn target_of(&self, user: Option<&str>) -> HeartTarget {
        match user.map(str::trim).filter(|user| !user.is_empty()) {
            Some(user) => self.target_for(user),
            None => HeartTarget::Library(AcquisitionTarget::Shared),
        }
    }

    /// The people of `record` whose music may not be fetched now.
    fn refused_people(&self, record: &HeldAcquisition) -> Vec<String> {
        record
            .holders
            .iter()
            .filter(|holder| matches!(self.target_for(&holder.user), HeartTarget::Refused(_)))
            .map(|holder| holder.user.trim().to_string())
            .collect()
    }

    /// The line a hold shows while nobody left in it may have their music fetched: what Octo
    /// waits until for the first of them. None when anyone in it may.
    fn refused_line(&self, record: &HeldAcquisition) -> Option<String> {
        let mut line = None;
        for user in Self::outage_people(record) {
            match self.target_of(user.as_deref()) {
                HeartTarget::Library(_) => return None,
                HeartTarget::Refused(until) => {
                    line.get_or_insert_with(|| refused_wait_line(&until));
                }
            }
        }
        line
    }

    /// The downloads row of a hold that waits for something: held, with the hold's line, or,
    /// while nobody left in it may have their music fetched, with the line saying what Octo waits
    /// until, on the row only: the hold keeps its own line.
    fn show_hold(&self, record: HeldAcquisition) {
        if record.waiting_for.is_none() {
            return;
        }
        match self.refused_line(&record) {
            Some(line) => self.hold_row_saying(&record, &line),
            None => self.hold_row_for(&record),
        }
    }

    fn tracker(&self) -> Option<&Arc<AcquisitionTracker>> {
        self.extras.tracker.as_ref()
    }

    pub fn queue_track(self: &Arc<Self>, provider: &str, external_id: &str, requested_by: Option<&str>) {
        self.queue_track_for(provider, external_id, requested_by, AcquisitionTarget::Shared);
    }

    /// [`Self::queue_track`] for a heart Lidarr already said it does not know, so Lidarr is skipped.
    pub fn queue_track_after_lidarr(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
    ) {
        self.queue_heart_with(
            provider,
            external_id,
            requested_by,
            AcquisitionTarget::Shared,
            None,
            false,
        );
    }

    /// [`Self::queue_track`] into one library: the shared one, or a family member's own.
    pub fn queue_track_for(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        target: AcquisitionTarget,
    ) {
        self.queue_heart(provider, external_id, requested_by, target, None);
    }

    /// [`Self::queue_track_for`] for a star's heart, whose chain hands `run` to its request while
    /// active and reclaims it between sources.
    pub(crate) fn queue_heart(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        target: AcquisitionTarget,
        run: Option<HeartRun>,
    ) {
        self.queue_heart_with(provider, external_id, requested_by, target, run, true);
    }

    fn queue_heart_with(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        target: AcquisitionTarget,
        run: Option<HeartRun>,
        lidarr: bool,
    ) {
        let coordinator = Arc::clone(self);
        let (provider, external_id, requested_by) = owned3(provider, external_id, requested_by);
        let rows = vec![ChainRow::Song(provider.clone(), external_id.clone())];
        // Fire and forget: a chain that stops on an error is left as it stands, and one that
        // panics ends its row ([`Self::chain_died`]).
        self.spawn_chain_root(rows, Vec::new(), move |mut unlocked| async move {
            let _ = coordinator
                .acquire_track_for_unlocked(
                    &mut unlocked,
                    &provider,
                    &external_id,
                    requested_by.as_deref(),
                    None,
                    &target,
                    AcquisitionOrigin::Heart,
                    ChainRestart::GateList,
                    None,
                    lidarr,
                    run,
                    false,
                )
                .await;
        });
    }

    /// A client started an external track from its first byte.
    pub fn queue_play(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        client_id: Option<&str>,
        owner: Option<&str>,
    ) {
        self.queue_play_as(
            provider,
            external_id,
            requested_by,
            client_id,
            owner,
            false,
            None,
            PlayParts::Both,
        );
    }

    /// [`Self::queue_play`] carrying what this play itself played, which its gate is built from.
    pub fn queue_play_heard(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        client_id: Option<&str>,
        owner: Option<&str>,
        heard: Option<HeardRecord>,
    ) {
        self.queue_play_as(
            provider,
            external_id,
            requested_by,
            client_id,
            owner,
            false,
            heard,
            PlayParts::Both,
        );
    }

    /// [`Self::queue_play_heard`] from `player` ([`ListeningPlays::player_key`]). The play is a
    /// new song on that player, which ends the wait of the song it played before (unless
    /// `octo_beats` is set). With DownloadOnPlayAfterSeconds set, its download waits until it has
    /// played that long (half the song at most, when its length is known).
    #[allow(clippy::too_many_arguments)] // the play's facts, who played it and what it played
    pub fn queue_play_from(
        self: &Arc<Self>,
        player: &str,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        client_id: Option<&str>,
        owner: Option<&str>,
        heard: Option<HeardRecord>,
    ) {
        self.queue_play_from_stream(
            player,
            provider,
            external_id,
            requested_by,
            client_id,
            owner,
            heard,
            None,
            false,
        );
    }

    /// [`Self::queue_play_from`] carrying the stream request's `octoPlay` token and `octoBeats`
    /// marker so players that report playback count real playing time.
    #[allow(clippy::too_many_arguments)]
    pub fn queue_play_from_stream(
        self: &Arc<Self>,
        player: &str,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        client_id: Option<&str>,
        owner: Option<&str>,
        heard: Option<HeardRecord>,
        octo_play: Option<&str>,
        octo_beats: bool,
    ) {
        let song = client_id.unwrap_or(external_id).to_string();
        if !octo_beats {
            self.listening.started(player, &song);
        }
        let settings = self.settings.current().subsonic.clone();
        let lossless = self.extras.frozen_lossless.unwrap_or(false);
        let wait = settings
            .download_on_play_wait()
            .filter(|_| !lossless && !player.trim().is_empty());
        let Some(wait) = wait else {
            self.queue_play_heard(provider, external_id, requested_by, client_id, owner, heard);
            return;
        };
        if self
            .family
            .get()
            .is_some_and(|family| family.gate.play_target(owner).is_none())
        {
            return;
        }
        let wait = self.listening_wait(external_id, wait);
        self.queue_play_as(
            provider,
            external_id,
            requested_by,
            client_id,
            owner,
            false,
            heard.clone(),
            PlayParts::LidarrOnly,
        );
        if self.play_source().is_none() {
            return;
        }
        let who = owner.unwrap_or("");
        let Some(ticket) = self
            .listening
            .hold_play(player, who, &song, octo_play, heard, wait, octo_beats)
        else {
            return;
        };
        info!(
            "Download on play: {provider}:{external_id} downloads once it has played {} s",
            wait.as_secs()
        );
        let coordinator = Arc::clone(self);
        let (provider, external_id, requested_by) = owned3(provider, external_id, requested_by);
        let (client_id, owner) = (client_id.map(str::to_string), owner.map(str::to_string));
        tokio::spawn(async move {
            let Some(heard) = ticket.listened_heard().await else {
                return;
            };
            info!("Download on play: {provider}:{external_id} was listened to; its download starts");
            coordinator.queue_play_as(
                &provider,
                &external_id,
                requested_by.as_deref(),
                client_id.as_deref(),
                owner.as_deref(),
                false,
                heard,
                PlayParts::DownloadOnly,
            );
        });
    }

    /// How long a play waits to be listened to: `wait`, or half the song when that is shorter
    /// (at least a second), so a short song played through counts before the player opens the
    /// next one.
    fn listening_wait(&self, external_id: &str, wait: Duration) -> Duration {
        // What the song's next play runs, not its mint length.
        let length = self
            .extras
            .id_registry
            .as_ref()
            .and_then(|registry| {
                crate::services::fingerprint::heard_length::playing_seconds(registry, external_id)
            })
            .filter(|seconds| *seconds > 0);
        match length {
            Some(seconds) => wait.min(Duration::from_secs((seconds as u64 / 2).max(1))),
            None => wait,
        }
    }

    /// A song coming up next, queued with DownloadOnPlay on as the play it will be, only
    /// earlier. Unlike a play under way, it is queued with Wait for lossless on play on too,
    /// since that waits only for the song playing. Never while DownloadOnPlayAfterSeconds is set:
    /// a song is downloaded only once it has been listened to.
    pub fn queue_play_ahead(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        client_id: Option<&str>,
        owner: Option<&str>,
    ) {
        self.queue_play_as(
            provider,
            external_id,
            requested_by,
            client_id,
            owner,
            true,
            None,
            PlayParts::Both,
        );
    }

    #[allow(clippy::too_many_arguments)] // the play's facts and what it played
    fn queue_play_as(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        client_id: Option<&str>,
        owner: Option<&str>,
        ahead: bool,
        heard: Option<HeardRecord>,
        parts: PlayParts,
    ) {
        let settings = self.settings.current().subsonic.clone();
        // A family member's play keeps a copy only when they may add songs at once, and then where
        // their music goes; `owner` is who signed in. Everyone else plays as always.
        let target = match self.family.get() {
            Some(family) => match family.gate.play_target(owner) {
                Some(target) => target,
                None => return,
            },
            None => AcquisitionTarget::Shared,
        };
        // WaitForLosslessOnPlay acquires the track itself, from its own source. A song coming up
        // is never downloaded early while a play must be listened to first.
        let download = parts != PlayParts::LidarrOnly
            && if ahead {
                settings.download_on_play_at_start()
            } else {
                settings.download_on_play && !self.extras.frozen_lossless.unwrap_or(false)
            };
        let play = self.play_source().filter(|_| download);
        let source = play.map(|(source, _)| source);
        // Lidarr adds whole albums to the shared library, never to a member's own, once per song.
        let lidarr_key = format!("{provider}:{external_id}");
        let lidarr = parts != PlayParts::DownloadOnly
            && settings.lidarr_album_on_play
            && target == AcquisitionTarget::Shared
            && {
                let mut plays = self.lidarr_plays.lock();
                if plays.len() >= Self::LIDARR_PLAY_MEMORY {
                    plays.clear();
                }
                plays.insert(lidarr_key.clone())
            };
        let holds = self
            .extras
            .soulseek
            .as_ref()
            .is_some_and(|link| link.hold_limit() > TimeDelta::zero());
        // A play that asks Mornye alone never waits for Soulseek.
        let waits = play.is_some_and(|(source, member)| {
            source != DownloadSource::YouTube && member != Some(LosslessMember::Mornye)
        }) && holds;
        if self.extras.gates.is_none() && !waits {
            if let Some(source) = source {
                self.queue_play_download(
                    provider,
                    external_id,
                    source,
                    requested_by,
                    client_id,
                    owner,
                    &target,
                    Vec::new(),
                    None,
                );
            }
            if lidarr {
                let coordinator = Arc::clone(self);
                let (provider, external_id, requested_by) = owned3(provider, external_id, requested_by);
                tokio::spawn(async move {
                    coordinator
                        .hand_play_to_lidarr(
                            &lidarr_key,
                            &provider,
                            &external_id,
                            requested_by.as_deref(),
                            &[],
                        )
                        .await
                });
            }
            return;
        }
        if source.is_none() && !lidarr {
            return;
        }
        // The play's gate is built from what it played before anything is fetched for it.
        let coordinator = Arc::clone(self);
        let (provider, external_id, requested_by) = owned3(provider, external_id, requested_by);
        let (client_id, owner) = (client_id.map(str::to_string), owner.map(str::to_string));
        tokio::spawn(async move {
            // What the play heard is kept from before its gate is built until its download, and
            // any keep of what it played, ends.
            let player = Holder {
                user: requested_by
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_string(),
                heard: heard.clone(),
                ..Default::default()
            };
            let held = coordinator.hold_while_running(&provider, &external_id, &[player], true);
            // A play never downloads over a copy already in the library: its row says so.
            if coordinator
                .play_over_owned(
                    &provider,
                    &external_id,
                    client_id.as_deref(),
                    owner.as_deref(),
                    &target,
                )
                .await
            {
                coordinator.lidarr_plays.lock().remove(&lidarr_key);
                return;
            }
            let gates = match coordinator
                .play_gates(&provider, &external_id, requested_by.as_deref(), heard)
                .await
            {
                Ok(gates) => gates,
                Err(held) => {
                    let (gate, waiting) = *held;
                    // A play never holds: what its gate would wait for, it does without.
                    info!(
                        "The gate of the play of {provider}:{external_id} would wait; the play fetches nothing"
                    );
                    coordinator.lidarr_plays.lock().remove(&lidarr_key);
                    // With DownloadOnPlay, a play whose heard lookup AcoustID could not answer
                    // keeps what it played, and nothing else.
                    if source.is_some() && waiting == WaitingFor::AcoustId {
                        coordinator
                            .keep_play_heard(&provider, &external_id, requested_by.as_deref(), &target, gate)
                            .await;
                    }
                    return;
                }
            };
            if lidarr {
                // Never behind a Soulseek outage's wait.
                let lidarr = Arc::clone(&coordinator);
                let (provider, external_id, requested_by) =
                    (provider.clone(), external_id.clone(), requested_by.clone());
                let play_gates = gates.clone();
                tokio::spawn(async move {
                    lidarr
                        .hand_play_to_lidarr(
                            &lidarr_key,
                            &provider,
                            &external_id,
                            requested_by.as_deref(),
                            &play_gates,
                        )
                        .await
                });
            }
            if let Some(source) = source {
                if waits {
                    coordinator
                        .hold_then_queue_play(
                            &provider,
                            &external_id,
                            source,
                            requested_by.as_deref(),
                            client_id.as_deref(),
                            owner.as_deref(),
                            &target,
                            gates,
                            held,
                        )
                        .await
                } else {
                    coordinator.queue_play_download(
                        &provider,
                        &external_id,
                        source,
                        requested_by.as_deref(),
                        client_id.as_deref(),
                        owner.as_deref(),
                        &target,
                        gates,
                        held,
                    );
                }
            }
        });
    }

    /// Whether AcoustID is on; without a way to ask, it counts as on.
    fn acoust_id_is_on(&self) -> bool {
        self.extras.acoust_id_on.as_ref().is_none_or(|on| on())
    }

    /// The gate of `user`'s family request for a song fetched at one quality, built as every
    /// request's is: R from the catalog, so the reading's refusals apply to its file. A request
    /// never holds: what its gate would wait for, it goes on without. Empty when no gates are
    /// built.
    pub async fn request_gates(&self, provider: &str, external_id: &str, user: &str) -> Vec<HeartGate> {
        let Some(builder) = self.extras.gates.clone() else {
            return Vec::new();
        };
        let holder = self.holder_for(external_id, Some(user));
        match builder
            .build(provider, external_id, &holder, AcquisitionOrigin::Request)
            .await
        {
            GateStart::Ready(gate) | GateStart::Hold { gate, .. } => {
                vec![gate]
            }
        }
    }

    /// A play's gate, built from what this play itself played (never another play's), when
    /// gates are built at all. Err when the gate would hold, with that gate and what it would
    /// wait for: a play never holds, so it fetches nothing then.
    async fn play_gates(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        heard: Option<HeardRecord>,
    ) -> Result<Vec<HeartGate>, Box<(HeartGate, WaitingFor)>> {
        let Some(builder) = self.extras.gates.clone() else {
            return Ok(Vec::new());
        };
        let holder = Holder {
            user: requested_by.map(str::trim).unwrap_or_default().to_string(),
            heard,
            ..Default::default()
        };
        match builder
            .build(provider, external_id, &holder, AcquisitionOrigin::Play)
            .await
        {
            GateStart::Ready(gate) => Ok(vec![gate]),
            GateStart::Hold {
                gate, waiting_for, ..
            } => Err(Box::new((gate, waiting_for))),
        }
    }

    /// Whether the library already has a copy of the played song (in the scope of whose library
    /// the play is for): then the play downloads nothing, and its row closes on that copy with the
    /// line that says nothing checked it is the version heard.
    async fn play_over_owned(
        &self,
        provider: &str,
        external_id: &str,
        client_id: Option<&str>,
        owner: Option<&str>,
        target: &AcquisitionTarget,
    ) -> bool {
        let scope = match target {
            AcquisitionTarget::Shared => LibraryScope::Shared,
            AcquisitionTarget::Member(user) => LibraryScope::Viewer(user.clone()),
        };
        let Some((song, copy)) = self.owned_copy(provider, external_id, &scope).await else {
            return false;
        };
        info!(
            "The play of {provider}:{external_id} downloads nothing: the library has {}",
            copy.absolute_path
        );
        // A held song's row keeps the line it waits with: the play leaves it alone.
        if let Some(tracker) = self
            .tracker()
            .filter(|tracker| !tracker.is_held(provider, external_id))
        {
            tracker.begin(
                provider,
                external_id,
                client_id,
                owner,
                Some(&song.artist),
                Some(&song.title),
                Some(&song.album),
            );
            tracker.done_line(provider, external_id, PLAY_OVER_OWNED);
            self.settle(provider, external_id, &copy);
        }
        true
    }

    /// A DownloadOnPlay play nothing could prove keeps the very audio it played, kept as heard,
    /// when it heard a video that may be the song: never a stream that stood in with another song,
    /// and never anything else fetched for it.
    async fn keep_play_heard(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        target: &AcquisitionTarget,
        gate: HeartGate,
    ) {
        let (provider, external_id) = (provider.to_string(), external_id.to_string());
        let requested_by = requested_by.map(str::to_string);
        let target = target.clone();
        self.run_in_root(move |me, mut unlocked| async move {
            me.keep_play_heard_unlocked(
                &mut unlocked,
                &provider,
                &external_id,
                requested_by.as_deref(),
                &target,
                gate,
            )
            .await;
        })
        .await;
    }

    async fn keep_play_heard_unlocked(
        &self,
        unlocked: &mut Unlocked,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        target: &AcquisitionTarget,
        gate: HeartGate,
    ) {
        let heard_video = gate
            .heard
            .as_ref()
            .is_some_and(|heard| heard.source.video_id().is_some());
        if !heard_video || matches!(gate.reading, HeardReading::NotHeard | HeardReading::AnotherSong) {
            return;
        }
        match self
            .keep_heard_unlocked(
                unlocked,
                provider,
                external_id,
                requested_by,
                AcquisitionOrigin::Play,
                target,
                &[gate],
                ChainRestart::Own,
            )
            .await
        {
            Ok((path, _)) => info!("The play of {provider}:{external_id} kept what it played: {path}"),
            Err(e) => debug!("The play of {provider}:{external_id} could not keep what it played: {e}"),
        }
    }

    /// Queues a play's download, judged by its gates. `held` is what the play heard, kept since
    /// before its gate was built; without it, what its gates heard is kept from here.
    #[allow(clippy::too_many_arguments)] // the play's facts, whose library it is for and its gate
    fn queue_play_download(
        &self,
        provider: &str,
        external_id: &str,
        source: DownloadSource,
        requested_by: Option<&str>,
        client_id: Option<&str>,
        owner: Option<&str>,
        target: &AcquisitionTarget,
        gates: Vec<HeartGate>,
        held: Option<HeldWhileRunning>,
    ) {
        // The lossless sources the play asks, as the walk's first steps give them now.
        let member = self
            .play_source()
            .filter(|(asked, _)| *asked == source)
            .and_then(|(_, member)| member);
        let on_queued = || {
            // A held song's row keeps the line it waits with: a play never takes it over.
            if self
                .tracker()
                .is_some_and(|tracker| tracker.is_held(provider, external_id))
            {
                return;
            }
            // Same row a heart gets, opened before the worker can report its first stage.
            let routing = self
                .extras
                .id_registry
                .as_ref()
                .and_then(|r| r.lookup(external_id))
                .map(|shared| shared.snapshot());
            if let Some(tracker) = self.tracker() {
                tracker.begin(
                    provider,
                    external_id,
                    client_id,
                    owner,
                    routing.as_ref().and_then(|r| r.artist.as_deref()),
                    routing.as_ref().and_then(|r| r.title.as_deref()),
                    routing.as_ref().and_then(|r| r.album.as_deref()),
                );
                tracker.stage(
                    provider,
                    external_id,
                    AcquisitionState::Queued,
                    Some(if source == DownloadSource::YouTube {
                        "YouTube"
                    } else if member == Some(LosslessMember::Mornye) {
                        "Mornye"
                    } else {
                        "Soulseek"
                    }),
                    None,
                );
            }
        };
        let own_gates = gates.clone();
        let Some(request) = self.direct_queue.try_enqueue_play_for(
            target,
            provider,
            external_id,
            source,
            requested_by,
            Some(&on_queued),
            gates,
            member,
        ) else {
            return;
        };
        // What the play heard is kept until its download, and any keep of what it played, ends.
        let held = held.or_else(|| {
            let heard_holders: Vec<Holder> = own_gates
                .iter()
                .map(|gate| Holder {
                    user: gate.user.clone(),
                    heard: gate.heard.clone(),
                    ..Default::default()
                })
                .collect();
            self.hold_while_running(provider, external_id, &heard_holders, true)
        });
        let tracker = self.tracker().cloned();
        let coordinator = self.me.clone();
        let (provider, external_id) = (provider.to_string(), external_id.to_string());
        let (requested_by, target) = (requested_by.map(str::to_string), target.clone());
        let owner = owner.map(str::to_string);
        if let Some(me) = self.me.upgrade() {
            me.spawn_chain_root(Vec::new(), Vec::new(), move |mut unlocked| async move {
                let _held = held;
                let outcome = match coordinator.upgrade() {
                    Some(coord) => match coord
                        .wait_completion_unlocked(&mut unlocked, &request.completion, None)
                        .await
                    {
                        ChainWait::Outcome(outcome) => outcome,
                        ChainWait::TakenBack | ChainWait::Cancelled => return,
                    },
                    None => request.completion.wait_unlocked(&mut unlocked).await,
                };
                let Err(reason) = outcome else {
                    return;
                };
                if is_gate_cancelled(&reason) || reason.downcast_ref::<QueueGateClosed>().is_some() {
                    debug!("Play download stopped at folder gate for {provider}:{external_id}: {reason}");
                    return;
                }
                debug!("Play download failed for {provider}:{external_id}: {reason}");
                // Nothing its gate could pass: the play keeps what it played instead.
                let mine = |gate: &&HeartGate| {
                    !request.completion.ledger().accepted(&gate.user)
                        && reason.downcast_ref::<AcquisitionHeld>().is_none()
                };
                if let (Some(coordinator), Some(gate)) =
                    (coordinator.upgrade(), own_gates.iter().find(mine).cloned())
                {
                    coordinator
                        .keep_play_heard_unlocked(
                            &mut unlocked,
                            &provider,
                            &external_id,
                            requested_by.as_deref(),
                            &target,
                            gate,
                        )
                        .await;
                }
                // A heart that joined owns the row, and may still be trying its next source; a held
                // song's row keeps the line it waits with.
                if !request.is_star
                    && !request.heart_joined()
                    && let Some(tracker) = tracker
                    && !tracker.is_held(&provider, &external_id)
                {
                    // The play's own person misses the song; anyone else's want of it stays open.
                    let person: Vec<String> = owner.into_iter().collect();
                    tracker.fail_wants(&provider, &external_id, &person, Some(&reason.to_string()));
                }
            });
        }
    }

    /// A play during a Soulseek outage waits for it like a heart, but only in memory: a play is a
    /// hint, and one lost to a restart costs a replay.
    #[allow(clippy::too_many_arguments)] // the play's facts, whose library it is for and its gate
    async fn hold_then_queue_play(
        &self,
        provider: &str,
        external_id: &str,
        source: DownloadSource,
        requested_by: Option<&str>,
        client_id: Option<&str>,
        owner: Option<&str>,
        target: &AcquisitionTarget,
        gates: Vec<HeartGate>,
        held: Option<HeldWhileRunning>,
    ) {
        let key = format!("{provider}:{external_id}");
        let Some(link) = self.extras.soulseek.clone() else {
            return;
        };
        if link.read(false).await.map(|r| r.link) == Some(SoulseekLinkState::NotLoggedIn) {
            if !self.held_plays.lock().insert(key.clone()) {
                return;
            }
            link.wait_for_login(link.utc_now() + link.hold_limit()).await;
            self.held_plays.lock().remove(&key);
        }
        self.queue_play_download(
            provider,
            external_id,
            source,
            requested_by,
            client_id,
            owner,
            target,
            gates,
            held,
        );
    }

    /// A play's album through Lidarr, the played song's file judged by the play's own gate.
    async fn hand_play_to_lidarr(
        &self,
        key: &str,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        gates: &[HeartGate],
    ) {
        if self.lidarr.keeps_albums() {
            if !self
                .lidarr
                .hand_over_song(
                    provider,
                    external_id,
                    requested_by,
                    AcquisitionOrigin::Play,
                    false,
                )
                .await
            {
                self.lidarr_plays.lock().remove(key);
            }
            return;
        }
        match self
            .lidarr
            .try_acquire_track(
                provider,
                external_id,
                false,
                requested_by,
                AcquisitionOrigin::Play,
                gates,
            )
            .await
        {
            Ok(true) => return,
            Ok(false) => debug!("Lidarr took no album for played track {provider}:{external_id}"),
            Err(e) => debug!("Lidarr hand-off failed for played track {provider}:{external_id}: {e}"),
        }
        self.lidarr_plays.lock().remove(key);
    }

    pub fn queue_album(
        self: &Arc<Self>,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
    ) {
        self.queue_album_with(provider, album_external_id, requested_by, true);
    }

    /// [`Self::queue_album`] for a heart Lidarr already said it does not know, so Lidarr is skipped.
    pub fn queue_album_after_lidarr(
        self: &Arc<Self>,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
    ) {
        self.queue_album_with(provider, album_external_id, requested_by, false);
    }

    fn queue_album_with(
        self: &Arc<Self>,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        lidarr: bool,
    ) {
        let coordinator = Arc::clone(self);
        // Saved first, and listed before the chain is queued, so a take-back that comes next
        // finds both.
        let heart = self.save_heart(requested_by, provider, album_external_id, true);
        let run = self.album_run_with(provider, album_external_id, requested_by, heart);
        let (provider, album_id, requested_by) = owned3(provider, album_external_id, requested_by);
        let rows = vec![ChainRow::Album(provider.clone(), album_id.clone())];
        self.spawn_chain(
            rows,
            Vec::new(),
            in_heart(heart, async move {
                let _ = coordinator
                    .album_chain_with(
                        &provider,
                        &album_id,
                        requested_by.as_deref(),
                        None,
                        AcquisitionOrigin::AlbumHeart,
                        run,
                        lidarr,
                    )
                    .await;
            }),
        );
    }

    /// [`Self::queue_album`] into one library. A member's album comes song by song into the
    /// family pool, each song starred for them where it lands.
    pub fn queue_album_for(
        self: &Arc<Self>,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        target: AcquisitionTarget,
    ) {
        let AcquisitionTarget::Member(user) = target else {
            self.queue_album(provider, album_external_id, requested_by);
            return;
        };
        let coordinator = Arc::clone(self);
        let heart = self.save_heart(Some(&user), provider, album_external_id, true);
        let run = self.album_run_with(provider, album_external_id, [user.as_str()], heart);
        let (provider, album_id, requested_by) = owned3(provider, album_external_id, requested_by);
        let rows = vec![ChainRow::Album(provider.clone(), album_id.clone())];
        self.spawn_chain(
            rows,
            Vec::new(),
            in_heart(heart, async move {
                coordinator
                    .member_album_chain(
                        &provider,
                        &album_id,
                        requested_by.as_deref(),
                        &user,
                        true,
                        AcquisitionOrigin::AlbumHeart,
                        run,
                    )
                    .await;
            }),
        );
    }

    /// Hearted songs whose album follows them (DownloadAlbumOnSongStar). Each song goes down the
    /// song chain first, then the album goes down the album chain, as an album heart would,
    /// once the songs that landed show in the library (waiting at most [`LandedSongWait`]), so
    /// the walk skips them rather than fetching them again. When Lidarr took a song on it
    /// brings the whole album, so the walk is left out. A member's album songs are not starred
    /// for them: only the songs they hearted are. `owner` is who the album's progress list
    /// belongs to.
    #[cfg(test)]
    pub fn queue_tracks_then_album_for(
        self: &Arc<Self>,
        songs: &[(String, String)],
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        owner: Option<&str>,
        target: AcquisitionTarget,
    ) {
        self.queue_hearts_then_album_for(
            songs,
            provider,
            album_external_id,
            requested_by,
            owner,
            target,
            Vec::new(),
        );
    }

    /// [`Self::queue_tracks_then_album_for`] for a star's hearts: each song's chain holds the run
    /// filed under its row key in `runs` until that song's outcome.
    #[allow(clippy::too_many_arguments)] // the walk's facts and each song's run
    pub(crate) fn queue_hearts_then_album_for(
        self: &Arc<Self>,
        songs: &[(String, String)],
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        owner: Option<&str>,
        target: AcquisitionTarget,
        runs: Vec<(String, HeartRun)>,
    ) {
        let coordinator = Arc::clone(self);
        let songs = songs.to_vec();
        let (provider, album_id, requested_by) = owned3(provider, album_external_id, requested_by);
        let owner = owner.map(str::to_string);
        let mut rows: Vec<ChainRow> = songs
            .iter()
            .map(|(provider, external_id)| ChainRow::Song(provider.clone(), external_id.clone()))
            .collect();
        rows.push(ChainRow::Album(provider.clone(), album_id.clone()));
        // The heart is saved with the star: a member's album songs are not starred for them, only
        // the songs they hearted are.
        let heart = match &target {
            AcquisitionTarget::Shared => self.save_heart(requested_by.as_deref(), &provider, &album_id, true),
            AcquisitionTarget::Member(user) => self.save_heart(Some(user), &provider, &album_id, false),
        };
        self.spawn_chain_root(rows, Vec::new(), move |mut unlocked| {
            in_heart(heart, async move {
                coordinator
                    .acquire_hearts_then_album_unlocked(
                        &mut unlocked,
                        &songs,
                        &provider,
                        &album_id,
                        requested_by.as_deref(),
                        owner.as_deref(),
                        &target,
                        runs,
                    )
                    .await;
            })
        });
    }

    /// Saves `user`'s heart of the album before its chain starts; its number. Nothing without
    /// saved hearts or a person.
    fn save_heart(
        &self,
        user: Option<&str>,
        provider: &str,
        album_external_id: &str,
        star: bool,
    ) -> Option<u64> {
        let store = self.hearts()?;
        let user = user.map(str::trim).filter(|user| !user.is_empty())?;
        let mut heart = AlbumHeart::new(user, provider, album_external_id);
        heart.star = star;
        heart.catalog = self.catalog_of(album_external_id);
        Some(store.add(heart))
    }

    /// What the id registry knows of the album now.
    fn catalog_of(&self, album_external_id: &str) -> Option<octo_core::soulseek::SoulseekRouting> {
        self.extras
            .id_registry
            .as_ref()?
            .lookup(album_external_id)
            .map(|routing| routing.snapshot())
    }

    /// [`Self::queue_tracks_then_album_for`], run to its end.
    #[cfg(test)]
    pub async fn acquire_tracks_then_album(
        &self,
        songs: &[(String, String)],
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        owner: Option<&str>,
        target: &AcquisitionTarget,
    ) {
        self.acquire_hearts_then_album(
            songs,
            provider,
            album_external_id,
            requested_by,
            owner,
            target,
            Vec::new(),
        )
        .await;
    }

    /// [`Self::queue_hearts_then_album_for`], run to its end.
    #[allow(dead_code, clippy::too_many_arguments)] // the walk's facts and each song's run
    pub(crate) async fn acquire_hearts_then_album(
        &self,
        songs: &[(String, String)],
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        owner: Option<&str>,
        target: &AcquisitionTarget,
        runs: Vec<(String, HeartRun)>,
    ) {
        let songs = songs.to_vec();
        let (provider, album_external_id) = (provider.to_string(), album_external_id.to_string());
        let requested_by = requested_by.map(str::to_string);
        let owner = owner.map(str::to_string);
        let target = target.clone();
        self.run_in_root(move |me, mut unlocked| async move {
            me.acquire_hearts_then_album_unlocked(
                &mut unlocked,
                &songs,
                &provider,
                &album_external_id,
                requested_by.as_deref(),
                owner.as_deref(),
                &target,
                runs,
            )
            .await;
        })
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn acquire_hearts_then_album_unlocked(
        &self,
        unlocked: &mut Unlocked,
        songs: &[(String, String)],
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        owner: Option<&str>,
        target: &AcquisitionTarget,
        mut runs: Vec<(String, HeartRun)>,
    ) {
        let chains: Vec<_> = songs
            .iter()
            .map(|(song_provider, external_id)| {
                let key = key_of(song_provider, external_id);
                let run = runs
                    .iter()
                    .position(|(song, _)| *song == key)
                    .map(|at| runs.swap_remove(at).1);
                let (song_provider, external_id) = (song_provider.clone(), external_id.clone());
                let requested_by = requested_by.map(str::to_string);
                let target = target.clone();
                async move {
                    let outcome = self
                        .run_in_root({
                            let song_provider = song_provider.clone();
                            let external_id = external_id.clone();
                            move |me, mut song_unlocked| async move {
                                me.acquire_track_via_unlocked(
                                    &mut song_unlocked,
                                    &song_provider,
                                    &external_id,
                                    requested_by.as_deref(),
                                    None,
                                    &target,
                                    AcquisitionOrigin::Heart,
                                    true,
                                    ChainRestart::GateList,
                                    None,
                                    run,
                                    false,
                                )
                                .await
                            }
                        })
                        .await;
                    (song_provider, external_id, outcome)
                }
            })
            .collect();
        let mut landed = Vec::new();
        let mut lidarr = false;
        let mut cancelled = false;
        for (song_provider, external_id, outcome) in futures::future::join_all(chains).await {
            match outcome {
                Ok(TrackOutcome::Landed(_) | TrackOutcome::KeptAsHeard(_)) => {
                    landed.push(key_of(&song_provider, &external_id))
                }
                Ok(TrackOutcome::HandedToLidarr) => lidarr = true,
                Ok(
                    TrackOutcome::AlreadyThere
                    | TrackOutcome::Failed(_)
                    | TrackOutcome::Held(_)
                    | TrackOutcome::TakenBack,
                ) => {}
                Err(e) if is_gate_cancelled(&e) => cancelled = true,
                Err(e) => warn!("Hearted song {song_provider}:{external_id} failed: {e}"),
            }
        }
        if cancelled || self.is_shutting_down() {
            return;
        }
        if lidarr {
            info!(
                "Lidarr took on a hearted song, and with it its album; album {album_external_id} is not walked as well"
            );
            self.end_task_heart();
            return;
        }
        let cancel = GateCancel::none();
        if !self
            .wait_for_landed_unlocked(unlocked, &landed, album_external_id, &cancel)
            .await
        {
            return;
        }

        info!("Hearted song's album {album_external_id} goes down the album-heart chain");
        self.begin_album(provider, album_external_id, owner);
        let hearted: Vec<String> = songs.iter().map(|(_, id)| id.clone()).collect();
        match target {
            AcquisitionTarget::Shared => {
                if let Err(e) = self
                    .acquire_album_as_unlocked_with_settled(
                        unlocked,
                        provider,
                        album_external_id,
                        requested_by,
                        None,
                        AcquisitionOrigin::AlbumHeart,
                        hearted,
                    )
                    .await
                    && !is_gate_cancelled(&e)
                {
                    warn!("Album {provider}:{album_external_id} of a hearted song failed: {e}");
                }
            }
            AcquisitionTarget::Member(user) => {
                self.acquire_album_for_member_unlocked(
                    unlocked,
                    provider,
                    album_external_id,
                    requested_by,
                    user,
                    false,
                    AcquisitionOrigin::AlbumHeart,
                    hearted,
                )
                .await;
            }
        }
    }

    /// Waits until none of `rows` (songs that landed) is still running in the tracker, extending
    /// [`LandedSongWait::max_wait`] by any time `Target::MusicRoot` spends closed and waking via
    /// [`RootSignal`] when rows end. Returns `false` if canceled or taken back.
    pub(crate) async fn wait_for_landed_unlocked(
        &self,
        unlocked: &mut Unlocked,
        rows: &[String],
        album_external_id: &str,
        cancel: &GateCancel,
    ) -> bool {
        if rows.is_empty() {
            return true;
        }
        struct UnsubOnDrop<'a> {
            tracker: &'a AcquisitionTracker,
            id: u64,
        }
        impl Drop for UnsubOnDrop<'_> {
            fn drop(&mut self) {
                self.tracker.unsubscribe_ended(self.id);
            }
        }
        if let Some(tracker) = self.tracker() {
            let (tx, mut rx) = root_channel(0u64);
            let tx = Arc::new(tx);
            let tx_cb = Arc::clone(&tx);
            let listener_id = tracker.subscribe_ended(Arc::new(move |_| {
                tx_cb.send_modify(|n| *n = n.wrapping_add(1));
            }));
            let _unsub = UnsubOnDrop {
                tracker,
                id: listener_id,
            };
            let wait = *self.landed_wait.lock();
            if rows.iter().any(|key| tracker.is_running(key)) {
                if let Some(parts) = self.direct_queue.gate_parts() {
                    let deadline = parts.gate.deadline(Target::MusicRoot, wait.max_wait);
                    loop {
                        rx.mark_unchanged();
                        if !rows.iter().any(|key| tracker.is_running(key)) {
                            break;
                        }
                        let (u_deadline, beside) = unlocked.beside();
                        tokio::select! {
                            biased;
                            end = deadline.wait(u_deadline, cancel) => {
                                match end {
                                    DeadlineEnd::Expired => {
                                        info!(
                                            "The hearted song is not in the library after {} s; album {album_external_id} goes on without waiting longer",
                                            wait.max_wait.as_secs()
                                        );
                                        break;
                                    }
                                    DeadlineEnd::Cancelled | DeadlineEnd::TakenBack => return false,
                                }
                            }
                            changed = rx.changed_beside(&beside) => {
                                if changed.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                } else {
                    let until = tokio::time::Instant::now() + wait.max_wait;
                    loop {
                        rx.mark_unchanged();
                        if !rows.iter().any(|key| tracker.is_running(key)) {
                            break;
                        }
                        if tokio::time::Instant::now() >= until {
                            info!(
                                "The hearted song is not in the library after {} s; album {album_external_id} goes on without waiting longer",
                                wait.max_wait.as_secs()
                            );
                            break;
                        }
                        let (_u, beside) = unlocked.beside();
                        tokio::select! {
                            biased;
                            () = tokio::time::sleep_until(until) => {
                                if rows.iter().any(|key| tracker.is_running(key)) {
                                    info!(
                                        "The hearted song is not in the library after {} s; album {album_external_id} goes on without waiting longer",
                                        wait.max_wait.as_secs()
                                    );
                                }
                                break;
                            }
                            changed = rx.changed_beside(&beside) => {
                                if changed.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(owned) = &self.extras.owned {
            owned.forget();
        }
        true
    }

    /// Every song of an outside album where `user`'s music goes (their own library, or the shared
    /// one), one heart chain each with no Lidarr, which hands back no file to wait on, each run
    /// for `origin`. With `star`, each song is starred for them once it shows in their library.
    /// Answers where each song that landed is.
    pub async fn acquire_album_for_member(
        &self,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        user: &str,
        star: bool,
        origin: AcquisitionOrigin,
    ) -> Vec<String> {
        self.acquire_album_for_member_with_settled(
            provider,
            album_external_id,
            requested_by,
            user,
            star,
            origin,
            Vec::new(),
        )
        .await
    }

    async fn acquire_album_for_member_with_settled(
        &self,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        user: &str,
        star: bool,
        origin: AcquisitionOrigin,
        settled: Vec<String>,
    ) -> Vec<String> {
        let people = (origin == AcquisitionOrigin::AlbumHeart).then_some(user);
        let run = self.album_run(provider, album_external_id, people);
        run.settle_tracks(settled);
        self.member_album_chain(provider, album_external_id, requested_by, user, star, origin, run)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn acquire_album_for_member_unlocked(
        &self,
        _unlocked: &mut Unlocked,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        user: &str,
        star: bool,
        origin: AcquisitionOrigin,
        settled: Vec<String>,
    ) -> Vec<String> {
        self.acquire_album_for_member_with_settled(
            provider,
            album_external_id,
            requested_by,
            user,
            star,
            origin,
            settled,
        )
        .await
    }

    /// [`Self::acquire_album_for_member`] with its place on the running chains, which ends with it.
    #[allow(clippy::too_many_arguments)] // the album, whose it is, why it runs, and its place
    async fn member_album_chain(
        &self,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        user: &str,
        star: bool,
        origin: AcquisitionOrigin,
        run: AlbumRun,
    ) -> Vec<String> {
        let walk = self.walk_album_for_member(
            provider,
            album_external_id,
            requested_by,
            user,
            star,
            origin,
            &run,
        );
        let ended = AssertUnwindSafe(walk).catch_unwind().await;
        self.album_run_over(provider, album_external_id, run, ended)
    }

    /// The songs of [`Self::member_album_chain`], until `run` stops it.
    #[allow(clippy::too_many_arguments)] // the album, whose it is, why it runs, and its place
    async fn walk_album_for_member(
        &self,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        user: &str,
        star: bool,
        origin: AcquisitionOrigin,
        run: &AlbumRun,
    ) -> Vec<String> {
        let Some(family) = self.family.get().cloned() else {
            return Vec::new();
        };
        let Some(album) = family.metadata.get_album(provider, album_external_id).await else {
            // The saved heart stays: the lookup may work later, so a restart or an edit to the
            // member runs the chain once more on purpose. Only the wants nothing else fetches end:
            // another person's own chain of a song of the album keeps theirs open.
            self.end_album_songs(
                provider,
                album_external_id,
                run,
                "Octo could no longer look this album up, so nothing was downloaded.",
            );
            return Vec::new();
        };
        let tracks: Vec<_> = album
            .songs
            .iter()
            .filter(|song| song.external_id.as_deref().is_some_and(|id| !id.is_empty()))
            .collect();
        if let Some(tracker) = self.tracker() {
            let listed: Vec<(String, Option<String>, Option<String>, Option<String>)> = tracks
                .iter()
                .map(|song| {
                    (
                        song.external_id.clone().unwrap_or_default(),
                        Some(song.artist.clone()),
                        Some(song.title.clone()),
                        Some(album.title.clone()),
                    )
                })
                .collect();
            tracker.announce(provider, Some(album_external_id), None, &listed);
        }
        let target = family.gate.request_target(user);
        info!(
            "Album '{}' for {user}: {} song(s) into {}",
            album.title,
            tracks.len(),
            match target {
                AcquisitionTarget::Shared => "the shared library",
                AcquisitionTarget::Member(_) => "their own library",
            }
        );
        let mut landed = Vec::new();
        // Each song's chain carries the album's gate: its track's own recording, filed by sound.
        let _gate = match self
            .album_gate_up_with(
                provider,
                album_external_id,
                &album,
                user,
                origin,
                &run.settled_tracks(),
            )
            .await
        {
            Ok(gate) => gate,
            Err(()) => return Vec::new(),
        };
        // Every wait before the album's songs is over: the turns this run held hand on now.
        self.gates_up(&album_base_key(provider, album_external_id), true);
        // Each song is filed at its place on this album, with the album tags its songs settle.
        let held = HeldListing {
            hold: self.direct_downloads.hold_album_listing(provider, &album),
            downloads: Arc::clone(&self.direct_downloads),
        };
        for song in tracks {
            if run.stopped() {
                break;
            }
            let track_provider = song.external_provider.as_deref().unwrap_or(provider);
            let track_id = song.external_id.as_deref().unwrap_or_default();
            // A song that waited out an outage before a restart waits on in this chain, from the
            // outage's first start: the place its hold kept for them is theirs to leave now.
            if run.has_heart() {
                self.leave_outage_song(track_provider, track_id, user);
            }
            match self
                .acquire_track_waiting(
                    track_provider,
                    track_id,
                    requested_by,
                    run.outage_since(),
                    &target,
                    origin,
                )
                .await
            {
                Ok(TrackOutcome::Landed(path) | TrackOutcome::KeptAsHeard(path)) => {
                    if star {
                        let shown = family.pool.link_path(&path, user).unwrap_or_else(|| path.clone());
                        family.pool.star_when_indexed(user, &shown);
                    }
                    landed.push(path);
                }
                Ok(_) => {}
                Err(e) => warn!("Album song {track_provider}:{track_id} for {user} failed: {e}"),
            }
            self.album_run_left(provider, album_external_id, run, false);
        }
        held.finish(provider, &album).await;
        self.album_row(provider, album_external_id);
        // Every song went down every source: the album is as whole as it will get.
        if !run.stopped() {
            self.album_whole(run);
        }
        landed
    }

    /// `user`'s place in the Soulseek outage hold of an album heart's song, left by the chain
    /// that waited before a restart, ends: this chain waits in its own place.
    fn leave_outage_song(&self, provider: &str, external_id: &str, user: &str) {
        let Some(holds) = self.extras.holds.as_ref() else {
            return;
        };
        let key = HeldAcquisition {
            kind: HeldKind::Track,
            provider: provider.to_string(),
            external_id: external_id.to_string(),
            ..Default::default()
        }
        .key();
        let theirs = holds.get(&key).is_some_and(|record| {
            record.origin() == AcquisitionOrigin::AlbumHeart
                && record
                    .holders
                    .iter()
                    .any(|holder| eq_ignore_case(holder.user.trim(), user.trim()))
        });
        if theirs {
            self.leave_outage_hold(holds, &key, Some(user));
        }
    }

    /// The catalog's listing of an outside album.
    async fn album_listing(&self, provider: &str, album_external_id: &str) -> Option<Album> {
        let metadata = self
            .extras
            .metadata
            .clone()
            .or_else(|| self.family.get().map(|family| family.metadata.clone()))?;
        metadata.get_album(provider, album_external_id).await
    }

    /// Builds and registers `user`'s gate of a hearted album before any of its tracks is fetched,
    /// answering the chain's hold on it (None when no gates are built at all). Err when the album
    /// heart holds instead, for the catalog or MusicBrainz, its row saying so.
    #[cfg(test)]
    async fn album_gate_up(
        &self,
        provider: &str,
        album_external_id: &str,
        album: &Album,
        user: &str,
        origin: AcquisitionOrigin,
    ) -> Result<Option<AlbumGateHold>, ()> {
        self.album_gate_up_with(provider, album_external_id, album, user, origin, &[])
            .await
    }

    async fn album_gate_up_with(
        &self,
        provider: &str,
        album_external_id: &str,
        album: &Album,
        user: &str,
        origin: AcquisitionOrigin,
        extra_settled: &[String],
    ) -> Result<Option<AlbumGateHold>, ()> {
        let (Some(builder), Some(store)) = (self.extras.gates.clone(), self.extras.album_gates.clone())
        else {
            return Ok(None);
        };
        if user.trim().is_empty() {
            return Ok(None);
        }
        let mut tracks = Vec::new();
        for song in album
            .songs
            .iter()
            .filter(|song| song.external_id.as_deref().is_some_and(|id| !id.is_empty()))
        {
            let track_provider = song.external_provider.as_deref().unwrap_or(provider);
            let track_id = song.external_id.clone().unwrap_or_default();
            let holder = Holder {
                user: user.trim().to_string(),
                ..Default::default()
            };
            let named = || HeardRecording {
                isrcs: song
                    .isrc
                    .as_deref()
                    .and_then(octo_core::common::SongIdentity::normalize_isrc)
                    .into_iter()
                    .collect(),
                title: song.title.clone(),
                artist: song.artist.clone(),
                ..Default::default()
            };
            let r = match builder.build(track_provider, &track_id, &holder, origin).await {
                // An album track's gate never ends: it goes on with what is known of it.
                GateStart::Ready(gate) => gate.r.unwrap_or_else(named),
                // A family request never holds: the track goes on with what is known of it.
                GateStart::Hold { gate, .. } if origin == AcquisitionOrigin::Request => {
                    gate.r.unwrap_or_else(named)
                }
                GateStart::Hold {
                    waiting_for,
                    question,
                    ..
                } => {
                    self.hold_album(
                        provider,
                        album_external_id,
                        Some(user),
                        origin,
                        waiting_for,
                        question,
                    );
                    return Err(());
                }
            };
            tracks.push(AlbumGateTrack {
                catalog_track_id: track_id,
                disc: song.disc_number,
                position: song.track,
                title: song.title.clone(),
                artist: song.artist.clone(),
                duration_seconds: song.duration,
                r,
            });
        }
        let gate = AlbumGate {
            user: user.trim().to_string(),
            origin,
            tracks,
        };
        // Tracks already held for this album wait where they are: no walk fetches them again, and
        // this person joins each of them by their album heart, so its proof or a keep lands it for
        // them too. A song's own hold of one of its tracks that holds files is one of them: it
        // becomes this album's held track. One holding no file is left to the walk, whose hold of
        // the track joins it.
        let album_key = key_of(provider, album_external_id);
        let track_of = |record: &HeldAcquisition| {
            gate.tracks
                .iter()
                .find(|track| track.catalog_track_id == record.external_id)
                .map(|track| HeldAlbumTrack {
                    album_key: album_key.clone(),
                    song_ids: vec![track.catalog_track_id.clone()],
                    artist: track.artist.clone(),
                    title: track.title.clone(),
                    duration_seconds: track.duration_seconds,
                    r: track.r.clone(),
                })
        };
        // The song holds that hold a file not told gone (one whose folder cannot be told counts as held).
        let mut holding: HashSet<String> = HashSet::new();
        if let Some(holds) = self.extras.holds.as_ref() {
            for record in holds.snapshot() {
                let candidate = record.album_track.is_none()
                    && record.kind == HeldKind::Track
                    && record.waiting_for.is_some()
                    && record.origin() == AcquisitionOrigin::Heart
                    && eq_ignore_case(&record.provider, provider);
                if candidate
                    && holds
                        .tell_async(&record)
                        .await
                        .iter()
                        .any(|(_, judged)| judged.state != FileState::Gone)
                {
                    holding.insert(record.key());
                }
            }
        }
        let held: Vec<(HeldAcquisition, Option<HeldAlbumTrack>)> = self
            .extras
            .holds
            .as_ref()
            .map(|holds| {
                holds
                    .snapshot()
                    .into_iter()
                    .filter_map(|record| {
                        let track = match &record.album_track {
                            Some(track) if track.album_key == album_key => None,
                            Some(_) => return None,
                            None => {
                                // A heart's own hold of the song only: an import's is judged as
                                // one, never as an album's track.
                                let song_hold = record.kind == HeldKind::Track
                                    && record.waiting_for.is_some()
                                    && record.origin() == AcquisitionOrigin::Heart
                                    && eq_ignore_case(&record.provider, provider)
                                    && holding.contains(&record.key());
                                match track_of(&record) {
                                    Some(track) if song_hold => Some(track),
                                    _ => return None,
                                }
                            }
                        };
                        Some((record, track))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if let Some(holds) = self.extras.holds.as_ref() {
            let joining: Vec<&(HeldAcquisition, Option<HeldAlbumTrack>)> = held
                .iter()
                .filter(|(record, _)| {
                    !record.holders.iter().any(|holder| {
                        eq_ignore_case(holder.user.trim(), user.trim())
                            && holder
                                .routes_in(record)
                                .contains(&super::soulseek_hold_store::HoldRoute::Album)
                    })
                })
                .collect();
            for (record, track) in &joining {
                holds.hold(HeldAcquisition {
                    kind: record.kind,
                    provider: record.provider.clone(),
                    external_id: record.external_id.clone(),
                    requested_by: record.requested_by.clone(),
                    held_since_utc: record.held_since_utc,
                    origin: record.origin,
                    waiting_for: record.waiting_for,
                    holders: vec![Holder {
                        user: user.trim().to_string(),
                        routes: vec![super::soulseek_hold_store::HoldRoute::Album],
                        ..Default::default()
                    }],
                    album_track: track.clone(),
                    ..Default::default()
                });
                info!(
                    "{user} joins held {}, a track of their hearted album",
                    record.key()
                );
            }
            if !joining.is_empty() {
                self.album_row(provider, album_external_id);
            }
        }
        let mut settled: Vec<String> = held.into_iter().map(|(record, _)| record.external_id).collect();
        settled.extend(extra_settled.iter().cloned());
        Ok(Some(store.register(provider, album_external_id, gate, settled)))
    }

    /// A hearted album whose tracks' recordings the catalog or MusicBrainz could not answer for,
    /// or whose album a Lidarr step run last could not look up, holds as one, its row saying what
    /// it waits for, and runs again once that answers.
    fn hold_album(
        &self,
        provider: &str,
        album_external_id: &str,
        user: Option<&str>,
        origin: AcquisitionOrigin,
        waiting_for: WaitingFor,
        question: Option<String>,
    ) {
        let Some(holds) = self.extras.holds.as_ref() else {
            return;
        };
        let user = user.map(str::trim).filter(|user| !user.is_empty());
        let line = waiting_line(waiting_for);
        let kept = holds.hold(HeldAcquisition {
            kind: HeldKind::Album,
            provider: provider.to_string(),
            external_id: album_external_id.to_string(),
            requested_by: user.map(str::to_string),
            held_since_utc: Utc::now(),
            origin: Some(origin),
            waiting_for: Some(waiting_for),
            holders: user
                .map(|user| Holder {
                    user: user.to_string(),
                    ..Default::default()
                })
                .into_iter()
                .collect(),
            line: Some(line.to_string()),
            ..Default::default()
        });
        if let Some(tracker) = self.tracker() {
            let owners: Vec<String> = kept.holders.iter().map(|holder| holder.user.clone()).collect();
            tracker.hold_album_row(provider, album_external_id, &owners, line, false);
        }
        info!("Holding album {}: {line}", kept.key());
        if waiting_for == WaitingFor::MusicBrainz
            && let Some(question) = question
        {
            self.re_ask_for(&kept.key(), &question);
        }
        if waiting_for == WaitingFor::Deezer {
            self.deezer_filed(&kept.key());
        }
    }

    /// The held album track `track_id` would be for `user`: the album gate their chain runs
    /// with, else a hold of that track already kept for an album.
    fn album_track_of(&self, provider: &str, track_id: &str, user: &str) -> Option<HeldAlbumTrack> {
        if let Some((album_id, _, track)) = self
            .extras
            .album_gates
            .as_ref()
            .and_then(|gates| gates.for_track(provider, track_id, user))
        {
            return Some(HeldAlbumTrack {
                album_key: key_of(provider, &album_id),
                song_ids: vec![track.catalog_track_id.clone()],
                artist: track.artist,
                title: track.title,
                duration_seconds: track.duration_seconds,
                r: track.r,
            });
        }
        self.extras
            .holds
            .as_ref()?
            .records_for(&track_base_key(provider, track_id))
            .into_iter()
            .find_map(|record| record.album_track)
    }

    /// The album row of a hearted album says how many of its tracks wait, owned by everyone whose
    /// heart of the album holds one, named from the album's listing, and offers to keep them anyway; once none waits,
    /// it lets the row go.
    pub(crate) fn album_row(&self, provider: &str, album_external_id: &str) {
        self.album_row_for(provider, album_external_id, None);
    }

    /// [`Self::album_row`] after `leaver` took their heart of the album back: they leave the row's
    /// owners, and with no held track left the row is removed instead of completed, since nothing
    /// landed. With no one leaving it is [`Self::album_row`].
    fn album_row_for(&self, provider: &str, album_external_id: &str, leaver: Option<&str>) {
        let (Some(tracker), Some(holds)) = (self.tracker(), self.extras.holds.as_ref()) else {
            return;
        };
        let album_key = key_of(provider, album_external_id);
        let held: Vec<HeldAcquisition> = holds
            .snapshot()
            .into_iter()
            .filter(|record| {
                record
                    .album_track
                    .as_ref()
                    .is_some_and(|track| track.album_key == album_key)
            })
            .collect();
        if held.is_empty() {
            if let Some(user) = leaver
                && tracker.leave_owner(provider, album_external_id, user)
            {
                return;
            }
            // The album heart itself still waits for someone: nothing landed for it.
            let own = HeldAcquisition {
                kind: HeldKind::Album,
                provider: provider.to_string(),
                external_id: album_external_id.to_string(),
                ..Default::default()
            };
            if !holds.records_for(&own.base_key()).is_empty() {
                return;
            }
            if tracker.is_held(provider, album_external_id) {
                tracker.release_row(provider, album_external_id, holds);
                // A stop decides nothing: the row stays as it is for the next start.
                if !tracker.stopping() {
                    // The songs the album lists decide how it ends: with some listed and none
                    // landed or running, no source brought it.
                    let tally = tracker.album_tally(provider, album_external_id);
                    if tally.listed > 0 && !tally.landed && !tally.running {
                        tracker.album_failed(provider, album_external_id, Some(NO_ALBUM_SOURCE));
                    } else {
                        tracker.album_done(provider, album_external_id);
                    }
                }
            }
            return;
        }
        let mut owners: Vec<String> = Vec::new();
        for holder in held.iter().flat_map(|record| {
            record
                .holders
                .iter()
                .filter(move |holder| by_album(holder, record))
        }) {
            if !owners
                .iter()
                .any(|known| eq_ignore_case(known, holder.user.trim()))
            {
                owners.push(holder.user.trim().to_string());
            }
        }
        let keep_anyway = held.iter().any(HeldAcquisition::keeps_anyway);
        tracker.hold_album_row(
            provider,
            album_external_id,
            &owners,
            &tracks_wait_line(held.len()),
            keep_anyway,
        );
        if let Some(user) = leaver
            && !owners.iter().any(|owner| eq_ignore_case(owner, user.trim()))
        {
            tracker.leave_owner(provider, album_external_id, user);
        }
        if let Some(album) = self
            .extras
            .id_registry
            .as_ref()
            .and_then(|ids| ids.lookup(album_external_id))
            .map(|shared| shared.snapshot())
        {
            let name = album.album.as_deref().or(album.title.as_deref());
            tracker.describe(provider, album_external_id, album.artist.as_deref(), name, name);
        }
    }

    /// The tracks a walk (or Lidarr's import) of a hearted album held, filed as held album tracks
    /// of `user`'s heart, each with its files, and the album's row.
    pub(crate) fn file_album_holds(
        &self,
        provider: &str,
        album_external_id: &str,
        user: &str,
        origin: AcquisitionOrigin,
    ) {
        let Some(store) = self.extras.album_gates.as_ref() else {
            return;
        };
        for (track_id, held) in store.take_held(provider, album_external_id, user) {
            let holder = self.holder_for(&track_id, Some(user));
            self.file_hold(
                provider,
                &track_id,
                Some(user),
                origin,
                held.waiting_for,
                vec![holder],
                &held.line,
                Some(&held),
                None,
                &mut Vec::new(),
            );
        }
        self.album_row(provider, album_external_id);
    }

    /// `user` took their heart of an album back: they leave every held track of it their album
    /// heart keeps them in (one their heart of the song also keeps them in stays theirs), and every
    /// song's own hold that heart joined, and a hold nobody is left in ends, its files deleted. A
    /// held track that only song hearts keep now is the song's own hold again, off the album's
    /// row. A chain of the album that ran for them alone starts nothing more, and they leave the
    /// album's row and the rows of its songs that wait for their turn. How many holds they left.
    pub fn leave_album_holds(&self, provider: &str, album_external_id: &str, user: &str) -> usize {
        // Their saved heart goes first, so nothing a start or a chain's end reads brings it back.
        self.forget_heart(provider, album_external_id, user);
        self.leave_album_runs(provider, album_external_id, user);
        let left = self.leave_album_places(provider, album_external_id, user);
        self.leave_album_songs(provider, album_external_id, user, false);
        // What they leave to someone else ends when nothing fetches or holds it for them either.
        self.end_orphaned_album_songs(provider, album_external_id);
        left
    }

    /// [`Self::leave_album_holds`] without the running chains and the songs' rows.
    fn leave_album_places(&self, provider: &str, album_external_id: &str, user: &str) -> usize {
        use super::soulseek_hold_store::HoldRoute;
        // The tracks a walk lists from now on are not theirs, and the claim no longer lists the
        // held tracks' rows for them.
        if let Some(tracker) = self.tracker() {
            tracker.leave_album_claim(provider, album_external_id, user);
        }
        let Some(holds) = self.extras.holds.as_ref() else {
            return 0;
        };
        let album_key = key_of(provider, album_external_id);
        let mut left = 0;
        for record in holds.snapshot().into_iter().filter(|record| {
            record
                .album_track
                .as_ref()
                .is_some_and(|track| track.album_key == album_key)
        }) {
            if !self.leave_by_route(&record, user, HoldRoute::Album) {
                continue;
            }
            left += 1;
            if let Some(still) = holds.get(&record.key())
                && !still
                    .holders
                    .iter()
                    .any(|holder| holder.routes_in(&still).contains(&HoldRoute::Album))
            {
                holds.update(&record.key(), as_song_hold);
            }
            self.let_row_go(&record.provider, &record.external_id, user);
            self.owner_leaves_if_gone(&record.provider, &record.external_id, user, None);
        }
        // A song's own hold they joined by this album heart while it held no file: the album it
        // names is this one.
        for record in holds.snapshot().into_iter().filter(|record| {
            record.album_track.is_none()
                && record.holders.iter().any(|holder| {
                    eq_ignore_case(holder.user.trim(), user.trim())
                        && by_album(holder, record)
                        && holder
                            .context
                            .as_ref()
                            .is_some_and(|context| key_of(provider, &context.catalog_album_id) == album_key)
                })
        }) {
            if self.leave_by_route(&record, user, HoldRoute::Album) {
                left += 1;
                self.let_row_go(&record.provider, &record.external_id, user);
                self.owner_leaves_if_gone(&record.provider, &record.external_id, user, None);
            }
        }
        // The album heart itself, held for an answer before any track was fetched.
        let album = HeldAcquisition {
            kind: HeldKind::Album,
            provider: provider.to_string(),
            external_id: album_external_id.to_string(),
            ..Default::default()
        };
        for record in holds.records_for(&album.base_key()).into_iter().filter(|record| {
            record
                .holders
                .iter()
                .any(|holder| eq_ignore_case(holder.user.trim(), user.trim()))
        }) {
            left += 1;
            holds.release_holder(&record.key(), user);
            if let Some(tracker) = self.tracker() {
                // They leave the album's row while it is still held, so a row left with nobody goes.
                tracker.leave_owner(provider, album_external_id, user);
                tracker.release_row(provider, album_external_id, holds);
            }
        }
        self.album_row_for(provider, album_external_id, Some(user));
        // The same for a row nothing holds: the album's chain runs on for whoever else it is for.
        if let Some(tracker) = self.tracker() {
            tracker.leave_row(provider, album_external_id, user);
        }
        left
    }

    /// Whether `user` has a saved heart of the album the hold `held` is for, which runs the song
    /// by its own start. Another album's heart of theirs does not. The held track's own album
    /// row names the album first; a hold that names no album at all cannot say which heart it
    /// came from, so any saved heart of theirs counts.
    fn has_saved_heart_of(&self, held: &HeldAcquisition, user: &str) -> bool {
        let Some(store) = self.hearts() else {
            return false;
        };
        let hearts = store.of_person(user.trim());
        if let Some(track) = &held.album_track {
            return hearts
                .iter()
                .any(|heart| key_of(&heart.provider, &heart.album_id) == track.album_key);
        }
        let albums: Vec<&str> = held
            .holders
            .iter()
            .filter(|holder| eq_ignore_case(holder.user.trim(), user.trim()))
            .filter_map(|holder| holder.context.as_ref())
            .map(|context| context.catalog_album_id.as_str())
            .collect();
        if albums.is_empty() {
            return !hearts.is_empty();
        }
        albums
            .iter()
            .any(|album| hearts.iter().any(|heart| heart.album_id == *album))
    }

    /// A heart that was waiting for Soulseek when Octo restarted. Its saved start time keeps the
    /// original deadline. Every person waiting in it runs their own chain again, into their own
    /// library, and each leaves the hold once their chain has finished either way. A person whose
    /// music may not be fetched now runs nothing and keeps their place ([`Self::refuse_outage_places`]).
    pub(crate) fn resume_track(self: &Arc<Self>, held: HeldAcquisition, mut runs: Vec<(String, HeartRun)>) {
        let mut refused = Vec::new();
        for user in Self::outage_people(&held) {
            let target = match self.target_of(user.as_deref()) {
                HeartTarget::Library(target) => target,
                HeartTarget::Refused(until) => {
                    refused.push((user, until));
                    continue;
                }
            };
            // A song an album heart waited on is run by that heart's own start, which leaves the
            // place when its chain reaches the song: running it here as well would fetch it twice.
            if held.origin() == AcquisitionOrigin::AlbumHeart
                && user
                    .as_deref()
                    .is_some_and(|user| self.has_saved_heart_of(&held, user))
            {
                continue;
            }
            let coordinator = Arc::clone(self);
            let held = held.clone();
            let person = user.as_deref().map(|user| to_lower_invariant(user.trim()));
            let run = person
                .and_then(|person| runs.iter().position(|(known, _)| *known == person))
                .map(|at| runs.swap_remove(at).1);
            let rows = vec![ChainRow::Song(held.provider.clone(), held.external_id.clone())];
            self.spawn_chain_root(rows, Vec::new(), move |mut unlocked| async move {
                let chain = coordinator
                    .acquire_track_for_unlocked(
                        &mut unlocked,
                        &held.provider,
                        &held.external_id,
                        user.as_deref(),
                        Some(held.held_since_utc),
                        &target,
                        held.origin(),
                        ChainRestart::Own,
                        None,
                        true,
                        run,
                        false,
                    )
                    .await;
                coordinator.resumed(&held, user.as_deref(), chain);
            });
        }
        self.refuse_outage_places(&held, refused);
    }

    /// [`Self::resume_track`] for a hearted album: each person's chain into their own library, a
    /// member's song by song.
    pub(crate) fn resume_album(self: &Arc<Self>, held: HeldAcquisition) {
        let mut refused = Vec::new();
        for user in Self::outage_people(&held) {
            let target = match self.target_of(user.as_deref()) {
                HeartTarget::Library(target) => target,
                HeartTarget::Refused(until) => {
                    refused.push((user, until));
                    continue;
                }
            };
            // A person's saved heart starts the chain, from the outage's first start; the place
            // they kept in this hold goes with the chain's end. A hold of a person whose heart
            // was taken back runs nothing, and their place goes now.
            let (heart, star) = match self.heart_of_holder(&held, user.as_deref()) {
                HeartOf::Saved(saved) => {
                    self.start_heart(&saved);
                    continue;
                }
                HeartOf::Unsaved => (None, held.origin() == AcquisitionOrigin::AlbumHeart),
                HeartOf::Gone => {
                    self.outage_place_over(&held.provider, &held.external_id, user.as_deref());
                    continue;
                }
            };
            let coordinator = Arc::clone(self);
            let held = held.clone();
            let run = self.album_run_with(
                &held.provider,
                &held.external_id,
                user.as_deref()
                    .filter(|_| held.origin() == AcquisitionOrigin::AlbumHeart),
                heart,
            );
            let rows = vec![ChainRow::Album(held.provider.clone(), held.external_id.clone())];
            self.spawn_chain(rows, Vec::new(), async move {
                let chain = match &target {
                    AcquisitionTarget::Member(member) => {
                        coordinator
                            .member_album_chain(
                                &held.provider,
                                &held.external_id,
                                user.as_deref(),
                                member,
                                star,
                                held.origin(),
                                run,
                            )
                            .await;
                        Ok(())
                    }
                    AcquisitionTarget::Shared => {
                        coordinator
                            .album_chain(
                                &held.provider,
                                &held.external_id,
                                user.as_deref(),
                                Some(held.held_since_utc),
                                held.origin(),
                                run,
                            )
                            .await
                    }
                };
                coordinator.resumed(&held, user.as_deref(), chain);
            });
        }
        self.refuse_outage_places(&held, refused);
    }

    /// The people of the Soulseek outage's hold `held` whose music may not be fetched now, each
    /// with what Octo waits until: no chain runs for them, their places stay, noted so a change to
    /// them starts their chain, and the hold's row lists them, held, with the first one's line,
    /// so they see it and may remove it.
    fn refuse_outage_places(&self, held: &HeldAcquisition, refused: Vec<(Option<String>, String)>) {
        let Some((_, until)) = refused.first() else {
            return;
        };
        let line = refused_wait_line(until);
        for (user, until) in &refused {
            info!(
                "Held {} waits for {}: Octo is waiting until {until}",
                held.key(),
                user.as_deref().unwrap_or("nobody named")
            );
            if let Some(user) = user.as_deref().map(str::trim).filter(|user| !user.is_empty()) {
                self.refused_outage
                    .lock()
                    .insert((held.key(), to_lower_invariant(user)));
            }
        }
        self.hold_row_saying(held, &line);
    }

    /// A family member was changed: every hold that lists them runs again now, so a person whose
    /// music could not be fetched is tried again, and each place of theirs in a Soulseek outage's
    /// hold left without a chain starts their own chain.
    pub fn member_changed(self: &Arc<Self>, user: &str) {
        let user = user.trim();
        // Their saved album hearts that no chain has run in this process (a person who could not
        // have their music fetched then) or whose chain ended without the album start now.
        if let Some(store) = self.hearts()
            && !user.is_empty()
        {
            for heart in store.of_person(user) {
                let idle = !self.hearts_started.lock().contains(&heart.number)
                    || self.hearts_parked.lock().contains(&heart.number);
                if idle && self.start_unless_held(&heart) {
                    self.hearts_started.lock().insert(heart.number);
                }
            }
        }
        let Some(holds) = self.extras.holds.clone() else {
            return;
        };
        if user.is_empty() {
            return;
        }
        let person = to_lower_invariant(user);
        for record in holds.snapshot().into_iter().filter(|record| {
            record
                .holders
                .iter()
                .any(|holder| eq_ignore_case(holder.user.trim(), user))
        }) {
            if record.waiting_for.is_some() {
                self.resume_held(&record.key());
                continue;
            }
            if !self.refused_outage.lock().remove(&(record.key(), person.clone())) {
                continue;
            }
            let mut theirs = record;
            theirs
                .holders
                .retain(|holder| eq_ignore_case(holder.user.trim(), user));
            match theirs.kind {
                HeldKind::Track => self.resume_track(theirs, Vec::new()),
                HeldKind::Album => self.resume_album(theirs),
            }
        }
    }

    /// Whose chains a Soulseek outage's hold, or a hearted album's own hold, runs again: each person in it, or its one requester
    /// when it lists nobody.
    fn outage_people(held: &HeldAcquisition) -> Vec<Option<String>> {
        if held.holders.is_empty() {
            return vec![held.requested_by.clone()];
        }
        held.holders
            .iter()
            .map(|holder| Some(holder.user.clone()))
            .collect()
    }

    /// The end of one person's resumed chain: a chain that failed is logged, and they leave the
    /// hold either way; it ends once nobody is left, and its row is no longer held for it.
    fn resumed(&self, held: &HeldAcquisition, user: Option<&str>, chain: anyhow::Result<()>) {
        if let Err(e) = chain {
            if is_gate_cancelled(&e) {
                return;
            }
            warn!("Resumed {} failed: {e}", held.key());
        }
        if let Some(holds) = &self.extras.holds {
            self.leave_outage_hold(holds, &held.key(), user);
            if let Some(tracker) = self.tracker() {
                tracker.release_row(&held.provider, &held.external_id, holds);
            }
        }
    }

    /// Runs the held acquisition `key` again now: each holder's own chain, with their own gate, into
    /// their own library, every one of them judging the files the hold kept. A holder whose gate
    /// holds again stays in a hold of that wait; everyone else leaves the record with their chain's
    /// end, and the record ends when nobody is left. A wake that comes while it runs (a joiner, a new
    /// heard source, an answer) runs it once more when the run ends. Nothing for a hold that waits
    /// out a Soulseek outage (its own chain is waiting), or for no such hold.
    pub(crate) fn resume_held(self: &Arc<Self>, key: &str) {
        if !self.claim_run(key) {
            return;
        }
        info!("Resuming held {key}");
        let coordinator = Arc::clone(self);
        let key = key.to_string();
        let claims = vec![key.clone()];
        self.spawn_chain_root(Vec::new(), claims, move |mut unlocked| async move {
            coordinator.run_claimed_unlocked(&mut unlocked, &key).await
        });
    }

    /// Whether the server's application cancellation token has fired.
    pub(super) fn is_shutting_down(&self) -> bool {
        self.direct_queue
            .gate_parts()
            .is_some_and(|parts| parts.gate.app_token().is_cancelled())
    }

    /// Subscribes to the take-back signal for `(provider, external_id, requested_by)` when a
    /// person is named and test stops are enabled.
    pub(super) fn take_back_signal_for(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
    ) -> Option<RootSignal<bool>> {
        #[cfg(test)]
        if !self.book.seams.stops.load(Ordering::SeqCst) {
            return None;
        }
        let person = requested_by.map(str::trim).filter(|p| !p.is_empty())?;
        self.book.take_back_signal(provider, external_id, person)
    }

    /// Awaits `completion` holding no gate guard, selecting on application shutdown and (when
    /// supplied) `taken_back` so a heart chain ends immediately on either.
    pub(super) async fn wait_completion_unlocked(
        &self,
        unlocked: &mut Unlocked,
        completion: &Completion,
        taken_back: Option<RootSignal<bool>>,
    ) -> ChainWait {
        if self.is_shutting_down() {
            return ChainWait::Cancelled;
        }
        if let Some(sig) = &taken_back
            && *sig.borrow()
        {
            return ChainWait::TakenBack;
        }
        let outcome_sig = completion.outcome_signal();
        let app_token = self
            .direct_queue
            .gate_parts()
            .map(|parts| parts.gate.app_token().clone());
        let (_u, beside) = unlocked.beside();
        let app_fut = async {
            match &app_token {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let taken_fut = async {
            match &taken_back {
                Some(sig) => {
                    let _ = sig.wait_for_beside(&beside, |v| *v).await;
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = app_fut => ChainWait::Cancelled,
            () = taken_fut => ChainWait::TakenBack,
            res = outcome_sig.wait_for_beside(&beside, Option::is_some) => {
                match res {
                    Ok(Some(outcome)) => ChainWait::Outcome(outcome),
                    Ok(None) | Err(_) => ChainWait::Outcome(Err(Arc::new(anyhow::anyhow!(
                        "the acquisition was abandoned"
                    )))),
                }
            }
        }
    }

    /// Removes `path` through `gated_fs` under an outer loop when it lies inside a gated root, or
    /// through `gate::unrooted` when it lies outside every gated root.
    pub(super) async fn remove_gated_file(
        &self,
        unlocked: &mut Unlocked,
        path: &Path,
    ) -> std::io::Result<()> {
        if let Some(parts) = self.direct_queue.gate_parts()
            && let Some(target) = parts.gate.root_of(path)
        {
            let target_path = path.to_path_buf();
            return match parts
                .gate
                .outer_loop(
                    unlocked,
                    TargetSet::single(target),
                    &GateCancel::none(),
                    &mut (),
                    |_locks, passes, ()| {
                        let p = target_path.clone();
                        Box::pin(async move {
                            match gated_fs::remove_file(passes, &p) {
                                Ok(()) => Ok(()),
                                Err(err) => Err(Exit::from(err)),
                            }
                        })
                    },
                )
                .await
            {
                LoopOutcome::Done(()) => Ok(()),
                LoopOutcome::JudgedError(err) => Err(std::io::Error::other(err.to_string())),
                LoopOutcome::GateClosed(wait) => Err(std::io::Error::other(wait.line)),
                LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                    Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "canceled"))
                }
            };
        }
        let _allow = UNROOTED.allow(path);
        match gate::unrooted(path, |p| std::fs::remove_file(p)).await {
            Ok(()) => Ok(()),
            Err(err) => Err(std::io::Error::other(err.to_string())),
        }
    }

    /// Runs `work` on a freshly minted root task (`RootSpawner::spawn_top`) when gate parts are
    /// attached, aborting the spawned root if the caller's future is dropped before completion.
    pub(super) async fn run_in_root<F, Fut, T>(&self, work: F) -> T
    where
        F: FnOnce(Arc<Self>, Unlocked) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let me = self
            .me
            .upgrade()
            .expect("HeartAcquisitionCoordinator alive while method executes");
        if let Some(parts) = self.direct_queue.gate_parts() {
            struct AbortOnDrop<R>(Option<RootHandle<R>>);
            impl<R> Drop for AbortOnDrop<R> {
                fn drop(&mut self) {
                    if let Some(handle) = self.0.take() {
                        handle.abort();
                    }
                }
            }
            let (tx, rx) = once_channel::<std::thread::Result<T>>();
            let handle = parts.spawner.spawn_top(move |unlocked| async move {
                let res = AssertUnwindSafe(work(me, unlocked)).catch_unwind().await;
                let _ = tx.send(res);
            });
            let mut guard = AbortOnDrop(Some(handle));
            #[expect(
                clippy::disallowed_methods,
                reason = "top-level trait-boundary wrapper awaiting its own spawned root task; callers hold no gated guard"
            )]
            let res = rx.wait_raw().await.expect("root task completed");
            guard.0 = None;
            match res {
                Ok(value) => value,
                Err(payload) => std::panic::resume_unwind(payload),
            }
        } else {
            #[cfg(test)]
            {
                let unlocked = crate::services::gate::test_kit::TestGate::mint_unlocked_with(
                    crate::services::gate::Locks::new(),
                );
                work(me, unlocked).await
            }
            #[cfg(not(test))]
            {
                unreachable!("production TrackAcquisitionQueue always carries GateParts")
            }
        }
    }

    /// Runs `work`, a heart chain's task, on a root task carrying its own [`Unlocked`] capability
    /// with panic protection and row cleanup ([`Self::chain_died`]).
    pub(crate) fn spawn_chain_root<F, Fut>(
        self: &Arc<Self>,
        rows: Vec<ChainRow>,
        claims: Vec<String>,
        work: F,
    ) where
        F: FnOnce(Unlocked) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        #[cfg(test)]
        crate::services::outside_music::counted::admit();
        let coordinator = Arc::clone(self);
        let taken: ChainClaims = Arc::new(Mutex::new(
            claims
                .into_iter()
                .map(|key| {
                    let row = self.claim_row(&key);
                    (key, row)
                })
                .collect(),
        ));
        let run_body = move |unlocked: Unlocked| async move {
            let mut dropped = ChainDropped {
                coordinator: Arc::clone(&coordinator),
                rows,
                taken: taken.clone(),
                ended: false,
            };
            let work = CHAIN_CLAIMS.scope(taken.clone(), work(unlocked));
            if AssertUnwindSafe(work).catch_unwind().await.is_err() {
                dropped.ended = true;
                let left = std::mem::take(&mut *taken.lock());
                coordinator.chain_died(std::mem::take(&mut dropped.rows), left);
            }
            dropped.ended = true;
        };
        if let Some(parts) = self.direct_queue.gate_parts() {
            let _ = parts.spawner.spawn_top(run_body);
        } else {
            #[cfg(test)]
            {
                let unlocked = crate::services::gate::test_kit::TestGate::mint_unlocked_with(
                    crate::services::gate::Locks::new(),
                );
                tokio::spawn(run_body(unlocked));
            }
            #[cfg(not(test))]
            {
                warn!("Cannot spawn heart chain without GateParts on TrackAcquisitionQueue");
            }
        }
    }

    /// Runs `work`, a heart chain's task, on a task of its own with a panic in it caught and
    /// logged: the rows `rows` then end as a chain that died leaves them ([`Self::chain_died`]),
    /// and so do the rows of the run claims the panic left. `claims` are the hold keys claimed for
    /// the task before it starts; those it takes and lets go of itself are noted as it goes, so a
    /// claim another run took meanwhile is never let go. Every spawn of a heart chain goes through
    /// here.
    pub(crate) fn spawn_chain(
        self: &Arc<Self>,
        rows: Vec<ChainRow>,
        claims: Vec<String>,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        self.spawn_chain_root(rows, claims, move |_unlocked| work);
    }

    /// A heart chain's task panicked: the error is logged, each run claim it holds is let go (and
    /// a run owed to it dropped) with what waits for that run's end told, and each row, its own
    /// and its claims', ends as a chain that stopped leaves it: held again for a hold of the song
    /// that is left, else failed with [`SONG_ERROR_LINE`]; a hearted album's as
    /// [`Self::album_chain_died`] says. Silent while the application token is canceled.
    fn chain_died(&self, mut rows: Vec<ChainRow>, claims: Vec<(String, Option<ChainRow>)>) {
        let shutting_down = self.is_shutting_down();
        for (key, row) in claims {
            self.again.lock().remove(&key);
            self.release_run(&key);
            self.deezer_turn_ended(&key);
            if !shutting_down {
                self.tell_gave_up(&key);
            }
            self.shim_run_ended(&key);
            if let Some(row) = row
                && !rows.contains(&row)
            {
                rows.push(row);
            }
        }
        if shutting_down {
            return;
        }
        error!("A heart chain panicked; ending its rows {rows:?}");
        for row in rows {
            let (provider, external_id) = match row {
                ChainRow::Song(provider, external_id) => (provider, external_id),
                ChainRow::Album(provider, external_id) => {
                    self.album_chain_died(&provider, &external_id);
                    continue;
                }
            };
            let left = self.extras.holds.as_ref().and_then(|holds| {
                holds
                    .records_for(&track_base_key(&provider, &external_id))
                    .into_iter()
                    .next()
            });
            match left {
                Some(record) => self.hold_row_for(&record),
                None => self.fail_unheld_row(&provider, &external_id, SONG_ERROR_LINE),
            }
        }
    }

    /// The row of the hold `key`: its song's, or its hearted album's own.
    fn claim_row(&self, key: &str) -> Option<ChainRow> {
        let record = self.extras.holds.as_ref()?.get(key)?;
        Some(match record.kind {
            HeldKind::Track => ChainRow::Song(record.provider, record.external_id),
            HeldKind::Album => ChainRow::Album(record.provider, record.external_id),
        })
    }

    /// The chain running here took the run claim of the hold `key`.
    fn note_claim(&self, key: &str) {
        let _ = CHAIN_CLAIMS.try_with(|taken| {
            let row = self.claim_row(key);
            taken.lock().push((key.to_string(), row));
        });
    }

    /// A song's row ends with `line` once nothing holds it: no hold record of the song is left,
    /// nothing fetches it and it is not landing (Importing). Its hold is released first, so the
    /// row can fail. A row already finished is left as it is.
    pub(crate) fn fail_unheld_row(&self, provider: &str, external_id: &str, line: &str) {
        let Some(tracker) = self.tracker() else {
            return;
        };
        let held = self.extras.holds.as_ref().is_some_and(|holds| {
            !holds
                .records_for(&track_base_key(provider, external_id))
                .is_empty()
        });
        if held
            || self.direct_queue.is_in_flight(provider, external_id)
            || tracker.state_of(provider, external_id) == Some(AcquisitionState::Importing)
        {
            return;
        }
        if let Some(holds) = self.extras.holds.as_ref() {
            tracker.release_row(provider, external_id, holds);
        }
        // Only the wants nothing fetches for end: another person's own chain of the song, still
        // running, keeps the row open for them.
        let open = tracker.open_wants(provider, external_id);
        if open.is_empty() {
            // A row nobody owns fails here; one whose wants all ended is left as they say.
            tracker.fail_wants(provider, external_id, &[], Some(line));
            return;
        }
        let unfetched: Vec<String> = open
            .into_iter()
            .filter(|person| !self.fetches(provider, external_id, person, None))
            .collect();
        if !unfetched.is_empty() {
            tracker.fail_wants(provider, external_id, &unfetched, Some(line));
        }
        self.say_lidarr_holds(provider, external_id);
    }

    /// What Lidarr's follow asks when it ends, whether something still fetches the song for the
    /// person, so a want another source brings is left to that source's own end. It holds the
    /// coordinator only weakly.
    pub fn still_fetched_hook(self: &Arc<Self>) -> StillFetched {
        let coordinator = Arc::downgrade(self);
        Arc::new(move |provider: &str, external_id: &str, person: &str| {
            coordinator
                .upgrade()
                .is_some_and(|coordinator| coordinator.fetches(provider, external_id, person, None))
        })
    }

    /// A song's row whose every open want is one Lidarr's follow holds says Lidarr has not brought
    /// it yet, whichever source's chain ended last.
    fn say_lidarr_holds(&self, provider: &str, external_id: &str) {
        let Some(tracker) = self.tracker() else {
            return;
        };
        let open = tracker.open_wants(provider, external_id);
        if open.is_empty()
            || !open
                .iter()
                .all(|person| self.lidarr.holds_want(provider, external_id, person))
        {
            return;
        }
        if let Some(state) = tracker.state_of(provider, external_id).filter(|state| {
            matches!(
                state,
                AcquisitionState::Queued | AcquisitionState::Searching | AcquisitionState::Downloading
            )
        }) {
            tracker.stage(
                provider,
                external_id,
                state,
                Some("Lidarr"),
                Some(NOT_BROUGHT_YET),
            );
        }
    }

    /// A song chain for `people` ended without the song: their wants end with `line`, and so does
    /// anyone else's that nothing fetches for. Another person's own chain of the song, still running,
    /// keeps the row open for them. A chain that names nobody ends the row.
    pub(crate) fn fail_song_wants(&self, provider: &str, external_id: &str, people: &[String], line: &str) {
        // The chain that says it is the one whose end settles what its failure was left unheard for.
        for chain in self.chains.lock().values_mut().filter(|chain| {
            chain.external_id == external_id
                && chain
                    .provider
                    .as_deref()
                    .is_none_or(|known| eq_ignore_case(known, provider))
                && if people.is_empty() {
                    chain.users.is_empty()
                } else {
                    chain
                        .users
                        .iter()
                        .any(|user| people.iter().any(|person| eq_ignore_case(user, person)))
                }
        }) {
            chain.said_failure = true;
        }
        let Some(tracker) = self.tracker() else {
            return;
        };
        // Whoever Lidarr's follow still brings the song for keeps their want until it ends. A chain
        // that names nobody ends only a row nobody owns, and whatever nothing else fetches.
        let ending: Vec<String> = people
            .iter()
            .filter(|person| !self.lidarr.holds_want(provider, external_id, person))
            .cloned()
            .collect();
        if !ending.is_empty() || people.is_empty() {
            tracker.fail_wants(provider, external_id, &ending, Some(line));
        }
        let rest: Vec<String> = tracker
            .open_wants(provider, external_id)
            .into_iter()
            .filter(|person| !self.fetches(provider, external_id, person, None))
            .collect();
        if !rest.is_empty() {
            tracker.fail_wants(provider, external_id, &rest, Some(line));
        }
        self.say_lidarr_holds(provider, external_id);
    }

    /// The end of a hearted album's chain that ran again from a hold taken before any song was
    /// fetched: the album's row counts the tracks that wait; held again (its own hold) it stays
    /// as that hold says; otherwise its hold is released and it is done when a song of it landed or
    /// still runs, and failed with [`NO_ALBUM_SOURCE`] when none landed or runs, whether or not any
    /// song was listed; an album Lidarr still follows and lists nothing is left released, as it is.
    fn end_resumed_album(&self, provider: &str, album_external_id: &str) {
        let (Some(tracker), Some(holds)) = (self.tracker(), self.extras.holds.as_ref()) else {
            return;
        };
        let album_key = key_of(provider, album_external_id);
        let tracks_wait = holds.snapshot().iter().any(|record| {
            record
                .album_track
                .as_ref()
                .is_some_and(|track| track.album_key == album_key)
        });
        if tracks_wait {
            self.album_row(provider, album_external_id);
            return;
        }
        let album = HeldAcquisition {
            kind: HeldKind::Album,
            provider: provider.to_string(),
            external_id: album_external_id.to_string(),
            ..Default::default()
        };
        if !holds.records_for(&album.base_key()).is_empty() {
            return;
        }
        tracker.release_row(provider, album_external_id, holds);
        if tracker.stopping() {
            return;
        }
        let tally = tracker.album_tally(provider, album_external_id);
        // A chain that listed nothing ran every source too, unless Lidarr still follows the album.
        let nothing = !tally.landed
            && !tally.running
            && (tally.listed > 0 || !self.lidarr.follows_heart(provider, album_external_id));
        if nothing {
            tracker.album_failed(provider, album_external_id, Some(NO_ALBUM_SOURCE));
        } else if tally.landed || tally.running {
            tracker.album_done(provider, album_external_id);
        }
    }

    /// The shim's round says `note` over the downloads row of `record`'s song, or takes it back
    /// (None). The row's own line and the hold's record stay as they are.
    pub(crate) fn shim_note_for(&self, record: &HeldAcquisition, note: Option<&str>) {
        if record.kind != HeldKind::Track {
            return;
        }
        if let Some(tracker) = self.tracker() {
            tracker.shim_note(&record.provider, &record.external_id, note);
        }
    }

    /// The claimed run of the hold `key` ended: when it resumed a wait that knew no video, the
    /// shim's rounds move the next such wait ([`HeardSamples::no_video_run_ended`]).
    fn shim_run_ended(&self, key: &str) {
        if let Some(heard) = &self.extras.heard {
            heard.no_video_run_ended(key);
        }
    }

    /// [`Self::resume_held`] run to its end here; when it already runs, that run runs once more
    /// and this waits until it has.
    pub(crate) async fn recheck_held(&self, key: &str) {
        let key = key.to_string();
        self.run_in_root(move |me, mut unlocked| async move {
            me.recheck_held_unlocked(&mut unlocked, &key).await;
        })
        .await;
    }

    pub(crate) async fn recheck_held_unlocked(&self, unlocked: &mut Unlocked, key: &str) {
        if !self.claim_run(key) {
            self.run_over_unlocked(unlocked, key).await;
            return;
        }
        self.note_claim(key);
        info!("Checking held {key} again");
        self.run_claimed_unlocked(unlocked, key).await;
    }

    /// Waits until the held acquisition `key` neither runs nor has a run owed to it.
    async fn run_over_unlocked(&self, unlocked: &mut Unlocked, key: &str) {
        let mut ended = self.run_ended.subscribe();
        loop {
            ended.mark_unchanged();
            let going = {
                let again = self.again.lock();
                again.contains(key) || self.resuming.lock().contains(key)
            };
            if !going {
                return;
            }
            if ended.changed(unlocked).await.is_err() {
                return;
            }
        }
    }

    /// Claims the held acquisition `key` for a run: false for no such hold waiting for anything,
    /// and false when it runs already, which then runs once more when it ends.
    fn claim_run(&self, key: &str) -> bool {
        let waits = self
            .extras
            .holds
            .as_ref()
            .and_then(|holds| holds.get(key))
            .is_some_and(|record| record.waiting_for.is_some());
        if !waits {
            // Nothing waits under the key: no wake of it is left to answer, no turn at Deezer is
            // left to it, and no give-up line is owed to it.
            if self.again.lock().remove(key) {
                self.run_ended.send_modify(|n| *n = n.wrapping_add(1));
            }
            self.deezer_turn_ended(key);
            self.shim_run_ended(key);
            if let Some(heard) = &self.extras.heard {
                heard.imitation_run_ended(key);
            }
            self.gave_up.lock().remove(key);
            return false;
        }
        let mut again = self.again.lock();
        if self.resuming.lock().insert(key.to_string()) {
            return true;
        }
        again.insert(key.to_string());
        false
    }

    /// The run of the held acquisition `key` lets go of it; a busy imitation woken for it hands
    /// the wake on.
    fn release_run(&self, key: &str) {
        let _ = CHAIN_CLAIMS.try_with(|taken| taken.lock().retain(|(known, _)| known != key));
        self.resuming.lock().remove(key);
        self.run_ended.send_modify(|n| *n = n.wrapping_add(1));
        if let Some(heard) = &self.extras.heard {
            heard.imitation_run_ended(key);
        }
    }

    /// What `holder`'s person heard of the song now: a real play's record (the registry's, or
    /// the holder's own) wins over one Octo made, even of another video, since the person heard
    /// it; of two of one kind the later one wins.
    fn current_heard(&self, external_id: &str, holder: &Holder) -> Option<HeardRecord> {
        let real = self
            .extras
            .id_registry
            .as_ref()
            .filter(|_| !holder.user.trim().is_empty())
            .and_then(|ids| ids.heard_by(external_id, &holder.user));
        match (holder.heard.clone(), real) {
            (Some(kept), Some(real)) if kept.server_made => Some(real),
            (Some(kept), Some(real)) => Some(if real.heard_at > kept.heard_at { real } else { kept }),
            (kept, real) => kept.or(real),
        }
    }

    /// The videos `holder`'s imitation of a play tried for the song are noted for the chain that
    /// runs for them, so a keep of the version Octo plays reads them before any hold carries them.
    fn note_tries(&self, provider: &str, external_id: &str, holder: &Holder) {
        if let Some(heard) = &self.extras.heard {
            heard.note_imitation_tries(
                &track_base_key(provider, external_id),
                &holder.user,
                &holder.imitation_tries,
            );
        }
    }

    /// What tells a song's row that its heart's imitation of a play waits for its turn.
    fn lane_wait(&self, provider: &str, external_id: &str) -> LaneWait {
        let tracker = self.extras.tracker.clone();
        let (provider, external_id) = (provider.to_string(), external_id.to_string());
        Arc::new(move || {
            if let Some(tracker) = &tracker {
                tracker.stage(
                    &provider,
                    &external_id,
                    AcquisitionState::Searching,
                    None,
                    Some(GETTING_YOUTUBE_AUDIO),
                );
            }
        })
    }

    /// The line a busy imitation's holder holds "not yet proven" with, its busy round counted
    /// only after a proof that YouTube answers since the last one: [`IMITATION_WAITS`], and from
    /// [`STUCK_ROUNDS`] rounds on [`NEVER_PLAYED`], the holder then waiting for a play.
    fn busy_line(&self, provider: &str, external_id: &str, holder: &mut Holder) -> &'static str {
        let key = HeldAcquisition {
            kind: HeldKind::Track,
            provider: provider.to_string(),
            external_id: external_id.to_string(),
            waiting_for: Some(WaitingFor::NotYetProven),
            ..Default::default()
        }
        .key();
        let counted = self
            .extras
            .holds
            .as_ref()
            .and_then(|holds| holds.get(&key))
            .and_then(|record| {
                record
                    .holders
                    .into_iter()
                    .find(|known| eq_ignore_case(known.user.trim(), holder.user.trim()))
            })
            .map_or(0, |known| known.shim_tries.busy_rounds);
        let counts = self
            .extras
            .heard
            .as_ref()
            .is_some_and(|heard| heard.counts_imitation_busy(&key));
        holder.shim_tries.busy_rounds = counted + u32::from(counts);
        if holder.shim_tries.busy_rounds >= STUCK_ROUNDS {
            info!(
                "YouTube did not answer {}'s imitation of {provider}:{external_id} in {STUCK_ROUNDS} rounds; it waits for a play",
                holder.user
            );
            holder.imitation_busy = false;
            holder.shim_tries.busy_rounds = 0;
            return NEVER_PLAYED;
        }
        IMITATION_WAITS
    }

    /// The song's "not yet proven" hold runs again at once (or once more, when it runs now).
    fn run_again_now(&self, provider: &str, external_id: &str) {
        let key = HeldAcquisition {
            kind: HeldKind::Track,
            provider: provider.to_string(),
            external_id: external_id.to_string(),
            waiting_for: Some(WaitingFor::NotYetProven),
            ..Default::default()
        }
        .key();
        if let Some(me) = self.me.upgrade() {
            me.resume_held(&key);
        }
    }

    /// Each holder `filed` takes, in the hold `key`, what their imitation of a play left
    /// ([`settle_imitation`]); the wake reads the hold as it is now. The hold, or None.
    fn settle_imitations(&self, key: &str, filed: &[Holder]) -> Option<HeldAcquisition> {
        let holds = self.extras.holds.as_ref()?;
        let settled = holds.update(key, |record| {
            for holder in filed {
                if let Some(known) = record
                    .holders
                    .iter_mut()
                    .find(|known| eq_ignore_case(known.user.trim(), holder.user.trim()))
                {
                    settle_imitation(known, holder);
                }
            }
        })?;
        if let Some(heard) = &self.extras.heard {
            heard.imitation_filed(&settled);
        }
        Some(settled)
    }

    /// Runs the claimed hold `key`, its saved keeps after each run, and again while wakes came
    /// during a run; the claim ends with the last run.
    #[cfg(test)]
    pub(super) async fn run_claimed(&self, key: &str) {
        let key = key.to_string();
        self.run_in_root(move |me, mut unlocked| async move {
            me.run_claimed_unlocked(&mut unlocked, &key).await;
        })
        .await;
    }

    /// Runs the claimed hold `key`, its saved keeps after each run, and again while wakes came
    /// during a run; the claim ends with the last run.
    async fn run_claimed_unlocked(&self, unlocked: &mut Unlocked, key: &str) {
        loop {
            let (record, _run) = self.read_held_run(key);
            let Some(record) = record else {
                self.again.lock().remove(key);
                self.release_run(key);
                self.deezer_turn_ended(key);
                self.tell_gave_up(key);
                self.shim_run_ended(key);
                return;
            };
            // This run serves every wake that came before it.
            self.again.lock().remove(key);
            self.checked_again(&record);
            self.run_held_unlocked(unlocked, &record).await;
            self.release_run(key);
            self.shim_run_ended(key);
            self.keeps_after_unlocked(unlocked, key, &record.keep_requested)
                .await;
            if !self.run_again(key) {
                return;
            }
            debug!("Held {key} was woken while it ran; it runs again");
        }
    }

    /// Whether the claimed run of the hold `key` that just ended runs once more: a wake came during
    /// it, and the run takes the hold again. With no wake, its last pass is over: the turn at Deezer
    /// and the give-up line are settled now. When another run took the hold meanwhile, the wake is
    /// left for that run, and so are the turn and the line: that run's last pass settles them.
    fn run_again(&self, key: &str) -> bool {
        let next = {
            let mut again = self.again.lock();
            if !again.remove(key) {
                Some(false)
            } else if self.resuming.lock().insert(key.to_string()) {
                Some(true)
            } else {
                again.insert(key.to_string());
                None
            }
        };
        match next {
            Some(again) => {
                if again {
                    self.note_claim(key);
                } else {
                    self.deezer_turn_ended(key);
                    self.tell_gave_up(key);
                }
                again
            }
            None => false,
        }
    }

    /// Octo's start: each hold a person waits on ("not yet proven" hearts and held album tracks)
    /// is checked again once, oldest first, one at a time, every AcoustID question it asks taking
    /// the lane's lowest place, behind everything else.
    pub(crate) async fn recheck_at_start(&self, keys: Vec<String>) {
        for key in keys {
            AcoustIdRateLimiter::at_least(LookupClass::Bulk, self.recheck_held(&key)).await;
        }
    }

    /// The holds a heart's proof may check again: every hold a person waits on ("not yet
    /// proven" hearts and held album tracks) that is not currently waiting on `ImitationWake` and
    /// has not exhausted its automatic verification retries, each with since when it waits.
    pub fn rechecked_holds(&self) -> Vec<(String, DateTime<Utc>)> {
        self.extras
            .holds
            .as_ref()
            .map(|holds| {
                holds
                    .snapshot()
                    .into_iter()
                    .filter(auto_recheckable_hold)
                    .map(|record| (record.key(), record.held_since_utc))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A hold a person waits on was checked again now: it goes to the back of the order a heart's
    /// proof checks them in.
    fn checked_again(&self, record: &HeldAcquisition) {
        if waits_for_a_person(record)
            && let Some(kept) = &self.extras.kept
        {
            kept.checked_hold(&record.key());
        }
    }

    /// Every hold that waited on AcoustID, oldest first: the holds whose reason is `AcoustId` or
    /// `AcoustIdOff` of any kind, and the "not yet proven" holds a person waits on (a heart or a
    /// hearted album's track, which keyless no longer needs a key to prove). With the clip as the
    /// proof, each of these is built and judged again.
    pub(crate) fn holds_waiting_for_acoust_id(&self) -> Vec<(String, DateTime<Utc>)> {
        let mut found: Vec<(String, DateTime<Utc>)> = self
            .extras
            .holds
            .as_ref()
            .map(|holds| {
                holds
                    .snapshot()
                    .into_iter()
                    .filter(|record| {
                        matches!(
                            record.waiting_for,
                            Some(WaitingFor::AcoustId | WaitingFor::AcoustIdOff)
                        ) || waits_for_a_person(record)
                    })
                    .map(|record| (record.key(), record.held_since_utc))
                    .collect()
            })
            .unwrap_or_default();
        found.sort_by_key(|(_, since)| *since);
        found
    }

    /// AcoustID is no longer usable (switched off, or its key dropped): every hold that waited on
    /// it is checked again by the catalog's clip, one at a time through one chain, oldest first,
    /// each at the lane's lowest place (the way Octo's start checks them). The same call serves
    /// Octo's start when no key is usable. Returns at once; the chain runs on its own task.
    pub fn recheck_after_acoust_id_off(self: &Arc<Self>) {
        let keys: Vec<String> = self
            .holds_waiting_for_acoust_id()
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        if keys.is_empty() {
            return;
        }
        let coordinator = Arc::clone(self);
        self.spawn_chain(Vec::new(), Vec::new(), async move {
            coordinator.recheck_at_start(keys).await;
        });
    }

    /// Runs again now every held acquisition that waits for `waiting_for`: AcoustID turning off
    /// sends every hold waiting for it to the catalog's clip, and a key working again sends every
    /// hold the clip check left back to the heard answer. Deezer answering again runs the holds
    /// waiting for it one at a time, the one served longest ago first, each once the one before
    /// got past Deezer.
    pub fn resume_waiting(self: &Arc<Self>, waiting_for: WaitingFor) {
        if waiting_for == WaitingFor::Deezer {
            self.deezer_events
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.wake_next_deezer();
            return;
        }
        let Some(holds) = self.extras.holds.as_ref() else {
            return;
        };
        for record in holds
            .snapshot()
            .into_iter()
            .filter(|record| record.waiting_for == Some(waiting_for))
        {
            self.resume_held(&record.key());
        }
    }

    /// Deezer's answer count now: how many times it answered again after a call it did not answer,
    /// or, without a way to ask, how many times it was said to. None while its last call went
    /// unanswered.
    fn deezer_count(&self) -> Option<u64> {
        match &self.extras.deezer_answering {
            Some(answering) => answering(),
            None => Some(self.deezer_events.load(std::sync::atomic::Ordering::SeqCst)),
        }
    }

    /// Runs the next hold that waits for Deezer (one filed under that wait, or a held album track
    /// whose check met a busy Deezer), when none has the turn: of those that have not had a turn at
    /// Deezer's answer count now, the one served longest ago (one never served first), oldest first
    /// among equals. It is that hold's turn until its run ends. Nothing while Deezer's last call
    /// went unanswered. A hold whose run runs now is left out.
    fn wake_next_deezer(&self) {
        let Some(holds) = self.extras.holds.as_ref() else {
            return;
        };
        let next = {
            let mut turn = self.deezer_turn.lock();
            if turn.is_some() {
                return;
            }
            let Some(count) = self.deezer_count() else {
                return;
            };
            let waits = self.deezer_waits.lock().clone();
            // A hold whose run runs now meets Deezer in that run: it is never handed the turn, and
            // the end of a run hands the turn out again.
            let running = self.resuming.lock().clone();
            let waiting: Vec<String> = holds
                .snapshot()
                .into_iter()
                .filter(|record| {
                    record.waiting_for == Some(WaitingFor::Deezer) || waits.contains(&record.key())
                })
                .map(|record| record.key())
                .collect();
            let mut turns = self.deezer_turns.lock();
            turns.retain(|key, _| waiting.contains(key));
            if waiting
                .iter()
                .any(|key| running.contains(key) && turns.get(key) != Some(&count))
            {
                self.deezer_skipped
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let next = waiting
                .into_iter()
                .filter(|key| turns.get(key) != Some(&count) && !running.contains(key))
                .min_by_key(|key| turns.get(key).map_or(0, |served| served + 1));
            if let Some(key) = &next {
                turns.insert(key.clone(), count);
                *turn = Some(key.clone());
            }
            next
        };
        let Some(key) = next else {
            return;
        };
        self.deezer_waits.lock().remove(&key);
        info!("Deezer answers; {key}, the hold waiting for it served longest ago, runs");
        if let Some(me) = self.me.upgrade() {
            me.resume_held(&key);
        }
    }

    /// The run of the hold `key` ended. When it was the hold whose turn it was and it got past
    /// Deezer, the next hold waiting for Deezer runs. When it still waits for Deezer: if Deezer
    /// answered since its turn began, its failure is its own, and the next hold runs; else Deezer
    /// did not answer it, and every hold waits for Deezer's next answer. When it was not the hold
    /// whose turn it was and no hold has the turn, a hold left out while its run ran is served now.
    fn deezer_turn_ended(&self, key: &str) {
        let ours = {
            let mut turn = self.deezer_turn.lock();
            if turn.as_deref() == Some(key) {
                *turn = None;
                true
            } else if turn.is_none()
                && self
                    .deezer_skipped
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                false
            } else {
                return;
            }
        };
        if !ours {
            // No hold has the turn, and one was left out while its run ran: the turn goes out again.
            self.wake_next_deezer();
            return;
        }
        let still = self.deezer_waits.lock().contains(key)
            || self
                .extras
                .holds
                .as_ref()
                .and_then(|holds| holds.get(key))
                .is_some_and(|record| record.waiting_for == Some(WaitingFor::Deezer));
        if still {
            let began = self.deezer_turns.lock().get(key).copied();
            if self.deezer_count().is_none_or(|now| Some(now) == began) {
                debug!("Held {key} still waits for Deezer; every hold waits for its next answer");
                return;
            }
            debug!(
                "Held {key} still waits for Deezer, which answered since its turn began; the next hold runs"
            );
        } else {
            self.deezer_turns.lock().remove(key);
            self.deezer_seen.lock().remove(key);
        }
        self.wake_next_deezer();
    }

    /// The gates of a run of `base` (a song's or an album's base key) are up: each hold of it whose
    /// run runs on this task hands on now the turns it held, not when its downloads end: the busy
    /// imitations' wake, the shim's round of waits with no video and, when `past_deezer`, the turn
    /// at Deezer.
    fn gates_up(&self, base: &str, past_deezer: bool) {
        let mut runs: Vec<String> = CHAIN_CLAIMS
            .try_with(|taken| {
                taken
                    .lock()
                    .iter()
                    .map(|(key, _)| key.clone())
                    .filter(|key| key.strip_prefix(base).is_some_and(|rest| rest.starts_with(':')))
                    .collect()
            })
            .unwrap_or_default();
        runs.sort();
        runs.dedup();
        for key in runs {
            if let Some(heard) = &self.extras.heard {
                heard.gates_up(&key);
            }
            if past_deezer {
                self.deezer_passed(&key);
            }
        }
    }

    /// The run of the hold `key` got past Deezer: when it had the turn, the next hold waiting for
    /// Deezer runs now.
    fn deezer_passed(&self, key: &str) {
        let took = {
            let mut turn = self.deezer_turn.lock();
            if turn.as_deref() == Some(key) {
                *turn = None;
                true
            } else {
                false
            }
        };
        if took {
            info!("{key} got past Deezer; the next hold waiting for it runs");
            self.wake_next_deezer();
        }
    }

    /// A heart's imitation of a play is over: its row leaves the line it waited for its turn with.
    fn imitation_over(&self, provider: &str, external_id: &str) {
        if let Some(tracker) = self.tracker() {
            tracker.clear_note_if(provider, external_id, GETTING_YOUTUBE_AUDIO);
        }
    }

    /// The hold `key` was filed waiting for Deezer. When Deezer's last call answered, the answer
    /// that wakes it may have come before it was filed: it runs once more now, and not again until
    /// Deezer answers again after a call it did not answer.
    fn deezer_filed(&self, key: &str) {
        let Some(answered) = self
            .extras
            .deezer_answering
            .as_ref()
            .and_then(|answering| answering())
        else {
            return;
        };
        {
            let mut seen = self.deezer_seen.lock();
            if let Some(holds) = self.extras.holds.as_ref() {
                seen.retain(|known, _| holds.get(known).is_some());
            }
            if seen.insert(key.to_string(), answered) == Some(answered) {
                return;
            }
        }
        info!("Deezer answered since {key} met it busy; it runs once more");
        if let Some(me) = self.me.upgrade() {
            me.resume_held(key);
        }
    }

    /// Someone streamed a song a hold waits on. When `user` holds it, every hold of it that waits
    /// on what they heard (a proof, the heard lookup, the catalog's clip, the sound `fpcalc` could
    /// not read, the shim, and with AcoustID on a clip check that could not tell) takes this newer
    /// heard source and runs again with it. Anyone else's play only checks again, once, a
    /// hold a person waits on ("not yet proven"), taking nothing it heard: each person's hold
    /// keeps their own heard source. A hearted album's held track is found by the played song's
    /// id among its track's ids, else (a play reached from search or radio) by its artist, core
    /// title and length, when exactly one of the person's held tracks fits.
    pub fn heard_again(self: &Arc<Self>, external_id: &str, user: &str, record: &HeardRecord) {
        let Some(holds) = self.extras.holds.as_ref() else {
            return;
        };
        let routing_of = |id: &str| {
            self.extras
                .id_registry
                .as_ref()
                .and_then(|ids| ids.resolve_song(id, false))
                .map(|shared| shared.snapshot())
                .map(|routing| {
                    // What played runs as long as the played record says, else the catalog's
                    // length; nothing is looked up.
                    let length = record
                        .seconds
                        .filter(|s| *s > 0)
                        .or_else(|| crate::services::soulseek::ExternalIdRegistry::catalog_of(&routing));
                    (routing.artist, routing.title, length)
                })
        };
        let streamed = routing_of(external_id);
        let held_now = holds.snapshot();
        let holds_it = |held: &HeldAcquisition| {
            held.holders
                .iter()
                .any(|holder| eq_ignore_case(holder.user.trim(), user.trim()))
        };
        let by_id = |held: &HeldAcquisition| {
            held.external_id == external_id
                || held
                    .album_track
                    .as_ref()
                    .is_some_and(|track| track.song_ids.iter().any(|id| id == external_id))
        };
        let by_names = match &streamed {
            Some((artist, title, length))
                if !held_now
                    .iter()
                    .any(|held| held.album_track.is_some() && by_id(held)) =>
            {
                let fitting: Vec<String> = held_now
                    .iter()
                    .filter(|held| holds_it(held))
                    .filter(|held| {
                        held.album_track.as_ref().is_some_and(|track| {
                            plays_as(track, artist.as_deref(), title.as_deref(), *length)
                        })
                    })
                    .map(HeldAcquisition::key)
                    .collect();
                match fitting.as_slice() {
                    [only] => Some(only.clone()),
                    _ => None,
                }
            }
            _ => None,
        };
        for held in held_now.iter().cloned() {
            if held.kind != HeldKind::Track {
                continue;
            }
            let same_song = by_id(&held)
                || by_names.as_deref() == Some(held.key().as_str())
                || (held.album_track.is_none()
                    && streamed.is_some()
                    && routing_of(&held.external_id) == streamed);
            if !same_song {
                continue;
            }
            if !holds_it(&held) {
                if held.waiting_for == Some(WaitingFor::NotYetProven) {
                    info!(
                        "{user} streamed held {}; it is checked again with what its holders heard",
                        held.key()
                    );
                    self.resume_held(&held.key());
                }
                continue;
            }
            // A hold the clip check left unsure while AcoustID is on is read again from a new play
            // too: a working AcoustID reads the new heard audio.
            let waits_on_heard = match held.waiting_for {
                Some(
                    WaitingFor::NotYetProven
                    | WaitingFor::AcoustId
                    | WaitingFor::Deezer
                    | WaitingFor::Shim
                    | WaitingFor::SoundUnread,
                ) => true,
                // A new play wakes an `AcoustIdOff` hold in every case: keyed its heard audio is
                // read again by AcoustID, keyless by the catalog's clip.
                Some(WaitingFor::AcoustIdOff) => true,
                _ => false,
            };
            // Octo's own imitation of a play gives way to a real play in every wait.
            let imitated = held
                .holders
                .iter()
                .find(|holder| eq_ignore_case(holder.user.trim(), user.trim()))
                .is_some_and(made_by_octo);
            if !waits_on_heard && !imitated {
                continue;
            }
            let newer = imitated
                || held
                    .holders
                    .iter()
                    .find(|holder| eq_ignore_case(holder.user.trim(), user.trim()))
                    .is_some_and(|holder| {
                        holder
                            .heard
                            .as_ref()
                            .is_none_or(|known| known.heard_at < record.heard_at)
                    });
            if !newer {
                continue;
            }
            let key = held.key();
            let updated = holds.update(&key, |kept| {
                if let Some(holder) = kept
                    .holders
                    .iter_mut()
                    .find(|holder| eq_ignore_case(holder.user.trim(), user.trim()))
                {
                    holder.heard = Some(record.clone());
                    holder.whole_heard_print = None;
                    holder.shim_tries = Default::default();
                    holder.imitation_tries.clear();
                    holder.imitation_busy = false;
                    holder.imitation_video = None;
                    holder.shim_video = None;
                    holder.unproven_tries = 0;
                }
            });
            if let (Some(updated), Some(heard)) = (&updated, &self.extras.heard) {
                heard.imitation_filed(updated);
            }
            if !waits_on_heard {
                info!("{user} streamed held {key}; their play takes the place of Octo's imitation");
                continue;
            }
            // The same video again, whose last check of their song heart could not tell for good:
            // it would read the same, so the hold keeps the play's copy and waits as it was.
            if !imitated
                && let Some(updated) = &updated
                && self.replay_checked(updated, user, record)
            {
                info!(
                    "{user} streamed held {key} again; their last check of the same video could not tell, so it is not checked again"
                );
                self.hold_copies(updated);
                continue;
            }
            info!("{user} streamed held {key} again; it runs again with what they heard now");
            self.resume_held(&key);
        }
    }

    /// Whether `user`'s play `record` replays the very video their song heart's last check of
    /// `held` read for good: the hold waits on that check (AcoustID could not settle it and the
    /// catalog's clip could not either) as a song's own hold, they run in it by their heart of the
    /// song, nobody asked to keep it, the play is their own, and the note of their check of that
    /// video is fresh ([`CheckedVideos::fresh`]).
    fn replay_checked(&self, held: &HeldAcquisition, user: &str, record: &HeardRecord) -> bool {
        let Some(checked) = self.extras.checked.as_ref() else {
            return false;
        };
        if held.waiting_for != Some(WaitingFor::AcoustIdOff)
            || held.album_track.is_some()
            || !held.keep_requested.is_empty()
            || record.server_made
        {
            return false;
        }
        let runs_as_song = held
            .holders
            .iter()
            .find(|holder| eq_ignore_case(holder.user.trim(), user.trim()))
            .is_some_and(|holder| route_origin(holder, held) == AcquisitionOrigin::Heart);
        if !runs_as_song {
            return false;
        }
        let Some(note) = checked.fresh(&NoteKey::new(&held.external_id, user, false)) else {
            return false;
        };
        self.video_of(record).as_deref() == Some(note.video.as_str())
    }

    /// The notes of each song heart's final clip check, as the coordinator reads them.
    #[cfg(test)]
    pub(crate) fn checked_videos(&self) -> Option<Arc<CheckedVideos>> {
        self.extras.checked.clone()
    }

    /// The YouTube video a heard record plays: its own, or the one a copy fetched ahead was made
    /// from. None for a library or acquired file.
    fn video_of(&self, record: &HeardRecord) -> Option<String> {
        match &record.source {
            HeardSource::Video { id, .. } => Some(id.clone()),
            copy @ HeardSource::Copy { .. } => self
                .extras
                .heard
                .as_ref()
                .and_then(|heard| heard.copy_video(copy)),
            HeardSource::Library { .. } | HeardSource::Acquired { .. } => None,
        }
    }

    /// One person's chain of a hearted album resumed from the hold `record`, into `target`, their
    /// library.
    async fn resumed_album_chain(
        &self,
        record: &HeldAcquisition,
        user: Option<String>,
        target: AcquisitionTarget,
        origin: AcquisitionOrigin,
        star: bool,
        run: AlbumRun,
    ) {
        let (provider, album_id) = (record.provider.as_str(), record.external_id.as_str());
        match &target {
            AcquisitionTarget::Member(member) => {
                self.member_album_chain(provider, album_id, user.as_deref(), member, star, origin, run)
                    .await;
            }
            AcquisitionTarget::Shared => {
                if let Err(e) = self
                    .album_chain(provider, album_id, user.as_deref(), None, origin, run)
                    .await
                {
                    warn!("Resumed {} failed: {e}", record.key());
                }
            }
        }
    }

    async fn run_held_unlocked(&self, unlocked: &mut Unlocked, record: &HeldAcquisition) {
        // A held record runs only when every one of its held files can be told: one whose folder cannot be read
        // (a share not mounted yet, a dead mount) parks the acquisition until it can, and nothing runs or ends.
        if let Some(holds) = self.extras.holds.as_ref()
            && holds
                .tell_async(record)
                .await
                .iter()
                .any(|(_, judged)| judged.state == FileState::CannotTell)
        {
            self.park_for_folder(record);
            return;
        }
        // The keeps its people asked for are carried out first; whoever else waits runs as before.
        let Some(record) = self.keeps_first_unlocked(unlocked, record).await else {
            return;
        };
        // Its files judged again after the keeps: none may be left that cannot be told, and whether all are gone.
        let all_gone = match self.extras.holds.as_ref() {
            Some(holds) if !record.held_files.is_empty() => {
                let told = holds.tell_async(&record).await;
                if told
                    .iter()
                    .any(|(_, judged)| judged.state == FileState::CannotTell)
                {
                    self.park_for_folder(&record);
                    return;
                }
                told.iter().all(|(_, judged)| judged.state == FileState::Gone)
            }
            _ => false,
        };
        // A held album track with no file left that a song heart holds goes on as the song's hold.
        let record = match self.spent_track_as_song_hold(&record, all_gone) {
            Some(song) => song,
            None => record,
        };
        let record = &record;
        let Some(holds) = self.extras.holds.clone() else {
            return;
        };
        let key = record.key();
        let origin = record.origin();
        let requested_by = requester(record);
        // A hearted album's held track is checked again by its own held files, nothing fetched. One
        // held before any file was fetched runs its chain, each holder by the heart that keeps them.
        if record.album_track.is_some() && record.kind == HeldKind::Track && !record.held_files.is_empty() {
            self.recheck_album_track_unlocked(unlocked, record).await;
            return;
        }
        // The row leaves the line it waited with now: the whole chain runs again.
        if let Some(tracker) = self.tracker() {
            tracker.resume_row(&record.provider, &record.external_id);
        }
        // A hearted album held before any track was fetched runs as a fresh album chain, a member's
        // song by song; one that must wait again is held anew.
        if record.kind == HeldKind::Album && record.album_track.is_none() {
            // Each person who waited runs their own chain, into their own library, all of them
            // listed before they leave the hold, so a take-back that comes next finds each. A
            // person whose music may not be fetched now runs nothing and keeps their place.
            let mut runs: Vec<(Option<String>, AcquisitionTarget, AlbumRun, bool, Option<u64>)> = Vec::new();
            // The people whose heart of the album was taken back since they waited here: no chain
            // runs for them, and their place goes.
            let mut gone: Vec<String> = Vec::new();
            for user in Self::outage_people(record)
                .into_iter()
                .map(|user| user.filter(|user| !user.trim().is_empty()))
            {
                let HeartTarget::Library(target) = self.target_of(user.as_deref()) else {
                    continue;
                };
                // Their saved heart wakes with the hold: it says whether the songs are starred and
                // since when an outage is waited out. A hold of a person with no saved heart is an
                // old hold, whose heart is saved now, or the hold of a heart that was taken back.
                let (heart, star) = match self.heart_of_holder(record, user.as_deref()) {
                    HeartOf::Saved(heart) => (Some(heart.number), heart.star),
                    HeartOf::Unsaved => (None, origin == AcquisitionOrigin::AlbumHeart),
                    HeartOf::Gone => {
                        gone.extend(user);
                        continue;
                    }
                };
                let person = user
                    .as_deref()
                    .filter(|_| origin == AcquisitionOrigin::AlbumHeart);
                let run = self.album_run_with(&record.provider, &record.external_id, person, heart);
                // The tracker holds nothing after a restart: a saved heart's album is listed for
                // its person again before the chain walks it.
                if heart.is_some() {
                    self.begin_album(&record.provider, &record.external_id, person);
                }
                runs.push((user, target, run, star, heart));
            }
            // Only those whose chain is queued leave the hold; the record stays while anyone is
            // left in it.
            if record.holders.is_empty() {
                if !runs.is_empty() || !gone.is_empty() {
                    holds.release(&key);
                }
            } else {
                for user in runs
                    .iter()
                    .filter_map(|(user, ..)| user.as_deref())
                    .chain(gone.iter().map(String::as_str))
                {
                    holds.release_holder(&key, user);
                }
            }
            // The album's own row lets go of its hold once nobody is left in it: the end of the
            // chains says what they came to. Otherwise it stays held for those left.
            if let Some(tracker) = self.tracker() {
                tracker.release_row(&record.provider, &record.external_id, &holds);
            }
            if let Some(still) = holds.get(&key) {
                self.show_hold(still);
            }
            let chains = runs.into_iter().map(|(user, target, run, star, heart)| {
                let chain = in_heart(
                    heart,
                    self.resumed_album_chain(record, user, target, origin, star, run),
                );
                // One that panics leaves the others to their end.
                AssertUnwindSafe(chain).catch_unwind()
            });
            let ended = futures::future::join_all(chains).await;
            if let Some(panic) = ended.into_iter().find_map(Result::err) {
                std::panic::resume_unwind(panic);
            }
            self.end_resumed_album(&record.provider, &record.external_id);
            return;
        }
        let mut filed: Vec<(String, String)> = Vec::new();
        // Whose chain ended held, "" for a hold that lists nobody.
        let mut held_again: Vec<String> = Vec::new();
        // How each chain of this run ended: the line it failed with, None for any other end.
        let mut ended_lines: Vec<Option<String>> = Vec::new();
        // Where the chain of a hold that runs as one goes: its one person's library.
        let single = self.target_of(requested_by.as_deref());
        match (record.kind, &single) {
            (HeldKind::Track, _) if record.holders.len() > 1 => {
                // A download that carries a sound check belongs to one person: each holder runs
                // their own chain, with their own gate, into their own library, every one of them
                // judging the files the hold kept, which stay held for the others until it ends.
                let held = HeldFiles {
                    files: record.held_files.clone(),
                    lidarr: record.lidarr_files.clone(),
                    origins: record.file_origins.clone(),
                    hold_refusals: record.hold_refusals,
                    mornye_refused: record.mornye_refused,
                    progress: super::HeldProgress::new(record.hold_refusals, record.mornye_refused),
                    shared: true,
                };
                // A holder whose music may not be fetched now runs no chain (None) and stays.
                let chains = record.holders.iter().map(|holder| {
                    let held = held.clone();
                    async move {
                        let user = holder.user.trim().to_string();
                        let HeartTarget::Library(target) = self.target_for(&user) else {
                            return (user, None, Vec::new());
                        };
                        let provider = record.provider.clone();
                        let external_id = record.external_id.clone();
                        let origin = route_origin(holder, record);
                        let holder = holder.clone();
                        let user_for_root = user.clone();
                        let chain = self.run_in_root(move |me, mut holder_unlocked| async move {
                            let mut filed = Vec::new();
                            let outcome = me
                                .track_chain_unlocked(
                                    &mut holder_unlocked,
                                    &provider,
                                    &external_id,
                                    Some(&user_for_root),
                                    None,
                                    &target,
                                    origin,
                                    vec![holder],
                                    true,
                                    held,
                                    &mut filed,
                                    false,
                                    ChainRestart::Own,
                                    None,
                                    None,
                                    false,
                                )
                                .await;
                            (outcome, filed)
                        });
                        // One holder's chain that panics ends nobody else's: it is logged, the
                        // holder keeps their place, and the others run to their ends.
                        let ended = AssertUnwindSafe(chain).catch_unwind().await;
                        match ended {
                            Ok((ended, filed)) => (user, Some(ended), filed),
                            Err(_) => {
                                error!("A held chain of {} panicked for {user}", record.key());
                                (user, None, Vec::new())
                            }
                        }
                    }
                });
                for (user, ended, mut theirs) in futures::future::join_all(chains).await {
                    let Some(ended) = ended else {
                        held_again.push(user);
                        ended_lines.push(None);
                        continue;
                    };
                    match ended {
                        Ok(TrackOutcome::Held(_)) => {
                            held_again.push(user);
                            ended_lines.push(None);
                        }
                        Ok(TrackOutcome::Failed(line)) => ended_lines.push(Some(line)),
                        Err(e) => {
                            warn!("Resumed {key} failed for {user}: {e}");
                            ended_lines.push(Some(SONG_ERROR_LINE.to_string()));
                        }
                        Ok(_) => ended_lines.push(None),
                    }
                    filed.append(&mut theirs);
                }
            }
            // The one person it runs for may not have their music fetched now: no chain runs, and
            // everyone stays.
            (_, HeartTarget::Refused(_)) => {
                held_again.extend(record.holders.iter().map(|holder| holder.user.trim().to_string()));
                held_again.push(String::new());
                ended_lines.push(None);
            }
            (HeldKind::Track, HeartTarget::Library(target)) => {
                let origin = record
                    .holders
                    .first()
                    .map_or(origin, |holder| route_origin(holder, record));
                let ended = self
                    .track_chain_unlocked(
                        unlocked,
                        &record.provider,
                        &record.external_id,
                        requested_by.as_deref(),
                        None,
                        target,
                        origin,
                        record.holders.clone(),
                        true,
                        HeldFiles::of(record.held_files.clone(), record.lidarr_files.clone()).with_context(
                            record.file_origins.clone(),
                            record.hold_refusals,
                            record.mornye_refused,
                            super::HeldProgress::new(record.hold_refusals, record.mornye_refused),
                        ),
                        &mut filed,
                        false,
                        ChainRestart::Own,
                        None,
                        None,
                        false,
                    )
                    .await;
                match ended {
                    Ok(TrackOutcome::Held(_)) => {
                        held_again.extend(record.holders.iter().map(|holder| holder.user.trim().to_string()));
                        held_again.push(String::new());
                        ended_lines.push(None);
                    }
                    Ok(TrackOutcome::Failed(line)) => ended_lines.push(Some(line)),
                    Err(e) => {
                        warn!("Resumed {key} failed: {e}");
                        ended_lines.push(Some(SONG_ERROR_LINE.to_string()));
                    }
                    Ok(_) => ended_lines.push(None),
                }
            }
            (HeldKind::Album, HeartTarget::Library(_)) => {
                let ended = self
                    .acquire_album_as(
                        &record.provider,
                        &record.external_id,
                        requested_by.as_deref(),
                        None,
                        origin,
                    )
                    .await;
                if let Err(e) = ended {
                    warn!("Resumed {key} failed: {e}");
                }
            }
        }
        // A holder filed again under this very hold stays; one filed under another wait has moved
        // there; one their chain held without filing anywhere (an origin that never files that
        // wait) stays where it was. Everyone else's acquisition ended, and they leave it.
        let filed_under = |user: &str| {
            filed
                .iter()
                .filter(|(who, _)| eq_ignore_case(who, user.trim()))
                .map(|(_, filed_key)| filed_key.as_str())
                .collect::<Vec<&str>>()
        };
        let stays = |user: &str| {
            let keys = filed_under(user);
            let held_again = held_again.iter().any(|who| eq_ignore_case(who, user.trim()));
            keys.contains(&key.as_str()) || keys.contains(&STAYS) || (held_again && keys.is_empty())
        };
        if record.holders.is_empty() {
            if !stays("") {
                holds.release(&key);
            }
        } else {
            for holder in record.holders.iter().filter(|holder| !stays(&holder.user)) {
                holds.release_holder(&key, &holder.user);
                self.let_go_of_copies(&record.provider, &record.external_id, holder);
            }
        }
        match holds.get(&key) {
            None => {
                if let Some(tracker) = self.tracker() {
                    tracker.release_row(&record.provider, &record.external_id, &holds);
                }
                // Another hold of the song, someone else's wait, keeps the row waiting and draws it
                // again; with none left, a run whose every chain ended with nothing (Failed or an
                // error) ends the row with the first such line.
                let song = track_base_key(&record.provider, &record.external_id);
                match holds.records_for(&song).into_iter().next() {
                    Some(other) => self.hold_row_for(&other),
                    None => {
                        let nothing = !ended_lines.is_empty() && ended_lines.iter().all(Option::is_some);
                        if let Some(line) = ended_lines.iter().flatten().next().filter(|_| nothing) {
                            self.fail_unheld_row(&record.provider, &record.external_id, line);
                        }
                    }
                }
            }
            // Someone still waits here (a file landed only for the others): the row says so, held
            // again with this hold's line, even when the landing closed it as done.
            Some(still) => {
                // On a single-holder re-hold under the same key, prune files confirmed deleted
                // on disk (never unreachable folders) so dead paths/origins do not accumulate.
                let still = if record.holders.len() <= 1 && !still.held_files.is_empty() {
                    let told = holds.tell_async(&still).await;
                    let gone: Vec<String> = told
                        .into_iter()
                        .filter(|(_, judged)| judged.state == FileState::Gone)
                        .map(|(file, _)| file)
                        .collect();
                    if !gone.is_empty() {
                        holds
                            .update(&key, |kept| {
                                kept.held_files.retain(|file| !gone.contains(file));
                                kept.tidy_lidarr_files();
                            })
                            .unwrap_or(still)
                    } else {
                        still
                    }
                } else {
                    still
                };
                self.show_hold(still);
            }
        }
        // A hearted album's track that ran its chain: the album's row counts what still waits.
        if let Some((provider, album_id)) = record
            .album_track
            .as_ref()
            .and_then(|track| track.album_key.split_once(':'))
        {
            self.album_row(provider, album_id);
        }
    }

    /// A hearted album's held track whose held files are all gone, that someone is in by their
    /// heart of the song: the album's hearts leave it (a held track with no file ends for them),
    /// and it goes on as the song's own hold for the rest, its album row counted again. None when
    /// it is no album track, held no file, holds one still, or nobody is in it by the song.
    /// `all_gone`: every one of its held files was told gone by the caller (never concluded from a file whose folder
    /// cannot be read).
    fn spent_track_as_song_hold(&self, record: &HeldAcquisition, all_gone: bool) -> Option<HeldAcquisition> {
        use super::soulseek_hold_store::HoldRoute;
        let holds = self.extras.holds.as_ref()?;
        let track = record.album_track.clone()?;
        let by_song = |holder: &Holder| by_song(holder, record);
        if record.kind != HeldKind::Track
            || record.held_files.is_empty()
            || !all_gone
            || !record.holders.iter().any(by_song)
        {
            return None;
        }
        let leaving: Vec<Holder> = record
            .holders
            .iter()
            .filter(|holder| !by_song(holder))
            .cloned()
            .collect();
        let song = holds.update(&record.key(), |kept| {
            let own = HoldRoute::of(kept);
            kept.holders.retain(|holder| {
                holder.routes.contains(&HoldRoute::Song)
                    || (holder.routes.is_empty() && own == HoldRoute::Song)
            });
            as_song_hold(kept);
        })?;
        for holder in &leaving {
            self.let_go_of_copies(&record.provider, &record.external_id, holder);
        }
        info!(
            "Held {} has no file left for its album; it goes on as the song's own hold",
            record.key()
        );
        if let Some((provider, album_id)) = track.album_key.split_once(':') {
            self.album_row(provider, album_id);
        }
        Some(song)
    }

    /// Whether the held file came from the discovery row's own pinned SoundCloud or Bandcamp
    /// source, so its gates accept it without a catalog proof.
    fn held_file_is_pinned(&self, record: &HeldAcquisition, file: &str) -> bool {
        let Some(registry) = self.extras.id_registry.as_ref() else {
            return false;
        };
        let Some(routing) = registry
            .peek_song(&record.external_id)
            .map(|shared| shared.snapshot())
        else {
            return false;
        };
        let Some(stream_ref) = routing
            .stream_ref
            .as_deref()
            .map(str::trim)
            .filter(|stream_ref| !stream_ref.is_empty())
        else {
            return false;
        };
        record.file_origins.iter().any(|origin| {
            origin.path == file
                && origin.source == "youtube"
                && origin.candidate.as_deref() == Some(stream_ref)
        })
    }

    /// Checks a hearted album's held track again by its own held files alone, fetching nothing:
    /// each holder's gate, built from what they heard of it (never from the held file itself) as
    /// the heart that keeps them in it is: an album heart's judges each file by the album's rule, a
    /// song heart's by the song's own. A file a gate accepts lands, through the queue, for those
    /// whose gate accepts it; a file every gate refuses (another recording, or not what a person
    /// played) is deleted; anything else stays held as it is. Once a file an album heart accepts
    /// lands, or no file is left, the album's hearts are done with the track, and anyone still in
    /// it by their heart of the song goes on with the song's own hold.
    async fn recheck_album_track_unlocked(&self, unlocked: &mut Unlocked, record: &HeldAcquisition) {
        let (Some(holds), Some(track)) = (self.extras.holds.clone(), record.album_track.clone()) else {
            return;
        };
        let key = record.key();
        // A held file was found not to be the track's recording and deleted.
        let mut refused_any = false;
        // Every held file judged by its folder's token. The run gate parked a record with one that cannot be told,
        // so these are present or gone; one that cannot be told now (its folder went meanwhile) parks it again.
        let told = holds.tell_async(record).await;
        if told
            .iter()
            .any(|(_, judged)| judged.state == FileState::CannotTell)
        {
            self.park_for_folder(record);
            return;
        }
        let mut gone: Vec<String> = told
            .iter()
            .filter(|(_, judged)| judged.state == FileState::Gone)
            .map(|(file, _)| file.clone())
            .collect();
        let mut files: Vec<String> = told
            .into_iter()
            .filter(|(_, judged)| judged.state == FileState::Present)
            .map(|(file, _)| file)
            .collect();
        if !files.is_empty()
            && let Some(builder) = self.extras.gates.clone()
        {
            // Each ready gate, and whether it judges by the album's rule.
            let mut gates: Vec<(HeartGate, bool)> = Vec::new();
            // What the song hearts' imitations made is held for this check as what was heard is.
            let mut _made = Vec::new();
            // Nothing is judged for a person whose music may not be fetched now: their place stays.
            let refused = self.refused_people(record);
            // Whether a holder's check met a busy Deezer in this pass: the turn then ends with the run.
            let mut deezer_held_here = false;
            for holder in record.holders.iter().filter(|holder| {
                !refused
                    .iter()
                    .any(|user| eq_ignore_case(user, holder.user.trim()))
            }) {
                let album = by_album(holder, record);
                let mut holder = holder.clone();
                holder.heard = self.current_heard(&record.external_id, &holder);
                let heard_held = holder.heard.as_ref().is_some_and(|heard| match &heard.source {
                    HeardSource::Library { path } | HeardSource::Acquired { path } => {
                        record.held_files.contains(path)
                    }
                    _ => false,
                });
                if heard_held {
                    holder.heard = None;
                }
                let HolderGate { start, mut imitated } = if album {
                    HolderGate {
                        start: builder
                            .build_for_track(
                                &record.provider,
                                &record.external_id,
                                &holder,
                                AcquisitionOrigin::AlbumHeart,
                                &track.r,
                                track.duration_seconds,
                            )
                            .await,
                        imitated: Imitated::of(&holder),
                    }
                } else {
                    builder
                        .build_imitating(
                            &record.provider,
                            &record.external_id,
                            &holder,
                            AcquisitionOrigin::Heart,
                            self.lane_wait(&record.provider, &record.external_id),
                            ClipAsk::default(),
                        )
                        .await
                };
                if !album {
                    self.imitation_over(&record.provider, &record.external_id);
                }
                if !album {
                    // The record, the tries and the flags of the song heart's imitation stay with
                    // the held track.
                    let made = match &start {
                        GateStart::Ready(gate) | GateStart::Hold { gate, .. } => gate.heard.clone(),
                    };
                    imitated.apply(&mut holder, made.as_ref());
                    // The hold keeps the imitation's copy before the run's own hold of it goes.
                    if let Some(settled) = self.settle_imitations(&key, std::slice::from_ref(&holder)) {
                        self.hold_copies(&settled);
                    }
                }
                match start {
                    GateStart::Ready(gate) => {
                        if !album {
                            _made.push(self.hold_while_running(
                                &record.provider,
                                &record.external_id,
                                std::slice::from_ref(&holder),
                                false,
                            ));
                        }
                        drop(imitated.copy.take());
                        gates.push((gate, album));
                    }
                    // What they heard cannot be read yet: their held track waits as it is, and is
                    // checked again with what they heard once that answers.
                    GateStart::Hold {
                        waiting_for,
                        question,
                        ..
                    } => {
                        debug!(
                            "{} of held {key} waits for {} before it is checked again",
                            holder.user,
                            waiting_for.name()
                        );
                        if waiting_for == WaitingFor::Deezer {
                            deezer_held_here = true;
                            self.deezer_waits.lock().insert(key.clone());
                            self.deezer_filed(&key);
                        } else if let (WaitingFor::Shim, None, Some(heard)) =
                            (waiting_for, &holder.heard, &self.extras.heard)
                        {
                            // No heard record: the video the hold kept for them or their imitation
                            // waits on, or none (the shim's rounds then resume it once proven).
                            let video = heard.shim_video_of(&holder);
                            heard.wait_for_shim_video(&key, &holder.user, video.as_deref());
                        } else {
                            builder.wake_for(
                                &key,
                                waiting_for,
                                &holder.user,
                                holder.heard.as_ref(),
                                question,
                                LookupClass::for_origin(record.origin()),
                            );
                        }
                    }
                }
            }
            if gates.is_empty() {
                // Nobody in it may have their music fetched now: the row says what Octo waits until.
                if refused.len() == record.holders.len()
                    && let Some(still) = holds.get(&key)
                {
                    self.show_hold(still);
                }
                return;
            }
            // Every wait before the held file's landing is over: the turns this run held hand on.
            self.gates_up(
                &track_base_key(&record.provider, &record.external_id),
                !deezer_held_here,
            );
            // Each gate's expectation is worked out before a held file is judged by it.
            for (gate, _) in gates.iter_mut() {
                builder
                    .settle_expectations(&record.external_id, std::slice::from_mut(gate))
                    .await;
            }
            let album_gates: Vec<HeartGate> = gates
                .iter()
                .filter(|(_, album)| *album)
                .map(|(gate, _)| gate.clone())
                .collect();
            let song_gates: Vec<HeartGate> = gates
                .iter()
                .filter(|(_, album)| !*album)
                .map(|(gate, _)| gate.clone())
                .collect();
            let every: Vec<HeartGate> = gates.into_iter().map(|(gate, _)| gate).collect();
            // One heard-master round per person for this check: the copy of what they heard that
            // judges the held file here also serves its landing.
            let acquisition = super::acquisition_key(&record.provider, &record.external_id, false);
            let _rounds = builder.open_rounds(&acquisition, &every);
            for file in files.clone() {
                // A file Lidarr brought is judged by the labels of its download.
                let labels = record
                    .lidarr_files
                    .iter()
                    .find(|brought| brought.path == file)
                    .map_or(LabelSource::TheFile, HeldLidarrFile::labels);
                let mut verdicts: Vec<(HeartGate, GateVerdict)> = Vec::new();
                if self.held_file_is_pinned(record, &file) {
                    let accepted = || GateVerdict::Accept {
                        by: Acceptance::PinnedSource,
                        tags: octo_core::fingerprint::heart_gate::TagClaim::SongOnly,
                    };
                    verdicts.extend(album_gates.iter().cloned().map(|gate| (gate, accepted())));
                    verdicts.extend(song_gates.iter().cloned().map(|gate| (gate, accepted())));
                } else {
                    if !album_gates.is_empty() {
                        let judged = builder
                            .judge_held(&file, labels.clone(), &acquisition, &album_gates)
                            .await;
                        verdicts.extend(album_gates.iter().cloned().zip(judged));
                    }
                    if !song_gates.is_empty() {
                        let judged = builder
                            .judge_landed(&file, labels, &acquisition, &song_gates)
                            .await;
                        verdicts.extend(song_gates.iter().cloned().zip(judged));
                    }
                }
                if verdicts
                    .iter()
                    .any(|(_, verdict)| matches!(verdict, GateVerdict::Accept { .. }))
                {
                    // The landing waits in the queue, which never keeps a heard-copy place.
                    builder.pause_rounds(&acquisition);
                    self.land_album_track_unlocked(unlocked, record, &verdicts, &file)
                        .await;
                    return;
                }
                if !verdicts.is_empty()
                    && verdicts
                        .iter()
                        .all(|(_, verdict)| matches!(verdict, GateVerdict::Refuse(_)))
                {
                    // A refusal is acted on only while the file is still told present: a refusal of a file that could
                    // not be read must never delete it.
                    let token = holds
                        .get(&key)
                        .and_then(|current| current.file_tokens.get(&file).cloned())
                        .or_else(|| record.file_tokens.get(&file).cloned());
                    let still = holds.proof().judge_async(vec![(file.clone(), token)]).await;
                    match still.first().map(|judged| judged.state) {
                        Some(FileState::Present) => {
                            info!("The held file {file} of {key} is not its track's recording; deleted");
                            let _ = self.remove_gated_file(unlocked, Path::new(&file)).await;
                            refused_any = true;
                            files.retain(|kept| kept != &file);
                            holds.update(&key, |kept| kept.held_files.retain(|held| held != &file));
                        }
                        Some(FileState::Gone) => {
                            files.retain(|kept| kept != &file);
                            gone.push(file.clone());
                        }
                        _ => {
                            self.park_for_folder(record);
                            return;
                        }
                    }
                }
            }
        }
        if files.is_empty() {
            info!("Held {key} has no file left; the album's hearts are done with it");
            let ended = if refused_any {
                HELD_FILE_REFUSED
            } else {
                HELD_FILE_GONE
            };
            self.album_track_over(record, &[], true, Some(ended), &gone);
        }
    }

    /// A held album track's file that the gates of `verdicts` accept lands for the people whose
    /// gate accepts it: through the queue for the first of them, by their own gate (its download
    /// checks the held file first and fetches nothing else), into their own library, and the
    /// others' libraries then take the same file. The album's hearts are done with the track once a
    /// file one of them accepts lands; a song heart that accepted it has it; everyone else in it
    /// waits on as before. A person whose music may not be fetched now is not among those it
    /// lands for, and keeps their place.
    async fn land_album_track_unlocked(
        &self,
        unlocked: &mut Unlocked,
        record: &HeldAcquisition,
        verdicts: &[(HeartGate, GateVerdict)],
        file: &str,
    ) {
        let accepting: Vec<(&HeartGate, AcquisitionTarget)> = verdicts
            .iter()
            .filter(|(_, verdict)| matches!(verdict, GateVerdict::Accept { .. }))
            .filter_map(|(gate, _)| match self.target_for(&gate.user) {
                HeartTarget::Library(target) => Some((gate, target)),
                HeartTarget::Refused(_) => None,
            })
            .collect();
        let Some((first, first_target)) = accepting.first() else {
            return;
        };
        let completion = self.direct_queue.enqueue_holding(
            // A held album track's landing: nothing but the held file is fetched for it.
            Some(AcquisitionOrigin::AlbumHeart),
            vec![(*first).clone()],
            HeldFiles::of(
                vec![file.to_string()],
                record
                    .lidarr_files
                    .iter()
                    .filter(|brought| brought.path == file)
                    .cloned()
                    .collect(),
            )
            .with_context(
                record
                    .file_origins
                    .iter()
                    .filter(|origin| origin.path == file)
                    .cloned()
                    .collect(),
                record.hold_refusals,
                record.mornye_refused,
                super::HeldProgress::new(record.hold_refusals, record.mornye_refused),
            ),
            first_target,
            false,
            &record.provider,
            &record.external_id,
            true,
            false,
            true,
            Some(DownloadSource::Soulseek),
            true,
            Some(first.user.trim()),
            false,
            None,
        );
        let outcome = match self.wait_completion_unlocked(unlocked, &completion, None).await {
            ChainWait::Outcome(outcome) => outcome,
            ChainWait::TakenBack | ChainWait::Cancelled => return,
        };
        match outcome {
            Ok(path) => {
                info!("Held {} is proven; it lands at {path}", record.key());
                for (_, target) in accepting.iter().skip(1) {
                    self.credit_landed(&record.provider, &record.external_id, &path, target)
                        .await;
                }
                let proofs = super::GateLedger::default();
                for (gate, verdict) in verdicts {
                    crate::services::soulseek::soulseek_download_service::record_joiner(
                        &proofs, gate, verdict,
                    );
                }
                self.after_proofs(
                    AcquisitionOrigin::AlbumHeart,
                    (&record.provider, &record.external_id),
                    &record.holders,
                    &proofs,
                );
                self.after_proofs(
                    AcquisitionOrigin::Heart,
                    (&record.provider, &record.external_id),
                    &record.holders,
                    &proofs,
                );
                let landed_for: Vec<String> = accepting
                    .iter()
                    .map(|(gate, _)| gate.user.trim().to_string())
                    .collect();
                let album_done = accepting
                    .iter()
                    .any(|(gate, _)| gate.origin == AcquisitionOrigin::AlbumHeart);
                let gone = self.gone_files(record).await;
                self.album_track_over(record, &landed_for, album_done, None, &gone);
            }
            Err(failure) if is_gate_cancelled(&failure) => {
                debug!("Held {} stopped on shutdown: {failure}", record.key());
            }
            Err(failure) if failure.downcast_ref::<AcquisitionHeld>().is_some() => {
                if failure
                    .downcast_ref::<AcquisitionHeld>()
                    .is_some_and(AcquisitionHeld::waits_for_folder)
                {
                    self.park_for_folder(record);
                }
                debug!("Held {} waits again: {failure}", record.key());
            }
            Err(failure) => {
                info!("Held {} failed its checks again: {failure}", record.key());
                if let Some(holds) = self.extras.holds.clone() {
                    let current = holds.get(&record.key()).unwrap_or_else(|| record.clone());
                    let files: Vec<(String, Option<String>)> = record
                        .held_files
                        .iter()
                        .map(|held| {
                            let token = current
                                .file_tokens
                                .get(held)
                                .or_else(|| record.file_tokens.get(held));
                            (held.clone(), token.cloned())
                        })
                        .collect();
                    let told = holds.proof().judge_async(files).await;
                    if told.iter().any(|judged| judged.state == FileState::CannotTell) {
                        self.park_for_folder(record);
                    } else if told.iter().all(|judged| judged.state == FileState::Gone) {
                        // The checks of the landing refused the file and it is gone, with every other.
                        self.album_track_over(record, &[], true, Some(HELD_FILE_REFUSED), &record.held_files);
                    }
                }
            }
        }
    }

    /// A held album track's hold ends for the people of `landed_for`, whose file landed, and, when
    /// the album is done with the track (`album_done`: a file one of its hearts accepted landed, or
    /// no file is left), for everyone in it by their heart of the album alone. Anyone left in it by
    /// their heart of the song alone goes on with the song's own hold, run again; while an album
    /// heart is still in it, it stays the album's held track, without the files that are gone, and
    /// is checked again. The rows say so. A track that ends with no landing for anyone
    /// (`landed_for` empty) and nobody left in it fails its row with `ended`, the caller's reason,
    /// unless it is landing or a hold of the song is left; never when a file landed.
    /// `gone`: the held files the caller told gone (by their folder's token); only those leave the record.
    pub(crate) fn album_track_over(
        &self,
        record: &HeldAcquisition,
        landed_for: &[String],
        album_done: bool,
        ended: Option<&str>,
        gone: &[String],
    ) {
        let Some(holds) = self.extras.holds.clone() else {
            return;
        };
        let key = record.key();
        let current = holds.get(&key).unwrap_or_else(|| record.clone());
        // A person whose music may not be fetched now keeps their place, however it ends for the
        // others.
        let refused = self.refused_people(&current);
        let is_refused = |holder: &Holder| {
            refused
                .iter()
                .any(|user| eq_ignore_case(user, holder.user.trim()))
        };
        let leaves = |holder: &Holder| {
            !is_refused(holder)
                && (landed_for
                    .iter()
                    .any(|user| eq_ignore_case(user.trim(), holder.user.trim()))
                    || (album_done && !by_song(holder, &current)))
        };
        let leaving: Vec<Holder> = current
            .holders
            .iter()
            .filter(|holder| leaves(holder))
            .cloned()
            .collect();
        let staying: Vec<Holder> = current
            .holders
            .iter()
            .filter(|holder| !leaves(holder))
            .cloned()
            .collect();
        let album_left = staying
            .iter()
            .any(|holder| by_album(holder, &current) && (!album_done || is_refused(holder)));
        if staying.is_empty() {
            self.end_album_track(record);
            if landed_for.is_empty()
                && let Some(line) = ended
            {
                self.fail_unheld_row(&record.provider, &record.external_id, line);
            }
        } else {
            let song_only = !album_left;
            holds.update(&key, |kept| {
                kept.holders.retain(|holder| !leaves(holder));
                kept.held_files.retain(|file| !gone.contains(file));
                if song_only {
                    as_song_hold(kept);
                }
            });
            if song_only {
                info!("Held {key} is done for its album; it goes on as the song's own hold");
            }
            if let Some((provider, album_id)) = record
                .album_track
                .as_ref()
                .and_then(|track| track.album_key.split_once(':'))
            {
                self.album_row(provider, album_id);
            }
            if let Some(still) = holds.get(&key) {
                self.show_hold(still);
            }
            // Those left run again, unless nobody left may have their music fetched now: a run
            // would come to the same.
            if !staying.iter().all(&is_refused)
                && let Some(me) = self.me.upgrade()
            {
                me.resume_held(&key);
            }
        }
        for holder in &leaving {
            self.let_go_of_copies(&record.provider, &record.external_id, holder);
        }
    }

    /// A file that landed on another request of the song counts as `target`'s too: it is linked
    /// into their library as the worker links a member who asked (a member's own library, or the
    /// shared library, which takes the file in when it wants it). Answers where the file is now.
    async fn credit_landed(
        &self,
        provider: &str,
        external_id: &str,
        path: &str,
        target: &AcquisitionTarget,
    ) -> String {
        use crate::services::family::FamilyPlacement;
        let Some(family) = self.family.get() else {
            return path.to_string();
        };
        let members: Vec<String> = target.member().map(str::to_string).into_iter().collect();
        family
            .pool
            .settle(
                path,
                &members,
                *target == AcquisitionTarget::Shared,
                Some(&key_of(provider, external_id)),
            )
            .await
    }

    /// A held album track ends: its record goes, its row and its album's row with it.
    fn end_album_track(&self, record: &HeldAcquisition) {
        let Some(holds) = self.extras.holds.as_ref() else {
            return;
        };
        holds.release(&record.key());
        if let Some(tracker) = self.tracker() {
            tracker.release_row(&record.provider, &record.external_id, holds);
        }
        if let Some((provider, album_id)) = record
            .album_track
            .as_ref()
            .and_then(|track| track.album_key.split_once(':'))
        {
            self.album_row(provider, album_id);
        }
    }

    /// Whether `user`'s own heart, album heart or request of any of `ids` runs now: its gate holds
    /// what they heard before, and landed it is a library file.
    pub fn running_own(&self, ids: &[String], user: &str) -> bool {
        let user = user.trim();
        if user.is_empty() {
            return false;
        }
        self.chains.lock().values().any(|chain| {
            matches!(
                chain.origin,
                AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart | AcquisitionOrigin::Request
            ) && ids.contains(&chain.external_id)
                && chain.users.iter().any(|known| eq_ignore_case(known, user))
        })
    }

    /// Notes a song chain of `external_id` for `requested_by` and `holders`, run for `origin`,
    /// for as long as the returned guard lives. For tests that need a chain with no song.
    #[cfg(test)]
    pub(crate) fn note_chain(
        &self,
        external_id: &str,
        requested_by: Option<&str>,
        holders: &[Holder],
        origin: AcquisitionOrigin,
    ) -> ChainRun<'_> {
        self.note_song_chain(None, external_id, requested_by, holders, origin)
    }

    /// [`Self::note_chain`] for a chain of the song `provider`:`external_id`, whose end settles the
    /// wants of the song a failure it said left to a turn ([`AcquisitionTracker::settle_deferred`]).
    pub(crate) fn note_song_chain(
        &self,
        provider: Option<&str>,
        external_id: &str,
        requested_by: Option<&str>,
        holders: &[Holder],
        origin: AcquisitionOrigin,
    ) -> ChainRun<'_> {
        let users = chain_people(requested_by, holders);
        let id = self.next_chain.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.chains.lock().insert(
            id,
            RunningChain {
                external_id: external_id.to_string(),
                users,
                origin,
                provider: provider.map(str::to_string),
                said_failure: false,
            },
        );
        ChainRun {
            chains: &self.chains,
            id,
            coordinator: self,
        }
    }

    /// The song's wants a finished chain's failure was left unheard for end now, those nothing
    /// else fetches for.
    fn settle_deferred_wants(&self, provider: &str, external_id: &str) {
        if let Some(tracker) = self.tracker() {
            tracker.settle_deferred(provider, external_id, &|person| {
                self.fetches(provider, external_id, person, None)
            });
        }
    }

    /// `user` chose another version of the song whose ids are `ids`: in each of their holds of it,
    /// the copy their old heard record held is let go first (so it can be deleted and fetched
    /// again), then the record goes. A hold left without a heard record stands in with the song's
    /// video, and one waiting on heard audio takes their next play's record as newer. How many
    /// holds changed.
    pub fn forget_heard_of_song(&self, ids: &[String], user: &str) -> usize {
        let Some(holds) = self.extras.holds.as_ref() else {
            return 0;
        };
        let user = user.trim();
        let mut changed = 0;
        for record in holds.snapshot() {
            if record.kind != HeldKind::Track {
                continue;
            }
            let of_song = ids.contains(&record.external_id)
                || record
                    .album_track
                    .as_ref()
                    .is_some_and(|track| track.song_ids.iter().any(|id| ids.contains(id)));
            if !of_song {
                continue;
            }
            let Some(old) = record
                .holders
                .iter()
                .find(|holder| eq_ignore_case(holder.user.trim(), user))
                .and_then(|holder| holder.heard.as_ref())
            else {
                continue;
            };
            if let Some(heard) = &self.extras.heard {
                heard.release_heard(&old.source, &record.copy_holder_id(user));
            }
            holds.update(&record.key(), |kept| {
                if let Some(holder) = kept
                    .holders
                    .iter_mut()
                    .find(|holder| eq_ignore_case(holder.user.trim(), user))
                {
                    holder.heard = None;
                }
            });
            changed += 1;
        }
        changed
    }

    /// `user` took their heart of the song back: they leave every hold of the song it keeps them
    /// in, whatever it waits for (a hearted album's held track keeps them while their heart of the
    /// album does), and each hold nobody is left in ends, its files with it. Once nothing of the
    /// song is held or fetched, their row lets them go. How many holds they left.
    pub fn leave_holds(&self, provider: &str, external_id: &str, user: &str) -> usize {
        let left = self.leave_song_places(provider, external_id, user, false);
        if left > 0 {
            self.let_row_go(provider, external_id, user);
        }
        left
    }

    /// Releases every holder on every hold record of `provider:external_id`, regardless of
    /// [`super::soulseek_hold_store::HoldRoute`], and lets go of each released holder's copies.
    /// Used by admin force-cancel so album-routed holds on a song row are never orphaned.
    pub(super) fn release_all_song_holds(&self, provider: &str, external_id: &str) {
        let Some(holds) = self.extras.holds.as_ref() else {
            return;
        };
        for record in holds.records_for(&track_base_key(provider, external_id)) {
            for holder in &record.holders {
                let _ = holds.release_holder(&record.key(), &holder.user);
                self.let_go_of_copies(&record.provider, &record.external_id, holder);
            }
        }
    }

    /// [`Self::leave_holds`] without the row: they leave the song's Lidarr follow (only one that
    /// follows the song, with `only_followed`) and each hold of it that keeps them in by their heart
    /// of the song. How many holds they left.
    pub(crate) fn leave_song_places(
        &self,
        provider: &str,
        external_id: &str,
        user: &str,
        only_followed: bool,
    ) -> usize {
        if !only_followed || self.lidarr.follows_heart(provider, external_id) {
            self.lidarr.unhearted(provider, external_id, user);
        }
        let Some(holds) = self.extras.holds.as_ref() else {
            return 0;
        };
        let mut left = 0;
        for record in holds.records_for(&track_base_key(provider, external_id)) {
            if self.leave_by_route(&record, user, super::soulseek_hold_store::HoldRoute::Song) {
                left += 1;
            }
        }
        left
    }

    /// `user` leaves `record` by the heart of `route` they took back: off it when no other heart of
    /// theirs keeps them in it, else only that route goes. False when it does not hold them by it.
    fn leave_by_route(
        &self,
        record: &HeldAcquisition,
        user: &str,
        route: super::soulseek_hold_store::HoldRoute,
    ) -> bool {
        let Some(holds) = self.extras.holds.as_ref() else {
            return false;
        };
        let Some(holder) = record
            .holders
            .iter()
            .find(|holder| eq_ignore_case(holder.user.trim(), user.trim()))
            .cloned()
        else {
            return false;
        };
        let routes = holder.routes_in(record);
        if !routes.contains(&route) {
            return false;
        }
        if routes.iter().any(|other| *other != route) {
            info!(
                "{user} took back one heart on held {}; another of theirs keeps them in it",
                record.key()
            );
            holds.update(&record.key(), |kept| {
                if let Some(entry) = kept
                    .holders
                    .iter_mut()
                    .find(|entry| eq_ignore_case(entry.user.trim(), user.trim()))
                {
                    entry.routes = routes.iter().copied().filter(|other| *other != route).collect();
                }
            });
            return true;
        }
        if holds.release_holder(&record.key(), user).is_none() {
            info!(
                "{user} took back the last heart on held {}; it ends",
                record.key()
            );
        }
        self.let_go_of_copies(&record.provider, &record.external_id, &holder);
        true
    }

    /// `user` took a heart back: once no hold of the song is left and nothing fetches it, its row
    /// stops showing a search and lets them go, and goes once nobody is left on it.
    fn let_row_go(&self, provider: &str, external_id: &str, user: &str) {
        let (Some(tracker), Some(holds)) = (self.tracker(), self.extras.holds.as_ref()) else {
            return;
        };
        tracker.release_row(provider, external_id, holds);
        if holds
            .records_for(&track_base_key(provider, external_id))
            .is_empty()
            && !self.direct_queue.is_in_flight(provider, external_id)
        {
            tracker.leave_row(provider, external_id, user);
            // The hold that kept the others' wants open is gone. What it leaves them is settled
            // once the locks this runs under are gone, since it reads the running chains.
            let (me, provider, external_id) =
                (self.me.clone(), provider.to_string(), external_id.to_string());
            tracker.after_locks(move || {
                if let Some(coordinator) = me.upgrade() {
                    coordinator.sweep_unfetched_wants(&provider, &external_id);
                }
            });
        }
    }

    /// No hold of the song is left: whoever has nothing left on it leaves its row, and the wants
    /// nothing fetches end.
    pub(crate) fn sweep_unfetched_wants(&self, provider: &str, external_id: &str) {
        let Some(tracker) = self.tracker() else {
            return;
        };
        for person in tracker.open_wants(provider, external_id) {
            if !self.still_theirs(provider, external_id, &person) {
                tracker.leave_row(provider, external_id, &person);
            }
        }
        self.fail_unheld_row(provider, external_id, album_runs::NO_TRACK_SOURCE);
    }

    /// Octo's start: every file in a hold's folder of the one hold path that no hold names goes, a
    /// hold that ended before its files did, or a crash between.
    pub(crate) fn sweep_held_files(&self) {
        let (Some(holds), Some(root)) = (self.extras.holds.as_ref(), self.direct_downloads.held_root())
        else {
            return;
        };
        let swept = holds.sweep_unnamed(&root);
        if swept > 0 {
            info!("Removed {swept} held files no hold names");
        }
    }

    /// Holds what `holders` heard of the song while a heart chain (`play` false) or a play runs,
    /// each copy under an id of this run's own: two chains of one person and song each hold theirs.
    /// None without heard samples, or when nobody heard anything.
    fn hold_while_running(
        &self,
        provider: &str,
        external_id: &str,
        holders: &[Holder],
        play: bool,
    ) -> Option<HeldWhileRunning> {
        let heard = self.extras.heard.clone()?;
        let heard_by: Vec<(&str, &HeardRecord)> = holders
            .iter()
            .filter_map(|holder| holder.heard.as_ref().map(|record| (holder.user.as_str(), record)))
            .collect();
        heard.hold_for_run(&track_base_key(provider, external_id), &heard_by, play)
    }

    /// A holder of a held song keeps the copy of what they heard under their own holder id, so
    /// nobody else's release frees it.
    fn hold_copies(&self, record: &HeldAcquisition) {
        let Some(heard) = &self.extras.heard else {
            return;
        };
        for holder in &record.holders {
            if let Some(source) = holder.heard.as_ref().map(|h| &h.source) {
                heard.hold_heard(source, &record.copy_holder_id(&holder.user));
            }
        }
    }

    /// `holder` left a hold of the song: once no hold of it lists them, their copy is let go.
    fn let_go_of_copies(&self, provider: &str, external_id: &str, holder: &Holder) {
        let (Some(heard), Some(holds)) = (&self.extras.heard, &self.extras.holds) else {
            return;
        };
        let Some(source) = holder.heard.as_ref().map(|h| &h.source) else {
            return;
        };
        let records = holds.records_for(&track_base_key(provider, external_id));
        let still = records.iter().any(|record| {
            record
                .holders
                .iter()
                .any(|other| eq_ignore_case(other.user.trim(), holder.user.trim()))
        });
        if !still {
            let id = HeldAcquisition {
                kind: HeldKind::Track,
                provider: provider.to_string(),
                external_id: external_id.to_string(),
                ..Default::default()
            }
            .copy_holder_id(&holder.user);
            heard.release_heard(source, &id);
        }
    }

    /// Parks every hold of `record`'s acquisition until its held files can be told (their folder back), its row
    /// saying why; the store's wake runs each again then. Nothing ends, is deleted or is searched for meanwhile.
    pub(crate) fn park_for_folder(&self, record: &HeldAcquisition) {
        let Some(holds) = self.extras.holds.as_ref() else {
            return;
        };
        let base = record.base_key();
        holds.park_folder_wait(&base);
        if let Some(current) = holds.records_for(&base).into_iter().next() {
            self.hold_row_for(&current);
        }
    }

    /// The keys of the holds of the acquisition `base_key` that hold a file not told gone: one whose folder cannot
    /// be told counts as held.
    async fn holding_files(&self, base_key: &str) -> HashSet<String> {
        let mut keys = HashSet::new();
        if let Some(holds) = self.extras.holds.as_ref() {
            for record in holds.records_for(base_key) {
                if holds
                    .tell_async(&record)
                    .await
                    .iter()
                    .any(|(_, judged)| judged.state != FileState::Gone)
                {
                    keys.insert(record.key());
                }
            }
        }
        keys
    }

    /// The held files of `record` (as the store has it now) told gone.
    async fn gone_files(&self, record: &HeldAcquisition) -> Vec<String> {
        let Some(holds) = self.extras.holds.as_ref() else {
            return Vec::new();
        };
        let current = holds.get(&record.key()).unwrap_or_else(|| record.clone());
        holds
            .tell_async(&current)
            .await
            .into_iter()
            .filter(|(_, judged)| judged.state == FileState::Gone)
            .map(|(file, _)| file)
            .collect()
    }

    /// Opens again the downloads row of a held song, as a restart left none: named from the
    /// registry, owned by its holders, held, with its saved line.
    pub(crate) fn hold_row_for(&self, record: &HeldAcquisition) {
        let Some(waiting) = record.waiting_for else {
            return;
        };
        let line = record.line.clone().unwrap_or_else(|| {
            if waiting == WaitingFor::AcoustIdOff && !self.acoust_id_is_on() {
                KEYLESS_ACOUST_ID_OFF_LINE.to_string()
            } else {
                waiting_line(waiting).to_string()
            }
        });
        self.hold_row_saying(record, &line);
    }

    /// [`Self::hold_row_for`] with `line` as the row's line, whatever the hold waits for.
    pub(crate) fn hold_row_saying(&self, record: &HeldAcquisition, line: &str) {
        let Some(tracker) = self.tracker() else {
            return;
        };
        if record.kind != HeldKind::Track {
            // A hearted album held before any of its tracks was fetched: its own row.
            let owners: Vec<String> = record.holders.iter().map(|holder| holder.user.clone()).collect();
            tracker.hold_album_row(&record.provider, &record.external_id, &owners, line, false);
            return;
        }
        let routing = self
            .extras
            .id_registry
            .as_ref()
            .and_then(|ids| ids.resolve_song(&record.external_id, false))
            .map(|shared| shared.snapshot());
        tracker.begin_for_hold(
            &record.provider,
            &record.external_id,
            None,
            requester(record).as_deref(),
            routing.as_ref().and_then(|r| r.artist.as_deref()),
            routing.as_ref().and_then(|r| r.title.as_deref()),
            routing.as_ref().and_then(|r| r.album.as_deref()),
        );
        let owners: Vec<String> = record.holders.iter().map(|holder| holder.user.clone()).collect();
        tracker.hold_row(
            &record.provider,
            &record.external_id,
            &owners,
            line,
            record.keeps_anyway(),
        );
        if let Some((provider, album_id)) = record
            .album_track
            .as_ref()
            .and_then(|track| track.album_key.split_once(':'))
        {
            self.album_row(provider, album_id);
        }
    }

    /// The song chain of a heart, into the shared library. `Err` for a Lidarr step that failed.
    #[cfg(test)]
    pub(crate) async fn acquire_track(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
    ) -> anyhow::Result<()> {
        self.acquire_track_for(
            provider,
            external_id,
            requested_by,
            held_since_utc,
            &AcquisitionTarget::Shared,
            AcquisitionOrigin::Heart,
            None,
        )
        .await
    }

    /// Whether a hold on record for this song carries held files: a park that filed them is woken
    /// by its wait's answer, so the import is not put back on the trickle as well.
    fn holds_files_of(&self, provider: &str, external_id: &str) -> bool {
        self.extras.holds.as_ref().is_some_and(|holds| {
            holds.snapshot().iter().any(|record| {
                record.kind == HeldKind::Track
                    && record.provider == provider
                    && record.external_id == external_id
                    && !record.held_files.is_empty()
            })
        })
    }

    /// [`Self::acquire_track`] into one library, run for `origin`. When `reentry` is `Some`, the
    /// chain's first enqueue uses `enqueue_reentered` with its kept arrival number; later enqueues
    /// use plain enqueue. An import whose identity MusicBrainz could not answer comes back as
    /// [`TrickleCheckLater`], so the trickle puts it back and starts it again on its next turn.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn acquire_track_for(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        target: &AcquisitionTarget,
        origin: AcquisitionOrigin,
        reentry: Option<Reentry>,
    ) -> anyhow::Result<()> {
        self.acquire_track_for_with_fallback(
            provider,
            external_id,
            requested_by,
            held_since_utc,
            target,
            origin,
            reentry,
            false,
        )
        .await
    }

    /// Starts an import trickle track with an explicit `allow_catalog_fallback` flag once
    /// MusicBrainz or Deezer has timed out past the trickle wait limit.
    pub(crate) async fn acquire_track_for_import(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        target: &AcquisitionTarget,
        allow_catalog_fallback: bool,
    ) -> anyhow::Result<()> {
        self.acquire_track_for_with_fallback(
            provider,
            external_id,
            requested_by,
            None,
            target,
            AcquisitionOrigin::Import,
            None,
            allow_catalog_fallback,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn acquire_track_for_with_fallback(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        target: &AcquisitionTarget,
        origin: AcquisitionOrigin,
        reentry: Option<Reentry>,
        allow_catalog_fallback: bool,
    ) -> anyhow::Result<()> {
        let restart = if reentry.is_some() || origin == AcquisitionOrigin::Heart {
            ChainRestart::GateList
        } else {
            ChainRestart::Own
        };
        let run = (origin == AcquisitionOrigin::Heart)
            .then(|| self.book_run(provider, external_id, requested_by))
            .flatten();
        let (provider, external_id) = (provider.to_string(), external_id.to_string());
        let requested_by = requested_by.map(str::to_string);
        let target = target.clone();
        self.run_in_root(move |me, mut unlocked| async move {
            let res = me
                .acquire_track_for_unlocked(
                    &mut unlocked,
                    &provider,
                    &external_id,
                    requested_by.as_deref(),
                    held_since_utc,
                    &target,
                    origin,
                    restart,
                    reentry,
                    true,
                    run,
                    allow_catalog_fallback,
                )
                .await;
            match res {
                Err(e)
                    if restart == ChainRestart::GateList && crate::services::gate::is_gate_cancelled(&e) =>
                {
                    Ok(())
                }
                other => other,
            }
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn acquire_track_for_unlocked(
        &self,
        unlocked: &mut Unlocked,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        target: &AcquisitionTarget,
        origin: AcquisitionOrigin,
        restart: ChainRestart,
        reentry: Option<Reentry>,
        lidarr: bool,
        run: Option<HeartRun>,
        allow_catalog_fallback: bool,
    ) -> anyhow::Result<()> {
        let outcome = self
            .acquire_track_via_unlocked(
                unlocked,
                provider,
                external_id,
                requested_by,
                held_since_utc,
                target,
                origin,
                lidarr,
                restart,
                reentry,
                run,
                allow_catalog_fallback,
            )
            .await?;
        if origin == AcquisitionOrigin::Import
            && let TrackOutcome::Held(waiting) = outcome
            && trickle_waits(waiting)
            && !self.holds_files_of(provider, external_id)
        {
            let reason = match waiting {
                WaitingFor::MusicBrainz => CheckLaterReason::MusicBrainz,
                WaitingFor::Deezer => CheckLaterReason::Deezer,
                _ => CheckLaterReason::Other,
            };
            return Err(TrickleCheckLater {
                detail: match waiting {
                    WaitingFor::MusicBrainz => WAITING_FOR_ANSWER.to_string(),
                    other => waiting_line(other).to_string(),
                },
                turn_back: true,
                reason,
            }
            .into());
        }
        Ok(())
    }

    /// The song chain into one library, run for `origin`, answering how it ended. A member's
    /// chain skips Lidarr, which fills the shared library. A heart of a song already held for an
    /// answer, a proof or the person joins that hold, which is asked again at once.
    pub async fn acquire_track_outcome(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        target: &AcquisitionTarget,
        origin: AcquisitionOrigin,
    ) -> anyhow::Result<TrackOutcome> {
        let restart = if origin == AcquisitionOrigin::Heart {
            ChainRestart::GateList
        } else {
            ChainRestart::Own
        };
        let (provider, external_id) = (provider.to_string(), external_id.to_string());
        let requested_by = requested_by.map(str::to_string);
        let target = target.clone();
        self.run_in_root(move |me, mut unlocked| async move {
            me.acquire_track_via_unlocked(
                &mut unlocked,
                &provider,
                &external_id,
                requested_by.as_deref(),
                held_since_utc,
                &target,
                origin,
                true,
                restart,
                None,
                None,
                false,
            )
            .await
        })
        .await
    }

    /// [`Self::acquire_track_outcome`] for a caller that waits for the file (an approved request,
    /// an album fetched for one member): Lidarr is skipped even into the shared library, since
    /// it hands back no file.
    pub async fn acquire_track_waiting(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        target: &AcquisitionTarget,
        origin: AcquisitionOrigin,
    ) -> anyhow::Result<TrackOutcome> {
        let (provider, external_id) = (provider.to_string(), external_id.to_string());
        let requested_by = requested_by.map(str::to_string);
        let target = target.clone();
        self.run_in_root(move |me, mut unlocked| async move {
            me.acquire_track_waiting_unlocked(
                &mut unlocked,
                &provider,
                &external_id,
                requested_by.as_deref(),
                held_since_utc,
                &target,
                origin,
            )
            .await
        })
        .await
    }

    /// [`Self::acquire_track_waiting`] running inline on an existing root's `&mut Unlocked`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn acquire_track_waiting_unlocked(
        &self,
        unlocked: &mut Unlocked,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        target: &AcquisitionTarget,
        origin: AcquisitionOrigin,
    ) -> anyhow::Result<TrackOutcome> {
        self.acquire_track_via_unlocked(
            unlocked,
            provider,
            external_id,
            requested_by,
            held_since_utc,
            target,
            origin,
            false,
            ChainRestart::Own,
            None,
            None,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn acquire_track_via_unlocked(
        &self,
        unlocked: &mut Unlocked,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        target: &AcquisitionTarget,
        origin: AcquisitionOrigin,
        lidarr: bool,
        restart: ChainRestart,
        reentry: Option<Reentry>,
        run: Option<HeartRun>,
        allow_catalog_fallback: bool,
    ) -> anyhow::Result<TrackOutcome> {
        let person = requested_by.map(str::trim).unwrap_or_default();
        if origin == AcquisitionOrigin::Heart && self.taken_back(provider, external_id, requested_by) {
            if restart == ChainRestart::GateList
                && let Some(store) = self.direct_queue.parked_store()
            {
                store.disarm_request(provider, external_id, person, origin);
                if let Some(generation) = store.remove_request(provider, external_id, person, origin) {
                    store.flush_through(generation).await;
                }
            }
            drop(run);
            return Ok(TrackOutcome::TakenBack);
        }
        // A heart of a song is one of the events its kept-as-heard files are checked again on, and
        // a Lidarr follow of it reads whether its download moved.
        if matches!(origin, AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart) {
            self.lidarr.song_event(provider, external_id);
        }
        if matches!(origin, AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart)
            && let Some(kept) = self.extras.kept.clone()
        {
            // A heart's recheck can hold that heart again, so it is one of the person's runs.
            let kept_run = (origin == AcquisitionOrigin::Heart)
                .then(|| self.book_run(provider, external_id, requested_by))
                .flatten();
            let (provider, external_id) = (provider.to_string(), external_id.to_string());
            if let Some(me) = self.me.upgrade() {
                me.spawn_chain(Vec::new(), Vec::new(), async move {
                    kept.song_event(&provider, &external_id).await;
                    drop(kept_run);
                });
            }
        }
        let holding = self.holding_files(&track_base_key(provider, external_id)).await;
        if let Some(waiting) = self.join_hold(provider, external_id, requested_by, origin, &holding) {
            if restart == ChainRestart::GateList
                && let Some(store) = self.direct_queue.parked_store()
            {
                store.disarm_request(provider, external_id, person, origin);
                if let Some(generation) = store.remove_request(provider, external_id, person, origin) {
                    store.flush_through(generation).await;
                }
            }
            drop(run);
            return Ok(TrackOutcome::Held(waiting));
        }
        let holders = vec![self.holder_for(external_id, requested_by)];
        let result = self
            .track_chain_unlocked(
                unlocked,
                provider,
                external_id,
                requested_by,
                held_since_utc,
                target,
                origin,
                holders,
                lidarr,
                HeldFiles::default(),
                &mut Vec::new(),
                origin == AcquisitionOrigin::Heart,
                restart,
                reentry,
                run,
                allow_catalog_fallback,
            )
            .await;
        // Final outcome removes any persisted `gate-parked.json` record; shutdown cancellation
        // preserves it so the next startup re-enters it.
        if restart == ChainRestart::GateList
            && let Some(store) = self.direct_queue.parked_store()
        {
            let is_shutdown = result.as_ref().is_err_and(is_gate_cancelled);
            store.disarm_request(provider, external_id, person, origin);
            if !is_shutdown
                && let Some(generation) = store.remove_request(provider, external_id, person, origin)
            {
                store.flush_through(generation).await;
            }
        }
        result
    }

    /// Each heart AcoustID's clear reading accepted the landed file for: the kept file checked
    /// longest ago is checked again next, once per such heart, so checks follow real proofs. A file
    /// kept as the very audio heard, or as the master heard, starts none.
    fn after_proofs(
        &self,
        origin: AcquisitionOrigin,
        (provider, external_id): (&str, &str),
        holders: &[Holder],
        ledger: &super::GateLedger,
    ) {
        if !matches!(origin, AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart) {
            return;
        }
        let Some(kept) = self.extras.kept.clone() else {
            return;
        };
        let proofs = holders
            .iter()
            .filter(|holder| ledger.acceptance_for(&holder.user, origin) == Some(Acceptance::Sound))
            .count();
        if proofs == 0 {
            return;
        }
        // A heart's proof recheck can hold that heart again, so it is one of its people's runs.
        let run = (origin == AcquisitionOrigin::Heart)
            .then(|| {
                self.book_run(
                    provider,
                    external_id,
                    holders.iter().map(|holder| holder.user.as_str()),
                )
            })
            .flatten();
        let Some(me) = self.me.upgrade() else {
            return;
        };
        me.spawn_chain(Vec::new(), Vec::new(), async move {
            for _ in 0..proofs {
                kept.after_a_proof().await;
            }
            drop(run);
        });
    }

    /// Holds `users`' heart of a song "not yet proven" with `line`, joining a hold already there,
    /// its row held with that line: the copy kept for them turned out to be another song, so only
    /// a new play of the song can prove one. Each holder carries what they last heard of it.
    pub fn hold_not_yet_proven(&self, provider: &str, external_id: &str, users: &[String], line: &str) {
        let holders: Vec<Holder> = users
            .iter()
            .map(|user| user.trim())
            .filter(|user| !user.is_empty())
            .map(|user| self.holder_for(external_id, Some(user)))
            .collect();
        let Some(first) = holders.first().map(|holder| holder.user.clone()) else {
            return;
        };
        if let Some(tracker) = self.tracker()
            && !tracker.is_held(provider, external_id)
        {
            let routing = self
                .extras
                .id_registry
                .as_ref()
                .and_then(|ids| ids.resolve_song(external_id, false))
                .map(|shared| shared.snapshot());
            tracker.begin_for_hold(
                provider,
                external_id,
                None,
                Some(&first),
                routing.as_ref().and_then(|r| r.artist.as_deref()),
                routing.as_ref().and_then(|r| r.title.as_deref()),
                routing.as_ref().and_then(|r| r.album.as_deref()),
            );
        }
        self.file_hold(
            provider,
            external_id,
            Some(&first),
            AcquisitionOrigin::Heart,
            WaitingFor::NotYetProven,
            holders,
            line,
            None,
            None,
            &mut Vec::new(),
        );
    }

    /// One person's place in a heart's gate: who they are and what they heard of the song.
    fn holder_for(&self, external_id: &str, requested_by: Option<&str>) -> Holder {
        let user = requested_by.map(str::trim).unwrap_or_default().to_string();
        let heard = self
            .extras
            .id_registry
            .as_ref()
            .filter(|_| !user.is_empty())
            .and_then(|ids| ids.heard_by(external_id, &user));
        Holder {
            user,
            heard,
            ..Default::default()
        }
    }

    /// A heart of a song already held for something other than a Soulseek outage: the person
    /// joins the hold (with what they heard) and it is asked again at once. The wait it joined,
    /// or None when nothing of the song is held so.
    /// `holding`: the keys of this song's holds that hold a file not told gone, judged by the async caller.
    fn join_hold(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        origin: AcquisitionOrigin,
        holding: &HashSet<String>,
    ) -> Option<WaitingFor> {
        if !matches!(origin, AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart) {
            return None;
        }
        let holds = self.extras.holds.as_ref()?;
        // Only a heart's hold: a record runs for one origin, and an import's is judged as one.
        let record = holds
            .records_for(&track_base_key(provider, external_id))
            .into_iter()
            .find(|record| {
                record.waiting_for.is_some()
                    && matches!(
                        record.origin(),
                        AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart
                    )
            })?;
        let waiting = record.waiting_for?;
        let mut holder = self.holder_for(external_id, requested_by);
        let key = record.key();
        if !holder.user.is_empty() {
            // Only the person joins, by the heart they joined with: the hold as it is now keeps
            // everything else it has. An album heart joining the song's own hold that holds a file
            // brings the album's track, so taking either heart back leaves the other; one holding
            // no file stays the song's hold, the person in it by their album heart with the album
            // named, so its walk's track is fetched for them when it runs.
            let album_heart = origin == AcquisitionOrigin::AlbumHeart;
            holder.routes = vec![if album_heart {
                super::soulseek_hold_store::HoldRoute::Album
            } else {
                super::soulseek_hold_store::HoldRoute::Song
            }];
            let holds_a_file = holding.contains(&key);
            let theirs = album_heart
                .then(|| self.album_track_of(provider, external_id, &holder.user))
                .flatten();
            let album_track = match &record.album_track {
                Some(track) if album_heart => Some(track.clone()),
                Some(_) => None,
                None if holds_a_file => theirs.clone(),
                None => None,
            };
            if record.album_track.is_none()
                && album_track.is_none()
                && let Some((_, album_id)) = theirs.as_ref().and_then(|track| track.album_key.split_once(':'))
            {
                holder.context = Some(octo_core::fingerprint::heart_gate::AlbumContext {
                    user: holder.user.clone(),
                    catalog_album_id: album_id.to_string(),
                    listed_at: Utc::now(),
                    ..Default::default()
                });
            }
            let joined = holds.hold(HeldAcquisition {
                kind: record.kind,
                provider: record.provider.clone(),
                external_id: record.external_id.clone(),
                requested_by: record.requested_by.clone(),
                held_since_utc: record.held_since_utc,
                origin: record.origin,
                waiting_for: record.waiting_for,
                holders: vec![holder],
                album_track,
                ..Default::default()
            });
            self.hold_copies(&joined);
        }
        info!(
            "{provider}:{external_id} is held ({}); the heart joins it and asks again",
            waiting.name()
        );
        // A heart of a song that waits on the shim is one of the shim's round events, and every
        // holder of the hold waits on a round: one that no round waits on yet (an orphan) joins
        // the queue with its video, or with none.
        if waiting == WaitingFor::Shim
            && let Some(heard) = &self.extras.heard
        {
            if let Some(now) = holds.get(&key) {
                for holder in &now.holders {
                    let video = heard.shim_video_of(holder);
                    heard.wait_for_shim_video(&key, &holder.user, video.as_deref());
                }
            }
            heard.shim_event();
            return Some(waiting);
        }
        if let Some(me) = self.me.upgrade() {
            me.resume_held(&key);
        }
        Some(waiting)
    }

    /// Each holder's gate, built before any source runs, from what the person heard now
    /// ([`Self::current_heard`]). A holder whose gate holds is filed under that wait (`filed` says
    /// where) with what their gate's imitation of a play left: its record, the videos tried and
    /// whether YouTube answered. The ready gates come back with their holders (carrying the
    /// same) and the holds on their imitations' copies. Err with the first wait when nobody's
    /// gate is ready.
    #[allow(clippy::too_many_arguments)]
    async fn gate_up(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        origin: AcquisitionOrigin,
        holders: &[Holder],
        filed: &mut Vec<(String, String)>,
        allow_catalog_fallback: bool,
    ) -> Result<GatesUp, WaitingFor> {
        let Some(builder) = self.extras.gates.clone() else {
            self.gates_up(&track_base_key(provider, external_id), true);
            return Ok(GatesUp {
                holders: holders.to_vec(),
                ..Default::default()
            });
        };
        let mut up = GatesUp::default();
        let mut held = None;
        for holder in holders {
            let mut holder = holder.clone();
            holder.heard = self.current_heard(external_id, &holder);
            // A hearted album's or a family album request's track carries the album's gate: its
            // track's own recording, what the holder heard of it read against that.
            let album = matches!(origin, AcquisitionOrigin::AlbumHeart | AcquisitionOrigin::Request)
                .then(|| {
                    self.extras
                        .album_gates
                        .as_ref()
                        .and_then(|gates| gates.for_track(provider, external_id, &holder.user))
                })
                .flatten();
            let HolderGate { start, mut imitated } = match &album {
                // Keyed, a track nothing was heard of is judged by its own recording as today;
                // keyless, it is built like any other track so it carries its clip.
                Some((_, gate, track)) if holder.heard.is_none() && self.acoust_id_is_on() => HolderGate {
                    start: GateStart::Ready(gate.gate_for(track)),
                    imitated: Imitated::of(&holder),
                },
                Some((_, _, track)) => HolderGate {
                    start: builder
                        .build_for_track(
                            provider,
                            external_id,
                            &holder,
                            origin,
                            &track.r,
                            track.duration_seconds,
                        )
                        .await,
                    imitated: Imitated::of(&holder),
                },
                None => {
                    let built = builder
                        .build_imitating_with_fallback(
                            provider,
                            external_id,
                            &holder,
                            origin,
                            self.lane_wait(provider, external_id),
                            ClipAsk::default(),
                            allow_catalog_fallback,
                        )
                        .await;
                    self.imitation_over(provider, external_id);
                    built
                }
            };
            match start {
                GateStart::Ready(gate) => {
                    imitated.apply(&mut holder, gate.heard.as_ref());
                    self.note_tries(provider, external_id, &holder);
                    up.copies.extend(imitated.copy.take());
                    up.gates.push(gate);
                    up.holders.push(holder);
                }
                GateStart::Hold {
                    gate,
                    waiting_for,
                    line,
                    question,
                } => {
                    held.get_or_insert(waiting_for);
                    imitated.apply(&mut holder, gate.heard.as_ref());
                    let line = if waiting_for == WaitingFor::NotYetProven && holder.imitation_busy {
                        self.busy_line(provider, external_id, &mut holder).to_string()
                    } else {
                        line
                    };
                    self.file_hold(
                        provider,
                        external_id,
                        requested_by,
                        origin,
                        waiting_for,
                        vec![holder],
                        &line,
                        None,
                        question,
                        filed,
                    );
                    // The hold keeps the imitation's copy now; the run's own hold of it goes.
                    drop(imitated.copy.take());
                }
            }
        }
        if !up.gates.is_empty() {
            self.gates_up(&track_base_key(provider, external_id), true);
            return Ok(up);
        }
        match held {
            Some(waiting) => Err(waiting),
            None => {
                self.gates_up(&track_base_key(provider, external_id), true);
                Ok(up)
            }
        }
    }

    /// Every gate of the chain whose record Octo made is built again for a holder whose real play
    /// of the song came meanwhile ([`Self::current_heard`]): a rebuild that holds files that
    /// holder under its wait and takes them out of the chain; a ready one takes the old gate's
    /// place, its play held for the run. Ok(true) when a gate was replaced, Err with the first
    /// wait when nobody is left.
    #[allow(clippy::too_many_arguments)] // the chain's facts, its gates and holders, and its holds
    async fn played_meanwhile(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        origin: AcquisitionOrigin,
        (gates, holders): (&mut Vec<HeartGate>, &mut Vec<Holder>),
        run_holds: &mut Vec<Option<HeldWhileRunning>>,
        filed: &mut Vec<(String, String)>,
    ) -> Result<bool, WaitingFor> {
        let Some(builder) = self.extras.gates.clone() else {
            return Ok(false);
        };
        let mut replaced = false;
        let mut held = None;
        let mut index = 0;
        while index < gates.len() {
            let made = gates[index]
                .heard
                .as_ref()
                .is_some_and(|record| record.server_made);
            let at = holders
                .iter()
                .position(|holder| eq_ignore_case(holder.user.trim(), gates[index].user.trim()));
            let real = at
                .and_then(|at| self.current_heard(external_id, &holders[at]))
                .filter(|record| !record.server_made);
            let (true, Some(at), Some(real)) = (made, at, real) else {
                index += 1;
                continue;
            };
            let mut holder = holders[at].clone();
            holder.heard = Some(real);
            info!(
                "{} played {provider}:{external_id} while its chain ran; their gate is built again with that play",
                holder.user
            );
            let HolderGate { start, mut imitated } = builder
                .build_imitating(
                    provider,
                    external_id,
                    &holder,
                    origin,
                    self.lane_wait(provider, external_id),
                    ClipAsk::default(),
                )
                .await;
            self.imitation_over(provider, external_id);
            match start {
                GateStart::Ready(gate) => {
                    imitated.apply(&mut holder, gate.heard.as_ref());
                    self.note_tries(provider, external_id, &holder);
                    run_holds.push(self.hold_while_running(
                        provider,
                        external_id,
                        std::slice::from_ref(&holder),
                        false,
                    ));
                    drop(imitated.copy.take());
                    gates[index] = gate;
                    holders[at] = holder;
                    replaced = true;
                    index += 1;
                }
                GateStart::Hold {
                    gate,
                    waiting_for,
                    line,
                    question,
                } => {
                    held.get_or_insert(waiting_for);
                    imitated.apply(&mut holder, gate.heard.as_ref());
                    self.file_hold(
                        provider,
                        external_id,
                        requested_by,
                        origin,
                        waiting_for,
                        vec![holder],
                        &line,
                        None,
                        question,
                        filed,
                    );
                    gates.remove(index);
                    holders.remove(at);
                }
            }
        }
        match (gates.is_empty(), held) {
            (true, Some(waiting)) => Err(waiting),
            _ => Ok(replaced),
        }
    }

    /// Files `holders` in a hold of this song waiting for `waiting_for`, joining one already
    /// there, with the files a download held (`held`), the labels of those Lidarr brought saved
    /// beside them in the same write; holds its downloads row with `line`; and, for a MusicBrainz
    /// question, asks it again until it answers, which resumes the hold. Nothing for an origin
    /// that never holds so.
    #[allow(clippy::too_many_arguments)] // the song, who holds, what for, and where it went
    fn file_hold(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        origin: AcquisitionOrigin,
        waiting_for: WaitingFor,
        holders: Vec<Holder>,
        line: &str,
        held: Option<&AcquisitionHeld>,
        question: Option<String>,
        filed: &mut Vec<(String, String)>,
    ) {
        // A download that holds because its held files cannot be told waits for their folder, whatever its origin
        // (an import's, a request's or a play's record included): this song's holds on record park until it can be
        // told, then run again. Before both returns below, so no origin is missed.
        let folder_wait = held.is_some_and(AcquisitionHeld::waits_for_folder);
        if folder_wait && let Some(holds) = self.extras.holds.as_ref() {
            holds.park_folder_wait(&track_base_key(provider, external_id));
        }
        // A park that carries held files is filed whatever its origin or wait, so the files are
        // never orphaned and the answer that wakes the wait judges them again. A play never holds,
        // and a folder wait already parked existing holds above.
        let keeps_files = !folder_wait
            && origin != AcquisitionOrigin::Play
            && held.is_some_and(|held| !held.files.is_empty());
        if !keeps_files && !files_hold(origin, waiting_for) {
            return;
        }
        let Some(holds) = self.extras.holds.as_ref() else {
            return;
        };
        // Each holder is filed with what they heard now: a real play wins over Octo's record.
        let holders: Vec<Holder> = holders
            .into_iter()
            .map(|mut holder| {
                holder.heard = self.current_heard(external_id, &holder);
                holder
            })
            .collect();
        let filing = holders.clone();
        let requested_by = requested_by
            .map(str::to_string)
            .or_else(|| holders.first().map(|holder| holder.user.clone()))
            .filter(|user| !user.trim().is_empty());
        let users: Vec<String> = holders
            .iter()
            .map(|holder| holder.user.trim().to_string())
            .collect();
        // A hearted album's track is held as that album's, under the album's row.
        let album_track = if origin == AcquisitionOrigin::AlbumHeart {
            users
                .iter()
                .find_map(|user| self.album_track_of(provider, external_id, user))
        } else {
            None
        };
        let album_line;
        let line = match &album_track {
            Some(_) if waiting_for == WaitingFor::NotYetProven => {
                album_line = tracks_wait_line(1);
                album_line.as_str()
            }
            _ => line,
        };
        let album_key = album_track.as_ref().map(|track| track.album_key.clone());
        let mut record = HeldAcquisition {
            kind: HeldKind::Track,
            provider: provider.to_string(),
            external_id: external_id.to_string(),
            requested_by,
            held_since_utc: Utc::now(),
            origin: Some(origin),
            waiting_for: Some(waiting_for),
            holders,
            album_track,
            // The files, their labels, their origins, refusal progress and the line are written
            // with the hold, in one write.
            held_files: held.map(|held| held.files.clone()).unwrap_or_default(),
            lidarr_files: held.map(|held| held.lidarr.clone()).unwrap_or_default(),
            file_origins: held.map(|held| held.origins.clone()).unwrap_or_default(),
            hold_refusals: held.map_or(0, |held| held.hold_refusals),
            mornye_refused: held.is_some_and(|held| held.mornye_refused),
            line: Some(line.to_string()).filter(|line| !line.trim().is_empty()),
            ..Default::default()
        };
        // A song heart filed in a hearted album's held track keeps its person there by the song,
        // beside any album heart of theirs.
        if record.album_track.is_none()
            && holds
                .get(&record.key())
                .is_some_and(|existing| existing.album_track.is_some())
        {
            for holder in &mut record.holders {
                holder.routes = vec![super::soulseek_hold_store::HoldRoute::Song];
            }
        }
        let kept = holds.hold(record);
        let kept = self.settle_imitations(&kept.key(), &filing).unwrap_or(kept);
        let key = kept.key();
        if folder_wait {
            // Parked again now that this hold is filed, so its files are among those waited on.
            holds.park_folder_wait(&kept.base_key());
        }
        self.hold_copies(&kept);
        if let Some(gates) = &self.extras.gates {
            for user in &users {
                gates.on_filed(&kept, user);
            }
        }
        filed.extend(users.into_iter().map(|user| (user, key.clone())));
        if let Some(tracker) = self.tracker() {
            let owners: Vec<String> = kept.holders.iter().map(|holder| holder.user.clone()).collect();
            tracker.hold_row(provider, external_id, &owners, line, kept.keeps_anyway());
        }
        if let Some((album_provider, album_id)) = album_key.as_deref().and_then(|key| key.split_once(':')) {
            self.album_row(album_provider, album_id);
        }
        info!("Holding {key}: {line}");
        if waiting_for == WaitingFor::MusicBrainz
            && let Some(question) = question
        {
            self.re_ask_for(&key, &question);
        }
        if waiting_for == WaitingFor::Deezer {
            self.deezer_filed(&key);
        }
    }

    /// Asks the MusicBrainz question a hold waits on again until it answers (or MusicBrainz
    /// gives up on it), then resumes the hold.
    fn re_ask_for(&self, key: &str, question: &str) {
        let Some(music_brainz) = self.extras.music_brainz.clone() else {
            return;
        };
        let coordinator = self.me.clone();
        let key = key.to_string();
        music_brainz.re_ask(
            question,
            Box::new(move |ended| {
                debug!("MusicBrainz {ended:?} the question {key} waited on");
                if let Some(coordinator) = coordinator.upgrade() {
                    if ended == crate::services::fingerprint::music_brainz_client::ReAsked::GaveUp {
                        coordinator.resume_after_gave_up(&key);
                    } else {
                        coordinator.resume_held(&key);
                    }
                }
            }),
        );
    }

    /// MusicBrainz gave up on the question a hold waited on: the hold runs again (or once more,
    /// when it runs now), and the last pass of that run says on the song's row that MusicBrainz
    /// could not answer for it when the heart ended with nothing.
    fn resume_after_gave_up(self: &Arc<Self>, key: &str) {
        let Some(record) = self.extras.holds.as_ref().and_then(|holds| holds.get(key)) else {
            return;
        };
        self.gave_up
            .lock()
            .insert(key.to_string(), (record.provider, record.external_id));
        self.resume_held(key);
    }

    /// The claimed run of the hold `key` ended its last pass: when MusicBrainz gave up on the
    /// question it waited on, its song's row says so if the heart ended with nothing (the hold is
    /// over and nothing of the song is held any more; a row whose file landed keeps its line).
    fn tell_gave_up(&self, key: &str) {
        let Some((provider, external_id)) = self.gave_up.lock().remove(key) else {
            return;
        };
        let holds = self.extras.holds.as_ref();
        let waits = holds
            .and_then(|holds| holds.get(key))
            .is_some_and(|record| record.waiting_for.is_some());
        let song = track_base_key(&provider, &external_id);
        let held = holds.is_some_and(|holds| !holds.records_for(&song).is_empty());
        if !waits
            && !held
            && let Some(tracker) = self.tracker()
        {
            // A row left looking for a source ends for the people nothing fetches for; one that
            // already failed says why instead.
            match tracker.state_of(&provider, &external_id) {
                Some(AcquisitionState::Queued | AcquisitionState::Searching) => {
                    self.fail_unheld_row(&provider, &external_id, MUSIC_BRAINZ_GAVE_UP);
                }
                Some(AcquisitionState::Failed) => {
                    tracker.ended_with_nothing(&provider, &external_id, MUSIC_BRAINZ_GAVE_UP);
                }
                _ => {}
            }
        }
    }

    /// The download held instead of landing: the holders it holds for are filed under its wait
    /// with its files.
    fn hold_downloaded(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        origin: AcquisitionOrigin,
        holders: &[Holder],
        held: &AcquisitionHeld,
        filed: &mut Vec<(String, String)>,
    ) -> TrackOutcome {
        let holding: Vec<Holder> = holders
            .iter()
            .filter(|holder| {
                held.users.is_empty()
                    || held
                        .users
                        .iter()
                        .any(|user| eq_ignore_case(user.trim(), holder.user.trim()))
            })
            .cloned()
            .collect();
        self.file_hold(
            provider,
            external_id,
            requested_by,
            origin,
            held.waiting_for,
            holding,
            &held.line,
            Some(held),
            None,
            filed,
        );
        TrackOutcome::Held(held.waiting_for)
    }

    /// A file landed: what it is for each holder, by their own gate's verdict. A holder whose gate
    /// passed it has it; one whose gate holds is filed under that wait; one whose gate did not pass
    /// it, or never judged it (a download already running that they joined), never counts it as
    /// theirs, and stays where they were when this runs a hold again. Holders with no gate at all
    /// (`gated` false: the shipped checks ran for them) have it, as before.
    #[allow(clippy::too_many_arguments)] // the song, who held it, the verdicts and where they went
    fn landed_for(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        origin: AcquisitionOrigin,
        (holders, gated): (&[Holder], bool),
        ledger: &super::GateLedger,
        path: String,
        filed: &mut Vec<(String, String)>,
    ) -> TrackOutcome {
        if holders.is_empty() || (!gated && ledger.is_empty()) {
            return TrackOutcome::Landed(path);
        }
        self.after_proofs(origin, (provider, external_id), holders, ledger);
        let mut landed = false;
        let mut held = None;
        let mut why = None;
        for holder in holders {
            match ledger.outcome_for(&holder.user, origin) {
                Some(super::GateOutcome::Accepted) => landed = true,
                Some(super::GateOutcome::Held(waiting)) => {
                    held.get_or_insert(waiting);
                    self.file_hold(
                        provider,
                        external_id,
                        requested_by,
                        origin,
                        waiting,
                        vec![holder.clone()],
                        waiting_line_for(waiting, made_by_octo(holder)),
                        None,
                        None,
                        filed,
                    );
                }
                outcome => {
                    let reason = match outcome {
                        Some(super::GateOutcome::NotAccepted(reason)) => reason,
                        _ => "Their own check never judged the copy that landed".to_string(),
                    };
                    info!(
                        "{provider}:{external_id} landed, and is not what {} heard: {reason}",
                        holder.user
                    );
                    filed.push((holder.user.trim().to_string(), STAYS.to_string()));
                    why.get_or_insert(reason);
                }
            }
        }
        match (landed, held, why) {
            (true, _, _) => TrackOutcome::Landed(path),
            (false, Some(waiting), _) => TrackOutcome::Held(waiting),
            (false, None, why) => TrackOutcome::Failed(why.unwrap_or_default()),
        }
    }

    /// A file another acquisition landed, which these holders joined and their own gates never
    /// judged: each such holder's gate judges it now, as a joiner's gate judges a landed file, and
    /// what they say is the chain's outcome when someone here has it or holds for it. A file one of
    /// them passes is linked into their library (`target`), as the worker links a joiner whose gate
    /// passed it. None when nobody was left unjudged, nothing could judge it, or it is nobody's
    /// here.
    #[allow(clippy::too_many_arguments)] // landed_for's facts and the gates that judge the file
    async fn judged_as_joiners(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        (origin, target): (AcquisitionOrigin, &AcquisitionTarget),
        (holders, gates): (&[Holder], &[HeartGate]),
        ledger: &super::GateLedger,
        path: &str,
        filed: &mut Vec<(String, String)>,
    ) -> Option<TrackOutcome> {
        let builder = self.extras.gates.clone()?;
        let mut unjudged: Vec<HeartGate> = gates
            .iter()
            .filter(|gate| {
                holders
                    .iter()
                    .any(|holder| eq_ignore_case(holder.user.trim(), gate.user.trim()))
                    && ledger.outcome_for(&gate.user, origin).is_none()
            })
            .cloned()
            .collect();
        if unjudged.is_empty() {
            return None;
        }
        builder.settle_expectations(external_id, &mut unjudged).await;
        let acquisition = super::acquisition_key(provider, external_id, false);
        let verdicts = builder
            .judge_landed(path, LabelSource::TheFile, &acquisition, &unjudged)
            .await;
        if verdicts.len() != unjudged.len() {
            return None;
        }
        for (gate, verdict) in unjudged.iter().zip(&verdicts) {
            info!(
                "{provider}:{external_id} landed for someone else; {}'s own gate says {verdict:?}",
                gate.user
            );
            crate::services::soulseek::soulseek_download_service::record_joiner(ledger, gate, verdict);
        }
        let mut path = path.to_string();
        if verdicts
            .iter()
            .any(|verdict| matches!(verdict, GateVerdict::Accept { .. }))
        {
            path = self.credit_landed(provider, external_id, &path, target).await;
        }
        match self.landed_for(
            provider,
            external_id,
            requested_by,
            origin,
            (holders, true),
            ledger,
            path,
            filed,
        ) {
            TrackOutcome::Failed(_) => None,
            outcome => Some(outcome),
        }
    }

    /// The song chain for these holders: their gates first, then the sources in order, every
    /// file judged with every ready gate. `held` is what a resumed hold held, with the labels of
    /// the files Lidarr brought: the first direct source checks them before it fetches anything.
    /// `filed` says which holders were filed under which hold.
    #[allow(clippy::too_many_arguments)] // the chain's facts, who holds it and where they went
    async fn track_chain_unlocked(
        &self,
        unlocked: &mut Unlocked,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        target: &AcquisitionTarget,
        origin: AcquisitionOrigin,
        holders: Vec<Holder>,
        lidarr: bool,
        mut held: HeldFiles,
        filed: &mut Vec<(String, String)>,
        stops: bool,
        restart: ChainRestart,
        mut reentry: Option<Reentry>,
        mut heart_run: Option<HeartRun>,
        allow_catalog_fallback: bool,
    ) -> anyhow::Result<TrackOutcome> {
        // What each person heard is kept for as long as the chain runs, from before their gate is
        // built: no sweep takes the copy or the sample its checks compare with.
        let _heard = self.hold_while_running(provider, external_id, &holders, false);
        let _running = self.note_song_chain(Some(provider), external_id, requested_by, &holders, origin);
        let scope = match target {
            AcquisitionTarget::Shared => LibraryScope::Shared,
            AcquisitionTarget::Member(user) => LibraryScope::Viewer(user.clone()),
        };
        let target_set = match target {
            AcquisitionTarget::Shared => TargetSet::music_root(),
            AcquisitionTarget::Member(_) => TargetSet::both(),
        };
        let chain_started_utc = held_since_utc.unwrap_or_else(|| {
            self.extras
                .soulseek
                .as_ref()
                .map_or_else(Utc::now, |link| link.utc_now())
        });
        let person_name = requested_by.map(str::trim).unwrap_or_default();
        let initial_kept_arrival = reentry.map_or(0, |r| r.kept);
        let make_parked_record = |lidarr_checked: bool, wait: RequestWait| ParkedRequestRecord {
            provider: provider.to_string(),
            external_id: external_id.to_string(),
            person: person_name.to_string(),
            origin,
            target: StoredAcquisitionTarget::from(target),
            flac_only: false,
            targets: Some(target_set.iter().collect()),
            kept_arrival: initial_kept_arrival,
            held_since_utc: chain_started_utc,
            lidarr_checked,
            wait,
            picked_copy: None,
            gates: Vec::new(),
        };
        if *target == AcquisitionTarget::Shared
            && held.files.is_empty()
            && held.lidarr.is_empty()
            && self
                .lidarr
                .joins_kept_album(provider, external_id, requested_by, origin)
        {
            info!("{provider}:{external_id} is on an album Lidarr already gets and keeps; it comes with it");
            return Ok(TrackOutcome::HandedToLidarr);
        }
        // A heart's owned copy counts only when its own gate proves it is the version heard, so
        // its gate is built first; every other acquisition counts it as before.
        let judged = self.extras.gates.is_some()
            && matches!(origin, AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart);
        if !judged
            && self
                .already_yours(provider, external_id, requested_by, &scope)
                .await
        {
            return Ok(TrackOutcome::AlreadyThere);
        }
        let GatesUp {
            mut gates,
            holders: up_holders,
            copies,
        } = match self
            .gate_up(
                provider,
                external_id,
                requested_by,
                origin,
                &holders,
                filed,
                allow_catalog_fallback,
            )
            .await
        {
            Ok(up) => up,
            Err(waiting) => return Ok(TrackOutcome::Held(waiting)),
        };
        // What the gates' own imitations made is held for the run as what was heard is; each
        // imitation's own hold on its copy then goes.
        let made: Vec<Holder> = up_holders
            .iter()
            .filter(|holder| made_by_octo(holder))
            .cloned()
            .collect();
        let mut run_holds = vec![self.hold_while_running(provider, external_id, &made, false)];
        drop(copies);
        // A heart's or a play's holders count a file only by their own gate's verdict; every other
        // origin's file, kept by the shipped checks, is everyone's who asked.
        let gated = !gates.is_empty()
            && matches!(
                origin,
                AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart | AcquisitionOrigin::Play
            );
        let mut beside_owned = false;
        let owned = if judged {
            self.owned_copy(provider, external_id, &scope).await
        } else {
            None
        };
        // R's names in another script than the song's find a library copy by R's ids that the
        // song's own words never found.
        let owned = match owned {
            Some(found) => Some(found),
            None => {
                self.owned_in_another_script(provider, external_id, &scope, origin, &gates)
                    .await
            }
        };
        if let Some((song, copy)) = owned {
            // An import's or a request's copy is everyone's who asked, as the first check counts it.
            if !judged {
                self.keep_owned(provider, external_id, requested_by, &song, &copy);
                return Ok(TrackOutcome::AlreadyThere);
            }
            let mut proven = false;
            if let Some(builder) = &self.extras.gates {
                // Each gate's expectation is worked out before the owned copy is judged by it.
                let mut gates = gates.to_vec();
                builder.settle_expectations(external_id, &mut gates).await;
                if builder.owns_pinned_track(provider, external_id) {
                    proven = true;
                } else {
                    for gate in &gates {
                        if builder.owned_passes(&copy.absolute_path, gate).await {
                            proven = true;
                            break;
                        }
                    }
                }
            }
            if proven {
                self.keep_owned(provider, external_id, requested_by, &song, &copy);
                return Ok(TrackOutcome::AlreadyThere);
            }
            // Nobody can prove the owned copy is the version heard: it is left as it is, never
            // counted as the heart's, and the chain runs.
            info!(
                "{provider}:{external_id} has a copy in the library ({}) nothing proves is the version heard; it is left alone",
                copy.absolute_path
            );
            beside_owned = true;
        }
        // Holders whose gate holds are filed already; the chain runs for the others, each with
        // what their gate's imitation left on them.
        let mut holders: Vec<Holder> = up_holders;
        // One heard-master round per person for this pass of the chain: one copy of what they
        // heard serves every candidate the pass judges.
        let mut _rounds = self.extras.gates.as_ref().map(|builder| {
            builder.open_rounds(&super::acquisition_key(provider, external_id, false), &gates)
        });
        // A song fetched ahead is kept at once: no outage hold, no Lidarr hand-off. The download
        // takes the file from the folder instead of a transfer. With gates, only when someone
        // heard that very copy: any other copy is judged when a source of the chain reaches it.
        let ahead_copy = super::acquisition_key(provider, external_id, false);
        let heard_ahead = gates.is_empty() || gates.iter().any(|gate| {
            matches!(
                gate.heard.as_ref().map(|heard| &heard.source),
                Some(octo_core::fingerprint::heart_gate::HeardSource::Copy { key, .. }) if *key == ahead_copy
            )
        });
        if heard_ahead
            && self
                .extras
                .ahead
                .as_ref()
                .is_some_and(|ahead| ahead.has(provider, external_id))
        {
            info!("{provider}:{external_id} was downloaded ahead; keeping that copy");
            if restart == ChainRestart::GateList
                && let Some(store) = self.direct_queue.parked_store()
            {
                store.arm_request(make_parked_record(true, RequestWait::Request));
            }
            let step_reentry = reentry.take();
            let (completion, attached) = self.enqueue_chain_step(
                origin,
                gates.clone(),
                std::mem::take(&mut held),
                target,
                provider,
                external_id,
                Some(DownloadSource::Soulseek),
                true,
                requested_by,
                step_reentry,
                heart_run.take(),
                None,
            );
            heart_run = attached;
            let song_queue_key = super::acquisition_key(provider, external_id, false);
            if restart == ChainRestart::GateList
                && (matches!(completion.level(), CompletionLevel::Parked { .. })
                    || self.direct_queue.is_key_parked(&song_queue_key))
                && let Some(store) = self.direct_queue.parked_store()
            {
                let people: Vec<String> = (!person_name.is_empty())
                    .then(|| person_name.to_string())
                    .into_iter()
                    .collect();
                if store.commit_armed_for_request(
                    provider,
                    external_id,
                    &people,
                    target_set,
                    initial_kept_arrival,
                ) > 0
                {
                    store.flush_now().await;
                }
            }
            let taken_sig = stops
                .then(|| self.take_back_signal_for(provider, external_id, requested_by))
                .flatten();
            let outcome = match self
                .wait_completion_unlocked(unlocked, &completion, taken_sig)
                .await
            {
                ChainWait::Outcome(outcome) => outcome,
                ChainWait::TakenBack => return Ok(TrackOutcome::TakenBack),
                ChainWait::Cancelled => return Err(anyhow::Error::new(GateCancelled::new())),
            };
            if heart_run.is_none() && !person_name.is_empty() {
                heart_run = completion.take_returned_run(person_name);
            }
            let _ = &heart_run;
            return match outcome {
                Ok(path) => Ok(self.landed_for(
                    provider,
                    external_id,
                    requested_by,
                    origin,
                    (&holders, gated),
                    completion.ledger(),
                    path,
                    filed,
                )),
                Err(failure) => {
                    if is_gate_cancelled(&failure) {
                        return Err(anyhow::Error::new(GateCancelled::new()));
                    }
                    if failure.downcast_ref::<QueueTakenBack>().is_some()
                        || failure.downcast_ref::<QueueCancelled>().is_some()
                    {
                        return Ok(TrackOutcome::TakenBack);
                    }
                    if let Some(msg) = fatal_storage_message(&failure) {
                        warn!("Keeping ahead track {provider}:{external_id} hit storage failure: {failure}");
                        self.fail_song_wants(
                            provider,
                            external_id,
                            &chain_people(requested_by, &holders),
                            &msg,
                        );
                        return Ok(TrackOutcome::Failed(msg));
                    }
                    if let Some(held) = failure.downcast_ref::<AcquisitionHeld>() {
                        return Ok(self.hold_downloaded(
                            provider,
                            external_id,
                            requested_by,
                            origin,
                            &holders,
                            held,
                            filed,
                        ));
                    }
                    self.fail_song_wants(
                        provider,
                        external_id,
                        &chain_people(requested_by, &holders),
                        &failure.to_string(),
                    );
                    Ok(TrackOutcome::Failed(failure.to_string()))
                }
            };
        }
        let steps: Vec<HeartDownloadSource> = self
            .enabled_steps(false)
            .into_iter()
            .filter(|step| {
                *step != HeartDownloadSource::Lidarr || (lidarr && *target == AcquisitionTarget::Shared)
            })
            .collect();
        let members = self.lossless_members(&steps);
        // Shared across every source step of this chain so held-file refusals incremented inside
        // an earlier step survive fallback to a later step.
        let chain_progress = super::HeldProgress::new(
            held.hold_refusals.max(held.progress.hold_refusals()),
            held.mornye_refused || held.progress.mornye_refused(),
        );
        held.progress = chain_progress.clone();
        // A file one of these gates could not tell apart from another version was passed over.
        let mut undecided = false;
        let mut lidarr_checked = !lidarr;
        for (index, &step) in steps.iter().enumerate() {
            let is_last = index == steps.len() - 1;
            if (stops && self.taken_back(provider, external_id, requested_by))
                || self
                    .tracker()
                    .is_some_and(|tracker| tracker.was_cancelled(provider, external_id))
            {
                return Ok(TrackOutcome::TakenBack);
            }
            // A real play of the song that came while the chain ran wins over Octo's imitation:
            // those gates are built again with it, from this step on.
            match self
                .played_meanwhile(
                    provider,
                    external_id,
                    requested_by,
                    origin,
                    (&mut gates, &mut holders),
                    &mut run_holds,
                    filed,
                )
                .await
            {
                Ok(true) => {
                    _rounds = self.extras.gates.as_ref().map(|builder| {
                        builder.open_rounds(&super::acquisition_key(provider, external_id, false), &gates)
                    });
                }
                Ok(false) => {}
                Err(waiting) => return Ok(TrackOutcome::Held(waiting)),
            }
            // One entry for the whole chain. The first direct source is still waiting for the
            // worker; every later source, and Lidarr, starts over by looking.
            if let Some(tracker) = self.tracker() {
                let note = (index > 0).then(|| {
                    format!(
                        "{} couldn't get it, trying {}",
                        source_name(steps[index - 1]),
                        source_name(step)
                    )
                });
                tracker.stage(
                    provider,
                    external_id,
                    if index == 0 && step != HeartDownloadSource::Lidarr {
                        AcquisitionState::Queued
                    } else {
                        AcquisitionState::Searching
                    },
                    Some(source_name(step)),
                    note.as_deref(),
                );
            }
            if step == HeartDownloadSource::Lidarr {
                // Before handing off to Lidarr, wait for the music folder holding no lock.
                if let Some(parts) = self.direct_queue.gate_parts() {
                    let mut cancel = GateCancel::none();
                    if stops && let Some(sig) = self.take_back_signal_for(provider, external_id, requested_by)
                    {
                        cancel = cancel.with_taken_back(sig);
                    }
                    match parts.gate.check_now(unlocked, Target::MusicRoot, &cancel).await {
                        Ok(CheckAnswer::Pass(_) | CheckAnswer::NoGuard(_)) => {}
                        Ok(CheckAnswer::Wait(wait)) => {
                            drop(wait);
                            if restart == ChainRestart::GateList
                                && let Some(store) = self.direct_queue.parked_store()
                            {
                                let generation =
                                    store.upsert_request(make_parked_record(false, RequestWait::Lidarr));
                                store.flush_through(generation).await;
                            }
                            match parts
                                .gate
                                .await_free(unlocked, TargetSet::music_root(), &cancel)
                                .await
                            {
                                Ok(_) => {}
                                Err(CheckAbort::Cancelled) => {
                                    return Err(anyhow::Error::new(GateCancelled::new()));
                                }
                                Err(CheckAbort::TakenBack) => return Ok(TrackOutcome::TakenBack),
                            }
                        }
                        Err(CheckAbort::Cancelled) => {
                            return Err(anyhow::Error::new(GateCancelled::new()));
                        }
                        Err(CheckAbort::TakenBack) => return Ok(TrackOutcome::TakenBack),
                    }
                }
                if stops && self.taken_back(provider, external_id, requested_by) {
                    return Ok(TrackOutcome::TakenBack);
                }
                if self.lidarr.keeps_albums() && origin != AcquisitionOrigin::Replacement {
                    if self
                        .lidarr
                        .hand_over_song(provider, external_id, requested_by, origin, is_last)
                        .await
                    {
                        if stops && self.taken_back(provider, external_id, requested_by) {
                            self.lidarr
                                .unhearted(provider, external_id, requested_by.unwrap_or_default());
                            return Ok(TrackOutcome::TakenBack);
                        }
                        return Ok(TrackOutcome::HandedToLidarr);
                    }
                    lidarr_checked = true;
                    continue;
                }
                // A Lidarr that fails ends the chain with its error, as its exception did.
                if self
                    .lidarr
                    .try_acquire_track(provider, external_id, is_last, requested_by, origin, &gates)
                    .await?
                {
                    return Ok(TrackOutcome::HandedToLidarr);
                }
                lidarr_checked = true;
                // Lidarr's file of the song waits in the one hold path for what its gate needs:
                // the chain stops here and the hold resumes it, as for any source's held file.
                if let Some(held) = self.lidarr.held_file(provider, external_id) {
                    let held =
                        held.with_progress(chain_progress.hold_refusals(), chain_progress.mornye_refused());
                    return Ok(self.hold_downloaded(
                        provider,
                        external_id,
                        requested_by,
                        origin,
                        &holders,
                        &held,
                        filed,
                    ));
                }
                // Lidarr last, and its walk got no answer or its indexers are failing: a heart
                // holds until that changes, an import goes back on its trickle.
                if is_last && let Some(busy) = self.lidarr.waits_on(provider, external_id) {
                    let (waiting_for, question) = match busy {
                        LidarrWaits::Answer(HeartBusy::MusicBrainz(question)) => {
                            (WaitingFor::MusicBrainz, Some(question))
                        }
                        LidarrWaits::Answer(HeartBusy::Deezer) => (WaitingFor::Deezer, None),
                        LidarrWaits::Indexers => (WaitingFor::LidarrIndexers, None),
                    };
                    if files_hold(origin, waiting_for) {
                        self.file_hold(
                            provider,
                            external_id,
                            requested_by,
                            origin,
                            waiting_for,
                            holders.clone(),
                            waiting_line(waiting_for),
                            None,
                            question,
                            filed,
                        );
                        return Ok(TrackOutcome::Held(waiting_for));
                    }
                    if origin == AcquisitionOrigin::Import && trickle_waits(waiting_for) {
                        return Ok(TrackOutcome::Held(waiting_for));
                    }
                }
                continue;
            }

            // Soulseek waits out an outage, before the step and again when slskd lost its login
            // partway through it. Every other source, and Soulseek once the wait is over, goes on
            // exactly as before.
            let wait_until = self.soulseek_deadline(&steps, index, Some(chain_started_utc));
            // A file another acquisition landed, which joined this one, that none of these
            // holders' own gates passed: the step runs once more as their own.
            let mut ran_as_joiner = false;
            let failure = loop {
                self.hold_for_soulseek(
                    HeldKind::Track,
                    provider,
                    external_id,
                    requested_by,
                    wait_until,
                    origin,
                )
                .await;
                if stops && self.taken_back(provider, external_id, requested_by) {
                    return Ok(TrackOutcome::TakenBack);
                }
                if restart == ChainRestart::GateList
                    && let Some(store) = self.direct_queue.parked_store()
                {
                    let rec = make_parked_record(lidarr_checked, RequestWait::Request);
                    if store.has_request_record(&rec.key()) {
                        // A chain that already wrote its record at a Lidarr wait updates that same
                        // single record in place as it moves on to direct sources.
                        let generation = store.upsert_request(rec);
                        store.flush_through(generation).await;
                    } else {
                        store.arm_request(rec);
                    }
                }
                let step_reentry = reentry.take();
                let mut step_held = std::mem::take(&mut held);
                step_held.hold_refusals = step_held.hold_refusals.max(chain_progress.hold_refusals());
                step_held.mornye_refused |= chain_progress.mornye_refused();
                step_held.progress = chain_progress.clone();
                let (completion, attached) = self.enqueue_chain_step(
                    origin,
                    gates.clone(),
                    step_held,
                    target,
                    provider,
                    external_id,
                    Some(to_direct_source(step)),
                    is_last,
                    requested_by,
                    step_reentry,
                    heart_run.take(),
                    members[index],
                );
                heart_run = attached;
                let song_queue_key = super::acquisition_key(provider, external_id, false);
                if restart == ChainRestart::GateList
                    && (matches!(completion.level(), CompletionLevel::Parked { .. })
                        || self.direct_queue.is_key_parked(&song_queue_key))
                    && let Some(store) = self.direct_queue.parked_store()
                {
                    let people: Vec<String> = (!person_name.is_empty())
                        .then(|| person_name.to_string())
                        .into_iter()
                        .collect();
                    if store.commit_armed_for_request(
                        provider,
                        external_id,
                        &people,
                        target_set,
                        initial_kept_arrival,
                    ) > 0
                    {
                        store.flush_now().await;
                    }
                }
                let taken_sig = stops
                    .then(|| self.take_back_signal_for(provider, external_id, requested_by))
                    .flatten();
                let outcome = match self
                    .wait_completion_unlocked(unlocked, &completion, taken_sig)
                    .await
                {
                    ChainWait::Outcome(outcome) => outcome,
                    ChainWait::TakenBack => {
                        if heart_run.is_none() && !person_name.is_empty() {
                            completion.release_waiter_run(person_name);
                        }
                        return Ok(TrackOutcome::TakenBack);
                    }
                    ChainWait::Cancelled => {
                        if heart_run.is_none() && !person_name.is_empty() {
                            completion.release_waiter_run(person_name);
                        }
                        return Err(anyhow::Error::new(GateCancelled::new()));
                    }
                };
                // Reclaim the HeartRun handed back by the finished request before deciding whether
                // to move to the next source.
                if heart_run.is_none() && !person_name.is_empty() {
                    heart_run = completion.take_returned_run(person_name);
                }
                match outcome {
                    Ok(path) => {
                        let noted = filed.len();
                        match self.landed_for(
                            provider,
                            external_id,
                            requested_by,
                            origin,
                            (&holders, gated),
                            completion.ledger(),
                            path.clone(),
                            filed,
                        ) {
                            // Nobody here has it: their own gates go on down their own chain.
                            TrackOutcome::Failed(why) => {
                                filed.truncate(noted);
                                // A file another acquisition landed that nobody here judged is
                                // judged by their own gates first: one that passes it is theirs,
                                // and nothing is fetched again.
                                if let Some(outcome) = self
                                    .judged_as_joiners(
                                        provider,
                                        external_id,
                                        requested_by,
                                        (origin, target),
                                        (&holders, &gates),
                                        completion.ledger(),
                                        &path,
                                        filed,
                                    )
                                    .await
                                {
                                    return Ok(outcome);
                                }
                                filed.truncate(noted);
                                if !ran_as_joiner {
                                    ran_as_joiner = true;
                                    info!(
                                        "{provider}:{external_id} landed for someone else; its own heart goes on with {}",
                                        source_name(step)
                                    );
                                    continue;
                                }
                                break Arc::new(anyhow::anyhow!(why));
                            }
                            outcome => return Ok(outcome),
                        }
                    }
                    Err(failure) => {
                        if is_gate_cancelled(&failure) {
                            return Err(anyhow::Error::new(GateCancelled::new()));
                        }
                        if failure.downcast_ref::<QueueTakenBack>().is_some()
                            || failure.downcast_ref::<QueueCancelled>().is_some()
                        {
                            return Ok(TrackOutcome::TakenBack);
                        }
                        if let Some(msg) = fatal_storage_message(&failure) {
                            warn!(
                                "Heart source {} hit storage failure for track {provider}:{external_id}: {failure}",
                                source_enum_name(step)
                            );
                            let people = chain_people(requested_by, &holders);
                            self.fail_song_wants(provider, external_id, &people, &msg);
                            return Ok(TrackOutcome::Failed(msg));
                        }
                        undecided |= holders.iter().any(|holder| {
                            completion.ledger().outcome_for(&holder.user, origin)
                                == Some(super::GateOutcome::Undecided)
                        });
                        // Held in the one hold path: the chain stops here and the hold resumes it.
                        if let Some(held) = failure.downcast_ref::<AcquisitionHeld>() {
                            return Ok(self.hold_downloaded(
                                provider,
                                external_id,
                                requested_by,
                                origin,
                                &holders,
                                held,
                                filed,
                            ));
                        }
                        // Terminal refusal cap reached across hold resumes: stop trying further
                        // sources immediately and end cleanly through `nothing_proven_unlocked`.
                        if failure.downcast_ref::<super::HoldRefusalLimit>().is_some() {
                            let ended = ChainEnd {
                                holders: &holders,
                                gates: &gates,
                                undecided,
                                beside_owned,
                                steps: &steps,
                                reason: failure.to_string(),
                            };
                            return self
                                .nothing_proven_unlocked(
                                    unlocked,
                                    provider,
                                    external_id,
                                    requested_by,
                                    origin,
                                    target,
                                    ended,
                                    filed,
                                    restart,
                                )
                                .await;
                        }
                        if !self.soulseek_dropped(wait_until).await {
                            break failure;
                        }
                        info!(
                            "Soulseek lost its connection while getting {provider}:{external_id}; waiting for it rather than moving on"
                        );
                    }
                }
            };

            // A muted mid-chain failure must still leave a trace, or a track that
            // silently fell through every source is undiagnosable from the logs.
            warn!(
                "Heart source {} failed for track {provider}:{external_id}: {failure}",
                source_enum_name(step)
            );
            if is_last {
                let ended = ChainEnd {
                    holders: &holders,
                    gates: &gates,
                    undecided,
                    beside_owned,
                    steps: &steps,
                    reason: failure.to_string(),
                };
                if stops
                    && origin == AcquisitionOrigin::Heart
                    && self.taken_back(provider, external_id, requested_by)
                {
                    return Ok(TrackOutcome::TakenBack);
                }
                return self
                    .nothing_proven_unlocked(
                        unlocked,
                        provider,
                        external_id,
                        requested_by,
                        origin,
                        target,
                        ended,
                        filed,
                        restart,
                    )
                    .await;
            }
            // The next enabled source owns the fallback.
        }
        // Only reached when the last source was Lidarr and it said no. It records its own
        // reason first; this is the fallback when it could not.
        const NO_SOURCE: &str = "No download source could get this song.";
        let ended = ChainEnd {
            holders: &holders,
            gates: &gates,
            undecided,
            beside_owned,
            steps: &steps,
            reason: NO_SOURCE.to_string(),
        };
        if stops && origin == AcquisitionOrigin::Heart && self.taken_back(provider, external_id, requested_by)
        {
            return Ok(TrackOutcome::TakenBack);
        }
        self.nothing_proven_unlocked(
            unlocked,
            provider,
            external_id,
            requested_by,
            origin,
            target,
            ended,
            filed,
            restart,
        )
        .await
    }

    /// Enqueues one direct source step of a chain, routing through `enqueue_reentered_request`
    /// when `reentry` is `Some` and handing `heart_run` to the queued request.
    #[allow(clippy::too_many_arguments)]
    fn enqueue_chain_step(
        &self,
        origin: AcquisitionOrigin,
        gates: Vec<HeartGate>,
        held: HeldFiles,
        target: &AcquisitionTarget,
        provider: &str,
        external_id: &str,
        source_override: Option<DownloadSource>,
        notify_on_failure: bool,
        requested_by: Option<&str>,
        reentry: Option<Reentry>,
        heart_run: Option<HeartRun>,
        lossless_member: Option<LosslessMember>,
    ) -> (Completion, Option<HeartRun>) {
        if let Some(Reentry { kept }) = reentry {
            let request = AcquisitionRequest::new(
                provider,
                external_id,
                true,
                false,
                true,
                source_override,
                notify_on_failure,
                None,
            )
            .with_origin(origin)
            .with_lossless_member(lossless_member);
            request.set_arrival_number(kept);
            let request = Arc::new(request);
            request.add_requester(requested_by);
            if let Some(user) = requested_by.map(str::trim).filter(|u| !u.is_empty()) {
                request.record_non_play_asker(user);
            }
            request.add_target(target);
            for gate in gates {
                request.add_gate(gate);
            }
            request.add_held(&held);
            let leftover_run = match (requested_by.map(str::trim).filter(|u| !u.is_empty()), heart_run) {
                (Some(user), Some(run)) => {
                    request.attach_heart_run(user, run);
                    None
                }
                (_, run) => run,
            };
            let completion = self.direct_queue.enqueue_reentered_request(request, kept);
            return (completion, leftover_run);
        }
        let completion = self.direct_queue.enqueue_with_member(
            None,
            false,
            Some(origin),
            gates,
            held,
            target,
            false,
            provider,
            external_id,
            true,
            false,
            true,
            source_override,
            notify_on_failure,
            requested_by,
            false,
            None,
            None,
            lossless_member,
        );
        let leftover_run = match (requested_by.map(str::trim).filter(|u| !u.is_empty()), heart_run) {
            (Some(user), Some(run)) => {
                self.direct_queue
                    .attach_heart_run_to(provider, external_id, &completion, user, run)
            }
            (_, run) => run,
        };
        (completion, leftover_run)
    }

    /// Every source of a heart's chain ran and none brought a file its gates passed. A heart that
    /// was never played holds until a play records what the person hears, and so does one whose
    /// stream stood in with another song. One that heard the song keeps the heard audio itself:
    /// the whole copy of the very stream that played, kept as heard, with the line that says so
    /// and on the path that keeps looking for a copy it can prove. Only when even the heard audio
    /// cannot be had does it end, with the plain line. Every other origin fails as before.
    #[allow(clippy::too_many_arguments)] // the song, who asked, why and how the chain ended
    async fn nothing_proven_unlocked(
        &self,
        unlocked: &mut Unlocked,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        origin: AcquisitionOrigin,
        target: &AcquisitionTarget,
        ended: ChainEnd<'_>,
        filed: &mut Vec<(String, String)>,
        restart: ChainRestart,
    ) -> anyhow::Result<TrackOutcome> {
        let people = chain_people(requested_by, ended.holders);
        let fail = |line: &str| {
            self.fail_song_wants(provider, external_id, &people, line);
            TrackOutcome::Failed(line.to_string())
        };
        let hearts = matches!(origin, AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart);
        // A hearted album's track no source brought a file of is not held: nothing waits for it.
        let album_track = origin == AcquisitionOrigin::AlbumHeart
            && ended
                .gates
                .iter()
                .any(|gate| self.album_track_of(provider, external_id, &gate.user).is_some());
        if !hearts || ended.gates.is_empty() || album_track {
            return Ok(fail(&ended.reason));
        }
        let holder_of = |gate: &HeartGate| {
            ended
                .holders
                .iter()
                .find(|holder| eq_ignore_case(holder.user.trim(), gate.user.trim()))
                .cloned()
                .unwrap_or_else(|| Holder {
                    user: gate.user.clone(),
                    heard: gate.heard.clone(),
                    ..Default::default()
                })
        };
        let mut held = None;
        let mut keeping: Vec<HeartGate> = Vec::new();
        for gate in ended.gates {
            let mut holder = holder_of(gate);
            let line = match gate.reading {
                HeardReading::NotHeard if holder.imitation_busy => {
                    self.busy_line(provider, external_id, &mut holder)
                }
                HeardReading::NotHeard => {
                    holder.unproven_tries = holder.unproven_tries.saturating_add(1);
                    NEVER_PLAYED
                }
                HeardReading::AnotherSong => {
                    holder.unproven_tries = holder.unproven_tries.saturating_add(1);
                    ANOTHER_SONG_PLAYED
                }
                _ => {
                    if gate.heard.is_some() {
                        keeping.push(gate.clone());
                    }
                    continue;
                }
            };
            held.get_or_insert(WaitingFor::NotYetProven);
            self.file_hold(
                provider,
                external_id,
                requested_by,
                origin,
                WaitingFor::NotYetProven,
                vec![holder],
                line,
                None,
                None,
                filed,
            );
        }
        // A real play that came while the chain ran wins over the version Octo plays: that
        // person's heart runs again with it, rather than keeping Octo's imitation.
        let mut still: Vec<HeartGate> = Vec::new();
        let mut again = false;
        for gate in keeping {
            let mut holder = holder_of(&gate);
            let played = made_by_octo(&holder)
                && self
                    .current_heard(external_id, &holder)
                    .is_some_and(|record| !record.server_made);
            if !played {
                still.push(gate);
                continue;
            }
            info!(
                "{} played {provider}:{external_id} before Octo kept its own version; their heart runs again with that play",
                holder.user
            );
            holder.heard = None;
            held.get_or_insert(WaitingFor::NotYetProven);
            self.file_hold(
                provider,
                external_id,
                requested_by,
                origin,
                WaitingFor::NotYetProven,
                vec![holder],
                waiting_line(WaitingFor::NotYetProven),
                None,
                None,
                filed,
            );
            again = true;
        }
        if again {
            self.run_again_now(provider, external_id);
        }
        let keeping = still;
        // The words of the version Octo plays only when nobody heard what is kept.
        let by_octo = !keeping.is_empty()
            && keeping
                .iter()
                .all(|gate| gate.heard.as_ref().is_some_and(|heard| heard.server_made));
        let words = |real: &'static str, made: &'static str| if by_octo { made } else { real };
        if !keeping.is_empty() {
            let line = if ended.beside_owned {
                words(KEPT_BESIDE_OWNED, KEPT_BESIDE_OWNED_BY_OCTO)
            } else if ended.undecided {
                words(KEPT_UNDECIDED, KEPT_UNDECIDED_BY_OCTO)
            } else if ended.steps.iter().any(|step| match step {
                HeartDownloadSource::Soulseek => true,
                // Lidarr searches only for an artist with no music in it.
                HeartDownloadSource::Lidarr => !self.lidarr.left_alone(provider, external_id),
                HeartDownloadSource::YouTube => false,
                // Mornye looks for the song itself, as Soulseek does.
                HeartDownloadSource::Mornye => true,
            }) {
                words(KEPT_AS_HEARD, KEPT_AS_HEARD_BY_OCTO)
            } else {
                words(KEPT_NO_SOURCE, KEPT_NO_SOURCE_BY_OCTO)
            };
            if let Some(tracker) = self.tracker() {
                tracker.done_line(provider, external_id, line);
            }
            info!("Nothing proven for {provider}:{external_id}; keeping the version that was heard");
            let keepers: Vec<Holder> = keeping.iter().map(holder_of).collect();
            match self
                .keep_heard_unlocked(
                    unlocked,
                    provider,
                    external_id,
                    requested_by,
                    origin,
                    target,
                    &keeping,
                    restart,
                )
                .await
            {
                Ok((path, ledger)) => {
                    match self.landed_for(
                        provider,
                        external_id,
                        requested_by,
                        origin,
                        (&keepers, true),
                        &ledger,
                        path,
                        filed,
                    ) {
                        TrackOutcome::Landed(path) => return Ok(TrackOutcome::KeptAsHeard(path)),
                        TrackOutcome::Held(waiting) => {
                            held.get_or_insert(waiting);
                        }
                        _ => {}
                    }
                }
                Err(failure) => {
                    if is_gate_cancelled(&failure) {
                        return Err(anyhow::Error::new(GateCancelled::new()));
                    }
                    if failure.downcast_ref::<QueueTakenBack>().is_some()
                        || failure.downcast_ref::<QueueCancelled>().is_some()
                    {
                        return Ok(TrackOutcome::TakenBack);
                    }
                    if let Some(msg) = fatal_storage_message(&failure) {
                        warn!(
                            "Keeping heard audio for {provider}:{external_id} hit storage failure: {failure}"
                        );
                        return Ok(fail(&msg));
                    }
                    if let Some(waits) = failure.downcast_ref::<AcquisitionHeld>() {
                        let moved =
                            waits.waiting_for == WaitingFor::NotYetProven && waits.line == VIDEO_CHANGED;
                        let outcome = self.hold_downloaded(
                            provider,
                            external_id,
                            requested_by,
                            origin,
                            &keepers,
                            waits,
                            filed,
                        );
                        // The song plays another video now: the heart runs again at once and
                        // imitates that one.
                        if moved {
                            self.run_again_now(provider, external_id);
                        }
                        return Ok(outcome);
                    }
                    info!("The heard audio of {provider}:{external_id} cannot be had: {failure}");
                }
            }
        }
        Ok(match held {
            Some(waiting) => TrackOutcome::Held(waiting),
            None if keeping.is_empty() => fail(&ended.reason),
            None => fail(words(HEARD_GONE, HEARD_GONE_BY_OCTO)),
        })
    }

    /// Keeps the very audio these gates' people heard, by its identity: the whole copy of the heard
    /// video's own stream, at the heard format and size, kept as heard. Nothing else is fetched
    /// for it. The path it landed at and its gates' verdicts, or why it could not be had.
    #[allow(clippy::too_many_arguments)]
    async fn keep_heard_unlocked(
        &self,
        unlocked: &mut Unlocked,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        origin: AcquisitionOrigin,
        target: &AcquisitionTarget,
        gates: &[HeartGate],
        restart: ChainRestart,
    ) -> Result<(String, super::GateLedger), Arc<anyhow::Error>> {
        if restart == ChainRestart::GateList
            && let Some(store) = self.direct_queue.parked_store()
        {
            let target_set = match target {
                AcquisitionTarget::Shared => TargetSet::music_root(),
                AcquisitionTarget::Member(_) => TargetSet::both(),
            };
            store.arm_request(ParkedRequestRecord {
                provider: provider.to_string(),
                external_id: external_id.to_string(),
                person: requested_by.map(str::trim).unwrap_or_default().to_string(),
                origin,
                target: StoredAcquisitionTarget::from(target),
                flac_only: false,
                targets: Some(target_set.iter().collect()),
                kept_arrival: 0,
                held_since_utc: Utc::now(),
                lidarr_checked: true,
                wait: RequestWait::Request,
                picked_copy: None,
                gates: Vec::new(),
            });
        }
        let completion = self.direct_queue.enqueue_holding(
            Some(origin),
            keep_gates(gates),
            HeldFiles::default(),
            target,
            false,
            provider,
            external_id,
            origin != AcquisitionOrigin::Play,
            false,
            true,
            Some(DownloadSource::YouTube),
            origin != AcquisitionOrigin::Play,
            requested_by,
            false,
            None,
        );
        let taken_sig = (origin == AcquisitionOrigin::Heart)
            .then(|| self.take_back_signal_for(provider, external_id, requested_by))
            .flatten();
        let outcome = match self
            .wait_completion_unlocked(unlocked, &completion, taken_sig)
            .await
        {
            ChainWait::Outcome(outcome) => outcome,
            ChainWait::TakenBack => return Err(Arc::new(anyhow::Error::new(QueueTakenBack))),
            ChainWait::Cancelled => return Err(Arc::new(anyhow::Error::new(GateCancelled::new()))),
        };
        let path = outcome?;
        Ok((path, completion.ledger().clone()))
    }

    /// The album chain of an album heart. `Err` for a Lidarr step that failed.
    #[allow(dead_code)]
    pub(crate) async fn acquire_album(
        &self,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
    ) -> anyhow::Result<()> {
        self.acquire_album_as(
            provider,
            album_external_id,
            requested_by,
            held_since_utc,
            AcquisitionOrigin::AlbumHeart,
        )
        .await
    }

    /// [`Self::acquire_album`] run for `origin`.
    pub(crate) async fn acquire_album_as(
        &self,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        origin: AcquisitionOrigin,
    ) -> anyhow::Result<()> {
        let (provider, album_external_id) = (provider.to_string(), album_external_id.to_string());
        let requested_by = requested_by.map(str::to_string);
        self.run_in_root(move |me, mut unlocked| async move {
            me.acquire_album_as_unlocked(
                &mut unlocked,
                &provider,
                &album_external_id,
                requested_by.as_deref(),
                held_since_utc,
                origin,
            )
            .await
        })
        .await
    }

    async fn acquire_album_as_unlocked(
        &self,
        unlocked: &mut Unlocked,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        origin: AcquisitionOrigin,
    ) -> anyhow::Result<()> {
        self.acquire_album_as_unlocked_with_settled(
            unlocked,
            provider,
            album_external_id,
            requested_by,
            held_since_utc,
            origin,
            Vec::new(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn acquire_album_as_unlocked_with_settled(
        &self,
        unlocked: &mut Unlocked,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        origin: AcquisitionOrigin,
        settled: Vec<String>,
    ) -> anyhow::Result<()> {
        let people = requested_by.filter(|_| origin == AcquisitionOrigin::AlbumHeart);
        let run = self.album_run(provider, album_external_id, people);
        run.settle_tracks(settled);
        self.album_chain_unlocked(
            unlocked,
            provider,
            album_external_id,
            requested_by,
            held_since_utc,
            origin,
            run,
            true,
        )
        .await
    }

    /// [`Self::acquire_album_as`] with its place on the running chains, which ends with it.
    async fn album_chain(
        &self,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        origin: AcquisitionOrigin,
        run: AlbumRun,
    ) -> anyhow::Result<()> {
        self.album_chain_with(
            provider,
            album_external_id,
            requested_by,
            held_since_utc,
            origin,
            run,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn album_chain_with(
        &self,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        origin: AcquisitionOrigin,
        run: AlbumRun,
        lidarr: bool,
    ) -> anyhow::Result<()> {
        let (provider, album_external_id) = (provider.to_string(), album_external_id.to_string());
        let requested_by = requested_by.map(str::to_string);
        self.run_in_root(move |me, mut unlocked| async move {
            me.album_chain_unlocked(
                &mut unlocked,
                &provider,
                &album_external_id,
                requested_by.as_deref(),
                held_since_utc,
                origin,
                run,
                lidarr,
            )
            .await
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn album_chain_unlocked(
        &self,
        unlocked: &mut Unlocked,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        origin: AcquisitionOrigin,
        run: AlbumRun,
        lidarr: bool,
    ) -> anyhow::Result<()> {
        let steps = self.album_chain_steps_unlocked(
            unlocked,
            provider,
            album_external_id,
            requested_by,
            held_since_utc,
            origin,
            &run,
            lidarr,
        );
        let ended = AssertUnwindSafe(steps).catch_unwind().await;
        self.album_run_over(provider, album_external_id, run, ended)
    }

    /// The sources of [`Self::album_chain`], until `run` stops it.
    #[allow(clippy::too_many_arguments)]
    async fn album_chain_steps_unlocked(
        &self,
        unlocked: &mut Unlocked,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
        held_since_utc: Option<DateTime<Utc>>,
        origin: AcquisitionOrigin,
        run: &AlbumRun,
        lidarr: bool,
    ) -> anyhow::Result<()> {
        // A saved heart that waited out an outage before a restart keeps its first deadline.
        let held_since_utc = held_since_utc.or_else(|| run.outage_since());
        let person_owned = match self
            .album_already_yours(provider, album_external_id, requested_by)
            .await
        {
            AlbumKept::Yours => {
                self.album_whole(run);
                return Ok(());
            }
            // Nothing downloads: the saved heart parks (the run is not whole), then the heart is
            // held for the person (`album_run_over`), and their next signed-in call starts it again
            // with their answer (`start_held_album`).
            AlbumKept::Held => {
                if let Some(user) = requested_by {
                    run.hold_for_person(user.trim());
                }
                return Ok(());
            }
            AlbumKept::Fetch(person_owned) => person_owned,
        };
        let steps = self.enabled_steps(true);
        let kept_by_lidarr = lidarr && self.lidarr.keeps_albums();
        if kept_by_lidarr && steps.first() == Some(&HeartDownloadSource::Lidarr) {
            let last = steps.len() == 1;
            let handed = self
                .lidarr
                .hand_over_album(provider, album_external_id, requested_by, origin, last)
                .await;
            if handed && run.stopped() {
                self.lidarr
                    .unhearted(provider, album_external_id, requested_by.unwrap_or_default());
            }
            self.album_run_left(provider, album_external_id, run, false);
            if handed || last || run.stopped() {
                self.album_whole(run);
                return Ok(());
            }
        }
        // The album's gate is built before any source runs and held for the whole chain, so every
        // source's check point files each track by its own sound.
        let user = requested_by.map(str::trim).filter(|user| !user.is_empty());
        let listing = match user {
            Some(_) if self.extras.gates.is_some() && self.extras.album_gates.is_some() => {
                self.album_listing(provider, album_external_id).await
            }
            _ => None,
        };
        let _gate = match (user, listing) {
            (Some(user), Some(album)) => match self
                .album_gate_up_with(
                    provider,
                    album_external_id,
                    &album,
                    user,
                    origin,
                    &run.settled_tracks(),
                )
                .await
            {
                Ok(gate) => gate,
                Err(()) => return Ok(()),
            },
            _ => None,
        };
        // Every wait before the album's sources is over: the turns this run held hand on now.
        self.gates_up(&album_base_key(provider, album_external_id), true);
        let steps: Vec<HeartDownloadSource> = steps
            .into_iter()
            .filter(|step| {
                if !lidarr || kept_by_lidarr {
                    *step != HeartDownloadSource::Lidarr
                } else {
                    true
                }
            })
            .collect();
        let members = self.lossless_members(&steps);
        for (index, &step) in steps.iter().enumerate() {
            if run.stopped() {
                return Ok(());
            }
            let is_last = index == steps.len() - 1;
            if step == HeartDownloadSource::Lidarr {
                if let Some(parts) = self.direct_queue.gate_parts() {
                    let cancel = GateCancel::none().with_wait_stop(run.stop().clone());
                    match parts
                        .gate
                        .await_free(unlocked, TargetSet::music_root(), &cancel)
                        .await
                    {
                        Ok(_) => {}
                        Err(CheckAbort::Cancelled | CheckAbort::TakenBack) => return Ok(()),
                    }
                }
                if run.stopped() {
                    return Ok(());
                }
                let landed = self
                    .lidarr
                    .try_acquire_album(provider, album_external_id, is_last, requested_by, origin, &[])
                    .await;
                // The tracks Lidarr's import held wait as held album tracks; the next walk leaves
                // them.
                if let Some(user) = user {
                    self.file_album_holds(provider, album_external_id, user, origin);
                }
                self.album_run_left(provider, album_external_id, run, false);
                if landed? {
                    // Lidarr took the album on: its follow brings it, on its saved entry.
                    self.album_whole(run);
                    return Ok(());
                }
                // Lidarr last, and the album's lookup got no answer: the album heart holds until
                // it does, saved and asked again, as a song heart's walk does.
                if is_last
                    && let Some(LidarrWaits::Answer(busy)) = self.lidarr.waits_on(provider, album_external_id)
                {
                    let (waiting_for, question) = match busy {
                        HeartBusy::MusicBrainz(question) => (WaitingFor::MusicBrainz, Some(question)),
                        HeartBusy::Deezer => (WaitingFor::Deezer, None),
                    };
                    if files_hold(origin, waiting_for) {
                        self.hold_album(provider, album_external_id, user, origin, waiting_for, question);
                        return Ok(());
                    }
                }
                // Lidarr last, and its follow still brings the album: nothing failed and no source
                // is left, so the chain ends here and the heart stays saved until the follow ends.
                if is_last && self.lidarr.follows_heart(provider, album_external_id) {
                    run.following();
                    return Ok(());
                }
                continue;
            }

            let wait_until = self.soulseek_deadline(&steps, index, held_since_utc);
            let failure = loop {
                self.hold_for_soulseek(
                    HeldKind::Album,
                    provider,
                    album_external_id,
                    requested_by,
                    wait_until,
                    origin,
                )
                .await;
                if run.stopped() {
                    return Ok(());
                }
                let mut failure = None;
                let walk = self.direct_downloads.download_album_with_member(
                    provider,
                    album_external_id,
                    to_direct_source(step),
                    !is_last,
                    run.stop(),
                    requested_by.map(|r| vec![r.to_string()]),
                    members[index],
                );
                // The songs the person's own sign-in found stay out of the walk (`PERSON_OWNED`).
                let walked = match &person_owned {
                    Some(owned) => PERSON_OWNED.scope(Arc::clone(owned), walk).await,
                    None => walk.await,
                };
                // The tracks the walk held wait as held album tracks; the next walk leaves them.
                if let Some(user) = user {
                    self.file_album_holds(provider, album_external_id, user, origin);
                }
                self.album_run_left(provider, album_external_id, run, false);
                if run.stopped() {
                    return Ok(());
                }
                match walked {
                    Ok(true) => {
                        self.album_whole(run);
                        return Ok(());
                    }
                    Ok(false) => {}
                    Err(e) => failure = Some(e),
                }
                // A walk that came up short because slskd dropped partway: the tracks it got stay,
                // and the next walk skips them.
                if !self.soulseek_dropped(wait_until).await {
                    break failure;
                }
                info!(
                    "Soulseek lost its connection during album {provider}:{album_external_id}; waiting for it rather than moving on"
                );
            };

            if let Some(failure) = failure {
                warn!(
                    "Heart source {} failed for album {provider}:{album_external_id}: {failure}",
                    source_enum_name(step)
                );
                if is_last {
                    self.end_album_songs(provider, album_external_id, run, &failure.to_string());
                    self.album_whole(run);
                    return Ok(());
                }
            }
            // Continue down the configured priority list.
        }
        if !lidarr && steps.is_empty() {
            let line = "Lidarr doesn't know this album.";
            if let Some(tracker) = self.tracker() {
                tracker.album_failed(provider, album_external_id, Some(line));
            }
            self.end_album_songs(provider, album_external_id, run, line);
            self.album_whole(run);
            return Ok(());
        }
        // Every source has had its go. Tracks the last walk already settled keep what it said;
        // this only closes the wants nothing finished and nothing else fetches for.
        self.end_album_songs(provider, album_external_id, run, album_runs::NO_TRACK_SOURCE);
        self.album_whole(run);
        Ok(())
    }

    pub(crate) fn enabled_steps(&self, album_heart: bool) -> Vec<HeartDownloadSource> {
        // Mornye has a step of its own, so Soulseek's step goes while its link is off.
        let soulseek_off = self.extras.soulseek.as_ref().is_some_and(|link| link.is_off());
        self.settings
            .current()
            .heart_steps_in_use()
            .into_iter()
            .filter(|step| {
                if album_heart {
                    step.album_enabled == Some(true)
                } else {
                    step.song_enabled == Some(true)
                }
            })
            .filter(|step| !(soulseek_off && step.source == HeartDownloadSource::Soulseek))
            .map(|step| step.source)
            .collect()
    }

    /// The source a play's download asks, and which lossless sources it asks: Soulseek and Mornye
    /// together, in the placement's order, while both have a song step; else the one that has.
    fn play_source(&self) -> Option<(DownloadSource, Option<LosslessMember>)> {
        let sources: Vec<HeartDownloadSource> = self
            .enabled_steps(false)
            .into_iter()
            .filter(|s| *s != HeartDownloadSource::Lidarr)
            .collect();
        let first = *sources.first()?;
        if first == HeartDownloadSource::YouTube {
            return Some((DownloadSource::YouTube, None));
        }
        let source = if sources.contains(&HeartDownloadSource::YouTube) {
            DownloadSource::SoulseekThenYouTube
        } else {
            DownloadSource::Soulseek
        };
        let member = match (
            sources.contains(&HeartDownloadSource::Soulseek),
            sources.contains(&HeartDownloadSource::Mornye),
        ) {
            (true, true) => None,
            (false, true) => Some(LosslessMember::Mornye),
            _ => Some(LosslessMember::Soulseek),
        };
        Some((source, member))
    }

    /// What each step asks of the lossless sources: the Soulseek step Soulseek, the Mornye step
    /// Mornye. While Mornye's step comes after Soulseek's with Asian scripts first, the Soulseek
    /// step asks Mornye first for a song written in one of those scripts, and the Mornye step
    /// leaves such a song alone.
    fn lossless_members(&self, steps: &[HeartDownloadSource]) -> Vec<Option<LosslessMember>> {
        let at = |source: HeartDownloadSource| steps.iter().position(|step| *step == source);
        let asian_first = matches!(
            (at(HeartDownloadSource::Soulseek), at(HeartDownloadSource::Mornye)),
            (Some(soulseek), Some(mornye)) if soulseek < mornye
        ) && self.settings.current().asian_scripts_first_effective();
        steps
            .iter()
            .map(|step| match step {
                HeartDownloadSource::Soulseek if asian_first => Some(LosslessMember::SoulseekAsianFirst),
                HeartDownloadSource::Soulseek => Some(LosslessMember::Soulseek),
                HeartDownloadSource::Mornye if asian_first => Some(LosslessMember::MornyeNotAsian),
                HeartDownloadSource::Mornye => Some(LosslessMember::Mornye),
                HeartDownloadSource::YouTube | HeartDownloadSource::Lidarr => None,
            })
            .collect()
    }

    /// A heart on a song already in the library is a favorite, not a download. Asked first, so
    /// it never waits behind other downloads or a Soulseek outage, and never sends Lidarr for a
    /// whole album. The row closes on the library's own song, which favorites it for whoever
    /// hearted it (StarOnArrival); an owned lossy copy is also queued for Better quality.
    ///
    /// `scope` is whose library counts: the shared one for the owner, and the shared one plus
    /// their own for a member. Another member's own songs never count.
    async fn already_yours(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        scope: &LibraryScope,
    ) -> bool {
        let Some((song, copy)) = self.owned_copy(provider, external_id, scope).await else {
            return false;
        };
        self.keep_owned(provider, external_id, requested_by, &song, &copy);
        true
    }

    /// The library's copy of the song in `scope`, when the owned check is on and finds one.
    async fn owned_copy(
        &self,
        provider: &str,
        external_id: &str,
        scope: &LibraryScope,
    ) -> Option<(octo_core::models::domain::Song, OwnedCopy)> {
        self.extras
            .owned
            .as_ref()?
            .find_song_in(scope, provider, external_id)
            .await
    }

    /// The library's copy of the song found by its gates' R (recordings, duplicates and codes)
    /// under R's artist names, and the names a search by the routing artist's name is known to
    /// have found, written in another script than the song's: for a heart, an import or a
    /// request. None for any other origin, an R with no such names or ids, or no copy.
    async fn owned_in_another_script(
        &self,
        provider: &str,
        external_id: &str,
        scope: &LibraryScope,
        origin: AcquisitionOrigin,
        gates: &[octo_core::fingerprint::heart_gate::HeartGate],
    ) -> Option<(octo_core::models::domain::Song, OwnedCopy)> {
        if !matches!(
            origin,
            AcquisitionOrigin::Heart
                | AcquisitionOrigin::AlbumHeart
                | AcquisitionOrigin::Import
                | AcquisitionOrigin::Request
        ) {
            return None;
        }
        let owned = self.extras.owned.as_ref()?;
        let mut names: Vec<String> = Vec::new();
        let mut recordings: Vec<String> = Vec::new();
        let mut isrcs: Vec<String> = Vec::new();
        for r in gates.iter().filter_map(|gate| gate.r.as_ref()) {
            names.extend(r.artist_names.iter().cloned());
            if let Some(builder) = &self.extras.gates {
                names.extend(builder.searched_names(&r.artist));
            }
            recordings.extend(r.ids.iter().chain(&r.duplicates).cloned());
            isrcs.extend(r.isrcs.iter().chain(&r.tag_isrcs).cloned());
        }
        if names.is_empty() || (recordings.is_empty() && isrcs.is_empty()) {
            return None;
        }
        owned
            .find_by_ids_in(scope, provider, external_id, &names, &recordings, &isrcs)
            .await
    }

    /// The heart is the owned copy's: it is favorited, its row closed on it, and a lossy copy
    /// queued for Better quality.
    fn keep_owned(
        &self,
        provider: &str,
        external_id: &str,
        requested_by: Option<&str>,
        song: &octo_core::models::domain::Song,
        copy: &OwnedCopy,
    ) {
        let Some(owned) = &self.extras.owned else {
            return;
        };
        let upgrading = owned.queue_upgrade_if_wanted(copy, song, requested_by);
        // Before the row closes, so the close never reads as a download that landed.
        if let Some(stars) = &self.extras.stars {
            stars.favorite_owned(
                provider,
                external_id,
                copy.navidrome_id.as_deref(),
                &song.artist,
                &song.title,
                &copy.absolute_path,
            );
        }
        info!(
            "Hearted '{} - {}' is already in the library ({}); favoriting it instead of downloading{}",
            song.artist,
            song.title,
            copy.suffix,
            if upgrading {
                ", and looking for a higher quality copy"
            } else {
                ""
            }
        );
        self.settle(provider, external_id, copy);
    }

    /// An album heart where every song is already in the library: each is favorited
    /// through its row, and so the album too. One missing song and the album goes down the chain,
    /// where the songs already there are skipped as before. Where only the person's own sign-in can
    /// say and it has not, the heart is held ([`HeartOwnership::check_album_heart`]).
    async fn album_already_yours(
        &self,
        provider: &str,
        album_external_id: &str,
        requested_by: Option<&str>,
    ) -> AlbumKept {
        let Some(owned) = &self.extras.owned else {
            return AlbumKept::Fetch(None);
        };
        let (album, songs) = match owned
            .check_album_heart(provider, album_external_id, requested_by)
            .await
        {
            AlbumHeartCheck::Yours(album, songs) => (album, songs),
            AlbumHeartCheck::Fetch(person_owned) => return AlbumKept::Fetch(person_owned),
            AlbumHeartCheck::Held => return AlbumKept::Held,
        };
        let tracked: Vec<&(octo_core::models::domain::Song, OwnedCopy)> = songs
            .iter()
            .filter(|(song, _)| song.external_id.as_deref().is_some_and(|id| !id.is_empty()))
            .collect();
        if let Some(any_song) = songs.iter().find_map(|(_, copy)| copy.navidrome_id.as_deref())
            && let Some(stars) = &self.extras.stars
        {
            stars.favorite_owned_album(provider, album_external_id, any_song);
        }
        if let Some(tracker) = self.tracker() {
            let listed: Vec<(String, Option<String>, Option<String>, Option<String>)> = tracked
                .iter()
                .map(|(song, _)| {
                    (
                        song.external_id.clone().unwrap_or_default(),
                        Some(song.artist.clone()),
                        Some(song.title.clone()),
                        Some(album.title.clone()),
                    )
                })
                .collect();
            tracker.announce(provider, Some(album_external_id), None, &listed);
        }
        let mut upgrading = 0;
        for (song, copy) in &tracked {
            if owned.queue_upgrade_if_wanted(copy, song, requested_by) {
                upgrading += 1;
            }
            self.settle(
                song.external_provider.as_deref().unwrap_or(provider),
                song.external_id.as_deref().unwrap_or_default(),
                copy,
            );
        }
        info!(
            "Hearted album '{} - {}' is already in the library ({} songs); favoriting it instead of downloading{}",
            album.artist,
            album.title,
            songs.len(),
            if upgrading > 0 {
                format!(", {upgrading} queued for a higher quality copy")
            } else {
                String::new()
            }
        );
        AlbumKept::Yours
    }

    /// Close a row on the library's copy: by its Navidrome id when known, which is
    /// immediate, or by its path, which the tracker watches until Navidrome shows it.
    fn settle(&self, provider: &str, external_id: &str, copy: &OwnedCopy) {
        let Some(tracker) = self.tracker() else { return };
        match &copy.navidrome_id {
            Some(library_id) => tracker.complete_in(provider, external_id, library_id),
            None => tracker.imported(provider, external_id, None, None, Some(&copy.absolute_path)),
        }
    }

    /// When a Soulseek step stops waiting for slskd, or `None` when it never waits: another
    /// source, no link, the wait switched off, or Lidarr later in the chain. The wait exists so
    /// an outage does not turn a lossless heart into a YouTube MP3; Lidarr can bring a lossless
    /// copy now, and so can a Mornye step of the same walk.
    fn soulseek_deadline(
        &self,
        steps: &[HeartDownloadSource],
        index: usize,
        held_since_utc: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        let link = self.extras.soulseek.as_ref()?;
        (steps[index] == HeartDownloadSource::Soulseek
            && link.hold_limit() > TimeDelta::zero()
            && !steps[index + 1..].contains(&HeartDownloadSource::Lidarr)
            && !steps.contains(&HeartDownloadSource::Mornye))
        .then(|| held_since_utc.unwrap_or_else(|| link.utc_now()) + link.hold_limit())
    }

    /// Waits while slskd says it is not logged in, up to `wait_until`. On disk for the length
    /// of the wait, so a restart picks the heart up again; a family request or an import waits in
    /// memory only ([`files_outage_hold`]).
    async fn hold_for_soulseek(
        &self,
        kind: HeldKind,
        provider: &str,
        id: &str,
        requested_by: Option<&str>,
        wait_until: Option<DateTime<Utc>>,
        origin: AcquisitionOrigin,
    ) {
        let (Some(deadline), Some(link)) = (wait_until, self.extras.soulseek.as_ref()) else {
            return;
        };
        let Some(reading) = link
            .read(false)
            .await
            .filter(|r| r.link == SoulseekLinkState::NotLoggedIn)
        else {
            return;
        };

        // A heart of its kind is written as before: no origin on the file.
        let heart_of_kind = match kind {
            HeldKind::Track => AcquisitionOrigin::Heart,
            HeldKind::Album => AcquisitionOrigin::AlbumHeart,
        };
        let filed = self.extras.holds.as_ref().filter(|_| files_outage_hold(origin));
        let held = filed.map(|holds| {
            holds.hold(HeldAcquisition {
                kind,
                provider: provider.to_string(),
                external_id: id.to_string(),
                requested_by: requested_by.map(str::to_string),
                held_since_utc: deadline - link.hold_limit(),
                origin: (origin != heart_of_kind).then_some(origin),
                ..Default::default()
            })
        });
        // A saved album heart's chain notes when the outage began, so the same wait goes on after
        // a restart.
        if origin == AcquisitionOrigin::AlbumHeart {
            self.note_outage(Some(deadline - link.hold_limit()));
        }
        if kind == HeldKind::Track
            && let Some(tracker) = self.tracker()
        {
            tracker.stage(
                provider,
                id,
                AcquisitionState::Queued,
                Some("Soulseek"),
                Some(&format!(
                    "Waiting for Soulseek to come back, until {} UTC",
                    deadline.format("%H:%M")
                )),
            );
        }
        info!(
            "Soulseek is not connected (slskd says {}); holding {} {provider}:{id} until {} UTC",
            reading.state.as_deref().unwrap_or("not logged in"),
            kind.name(),
            deadline.format("%H:%M")
        );
        let back = link.wait_for_login(deadline).await;
        if origin == AcquisitionOrigin::AlbumHeart {
            self.note_outage(None);
        }
        if back {
            info!("Soulseek is back; going on with {} {provider}:{id}", kind.name());
        } else {
            warn!(
                "Soulseek still not connected after the wait; {} {provider}:{id} goes on to the next source",
                kind.name()
            );
        }
        if kind == HeldKind::Track
            && let Some(tracker) = self.tracker()
        {
            tracker.stage(
                provider,
                id,
                AcquisitionState::Queued,
                Some("Soulseek"),
                Some(if back {
                    "Soulseek is back"
                } else {
                    "Soulseek did not come back in time"
                }),
            );
        }
        // Only this chain's own place in the wait ends: another person's heart waiting out the
        // same outage stays in it.
        if let (Some(held), Some(holds)) = (held, &self.extras.holds) {
            self.leave_outage_hold(holds, &held.key(), requested_by);
        }
    }

    /// The saved album heart whose chain runs on this task waits out a Soulseek outage that began
    /// at `since`, or (None) no longer does.
    fn note_outage(&self, since: Option<DateTime<Utc>>) {
        if let (Some(store), Ok(number)) = (self.hearts(), HEART.try_with(|number| *number)) {
            store.set_outage(number, since);
        }
    }

    /// One chain's place in a Soulseek outage's hold ends: its person leaves it, letting go of the
    /// heard copy it kept for them once no hold of the song lists them, and the hold ends once
    /// nobody is left (one with nobody listed ends with its chain).
    fn leave_outage_hold(&self, holds: &SoulseekHoldStore, key: &str, user: Option<&str>) {
        match user.map(str::trim).filter(|user| !user.is_empty()) {
            Some(user) => {
                let left = holds.get(key).and_then(|record| {
                    record
                        .holders
                        .iter()
                        .find(|holder| eq_ignore_case(holder.user.trim(), user))
                        .cloned()
                        .map(|holder| (record.provider.clone(), record.external_id.clone(), holder))
                });
                holds.release_holder(key, user);
                if let Some((provider, external_id, holder)) = left {
                    self.let_go_of_copies(&provider, &external_id, &holder);
                }
            }
            None => {
                if holds.get(key).is_some_and(|record| record.holders.is_empty()) {
                    holds.release(key);
                }
            }
        }
    }

    /// True when the step just failed because slskd lost its login and there is still time
    /// to wait. A fresh read: the cached one may be from before the drop.
    async fn soulseek_dropped(&self, wait_until: Option<DateTime<Utc>>) -> bool {
        let (Some(deadline), Some(link)) = (wait_until, self.extras.soulseek.as_ref()) else {
            return false;
        };
        link.utc_now() < deadline
            && link.read(true).await.map(|r| r.link) == Some(SoulseekLinkState::NotLoggedIn)
    }
}

/// What a person's chain in a hold runs for, by the heart that keeps them in it: the hold's own
/// origin when they are in it by its own route, a song heart's when their heart of the song keeps
/// them in another's hold, and an album heart's when only their heart of the album does.
fn route_origin(holder: &Holder, record: &HeldAcquisition) -> AcquisitionOrigin {
    use super::soulseek_hold_store::HoldRoute;
    let routes = holder.routes_in(record);
    if routes.contains(&HoldRoute::of(record)) {
        record.origin()
    } else if routes.contains(&HoldRoute::Song) {
        AcquisitionOrigin::Heart
    } else {
        AcquisitionOrigin::AlbumHeart
    }
}

/// Whether `holder` is in the held album track `record` by their heart of the album.
fn by_album(holder: &Holder, record: &HeldAcquisition) -> bool {
    holder
        .routes_in(record)
        .contains(&super::soulseek_hold_store::HoldRoute::Album)
}

/// Whether `holder` is in `record` by their heart of the song.
fn by_song(holder: &Holder, record: &HeldAcquisition) -> bool {
    holder
        .routes_in(record)
        .contains(&super::soulseek_hold_store::HoldRoute::Song)
}

/// A held album track becomes the song's own hold, for the people in it by their heart of the
/// song: no album track, a song heart's, nobody listing a route of their own, and the album's
/// line, when it shows one, the wait's own.
fn as_song_hold(record: &mut HeldAcquisition) {
    record.album_track = None;
    record.origin = Some(AcquisitionOrigin::Heart);
    for holder in &mut record.holders {
        holder.routes.clear();
    }
    if record.line.as_deref() == Some(tracks_wait_line(1).as_str()) {
        record.line = record
            .waiting_for
            .map(|waiting| waiting_line(waiting).to_string());
    }
}

/// Whether a hold waits for nothing but a person: a heart held "not yet proven", or a hearted
/// album's held track.
pub(crate) fn waits_for_a_person(record: &HeldAcquisition) -> bool {
    record.kind == HeldKind::Track
        && record.waiting_for == Some(WaitingFor::NotYetProven)
        && matches!(
            record.origin(),
            AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart
        )
}

/// Whether a hold is still eligible for automatic proof/startup rechecks: excludes busy-imitation
/// holds (owned by `ImitationWake`) and unproven song holds that have hit `MAX_UNPROVEN_TRIES`.
pub(crate) fn auto_recheckable_hold(record: &HeldAcquisition) -> bool {
    if !waits_for_a_person(record) || crate::services::fingerprint::imitation_play::is_busy_hold(record) {
        return false;
    }
    if record.album_track.is_none()
        && !record.holders.is_empty()
        && record
            .holders
            .iter()
            .all(|holder| holder.unproven_tries >= MAX_UNPROVEN_TRIES)
    {
        return false;
    }
    true
}

/// Whether a played song is a held album track by its names: the same artist, the same core title
/// and a length within max(7 s, 4%) of the track's. Without both lengths, never.
fn plays_as(track: &HeldAlbumTrack, artist: Option<&str>, title: Option<&str>, length: Option<i32>) -> bool {
    use octo_core::fingerprint::verification::{core_title, length_fits};
    let (Some(artist), Some(title), Some(length), Some(want)) = (
        artist,
        title,
        length.filter(|seconds| *seconds > 0),
        track.duration_seconds.filter(|seconds| *seconds > 0),
    ) else {
        return false;
    };
    let core = core_title(title);
    !core.is_empty()
        && core == core_title(&track.title)
        && octo_core::common::SongIdentity::same_artist_name(artist, &track.artist)
        && length_fits(f64::from(length), f64::from(want))
}

fn owned3(a: &str, b: &str, c: Option<&str>) -> (String, String, Option<String>) {
    (a.to_string(), b.to_string(), c.map(str::to_string))
}

/// Runs `work` for the saved album heart `heart`, when there is one: the album chains and the
/// waits for Soulseek it runs belong to that heart.
async fn in_heart<F: std::future::Future>(heart: Option<u64>, work: F) -> F::Output {
    match heart {
        Some(number) => HEART.scope(number, work).await,
        None => work.await,
    }
}

fn source_name(source: HeartDownloadSource) -> &'static str {
    match source {
        HeartDownloadSource::Lidarr => "Lidarr",
        HeartDownloadSource::YouTube => "YouTube",
        HeartDownloadSource::Mornye => "Mornye",
        _ => "Soulseek",
    }
}

/// The enum member's name, as `{Source}` interpolated it.
fn source_enum_name(source: HeartDownloadSource) -> &'static str {
    source_name(source)
}

fn to_direct_source(source: HeartDownloadSource) -> DownloadSource {
    match source {
        HeartDownloadSource::YouTube => DownloadSource::YouTube,
        _ => DownloadSource::Soulseek,
    }
}

/// Re-entry runner driving persisted `Request` and `Settle` records from `gate-parked.json` once
/// their target roots open.
struct CoordinatorReentryRunner {
    coordinator: Arc<HeartAcquisitionCoordinator>,
}

#[async_trait]
impl ReentryRunner for CoordinatorReentryRunner {
    async fn reenter_request(&self, record: ParkedRequestRecord, mut unlocked: Unlocked) {
        #[cfg(test)]
        {
            let pause = self.coordinator.reentry_hold.lock().clone();
            if let Some(pause) = pause {
                pause.reached.notify_one();
                #[allow(
                    clippy::disallowed_methods,
                    reason = "test harness hold points; the test body holds no gate guard at these waits"
                )]
                let _ = tokio::time::timeout(super::heart_take_back::TEST_WAIT, pause.go.notified()).await;
            }
        }
        let store = self.coordinator.direct_queue.parked_store();
        let key = record.key();
        let person_lower = to_lower_invariant(record.person.trim());
        let song_key = record.song_key();
        let run_key = ReentryRunKey::Request {
            song_key: song_key.clone(),
            person: person_lower.clone(),
            origin: record.origin,
        };
        // Re-check under the book lock whether the record is still present and not taken back;
        // drop any removed HeartRun only after releasing the book lock.
        let (proceed, run) = {
            let book = self.coordinator.book.lock();
            let run = self.coordinator.take_pending_reentry_run(&run_key);
            let still_present = store.as_ref().is_none_or(|s| s.has_request_record(&key));
            let marked =
                !person_lower.is_empty() && book.marks.contains_key(&(song_key, person_lower.clone()));
            (still_present && !marked, run)
        };
        if !proceed {
            drop(run);
            return;
        }
        if record.origin == AcquisitionOrigin::SongFinderPick {
            self.reenter_pick(record, &mut unlocked, run).await;
            return;
        }
        let target = record.target.to_acquisition_target();
        let requested_by = (!record.person.trim().is_empty()).then_some(record.person.as_str());
        let lidarr = !record.lidarr_checked;
        let _ = self
            .coordinator
            .acquire_track_for_unlocked(
                &mut unlocked,
                &record.provider,
                &record.external_id,
                requested_by,
                Some(record.held_since_utc),
                &target,
                record.origin,
                ChainRestart::GateList,
                Some(Reentry {
                    kept: record.kept_arrival,
                }),
                lidarr,
                run,
                false,
            )
            .await;
    }

    async fn reenter_settle(&self, record: ParkedSettleRecord, mut unlocked: Unlocked) {
        use crate::services::family::FamilyPlacement;

        let store = self.coordinator.direct_queue.parked_store();
        let key = record.key();
        let person_lower = to_lower_invariant(record.person.trim());
        let song_key = record.song_key();
        let run_key = ReentryRunKey::Settle {
            song_key: song_key.clone(),
            person: person_lower.clone(),
            pool_path: record.pool_path.clone(),
        };
        let (proceed, run) = {
            let book = self.coordinator.book.lock();
            let run = self.coordinator.take_pending_reentry_run(&run_key);
            let still_present = store.as_ref().is_none_or(|s| s.has_settle_record(&key));
            let marked =
                !person_lower.is_empty() && book.marks.contains_key(&(song_key, person_lower.clone()));
            (still_present && !marked, run)
        };
        if !proceed {
            drop(run);
            return;
        }
        let Some(parts) = self.coordinator.direct_queue.gate_parts() else {
            drop(run);
            return;
        };
        let mut targets = record.effective_targets();
        if let Some(root_target) = parts.gate.root_of(Path::new(&record.placed_path)) {
            targets.insert(root_target);
        }
        targets.insert(Target::Pool);
        let mut cancel = GateCancel::none();
        if let Some(sig) =
            self.coordinator
                .take_back_signal_for(&record.provider, &record.external_id, Some(&record.person))
        {
            cancel = cancel.with_taken_back(sig);
        }
        // Verify the placed file's identity through gated_fs only while its root is open.
        let stat = loop {
            let placed = Path::new(&record.placed_path).to_path_buf();
            match parts
                .gate
                .outer_loop(&mut unlocked, targets, &cancel, &mut (), |_locks, passes, ()| {
                    let p = placed.clone();
                    Box::pin(async move {
                        match gated_fs::stat(passes, &p) {
                            Ok(stat) => Ok(stat),
                            Err(err) => Err(Exit::from(err)),
                        }
                    })
                })
                .await
            {
                LoopOutcome::Done(stat) => break stat,
                LoopOutcome::GateClosed(wait) => {
                    drop(wait);
                    if parts
                        .gate
                        .await_free(&mut unlocked, targets, &cancel)
                        .await
                        .is_err()
                    {
                        drop(run);
                        return;
                    }
                }
                LoopOutcome::GateCancelled => {
                    drop(run);
                    return;
                }
                LoopOutcome::TakenBack => {
                    if let Some(store) = &store
                        && let Some(generation) = store.remove_settle(
                            &record.provider,
                            &record.external_id,
                            &record.person,
                            &record.pool_path,
                        )
                    {
                        store.flush_through(generation).await;
                    }
                    drop(run);
                    return;
                }
                LoopOutcome::JudgedError(err) => {
                    let is_not_found = err
                        .downcast_ref::<RootFileError>()
                        .or_else(|| {
                            err.downcast_ref::<GatedFsError>()
                                .and_then(GatedFsError::as_root_file)
                        })
                        .is_some_and(RootFileError::is_not_found);
                    if is_not_found {
                        info!(
                            "Placed file {} for {}:{} is gone; dropping parked settle for {}",
                            record.placed_path, record.provider, record.external_id, record.person
                        );
                        if let Some(store) = &store
                            && let Some(generation) = store.remove_settle(
                                &record.provider,
                                &record.external_id,
                                &record.person,
                                &record.pool_path,
                            )
                        {
                            store.flush_through(generation).await;
                        }
                        drop(run);
                        return;
                    }
                    if matches!(parts.gate.read_answers(targets), ReadAnswers::Open) {
                        warn!(
                            "Could not stat {} for parked settle on open root ({err}); dropping settle for {}",
                            record.placed_path, record.person
                        );
                        if let Some(store) = &store
                            && let Some(generation) = store.remove_settle(
                                &record.provider,
                                &record.external_id,
                                &record.person,
                                &record.pool_path,
                            )
                        {
                            store.flush_through(generation).await;
                        }
                        drop(run);
                        return;
                    }
                    // Closed-root I/O error: keep record and await targets again.
                    warn!(
                        "Could not stat {} for parked settle ({err}); keeping record and waiting",
                        record.placed_path
                    );
                    if parts
                        .gate
                        .await_free(&mut unlocked, targets, &cancel)
                        .await
                        .is_err()
                    {
                        drop(run);
                        return;
                    }
                }
            }
        };
        let actual_mtime_ns = stat
            .modified_system_time()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_nanos()).ok())
            .unwrap_or(0);
        let identity_matches = (record.size == 0 && record.mtime_ns == 0)
            || (stat.len() == record.size && actual_mtime_ns == record.mtime_ns);
        if !identity_matches {
            info!(
                "Placed file {} changed before parked settle for {}; dropping record",
                record.placed_path, record.person
            );
            if let Some(store) = &store
                && let Some(generation) = store.remove_settle(
                    &record.provider,
                    &record.external_id,
                    &record.person,
                    &record.pool_path,
                )
            {
                store.flush_through(generation).await;
            }
            drop(run);
            return;
        }
        if let SettleOrigin::Request { ref request_id } = record.origin
            && let Some(check) = self.coordinator.request_approval_check.get()
            && !check(request_id)
        {
            info!(
                "Family request {request_id} is no longer approved; dropping parked settle for {}",
                record.person
            );
            if let Some(store) = &store
                && let Some(generation) = store.remove_settle(
                    &record.provider,
                    &record.external_id,
                    &record.person,
                    &record.pool_path,
                )
            {
                store.flush_through(generation).await;
            }
            drop(run);
            return;
        }
        if let Some(family) = self.coordinator.family.get() {
            let _ = family
                .pool
                .settle(
                    &record.placed_path,
                    std::slice::from_ref(&record.person),
                    false,
                    Some(&key_of(&record.provider, &record.external_id)),
                )
                .await;
        }
        if let Some(store) = &store
            && let Some(generation) = store.remove_settle(
                &record.provider,
                &record.external_id,
                &record.person,
                &record.pool_path,
            )
        {
            store.flush_through(generation).await;
        }
        drop(run);
    }
}

impl CoordinatorReentryRunner {
    /// Re-enters a persisted `SongFinderPick` directly with its stored gates and picked copy,
    /// without calling MusicBrainz again.
    async fn reenter_pick(
        &self,
        record: ParkedRequestRecord,
        unlocked: &mut Unlocked,
        run: Option<HeartRun>,
    ) {
        let source_override = record.picked_copy.as_ref().map(|pick| {
            if pick.is_soulseek() {
                DownloadSource::Soulseek
            } else {
                DownloadSource::Lidarr
            }
        });
        let target = record.target.to_acquisition_target();
        let person = record.person.trim().to_string();
        let request = AcquisitionRequest::new(
            &record.provider,
            &record.external_id,
            true,
            false,
            true,
            source_override,
            true,
            None,
        )
        .with_origin(AcquisitionOrigin::SongFinderPick);
        request.set_arrival_number(record.kept_arrival);
        let request = Arc::new(request);
        if !person.is_empty() {
            request.add_requester(Some(&person));
            request.record_non_play_asker(&person);
        }
        request.add_target(&target);
        for gate in record.gates {
            request.add_gate(gate);
        }
        if let Some(pick) = record.picked_copy {
            request.set_picked_copy(person.clone(), Arc::new(pick));
        }
        if let Some(run) = run
            && !person.is_empty()
        {
            request.attach_heart_run(&person, run);
        }
        let completion = self
            .coordinator
            .direct_queue
            .enqueue_reentered_request(request, record.kept_arrival);
        let outcome = match self
            .coordinator
            .wait_completion_unlocked(unlocked, &completion, None)
            .await
        {
            ChainWait::Outcome(outcome) => outcome,
            ChainWait::TakenBack => {
                if let Some(store) = self.coordinator.direct_queue.parked_store()
                    && let Some(generation) = store.remove_request(
                        &record.provider,
                        &record.external_id,
                        &person,
                        AcquisitionOrigin::SongFinderPick,
                    )
                {
                    store.flush_through(generation).await;
                }
                return;
            }
            ChainWait::Cancelled => return,
        };
        if let Err(e) = &outcome {
            if is_gate_cancelled(e) {
                return;
            }
            let reason = match e.downcast_ref::<AcquisitionHeld>() {
                Some(held) => {
                    for file in &held.files {
                        let _ = self
                            .coordinator
                            .remove_gated_file(unlocked, Path::new(file))
                            .await;
                    }
                    held.line.clone()
                }
                None => e.root_cause().to_string(),
            };
            if let Some(tracker) = self.coordinator.tracker()
                && !person.is_empty()
            {
                tracker.fail_wants(
                    &record.provider,
                    &record.external_id,
                    std::slice::from_ref(&person),
                    Some(&reason),
                );
            }
        }
        if let Some(store) = self.coordinator.direct_queue.parked_store()
            && let Some(generation) = store.remove_request(
                &record.provider,
                &record.external_id,
                &person,
                AcquisitionOrigin::SongFinderPick,
            )
        {
            store.flush_through(generation).await;
        }
    }
}

#[path = "heart_album_runs.rs"]
mod album_runs;

pub(crate) use album_runs::AlbumRun;

#[path = "heart_keep_anyway.rs"]
pub mod keep_anyway;

pub use keep_anyway::{KEEP_WAITS_FOR_YOUTUBE, KEEP_WAITS_FOR_YOUTUBE_BY_OCTO, KeepAnyway, KeepMarks};

#[path = "heart_take_back_steps.rs"]
pub(crate) mod take_back;

pub(crate) use take_back::{RemoveKind, Taken};

#[cfg(test)]
#[path = "heart_acquisition_coordinator_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "heart_acquisition_family_tests.rs"]
mod family_tests;

#[cfg(test)]
#[path = "heart_acquisition_hold_tests.rs"]
mod hold_tests;

#[cfg(test)]
#[path = "heart_acquisition_album_tests.rs"]
mod album_tests;

#[cfg(test)]
#[path = "heart_acquisition_imitation_tests.rs"]
mod imitation_tests;

#[cfg(test)]
#[path = "heart_acquisition_replay_tests.rs"]
mod replay_tests;

#[cfg(test)]
#[path = "heart_gate_chain_tests.rs"]
mod gate_chain_tests;
