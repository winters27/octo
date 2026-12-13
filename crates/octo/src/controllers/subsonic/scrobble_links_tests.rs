//! Self-service Last.fm and ListenBrainz links through the real routes, in Octo mode: a person
//! links only themself, a ListenBrainz token ListenBrainz refuses is never kept, unlinking stops
//! the plays going out, and a server with no Last.fm key says so plainly.
//!
//! Last.fm is a small local fake that answers `auth.getSession` for one approved token and takes
//! scrobbles; ListenBrainz is a wiremock server.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{TimeDelta, Utc};
use indexmap::IndexMap;
use octo_core::common::Clock;
use octo_core::settings::{AppSettings, ServerMode, ServerSettings};
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use parking_lot::Mutex;
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::scrobble_links::{LAST_FM_CALLBACK_PATH, NO_LAST_FM_KEY, NOT_OCTO, octo_code};
use super::test_app::*;
use crate::app::AppState;
use crate::http::pipeline::App;
use crate::services::accounts::{CreateUserInput, UserRoles};
use crate::services::last_fm::{LastFmScrobbleService, ScrobbleTime, ScrobbleTuning};
use crate::services::listen_brainz::ListenBrainzService;

const API_KEY: &str = "0123456789abcdef0123456789abcdef";
const SECRET: &str = "s3cr3t";
const APPROVED: &str = "approved-token";
const LEE: &str = "u=lee&p=LeePass12345&v=1.16.1&c=test&f=json";
const SAM: &str = "u=sam&p=SamPass12345&v=1.16.1&c=test&f=json";
const OWNER: &str = "u=owner&p=OwnerPass123!&v=1.16.1&c=test&f=json";

type Call = IndexMap<String, String>;

/// Last.fm as far as linking and scrobbling use it.
#[derive(Default)]
struct FakeLastFm {
    calls: Mutex<Vec<Call>>,
}

impl FakeLastFm {
    fn calls_to(&self, name: &str) -> Vec<Call> {
        self.calls
            .lock()
            .iter()
            .filter(|call| call.get("method").map(String::as_str) == Some(name))
            .cloned()
            .collect()
    }

    async fn serve(self: &Arc<Self>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port");
        let address = listener.local_addr().expect("an address");
        let app = Router::new().fallback(last_fm).with_state(Arc::clone(self));
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{address}/2.0/")
    }
}

async fn last_fm(State(fake): State<Arc<FakeLastFm>>, body: String) -> Response {
    let call: Call = url::form_urlencoded::parse(body.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if !call.contains_key("method") {
        return last_fm_error(3, "Not a Last.fm call");
    }
    fake.calls.lock().push(call.clone());
    let json = match call.get("method").map(String::as_str) {
        Some("auth.getSession") if call.get("token").map(String::as_str) == Some(APPROVED) => {
            r#"{"session":{"name":"lfm-lee","key":"sk-lee","subscriber":0}}"#.to_string()
        }
        Some("auth.getSession") => return last_fm_error(14, "Unauthorized Token"),
        Some("track.scrobble") => {
            let accepted = call.keys().filter(|key| key.starts_with("artist[")).count();
            format!(r#"{{"scrobbles":{{"@attr":{{"accepted":{accepted},"ignored":0}},"scrobble":[]}}}}"#)
        }
        Some("track.updateNowPlaying") => r#"{"nowplaying":{}}"#.to_string(),
        _ => return last_fm_error(3, "Invalid Method"),
    };
    (StatusCode::OK, [("content-type", "application/json")], json).into_response()
}

fn last_fm_error(code: i32, message: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        [("content-type", "application/json")],
        serde_json::json!({ "error": code, "message": message }).to_string(),
    )
        .into_response()
}

struct Fixture {
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    last_fm: Arc<FakeLastFm>,
    listen_brainz: MockServer,
    /// How far the scrobble service's clock runs ahead of the real one.
    clock_ahead: Arc<Mutex<TimeDelta>>,
}

impl Fixture {
    /// Octo mode with the owner, lee and sam; Last.fm's key and secret saved when `with_key`.
    async fn new(with_key: bool) -> Fixture {
        let listen_brainz = MockServer::builder().start().await;
        Mock::given(method("GET"))
            .and(path("/1/validate-token"))
            .and(header("authorization", "Token lee-good"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"valid":true,"user_name":"lee_lb"}"#),
            )
            .mount(&listen_brainz)
            .await;
        Mock::given(method("GET"))
            .and(path("/1/validate-token"))
            .and(header("authorization", "Token lee-bad"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&listen_brainz)
            .await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&listen_brainz)
            .await;
        let last_fm = Arc::new(FakeLastFm::default());
        let last_fm_url = last_fm.serve().await;

        let mut settings = AppSettings {
            server: ServerSettings {
                mode: ServerMode::Octo,
                ..Default::default()
            },
            ..Default::default()
        };
        if with_key {
            settings.last_fm.api_key = API_KEY.into();
            settings.last_fm.api_secret = SECRET.into();
        }
        let lb_url = listen_brainz.uri();
        let clock_ahead = Arc::new(Mutex::new(TimeDelta::zero()));
        let ahead = Arc::clone(&clock_ahead);
        let time = ScrobbleTime {
            clock: Clock::new(move || Utc::now() + *ahead.lock()),
            sleep: ScrobbleTime::system().sleep,
        };
        let state = state_with(settings, |inner| {
            inner.last_fm_scrobbles = Arc::new(LastFmScrobbleService::with_parts(
                reqwest::Client::new(),
                &last_fm_url,
                inner.settings.clone(),
                inner.settings_writer.clone(),
                ScrobbleTuning {
                    retry_delay: TimeDelta::milliseconds(50),
                    ..Default::default()
                },
                time,
            ));
            inner.listen_brainz = Arc::new(
                ListenBrainzService::with_parts(reqwest::Client::new(), &lb_url, inner.settings.clone())
                    .with_pacing(Duration::from_millis(10)),
            );
        });
        state.settings.fix_startup_mode();
        state
            .accounts
            .bootstrap_owner("owner", "OwnerPass123!", None, None)
            .await
            .expect("the owner");
        for (name, password) in [("lee", "LeePass12345"), ("sam", "SamPass12345")] {
            state
                .accounts
                .create_user(CreateUserInput {
                    username: name.to_string(),
                    password: password.to_string(),
                    display_name: name.to_string(),
                    email: format!("{name}@example.com"),
                    is_admin: false,
                    roles: UserRoles::default(),
                    library_ids: vec![],
                })
                .await
                .expect("a listener");
        }
        let app = app(&state);
        Fixture {
            state,
            app,
            last_fm,
            listen_brainz,
            clock_ahead,
        }
    }

    /// Moves the scrobble service's clock forward.
    fn advance(&self, by: TimeDelta) {
        *self.clock_ahead.lock() += by;
    }

    async fn get(&self, uri: &str) -> Reply {
        get(&self.app, uri).await
    }

    async fn post(&self, uri: &str, form: &str) -> Reply {
        send(
            &self.app,
            Method::POST,
            uri,
            &[("content-type", "application/x-www-form-urlencoded")],
            Body::from(form.to_string()),
        )
        .await
    }

    async fn links(&self, auth: &str) -> Value {
        let reply = self.get(&format!("/rest/getScrobbleLinks?{auth}")).await;
        let envelope = reply.envelope();
        assert_eq!(envelope["status"], "ok", "{}", reply.text());
        envelope["scrobbleLinks"].clone()
    }

    /// Starts lee's Last.fm link and answers the one-use code in the address last.fm sends
    /// them back to.
    async fn start_last_fm_link(&self, auth: &str) -> String {
        let reply = self
            .get(&format!(
                "/rest/linkLastFm?{auth}&callbackBase=https%3A%2F%2Fmusic.example&user=sam&username=sam"
            ))
            .await;
        let envelope = reply.envelope();
        assert_eq!(envelope["status"], "ok", "{}", reply.text());
        let url = envelope["lastFmLink"]["url"]
            .as_str()
            .expect("a last.fm page")
            .to_string();
        let parsed = url::Url::parse(&url).expect("an address");
        assert_eq!(parsed.host_str(), Some("www.last.fm"));
        let pairs: IndexMap<String, String> = parsed.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("api_key").map(String::as_str), Some(API_KEY));
        let callback = url::Url::parse(pairs.get("cb").expect("a callback")).expect("a callback address");
        assert_eq!(callback.origin().ascii_serialization(), "https://music.example");
        assert_eq!(callback.path(), LAST_FM_CALLBACK_PATH);
        let code = callback
            .query_pairs()
            .find(|(name, _)| name == "code")
            .map(|(_, value)| value.into_owned())
            .expect("a code");
        assert!(code.len() >= 32, "{code}");
        code
    }

    async fn callback(&self, code: &str, token: &str) -> Reply {
        self.get(&format!("{LAST_FM_CALLBACK_PATH}?code={code}&token={token}"))
            .await
    }

    fn outside_song(&self, title: &str) -> String {
        self.state.external_id_registry.register(SoulseekRouting {
            kind: RoutingKind::Song,
            artist: Some("Bladee".into()),
            title: Some(title.into()),
            album: Some("Icedancer".into()),
            duration: Some(154),
            ..Default::default()
        })
    }

    async fn scrobble(&self, auth: &str, id: &str) {
        let time = Utc::now().timestamp_millis();
        let reply = self
            .get(&format!(
                "/rest/scrobble?{auth}&id={id}&submission=true&time={time}"
            ))
            .await;
        assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    }

    async fn when_idle(&self) {
        let last_fm = Arc::clone(&self.state.last_fm_scrobbles);
        let listen_brainz = Arc::clone(&self.state.listen_brainz);
        until(move || last_fm.outstanding() == 0 && listen_brainz.is_idle()).await;
    }

    async fn listen_brainz_submissions(&self) -> Vec<String> {
        self.listen_brainz
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|request| request.url.path() == "/1/submit-listens")
            .filter_map(|request| {
                request
                    .headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string)
            })
            .collect()
    }
}

/// Waits until `condition` holds: the queues it watches drain as their work finishes.
async fn until(condition: impl Fn() -> bool) {
    for _ in 0..1000 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the condition never held");
}

#[tokio::test]
async fn a_person_links_last_fm_for_themself_only() {
    let f = Fixture::new(true).await;
    let before = f.links(LEE).await;
    assert_eq!(before["lastFm"]["available"], true);
    assert_eq!(before["lastFm"]["linked"], false);
    assert!(before["lastFm"]["message"].is_null());

    let code = f.start_last_fm_link(LEE).await;
    let page = f.callback(&code, APPROVED).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text());
    assert!(
        page.text().contains("Linked to Last.fm as lfm-lee"),
        "{}",
        page.text()
    );
    assert!(!page.text().contains("sk-lee"));
    let asked = f.last_fm.calls_to("auth.getSession");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].get("token").map(String::as_str), Some(APPROVED));

    let lee = f.links(LEE).await;
    assert_eq!(lee["user"], "lee");
    assert_eq!(lee["lastFm"]["linked"], true);
    assert_eq!(lee["lastFm"]["account"], "lfm-lee");
    assert!(!lee.to_string().contains("sk-lee"));
    for other in [SAM, OWNER] {
        let links = f.links(other).await;
        assert_eq!(links["lastFm"]["linked"], false, "{links}");
        assert!(links["lastFm"]["account"].is_null(), "{links}");
    }
    assert!(f.state.last_fm_scrobbles.is_enabled_for("lee"));
    assert!(!f.state.last_fm_scrobbles.is_enabled_for("sam"));

    let again = f.callback(&code, APPROVED).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
    assert!(
        again.text().contains("expired or was already used"),
        "{}",
        again.text()
    );
    assert_eq!(f.last_fm.calls_to("auth.getSession").len(), 1);
}

#[tokio::test]
async fn a_link_needs_a_signed_in_person_and_a_code_octo_gave_out() {
    let f = Fixture::new(true).await;
    let anonymous = f.get("/rest/getScrobbleLinks?v=1.16.1&c=test&f=json").await;
    assert_eq!(anonymous.envelope()["status"], "failed");
    assert_eq!(anonymous.envelope()["error"]["code"], 10);
    let wrong = f
        .get("/rest/linkLastFm?u=lee&p=wrong&v=1.16.1&c=test&f=json")
        .await;
    assert_eq!(wrong.envelope()["error"]["code"], 40);

    let made_up = f.callback(&"ab".repeat(32), APPROVED).await;
    assert_eq!(made_up.status, StatusCode::BAD_REQUEST);
    assert!(f.last_fm.calls_to("auth.getSession").is_empty());
    assert!(!f.state.last_fm_scrobbles.is_enabled_for("lee"));

    let first = f.start_last_fm_link(LEE).await;
    let second = f.start_last_fm_link(LEE).await;
    let replaced = f.callback(&first, APPROVED).await;
    assert_eq!(replaced.status, StatusCode::BAD_REQUEST);
    let refused = f.callback(&second, "never-approved").await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert!(
        refused.text().contains("did not get your approval"),
        "{}",
        refused.text()
    );
    assert!(!f.state.last_fm_scrobbles.is_enabled_for("lee"));
}

#[tokio::test]
async fn a_link_code_stops_working_once_its_lifetime_is_over() {
    let f = Fixture::new(true).await;
    let lifetime = LastFmScrobbleService::WEB_LINK_LIFETIME;

    let in_time = f.start_last_fm_link(SAM).await;
    f.advance(lifetime - TimeDelta::seconds(1));
    let accepted = f.callback(&in_time, APPROVED).await;
    assert_eq!(accepted.status, StatusCode::OK, "{}", accepted.text());
    assert_eq!(f.last_fm.calls_to("auth.getSession").len(), 1);

    let late = f.start_last_fm_link(LEE).await;
    f.advance(lifetime + TimeDelta::seconds(1));
    let refused = f.callback(&late, APPROVED).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.text());
    assert!(
        refused.text().contains("expired or was already used"),
        "{}",
        refused.text()
    );
    assert_eq!(f.last_fm.calls_to("auth.getSession").len(), 1);
    assert!(!f.state.last_fm_scrobbles.is_enabled_for("lee"));
    assert_eq!(f.links(LEE).await["lastFm"]["linked"], false);
}

#[tokio::test]
async fn a_bad_listen_brainz_token_is_refused_and_never_kept() {
    let f = Fixture::new(true).await;
    let bad = f
        .post(&format!("/rest/linkListenBrainz?{LEE}"), "token=lee-bad")
        .await;
    let envelope = bad.envelope();
    assert_eq!(envelope["status"], "failed", "{}", bad.text());
    assert_eq!(envelope["error"]["octoCode"], octo_code::TOKEN_REFUSED);
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("rejected this token"),
        "{envelope}"
    );
    assert!(
        f.state
            .settings
            .current()
            .listen_brainz
            .user_token("lee")
            .is_none()
    );
    assert_eq!(f.links(LEE).await["listenBrainz"]["linked"], false);

    let in_address = f
        .get(&format!("/rest/linkListenBrainz?{LEE}&token=lee-good"))
        .await;
    assert_eq!(in_address.envelope()["status"], "failed");
    assert!(
        f.state
            .settings
            .current()
            .listen_brainz
            .user_token("lee")
            .is_none()
    );

    let good = f
        .post(&format!("/rest/linkListenBrainz?{LEE}"), "token=lee-good")
        .await;
    let envelope = good.envelope();
    assert_eq!(envelope["status"], "ok", "{}", good.text());
    assert_eq!(envelope["scrobbleLink"]["account"], "lee_lb");
    assert!(!good.text().contains("lee-good"));
    let settings = f.state.settings.current();
    assert_eq!(settings.listen_brainz.user_token("lee"), Some("lee-good"));
    assert!(settings.listen_brainz.user_token("sam").is_none());
    assert!(settings.listen_brainz.user_token("owner").is_none());

    let lee = f.get(&format!("/rest/getScrobbleLinks?{LEE}&verify=true")).await;
    assert!(!lee.text().contains("lee-good"), "{}", lee.text());
    let links = &lee.envelope()["scrobbleLinks"]["listenBrainz"];
    assert_eq!(links["linked"], true);
    assert_eq!(links["valid"], true);
    assert_eq!(links["account"], "lee_lb");
    assert_eq!(f.links(SAM).await["listenBrainz"]["linked"], false);
}

#[tokio::test]
async fn a_person_links_the_households_own_listen_server_and_can_name_no_other() {
    let f = Fixture::new(true).await;
    let koito = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/apis/listenbrainz/1/validate-token"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"valid":true,"user_name":"home"}"#))
        .mount(&koito)
        .await;
    Mock::given(method("POST"))
        .and(path("/apis/listenbrainz/1/submit-listens"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status": "ok"}"#))
        .mount(&koito)
        .await;
    let before = f.links(LEE).await["listenBrainz"].clone();
    assert_eq!(before["servers"], json!(["ListenBrainz"]));

    let mut settings = (*f.state.settings.current()).clone();
    settings.listen_brainz.url = koito.uri();
    f.state.settings.set(settings);
    let name = koito.uri().trim_start_matches("http://").to_string();
    assert_eq!(
        f.links(LEE).await["listenBrainz"]["servers"],
        json!(["ListenBrainz", name])
    );

    let elsewhere = f
        .post(
            &format!("/rest/linkListenBrainz?{LEE}"),
            "token=k&server=http%3A%2F%2F127.0.0.1%3A1",
        )
        .await;
    assert_eq!(elsewhere.envelope()["status"], "failed", "{}", elsewhere.text());
    assert!(received(&koito).await.is_empty());

    let linked = f
        .post(
            &format!("/rest/linkListenBrainz?{LEE}"),
            &format!("token=lee-key&server={name}"),
        )
        .await;
    let envelope = linked.envelope();
    assert_eq!(envelope["status"], "ok", "{}", linked.text());
    assert_eq!(envelope["scrobbleLink"]["server"], json!(name));
    assert_eq!(
        f.state.settings.current().listen_brainz.user_url("lee"),
        koito.uri()
    );
    assert_eq!(f.links(LEE).await["listenBrainz"]["server"], json!(name));

    let song = f.outside_song("Be Nice 2 Me");
    f.scrobble(LEE, &song).await;
    f.when_idle().await;
    assert!(f.listen_brainz_submissions().await.is_empty());
    assert!(
        received(&koito)
            .await
            .iter()
            .any(|request| request.url.path().ends_with("/submit-listens"))
    );

    let unlinked = f.post(&format!("/rest/unlinkListenBrainz?{LEE}"), "").await;
    assert_eq!(
        unlinked.envelope()["scrobbleLink"]["message"],
        json!(format!("Unlinked. Your plays are no longer sent to {name}."))
    );
    let settings = f.state.settings.current();
    assert!(settings.listen_brainz.user_urls.is_empty());
    assert!(settings.listen_brainz.user_token("lee").is_none());
}

async fn received(server: &MockServer) -> Vec<wiremock::Request> {
    server.received_requests().await.unwrap_or_default()
}

#[tokio::test]
async fn unlinking_stops_the_plays_going_out() {
    let f = Fixture::new(true).await;
    let code = f.start_last_fm_link(LEE).await;
    assert_eq!(f.callback(&code, APPROVED).await.status, StatusCode::OK);
    let linked = f
        .post(&format!("/rest/linkListenBrainz?{LEE}"), "token=lee-good")
        .await;
    assert_eq!(linked.envelope()["status"], "ok", "{}", linked.text());

    let first = f.outside_song("Be Nice 2 Me");
    f.scrobble(LEE, &first).await;
    f.when_idle().await;
    let sent = f.last_fm.calls_to("track.scrobble");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].get("sk").map(String::as_str), Some("sk-lee"));
    assert_eq!(
        f.listen_brainz_submissions().await,
        vec!["Token lee-good".to_string()]
    );

    let last_fm = f.get(&format!("/rest/unlinkLastFm?{LEE}")).await;
    assert_eq!(last_fm.envelope()["status"], "ok", "{}", last_fm.text());
    let listen_brainz = f.post(&format!("/rest/unlinkListenBrainz?{LEE}"), "").await;
    assert_eq!(
        listen_brainz.envelope()["status"],
        "ok",
        "{}",
        listen_brainz.text()
    );
    let links = f.links(LEE).await;
    assert_eq!(links["lastFm"]["linked"], false);
    assert_eq!(links["listenBrainz"]["linked"], false);
    assert_eq!(links["listenBrainz"]["sharedToken"], false);

    let second = f.outside_song("Obedient");
    f.scrobble(LEE, &second).await;
    f.when_idle().await;
    assert_eq!(f.last_fm.calls_to("track.scrobble").len(), 1);
    assert_eq!(f.listen_brainz_submissions().await.len(), 1);
    assert!(!f.state.last_fm_scrobbles.is_enabled_for("lee"));
    assert!(!f.state.listen_brainz.is_enabled_for("lee"));
}

#[tokio::test]
async fn no_last_fm_key_gives_the_plain_message() {
    let f = Fixture::new(false).await;
    let links = f.links(LEE).await;
    assert_eq!(links["lastFm"]["available"], false);
    assert_eq!(links["lastFm"]["message"], NO_LAST_FM_KEY.others);

    let reply = f.get(&format!("/rest/linkLastFm?{LEE}")).await;
    let envelope = reply.envelope();
    assert_eq!(envelope["status"], "failed");
    assert_eq!(envelope["error"]["octoCode"], octo_code::NO_LAST_FM_KEY);
    assert_eq!(envelope["error"]["message"], NO_LAST_FM_KEY.others);
    assert!(NO_LAST_FM_KEY.others.contains("Ask your admin"));
    assert!(f.last_fm.calls.lock().is_empty());
}

/// An admin is told what to do and where on the dashboard, never to ask an admin.
#[tokio::test]
async fn the_owner_is_told_what_to_do_about_a_missing_last_fm_key() {
    let f = Fixture::new(false).await;
    let links = f.links(OWNER).await;
    assert_eq!(links["lastFm"]["message"], NO_LAST_FM_KEY.admin);
    assert!(!NO_LAST_FM_KEY.admin.contains("Ask"));
    let envelope = f.get(&format!("/rest/linkLastFm?{OWNER}")).await.envelope();
    assert_eq!(envelope["error"]["message"], NO_LAST_FM_KEY.admin);

    let ready = Fixture::new(true).await.links(OWNER).await;
    assert_eq!(ready["lastFm"]["message"], Value::Null, "nothing is missing");
}

#[tokio::test]
async fn navidrome_mode_points_people_to_their_admin_and_an_admin_to_the_dashboard() {
    let nd = MockServer::start().await;
    for (user, admin) in [("winters", true), ("lee", false)] {
        Mock::given(method("GET"))
            .and(path("/rest/getUser"))
            .and(query_param("u", user))
            .respond_with(navidrome_json(&format!(
                r#"{{"subsonic-response":{{"status":"ok","version":"1.16.1","type":"navidrome","user":{{"username":"{user}","adminRole":{admin}}}}}}}"#
            )))
            .mount(&nd)
            .await;
    }
    let state = AppState::for_tests(settings(&nd.uri()));
    state.settings.fix_startup_mode();
    let app = app(&state);
    for (user, words) in [
        ("winters", NOT_OCTO.admin),
        ("lee", NOT_OCTO.others),
        ("nobody", NOT_OCTO.others),
    ] {
        let ask = format!("/rest/getScrobbleLinks?u={user}&p=x&v=1.16.1&c=test&f=json");
        let reply = get(&app, &ask).await;
        let envelope = reply.envelope();
        assert_eq!(envelope["status"], "failed", "{}", reply.text());
        assert_eq!(envelope["error"]["octoCode"], octo_code::NOT_OCTO);
        assert_eq!(envelope["error"]["message"], words, "{user}");
    }
}
