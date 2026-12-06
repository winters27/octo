//! A download that meets another download of the same song waits for it: a shared walk meeting a
//! member's download gets the shared library the song however that download ends, a waiter is
//! woken by an end that lands while it looks at the record, and a stopped walk stops waiting.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;

use futures::FutureExt;
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use super::family_tests::{
    Family, family_of_one_album, for_members, in_music, walk_shared, worker_over_queue,
};
use super::*;
use crate::services::common::{AcquisitionTarget, TrackAcquisitionQueue};

/// How the member's download that a shared walk meets ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemberEnd {
    Completes,
    Fails,
    IsCanceled,
    Panics,
    IsDropped,
}

/// The member's transfer (the first) lands nothing when `end` fails it and panics when `end`
/// panics; every transfer after it lands a real MP3.
fn lands_after(family: &Family, end: MemberEnd) {
    let incoming = family.world.dir.path().join("incoming");
    let turn = AtomicUsize::new(0);
    family.backend.land(move |_, track_id| {
        let first = turn.fetch_add(1, Ordering::SeqCst) == 0;
        if first && end == MemberEnd::Panics {
            panic!("the member's transfer broke");
        }
        if first && end == MemberEnd::Fails {
            return incoming.join("never-landed.mp3").to_string_lossy().into_owned();
        }
        std::fs::create_dir_all(&incoming).expect("made");
        let landed = incoming.join(format!("{track_id}-{}.mp3", uuid::Uuid::new_v4().simple()));
        std::fs::write(&landed, crate::services::test_support::mp3()).expect("written");
        landed.to_string_lossy().into_owned()
    });
}

/// A shared walk of the album starts while a member's download of its song runs, waits for it,
/// and the member's download then ends as `end` says. The shared library gets the song.
async fn a_shared_walk_meets_a_members_download_that(end: MemberEnd, parallel: bool) {
    let family = Arc::new(family_of_one_album(parallel));
    lands_after(&family, end);
    let mut held = family.backend.hold_next();
    let member_stop = CancellationToken::new();
    let members = family.clone();
    let stop = member_stop.clone();
    let member = tokio::spawn(async move { members.get_until("1", for_members(&["alex"]), &stop).await });
    held.reached().await;
    let mut waits = family.service.waits_on_another.subscribe();
    let before = *waits.borrow_and_update();
    let walking = family.clone();
    let mut walk =
        tokio::spawn(async move { walk_shared(&walking.service, &CancellationToken::new()).await });
    tokio::select! {
        ended = &mut walk => panic!("{end:?}, parallel {parallel}: the walk ended without waiting ({ended:?})"),
        waited = waits.wait_for(|now| *now > before) => {
            waited.expect("the service lives");
        }
    }

    match end {
        MemberEnd::Completes | MemberEnd::Fails | MemberEnd::Panics => held.go(),
        MemberEnd::IsCanceled => member_stop.cancel(),
        MemberEnd::IsDropped => member.abort(),
    }
    let ended = member.await;
    match end {
        MemberEnd::Completes => {
            ended.expect("no panic").expect("landed for the member");
        }
        MemberEnd::Fails | MemberEnd::IsCanceled => {
            ended
                .expect("no panic")
                .expect_err("the member's download failed");
        }
        MemberEnd::Panics => assert!(ended.expect_err("it panicked").is_panic()),
        MemberEnd::IsDropped => assert!(ended.expect_err("dropped").is_cancelled()),
    }

    assert!(
        walk.await.expect("no panic"),
        "{end:?}, parallel {parallel}: the walk got its song"
    );
    assert!(
        in_music(&family, "mp3"),
        "{end:?}, parallel {parallel}: the shared library has no song 1"
    );
    let transfers = if end == MemberEnd::Completes { 1 } else { 2 };
    assert_eq!(
        family.backend.transfers(),
        transfers,
        "{end:?}, parallel {parallel}: a member's copy moves; else the walk fetches its own"
    );
}

/// A walk for the shared library that meets a member's running download of one of its songs waits
/// for it and leaves the shared library with the song too, one download at a time or several.
#[tokio::test]
async fn a_shared_walk_that_meets_a_members_running_download_gets_the_song_too() {
    for parallel in [false, true] {
        a_shared_walk_meets_a_members_download_that(MemberEnd::Completes, parallel).await;
    }
}

#[tokio::test]
async fn a_shared_walk_that_meets_a_members_download_that_fails_gets_the_song() {
    for parallel in [false, true] {
        a_shared_walk_meets_a_members_download_that(MemberEnd::Fails, parallel).await;
    }
}

#[tokio::test]
async fn a_shared_walk_that_meets_a_members_download_that_is_canceled_gets_the_song() {
    for parallel in [false, true] {
        a_shared_walk_meets_a_members_download_that(MemberEnd::IsCanceled, parallel).await;
    }
}

#[tokio::test]
async fn a_shared_walk_that_meets_a_members_download_that_panics_gets_the_song() {
    for parallel in [false, true] {
        a_shared_walk_meets_a_members_download_that(MemberEnd::Panics, parallel).await;
    }
}

#[tokio::test]
async fn a_shared_walk_that_meets_a_members_download_that_is_dropped_gets_the_song() {
    for parallel in [false, true] {
        a_shared_walk_meets_a_members_download_that(MemberEnd::IsDropped, parallel).await;
    }
}

/// A walk for the shared library that meets another shared download of its song, which then fails,
/// gets the song itself rather than give up with that download's error.
#[tokio::test]
async fn a_shared_walk_that_meets_a_shared_download_that_fails_gets_the_song() {
    for parallel in [false, true] {
        let family = Arc::new(family_of_one_album(parallel));
        lands_after(&family, MemberEnd::Fails);
        let mut held = family.backend.hold_next();
        let first = family.clone();
        let other = tokio::spawn(async move { first.get("1", AcquisitionPlace::default()).await });
        held.reached().await;
        let mut waits = family.service.waits_on_another.subscribe();
        let before = *waits.borrow_and_update();
        let walking = family.clone();
        let mut walk =
            tokio::spawn(async move { walk_shared(&walking.service, &CancellationToken::new()).await });
        tokio::select! {
            ended = &mut walk => panic!("parallel {parallel}: the walk ended without waiting ({ended:?})"),
            waited = waits.wait_for(|now| *now > before) => {
                waited.expect("the service lives");
            }
        }

        held.go();
        other
            .await
            .expect("no panic")
            .expect_err("the other download failed");

        assert!(
            walk.await.expect("no panic"),
            "parallel {parallel}: the walk got its song"
        );
        assert!(
            in_music(&family, "mp3"),
            "parallel {parallel}: the shared library has song 1"
        );
        assert_eq!(
            family.backend.transfers(),
            2,
            "parallel {parallel}: the walk fetched its own"
        );
    }
}

/// What a test hands the record wait's pause: word of each waiter that has looked at the record and
/// not yet waited, and the gate that lets each go on to its wait.
struct AtTheWait {
    reached: mpsc::UnboundedReceiver<()>,
    go_on: Arc<Semaphore>,
}

/// Each waiter on a record, after it looked at the record and before it waits, says so and waits
/// for the test to let it go on.
fn pause_at_the_wait(service: &BaseDownloadService) -> AtTheWait {
    let (tell, reached) = mpsc::unbounded_channel();
    let go_on = Arc::new(Semaphore::new(0));
    let gate = Arc::clone(&go_on);
    *service.wait_pause.lock() = Some(Arc::new(move || {
        let (tell, gate) = (tell.clone(), Arc::clone(&gate));
        async move {
            let _ = tell.send(());
            gate.acquire().await.expect("never closed").forget();
        }
        .boxed()
    }));
    AtTheWait { reached, go_on }
}

/// A walk for the shared library meets a member's running download, and the owner's own request
/// of the song joins the member's while the walk waits: the file lands once, for both, and the
/// walk counts it rather than fetching a second copy once it has moved into the shared library.
#[tokio::test]
async fn a_shared_walk_that_meets_a_members_download_a_shared_asker_joined_takes_its_file() {
    let family = Arc::new(family_of_one_album(true));
    family.lands("mp3", false);
    let mut held = family.backend.hold_next();
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let star = |target: &AcquisitionTarget, user: &str| {
        queue.enqueue_as(
            None,
            Vec::new(),
            target,
            false,
            "test",
            "1",
            true,
            false,
            true,
            None,
            true,
            Some(user),
            false,
            None,
        )
    };
    let member = star(&AcquisitionTarget::Member("alex".into()), "alex");
    let stopping = worker_over_queue(&family, Arc::clone(&queue));
    held.reached().await;
    let mut at_the_wait = pause_at_the_wait(&family.service);
    let walking = family.clone();
    let mut walk =
        tokio::spawn(async move { walk_shared(&walking.service, &CancellationToken::new()).await });
    tokio::select! {
        ended = &mut walk => panic!("the walk ended without waiting ({ended:?})"),
        reached = at_the_wait.reached.recv() => reached.expect("the service lives"),
    }

    let owner = star(&AcquisitionTarget::Shared, "owner");
    held.go();
    let alexs = member
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed for alex");
    let owners = owner
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed for the owner");
    assert_eq!(alexs, owners, "one request");
    assert!(in_music(&family, "mp3"), "settled into the shared library");
    at_the_wait.go_on.add_permits(8);

    assert!(walk.await.expect("no panic"), "the walk got its song");
    assert_eq!(family.backend.transfers(), 1, "no second copy");
    stopping.cancel();
}

/// A download waiting for the same song's download, as a boxed future.
type Waiter<'a> = Pin<Box<dyn Future<Output = anyhow::Result<String>> + Send + 'a>>;

/// `count` shared downloads of song 1 meet its running download, and that download ends while each
/// of them has looked at its record and not yet waited: each is woken, and takes its file.
async fn waiters_woken_by_an_end_between_their_look_and_their_wait(count: usize) {
    let family = Arc::new(family_of_one_album(true));
    family.lands("mp3", false);
    let mut held = family.backend.hold_next();
    let running = family.clone();
    let first = tokio::spawn(async move { running.get("1", AcquisitionPlace::default()).await });
    held.reached().await;
    let mut at_the_wait = pause_at_the_wait(&family.service);
    let mut waiters: Vec<Waiter<'_>> = (0..count)
        .map(|_| family.get("1", AcquisitionPlace::default()).boxed())
        .collect();
    let mut between = 0;
    while between < count {
        let any_ended = futures::future::poll_fn(|cx| {
            for waiter in waiters.iter_mut() {
                if let Poll::Ready(ended) = waiter.as_mut().poll(cx) {
                    return Poll::Ready(ended);
                }
            }
            Poll::Pending
        });
        tokio::select! {
            biased;
            _ = at_the_wait.reached.recv() => between += 1,
            ended = any_ended => panic!("a waiter ended before its wait: {ended:?}"),
        }
    }

    held.go();
    let path = first.await.expect("no panic").expect("landed");
    at_the_wait.go_on.add_permits(count);

    for (i, waiter) in waiters.iter_mut().enumerate() {
        match futures::poll!(waiter.as_mut()) {
            Poll::Ready(got) => assert_eq!(got.expect("its file"), path),
            Poll::Pending => panic!("waiter {i} of {count} missed the end it waited for"),
        }
    }
}

#[tokio::test]
async fn a_records_end_between_a_waiters_look_and_its_wait_still_wakes_it() {
    waiters_woken_by_an_end_between_their_look_and_their_wait(1).await;
}

#[tokio::test]
async fn two_waiters_on_one_record_both_wake() {
    waiters_woken_by_an_end_between_their_look_and_their_wait(2).await;
}

/// A shared walk waiting for a member's download stops waiting once it is stopped: it takes
/// nothing, logs no failure, and the member's download runs on to its end.
#[tokio::test]
async fn a_stopped_walk_stops_waiting_at_once() {
    let (logs, _guard) = crate::services::test_support::LogCapture::start();
    for parallel in [false, true] {
        let family = Arc::new(family_of_one_album(parallel));
        family.lands("mp3", false);
        let mut held = family.backend.hold_next();
        let members = family.clone();
        let member = tokio::spawn(async move { members.get("1", for_members(&["alex"])).await });
        held.reached().await;
        let mut waits = family.service.waits_on_another.subscribe();
        let before = *waits.borrow_and_update();
        let stop = CancellationToken::new();
        let walking = family.clone();
        let walk_stop = stop.clone();
        let mut walk = tokio::spawn(async move { walk_shared(&walking.service, &walk_stop).await });
        tokio::select! {
            ended = &mut walk => panic!("parallel {parallel}: the walk ended without waiting ({ended:?})"),
            waited = waits.wait_for(|now| *now > before) => {
                waited.expect("the service lives");
            }
        }

        stop.cancel();
        held.go();
        let pooled = member.await.expect("no panic").expect("landed for the member");

        assert!(!walk.await.expect("no panic"), "parallel {parallel}: stopped");
        assert!(
            !in_music(&family, "mp3"),
            "parallel {parallel}: the stopped walk took nothing"
        );
        assert!(std::path::Path::new(&pooled).is_file(), "parallel {parallel}");
        assert_eq!(family.backend.transfers(), 1, "parallel {parallel}");
    }
    let errors = logs.at(tracing::Level::ERROR);
    assert!(
        !errors.iter().any(|line| line.starts_with("Download failed")),
        "a stop is not a failure: {errors:?}"
    );
}
