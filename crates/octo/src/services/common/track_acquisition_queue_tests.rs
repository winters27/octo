//! The star queue's turns per person, and whose library a request is for.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use octo_core::fingerprint::heart_gate::{AcquisitionOrigin, ExpectedSeconds, HeartGate};
use octo_core::settings::DownloadSource;
use tokio_util::sync::CancellationToken;

use super::*;

fn star(queue: &TrackAcquisitionQueue, id: &str, user: &str) -> Completion {
    queue.enqueue(
        "deezer",
        id,
        true,
        false,
        true,
        None,
        true,
        Some(user),
        false,
        None,
    )
}

async fn order(queue: &TrackAcquisitionQueue, count: usize) -> Vec<String> {
    let token = CancellationToken::new();
    let mut taken = Vec::new();
    for _ in 0..count {
        let request = queue.dequeue(&token).await.expect("a request");
        taken.push(request.external_id.clone());
    }
    taken
}

/// A queue whose stars take turns per person, as while Family is on.
fn fair_queue() -> TrackAcquisitionQueue {
    TrackAcquisitionQueue::new().with_fair_turns(Arc::new(|| true))
}

#[tokio::test]
async fn one_member_cannot_starve_another() {
    let queue = fair_queue();
    for n in 1..=5 {
        star(&queue, &format!("a{n}"), "alex");
    }
    star(&queue, "s1", "sam");
    star(&queue, "w1", "Winters");
    assert_eq!(order(&queue, 7).await, ["a1", "s1", "w1", "a2", "a3", "a4", "a5"]);
}

#[tokio::test]
async fn single_requester_order_unchanged() {
    let queue = TrackAcquisitionQueue::new();
    for n in 1..=5 {
        star(&queue, &format!("a{n}"), "alex");
    }
    assert_eq!(order(&queue, 5).await, ["a1", "a2", "a3", "a4", "a5"]);

    // Nobody named is one person too.
    let unnamed = TrackAcquisitionQueue::new();
    for n in 1..=3 {
        unnamed.enqueue(
            "deezer",
            &format!("n{n}"),
            true,
            false,
            true,
            None,
            true,
            None,
            false,
            None,
        );
    }
    assert_eq!(order(&unnamed, 3).await, ["n1", "n2", "n3"]);
}

#[tokio::test]
async fn plays_go_before_stars_up_to_play_streak_max() {
    let mut app_settings = octo_core::settings::AppSettings::default();
    app_settings.gate.play_streak_max = 3;
    let settings = Arc::new(octo_core::settings::SettingsStore::for_tests(app_settings));
    let queue = TrackAcquisitionQueue::new().with_settings(settings);

    // 200 released stars waiting in the queue do not delay an incoming play.
    for n in 1..=200 {
        let mut req = AcquisitionRequest::new("deezer", format!("r{n}"), true, false, true, None, true, None);
        req.origin = Some(AcquisitionOrigin::Heart);
        let req = Arc::new(req);
        req.add_requester(Some("sam"));
        req.record_non_play_asker("sam");
        queue.enqueue_reentered_request(req, n);
    }
    queue
        .try_enqueue_play(
            "deezer",
            "play-first",
            DownloadSource::YouTube,
            Some("alex"),
            None,
        )
        .expect("queued");
    let first = queue
        .dequeue(&CancellationToken::new())
        .await
        .expect("first dispatched");
    assert_eq!(
        first.external_id, "play-first",
        "a play jumps ahead of a released star backlog"
    );
    queue.release(&first);

    // Four consecutive plays while stars wait: plays 1..=3 run first, then a star breaks the streak
    // before the fourth play runs.
    let fresh = TrackAcquisitionQueue::new().with_settings(Arc::new(
        octo_core::settings::SettingsStore::for_tests(octo_core::settings::AppSettings::default()),
    ));
    star(&fresh, "s1", "sam");
    star(&fresh, "s2", "alex");
    for n in 1..=4 {
        let _ = fresh.enqueue_as(
            Some(AcquisitionOrigin::Play),
            Vec::new(),
            &AcquisitionTarget::Shared,
            false,
            "deezer",
            &format!("p{n}"),
            false,
            false,
            true,
            Some(DownloadSource::YouTube),
            false,
            Some("alex"),
            false,
            None,
        );
    }
    let seq = order(&fresh, 6).await;
    assert_eq!(seq, ["p1", "p2", "p3", "s1", "p4", "s2"]);
}

#[tokio::test]
async fn a_star_that_arrives_while_the_worker_waits_is_taken() {
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let waiting = {
        let queue = Arc::clone(&queue);
        tokio::spawn(async move { queue.dequeue(&CancellationToken::new()).await })
    };
    tokio::task::yield_now().await;
    star(&queue, "late", "alex");
    let taken = waiting.await.expect("joins").expect("a request");
    assert_eq!(taken.external_id, "late");
}

#[test]
fn members_share_one_download_in_flight() {
    let queue = TrackAcquisitionQueue::new();
    let alex = AcquisitionTarget::Member("alex".into());
    let sam = AcquisitionTarget::Member("sam".into());
    let first = queue.enqueue_for(
        &alex,
        false,
        "deezer",
        "1",
        true,
        false,
        true,
        None,
        true,
        Some("alex"),
        false,
        None,
    );
    let second = queue.enqueue_for(
        &sam,
        false,
        "deezer",
        "1",
        true,
        false,
        true,
        None,
        true,
        Some("sam"),
        false,
        None,
    );
    assert!(Arc::ptr_eq(&first.outcome, &second.outcome), "one job");
    let request = queue.running("deezer:1").expect("in flight");
    assert_eq!(
        request.pool_destination(),
        Some(vec!["alex".to_string(), "sam".to_string()])
    );
    assert_eq!(request.first_requester().as_deref(), Some("alex"));
}

#[test]
fn anyone_who_wants_it_shared_makes_it_shared() {
    let queue = TrackAcquisitionQueue::new();
    let alex = AcquisitionTarget::Member("alex".into());
    queue.enqueue_for(
        &alex,
        false,
        "deezer",
        "1",
        true,
        false,
        true,
        None,
        true,
        Some("alex"),
        false,
        None,
    );
    star(&queue, "1", "winters");
    let request = queue.running("deezer:1").expect("in flight");
    assert!(request.wants_shared());
    assert_eq!(request.pool_destination(), None);
    assert_eq!(request.pool_members(), ["alex"]);
}

#[test]
fn every_request_is_shared_unless_a_member_asks() {
    let request = AcquisitionRequest::new("deezer", "1", true, false, true, None, true, None);
    assert_eq!(request.place(), AcquisitionPlace::default());
    let queue = TrackAcquisitionQueue::new();
    star(&queue, "2", "winters");
    let shared = queue.running("deezer:2").expect("in flight");
    assert_eq!(shared.place().pool_members, None);
}

#[test]
fn a_real_flac_ask_is_its_own_job() {
    let queue = TrackAcquisitionQueue::new();
    let alex = AcquisitionTarget::Member("alex".into());
    let any = star(&queue, "1", "alex");
    let flac = queue.enqueue_for(
        &alex,
        true,
        "deezer",
        "1",
        true,
        false,
        true,
        Some(DownloadSource::Soulseek),
        true,
        Some("alex"),
        false,
        None,
    );
    assert!(!Arc::ptr_eq(&any.outcome, &flac.outcome));
    let request = queue.running("deezer:1:flac").expect("in flight");
    assert!(request.place().flac_only);
}

#[tokio::test]
async fn family_off_stars_keep_arrival_order() {
    let queue = TrackAcquisitionQueue::new();
    for n in 1..=3 {
        star(&queue, &format!("a{n}"), "alice");
    }
    star(&queue, "b1", "bob");
    assert_eq!(order(&queue, 4).await, ["a1", "a2", "a3", "b1"]);
}

#[tokio::test]
async fn turning_family_on_or_off_changes_the_order_of_stars_already_waiting() {
    let fair = Arc::new(AtomicBool::new(false));
    let switch = Arc::clone(&fair);
    let queue = TrackAcquisitionQueue::new().with_fair_turns(Arc::new(move || switch.load(Ordering::SeqCst)));
    for n in 1..=3 {
        star(&queue, &format!("a{n}"), "alice");
    }
    star(&queue, "b1", "bob");
    star(&queue, "a4", "alice");
    assert_eq!(order(&queue, 1).await, ["a1"]);
    fair.store(true, Ordering::SeqCst);
    assert_eq!(order(&queue, 2).await, ["a2", "b1"]);
    fair.store(false, Ordering::SeqCst);
    assert_eq!(order(&queue, 2).await, ["a3", "a4"]);
}

#[tokio::test]
async fn stars_lined_up_count_toward_the_bound() {
    let queue = TrackAcquisitionQueue::new();
    let token = CancellationToken::new();
    for n in 0..TrackAcquisitionQueue::STAR_CAPACITY {
        star(&queue, &format!("s{n}"), "alice");
    }
    // One taken: the rest move from the channel into the lines, where they still count.
    let first = queue.dequeue(&token).await.expect("a request");
    queue.release(&first);
    star(&queue, "room-for-one", "bob");
    let over = star(&queue, "one-too-many", "bob");
    assert!(over.is_completed(), "refused at once");
    assert!(
        over.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
            .await
            .is_err()
    );
    let mut taken = 0;
    while let Ok(Some(request)) =
        tokio::time::timeout(std::time::Duration::from_millis(50), queue.dequeue(&token)).await
    {
        assert_ne!(request.external_id, "one-too-many");
        taken += 1;
    }
    assert_eq!(taken, TrackAcquisitionQueue::STAR_CAPACITY);
}

// ---- Joiners with a gate of their own ---------------------------------------------------------

fn gate(user: &str, origin: AcquisitionOrigin) -> HeartGate {
    HeartGate {
        user: user.into(),
        origin,
        r: None,
        heard: None,
        heard_seconds: None,
        expected_seconds: ExpectedSeconds::NotComputed,
        legacy_heard_seconds: None,
        keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
        reading: octo_core::fingerprint::heart_gate::HeardReading::NotHeard,
    }
}

fn heart_as(
    queue: &TrackAcquisitionQueue,
    id: &str,
    user: &str,
    target: AcquisitionTarget,
    gates: Vec<HeartGate>,
) -> Completion {
    queue.enqueue_as(
        Some(AcquisitionOrigin::Heart),
        gates,
        &target,
        false,
        "soulseek",
        id,
        true,
        false,
        true,
        None,
        true,
        Some(user),
        false,
        None,
    )
}

/// The next request the worker would take, or None when none comes within a moment.
async fn next_now(queue: &TrackAcquisitionQueue) -> Option<Arc<AcquisitionRequest>> {
    tokio::time::timeout(
        std::time::Duration::from_millis(50),
        queue.dequeue(&CancellationToken::new()),
    )
    .await
    .ok()
    .flatten()
}

/// A download that carries a sound check belongs to one person: two people's hearts for one song
/// are two requests, each with its own gate and its own library, and the second waits behind the
/// first. Once the first lands, the second runs, carrying the file that landed for its own gate to
/// judge first.
#[tokio::test]
async fn two_peoples_hearts_for_one_song_are_two_requests_the_second_behind_the_first() {
    let queue = TrackAcquisitionQueue::new();
    let alice = heart_as(
        &queue,
        "song",
        "alice",
        AcquisitionTarget::Member("alice".into()),
        vec![gate("alice", AcquisitionOrigin::Heart)],
    );
    let bob = heart_as(
        &queue,
        "song",
        "bob",
        AcquisitionTarget::Member("bob".into()),
        vec![gate("bob", AcquisitionOrigin::Heart)],
    );
    let first = next_now(&queue).await.expect("alice's request");
    let users = |request: &AcquisitionRequest| -> Vec<String> {
        request.gates().into_iter().map(|gate| gate.user).collect()
    };
    assert_eq!(users(&first), ["alice"], "no one else's gate rides on it");
    assert_eq!(first.pool_members(), ["alice"]);
    assert_eq!(first.requested_by(), ["alice"]);
    assert!(next_now(&queue).await.is_none(), "bob's waits behind alice's");
    assert!(queue.is_in_flight("soulseek", "song"));

    queue.release_landed(&first, Some("/pool/song.flac"));
    first.completion.try_set_result("/pool/song.flac");
    assert_eq!(
        alice
            .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
            .await
            .expect("landed"),
        "/pool/song.flac"
    );
    let second = next_now(&queue).await.expect("bob's own request");
    assert_eq!(users(&second), ["bob"]);
    assert_eq!(second.pool_members(), ["bob"]);
    assert_eq!(second.requested_by(), ["bob"]);
    assert_eq!(
        second.place().landed,
        ["/pool/song.flac"],
        "its own gate judges it first"
    );
    assert!(!bob.is_completed());
    queue.release(&second);
    assert!(!queue.is_in_flight("soulseek", "song"));
}

/// A request with no gate (the shipped checks) shares the download in flight as it always did,
/// recorded at once; a gated heart of someone else never rides on it, and waits as its own.
#[tokio::test]
async fn requests_with_no_gate_share_and_a_gated_heart_waits_as_its_own() {
    let queue = TrackAcquisitionQueue::new();
    heart_as(
        &queue,
        "song",
        "alice",
        AcquisitionTarget::Member("alice".into()),
        Vec::new(),
    );
    heart_as(
        &queue,
        "song",
        "bob",
        AcquisitionTarget::Member("bob".into()),
        Vec::new(),
    );
    heart_as(
        &queue,
        "song",
        "carol",
        AcquisitionTarget::Member("carol".into()),
        vec![gate("carol", AcquisitionOrigin::Heart)],
    );
    let request = next_now(&queue).await.expect("a request");
    assert_eq!(request.pool_members(), ["alice", "bob"]);
    assert!(request.gates().is_empty(), "carol's gate is on her own request");
    request.settle_joiners();
    assert_eq!(request.requested_by(), ["alice", "bob"]);
    queue.release(&request);
    let carols = next_now(&queue).await.expect("carol's own request");
    assert_eq!(carols.pool_members(), ["carol"]);
    assert_eq!(carols.place().landed, Vec::<String>::new(), "nothing landed");
}

/// The same person's heart joins their own play's download and claims its outcome at once, so a
/// play whose download then fails leaves the row to the heart, whose own chain goes on; someone
/// else's heart never joins it.
#[tokio::test]
async fn a_heart_joining_its_persons_play_claims_its_outcome_at_once() {
    let queue = TrackAcquisitionQueue::new();
    let play = queue
        .try_enqueue_play_for(
            &AcquisitionTarget::Shared,
            "soulseek",
            "song",
            DownloadSource::Soulseek,
            Some("alice"),
            None,
            vec![gate("alice", AcquisitionOrigin::Play)],
            None,
        )
        .expect("queued");
    assert!(!play.heart_joined());
    heart_as(
        &queue,
        "song",
        "bob",
        AcquisitionTarget::Shared,
        vec![gate("bob", AcquisitionOrigin::Heart)],
    );
    assert!(!play.heart_joined(), "bob's heart is his own request");
    heart_as(
        &queue,
        "song",
        "alice",
        AcquisitionTarget::Shared,
        vec![gate("alice", AcquisitionOrigin::Heart)],
    );
    assert!(play.heart_joined(), "the heart owns the outcome from its join");
    assert!(play.notifies_on_failure());
    assert_eq!(play.gates().len(), 2, "her play's gate and her heart's");
}

/// The gates a download started with grow with the same person's hearts that join the request
/// while it runs: the place hands the download a shared view of them.
#[tokio::test]
async fn a_download_sees_the_gates_of_hearts_that_join_after_it_started() {
    let queue = TrackAcquisitionQueue::new();
    heart_as(
        &queue,
        "song",
        "alice",
        AcquisitionTarget::Shared,
        vec![gate("alice", AcquisitionOrigin::Import)],
    );
    let request = queue.dequeue(&CancellationToken::new()).await.expect("a request");
    let place = request.place();
    assert_eq!(place.gates.len(), 1);
    heart_as(
        &queue,
        "song",
        "alice",
        AcquisitionTarget::Shared,
        vec![gate("alice", AcquisitionOrigin::Heart)],
    );
    let origins: Vec<AcquisitionOrigin> = place
        .live_gates
        .current()
        .expect("a request's place")
        .into_iter()
        .map(|gate| gate.origin)
        .collect();
    assert_eq!(origins, [AcquisitionOrigin::Import, AcquisitionOrigin::Heart]);
}

/// A person's keep of a held file, as the hold queues it.
fn keep_as(queue: &TrackAcquisitionQueue, user: &str) -> (Completion, bool) {
    queue.enqueue_keeping(
        AcquisitionOrigin::AlbumHeart,
        vec![gate(user, AcquisitionOrigin::AlbumHeart)],
        vec![format!("/held/{user}.flac")],
        &AcquisitionTarget::Shared,
        "soulseek",
        "song",
        Some(DownloadSource::Soulseek),
        Some(user),
    )
}

/// A keep never shares a download with a request that is not one: a keep for a song with another
/// person's heart queued waits behind it as its own, and never turns that heart into a keep.
#[tokio::test]
async fn a_keep_for_a_song_with_anothers_queued_heart_never_turns_that_heart_into_a_keep() {
    let queue = TrackAcquisitionQueue::new();
    heart_as(
        &queue,
        "song",
        "bob",
        AcquisitionTarget::Shared,
        vec![gate("bob", AcquisitionOrigin::Heart)],
    );
    let (_, joined) = keep_as(&queue, "alice");
    assert!(!joined, "the keep is its own request");
    let heart = next_now(&queue).await.expect("bob's heart");
    let place = heart.place();
    assert!(!place.keep_anyway, "bob's heart is no keep");
    assert!(place.keep_for.is_empty());
    assert!(place.held_files.is_empty(), "the keep's files are its own");
    assert_eq!(place.gates.len(), 1);
    queue.release(&heart);
    let keep = next_now(&queue).await.expect("alice's keep");
    let place = keep.place();
    assert!(place.keep_anyway);
    assert_eq!(place.keep_for, ["alice"]);
    assert_eq!(place.held_files, ["/held/alice.flac"]);
}

/// A heart of another person for a song a keep is running for waits as its own: it never rides on
/// the keep, whose file counts as kept only for its keeper. Another keep of the same person shares
/// it.
#[tokio::test]
async fn a_heart_of_another_person_never_rides_on_a_running_keep() {
    let queue = TrackAcquisitionQueue::new();
    let (keep, _) = keep_as(&queue, "alice");
    let running = next_now(&queue).await.expect("alice's keep");
    let bob = heart_as(
        &queue,
        "song",
        "bob",
        AcquisitionTarget::Shared,
        vec![gate("bob", AcquisitionOrigin::Heart)],
    );
    let users: Vec<String> = running.gates().into_iter().map(|gate| gate.user).collect();
    assert_eq!(users, ["alice"], "bob's gate is not on the keep");
    assert_eq!(running.place().keep_for, ["alice"]);
    let (_, joined) = keep_as(&queue, "ALICE");
    assert!(joined, "her own second keep shares it");
    assert_eq!(running.place().keep_for, ["alice"]);

    queue.release_landed(&running, Some("/music/kept.flac"));
    running.completion.try_set_result("/music/kept.flac");
    assert!(
        keep.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
            .await
            .is_ok()
    );
    assert!(!bob.is_completed(), "bob's heart was never answered by the keep");
    let theirs = next_now(&queue).await.expect("bob's own request");
    assert!(!theirs.place().keep_anyway);
    assert_eq!(theirs.place().landed, ["/music/kept.flac"]);
}

/// An AcoustID answer whose recordings are these (id, title, artist, submissions), every one at
/// the match score.
fn answer_of(recordings: &[(&str, &str, &str, i64)]) -> AcoustIdAnswer {
    let doc = serde_json::json!({"status": "ok", "results": [{
        "id": "fp", "score": 0.97,
        "recordings": recordings.iter().map(|(id, title, artist, sources)| serde_json::json!({
            "id": id, "title": title, "artists": [{"name": artist}], "sources": sources,
        })).collect::<Vec<_>>(),
    }]});
    octo_core::fingerprint::acoust_id_client::parse_answer(&doc)
        .expect("parses")
        .expect("an answer")
}

/// A Wrong song or Wrong version replacement refuses a file whose dominant recording is its
/// original's clear recording or one of that recording's same-note duplicates, and for a Wrong song
/// whose original read ambiguous, any recording of the original's song; any other file stands,
/// whatever else its answer names.
#[test]
fn a_replacement_refuses_its_originals_recording_or_song_again_by_the_dominant_recording() {
    let recordings = SoundDeny::Recordings(HeardRecording {
        ids: vec!["help-2015".into(), "help-2015-again".into()],
        duplicates: vec!["help-2015".into(), "help-2015-again".into()],
        ..Default::default()
    });
    let min = 0.8;
    for dominant in ["help-2015", "HELP-2015-AGAIN"] {
        let file = answer_of(&[
            (dominant, "Help!", "The Beatles", 60),
            ("help-2009", "Help!", "The Beatles", 5),
        ]);
        assert_eq!(
            recordings.refuses(&file, min),
            Some(SAME_RECORDING_AGAIN),
            "{dominant}"
        );
    }
    let other_mix = answer_of(&[
        ("help-2009", "Help!", "The Beatles", 60),
        ("help-2015", "Help!", "The Beatles", 5),
    ]);
    assert_eq!(recordings.refuses(&other_mix, min), None, "another mix stands");
    assert_eq!(
        recordings.refuses(&answer_of(&[]), min),
        None,
        "an unknown file stands"
    );

    let song = SoundDeny::Song {
        recordings: vec!["ys-original".into()],
        song: octo_core::fingerprint::verification::SongName {
            title: "Yellow Submarine".into(),
            artists: vec!["The Beatles".into()],
            ..Default::default()
        },
    };
    let again = answer_of(&[(
        "ys-remaster",
        "Yellow Submarine (Remastered 2009)",
        "The Beatles",
        40,
    )]);
    assert_eq!(song.refuses(&again, min), Some(SAME_SONG_AGAIN));
    let wanted = answer_of(&[("help-2009", "Help!", "The Beatles", 60)]);
    assert_eq!(song.refuses(&wanted, min), None, "the song asked for stands");
}

/// A Wrong song whose original read ambiguous refuses the original's own recording, or one
/// MusicBrainz files under that recording's codes with its note, whatever its names, and a file
/// whose names say it is the original's song; a file whose names are in another script, and so
/// cannot tell, stands.
#[test]
fn wrong_song_refuses_by_the_originals_id() {
    let deny = SoundDeny::Song {
        recordings: vec!["ys-original".into(), "ys-duplicate".into()],
        song: octo_core::fingerprint::verification::SongName {
            title: "Yellow Submarine".into(),
            artists: vec!["The Beatles".into()],
            ..Default::default()
        },
    };
    let min = 0.8;
    let native = |id: &str| answer_of(&[(id, "イエロー・サブマリン", "ビートルズ", 40)]);
    assert_eq!(
        deny.refuses(&native("YS-DUPLICATE"), min),
        Some(SAME_RECORDING_AGAIN)
    );
    assert_eq!(
        deny.refuses(&native("ys-original"), min),
        Some(SAME_RECORDING_AGAIN)
    );
    assert_eq!(
        deny.refuses(&native("ys-japan"), min),
        None,
        "names that cannot tell stand"
    );
    let again = answer_of(&[(
        "ys-remaster",
        "Yellow Submarine (Remastered 2009)",
        "The Beatles",
        40,
    )]);
    assert_eq!(deny.refuses(&again, min), Some(SAME_SONG_AGAIN));
}

// ---- Parking, wake-ticket binding, re-entry, and shutdown -------------------------------------

use std::io;
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::{Condvar, Mutex as StdMutex};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use octo_core::common::Clock;
use octo_core::settings::AppSettings;

use crate::services::common::gate_parked_store::{
    RealStoreIo, RequestWait, StoreIo, StoredAcquisitionTarget,
};
use crate::services::gate::CheckAnswer;
use crate::services::gate::test_kit::{ManualProbeSleeper, TestGate};

async fn wait_for_wait_answer(tg: &TestGate, target: Target) -> crate::services::gate::WaitAnswer {
    let mut u = tg.mint_unlocked();
    match tg
        .gate
        .check_now(&mut u, target, &GateCancel::none())
        .await
        .expect("check finishes")
    {
        CheckAnswer::Wait(wait) => wait,
        other => panic!("expected Wait for {target}, got {other:?}"),
    }
}

fn sample_request_record(
    id: &str,
    person: &str,
    target: StoredAcquisitionTarget,
    targets: Option<Vec<Target>>,
    kept_arrival: u64,
) -> ParkedRequestRecord {
    ParkedRequestRecord {
        provider: "deezer".to_string(),
        external_id: id.to_string(),
        person: person.to_string(),
        origin: AcquisitionOrigin::Heart,
        target,
        flac_only: false,
        targets,
        kept_arrival,
        held_since_utc: Utc::now(),
        lidarr_checked: false,
        wait: RequestWait::Request,
        picked_copy: None,
        gates: Vec::new(),
    }
}

fn armed_star_for_store(
    queue: &TrackAcquisitionQueue,
    store: &GateParkedStore,
    id: &str,
    user: &str,
    target: AcquisitionTarget,
) -> Completion {
    store.arm_request(sample_request_record(
        id,
        user,
        StoredAcquisitionTarget::from(&target),
        None,
        0,
    ));
    queue.enqueue_as(
        Some(AcquisitionOrigin::Heart),
        Vec::new(),
        &target,
        false,
        "deezer",
        id,
        true,
        false,
        true,
        None,
        true,
        Some(user),
        false,
        None,
    )
}

#[tokio::test]
async fn dispatcher_wakes_from_select_when_probe_passes() {
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg.checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);

    let queue = Arc::new(TrackAcquisitionQueue::new().with_gate_parts(tg.parts()));
    let _c = star(&queue, "wake-me", "alice");
    let req = queue.dequeue(&CancellationToken::new()).await.expect("dequeued");

    let wait = wait_for_wait_answer(&tg, Target::MusicRoot).await;
    let res = queue
        .park(
            Arc::clone(&req),
            ParkStage::Start,
            wait.target,
            wait.line,
            wait.ticket,
            false,
            false,
            None,
        )
        .await;
    assert_eq!(
        res,
        ParkResult::Parked {
            released_at_insert: false
        }
    );
    assert_eq!(queue.parked_count(), 1);

    // Park the dispatcher inside `dequeue`'s `tokio::select!`.
    let dequeue_queue = Arc::clone(&queue);
    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let waiting = tokio::spawn(async move { dequeue_queue.dequeue(&cancel_task).await });

    // Wait for the probe loop to enter sleep, flip checker to Pass, and release one probe turn.
    let _ = sleeper.wait_next_sleep().await;
    tg.checker.set_pass(Target::MusicRoot);
    assert!(sleeper.release_one());

    let resumed = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("dispatcher woke promptly")
        .expect("join ok")
        .expect("resumed request");
    assert_eq!(resumed.external_id, "wake-me");
    assert_eq!(queue.parked_count(), 0);

    queue.release(&resumed);
    tg.app_token.cancel();
    tg.wait_loop_idle(Target::MusicRoot).await;
}

#[tokio::test]
async fn six_hundred_parked_fifo_fair_and_waiting_stars_never_wraps() {
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg.checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);

    // First verify 600 parked requests in FIFO mode (family off) come back in exact kept order and
    // leave waiting_stars at 0 without wrapping.
    let fair_flag = Arc::new(AtomicBool::new(false));
    let fair_read = Arc::clone(&fair_flag);
    let queue = Arc::new(
        TrackAcquisitionQueue::new()
            .with_gate_parts(tg.parts())
            .with_fair_turns(Arc::new(move || fair_read.load(Ordering::SeqCst))),
    );

    let cancel = CancellationToken::new();
    let people = ["alice", "bob", "carol"];
    for n in 1..=600usize {
        let user = people[(n - 1) % people.len()];
        let _ = star(&queue, &format!("s{n:04}"), user);
        let req = queue.dequeue(&cancel).await.expect("dequeued");
        let wait = wait_for_wait_answer(&tg, Target::MusicRoot).await;
        let res = queue
            .park(
                req,
                ParkStage::Start,
                wait.target,
                wait.line,
                wait.ticket,
                false,
                false,
                None,
            )
            .await;
        assert_eq!(
            res,
            ParkResult::Parked {
                released_at_insert: false
            }
        );
    }
    assert_eq!(queue.parked_count(), 600);
    assert_eq!(queue.waiting_stars_count(), 0);

    let _ = sleeper.wait_next_sleep().await;
    tg.checker.set_pass(Target::MusicRoot);
    assert!(sleeper.release_one());

    // Wait for all 600 to be dequeued in FIFO order.
    let mut ids = Vec::with_capacity(600);
    for _ in 0..600 {
        let req = tokio::time::timeout(Duration::from_secs(5), queue.dequeue(&cancel))
            .await
            .expect("dispatched")
            .expect("request");
        ids.push(req.external_id.clone());
        queue.release(&req);
    }
    let expected_fifo: Vec<String> = (1..=600).map(|n| format!("s{n:04}")).collect();
    assert_eq!(ids, expected_fifo);
    assert_eq!(queue.waiting_stars_count(), 0);

    // Now verify fair mode round-robins across people on released parked entries.
    tg.checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);
    fair_flag.store(true, Ordering::SeqCst);
    for (id, user) in [
        ("a1", "alice"),
        ("a2", "alice"),
        ("a3", "alice"),
        ("b1", "bob"),
        ("c1", "carol"),
    ] {
        let _ = star(&queue, id, user);
        let req = queue.dequeue(&cancel).await.expect("dequeued");
        let wait = wait_for_wait_answer(&tg, Target::MusicRoot).await;
        let _ = queue
            .park(
                req,
                ParkStage::Start,
                wait.target,
                wait.line,
                wait.ticket,
                false,
                false,
                None,
            )
            .await;
    }
    let _ = sleeper.wait_next_sleep().await;
    tg.checker.set_pass(Target::MusicRoot);
    assert!(sleeper.release_one());

    let mut fair_ids = Vec::new();
    for _ in 0..5 {
        let req = tokio::time::timeout(Duration::from_secs(5), queue.dequeue(&cancel))
            .await
            .expect("dispatched")
            .expect("request");
        fair_ids.push(req.external_id.clone());
        queue.release(&req);
    }
    assert_eq!(fair_ids, ["a1", "b1", "c1", "a2", "a3"]);
    assert_eq!(queue.waiting_stars_count(), 0);

    tg.app_token.cancel();
    tg.wait_loop_idle(Target::MusicRoot).await;
}

#[tokio::test]
async fn lost_wake_between_wait_and_park_releases_immediately() {
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg.checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);

    let queue = Arc::new(TrackAcquisitionQueue::new().with_gate_parts(tg.parts()));
    let _ = star(&queue, "race-song", "alice");
    let req = queue.dequeue(&CancellationToken::new()).await.expect("dequeued");

    // Step 1: check returns Wait(ticket).
    let wait = wait_for_wait_answer(&tg, Target::MusicRoot).await;

    // Step 2: BEFORE queue.park() is called, the target recovers and releases the ticket.
    let _ = sleeper.wait_next_sleep().await;
    tg.checker.set_pass(Target::MusicRoot);
    assert!(sleeper.release_one());
    tg.wait_loop_idle(Target::MusicRoot).await;
    assert!(wait.ticket.is_released());

    // Step 3: queue.park() sees the released ticket, inserts as Released, and notifies dequeue.
    let res = queue
        .park(
            Arc::clone(&req),
            ParkStage::Start,
            wait.target,
            wait.line,
            wait.ticket,
            false,
            false,
            None,
        )
        .await;
    assert_eq!(
        res,
        ParkResult::Parked {
            released_at_insert: true
        }
    );

    let resumed = tokio::time::timeout(Duration::from_secs(2), queue.dequeue(&CancellationToken::new()))
        .await
        .expect("dispatched without further probes")
        .expect("request");
    assert_eq!(resumed.external_id, "race-song");
    assert_eq!(req.completion.level(), CompletionLevel::Running);

    queue.release(&resumed);
    tg.app_token.cancel();
}

struct RecordingReentryRunner {
    queue: Arc<TrackAcquisitionQueue>,
    store: Arc<GateParkedStore>,
    reentered_requests: Mutex<Vec<String>>,
    reentered_settles: Mutex<Vec<String>>,
}

#[async_trait]
impl ReentryRunner for RecordingReentryRunner {
    async fn reenter_request(&self, record: ParkedRequestRecord, _unlocked: Unlocked) {
        self.reentered_requests.lock().push(record.external_id.clone());
        let target = record.target.to_acquisition_target();
        let mut req = AcquisitionRequest::new(
            &record.provider,
            &record.external_id,
            true,
            false,
            true,
            None,
            true,
            None,
        );
        req.origin = Some(record.origin);
        self.queue.enqueue_reentered(
            req,
            record.gates.clone(),
            HeldFiles::default(),
            &target,
            Some(&record.person),
            false,
            record.kept_arrival,
        );
        let _ = self.store.remove_request(
            &record.provider,
            &record.external_id,
            &record.person,
            record.origin,
        );
    }

    async fn reenter_settle(&self, record: ParkedSettleRecord, _unlocked: Unlocked) {
        self.reentered_settles.lock().push(record.external_id.clone());
        let _ = self.store.remove_settle(
            &record.provider,
            &record.external_id,
            &record.person,
            &record.pool_path,
        );
    }
}

#[tokio::test]
async fn shutdown_preserves_parked_records_and_reenters_after_restart() {
    let dir = tempfile::tempdir().expect("config");
    let store_path = dir.path().join("gate-parked.json");
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");

    // Process 1: park a heart request on closed MusicRoot, then shut down.
    {
        let sleeper = Arc::new(ManualProbeSleeper::new());
        let tg = TestGate::with_settings(
            music.path(),
            pool.path(),
            AppSettings::default(),
            Some(Arc::clone(&sleeper)),
        );
        tg.checker
            .set_wait(Target::MusicRoot, "Music folder offline.", false);
        let store = Arc::new(GateParkedStore::new(Some(store_path.clone())));
        let queue = Arc::new(
            TrackAcquisitionQueue::new()
                .with_gate_parts(tg.parts())
                .with_parked_store(Arc::clone(&store)),
        );

        let _ = armed_star_for_store(
            &queue,
            &store,
            "survives-restart",
            "alice",
            AcquisitionTarget::Shared,
        );
        let req = queue.dequeue(&CancellationToken::new()).await.expect("dequeued");
        let wait = wait_for_wait_answer(&tg, Target::MusicRoot).await;
        let res = queue
            .park(
                req,
                ParkStage::Start,
                wait.target,
                wait.line,
                wait.ticket,
                false,
                false,
                None,
            )
            .await;
        assert_eq!(
            res,
            ParkResult::Parked {
                released_at_insert: false
            }
        );

        // Shut down without releasing or clearing the store.
        tg.app_token.cancel();
        tg.wait_loop_idle(Target::MusicRoot).await;
        assert_eq!(store.all_records().len(), 1);
    }

    // Process 2: reopen store from disk, start re-entry while MusicRoot is still down, then open it.
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg.checker.set_wait(Target::MusicRoot, "Still offline.", false);
    let store = Arc::new(GateParkedStore::new(Some(store_path.clone())));
    assert_eq!(store.pending_records().len(), 1);

    let queue = Arc::new(
        TrackAcquisitionQueue::new()
            .with_gate_parts(tg.parts())
            .with_parked_store(Arc::clone(&store)),
    );
    let runner = Arc::new(RecordingReentryRunner {
        queue: Arc::clone(&queue),
        store: Arc::clone(&store),
        reentered_requests: Mutex::new(Vec::new()),
        reentered_settles: Mutex::new(Vec::new()),
    });
    let handles = queue.start_loaded_reentry(Arc::clone(&runner) as Arc<dyn ReentryRunner>);
    assert_eq!(handles.len(), 1);

    let _ = sleeper.wait_next_sleep().await;
    assert!(
        runner.reentered_requests.lock().is_empty(),
        "must not re-enter while target is closed"
    );

    tg.checker.set_pass(Target::MusicRoot);
    assert!(sleeper.release_one());

    for handle in handles {
        let mut u = tg.mint_unlocked();
        handle.wait(&mut u).await.expect("reentry joined");
    }
    assert_eq!(*runner.reentered_requests.lock(), ["survives-restart"]);

    let resumed = tokio::time::timeout(Duration::from_secs(2), queue.dequeue(&CancellationToken::new()))
        .await
        .expect("dispatched")
        .expect("request");
    assert_eq!(resumed.external_id, "survives-restart");
    queue.release(&resumed);

    store.flush_now().await;
    assert!(store.all_records().is_empty());
    tg.app_token.cancel();
    tg.wait_loop_idle(Target::MusicRoot).await;
}

#[tokio::test]
async fn reentry_awaits_root_once_for_six_hundred_records() {
    let dir = tempfile::tempdir().expect("config");
    let store_path = dir.path().join("gate-parked.json");
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");

    // Seed 600 persisted Request records targeting MusicRoot.
    {
        let writer = GateParkedStore::new(Some(store_path.clone()));
        for n in 1..=600u64 {
            writer.upsert_request(sample_request_record(
                &format!("load-{n:04}"),
                "alice",
                StoredAcquisitionTarget::Shared,
                Some(vec![Target::MusicRoot]),
                n,
            ));
        }
        writer.flush_now().await;
    }

    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg.checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);

    let store = Arc::new(GateParkedStore::new(Some(store_path)));
    assert_eq!(store.pending_records().len(), 600);

    let queue = Arc::new(
        TrackAcquisitionQueue::new()
            .with_gate_parts(tg.parts())
            .with_parked_store(Arc::clone(&store)),
    );
    let runner = Arc::new(RecordingReentryRunner {
        queue: Arc::clone(&queue),
        store: Arc::clone(&store),
        reentered_requests: Mutex::new(Vec::new()),
        reentered_settles: Mutex::new(Vec::new()),
    });

    let handles = queue.start_loaded_reentry(Arc::clone(&runner) as Arc<dyn ReentryRunner>);
    assert_eq!(handles.len(), 600);

    // Wait for the single probe loop to park on its sleeper.
    let _ = sleeper.wait_next_sleep().await;
    let checks_while_closed = tg.checker.checks_for(Target::MusicRoot);
    assert!(
        checks_while_closed <= 3,
        "expected coalesced checks for 600 waiting records, got {checks_while_closed}"
    );

    // Open MusicRoot once and verify all 600 re-enter without a burst of 600 checks.
    tg.checker.set_pass(Target::MusicRoot);
    assert!(sleeper.release_one());

    for handle in handles {
        let mut u = tg.mint_unlocked();
        handle.wait(&mut u).await.expect("reentry joined");
    }
    assert_eq!(runner.reentered_requests.lock().len(), 600);
    let checks_after_open = tg.checker.checks_for(Target::MusicRoot);
    assert!(
        checks_after_open <= checks_while_closed + 3,
        "opening should not trigger 600 checks: before={checks_while_closed}, after={checks_after_open}"
    );

    tg.app_token.cancel();
    tg.wait_loop_idle(Target::MusicRoot).await;
}

#[tokio::test]
async fn library_turned_off_releases_music_root_parks_and_keeps_pool_parks() {
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg.checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);
    tg.checker.set_wait(Target::Pool, "Pool folder offline.", false);

    let queue = Arc::new(TrackAcquisitionQueue::new().with_gate_parts(tg.parts()));
    let cancel = CancellationToken::new();

    // Park a shared song on MusicRoot.
    let _ = star(&queue, "music-parked", "alice");
    let music_req = queue.dequeue(&cancel).await.expect("music req");
    let music_wait = wait_for_wait_answer(&tg, Target::MusicRoot).await;
    let _ = queue
        .park(
            Arc::clone(&music_req),
            ParkStage::Start,
            music_wait.target,
            music_wait.line,
            music_wait.ticket,
            false,
            false,
            None,
        )
        .await;

    // Park a member song on Pool.
    let _ = queue.enqueue_for(
        &AcquisitionTarget::Member("bob".into()),
        false,
        "deezer",
        "pool-parked",
        true,
        false,
        true,
        None,
        true,
        Some("bob"),
        false,
        None,
    );
    let pool_req = queue.dequeue(&cancel).await.expect("pool req");
    let pool_wait = wait_for_wait_answer(&tg, Target::Pool).await;
    let _ = queue
        .park(
            Arc::clone(&pool_req),
            ParkStage::Start,
            pool_wait.target,
            pool_wait.line,
            pool_wait.ticket,
            false,
            false,
            None,
        )
        .await;

    assert_eq!(queue.parked_for_target(Target::MusicRoot), 1);
    assert_eq!(queue.parked_for_target(Target::Pool), 1);

    // Turning the library off makes MusicRoot return NoGuard while Pool stays Wait.
    let _ = sleeper.wait_next_sleep().await;
    tg.checker.set_no_guard(Target::MusicRoot);
    let mut u = tg.mint_unlocked();
    let answer = tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check ok");
    assert!(matches!(answer, CheckAnswer::NoGuard(_)));

    // MusicRoot's parked entry wakes and dispatches; Pool's remains parked.
    let dispatched = tokio::time::timeout(Duration::from_secs(2), queue.dequeue(&cancel))
        .await
        .expect("music entry released")
        .expect("request");
    assert_eq!(dispatched.external_id, "music-parked");
    assert_eq!(queue.parked_for_target(Target::MusicRoot), 0);
    assert_eq!(queue.parked_for_target(Target::Pool), 1);

    queue.release(&dispatched);
    tg.app_token.cancel();
    tg.wait_loop_idle(Target::MusicRoot).await;
    tg.wait_loop_idle(Target::Pool).await;
}

#[tokio::test]
async fn follower_park_releases_when_owner_ends_or_re_parks() {
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg.checker.set_wait(Target::Pool, "Pool folder offline.", false);
    tg.checker.set_pass(Target::MusicRoot);

    // Prime gate answers: MusicRoot Open, Pool Closed.
    {
        let mut u = tg.mint_unlocked();
        assert!(matches!(
            tg.gate
                .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
                .await
                .expect("ok"),
            CheckAnswer::Pass(_)
        ));
    }

    let queue = Arc::new(TrackAcquisitionQueue::new().with_gate_parts(tg.parts()));
    let cancel = CancellationToken::new();

    // Member Alice starts running (needs MusicRoot + Pool); Shared Bob waits behind on the same song
    // (needs MusicRoot only, which is Open).
    let _alice_c = heart_as(
        &queue,
        "shared-song",
        "alice",
        AcquisitionTarget::Member("alice".into()),
        vec![gate("alice", AcquisitionOrigin::Heart)],
    );
    let _bob_c = heart_as(
        &queue,
        "shared-song",
        "bob",
        AcquisitionTarget::Shared,
        vec![gate("bob", AcquisitionOrigin::Heart)],
    );

    let alice_req = queue.dequeue(&cancel).await.expect("alice dequeued");
    let pool_wait = wait_for_wait_answer(&tg, Target::Pool).await;

    let dropped_records = Arc::new(AtomicUsize::new(0));
    let drop_counter = Arc::clone(&dropped_records);
    let res = queue
        .park(
            Arc::clone(&alice_req),
            ParkStage::Start,
            pool_wait.target,
            pool_wait.line,
            pool_wait.ticket,
            false,
            true,
            Some(Box::new(move || {
                drop_counter.fetch_add(1, Ordering::SeqCst);
            })),
        )
        .await;
    assert_eq!(
        res,
        ParkResult::Parked {
            released_at_insert: false
        }
    );

    // Because MusicRoot reads Open while Alice is parked on Pool, Bob is promoted to run now!
    let bob_req = tokio::time::timeout(Duration::from_secs(2), queue.dequeue(&cancel))
        .await
        .expect("bob promoted")
        .expect("bob request");
    assert_eq!(bob_req.first_requester().as_deref(), Some("bob"));
    assert_eq!(queue.parked_for_target(Target::Pool), 1);

    // While Alice stays parked owning the record, if Alice leaves, her drop-record cleanup runs
    // and wakes any follower waiting on the record; Bob continues unaffected.
    queue.leave_and_drop("soulseek", "shared-song", "alice");
    assert_eq!(dropped_records.load(Ordering::SeqCst), 1);
    assert_eq!(queue.parked_count(), 0);
    assert!(alice_req.completion.is_completed());
    let err = alice_req
        .completion
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect_err("taken back");
    assert!(err.downcast_ref::<QueueTakenBack>().is_some());

    // Verify a follower parked on an already-released ticket enters Released with 0 probe sleeps.
    tg.checker.set_wait(Target::MusicRoot, "Music offline.", false);
    let _ = star(&queue, "follower-only", "carol");
    let carol_req = queue.dequeue(&cancel).await.expect("carol");
    let wait = wait_for_wait_answer(&tg, Target::MusicRoot).await;
    let _ = sleeper.wait_next_sleep().await;
    tg.checker.set_pass(Target::MusicRoot);
    assert!(sleeper.release_one());
    tg.wait_loop_idle(Target::MusicRoot).await;
    let sleeps_before = sleeper.recorded_sleeps().len();

    let follow_res = queue
        .park(
            Arc::clone(&carol_req),
            ParkStage::Start,
            Target::MusicRoot,
            "Waiting for record owner.".to_string(),
            wait.ticket,
            true,
            false,
            None,
        )
        .await;
    assert_eq!(
        follow_res,
        ParkResult::Parked {
            released_at_insert: true
        }
    );
    assert_eq!(
        sleeper.recorded_sleeps().len(),
        sleeps_before,
        "already-released follower ticket wakes with zero extra probes"
    );

    let carol_resumed = tokio::time::timeout(Duration::from_secs(2), queue.dequeue(&cancel))
        .await
        .expect("carol resumed")
        .expect("carol");
    assert_eq!(carol_resumed.external_id, "follower-only");

    queue.release(&bob_req);
    queue.release(&carol_resumed);
    tg.app_token.cancel();
    tg.wait_loop_idle(Target::MusicRoot).await;
    tg.wait_loop_idle(Target::Pool).await;
}

#[tokio::test]
async fn shutdown_releases_tickets_without_dispatching_and_preserves_store() {
    let dir = tempfile::tempdir().expect("config");
    let store_path = dir.path().join("gate-parked.json");
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg.checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);

    let store = Arc::new(GateParkedStore::new(Some(store_path.clone())));
    let queue = Arc::new(
        TrackAcquisitionQueue::new()
            .with_gate_parts(tg.parts())
            .with_parked_store(Arc::clone(&store)),
    );

    let _ = armed_star_for_store(
        &queue,
        &store,
        "never-dispatch-on-shutdown",
        "alice",
        AcquisitionTarget::Shared,
    );
    let req = queue.dequeue(&CancellationToken::new()).await.expect("dequeued");
    let wait = wait_for_wait_answer(&tg, Target::MusicRoot).await;
    let _ = queue
        .park(
            req,
            ParkStage::Start,
            wait.target,
            wait.line,
            wait.ticket,
            false,
            false,
            None,
        )
        .await;
    assert_eq!(store.all_records().len(), 1);

    // Park the dispatcher in dequeue, then cancel app_token (which releases all tickets AND trips
    // the biased shutdown branch of dequeue).
    let q_clone = Arc::clone(&queue);
    let worker_cancel = CancellationToken::new();
    let worker_cancel_task = worker_cancel.clone();
    let dispatcher = tokio::spawn(async move { q_clone.dequeue(&worker_cancel_task).await });
    tokio::task::yield_now().await;

    tg.app_token.cancel();
    tg.wait_loop_idle(Target::MusicRoot).await;

    let result = tokio::time::timeout(Duration::from_secs(2), dispatcher)
        .await
        .expect("dispatcher exited on app_token")
        .expect("join ok");
    assert!(
        result.is_none(),
        "biased shutdown branch must return None without dispatching a released entry"
    );

    // Even a subsequent dequeue call sees app_token cancelled and returns None immediately.
    assert!(queue.dequeue(&worker_cancel).await.is_none());

    // The persisted record remains intact on disk for the next startup.
    let reopened = GateParkedStore::new(Some(store_path));
    assert_eq!(reopened.pending_records().len(), 1);
}

struct HoldingStoreIo {
    inner: RealStoreIo,
    hold_next: AtomicBool,
    entered: octo_gate_ticket::RootSend<bool>,
    gate: Arc<(StdMutex<bool>, Condvar)>,
}

impl HoldingStoreIo {
    fn new() -> (Arc<Self>, octo_gate_ticket::RootSignal<bool>) {
        let (entered, entered_sig) = root_channel(false);
        let io = Arc::new(Self {
            inner: RealStoreIo,
            hold_next: AtomicBool::new(true),
            entered,
            gate: Arc::new((StdMutex::new(false), Condvar::new())),
        });
        (io, entered_sig)
    }

    fn release_write(&self) {
        let (lock, cvar) = &*self.gate;
        let mut go = lock.lock().expect("lock");
        *go = true;
        cvar.notify_all();
    }
}

impl StoreIo for HoldingStoreIo {
    fn read_text(&self, path: &Path) -> io::Result<Option<String>> {
        self.inner.read_text(path)
    }

    fn write_atomic(&self, path: &Path, contents: &str) -> io::Result<()> {
        if self.hold_next.swap(false, Ordering::SeqCst) {
            self.entered.send_replace(true);
            let (lock, cvar) = &*self.gate;
            let mut go = lock.lock().expect("lock");
            while !*go {
                go = cvar.wait(go).expect("condvar wait");
            }
        }
        self.inner.write_atomic(path, contents)
    }

    fn copy_aside(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.copy_aside(from, to)
    }

    fn list_bad_copies(&self, path: &Path) -> Vec<String> {
        self.inner.list_bad_copies(path)
    }
}

#[tokio::test]
async fn release_racing_park_write_inserts_released_and_dispatches_once() {
    let dir = tempfile::tempdir().expect("config");
    let store_path = dir.path().join("gate-parked.json");
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg.checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);

    let (holding_io, entered_sig) = HoldingStoreIo::new();
    let store = Arc::new(GateParkedStore::with_io(
        Some(store_path),
        Arc::clone(&holding_io) as Arc<dyn StoreIo>,
    ));
    let queue = Arc::new(
        TrackAcquisitionQueue::new()
            .with_gate_parts(tg.parts())
            .with_parked_store(Arc::clone(&store)),
    );

    let _ = armed_star_for_store(
        &queue,
        &store,
        "write-race-song",
        "alice",
        AcquisitionTarget::Shared,
    );
    let req = queue.dequeue(&CancellationToken::new()).await.expect("dequeued");
    let wait = wait_for_wait_answer(&tg, Target::MusicRoot).await;

    // Start queue.park() on a task; it will block inside HoldingStoreIo::write_atomic.
    let q_park = Arc::clone(&queue);
    let r_park = Arc::clone(&req);
    let park_task = tokio::spawn(async move {
        q_park
            .park(
                r_park,
                ParkStage::Start,
                wait.target,
                wait.line,
                wait.ticket,
                false,
                false,
                None,
            )
            .await
    });

    // Wait until the store write is actually in flight.
    let mut u = tg.mint_unlocked();
    let entered = entered_sig
        .wait_for(&mut u, |v| *v)
        .await
        .expect("entered signal");
    assert!(entered);

    // While the write is held, the probe passes and releases the wake ticket!
    let _ = sleeper.wait_next_sleep().await;
    tg.checker.set_pass(Target::MusicRoot);
    assert!(sleeper.release_one());
    tg.wait_loop_idle(Target::MusicRoot).await;
    let checks_after_edge = tg.checker.checks_for(Target::MusicRoot);

    // Let the held write finish.
    holding_io.release_write();
    let park_res = park_task.await.expect("park joined");
    assert_eq!(
        park_res,
        ParkResult::Parked {
            released_at_insert: true
        }
    );

    // Dispatches exactly once with zero further probes.
    let resumed = tokio::time::timeout(Duration::from_secs(2), queue.dequeue(&CancellationToken::new()))
        .await
        .expect("dispatched")
        .expect("request");
    assert_eq!(resumed.external_id, "write-race-song");
    assert_eq!(tg.checker.checks_for(Target::MusicRoot), checks_after_edge);

    // Release the claim and confirm nothing else is left in the parked list.
    queue.release(&resumed);
    assert_eq!(queue.parked_count(), 0);
    assert!(next_now(&queue).await.is_none());

    tg.app_token.cancel();
}

#[tokio::test]
async fn six_hundred_loaded_records_per_target_noguard_and_star_bound() {
    let dir = tempfile::tempdir().expect("config");
    let store_path = dir.path().join("gate-parked.json");
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");

    // 300 records needing {MusicRoot, Pool} and 300 needing {MusicRoot} only.
    {
        let writer = GateParkedStore::new(Some(store_path.clone()));
        for n in 1..=300u64 {
            writer.upsert_request(sample_request_record(
                &format!("both-{n:03}"),
                "bob",
                StoredAcquisitionTarget::Member("bob".into()),
                Some(vec![Target::MusicRoot, Target::Pool]),
                n,
            ));
        }
        for n in 1..=300u64 {
            writer.upsert_request(sample_request_record(
                &format!("music-{n:03}"),
                "alice",
                StoredAcquisitionTarget::Shared,
                Some(vec![Target::MusicRoot]),
                300 + n,
            ));
        }
        writer.flush_now().await;
    }

    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    // MusicRoot is Open (NoGuard when library is off) while Pool is Closed.
    tg.checker.set_no_guard(Target::MusicRoot);
    tg.checker.set_wait(Target::Pool, "Pool folder offline.", false);

    let store = Arc::new(GateParkedStore::new(Some(store_path)));
    let queue = Arc::new(
        TrackAcquisitionQueue::new()
            .with_gate_parts(tg.parts())
            .with_parked_store(Arc::clone(&store)),
    );

    // Fill the fresh bounded star channel to STAR_CAPACITY (512) BEFORE re-entering 600 loaded
    // records. Re-entry bypasses STAR_CAPACITY so 0 loaded records fail with queue_full.
    for n in 0..TrackAcquisitionQueue::STAR_CAPACITY {
        let c = star(&queue, &format!("fresh-{n:04}"), "carol");
        assert!(!c.is_completed(), "fresh star {n} accepted");
    }
    assert_eq!(queue.waiting_stars_count(), TrackAcquisitionQueue::STAR_CAPACITY);

    let runner = Arc::new(RecordingReentryRunner {
        queue: Arc::clone(&queue),
        store: Arc::clone(&store),
        reentered_requests: Mutex::new(Vec::new()),
        reentered_settles: Mutex::new(Vec::new()),
    });
    let handles = queue.start_loaded_reentry(Arc::clone(&runner) as Arc<dyn ReentryRunner>);
    assert_eq!(handles.len(), 600);

    // Wait for the Pool probe loop to park; by then all 300 MusicRoot-only records have passed
    // NoGuard and re-entered, while all 300 {MusicRoot, Pool} records stay blocked on Pool.
    let _ = sleeper.wait_next_sleep().await;
    for _ in 0..64 {
        if runner.reentered_requests.lock().len() == 300 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        runner.reentered_requests.lock().len(),
        300,
        "only the 300 MusicRoot-only records re-entered while Pool is closed"
    );
    assert_eq!(
        queue.waiting_stars_count(),
        TrackAcquisitionQueue::STAR_CAPACITY,
        "re-entered records never increment waiting_stars"
    );

    // Now open Pool; the remaining 300 {MusicRoot, Pool} records re-enter too.
    tg.checker.set_pass(Target::Pool);
    assert!(sleeper.release_one());
    for handle in handles {
        let mut u = tg.mint_unlocked();
        handle.wait(&mut u).await.expect("reentry joined");
    }
    assert_eq!(runner.reentered_requests.lock().len(), 600);
    assert_eq!(queue.waiting_stars_count(), TrackAcquisitionQueue::STAR_CAPACITY);

    // Drain all 600 re-entered + 512 fresh stars = 1112 requests cleanly.
    let cancel = CancellationToken::new();
    let mut total = 0usize;
    for _ in 0..(600 + TrackAcquisitionQueue::STAR_CAPACITY) {
        let req = tokio::time::timeout(Duration::from_secs(5), queue.dequeue(&cancel))
            .await
            .expect("dispatched")
            .expect("request");
        queue.release(&req);
        total += 1;
    }
    assert_eq!(total, 600 + TrackAcquisitionQueue::STAR_CAPACITY);
    assert_eq!(queue.waiting_stars_count(), 0);

    tg.app_token.cancel();
    tg.wait_loop_idle(Target::MusicRoot).await;
    tg.wait_loop_idle(Target::Pool).await;
}

#[tokio::test]
async fn unheart_between_wait_and_park_insert_ends_taken_back() {
    let dir = tempfile::tempdir().expect("config");
    let store_path = dir.path().join("gate-parked.json");
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg.checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);

    let store = Arc::new(GateParkedStore::new(Some(store_path)));
    let queue = Arc::new(
        TrackAcquisitionQueue::new()
            .with_gate_parts(tg.parts())
            .with_parked_store(Arc::clone(&store)),
    );
    let cancel = CancellationToken::new();

    // Case A: sole asker unhearts while running, between Wait(ticket) and queue.park().
    let completion = armed_star_for_store(
        &queue,
        &store,
        "unheart-mid-park",
        "alice",
        AcquisitionTarget::Shared,
    );
    let req = queue.dequeue(&cancel).await.expect("dequeued");
    let taken_back_sig = req.taken_back_signal();
    let wait = wait_for_wait_answer(&tg, Target::MusicRoot).await;

    // Alice unhearts while the request is still marked running.
    queue.leave_and_drop("deezer", "unheart-mid-park", "alice");
    assert!(taken_back_sig.current(), "taken_back fired for last asker");

    let res = queue
        .park(
            Arc::clone(&req),
            ParkStage::Start,
            wait.target,
            wait.line,
            wait.ticket,
            false,
            false,
            None,
        )
        .await;
    assert_eq!(res, ParkResult::TakenBack);
    assert_eq!(queue.parked_count(), 0);
    assert!(!queue.is_in_flight("deezer", "unheart-mid-park"));

    let mut u = tg.mint_unlocked();
    let err = completion.wait_unlocked(&mut u).await.expect_err("taken back");
    assert!(err.downcast_ref::<QueueTakenBack>().is_some());
    assert!(store.all_records().is_empty());

    // Case B: a play joined by a heart parks, then the heart unhearts leaving only the play ->
    // dropped with QueueGateClosed (plays never sit parked alone).
    let play_comp = queue.enqueue(
        "deezer",
        "play-plus-heart",
        false,
        false,
        true,
        Some(DownloadSource::Soulseek),
        false,
        Some("bob"),
        false,
        None,
    );
    let heart_join = star(&queue, "play-plus-heart", "alice");
    assert!(play_comp.same_as(&heart_join));
    let joined = queue.dequeue(&cancel).await.expect("dequeued");
    assert!(joined.completion.same_as(&play_comp));
    let level_sig = joined.completion.level_signal();
    let parked_sig = joined.completion.parked_signal();

    let wait2 = wait_for_wait_answer(&tg, Target::MusicRoot).await;
    let res2 = queue
        .park(
            Arc::clone(&joined),
            ParkStage::Start,
            wait2.target,
            wait2.line,
            wait2.ticket,
            false,
            false,
            None,
        )
        .await;
    assert_eq!(
        res2,
        ParkResult::Parked {
            released_at_insert: false
        }
    );
    assert_eq!(
        level_sig.current(),
        CompletionLevel::Parked {
            target: Target::MusicRoot
        }
    );
    assert_eq!(parked_sig.current(), Some(Target::MusicRoot));

    // Alice (the sole non-play asker) leaves while parked; Bob's play gets QueueGateClosed.
    queue.leave_and_drop("deezer", "play-plus-heart", "alice");
    assert_eq!(queue.parked_count(), 0);
    let closed_err = joined
        .completion
        .wait_unlocked(&mut u)
        .await
        .expect_err("play-only closed");
    let gate_closed = closed_err
        .downcast_ref::<QueueGateClosed>()
        .expect("QueueGateClosed");
    assert_eq!(gate_closed.target, Target::MusicRoot);

    tg.app_token.cancel();
    tg.wait_loop_idle(Target::MusicRoot).await;
}

#[tokio::test]
async fn reentry_keeps_arrival_order_and_seeds_fresh_counter_above_max() {
    let dir = tempfile::tempdir().expect("config");
    let store_path = dir.path().join("gate-parked.json");
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");

    // Persist two loaded records with kept_arrival 7 and 9 (written out of order to verify sort).
    {
        let writer = GateParkedStore::new(Some(store_path.clone()));
        writer.upsert_request(sample_request_record(
            "kept-9",
            "alice",
            StoredAcquisitionTarget::Shared,
            Some(vec![Target::MusicRoot]),
            9,
        ));
        writer.upsert_request(sample_request_record(
            "kept-7",
            "alice",
            StoredAcquisitionTarget::Shared,
            Some(vec![Target::MusicRoot]),
            7,
        ));
        writer.flush_now().await;
    }

    let tg = TestGate::new(music.path(), pool.path());
    tg.checker.set_pass(Target::MusicRoot);
    let store = Arc::new(GateParkedStore::new(Some(store_path)));
    let queue = Arc::new(
        TrackAcquisitionQueue::new()
            .with_gate_parts(tg.parts())
            .with_parked_store(Arc::clone(&store)),
    );
    queue.prepare_startup_parked();

    // Enqueue a fresh star BEFORE re-entry runs: its arrival number must be >= 10.
    let _fresh = star(&queue, "fresh-after-restart", "alice");

    let runner = Arc::new(RecordingReentryRunner {
        queue: Arc::clone(&queue),
        store: Arc::clone(&store),
        reentered_requests: Mutex::new(Vec::new()),
        reentered_settles: Mutex::new(Vec::new()),
    });
    let handles = queue.start_loaded_reentry(Arc::clone(&runner) as Arc<dyn ReentryRunner>);
    for handle in handles {
        let mut u = tg.mint_unlocked();
        handle.wait(&mut u).await.expect("reentry joined");
    }

    let cancel = CancellationToken::new();
    let r1 = queue.dequeue(&cancel).await.expect("first");
    let r2 = queue.dequeue(&cancel).await.expect("second");
    let r3 = queue.dequeue(&cancel).await.expect("third");
    assert_eq!(r1.external_id, "kept-7");
    assert_eq!(r1.arrival_number(), 7);
    assert_eq!(r2.external_id, "kept-9");
    assert_eq!(r2.arrival_number(), 9);
    assert_eq!(r3.external_id, "fresh-after-restart");
    assert!(
        r3.arrival_number() >= 10,
        "fresh arrival {} must exceed highest loaded kept arrival 9",
        r3.arrival_number()
    );

    queue.release(&r1);
    queue.release(&r2);
    queue.release(&r3);
    tg.app_token.cancel();
}

#[tokio::test]
async fn is_idle_excludes_parked_requests_and_find_songs_pick_survives_park() {
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg.checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);

    // Moving clock for DownloadPicks so we can jump past DownloadPicks::KEEP (2h) while parked.
    let now = Arc::new(Mutex::new(Utc::now()));
    let clock_now = Arc::clone(&now);
    let picks = Arc::new(DownloadPicks::new(Clock::new(move || *clock_now.lock())));
    let picked = Arc::new(PickedCopy {
        source: SOULSEEK_SOURCE.to_string(),
        peer: Some("peer-1".to_string()),
        file: Some("/music/picked.flac".to_string()),
        size: 12_345_678,
        ..Default::default()
    });
    picks.pin("picked-song", Arc::clone(&picked));

    let queue = Arc::new(
        TrackAcquisitionQueue::new()
            .with_gate_parts(tg.parts())
            .with_picks(Arc::clone(&picks)),
    );
    let cancel = CancellationToken::new();

    // Queue a SongFinderPick for alice; queue is not idle while queued.
    let _c = queue.enqueue_as(
        Some(AcquisitionOrigin::SongFinderPick),
        Vec::new(),
        &AcquisitionTarget::Shared,
        false,
        "deezer",
        "picked-song",
        true,
        false,
        true,
        None,
        true,
        Some("alice"),
        false,
        None,
    );
    assert!(!queue.is_idle(), "queued request is active");

    // Dequeue captures the Find songs pick onto the request and removes it from DownloadPicks.
    let req = queue.dequeue(&cancel).await.expect("dequeued");
    assert!(!picks.has("picked-song"), "pick taken at dequeue");
    assert!(req.picked_copy_for("alice").is_some());
    assert!(
        req.picked_copy_for("bob").is_none(),
        "another person never takes alice's pick"
    );
    assert!(!queue.is_idle(), "running request is active");

    // Park the request on closed MusicRoot: queue now reports idle even though dedup stays claimed.
    let wait = wait_for_wait_answer(&tg, Target::MusicRoot).await;
    let res = queue
        .park(
            Arc::clone(&req),
            ParkStage::Start,
            wait.target,
            wait.line,
            wait.ticket,
            false,
            false,
            None,
        )
        .await;
    assert_eq!(
        res,
        ParkResult::Parked {
            released_at_insert: false
        }
    );
    assert!(
        queue.is_idle(),
        "parked-only queue must report idle so active-download checks do not treat parked work as running"
    );
    assert!(
        queue.is_in_flight("deezer", "picked-song"),
        "dedup claim stays active while parked"
    );
    assert_eq!(queue.parked_entries().len(), 1);
    assert_eq!(queue.parked_summary().total, 1);

    // Advance clock well past DownloadPicks::KEEP (2h -> 5h) while parked.
    *now.lock() += TimeDelta::hours(5);

    // Release the park and verify the pick is still attached with no expiry.
    let _ = sleeper.wait_next_sleep().await;
    tg.checker.set_pass(Target::MusicRoot);
    assert!(sleeper.release_one());

    let resumed = tokio::time::timeout(Duration::from_secs(2), queue.dequeue(&cancel))
        .await
        .expect("resumed")
        .expect("request");
    assert!(!queue.is_idle(), "resumed request is active again");
    let kept_pick = resumed
        .picked_copy_for("alice")
        .expect("pick survives park past expiry");
    assert_eq!(kept_pick.peer.as_deref(), Some("peer-1"));
    assert_eq!(kept_pick.file.as_deref(), Some("/music/picked.flac"));
    assert!(resumed.picked_copy_for("bob").is_none());

    queue.release(&resumed);
    assert!(queue.is_idle());
    tg.app_token.cancel();
    tg.wait_loop_idle(Target::MusicRoot).await;
}

/// Coalesced requests merge `HeldProgress` handles rather than overwriting them, so refusal counts
/// and `mornye_refused` fan out to every participating chain.
#[test]
fn held_progress_merge_fans_out_refusals_and_mornye_flag_to_all_coalesced_chains() {
    let chain_a = HeldProgress::new(1, false);
    let chain_b = HeldProgress::new(0, false);

    let req = AcquisitionRequest::new("soulseek", "track-1", true, false, true, None, false, None);
    req.add_held(&HeldFiles::of(Vec::new(), Vec::new()).with_context(Vec::new(), 1, false, chain_a.clone()));
    req.add_held(&HeldFiles::of(Vec::new(), Vec::new()).with_context(Vec::new(), 0, false, chain_b.clone()));
    let place = req.place();
    place.held_progress.record_refusals(3);
    place.held_progress.mark_mornye_refused();

    assert_eq!(chain_a.hold_refusals(), 3);
    assert_eq!(chain_b.hold_refusals(), 3);
    assert!(chain_a.mornye_refused());
    assert!(chain_b.mornye_refused());
}
