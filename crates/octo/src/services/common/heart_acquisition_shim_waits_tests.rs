//! A hold that is waiting is never failed, and the runs that really end with nothing end the row
//! themselves: a resumed hold whose every chain failed, a chain that panicked. A second heart of an
//! orphaned Shim hold resumes it; the end of a run that resumed a wait with no video moves the
//! next; the shim's words show on the row and never in the hold.

use std::sync::atomic::Ordering;

use crate::services::common::acquisition_tracker::AcquisitionEnd;
use crate::services::prefetch::heard_samples::SHIM_BUSY_LINE;
use crate::services::prefetch::heard_samples::tests::rig_in;

use super::*;

/// Every ended row the tracker tells, as (key, done).
fn ended_of(rig: &Rig) -> Arc<Mutex<Vec<(String, bool)>>> {
    let ended: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
    let seen = ended.clone();
    let _ = rig.tracker.subscribe_ended(Arc::new(move |end: &AcquisitionEnd| {
        seen.lock().push((end.key.clone(), end.done));
    }));
    ended
}

/// Gates that hold only for the people listed (each for what is listed), and read each person's
/// own heard record, so a chain of a person who heard something keeps the heard audio and ends
/// with the plain line when nothing can be had.
#[derive(Default)]
struct UserGates {
    heard: Mutex<HashMap<String, HeardRecord>>,
    holds: Mutex<HashMap<String, WaitingFor>>,
}

#[async_trait]
impl HeartGates for UserGates {
    async fn build(&self, _: &str, _: &str, holder: &Holder, origin: AcquisitionOrigin) -> GateStart {
        let mut gate = gate(holder, origin);
        gate.heard = holder
            .heard
            .clone()
            .or_else(|| self.heard.lock().get(&holder.user).cloned());
        if gate.heard.is_some() {
            gate.reading = HeardReading::OnlyHeardOrMaster;
        }
        let waiting = self.holds.lock().get(&holder.user).copied();
        match waiting {
            Some(waiting_for) => GateStart::Hold {
                gate,
                waiting_for,
                line: waiting_line(waiting_for).to_string(),
                question: None,
            },
            None => GateStart::Ready(gate),
        }
    }
}

/// A heart held for the shim, resumed with every source failing: the chain ends with the plain
/// line, and the row, released from its hold, fails with it, its ended listener told once.
#[tokio::test]
async fn a_resumed_shim_hold_whose_chain_fails_ends_failed_with_its_line() {
    let gates = HeardGates::reading(HeardReading::OnlyHeardOrMaster);
    gates.heard("brandon", heard_video());
    *gates.hold.lock() = Some(WaitingFor::Shim);
    let rig = rig_with(&[HeartDownloadSource::Soulseek], gates.clone());
    let ended = ended_of(&rig);
    let (_taken, stop) = work(
        &rig,
        Arc::new(|_: &AcquisitionRequest, _| Some("gone".to_string())),
    );

    assert_eq!(
        heart_of(&rig, "brandon").await,
        TrackOutcome::Held(WaitingFor::Shim)
    );
    assert!(rig.tracker.is_held("soulseek", "help"));
    *gates.hold.lock() = None;
    rig.coordinator.resume_held("Track:soulseek:help:Shim");

    until(|| {
        rig.tracker
            .detail("soulseek:help", None)
            .is_some_and(|row| row.state == AcquisitionState::Failed)
    })
    .await;
    until(|| rig.coordinator.resuming.lock().is_empty()).await;
    let row = rig.tracker.detail("soulseek:help", None).expect("the row");
    assert_eq!(row.error.as_deref(), Some(HEARD_GONE));
    assert!(!rig.tracker.is_held("soulseek", "help"));
    assert!(rig.holds.snapshot().is_empty());
    assert_eq!(*ended.lock(), [("soulseek:help".to_string(), false)]);
    stop.cancel();
}

/// A resumed hold whose chain failed while the song is landing (the row is Importing) is not
/// failed: it is the download's to finish.
#[tokio::test]
async fn a_resumed_run_whose_song_is_landing_is_not_failed() {
    let gates = HeardGates::reading(HeardReading::OnlyHeardOrMaster);
    gates.heard("brandon", heard_video());
    *gates.hold.lock() = Some(WaitingFor::Shim);
    let rig = rig_with(&[HeartDownloadSource::Soulseek], gates.clone());
    let ended = ended_of(&rig);
    let tracker = rig.tracker.clone();
    let (_taken, stop) = work(
        &rig,
        Arc::new(move |request: &AcquisitionRequest, _| {
            tracker.stage(
                &request.provider,
                &request.external_id,
                AcquisitionState::Importing,
                None,
                None,
            );
            Some("gone".to_string())
        }),
    );

    assert_eq!(
        heart_of(&rig, "brandon").await,
        TrackOutcome::Held(WaitingFor::Shim)
    );
    *gates.hold.lock() = None;
    rig.coordinator.resume_held("Track:soulseek:help:Shim");
    until(|| rig.coordinator.resuming.lock().is_empty()).await;
    until(|| rig.holds.snapshot().is_empty()).await;

    let row = rig.tracker.detail("soulseek:help", None).expect("the row");
    assert_eq!(row.state, AcquisitionState::Importing, "{row:?}");
    assert!(ended.lock().is_empty());
    stop.cancel();
}

/// Two people wait in one Shim hold; resumed, one person's chain ends with nothing and the
/// other's holds again: the row stays held for the one who waits, never failed.
#[tokio::test]
async fn when_one_persons_chain_ends_with_nothing_the_others_hold_still_waits() {
    let gates = Arc::new(UserGates::default());
    gates.heard.lock().insert("anna".into(), heard_video());
    gates.heard.lock().insert("ben".into(), heard_video());
    let rig = rig_with(&[HeartDownloadSource::Soulseek], gates.clone());
    let ended = ended_of(&rig);
    let record = rig.holds.hold(held(
        "help",
        AcquisitionOrigin::Heart,
        WaitingFor::Shim,
        &["anna", "ben"],
    ));
    rig.coordinator.hold_row_for(&record);
    gates.holds.lock().insert("ben".into(), WaitingFor::Shim);
    let (_taken, stop) = work(
        &rig,
        Arc::new(|_: &AcquisitionRequest, _| Some("gone".to_string())),
    );

    rig.coordinator.resume_held(&record.key());
    until(|| rig.coordinator.resuming.lock().is_empty()).await;

    let waiting = rig.holds.get(&record.key()).expect("ben still waits");
    assert_eq!(users(&waiting), ["ben"]);
    let row = rig.tracker.detail("soulseek:help", None).expect("the row");
    assert_ne!(row.state, AcquisitionState::Failed, "{row:?}");
    assert!(rig.tracker.is_held("soulseek", "help"));
    assert!(ended.lock().is_empty(), "nothing ended for the one who waits");
    stop.cancel();
}

/// A heart chain that panics ends its row with the error line; a resumed run that panics lets go
/// of its claim and keeps its hold, its row held again.
#[tokio::test]
async fn a_heart_chain_that_panics_fails_its_row_and_a_resumed_one_keeps_its_hold() {
    let rig = rig_with(
        &[HeartDownloadSource::Lidarr],
        HeardGates::reading(HeardReading::NotHeard),
    );
    rig.tracker.begin(
        "soulseek",
        "help",
        None,
        Some("brandon"),
        None,
        Some("Help!"),
        None,
    );
    rig.lidarr.panic_next_track.store(true, Ordering::SeqCst);
    rig.coordinator.queue_heart(
        "soulseek",
        "help",
        Some("brandon"),
        AcquisitionTarget::Shared,
        None,
    );
    until(|| rig.lidarr.panics.load(Ordering::SeqCst) == 1).await;
    until(|| {
        rig.tracker
            .detail("soulseek:help", None)
            .is_some_and(|row| row.state == AcquisitionState::Failed)
    })
    .await;
    let row = rig.tracker.detail("soulseek:help", None).expect("the row");
    assert_eq!(row.error.as_deref(), Some("Octo hit an error getting this song"));

    let gates = HeardGates::reading(HeardReading::NotHeard);
    *gates.hold.lock() = Some(WaitingFor::Shim);
    let rig = rig_with(&[HeartDownloadSource::Lidarr], gates.clone());
    assert_eq!(
        heart_of(&rig, "brandon").await,
        TrackOutcome::Held(WaitingFor::Shim)
    );
    *gates.hold.lock() = None;
    rig.lidarr.panic_next_track.store(true, Ordering::SeqCst);
    rig.coordinator.resume_held("Track:soulseek:help:Shim");

    until(|| rig.lidarr.panics.load(Ordering::SeqCst) == 1).await;
    until(|| rig.coordinator.resuming.lock().is_empty()).await;
    assert!(
        rig.holds.get("Track:soulseek:help:Shim").is_some(),
        "the hold is kept"
    );
    let row = rig.tracker.detail("soulseek:help", None).expect("the row");
    assert_ne!(row.state, AcquisitionState::Failed, "{row:?}");
    assert!(rig.tracker.is_held("soulseek", "help"));
    assert!(
        rig.coordinator.claim_run("Track:soulseek:help:Shim"),
        "the panic let go of the claim"
    );
    rig.coordinator.release_run("Track:soulseek:help:Shim");
}

/// A second heart of a Shim hold no round waits on (an orphan) joins it and starts a round, which
/// resumes the hold without a play.
#[tokio::test]
async fn a_second_heart_of_an_orphaned_shim_hold_resumes_it() {
    let shim = MockServer::start().await;
    Mock::given(path("/facts"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(r#"{"fresh":true,"size":1000}"#, "application/json"),
        )
        .mount(&shim)
        .await;
    let dir = tempfile::tempdir().expect("a temp dir");
    let holds = memory_holds();
    let heard = rig_in(dir.path(), &shim.uri(), holds.clone(), 16, 1 << 20);
    let coordinator = HeartAcquisitionCoordinator::new(
        youtube_only(),
        Arc::new(TrackAcquisitionQueue::new()),
        Arc::new(FakeDownloads::default()),
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            tracker: Some(Arc::new(AcquisitionTracker::new(None, Clock::system()))),
            holds: Some(holds.clone()),
            gates: Some(Arc::new(ListedGates::default())),
            heard: Some(heard.samples.clone()),
            ..Default::default()
        },
    );
    let orphan = holds.hold(held(
        "help",
        AcquisitionOrigin::Heart,
        WaitingFor::Shim,
        &["anna"],
    ));
    assert_eq!(heard.samples.shim_waits(), 0, "no round waits on it");

    let outcome = coordinator
        .acquire_track_outcome(
            "soulseek",
            "help",
            Some("ben"),
            None,
            &AcquisitionTarget::Shared,
            AcquisitionOrigin::Heart,
        )
        .await
        .expect("ran");

    assert_eq!(outcome, TrackOutcome::Held(WaitingFor::Shim));
    until(|| heard.resumed.lock().contains(&orphan.key())).await;
}

/// The end of a run that resumed a wait with no video moves the next such wait: with no play and
/// no manual call, both holds are resumed by the shim's rounds, one after the other.
#[tokio::test]
async fn the_end_of_a_run_that_resumed_a_wait_with_no_video_moves_the_next_wait() {
    let shim = MockServer::start().await;
    Mock::given(path("/facts"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(r#"{"fresh":true,"size":1000}"#, "application/json"),
        )
        .mount(&shim)
        .await;
    let dir = tempfile::tempdir().expect("a temp dir");
    let holds = memory_holds();
    let heard = rig_in(dir.path(), &shim.uri(), holds.clone(), 16, 1 << 20);
    let gates = Arc::new(ListedGates::default());
    gates.hold("anna", WaitingFor::Shim);
    gates.hold("ben", WaitingFor::Shim);
    let coordinator = HeartAcquisitionCoordinator::new(
        youtube_only(),
        Arc::new(TrackAcquisitionQueue::new()),
        Arc::new(FakeDownloads::default()),
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            tracker: Some(Arc::new(AcquisitionTracker::new(None, Clock::system()))),
            holds: Some(holds.clone()),
            gates: Some(gates.clone()),
            heard: Some(heard.samples.clone()),
            ..Default::default()
        },
    );
    let resumed: Arc<Mutex<Vec<String>>> = Arc::default();
    {
        let (weak, seen) = (Arc::downgrade(&coordinator), resumed.clone());
        heard.samples.on_resume(Arc::new(move |key: &str| {
            seen.lock().push(key.to_string());
            if let Some(coordinator) = weak.upgrade() {
                coordinator.resume_held(key);
            }
        }));
    }
    let first = holds.hold(held("one", AcquisitionOrigin::Heart, WaitingFor::Shim, &["anna"]));
    let second = holds.hold(held("two", AcquisitionOrigin::Heart, WaitingFor::Shim, &["ben"]));
    heard.samples.rejoin_holds();
    assert_eq!(heard.samples.shim_waits(), 2, "both wait on no video");

    heard.samples.shim_event();

    until(|| resumed.lock().len() == 2).await;
    assert_eq!(*resumed.lock(), [first.key(), second.key()]);
    until(|| coordinator.resuming.lock().is_empty()).await;
}

/// A run that resumed a wait with no video and panicked is over too: the next such wait moves.
#[tokio::test]
async fn a_run_of_a_wait_with_no_video_that_panics_moves_the_next_wait() {
    let shim = MockServer::start().await;
    Mock::given(path("/facts"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(r#"{"fresh":true,"size":1000}"#, "application/json"),
        )
        .mount(&shim)
        .await;
    let dir = tempfile::tempdir().expect("a temp dir");
    let holds = memory_holds();
    let heard = rig_in(dir.path(), &shim.uri(), holds.clone(), 16, 1 << 20);
    let coordinator = HeartAcquisitionCoordinator::new(
        youtube_only(),
        Arc::new(TrackAcquisitionQueue::new()),
        Arc::new(FakeDownloads::default()),
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            tracker: Some(Arc::new(AcquisitionTracker::new(None, Clock::system()))),
            holds: Some(holds.clone()),
            gates: Some(Arc::new(ListedGates::default())),
            heard: Some(heard.samples.clone()),
            ..Default::default()
        },
    );
    let resumed: Arc<Mutex<Vec<String>>> = Arc::default();
    {
        let (weak, seen) = (Arc::downgrade(&coordinator), resumed.clone());
        heard.samples.on_resume(Arc::new(move |key: &str| {
            seen.lock().push(key.to_string());
            if let Some(coordinator) = weak.upgrade() {
                assert!(coordinator.claim_run(key));
                coordinator.spawn_chain(Vec::new(), vec![key.to_string()], async {
                    panic!("a run a test asked to panic")
                });
            }
        }));
    }
    let first = holds.hold(held("one", AcquisitionOrigin::Heart, WaitingFor::Shim, &["anna"]));
    let second = holds.hold(held("two", AcquisitionOrigin::Heart, WaitingFor::Shim, &["ben"]));
    heard.samples.rejoin_holds();

    heard.samples.shim_event();

    until(|| resumed.lock().len() == 2).await;
    assert_eq!(*resumed.lock(), [first.key(), second.key()]);
    until(|| coordinator.resuming.lock().is_empty()).await;
}

/// The shim's words show on the row over its own line, the hold's record keeps its own line, and
/// taking the words back shows the line again.
#[tokio::test]
async fn the_shims_words_show_on_the_row_and_never_in_the_hold() {
    let rig = rig(Arc::new(ListedGates::default()), None, memory_holds());
    let record = rig.holds.hold(held(
        "help",
        AcquisitionOrigin::Heart,
        WaitingFor::Shim,
        &["anna"],
    ));
    rig.coordinator.hold_row_for(&record);

    rig.coordinator.shim_note_for(&record, Some(SHIM_BUSY_LINE));

    let row = rig.tracker.detail("soulseek:help", None).expect("the row");
    assert_eq!(row.note.as_deref(), Some(SHIM_BUSY_LINE));
    assert_eq!(rig.holds.get(&record.key()).expect("held").line, record.line);

    rig.coordinator.shim_note_for(&record, None);
    let row = rig.tracker.detail("soulseek:help", None).expect("the row");
    assert_eq!(row.note, record.line);
}

/// Heard samples asking a shim that finds every video fresh, a coordinator over them whose queue
/// nobody works (no download ever lands, so no run ends), and every hold the samples resume.
struct WaitsRig {
    _shim: MockServer,
    _dir: tempfile::TempDir,
    heard: crate::services::prefetch::heard_samples::tests::Rig,
    coordinator: Arc<HeartAcquisitionCoordinator>,
    resumed: Arc<Mutex<Vec<String>>>,
}

/// [`WaitsRig`] with `gates` over `holds`; the samples read the holds filed before this.
async fn waits_rig(gates: Arc<dyn HeartGates>, holds: Arc<SoulseekHoldStore>) -> WaitsRig {
    let shim = MockServer::start().await;
    Mock::given(path("/facts"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(r#"{"fresh":true,"size":1000}"#, "application/json"),
        )
        .mount(&shim)
        .await;
    let dir = tempfile::tempdir().expect("a temp dir");
    let heard = rig_in(dir.path(), &shim.uri(), holds.clone(), 16, 1 << 20);
    let coordinator = HeartAcquisitionCoordinator::new(
        youtube_only(),
        Arc::new(TrackAcquisitionQueue::new()),
        Arc::new(FakeDownloads::default()),
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            tracker: Some(Arc::new(AcquisitionTracker::new(None, Clock::system()))),
            holds: Some(holds),
            gates: Some(gates),
            heard: Some(heard.samples.clone()),
            ..Default::default()
        },
    );
    let resumed: Arc<Mutex<Vec<String>>> = Arc::default();
    {
        let (weak, seen) = (Arc::downgrade(&coordinator), resumed.clone());
        heard.samples.on_resume(Arc::new(move |key: &str| {
            seen.lock().push(key.to_string());
            if let Some(coordinator) = weak.upgrade() {
                coordinator.resume_held(key);
            }
        }));
    }
    WaitsRig {
        _shim: shim,
        _dir: dir,
        heard,
        coordinator,
        resumed,
    }
}

/// A song's hold whose holder's imitation answered busy.
fn busy_hold(id: &str, user: &str) -> HeldAcquisition {
    let mut record = held(id, AcquisitionOrigin::Heart, WaitingFor::NotYetProven, &[user]);
    record.holders[0].imitation_busy = true;
    record
}

/// Busy imitations' holds woken while YouTube answers run one after another, each once the one
/// before is past its gates, not once its download ends (no download lands here); one past its
/// gates is not woken again while its download waits, and a hold filed later still gets its turn.
#[tokio::test]
async fn busy_imitations_wake_one_after_another_at_their_gates() {
    let holds = memory_holds();
    let a = holds.hold(busy_hold("a", "anna"));
    let b = holds.hold(busy_hold("b", "ben"));
    let c = holds.hold(busy_hold("c", "cleo"));
    let rig = waits_rig(Arc::new(ListedGates::default()), holds.clone()).await;

    rig.heard.samples.youtube_answers();
    until(|| rig.resumed.lock().len() == 3).await;
    assert_eq!(*rig.resumed.lock(), [a.key(), b.key(), c.key()]);

    let d = holds.hold(busy_hold("d", "dana"));
    rig.heard.samples.imitation_filed(&d);
    rig.heard.samples.youtube_answers();
    until(|| rig.resumed.lock().len() == 4).await;
    assert_eq!(
        *rig.resumed.lock(),
        [a.key(), b.key(), c.key(), d.key()],
        "none past its gates is woken again"
    );
}

/// A run that resumed a wait with no video moves the next such wait once its gates are up, not
/// once its download ends: no download lands here.
#[tokio::test]
async fn a_wait_with_no_video_moves_the_next_once_its_gates_are_up() {
    let holds = memory_holds();
    let rig = waits_rig(Arc::new(ListedGates::default()), holds.clone()).await;
    let first = holds.hold(held("one", AcquisitionOrigin::Heart, WaitingFor::Shim, &["anna"]));
    let second = holds.hold(held("two", AcquisitionOrigin::Heart, WaitingFor::Shim, &["ben"]));
    rig.heard.samples.rejoin_holds();
    assert_eq!(rig.heard.samples.shim_waits(), 2, "both wait on no video");

    rig.heard.samples.shim_event();

    until(|| rig.resumed.lock().len() == 2).await;
    assert_eq!(*rig.resumed.lock(), [first.key(), second.key()]);
}

/// A round never resumes a wait with no video whose hold's run is past its gates: the next wait
/// runs instead, and the running hold is not marked to run again.
#[tokio::test]
async fn a_round_skips_a_wait_whose_hold_is_past_its_gates() {
    let holds = memory_holds();
    let gates = Arc::new(ListedGates::default());
    gates.hold("ben", WaitingFor::Shim);
    let rig = waits_rig(gates.clone(), holds.clone()).await;
    let first = holds.hold(held(
        "one",
        AcquisitionOrigin::Heart,
        WaitingFor::Shim,
        &["anna", "ben"],
    ));
    let second = holds.hold(held("two", AcquisitionOrigin::Heart, WaitingFor::Shim, &["cleo"]));
    rig.heard.samples.rejoin_holds();

    rig.heard.samples.shim_event();
    // anna's chain is past its gates once both gates are built (its download never lands); ben
    // waits on no video again.
    until(|| gates.built.lock().len() == 2).await;
    assert_eq!(*rig.resumed.lock(), [first.key()]);
    rig.heard.samples.shim_event();

    until(|| rig.resumed.lock().len() == 2).await;
    assert_eq!(*rig.resumed.lock(), [first.key(), second.key()]);
    assert!(!rig.coordinator.again.lock().contains(&first.key()));
}

/// Gates whose imitation waits for its turn in the lane (the row says so), then is ready; the line
/// the row showed while it waited is kept.
struct LaneGates {
    tracker: Arc<AcquisitionTracker>,
    seen: Mutex<Option<String>>,
}

#[async_trait]
impl HeartGates for LaneGates {
    async fn build(&self, _: &str, _: &str, holder: &Holder, origin: AcquisitionOrigin) -> GateStart {
        GateStart::Ready(gate(holder, origin))
    }

    async fn build_imitating(
        &self,
        provider: &str,
        external_id: &str,
        holder: &Holder,
        origin: AcquisitionOrigin,
        lane_wait: LaneWait,
        _: ClipAsk,
    ) -> HolderGate {
        lane_wait();
        *self.seen.lock() = self.tracker.note_of(provider, external_id);
        HolderGate {
            start: GateStart::Ready(gate(holder, origin)),
            imitated: Imitated::of(holder),
        }
    }
}

/// The row of a heart whose imitation waited for its turn leaves that line once the imitation is
/// over: a queued download never reads "Getting the song's YouTube audio to check it".
#[tokio::test]
async fn the_lane_line_goes_once_the_imitation_is_over() {
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    let gates = Arc::new(LaneGates {
        tracker: tracker.clone(),
        seen: Mutex::new(None),
    });
    tracker.begin(
        "soulseek",
        "help",
        Some("help"),
        Some("anna"),
        Some("The Beatles"),
        Some("Help!"),
        None,
    );
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let coordinator = HeartAcquisitionCoordinator::new(
        youtube_only(),
        queue.clone(),
        Arc::new(FakeDownloads::default()),
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            tracker: Some(tracker.clone()),
            holds: Some(memory_holds()),
            gates: Some(gates.clone()),
            ..Default::default()
        },
    );
    let running = coordinator.clone();
    tokio::spawn(async move {
        let _ = running
            .acquire_track_outcome(
                "soulseek",
                "help",
                Some("anna"),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Heart,
            )
            .await;
    });
    until(|| queue.is_in_flight("soulseek", "help")).await;
    assert_eq!(
        gates.seen.lock().as_deref(),
        Some(GETTING_YOUTUBE_AUDIO),
        "the row said so while the imitation waited"
    );
    assert_eq!(tracker.note_of("soulseek", "help"), None);
}
