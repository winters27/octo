//! The shim's rounds as holds wait on them: a hold's video rides with it (a copy's included), a
//! wait with no video resumes once the shim is proven and its run's end moves the next, a failing
//! video is counted and never starves the waits behind it, a busy round counts once per window,
//! the rows say why a probe proved nothing, and the loop of the server's whole life looks again
//! while anything waits, on its own timer and no other.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::services::common::soulseek_hold_store::HeldAlbumTrack;
use crate::services::common::test_fakes::until;
use crate::services::prefetch::store::{AheadSidecar, file_name, prepare_folder, write_sidecar};

const SECOND_PROBE: &str = FIXED_PROBES[1];

/// Discovery refs are never probes: a round proves the shim with a YouTube video.
#[tokio::test]
async fn discovery_refs_are_never_used_as_shim_probes() {
    let shim = MockServer::start().await;
    facts(&shim, PROBE, fresh_ok()).await;
    facts(&shim, "sc:123", fresh_ok()).await;
    facts(&shim, "bc:t:abc", fresh_ok()).await;
    let dir = tempfile::tempdir().unwrap();
    let holds = memory_holds();
    let rig = rig_in(
        dir.path(),
        &shim.uri(),
        holds.clone(),
        SCRATCH_FILES,
        SCRATCH_BYTES,
    );
    rig.samples
        .store("sample-sc", &prints(vec![1, 2, 3], true), Some("sc:123"));
    rig.samples
        .store("sample-bc", &prints(vec![4, 5, 6], true), Some("bc:t:abc"));
    let key = hold_for_shim(&holds, "song", "anna", Some(video(HEARD, 1000)), Some(HEARD));
    rig.samples.wait_for_shim(&key, "anna", HEARD);

    one_round(&rig.samples).await;

    let ids = asked(&shim, "/facts").await;
    assert!(ids.iter().any(|v| v == PROBE), "{ids:?}");
    assert!(
        !ids.iter().any(|v| v.starts_with("sc:") || v.starts_with("bc:")),
        "{ids:?}"
    );
}

/// An answer that is neither fresh nor busy: a shim failing in a way of its own.
fn failing() -> ResponseTemplate {
    ResponseTemplate::new(500).set_body_raw("{}", "application/json")
}

/// A hand clock and the time it reads.
fn hand_clock() -> (Arc<Mutex<DateTime<Utc>>>, Clock) {
    let now = Arc::new(Mutex::new(Utc::now()));
    let read = now.clone();
    (now, Clock::new(move || *read.lock()))
}

/// A rig over a fresh folder and hold store, asking the shim at `shim`.
fn rig_over(shim: &str) -> (tempfile::TempDir, Arc<SoulseekHoldStore>, Rig) {
    let dir = tempfile::tempdir().unwrap();
    let holds = memory_holds();
    let rig = rig_in(dir.path(), shim, holds.clone(), SCRATCH_FILES, SCRATCH_BYTES);
    (dir, holds, rig)
}

/// A song fetched ahead from `video`, as a play of it was heard through.
fn place_copy_of(dir: &Path, song: &str, video: &str) -> HeardSource {
    let folder = dir.join("prefetch");
    prepare_folder(&folder).expect("made");
    let file = folder.join(file_name("soulseek", song, "m4a"));
    std::fs::write(&file, b"x").expect("written");
    let ready_at = Utc::now();
    write_sidecar(
        &file,
        &AheadSidecar {
            provider: "soulseek".into(),
            external_id: song.into(),
            ready_at: Some(ready_at),
            video_id: Some(video.into()),
            ..Default::default()
        },
    )
    .expect("written");
    HeardSource::Copy {
        key: format!("soulseek:{song}"),
        ready_at: Some(ready_at),
        source_file: None,
    }
}

/// A heart held for the shim whose person heard `source` (when given) and whose hold kept
/// `shim_video`.
fn hold_for_shim(
    holds: &SoulseekHoldStore,
    song: &str,
    user: &str,
    source: Option<HeardSource>,
    shim_video: Option<&str>,
) -> String {
    holds
        .hold(HeldAcquisition {
            kind: HeldKind::Track,
            provider: "soulseek".into(),
            external_id: song.into(),
            requested_by: Some(user.into()),
            held_since_utc: Utc::now(),
            origin: Some(AcquisitionOrigin::Heart),
            waiting_for: Some(WaitingFor::Shim),
            holders: vec![Holder {
                user: user.into(),
                heard: source.map(heard),
                shim_video: shim_video.map(str::to_string),
                ..Default::default()
            }],
            ..Default::default()
        })
        .key()
}

/// The busy rounds counted for the hold's first holder.
fn counted(holds: &SoulseekHoldStore, key: &str) -> Option<u32> {
    holds
        .get(key)
        .map(|record| record.holders[0].shim_tries.busy_rounds)
}

/// A shim that answers one fresh request and is gone afterwards: its port is closed before that
/// answer is written, so every later connection is refused.
async fn answers_once_then_is_gone() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let address = listener.local_addr().expect("an address");
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        drop(listener);
        let mut buffer = [0u8; 4096];
        let _ = socket.read(&mut buffer).await;
        let body = r#"{"fresh":true,"size":1000}"#;
        let answer = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(answer.as_bytes()).await;
        let _ = socket.shutdown().await;
    });
    format!("http://{address}")
}

/// Whether the shim was asked `endpoint` for `video`, waiting up to ten seconds for it.
async fn asked_for(shim: &MockServer, endpoint: &str, video: &str) -> bool {
    for _ in 0..500 {
        if asked(shim, endpoint).await.iter().any(|v| v == video) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// A hold filed for the shim whose person heard a copy fetched ahead names the video of that copy
/// (or the video its hold kept, when the copy is gone): after a restart rejoined the holds, a round
/// with no play resumes it once the shim answers, and no round runs before an event.
#[tokio::test]
async fn a_copys_hold_resumes_in_a_round_with_no_play_after_a_restart_too() {
    for (copy_there, kept) in [(true, None), (false, Some(HEARD))] {
        let shim = MockServer::start().await;
        facts(&shim, PROBE, fresh_ok()).await;
        Mock::given(path("/facts"))
            .and(query_param("id", HEARD))
            .respond_with(fresh_busy())
            .up_to_n_times(1)
            .mount(&shim)
            .await;
        facts(&shim, HEARD, fresh_ok()).await;
        let dir = tempfile::tempdir().unwrap();
        let holds = memory_holds();
        let source = if copy_there {
            place_copy_of(dir.path(), "song", HEARD)
        } else {
            HeardSource::Copy {
                key: "soulseek:song".into(),
                ready_at: Some(Utc::now()),
                source_file: None,
            }
        };
        let key = hold_for_shim(&holds, "song", "anna", Some(source), kept);
        let rig = rig_in(
            dir.path(),
            &shim.uri(),
            holds.clone(),
            SCRATCH_FILES,
            SCRATCH_BYTES,
        );
        rig.samples.set_recheck(None);

        rig.samples.rejoin_holds();

        assert_eq!(rig.samples.shim_waits(), 1, "copy there: {copy_there}");
        assert!(rig.resumed.lock().is_empty(), "no round before an event");
        one_round(&rig.samples).await;
        assert!(rig.resumed.lock().is_empty(), "the video was busy");
        one_round(&rig.samples).await;
        assert_eq!(*rig.resumed.lock(), [key], "copy there: {copy_there}");
    }
}

/// A wait with no video resumes on a proven round, the oldest one only; the end of its run moves
/// the next at once; a run that puts its wait back leaves the others for the loop's next look.
#[tokio::test]
async fn a_wait_with_no_video_resumes_on_a_proven_round_and_its_end_moves_the_next() {
    let shim = MockServer::start().await;
    facts(&shim, PROBE, fresh_ok()).await;
    let (_dir, holds, rig) = rig_over(&shim.uri());
    let first = hold_for_shim(&holds, "one", "anna", None, None);
    let second = hold_for_shim(&holds, "two", "ben", None, None);
    rig.samples.wait_for_shim_video(&first, "anna", None);
    rig.samples.wait_for_shim_video(&second, "ben", None);
    assert_eq!(rig.samples.shim_waits(), 2);

    one_round(&rig.samples).await;

    assert_eq!(
        *rig.resumed.lock(),
        std::slice::from_ref(&first),
        "the oldest, one at a time"
    );
    assert_eq!(rig.samples.shim_waits(), 1);
    holds.release(&first);
    rig.samples.no_video_run_ended(&first);
    tokio::time::timeout(Duration::from_secs(20), rig.samples.rounds_settled())
        .await
        .expect("the round ended");
    assert_eq!(*rig.resumed.lock(), [first.clone(), second.clone()]);
    assert_eq!(rig.samples.shim_waits(), 0);

    // A run that put its own wait back moves nobody: the others wait for the next look.
    let third = hold_for_shim(&holds, "three", "cy", None, None);
    rig.samples.wait_for_shim_video(&third, "cy", None);
    rig.samples.wait_for_shim_video(&first, "anna", None);
    rig.samples.no_video_run_ended(&first);
    tokio::time::timeout(Duration::from_secs(20), rig.samples.rounds_settled())
        .await
        .expect("no round runs");
    assert_eq!(rig.resumed.lock().len(), 2);
    assert_eq!(rig.samples.shim_waits(), 2);
}

/// A run that resumed a wait with no video and waits again with none counts as a round, once per
/// counting window: the third one moves the hold to a new play's wait, and one that does not wait
/// again starts the count over.
#[tokio::test]
async fn a_no_video_run_that_waits_again_counts_as_a_round_until_it_is_stuck() {
    let shim = MockServer::start().await;
    facts(&shim, PROBE, fresh_ok()).await;
    let dir = tempfile::tempdir().unwrap();
    let holds = memory_holds();
    let (now, clock) = hand_clock();
    let rig = rig_clocked(
        dir.path(),
        &shim.uri(),
        holds.clone(),
        SCRATCH_FILES,
        SCRATCH_BYTES,
        clock,
    );
    rig.samples.set_recheck(None);
    let key = hold_for_shim(&holds, "one", "anna", None, None);
    let resumed = || rig.resumed.lock().len();
    // One resumed run that ends with the wait back (`again`) or not.
    let run = async |again: bool| {
        rig.samples.wait_for_shim_video(&key, "anna", None);
        let before = resumed();
        one_round(&rig.samples).await;
        assert_eq!(resumed(), before + 1, "the proven round resumes it");
        assert_eq!(rig.samples.shim_waits(), 0);
        if again {
            rig.samples.wait_for_shim_video(&key, "anna", None);
        }
        rig.samples.no_video_run_ended(&key);
    };

    // Two counted, then one run that does not wait again: the count starts over.
    run(true).await;
    *now.lock() += chrono::Duration::hours(2);
    run(true).await;
    run(false).await;

    // Runs inside one counting window count once.
    for _ in 0..STUCK_ROUNDS + 1 {
        run(true).await;
    }
    assert!(holds.get(&key).is_some(), "counted once");
    assert_eq!(rig.samples.shim_waits(), 1);
    *now.lock() += chrono::Duration::hours(2);
    run(true).await;
    assert!(holds.get(&key).is_some(), "counted twice");
    *now.lock() += chrono::Duration::hours(2);
    run(true).await;

    assert!(holds.get(&key).is_none(), "it left the shim's wait");
    assert_eq!(rig.samples.shim_waits(), 0);
    let moved = holds
        .get("Track:soulseek:one:NotYetProven")
        .expect("it waits for a new play");
    assert_eq!(moved.line.as_deref(), Some(STUCK_LINE));
}

/// What was counted for a wait with no video goes with that wait, once it names a video.
#[tokio::test]
async fn the_count_of_no_video_runs_goes_once_the_wait_names_a_video() {
    let shim = MockServer::start().await;
    facts(&shim, PROBE, fresh_ok()).await;
    facts(&shim, HEARD, fresh_ok()).await;
    let dir = tempfile::tempdir().unwrap();
    let holds = memory_holds();
    let (now, clock) = hand_clock();
    let rig = rig_clocked(
        dir.path(),
        &shim.uri(),
        holds.clone(),
        SCRATCH_FILES,
        SCRATCH_BYTES,
        clock,
    );
    rig.samples.set_recheck(None);
    let key = hold_for_shim(&holds, "one", "anna", None, None);
    let run_again = async || {
        rig.samples.wait_for_shim_video(&key, "anna", None);
        one_round(&rig.samples).await;
        rig.samples.wait_for_shim_video(&key, "anna", None);
        rig.samples.no_video_run_ended(&key);
        *now.lock() += chrono::Duration::hours(2);
    };
    run_again().await;
    run_again().await;

    // The wait names its video now, and is resumed by it.
    rig.samples.wait_for_shim(&key, "anna", HEARD);
    one_round(&rig.samples).await;
    assert_eq!(rig.samples.shim_waits(), 0);
    run_again().await;
    run_again().await;
    assert!(holds.get(&key).is_some(), "two counted since, not four");
}

/// The count goes once its hold no longer lists its person, at the next round.
#[tokio::test]
async fn the_count_of_no_video_runs_goes_with_its_hold() {
    let shim = MockServer::start().await;
    facts(&shim, PROBE, fresh_ok()).await;
    let (_dir, holds, rig) = rig_over(&shim.uri());
    rig.samples.set_recheck(None);
    let key = hold_for_shim(&holds, "one", "anna", None, None);
    rig.samples.wait_for_shim_video(&key, "anna", None);
    one_round(&rig.samples).await;
    rig.samples.wait_for_shim_video(&key, "anna", None);
    rig.samples.no_video_run_ended(&key);
    assert_eq!(rig.samples.rounds.lock().no_video_rounds.len(), 1);

    holds.release(&key);
    let other = hold_for_shim(&holds, "two", "ben", None, None);
    rig.samples.wait_for_shim_video(&other, "ben", None);
    one_round(&rig.samples).await;

    assert!(rig.samples.rounds.lock().no_video_rounds.is_empty());
}

/// Only the end of a run a round started for a wait with no video moves the next such wait: the
/// end of any other held run starts no round.
#[tokio::test]
async fn the_end_of_an_unrelated_run_moves_no_wait() {
    let shim = MockServer::start().await;
    facts(&shim, PROBE, fresh_ok()).await;
    let (_dir, holds, rig) = rig_over(&shim.uri());
    let first = hold_for_shim(&holds, "one", "anna", None, None);
    rig.samples.wait_for_shim_video(&first, "anna", None);

    rig.samples.no_video_run_ended("Track:soulseek:other:AcoustId");
    tokio::time::timeout(Duration::from_secs(20), rig.samples.rounds_settled())
        .await
        .expect("no round runs");

    assert!(
        asked(&shim, "/facts").await.is_empty(),
        "no round probed the shim"
    );
    assert!(rig.resumed.lock().is_empty());
    assert_eq!(rig.samples.shim_waits(), 1);
}

/// A queued wait whose hold ended is dropped by the next round, never asked about.
#[tokio::test]
async fn a_wait_whose_hold_ended_leaves_the_queue_at_the_next_round() {
    let shim = MockServer::start().await;
    facts(&shim, PROBE, fresh_ok()).await;
    facts(&shim, HEARD, fresh_busy()).await;
    let (_dir, holds, rig) = rig_over(&shim.uri());
    let key = shim_hold(&holds, "song", "anna", HEARD);
    rig.samples.wait_for_shim(&key, "anna", HEARD);
    assert_eq!(rig.samples.shim_waits(), 1);
    holds.release(&key);

    one_round(&rig.samples).await;

    assert_eq!(rig.samples.shim_waits(), 0);
    assert!(
        asked(&shim, "/facts").await.iter().all(|video| video != HEARD),
        "the ended hold's video was never asked"
    );
}

/// A busy wait counts once per window by the hold's clock, the stamp is saved with the hold, and
/// the third counted round ends the fetch attempt.
#[tokio::test]
async fn a_busy_wait_counts_at_most_once_per_window() {
    assert_eq!(COUNT_WINDOW, RECHECK);
    assert_eq!(RECHECK, Duration::from_secs(600));
    let shim = MockServer::start().await;
    facts(&shim, PROBE, fresh_ok()).await;
    facts(&shim, HEARD, fresh_busy()).await;
    let dir = tempfile::tempdir().unwrap();
    let holds = memory_holds();
    let (now, clock) = hand_clock();
    let rig = rig_clocked(
        dir.path(),
        &shim.uri(),
        holds.clone(),
        SCRATCH_FILES,
        SCRATCH_BYTES,
        clock,
    );
    let key = shim_hold(&holds, "song", "anna", HEARD);
    rig.samples.wait_for_shim(&key, "anna", HEARD);

    one_round(&rig.samples).await;
    assert_eq!(counted(&holds, &key), Some(1));
    assert_eq!(
        holds.get(&key).unwrap().holders[0].shim_tries.last_counted_at,
        Some(now.lock().timestamp())
    );
    for _ in 0..3 {
        one_round(&rig.samples).await;
    }
    assert_eq!(
        counted(&holds, &key),
        Some(1),
        "rounds inside the window count nothing"
    );

    *now.lock() += chrono::TimeDelta::minutes(11);
    one_round(&rig.samples).await;
    assert_eq!(counted(&holds, &key), Some(2));
    *now.lock() += chrono::TimeDelta::minutes(11);
    one_round(&rig.samples).await;
    assert!(
        holds.get(&key).is_none(),
        "the third counted round ended the attempt"
    );
    assert!(holds.get("Track:soulseek:song:NotYetProven").is_some());
}

/// The shim goes down after the probe: nothing is counted for any wait, and the wait stays.
#[tokio::test]
async fn a_shim_that_goes_down_after_the_probe_counts_nothing() {
    let shim = answers_once_then_is_gone().await;
    let (_dir, holds, rig) = rig_over(&shim);
    let key = shim_hold(&holds, "song", "anna", HEARD);
    rig.samples.wait_for_shim(&key, "anna", HEARD);

    one_round(&rig.samples).await;

    assert_eq!(counted(&holds, &key), Some(0));
    assert_eq!(rig.samples.shim_waits(), 1);
    assert!(rig.resumed.lock().is_empty());
}

/// An older wait whose video fails in its own way while the shim works is counted and sent to the
/// back, and the newer wait behind it is asked in the same round and resumes.
#[tokio::test]
async fn a_failing_older_wait_never_starves_the_newer_one() {
    let shim = MockServer::start().await;
    facts(&shim, PROBE, fresh_ok()).await;
    facts(&shim, "AAAAAAAAAA1", failing()).await;
    facts(&shim, "AAAAAAAAAA2", fresh_ok()).await;
    let (_dir, holds, rig) = rig_over(&shim.uri());
    let first = shim_hold(&holds, "one", "anna", "AAAAAAAAAA1");
    let second = shim_hold(&holds, "two", "ben", "AAAAAAAAAA2");
    rig.samples.wait_for_shim(&first, "anna", "AAAAAAAAAA1");
    rig.samples.wait_for_shim(&second, "ben", "AAAAAAAAAA2");

    one_round(&rig.samples).await;

    assert_eq!(*rig.resumed.lock(), [second]);
    assert_eq!(counted(&holds, &first), Some(1));
    assert_eq!(
        rig.samples.shim_waits(),
        1,
        "the failing wait is still queued, at the back"
    );
}

/// A wait whose hold is not the shim's (the album recheck queues a held track under its own wait)
/// keeps its record and its file when its rounds run out: its row says the stuck line and offers
/// Keep anyway.
#[tokio::test]
async fn a_stuck_wait_of_a_hold_that_is_not_the_shims_keeps_the_hold_and_its_file() {
    let shim = MockServer::start().await;
    facts(&shim, PROBE, fresh_ok()).await;
    facts(&shim, HEARD, fresh_busy()).await;
    let (dir, holds, rig) = rig_over(&shim.uri());
    let rows: Arc<Mutex<Vec<HeldAcquisition>>> = Arc::default();
    let seen = rows.clone();
    rig.samples.on_hold_row(Arc::new(move |record: &HeldAcquisition| {
        seen.lock().push(record.clone())
    }));
    let file = dir.path().join("night.flac");
    std::fs::write(&file, b"x").expect("written");
    let key = holds
        .hold(HeldAcquisition {
            kind: HeldKind::Track,
            provider: "soulseek".into(),
            external_id: "night".into(),
            requested_by: Some("anna".into()),
            held_since_utc: Utc::now(),
            origin: Some(AcquisitionOrigin::AlbumHeart),
            waiting_for: Some(WaitingFor::NotYetProven),
            holders: vec![Holder {
                user: "anna".into(),
                heard: Some(heard(video(HEARD, 1000))),
                ..Default::default()
            }],
            held_files: vec![file.to_string_lossy().into_owned()],
            album_track: Some(HeldAlbumTrack {
                album_key: "soulseek:help-album".into(),
                song_ids: vec!["night".into()],
                artist: "The Beatles".into(),
                title: "The Night Before".into(),
                duration_seconds: Some(154),
                ..Default::default()
            }),
            line: Some("1 track waits: play it once, or keep it anyway".into()),
            ..Default::default()
        })
        .key();
    rig.samples.wait_for_shim(&key, "anna", HEARD);

    for _ in 0..STUCK_ROUNDS {
        one_round(&rig.samples).await;
    }

    let record = holds.get(&key).expect("the hold stays");
    assert!(file.is_file(), "its file stays");
    assert_eq!(record.held_files.len(), 1);
    assert!(record.holders[0].shim_tries.is_clear());
    assert_eq!(rig.samples.shim_waits(), 0, "it left the queue");
    let drawn = rows.lock().last().cloned().expect("the row was drawn");
    assert_eq!(drawn.line.as_deref(), Some(STUCK_LINE));
    assert!(drawn.keeps_anyway());
}

/// The rows that wait on the shim say why a round's probes proved nothing: busy (a busy answer
/// among them wins), cannot reach, older than Octo, or not answering.
#[tokio::test]
async fn the_rows_say_why_a_probe_proved_nothing() {
    async fn said(shim: &str) -> Vec<(String, Option<String>)> {
        let (_dir, holds, rig) = rig_over(shim);
        let said: Arc<Mutex<Vec<(String, Option<String>)>>> = Arc::default();
        let seen = said.clone();
        rig.samples
            .on_shim_note(Arc::new(move |record: &HeldAcquisition, note: Option<&str>| {
                seen.lock().push((record.key(), note.map(str::to_string)));
            }));
        let key = shim_hold(&holds, "song", "anna", HEARD);
        rig.samples.wait_for_shim(&key, "anna", HEARD);
        one_round(&rig.samples).await;
        said.lock().clone()
    }
    let row = "Track:soulseek:song:Shim".to_string();
    let cases: [(&str, ResponseTemplate, ResponseTemplate, &str); 5] = [
        ("busy", fresh_busy(), fresh_busy(), SHIM_BUSY_LINE),
        ("busy then failing", fresh_busy(), failing(), SHIM_BUSY_LINE),
        ("failing then busy", failing(), fresh_busy(), SHIM_BUSY_LINE),
        ("failing", failing(), failing(), SHIM_SILENT_LINE),
        ("older", cached_ok(), cached_ok(), SHIM_OLDER_LINE),
    ];
    for (name, first, second, line) in cases {
        let shim = MockServer::start().await;
        facts(&shim, PROBE, first).await;
        facts(&shim, SECOND_PROBE, second).await;
        assert_eq!(
            said(&shim.uri()).await,
            [(row.clone(), Some(line.to_string()))],
            "{name}"
        );
    }
    assert_eq!(
        said("http://127.0.0.1:9").await,
        [(row.clone(), Some(SHIM_UNREACHABLE_LINE.to_string()))],
        "unreachable"
    );
}

/// A proven round takes the words back from the rows still waiting, and the wait resumes.
#[tokio::test]
async fn a_proven_round_takes_the_words_back() {
    let shim = MockServer::start().await;
    for probe in [PROBE, SECOND_PROBE] {
        Mock::given(path("/facts"))
            .and(query_param("id", probe))
            .respond_with(fresh_busy())
            .up_to_n_times(1)
            .mount(&shim)
            .await;
        facts(&shim, probe, fresh_ok()).await;
    }
    facts(&shim, HEARD, fresh_busy()).await;
    let (_dir, holds, rig) = rig_over(&shim.uri());
    let said: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let seen = said.clone();
    rig.samples
        .on_shim_note(Arc::new(move |_: &HeldAcquisition, note: Option<&str>| {
            seen.lock().push(note.map(str::to_string));
        }));
    let key = shim_hold(&holds, "song", "anna", HEARD);
    rig.samples.wait_for_shim(&key, "anna", HEARD);

    one_round(&rig.samples).await;
    one_round(&rig.samples).await;

    assert_eq!(*said.lock(), [Some(SHIM_BUSY_LINE.to_string()), None]);
}

/// Waits until the re-check loop has made `looks` looks.
async fn looked(rig: &Rig, looks: u64) {
    let mut seen = rig.samples.looks.subscribe();
    tokio::time::timeout(Duration::from_secs(20), seen.wait_for(|made| *made >= looks))
        .await
        .expect("the loop looked")
        .expect("the samples live");
}

/// With waits left and no play, heart or restart, the loop's look runs a round on its own timer;
/// fifty answers of the shim start none.
#[tokio::test]
async fn the_loop_runs_a_round_with_no_event_and_fifty_answers_start_none() {
    let shim = MockServer::start().await;
    facts(&shim, PROBE, fresh_ok()).await;
    facts(&shim, HEARD, fresh_busy()).await;
    let (_dir, holds, rig) = rig_over(&shim.uri());
    rig.samples.set_recheck(Some(Duration::from_millis(10)));
    let key = shim_hold(&holds, "song", "anna", HEARD);
    rig.samples.wait_for_shim(&key, "anna", HEARD);

    for _ in 0..50 {
        assert!(matches!(rig.youtube.facts_fresh(PROBE).await, Lookup::Found(_)));
    }
    rig.samples.rounds_settled().await;
    let asked_now = asked(&shim, "/facts").await;
    assert_eq!(asked_now.len(), 50, "{asked_now:?}");
    assert!(asked_now.iter().all(|video| video == PROBE), "no round ran");

    let stop = CancellationToken::new();
    let looped = tokio::spawn(HeardSamples::recheck_loop(
        Arc::downgrade(&rig.samples),
        stop.clone(),
    ));
    assert!(
        asked_for(&shim, "/facts", HEARD).await,
        "the loop's look ran a round"
    );
    stop.cancel();
    looped.await.expect("no panic").expect("ok");
}

/// The loop lives as long as the server: a look with nothing waiting does nothing, and a wait
/// filed afterwards with no event is asked at the next look.
#[tokio::test]
async fn the_loop_outlives_an_empty_queue() {
    let shim = MockServer::start().await;
    facts(&shim, PROBE, fresh_ok()).await;
    facts(&shim, HEARD, fresh_busy()).await;
    let (_dir, holds, rig) = rig_over(&shim.uri());
    rig.samples.set_recheck(Some(Duration::from_millis(5)));
    let stop = CancellationToken::new();
    let looped = tokio::spawn(HeardSamples::recheck_loop(
        Arc::downgrade(&rig.samples),
        stop.clone(),
    ));

    looked(&rig, 3).await;
    rig.samples.rounds_settled().await;
    assert!(asked(&shim, "/facts").await.is_empty(), "nothing waited");
    let key = shim_hold(&holds, "song", "anna", HEARD);
    rig.samples.wait_for_shim(&key, "anna", HEARD);

    assert!(asked_for(&shim, "/facts", HEARD).await, "asked at a later look");
    stop.cancel();
    looped.await.expect("no panic").expect("ok");
}

/// A busy imitation with no play runs again once the loop finds the shim answering.
#[tokio::test]
async fn a_busy_imitation_runs_again_when_the_loop_finds_the_shim_answering() {
    let shim = MockServer::start().await;
    facts(&shim, PROBE, fresh_ok()).await;
    facts(&shim, SECOND_PROBE, fresh_ok()).await;
    let (_dir, holds, rig) = rig_over(&shim.uri());
    let busy = busy_hold(&holds, "help");
    rig.samples.imitation_filed(&busy);
    rig.samples.set_recheck(Some(Duration::from_millis(10)));
    assert!(rig.resumed.lock().is_empty(), "no play, no event");
    let stop = CancellationToken::new();
    let looped = tokio::spawn(HeardSamples::recheck_loop(
        Arc::downgrade(&rig.samples),
        stop.clone(),
    ));

    until(|| rig.resumed.lock().contains(&busy.key())).await;
    assert!(
        asked_for(&shim, "/facts", PROBE).await,
        "its round proved the shim"
    );
    stop.cancel();
    looped.await.expect("no panic").expect("ok");
}

/// The loop looks only while a shim address is set and something waits, stops on its token, and
/// ends when the samples are gone.
#[tokio::test]
async fn the_loop_needs_an_address_and_a_wait_and_stops_on_cancel_or_with_the_samples() {
    let (_dir, holds, unset) = rig_over("");
    let key = shim_hold(&holds, "song", "anna", HEARD);
    unset.samples.wait_for_shim(&key, "anna", HEARD);
    assert!(!unset.samples.rechecks_due(), "no address, no look");
    let (_dir2, holds2, set) = rig_over("http://127.0.0.1:9");
    assert!(!set.samples.rechecks_due(), "nothing waits");
    let key = shim_hold(&holds2, "song", "anna", HEARD);
    set.samples.wait_for_shim(&key, "anna", HEARD);
    assert!(set.samples.rechecks_due());

    set.samples.set_recheck(Some(Duration::from_millis(10)));
    let stop = CancellationToken::new();
    let looped = tokio::spawn(HeardSamples::recheck_loop(
        Arc::downgrade(&set.samples),
        stop.clone(),
    ));
    looked(&set, 2).await;
    assert!(!looped.is_finished());
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(5), looped)
        .await
        .expect("it stopped on its token")
        .expect("no panic")
        .expect("ok");

    unset.samples.set_recheck(Some(Duration::from_millis(10)));
    let looped = tokio::spawn(HeardSamples::recheck_loop(
        Arc::downgrade(&unset.samples),
        CancellationToken::new(),
    ));
    drop(unset);
    tokio::time::timeout(Duration::from_secs(5), looped)
        .await
        .expect("it ended with the samples")
        .expect("no panic")
        .expect("ok");
}
