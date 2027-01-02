//! The heart gate in Octo: one heart's or play's gate built from the album the person listened
//! from and what they heard, and one downloaded file judged with it.

use std::collections::HashSet;

use octo_core::fingerprint::acoust_id_client::{AcoustIdAnswer, AcoustIdOutcome};
use octo_core::fingerprint::heard_master::HeardMasterVerdict;
use octo_core::fingerprint::heart_gate::{
    AcquisitionOrigin, AlbumContext, ClipReading, ExpectedSeconds, FileFacts, FileLabels, FileNames,
    HeardAnswerReading, HeardMaster, HeardReading, HeardRecord, HeardRecording, Judgement, MusicBrainzFact,
    Need, TagClaim, became, heard_codes, is_heard_audio, read_heard_answer,
};
use octo_core::fingerprint::heart_release::{GroupFacts, HeardIdentity, HeartSong, listened_release};
use octo_core::fingerprint::keyless::{self, FileClip, KeylessClip, KeylessClipFacts};
use octo_core::fingerprint::verification::{
    Reading, RecordingProof, WeighedRecording, length_fits, read_answer,
};
use octo_core::fingerprint::{InconclusiveReason, VerificationResult, VerificationVerdict};
use octo_core::models::domain::explicit_status;
use octo_core::soulseek::ProvenIds;
use octo_core::soulseek::SoulseekRouting;
use octo_media::audio::FingerprintOutcome;
use octo_media::tags::tag_writer_extras;
use tracing::{debug, info};

use super::*;
use crate::services::common::album_gates::{self, AlbumGate, AlbumGateTrack, TrackCheck, TrackFiling};
use crate::services::common::expected_length::{
    ExpectedContext, ExpectedOutcome, after_r, as_i32, asks_bulk_first, isrc_of, pre_r_expected,
    settle_gates, waits_for_catalog,
};
use crate::services::common::heart_acquisition_coordinator::{
    GateStart, HeartGates, HolderGate, IMITATION_WAITS, NO_VIDEO_YET, track_base_key, waiting_line,
};
use crate::services::common::{HeldAcquisition, Holder};
use crate::services::fingerprint::catalog_clip::{ClipAsk, ClipLengths, ClipRead, holder_whole};
use crate::services::fingerprint::checked_videos::{CheckedAnswer, NoteKey};
use crate::services::fingerprint::heard_length::{HeardLengthContext, heard_seconds};
use crate::services::fingerprint::heard_master_check::{HeardAudio, RoundGuard};
use crate::services::fingerprint::imitation_play::{
    IMITATION_VIDEOS, Imitated, Imitation, LaneWait, add_try, imitate,
};
use crate::services::fingerprint::music_brainz_client::{
    HeartBusy, HeartQuestions, Lane, code_question, heart_song, recording_question,
};
use crate::services::gate::library_read::{open_tags, read_file_facts};
use crate::services::prefetch::heard_samples::{FpcalcClass, Printer, TopUp, WholePrint, sample_id_of};
use crate::services::soulseek::other_takes::Takes as TrackTakes;
use crate::services::soulseek::{PickState, SharedRouting};

/// The downloads line of a heart whose heard lookup has not answered yet.
pub const HEARD_LOOKUP_BUSY: &str = "Waiting for AcoustID to check what played";
/// [`HEARD_LOOKUP_BUSY`] for the song's YouTube audio Octo streamed itself.
pub const HEARD_LOOKUP_BUSY_BY_OCTO: &str = "Waiting for AcoustID to check the song's YouTube audio";
/// [`COULD_NOT_TELL`] for the song's YouTube audio Octo streamed itself.
pub const COULD_NOT_TELL_BY_OCTO: &str =
    "Octo could not tell from its sound whether the song's YouTube audio is this song";
/// [`SOUND_NOT_READ`] for the song's YouTube audio Octo streamed itself.
pub const SOUND_NOT_READ_BY_OCTO: &str = "Octo could not read the sound to check it; it tries again later";
/// Why the song's YouTube audio Octo streamed itself is refused for a heart of the song.
pub const ANOTHER_SONG_OR_TAKE_BY_OCTO: &str = "The song's YouTube audio is another song or another take";
/// The downloads line of a heart whose stream stood in with another song.
pub const ANOTHER_SONG_PLAYED: &str =
    "Octo played another song for this one. Play it once more so Octo can keep the version you hear";
/// The downloads line of a heart the catalog's clip says stood in with another song or take.
pub const ANOTHER_SONG_OR_TAKE: &str = "Octo played another song or another take for this one";
/// The downloads line of a heart nobody played.
pub const NEVER_PLAYED: &str = "Play it once so Octo can keep the version you hear";
/// The downloads line of a heart whose clip check `fpcalc` could not print for: the check runs
/// again at the song's next play (and Octo's next start).
pub const SOUND_NOT_READ: &str = "Octo could not read the sound to check it; it tries again at the next play";
/// The downloads line of a heart that AcoustID, switched on, could not settle, and the catalog's
/// clip could not either: what played is not known, and the person may keep it anyway.
pub const COULD_NOT_TELL: &str = "Octo could not tell what played from its sound";
/// [`COULD_NOT_TELL`] while a replay of what every holder heard would check it the same way.
pub const COULD_NOT_TELL_FINAL: &str =
    "Octo could not tell what played from its sound; a replay won't change that";
/// [`ANOTHER_SONG_OR_TAKE`] while a replay of what every holder heard would check it the same way.
pub const ANOTHER_SONG_OR_TAKE_FINAL: &str =
    "Octo played another song or another take for this one; a replay won't change that";
/// [`NEVER_PLAYED`] once Octo's own imitation of a play could not prove the version for any of the
/// people waiting: one play of theirs brings Keep anyway.
pub const NEVER_PLAYED_OCTO_FINAL: &str =
    "Octo couldn't prove it; play it once so Octo can keep the version you hear";

/// The downloads line of a keyless heart whose catalog clip could not be read and whose R names no
/// recording: it is built again once the clip can be read.
pub const CLIP_NOT_READ_YET: &str = "Waiting: the catalog's clip could not be read; trying again";
/// The downloads line of a keyless heart nothing can accept: the clip cannot tell its version and R
/// names no recording, so only an AcoustID account can.
pub const NEEDS_ACOUST_ID: &str = "An AcoustID account can tell which version this is";
/// The note a refused version's detail words start with, in `VerificationResult::deny_reason`.
pub const ANOTHER_VERSION_PREFIX: &str = "This sounds like another version of the song: ";

/// The most facts one file's judgement asks for before it settles: a bound, never reached by a
/// gate that asks each fact once.
const MOST_NEEDS: usize = 32;

/// What reading the heard audio's own AcoustID answer came to.
enum HeardLookup {
    /// AcoustID's outcome for the heard print, and the song's played length sent with it.
    Read(AcoustIdOutcome, Option<i32>),
    /// The shim did not answer for the heard video.
    ShimBusy,
    /// The heard audio is gone and no whole print of it is kept.
    Gone,
}

/// What one gate's build asks of the catalog's clip, and every clip check it read, in order.
pub(crate) struct GateClip {
    ask: ClipAsk,
    reads: Vec<GateClipRead>,
}

impl GateClip {
    fn new(ask: ClipAsk) -> Self {
        GateClip {
            ask,
            reads: Vec::new(),
        }
    }
}

/// What a keyless version check of Octo's own take came to.
enum TakeVersion {
    /// The take sounds nearer this version of the song.
    Version(String),
    /// The clip is busy or its print is missing; the gate waits (boxed: a built gate is large).
    Hold(Box<GateBuild>),
    /// The take is the song, or nothing can be read of it.
    Song,
}

/// One clip check a gate's build read, of Octo's own record of the song (`made`) or of what a
/// person played, with AcoustID's answer for that record's print.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateClipRead {
    pub made: bool,
    pub read: ClipRead,
    pub answer: Option<CheckedAnswer>,
}

/// One file's sound as read once: its prints, its length and AcoustID's answer for it.
#[derive(Clone)]
struct FileSound {
    raw: Option<octo_media::audio::RawFingerprint>,
    print: Option<String>,
    seconds: i32,
    file_ms: Option<i64>,
    outcome: AcoustIdOutcome,
    lookup: Option<octo_core::fingerprint::AcoustIdLookup>,
    /// The prints a keyless reading takes beyond `raw`, made at most once per file whoever
    /// asks (every gate of an album file shares this one cell).
    extra: Arc<ExtraPrints>,
}

/// The prints beyond a file's first one that the catalog clip's reading may ask for. Each is
/// printed once; `None` inside a cell is a print that could not be made.
#[derive(Default)]
struct ExtraPrints {
    /// The first [`keyless::KEYLESS_PRINT_SECONDS`] of the file, when `raw` is not that.
    keyless_120: tokio::sync::OnceCell<Option<Vec<u32>>>,
    /// The whole file, made by `file_reading_with` when a reading asks for it. Held
    /// locked for the length of one gate's reading, so every gate of an album file shares one.
    whole: tokio::sync::Mutex<Option<Vec<u32>>>,
}

impl DownloadVerificationService {
    /// Gives the heart gate what it reads. Once only; a second call changes nothing.
    pub fn use_heart(&self, parts: HeartParts) {
        let _ = self.heart.set(parts);
    }

    /// Whether the heart gate has what it reads.
    pub fn heart_ready(&self) -> bool {
        self.heart.get().is_some()
    }

    /// What people heard, once the heart gate is built: a download holds a heard copy here while
    /// its gate reads it.
    pub fn heard_samples(&self) -> Option<std::sync::Arc<crate::services::prefetch::HeardSamples>> {
        self.heart.get().map(|parts| parts.samples.clone())
    }

    /// Resumes a hold by its key once what it waits for answers.
    pub fn on_resume(&self, resume: ResumeHold) {
        *self.resume.lock() = Some(resume);
    }

    fn min_score(&self) -> f64 {
        self.settings.current().soulseek.effective_min_score_fraction()
    }

    /// What prints a downloaded file: the heard samples' printer, which every heart's sound work
    /// shares, once the heart gate has its parts; else `fpcalc` as the service was built with.
    pub(crate) fn file_printer(&self) -> Arc<dyn Printer> {
        match self.heart.get() {
            Some(parts) => parts.samples.printer(),
            None => self.fingerprinter.clone(),
        }
    }

    /// Pauses each gate's open heard-master round of the acquisition: its heard copy goes and its
    /// place is freed while the acquisition waits on something outside it. The next check makes
    /// the copy again.
    pub fn pause_rounds(&self, acquisition_key: &str, gates: &[HeartGate]) {
        let Some(parts) = self.heart.get() else {
            return;
        };
        for gate in gates {
            if let Some(round) = parts.master.round(acquisition_key, &gate.user) {
                round.pause();
            }
        }
    }

    /// Pauses every open heard-master round of the acquisition: its download ended, and the
    /// chain that asked may now wait in the queue, which must never keep a heard-copy place.
    pub fn pause_acquisition(&self, acquisition_key: &str) {
        if let Some(parts) = self.heart.get() {
            parts.master.pause_acquisition(acquisition_key);
        }
    }

    /// One heart's or play's gate, built before any source runs: R from the album the person
    /// listened from (their most recent played context, else their most recent listed one, else
    /// every context, ranked by the kind of release; contexts that disagree on the ISRC picked by
    /// the heard answer alone, else their overlap), then what the heard audio's own AcoustID answer
    /// says of it (R stays, R becomes the recording that played, nothing proves which recording
    /// played, or another song played, whose video is refused for the song), the catalog's clip in
    /// its place with AcoustID off or unable to read the sample. A heart nobody played imitates a
    /// play first ([`Self::build_heart_gate_for`]). Imports, family requests, replacements and Find
    /// songs picks have no heard audio: their gate carries R alone. A busy answer, an unsettled
    /// clip check, or nothing that could prove a copy until a play holds before any source runs;
    /// a family request never holds, and goes on with what is known.
    pub async fn build_heart_gate(
        &self,
        provider: &str,
        external_id: &str,
        user: &str,
        origin: AcquisitionOrigin,
        heard: Option<HeardRecord>,
        prints: &mut ClipPrints,
    ) -> GateBuild {
        self.build_heart_gate_with(provider, external_id, user, origin, heard, prints, None, None)
            .await
    }

    /// [`Self::build_heart_gate`] with R already known (an album track's own recording), so no
    /// album context is read for it; what was heard is read against that R. `known_seconds`: the
    /// length the caller knows the track by (an album track's catalog length, a replacement's
    /// stated one), the gate's expectation when it is positive.
    #[allow(clippy::too_many_arguments)] // the gate's facts, its prints and the R it is held to
    pub async fn build_heart_gate_with(
        &self,
        provider: &str,
        external_id: &str,
        user: &str,
        origin: AcquisitionOrigin,
        heard: Option<HeardRecord>,
        prints: &mut ClipPrints,
        known_r: Option<HeardRecording>,
        known_seconds: Option<i32>,
    ) -> GateBuild {
        let known_seconds = known_seconds
            .filter(|seconds| *seconds > 0)
            .and_then(|seconds| u32::try_from(seconds).ok());
        let holder = Holder {
            user: user.trim().to_string(),
            heard,
            ..Default::default()
        };
        self.build_heart_gate_for(
            provider,
            external_id,
            &holder,
            origin,
            prints,
            known_r,
            known_seconds,
            None,
            ClipAsk::default(),
        )
        .await
        .0
    }

    /// One holder's gate, as [`Self::build_heart_gate_with`] builds it, with what its imitation of
    /// a play left on the holder. A heart (origin `Heart`) whose holder has no record imitates a
    /// play before R is built, where a real play's record is read: the video a play's start would
    /// take, its whole stream, its record Octo's own ([`imitate`]). That record is read as a heard
    /// one is, and kept only on a reading that proves it (R stays, R becomes a recording that
    /// fits, or a person's chosen video becomes another recording, the clip's "this song");
    /// another song refuses the video and the next one is imitated, a video proven another take
    /// of the routing's own catalog track is marked for every routing of it and the next one is
    /// imitated, and anything else drops it and the heart is judged by R alone. A record Octo
    /// made that the holder still carries is read again
    /// while the song plays its video. The videos tried (the holder's, and those of the person in
    /// every hold of the song) count toward [`IMITATION_VIDEOS`]. A real play's record is read as
    /// it always was, and clears what an imitation left. `lane_wait` is told when the imitation
    /// waits for its turn. `known_seconds` is the length the caller knows the track by: the gate's
    /// expectation, and what its R is asked with. `ask` is what the catalog's clip may ask; every
    /// clip check the build read comes back with it, in order.
    #[allow(clippy::too_many_arguments)] // the gate's facts, its prints, its R and the lane's word
    pub async fn build_heart_gate_for(
        &self,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        origin: AcquisitionOrigin,
        prints: &mut ClipPrints,
        known_r: Option<HeardRecording>,
        known_seconds: Option<u32>,
        lane_wait: Option<&LaneWait>,
        ask: ClipAsk,
    ) -> (GateBuild, Imitated, Vec<GateClipRead>) {
        self.build_heart_gate_for_with_fallback(
            provider,
            external_id,
            holder,
            origin,
            prints,
            known_r,
            known_seconds,
            lane_wait,
            ask,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn build_heart_gate_for_with_fallback(
        &self,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        origin: AcquisitionOrigin,
        prints: &mut ClipPrints,
        known_r: Option<HeardRecording>,
        known_seconds: Option<u32>,
        lane_wait: Option<&LaneWait>,
        ask: ClipAsk,
        allow_catalog_fallback: bool,
    ) -> (GateBuild, Imitated, Vec<GateClipRead>) {
        let (built, imitated, reads) = self
            .build_gate_before_clip(
                provider,
                external_id,
                holder,
                origin,
                prints,
                known_r,
                known_seconds,
                lane_wait,
                ask,
                allow_catalog_fallback,
            )
            .await;
        let built = self.keyless_clip_step(external_id, origin, built, prints).await;
        (built, imitated, reads)
    }

    /// Everything a gate's build reads before the keyless clip step: the doc of
    /// [`Self::build_heart_gate_for`] describes it.
    #[allow(clippy::too_many_arguments)] // the gate's facts, its prints, its R and the lane's word
    async fn build_gate_before_clip(
        &self,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        origin: AcquisitionOrigin,
        prints: &mut ClipPrints,
        known_r: Option<HeardRecording>,
        known_seconds: Option<u32>,
        lane_wait: Option<&LaneWait>,
        ask: ClipAsk,
        allow_catalog_fallback: bool,
    ) -> (GateBuild, Imitated, Vec<GateClipRead>) {
        let mut clip = GateClip::new(ask);
        let personal = matches!(
            origin,
            AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart | AcquisitionOrigin::Play
        );
        let heard = holder.heard.clone().filter(|_| personal);
        let mut gate = HeartGate {
            user: holder.user.trim().to_string(),
            origin,
            r: None,
            heard: heard.clone(),
            heard_seconds: None,
            expected_seconds: ExpectedSeconds::NotComputed,
            legacy_heard_seconds: None,
            keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
            reading: HeardReading::NotHeard,
        };
        let Some(parts) = self.heart.get().cloned().map(Arc::new) else {
            gate.r = known_r;
            return (GateBuild::Ready(gate), Imitated::of(holder), Vec::new());
        };
        // A real play of the song wins over an imitation of one, whoever built the holder (a
        // saved Lidarr gate's rebuild carries no record).
        let heard =
            if origin == AcquisitionOrigin::Heart && heard.as_ref().is_none_or(|record| record.server_made) {
                parts
                    .registry
                    .heard_by(external_id, &holder.user)
                    .filter(|record| !record.server_made)
                    .or(heard)
            } else {
                heard
            };
        gate.heard = heard.clone();
        let Some(shared) = parts.registry.resolve_song(external_id, personal) else {
            gate.r = known_r;
            return (GateBuild::Ready(gate), Imitated::of(holder), Vec::new());
        };
        let routing = shared.snapshot();
        // A discovery row pinned to SoundCloud or Bandcamp is its own source's exact recording:
        // its gate is ready without a catalog identity or clip to wait for. The file from that
        // pinned source is accepted at download time; any lossless source before it is judged as
        // it always was.
        if personal && routing.has_stream_ref() {
            gate.r = known_r;
            gate.expected_seconds = match known_seconds.or_else(|| {
                routing
                    .duration
                    .filter(|seconds| *seconds > 0)
                    .and_then(|seconds| u32::try_from(seconds).ok())
            }) {
                Some(seconds) => ExpectedSeconds::Some(seconds),
                None => ExpectedSeconds::NotComputed,
            };
            let imitated = if origin == AcquisitionOrigin::Heart {
                Imitated::default()
            } else {
                Imitated::of(holder)
            };
            return (GateBuild::Ready(gate), imitated, Vec::new());
        }
        // The expectation before R: the heart's catalog search is asked with it. A length the
        // caller knows the track by stands; else the chain, where a catalog that could not
        // answer holds a gate whose person would hold for Deezer, and a resume runs it again.
        let pre_r = match known_seconds {
            Some(seconds) => ExpectedOutcome::Value(seconds),
            None => {
                let lengths = self.length_catalog();
                pre_r_expected(&ExpectedContext {
                    routing: &routing,
                    isrc: isrc_of(None, &routing),
                    heard_catalog: None,
                    catalog: lengths.as_deref(),
                    gated: waits_for_catalog(origin),
                    bulk_first: asks_bulk_first(origin),
                })
                .await
            }
        };
        if pre_r == ExpectedOutcome::Wait {
            let held = hold(gate, WaitingFor::Deezer, waiting_line(WaitingFor::Deezer), None);
            return (held, Imitated::of(holder), Vec::new());
        }
        let song = heart_song(&routing, pre_r.seconds());
        let min = self.min_score();
        let imitates = origin == AcquisitionOrigin::Heart
            && !routing.has_stream_ref()
            && heard.as_ref().is_none_or(|record| record.server_made);
        if !imitates {
            // A real play's record clears what an imitation of a play left.
            let imitated = if origin == AcquisitionOrigin::Heart {
                Imitated::default()
            } else {
                Imitated::of(holder)
            };
            let built = self
                .read_gate(
                    &parts,
                    external_id,
                    &holder.user,
                    origin,
                    gate,
                    heard,
                    &routing,
                    &song,
                    prints,
                    known_r,
                    known_seconds,
                    pre_r,
                    min,
                    personal,
                    &mut clip,
                    allow_catalog_fallback,
                )
                .await;
            return (built, imitated, clip.reads);
        }
        gate.heard = None;
        let (built, imitated) = self
            .imitated_gate(
                &parts,
                provider,
                external_id,
                holder,
                gate,
                heard,
                &shared,
                &song,
                prints,
                known_r,
                known_seconds,
                pre_r,
                min,
                lane_wait,
                &mut clip,
            )
            .await;
        (built, imitated, clip.reads)
    }

    /// A heart nobody played: the record Octo's imitation of a play made (or the one the holder
    /// still carries, while the song plays its video), read as a heard record is, until one is
    /// kept, YouTube has nothing more for it, a tried video comes back, or [`IMITATION_VIDEOS`]
    /// were tried. A video another song refused, or one the take of the song's catalog track now
    /// marks, moves on to the next.
    #[allow(clippy::too_many_arguments)] // the gate's facts, its prints, its R and the lane's word
    async fn imitated_gate(
        &self,
        parts: &Arc<HeartParts>,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        gate: HeartGate,
        heard: Option<HeardRecord>,
        shared: &SharedRouting,
        song: &HeartSong,
        prints: &mut ClipPrints,
        known_r: Option<HeardRecording>,
        known_seconds: Option<u32>,
        pre_r: ExpectedOutcome,
        min: f64,
        lane_wait: Option<&LaneWait>,
        clip: &mut GateClip,
    ) -> (GateBuild, Imitated) {
        let mut imitated = Imitated {
            tries: tries_of(parts, provider, external_id, holder),
            ..Default::default()
        };
        let mut first = holder.imitation_video.clone();
        // A person already in a hold of the song is a hold's run, woken again: their imitation
        // had its turn before any fresh one still waiting, so it takes the lane ahead of them.
        let ahead = parts
            .holds
            .records_for(&track_base_key(provider, external_id))
            .iter()
            .any(|record| {
                record
                    .holders
                    .iter()
                    .any(|known| known.user.trim().eq_ignore_ascii_case(holder.user.trim()))
            });
        // A record Octo made counts only while it still is the version Octo plays for the song.
        let snapshot = shared.snapshot();
        let mut kept = heard.filter(|record| {
            record
                .source
                .video_id()
                .is_some_and(|video| made_video_holds(parts, external_id, &snapshot, video, &imitated.tries))
        });
        loop {
            let (record, copy) = match kept.take() {
                Some(record) => (record, None),
                None => {
                    if imitated.tries.len() >= IMITATION_VIDEOS {
                        info!(
                            "Imitation of {external_id}: {} videos were tried; the heart waits for a play",
                            imitated.tries.len()
                        );
                        let built = self
                            .alone(
                                parts,
                                external_id,
                                &holder.user,
                                gate,
                                shared,
                                song,
                                prints,
                                known_r,
                                known_seconds,
                                pre_r,
                                min,
                                NEVER_PLAYED,
                                clip,
                            )
                            .await;
                        return (built, imitated);
                    }
                    let asked = first.take();
                    match imitate(
                        parts,
                        provider,
                        external_id,
                        &imitated.tries,
                        asked.clone(),
                        lane_wait,
                        ahead,
                    )
                    .await
                    {
                        Imitation::Heard { record, copy } => {
                            // A tried video that comes back (never the one a first gone answer
                            // waited on, which is read once more) means nothing new was found.
                            // This bounds the loop whatever the pick's filters do: `add_try`
                            // never counts a video twice, so a tried video adds no try.
                            if let Some(video) = record.source.video_id()
                                && comes_back(&imitated.tries, asked.as_deref(), video)
                            {
                                info!(
                                    "Imitation of {external_id}: video {video} was tried already; the heart waits for a play"
                                );
                                drop(copy);
                                let built = self
                                    .alone(
                                        parts,
                                        external_id,
                                        &holder.user,
                                        gate,
                                        shared,
                                        song,
                                        prints,
                                        known_r,
                                        known_seconds,
                                        pre_r,
                                        min,
                                        NEVER_PLAYED,
                                        clip,
                                    )
                                    .await;
                                return (built, imitated);
                            }
                            (record, copy)
                        }
                        Imitation::NoVideo { skipped } => {
                            let line = if skipped { NEVER_PLAYED } else { NO_VIDEO_YET };
                            let built = self
                                .alone(
                                    parts,
                                    external_id,
                                    &holder.user,
                                    gate,
                                    shared,
                                    song,
                                    prints,
                                    known_r,
                                    known_seconds,
                                    pre_r,
                                    min,
                                    line,
                                    clip,
                                )
                                .await;
                            return (built, imitated);
                        }
                        Imitation::Busy => {
                            imitated.busy = true;
                            let built = self
                                .alone(
                                    parts,
                                    external_id,
                                    &holder.user,
                                    gate,
                                    shared,
                                    song,
                                    prints,
                                    known_r,
                                    known_seconds,
                                    pre_r,
                                    min,
                                    IMITATION_WAITS,
                                    clip,
                                )
                                .await;
                            return (built, imitated);
                        }
                        Imitation::GoneOnce(video) => {
                            add_try(&mut imitated.tries, &video);
                            imitated.video = Some(video);
                            let built = hold(gate, WaitingFor::Shim, waiting_line(WaitingFor::Shim), None);
                            return (built, imitated);
                        }
                        Imitation::Unprinted(video) => {
                            add_try(&mut imitated.tries, &video);
                            continue;
                        }
                    }
                }
            };
            let video = record.source.video_id().map(str::to_string);
            let mut made = gate.clone();
            made.heard = Some(record.clone());
            let routing = shared.snapshot();
            let built = self
                .read_gate(
                    parts,
                    external_id,
                    &holder.user,
                    AcquisitionOrigin::Heart,
                    made,
                    Some(record),
                    &routing,
                    song,
                    prints,
                    known_r.clone(),
                    known_seconds,
                    pre_r,
                    min,
                    true,
                    clip,
                    false,
                )
                .await;
            match built {
                // Octo's record proved nothing, or was another song or another take: it is
                // dropped, and its copy's hold goes.
                GateBuild::Ready(read) if read.heard.is_none() => {
                    drop(copy);
                    if let Some(video) = &video {
                        add_try(&mut imitated.tries, video);
                    }
                    // Another song, or a video the take of the song's catalog track now marks for
                    // a routing no choice holds: the next video is imitated while tries remain.
                    if read.reading == HeardReading::AnotherSong
                        || video
                            .as_deref()
                            .is_some_and(|video| now_marked(parts, shared, video))
                    {
                        continue;
                    }
                    return (self.by_r_alone(read, NEVER_PLAYED), imitated);
                }
                built => {
                    imitated.copy = copy;
                    return (built, imitated);
                }
            }
        }
    }

    /// The heart's gate judged by R alone, R built now: [`Self::by_r_alone`] of a ready gate.
    #[allow(clippy::too_many_arguments)] // the gate's facts, its prints, its R and its line
    async fn alone(
        &self,
        parts: &Arc<HeartParts>,
        external_id: &str,
        user: &str,
        mut gate: HeartGate,
        shared: &SharedRouting,
        song: &HeartSong,
        prints: &mut ClipPrints,
        known_r: Option<HeardRecording>,
        known_seconds: Option<u32>,
        pre_r: ExpectedOutcome,
        min: f64,
        line: &str,
        clip: &mut GateClip,
    ) -> GateBuild {
        gate.heard = None;
        let routing = shared.snapshot();
        match self
            .read_gate(
                parts,
                external_id,
                user,
                AcquisitionOrigin::Heart,
                gate,
                None,
                &routing,
                song,
                prints,
                known_r,
                known_seconds,
                pre_r,
                min,
                true,
                clip,
                false,
            )
            .await
        {
            GateBuild::Ready(gate) => self.by_r_alone(gate, line),
            held => held,
        }
    }

    /// A heart judged by R alone, nothing heard: ready while something can accept a file (R names
    /// a recording and AcoustID is usable now, not only switched on; keyless, R names a title and
    /// an artist and the build's exit step decides), else held "not yet proven"
    /// with `line` until a play, or until AcoustID is usable again.
    fn by_r_alone(&self, mut gate: HeartGate, line: &str) -> GateBuild {
        gate.heard = None;
        gate.reading = HeardReading::NotHeard;
        if !self.client.is_on() {
            // Keyless the catalog's clip is what proves a file, and R only needs a title and an
            // artist to ask it: the build's exit step holds the gate if nothing can accept.
            let named = gate
                .r
                .as_ref()
                .is_some_and(|r| !r.title.trim().is_empty() && !r.artist.trim().is_empty());
            if named {
                return GateBuild::Ready(gate);
            }
            return hold(gate, WaitingFor::NotYetProven, line, None);
        }
        let nothing_accepts = gate.r.as_ref().is_none_or(|r| r.ids.is_empty());
        if nothing_accepts {
            return hold(gate, WaitingFor::NotYetProven, line, None);
        }
        GateBuild::Ready(gate)
    }

    /// The one place a keyless build gets its catalog clip, run on every build's result so no exit
    /// can skip it. Only a `Ready` gate of a person's own origin (heart, hearted album, play) is
    /// touched, and only while no AcoustID key is usable: a keyed build, and every gate of another
    /// origin, comes back as it was (a keyed build never asks the clip anything). The clip is
    /// `gate_clip`'s, memoized by it, asked at most once per song and R. A found clip is kept on
    /// the gate (and its print seeds `prints.clip`); a busy catalog or an unprintable clip holds the
    /// gate; a clip that could not be read leaves `NotAsked`. Then a gate with no heard audio that
    /// nothing can accept (the clip names no version and R names no recording) holds "not yet
    /// proven", a play included: a play whose gate holds fetches nothing.
    async fn keyless_clip_step(
        &self,
        external_id: &str,
        origin: AcquisitionOrigin,
        built: GateBuild,
        prints: &mut ClipPrints,
    ) -> GateBuild {
        let GateBuild::Ready(mut gate) = built else {
            return built;
        };
        let personal = matches!(
            origin,
            AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart | AcquisitionOrigin::Play
        );
        if self.client.is_on() || !personal || !matches!(gate.keyless_clip, KeylessClip::NotAsked) {
            return GateBuild::Ready(gate);
        }
        let Some(parts) = self.heart.get().cloned() else {
            return GateBuild::Ready(gate);
        };
        if parts
            .registry
            .peek_song(external_id)
            .is_some_and(|routing| routing.lock().has_stream_ref())
        {
            return GateBuild::Ready(gate);
        }
        let (Some(routing), Some(r)) = (
            parts
                .registry
                .peek_song(external_id)
                .map(|shared| shared.snapshot()),
            gate.r.clone(),
        ) else {
            return self.keyless_accepts(gate);
        };
        let background = Lane::for_gate(origin) == Lane::Background;
        match parts
            .clip
            .gate_clip(&routing, &r, as_i32(&gate.expected_seconds), background)
            .await
        {
            // The CDN refused the clip (`gate_clip` answers `Ok(NotAsked)`): the gate stays unasked
            // and is built again later; with R naming no recording nothing else can prove a file.
            Ok(KeylessClip::NotAsked) => {
                debug!("the catalog's clip of {external_id} could not be read");
                if clip_refused(&gate) {
                    return hold(gate, WaitingFor::NotYetProven, CLIP_NOT_READ_YET, None);
                }
            }
            Ok(found) => {
                if let KeylessClip::Found(facts) = &found
                    && prints.clip.is_none()
                {
                    prints.clip = Some(facts.print.clone());
                }
                gate.keyless_clip = found;
            }
            Err(ClipReading::Busy(waiting)) => {
                return hold(gate, waiting, waiting_line(waiting), None);
            }
            Err(ClipReading::Unprinted) => {
                return hold(gate, ClipReading::UNPRINTED_WAITS_FOR, SOUND_NOT_READ, None);
            }
            Err(other) => {
                debug!("the catalog's clip of {external_id} read {other:?}; it is left unasked");
            }
        }
        self.keyless_accepts(gate)
    }

    /// A keyless gate with no heard audio holds "not yet proven" when nothing can accept a file
    /// for it; any other keyless gate is ready. A heard gate always passes: its heard audio is
    /// the proof, and the clip only checks the version.
    fn keyless_accepts(&self, gate: HeartGate) -> GateBuild {
        if matches!(gate.reading, HeardReading::NotHeard) && !keyless::can_accept(&gate) {
            return hold(gate, WaitingFor::NotYetProven, NEEDS_ACOUST_ID, None);
        }
        GateBuild::Ready(gate)
    }

    /// Whether the record Octo made of `video` for `user` is still the version Octo plays for the
    /// song under `external_id`: the video a play's start takes now, or, while that video is one
    /// this person's imitation may not take (by the videos they tried in every hold of the song
    /// and in the chain that runs for them), any video it may take.
    pub(crate) fn still_made_video(
        &self,
        provider: &str,
        external_id: &str,
        user: &str,
        video: &str,
    ) -> bool {
        let Some(parts) = self.heart.get() else {
            return false;
        };
        let Some(shared) = parts.registry.resolve_song(external_id, false) else {
            return false;
        };
        let holder = Holder {
            user: user.trim().to_string(),
            ..Default::default()
        };
        let tried = tries_of(parts, provider, external_id, &holder);
        made_video_holds(parts, external_id, &shared.snapshot(), video, &tried)
    }

    /// What a record of the song (`heard`, the person's own or Octo's) says of R, read before
    /// any source runs, R built from the catalog unless `known_r` gives it.
    #[allow(clippy::too_many_arguments)] // the gate's facts, its record, its song and its prints
    async fn read_gate(
        &self,
        parts: &Arc<HeartParts>,
        external_id: &str,
        user: &str,
        origin: AcquisitionOrigin,
        mut gate: HeartGate,
        heard: Option<HeardRecord>,
        routing: &SoulseekRouting,
        song: &HeartSong,
        prints: &mut ClipPrints,
        known_r: Option<HeardRecording>,
        known_seconds: Option<u32>,
        pre_r: ExpectedOutcome,
        min: f64,
        personal: bool,
        clip: &mut GateClip,
        allow_catalog_fallback: bool,
    ) -> GateBuild {
        // The reading below takes its parts, routing and song as its own.
        let parts = Arc::clone(parts);
        let routing = routing.clone();
        let song = song.clone();
        let made = heard.as_ref().is_some_and(|record| record.server_made);

        // What was heard is read first: its answer is what picks between album contexts that
        // disagree on the ISRC.
        let mut heard_answer = None;
        if let Some(record) = &heard {
            // The heard audio's own length as soon as the record is known: its record's, the
            // video's, the shim's facts of it. No samples here: the heard print the lookup below
            // reads may name it, so the whole song is never printed twice for one gate.
            let lengths = HeardLengthContext {
                registry: &parts.registry,
                facts: self.resolver(),
                samples: None,
            };
            gate.heard_seconds = heard_seconds(&lengths, external_id, &record.source, Some(record))
                .await
                .and_then(|seconds| i32::try_from(seconds).ok());
            match self
                .heard_lookup(&parts, gate.heard_seconds, record, prints)
                .await
            {
                HeardLookup::Read(outcome, seconds) => {
                    gate.heard_seconds = gate.heard_seconds.or(seconds);
                    heard_answer = Some(outcome);
                }
                HeardLookup::ShimBusy => {
                    return hold(gate, WaitingFor::Shim, waiting_line(WaitingFor::Shim), None);
                }
                HeardLookup::Gone => {}
            }
        }
        if heard_answer == Some(AcoustIdOutcome::Busy) {
            gate.reading = HeardReading::Busy;
            let line = if made {
                HEARD_LOOKUP_BUSY_BY_OCTO
            } else {
                HEARD_LOOKUP_BUSY
            };
            return hold(gate, WaitingFor::AcoustId, line, None);
        }

        let known = match known_r {
            Some(r) => Ok(r),
            None => {
                self.catalog_r(
                    &parts,
                    external_id,
                    user,
                    &song,
                    heard_answer.as_ref(),
                    min,
                    origin,
                )
                .await
            }
        };
        let catalog = match known {
            Ok(catalog) => catalog,
            // A family request never holds, and an import past its music-database wait limit falls
            // back to the routing's names alone, marked as checked by names only.
            Err(_)
                if origin == AcquisitionOrigin::Request
                    || (origin == AcquisitionOrigin::Import && allow_catalog_fallback) =>
            {
                HeardRecording {
                    names_only: true,
                    ..named_r(&song)
                }
            }
            Err(HeartBusy::MusicBrainz(question)) => {
                return hold(
                    gate,
                    WaitingFor::MusicBrainz,
                    waiting_line(WaitingFor::MusicBrainz),
                    Some(question),
                );
            }
            Err(HeartBusy::Deezer) => {
                return hold(gate, WaitingFor::Deezer, waiting_line(WaitingFor::Deezer), None);
            }
        };
        gate.r = Some(catalog.clone());
        // The gate's own expectation: a length the caller knows the track by, else the routing's
        // catalog length, else R's catalog track's, else the chain before R.
        gate.expected_seconds = match known_seconds {
            Some(seconds) => ExpectedSeconds::Some(seconds),
            None => after_r(&routing, pre_r, catalog.catalog_seconds).stored(),
        };
        if !personal {
            return GateBuild::Ready(gate);
        }

        let (Some(record), Some(outcome)) = (heard, heard_answer) else {
            if let Some(record) = gate.heard.clone() {
                if record.server_made {
                    // The song's YouTube audio Octo streamed is gone with no whole print kept:
                    // only the catalog's clip can say what it is.
                    return self
                        .made_clip(
                            &parts,
                            external_id,
                            gate,
                            &record,
                            &routing,
                            &catalog,
                            prints,
                            None,
                            clip,
                        )
                        .await;
                }
                // The heard audio is gone with no whole print kept: nothing can prove which
                // recording played.
                gate.reading = HeardReading::OnlyHeardOrMaster;
                return GateBuild::Ready(gate);
            }
            // A play, a hearted album's track and a heart with nothing heard are judged against R
            // alone; the heart's chain settles what waits for a play.
            return GateBuild::Ready(gate);
        };

        let reading = read_heard_answer(&outcome, &catalog, min);
        // The take of the routing's own catalog track, by a re-read of this record's answer alone
        // (Octo's record or a person's real play; nothing is asked): a marked video proven one of
        // the track's own recordings is unmarked, then pinned where the take marks the pin.
        reread_takes(
            &parts,
            external_id,
            &record,
            &routing,
            &catalog,
            &outcome,
            &reading,
            min,
        );
        match reading {
            HeardAnswerReading::Busy => {
                gate.reading = HeardReading::Busy;
                hold(gate, WaitingFor::AcoustId, HEARD_LOOKUP_BUSY, None)
            }
            HeardAnswerReading::NeedsClip if record.server_made => {
                self.made_clip(
                    &parts,
                    external_id,
                    gate,
                    &record,
                    &routing,
                    &catalog,
                    prints,
                    Some(&outcome),
                    clip,
                )
                .await
            }
            HeardAnswerReading::NeedsClip => {
                let lengths = ClipLengths {
                    heard: gate.heard_seconds,
                    expected: as_i32(&gate.expected_seconds),
                };
                let read = parts
                    .clip
                    .read_with(
                        &routing,
                        &catalog,
                        &record,
                        prints,
                        lengths,
                        clip.ask,
                        Some(&outcome),
                    )
                    .await;
                let reading = read.reading;
                let (video, question) = (read.video.clone(), read.question.clone());
                clip.reads.push(GateClipRead {
                    made: false,
                    read,
                    answer: CheckedAnswer::of(&outcome),
                });
                gate.reading = HeardReading::Clip(reading);
                match reading {
                    ClipReading::ThisSong => GateBuild::Ready(gate),
                    ClipReading::AnotherSongOrTake => {
                        // Never for every user: a live take of this song reads the same. A copy
                        // fetched ahead is refused by the video it was made from.
                        if let Some(video) = &video {
                            parts.rejected.deny_for_heart(
                                external_id,
                                &catalog,
                                Some(YOUTUBE_PEER),
                                Some(video),
                                ANOTHER_SONG_OR_TAKE,
                            );
                        }
                        hold(gate, WaitingFor::AcoustIdOff, ANOTHER_SONG_OR_TAKE, None)
                    }
                    // Keep anyway is offered either way; the line says AcoustID is off only while
                    // it is, whatever this lookup's own outcome was.
                    // Keyless, a clip that proves nothing of the heard audio is not a reason to
                    // hold: the heard audio is the proof, the exit step checks the file's version
                    // by the catalog clip, and a file is judged by the heard print.
                    ClipReading::Unclear | ClipReading::NoClip if !self.client.is_on() => {
                        GateBuild::Ready(gate)
                    }
                    ClipReading::Unclear | ClipReading::NoClip => {
                        hold(gate, WaitingFor::AcoustIdOff, COULD_NOT_TELL, None)
                    }
                    // A busy MusicBrainz holds on its question, whose answer resumes the hold.
                    ClipReading::Busy(waiting) => hold(gate, waiting, waiting_line(waiting), question),
                    ClipReading::Unprinted => {
                        hold(gate, ClipReading::UNPRINTED_WAITS_FOR, SOUND_NOT_READ, None)
                    }
                }
            }
            HeardAnswerReading::AnotherSong if record.server_made => {
                // The video Octo imitated is another song: refused for the song (unpinned), and
                // the next video is imitated.
                if let Some(video) = record.source.video_id() {
                    info!(
                        "Imitation of {external_id}: video {video} is another song; it is refused for the song"
                    );
                    parts.registry.refuse_video(external_id, video);
                    parts.registry.refuse_song_video(&song.artist, &song.title, video);
                }
                gate.heard = None;
                gate.reading = HeardReading::AnotherSong;
                GateBuild::Ready(gate)
            }
            HeardAnswerReading::AnotherSong => {
                if let Some(video) = record.source.video_id() {
                    info!(
                        "What played for {external_id} was another song; its video {video} is refused for the song"
                    );
                    parts.registry.refuse_video(external_id, video);
                    parts.registry.refuse_song_video(&song.artist, &song.title, video);
                }
                gate.reading = HeardReading::AnotherSong;
                if catalog.ids.is_empty() {
                    return hold(gate, WaitingFor::NotYetProven, ANOTHER_SONG_PLAYED, None);
                }
                GateBuild::Ready(gate)
            }
            HeardAnswerReading::RStays { tag } => {
                // A file kept as heard claims only the codes the heard answer proves are this
                // recording's own.
                if let (Some(id), AcoustIdOutcome::Answered(answer), Some(r)) =
                    (&tag, &outcome, gate.r.as_mut())
                {
                    r.tag_isrcs = heard_codes(answer, id);
                }
                // The catalog's own recording, proven by the sound of this very video.
                if !catalog.ids.is_empty()
                    && let (Some(id), AcoustIdOutcome::Answered(answer)) = (&tag, &outcome)
                {
                    let isrcs = gate.r.as_ref().map(|r| r.tag_isrcs.clone()).unwrap_or_default();
                    prove(&parts, external_id, &record, id, credit_ids(answer, id), isrcs);
                }
                gate.reading = HeardReading::RStays { tag };
                GateBuild::Ready(gate)
            }
            HeardAnswerReading::Becomes(dominant) => {
                // Octo's own pick of a video that is another recording than the catalog's is not
                // the song asked for: its record is dropped, and the heart goes by R alone, once
                // the proof that the video is another take of the routing's own catalog track has
                // run (a busy proof holds with the record). A person's choice of that video is
                // followed, as a play follows it.
                if record.server_made && !catalog.ids.is_empty() && !chosen_video(&parts, &routing, &record) {
                    if let Some(held) = self
                        .other_take(
                            &parts,
                            external_id,
                            &gate,
                            &record,
                            &routing,
                            &catalog,
                            &outcome,
                            min,
                            prints,
                        )
                        .await
                    {
                        return held;
                    }
                    info!(
                        "Imitation of {external_id}: the video is the recording {}, not the catalog's; it is not kept",
                        dominant.id
                    );
                    gate.heard = None;
                    gate.reading = HeardReading::NotHeard;
                    return GateBuild::Ready(gate);
                }
                // With no catalog identity the recording that played becomes R only when its
                // length fits the song's.
                let fits = match (dominant.duration_seconds, as_i32(&gate.expected_seconds)) {
                    (Some(length), Some(heard)) if catalog.ids.is_empty() => {
                        length_fits(length, f64::from(heard))
                    }
                    _ => true,
                };
                let AcoustIdOutcome::Answered(answer) = &outcome else {
                    gate.reading = HeardReading::OnlyHeardOrMaster;
                    return GateBuild::Ready(gate);
                };
                if !fits {
                    if record.server_made {
                        return self
                            .made_clip(
                                &parts,
                                external_id,
                                gate,
                                &record,
                                &routing,
                                &catalog,
                                prints,
                                Some(&outcome),
                                clip,
                            )
                            .await;
                    }
                    gate.reading = HeardReading::OnlyHeardOrMaster;
                    return GateBuild::Ready(gate);
                }
                match self.became_r(&parts, answer, &dominant, &catalog, min).await {
                    Ok((r, tag)) => {
                        info!(
                            "What played for {external_id} was the recording {}; it is what the heart keeps",
                            dominant.id
                        );
                        // Only a real play proves its recording for the song's rows.
                        if !record.server_made
                            && let Some(id) = &tag
                        {
                            prove(
                                &parts,
                                external_id,
                                &record,
                                id,
                                r.artist_ids.clone(),
                                r.tag_isrcs.clone(),
                            );
                        }
                        gate.r = Some(r);
                        gate.reading = HeardReading::RBecame { tag };
                        GateBuild::Ready(gate)
                    }
                    Err(HeartBusy::MusicBrainz(question)) => hold(
                        gate,
                        WaitingFor::MusicBrainz,
                        waiting_line(WaitingFor::MusicBrainz),
                        Some(question),
                    ),
                    Err(HeartBusy::Deezer) => {
                        hold(gate, WaitingFor::Deezer, waiting_line(WaitingFor::Deezer), None)
                    }
                }
            }
            HeardAnswerReading::OnlyHeardOrMaster if record.server_made => {
                self.made_clip(
                    &parts,
                    external_id,
                    gate,
                    &record,
                    &routing,
                    &catalog,
                    prints,
                    Some(&outcome),
                    clip,
                )
                .await
            }
            HeardAnswerReading::OnlyHeardOrMaster => {
                gate.reading = HeardReading::OnlyHeardOrMaster;
                GateBuild::Ready(gate)
            }
        }
    }

    /// The catalog's clip on a record Octo made: its "this song" keeps the record; another song
    /// or take refuses the video for this heart and drops the record, which stops the imitation;
    /// a clip that could not tell, or no clip, drops it; a busy clip holds with it, on the
    /// MusicBrainz question it waits on when that is what it waits for. `acoust_id` is AcoustID's
    /// answer for the record's print, when one was read.
    #[allow(clippy::too_many_arguments)] // the gate, the record and what the clip reads
    async fn made_clip(
        &self,
        parts: &HeartParts,
        external_id: &str,
        mut gate: HeartGate,
        record: &HeardRecord,
        routing: &SoulseekRouting,
        catalog: &HeardRecording,
        prints: &mut ClipPrints,
        acoust_id: Option<&AcoustIdOutcome>,
        clip: &mut GateClip,
    ) -> GateBuild {
        let lengths = ClipLengths {
            heard: gate.heard_seconds,
            expected: as_i32(&gate.expected_seconds),
        };
        let read = parts
            .clip
            .read_with(routing, catalog, record, prints, lengths, clip.ask, acoust_id)
            .await;
        let reading = read.reading;
        let (video, question) = (read.video.clone(), read.question.clone());
        clip.reads.push(GateClipRead {
            made: true,
            read,
            answer: acoust_id.and_then(CheckedAnswer::of),
        });
        match reading {
            ClipReading::ThisSong => {
                if !self.client.is_on() {
                    match self.take_version(parts, &gate, routing, prints).await {
                        TakeVersion::Version(title) => {
                            info!("Imitation of {external_id}: the take sounds like {title}; it is not kept");
                            gate.heard = None;
                            gate.reading = HeardReading::NotHeard;
                            return GateBuild::Ready(gate);
                        }
                        TakeVersion::Hold(held) => return *held,
                        TakeVersion::Song => {}
                    }
                }
                gate.reading = HeardReading::Clip(reading);
                GateBuild::Ready(gate)
            }
            ClipReading::AnotherSongOrTake => {
                // Never for every user: a live take of this song reads the same. A copy is
                // refused by the video it was made from.
                if let Some(video) = &video {
                    info!(
                        "Imitation of {external_id}: video {video} is another song or take by the catalog's clip"
                    );
                    parts.rejected.deny_for_heart(
                        external_id,
                        catalog,
                        Some(YOUTUBE_PEER),
                        Some(video),
                        ANOTHER_SONG_OR_TAKE_BY_OCTO,
                    );
                }
                gate.heard = None;
                gate.reading = HeardReading::Clip(ClipReading::AnotherSongOrTake);
                GateBuild::Ready(gate)
            }
            ClipReading::Busy(waiting) => {
                gate.reading = HeardReading::Clip(reading);
                hold(gate, waiting, waiting_line(waiting), question)
            }
            ClipReading::Unclear | ClipReading::NoClip | ClipReading::Unprinted => {
                info!("Imitation of {external_id}: the catalog's clip proves nothing of it; it is not kept");
                gate.heard = None;
                gate.reading = HeardReading::NotHeard;
                GateBuild::Ready(gate)
            }
        }
    }

    /// What the catalog says of the take Octo made while keyless: the gate's clip names a version
    /// that the take's print is nearer than the song's own clip (it is dropped), the clip is
    /// busy or unprintable (the gate holds), or nothing reads (the take stays). A clip that could
    /// not be read keeps the take.
    async fn take_version(
        &self,
        parts: &HeartParts,
        gate: &HeartGate,
        routing: &SoulseekRouting,
        prints: &mut ClipPrints,
    ) -> TakeVersion {
        let Some(r) = gate.r.clone() else {
            return TakeVersion::Song;
        };
        let background = Lane::for_gate(gate.origin) == Lane::Background;
        let found = match parts
            .clip
            .gate_clip(routing, &r, as_i32(&gate.expected_seconds), background)
            .await
        {
            Ok(KeylessClip::Found(found)) => found,
            Ok(_) => return TakeVersion::Song,
            Err(ClipReading::Busy(waiting)) => {
                return TakeVersion::Hold(Box::new(hold(gate.clone(), waiting, waiting_line(waiting), None)));
            }
            Err(ClipReading::Unprinted) => {
                return TakeVersion::Hold(Box::new(hold(
                    gate.clone(),
                    ClipReading::UNPRINTED_WAITS_FOR,
                    SOUND_NOT_READ,
                    None,
                )));
            }
            Err(_) => return TakeVersion::Song,
        };
        if prints.clip.is_none() {
            prints.clip = Some(found.print.clone());
        }
        let seconds = self.settings.current().soulseek.effective_fingerprint_seconds();
        let Some(take) = reference_print(parts, gate, seconds).await else {
            return TakeVersion::Song;
        };
        match found.nearest(keyless::keyless_print(&take)) {
            Some(title) => TakeVersion::Version(title),
            None => TakeVersion::Song,
        }
    }

    /// Whether Octo's own video of `record` is another take of the routing's own catalog track,
    /// on a reading whose dominant recording is not the catalog R's (`outcome`, read against
    /// `catalog`). Two proofs, both about the routing's own ISRC and never about R: AcoustID's
    /// answer, read against every recording MusicBrainz files under that ISRC, makes R a
    /// recording outside them that carries no copy of the code; and the clip of the catalog track
    /// carrying the code reads the video's whole audio as another song or take. Both mark the
    /// video on the take of the track, which every routing of it reads. Never for a routing a
    /// choice holds, a routing with no ISRC, or a video the take already marks. Some(hold) while
    /// MusicBrainz, Deezer or the shim does not answer: the gate holds with the record, and its
    /// resume reads the record again and runs the proof again. None otherwise: the record is
    /// dropped.
    #[allow(clippy::too_many_arguments)] // the gate, the record, what it was read against and the prints
    async fn other_take(
        &self,
        parts: &HeartParts,
        external_id: &str,
        gate: &HeartGate,
        record: &HeardRecord,
        routing: &SoulseekRouting,
        catalog: &HeardRecording,
        outcome: &AcoustIdOutcome,
        min: f64,
        prints: &mut ClipPrints,
    ) -> Option<GateBuild> {
        let video = record.source.video_id()?;
        if parts.registry.pin_guarded(routing) {
            return None;
        }
        let isrc = routing.isrc.as_deref().and_then(SongIdentity::normalize_isrc)?;
        // A video the take already marks is never proven again.
        if parts.registry.takes_for(routing).marks(video) {
            return None;
        }
        let music_brainz = self.music_brainz.clone()?;
        let questions = HeartQuestions::new(music_brainz, Arc::clone(&parts.catalog), Lane::Heart);
        let recordings: Vec<String> = match questions.code_recordings(&isrc).await {
            Ok(listed) => listed.into_iter().map(|recording| recording.id).collect(),
            Err(busy) => {
                let mut held = gate.clone();
                held.heard = Some(record.clone());
                return Some(match busy {
                    HeartBusy::MusicBrainz(question) => hold(
                        held,
                        WaitingFor::MusicBrainz,
                        waiting_line(WaitingFor::MusicBrainz),
                        Some(question),
                    ),
                    HeartBusy::Deezer => {
                        hold(held, WaitingFor::Deezer, waiting_line(WaitingFor::Deezer), None)
                    }
                });
            }
        };
        if recordings.is_empty() {
            return None;
        }
        // Proof 1: the recording AcoustID names is none MusicBrainz files under the code, and
        // carries no copy of the code.
        let by_code = isrc_r(Some(isrc.as_str()), &recordings, catalog);
        let HeardAnswerReading::Becomes(dominant) = read_heard_answer(outcome, &by_code, min) else {
            return None;
        };
        if holds_id(&recordings, &dominant.id) || carries_isrc(&dominant, &isrc) {
            return None;
        }
        // Proof 2: the clip of the track carrying the code reads the video's whole audio as
        // another song or take.
        let lengths = ClipLengths {
            heard: gate.heard_seconds,
            expected: as_i32(&gate.expected_seconds),
        };
        let clip = match parts
            .clip
            .isrc_clip(routing, catalog, &isrc, lengths, prints)
            .await
        {
            Ok(Some(clip)) => clip,
            Err(ClipReading::Busy(waiting)) => return Some(clip_wait(gate, record, waiting)),
            Ok(None) | Err(_) => return None,
        };
        let heard = match parts.clip.whole_heard(record, gate.heard_seconds, prints).await {
            // A print that stops short of the song never says another take: the clip may lie past
            // it.
            Ok((items, true)) => items,
            Err(ClipReading::Busy(waiting)) => return Some(clip_wait(gate, record, waiting)),
            Ok((_, false)) | Err(_) => return None,
        };
        let check = octo_core::fingerprint::clip_check::check(&clip, &heard);
        if !matches!(
            check.reading,
            octo_core::fingerprint::clip_check::ClipReading::OtherSongOrTake
        ) {
            return None;
        }
        if parts.registry.mark_take(external_id, video, &recordings) {
            info!(
                "Imitation of {external_id}: video {video} is another take of the catalog track {isrc} (AcoustID names the recording {}, and the track's clip reads another take); every routing of the track passes it over",
                dominant.id
            );
        }
        None
    }

    /// The heard audio's own AcoustID answer, from its whole print (topped up from the heard audio
    /// when short or missing), sent with the song's played length: the routing's, else the
    /// print's when it reached the song's end, else the length of the heard audio itself, read by
    /// one whole-song print of it (kept in `prints` for the catalog's clip). Never sent with a
    /// guessed or zero length: with none the sample reads as one AcoustID could not check, and the
    /// catalog's clip decides.
    async fn heard_lookup(
        &self,
        parts: &HeartParts,
        known: Option<i32>,
        record: &HeardRecord,
        prints_taken: &mut ClipPrints,
    ) -> HeardLookup {
        // The heard audio's own length the gate already knows; the print's and the whole-song
        // print's follow below. Never the catalog's.
        let song_seconds = known.filter(|seconds| *seconds > 0);
        let sample_id = record
            .sample_id
            .clone()
            .unwrap_or_else(|| sample_id_of(&record.source));
        let mut prints = parts.samples.prints(&sample_id).filter(|prints| prints.whole);
        if prints.is_none() {
            match parts.samples.top_up(record, song_seconds).await {
                TopUp::Ready(id) => prints = parts.samples.prints(&id),
                TopUp::Busy => return HeardLookup::ShimBusy,
                TopUp::Gone => return HeardLookup::Gone,
            }
        }
        let Some(prints) = prints else {
            return HeardLookup::Gone;
        };
        let mut seconds =
            song_seconds.or_else(|| prints.reaches_end.then_some(prints.seconds).filter(|s| *s > 0));
        if seconds.is_none() {
            // The stored print stops short of a song of unknown length: the heard audio itself
            // says how long it is.
            match parts.samples.whole_song_print(record).await {
                WholePrint::Ready(items, length) => {
                    // Kept for this very sample: a whole print of another sample is replaced.
                    if prints_taken.whole_for(&sample_id).is_none() {
                        prints_taken.keep_whole(&sample_id, items);
                    }
                    seconds = length;
                }
                WholePrint::Busy => return HeardLookup::ShimBusy,
                WholePrint::Gone | WholePrint::NotPrinted => {}
            }
        }
        let Some(seconds) = seconds else {
            debug!("The heard audio's length is not known; its sample is read by the catalog's clip");
            return HeardLookup::Read(AcoustIdOutcome::Unreadable { code: None }, None);
        };
        let outcome = self
            .client
            .lookup_answer(LookupClass::Heart, &prints.compressed, seconds)
            .await;
        HeardLookup::Read(outcome, Some(seconds))
    }

    /// R from the album contexts: the person's most recent played one, else their most recent
    /// listed one, else every context, the first by the kind of its release. Contexts that disagree
    /// on the ISRC give the one the heard answer reads clear against alone, else the overlap of
    /// their R sets. With no context, the catalog album is found from the album title. The
    /// questions go on the lane of `origin` (an import's and a replacement's on the background
    /// lane); a family request whose search by the artist's name MusicBrainz does not answer goes
    /// on with what the code lookup gave, marked as checked by names only. Each R carries its
    /// decisive artists' MusicBrainz names and aliases.
    async fn catalog_r(
        &self,
        parts: &HeartParts,
        external_id: &str,
        user: &str,
        song: &HeartSong,
        heard_answer: Option<&AcoustIdOutcome>,
        min: f64,
        origin: AcquisitionOrigin,
    ) -> Result<HeardRecording, HeartBusy> {
        let Some(music_brainz) = self.music_brainz.clone() else {
            return Ok(named_r(song));
        };
        let questions = HeartQuestions::new(music_brainz, Arc::clone(&parts.catalog), Lane::for_gate(origin));
        let questions = if origin == AcquisitionOrigin::Request {
            questions.names_when_busy()
        } else {
            questions
        };
        let contexts = parts.registry.contexts(external_id);
        let candidates = pick_contexts(&contexts, user);
        if candidates.is_empty() {
            let identity = questions.identity(song, None).await?;
            return Ok(r_of(song, &with_names(&questions, identity).await));
        }
        let mut ranked = Vec::with_capacity(candidates.len());
        for context in &candidates {
            let listed = song_in(song, context);
            let identity = questions
                .identity(&listed, Some(&context.catalog_album_id))
                .await?;
            let kind = if candidates.len() > 1 {
                group_kind(&questions, &listed, &context.catalog_album_id).await?
            } else {
                0
            };
            ranked.push((kind, r_of(&listed, &with_names(&questions, identity).await)));
        }
        // A stable sort: contexts of one kind keep their order.
        ranked.sort_by_key(|(kind, _)| *kind);
        let rs: Vec<HeardRecording> = ranked.into_iter().map(|(_, r)| r).collect();
        Ok(settle_candidates(song, rs, heard_answer, min))
    }

    /// R becomes the recording that played and the recordings MusicBrainz files under its own
    /// codes with its note, and the tag a file kept as heard may carry.
    async fn became_r(
        &self,
        parts: &HeartParts,
        answer: &AcoustIdAnswer,
        dominant: &WeighedRecording,
        catalog: &HeardRecording,
        min: f64,
    ) -> Result<(HeardRecording, Option<String>), HeartBusy> {
        let questions = self
            .music_brainz
            .clone()
            .map(|music_brainz| HeartQuestions::new(music_brainz, Arc::clone(&parts.catalog), Lane::Heart));
        became_with_duplicates(questions.as_ref(), answer, dominant, catalog, min).await
    }

    /// Gives each of `gates` (of the song `external_id`) its catalog clip when it has none and no
    /// AcoustID key is usable: the gates a joiner, a saved Lidarr gate or a hold's rebuild brought
    /// without one. A gate that already has a clip, a keyed install and a gate of another origin
    /// than a person's own are left as they are. A busy or refused clip leaves `NotAsked`; the
    /// file's judgement asks again and reads `Busy` or `Unclear` for it.
    pub async fn fill_clips(&self, external_id: &str, gates: &mut [HeartGate]) {
        if self.client.is_on() {
            return;
        }
        let Some(parts) = self.heart.get().cloned() else {
            return;
        };
        for gate in gates.iter_mut() {
            let personal = matches!(
                gate.origin,
                AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart | AcquisitionOrigin::Play
            );
            if !personal || !matches!(gate.keyless_clip, KeylessClip::NotAsked) {
                continue;
            }
            if let Ok(found @ (KeylessClip::Found(_) | KeylessClip::NoClip)) =
                self.ask_clip(&parts, gate, Some(external_id)).await
            {
                gate.keyless_clip = found;
            }
        }
    }

    /// Judges one downloaded file with one gate: its print at the length downloads are
    /// fingerprinted at, in one heart's `fpcalc` place; AcoustID's answer for it on the gate's
    /// class; its own labels from where its source delivered them; its distance from the heard
    /// print (proof 2); whether it is the very audio that played (A0); and every fact the gate asks
    /// for until it gives a verdict: the heard master from the person's open round (else a round of
    /// this file alone), and MusicBrainz's word on a merged id or a code. Never the shipped
    /// `verify` and never the song's YouTube preview: a preview cannot tell two mixes apart.
    pub async fn verify_for_heart(
        &self,
        path: &Path,
        candidate: &HeartCandidate,
        gate: &HeartGate,
    ) -> HeartCheck {
        let sound = match self.file_sound(path, LookupClass::for_origin(gate.origin)).await {
            Ok(sound) => sound,
            Err(check) => return *check,
        };
        let song = song_of(&candidate.acquisition_key);
        self.check_sound(&sound, candidate, gate, path, song.as_deref())
            .await
    }

    /// One file judged with several gates (an album file against each of its tracks' gates): it
    /// is printed and looked up once, on the first gate's class, then each gate judges it as
    /// [`Self::verify_for_heart`] would. One check per gate, in their order.
    pub async fn verify_for_album(
        &self,
        path: &Path,
        candidate: &HeartCandidate,
        gates: &[HeartGate],
    ) -> Vec<HeartCheck> {
        self.verify_for_tracks(path, candidate, gates, &[]).await
    }

    /// [`Self::verify_for_album`] with each gate's own song: `songs[i]` is the catalog id of
    /// `gates[i]`'s track, asked of the catalog's clip when that gate arrives with its clip not
    /// asked (a missing entry leaves the gate unresolved, which reads as a clip that proves
    /// nothing). Every gate reads the file's one shared print cell, so the file is printed beyond
    /// its first print at most once however many tracks judge it.
    pub async fn verify_for_tracks(
        &self,
        path: &Path,
        candidate: &HeartCandidate,
        gates: &[HeartGate],
        songs: &[Option<String>],
    ) -> Vec<HeartCheck> {
        let Some(first) = gates.first() else {
            return Vec::new();
        };
        let sound = match self.file_sound(path, LookupClass::for_origin(first.origin)).await {
            Ok(sound) => sound,
            Err(check) => return vec![*check; gates.len()],
        };
        let mut checks = Vec::with_capacity(gates.len());
        for (at, gate) in gates.iter().enumerate() {
            let song = songs.get(at).and_then(|song| song.as_deref());
            checks.push(self.check_sound(&sound, candidate, gate, path, song).await);
        }
        checks
    }

    /// One file's print and its AcoustID answer, on `class`'s lane: the check that refuses it
    /// when its audio cannot be decoded.
    async fn file_sound(&self, path: &Path, class: LookupClass) -> Result<FileSound, Box<HeartCheck>> {
        let parts = self.heart.get().cloned();
        let settings = self.settings.current().soulseek.clone();
        let file = path.to_string_lossy().to_string();
        let (fingerprint, raw) = {
            let _slot = match &parts {
                Some(parts) => Some(parts.samples.slot(FpcalcClass::Heart).await),
                None => None,
            };
            let printer = self.file_printer();
            let seconds = settings.effective_fingerprint_seconds();
            let timeout = settings.effective_fingerprint_timeout_seconds();
            let fingerprint = printer.fingerprint(path, seconds, timeout).await;
            let raw = if fingerprint.outcome == FingerprintOutcome::Ok {
                printer.raw(path, seconds, timeout).await
            } else {
                None
            };
            (fingerprint, raw)
        };
        if fingerprint.outcome == FingerprintOutcome::Undecodable {
            return Err(Box::new(HeartCheck {
                verdict: GateVerdict::Refuse(octo_core::fingerprint::heart_gate::Refusal::Unreadable),
                reading: None,
                verification: VerificationResult {
                    verdict: VerificationVerdict::Mismatch,
                    deny_reason: "delivered a file with no decodable audio".to_string(),
                    ..Default::default()
                },
            }));
        }
        let (mut seconds, file_ms) = read_duration(&file);
        if seconds <= 0 {
            seconds = fingerprint.decoded_seconds;
        }
        let print = fingerprint.fingerprint.clone().filter(|print| !print.is_empty());
        let (outcome, lookup) = match (&print, seconds > 0) {
            (Some(print), true) => self.client.lookup_answer_read(class, print, seconds).await,
            // fpcalc could not print the file here (missing, too slow, or no length to send): that
            // says nothing of the file, and AcoustID was never asked, so it is judged as with
            // AcoustID off, kept only as the very audio heard or its master and never refused for
            // it. Only audio that cannot be decoded, and AcoustID's own codes, read unreadable.
            _ => {
                debug!("fpcalc could not print {file}; it is judged without AcoustID");
                (AcoustIdOutcome::Off, None)
            }
        };
        Ok(FileSound {
            raw,
            print,
            seconds,
            file_ms,
            outcome,
            lookup,
            extra: Arc::new(ExtraPrints::default()),
        })
    }

    /// One gate's check of a file whose sound is read: its labels from where its source delivered
    /// them, its distance from the heard print (proof 2), whether it is the very audio that played
    /// (A0), and every fact the gate asks for until it gives a verdict.
    async fn check_sound(
        &self,
        sound: &FileSound,
        candidate: &HeartCandidate,
        gate: &HeartGate,
        path: &Path,
        song: Option<&str>,
    ) -> HeartCheck {
        let parts = self.heart.get().cloned();
        let settings = self.settings.current().soulseek.clone();
        let file = path.to_string_lossy().to_string();
        let r = gate.r.clone().unwrap_or_default();
        let (title, artist) = (r.title.clone(), r.artist.clone());
        let FileSound {
            raw,
            print,
            seconds,
            file_ms,
            outcome,
            lookup,
            extra: _,
        } = sound.clone();
        // No usable key and no lookup answer: the catalog's clip judges the file (the file the
        // lookup never reached reads the same way).
        let keyless = !self.client.is_on() && matches!(outcome, AcoustIdOutcome::Off);

        let (labels, names, advisory) = match &candidate.labels {
            LabelSource::TheFile => labels_of(&file),
            LabelSource::Delivered(delivered) => labels_of(&delivered.to_string_lossy()),
            LabelSource::None => (FileLabels::default(), FileNames::default(), None),
        };
        let reading = match &outcome {
            AcoustIdOutcome::Answered(answer) => Some(read_answer(answer, &r, self.min_score())),
            _ => None,
        };
        let mut facts = FileFacts::new(outcome, labels);
        facts.keyless = keyless;
        facts.seconds = file_ms.map(|ms| ms as f64 / 1000.0);
        facts.advisory = advisory;
        facts.names = FileNames {
            file: path.file_stem().map(|stem| stem.to_string_lossy().into_owned()),
            ..names
        };
        // The heard print is read once: the heard distance (proof 2) and, keyless, the version
        // the heard audio sounds like both use it. A keyed gate with no print of the file reads
        // nothing, as before.
        let heard_print = match &parts {
            Some(parts) if keyless || raw.is_some() => {
                reference_print(parts, gate, settings.effective_fingerprint_seconds()).await
            }
            _ => None,
        };
        if let (Some(raw), Some(heard)) = (&raw, &heard_print) {
            facts.heard_distance =
                preview_check::compare(&raw.items, heard).map(|comparison| comparison.bit_error);
        }
        facts.identical = match (&gate.heard, &candidate.identity) {
            // Nobody heard particular bytes of the stream Octo made its record of: any copy of
            // that very video is it.
            (Some(heard), Some(identity)) if heard.server_made => same_video(&heard.source, identity),
            (Some(heard), Some(identity)) => is_heard_audio(&heard.source, identity),
            _ => false,
        };
        let verdict = self
            .settle(
                &parts,
                &mut facts,
                gate,
                candidate,
                path,
                sound,
                song,
                heard_print.as_deref(),
            )
            .await;

        let verification = match lookup {
            Some(lookup) => {
                let threshold = settings.effective_min_score_fraction();
                let authoritative = settings.tag_from_music_brainz || settings.name_from_match;
                let takes = self.takes_for(Some(&title), None);
                VerificationResult {
                    fingerprint: print,
                    duration_seconds: seconds,
                    ..Self::decide_with(
                        &lookup,
                        Some(&artist),
                        Some(&title),
                        threshold,
                        authoritative,
                        (seconds, file_ms),
                        &takes,
                        &FactsById::new(),
                    )
                }
            }
            None if raw.is_none() && print.is_none() => reason(InconclusiveReason::NotFingerprinted),
            None => reason(InconclusiveReason::LookupFailed),
        };
        let mut verification = verification;
        // A file refused as another version carries the version's name in the verification's
        // detail words (`deny_reason` is where a verdict's detail words already go).
        if let GateVerdict::Refuse(octo_core::fingerprint::heart_gate::Refusal::NotTheSong) = &verdict
            && let Some(title) = facts.clip.as_ref().and_then(FileClip::version_title)
        {
            verification.deny_reason = format!("{ANOTHER_VERSION_PREFIX}{title}");
        }
        HeartCheck {
            verdict,
            reading,
            verification,
        }
    }

    /// Asks the gate until it gives a verdict, answering each fact it needs.
    #[allow(clippy::too_many_arguments)] // the file, its sound, its gate and the song it is for
    async fn settle(
        &self,
        parts: &Option<HeartParts>,
        facts: &mut FileFacts,
        gate: &HeartGate,
        candidate: &HeartCandidate,
        path: &Path,
        sound: &FileSound,
        song: Option<&str>,
        heard_print: Option<&[u32]>,
    ) -> GateVerdict {
        let min = self.min_score();
        for _ in 0..MOST_NEEDS {
            match gate.judge(facts, min) {
                Judgement::Verdict(verdict) => return verdict,
                Judgement::Needs(Need::HeardMaster) => {
                    let (master, _) = heard_master(parts, gate, candidate, path).await;
                    facts.heard_master = Some(master);
                }
                Judgement::Needs(Need::CurrentRecording(id)) => {
                    let fact = match &self.music_brainz {
                        Some(music_brainz) => music_brainz.current_recording(&id).await,
                        None => MusicBrainzFact::NotKnown,
                    };
                    if matches!(fact, MusicBrainzFact::Busy) {
                        self.remember_question(candidate, gate, recording_question(&id));
                    }
                    facts.current_recordings.push((id, fact));
                }
                Judgement::Needs(Need::IsrcRecordings(code)) => {
                    let fact = match &self.music_brainz {
                        Some(music_brainz) => music_brainz.isrc_songs_for_heart(&code).await,
                        None => MusicBrainzFact::NotKnown,
                    };
                    if matches!(fact, MusicBrainzFact::Busy) {
                        self.remember_question(candidate, gate, code_question(&code));
                    }
                    facts.isrc_recordings.push((code, fact));
                }
                Judgement::Needs(Need::CatalogClip) => {
                    facts.clip = Some(
                        self.file_clip(parts, facts, gate, path, sound, song, heard_print)
                            .await,
                    );
                }
            }
        }
        GateVerdict::Undecided(octo_core::fingerprint::heart_gate::Undecided::NotYetProven)
    }

    /// The catalog clip's reading of one file for one gate. The gate's clip is used as it is when
    /// the build set it; a `NotAsked` clip is asked now, by the gate's own song (the candidate's, or
    /// the album track's). A gate that cannot be resolved (no routing, no R) reads `Unclear`; a
    /// catalog still busy reads `Busy` (the judge holds it on Deezer, a play's file is dropped); a
    /// refused clip reads `Unclear`. A heard gate also learns the version its heard audio sounds
    /// like (`facts.heard_version`), so the judge can tell that the file and the heard audio agree.
    #[allow(clippy::too_many_arguments)] // the file, its sound, its gate and the song it is for
    async fn file_clip(
        &self,
        parts: &Option<HeartParts>,
        facts: &mut FileFacts,
        gate: &HeartGate,
        path: &Path,
        sound: &FileSound,
        song: Option<&str>,
        heard_print: Option<&[u32]>,
    ) -> FileClip {
        let Some(parts) = parts else {
            return FileClip::Unclear;
        };
        let clip = match &gate.keyless_clip {
            KeylessClip::NotAsked => match self.ask_clip(parts, gate, song).await {
                Ok(clip) => clip,
                Err(ClipReading::Busy(_)) => return FileClip::Busy,
                Err(ClipReading::Unprinted) => return FileClip::Unprinted,
                Err(_) => return FileClip::Unclear,
            },
            known => known.clone(),
        };
        match clip {
            KeylessClip::NotAsked => FileClip::Unclear,
            KeylessClip::NoClip => FileClip::NoClip,
            KeylessClip::Found(found) => {
                if gate.heard.is_some()
                    && let Some(heard) = heard_print
                {
                    facts.heard_version = Some(found.nearest(keyless::keyless_print(heard)));
                }
                self.read_file_against(parts, &found, path, sound).await
            }
        }
    }

    /// Asks the catalog's clip for `gate`'s song: `song` names the routing, the gate's R names the
    /// recording. `NotAsked` comes back when either is missing.
    async fn ask_clip(
        &self,
        parts: &HeartParts,
        gate: &HeartGate,
        song: Option<&str>,
    ) -> Result<KeylessClip, ClipReading> {
        let (Some(song), Some(r)) = (song, gate.r.as_ref()) else {
            return Ok(KeylessClip::NotAsked);
        };
        let Some(routing) = parts.registry.peek_song(song).map(|shared| shared.snapshot()) else {
            return Ok(KeylessClip::NotAsked);
        };
        let background = Lane::for_gate(gate.origin) == Lane::Background;
        parts
            .clip
            .gate_clip(&routing, r, as_i32(&gate.expected_seconds), background)
            .await
    }

    /// One file's reading against a found clip: its first [`keyless::KEYLESS_PRINT_SECONDS`]
    /// (cut from the file's own print, or printed once into the shared cell) go to
    /// `file_reading_with`, which prints the whole file only when those read as another song of a
    /// longer file, into the file's shared `whole` cell, so an album file's tracks print it once
    /// between them. A file that cannot be printed reads `Unprinted`.
    async fn read_file_against(
        &self,
        parts: &HeartParts,
        found: &KeylessClipFacts,
        path: &Path,
        sound: &FileSound,
    ) -> FileClip {
        let setting = self.settings.current().soulseek.effective_fingerprint_seconds();
        let window = keyless::KEYLESS_PRINT_SECONDS as i32;
        let print_120 = match &sound.raw {
            Some(raw) if setting >= window || (sound.seconds > 0 && sound.seconds <= setting) => {
                Some(keyless::keyless_print(&raw.items).to_vec())
            }
            _ => sound
                .extra
                .keyless_120
                .get_or_init(|| parts.samples.raw_print(path, window, FpcalcClass::Heart))
                .await
                .as_ref()
                .map(|print| keyless::keyless_print(print).to_vec()),
        };
        let Some(print_120) = print_120 else {
            return FileClip::Unprinted;
        };
        let whole_file = sound.seconds > 0 && sound.seconds <= window;
        // CatalogClip reads the file: the first 120 seconds decide, and a longer file's whole print
        // is made only after those read as another song, into the file's one shared cell.
        let mut whole = sound.extra.whole.lock().await;
        parts
            .clip
            .file_reading_with(
                found,
                path,
                &print_120,
                whole_file,
                FpcalcClass::Heart,
                &mut whole,
            )
            .await
    }

    /// Keeps the MusicBrainz question a file's label check met busy, so the hold the file leaves
    /// for this person asks it again once filed.
    fn remember_question(&self, candidate: &HeartCandidate, gate: &HeartGate, question: Option<String>) {
        let Some(question) = question else {
            return;
        };
        let song = candidate
            .acquisition_key
            .strip_suffix(":flac")
            .unwrap_or(&candidate.acquisition_key)
            .to_string();
        let mut kept = self.file_questions.lock();
        // Bounded: a question waits here only between a file's check and its hold.
        if kept.len() >= MOST_KEPT_PRINTS {
            kept.clear();
        }
        kept.insert((song, gate.user.trim().to_lowercase()), question);
    }

    /// The verdict a kept file is tagged by: a recording the sound proved, with its id and the
    /// recording AcoustID names for it; or "as heard", with no recording id, no ISRC and no name
    /// from the match; or the song only, the same but marked not proven. Anything the gate did not
    /// accept keeps the shipped reading.
    pub fn kept_verification(check: &HeartCheck, gate: &HeartGate) -> VerificationResult {
        let mut kept = check.verification.clone();
        let GateVerdict::Accept { tags, .. } = &check.verdict else {
            return kept;
        };
        kept.verdict = VerificationVerdict::Confirmed;
        kept.reason = InconclusiveReason::None;
        kept.deny_reason = String::new();
        match tags {
            TagClaim::Recording { id, .. } => {
                if !kept
                    .recording_id
                    .as_deref()
                    .is_some_and(|named| named.eq_ignore_ascii_case(id))
                {
                    let named = kept.lookup.as_ref().and_then(|lookup| {
                        lookup
                            .results
                            .iter()
                            .flat_map(|result| &result.recordings)
                            .find(|recording| recording.recording_id.eq_ignore_ascii_case(id))
                            .cloned()
                    });
                    kept.matched_title = named.as_ref().map(|r| r.title.clone()).or(kept.matched_title);
                    kept.matched_artist = named.as_ref().map(|r| r.artist_credit()).or(kept.matched_artist);
                    kept.r#match = named;
                }
                kept.recording_id = Some(id.clone());
                kept.proof = RecordingProof::Proven;
            }
            TagClaim::AsHeard => {
                kept.recording_id = None;
                kept.candidate_recording_id = None;
                kept.r#match = None;
                kept.tags_authoritative = false;
                kept.proof = RecordingProof::AsHeard {
                    video_id: gate
                        .heard
                        .as_ref()
                        .and_then(|heard| heard.source.video_id())
                        .map(str::to_string),
                    by_octo: gate.heard.as_ref().is_some_and(|heard| heard.server_made),
                };
            }
            TagClaim::SongOnly => {
                kept.recording_id = None;
                kept.candidate_recording_id = None;
                kept.r#match = None;
                kept.tags_authoritative = false;
                kept.proof = RecordingProof::NotProven;
            }
        }
        kept
    }
}

/// The peer name a refused video is remembered under.
pub const YOUTUBE_PEER: &str = "youtube";

/// R becomes an answer's dominant recording D and the recordings MusicBrainz files under D's own
/// codes with D's note, and the tag a file kept as heard may carry. With no MusicBrainz to ask,
/// D alone.
pub async fn became_with_duplicates(
    questions: Option<&HeartQuestions>,
    answer: &AcoustIdAnswer,
    dominant: &WeighedRecording,
    catalog: &HeardRecording,
    min: f64,
) -> Result<(HeardRecording, Option<String>), HeartBusy> {
    let mut duplicates = Vec::new();
    if let Some(questions) = questions {
        for code in &dominant.isrcs {
            let listed = questions.code_recordings(code).await?;
            let Some(note) = listed
                .iter()
                .find(|recording| recording.id.eq_ignore_ascii_case(&dominant.id))
                .map(|recording| recording.note.clone())
            else {
                continue;
            };
            duplicates.extend(
                listed
                    .iter()
                    .filter(|recording| recording.note == note)
                    .filter(|recording| !recording.id.eq_ignore_ascii_case(&dominant.id))
                    .map(|recording| recording.id.clone()),
            );
        }
    }
    Ok(became(answer, dominant, &duplicates, catalog, min))
}

/// The print a file is compared with for proof 2: what the person heard, or the song's YouTube
/// audio Octo streamed for a heart nobody played. A file that is itself the heard audio (a kept
/// file, a library song played) whose print is not stored is printed now, `seconds` of it, in a
/// heart's `fpcalc` place.
async fn reference_print(parts: &HeartParts, gate: &HeartGate, seconds: i32) -> Option<Vec<u32>> {
    let heard = gate.heard.as_ref()?;
    let sample = heard
        .sample_id
        .clone()
        .unwrap_or_else(|| sample_id_of(&heard.source));
    let stored = parts
        .samples
        .prints(&sample)
        .map(|prints| prints.raw)
        .filter(|raw| !raw.is_empty());
    if stored.is_some() {
        return stored;
    }
    match gate.heard.as_ref().map(|heard| &heard.source) {
        Some(HeardSource::Library { path } | HeardSource::Acquired { path }) => parts
            .samples
            .raw_print(Path::new(path), seconds, FpcalcClass::Heart)
            .await
            .filter(|raw| !raw.is_empty()),
        _ => None,
    }
}

/// The heard master's verdict on one file: from the person's open round of this acquisition,
/// else a round of this file alone. Undecided with nothing heard, or nothing to compare with.
async fn heard_master(
    parts: &Option<HeartParts>,
    gate: &HeartGate,
    candidate: &HeartCandidate,
    path: &Path,
) -> (HeardMaster, Option<HeardMasterVerdict>) {
    let (Some(parts), Some(heard)) = (parts, master_audio(gate)) else {
        return (HeardMaster::Undecided, None);
    };
    match parts.master.round(&candidate.acquisition_key, &gate.user) {
        Some(round) => round.check_measured(path).await,
        None => {
            let acquisition = Some(candidate.acquisition_key.as_str()).filter(|key| !key.is_empty());
            parts
                .master
                .check_once_measured(acquisition, HeardAudio::Heard(heard), path)
                .await
        }
    }
}

/// The audio a gate's heard-master check compares a file with: what the person heard, or the
/// song's YouTube audio Octo streamed for a heart nobody played.
fn master_audio(gate: &HeartGate) -> Option<HeardRecord> {
    gate.heard.clone()
}

/// A file's own ISRC tags and `MUSICBRAINZ_TRACKID`, as read from it, the title and album its
/// tags give, and its advisory tag.
pub(crate) fn labels_of(path: &str) -> (FileLabels, FileNames, Option<i32>) {
    let facts = read_file_facts(path, true);
    let labels = FileLabels {
        isrcs: facts.isrcs,
        recording_id: facts.recording_id.filter(|id| !id.trim().is_empty()),
    };
    let names = FileNames {
        title: facts.title,
        album: facts.album,
        file: None,
    };
    (labels, names, advisory_of(path))
}

/// The advisory a tagger may write as `RATING` where no `ITUNESADVISORY` or `rtng` is set.
const RATING: tag_writer_extras::TagField = tag_writer_extras::TagField {
    id3_frame: None,
    id3_description: Some("RATING"),
    vorbis: "RATING",
    mp4: "RATING",
};

/// A file's advisory tag: `ITUNESADVISORY` (ID3 and Vorbis), the M4A `rtng` atom, else
/// `RATING`. None when it carries none, or cannot be read.
pub(crate) fn advisory_of(path: &str) -> Option<i32> {
    let file = open_tags(path).ok()?;
    tag_writer_extras::read_advisory(&file)
        .or_else(|| tag_writer_extras::read_text(&file, RATING).and_then(|text| text.trim().parse().ok()))
}

/// Whether two sources are copies of one video, whatever their size and format.
fn same_video(a: &HeardSource, b: &HeardSource) -> bool {
    matches!((a.video_id(), b.video_id()), (Some(a), Some(b)) if a == b)
}

/// Whether the video of `record` is the one a person chose for the song.
fn chosen_video(parts: &HeartParts, routing: &SoulseekRouting, record: &HeardRecord) -> bool {
    matches!(
        parts.registry.pick_for(routing),
        PickState::Person(chosen) if record.source.video_id() == Some(chosen.video.as_str())
    )
}

/// The MusicBrainz artist ids an answer credits the recording `id` with, each once.
fn credit_ids(answer: &AcoustIdAnswer, id: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for artist in answer
        .results
        .iter()
        .flat_map(|result| &result.recordings)
        .filter(|recording| recording.id.eq_ignore_ascii_case(id))
        .flat_map(|recording| &recording.artists)
    {
        if let Some(artist_id) = &artist.id
            && !ids.contains(artist_id)
        {
            ids.push(artist_id.clone());
        }
    }
    ids
}

/// The video of `record` is proven by its sound to be the recording `recording`: its ids are
/// written on the song while the song still plays that video.
fn prove(
    parts: &HeartParts,
    external_id: &str,
    record: &HeardRecord,
    recording: &str,
    artist_ids: Vec<String>,
    isrcs: Vec<String>,
) {
    let Some(video) = record.source.video_id() else {
        return;
    };
    let proven = ProvenIds {
        video: video.to_string(),
        recording: Some(recording.to_string()),
        artist_ids,
        isrcs,
    };
    if parts.registry.set_proven(external_id, proven) {
        info!("The video {video} of {external_id} is proven by its sound to be the recording {recording}");
    }
}

/// Whether a record Octo made of `video` stands for the song: `video` is what a play's start takes
/// now, or that video is one the person's imitation may not take (refused, denied for the song's
/// hearts, gone, or in `tried`) while `video` is not.
fn made_video_holds(
    parts: &HeartParts,
    external_id: &str,
    routing: &SoulseekRouting,
    video: &str,
    tried: &[String],
) -> bool {
    let song = parts.picker.song_video(routing);
    if song.as_deref() == Some(video) {
        return true;
    }
    let skip = parts
        .picker
        .imitation_skip(external_id, routing, YOUTUBE_PEER, tried);
    song.is_none_or(|song| skip.contains(&song)) && !skip.iter().any(|known| known == video)
}

/// What a record's answer says of the take of the routing's own catalog track, read again against
/// the recordings the take saved with its code (nothing is asked, so a real play is never
/// delayed): a marked video it proves one of them is unmarked; then, for a record Octo made whose
/// reading keeps R or makes R the recording that played, that video is pinned on the take's
/// routings whose pin the take marks or that have none, when the take marked any video as the
/// record was read and this routing's pin was one of them or none.
#[allow(clippy::too_many_arguments)] // the record, what it was read against, and its reading
fn reread_takes(
    parts: &HeartParts,
    external_id: &str,
    record: &HeardRecord,
    routing: &SoulseekRouting,
    catalog: &HeardRecording,
    outcome: &AcoustIdOutcome,
    reading: &HeardAnswerReading,
    min: f64,
) {
    let Some(video) = record.source.video_id() else {
        return;
    };
    let takes = parts.registry.takes_for(routing);
    if takes.is_empty() {
        return;
    }
    let Some(recording) = one_of_the_take(&takes, outcome, catalog, min) else {
        return;
    };
    // Unmarked first: a marked video is never the take's proven video.
    if takes.marks(video) && parts.registry.unmark_take(external_id, video) {
        info!(
            "The video {video} of {external_id} is the recording {recording} of its catalog track; it is no other take of it"
        );
    }
    let kept = matches!(
        reading,
        HeardAnswerReading::RStays { tag: Some(_) } | HeardAnswerReading::Becomes(_)
    );
    if record.server_made && kept && pin_open(routing, &takes) {
        let pinned = parts.registry.pin_proven(external_id, video);
        info!(
            "Imitation of {external_id}: video {video} is the recording {recording} of its catalog track; {pinned} routings of the track play it now"
        );
    }
}

/// The recording of the take's own code an answer proves the heard audio is: the answer, read
/// against the recordings the take saved for its code with the catalog R's names, keeps R with one
/// of them as its tag. A pure re-read: nothing is asked.
fn one_of_the_take(
    takes: &TrackTakes,
    outcome: &AcoustIdOutcome,
    catalog: &HeardRecording,
    min: f64,
) -> Option<String> {
    if takes.recordings.is_empty() {
        return None;
    }
    let by_code = isrc_r(takes.isrc.as_deref(), &takes.recordings, catalog);
    match read_heard_answer(outcome, &by_code, min) {
        HeardAnswerReading::RStays { tag: Some(id) } if holds_id(&takes.recordings, &id) => Some(id),
        _ => None,
    }
}

/// R as the routing's own ISRC gives it: every recording MusicBrainz files under the code
/// (`recordings`, uncapped, so each is held), the code, and the catalog R's names, titles,
/// artists, words and length, which say what the same song is.
fn isrc_r(isrc: Option<&str>, recordings: &[String], catalog: &HeardRecording) -> HeardRecording {
    HeardRecording {
        ids: recordings.to_vec(),
        duplicates: recordings.to_vec(),
        isrcs: isrc.map(str::to_string).into_iter().collect(),
        from_unclear: false,
        tag_isrcs: Vec::new(),
        names_only: false,
        isrc_unlisted: false,
        ..catalog.clone()
    }
}

/// Whether `ids` holds `id`, ignoring case.
fn holds_id(ids: &[String], id: &str) -> bool {
    ids.iter().any(|known| known.eq_ignore_ascii_case(id))
}

/// Whether a recording an answer names carries the normalized ISRC `isrc`.
fn carries_isrc(recording: &WeighedRecording, isrc: &str) -> bool {
    recording
        .isrcs
        .iter()
        .any(|code| SongIdentity::normalize_isrc(code).as_deref() == Some(isrc))
}

/// Whether `routing` plays no pin, or a pin `takes` marks.
fn pin_open(routing: &SoulseekRouting, takes: &TrackTakes) -> bool {
    routing
        .you_tube_id
        .as_deref()
        .filter(|pin| !pin.is_empty())
        .is_none_or(|pin| takes.marks(pin))
}

/// Whether the take of the song's catalog track now marks `video`, for a routing no choice holds.
fn now_marked(parts: &HeartParts, shared: &SharedRouting, video: &str) -> bool {
    let routing = shared.snapshot();
    !parts.registry.pin_guarded(&routing) && parts.registry.takes_for(&routing).marks(video)
}

/// Whether `video`, which an imitation answered, is one tried already (`tries`) other than the one
/// a first gone answer waited on (`asked`), which is read once more.
fn comes_back(tries: &[String], asked: Option<&str>, video: &str) -> bool {
    asked != Some(video) && tries.iter().any(|tried| tried == video)
}

/// A gate held with Octo's record on it while the ISRC clip or the video's whole print waits for
/// `waiting`, as a busy clip check holds.
fn clip_wait(gate: &HeartGate, record: &HeardRecord, waiting: WaitingFor) -> GateBuild {
    let mut gate = gate.clone();
    gate.heard = Some(record.clone());
    gate.reading = HeardReading::Clip(ClipReading::Busy(waiting));
    hold(gate, waiting, waiting_line(waiting), None)
}

/// The videos the person of `holder` tried for the song: theirs, with those the chain running for
/// them noted and those they carry in every hold of the song, each once.
fn tries_of(parts: &HeartParts, provider: &str, external_id: &str, holder: &Holder) -> Vec<String> {
    let base = track_base_key(provider, external_id);
    let mut tries = holder.imitation_tries.clone();
    for video in parts.samples.imitation_tries(&base, &holder.user) {
        add_try(&mut tries, &video);
    }
    for record in parts.holds.records_for(&base) {
        for known in record
            .holders
            .iter()
            .filter(|known| known.user.trim().eq_ignore_ascii_case(holder.user.trim()))
        {
            for video in &known.imitation_tries {
                add_try(&mut tries, video);
            }
        }
    }
    tries
}

/// Whether a catalog clip that could not be read leaves a gate with nothing to accept a file by:
/// nothing is heard and R names no recording (a heard gate is judged by its heard audio). A refused
/// clip answer reaches the builder as `Ok(KeylessClip::NotAsked)` from `gate_clip`;
/// `keyless_clip_step` is the one place that reads it.
fn clip_refused(gate: &HeartGate) -> bool {
    matches!(gate.reading, HeardReading::NotHeard) && gate.r.as_ref().is_none_or(|r| r.ids.is_empty())
}

/// The song a candidate's acquisition key names: `provider:id` and `provider:id:flac` both give
/// the id. A key with no provider part, or an empty id, names none.
fn song_of(key: &str) -> Option<String> {
    let key = key.strip_suffix(":flac").unwrap_or(key);
    key.split_once(':')
        .map(|(_, id)| id.to_string())
        .filter(|id| !id.is_empty())
}

fn hold(gate: HeartGate, waiting_for: WaitingFor, line: &str, question: Option<String>) -> GateBuild {
    GateBuild::Hold {
        gate,
        waiting_for,
        line: line.to_string(),
        question,
    }
}

/// R with the routing's names and nothing more: what "the same song" is when nothing named a
/// recording.
fn named_r(song: &HeartSong) -> HeardRecording {
    HeardRecording {
        isrcs: octo_core::common::SongIdentity::normalize_isrc(&song.isrc)
            .into_iter()
            .collect(),
        title: song.title.clone(),
        artist: song.artist.clone(),
        explicit: song.explicit,
        ..Default::default()
    }
}

/// R as an identity gives it: the heard recordings, every one of them as R's duplicates, the
/// song's own ISRC, the credited artists with their MusicBrainz names, the recordings' titles, and
/// whether it was checked by names only.
fn r_of(song: &HeartSong, identity: &HeardIdentity) -> HeardRecording {
    HeardRecording {
        ids: identity.recordings.clone(),
        duplicates: identity.recordings_uncapped.clone(),
        artist_ids: identity.artist_ids.clone(),
        artist_names: identity.artist_names.clone(),
        mb_titles: identity.mb_titles.clone(),
        names_only: identity.names_only,
        isrc_unlisted: identity.isrc_unlisted,
        catalog_seconds: identity.catalog_seconds,
        ..named_r(song)
    }
}

/// The identity with its decisive artists' MusicBrainz names and aliases, as MusicBrainz answers
/// them: an artist it does not answer for gives none, and nothing holds for them.
async fn with_names(questions: &HeartQuestions, mut identity: HeardIdentity) -> HeardIdentity {
    identity.artist_names = questions.artist_names(&identity.artist_ids).await;
    identity
}

/// R from the candidate contexts' R sets, the first by kind first: the first when they agree on
/// the ISRC; when they disagree, the one the heard answer reads clear against alone (a dominant
/// recording alone never picks one), else their overlap.
fn settle_candidates(
    song: &HeartSong,
    rs: Vec<HeardRecording>,
    heard_answer: Option<&AcoustIdOutcome>,
    min: f64,
) -> HeardRecording {
    let codes: HashSet<String> = rs
        .iter()
        .flat_map(|r| r.isrcs.iter().map(|code| code.to_uppercase()))
        .collect();
    if rs.len() <= 1 || codes.len() <= 1 {
        return rs.into_iter().next().unwrap_or_else(|| named_r(song));
    }
    if let Some(AcoustIdOutcome::Answered(answer)) = heard_answer {
        let clear: Vec<&HeardRecording> = rs
            .iter()
            .filter(|r| read_answer(answer, r, min).reading == Reading::Clear)
            .collect();
        if let [only] = clear.as_slice() {
            return (*only).clone();
        }
    }
    overlap(song, &rs)
}

/// The R every candidate shares: the recordings in all of them, and every candidate's ISRC, artist
/// ids, MusicBrainz names and recording titles, since any of them may be the one heard. None
/// shared gives no identity.
fn overlap(song: &HeartSong, rs: &[HeardRecording]) -> HeardRecording {
    let Some((first, rest)) = rs.split_first() else {
        return named_r(song);
    };
    let shared = |ids: &[String], of: fn(&HeardRecording) -> &Vec<String>| -> Vec<String> {
        ids.iter()
            .filter(|id| {
                rest.iter()
                    .all(|r| of(r).iter().any(|other| other.eq_ignore_ascii_case(id)))
            })
            .cloned()
            .collect()
    };
    let mut isrcs: Vec<String> = Vec::new();
    for code in rs.iter().flat_map(|r| &r.isrcs) {
        if !isrcs.iter().any(|known| known.eq_ignore_ascii_case(code)) {
            isrcs.push(code.clone());
        }
    }
    let mut artist_ids: Vec<String> = Vec::new();
    for id in rs.iter().flat_map(|r| &r.artist_ids) {
        if !artist_ids.contains(id) {
            artist_ids.push(id.clone());
        }
    }
    let mut artist_names: Vec<String> = Vec::new();
    for name in rs.iter().flat_map(|r| &r.artist_names) {
        if !artist_names.contains(name) {
            artist_names.push(name.clone());
        }
    }
    let mut mb_titles: Vec<String> = Vec::new();
    for title in rs.iter().flat_map(|r| &r.mb_titles) {
        if !mb_titles.contains(title) {
            mb_titles.push(title.clone());
        }
    }
    // Any candidate marked explicit or the clean edit may be the one heard.
    let marked = rs.iter().find_map(|r| {
        r.explicit
            .filter(|explicit| *explicit != explicit_status::NOT_EXPLICIT)
    });
    // A catalog length stands only when every candidate names one and they all fit the first's:
    // candidates whose tracks run differently leave the expectation to the chain.
    let catalog_seconds = first.catalog_seconds.filter(|seconds| {
        rs.iter().all(|r| {
            r.catalog_seconds
                .is_some_and(|other| length_fits(f64::from(other), f64::from(*seconds)))
        })
    });
    HeardRecording {
        ids: shared(&first.ids, |r| &r.ids),
        duplicates: shared(&first.duplicates, |r| &r.duplicates),
        isrcs,
        artist_ids,
        artist_names,
        mb_titles,
        names_only: rs.iter().any(|r| r.names_only),
        isrc_unlisted: rs.iter().all(|r| r.isrc_unlisted),
        explicit: marked.or(song.explicit),
        catalog_seconds,
        ..named_r(song)
    }
}

/// The contexts a heart reads, in order: the person's most recent played one; else their most
/// recent listed one; else every context, each catalog album once.
pub(crate) fn pick_contexts(contexts: &[AlbumContext], user: &str) -> Vec<AlbumContext> {
    let user = user.trim();
    let mine: Vec<&AlbumContext> = contexts
        .iter()
        .filter(|context| context.user.trim().eq_ignore_ascii_case(user))
        .collect();
    if let Some(played) = mine
        .iter()
        .filter(|context| context.played_at.is_some())
        .max_by_key(|context| context.played_at)
    {
        return vec![(*played).clone()];
    }
    if let Some(listed) = mine.iter().max_by_key(|context| context.listed_at) {
        return vec![(*listed).clone()];
    }
    let mut every: Vec<AlbumContext> = Vec::new();
    for context in contexts {
        if !every
            .iter()
            .any(|known| known.catalog_album_id == context.catalog_album_id)
        {
            every.push(context.clone());
        }
    }
    every
}

/// The song as one album context lists it: its album, its place, its ISRC and its explicit value
/// there, where the context knows them.
pub(crate) fn song_in(song: &HeartSong, context: &AlbumContext) -> HeartSong {
    let count = |value: Option<i32>| value.and_then(|v| u32::try_from(v).ok()).filter(|v| *v > 0);
    HeartSong {
        album: context
            .album
            .clone()
            .filter(|album| !album.trim().is_empty())
            .unwrap_or_else(|| song.album.clone()),
        disc: count(context.disc).or(song.disc),
        position: count(context.track).or(song.position),
        total_tracks: count(context.total).or(song.total_tracks),
        isrc: context
            .isrc
            .clone()
            .filter(|isrc| !isrc.trim().is_empty())
            .unwrap_or_else(|| song.isrc.clone()),
        explicit: context.explicit.or(song.explicit),
        ..song.clone()
    }
}

/// How a context's release ranks, by its group's kind alone (no carriers): an album (or a
/// soundtrack or a live album) first, then a single or an EP, then a compilation, then anything
/// else, then a release that could not be found.
async fn group_kind(questions: &HeartQuestions, song: &HeartSong, album_id: &str) -> Result<u8, HeartBusy> {
    let Some((album, _)) = questions.catalog_album(album_id).await? else {
        return Ok(4);
    };
    let releases = questions.barcode_releases(&album.upc).await?;
    let codes = questions.code_recordings(&song.isrc).await?;
    Ok(listened_release(song, &releases, &codes).map_or(4, |release| kind_of_group(&release.group)))
}

fn kind_of_group(group: &GroupFacts) -> u8 {
    let has = |kind: &str| {
        group
            .secondary_types
            .iter()
            .any(|secondary| secondary.eq_ignore_ascii_case(kind))
    };
    let primary = group.primary_type.as_str();
    if has("Compilation") {
        2
    } else if primary.eq_ignore_ascii_case("Album")
        && group.secondary_types.iter().all(|secondary| {
            secondary.eq_ignore_ascii_case("Soundtrack") || secondary.eq_ignore_ascii_case("Live")
        })
    {
        0
    } else if (primary.eq_ignore_ascii_case("Single") || primary.eq_ignore_ascii_case("EP"))
        && group.secondary_types.is_empty()
    {
        1
    } else {
        3
    }
}

/// The gates the heart chain builds, over this service: each holder's gate from what they heard,
/// their clip prints kept with their hold, what a hold waits for asked again, and one heard-master
/// round per person per pass of the chain.
#[async_trait]
impl HeartGates for DownloadVerificationService {
    fn searched_names(&self, artist: &str) -> Vec<String> {
        self.known_names(artist, &[]).searched_names
    }

    async fn build(
        &self,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        origin: AcquisitionOrigin,
    ) -> GateStart {
        let mut prints = self.prints_for(provider, external_id, holder);
        let built = AcoustIdRateLimiter::with_class(
            LookupClass::for_origin(origin),
            self.build_heart_gate(
                provider,
                external_id,
                &holder.user,
                origin,
                holder.heard.clone(),
                &mut prints,
            ),
        )
        .await;
        self.keep_prints(provider, external_id, &holder.user, prints);
        start_of(built)
    }

    async fn build_imitating(
        &self,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        origin: AcquisitionOrigin,
        lane_wait: LaneWait,
        ask: ClipAsk,
    ) -> HolderGate {
        self.build_imitating_with_fallback(provider, external_id, holder, origin, lane_wait, ask, false)
            .await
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
        let mut prints = self.prints_for(provider, external_id, holder);
        let (built, imitated, reads) = AcoustIdRateLimiter::with_class(
            LookupClass::for_origin(origin),
            self.build_heart_gate_for_with_fallback(
                provider,
                external_id,
                holder,
                origin,
                &mut prints,
                None,
                None,
                Some(&lane_wait),
                ask,
                allow_catalog_fallback,
            ),
        )
        .await;
        self.keep_prints(provider, external_id, &holder.user, prints);
        // Only a song heart's gate notes its checks: every one of its builds clears the person's
        // older notes, and only one whose clip could ask everything writes.
        if origin == AcquisitionOrigin::Heart {
            self.note_checks(external_id, &holder.user, &reads, ask.music_brainz);
        }
        HolderGate {
            start: start_of(built),
            imitated,
        }
    }

    fn keep_tries(&self, provider: &str, external_id: &str, user: &str, tries: &[String]) {
        let Some(parts) = self.heart.get() else {
            return;
        };
        for record in parts.holds.records_for(&track_base_key(provider, external_id)) {
            parts.holds.update(&record.key(), |kept| {
                for holder in kept
                    .holders
                    .iter_mut()
                    .filter(|holder| holder.user.trim().eq_ignore_ascii_case(user.trim()))
                {
                    for video in tries {
                        add_try(&mut holder.imitation_tries, video);
                    }
                }
            });
        }
    }

    async fn build_for_track(
        &self,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        origin: AcquisitionOrigin,
        r: &HeardRecording,
        track_seconds: Option<i32>,
    ) -> GateStart {
        let mut prints = self.prints_for(provider, external_id, holder);
        let built = AcoustIdRateLimiter::with_class(
            LookupClass::for_origin(origin),
            self.build_heart_gate_with(
                provider,
                external_id,
                &holder.user,
                origin,
                holder.heard.clone(),
                &mut prints,
                Some(r.clone()),
                track_seconds,
            ),
        )
        .await;
        self.keep_prints(provider, external_id, &holder.user, prints);
        start_of(built)
    }

    async fn file_album_file(
        &self,
        path: &std::path::Path,
        labels: LabelSource,
        gate: &AlbumGate,
        unfilled: &[usize],
        acquisition_key: &str,
    ) -> (TrackFiling, Option<VerificationResult>) {
        DownloadVerificationService::file_album_file(self, path, labels, gate, unfilled, acquisition_key)
            .await
    }

    async fn judge_held(
        &self,
        path: &str,
        labels: LabelSource,
        acquisition_key: &str,
        gates: &[HeartGate],
    ) -> Vec<GateVerdict> {
        let candidate = HeartCandidate {
            labels,
            identity: None,
            acquisition_key: acquisition_key.to_string(),
        };
        let checks = self
            .verify_for_album(std::path::Path::new(path), &candidate, gates)
            .await;
        let (title, seconds) = album_gates::title_and_length(path);
        gates
            .iter()
            .zip(checks)
            .map(|(gate, check)| {
                let r = gate.r.clone().unwrap_or_default();
                let track = AlbumGateTrack {
                    title: r.title.clone(),
                    duration_seconds: as_i32(&gate.expected_seconds),
                    ..Default::default()
                };
                album_gates::album_verdict(TrackCheck {
                    track: 0,
                    verdict: check.verdict,
                    reading: check.reading,
                    no_recording: r.ids.is_empty(),
                    fits: album_gates::fits(&track, title.as_deref(), seconds),
                })
            })
            .collect()
    }

    async fn judge_landed(
        &self,
        path: &str,
        labels: LabelSource,
        acquisition_key: &str,
        gates: &[HeartGate],
    ) -> Vec<GateVerdict> {
        let candidate = HeartCandidate {
            labels,
            identity: None,
            acquisition_key: acquisition_key.to_string(),
        };
        let mut verdicts = Vec::with_capacity(gates.len());
        for gate in gates {
            let check = self
                .verify_for_heart(std::path::Path::new(path), &candidate, gate)
                .await;
            verdicts.push(check.verdict);
        }
        verdicts
    }

    fn on_filed(&self, record: &HeldAcquisition, user: &str) {
        let Some(parts) = self.heart.get() else {
            return;
        };
        let key = record.key();
        let song = (record.base_key(), user.trim().to_lowercase());
        if let Some(prints) = self.clip_prints.lock().remove(&song) {
            prints.save_to(&parts.holds, &key, user);
        }
        let Some(waiting) = record.waiting_for else {
            return;
        };
        let holder = record
            .holders
            .iter()
            .find(|holder| holder.user.trim().eq_ignore_ascii_case(user.trim()));
        let heard = holder.and_then(|holder| holder.heard.clone());
        // A hold that waits on the shim keeps, with its holder, the video their wait asks about
        // (the video they heard, the video a copy they heard was made from, or the one their
        // imitation waits on), and joins the shim's rounds with it; with no video known it joins
        // with none.
        if waiting == WaitingFor::Shim {
            let video = holder.and_then(|holder| parts.samples.shim_video_of(holder));
            if let Some(video) = &video {
                parts.holds.update(&key, |kept| {
                    for known in kept
                        .holders
                        .iter_mut()
                        .filter(|known| known.user.trim().eq_ignore_ascii_case(user.trim()))
                    {
                        known.shim_video = Some(video.clone());
                    }
                });
            }
            parts.samples.wait_for_shim_video(&key, user, video.as_deref());
            return;
        }
        // A hold a file's label check left: its question is asked again until it answers, as a
        // gate's own question is.
        let question = (waiting == WaitingFor::MusicBrainz)
            .then(|| {
                let song = (
                    format!("{}:{}", record.provider, record.external_id),
                    user.trim().to_lowercase(),
                );
                self.file_questions.lock().remove(&song)
            })
            .flatten();
        let class = LookupClass::for_origin(record.origin());
        self.wake_for(&key, waiting, user, heard.as_ref(), question, class);
    }

    fn wake_for(
        &self,
        key: &str,
        waiting_for: WaitingFor,
        user: &str,
        heard: Option<&HeardRecord>,
        question: Option<String>,
        class: LookupClass,
    ) {
        let Some(parts) = self.heart.get() else {
            return;
        };
        let key = key.to_string();
        match waiting_for {
            WaitingFor::Shim => {
                // The holder as the hold keeps them, with the record the caller read in place of
                // theirs: the stored video, the heard video, a copy's video, or the imitation's.
                let mut holder = parts
                    .holds
                    .get(&key)
                    .and_then(|record| {
                        record
                            .holders
                            .into_iter()
                            .find(|known| known.user.trim().eq_ignore_ascii_case(user.trim()))
                    })
                    .unwrap_or_else(|| Holder {
                        user: user.to_string(),
                        ..Default::default()
                    });
                if let Some(heard) = heard {
                    holder.heard = Some(heard.clone());
                }
                let video = parts.samples.shim_video_of(&holder);
                parts.samples.wait_for_shim_video(&key, user, video.as_deref());
            }
            WaitingFor::AcoustId => {
                struct PendingWakeGuard {
                    pending: Arc<parking_lot::Mutex<std::collections::HashSet<(String, bool)>>>,
                    entry: (String, bool),
                }
                impl Drop for PendingWakeGuard {
                    fn drop(&mut self) {
                        self.pending.lock().remove(&self.entry);
                    }
                }
                let resume = self.resume.lock().clone();
                let entry = (key.clone(), class == LookupClass::Bulk);
                if let Some(resume) = resume
                    && self.pending_acoust_id_wakes.lock().insert(entry.clone())
                {
                    let guard = PendingWakeGuard {
                        pending: Arc::clone(&self.pending_acoust_id_wakes),
                        entry,
                    };
                    self.client.hold_lookup_for(
                        class,
                        Box::new(move || {
                            drop(guard);
                            resume(&key);
                        }),
                    );
                }
            }
            WaitingFor::MusicBrainz => {
                let resume = self.resume.lock().clone();
                if let (Some(question), Some(resume), Some(music_brainz)) =
                    (question, resume, self.music_brainz.as_ref())
                {
                    music_brainz.re_ask(
                        &question,
                        Box::new(move |ended| {
                            debug!("MusicBrainz {ended:?} the question {key} waited on");
                            resume(&key);
                        }),
                    );
                }
            }
            _ => {}
        }
    }

    fn owns_pinned_track(&self, _provider: &str, external_id: &str) -> bool {
        self.heart
            .get()
            .and_then(|parts| parts.registry.peek_song(external_id))
            .is_some_and(|routing| routing.lock().has_stream_ref())
    }

    async fn owned_passes(&self, path: &str, gate: &HeartGate) -> bool {
        let candidate = HeartCandidate {
            labels: LabelSource::TheFile,
            identity: Some(octo_core::fingerprint::heart_gate::HeardSource::Library {
                path: path.to_string(),
            }),
            acquisition_key: String::new(),
        };
        let check = self
            .verify_for_heart(std::path::Path::new(path), &candidate, gate)
            .await;
        matches!(
            check.verdict,
            octo_core::fingerprint::heart_gate::GateVerdict::Accept { .. }
        )
    }

    async fn settle_expectations(&self, external_id: &str, gates: &mut [HeartGate]) {
        let routing = self
            .heart
            .get()
            .and_then(|parts| parts.registry.peek_song(external_id))
            .map(|shared| shared.snapshot());
        let lengths = self.length_catalog();
        settle_gates(gates, routing.as_ref(), lengths.as_deref(), false).await;
        self.fill_clips(external_id, gates).await;
    }

    fn open_rounds(&self, acquisition_key: &str, gates: &[HeartGate]) -> Box<dyn Send> {
        let Some(parts) = self.heart.get() else {
            return Box::new(());
        };
        // A heart nobody played checks its files against the song's YouTube audio Octo streamed,
        // kept for the round as heard audio is.
        let rounds: Vec<RoundGuard> = gates
            .iter()
            .filter_map(|gate| {
                let audio = match gate.reading {
                    HeardReading::AnotherSong => None,
                    HeardReading::NotHeard if gate.heard.is_some() => None,
                    _ => master_audio(gate),
                }?;
                Some(
                    parts
                        .master
                        .open_round(acquisition_key, &gate.user, HeardAudio::Heard(audio)),
                )
            })
            .collect();
        Box::new(rounds)
    }

    fn pause_rounds(&self, acquisition_key: &str) {
        self.pause_acquisition(acquisition_key);
    }
}

impl DownloadVerificationService {
    /// What a song heart's gate build for `user` leaves noted: only its own final checks. Every
    /// note of the person's song goes first, of their play and of Octo's imitation, so a build
    /// that settled without the clip (AcoustID now proves the play, the heard audio is gone, a
    /// busy answer held it) leaves no older reading standing. Then each clip check it read, in
    /// order: a final one is noted as the last check of its video, one that was not final notes
    /// nothing. A check of no known video, or with no AcoustID answer to note, notes nothing, and
    /// nothing is written by a build that could not `write` (one whose clip may not ask MusicBrainz:
    /// it still clears, since a later check of the person's song, even one asking less, leaves the
    /// older reading in doubt).
    fn note_checks(&self, external_id: &str, user: &str, reads: &[GateClipRead], write: bool) {
        let Some(parts) = self.heart.get() else {
            return;
        };
        for made in [false, true] {
            parts.checked.forget(&NoteKey::new(external_id, user, made));
        }
        if !write {
            return;
        }
        for read in reads {
            let key = NoteKey::new(external_id, user, read.made);
            let Some(video) = read.read.video.clone() else {
                continue;
            };
            match read.answer.filter(|_| read.read.final_check) {
                Some(answer) => {
                    info!(
                        "{user}'s check of video {video} for {external_id} is final: a replay of it is not checked again for {} days",
                        crate::services::fingerprint::checked_videos::NOTE_DAYS
                    );
                    parts.checked.note(
                        key,
                        crate::services::fingerprint::checked_videos::CheckedVideo {
                            video,
                            reading: read.read.reading,
                            answer,
                            shim_channels: read.read.shim_channels,
                            at: parts.checked.now(),
                        },
                    );
                }
                None => parts.checked.forget(&key),
            }
        }
    }

    /// The clip prints a holder's hold already keeps, or that their last gate took.
    fn prints_for(&self, provider: &str, external_id: &str, holder: &Holder) -> ClipPrints {
        let base =
            crate::services::common::heart_acquisition_coordinator::track_base_key(provider, external_id);
        if let Some(kept) = self
            .clip_prints
            .lock()
            .get(&(base.clone(), holder.user.trim().to_lowercase()))
        {
            return kept.clone();
        }
        let Some(parts) = self.heart.get() else {
            return ClipPrints::default();
        };
        // A whole heard print is read only while the sample stored beside it is the sample of
        // the record its holder carries.
        let (whole_heard, whole_of) = holder_whole(holder).unzip();
        let mut prints = ClipPrints {
            whole_heard,
            whole_of,
            ..Default::default()
        };
        for record in parts.holds.records_for(&base) {
            let held = ClipPrints::of_hold(&record, &holder.user);
            prints.clip = prints.clip.or(held.clip);
            if prints.whole_heard.is_none() {
                prints.whole_heard = held.whole_heard;
                prints.whole_of = held.whole_of;
            }
        }
        prints
    }

    /// Keeps what a gate's clip check took until the holder's hold keeps it, and saves it at once
    /// into every hold of the song the holder is in.
    fn keep_prints(&self, provider: &str, external_id: &str, user: &str, prints: ClipPrints) {
        if prints == ClipPrints::default() {
            return;
        }
        let base =
            crate::services::common::heart_acquisition_coordinator::track_base_key(provider, external_id);
        if let Some(parts) = self.heart.get() {
            for record in parts.holds.records_for(&base) {
                if record
                    .holders
                    .iter()
                    .any(|holder| holder.user.trim().eq_ignore_ascii_case(user.trim()))
                {
                    prints.save_to(&parts.holds, &record.key(), user);
                }
            }
        }
        let mut kept = self.clip_prints.lock();
        // Bounded: a print waits here only between a gate and its hold.
        if kept.len() >= MOST_KEPT_PRINTS {
            kept.clear();
        }
        kept.insert((base, user.trim().to_lowercase()), prints);
    }
}

/// What building a gate came to, as the heart chain reads it.
fn start_of(built: GateBuild) -> GateStart {
    match built {
        GateBuild::Ready(gate) => GateStart::Ready(gate),
        GateBuild::Hold {
            gate,
            waiting_for,
            line,
            question,
        } => GateStart::Hold {
            gate,
            waiting_for,
            line,
            question,
        },
    }
}

#[cfg(test)]
#[path = "download_verification_imitation_tests.rs"]
mod imitation_tests;

impl DownloadVerificationService {
    /// Files one file of a hearted album (one of a whole album's import) among its `unfilled`
    /// tracks, in catalog order, by its own sound against each track's own recording: printed and
    /// looked up once, each track's gate judging it, then [`album_gates::file_among`]. Positions
    /// never decide, and its labels are judged only against the track it is filed against. Answers
    /// where it is filed and, for a file that lands, the verdict it is tagged by.
    pub async fn file_album_file(
        &self,
        path: &Path,
        labels: LabelSource,
        gate: &AlbumGate,
        unfilled: &[usize],
        acquisition_key: &str,
    ) -> (TrackFiling, Option<VerificationResult>) {
        let tracks: Vec<(usize, &AlbumGateTrack)> = unfilled
            .iter()
            .filter_map(|index| gate.tracks.get(*index).map(|track| (*index, track)))
            .collect();
        if tracks.is_empty() {
            return (
                TrackFiling::Refuse(octo_core::fingerprint::heart_gate::Refusal::Unknown),
                None,
            );
        }
        let gates: Vec<HeartGate> = tracks.iter().map(|(_, track)| gate.gate_for(track)).collect();
        let candidate = HeartCandidate {
            labels,
            identity: None,
            acquisition_key: acquisition_key.to_string(),
        };
        let songs: Vec<Option<String>> = tracks
            .iter()
            .map(|(_, track)| Some(track.catalog_track_id.clone()).filter(|id| !id.is_empty()))
            .collect();
        let checks = self.verify_for_tracks(path, &candidate, &gates, &songs).await;
        let (title, seconds) = album_gates::title_and_length(&path.to_string_lossy());
        let read: Vec<TrackCheck> = tracks
            .iter()
            .zip(&checks)
            .map(|((index, track), check)| TrackCheck {
                track: *index,
                verdict: check.verdict.clone(),
                reading: check.reading.clone(),
                no_recording: track.r.ids.is_empty(),
                fits: album_gates::fits(track, title.as_deref(), seconds),
            })
            .collect();
        let filing = album_gates::file_among(&read);
        let at = match &filing {
            TrackFiling::Land { track, .. } | TrackFiling::Hold { track, .. } => {
                tracks.iter().position(|(index, _)| index == track)
            }
            TrackFiling::Refuse(_) => None,
        };
        let verification = match (&filing, at) {
            (TrackFiling::Land { .. }, Some(at)) => {
                self.note_if_keyless_accept(&checks[at].verdict);
                Some(Self::kept_verification(&checks[at], &gates[at]))
            }
            (_, Some(at)) => Some(checks[at].verification.clone()),
            (_, None) => checks.first().map(|check| check.verification.clone()),
        };
        (filing, verification)
    }
}

/// The most clip prints kept between a gate and its hold.
const MOST_KEPT_PRINTS: usize = 256;

#[cfg(test)]
#[path = "download_verification_heart_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "download_verification_gate_tests.rs"]
mod gate_tests;

#[cfg(test)]
#[path = "download_verification_album_tests.rs"]
mod album_tests;
