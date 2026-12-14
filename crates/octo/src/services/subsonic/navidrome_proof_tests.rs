use std::time::Duration;

use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::services::http_client_factory::default_client;
use crate::services::test_support::refused_address;

const NAVIDROME: &str = r#"{"subsonic-response":{"status":"failed","version":"1.16.1","type":"navidrome","serverVersion":"0.65.0-SNAPSHOT (f92cd572)","error":{"code":10,"message":"missing parameter: 'u'"}}}"#;
const PLEXSONIC: &str = r#"{"subsonic-response":{"status":"failed","version":"1.16.1","type":"Plexsonic","serverVersion":"0.1.20","openSubsonic":true,"error":{"code":10,"message":"Required credential parameters are missing"}}}"#;

struct Asker {
    proof: NavidromeProof,
    settings: Arc<SettingsStore>,
    now: Arc<Mutex<DateTime<Utc>>>,
}

impl Asker {
    fn new(url: &str) -> Asker {
        let settings = Arc::new(SettingsStore::for_tests(at(url)));
        let proof = NavidromeProof::new(Arc::clone(&settings), default_client());
        let now = Arc::new(Mutex::new(Utc::now()));
        let read = Arc::clone(&now);
        proof.set_clock(Clock::new(move || *read.lock()));
        Asker { proof, settings, now }
    }

    fn later(&self, by: TimeDelta) {
        *self.now.lock() += by;
    }
}

fn at(url: &str) -> AppSettings {
    AppSettings {
        subsonic: SubsonicSettings {
            url: Some(url.to_string()),
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn says(server: &MockServer, answer: ResponseTemplate) {
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/rest/ping"))
        .and(query_param("f", "json"))
        .respond_with(answer)
        .mount(server)
        .await;
}

fn body(text: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_string(text)
}

async fn pings(server: &MockServer) -> usize {
    server.received_requests().await.expect("recorded requests").len()
}

#[test]
fn an_answer_is_read_for_what_the_server_says_it_is() {
    let ok = StatusCode::OK;
    for (status, body, expected) in [
        (ok, NAVIDROME, ServerProof::Navidrome),
        (StatusCode::UNAUTHORIZED, NAVIDROME, ServerProof::Navidrome),
        (
            ok,
            r#"{"subsonic-response":{"status":"failed","type":"navidrome","serverVersion":"dev"}}"#,
            ServerProof::Navidrome,
        ),
        (ok, PLEXSONIC, ServerProof::OtherMusicServer),
        (
            ok,
            r#"{"subsonic-response":{"status":"ok"}}"#,
            ServerProof::OtherMusicServer,
        ),
        (
            ok,
            r#"<subsonic-response status="ok" version="1.15.0"/>"#,
            ServerProof::OtherMusicServer,
        ),
        (
            ok,
            "<html>Sign in to continue</html>",
            ServerProof::NotAMusicServer,
        ),
        (
            StatusCode::NOT_FOUND,
            "404 page not found",
            ServerProof::NotAMusicServer,
        ),
        (StatusCode::UNAUTHORIZED, "", ServerProof::NotAMusicServer),
        (
            StatusCode::BAD_GATEWAY,
            "<html>Bad Gateway</html>",
            ServerProof::NoAnswer,
        ),
        (StatusCode::SERVICE_UNAVAILABLE, "", ServerProof::NoAnswer),
        (StatusCode::TOO_MANY_REQUESTS, "", ServerProof::NoAnswer),
    ] {
        assert_eq!(
            ServerProof::read(status, body.as_bytes()),
            expected,
            "{status} {body}"
        );
    }
}

#[tokio::test]
async fn a_yes_is_kept_an_hour_and_a_no_for_moments() {
    let server = MockServer::start().await;
    let asker = Asker::new(&format!("{}/", server.uri()));
    says(&server, body(PLEXSONIC)).await;
    assert_eq!(asker.proof.ask().await, ServerProof::OtherMusicServer);
    assert_eq!(asker.proof.ask().await, ServerProof::OtherMusicServer);
    assert_eq!(pings(&server).await, 1);

    says(&server, body(NAVIDROME)).await;
    asker.later(NavidromeProof::KEEP_NO);
    for _ in 0..5 {
        assert_eq!(asker.proof.ask().await, ServerProof::Navidrome);
    }
    assert_eq!(pings(&server).await, 1);

    says(&server, body(PLEXSONIC)).await;
    asker.later(NavidromeProof::KEEP);
    assert_eq!(
        asker.proof.ask().await,
        ServerProof::OtherMusicServer,
        "a server swapped at the same address loses the earlier one's proof"
    );
}

#[tokio::test]
async fn a_proof_belongs_to_its_address_and_a_sub_path_is_part_of_it() {
    let navidrome = MockServer::start().await;
    Mock::given(path("/music/rest/ping"))
        .respond_with(body(NAVIDROME))
        .mount(&navidrome)
        .await;
    let other = MockServer::start().await;
    says(&other, body(PLEXSONIC)).await;

    let asker = Asker::new(&format!("{}/music/", navidrome.uri()));
    assert_eq!(asker.proof.ask().await, ServerProof::Navidrome);
    asker.settings.set(at(&other.uri()));
    assert_eq!(asker.proof.ask().await, ServerProof::OtherMusicServer);
    asker.settings.set(at(&format!("{}/music", navidrome.uri())));
    assert_eq!(asker.proof.ask().await, ServerProof::Navidrome);
    asker.settings.set(at(""));
    assert_eq!(asker.proof.ask().await, ServerProof::NoAnswer);
}

#[tokio::test]
async fn a_proven_navidrome_keeps_its_proof_for_a_day_while_it_cannot_be_asked() {
    let server = MockServer::start().await;
    says(&server, body(NAVIDROME)).await;
    let asker = Asker::new(&server.uri());
    assert_eq!(asker.proof.ask().await, ServerProof::Navidrome);

    for hidden in [
        ResponseTemplate::new(502).set_body_string("<html>Bad Gateway</html>"),
        ResponseTemplate::new(404).set_body_string("404 page not found"),
        body("<html>Sign in to continue</html>"),
    ] {
        says(&server, hidden).await;
        asker.later(NavidromeProof::KEEP);
        assert_eq!(asker.proof.ask().await, ServerProof::Navidrome);
        assert_eq!(asker.proof.ask().await, ServerProof::Navidrome);
        assert_eq!(
            pings(&server).await,
            1,
            "a server that cannot be asked is left alone a while"
        );
    }

    asker.later(NavidromeProof::STANDS);
    assert_eq!(asker.proof.ask().await, ServerProof::NotAMusicServer);
}

/// A gateway that shows its own sign-in page unless the call carries a Subsonic sign-in.
#[tokio::test]
async fn a_navidrome_behind_a_gateway_that_wants_signed_calls_proves_itself_to_the_person_signing_in() {
    let gateway = MockServer::start().await;
    Mock::given(path("/rest/ping"))
        .and(query_param("u", "owner"))
        .respond_with(body(NAVIDROME))
        .mount(&gateway)
        .await;
    Mock::given(path("/rest/ping"))
        .respond_with(body("<html>Sign in to continue</html>"))
        .with_priority(9)
        .mount(&gateway)
        .await;
    let asker = Asker::new(&gateway.uri());
    assert_eq!(asker.proof.ask().await, ServerProof::NotAMusicServer);
    assert_eq!(
        asker.proof.ask_signing_in("owner", "secret").await,
        ServerProof::Navidrome
    );
    assert_eq!(
        asker.proof.ask().await,
        ServerProof::Navidrome,
        "kept for everyone"
    );
    let sent = gateway.received_requests().await.expect("recorded requests");
    assert!(
        sent.iter()
            .all(|request| !request.url.as_str().contains("secret"))
    );

    let other = MockServer::start().await;
    says(&other, body(PLEXSONIC)).await;
    asker.settings.set(at(&other.uri()));
    assert_eq!(
        asker.proof.ask_signing_in("owner", "secret").await,
        ServerProof::OtherMusicServer
    );
    assert_eq!(
        pings(&other).await,
        1,
        "a server that named itself is not asked twice"
    );
}

#[tokio::test]
async fn a_server_that_never_proved_itself_and_cannot_be_asked_is_no_answer() {
    let asker = Asker::new(&format!("http://{}", refused_address()));
    assert_eq!(asker.proof.ask().await, ServerProof::NoAnswer);

    let restarting = MockServer::start().await;
    says(&restarting, ResponseTemplate::new(503)).await;
    asker.settings.set(at(&restarting.uri()));
    assert_eq!(asker.proof.ask().await, ServerProof::NoAnswer);
    says(&restarting, body(NAVIDROME)).await;
    assert_eq!(
        asker.proof.ask().await,
        ServerProof::Navidrome,
        "no answer is never kept"
    );
}

#[tokio::test]
async fn callers_that_ask_together_share_one_question() {
    for answer in [body(NAVIDROME), ResponseTemplate::new(503)] {
        let server = MockServer::start().await;
        says(&server, answer.set_delay(Duration::from_millis(150))).await;
        let asker = Asker::new(&server.uri());
        let answers = futures::future::join_all((0..8).map(|_| asker.proof.ask())).await;
        assert!(answers.iter().all(|answer| *answer == answers[0]));
        assert_eq!(pings(&server).await, 1);
    }
}

#[tokio::test]
async fn octos_own_library_asks_nobody() {
    let settings = AppSettings {
        server: ServerSettings {
            mode: ServerMode::Octo,
            ..Default::default()
        },
        ..at("http://plexsonic.invalid")
    };
    let proof = NavidromeProof::new(Arc::new(SettingsStore::for_tests(settings)), default_client());
    assert_eq!(proof.ask().await, ServerProof::Navidrome);
}

#[tokio::test]
async fn forget_clears_kept_answer_for_the_same_address() {
    let server = MockServer::start().await;
    says(&server, body(PLEXSONIC)).await;
    let asker = Asker::new(&server.uri());
    assert_eq!(asker.proof.ask().await, ServerProof::OtherMusicServer);

    says(&server, body(NAVIDROME)).await;
    assert_eq!(
        asker.proof.ask().await,
        ServerProof::OtherMusicServer,
        "kept before forget"
    );
    asker.proof.forget();
    assert_eq!(
        asker.proof.ask().await,
        ServerProof::Navidrome,
        "asked immediately after forget"
    );

    says(&server, body(PLEXSONIC)).await;
    assert_eq!(asker.proof.ask().await, ServerProof::Navidrome);
    asker.proof.forget();
    assert_eq!(asker.proof.ask().await, ServerProof::OtherMusicServer);
}

#[tokio::test]
async fn changing_address_during_a_timed_out_ask_does_not_fail_the_new_address() {
    let slow_old = MockServer::start().await;
    says(
        &slow_old,
        ResponseTemplate::new(503).set_delay(Duration::from_millis(120)),
    )
    .await;
    let fresh_new = MockServer::start().await;
    says(&fresh_new, body(NAVIDROME)).await;

    let asker = Asker::new(&slow_old.uri());
    let first = asker.proof.ask();
    let second = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        asker.settings.set(at(&fresh_new.uri()));
        asker.proof.ask().await
    };
    let (old_answer, new_answer) = tokio::join!(first, second);
    assert_eq!(old_answer, ServerProof::NoAnswer);
    assert_eq!(new_answer, ServerProof::Navidrome);
}

#[tokio::test]
async fn forget_while_ask_is_in_flight_drops_the_stale_answer() {
    let server = MockServer::start().await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = Arc::clone(&calls);
    Mock::given(method("GET"))
        .and(path("/rest/ping"))
        .respond_with(move |_: &wiremock::Request| {
            let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(200)
                    .set_body_string(PLEXSONIC)
                    .set_delay(Duration::from_millis(100))
            } else {
                ResponseTemplate::new(200).set_body_string(NAVIDROME)
            }
        })
        .mount(&server)
        .await;

    let asker = Asker::new(&server.uri());
    let first = asker.proof.ask();
    let second = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        asker.proof.forget();
        asker.proof.ask().await
    };
    let (a, b) = tokio::join!(first, second);
    assert_eq!(a, ServerProof::Navidrome);
    assert_eq!(b, ServerProof::Navidrome);
}
