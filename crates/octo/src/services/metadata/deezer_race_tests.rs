//! Racing Apple's catalog against a Deezer that goes quiet mid-search, through the Deezer
//! service on the door with the stand-in wired. Real clock, short timers, a mock Deezer that
//! hangs or answers as a test says and a mock Apple answering from recorded answers. No test
//! reads how long a search took: each checks what answered and what was still on its way.

use std::sync::Arc;
use std::time::Duration;

use octo_core::metadata::apple_as_deezer::apple_id;
use octo_core::settings::{AppSettings, SettingsStore};
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::Raced;
use crate::services::metadata::race_rig::{
    DEEZER_ALBUMS, EMPTY_LIST, HANS_ZIMMER, QUOTA, Rig, SOUNDTRACK, apple_coded, deezer_artists,
    first_deezer_artist, ok,
};
use crate::services::metadata::{DeezerMetadataService, DeezerRateLimitHandler, DeezerRateLimiter, Reach};

const HUNG: Duration = Duration::from_secs(5);

/// Longer than any time a test gives a request or a search: a server that stays this quiet
/// never answers within the test.
const SILENT: Duration = Duration::from_secs(60);

/// A door whose requests have far more time than a search needs, with 200 ms of head start: a
/// request still on its way when the search answers had its time left.
async fn roomy_rig() -> Rig {
    Rig::new(Duration::from_secs(30), Duration::from_millis(200)).await
}

/// Deezer takes the connection and says nothing: Apple's artists come after the head start,
/// while Deezer's request is still on its way, not after its time is up.
#[tokio::test]
async fn a_hung_artist_search_lists_apples_artists_after_the_head_start() {
    let rig = roomy_rig().await;
    rig.deezer_answers("/search/artist", EMPTY_LIST, SILENT).await;
    rig.apple_artists().await;

    let raced = rig.service.search_artists_raced("hans zimmer", 10).await;

    assert!(raced.from_apple);
    assert_eq!(raced.rows[0].name, "Hans Zimmer");
    assert_eq!(raced.rows[0].deezer_id, apple_coded(HANS_ZIMMER));
    assert_eq!(
        rig.deezer_asked("/search/artist").await,
        1,
        "Deezer was asked first"
    );
    assert_eq!(
        rig.door.sent_board_len(),
        1,
        "Deezer's request is still on its way: Apple answered inside its time"
    );
}

/// The same for an album search; the rows are Apple's, none with a Deezer twin looked up.
#[tokio::test]
async fn a_hung_album_search_lists_apples_albums_after_the_head_start() {
    let rig = roomy_rig().await;
    rig.deezer_answers("/search/album", EMPTY_LIST, SILENT).await;
    rig.apple_albums().await;

    let raced = rig.service.search_albums_raced("interstellar", 10).await;

    assert!(raced.from_apple);
    assert!(
        raced.rows.iter().any(|hit| hit.title == SOUNDTRACK),
        "{:?}",
        raced.rows
    );
    assert!(
        raced.rows.iter().all(|hit| apple_id(&hit.deezer_id).is_some()),
        "every row is Apple's: {:?}",
        raced.rows
    );
    assert_eq!(
        rig.deezer_asked("/search/album").await,
        1,
        "Deezer was asked first"
    );
    assert_eq!(
        rig.door.sent_board_len(),
        1,
        "Deezer's request is still on its way: Apple answered inside its time"
    );
}

/// A Deezer that answers inside the head start is never raced: Apple gets no request.
#[tokio::test]
async fn a_healthy_deezer_is_never_raced() {
    let rig = Rig::new(Duration::from_millis(1500), Duration::from_millis(600)).await;
    rig.deezer_answers("/search/artist", &deezer_artists(), Duration::ZERO)
        .await;
    rig.deezer_answers("/search/album", DEEZER_ALBUMS, Duration::from_millis(150))
        .await;
    rig.apple_artists().await;
    rig.apple_albums().await;

    let artists = rig.service.search_artists_raced("hans zimmer", 10).await;
    let albums = rig.service.search_albums_raced("interstellar", 10).await;

    assert!(!artists.from_apple && !albums.from_apple);
    assert_eq!(artists.rows[0].deezer_id, first_deezer_artist());
    assert_eq!(albums.rows[0].title, "Deezer Only");
    assert_eq!(rig.apple_asked().await, 0);
}

/// A lane that is spent makes the search wait for its permit: nothing has left, so Deezer has
/// not been quiet, and Apple gets no request. The head start starts when the request leaves.
#[tokio::test]
async fn a_drained_lane_with_a_healthy_deezer_sends_nothing_to_apple() {
    // Every interactive permit spent at once: the next comes back with the window, about 5 s on.
    let rig = Rig::new(Duration::from_secs(7), Duration::from_millis(300)).await;
    rig.deezer_answers("/search/artist", &deezer_artists(), Duration::ZERO)
        .await;
    rig.apple_artists().await;
    for _ in 0..30 {
        assert!(rig.door.limiter().acquire(false).await.is_acquired());
    }

    let raced = rig.service.search_artists_raced("hans zimmer", 10).await;

    assert!(!raced.from_apple);
    assert_eq!(raced.rows[0].deezer_id, first_deezer_artist());
    assert_eq!(
        rig.apple_asked().await,
        0,
        "the wait for a permit is not Deezer's silence"
    );
}

/// Runs `search` to its end, or panics with `what` when it is still waiting after 10 s: far less
/// than the [`SILENT`] wait it must not have taken.
async fn ends<T>(search: impl std::future::Future<Output = T>, what: &str) -> T {
    tokio::time::timeout(Duration::from_secs(10), search)
        .await
        .unwrap_or_else(|_| panic!("{what}"))
}

/// A refusal before the head start (a 5xx, a 429, a quota body) is "could not ask": Apple is
/// asked at once, not after the head start, which is a minute here.
#[tokio::test]
async fn a_deezer_refusal_before_the_head_start_starts_apple_at_once() {
    let rig = Rig::new(Duration::from_secs(120), SILENT).await;
    rig.apple_artists().await;
    let refusals = [
        ("refused 503", ResponseTemplate::new(503)),
        ("refused 429", ResponseTemplate::new(429)),
        ("over quota", ok(QUOTA)),
    ];
    for (query, refusal) in refusals {
        rig.deezer_answers_query("/search/artist", query, refusal).await;

        let raced = ends(
            rig.service.search_artists_raced(query, 10),
            "Apple was not asked at once: the search waited for the head start",
        )
        .await;

        assert!(raced.from_apple, "{query}");
    }
}

/// An empty answer from Apple is not an answer: the search keeps waiting for Deezer.
#[tokio::test]
async fn an_empty_apple_answer_keeps_waiting_for_deezer() {
    let rig = Rig::new(Duration::from_millis(1500), Duration::from_millis(100)).await;
    rig.deezer_answers("/search/artist", &deezer_artists(), Duration::from_millis(600))
        .await;
    rig.apple_nothing().await;

    let raced = rig.service.search_artists_raced("hans zimmer", 10).await;

    assert!(!raced.from_apple);
    assert_eq!(raced.rows[0].deezer_id, first_deezer_artist());
    assert!(rig.apple_asked().await >= 1, "Apple was asked and had nothing");
}

/// After a race no cache holds an Apple row: Deezer's own answer, which the normal call still
/// gets, is what the next search reads, and it is read from the cache.
#[tokio::test]
async fn after_a_race_no_cache_holds_an_apple_row_and_the_next_search_asks_deezer() {
    let rig = Rig::new(Duration::from_millis(2500), Duration::from_millis(100)).await;
    rig.deezer_answers("/search/artist", &deezer_artists(), Duration::from_millis(500))
        .await;
    rig.deezer_answers("/search/album", DEEZER_ALBUMS, Duration::from_millis(500))
        .await;
    rig.apple_artists().await;
    rig.apple_albums().await;

    let artists = rig.service.search_artists_raced("hans zimmer", 10).await;
    let albums = rig.service.search_albums_raced("interstellar", 10).await;
    assert!(artists.from_apple && albums.from_apple);

    // The normal calls finished on their own and kept Deezer's answers.
    let later_artists = rig.service.search_artists("hans zimmer", 10).await;
    let later_albums = rig.service.search_albums("interstellar", 10, false).await;
    assert_eq!(later_artists[0].deezer_id, first_deezer_artist());
    assert_eq!(later_albums[0].title, "Deezer Only");
    let asked = (
        rig.deezer_asked("/search/artist").await,
        rig.deezer_asked("/search/album").await,
    );
    assert_eq!(asked, (1, 1), "the later searches were answered from the cache");
    assert_eq!(
        rig.service.search_artists("hans zimmer", 10).await[0].deezer_id,
        first_deezer_artist()
    );
    assert_eq!(rig.deezer_asked("/search/artist").await, 1);
}

/// A raced album answer looks no twin up: Deezer, which is quiet, is asked for no barcode.
#[tokio::test]
async fn a_raced_album_answer_makes_no_barcode_call() {
    let rig = Rig::quick().await;
    rig.deezer_answers("/search/album", EMPTY_LIST, HUNG).await;
    rig.apple_albums().await;

    let raced = rig.service.search_albums_raced("interstellar", 10).await;

    assert!(raced.from_apple);
    assert_eq!(rig.deezer_asked("/album/upc:").await, 0);
}

/// A Deezer that hangs still turns the reach Unreachable after three: the normal calls run on
/// and tell the reach what happened to them.
#[tokio::test]
async fn a_hung_deezer_still_turns_the_reach_unreachable_after_three() {
    // The request gets longer than the connect timeout, so its silence counts against Deezer.
    let rig = Rig::new(Duration::from_millis(4500), Duration::from_millis(100)).await;
    rig.deezer_answers("/search/artist", EMPTY_LIST, Duration::from_secs(8))
        .await;
    rig.apple_artists().await;

    let (a, b, c) = tokio::join!(
        rig.service.search_artists_raced("band one", 5),
        rig.service.search_artists_raced("band two", 5),
        rig.service.search_artists_raced("band three", 5),
    );
    assert!(a.from_apple && b.from_apple && c.from_apple);

    for _ in 0..900 {
        if matches!(rig.reach.reach(), Reach::Unreachable { .. }) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the reach never turned Unreachable: {:?}", rig.reach.reach());
}

/// A background search is not raced: it takes its answer at the deadline and Apple is not asked.
/// (A guard: the race is in the search a person waits on, never in the door.)
#[tokio::test]
async fn a_background_search_never_races() {
    let rig = Rig::new(Duration::from_millis(800), Duration::from_millis(100)).await;
    rig.deezer_answers("/search/artist", EMPTY_LIST, HUNG).await;
    rig.apple_artists().await;

    let hits = rig.service.search_artists_on("hans zimmer", 10, true).await;

    assert!(hits.is_empty());
    assert_eq!(rig.apple_asked().await, 0);
}

/// A blip during the release chooser's track lookup (identity work) sends nothing to Apple: the
/// lookup says it could not ask, and the race is only in the searches a person waits on. (A
/// guard: it fails if the race moves into the door.)
#[tokio::test]
async fn a_blip_during_the_track_candidates_sends_nothing_to_apple() {
    let rig = Rig::new(Duration::from_millis(800), Duration::from_millis(100)).await;
    rig.deezer_answers("/search", EMPTY_LIST, HUNG).await;
    rig.apple_artists().await;
    rig.apple_albums().await;

    let candidates = rig
        .service
        .enrich_track_candidates("Hans Zimmer", "Stay", 2)
        .await;

    assert!(candidates.did_not_answer);
    assert_eq!(rig.apple_asked().await, 0);
}

/// Keeps a paused clock where it is while a test waits on real I/O (the mock servers): tokio
/// does not move a paused clock on its own while a blocking task runs, so time moves only when
/// the test calls `advance`. Lets go when dropped.
struct ClockHeld(Option<std::sync::mpsc::Sender<()>>);

impl ClockHeld {
    fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        drop(tokio::task::spawn_blocking(move || {
            let _ = rx.recv();
        }));
        ClockHeld(Some(tx))
    }
}

impl Drop for ClockHeld {
    fn drop(&mut self) {
        self.0.take();
    }
}

/// A 1 ms nap on a blocking thread: the runtime serves real I/O meanwhile and paused time does
/// not move.
async fn nap() {
    tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(1)))
        .await
        .expect("a nap");
}

/// Waits on real I/O with the clock held until `done`, looking again after each nap; panics with
/// `what` after 5,000 looks.
async fn until<F, Fut>(what: &str, mut done: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..5_000 {
        if done().await {
            return;
        }
        nap().await;
    }
    panic!("{what}");
}

/// Moves the held clock on to `at`.
async fn advance_to(at: tokio::time::Instant) {
    tokio::time::advance(at.saturating_duration_since(tokio::time::Instant::now())).await;
}

/// How long after the shared call was sent the second search joins it.
const JOINS_AFTER: Duration = Duration::from_millis(100);

/// One search starts the shared call to `at`, which Deezer never answers, and the other joins
/// it [`JOINS_AFTER`] later, the plain one first or the raced one first. Apple is asked exactly
/// at the head start counted from when the call was sent (as the door's board tells it), not
/// from when the joiner came and not before. Hands back the plain search's rows and the raced
/// search's answer, the plain one after the call's own time is up.
async fn joined_call_races_at_the_head_start<U, T, P, R>(
    rig: &Rig,
    held: ClockHeld,
    at: &str,
    plain_first: bool,
    plain: P,
    raced: R,
) -> (U, Raced<T>)
where
    U: Send + 'static,
    T: Send + 'static,
    P: std::future::Future<Output = U> + Send + 'static,
    R: std::future::Future<Output = Raced<T>> + Send + 'static,
{
    // The clock is held from here: the call leaves while it still reads `sent`.
    let sent = tokio::time::Instant::now();
    let deezer_asked = move || async move { rig.deezer_asked(at).await > 0 };
    let (plain, raced) = if plain_first {
        let plain = tokio::spawn(plain);
        until("Deezer was never asked", deezer_asked).await;
        tokio::time::advance(JOINS_AFTER).await;
        (plain, tokio::spawn(raced))
    } else {
        let raced = tokio::spawn(raced);
        until("Deezer was never asked", deezer_asked).await;
        tokio::time::advance(JOINS_AFTER).await;
        (tokio::spawn(plain), raced)
    };
    // The head start runs from when the call was sent.
    let head_start = rig.door.head_start_for(sent, sent + rig.door.timeout());
    assert_eq!(head_start, Duration::from_millis(200), "the rig's head start");
    assert!(JOINS_AFTER < head_start);

    // A millisecond before the head start is up, Apple has not been asked.
    advance_to(sent + head_start - Duration::from_millis(1)).await;
    for _ in 0..20 {
        nap().await;
    }
    assert_eq!(
        rig.apple_asked().await,
        0,
        "Apple was asked before the head start"
    );
    assert!(
        !raced.is_finished(),
        "the raced search answered before the head start"
    );

    // Once it is up (the timers count whole milliseconds, so one more), Apple is asked.
    advance_to(sent + head_start + Duration::from_millis(1)).await;
    until(
        "Apple was not asked at the head start from when the call was sent",
        move || async move { rig.apple_asked().await > 0 },
    )
    .await;
    let raced = raced.await.expect("the raced search ends");

    // The plain search takes Deezer's silence when the call's own time is up.
    advance_to(sent + rig.door.timeout() + Duration::from_millis(1)).await;
    let plain = plain.await.expect("the plain search ends");
    drop(held);
    (plain, raced)
}

/// An artist page's two searches for one name share one flight. The door's request runs inside
/// the flight's own task, and the search races whichever call started it, in either start order:
/// the raced search lists Apple's artists at the head start from the flight's send, the plain
/// one (top songs, the artist's record) races nothing and takes Deezer's silence, and Apple is
/// asked once.
#[tokio::test(start_paused = true)]
async fn a_search_that_joined_a_running_artist_flight_races_in_either_start_order() {
    for plain_first in [true, false] {
        let rig = Rig::quick().await;
        rig.deezer_answers("/search/artist", EMPTY_LIST, HUNG).await;
        rig.apple_artists().await;
        let (plain_service, raced_service) = (rig.service.clone(), rig.service.clone());
        let held = ClockHeld::new();

        let (plain, raced) = joined_call_races_at_the_head_start(
            &rig,
            held,
            "/search/artist",
            plain_first,
            async move { plain_service.search_artists("hans zimmer", 5).await },
            async move { raced_service.search_artists_raced("hans zimmer", 5).await },
        )
        .await;

        assert!(raced.from_apple, "plain_first: {plain_first}");
        assert_eq!(raced.rows[0].name, "Hans Zimmer");
        assert!(plain.is_empty(), "plain_first: {plain_first}");
        assert_eq!(rig.apple_asked().await, 1, "plain_first: {plain_first}");
    }
}

/// The same for the album search: its request is one call shared by whoever asks for it.
#[tokio::test(start_paused = true)]
async fn a_search_that_joined_a_running_album_call_races_in_either_start_order() {
    for plain_first in [true, false] {
        let rig = Rig::quick().await;
        rig.deezer_answers("/search/album", EMPTY_LIST, HUNG).await;
        rig.apple_albums().await;
        let (plain_service, raced_service) = (rig.service.clone(), rig.service.clone());
        let held = ClockHeld::new();

        let (plain, raced) = joined_call_races_at_the_head_start(
            &rig,
            held,
            "/search/album",
            plain_first,
            async move { plain_service.search_albums("interstellar", 10, false).await },
            async move { raced_service.search_albums_raced("interstellar", 10).await },
        )
        .await;

        assert!(raced.from_apple, "plain_first: {plain_first}");
        assert!(!raced.rows.is_empty());
        assert!(plain.is_empty(), "plain_first: {plain_first}");
        assert_eq!(rig.apple_searches("album").await, 1, "plain_first: {plain_first}");
    }
}

/// Apple's call is bound by the request's own deadline: an Apple that is silent too gives the
/// search its (empty) answer at about the deadline (1 s), not when Apple finally speaks.
#[tokio::test]
async fn apples_call_is_bound_by_the_doors_deadline() {
    let rig = Rig::new(Duration::from_millis(1000), Duration::from_millis(100)).await;
    rig.deezer_answers("/search/artist", EMPTY_LIST, SILENT).await;
    rig.apple_hangs(SILENT).await;

    let raced = ends(
        rig.service.search_artists_raced("hans zimmer", 10),
        "the search waited for Apple past its time",
    )
    .await;

    assert!(!raced.from_apple);
    assert!(raced.rows.is_empty());
    assert_eq!(rig.apple_asked().await, 1, "Apple was asked and never answered");
}

/// A Closed catalog still gets twin ids: Apple's albums answer the search as before, each looked
/// up on Deezer by its barcode.
#[tokio::test]
async fn a_closed_catalog_search_still_looks_up_twins() {
    let rig = Rig::quick().await;
    rig.closed().await;
    rig.apple_albums().await;

    let hits = rig.service.search_albums("interstellar", 20, false).await;

    assert!(
        hits.iter().any(|hit| hit.deezer_id == "185320622"),
        "the soundtrack carries its Deezer twin's id: {hits:?}"
    );
    assert!(rig.deezer_asked("/album/upc:").await >= 1);
}

/// The board is empty after searches Deezer answered and after searches the cache answered, so
/// nothing leaks from the watches.
#[tokio::test]
async fn the_sent_board_is_empty_after_searches_answered_and_after_cache_hits() {
    let rig = Rig::quick().await;
    rig.deezer_answers("/search/artist", &deezer_artists(), Duration::ZERO)
        .await;

    for n in 0..20 {
        let raced = rig.service.search_artists_raced(&format!("band {n}"), 5).await;
        assert!(!raced.from_apple);
    }
    assert_eq!(rig.door.sent_board_len(), 0);

    for _ in 0..100 {
        rig.service.search_artists_raced("band 0", 5).await;
    }
    assert_eq!(rig.door.sent_board_len(), 0);
    assert_eq!(
        rig.deezer_asked("/search/artist").await,
        20,
        "the repeats came from the cache"
    );
}

/// With no stand-in wired (the default test state) nothing races and nothing reaches Apple: a
/// quiet Deezer gives the search its empty answer at the deadline.
#[tokio::test]
async fn with_no_stand_in_nothing_races() {
    let server = MockServer::start().await;
    Mock::given(path("/search/artist"))
        .respond_with(ok(EMPTY_LIST).set_delay(Duration::from_secs(3)))
        .mount(&server)
        .await;
    let door = Arc::new(
        DeezerRateLimitHandler::with_api_host(Arc::new(DeezerRateLimiter::new()), "127.0.0.1")
            .with_timeout(Duration::from_millis(600))
            .with_head_start(Duration::from_millis(50)),
    );
    let service = DeezerMetadataService::with_base_url(
        Arc::clone(&door),
        Arc::new(SettingsStore::for_tests(AppSettings::default())),
        server.uri(),
    );
    assert!(
        door.watch_sent(&format!("{}/search/artist?q=x&limit=5", server.uri()), false)
            .is_none()
    );

    let raced = service.search_artists_raced("anyone", 5).await;

    assert!(!raced.from_apple);
    assert!(raced.rows.is_empty());
    assert_eq!(door.sent_board_len(), 0);
}
