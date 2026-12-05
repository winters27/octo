//! The imitation of a play in the heart's chain: what it leaves is filed with each hold, a real
//! play wins wherever it comes in (during the imitation, in a hold, mid-chain), the version Octo
//! plays is kept in its own words, and a held album track's song heart imitates too.

use std::path::PathBuf;
use std::sync::Arc;

use octo_core::common::Clock;
use octo_core::fingerprint::heart_gate::{ExpectedSeconds, HeardReading, HeardSource};
use octo_core::settings::{AppSettings, HeartDownloadSource, HeartDownloadStep, SubsonicSettings};
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use parking_lot::Mutex;

use super::*;
use crate::services::common::soulseek_hold_store::{HeldAlbumTrack, HoldRoute};
use crate::services::common::test_fakes::{FakeDownloads, FakeLidarr, until};
use crate::services::common::{AcquisitionRequest, GateOutcome};

const VIDEO: &str = "AAAAAAAAAA1";
const PLAYED: &str = "PPPPPPPPPP1";

fn made_record() -> HeardRecord {
    HeardRecord {
        heard_at: Utc::now(),
        source: HeardSource::Video {
            id: VIDEO.into(),
            size: Some(10),
            content_type: "audio/mp4".into(),
            itag: None,
        },
        sample_id: None,
        seconds: None,
        server_made: true,
    }
}

fn real_record() -> HeardRecord {
    HeardRecord {
        heard_at: Utc::now() - chrono::TimeDelta::minutes(5),
        source: HeardSource::Video {
            id: PLAYED.into(),
            size: Some(20),
            content_type: "audio/mp4".into(),
            itag: None,
        },
        sample_id: None,
        seconds: None,
        server_made: false,
    }
}

type During = Box<dyn Fn() + Send + Sync>;

/// Gates built as an imitation of a play leaves them. A holder whose person really played reads
/// `real` (held for `real_hold` when set). Anyone else gets Octo's own record of `VIDEO` read as
/// `made`, or, with `made` None, nothing kept and `VIDEO` tried; held for `hold` when set (with
/// nothing kept and YouTube answering, "not yet proven"); `busy` when YouTube did not answer.
/// `during` runs inside each imitation, after the lane word, whose row note is kept.
#[derive(Default)]
struct ImitatingGates {
    made: Mutex<Option<HeardReading>>,
    hold: Mutex<Option<WaitingFor>>,
    real_hold: Mutex<Option<WaitingFor>>,
    busy: Mutex<bool>,
    during: Mutex<Option<During>>,
    tracker: Mutex<Option<Arc<AcquisitionTracker>>>,
    given: Mutex<Vec<Option<HeardRecord>>>,
    notes: Mutex<Vec<Option<String>>>,
    imitating: Mutex<usize>,
    plain: Mutex<usize>,
    /// What each imitating build let the catalog's clip ask.
    asks: Mutex<Vec<crate::services::fingerprint::catalog_clip::ClipAsk>>,
    /// The first imitation finds no video: it holds with the no-video line, nothing tried.
    no_video_first: Mutex<bool>,
}

impl ImitatingGates {
    fn made(reading: Option<HeardReading>) -> Arc<Self> {
        let gates = ImitatingGates::default();
        *gates.made.lock() = reading;
        Arc::new(gates)
    }

    fn gate(
        &self,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        origin: AcquisitionOrigin,
    ) -> HolderGate {
        self.given.lock().push(holder.heard.clone());
        let mut gate = HeartGate {
            user: holder.user.clone(),
            origin,
            r: None,
            heard: None,
            heard_seconds: None,
            expected_seconds: ExpectedSeconds::NotComputed,
            legacy_heard_seconds: None,
            keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
            reading: HeardReading::NotHeard,
        };
        if let Some(real) = holder.heard.clone().filter(|record| !record.server_made) {
            gate.heard = Some(real);
            gate.reading = HeardReading::RStays { tag: None };
            let start = match *self.real_hold.lock() {
                Some(waiting_for) => GateStart::Hold {
                    gate,
                    waiting_for,
                    line: waiting_line(waiting_for).to_string(),
                    question: None,
                },
                None => GateStart::Ready(gate),
            };
            return HolderGate {
                start,
                imitated: Imitated::default(),
            };
        }
        let note = self
            .tracker
            .lock()
            .clone()
            .and_then(|tracker| tracker.note_of(provider, external_id));
        self.notes.lock().push(note);
        if let Some(during) = self.during.lock().as_ref() {
            during();
        }
        if std::mem::take(&mut *self.no_video_first.lock()) {
            return HolderGate {
                start: GateStart::Hold {
                    gate,
                    waiting_for: WaitingFor::NotYetProven,
                    line: NO_VIDEO_YET.to_string(),
                    question: None,
                },
                imitated: Imitated::default(),
            };
        }
        let busy = *self.busy.lock();
        let mut imitated = Imitated {
            tries: vec![VIDEO.to_string()],
            busy,
            ..Default::default()
        };
        if let Some(reading) = self.made.lock().clone() {
            gate.heard = Some(made_record());
            gate.reading = reading;
            imitated.tries.clear();
        }
        let start = match *self.hold.lock() {
            Some(waiting_for) => GateStart::Hold {
                gate,
                waiting_for,
                line: waiting_line(waiting_for).to_string(),
                question: None,
            },
            None if gate.heard.is_none() && !busy => GateStart::Hold {
                gate,
                waiting_for: WaitingFor::NotYetProven,
                line: NEVER_PLAYED.to_string(),
                question: None,
            },
            None => GateStart::Ready(gate),
        };
        HolderGate { start, imitated }
    }
}

#[async_trait]
impl HeartGates for ImitatingGates {
    async fn build(
        &self,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        origin: AcquisitionOrigin,
    ) -> GateStart {
        *self.plain.lock() += 1;
        self.gate(provider, external_id, holder, origin).start
    }

    async fn build_imitating(
        &self,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        origin: AcquisitionOrigin,
        lane_wait: LaneWait,
        ask: crate::services::fingerprint::catalog_clip::ClipAsk,
    ) -> HolderGate {
        self.asks.lock().push(ask);
        *self.imitating.lock() += 1;
        if holder.heard.as_ref().is_none_or(|record| record.server_made) {
            lane_wait();
        }
        self.gate(provider, external_id, holder, origin)
    }
}

struct Rig {
    coordinator: Arc<HeartAcquisitionCoordinator>,
    queue: Arc<TrackAcquisitionQueue>,
    holds: Arc<SoulseekHoldStore>,
    tracker: Arc<AcquisitionTracker>,
    registry: Arc<ExternalIdRegistry>,
    id: String,
}

/// A heart coordinator whose chain runs `sources` with `gates`, over a registry that knows Help!.
fn chain_rig(sources: &[HeartDownloadSource], gates: Arc<ImitatingGates>) -> Rig {
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            heart_download_sources: sources
                .iter()
                .map(|&source| HeartDownloadStep {
                    source,
                    song_enabled: Some(true),
                    album_enabled: Some(true),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        },
        ..Default::default()
    }));
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    *gates.tracker.lock() = Some(tracker.clone());
    let holds = Arc::new(SoulseekHoldStore::new(None::<PathBuf>));
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let id = registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("The Beatles".into()),
        title: Some("Help!".into()),
        you_tube_id: Some(VIDEO.into()),
        ..Default::default()
    });
    let coordinator = HeartAcquisitionCoordinator::new(
        settings,
        queue.clone(),
        Arc::new(FakeDownloads::default()),
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            tracker: Some(tracker.clone()),
            holds: Some(holds.clone()),
            gates: Some(gates),
            id_registry: Some(registry.clone()),
            ..Default::default()
        },
    );
    tracker.begin(
        "soulseek",
        &id,
        None,
        Some("brandon"),
        Some("The Beatles"),
        Some("Help!"),
        None,
    );
    Rig {
        coordinator,
        queue,
        holds,
        tracker,
        registry,
        id,
    }
}

type Taken = Arc<Mutex<Vec<Arc<AcquisitionRequest>>>>;

/// What the worker does with the `n`th request: None lands it, accepted by every gate on it; Some
/// fails it with these words.
type Judge = Arc<dyn Fn(&AcquisitionRequest, usize) -> Option<String> + Send + Sync>;

fn work(rig: &Rig, judge: Judge) -> (Taken, CancellationToken) {
    let taken: Taken = Arc::default();
    let stop = CancellationToken::new();
    let (queue, seen, token, tracker) = (
        rig.queue.clone(),
        taken.clone(),
        stop.clone(),
        rig.tracker.clone(),
    );
    tokio::spawn(async move {
        let mut n = 0;
        while let Some(request) = queue.dequeue(&token).await {
            seen.lock().push(request.clone());
            let ledger = request.completion.ledger().clone();
            let verdict = judge(&request, n);
            n += 1;
            queue.release(&request);
            match verdict {
                None => {
                    for gate in request.gates() {
                        ledger.record(&gate.user, gate.origin, GateOutcome::Accepted);
                    }
                    tracker.complete(&request.provider, &request.external_id, None);
                    request
                        .completion
                        .try_set_result(format!("/music/{}.m4a", request.external_id));
                }
                Some(words) => {
                    let _ = request.completion.try_set_error(anyhow::anyhow!(words));
                }
            }
        }
    });
    (taken, stop)
}

/// Every source fails; the version kept as it is lands.
fn sources_fail_kept_lands() -> Judge {
    Arc::new(|request: &AcquisitionRequest, _| {
        let keeping = request.source_override == Some(DownloadSource::YouTube)
            && request
                .gates()
                .iter()
                .all(|gate| gate.reading == HeardReading::OnlyHeardOrMaster);
        (!keeping).then(|| "nothing it could prove".to_string())
    })
}

async fn heart_of(rig: &Rig) -> TrackOutcome {
    rig.coordinator
        .acquire_track_outcome(
            "soulseek",
            &rig.id,
            Some("brandon"),
            None,
            &AcquisitionTarget::Shared,
            AcquisitionOrigin::Heart,
        )
        .await
        .expect("ran")
}

fn only_holder(rig: &Rig) -> (HeldAcquisition, Holder) {
    let records = rig.holds.snapshot();
    assert_eq!(records.len(), 1, "{records:?}");
    let record = records[0].clone();
    let holder = record.holders[0].clone();
    (record, holder)
}

/// Nothing proven for a heart nobody played: the version Octo plays is kept as it is, its row
/// saying so in the words of the version Octo plays.
#[tokio::test]
async fn a_never_played_heart_keeps_the_version_octo_plays() {
    let gates = ImitatingGates::made(Some(HeardReading::OnlyHeardOrMaster));
    let rig = chain_rig(&[HeartDownloadSource::Soulseek], gates);
    let (taken, stop) = work(&rig, sources_fail_kept_lands());

    let outcome = heart_of(&rig).await;

    assert_eq!(
        outcome,
        TrackOutcome::KeptAsHeard(format!("/music/{}.m4a", rig.id))
    );
    let taken = taken.lock().clone();
    assert_eq!(taken.len(), 2, "the source, then the version Octo plays itself");
    let kept = taken[1].gates();
    assert!(kept[0].heard.as_ref().is_some_and(|record| record.server_made));
    assert_eq!(
        rig.tracker.note_of("soulseek", &rig.id).as_deref(),
        Some(KEPT_AS_HEARD_BY_OCTO)
    );
    stop.cancel();
}

/// A real play that comes during the imitation wins: the hold is filed with it, not with Octo's
/// record.
#[tokio::test]
async fn a_play_during_the_imitation_wins() {
    let gates = ImitatingGates::made(Some(HeardReading::OnlyHeardOrMaster));
    *gates.hold.lock() = Some(WaitingFor::MusicBrainz);
    let rig = chain_rig(&[HeartDownloadSource::Soulseek], gates.clone());
    let (registry, id) = (rig.registry.clone(), rig.id.clone());
    *gates.during.lock() = Some(Box::new(move || {
        registry.remember_heard(&id, "brandon", real_record(), None);
    }));

    let outcome = heart_of(&rig).await;

    assert_eq!(outcome, TrackOutcome::Held(WaitingFor::MusicBrainz));
    let (_, holder) = only_holder(&rig);
    assert_eq!(
        holder.heard.map(|record| record.source),
        Some(real_record().source),
        "the play wins although it is earlier"
    );
}

/// A real play replaces Octo's record in any hold, whatever it waits for, clearing the
/// imitation's tries; a hold that does not wait on what was heard is not run again for it.
#[tokio::test]
async fn a_play_replaces_the_imitation_in_any_hold() {
    let gates = ImitatingGates::made(Some(HeardReading::OnlyHeardOrMaster));
    *gates.hold.lock() = Some(WaitingFor::MusicBrainz);
    let rig = chain_rig(&[HeartDownloadSource::Soulseek], gates);
    assert_eq!(heart_of(&rig).await, TrackOutcome::Held(WaitingFor::MusicBrainz));
    let (_, holder) = only_holder(&rig);
    assert!(holder.heard.is_some_and(|record| record.server_made));

    rig.coordinator.heard_again(&rig.id, "brandon", &real_record());

    let (record, holder) = only_holder(&rig);
    assert_eq!(record.waiting_for, Some(WaitingFor::MusicBrainz));
    assert_eq!(
        holder.heard.map(|record| record.source),
        Some(real_record().source)
    );
    assert!(holder.imitation_tries.is_empty() && !holder.imitation_busy);
}

/// The imitation's hold arm: a held gate files its holder with Octo's record; a dropped record
/// files the holder "not yet proven" with its tries.
#[tokio::test]
async fn the_imitation_reaches_the_hold_arm() {
    let gates = ImitatingGates::made(Some(HeardReading::OnlyHeardOrMaster));
    *gates.hold.lock() = Some(WaitingFor::AcoustId);
    let rig = chain_rig(&[HeartDownloadSource::Soulseek], gates);
    assert_eq!(heart_of(&rig).await, TrackOutcome::Held(WaitingFor::AcoustId));
    let (_, holder) = only_holder(&rig);
    assert_eq!(
        holder.heard.map(|record| record.source),
        Some(made_record().source)
    );

    let rig = chain_rig(&[HeartDownloadSource::Soulseek], ImitatingGates::made(None));
    assert_eq!(heart_of(&rig).await, TrackOutcome::Held(WaitingFor::NotYetProven));
    let (record, holder) = only_holder(&rig);
    assert_eq!(record.line.as_deref(), Some(NEVER_PLAYED));
    assert!(holder.heard.is_none());
    assert_eq!(holder.imitation_tries, [VIDEO]);
}

/// The imitation's end of the chain: a heart whose imitation YouTube did not answer, with nothing
/// proven, holds "not yet proven" saying it waits for YouTube, its holder marked busy.
#[tokio::test]
async fn the_imitation_reaches_the_chains_end() {
    let gates = ImitatingGates::made(None);
    *gates.busy.lock() = true;
    let rig = chain_rig(&[HeartDownloadSource::Soulseek], gates);
    let (_, stop) = work(&rig, sources_fail_kept_lands());

    assert_eq!(heart_of(&rig).await, TrackOutcome::Held(WaitingFor::NotYetProven));

    let (record, holder) = only_holder(&rig);
    assert_eq!(record.line.as_deref(), Some(IMITATION_WAITS));
    assert!(holder.imitation_busy);
    assert_eq!(holder.imitation_tries, [VIDEO]);
    stop.cancel();
}

/// A real play that comes while the chain runs wins from the next step on: the gate is built again
/// with it, and the next source is judged against what the person heard.
#[tokio::test]
async fn a_play_mid_chain_wins() {
    let gates = ImitatingGates::made(Some(HeardReading::OnlyHeardOrMaster));
    let rig = chain_rig(
        &[HeartDownloadSource::Soulseek, HeartDownloadSource::YouTube],
        gates.clone(),
    );
    let (registry, id) = (rig.registry.clone(), rig.id.clone());
    let (taken, stop) = work(
        &rig,
        Arc::new(move |_: &AcquisitionRequest, n| {
            if n == 0 {
                registry.remember_heard(&id, "brandon", real_record(), None);
            }
            Some("nothing it could prove".to_string())
        }),
    );

    let _ = heart_of(&rig).await;

    let taken = taken.lock().clone();
    assert!(taken.len() >= 2, "{}", taken.len());
    assert!(
        taken[0].gates()[0]
            .heard
            .as_ref()
            .is_some_and(|record| record.server_made)
    );
    assert_eq!(
        taken[1].gates()[0]
            .heard
            .as_ref()
            .map(|record| record.source.clone()),
        Some(real_record().source),
        "the second step runs with the play"
    );
    let asks = gates.asks.lock().clone();
    assert!(
        asks.len() >= 2,
        "built at the start and again with the play: {asks:?}"
    );
    assert!(
        asks.iter().all(|ask| ask.music_brainz),
        "the gate built again with the play may ask MusicBrainz"
    );
    stop.cancel();
}

/// A gate built again with a real play that holds leaves the chain: its holder is filed under the
/// wait, and no other step runs for it.
#[tokio::test]
async fn a_rebuilt_gate_that_holds_leaves_the_chain() {
    let gates = ImitatingGates::made(Some(HeardReading::OnlyHeardOrMaster));
    *gates.real_hold.lock() = Some(WaitingFor::AcoustId);
    let rig = chain_rig(
        &[HeartDownloadSource::Soulseek, HeartDownloadSource::YouTube],
        gates,
    );
    let (registry, id) = (rig.registry.clone(), rig.id.clone());
    let (taken, stop) = work(
        &rig,
        Arc::new(move |_: &AcquisitionRequest, _| {
            registry.remember_heard(&id, "brandon", real_record(), None);
            Some("nothing it could prove".to_string())
        }),
    );

    assert_eq!(heart_of(&rig).await, TrackOutcome::Held(WaitingFor::AcoustId));

    assert_eq!(taken.lock().len(), 1, "no other step ran");
    let (record, holder) = only_holder(&rig);
    assert_eq!(record.waiting_for, Some(WaitingFor::AcoustId));
    assert_eq!(
        holder.heard.map(|record| record.source),
        Some(real_record().source)
    );
    stop.cancel();
}

/// A held album track that a person holds by their heart of the song imitates a play for them
/// when it is checked again, never building their gate without it.
#[tokio::test]
async fn a_held_album_tracks_song_heart_imitates() {
    let gates = ImitatingGates::made(Some(HeardReading::OnlyHeardOrMaster));
    let rig = chain_rig(&[HeartDownloadSource::Soulseek], gates.clone());
    let dir = tempfile::tempdir().expect("a temp dir");
    let file = dir.path().join("help.flac");
    std::fs::write(&file, b"held").expect("written");
    let record = rig.holds.hold(HeldAcquisition {
        kind: HeldKind::Track,
        provider: "soulseek".into(),
        external_id: rig.id.clone(),
        requested_by: Some("brandon".into()),
        held_since_utc: Utc::now(),
        origin: Some(AcquisitionOrigin::AlbumHeart),
        waiting_for: Some(WaitingFor::NotYetProven),
        holders: vec![Holder {
            user: "brandon".into(),
            routes: vec![HoldRoute::Song],
            ..Default::default()
        }],
        held_files: vec![file.to_string_lossy().to_string()],
        album_track: Some(HeldAlbumTrack {
            album_key: "soulseek:help-album".into(),
            ..Default::default()
        }),
        ..Default::default()
    });

    rig.coordinator.resume_held(&record.key());
    until(|| *gates.imitating.lock() >= 1).await;
    assert!(
        gates.asks.lock().iter().all(|ask| ask.music_brainz),
        "a held track's song-route holder may ask MusicBrainz"
    );

    assert_eq!(
        *gates.plain.lock(),
        0,
        "the song heart's gate is never built without it"
    );
    assert_eq!(gates.given.lock()[0], None, "nothing heard: it imitates");
}

/// A heart whose imitation waits for its turn on the lane says so on its row.
#[tokio::test]
async fn a_heart_waiting_for_the_lane_says_so() {
    let gates = ImitatingGates::made(Some(HeardReading::OnlyHeardOrMaster));
    *gates.hold.lock() = Some(WaitingFor::AcoustId);
    let rig = chain_rig(&[HeartDownloadSource::Soulseek], gates.clone());

    let _ = heart_of(&rig).await;

    assert_eq!(gates.notes.lock()[0].as_deref(), Some(GETTING_YOUTUBE_AUDIO));
}

/// A hold "not yet proven" whose song YouTube has no video of runs again when its person plays
/// the song, with what they heard.
#[tokio::test]
async fn a_no_video_hold_wakes_on_a_play() {
    let gates = ImitatingGates::made(None);
    let rig = chain_rig(&[HeartDownloadSource::Soulseek], gates.clone());
    let (_, stop) = work(&rig, sources_fail_kept_lands());
    assert_eq!(heart_of(&rig).await, TrackOutcome::Held(WaitingFor::NotYetProven));

    rig.coordinator.heard_again(&rig.id, "brandon", &real_record());

    until(|| gates.given.lock().len() >= 2).await;
    assert_eq!(
        gates.given.lock()[1].as_ref().map(|record| record.source.clone()),
        Some(real_record().source),
        "it runs again with the play"
    );
    stop.cancel();
}

/// A heart held because YouTube had no video of its song is checked again by Octo's start
/// recheck: once the video is there, it imitates a play of it and keeps the version Octo plays.
#[tokio::test]
async fn a_no_video_hold_is_picked_again_at_start() {
    let gates = ImitatingGates::made(Some(HeardReading::OnlyHeardOrMaster));
    *gates.no_video_first.lock() = true;
    let rig = chain_rig(&[HeartDownloadSource::Soulseek], gates.clone());
    let (_, stop) = work(&rig, sources_fail_kept_lands());
    assert_eq!(heart_of(&rig).await, TrackOutcome::Held(WaitingFor::NotYetProven));
    let (record, _) = only_holder(&rig);
    assert_eq!(record.line.as_deref(), Some(NO_VIDEO_YET));

    rig.coordinator.recheck_at_start(vec![record.key()]).await;

    assert_eq!(*gates.imitating.lock(), 2, "picked again once");
    assert!(
        gates.asks.lock().iter().all(|ask| ask.music_brainz),
        "a heart's chain may ask MusicBrainz, its first run and its run again"
    );
    assert_eq!(gates.given.lock()[1], None, "with nothing heard: it imitates");
    assert!(rig.holds.snapshot().is_empty(), "kept, so nothing holds");
    assert_eq!(
        rig.tracker.note_of("soulseek", &rig.id).as_deref(),
        Some(KEPT_AS_HEARD_BY_OCTO)
    );
    stop.cancel();
}

/// No line of a record Octo made itself says the person heard anything, nor calls a song a
/// preview.
#[test]
fn server_made_gates_never_say_you_heard() {
    use crate::services::fingerprint::download_verification_service::{
        ANOTHER_SONG_OR_TAKE_BY_OCTO, COULD_NOT_TELL_BY_OCTO, HEARD_LOOKUP_BUSY_BY_OCTO,
        SOUND_NOT_READ_BY_OCTO,
    };
    let lines = [
        KEPT_AS_HEARD_BY_OCTO,
        KEPT_NO_SOURCE_BY_OCTO,
        KEPT_UNDECIDED_BY_OCTO,
        KEPT_BESIDE_OWNED_BY_OCTO,
        HEARD_GONE_BY_OCTO,
        IMITATION_WAITS,
        NO_VIDEO_YET,
        GETTING_YOUTUBE_AUDIO,
        VIDEO_CHANGED,
        ACOUST_ID_OFF_BY_OCTO,
        NOT_YET_PROVEN_BY_OCTO,
        KEEP_WAITS_FOR_YOUTUBE_BY_OCTO,
        HEARD_LOOKUP_BUSY_BY_OCTO,
        COULD_NOT_TELL_BY_OCTO,
        SOUND_NOT_READ_BY_OCTO,
        ANOTHER_SONG_OR_TAKE_BY_OCTO,
        crate::services::prefetch::heard_samples::STUCK_LINE_BY_OCTO,
        crate::services::library::upgrade_queue::KEPT_VIDEO_ANOTHER_SONG,
        waiting_line_for(WaitingFor::AcoustIdOff, true),
        waiting_line_for(WaitingFor::SoundUnread, true),
        waiting_line_for(WaitingFor::NotYetProven, true),
    ];
    for line in lines {
        let lower = line.to_lowercase();
        for said in ["you heard", "you hear", "what played", "preview", "\u{2014}"] {
            assert!(!lower.contains(said), "{line:?} says {said:?}");
        }
    }
}
