//! The Deezer door with Apple's stand-in wired over two mock servers, on short timers, for the
//! tests of racing a Deezer that goes quiet mid-search: Deezer answers as a test says and Apple
//! answers from answers recorded in Apple's Indian store. Every test's servers are its own.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use octo_core::metadata::apple_as_deezer::code_apple_id;
use octo_core::settings::{AppSettings, SettingsStore};
use wiremock::matchers::{path, path_regex, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::deezer_reach::FAILURES_TO_UNREACHABLE;
use super::{
    AskFor, DeezerMetadataService, DeezerRateLimitHandler, DeezerRateLimiter, DeezerReach, DeezerStandIn,
    Reach,
};
use crate::services::apple::{AppleCatalog, ApplePace, PaceConfig, StoreSource};
use crate::services::metadata::DoorInfos;

/// Apple's id of Hans Zimmer in the recorded artist search.
pub(crate) const HANS_ZIMMER: u64 = 454_295_032;
/// The title of the album the recorded album search lists first.
pub(crate) const SOUNDTRACK: &str = "Interstellar (Original Motion Picture Soundtrack) [Expanded Edition]";
pub(crate) const EMPTY_LIST: &str = r#"{"data":[]}"#;
pub(crate) const EMPTY_APPLE: &str = r#"{"resultCount":0,"results":[]}"#;
/// What Deezer says of a quota it spent: HTTP 200 with an error envelope.
pub(crate) const QUOTA: &str = r#"{"error":{"type":"Exception","message":"Quota limit exceeded","code":4}}"#;
/// One album as Deezer lists it, not Apple's.
pub(crate) const DEEZER_ALBUMS: &str = r#"{"data":[{"id":999,"title":"Deezer Only","record_type":"album","nb_tracks":10,"artist":{"name":"Hans Zimmer"}}]}"#;
const INDIA_INFOS: &str = r#"{"country_iso":"IN","country":"India","open":false}"#;
const HIDDEN_SEARCH: &str = r#"{"data":[],"total":128}"#;
const NO_SUCH: &str = r#"{"error":{"type":"DataException","message":"no data","code":800}}"#;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../octo-core/tests/fixtures/apple")
}

/// A recorded answer (Apple's Indian store, or a Deezer answer kept beside them).
pub(crate) fn recorded(name: &str) -> String {
    std::fs::read_to_string(fixtures().join(name)).expect("the recorded answer reads")
}

pub(crate) fn ok(body: impl Into<String>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.into(), "application/json")
}

/// An Apple id as it rides in Deezer's id fields.
pub(crate) fn apple_coded(apple: u64) -> String {
    code_apple_id(apple).to_string()
}

/// Deezer's own artist search for "hans zimmer", as recorded.
pub(crate) fn deezer_artists() -> String {
    recorded("deezer-search-artist-hans-zimmer.json")
}

/// The id of the first artist in [`deezer_artists`].
pub(crate) fn first_deezer_artist() -> String {
    let doc: serde_json::Value = serde_json::from_str(&deezer_artists()).expect("a recorded document");
    doc["data"][0]["id"].to_string()
}

/// The id of the "Hans Zimmer" in [`deezer_artists`] the most people follow: the artist a search
/// settles the name on (the first one listed has 10 fans; the one settled on has millions).
pub(crate) fn followed_deezer_artist() -> String {
    let doc: serde_json::Value = serde_json::from_str(&deezer_artists()).expect("a recorded document");
    doc["data"]
        .as_array()
        .expect("a list of artists")
        .iter()
        .filter(|artist| artist["name"] == "Hans Zimmer")
        .max_by_key(|artist| artist["nb_fan"].as_u64().unwrap_or(0))
        .expect("Hans Zimmer is listed")["id"]
        .to_string()
}

struct InStore;

#[async_trait::async_trait]
impl StoreSource for InStore {
    fn pinned(&self) -> Option<String> {
        None
    }

    async fn learned(&self) -> Option<String> {
        Some("in".into())
    }
}

pub(crate) struct Rig {
    pub(crate) deezer: MockServer,
    pub(crate) apple: MockServer,
    pub(crate) door: Arc<DeezerRateLimitHandler>,
    pub(crate) reach: Arc<DeezerReach>,
    pub(crate) service: DeezerMetadataService,
}

impl Rig {
    /// A door that gives a request `timeout` and lets a quiet Deezer have `head_start` before
    /// Apple is asked too. Reach starts unknown (Deezer is asked, Apple is not).
    pub(crate) async fn new(timeout: Duration, head_start: Duration) -> Rig {
        let deezer = MockServer::start().await;
        let apple = MockServer::start().await;
        let pace = Arc::new(ApplePace::new(PaceConfig::unpaced()));
        let reach = Arc::new(DeezerReach::new(Arc::clone(&pace)));
        let catalog = Arc::new(AppleCatalog::with_bases(pace, &apple.uri(), &apple.uri(), None));
        catalog.set_store_source(Arc::new(InStore));
        let stand_in = Arc::new(DeezerStandIn::new(Arc::clone(&reach), catalog));
        let door = Arc::new(
            DeezerRateLimitHandler::with_api_host(Arc::new(DeezerRateLimiter::new()), "127.0.0.1")
                .with_timeout(timeout)
                .with_head_start(head_start),
        );
        stand_in.set_door(Arc::downgrade(&door));
        door.set_stand_in(Arc::clone(&stand_in));
        reach.set_reader(Arc::new(DoorInfos::new(Arc::downgrade(&door), &deezer.uri())));
        let service = DeezerMetadataService::with_base_url(
            Arc::clone(&door),
            Arc::new(SettingsStore::for_tests(AppSettings::default())),
            deezer.uri(),
        );
        Rig {
            deezer,
            apple,
            door,
            reach,
            service,
        }
    }

    /// 1.5 s for a request, 200 ms of head start.
    pub(crate) async fn quick() -> Rig {
        Rig::new(Duration::from_millis(1500), Duration::from_millis(200)).await
    }

    /// Deezer answers `at` with `body` once `delay` has passed.
    pub(crate) async fn deezer_answers(&self, at: &str, body: &str, delay: Duration) {
        Mock::given(path(at))
            .respond_with(ok(body).set_delay(delay))
            .mount(&self.deezer)
            .await;
    }

    /// Deezer answers the first request for `at` with `body` once `delay` has passed; later ones
    /// fall to the next mock.
    pub(crate) async fn deezer_answers_once(&self, at: &str, body: &str, delay: Duration) {
        Mock::given(path(at))
            .respond_with(ok(body).set_delay(delay))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&self.deezer)
            .await;
    }

    /// Deezer answers `at` for one query as `answer` says.
    pub(crate) async fn deezer_answers_query(&self, at: &str, query: &str, answer: ResponseTemplate) {
        Mock::given(path(at))
            .and(query_param("q", query))
            .respond_with(answer)
            .mount(&self.deezer)
            .await;
    }

    /// Apple's artist search, as recorded (Hans Zimmer first).
    pub(crate) async fn apple_artists(&self) {
        Mock::given(path("/search"))
            .and(query_param("entity", "musicArtist"))
            .respond_with(ok(recorded("search-artist-hans-zimmer-in.json")))
            .mount(&self.apple)
            .await;
    }

    /// Apple's album search, as recorded (the Interstellar soundtrack first).
    pub(crate) async fn apple_albums(&self) {
        Mock::given(path("/search"))
            .and(query_param("entity", "album"))
            .respond_with(ok(recorded("search-album-interstellar-in.json")))
            .mount(&self.apple)
            .await;
    }

    /// Apple's lookups: Hans Zimmer's albums, and the soundtrack's songs for any other.
    pub(crate) async fn apple_lookups(&self) {
        Mock::given(path("/lookup"))
            .and(query_param("entity", "album"))
            .respond_with(ok(recorded("lookup-454295032-albums-in.json")))
            .with_priority(1)
            .mount(&self.apple)
            .await;
        Mock::given(path("/lookup"))
            .respond_with(ok(recorded("lookup-1533983552-songs-in.json")))
            .mount(&self.apple)
            .await;
    }

    /// Apple finds nothing for any search.
    pub(crate) async fn apple_nothing(&self) {
        Mock::given(path("/search"))
            .respond_with(ok(EMPTY_APPLE))
            .mount(&self.apple)
            .await;
    }

    /// Apple answers any search only after `delay`.
    pub(crate) async fn apple_hangs(&self, delay: Duration) {
        Mock::given(path("/search"))
            .respond_with(ok(EMPTY_APPLE).set_delay(delay))
            .mount(&self.apple)
            .await;
    }

    /// Deezer as from India: `/infos` closed, catalog searches hidden, the Interstellar barcode
    /// known and every other unknown. The reach is read and is Closed.
    pub(crate) async fn closed(&self) {
        Mock::given(path("/infos"))
            .respond_with(ok(INDIA_INFOS))
            .mount(&self.deezer)
            .await;
        Mock::given(path_regex(r"^/search(/album|/track)?$"))
            .respond_with(ok(HIDDEN_SEARCH))
            .mount(&self.deezer)
            .await;
        Mock::given(path("/album/upc:794043201943"))
            .respond_with(ok(recorded("deezer-album-upc-794043201943.json")))
            .mount(&self.deezer)
            .await;
        Mock::given(path_regex(r"^/album/upc:"))
            .respond_with(ok(NO_SUCH))
            .mount(&self.deezer)
            .await;
        self.reach.read_infos().await;
        assert!(matches!(self.reach.reach(), Reach::Closed { .. }));
    }

    /// Deezer unreachable: connecting fails three times in a row.
    pub(crate) async fn unreachable(&self) {
        for _ in 0..FAILURES_TO_UNREACHABLE {
            let _ = self
                .door
                .get_for("http://127.0.0.1:0/album/1", AskFor::page(), None)
                .await;
        }
        assert!(matches!(self.reach.reach(), Reach::Unreachable { .. }));
    }

    /// How many requests Deezer received whose path starts with `prefix`.
    pub(crate) async fn deezer_asked(&self, prefix: &str) -> usize {
        self.deezer
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|request| request.url.path().starts_with(prefix))
            .count()
    }

    /// How many requests Apple received.
    pub(crate) async fn apple_asked(&self) -> usize {
        self.apple_requests().await.len()
    }

    pub(crate) async fn apple_requests(&self) -> Vec<Request> {
        self.apple.received_requests().await.unwrap_or_default()
    }

    /// How many searches of one entity (`musicArtist`, `album`, `song`) Apple received.
    pub(crate) async fn apple_searches(&self, entity: &str) -> usize {
        self.apple_requests()
            .await
            .iter()
            .filter(|request| {
                request.url.path() == "/search"
                    && request
                        .url
                        .query_pairs()
                        .any(|(name, value)| name == "entity" && value == entity)
            })
            .count()
    }

    /// Waits until Deezer has been asked for `at`.
    pub(crate) async fn wait_for_deezer(&self, at: &str) {
        for _ in 0..500 {
            if self.deezer_asked(at).await > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("Deezer was never asked for {at}");
    }

    /// Waits until the door's board holds an address (a search registered its watch).
    pub(crate) async fn wait_for_a_watch(&self) {
        for _ in 0..500 {
            if self.door.sent_board_len() > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no search registered a watch");
    }

    /// Waits until nothing is on its way to Deezer and no watch is held: every call a search
    /// started has ended.
    pub(crate) async fn settled(&self) {
        for _ in 0..800 {
            if self.door.sent_board_len() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("a request to Deezer is still on its way");
    }
}
