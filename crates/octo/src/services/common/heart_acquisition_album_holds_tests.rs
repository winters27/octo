//! A held album track is waiting, never failed, until it really ends: the album chain's closing
//! line leaves it, Keep anyway ends it done, and a track whose file was refused at the recheck or
//! is gone fails with its own words; a hearted album resumed from a hold taken before any song
//! was fetched ends by what its chain brought.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use super::*;
use crate::services::common::acquisition_tracker::{AcquisitionEnd, AcquisitionSnapshot};
use crate::services::common::album_heart_store::{AlbumHeart, AlbumHeartStore};
use crate::services::common::heart_take_back::{StdPause, TEST_WAIT};

/// Every request the queue hands out lands at its held file, its row told as the download's
/// placement tells it: done, or (with `importing`) still importing.
fn land_and_tell(
    queue: &Arc<TrackAcquisitionQueue>,
    tracker: &Arc<AcquisitionTracker>,
    importing: bool,
) -> CancellationToken {
    let stop = CancellationToken::new();
    let (queue, tracker, token) = (queue.clone(), tracker.clone(), stop.clone());
    tokio::spawn(async move {
        while let Some(request) = queue.dequeue(&token).await {
            let ledger = request.completion.ledger().clone();
            for gate in request.gates() {
                ledger.record_accepted(&gate.user, gate.origin, Acceptance::HeardMaster);
            }
            queue.release(&request);
            let file = request.place().held_files.first().cloned().unwrap_or_default();
            if importing {
                tracker.stage(
                    &request.provider,
                    &request.external_id,
                    AcquisitionState::Importing,
                    None,
                    None,
                );
            } else {
                tracker.complete(&request.provider, &request.external_id, None);
            }
            request.completion.try_set_result(file);
        }
    });
    stop
}

fn listed(ids: &[&str]) -> Vec<(String, Option<String>, Option<String>, Option<String>)> {
    ids.iter()
        .map(|id| {
            (
                id.to_string(),
                Some("The Beatles".to_string()),
                Some(id.to_string()),
                Some("Help!".to_string()),
            )
        })
        .collect()
}

fn row(rig: &AlbumRig, id: &str) -> AcquisitionSnapshot {
    rig.tracker
        .detail(&format!("soulseek:{id}"), None)
        .expect("the row")
}

/// An album chain whose walk held one track and brought nothing for another: when every source has
/// had its go, the held track is still waiting (not failed) and offers Keep anyway, and the track
/// with no file failed. Keep anyway then lands the file and the row ends done, its ended listener
/// told once, the log it kept intact.
#[tokio::test]
async fn an_album_chain_that_ends_leaves_a_held_track_waiting_and_keep_anyway_ends_it_done() {
    let album_gates: Arc<Mutex<Option<Arc<AlbumGates>>>> = Arc::default();
    let reach = album_gates.clone();
    let held_file: Arc<Mutex<String>> = Arc::default();
    let file = held_file.clone();
    let downloads = FakeDownloads::albums(move |_, _| {
        let store = reach.lock().clone().expect("the album gates");
        store.held(
            "soulseek",
            "help-album",
            &["brandon".to_string()],
            "night",
            AcquisitionHeld {
                waiting_for: WaitingFor::NotYetProven,
                line: tracks_wait_line(1),
                files: vec![file.lock().clone()],
                lidarr: Vec::new(),
                users: Vec::new(),
                origins: Vec::new(),
                hold_refusals: 0,
                mornye_refused: false,
            },
        );
        Ok(false)
    });
    let rig = album_rig_with(downloads, &[HeartDownloadSource::Soulseek]).await;
    *album_gates.lock() = Some(rig.album_gates.clone());
    *held_file.lock() = rig.held_file("night", "night", "night-master");
    rig.metadata.albums.lock().insert(
        ("soulseek".into(), "help-album".into()),
        Album {
            id: "help-album".into(),
            title: "Help!".into(),
            artist: "The Beatles".into(),
            songs: vec![
                Song {
                    external_provider: Some("soulseek".into()),
                    external_id: Some("help".into()),
                    title: "Help!".into(),
                    artist: "The Beatles".into(),
                    duration: Some(139),
                    track: Some(1),
                    ..Default::default()
                },
                Song {
                    external_provider: Some("soulseek".into()),
                    external_id: Some("night".into()),
                    title: "The Night Before".into(),
                    artist: "The Beatles".into(),
                    duration: Some(154),
                    track: Some(2),
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );
    let ended: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
    let seen = ended.clone();
    let _ = rig.tracker.subscribe_ended(Arc::new(move |end: &AcquisitionEnd| {
        seen.lock().push((end.key.clone(), end.done));
    }));
    rig.tracker.begin_album("soulseek", "help-album", Some("brandon"));
    rig.tracker
        .announce("soulseek", Some("help-album"), None, &listed(&["help", "night"]));

    rig.coordinator
        .acquire_album("soulseek", "help-album", Some("brandon"), None)
        .await
        .expect("ran");

    let night = row(&rig, "night");
    assert_eq!(night.state, AcquisitionState::Searching, "{night:?}");
    assert!(night.keep_anyway);
    assert!(rig.tracker.is_held("soulseek", "night"));
    let help = row(&rig, "help");
    assert_eq!(help.state, AcquisitionState::Failed);
    assert_eq!(
        help.error.as_deref(),
        Some("No download source could get this track")
    );

    let stop = land_and_tell(&rig.queue, &rig.tracker, false);
    assert_eq!(
        rig.coordinator.keep_anyway("soulseek:help-album", "brandon"),
        KeepAnyway::Keeping
    );
    until(|| rig.holds_empty()).await;
    until(|| row(&rig, "night").state == AcquisitionState::Done).await;
    let mine: Vec<(String, bool)> = ended
        .lock()
        .iter()
        .filter(|(key, _)| key == "soulseek:night")
        .cloned()
        .collect();
    assert_eq!(mine, [("soulseek:night".to_string(), true)], "told once, done");
    let texts: Vec<String> = row(&rig, "night")
        .events
        .unwrap_or_default()
        .into_iter()
        .map(|event| event.text)
        .collect();
    assert!(
        texts.iter().any(|text| text.starts_with("1 track waits")),
        "{texts:?}"
    );
    assert!(texts.iter().any(|text| text == "In your library"), "{texts:?}");
    stop.cancel();
}

impl AlbumRig {
    fn holds_empty(&self) -> bool {
        self.gate.holds.snapshot().is_empty()
    }
}

/// A held track whose file the recheck finds is another recording is deleted, and its row fails
/// with the refusal line.
#[tokio::test]
async fn a_held_album_track_refused_at_the_recheck_fails_with_the_refusal_line() {
    let rig = album_rig().await;
    let stop = land_and_tell(&rig.queue, &rig.tracker, false);
    let night = rig.song("The Night Before", 154);
    let other = rig.held_file("night", "night-other", "night-master");
    rig.gate.answers.answer(
        "night-other",
        r#"{"status":"ok","results":[{"id":"fp","score":0.97,"recordings":[{"id":"rec-ticket","title":"Ticket to Ride","duration":190,"sources":40,"artists":[{"name":"The Beatles"}]}]}]}"#,
    );
    let record = rig.hold_track(&night, &other, &["brandon"], 1);
    rig.coordinator.hold_row_for(&record);

    rig.coordinator.resume_held(&record.key());

    until(|| rig.held_count() == 0).await;
    until(|| row(&rig, &night).state == AcquisitionState::Failed).await;
    assert_eq!(
        row(&rig, &night).error.as_deref(),
        Some("The file Octo held was not this track's recording")
    );
    assert!(!std::path::Path::new(&other).exists());
    stop.cancel();
}

/// A held track whose file vanished fails with the gone line.
#[tokio::test]
async fn a_held_album_track_whose_file_vanished_fails_with_the_gone_line() {
    let rig = album_rig().await;
    let night = rig.song("The Night Before", 154);
    let file = rig.held_file("night", "night", "night-master");
    let record = rig.hold_track(&night, &file, &["brandon"], 1);
    rig.coordinator.hold_row_for(&record);
    // Stamped while it is there, as the store's own stamping does, so its removal is told.
    rig.gate.holds.stamp_now();
    std::fs::remove_file(&file).expect("the file goes");

    rig.coordinator.resume_held(&record.key());

    until(|| rig.held_count() == 0).await;
    until(|| row(&rig, &night).state == AcquisitionState::Failed).await;
    assert_eq!(
        row(&rig, &night).error.as_deref(),
        Some("The file Octo held for this track is gone")
    );
}

/// A held track whose file now proves and lands is not failed while it is still importing: it
/// ends done when the download says so. (A guard: the failure belongs to a track that ends with
/// nothing landed, never to one that landed.)
#[tokio::test]
async fn a_landed_held_track_still_importing_ends_done() {
    let rig = album_rig().await;
    let stop = land_and_tell(&rig.queue, &rig.tracker, true);
    let help = rig.song("Help! (Remastered 2009)", 139);
    let clear = rig.held_file("help", "constructed-clear-2009-120", "help-2009-master");
    rig.gate.printer.register(
        "constructed-clear-2009-120",
        items_of(&gate_fixture("prints/help-2009-120.json")),
    );
    rig.gate.answers.answer(
        "constructed-clear-2009-120",
        &frozen_body("constructed-clear-2009-120"),
    );
    let record = rig.hold_track(&help, &clear, &["brandon"], 2);
    rig.coordinator.hold_row_for(&record);

    rig.coordinator.resume_held(&record.key());

    until(|| rig.held_count() == 0).await;
    until(|| row(&rig, &help).state == AcquisitionState::Importing).await;
    rig.tracker.complete("soulseek", &help, None);
    assert_eq!(row(&rig, &help).state, AcquisitionState::Done);
    stop.cancel();
}

/// A hearted album held before any song was fetched, resumed: its row ends by what the chain
/// brought: failed with its own words when songs were listed and none landed, done when one did.
#[tokio::test]
async fn a_resumed_fresh_album_ends_its_row_by_what_its_chain_brought() {
    for landed in [false, true] {
        let rig = album_rig().await;
        rig.tracker.begin_album("soulseek", "help-album", Some("brandon"));
        rig.tracker
            .announce("soulseek", Some("help-album"), None, &listed(&["night"]));
        if landed {
            rig.tracker.complete("soulseek", "night", None);
        }
        let album = rig.gate.holds.hold(HeldAcquisition {
            kind: HeldKind::Album,
            provider: "soulseek".into(),
            external_id: "help-album".into(),
            requested_by: Some("brandon".into()),
            held_since_utc: Utc::now(),
            origin: Some(AcquisitionOrigin::AlbumHeart),
            waiting_for: Some(WaitingFor::MusicBrainz),
            holders: vec![Holder {
                user: "brandon".into(),
                ..Default::default()
            }],
            line: Some("Waiting for MusicBrainz".into()),
            ..Default::default()
        });
        rig.coordinator.hold_row_for(&album);

        rig.coordinator.resume_held(&album.key());
        until(|| rig.coordinator.resuming.lock().is_empty()).await;

        let row = row(&rig, "help-album");
        assert!(!rig.tracker.is_held("soulseek", "help-album"), "landed: {landed}");
        if landed {
            assert_eq!(row.state, AcquisitionState::Done);
        } else {
            assert_eq!(row.state, AcquisitionState::Failed);
            assert_eq!(
                row.error.as_deref(),
                Some("No download source could get this album")
            );
        }
    }
}

/// The album "help-album" of two songs, as the catalog lists it.
fn list_help_album(rig: &AlbumRig) {
    let song = |id: &str, title: &str, seconds: i32, track: i32| Song {
        external_provider: Some("soulseek".into()),
        external_id: Some(id.into()),
        title: title.into(),
        artist: "The Beatles".into(),
        duration: Some(seconds),
        track: Some(track),
        ..Default::default()
    };
    rig.metadata.albums.lock().insert(
        ("soulseek".into(), "help-album".into()),
        Album {
            id: "help-album".into(),
            title: "Help!".into(),
            artist: "The Beatles".into(),
            songs: vec![
                song("help", "Help!", 139, 1),
                song("night", "The Night Before", 154, 2),
            ],
            ..Default::default()
        },
    );
}

/// A hearted album held before any song was fetched, for `users`, its row open.
fn hold_help_album(rig: &AlbumRig, users: &[&str]) -> HeldAcquisition {
    let album = rig.gate.holds.hold(HeldAcquisition {
        kind: HeldKind::Album,
        provider: "soulseek".into(),
        external_id: "help-album".into(),
        requested_by: users.first().map(|user| user.to_string()),
        held_since_utc: Utc::now(),
        origin: Some(AcquisitionOrigin::AlbumHeart),
        waiting_for: Some(WaitingFor::MusicBrainz),
        holders: users
            .iter()
            .map(|user| Holder {
                user: user.to_string(),
                ..Default::default()
            })
            .collect(),
        line: Some("Waiting for MusicBrainz".into()),
        ..Default::default()
    });
    rig.coordinator.hold_row_for(&album);
    album
}

/// An album heart taken back while its chain runs: the chain asks no other source, what its walk
/// held for that person goes, and the album and its songs leave their list. Another person who waited
/// in the same hold has a chain of their own, which goes on and files what it holds for them.
#[tokio::test]
async fn an_album_heart_taken_back_stops_its_chain_unless_another_person_waits_for_it() {
    for shared in [false, true] {
        let reach: Arc<Mutex<Option<std::sync::Weak<HeartAcquisitionCoordinator>>>> = Arc::default();
        let album_gates: Arc<Mutex<Option<Arc<AlbumGates>>>> = Arc::default();
        let walked: Arc<Mutex<Option<Arc<FakeDownloads>>>> = Arc::default();
        let held_file: Arc<Mutex<String>> = Arc::default();
        let annas_file: Arc<Mutex<String>> = Arc::default();
        let (coordinator, gates, calls) = (reach.clone(), album_gates.clone(), walked.clone());
        let (file, anna_file) = (held_file.clone(), annas_file.clone());
        let downloads = FakeDownloads::albums(move |source, _| {
            if source == DownloadSource::Soulseek {
                // Whose walk this is.
                let calls = calls.lock().clone().expect("the downloads");
                let person = calls
                    .album_calls
                    .lock()
                    .last()
                    .and_then(|call| call.4.clone())
                    .and_then(|people| people.first().cloned())
                    .expect("a person");
                let file = if person == "brandon" { &file } else { &anna_file };
                if person == "brandon" {
                    let coordinator = coordinator.lock().clone().and_then(|weak| weak.upgrade());
                    coordinator.expect("the coordinator").leave_album_holds(
                        "soulseek",
                        "help-album",
                        "Brandon",
                    );
                }
                // The song the walk was fetching then is held.
                gates.lock().clone().expect("the album gates").held(
                    "soulseek",
                    "help-album",
                    &[person],
                    "night",
                    AcquisitionHeld {
                        waiting_for: WaitingFor::NotYetProven,
                        line: tracks_wait_line(1),
                        files: vec![file.lock().clone()],
                        lidarr: Vec::new(),
                        users: Vec::new(),
                        origins: Vec::new(),
                        hold_refusals: 0,
                        mornye_refused: false,
                    },
                );
            }
            Ok(false)
        });
        let rig = album_rig_with(
            downloads,
            &[HeartDownloadSource::Soulseek, HeartDownloadSource::YouTube],
        )
        .await;
        *reach.lock() = Some(Arc::downgrade(&rig.coordinator));
        *album_gates.lock() = Some(rig.album_gates.clone());
        *walked.lock() = Some(rig.downloads.clone());
        *held_file.lock() = rig.held_file("night", "night", "night-master");
        *annas_file.lock() = rig.held_file("annas-night", "night", "night-master");
        list_help_album(&rig);
        let people: &[&str] = if shared {
            &["brandon", "anna"]
        } else {
            &["brandon"]
        };
        for person in people {
            rig.tracker.begin_album("soulseek", "help-album", Some(person));
        }
        rig.tracker
            .announce("soulseek", Some("help-album"), None, &listed(&["help", "night"]));
        let album = hold_help_album(&rig, people);

        rig.coordinator.resume_held(&album.key());
        until(|| rig.coordinator.resuming.lock().is_empty()).await;

        let sources_for = |person: &str| -> Vec<DownloadSource> {
            rig.downloads
                .album_calls
                .lock()
                .iter()
                .filter(|call| call.4.as_deref() == Some(&[person.to_string()]))
                .map(|call| call.2)
                .collect()
        };
        assert_eq!(
            sources_for("brandon"),
            [DownloadSource::Soulseek],
            "no other source is asked for him"
        );
        assert!(
            !std::path::Path::new(&*held_file.lock()).exists(),
            "shared: {shared}"
        );
        let theirs: Vec<String> = rig
            .tracker
            .for_user("brandon")
            .into_iter()
            .map(|row| row.key)
            .collect();
        assert!(theirs.is_empty(), "shared: {shared}: {theirs:?}");
        if shared {
            assert_eq!(
                sources_for("anna"),
                [DownloadSource::Soulseek, DownloadSource::YouTube]
            );
            let held = rig.gate.holds.snapshot();
            assert_eq!(held.len(), 1, "{held:?}");
            assert_eq!(held[0].external_id, "night");
            let holders: Vec<&str> = held[0]
                .holders
                .iter()
                .map(|holder| holder.user.as_str())
                .collect();
            assert_eq!(holders, ["anna"], "the track waits for her alone");
            assert!(std::path::Path::new(&*annas_file.lock()).is_file());
            let mut anna: Vec<String> = rig
                .tracker
                .for_user("anna")
                .into_iter()
                .map(|row| row.key)
                .collect();
            anna.sort();
            assert_eq!(
                anna,
                ["soulseek:help", "soulseek:help-album", "soulseek:night"],
                "hers are kept"
            );
        } else {
            assert!(rig.holds_empty());
            assert!(rig.tracker.detail("soulseek:help", None).is_none());
        }
    }
}

/// A chain stopped for the person it ran for ends the songs it leaves to another owner who has no
/// chain of their own, as a chain that tried every source does.
#[tokio::test]
async fn a_stopped_album_chain_ends_the_songs_of_an_owner_with_no_chain() {
    let reach: Arc<Mutex<Option<std::sync::Weak<HeartAcquisitionCoordinator>>>> = Arc::default();
    let coordinator = reach.clone();
    let downloads = FakeDownloads::albums(move |_, _| {
        let coordinator = coordinator.lock().clone().and_then(|weak| weak.upgrade());
        coordinator
            .expect("the coordinator")
            .leave_album_holds("soulseek", "help-album", "brandon");
        Ok(false)
    });
    let rig = album_rig_with(
        downloads,
        &[HeartDownloadSource::Soulseek, HeartDownloadSource::YouTube],
    )
    .await;
    *reach.lock() = Some(Arc::downgrade(&rig.coordinator));
    rig.tracker.begin_album("soulseek", "help-album", Some("brandon"));
    rig.tracker.begin_album("soulseek", "help-album", Some("anna"));
    rig.tracker
        .announce("soulseek", Some("help-album"), None, &listed(&["help", "night"]));

    rig.coordinator
        .acquire_album("soulseek", "help-album", Some("brandon"), None)
        .await
        .expect("ran");

    assert_eq!(rig.downloads.album_sources(), [DownloadSource::Soulseek]);
    for id in ["help", "night"] {
        let row = row(&rig, id);
        assert_eq!(row.requested_by, ["anna"], "{id}");
        assert_eq!(row.state, AcquisitionState::Failed, "{id}");
        assert_eq!(
            row.error.as_deref(),
            Some("No download source could get this track"),
            "{id}"
        );
    }
}

/// A second Remove, after a new heart beside the chain the first one stopped, counts for the old
/// chain too: what it files for them at its end goes.
#[tokio::test]
async fn a_second_take_back_counts_for_a_chain_that_still_ends() {
    let rig = album_rig().await;
    let (provider, album) = ("soulseek", "help-album");
    let old = rig.coordinator.album_run(provider, album, ["brandon"]);
    rig.coordinator.leave_album_holds(provider, album, "brandon");
    let again = rig.coordinator.album_run(provider, album, ["brandon"]);
    rig.coordinator.leave_album_holds(provider, album, "brandon");
    rig.coordinator.album_run_over(provider, album, again, Ok(()));
    let file = rig.held_file("night", "night", "night-master");
    let held = rig.hold_track("night", &file, &["brandon"], 1);

    rig.coordinator.album_run_over(provider, album, old, Ok(()));

    assert!(rig.gate.holds.get(&held.key()).is_none());
    assert!(!std::path::Path::new(&file).exists());
}

/// A heart that comes while a chain's end takes the person's old one off waits for it, and its claim
/// stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_album_hearted_while_the_old_chain_ends_keeps_its_claim() {
    let rig = album_rig().await;
    let (provider, album) = ("soulseek", "help-album");
    rig.tracker.begin_album(provider, album, Some("brandon"));
    let run = rig.coordinator.album_run(provider, album, ["brandon"]);
    rig.coordinator.leave_album_holds(provider, album, "brandon");
    let (reached_tx, reached) = std::sync::mpsc::sync_channel(1);
    let (go, go_rx) = std::sync::mpsc::sync_channel(1);
    let book = rig.coordinator.heart_book().clone();
    *book.seams.in_album_left.lock() = Some(StdPause {
        reached: reached_tx,
        go: go_rx,
    });
    let before = *book.seams.contended.borrow();
    let coordinator = rig.coordinator.clone();
    let ending = tokio::task::spawn_blocking(move || {
        coordinator.album_run_over("soulseek", "help-album", run, Ok(()));
    });
    reached
        .recv_timeout(TEST_WAIT)
        .expect("the end found her heart gone");

    let coordinator = rig.coordinator.clone();
    let heart = tokio::task::spawn_blocking(move || {
        coordinator.begin_album("soulseek", "help-album", Some("brandon"));
    });
    book.wait_contended(before + 1).await;
    go.send(()).expect("the end waits");
    ending.await.expect("the end ran");
    heart.await.expect("the heart ran");

    assert!(rig.tracker.claims_album(provider, album, "brandon"));
}

/// A chain that panics after its person took the album heart back still takes off what it filed for
/// them.
#[tokio::test]
async fn an_album_chain_that_panics_takes_off_what_it_filed_for_someone_who_left() {
    type Reach = (std::sync::Weak<HeartAcquisitionCoordinator>, HeldAcquisition);
    let reach: Arc<Mutex<Option<Reach>>> = Arc::default();
    let walk = reach.clone();
    let downloads = FakeDownloads::albums(move |_, _| {
        if let Some((coordinator, record)) = walk.lock().take() {
            let coordinator = coordinator.upgrade().expect("the coordinator");
            coordinator.leave_album_holds("soulseek", "help-album", "brandon");
            coordinator.extras.holds.clone().expect("the holds").hold(record);
        }
        panic!("a walk a test asked to panic")
    });
    let rig = album_rig_with(downloads, &[HeartDownloadSource::Soulseek]).await;
    let file = rig.held_file("night", "night", "night-master");
    let held = rig.hold_track("night", &file, &["brandon"], 1);
    *reach.lock() = Some((Arc::downgrade(&rig.coordinator), held.clone()));
    rig.tracker.begin_album("soulseek", "help-album", Some("brandon"));
    rig.tracker.begin_album("soulseek", "help-album", Some("anna"));
    rig.tracker
        .announce("soulseek", Some("help-album"), None, &listed(&["help"]));

    rig.coordinator
        .queue_album("soulseek", "help-album", Some("brandon"));
    until(|| row(&rig, "help").state == AcquisitionState::Failed).await;

    assert!(rig.holds_empty(), "nothing of his is held");
    assert_eq!(row(&rig, "help").requested_by, ["anna"]);
}

/// A run that panics is over for whatever waits for its end: Deezer's turn and the words of a
/// given-up question.
#[tokio::test]
async fn a_chain_that_dies_ends_its_turns() {
    let rig = album_rig().await;
    let file = rig.held_file("help", "help", "help-master");
    let key = rig.hold_track("help", &file, &["brandon"], 1).key();
    *rig.coordinator.deezer_turn.lock() = Some(key.clone());
    rig.coordinator
        .gave_up
        .lock()
        .insert(key.clone(), ("soulseek".into(), "help".into()));
    assert!(rig.coordinator.claim_run(&key));

    rig.coordinator
        .spawn_chain(Vec::new(), vec![key.clone()], async move {
            panic!("a chain a test asked to panic")
        });

    until(|| rig.tracker.is_held("soulseek", "help")).await;
    assert!(!rig.coordinator.resuming.lock().contains(&key));
    assert_eq!(*rig.coordinator.deezer_turn.lock(), None);
    assert!(!rig.coordinator.gave_up.lock().contains_key(&key));
}

/// A person who hearts the album again while the chain they took back still ends keeps what the
/// new heart brings: the old chain takes nothing from it.
#[tokio::test]
async fn an_album_hearted_again_keeps_what_the_old_chain_files() {
    type Reach = (std::sync::Weak<HeartAcquisitionCoordinator>, HeldAcquisition);
    let reach: Arc<Mutex<Option<Reach>>> = Arc::default();
    let first_walk = reach.clone();
    let downloads = FakeDownloads::albums(move |_, _| {
        if let Some((coordinator, record)) = first_walk.lock().take() {
            let coordinator = coordinator.upgrade().expect("the coordinator");
            coordinator.leave_album_holds("soulseek", "help-album", "brandon");
            let holds = coordinator.extras.holds.clone().expect("the holds");
            assert!(holds.get(&record.key()).is_none(), "taken back");
            // Hearted again: its track is held for the new heart before the old chain ends.
            coordinator
                .tracker()
                .expect("a tracker")
                .begin_album("soulseek", "help-album", Some("brandon"));
            coordinator.queue_album("soulseek", "help-album", Some("brandon"));
            holds.hold(record);
        }
        Ok(false)
    });
    let rig = album_rig_with(
        downloads,
        &[HeartDownloadSource::Soulseek, HeartDownloadSource::YouTube],
    )
    .await;
    let night = rig.held_file("night", "night", "night-master");
    let held = rig.hold_track("night", &night, &["brandon"], 1);
    *reach.lock() = Some((Arc::downgrade(&rig.coordinator), held.clone()));
    rig.tracker.begin_album("soulseek", "help-album", Some("brandon"));

    rig.coordinator
        .acquire_album("soulseek", "help-album", Some("brandon"), None)
        .await
        .expect("ran");
    until(|| rig.downloads.album_sources().len() == 3).await;

    assert!(rig.gate.holds.get(&held.key()).is_some());
    assert!(rig.tracker.claims_album("soulseek", "help-album", "brandon"));
}

/// A hearted album's chain that panics, whoever started it, fails the songs it had not got and the
/// album's row; one that was held again, or another chain of the album that still runs, leaves them.
#[tokio::test]
async fn an_album_chain_that_panics_fails_the_albums_row_and_its_songs() {
    for start in ["heart", "hearts", "outage", "hold"] {
        let downloads = FakeDownloads::albums(|_, _| panic!("a walk a test asked to panic"));
        let rig = album_rig_with(downloads, &[HeartDownloadSource::Soulseek]).await;
        rig.tracker.begin_album("soulseek", "help-album", Some("brandon"));
        rig.tracker
            .announce("soulseek", Some("help-album"), None, &listed(&["night"]));
        let album = hold_help_album(&rig, &["brandon"]);
        if start != "hold" {
            // Downloading: the row is open and nothing holds it.
            rig.gate.holds.release(&album.key());
            rig.tracker.release_row("soulseek", "help-album", &rig.gate.holds);
        }
        match start {
            "heart" => rig
                .coordinator
                .queue_album("soulseek", "help-album", Some("brandon")),
            "hearts" => rig.coordinator.queue_tracks_then_album_for(
                &[],
                "soulseek",
                "help-album",
                Some("brandon"),
                Some("brandon"),
                AcquisitionTarget::Shared,
            ),
            "outage" => rig.coordinator.resume_album(HeldAcquisition {
                waiting_for: None,
                ..album
            }),
            _ => rig.coordinator.resume_held(&album.key()),
        }

        until(|| row(&rig, "help-album").state == AcquisitionState::Failed).await;
        assert_eq!(
            row(&rig, "help-album").error.as_deref(),
            Some("Octo hit an error getting this album"),
            "{start}"
        );
        assert_eq!(row(&rig, "night").state, AcquisitionState::Failed, "{start}");
        assert_eq!(
            row(&rig, "night").error.as_deref(),
            Some("Octo hit an error getting this song"),
            "{start}"
        );
        assert!(rig.coordinator.resuming.lock().is_empty(), "{start}");
    }
}

/// While another chain of the album runs, one that panics ends nothing: the other one does. A held
/// track of the album keeps its row waiting.
#[tokio::test]
async fn an_album_chain_that_panics_leaves_what_still_runs_or_waits() {
    let rig = album_rig().await;
    rig.tracker.begin_album("soulseek", "help-album", Some("brandon"));
    rig.tracker
        .announce("soulseek", Some("help-album"), None, &listed(&["night"]));
    let running = rig.coordinator.album_run("soulseek", "help-album", ["anna"]);
    rig.coordinator.album_chain_died("soulseek", "help-album");
    assert_eq!(row(&rig, "night").state, AcquisitionState::Queued);

    drop(running);
    let file = rig.held_file("help", "help", "help-master");
    let record = rig.hold_track("help", &file, &["brandon"], 1);
    rig.coordinator.hold_row_for(&record);
    rig.coordinator.album_chain_died("soulseek", "help-album");
    assert_eq!(row(&rig, "night").state, AcquisitionState::Failed);
    assert_eq!(row(&rig, "help-album").state, AcquisitionState::Searching);
    assert!(rig.tracker.is_held("soulseek", "help-album"));
}

/// A chain that dies lets go of the run claims its own task holds and no other: one it let go of
/// and another run took since stays that run's, with the wake owed to it.
#[tokio::test]
async fn a_chain_that_dies_lets_go_only_of_the_claims_its_task_holds() {
    let rig = album_rig().await;
    let first = rig
        .hold_track(
            "help",
            &rig.held_file("help", "help", "help-master"),
            &["brandon"],
            2,
        )
        .key();
    let second = rig
        .hold_track(
            "night",
            &rig.held_file("night", "night", "night-master"),
            &["brandon"],
            1,
        )
        .key();
    assert!(rig.coordinator.claim_run(&first));
    let (coordinator, theirs, own) = (rig.coordinator.clone(), first.clone(), second.clone());

    rig.coordinator
        .spawn_chain(Vec::new(), vec![first.clone()], async move {
            coordinator.release_run(&theirs);
            // Another run takes it and is woken once more.
            assert!(coordinator.claim_run(&theirs));
            assert!(!coordinator.claim_run(&theirs));
            // One this task takes itself, as a recheck does.
            assert!(coordinator.claim_run(&own));
            coordinator.note_claim(&own);
            panic!("a chain a test asked to panic");
        });

    until(|| !rig.coordinator.resuming.lock().contains(&second)).await;
    until(|| rig.tracker.is_held("soulseek", "night")).await;
    assert!(
        rig.coordinator.resuming.lock().contains(&first),
        "the other run keeps its claim"
    );
    assert!(
        rig.coordinator.again.lock().contains(&first),
        "and the wake owed to it"
    );
    assert!(!rig.coordinator.resuming.lock().contains(&second));
    assert!(
        !rig.tracker.is_held("soulseek", "help"),
        "the other run's row is not drawn"
    );
}

/// What a walk's fake holds: the song "night" of "help-album" for Brandon, held in `file`.
fn night_held(file: &str) -> AcquisitionHeld {
    AcquisitionHeld {
        waiting_for: WaitingFor::NotYetProven,
        line: tracks_wait_line(1),
        files: vec![file.to_string()],
        lidarr: Vec::new(),
        users: Vec::new(),
        origins: Vec::new(),
        hold_refusals: 0,
        mornye_refused: false,
    }
}

const NIGHT_HOLD: &str = "Track:soulseek:night:NotYetProven";

/// A walk that holds a song and then panics, before the walk's end: the song is a hold on record
/// naming its file already, so the next start (the holds read from disk, the start's sweep) keeps
/// the file.
#[tokio::test]
async fn a_walk_that_panics_after_holding_a_song_leaves_it_on_record() {
    let album_gates: Arc<Mutex<Option<Arc<AlbumGates>>>> = Arc::default();
    let reach = album_gates.clone();
    let held_file: Arc<Mutex<String>> = Arc::default();
    let file = held_file.clone();
    let downloads = FakeDownloads::albums(move |_, _| {
        let store = reach.lock().clone().expect("the album gates");
        store.held_and_filed(
            "soulseek",
            "help-album",
            &["brandon".to_string()],
            "night",
            night_held(&file.lock()),
        );
        panic!("a walk a test asked to panic")
    });
    let rig = album_rig_with(downloads, &[HeartDownloadSource::Soulseek]).await;
    *album_gates.lock() = Some(rig.album_gates.clone());
    let root = rig.files.path().join("held");
    let folder = root.join("Track_soulseek_night");
    std::fs::create_dir_all(&folder).expect("a folder");
    let night = folder.join("night.flac");
    sound_flac(&night, 139, &sound_bytes("night", "night-master", "night"), None);
    *held_file.lock() = night.to_string_lossy().into_owned();
    list_help_album(&rig);

    let ended =
        AssertUnwindSafe(
            rig.coordinator
                .acquire_album("soulseek", "help-album", Some("brandon"), None),
        )
        .catch_unwind()
        .await;
    assert!(ended.is_err(), "the walk panicked");

    let record = rig
        .gate
        .holds
        .get(NIGHT_HOLD)
        .expect("the held song is on record");
    assert_eq!(record.held_files, [night.to_string_lossy().into_owned()]);
    assert!(record.holders.iter().any(|holder| holder.user == "brandon"));

    // The next start.
    let saved = rig.files.path().join("soulseek-holds.json");
    std::fs::write(&saved, octo_core::json::to_string(&rig.gate.holds.snapshot())).expect("written");
    let restarted = SoulseekHoldStore::new(Some(&saved));
    assert_eq!(restarted.sweep_unnamed(&root), 0);
    assert!(night.is_file(), "the held song's file stays");
}

/// A walk's held song is on record while the walk still runs, and the walk's end finds it filed
/// and changes nothing.
#[tokio::test]
async fn a_walks_held_song_is_filed_as_it_is_held_and_the_end_changes_nothing() {
    let album_gates: Arc<Mutex<Option<Arc<AlbumGates>>>> = Arc::default();
    let reach = album_gates.clone();
    let held_file: Arc<Mutex<String>> = Arc::default();
    let file = held_file.clone();
    let holds: Arc<Mutex<Option<Arc<SoulseekHoldStore>>>> = Arc::default();
    let holds_now = holds.clone();
    let during: Arc<Mutex<Option<HeldAcquisition>>> = Arc::default();
    let seen = during.clone();
    let downloads = FakeDownloads::albums(move |_, _| {
        let store = reach.lock().clone().expect("the album gates");
        store.held_and_filed(
            "soulseek",
            "help-album",
            &["brandon".to_string()],
            "night",
            night_held(&file.lock()),
        );
        let holds = holds_now.lock().clone().expect("the holds");
        *seen.lock() = holds.get(NIGHT_HOLD);
        Ok(false)
    });
    let rig = album_rig_with(downloads, &[HeartDownloadSource::Soulseek]).await;
    *album_gates.lock() = Some(rig.album_gates.clone());
    *holds.lock() = Some(rig.gate.holds.clone());
    *held_file.lock() = rig.held_file("night", "night", "night-master");
    list_help_album(&rig);

    rig.coordinator
        .acquire_album("soulseek", "help-album", Some("brandon"), None)
        .await
        .expect("ran");

    let filed = during.lock().clone().expect("filed while the walk ran");
    assert_eq!(filed.held_files, [held_file.lock().clone()]);
    assert_eq!(
        rig.gate.holds.get(NIGHT_HOLD),
        Some(filed),
        "the walk's end changed nothing"
    );
    assert!(rig.tracker.is_held("soulseek", "night"));
}

/// Every row end the tracker raises: its key and whether it was done.
fn ends_heard(tracker: &AcquisitionTracker) -> Arc<Mutex<Vec<(String, bool)>>> {
    let ends: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
    let seen = ends.clone();
    let _ = tracker.subscribe_ended(Arc::new(move |end: &AcquisitionEnd| {
        seen.lock().push((end.key.clone(), end.done));
    }));
    ends
}

fn ends_of(ends: &Mutex<Vec<(String, bool)>>, key: &str) -> Vec<bool> {
    ends.lock()
        .iter()
        .filter(|(k, _)| k == key)
        .map(|(_, done)| *done)
        .collect()
}

/// Anna's chain of the album is listed but waits its turn at the walk, so it has listed nothing
/// yet; Brandon's chain runs out of sources. Her songs stay open, and her walk then lands them.
#[tokio::test]
async fn a_chain_waiting_to_list_its_songs_keeps_them_open_when_another_chain_runs_out() {
    let reach: Arc<Mutex<Option<(Arc<AcquisitionTracker>, Arc<FakeDownloads>)>>> = Arc::default();
    let walk = reach.clone();
    let downloads = FakeDownloads::albums(move |_, _| {
        let (tracker, calls) = walk.lock().clone().expect("the rig");
        let person = calls
            .album_calls
            .lock()
            .last()
            .and_then(|call| call.4.clone())
            .and_then(|people| people.first().cloned())
            .expect("a person");
        if person == "anna" {
            tracker.complete("soulseek", "help", None);
            tracker.complete("soulseek", "night", None);
            return Ok(true);
        }
        Ok(false)
    });
    let rig = album_rig_with(downloads, &[HeartDownloadSource::Soulseek]).await;
    *reach.lock() = Some((rig.tracker.clone(), rig.downloads.clone()));
    let ended = ends_heard(&rig.tracker);
    for person in ["brandon", "anna"] {
        rig.tracker.begin_album("soulseek", "help-album", Some(person));
    }
    rig.tracker
        .announce("soulseek", Some("help-album"), None, &listed(&["help", "night"]));
    let parked = rig.coordinator.album_run("soulseek", "help-album", ["anna"]);

    rig.coordinator
        .acquire_album("soulseek", "help-album", Some("brandon"), None)
        .await
        .expect("ran");
    for id in ["help", "night"] {
        assert_ne!(
            row(&rig, id).state,
            AcquisitionState::Failed,
            "{id}: Anna's chain still brings it"
        );
    }

    rig.coordinator
        .album_chain(
            "soulseek",
            "help-album",
            Some("anna"),
            None,
            AcquisitionOrigin::AlbumHeart,
            parked,
        )
        .await
        .expect("ran");
    assert_eq!(ends_of(&ended, "soulseek:help"), [true]);
    assert_eq!(ends_of(&ended, "soulseek:night"), [true]);
}

/// Brandon's chain listed the songs, then held the album for MusicBrainz. He removes it. Anna is
/// still on the songs' rows but nothing fetches them for her: they end, with the no-source line,
/// and he is off them.
#[tokio::test]
async fn a_remove_of_an_album_hold_ends_the_songs_it_leaves_to_an_owner_nothing_fetches_for() {
    let rig = album_rig().await;
    for person in ["brandon", "anna"] {
        rig.tracker.begin_album("soulseek", "help-album", Some(person));
    }
    rig.tracker
        .announce("soulseek", Some("help-album"), None, &listed(&["help", "night"]));
    hold_help_album(&rig, &["brandon"]);

    rig.coordinator
        .leave_album_holds("soulseek", "help-album", "brandon");

    for id in ["help", "night"] {
        let song = row(&rig, id);
        assert_eq!(song.requested_by, ["anna"], "{id}");
        assert_eq!(song.state, AcquisitionState::Failed, "{id}");
        assert_eq!(
            song.error.as_deref(),
            Some("No download source could get this track"),
            "{id}"
        );
    }
}

/// As after a restart: the album's hold is on disk and no claim lists its songs. The hold resumes,
/// the chain runs every source and lists nothing. While it walks, the album's row is open (its
/// hold's release never ends it); once the chain is over the row has ended.
#[tokio::test]
async fn a_resumed_album_whose_chain_listed_no_song_still_ends_its_row() {
    let reach: Arc<Mutex<Option<Arc<AcquisitionTracker>>>> = Arc::default();
    let open_while_walking: Arc<Mutex<Vec<bool>>> = Arc::default();
    let (tracker, seen) = (reach.clone(), open_while_walking.clone());
    let downloads = FakeDownloads::albums(move |_, _| {
        if let Some(tracker) = tracker.lock().clone() {
            seen.lock()
                .push(tracker.open_row("soulseek:help-album").is_some());
        }
        Ok(false)
    });
    let rig = album_rig_with(downloads, &[HeartDownloadSource::Soulseek]).await;
    *reach.lock() = Some(rig.tracker.clone());
    let album = hold_help_album(&rig, &["brandon"]);

    rig.coordinator.resume_held(&album.key());
    until(|| rig.coordinator.resuming.lock().is_empty()).await;

    assert_eq!(*open_while_walking.lock(), [true]);
    let ended = row(&rig, "help-album");
    assert_eq!(ended.state, AcquisitionState::Failed, "{ended:?}");
    assert_eq!(ended.error.as_deref(), Some(NO_ALBUM_SOURCE));
}

/// A resumed album ends done (one of its songs landed). A track of it is then held late (a Lidarr
/// import after the chain) and ends with nothing. The album's row tells its end once.
#[tokio::test]
async fn a_hearted_albums_end_is_told_once_even_when_a_late_held_track_redraws_it() {
    let rig = album_rig().await;
    let ended = ends_heard(&rig.tracker);
    rig.tracker.begin_album("soulseek", "help-album", Some("brandon"));
    rig.tracker
        .announce("soulseek", Some("help-album"), None, &listed(&["night"]));
    rig.tracker.complete("soulseek", "night", None);
    let album = hold_help_album(&rig, &["brandon"]);
    rig.coordinator.resume_held(&album.key());
    until(|| rig.coordinator.resuming.lock().is_empty()).await;
    assert_eq!(row(&rig, "help-album").state, AcquisitionState::Done);

    let file = rig.held_file("help", "help", "help-master");
    let late = rig.hold_track("help", &file, &["brandon"], 1);
    rig.coordinator.album_row("soulseek", "help-album");
    rig.gate.holds.release(&late.key());
    rig.coordinator.album_row("soulseek", "help-album");

    assert_eq!(ends_of(&ended, "soulseek:help-album"), [true]);

    // Hearting the album again after its end is a new run: its next end is told, once.
    rig.tracker.begin_album("soulseek", "help-album", Some("brandon"));
    let again = rig.hold_track("help", &file, &["brandon"], 1);
    rig.coordinator.album_row("soulseek", "help-album");
    rig.gate.holds.release(&again.key());
    rig.coordinator.album_row("soulseek", "help-album");
    rig.coordinator.album_row("soulseek", "help-album");
    assert_eq!(ends_of(&ended, "soulseek:help-album"), [true, true]);
}

/// Every lock the coordinator's rows take: the album runs', the book's, the holds' and the
/// tracker's.
fn locks_held(rig: &AlbumRig) -> [bool; 4] {
    [
        rig.coordinator.album_runs.is_locked(),
        rig.coordinator.heart_book().locked(),
        rig.gate.holds.locked(),
        rig.tracker.locked(),
    ]
}

/// Every end told, as its key and which of the four locks were held while it was told.
fn ends_with_locks(rig: &AlbumRig) -> Arc<Mutex<Vec<(String, [bool; 4])>>> {
    let coordinator = Arc::downgrade(&rig.coordinator);
    let (tracker, holds) = (Arc::downgrade(&rig.tracker), Arc::downgrade(&rig.gate.holds));
    let told: Arc<Mutex<Vec<(String, [bool; 4])>>> = Arc::default();
    let seen = told.clone();
    let _ = rig.tracker.subscribe_ended(Arc::new(move |end: &AcquisitionEnd| {
        let locked = match (coordinator.upgrade(), tracker.upgrade(), holds.upgrade()) {
            (Some(coordinator), Some(tracker), Some(holds)) => [
                coordinator.album_runs.is_locked(),
                coordinator.heart_book().locked(),
                holds.locked(),
                tracker.locked(),
            ],
            _ => [true; 4],
        };
        seen.lock().push((end.key.clone(), locked));
    }));
    told
}

/// Brandon takes back his album heart while his chain runs and a track of the album still waits
/// for Anna; her track then ends. When his chain ends, the album's row ends, and its listeners are
/// told with no lock of the album runs held.
#[tokio::test]
async fn no_row_end_is_told_while_the_album_runs_list_is_locked() {
    let rig = album_rig().await;
    let (provider, album) = ("soulseek", "help-album");
    for person in ["brandon", "anna"] {
        rig.tracker.begin_album(provider, album, Some(person));
    }
    let file = rig.held_file("night", "night", "night-master");
    let night = rig.hold_track("night", &file, &["brandon", "anna"], 1);
    rig.coordinator.album_row(provider, album);
    let run = rig.coordinator.album_run(provider, album, ["brandon"]);
    rig.coordinator.leave_album_holds(provider, album, "brandon");
    rig.gate.holds.release(&night.key());
    let told = ends_with_locks(&rig);

    rig.coordinator.album_run_over(provider, album, run, Ok(()));

    assert_eq!(*told.lock(), [("soulseek:help-album".to_string(), [false; 4])]);
    assert_eq!(locks_held(&rig), [false; 4]);
}

/// Anna's and Brandon's hearts of a song, Brandon's miss already known; Anna takes hers back while
/// its download runs. The row ends then, and its listeners are told with none of the four locks
/// held: not the book's, which the take-back holds while it works.
#[tokio::test]
async fn no_row_end_is_told_while_the_heart_book_is_locked() {
    let rig = album_rig().await;
    let songs = vec![("soulseek".to_string(), "help".to_string())];
    for person in ["anna", "brandon"] {
        rig.tracker.begin(
            "soulseek",
            "help",
            None,
            Some(person),
            Some("The Beatles"),
            Some("Help!"),
            None,
        );
    }
    rig.tracker.fail_wants(
        "soulseek",
        "help",
        &["brandon".to_string()],
        Some("No source had it."),
    );
    let _run = rig
        .coordinator
        .book_run("soulseek", "help", ["anna"])
        .expect("a run");
    let told = ends_with_locks(&rig);
    let arrival = rig.coordinator.arrive_unstar(&songs);

    rig.coordinator.take_back_songs(&songs, &[], "anna", &arrival);

    assert_eq!(*told.lock(), [("soulseek:help".to_string(), [false; 4])]);
}

/// Every change to an album reaches its row once. A song of it ends and its last held track ends
/// with no song landed: the row fails with the album's line, once, though the hold's release is
/// what draws it.
#[tokio::test]
async fn an_album_whose_last_held_track_ends_with_no_song_landed_fails_its_row_once() {
    let rig = album_rig().await;
    let ended = ends_heard(&rig.tracker);
    rig.tracker.begin_album("soulseek", "help-album", Some("brandon"));
    rig.tracker
        .announce("soulseek", Some("help-album"), None, &listed(&["help", "night"]));
    let file = rig.held_file("night", "night", "night-master");
    let night = rig.hold_track("night", &file, &["brandon"], 1);
    rig.coordinator.album_row("soulseek", "help-album");
    rig.tracker.fail_wants(
        "soulseek",
        "help",
        &["brandon".to_string()],
        Some("No source had it."),
    );

    rig.gate.holds.release(&night.key());
    rig.tracker.release_row("soulseek", "night", &rig.gate.holds);
    rig.tracker.fail_wants(
        "soulseek",
        "night",
        &["brandon".to_string()],
        Some("The file was refused."),
    );
    rig.coordinator.album_row("soulseek", "help-album");
    rig.coordinator.album_row("soulseek", "help-album");

    let album = row(&rig, "help-album");
    assert_eq!(album.state, AcquisitionState::Failed, "{album:?}");
    assert_eq!(album.error.as_deref(), Some(NO_ALBUM_SOURCE));
    assert_eq!(ends_of(&ended, "soulseek:help-album"), [false]);
}

/// A saved heart's record coming and going never draws the album's row.
#[tokio::test]
async fn a_saved_album_hearts_record_never_moves_the_albums_row() {
    let rig = album_rig().await;
    rig.coordinator
        .use_album_hearts(Arc::new(AlbumHeartStore::new(None::<std::path::PathBuf>)));
    let ended = ends_heard(&rig.tracker);
    let album = hold_help_album(&rig, &["brandon"]);
    let before = row(&rig, "help-album");

    rig.coordinator.forget_heart("soulseek", "help-album", "brandon");

    let after = row(&rig, "help-album");
    assert_eq!((after.state, after.note), (before.state, before.note));
    assert!(ended.lock().is_empty());
    assert!(rig.gate.holds.get(&album.key()).is_some());
}

/// A chain task dropped before its end (its runtime goes, as an abort leaves it) ends its row as a
/// panic does: the want fails with the error line and its listeners are told once.
#[test]
fn a_chain_task_dropped_before_its_end_ends_its_rows() {
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let rig = runtime.block_on(album_rig());
    rig.tracker
        .begin("soulseek", "help", None, Some("brandon"), None, None, None);
    let ended = ends_heard(&rig.tracker);
    runtime.block_on(async {
        let started = Arc::new(tokio::sync::Notify::new());
        let running = started.clone();
        rig.coordinator.spawn_chain(
            vec![ChainRow::Song("soulseek".into(), "help".into())],
            Vec::new(),
            async move {
                running.notify_one();
                std::future::pending::<()>().await;
            },
        );
        started.notified().await;
    });
    assert_eq!(rig.tracker.open_wants("soulseek", "help"), ["brandon"]);

    drop(runtime);

    let help = rig.tracker.detail("soulseek:help", None).expect("the row");
    assert_eq!(help.state, AcquisitionState::Failed);
    assert_eq!(
        help.error.as_deref(),
        Some(SONG_ERROR_LINE.trim_end_matches('.')),
        "the error line, as rows say it"
    );
    assert_eq!(*ended.lock(), [("soulseek:help".to_string(), false)]);
}

/// Anna waits in the album's own hold, her songs listed; Brandon's chain runs out of sources. Her
/// songs stay open: the album waits for her, and its wake brings them. Brandon's end.
#[tokio::test]
async fn a_person_parked_in_an_albums_own_hold_keeps_her_listed_songs_open() {
    let rig = album_rig().await;
    for person in ["brandon", "anna"] {
        rig.tracker.begin_album("soulseek", "help-album", Some(person));
    }
    rig.tracker
        .announce("soulseek", Some("help-album"), None, &listed(&["help"]));
    hold_help_album(&rig, &["anna"]);

    rig.coordinator
        .fail_album_songs("soulseek", "help-album", album_runs::NO_TRACK_SOURCE);

    assert_eq!(rig.tracker.open_wants("soulseek", "help"), ["anna"]);
}

/// Pat's approved request waits in the queue with no chain of its own. Another person's miss of the
/// song leaves Pat's want open.
#[tokio::test]
async fn a_person_whose_request_waits_in_the_queue_keeps_their_want_open() {
    let rig = album_rig().await;
    for person in ["pat", "brandon"] {
        rig.tracker
            .begin("soulseek", "help", None, Some(person), None, None, None);
    }
    let _request = rig.queue.enqueue_as(
        Some(AcquisitionOrigin::Request),
        Vec::new(),
        &AcquisitionTarget::Shared,
        false,
        "soulseek",
        "help",
        true,
        false,
        true,
        Some(DownloadSource::Soulseek),
        true,
        Some("pat"),
        false,
        None,
    );

    rig.coordinator
        .fail_song_wants("soulseek", "help", &["brandon".to_string()], "No source had it.");

    assert_eq!(rig.tracker.open_wants("soulseek", "help"), ["pat"]);
}

/// A song's hold ends on a Remove while another person's want is left on its row and nothing of
/// theirs is on the song: they leave it too, and the row goes.
#[tokio::test]
async fn a_remove_of_a_song_hold_sweeps_the_wants_nothing_fetches() {
    let rig = album_rig().await;
    for person in ["anna", "brandon"] {
        rig.tracker
            .begin("soulseek", "help", None, Some(person), None, None, None);
    }
    let hold = rig.gate.holds.hold(HeldAcquisition {
        kind: HeldKind::Track,
        provider: "soulseek".into(),
        external_id: "help".into(),
        requested_by: Some("brandon".into()),
        held_since_utc: Utc::now(),
        origin: Some(AcquisitionOrigin::Heart),
        waiting_for: Some(WaitingFor::NotYetProven),
        holders: vec![Holder {
            user: "brandon".into(),
            ..Default::default()
        }],
        line: Some("Not yet proven".into()),
        ..Default::default()
    });
    rig.coordinator.hold_row_for(&hold);
    rig.gate.holds.release(&hold.key());

    rig.coordinator.let_row_go("soulseek", "help", "brandon");

    assert_eq!(rig.tracker.state_of("soulseek", "help"), None);
}

/// App A stops while its album chain walks; app B, in the same process, never stops. A's chain
/// ends with every source run: no row of A's fails and no listener of A's is told. B's same chain
/// fails its row as before.
#[tokio::test]
async fn a_stop_ends_no_row_and_another_apps_chain_still_ends_its_own() {
    let reach: Arc<Mutex<Option<CancellationToken>>> = Arc::default();
    let stopping = reach.clone();
    let a = album_rig_with(
        FakeDownloads::albums(move |_, _| {
            if let Some(stop) = stopping.lock().clone() {
                stop.cancel();
            }
            Ok(false)
        }),
        &[HeartDownloadSource::Soulseek],
    )
    .await;
    let stop_a = CancellationToken::new();
    a.tracker.use_stop(stop_a.clone());
    *reach.lock() = Some(stop_a.clone());
    let b = album_rig().await;
    b.tracker.use_stop(CancellationToken::new());
    for rig in [&a, &b] {
        rig.tracker.begin_album("soulseek", "help-album", Some("brandon"));
        rig.tracker
            .announce("soulseek", Some("help-album"), None, &listed(&["help"]));
    }
    let ended_a = ends_heard(&a.tracker);

    a.coordinator
        .acquire_album("soulseek", "help-album", Some("brandon"), None)
        .await
        .expect("ran");
    assert!(stop_a.is_cancelled());
    assert!(ended_a.lock().is_empty(), "{:?}", ended_a.lock());
    assert_ne!(row(&a, "help").state, AcquisitionState::Failed);
    assert_eq!(a.tracker.open_wants("soulseek", "help"), ["brandon"]);

    b.coordinator
        .acquire_album("soulseek", "help-album", Some("brandon"), None)
        .await
        .expect("ran");
    assert_eq!(row(&b, "help").state, AcquisitionState::Failed);
    assert_eq!(
        row(&b, "help").error.as_deref(),
        Some("No download source could get this track")
    );
}

/// What a restart would read now: each saved album heart's person and album.
fn saved(path: &std::path::Path) -> Vec<(String, String)> {
    AlbumHeartStore::new(Some(path.to_path_buf()))
        .records()
        .into_iter()
        .map(|heart| (heart.user, heart.album_id))
        .collect()
}

/// Starred, or resumed from its hold: while its chain walks, a restart would find Brandon's heart
/// of the album; once every source ran, it is gone.
#[tokio::test]
async fn an_album_heart_is_on_disk_while_its_chain_runs_and_goes_once_every_source_ran() {
    for start in ["star", "hold"] {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("album-hearts.json");
        let during: Arc<Mutex<Vec<Vec<(String, String)>>>> = Arc::default();
        let (file, seen) = (path.clone(), during.clone());
        let downloads = FakeDownloads::albums(move |_, _| {
            seen.lock().push(saved(&file));
            Ok(false)
        });
        let rig = album_rig_with(
            downloads,
            &[HeartDownloadSource::Soulseek, HeartDownloadSource::YouTube],
        )
        .await;
        rig.coordinator
            .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(path.clone()))));
        list_help_album(&rig);
        match start {
            "star" => rig.coordinator.queue_tracks_then_album_for(
                &[],
                "soulseek",
                "help-album",
                Some("brandon"),
                Some("brandon"),
                AcquisitionTarget::Shared,
            ),
            _ => {
                let album = hold_help_album(&rig, &["brandon"]);
                rig.coordinator.resume_held(&album.key());
            }
        }
        until(|| rig.downloads.album_sources().len() == 2).await;
        until(|| saved(&path).is_empty()).await;

        let mine = vec![("brandon".to_string(), "help-album".to_string())];
        assert_eq!(*during.lock(), [mine.clone(), mine], "{start}");
    }
}

/// Brandon removes the album and hearts it again while the first chain still walks. When the new
/// chain walks (after the old one ended), his new heart is still on disk, once.
#[tokio::test]
async fn a_re_heart_while_the_old_chain_ends_keeps_the_new_heart_on_disk() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-hearts.json");
    let reach: Arc<Mutex<Option<std::sync::Weak<HeartAcquisitionCoordinator>>>> = Arc::default();
    let during: Arc<Mutex<Vec<Vec<(String, String)>>>> = Arc::default();
    let (walk, file, seen) = (reach.clone(), path.clone(), during.clone());
    let mut walks = 0;
    let downloads = FakeDownloads::albums(move |_, _| {
        walks += 1;
        if walks == 1 {
            let coordinator = walk
                .lock()
                .clone()
                .and_then(|weak| weak.upgrade())
                .expect("the coordinator");
            coordinator.leave_album_holds("soulseek", "help-album", "brandon");
            coordinator.queue_tracks_then_album_for(
                &[],
                "soulseek",
                "help-album",
                Some("brandon"),
                Some("brandon"),
                AcquisitionTarget::Shared,
            );
        } else {
            seen.lock().push(saved(&file));
        }
        Ok(false)
    });
    let rig = album_rig_with(downloads, &[HeartDownloadSource::Soulseek]).await;
    *reach.lock() = Some(Arc::downgrade(&rig.coordinator));
    rig.coordinator
        .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(path.clone()))));
    list_help_album(&rig);

    rig.coordinator.queue_tracks_then_album_for(
        &[],
        "soulseek",
        "help-album",
        Some("brandon"),
        Some("brandon"),
        AcquisitionTarget::Shared,
    );
    until(|| rig.downloads.album_sources().len() == 2).await;

    assert_eq!(
        *during.lock(),
        [vec![("brandon".to_string(), "help-album".to_string())]],
        "the old chain's end took only its own record"
    );
}

/// Before the restart Brandon's album heart was saved and its album held for MusicBrainz. At the
/// start the saved hearts are started, then the resumer runs the hold: one chain walks for him.
#[tokio::test]
async fn after_a_restart_a_saved_and_held_album_heart_runs_once() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-hearts.json");
    AlbumHeartStore::new(Some(path.clone())).add(AlbumHeart::new("brandon", "soulseek", "help-album"));
    // What a restart would read at each walk: his saved heart, while the chain runs for it.
    let during: Arc<Mutex<Vec<Vec<(String, String)>>>> = Arc::default();
    let (file, seen) = (path.clone(), during.clone());
    let downloads = FakeDownloads::albums(move |_, _| {
        seen.lock().push(saved(&file));
        Ok(false)
    });
    let rig = album_rig_with(downloads, &[HeartDownloadSource::Soulseek]).await;
    rig.coordinator
        .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(path.clone()))));
    list_help_album(&rig);
    let album = hold_help_album(&rig, &["brandon"]);

    rig.coordinator.start_album_hearts(StartPhase::Owners);
    rig.coordinator.resume_held(&album.key());
    until(|| rig.coordinator.resuming.lock().is_empty()).await;
    // The chain ran for his heart, which is gone once every source ran.
    until(|| saved(&path).is_empty()).await;
    until(|| {
        matches!(
            row(&rig, "help-album").state,
            AcquisitionState::Done | AcquisitionState::Failed
        )
    })
    .await;

    let walks = rig
        .downloads
        .album_calls
        .lock()
        .iter()
        .filter(|call| call.4.as_deref() == Some(&["brandon".to_string()][..]))
        .count();
    assert_eq!(walks, 1, "one chain for one heart");
    assert_eq!(
        *during.lock(),
        [vec![("brandon".to_string(), "help-album".to_string())]],
        "one walk, and his heart was saved while it ran"
    );
    assert_eq!(rig.downloads.album_sources().len(), 1, "the album was asked once");
}

/// Brandon and Anna waited in the album's hold; Anna un-starred it, so her heart's record is gone,
/// though her old place in the hold was left. When the hold resumes, no chain runs for her and no
/// record of hers is written back.
#[tokio::test]
async fn an_album_heart_taken_back_never_comes_back_with_its_hold() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-hearts.json");
    let store = Arc::new(AlbumHeartStore::new(Some(path.clone())));
    store.add(AlbumHeart::new("brandon", "soulseek", "help-album"));
    let rig = album_rig().await;
    rig.coordinator.use_album_hearts(store);
    list_help_album(&rig);
    let album = hold_help_album(&rig, &["brandon", "anna"]);

    rig.coordinator.resume_held(&album.key());
    until(|| rig.coordinator.resuming.lock().is_empty()).await;

    let for_anna = rig
        .downloads
        .album_calls
        .lock()
        .iter()
        .filter(|call| call.4.as_deref() == Some(&["anna".to_string()][..]))
        .count();
    assert_eq!(for_anna, 0);
    assert!(
        saved(&path).iter().all(|(user, _)| user != "anna"),
        "{:?}",
        saved(&path)
    );
    assert!(
        rig.gate.holds.snapshot().is_empty(),
        "her place in the hold went with her heart"
    );
}

/// While Brandon's album is walked, Octo restarts with an empty id registry: giving the restarted
/// coordinator the saved hearts puts the album's routing back under its own id, Deezer's album id
/// and names included.
#[tokio::test]
async fn an_album_heart_finds_its_album_again_in_an_empty_registry_after_a_restart() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-hearts.json");
    let at_restart = dir.path().join("album-hearts-at-restart.json");
    let (file, copy) = (path.clone(), at_restart.clone());
    let downloads = FakeDownloads::albums(move |_, _| {
        std::fs::copy(&file, &copy).expect("the saved hearts as a restart finds them");
        Ok(false)
    });
    let rig = album_rig_with(downloads, &[HeartDownloadSource::Soulseek]).await;
    rig.coordinator
        .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(path.clone()))));
    let help = rig
        .gate
        .rig
        .registry
        .register(SharedRouting::new(SoulseekRouting {
            kind: RoutingKind::Album,
            artist: Some("The Beatles".into()),
            album: Some("Help!".into()),
            external_album_id: Some("deezer-help".into()),
            ..Default::default()
        }));

    rig.coordinator.queue_tracks_then_album_for(
        &[],
        "soulseek",
        &help,
        Some("brandon"),
        Some("brandon"),
        AcquisitionTarget::Shared,
    );
    until(|| rig.downloads.album_sources().len() == 1).await;

    let restarted = album_rig().await;
    let registry = &restarted.gate.rig.registry;
    assert!(
        registry.lookup(&help).is_none(),
        "the restarted registry is empty"
    );
    restarted
        .coordinator
        .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(at_restart))));
    let routing = registry
        .lookup(&help)
        .expect("the album is known again")
        .snapshot();
    assert_eq!(routing.kind, RoutingKind::Album);
    assert_eq!(routing.external_album_id.as_deref(), Some("deezer-help"));
    assert_eq!(routing.album.as_deref(), Some("Help!"));
    assert_eq!(routing.artist.as_deref(), Some("The Beatles"));
}

/// A chain that panics is not a whole album and not every source run: the heart stays on disk for
/// the next start. Its songs still fail, since no chain fetches them now.
#[tokio::test]
async fn an_album_chain_that_panics_keeps_the_heart_on_disk_and_still_fails_its_songs() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-hearts.json");
    let downloads = FakeDownloads::albums(|_, _| panic!("a walk a test asked to panic"));
    let rig = album_rig_with(downloads, &[HeartDownloadSource::Soulseek]).await;
    rig.coordinator
        .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(path.clone()))));
    rig.tracker.begin_album("soulseek", "help-album", Some("brandon"));
    rig.tracker
        .announce("soulseek", Some("help-album"), None, &listed(&["night"]));

    rig.coordinator
        .queue_album("soulseek", "help-album", Some("brandon"));
    until(|| row(&rig, "night").state == AcquisitionState::Failed).await;

    assert_eq!(saved(&path), [("brandon".to_string(), "help-album".to_string())]);
}

/// Brandon and Anna hearted the album and both hearts are saved; Anna's chain is not listed yet.
/// Brandon takes his back: her songs stay open, her heart stays saved, and his is gone.
#[tokio::test]
async fn a_remove_before_another_persons_chain_is_listed_leaves_her_songs_open() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-hearts.json");
    let store = Arc::new(AlbumHeartStore::new(Some(path.clone())));
    let rig = album_rig().await;
    rig.coordinator.use_album_hearts(store.clone());
    for person in ["brandon", "anna"] {
        rig.tracker.begin_album("soulseek", "help-album", Some(person));
        store.add(AlbumHeart::new(person, "soulseek", "help-album"));
    }
    rig.tracker
        .announce("soulseek", Some("help-album"), None, &listed(&["help", "night"]));

    rig.coordinator
        .leave_album_holds("soulseek", "help-album", "brandon");

    for id in ["help", "night"] {
        let song = row(&rig, id);
        assert_eq!(song.requested_by, ["anna"], "{id}");
        assert_ne!(song.state, AcquisitionState::Failed, "{id}: {song:?}");
    }
    assert_eq!(saved(&path), [("anna".to_string(), "help-album".to_string())]);
}

/// The resumer starts a saved heart of the shared library before it runs the holds, and the
/// heart's chain walks once.
#[tokio::test]
async fn the_resumer_starts_a_saved_album_heart_of_the_shared_library() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-hearts.json");
    AlbumHeartStore::new(Some(path.clone())).add(AlbumHeart::new("brandon", "soulseek", "help-album"));
    let rig = album_rig().await;
    rig.coordinator
        .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(path.clone()))));
    list_help_album(&rig);
    let resumer = Arc::new(SoulseekHoldResumer::new(
        rig.gate.holds.clone(),
        rig.coordinator.clone(),
    ));

    resumer.run(CancellationToken::new()).await.expect("ran");
    until(|| saved(&path).is_empty()).await;

    assert_eq!(rig.downloads.album_sources().len(), 1);
}

/// Puts a held file at `<music>/.octo-incoming/held/Track_soulseek_<id>/`, named as the gate names held files, whose
/// print is `print` and master `master`; answers its path.
fn held_on_share(music: &std::path::Path, id: &str, print: &str, master: &str) -> String {
    let folder = music
        .join(".octo-incoming")
        .join("held")
        .join(format!("Track_soulseek_{id}"));
    std::fs::create_dir_all(&folder).expect("a hold folder");
    let file = folder.join(format!("0123456789abcdef0123456789abcdef-{id}.flac"));
    sound_flac(&file, 139, &sound_bytes(print, master, print), None);
    file.to_string_lossy().into_owned()
}

/// Hides the share at `music` behind an empty folder of the same name, as an unmounted share's mount point looks;
/// answers where it went.
fn hide_share(music: &std::path::Path) -> std::path::PathBuf {
    let away = music.with_extension("away");
    // A rename refused while a file of the share is open (the store's stamping still looking) is tried again.
    let mut tries = 0;
    while let Err(e) = std::fs::rename(music, &away) {
        tries += 1;
        assert!(tries < 1000, "the share could not be moved away: {e}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    std::fs::create_dir_all(music).expect("its empty mount point");
    away
}

fn show_share(music: &std::path::Path, away: &std::path::Path) {
    std::fs::remove_dir_all(music).expect("the empty mount point goes");
    std::fs::rename(away, music).expect("the share is back");
}

/// T1, the repro: a held album track filed on a share that is not mounted yet when Octo starts (its mount point an
/// empty folder) keeps its file. The start ends nothing, the next start's sweep deletes nothing, and once the share
/// is back the track is checked and lands.
#[tokio::test]
async fn a_held_track_whose_share_mounts_late_keeps_its_file_and_lands_once_back() {
    let rig = album_rig().await;
    let help = rig.song("Help! (Remastered 2009)", 139);
    let music = rig.files.path().join("music");
    let held = held_on_share(&music, "help", "constructed-clear-2009-120", "help-2009-master");
    rig.gate.printer.register(
        "constructed-clear-2009-120",
        items_of(&gate_fixture("prints/help-2009-120.json")),
    );
    rig.gate.answers.answer(
        "constructed-clear-2009-120",
        &frozen_body("constructed-clear-2009-120"),
    );
    let record = rig.hold_track(&help, &held, &["brandon"], 2);
    rig.coordinator.hold_row_for(&record);
    let key = record.key();
    rig.gate.holds.stamps_done().await;
    let away = hide_share(&music);

    Arc::new(SoulseekHoldResumer::new(
        rig.gate.holds.clone(),
        rig.coordinator.clone(),
    ))
    .run(CancellationToken::new())
    .await
    .expect("ran");
    until(|| {
        row(&rig, &help).state == AcquisitionState::Failed
            || rig.gate.holds.get(&key).is_some_and(|waiting| {
                waiting.line.as_deref() == Some("Waiting for the download folder to come back")
            })
    })
    .await;
    // The holds as the next start reads them, taken while the share is still away.
    let saved = rig.files.path().join("soulseek-holds.json");
    std::fs::write(&saved, octo_core::json::to_string(&rig.gate.holds.snapshot())).expect("written");

    show_share(&music, &away);
    let restarted = SoulseekHoldStore::new(Some(&saved));
    restarted.sweep_unnamed(&music.join(".octo-incoming").join("held"));
    assert!(std::path::Path::new(&held).is_file(), "the held file stays");
    assert_eq!(
        restarted.get(&key).map(|kept| kept.held_files),
        Some(vec![held.clone()]),
        "the hold still names it"
    );
    let stop = land_and_tell(&rig.queue, &rig.tracker, false);
    until(|| rig.held_count() == 0).await;
    until(|| row(&rig, &help).state == AcquisitionState::Done).await;
    stop.cancel();
}

/// T17, the repro for a song's hold: a "not yet proven" song hold whose share is not mounted at start asks for no
/// download and keeps its record and file; once the share is back it is checked again with that file.
#[tokio::test]
async fn a_song_hold_whose_share_mounts_late_asks_nothing_until_it_is_back() {
    let rig = album_rig().await;
    let help = rig.song("Help! (Remastered 2009)", 139);
    let music = rig.files.path().join("music");
    let held = held_on_share(&music, "help", "constructed-clear-2009-120", "help-2009-master");
    // What brandon heard, so once the share is back his gate is built and the held file is judged.
    let played = rig.heard("help-2009-240", "help-2009-master").await;
    let record = rig.gate.holds.hold(HeldAcquisition {
        kind: HeldKind::Track,
        provider: "soulseek".into(),
        external_id: help.clone(),
        requested_by: Some("brandon".into()),
        held_since_utc: Utc::now() - TimeDelta::minutes(2),
        origin: Some(AcquisitionOrigin::Heart),
        waiting_for: Some(WaitingFor::NotYetProven),
        holders: vec![Holder {
            user: "brandon".into(),
            heard: Some(played),
            ..Default::default()
        }],
        held_files: vec![held.clone()],
        ..Default::default()
    });
    rig.coordinator.hold_row_for(&record);
    let key = record.key();
    rig.gate.holds.stamps_done().await;
    let away = hide_share(&music);
    let (taken, stop) = land_held(&rig.queue);

    Arc::new(SoulseekHoldResumer::new(
        rig.gate.holds.clone(),
        rig.coordinator.clone(),
    ))
    .run(CancellationToken::new())
    .await
    .expect("ran");
    until(|| {
        !taken.lock().is_empty()
            || rig.gate.holds.get(&key).is_some_and(|waiting| {
                waiting.line.as_deref() == Some("Waiting for the download folder to come back")
            })
    })
    .await;
    assert!(
        taken.lock().is_empty(),
        "no download is asked while the share is away"
    );
    assert_eq!(
        rig.gate.holds.get(&key).map(|kept| kept.held_files),
        Some(vec![held.clone()]),
        "the hold and its file stay on record"
    );

    show_share(&music, &away);
    assert!(std::path::Path::new(&held).is_file());
    until(|| !taken.lock().is_empty()).await;
    assert_eq!(taken.lock()[0].place().held_files, vec![held.clone()]);
    stop.cancel();
}

/// Hands out requests as `land_and_tell` does: the first finds the share at `music` gone (it hides it) and is held
/// again for the folder with its held file, as the download answers when it cannot be told; each later one lands at
/// its held file, its row done. Answers how many were handed out.
fn share_goes_then_lands(
    rig: &AlbumRig,
    music: &std::path::Path,
) -> (Arc<std::sync::atomic::AtomicUsize>, CancellationToken) {
    let handed: Arc<std::sync::atomic::AtomicUsize> = Arc::default();
    let stop = CancellationToken::new();
    let (queue, tracker, token, seen, share) = (
        rig.queue.clone(),
        rig.tracker.clone(),
        stop.clone(),
        handed.clone(),
        music.to_path_buf(),
    );
    tokio::spawn(async move {
        while let Some(request) = queue.dequeue(&token).await {
            let first = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            queue.release(&request);
            if first {
                let _ = hide_share(&share);
                request.completion.try_set_error(anyhow::Error::new(
                    crate::services::common::AcquisitionHeld {
                        waiting_for: WaitingFor::SoundUnread,
                        line: "Waiting for the download folder to come back".into(),
                        files: request.place().held_files.clone(),
                        lidarr: Vec::new(),
                        users: Vec::new(),
                        origins: Vec::new(),
                        hold_refusals: 0,
                        mornye_refused: false,
                    },
                ));
                continue;
            }
            let ledger = request.completion.ledger().clone();
            for gate in request.gates() {
                ledger.record_accepted(&gate.user, gate.origin, Acceptance::HeardMaster);
            }
            let file = request.place().held_files.first().cloned().unwrap_or_default();
            tracker.complete(&request.provider, &request.external_id, None);
            request.completion.try_set_result(file);
        }
    });
    (handed, stop)
}

/// T26: a held album track whose recheck proves it, and whose share goes away before its landing reads the file, is
/// held again by the landing for the folder: it waits, saying so, its file kept. Once the share is back it is checked
/// again and lands.
#[tokio::test]
async fn a_held_tracks_landing_held_for_its_folder_waits_and_lands_once_back() {
    let rig = album_rig().await;
    // The store's wake is set while nothing is held, so only a wake runs the track again.
    Arc::new(SoulseekHoldResumer::new(
        rig.gate.holds.clone(),
        rig.coordinator.clone(),
    ))
    .run(CancellationToken::new())
    .await
    .expect("ran");
    let help = rig.song("Help! (Remastered 2009)", 139);
    let music = rig.files.path().join("music");
    let held = held_on_share(&music, "help", "constructed-clear-2009-120", "help-2009-master");
    rig.gate.printer.register(
        "constructed-clear-2009-120",
        items_of(&gate_fixture("prints/help-2009-120.json")),
    );
    rig.gate.answers.answer(
        "constructed-clear-2009-120",
        &frozen_body("constructed-clear-2009-120"),
    );
    let record = rig.hold_track(&help, &held, &["brandon"], 2);
    rig.coordinator.hold_row_for(&record);
    let key = record.key();
    let (handed, stop) = share_goes_then_lands(&rig, &music);

    rig.coordinator.resume_held(&key);
    until(|| handed.load(std::sync::atomic::Ordering::SeqCst) >= 1).await;
    until(|| rig.coordinator.resuming.lock().is_empty()).await;
    let waiting = rig.gate.holds.get(&key).expect("still held");
    assert_eq!(
        waiting.line.as_deref(),
        Some("Waiting for the download folder to come back"),
        "it waits for its folder"
    );
    assert_eq!(waiting.held_files, std::slice::from_ref(&held));
    assert_ne!(row(&rig, &help).state, AcquisitionState::Failed);

    show_share(&music, &music.with_extension("away"));
    until(|| rig.held_count() == 0).await;
    until(|| row(&rig, &help).state == AcquisitionState::Done).await;
    assert_eq!(handed.load(std::sync::atomic::Ordering::SeqCst), 2);
    stop.cancel();
}
