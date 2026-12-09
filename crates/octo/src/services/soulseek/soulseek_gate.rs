//! One downloaded file judged at a source's check point. A heart's or a play's file is judged by
//! each asker's own gate ([`DownloadVerificationService::verify_for_heart`]) and never by the
//! shipped `verify` or the song's YouTube preview; every other origin keeps the shipped checks,
//! with the AcoustID reading's refusals added when its R is known, and an import or replacement
//! whose lookup would have to wait for its bulk turn moves its file to the one hold path instead.

use octo_core::fingerprint::heart_gate::{
    AcquisitionOrigin, FileFacts, GateVerdict, HeardReading, HeardRecording, HeardSource, HeartGate,
    ImportJudgement, Refusal, TagClaim, Undecided, WaitingFor, import_judgement,
};
use octo_core::fingerprint::name_check::{ArtistTest, AskedIdentity, NameDecision};
use octo_core::fingerprint::verification::{RecordingProof, length_fits, read_answer};
use octo_core::soulseek::ProvenIds;

use super::*;
use crate::services::common::album_gates::{self, AlbumGateTrack, TrackCheck};
use crate::services::common::heart_acquisition_coordinator::{
    KEEP_WAITS_FOR_YOUTUBE, KEEP_WAITS_FOR_YOUTUBE_BY_OCTO, VIDEO_CHANGED, waiting_line, waiting_line_for,
};
use crate::services::common::song_finder::ACOUST_ID_BUSY;
use crate::services::common::soulseek_hold_store::held_root;
use crate::services::common::{AcquisitionHeld, GateOutcome, HeldAcquisition, HeldKind, PlayOutcome};
use crate::services::fingerprint::catalog_clip::ClipPrints;
use crate::services::fingerprint::download_verification_service::GateBuild;
use crate::services::fingerprint::download_verification_service::{HeartCandidate, HeartCheck, LabelSource};
use crate::services::gate::library_read::{open_tags, read_file_facts};
use octo_core::fingerprint::heart_gate::HeardRecord;
use octo_core::settings::YouTubeDownloadFormat;

/// What a source's check point did with one downloaded file.
#[derive(Debug)]
pub(crate) enum FileJudged {
    /// Keep it, tagged by this verdict.
    Keep(VerificationResult),
    /// It is not kept. `shared` when the file is not the song at all, so the peer's file is
    /// remembered for every download; otherwise only the R of each gate that refused it
    /// (`refused`) remembers it, and none when no gate refused it (a file no gate could decide is
    /// thrown away and remembered by nobody). `verdict` is the shipped reading of its sound, for
    /// the words and the YouTube loop.
    Refuse {
        reason: String,
        shared: bool,
        verdict: VerificationResult,
        refused: Vec<HeardRecording>,
    },
    /// It waits in the one hold path, where it was moved, and the acquisition holds.
    Hold(AcquisitionHeld),
    /// A play's file nothing could prove: thrown away, and the play keeps none.
    NotProven(String),
    /// A gated filesystem error (`Stale`, `NeedsGate`, or `RootFileError`) surfaced while
    /// checking or holding the file; callers must exit for outer-loop handling without blaming
    /// peers or discarding the file.
    GateError(anyhow::Error),
}

/// Whether a gate is a heart's or a play's, judged by its asker's own gate wherever it runs.
fn personal(gate: &HeartGate) -> bool {
    matches!(
        gate.origin,
        AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart | AcquisitionOrigin::Play
    )
}

/// Whether a download is judged by its askers' own gates: a heart's or a play's with a gate.
pub(crate) fn gated(download: &TrackDownload) -> bool {
    matches!(
        download.origin,
        Some(AcquisitionOrigin::Heart | AcquisitionOrigin::AlbumHeart | AcquisitionOrigin::Play)
    ) && !download.gates.is_empty()
}

/// Whether every gate of a download reads that nothing proves which recording played, so only the
/// heard audio itself or its master can be kept: YouTube's copies are never tried for it.
pub(crate) fn only_heard_or_master(download: &TrackDownload) -> bool {
    gated(download)
        && download
            .gates
            .iter()
            .all(|gate| gate.reading == HeardReading::OnlyHeardOrMaster)
}

/// Whether a gate's record is one Octo made itself, which nobody heard.
fn made_by_octo(gate: &HeartGate) -> bool {
    gate.heard.as_ref().is_some_and(|heard| heard.server_made)
}

/// The words a gate's verdict leaves in the downloads log; `made` for a gate whose record Octo
/// made itself, told by the version Octo plays for the song.
fn verdict_words(verdict: &GateVerdict, made: bool) -> (&'static str, &'static str) {
    if made {
        return made_verdict_words(verdict);
    }
    match verdict {
        GateVerdict::Accept { by, .. } => match by {
            octo_core::fingerprint::heart_gate::Acceptance::HeardAudio => {
                ("The very audio you heard", "Kept as the copy that played")
            }
            octo_core::fingerprint::heart_gate::Acceptance::Sound => (
                "AcoustID: the recording you heard",
                "Its sound proves the version",
            ),
            octo_core::fingerprint::heart_gate::Acceptance::HeardMaster => {
                ("The master you heard", "It matches what played, window by window")
            }
            octo_core::fingerprint::heart_gate::Acceptance::SameTake => (
                "The same take you heard",
                "It sounds like what played and runs as long, and names no other version",
            ),
        },
        GateVerdict::Refuse(refusal) => (
            "Not the version you heard; thrown away",
            match refusal {
                Refusal::DiffersFromHeard => "It does not sound like what played",
                Refusal::Label => "Its own tags name another recording",
                Refusal::AnotherRecording => "AcoustID names another recording",
                Refusal::NoEntry => "AcoustID has no entry for its sound, and it is not the master you heard",
                Refusal::Unknown => "AcoustID cannot say what it is, and it is not the master you heard",
                Refusal::Unreadable => "AcoustID could not check it by its sound",
            },
        ),
        GateVerdict::Undecided(Undecided::KeepHeardCopy) => (
            "Not provably the version you heard; thrown away",
            "AcoustID cannot tell this version apart, and it is not the master you heard",
        ),
        GateVerdict::Undecided(Undecided::NotYetProven) => (
            "Not provably the version you want; thrown away",
            "Nothing was heard yet to prove it by",
        ),
        GateVerdict::Hold(_) => ("Waiting before it is kept", "Moved aside until it can be checked"),
    }
}

/// [`verdict_words`] for a gate whose record Octo made itself.
fn made_verdict_words(verdict: &GateVerdict) -> (&'static str, &'static str) {
    match verdict {
        GateVerdict::Accept { by, .. } => match by {
            octo_core::fingerprint::heart_gate::Acceptance::HeardAudio => (
                "The audio Octo plays for this song",
                "Kept as the copy Octo plays",
            ),
            octo_core::fingerprint::heart_gate::Acceptance::Sound => (
                "AcoustID: the recording Octo plays for this song",
                "Its sound proves the version",
            ),
            octo_core::fingerprint::heart_gate::Acceptance::HeardMaster => (
                "The master Octo plays for this song",
                "It matches the song's YouTube audio, window by window",
            ),
            octo_core::fingerprint::heart_gate::Acceptance::SameTake => (
                "The same take as the song's YouTube audio",
                "It sounds like the song's YouTube audio and runs as long, and names no other version",
            ),
        },
        GateVerdict::Refuse(refusal) => (
            "Not the version Octo plays for this song; thrown away",
            match refusal {
                Refusal::DiffersFromHeard => "It does not sound like the song's YouTube audio",
                Refusal::Label => "Its own tags name another recording",
                Refusal::AnotherRecording => "AcoustID names another recording",
                Refusal::NoEntry => {
                    "AcoustID has no entry for its sound, and it is not the master Octo plays"
                }
                Refusal::Unknown => "AcoustID cannot say what it is, and it is not the master Octo plays",
                Refusal::Unreadable => "AcoustID could not check it by its sound",
            },
        ),
        GateVerdict::Undecided(Undecided::KeepHeardCopy) => (
            "Not provably the version Octo plays for this song; thrown away",
            "AcoustID cannot tell this version apart, and it is not the master Octo plays",
        ),
        GateVerdict::Undecided(Undecided::NotYetProven) => (
            "Not provably the version Octo plays for this song; thrown away",
            "Nothing proves it yet",
        ),
        GateVerdict::Hold(_) => ("Waiting before it is kept", "Moved aside until it can be checked"),
    }
}

/// The YouTube note of a download whose every gate's record Octo made itself.
pub(crate) const ONLY_THE_VERSION_OCTO_PLAYS: &str =
    "Only the version Octo plays for this song, or its very master, can be kept";

/// A copy that landed for someone else, judged for a gate whose record Octo made itself.
const LANDED_IS_OCTO_PLAYS: &str = "The copy that landed for someone else is the version Octo plays";

/// A copy that landed for someone else, not proven for a gate whose record Octo made itself.
const LANDED_NOT_OCTO_PLAYS: &str =
    "The copy that landed for someone else is not provably the version Octo plays";

/// The line a row holds with while a file of `gate` waits for `waiting_for`.
fn file_line_for(gate: &HeartGate, waiting_for: WaitingFor) -> &'static str {
    match waiting_for {
        WaitingFor::AcoustId => "Waiting for AcoustID",
        other => waiting_line_for(other, made_by_octo(gate)),
    }
}

/// The words a gate's verdict leaves in the downloads log for its own file: a heart never played
/// heard nothing, so its same take and its master are told by the song it hearted.
fn gate_words(gate: &HeartGate, verdict: &GateVerdict) -> (&'static str, &'static str) {
    match verdict {
        GateVerdict::Accept {
            by: octo_core::fingerprint::heart_gate::Acceptance::SameTake,
            ..
        } if gate.reading == HeardReading::NotHeard => (
            "The same take as the song you hearted",
            "AcoustID hears this song, it runs as long, and it names no other version",
        ),
        GateVerdict::Accept {
            by: octo_core::fingerprint::heart_gate::Acceptance::HeardMaster,
            ..
        } if gate.reading == HeardReading::NotHeard => (
            "The same recording as the song you hearted",
            "It matches the song's own audio, window by window",
        ),
        other => verdict_words(other, made_by_octo(gate)),
    }
}

/// Records in `ledger` what the gate of someone who joined another acquisition said of its file:
/// the outcome for their person, and which acceptance passed it when one did.
pub(crate) fn record_joiner(
    ledger: &crate::services::common::GateLedger,
    gate: &HeartGate,
    verdict: &GateVerdict,
) {
    let outcome = match verdict {
        GateVerdict::Accept { .. } => GateOutcome::Accepted,
        GateVerdict::Hold(waiting) => GateOutcome::Held(*waiting),
        other => GateOutcome::NotAccepted(not_kept(verdict_words(other, made_by_octo(gate)).1)),
    };
    ledger.record(&gate.user, gate.origin, outcome);
    if let GateVerdict::Accept { by, .. } = verdict {
        ledger.record_accepted(&gate.user, gate.origin, *by);
    }
}

/// Why a gate did not keep a file, as the rest of a sentence about it ("the file is not kept:
/// it does not sound like what played").
fn not_kept(detail: &str) -> String {
    // A name keeps its own spelling.
    if ["AcoustID", "MusicBrainz"]
        .iter()
        .any(|name| detail.starts_with(name))
    {
        return format!("is not kept: {detail}");
    }
    let mut letters = detail.chars();
    match letters.next() {
        Some(first) => format!("is not kept: {}{}", first.to_lowercase(), letters.as_str()),
        None => "is not kept".to_string(),
    }
}

/// A hearted album's track gate's verdict on its file, under the album's rule: the catalog track
/// is the song being downloaded, and the file fits it by its own title tag and length.
fn album_track_verdict(
    gate: &HeartGate,
    check: &HeartCheck,
    song: &Song,
    title: Option<&str>,
    seconds: Option<i32>,
) -> GateVerdict {
    let r = gate.r.clone().unwrap_or_default();
    let track = AlbumGateTrack {
        title: song.title.clone(),
        duration_seconds: crate::services::common::expected_length::as_i32(&gate.expected_seconds),
        ..Default::default()
    };
    album_gates::album_verdict(TrackCheck {
        track: 0,
        verdict: check.verdict.clone(),
        reading: check.reading.clone(),
        no_recording: r.ids.is_empty(),
        fits: album_gates::fits(&track, title, seconds),
    })
}

/// Why a file named in another script is not kept, as the rest of a sentence about the file.
pub(crate) const OTHER_SCRIPT_UNFIT: &str =
    "is named in another script, and its recording cannot be believed at the song's length";
/// Why a file a search by its title alone found is refused by its own tags.
pub(crate) const ANOTHER_ARTIST_BY_TAGS: &str = "is by another artist, by its own tags";
/// What a file a search by its title alone found, whose tags do not say it is the song's
/// artist's, is asked about with.
const TITLE_ONLY_WORDS: &str = "found by its title alone, and its own tags do not name the song's artist";
/// What a download whose R came from names alone is asked about with.
const NAMES_ONLY_WORDS: &str = "checked by names only: MusicBrainz did not answer";
/// What confirms a file named in another script whose recording the song's video is proven to be.
const PROVEN_BY_ITS_VIDEO: &str = "the song's YouTube audio is proven by its sound to be this recording";
/// What confirms a file named in another script that sounds like the song's proven video.
pub(crate) const PROVEN_STREAM_AGREES: &str =
    "it sounds like the song's YouTube audio, which its sound proved is this song";
/// How long a download whose R came from names alone waits for MusicBrainz once more.
pub(crate) const NAMES_ONLY_WAIT: Duration = Duration::from_secs(10);

/// The song a download asked for, by the R of its own origin's gates (their union), never a
/// joiner's.
pub(crate) fn asked_identity(origin: Option<AcquisitionOrigin>, gates: &[HeartGate]) -> AskedIdentity {
    let mut identity = AskedIdentity::default();
    for r in gates
        .iter()
        .filter(|gate| Some(gate.origin) == origin)
        .filter_map(|gate| gate.r.as_ref())
    {
        identity.merge(&AskedIdentity::from_r(r));
    }
    identity
}

/// Asks once more, within `wait`, for the R of each of the download's own gates that came from
/// names alone, the first time it is called for a download (`done`). An R with recordings and not
/// from names takes the old one's place. The gates whose R changed.
pub(crate) async fn rerun_names_only<F, Fut>(
    gates: &mut [HeartGate],
    origin: Option<AcquisitionOrigin>,
    done: &mut bool,
    wait: Duration,
    rebuild: F,
) -> Vec<HeartGate>
where
    F: Fn(HeartGate) -> Fut,
    Fut: Future<Output = Option<HeardRecording>>,
{
    let mut rebuilt = Vec::new();
    if *done {
        return rebuilt;
    }
    *done = true;
    for gate in gates
        .iter_mut()
        .filter(|gate| Some(gate.origin) == origin && gate.r.as_ref().is_some_and(|r| r.names_only))
    {
        if let Ok(Some(r)) = tokio::time::timeout(wait, rebuild(gate.clone())).await
            && !r.names_only
            && !r.ids.is_empty()
        {
            gate.r = Some(r);
            rebuilt.push(gate.clone());
        }
    }
    rebuilt
}

/// What a file named in another script comes to.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum OtherScriptSays {
    /// Kept by this verdict: confirmed by proven ids, kept unproven, or any other verdict as it was.
    Settled(VerificationResult),
    /// Not kept, and nothing remembered against it: its recording cannot be believed at the
    /// song's length.
    Drop(VerificationResult),
}

/// A file AcoustID names in another script: confirmed when the song's video (`video`, its video
/// now) is proven by its sound to be that very recording (`proven`); kept unproven when the
/// recording can be believed and the file runs the song's catalog length (`catalog_seconds`);
/// otherwise dropped. Every other verdict is settled as it is.
pub(crate) fn settle_other_script(
    verdict: VerificationResult,
    proven: Option<&ProvenIds>,
    video: Option<&str>,
    catalog_seconds: Option<i32>,
) -> OtherScriptSays {
    if verdict.verdict != VerificationVerdict::Inconclusive
        || verdict.reason != InconclusiveReason::OtherScript
    {
        return OtherScriptSays::Settled(verdict);
    }
    let named = verdict.recording_id.clone().filter(|id| !id.is_empty());
    let proven_recording = proven
        .filter(|proven| video.is_some_and(|video| video == proven.video))
        .and_then(|proven| proven.recording.clone());
    if let (Some(named), Some(proven_recording)) = (&named, &proven_recording)
        && named.eq_ignore_ascii_case(proven_recording)
    {
        let recording = proven_recording.clone();
        return OtherScriptSays::Settled(confirmed_by_proof(verdict, &recording, PROVEN_BY_ITS_VIDEO));
    }
    let believed = named.as_deref().is_some_and(|named| {
        verdict.lookup.as_ref().is_some_and(|lookup| {
            lookup.results.iter().any(|result| {
                result.recordings.iter().any(|recording| {
                    recording.recording_id.eq_ignore_ascii_case(named)
                        && trustworthy(recording, result, verdict.duration_seconds)
                })
            })
        })
    });
    let fits = match (
        catalog_seconds.filter(|seconds| *seconds > 0),
        Some(verdict.duration_seconds).filter(|seconds| *seconds > 0),
    ) {
        (Some(catalog), Some(file)) => length_fits(f64::from(file), f64::from(catalog)),
        _ => false,
    };
    if believed && fits {
        OtherScriptSays::Settled(unproven(verdict))
    } else {
        OtherScriptSays::Drop(verdict)
    }
}

/// The recording the video `video` is proven by its sound to be, when it is one of the asked
/// recordings.
pub(crate) fn proven_asked(
    routing: &SoulseekRouting,
    video: &str,
    identity: &AskedIdentity,
) -> Option<String> {
    let proven = routing.proven.as_ref().filter(|proven| proven.video == video)?;
    proven
        .recording
        .clone()
        .filter(|recording| identity.holds_recording(recording))
}

/// `verdict` confirmed as `recording` by a proof of sound, in `evidence`'s words. No names come
/// with it: the file is tagged with the recording id alone.
pub(crate) fn confirmed_by_proof(
    verdict: VerificationResult,
    recording: &str,
    evidence: &str,
) -> VerificationResult {
    VerificationResult {
        verdict: VerificationVerdict::Confirmed,
        reason: InconclusiveReason::None,
        recording_id: Some(recording.to_string()),
        evidence: Some(evidence.to_string()),
        ..verdict
    }
}

/// `verdict` kept with nothing proving it is the song: no recording tags, the row says so.
pub(crate) fn unproven(verdict: VerificationResult) -> VerificationResult {
    VerificationResult {
        proof: RecordingProof::SongNotProven,
        ..verdict
    }
}

/// A download whose R came from names alone (and still has no recording) is never confirmed by
/// names: a verdict they would confirm, other than by an ISRC, is asked about instead.
pub(crate) fn names_only_settled(
    verdict: VerificationResult,
    identity: &AskedIdentity,
) -> VerificationResult {
    if !identity.names_only
        || !identity.recordings.is_empty()
        || verdict.verdict != VerificationVerdict::Confirmed
        || verdict.by_code
    {
        return verdict;
    }
    unproven(VerificationResult {
        verdict: VerificationVerdict::Inconclusive,
        reason: InconclusiveReason::NamesOnly,
        evidence: Some(NAMES_ONLY_WORDS.to_string()),
        r#match: None,
        ..verdict
    })
}

/// What a file a search by its title alone found comes to by its own tags.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TitleOnlySays {
    Keep(VerificationResult),
    Refuse(VerificationResult),
}

/// A file only the search by title alone found, short of a confirmation: its own artist
/// (`own_artist`) is held to the song's by the name rule. Another artist refuses it; the song's
/// keeps it as it was; anything else (no artist tag, names that cannot be compared) keeps it
/// unproven, for Review.
pub(crate) fn title_only_says(
    verdict: VerificationResult,
    own_artist: Option<&str>,
    artist: &str,
    title: &str,
    identity: &AskedIdentity,
) -> TitleOnlySays {
    if verdict.verdict == VerificationVerdict::Confirmed {
        return TitleOnlySays::Keep(verdict);
    }
    let decision = match own_artist {
        Some(own) => octo_core::fingerprint::name_check::artist_decision(
            identity,
            artist,
            title,
            own,
            &[],
            &[],
            ArtistTest::Shipped,
        ),
        None => NameDecision::CantTell,
    };
    match decision {
        NameDecision::Agree => TitleOnlySays::Keep(verdict),
        NameDecision::Differ => TitleOnlySays::Refuse(verdict),
        NameDecision::CantTell if verdict.needs_review() => TitleOnlySays::Keep(unproven(verdict)),
        NameDecision::CantTell => TitleOnlySays::Keep(unproven(VerificationResult {
            verdict: VerificationVerdict::Inconclusive,
            reason: InconclusiveReason::SourceDisagreed,
            evidence: Some(TITLE_ONLY_WORDS.to_string()),
            ..verdict
        })),
    }
}

/// The artist a file's own tags name: its artist, else its album artist, a placeholder read as
/// none. None when it names none or its labels cannot be read.
pub(crate) fn own_artist(path: &str, labels: &LabelSource) -> Option<String> {
    let from = match labels {
        LabelSource::TheFile => path.to_string(),
        LabelSource::Delivered(delivered) => delivered.to_string_lossy().into_owned(),
        LabelSource::None => return None,
    };
    let file = open_tags(&from).ok()?;
    let named = |name: Option<String>| name.filter(|name| !SongIdentity::is_placeholder_artist(name));
    named(file.first_performer()).or_else(|| named(file.first_album_artist()))
}

/// The R the import rule holds a file to: the first R with recordings among the gates of the
/// download's own origin. None for a replacement the rule does not hold, whose R is the catalog's.
pub(crate) fn import_r(
    origin: Option<AcquisitionOrigin>,
    gates: &[HeartGate],
    import_rule: bool,
) -> Option<HeardRecording> {
    if origin == Some(AcquisitionOrigin::Replacement) && !import_rule {
        return None;
    }
    gates
        .iter()
        .filter(|gate| Some(gate.origin) == origin)
        .filter_map(|gate| gate.r.clone())
        .find(|r| !r.ids.is_empty())
}

/// The downloads log's line for a file kept with nothing proving it is the song.
fn log_unproven(base: &BaseDownloadService, track_key: &str, verdict: &VerificationResult) {
    let detail = match verdict.reason {
        InconclusiveReason::OtherScript => {
            "AcoustID names it in another script, so its names can neither confirm nor refuse it"
        }
        InconclusiveReason::NamesOnly => "Checked by names only: MusicBrainz did not answer",
        _ => "Found by its title alone, and its own tags do not name the song's artist",
    };
    base.log_step(
        track_key,
        acquisition_event_kinds::CHECK,
        "Not proven to be this song",
        Some(detail),
    );
}

/// The line a row holds with while a file waits for `waiting_for`.
fn file_line(waiting_for: WaitingFor) -> &'static str {
    match waiting_for {
        WaitingFor::AcoustId => "Waiting for AcoustID",
        other => waiting_line(other),
    }
}

impl SoulseekDownloadService {
    /// The song's routing as it is now, for working out a joiner's expectation.
    fn routing_of(&self, download: &TrackDownload) -> Option<SoulseekRouting> {
        self.id_registry
            .peek_song(&download.track_id)
            .map(|shared| shared.snapshot())
    }

    /// Judges one downloaded file at a source's check point. `peer` is the Soulseek peer and file
    /// it came from, when it did; `identity` is the file's own identity when it is a copy of the
    /// kind heard audio is.
    pub(crate) async fn judge_file(
        &self,
        base: &BaseDownloadService,
        routing: &SoulseekRouting,
        download: &mut TrackDownload,
        path: &str,
        identity: Option<HeardSource>,
        length_known: bool,
    ) -> FileJudged {
        self.judge_file_labeled(
            base,
            routing,
            download,
            path,
            identity,
            length_known,
            LabelSource::TheFile,
        )
        .await
    }

    /// [`Self::judge_file`] for a file whose own labels are read from `labels`: a Lidarr import's
    /// are the download as delivered, or the file itself only when Lidarr writes no tags, or none.
    #[allow(clippy::too_many_arguments)] // judge_file's inputs and where the file's labels are
    pub(crate) async fn judge_file_labeled(
        &self,
        base: &BaseDownloadService,
        routing: &SoulseekRouting,
        download: &mut TrackDownload,
        path: &str,
        identity: Option<HeardSource>,
        length_known: bool,
        labels: LabelSource,
    ) -> FileJudged {
        // Everyone who joined the request since the download started is judged too.
        download.refresh_settled(Some(routing)).await;
        if gated(download) {
            return self.judge_by_gates(base, download, path, identity, labels).await;
        }
        let judged = self
            .judge_shipped(base, routing, download, path, length_known, &labels)
            .await;
        if matches!(judged, FileJudged::Keep(_)) {
            // What the checks said of an earlier candidate they refused is not what they said of
            // the file kept: the kept file is everyone's who asked, as the shipped checks keep it.
            download.ledger.clear();
            self.judge_joiners(download, path, identity, labels).await;
        }
        judged
    }

    /// A heart or a play that joined another origin's download is judged by its own gate once the
    /// download's own checks keep the file: the file lands for the download's own askers, and each
    /// joiner counts it as theirs only when their own gate passes it.
    pub(crate) async fn judge_joiners(
        &self,
        download: &TrackDownload,
        path: &str,
        identity: Option<HeardSource>,
        labels: LabelSource,
    ) {
        // The request's gates now: a heart that joined after the download started is a joiner too.
        let gates = download.current_settled(self.routing_of(download).as_ref()).await;
        let joiners: Vec<&HeartGate> = gates.iter().filter(|gate| personal(gate)).collect();
        if gated(download) || joiners.is_empty() {
            return;
        }
        let ledger = &download.ledger;
        if let Some(origin) = download.origin {
            let own = gates
                .iter()
                .filter(|gate| gate.origin == origin)
                .map(|gate| gate.user.clone())
                .chain(download.requested_by.iter().cloned());
            for user in own {
                if ledger.outcome_for(&user, origin).is_none() {
                    ledger.record(&user, origin, GateOutcome::Accepted);
                }
            }
        }
        let candidate = HeartCandidate {
            labels,
            identity,
            acquisition_key: download.acquisition_key.clone(),
        };
        for gate in joiners {
            let check = self
                .verification
                .verify_for_heart(Path::new(path), &candidate, gate)
                .await;
            info!(
                "The gate of {} ({}), who joined {}, for {path}: {:?}",
                gate.user,
                gate.origin.name(),
                download.acquisition_key,
                check.verdict
            );
            record_joiner(ledger, gate, &check.verdict);
        }
    }

    /// A file of the song another person's request landed while this download waited behind it,
    /// judged by this download's own gates as a fresh file is (a hearted album's track by the
    /// album's rule, a Wait for lossless play by its own gate, built now), and never moved or
    /// deleted: whether one passes it, each gate's verdict written in the ledger. None when no gate
    /// of this download judges by sound.
    pub(crate) async fn judge_landed_file(
        &self,
        base: &BaseDownloadService,
        download: &mut TrackDownload,
        path: &str,
    ) -> Option<bool> {
        let routing = self.routing_of(download);
        download.refresh_settled(routing.as_ref()).await;
        let (proven_somehow, _heard) = self.own_play_gate(download).await;
        if !proven_somehow {
            return Some(false);
        }
        if !gated(download) {
            return None;
        }
        let track_key = download.song.external_id.clone().unwrap_or_default();
        let candidate = HeartCandidate {
            labels: LabelSource::TheFile,
            identity: None,
            acquisition_key: download.acquisition_key.clone(),
        };
        let album_file = download
            .gates
            .iter()
            .any(|gate| gate.origin == AcquisitionOrigin::AlbumHeart)
            .then(|| album_gates::title_and_length(path));
        let mut passed = false;
        for gate in &download.gates {
            let mut check = self
                .verification
                .verify_for_heart(Path::new(path), &candidate, gate)
                .await;
            if let (AcquisitionOrigin::AlbumHeart, Some((title, seconds))) = (gate.origin, &album_file) {
                check.verdict = album_track_verdict(gate, &check, &download.song, title.as_deref(), *seconds);
            }
            let accepted = matches!(check.verdict, GateVerdict::Accept { .. });
            let text = match (accepted, made_by_octo(gate)) {
                (true, false) => "The copy that landed for someone else is the version you heard",
                (false, false) => {
                    "The copy that landed for someone else is not provably the version you heard"
                }
                (true, true) => LANDED_IS_OCTO_PLAYS,
                (false, true) => LANDED_NOT_OCTO_PLAYS,
            };
            base.log_step_heard(
                &track_key,
                acquisition_event_kinds::CHECK,
                text,
                Some(gate_words(gate, &check.verdict).1),
                check.verification.heard(),
            );
            info!(
                "The gate of {} ({}) for {track_key}, on the copy that landed for someone else at {path}: {:?}",
                gate.user,
                gate.origin.name(),
                check.verdict
            );
            record_joiner(&download.ledger, gate, &check.verdict);
            passed |= accepted;
        }
        Some(passed)
    }

    /// A heart's or a play's file, judged by each asker's own gate. Kept when one gate accepts it
    /// (each gate's verdict written for its asker); held in the one hold path when none accepts and
    /// one holds (a play never holds: its file is thrown away); otherwise not kept.
    async fn judge_by_gates(
        &self,
        base: &BaseDownloadService,
        download: &mut TrackDownload,
        path: &str,
        identity: Option<HeardSource>,
        labels: LabelSource,
    ) -> FileJudged {
        let track_key = download.song.external_id.clone().unwrap_or_default();
        let candidate = HeartCandidate {
            labels,
            identity,
            acquisition_key: download.acquisition_key.clone(),
        };
        let mut checks = Vec::with_capacity(download.gates.len());
        // A hearted album's track is filed by the album's rule, which reads the file's own title
        // tag and length beside its sound.
        let album_file = download
            .gates
            .iter()
            .any(|gate| gate.origin == AcquisitionOrigin::AlbumHeart)
            .then(|| album_gates::title_and_length(path));
        for gate in &download.gates {
            let mut check = self
                .verification
                .verify_for_heart(Path::new(path), &candidate, gate)
                .await;
            if let (AcquisitionOrigin::AlbumHeart, Some((title, seconds))) = (gate.origin, &album_file) {
                check.verdict = album_track_verdict(gate, &check, &download.song, title.as_deref(), *seconds);
            }
            let (text, detail) = gate_words(gate, &check.verdict);
            base.log_step_heard(
                &track_key,
                acquisition_event_kinds::CHECK,
                text,
                Some(detail),
                check.verification.heard(),
            );
            info!(
                "The gate of {} ({}) for {track_key}: {:?}",
                gate.user,
                gate.origin.name(),
                check.verdict
            );
            checks.push((gate.clone(), check));
        }
        let ledger = &download.ledger;
        let outcome_of = |gate: &HeartGate, verdict: &GateVerdict| match verdict {
            GateVerdict::Accept { .. } => GateOutcome::Accepted,
            GateVerdict::Hold(waiting) => GateOutcome::Held(*waiting),
            other => GateOutcome::NotAccepted(verdict_words(other, made_by_octo(gate)).1.to_string()),
        };

        if let Some((gate, check)) = checks
            .iter()
            .find(|(_, check)| matches!(check.verdict, GateVerdict::Accept { .. }))
        {
            for (other, its) in &checks {
                ledger.record(&other.user, other.origin, outcome_of(other, &its.verdict));
                if let GateVerdict::Accept { by, .. } = its.verdict {
                    ledger.record_accepted(&other.user, other.origin, by);
                }
            }
            let kept = DownloadVerificationService::kept_verification(check, gate);
            // The file carries only a code the sound proved: the song's own when it is one of
            // them, else the first of them, and none when none was proven.
            if let GateVerdict::Accept {
                tags: TagClaim::Recording { isrcs, .. },
                ..
            } = &check.verdict
                && !download
                    .song
                    .isrc
                    .as_deref()
                    .is_some_and(|own| isrcs.iter().any(|code| code.eq_ignore_ascii_case(own)))
            {
                download.song.isrc = isrcs.first().cloned();
            }
            if matches!(
                check.verdict,
                GateVerdict::Accept {
                    tags: TagClaim::AsHeard,
                    ..
                }
            ) {
                // Kept as heard: no tag may claim a catalog recording the sound did not prove.
                download.song.isrc = None;
                download.song.music_brainz_recording_id = None;
            }
            return FileJudged::Keep(kept);
        }

        let holding: Vec<&(HeartGate, _)> = checks
            .iter()
            .filter(|(gate, check)| {
                matches!(check.verdict, GateVerdict::Hold(_)) && gate.origin != AcquisitionOrigin::Play
            })
            .collect();
        if let Some((gate, first)) = holding.first() {
            let GateVerdict::Hold(waiting_for) = first.verdict else {
                unreachable!("only holds were kept");
            };
            let line =
                if gate.origin == AcquisitionOrigin::AlbumHeart && waiting_for == WaitingFor::NotYetProven {
                    album_gates::tracks_wait_line(1)
                } else {
                    file_line_for(gate, waiting_for).to_string()
                };
            let moved = match move_to_hold_with_pass(base, &download.song, path, download.passes.as_ref()) {
                Ok(Some(moved)) => moved,
                Ok(None) => {
                    return FileJudged::Refuse {
                        reason: "the file could not be moved aside to wait".to_string(),
                        shared: false,
                        verdict: first.verification.clone(),
                        refused: Vec::new(),
                    };
                }
                Err(err) => return FileJudged::GateError(err.into_anyhow()),
            };
            for (gate, check) in &checks {
                ledger.record(&gate.user, gate.origin, outcome_of(gate, &check.verdict));
            }
            return FileJudged::Hold(AcquisitionHeld {
                waiting_for,
                line,
                files: vec![moved],
                lidarr: Vec::new(),
                users: holding.iter().map(|(gate, _)| gate.user.clone()).collect(),
            });
        }

        let plays_only = download
            .gates
            .iter()
            .all(|gate| gate.origin == AcquisitionOrigin::Play);
        let (first_gate, first) = &checks[0];
        let reason = not_kept(verdict_words(&first.verdict, made_by_octo(first_gate)).1);
        if plays_only
            && checks
                .iter()
                .any(|(_, check)| matches!(check.verdict, GateVerdict::Hold(_)))
        {
            // A play never holds: what its gate cannot judge now is thrown away.
            let _ = remove_file_with_pass(download.passes.as_ref(), path);
            return FileJudged::NotProven(reason);
        }
        // Whoever's gate could not tell this version apart keeps what they heard if nothing better
        // is proven: their chain reads it here.
        for (gate, check) in &checks {
            if check.verdict == GateVerdict::Undecided(Undecided::KeepHeardCopy) {
                ledger.record(&gate.user, gate.origin, GateOutcome::Undecided);
            }
        }
        // Not the song at all only when its audio cannot even be decoded; every other refusal is
        // one person's version, remembered for them alone. A gate that could not decide refuses
        // nothing: the file is thrown away, and a later play may still prove it.
        let shared = checks.iter().all(|(_, check)| {
            check.verdict == GateVerdict::Refuse(Refusal::Unreadable)
                && check.verification.verdict == VerificationVerdict::Mismatch
        });
        let refused = checks
            .iter()
            .filter(|(_, check)| matches!(check.verdict, GateVerdict::Refuse(_)))
            .map(|(gate, _)| gate.r.clone().unwrap_or_default())
            .collect();
        FileJudged::Refuse {
            reason,
            shared,
            verdict: first.verification.clone(),
            refused,
        }
    }

    /// Every other origin: the shipped checks, held to the song the download's own gates' R
    /// names (ids before names), run on the origin's class (an import's and a replacement's only
    /// when their bulk turn is free at once, else the file waits in the one hold path). A file
    /// named in another script is confirmed only by proven ids and lands unproven only when its
    /// recording can be believed at the song's length; a names-only R confirms nothing by names;
    /// a title-only hit is held to the song's artist by its own tags. The AcoustID reading's
    /// refusals are added when the gate
    /// carries R: a reading of another recording, or a label naming another, refuses a file the
    /// shipped check would confirm. A confirmed file the reading cannot settle lands as "version
    /// not proven", with no recording tags.
    async fn judge_shipped(
        &self,
        base: &BaseDownloadService,
        routing: &SoulseekRouting,
        download: &mut TrackDownload,
        path: &str,
        length_known: bool,
        labels: &LabelSource,
    ) -> FileJudged {
        let (artist, title) = names(routing);
        let track_key = download.song.external_id.clone().unwrap_or_default();
        let class = download
            .origin
            .map_or_else(AcoustIdRateLimiter::class_now, LookupClass::for_origin);
        let bulk = matches!(
            download.origin,
            Some(AcquisitionOrigin::Import | AcquisitionOrigin::Replacement)
        );
        let isrc = download.song.isrc.clone().or(routing.isrc.clone());
        let takes = self.verification.takes_for_routing(routing);
        // The song the download asked for, by its own gates' R.
        let identity = self.shipped_identity(routing, download).await;
        // The tags the shipped checks hold the file to are its own labels, never what Lidarr's
        // import wrote.
        let asked = AcoustIdRateLimiter::with_class(
            class,
            self.verification.verify_labeled_with(
                path,
                labels,
                routing.artist.as_deref(),
                routing.title.as_deref(),
                isrc.as_deref(),
                &takes,
                &identity,
            ),
        );
        let (mut verdict, turned_away) = if bulk {
            AcoustIdRateLimiter::if_free(asked).await
        } else {
            (asked.await, false)
        };
        if turned_away {
            // A bulk wait never keeps the download worker: the file waits for its turn aside.
            return match move_to_hold_with_pass(base, &download.song, path, download.passes.as_ref()) {
                Ok(Some(moved)) => {
                    // Judged while it is there, so it is stamped with its folder's token and a later look tells it.
                    crate::services::common::folder_token::shared()
                        .judge_known_async(vec![moved.clone()])
                        .await;
                    info!("AcoustID's bulk turn is not free for {track_key}; its file waits for it: {moved}");
                    FileJudged::Hold(AcquisitionHeld {
                        waiting_for: WaitingFor::AcoustId,
                        line: file_line(WaitingFor::AcoustId).to_string(),
                        files: vec![moved],
                        lidarr: Vec::new(),
                        users: Vec::new(),
                    })
                }
                Ok(None) => FileJudged::Keep(verdict),
                Err(err) => FileJudged::GateError(err.into_anyhow()),
            };
        }
        // A Find songs pick is never held: with AcoustID not answering, its file is thrown away and
        // the pick ends with words the person can act on.
        if download.origin == Some(AcquisitionOrigin::SongFinderPick)
            && verdict.reason == octo_core::fingerprint::InconclusiveReason::LookupFailed
            && self.verification.is_fingerprinting_enabled()
        {
            info!("AcoustID did not answer for the pick of {track_key}; its file is thrown away: {path}");
            let _ = remove_file_with_pass(download.passes.as_ref(), path);
            return FileJudged::Hold(AcquisitionHeld {
                waiting_for: WaitingFor::AcoustId,
                line: ACOUST_ID_BUSY.to_string(),
                files: Vec::new(),
                lidarr: Vec::new(),
                users: Vec::new(),
            });
        }
        if verdict.verdict == VerificationVerdict::Mismatch {
            match file_exists_with_pass(download.passes.as_ref(), path) {
                Ok(true) => {
                    let file_ms = open_tags(path)
                        .ok()
                        .map(|file| file.duration().as_millis() as i64);
                    verdict = DownloadVerificationService::settle_stray_link(
                        verdict,
                        &title,
                        routing.duration,
                        file_ms,
                    );
                }
                Ok(false) => {}
                Err(err) => return FileJudged::GateError(err.into_anyhow()),
            }
        }
        if verdict.verdict == VerificationVerdict::Mismatch {
            return FileJudged::Refuse {
                reason: verdict.deny_reason.clone(),
                shared: true,
                verdict,
                refused: Vec::new(),
            };
        }

        let gates_r = || {
            download
                .gates
                .iter()
                .map(|gate| gate.r.clone().unwrap_or_default())
                .collect()
        };
        if self.import_refuses(base, download, path, &mut verdict, labels) {
            return FileJudged::Refuse {
                reason: "is another recording by AcoustID's reading".to_string(),
                shared: false,
                verdict,
                refused: gates_r(),
            };
        }
        if let Some(why) = self.denied_by_sound(base, download, &verdict) {
            return FileJudged::Refuse {
                reason: why.to_string(),
                shared: false,
                verdict,
                refused: gates_r(),
            };
        }

        let kept = match self
            .refused_by_preview_on(
                base,
                routing,
                &track_key,
                path,
                verdict,
                length_known,
                bulk,
                &identity,
            )
            .await
        {
            PreviewSays::Keep(kept) => kept,
            PreviewSays::Refuse(reason) => {
                return FileJudged::Refuse {
                    verdict: VerificationResult {
                        deny_reason: reason.clone(),
                        ..Default::default()
                    },
                    reason,
                    shared: true,
                    refused: Vec::new(),
                };
            }
        };
        let video = self.id_registry.song_video(routing);
        let kept = match settle_other_script(
            kept,
            routing.proven.as_ref(),
            video.as_deref(),
            routing.duration,
        ) {
            OtherScriptSays::Settled(kept) => kept,
            OtherScriptSays::Drop(verdict) => {
                info!(
                    "The file of {track_key} is named in another script and its recording cannot be believed at the song's length; it is thrown away and nothing is remembered: {path}"
                );
                base.log_step(
                    &track_key,
                    acquisition_event_kinds::CHECK,
                    "Named in another script; thrown away",
                    Some("Its recording cannot be believed at the song's length, so it is not kept"),
                );
                return FileJudged::Refuse {
                    reason: OTHER_SCRIPT_UNFIT.to_string(),
                    shared: false,
                    verdict,
                    refused: Vec::new(),
                };
            }
        };
        let kept = names_only_settled(kept, &identity);
        let kept = if download.artist_free && self.verification.remembers_rejections() {
            match title_only_says(
                kept,
                own_artist(path, labels).as_deref(),
                &artist,
                &title,
                &identity,
            ) {
                TitleOnlySays::Keep(kept) => kept,
                TitleOnlySays::Refuse(verdict) => {
                    warn!(
                        "The file of {track_key} came from a search by its title alone and its own tags name another artist; refusing it: {path}"
                    );
                    base.log_step(
                        &track_key,
                        acquisition_event_kinds::CHECK,
                        "Another artist; thrown away",
                        Some("Its own tags name another artist than the song's"),
                    );
                    return FileJudged::Refuse {
                        reason: ANOTHER_ARTIST_BY_TAGS.to_string(),
                        shared: true,
                        verdict: VerificationResult {
                            deny_reason: ANOTHER_ARTIST_BY_TAGS.to_string(),
                            ..verdict
                        },
                        refused: Vec::new(),
                    };
                }
            }
        } else {
            kept
        };
        if kept.proof == RecordingProof::SongNotProven {
            log_unproven(base, &track_key, &kept);
        }
        FileJudged::Keep(kept)
    }

    /// The song a shipped download asked for, by its own gates' R. An R from names alone, with no
    /// recording, is asked of MusicBrainz once more (within [`NAMES_ONLY_WAIT`]), once per
    /// download; an R that then names recordings takes its place on the download and its request.
    /// What MusicBrainz is known to have said of the routing artist joins it, never asked: the ids
    /// a search by the artist's name found (which only agree), and R's artists' names when R
    /// carries none.
    pub(crate) async fn shipped_identity(
        &self,
        routing: &SoulseekRouting,
        download: &mut TrackDownload,
    ) -> AskedIdentity {
        let mut identity = asked_identity(download.origin, &download.gates);
        if identity.names_only && identity.recordings.is_empty() {
            let provider = download.song.external_provider.clone().unwrap_or_default();
            let external_id = download.song.external_id.clone().unwrap_or_default();
            let verification = Arc::clone(&self.verification);
            let rebuilt = rerun_names_only(
                &mut download.gates,
                download.origin,
                &mut download.names_rerun,
                NAMES_ONLY_WAIT,
                |gate: HeartGate| {
                    let verification = Arc::clone(&verification);
                    let (provider, external_id) = (provider.clone(), external_id.clone());
                    async move {
                        let mut prints = ClipPrints::default();
                        match verification
                            .build_heart_gate(
                                &provider,
                                &external_id,
                                &gate.user,
                                gate.origin,
                                None,
                                &mut prints,
                            )
                            .await
                        {
                            GateBuild::Ready(built) => built.r,
                            _ => None,
                        }
                    }
                },
            )
            .await;
            for gate in &rebuilt {
                download.live_gates.put(gate);
            }
            identity = asked_identity(download.origin, &download.gates);
        }
        let known = self.verification.known_names(
            routing.artist.as_deref().unwrap_or_default(),
            &identity.artist_ids,
        );
        identity.searched_artist_ids = known.searched_ids;
        if identity.artist_names.is_empty() {
            identity.artist_names = known.artist_names;
        }
        identity
    }

    /// The import rule, for an origin that keeps the shipped checks and whose own gate carries R
    /// (a replacement's only when its R is the original's own recording or it is a Wrong version,
    /// see [`import_r`]): true
    /// when AcoustID's reading names another recording, or one of the file's own labels (read from
    /// `labels`) does, so the file is refused whatever the shipped check said. A confirmed file
    /// the reading cannot settle is marked "version not proven", and carries no recording tags.
    pub(crate) fn import_refuses(
        &self,
        base: &BaseDownloadService,
        download: &TrackDownload,
        path: &str,
        verdict: &mut VerificationResult,
        labels: &LabelSource,
    ) -> bool {
        let track_key = download.song.external_id.clone().unwrap_or_default();
        let Some(r) = import_r(download.origin, &download.gates, download.import_rule) else {
            return false;
        };
        let Some(answer) = verdict.lookup.as_ref().and_then(|lookup| lookup.answer.clone()) else {
            return false;
        };
        let min = base.current_soulseek_settings().effective_min_score_fraction();
        let reading = read_answer(&answer, &r, min);
        let read_labels = |from: &str| {
            let facts = read_file_facts(from, true);
            octo_core::fingerprint::heart_gate::FileLabels {
                isrcs: facts.isrcs,
                recording_id: facts.recording_id,
            }
        };
        let labels = match labels {
            LabelSource::TheFile => read_labels(path),
            LabelSource::Delivered(delivered) => read_labels(&delivered.to_string_lossy()),
            LabelSource::None => octo_core::fingerprint::heart_gate::FileLabels::default(),
        };
        let facts = FileFacts::new(
            octo_core::fingerprint::acoust_id_client::AcoustIdOutcome::Answered(answer),
            labels,
        );
        match import_judgement(&reading, &facts, &r) {
            ImportJudgement::Refuse => {
                warn!(
                    "AcoustID's reading names another recording than {track_key} asked for in {path}; refusing it"
                );
                base.log_step_heard(
                    &track_key,
                    acquisition_event_kinds::CHECK,
                    "Another recording; thrown away",
                    Some("AcoustID, or the file's own tags, name another recording than the one asked for"),
                    verdict.heard(),
                );
                if let Some(origin) = download.origin {
                    for gate in download.gates.iter().filter(|gate| gate.origin == origin) {
                        download.ledger.record(
                            &gate.user,
                            origin,
                            GateOutcome::NotAccepted("another recording".to_string()),
                        );
                    }
                }
                true
            }
            ImportJudgement::Stands { proven: false }
                if verdict.verdict == VerificationVerdict::Confirmed =>
            {
                info!("{track_key} is confirmed, but its sound cannot settle the version: {path}");
                verdict.proof = RecordingProof::NotProven;
                base.log_step(
                    &track_key,
                    acquisition_event_kinds::CHECK,
                    "version not proven",
                    Some("The checks confirm the song, but its sound cannot tell which version it is"),
                );
                false
            }
            ImportJudgement::Stands { .. } => false,
        }
    }

    /// Why a Wrong song or Wrong version replacement refuses this file by its original's sound (its
    /// dominant recording is the original's again, or its song is), or None.
    pub(crate) fn denied_by_sound(
        &self,
        base: &BaseDownloadService,
        download: &TrackDownload,
        verdict: &VerificationResult,
    ) -> Option<&'static str> {
        let deny = download.deny.as_ref()?;
        let answer = verdict.lookup.as_ref()?.answer.as_ref()?;
        let min = base.current_soulseek_settings().effective_min_score_fraction();
        let why = deny.refuses(answer, min)?;
        let track_key = download.song.external_id.clone().unwrap_or_default();
        info!("A replacement for {track_key} {why}; refusing it");
        base.log_step_heard(
            &track_key,
            acquisition_event_kinds::CHECK,
            "The copy you said was wrong, again; thrown away",
            Some("AcoustID hears what the copy it was to replace is"),
            verdict.heard(),
        );
        Some(why)
    }

    /// Whether every gate of a gated download has refused this peer's file before.
    pub(crate) fn denied_for_gates(&self, download: &TrackDownload, username: &str, filename: &str) -> bool {
        let song = download.song.external_id.clone().unwrap_or_default();
        gated(download)
            && download.gates.iter().all(|gate| {
                self.rejected_peers.is_denied_for_heart(
                    &song,
                    &gate.r.clone().unwrap_or_default(),
                    Some(username),
                    Some(filename),
                )
            })
    }

    /// Remembers a peer's file the gates of `refused` (their R) refused, for the song and each of
    /// those R only. None remembers a file no gate refused.
    pub(crate) fn deny_for_gates(
        &self,
        download: &TrackDownload,
        refused: &[HeardRecording],
        username: &str,
        filename: &str,
        reason: &str,
    ) {
        let song = download.song.external_id.clone().unwrap_or_default();
        for r in refused {
            self.rejected_peers
                .deny_for_heart(&song, r, Some(username), Some(filename), reason);
        }
    }
}

impl SoulseekDownloadService {
    /// A0 for a heart's or a play's own heard video: a whole copy of that video's own stream at the
    /// heard format and size, remuxed without re-encoding (AAC in mp4 stays `.m4a`, Opus in webm
    /// becomes `.opus`), then judged with its own identity. Kept, it lands as that video's audio
    /// in the server's YouTube download format (`you_tube_audio::heard_in_format`). None when no
    /// gate heard a video or no such copy is had now; the error when the file waits or a play's is
    /// not proven.
    pub(crate) async fn heard_stream_copy(
        &self,
        base: &BaseDownloadService,
        routing: &SoulseekRouting,
        download: &mut TrackDownload,
        incoming: &str,
    ) -> Option<anyhow::Result<String>> {
        let copies = self.preview_copies.clone()?;
        let heard: Vec<(String, HeardRecord)> = download
            .gates
            .iter()
            .filter(|gate| !matches!(gate.reading, HeardReading::NotHeard | HeardReading::AnotherSong))
            .filter_map(|gate| gate.heard.clone().map(|heard| (gate.user.clone(), heard)))
            .filter(|(_, heard)| heard.source.video_id().is_some())
            .collect();
        let length_known = routing.duration.is_some_and(|s| s > 0);
        let made_users: Vec<String> = download
            .gates
            .iter()
            .filter(|gate| made_by_octo(gate))
            .map(|gate| gate.user.clone())
            .collect();
        let format = base.settings().current().subsonic.you_tube_download_format;
        let mut busy = false;
        for (user, record) in heard {
            let source = record.source.clone();
            let HeardSource::Video {
                id,
                itag,
                content_type,
                ..
            } = &source
            else {
                continue;
            };
            let made = record.server_made;
            // The version Octo plays is the song's video as a play's start takes it now (or, while
            // that is one the person's imitation may not take, the one it took): one Octo made its
            // record of before the song moved on is not it.
            if made && !self.still_made_video(download, &user, id) {
                info!(
                    "The song of {} plays another video than {id} now; the keep checks that one",
                    download.track_id
                );
                return Some(Err(AcquisitionHeld {
                    waiting_for: WaitingFor::NotYetProven,
                    line: VIDEO_CHANGED.to_string(),
                    files: Vec::new(),
                    lidarr: Vec::new(),
                    users: made_users,
                }
                .into()));
            }
            // What is judged, by what identity, and whether it already is in the server's format.
            let (remuxed, identity, in_format) = if made {
                // Nobody heard particular bytes of the stream Octo made its record of: any copy of
                // that very video is it.
                match self
                    .made_copy(&copies, id, format, incoming, download.passes.as_ref())
                    .await
                {
                    Ok(MadeCopy::Here(remuxed, identity)) => (remuxed, identity, false),
                    Ok(MadeCopy::Fetched(landed, identity)) => (landed, identity, true),
                    Ok(MadeCopy::NotNow) => {
                        busy = true;
                        continue;
                    }
                    Ok(MadeCopy::Gone) => continue,
                    Err(err) => return Some(Err(err.into_anyhow())),
                }
            } else {
                let copy = match copies.heard_copy(&source).await {
                    crate::services::prefetch::HeardCopy::Ready(copy) => copy,
                    crate::services::prefetch::HeardCopy::Busy => {
                        busy = true;
                        continue;
                    }
                    crate::services::prefetch::HeardCopy::Gone => continue,
                };
                let Ok(size) = std::fs::metadata(&copy).map(|meta| meta.len()) else {
                    continue;
                };
                let kind = copies
                    .copy_facts(id)
                    .filter(|(known, _)| *known == size)
                    .map(|(_, kind)| kind)
                    .unwrap_or_else(|| content_type.clone());
                let identity = HeardSource::Video {
                    id: id.clone(),
                    size: Some(size),
                    content_type: kind.clone(),
                    itag: *itag,
                };
                let remuxed =
                    match remux_audio_with_pass(&copy, &kind, incoming, id, download.passes.as_ref()).await {
                        Ok(Some(path)) => path,
                        Ok(None) => continue,
                        Err(err) => return Some(Err(err.into_anyhow())),
                    };
                (remuxed, identity, false)
            };
            match self
                .judge_file(base, routing, download, &remuxed, Some(identity), length_known)
                .await
            {
                FileJudged::Keep(verdict) => {
                    if made {
                        info!("Kept video {id}, the version Octo plays, as it is: {remuxed}");
                    } else {
                        info!("Kept the stream of video {id} that played, as it is: {remuxed}");
                    }
                    // The proof is the video; the file is that video's audio in the server's
                    // YouTube download format, which a fresh fetch already is.
                    let landed = if in_format {
                        remuxed.clone()
                    } else {
                        match super::you_tube_audio::heard_in_format_with_pass(
                            self.youtube.as_ref(),
                            &remuxed,
                            id,
                            format,
                            incoming,
                            super::you_tube_audio::FETCH_STALL,
                            download.passes.as_ref(),
                        )
                        .await
                        {
                            Ok(path) => path,
                            Err(err) => return Some(Err(err.into_anyhow())),
                        }
                    };
                    base.log_step(
                        download.song.external_id.as_deref().unwrap_or_default(),
                        acquisition_event_kinds::TRANSFER,
                        &format!("Saved as {}", super::you_tube_audio::label_of(&landed)),
                        Some(super::you_tube_audio::saved_how(&landed)),
                    );
                    download.fetched_from = Some("YouTube".to_string());
                    download.fetched_video = Some(id.clone());
                    verdict.apply_tags_to(&mut download.song);
                    download.song.verification = Some(Box::new(verdict));
                    return Some(Ok(landed));
                }
                FileJudged::GateError(err) => return Some(Err(err)),
                FileJudged::Hold(held) => return Some(Err(held.into())),
                FileJudged::NotProven(_) => {
                    let _ = remove_file_with_pass(download.passes.as_ref(), &remuxed);
                    return Some(Err(not_proven()));
                }
                FileJudged::Refuse { .. } => {
                    let _ = remove_file_with_pass(download.passes.as_ref(), &remuxed);
                }
            }
        }
        // A person's keep whose heard video YouTube does not answer for now waits for it, rather
        // than ending as if the video were gone.
        if busy && download.keep_anyway {
            info!(
                "YouTube does not answer for the heard video of {}; the keep waits for it",
                download.track_id
            );
            let line = if download.gates.iter().all(made_by_octo) {
                KEEP_WAITS_FOR_YOUTUBE_BY_OCTO
            } else {
                KEEP_WAITS_FOR_YOUTUBE
            };
            return Some(Err(AcquisitionHeld {
                waiting_for: WaitingFor::Shim,
                line: line.to_string(),
                files: Vec::new(),
                lidarr: Vec::new(),
                users: download.gates.iter().map(|gate| gate.user.clone()).collect(),
            }
            .into()));
        }
        None
    }

    /// Whether the record Octo made of `video` for `user` is still the version Octo plays for the
    /// song of `download` ([`DownloadVerificationService::still_made_video`]).
    fn still_made_video(&self, download: &TrackDownload, user: &str, video: &str) -> bool {
        let Some(id) = download.song.external_id.as_deref() else {
            return false;
        };
        self.verification.still_made_video(
            crate::services::soulseek::SoulseekMetadataService::PROVIDER_NAME,
            id,
            user,
            video,
        )
    }

    /// A whole copy of the video `id` for a keep of the version Octo plays, whatever its size and
    /// format: the complete copy here, remuxed into `incoming`; else the video's audio fetched
    /// once fresh in the server's YouTube download `format` straight into `incoming`, never into
    /// the copies (every receive bounded by [`super::you_tube_audio::FETCH_STALL`]).
    async fn made_copy(
        &self,
        copies: &PreviewCopies,
        id: &str,
        format: YouTubeDownloadFormat,
        incoming: &str,
        passes: Option<&PassSet>,
    ) -> Result<MadeCopy, GatedFsError> {
        if let Some(copy) = copies.copy_path_of(id, None, None) {
            let kind = copies
                .copy_facts(id)
                .map(|(_, kind)| kind)
                .unwrap_or_else(|| "audio/mp4".to_string());
            if let Some(remuxed) = remux_audio_with_pass(&copy, &kind, incoming, id, passes).await? {
                let identity = HeardSource::Video {
                    id: id.to_string(),
                    size: std::fs::metadata(&copy).map(|meta| meta.len()).ok(),
                    content_type: kind,
                    itag: None,
                };
                return Ok(MadeCopy::Here(remuxed, identity));
            }
        }
        match super::you_tube_audio::fetch_with_pass(
            self.youtube.as_ref(),
            id,
            format,
            incoming,
            super::you_tube_audio::FETCH_STALL,
            passes,
        )
        .await?
        {
            super::you_tube_audio::YouTubeAudio::Saved(landed) => {
                let size = file_size_u64_with_pass(passes, &landed)?;
                let identity = HeardSource::Video {
                    id: id.to_string(),
                    size,
                    content_type: landed_type(&landed).to_string(),
                    itag: None,
                };
                Ok(MadeCopy::Fetched(landed, identity))
            }
            super::you_tube_audio::YouTubeAudio::Gone => Ok(MadeCopy::Gone),
            super::you_tube_audio::YouTubeAudio::NotNow => Ok(MadeCopy::NotNow),
        }
    }

    /// A person's keep of what their hold kept: the first held file still there lands as it is,
    /// nothing judged, marked "kept by you, version not proven", and printed once so a later check
    /// can read its sound; every other held file goes. Only the people whose keep it is count it as
    /// theirs, by no proof: any other gate on the download records nothing, so its own chain runs
    /// its own step. [`KeptHeld::NoneLeft`] when no held file is left; [`KeptHeld::CannotTell`],
    /// deleting nothing and leaving the held files on the download, when one cannot be told (its
    /// folder unreachable).
    pub(crate) async fn keep_held_file(
        &self,
        base: &BaseDownloadService,
        download: &mut TrackDownload,
    ) -> KeptHeld {
        use crate::services::common::folder_token::{self, FileState};
        let routing = self.routing_of(download);
        download.refresh_settled(routing.as_ref()).await;
        let held = std::mem::take(&mut download.held_files);
        let judged = folder_token::shared().judge_known_async(held.clone()).await;
        if judged.contains(&FileState::CannotTell) {
            download.held_files = held;
            return KeptHeld::CannotTell;
        }
        let mut left = held
            .into_iter()
            .zip(judged)
            .filter(|(_, state)| *state == FileState::Present)
            .map(|(file, _)| file);
        let Some(file) = left.next() else {
            return KeptHeld::NoneLeft;
        };
        for other in left {
            let _ = remove_file_with_pass(download.passes.as_ref(), &other);
        }
        let settings = base.current_soulseek_settings();
        let printed = self
            .verification
            .file_printer()
            .fingerprint(
                Path::new(&file),
                settings.effective_fingerprint_seconds(),
                settings.effective_fingerprint_timeout_seconds(),
            )
            .await;
        let seconds = open_tags(&file)
            .ok()
            .map(|tags| tags.duration_seconds())
            .filter(|seconds| *seconds > 0)
            .unwrap_or(printed.decoded_seconds);
        download.song.verification = Some(Box::new(VerificationResult {
            proof: RecordingProof::KeptByYou,
            fingerprint: printed.fingerprint.filter(|print| !print.is_empty()),
            duration_seconds: seconds,
            ..Default::default()
        }));
        download.song.isrc = None;
        download.song.music_brainz_recording_id = None;
        for gate in download.gates.iter().filter(|gate| {
            download
                .keep_for
                .iter()
                .any(|keeper| octo_core::common::dotnet::eq_ignore_case(keeper.trim(), gate.user.trim()))
        }) {
            download
                .ledger
                .record(&gate.user, gate.origin, GateOutcome::Accepted);
        }
        let track_key = download.song.external_id.clone().unwrap_or_default();
        base.log_step(
            &track_key,
            acquisition_event_kinds::CHECK,
            "Kept by you, version not proven",
            None,
        );
        info!("Kept anyway: its held file {file}");
        KeptHeld::File(file)
    }
}

/// What a person's keep of their hold's files found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeptHeld {
    /// This held file lands as it is.
    File(String),
    /// No held file is left.
    NoneLeft,
    /// A held file's folder cannot be read now: nothing was deleted, and the keep waits for it.
    CannotTell,
}

impl SoulseekDownloadService {
    /// A song fetched ahead, before a heart or a play keeps it: kept only as the very copy a person
    /// heard (A0), or by its own sound's clear reading (A1) with proof 2's refusal; anything else
    /// passes it over and the chain runs.
    pub(crate) async fn judge_ahead_copy(
        &self,
        download: &mut TrackDownload,
        path: &str,
        identity: HeardSource,
    ) -> bool {
        let routing = self.routing_of(download);
        download.refresh_settled(routing.as_ref()).await;
        let candidate = HeartCandidate {
            labels: LabelSource::TheFile,
            identity: Some(identity),
            acquisition_key: download.acquisition_key.clone(),
        };
        let mut checks = Vec::with_capacity(download.gates.len());
        for gate in &download.gates {
            let check = self
                .verification
                .verify_for_heart(Path::new(path), &candidate, gate)
                .await;
            checks.push((gate.clone(), check));
        }
        let kept = checks.iter().find(|(_, check)| {
            matches!(
                check.verdict,
                GateVerdict::Accept {
                    by: octo_core::fingerprint::heart_gate::Acceptance::HeardAudio
                        | octo_core::fingerprint::heart_gate::Acceptance::Sound,
                    ..
                }
            )
        });
        let Some((gate, check)) = kept else {
            info!(
                "The copy of {} fetched ahead is not provably what was heard; the chain runs",
                download.track_id
            );
            return false;
        };
        for (other, its) in &checks {
            let outcome = match &its.verdict {
                GateVerdict::Accept { .. } => GateOutcome::Accepted,
                GateVerdict::Hold(waiting) => GateOutcome::Held(*waiting),
                verdict => GateOutcome::NotAccepted(not_kept(verdict_words(verdict, made_by_octo(other)).1)),
            };
            download.ledger.record(&other.user, other.origin, outcome);
            if let GateVerdict::Accept { by, .. } = its.verdict {
                download.ledger.record_accepted(&other.user, other.origin, by);
            }
        }
        let verdict = DownloadVerificationService::kept_verification(check, gate);
        verdict.apply_tags_to(&mut download.song);
        download.song.verification = Some(Box::new(verdict));
        true
    }
}

/// The audio stream of a whole copy of a video's stream, remuxed into its own container without
/// re-encoding: AAC in mp4 as `.m4a`, Opus in webm as `.opus`. None when ffmpeg is missing or
/// failed.
pub(crate) async fn remux_audio_with_pass(
    copy: &Path,
    content_type: &str,
    folder: &str,
    video_id: &str,
    passes: Option<&PassSet>,
) -> Result<Option<String>, GatedFsError> {
    let extension = if content_type.to_ascii_lowercase().contains("webm") {
        "opus"
    } else {
        "m4a"
    };
    create_dir_all_with_pass(passes, folder)?;
    let out = combine(folder, &format!("{video_id}-{}.{extension}", new_guid()));
    let run = tokio::process::Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-y", "-i"])
        .arg(copy)
        .args(["-vn", "-map", "0:a:0", "-c:a", "copy"])
        .arg(&out)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await;
    match run {
        Ok(output) if output.status.success() && file_exists_with_pass(passes, &out)? => Ok(Some(out)),
        Ok(output) => {
            warn!(
                "ffmpeg could not remux the stream of {}: {}",
                copy.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
            let _ = remove_file_with_pass(passes, &out);
            Ok(None)
        }
        Err(e) => {
            warn!("ffmpeg could not run to remux a heard stream: {e}");
            Ok(None)
        }
    }
}

#[cfg(test)]
pub(crate) async fn remux_audio(
    copy: &Path,
    content_type: &str,
    folder: &str,
    video_id: &str,
) -> Option<String> {
    remux_audio_with_pass(copy, content_type, folder, video_id, None)
        .await
        .ok()
        .flatten()
}

/// A copy of the video a keep of the version Octo plays judges, with the identity it is judged by.
enum MadeCopy {
    /// The copy here, remuxed into the incoming folder as it is.
    Here(String, HeardSource),
    /// The video's audio fetched fresh, in the server's YouTube download format.
    Fetched(String, HeardSource),
    /// YouTube serves the video no more.
    Gone,
    /// YouTube did not answer now.
    NotNow,
}

/// The media type of a file a YouTube download landed, by its extension.
fn landed_type(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".opus") || lower.ends_with(".webm") {
        "audio/webm"
    } else if lower.ends_with(".mp3") {
        "audio/mpeg"
    } else {
        "audio/mp4"
    }
}

/// Moves a file into the one hold path, `<download>/.octo-incoming/held/<song>/`, which no sweep
/// touches. A file already there stays. Propagates gated filesystem errors (`Stale`, `NeedsGate`,
/// `RootFileError`) instead of returning `None`.
pub(crate) fn move_to_hold_with_pass(
    base: &BaseDownloadService,
    song: &Song,
    path: &str,
    passes: Option<&PassSet>,
) -> Result<Option<String>, GatedFsError> {
    let download_path = base.download_path();
    if download_path.is_empty() || !file_exists_with_pass(passes, path)? {
        return Ok(None);
    }
    let root = held_root(Path::new(&download_path));
    if Path::new(path).starts_with(&root) {
        return Ok(Some(path.to_string()));
    }
    let record = HeldAcquisition {
        kind: HeldKind::Track,
        provider: song.external_provider.clone().unwrap_or_default(),
        external_id: song.external_id.clone().unwrap_or_default(),
        ..Default::default()
    };
    let folder = record.hold_folder(Path::new(&download_path));
    create_dir_all_with_pass(passes, &folder.to_string_lossy())?;
    let target = folder.join(format!("{}-{}", new_guid(), file_name(path)));
    let target_str = target.to_string_lossy().to_string();
    rename_or_copy_remove_with_pass(passes, path, &target_str)?;
    Ok(Some(target_str))
}

/// A play whose file nothing could prove ends with this error, so a waiting play serves its
/// stand-in.
pub(crate) fn not_proven() -> anyhow::Error {
    PlayOutcome::NotProven.into()
}

#[cfg(test)]
mod made_words_tests {
    use octo_core::fingerprint::heart_gate::{Acceptance, TagClaim};

    use super::*;

    /// Every word a gate whose record Octo made leaves in the downloads log, and every line it
    /// holds with, is told by the version Octo plays: none says the person heard anything or calls
    /// the song a preview.
    #[test]
    fn server_made_verdicts_never_say_you_heard() {
        let mut verdicts: Vec<GateVerdict> = [
            Acceptance::HeardAudio,
            Acceptance::Sound,
            Acceptance::HeardMaster,
            Acceptance::SameTake,
        ]
        .into_iter()
        .map(|by| GateVerdict::Accept {
            by,
            tags: TagClaim::AsHeard,
        })
        .collect();
        verdicts.extend(
            [
                Refusal::DiffersFromHeard,
                Refusal::Label,
                Refusal::AnotherRecording,
                Refusal::NoEntry,
                Refusal::Unknown,
                Refusal::Unreadable,
            ]
            .into_iter()
            .map(GateVerdict::Refuse),
        );
        verdicts.push(GateVerdict::Undecided(Undecided::KeepHeardCopy));
        verdicts.push(GateVerdict::Undecided(Undecided::NotYetProven));
        verdicts.push(GateVerdict::Hold(WaitingFor::Shim));
        let mut lines: Vec<&str> = vec![
            ONLY_THE_VERSION_OCTO_PLAYS,
            LANDED_IS_OCTO_PLAYS,
            LANDED_NOT_OCTO_PLAYS,
            KEEP_WAITS_FOR_YOUTUBE_BY_OCTO,
            VIDEO_CHANGED,
        ];
        for verdict in &verdicts {
            let (step, why) = verdict_words(verdict, true);
            lines.push(step);
            lines.push(why);
        }
        for waiting in [
            WaitingFor::NotYetProven,
            WaitingFor::AcoustIdOff,
            WaitingFor::SoundUnread,
            WaitingFor::Shim,
        ] {
            lines.push(waiting_line_for(waiting, true));
        }
        for line in lines {
            let lower = line.to_lowercase();
            for said in ["you heard", "you hear", "what played", "preview", "\u{2014}"] {
                assert!(!lower.contains(said), "{line:?} says {said:?}");
            }
        }
    }
}
