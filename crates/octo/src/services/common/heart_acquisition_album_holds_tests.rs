//! A held album track is waiting, never failed, until it really ends: the album chain's closing
//! line leaves it, Keep anyway ends it done, and a track whose file was refused at the recheck or
//! is gone fails with its own words; a hearted album resumed from a hold taken before any song
//! was fetched ends by what its chain brought.

use super::*;
use crate::services::common::acquisition_tracker::{AcquisitionEnd, AcquisitionSnapshot};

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
