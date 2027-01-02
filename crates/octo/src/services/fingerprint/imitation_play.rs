//! The imitation of a play for a heart nobody played: one at a time, in the order they asked,
//! through YouTube's interactive lane, as a person's own play would go. The video is the one a
//! play's start would take, its whole stream is copied as a play copies it, and the record it
//! leaves is Octo's own (`server_made`), which nobody heard. The busy imitations wait in
//! [`ImitationWake`] for YouTube to answer again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use chrono::Utc;
use octo_core::fingerprint::heart_gate::{HeardRecord, HeardSource, WaitingFor};
use tokio::sync::oneshot;
use tracing::info;

use super::download_verification_service::{HeartParts, YOUTUBE_PEER};
use crate::services::common::heart_acquisition_coordinator::track_base_key;
use crate::services::common::{HeldAcquisition, HeldKind, Holder};
use crate::services::prefetch::PreviewCopies;
use crate::services::prefetch::heard_samples::{ScratchPrint, sample_id_of};
use crate::services::prefetch::preview_copies::ImitationCopy;
use crate::services::soulseek::song_video_pick::VideoPick;

/// How many videos one person's heart may imitate before it waits for a play.
pub const IMITATION_VIDEOS: usize = 3;

/// Told when an imitation waits for its turn on the lane, so the heart's row can say so.
pub type LaneWait = Arc<dyn Fn() + Send + Sync>;

/// One imitation at a time: the pick of the video and the fill of its whole copy run on it, and
/// it is let go before the prints and the lookups. A hold's run (a person already in a hold of
/// the song, woken again) takes the lane ahead of every fresh imitation: it had its turn before
/// it was held, and the lane serves in order, so every fresh imitation still waiting asked after
/// it. Within each, a turn goes to the one that asked first.
#[derive(Default)]
pub struct ImitationLane {
    state: Arc<parking_lot::Mutex<LaneState>>,
}

#[derive(Default)]
struct LaneState {
    /// An imitation holds the lane, or its turn is on its way to one.
    taken: bool,
    /// The place the next asker takes in the order.
    next: u64,
    /// Who waits, by (fresh, place): every hold's run (`false`) before any fresh imitation.
    waiting: BTreeMap<(bool, u64), oneshot::Sender<ImitationTurn>>,
}

/// An imitation's turn on the lane, held until it drops; dropping it hands the lane on.
pub struct ImitationTurn {
    lane: Option<Arc<parking_lot::Mutex<LaneState>>>,
}

impl Drop for ImitationTurn {
    fn drop(&mut self) {
        if let Some(state) = self.lane.take() {
            hand_on(&state);
        }
    }
}

/// The lane goes to the first waiter that still waits; with none, it is free. A waiter that
/// stopped waiting is passed over: its turn goes to the next.
fn hand_on(state: &Arc<parking_lot::Mutex<LaneState>>) {
    loop {
        let next = {
            let mut lane = state.lock();
            match lane.waiting.pop_first() {
                Some((_, sender)) => sender,
                None => {
                    lane.taken = false;
                    return;
                }
            }
        };
        match next.send(ImitationTurn {
            lane: Some(Arc::clone(state)),
        }) {
            Ok(()) => return,
            // Nobody took it: the turn goes to the next waiter here, not through its drop.
            Err(mut turn) => turn.lane = None,
        }
    }
}

impl ImitationLane {
    pub fn new() -> Self {
        Self::default()
    }

    /// Waits for the lane as a fresh imitation: behind every imitation that asked earlier and
    /// every hold's run.
    pub async fn turn(&self) -> ImitationTurn {
        self.wait(true).await
    }

    /// Waits for the lane as a hold's run: ahead of every fresh imitation, behind the holds' runs
    /// that asked earlier.
    pub async fn turn_ahead(&self) -> ImitationTurn {
        self.wait(false).await
    }

    /// The lane at once when nothing runs on it or waits for it; None when the asker has to wait
    /// its turn.
    pub fn try_turn(&self) -> Option<ImitationTurn> {
        let mut lane = self.state.lock();
        if lane.taken || !lane.waiting.is_empty() {
            return None;
        }
        lane.taken = true;
        Some(ImitationTurn {
            lane: Some(Arc::clone(&self.state)),
        })
    }

    async fn wait(&self, fresh: bool) -> ImitationTurn {
        loop {
            let receiver = {
                let mut lane = self.state.lock();
                if !lane.taken && lane.waiting.is_empty() {
                    lane.taken = true;
                    return ImitationTurn {
                        lane: Some(Arc::clone(&self.state)),
                    };
                }
                let place = lane.next;
                lane.next += 1;
                #[allow(
                    clippy::disallowed_methods,
                    reason = "a lane's turn; its owner never waits on a check"
                )]
                let (sender, receiver) = oneshot::channel();
                lane.waiting.insert((fresh, place), sender);
                receiver
            };
            // A turn always comes while the lane lives; a sender dropped without one asks again.
            if let Ok(turn) = receiver.await {
                return turn;
            }
        }
    }
}

/// A run's hold on the whole copy an imitation made, under the run's own id: let go when this
/// drops, once a hold or the run's own hold of what was heard keeps the copy.
pub struct ImitationHold {
    copies: Arc<PreviewCopies>,
    video: String,
    run_id: String,
}

impl ImitationHold {
    fn new(copies: Arc<PreviewCopies>, video: &str, run_id: &str) -> Self {
        ImitationHold {
            copies,
            video: video.to_string(),
            run_id: run_id.to_string(),
        }
    }
}

impl Drop for ImitationHold {
    fn drop(&mut self) {
        self.copies.release(&self.video, &self.run_id);
    }
}

impl std::fmt::Debug for ImitationHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImitationHold")
            .field("video", &self.video)
            .field("run_id", &self.run_id)
            .finish()
    }
}

/// What one build's imitation of a play left on its holder.
#[derive(Debug, Default)]
pub struct Imitated {
    /// The videos tried for the holder, theirs before included, each once.
    pub tries: Vec<String>,
    /// YouTube did not answer.
    pub busy: bool,
    /// The video a first gone answer waits on.
    pub video: Option<String>,
    /// The hold on the copy the imitation made, while nothing else holds it.
    pub copy: Option<ImitationHold>,
}

impl Imitated {
    /// The holder's own imitation, as it stands: for a gate that never imitates.
    pub fn of(holder: &Holder) -> Self {
        Imitated {
            tries: holder.imitation_tries.clone(),
            busy: holder.imitation_busy,
            video: holder.imitation_video.clone(),
            copy: None,
        }
    }

    /// Puts what the imitation left on `holder`: the videos tried, whether YouTube did not
    /// answer, the video a first gone answer waits on (its gone answer counted as the shim's
    /// rounds count one), and `record`, the gate's record, when Octo made it, or dropped one it
    /// made. A real play's record stays as it is.
    pub fn apply(&self, holder: &mut Holder, record: Option<&HeardRecord>) {
        holder.imitation_tries = self.tries.clone();
        holder.imitation_busy = self.busy;
        holder.imitation_video = self.video.clone();
        if self.video.is_some() {
            holder.shim_tries.gone_once = true;
        }
        let made = record.is_some_and(|record| record.server_made)
            || holder.heard.as_ref().is_some_and(|heard| heard.server_made);
        if made {
            holder.heard = record.cloned();
        }
    }
}

/// What one imitation of a play came to.
#[derive(Debug)]
pub(crate) enum Imitation {
    /// The video's whole stream is here: the record Octo made of it, and the run's hold on its
    /// copy (none when the prints came from one scratch fetch).
    Heard {
        record: HeardRecord,
        copy: Option<ImitationHold>,
    },
    /// Nothing to imitate: no lookup found a video (`skipped` false), or every video found is
    /// one the heart may not take (`skipped` true).
    NoVideo { skipped: bool },
    /// YouTube did not answer.
    Busy,
    /// The video answered gone once: the heart waits for the shim's rounds on it.
    GoneOnce(String),
    /// `fpcalc` could not print the video's stream.
    Unprinted(String),
}

/// Adds `video` to `tries` once.
pub(crate) fn add_try(tries: &mut Vec<String>, video: &str) {
    if !video.is_empty() && !tries.iter().any(|known| known == video) {
        tries.push(video.to_string());
    }
}

/// Imitates a play of the song under `external_id`, as a play's start would play it: the
/// routing resolved again; the video the start takes (a person's choice, the waiting video, the
/// pin), else the imitation's own pick (`VideoPicker::pick_for_imitation`), which passes over
/// every video the heart may not take and pins only as that pick allows; `first` ahead of all of
/// them while the heart may take it (the video a first gone answer waited on). Never a video
/// refused for the song, gone from YouTube, refused for a heart of the song, marked as another
/// take of the song's catalog track for a routing no choice holds, or in `tried`: a pin the heart
/// may not take stays for plays. The whole stream is copied as a play
/// copies it (one fill per video), or, with the disk under its floor, printed from one scratch
/// fetch. A video confirmed gone is given up (an Octo pin of it picked again for plays too) and
/// the next one tried; a first gone answer waits. The pick and the fill run on the lane, one
/// imitation at a time; `lane_wait` is told when this one waits for its turn, and `ahead` (a hold's
/// run) waits ahead of every fresh imitation. Every answer YouTube gave is told to the wake.
pub(crate) async fn imitate(
    parts: &HeartParts,
    provider: &str,
    external_id: &str,
    tried: &[String],
    first: Option<String>,
    lane_wait: Option<&LaneWait>,
    ahead: bool,
) -> Imitation {
    let base = track_base_key(provider, external_id);
    let Some(routing) = parts.registry.resolve_song(external_id, true) else {
        return Imitation::NoVideo { skipped: false };
    };
    if routing.lock().has_stream_ref() {
        return Imitation::NoVideo { skipped: false };
    }
    let _turn = match parts.lane.try_turn() {
        Some(turn) => turn,
        None => {
            if let Some(wait) = lane_wait {
                wait();
            }
            if ahead {
                parts.lane.turn_ahead().await
            } else {
                parts.lane.turn().await
            }
        }
    };
    let mut first = first;
    let mut gone: Vec<String> = Vec::new();
    loop {
        let tries: Vec<String> = tried.iter().chain(gone.iter()).cloned().collect();
        let snapshot = routing.snapshot();
        let skip = parts
            .picker
            .imitation_skip(external_id, &snapshot, YOUTUBE_PEER, &tries);
        let waited_on = first.take().filter(|video| {
            let others: Vec<String> = tries.iter().filter(|known| *known != video).cloned().collect();
            !parts
                .picker
                .imitation_skip(external_id, &snapshot, YOUTUBE_PEER, &others)
                .contains(video)
        });
        let video = match waited_on {
            Some(video) => video,
            None => {
                let start = parts.picker.start_video(&routing);
                for left in &start.left {
                    parts.copies.drop_copy(left);
                }
                match start.video.filter(|video| !skip.contains(video)) {
                    Some(video) => video,
                    // The imitation's own pick: every video in `skip` (the take's marks among them)
                    // passed over; it pins as a play's pick would only while the take marks
                    // nothing, else only YouTube Music's own row of the song over a marked pin.
                    None => match parts
                        .picker
                        .pick_for_imitation(external_id, &routing, &skip)
                        .await
                    {
                        // What the song plays after the pick (the Fill pin landed, or a play pinned
                        // a video meanwhile) is what a start takes, unless it is one to skip.
                        VideoPick::Picked(hit) => routing
                            .snapshot()
                            .you_tube_id
                            .filter(|pinned| !pinned.is_empty() && !skip.contains(pinned))
                            .unwrap_or(hit.video_id),
                        VideoPick::None => {
                            parts.samples.imitation_answered(&base, false);
                            info!("Imitation of {external_id}: YouTube has no video the heart may take");
                            return Imitation::NoVideo {
                                skipped: !skip.is_empty(),
                            };
                        }
                        VideoPick::Busy => {
                            parts.samples.imitation_answered(&base, true);
                            info!("Imitation of {external_id}: YouTube did not answer the pick");
                            return Imitation::Busy;
                        }
                    },
                }
            }
        };
        // The format a fill is named with: the song's own stream's, while it plays this video.
        let snapshot = routing.snapshot();
        let itag = (snapshot.you_tube_id.as_deref() == Some(video.as_str()))
            .then(|| parts.registry.song_stream_facts(external_id))
            .flatten()
            .and_then(|facts| facts.itag)
            .and_then(|itag| itag.trim().parse::<u32>().ok());
        let run_id = uuid::Uuid::new_v4().simple().to_string();
        info!("Imitation of {external_id}: video {video}");
        match parts.copies.imitation_copy(&video, itag, &run_id).await {
            ImitationCopy::Ready {
                size,
                content_type,
                itag,
                length,
                ..
            } => {
                parts.samples.imitation_answered(&base, false);
                // The length the copy's stream named is the video's own: kept on the song while it
                // plays that video (a stream length replaces a listed one; another format's only
                // fills a blank), so no later lookup has to learn it.
                if let Some(facts) = length.facts() {
                    parts.registry.remember_stream(external_id, &video, &facts);
                }
                let source = HeardSource::Video {
                    id: video.clone(),
                    size: Some(size),
                    content_type,
                    itag,
                };
                let record = HeardRecord {
                    heard_at: Utc::now(),
                    sample_id: Some(sample_id_of(&source)),
                    // The video's own length: the copy's stream named it, else the song knows it.
                    seconds: length
                        .seconds
                        .filter(|seconds| *seconds > 0)
                        .or_else(|| parts.registry.video_seconds_of(external_id, &video))
                        .filter(|seconds| *seconds > 0),
                    source,
                    server_made: true,
                };
                return Imitation::Heard {
                    record,
                    copy: Some(ImitationHold::new(parts.copies.clone(), &video, &run_id)),
                };
            }
            ImitationCopy::NoRoom => {
                let song_seconds = parts
                    .registry
                    .video_seconds_of(external_id, &video)
                    .filter(|seconds| *seconds > 0);
                match parts.samples.scratch_print(&video, itag, song_seconds).await {
                    ScratchPrint::Ready {
                        size,
                        content_type,
                        sample_id,
                    } => {
                        parts.samples.imitation_answered(&base, false);
                        let record = HeardRecord {
                            heard_at: Utc::now(),
                            source: HeardSource::Video {
                                id: video.clone(),
                                size: Some(size),
                                content_type,
                                itag,
                            },
                            sample_id: Some(sample_id),
                            // The video's own length, as the song knows it for that video.
                            seconds: parts
                                .registry
                                .video_seconds_of(external_id, &video)
                                .filter(|seconds| *seconds > 0),
                            server_made: true,
                        };
                        return Imitation::Heard { record, copy: None };
                    }
                    ScratchPrint::Busy => {
                        parts.samples.imitation_answered(&base, true);
                        return Imitation::Busy;
                    }
                    ScratchPrint::NotPrinted => {
                        parts.samples.imitation_answered(&base, false);
                        info!("Imitation of {external_id}: fpcalc could not print video {video}");
                        return Imitation::Unprinted(video);
                    }
                    ScratchPrint::Gone => {}
                }
            }
            ImitationCopy::Busy => {
                parts.samples.imitation_answered(&base, true);
                info!("Imitation of {external_id}: YouTube did not answer for video {video}");
                return Imitation::Busy;
            }
            ImitationCopy::Gone => {}
        }
        // A fresh resolve says the video is gone or refused.
        parts.samples.imitation_answered(&base, false);
        if !(parts.samples.is_gone(&video) || parts.samples.gone_answer(&video)) {
            info!("Imitation of {external_id}: video {video} answered gone once; the heart waits on it");
            return Imitation::GoneOnce(video);
        }
        info!("Imitation of {external_id}: video {video} is gone from YouTube; the next video is tried");
        let _ = parts.picker.after_dead(external_id, &routing, &video).await;
        gone.push(video);
    }
}

/// Whether `record` is a busy imitation's hold: a song's "not yet proven" hold in which someone's
/// imitation of a play found YouTube not answering.
pub fn is_busy_hold(record: &HeldAcquisition) -> bool {
    record.kind == HeldKind::Track
        && record.waiting_for == Some(WaitingFor::NotYetProven)
        && record.holders.iter().any(|holder| holder.imitation_busy)
}

/// The busy imitations' holds, kept in memory (rebuilt from the holds at Octo's start) and woken
/// one at a time while YouTube answers: each proof that YouTube answers wakes each of them at
/// most once, the next only once the one before got an answer or never reached its imitation,
/// and the drain stops at the first busy answer.
#[derive(Default)]
pub struct ImitationWake {
    state: parking_lot::Mutex<WakeState>,
}

#[derive(Default)]
struct WakeState {
    /// The busy holds' keys, oldest first.
    busy: Vec<String>,
    /// How many proofs that YouTube answers were seen.
    proofs: u64,
    /// Each hold's last wake, by the proof it was woken under.
    visited: HashMap<String, u64>,
    /// Each hold's last busy round counted, by the proof it was counted under.
    counted: HashMap<String, u64>,
    /// The hold woken now, and what its imitation answered: Some(true) busy.
    running: Option<(String, Option<bool>)>,
    /// Holds whose run got past its gates: none is woken again until that run ends.
    past: HashSet<String>,
}

impl ImitationWake {
    pub fn new() -> Self {
        Self::default()
    }

    /// The busy holds as `holds` has them, in its order: the list at Octo's start.
    pub fn rebuild(&self, holds: &[HeldAcquisition]) {
        let mut state = self.state.lock();
        state.busy = holds
            .iter()
            .filter(|record| is_busy_hold(record))
            .map(HeldAcquisition::key)
            .collect();
    }

    /// A hold was filed or changed: listed (at the end) while it is a busy hold, let go once it
    /// is not.
    pub fn filed(&self, record: &HeldAcquisition) {
        let key = record.key();
        let mut state = self.state.lock();
        if is_busy_hold(record) {
            if !state.busy.contains(&key) {
                state.busy.push(key);
            }
        } else {
            state.busy.retain(|known| *known != key);
        }
    }

    /// YouTube answered (a play's stream, a round's proof, an imitation): one more proof, and the
    /// hold to wake now, if any.
    pub fn proof(&self) -> Option<String> {
        self.state.lock().proofs += 1;
        self.next()
    }

    /// The hold to wake now, if any: none while one woken runs; else the oldest this proof has not
    /// woken yet.
    pub fn next(&self) -> Option<String> {
        let mut guard = self.state.lock();
        let state = &mut *guard;
        if state.running.is_some() {
            return None;
        }
        let proofs = state.proofs;
        let key = state
            .busy
            .iter()
            .find(|key| state.visited.get(*key) != Some(&proofs) && !state.past.contains(*key))
            .cloned()?;
        state.visited.insert(key.clone(), proofs);
        state.running = Some((key.clone(), None));
        Some(key)
    }

    /// The imitation of the song `base` (a hold's base key) answered, `busy` or not.
    pub fn answered(&self, base: &str, busy: bool) {
        let mut state = self.state.lock();
        if let Some((key, answer)) = state.running.as_mut()
            && key.strip_prefix(base).is_some_and(|rest| rest.starts_with(':'))
        {
            *answer = Some(answer.unwrap_or(false) || busy);
        }
    }

    /// The run of the hold `key` ended (it may be woken again from now): when it was the woken hold
    /// and its imitation got an answer that was not busy, or never ran, the next hold to wake.
    pub fn run_ended(&self, key: &str) -> Option<String> {
        {
            let mut state = self.state.lock();
            state.past.remove(key);
            let busy = match &state.running {
                Some((running, answer)) if running == key => *answer == Some(true),
                _ => return None,
            };
            state.running = None;
            if busy {
                return None;
            }
        }
        self.next()
    }

    /// The run of the hold `key` got past its gates: it is not woken again until that run ends,
    /// and when it is the woken hold its turn ends here, not when its download ends. The next hold
    /// to wake, unless its imitation answered busy.
    pub fn gates_up(&self, key: &str) -> Option<String> {
        {
            let mut state = self.state.lock();
            state.past.insert(key.to_string());
            let busy = match &state.running {
                Some((running, answer)) if running == key => *answer == Some(true),
                _ => return None,
            };
            state.running = None;
            if busy {
                return None;
            }
        }
        self.next()
    }

    /// Whether the run of the hold `key` got past its gates and has not ended.
    pub fn is_past(&self, key: &str) -> bool {
        self.state.lock().past.contains(key)
    }

    /// `key` is no busy hold any more: it leaves the list, and its turn ends.
    pub fn forget(&self, key: &str) {
        let mut state = self.state.lock();
        state.busy.retain(|known| known != key);
        state.visited.remove(key);
        state.counted.remove(key);
        state.past.remove(key);
        if state.running.as_ref().is_some_and(|(running, _)| running == key) {
            state.running = None;
        }
    }

    /// Whether a busy round of the hold `key` counts now: a proof came since its last counted
    /// one (and at least one ever).
    pub fn counts_busy(&self, key: &str) -> bool {
        let mut state = self.state.lock();
        let proofs = state.proofs;
        if state.counted.get(key).copied().unwrap_or(0) < proofs {
            state.counted.insert(key.to_string(), proofs);
            true
        } else {
            false
        }
    }

    /// The hold woken now.
    pub fn running(&self) -> Option<String> {
        self.state.lock().running.as_ref().map(|(key, _)| key.clone())
    }

    /// The busy holds' keys, oldest first.
    pub fn listed(&self) -> Vec<String> {
        self.state.lock().busy.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use octo_core::fingerprint::heart_gate::{AcquisitionOrigin, WaitingFor};
    use parking_lot::Mutex;

    use super::{ImitationLane, ImitationWake};
    use crate::services::common::{HeldAcquisition, HeldKind, Holder};

    /// A song's "not yet proven" hold, its holder's imitation busy or not.
    fn hold(id: &str, busy: bool) -> HeldAcquisition {
        HeldAcquisition {
            kind: HeldKind::Track,
            provider: "soulseek".into(),
            external_id: id.into(),
            origin: Some(AcquisitionOrigin::Heart),
            waiting_for: Some(WaitingFor::NotYetProven),
            holders: vec![Holder {
                user: "anna".into(),
                imitation_busy: busy,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// Each proof wakes each busy hold at most once, the next only once the one before got an
    /// answer or never reached its imitation; a busy answer stops the drain; nothing loops.
    #[test]
    fn the_drain_never_stops_or_loops() {
        let wake = ImitationWake::new();
        let (a, b, c) = (hold("a", true), hold("b", true), hold("c", false));
        wake.rebuild(&[a.clone(), b.clone(), c.clone()]);
        assert_eq!(wake.listed(), [a.key(), b.key()]);
        assert_eq!(
            wake.next(),
            Some(a.key()),
            "the list at start is woken by the first event"
        );
        assert_eq!(wake.next(), None, "one runs at a time");
        wake.answered(&a.base_key(), false);
        assert_eq!(wake.run_ended(&a.key()), Some(b.key()));
        // b never reached its imitation: its turn ends, and nothing is left for this proof.
        assert_eq!(wake.run_ended(&b.key()), None);
        assert_eq!(wake.next(), None, "each once per proof");

        assert_eq!(wake.proof(), Some(a.key()));
        wake.answered(&a.base_key(), true);
        assert_eq!(wake.run_ended(&a.key()), None, "a busy answer stops the drain");

        // A hold that is no busy hold any more leaves the list; a new one joins at its end.
        wake.filed(&hold("a", false));
        let d = hold("d", true);
        wake.filed(&d);
        assert_eq!(wake.listed(), [b.key(), d.key()]);
        wake.forget(&b.key());
        assert_eq!(wake.listed(), [d.key()]);
        // Another song's answer is not the woken hold's.
        assert_eq!(wake.proof(), Some(d.key()));
        wake.answered("Track:soulseek:d2", true);
        assert_eq!(wake.running(), Some(d.key()));
        assert_eq!(wake.run_ended(&d.key()), None, "nothing else to wake");
    }

    /// A hold past its gates hands the drain on, unless its imitation answered busy, and is not
    /// woken again until its run ends.
    #[test]
    fn a_hold_past_its_gates_hands_on_and_waits_for_its_run_to_end() {
        let wake = ImitationWake::new();
        let (a, b) = (hold("a", true), hold("b", true));
        wake.rebuild(&[a.clone(), b.clone()]);
        assert_eq!(wake.proof(), Some(a.key()));
        wake.answered(&a.base_key(), false);
        assert_eq!(
            wake.gates_up(&a.key()),
            Some(b.key()),
            "a's turn ends at its gates"
        );
        assert!(wake.is_past(&a.key()));
        assert_eq!(wake.gates_up(&b.key()), None, "nothing is left for this proof");
        assert_eq!(wake.proof(), None, "both are past their gates");
        assert_eq!(wake.run_ended(&a.key()), None);
        assert!(!wake.is_past(&a.key()));
        assert_eq!(
            wake.proof(),
            Some(a.key()),
            "a's run ended: it may be woken again"
        );
        wake.answered(&a.base_key(), true);
        assert_eq!(wake.gates_up(&a.key()), None, "a busy answer stops the drain");
    }

    /// A busy round counts only once per proof that YouTube answers, and never before the first.
    #[test]
    fn busy_rounds_count_only_after_a_proof() {
        let wake = ImitationWake::new();
        assert!(!wake.counts_busy("k"), "no proof yet");
        assert_eq!(wake.proof(), None);
        assert!(wake.counts_busy("k"));
        assert!(!wake.counts_busy("k"), "once per proof");
        wake.proof();
        assert!(wake.counts_busy("k"));
        assert!(wake.counts_busy("other"), "each hold counts for itself");
    }

    /// Ten imitations asked while one runs take the lane one at a time, in the order they asked,
    /// and every one of them gets its turn.
    #[tokio::test]
    async fn imitations_wait_their_turn() {
        let lane = Arc::new(ImitationLane::new());
        let first = lane.turn().await;
        assert!(lane.try_turn().is_none(), "the lane is taken");
        let order: Arc<Mutex<Vec<usize>>> = Arc::default();
        // How many run now, and the most that ever ran at once.
        let running: Arc<Mutex<(usize, usize)>> = Arc::default();
        let mut imitations = Vec::new();
        for n in 0..10 {
            let (lane, order, running) = (lane.clone(), order.clone(), running.clone());
            imitations.push(tokio::spawn(async move {
                let _turn = lane.turn().await;
                {
                    let mut now = running.lock();
                    now.0 += 1;
                    now.1 = now.1.max(now.0);
                }
                // The pick and the fill.
                tokio::time::sleep(Duration::from_millis(2)).await;
                order.lock().push(n);
                running.lock().0 -= 1;
                n
            }));
            // Each asks before the next one does.
            tokio::task::yield_now().await;
        }
        assert!(lane.try_turn().is_none(), "nobody passes the waiters");
        assert!(order.lock().is_empty(), "nobody passed the running imitation");
        drop(first);
        let mut verdicts = Vec::new();
        for imitation in imitations {
            verdicts.push(imitation.await.expect("it ran"));
        }
        assert_eq!(
            verdicts,
            (0..10).collect::<Vec<_>>(),
            "every one reached its verdict"
        );
        assert_eq!(
            *order.lock(),
            (0..10).collect::<Vec<_>>(),
            "in the order they asked"
        );
        assert_eq!(running.lock().1, 1, "one at a time");
        assert!(lane.try_turn().is_some(), "free once all are done");
    }

    /// A hold's run that asks for the lane after fresh imitations takes the next turn, ahead of
    /// them; the fresh ones keep their order behind it, and one that asks after it still comes
    /// after the others.
    #[tokio::test]
    async fn a_holds_run_takes_the_lane_ahead_of_fresh_imitations() {
        let lane = Arc::new(ImitationLane::new());
        let first = lane.turn().await;
        let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
        let mut waits = Vec::new();
        for (name, ahead) in [
            ("a", false),
            ("b", false),
            ("c", false),
            ("held", true),
            ("d", false),
        ] {
            let (lane, order) = (lane.clone(), order.clone());
            waits.push(tokio::spawn(async move {
                let _turn = if ahead {
                    lane.turn_ahead().await
                } else {
                    lane.turn().await
                };
                order.lock().push(name);
            }));
            // Each asks before the next one does.
            tokio::task::yield_now().await;
        }
        assert!(order.lock().is_empty(), "nobody passed the running imitation");
        drop(first);
        for wait in waits {
            wait.await.expect("it ran");
        }
        assert_eq!(*order.lock(), ["held", "a", "b", "c", "d"]);
        assert!(lane.try_turn().is_some(), "free once all are done");
    }

    /// An imitation that stops waiting for its turn never keeps the lane from the next one.
    #[tokio::test]
    async fn a_wait_that_stops_never_keeps_the_lane() {
        let lane = Arc::new(ImitationLane::new());
        let first = lane.turn().await;
        let gone = {
            let lane = lane.clone();
            tokio::spawn(async move {
                let _turn = lane.turn_ahead().await;
            })
        };
        tokio::task::yield_now().await;
        gone.abort();
        let _ = gone.await;
        let next = {
            let lane = lane.clone();
            tokio::spawn(async move {
                let _turn = lane.turn().await;
            })
        };
        tokio::task::yield_now().await;
        drop(first);
        tokio::time::timeout(Duration::from_secs(10), next)
            .await
            .expect("the next one got its turn")
            .expect("it ran");
        assert!(lane.try_turn().is_some(), "free once all are done");
    }
}
