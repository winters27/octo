//! Tests of the Deezer rate limit handler. The Deezer service tests build the service over a
//! mock server whose host is not the API's, so they run WITHOUT the metering. These drive the
//! handler directly, because the traps here are all silent: a wrongly-metered CDN, a lane that
//! steals another lane's budget, or a rejection that never surfaces.
//!
//! The mock server stands in for every host: requests to `127.0.0.1` are the API (the handler
//! is told that is the API host), and requests to `localhost`, the same server under another
//! name, are the CDN and unrelated hosts.

use futures::FutureExt;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

/// Terminates the chain and records what actually reached the network.
async fn build() -> (DeezerRateLimitHandler, MockServer) {
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let handler = DeezerRateLimitHandler::with_api_host(Arc::new(DeezerRateLimiter::new()), "127.0.0.1");
    (handler, server)
}

fn other_host(server: &MockServer, path: &str) -> String {
    format!("http://localhost:{}{path}", server.address().port())
}

async fn calls(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .map_or(0, |requests| requests.len())
}

/// The cover-art lookup fetches image bytes from the CDN through the SAME client it
/// uses for API calls. Metering those would spend an API permit per rendered row and
/// throttle a host that has no quota, so the budget must ignore them entirely.
#[tokio::test]
async fn cdn_requests_are_not_metered() {
    let (handler, server) = build().await;

    // Far more than the interactive permit count, so metering these would visibly
    // throttle them.
    for i in 0..120 {
        let answer = handler
            .get(
                &other_host(&server, &format!("/images/cover/{i}/1000x1000.jpg")),
                false,
                None,
            )
            .await
            .expect("the CDN answers");
        assert_eq!(answer.status, StatusCode::OK);
    }
    assert_eq!(calls(&server).await, 120);

    // Asserting they merely SUCCEEDED is not enough: a metered burst still succeeds,
    // it just waits for permits. What proves they were unmetered is that the whole
    // interactive window is still intact afterwards, with every permit available
    // without waiting.
    for i in 0..30 {
        let lease = handler.limiter().acquire(false).now_or_never();
        let lease = lease.unwrap_or_else(|| {
            panic!("interactive permit {i} had to wait, so CDN traffic spent the API budget")
        });
        assert!(lease.is_acquired());
    }
}

/// Anything that is not the Deezer API is passed straight through.
#[tokio::test]
async fn unrelated_hosts_are_passed_through() {
    let (handler, server) = build().await;

    let answer = handler
        .get(&other_host(&server, "/search?term=x"), false, None)
        .await
        .expect("answers");

    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(calls(&server).await, 1);
}

/// API calls really do spend the budget, and it is bounded. Note this is a sliding
/// WINDOW: permits come back with time, not when a lease is disposed, so an
/// over-budget caller waits rather than being refused outright.
#[tokio::test]
async fn api_requests_consume_the_interactive_budget() {
    let (handler, server) = build().await;

    for i in 0..30 {
        let answer = handler
            .get(&format!("{}/album/{i}", server.uri()), false, None)
            .await
            .expect("answers");
        assert_eq!(answer.status, StatusCode::OK);
    }
    assert_eq!(calls(&server).await, 30);

    // The window is spent, so the next acquire must queue rather than complete now. From here
    // on nothing touches the network, so the clock can be paused and the wait skipped.
    tokio::time::pause();
    let queued = handler.limiter().acquire(false);
    tokio::pin!(queued);
    assert!(futures::poll!(&mut queued).is_pending());

    let lease = tokio::time::timeout(Duration::from_secs(10), queued)
        .await
        .expect("a permit came back within the window");
    assert!(lease.is_acquired());
}

/// Background cache warming must not be able to starve a search the user is waiting
/// on. Two limiters whose permits summed above the ceiling would defeat the point, so
/// this pins that they are genuinely separate allowances.
#[tokio::test]
async fn background_lane_does_not_consume_interactive_permits() {
    let limiter = DeezerRateLimiter::new();

    for _ in 0..10 {
        assert!(limiter.acquire(true).await.is_acquired());
    }

    // Background is spent; interactive must still be immediately available.
    let interactive = limiter.acquire(false).now_or_never().expect("no wait");
    assert!(interactive.is_acquired());
    // And the background lane really is spent.
    assert!(limiter.acquire(true).now_or_never().is_none());
}

/// A full queue answers 429 at once instead of waiting, and the caller sees it as an ordinary
/// refusal.
#[tokio::test]
async fn a_full_queue_answers_429() {
    let (handler, server) = build().await;
    for _ in 0..10 {
        assert!(handler.limiter().acquire(true).await.is_acquired());
    }
    // Fill the background queue (32) with waiters that are never polled to completion.
    let mut waiting = Vec::new();
    for _ in 0..32 {
        let mut waiter = Box::pin(handler.limiter().acquire(true));
        assert!(futures::poll!(&mut waiter).is_pending());
        waiting.push(waiter);
    }

    let answer = handler
        .get(&format!("{}/album/1", server.uri()), true, None)
        .await
        .expect("answers");
    assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(calls(&server).await, 0);
    drop(waiting);
}

use crate::services::metadata::race_rig::{EMPTY_LIST, Rig};

/// A watch taken after another caller's request already left still sees that send: the current
/// value of the board is read first.
#[tokio::test]
async fn quiet_deezer_a_watch_registered_after_the_send_still_sees_it() {
    let rig = Rig::quick().await;
    rig.deezer_answers("/search/artist", EMPTY_LIST, Duration::from_secs(3))
        .await;
    let url = format!("{}/search/artist?q=late&limit=5", rig.deezer.uri());
    let door = Arc::clone(&rig.door);
    let sent = url.clone();
    let call = tokio::spawn(async move { door.get_for(&sent, AskFor::page(), None).await });
    rig.wait_for_deezer("/search/artist").await;

    let watch = rig.door.watch_sent(&url, false).expect("a stand-in is wired");

    let (sent_at, deadline) = watch.current().expect("the send that already happened");
    assert!(deadline > sent_at);
    drop(watch);
    call.abort();
    let _ = call.await;
    assert_eq!(
        rig.door.sent_board_len(),
        0,
        "a call that is dropped leaves the board"
    );
}

/// When the last request on an address ends, its watchers are told nothing is on its way: a
/// registrant whose own call is still queued does not read the finished send as its own.
#[tokio::test]
async fn quiet_deezer_a_finished_call_tells_its_watchers_nothing_is_on_its_way() {
    let rig = Rig::quick().await;
    rig.deezer_answers("/search/artist", EMPTY_LIST, Duration::ZERO)
        .await;
    let url = format!("{}/search/artist?q=done&limit=5", rig.deezer.uri());
    let first = rig.door.watch_sent(&url, false).expect("a stand-in is wired");
    assert!(first.current().is_none());

    rig.door
        .get_for(&url, AskFor::page(), None)
        .await
        .expect("answers");

    assert!(first.current().is_none(), "the send ended");
    let second = rig.door.watch_sent(&url, false).expect("a stand-in is wired");
    assert!(second.current().is_none(), "a new registrant sees no send");
}

/// The board is keyed by address and lane: a background send of the same address does not start
/// an interactive search's head start.
#[tokio::test]
async fn quiet_deezer_a_background_send_does_not_start_an_interactive_watch() {
    let rig = Rig::quick().await;
    rig.deezer_answers("/search/artist", EMPTY_LIST, Duration::from_secs(3))
        .await;
    let url = format!("{}/search/artist?q=lane&limit=5", rig.deezer.uri());
    let interactive = rig.door.watch_sent(&url, false).expect("a stand-in is wired");
    let background = rig.door.watch_sent(&url, true).expect("a stand-in is wired");
    let door = Arc::clone(&rig.door);
    let sent = url.clone();
    let call = tokio::spawn(async move { door.get_for(&sent, AskFor::background(), None).await });
    rig.wait_for_deezer("/search/artist").await;

    assert!(background.current().is_some());
    assert!(interactive.current().is_none());

    call.abort();
    let _ = call.await;
}

/// With no stand-in wired nothing is watched and nothing is put on the board.
#[tokio::test]
async fn quiet_deezer_a_door_with_no_stand_in_has_no_board() {
    let (handler, server) = build().await;
    let handler = Arc::new(handler);

    assert!(
        handler
            .watch_sent(&format!("{}/search/artist?q=x&limit=5", server.uri()), false)
            .is_none()
    );
    handler
        .get(
            &format!("{}/search/artist?q=x&limit=5", server.uri()),
            false,
            None,
        )
        .await
        .expect("answers");

    assert_eq!(handler.sent_board_len(), 0);
}
