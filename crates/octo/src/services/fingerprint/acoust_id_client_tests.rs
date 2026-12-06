//! Tests for AcoustID by class against a stub: which application key and which user key each call
//! uses, Octo's own key and `off`, AcoustID's error codes at their real statuses, rejected keys set
//! aside and tried again, the turn taken before the timer, held lookups resumed, the account link
//! (Connect, its worker, Cancel, Disconnect, Clear), the record of whether lookups need a user key,
//! and submissions.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use octo_core::settings::{AppSettings, SoulseekSettings};
use serde_json::json;
use tokio::time::Instant;
use wiremock::matchers::{body_string_contains, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;
use crate::services::fingerprint::acoust_id_link::{LINKED_RETRY_FIRST, LINKED_RETRY_MOST, link_file};
use crate::services::fingerprint::acoust_id_rate_limiter::{KeyLane, LookupClass};

const OK: &str = r#"{"status":"ok","results":[{"id":"fp","score":0.97,"recordings":[{"id":"rec-1","title":"Help!","sources":3}]}]}"#;
const OCTO_KEY: &str = "octo-key";

fn error(code: i64) -> String {
    format!(r#"{{"status":"error","error":{{"code":{code},"message":"error {code}"}}}}"#)
}

/// An error answer at the HTTP status AcoustID gives it.
fn refusal(code: i64) -> ResponseTemplate {
    let status = match code {
        13 => 503,
        14 => 429,
        18 => 404,
        19 => 413,
        _ => 400,
    };
    ResponseTemplate::new(status).set_body_string(error(code))
}

fn settings_with(key: &str) -> Arc<SettingsStore> {
    settings_of(key, "")
}

/// Settings with an application key and a pasted user key.
fn settings_of(key: &str, pasted: &str) -> Arc<SettingsStore> {
    Arc::new(SettingsStore::for_tests(AppSettings {
        soulseek: SoulseekSettings {
            acoust_id_api_key: key.into(),
            acoust_id_user_api_key: pasted.into(),
            acoust_id_timeout_seconds: 2,
            ..Default::default()
        },
        ..Default::default()
    }))
}

fn set_pasted(settings: &SettingsStore, pasted: &str) {
    let mut next = (*settings.current()).clone();
    next.soulseek.acoust_id_user_api_key = pasted.into();
    settings.set(next);
}

fn set_app_key(settings: &SettingsStore, key: &str) {
    let mut next = (*settings.current()).clone();
    next.soulseek.acoust_id_api_key = key.into();
    settings.set(next);
}

/// A limiter whose gaps are short enough for a test in real time, with no random spread.
fn quick() -> AcoustIdRateLimiter {
    AcoustIdRateLimiter::with_gaps(Duration::from_millis(10), Duration::from_millis(100)).with_jitter(|| 1.0)
}

fn client_on(
    server: &MockServer,
    settings: &Arc<SettingsStore>,
    limiter: AcoustIdRateLimiter,
    built_in: Option<&str>,
) -> AcoustIdClient {
    client_at(&server.uri(), settings, limiter, built_in)
}

fn client_at(
    base: &str,
    settings: &Arc<SettingsStore>,
    limiter: AcoustIdRateLimiter,
    built_in: Option<&str>,
) -> AcoustIdClient {
    let base = url::Url::parse(&format!("{base}/")).expect("parses");
    let handler = AcoustIdRateLimitHandler::with_base_url(Arc::new(limiter), base);
    AcoustIdClient::with_built_in_key(Arc::new(handler), Arc::clone(settings), built_in)
}

async fn answering(body: &str) -> MockServer {
    answering_with(ResponseTemplate::new(200).set_body_string(body)).await
}

async fn answering_with(response: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/v2/lookup"))
        .respond_with(response)
        .mount(&server)
        .await;
    server
}

async fn bodies(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .expect("recorded")
        .iter()
        .map(|request| String::from_utf8_lossy(&request.body).into_owned())
        .collect()
}

async fn sent_with(server: &MockServer, key: &str) -> usize {
    let wanted = format!("client={key}&");
    bodies(server)
        .await
        .iter()
        .filter(|body| body.starts_with(&wanted))
        .count()
}

fn utc(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("a test time")
        .with_timezone(&Utc)
}

/// A clock standing at `text`.
fn at(text: &'static str) -> Clock {
    Arc::new(move || utc(text))
}

// ---- The fake link calls ------------------------------------------------------------------------

enum Scripted {
    Now(LinkReply),
    Later(tokio::sync::oneshot::Receiver<LinkReply>),
}

/// Link calls answered from a script, each call recorded with its form and when it was made.
/// With nothing scripted a call gets no answer.
#[derive(Default)]
struct FakeLinks {
    sent: Mutex<Vec<(&'static str, String, Instant)>>,
    script: Mutex<VecDeque<(&'static str, Scripted)>>,
    /// The answer a call gets when nothing is scripted for it.
    fallback: Mutex<Vec<(&'static str, LinkReply)>>,
}

impl FakeLinks {
    fn then(&self, call: &'static str, reply: LinkReply) {
        self.script.lock().push_back((call, Scripted::Now(reply)));
    }

    /// The next `call` waits for the answer sent on the returned sender.
    fn later(&self, call: &'static str) -> tokio::sync::oneshot::Sender<LinkReply> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.script.lock().push_back((call, Scripted::Later(rx)));
        tx
    }

    fn always(&self, call: &'static str, reply: LinkReply) {
        self.fallback.lock().push((call, reply));
    }

    fn sent(&self, call: &str) -> Vec<String> {
        self.sent
            .lock()
            .iter()
            .filter(|(name, ..)| *name == call)
            .map(|(_, form, _)| form.clone())
            .collect()
    }

    fn times(&self, call: &str) -> Vec<Instant> {
        self.sent
            .lock()
            .iter()
            .filter(|(name, ..)| *name == call)
            .map(|(.., when)| *when)
            .collect()
    }

    async fn answer(&self, call: &'static str, form: Vec<(String, String)>) -> LinkReply {
        self.sent.lock().push((call, encode_form(&form), Instant::now()));
        let next = {
            let mut script = self.script.lock();
            let at = script.iter().position(|(name, _)| *name == call);
            at.and_then(|at| script.remove(at)).map(|(_, scripted)| scripted)
        };
        match next {
            Some(Scripted::Now(reply)) => reply,
            Some(Scripted::Later(rx)) => rx.await.unwrap_or_default(),
            None => self
                .fallback
                .lock()
                .iter()
                .find(|(name, _)| *name == call)
                .map(|(_, reply)| reply.clone())
                .unwrap_or_default(),
        }
    }
}

#[async_trait]
impl LinkCalls for FakeLinks {
    async fn request_link(&self, _turn: &CallPermit, form: Vec<(String, String)>) -> LinkReply {
        self.answer("request_link", form).await
    }

    async fn link_status(&self, _turn: &CallPermit, form: Vec<(String, String)>) -> LinkReply {
        self.answer("link_status", form).await
    }

    async fn probe(&self, _turn: &CallPermit, form: Vec<(String, String)>) -> LinkReply {
        self.answer("probe", form).await
    }
}

fn reply(status: u16, doc: serde_json::Value) -> LinkReply {
    LinkReply {
        status: Some(status),
        doc: Some(doc),
    }
}

/// `request_link`'s answer with a new key.
fn linked(key: &str) -> LinkReply {
    reply(
        200,
        json!({"status": "ok", "user": {"apikey": key, "link": {
            "code": "ABC123", "url": "https://acoustid.org/link?code=ABC123",
            "expires": "2026-12-01T00:15:00+00:00"}}}),
    )
}

/// `link_status`'s answer.
fn word(state: &str) -> LinkReply {
    reply(200, json!({"status": "ok", "key": {"state": state}}))
}

fn refused_reply(status: u16, code: i64, message: &str) -> LinkReply {
    reply(
        status,
        json!({"status": "error", "error": {"code": code, "message": message}}),
    )
}

fn with_links(client: AcoustIdClient) -> (Arc<AcoustIdClient>, Arc<FakeLinks>) {
    let links = Arc::new(FakeLinks::default());
    let client = client.with_link_calls(links.clone());
    (Arc::new(client), links)
}

/// Connects the account through the fake, approved at its first question.
async fn approve(client: &AcoustIdClient, links: &FakeLinks, key: &str) {
    links.then("request_link", linked(key));
    client.connect(None).await.expect("connects");
    links.then("link_status", word("approved"));
    assert!(client.poll_once().await.is_ok());
    assert_eq!(client.keys.link.state().kind(), LinkKind::Approved);
}

/// What a listener hears next, within `within`; a test never waits on it forever. Tests on paused
/// time pass at least the time their work waits there.
async fn hear(heard: &mut tokio::sync::mpsc::UnboundedReceiver<bool>, within: Duration) -> Option<bool> {
    tokio::time::timeout(within, heard.recv())
        .await
        .expect("heard in time")
}

const SOON: Duration = Duration::from_secs(10);

fn listen(client: &AcoustIdClient) -> tokio::sync::mpsc::UnboundedReceiver<bool> {
    let (tx, heard) = tokio::sync::mpsc::unbounded_channel();
    client.subscribe_on(Arc::new(move |on| {
        let _ = tx.send(on);
    }));
    heard
}

/// Waits until `count` says the work happened.
async fn until(mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done() {
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the work happened in time");
}

fn items() -> [AcoustIdSubmission; 1] {
    [AcoustIdSubmission {
        fingerprint: "AQAD".into(),
        duration_seconds: 200,
        recording_id: "mbid".into(),
        file_format: None,
    }]
}

// ---- Application keys ---------------------------------------------------------------------------

/// A blank key looks up with Octo's own key; `off` turns AcoustID off with nothing sent.
#[tokio::test]
async fn a_blank_key_uses_octos_own_and_off_turns_acoustid_off() {
    let server = answering(OK).await;
    let blank = settings_with("");
    let client = client_on(&server, &blank, quick(), Some(OCTO_KEY));
    assert!(client.is_on());
    let outcome = client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    assert!(matches!(outcome, AcoustIdOutcome::Answered(_)), "{outcome:?}");
    assert_eq!(sent_with(&server, OCTO_KEY).await, 1);

    let off = settings_with("off");
    let client = client_on(&server, &off, quick(), Some(OCTO_KEY));
    assert!(!client.is_on());
    assert_eq!(
        client.lookup_answer(LookupClass::Heart, "AQAD", 200).await,
        AcoustIdOutcome::Off
    );
    assert_eq!(client.key_for(LookupClass::Bulk), None);
    assert_eq!(server.received_requests().await.expect("recorded").len(), 1);
}

/// Octo's own key counts only once it is set: until then an install without a key of its own has
/// AcoustID off.
#[tokio::test]
async fn octos_own_key_counts_as_off_until_it_is_set() {
    let server = answering(OK).await;
    let keyless = settings_with("");
    let unset = client_on(&server, &keyless, quick(), None);
    assert!(!unset.is_on());
    assert_eq!(
        unset.lookup_answer(LookupClass::Heart, "AQAD", 200).await,
        AcoustIdOutcome::Off
    );
    assert!(server.received_requests().await.expect("recorded").is_empty());
    let built = AcoustIdClient::new(
        Arc::new(AcoustIdRateLimitHandler::new(Arc::new(quick()))),
        Arc::clone(&keyless),
    );
    assert_eq!(
        built.is_on(),
        !octo_core::settings::soulseek::OCTO_ACOUSTID_APPLICATION_KEY
            .trim()
            .is_empty()
    );
}

/// One person's calls read the heart key and bulk work the bulk key: with a key of the user's
/// own both use it, without one both use Octo's own, bulk work at its own lowest place, and a
/// family request uses the heart key.
#[tokio::test]
async fn heart_and_bulk_calls_read_their_keys() {
    let server = answering(OK).await;
    let own = settings_with("user-key");
    let client = client_on(&server, &own, quick(), Some(OCTO_KEY));
    for class in [LookupClass::Heart, LookupClass::Family, LookupClass::Bulk] {
        assert_eq!(client.key_for(class).as_deref(), Some("user-key"), "{class:?}");
        client.lookup_answer(class, "AQAD", 200).await;
    }
    assert_eq!(sent_with(&server, "user-key").await, 3);

    let keyless = settings_with("");
    let limiter = quick();
    let client = client_on(&server, &keyless, limiter, Some(OCTO_KEY));
    assert_eq!(
        client.key_for(LookupClass::Family),
        client.key_for(LookupClass::Heart)
    );
    let start = std::time::Instant::now();
    client.lookup_answer(LookupClass::Bulk, "AQAD", 200).await;
    client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    client.lookup_answer(LookupClass::Bulk, "AQAD", 200).await;
    assert!(start.elapsed() >= Duration::from_millis(100), "the bulk gap");
    assert_eq!(sent_with(&server, OCTO_KEY).await, 3);
}

/// Codes 4, 12, 16 and 17, at AcoustID's own status, set the key aside: the user's key is not
/// asked again and Octo's own is used; once both are rejected AcoustID is off, and any settings
/// change tries them again.
#[tokio::test]
async fn rejected_keys_are_set_aside_until_the_settings_change() {
    for code in [4, 12, 16, 17] {
        let server = MockServer::start().await;
        Mock::given(path("/v2/lookup"))
            .and(body_string_contains("client=user-key&"))
            .respond_with(refusal(code))
            .mount(&server)
            .await;
        Mock::given(path("/v2/lookup"))
            .respond_with(ResponseTemplate::new(200).set_body_string(OK))
            .mount(&server)
            .await;
        let settings = settings_with("user-key");
        let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));
        for _ in 0..2 {
            let outcome = client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
            assert!(
                matches!(outcome, AcoustIdOutcome::Answered(_)),
                "{code}: {outcome:?}"
            );
        }
        assert_eq!(sent_with(&server, "user-key").await, 1, "{code}");
        assert_eq!(sent_with(&server, OCTO_KEY).await, 2, "{code}");
        settings.set((*settings.current()).clone());
        client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
        assert_eq!(sent_with(&server, "user-key").await, 2, "{code}: tried again");
    }

    // Every application key refused gives Off, with one request per key.
    let server = answering_with(refusal(4)).await;
    let settings = settings_with("user-key");
    let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));
    let mut heard = listen(&client);
    assert_eq!(
        client.lookup_answer(LookupClass::Heart, "AQAD", 200).await,
        AcoustIdOutcome::Off
    );
    assert!(!client.is_on());
    assert_eq!(hear(&mut heard, SOON).await, Some(false));
    assert_eq!(
        client.lookup_answer(LookupClass::Heart, "AQAD", 200).await,
        AcoustIdOutcome::Off
    );
    assert_eq!(server.received_requests().await.expect("recorded").len(), 2);
    settings.set((*settings.current()).clone());
    let back = tokio::time::timeout(Duration::from_secs(5), heard.recv()).await;
    assert_eq!(back.expect("heard in time"), Some(true));
    assert!(client.is_on());
}

/// The older lookup reads AcoustID's error codes at the 400 they come with: code 4 sets the key
/// aside.
#[tokio::test]
async fn the_older_lookup_reads_code_4_at_its_400() {
    let server = answering_with(refusal(4)).await;
    let settings = settings_with("user-key");
    let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));
    let lookup = client
        .lookup("user-key", "AQAD", 200, 2)
        .await
        .expect("an answer");
    assert!(!lookup.is_ok);
    assert_eq!(client.key_for(LookupClass::Heart).as_deref(), Some(OCTO_KEY));
}

/// What the dashboard reads of Octo's own key: whether this build carries one, whether an
/// import's songs are checked with it (only while the user has no key of their own), and whether
/// AcoustID refused it, which lasts until the settings change.
#[tokio::test]
async fn the_dashboard_reads_whether_octos_own_key_is_there_used_for_imports_or_refused() {
    let server = answering_with(refusal(4)).await;
    let keyless = settings_with("");
    let none = client_on(&server, &keyless, quick(), None);
    assert!(!none.has_built_in_key());
    assert!(!none.bulk_on_built_in_key());
    assert!(!none.built_in_key_refused());

    let client = client_on(&server, &keyless, quick(), Some(OCTO_KEY));
    assert!(client.has_built_in_key());
    assert!(client.bulk_on_built_in_key(), "no key of the user's own");
    assert!(!client.built_in_key_refused());

    client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    assert!(client.built_in_key_refused());
    assert!(!client.bulk_on_built_in_key(), "a refused key checks nothing");
    keyless.set((*keyless.current()).clone());
    assert!(
        !client.built_in_key_refused(),
        "tried again after a settings change"
    );

    let own = settings_with("user-key");
    let with_own = client_on(&server, &own, quick(), Some(OCTO_KEY));
    assert!(
        !with_own.bulk_on_built_in_key(),
        "the user's own key checks imports"
    );
}

/// The `off` setting saved is heard by every listener, with no call made.
#[tokio::test]
async fn turning_acoustid_off_is_heard_without_a_call() {
    let server = answering(OK).await;
    let settings = settings_with("user-key");
    let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));
    let mut heard = listen(&client);
    let mut off = (*settings.current()).clone();
    off.soulseek.acoust_id_api_key = "off".into();
    settings.set(off);
    let heard_off = tokio::time::timeout(Duration::from_secs(5), heard.recv()).await;
    assert_eq!(heard_off.expect("heard in time"), Some(false));
    assert!(server.received_requests().await.expect("recorded").is_empty());
}

// ---- Error codes ------------------------------------------------------------------------------

/// Codes for one fingerprint AcoustID cannot check, at their own status, are that fingerprint
/// unreadable: never "no entry", never sent again, the key untouched.
#[tokio::test]
async fn codes_for_one_fingerprint_are_unreadable_and_never_sent_again() {
    for code in [1, 3, 7, 8, 9, 10, 11, 19] {
        let server = answering_with(refusal(code)).await;
        let settings = settings_with("user-key");
        let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));
        assert_eq!(
            client.lookup_answer(LookupClass::Heart, "AQAD", 200).await,
            AcoustIdOutcome::Unreadable { code: Some(code) },
            "{code}"
        );
        assert_eq!(
            server.received_requests().await.expect("recorded").len(),
            1,
            "{code}"
        );
        assert_eq!(client.key_for(LookupClass::Heart).as_deref(), Some("user-key"));
        assert_eq!(
            client.http.limiter().gap(KeyLane::User, LookupClass::Heart),
            AcoustIdRateLimiter::USER_GAP,
            "{code}: an answer"
        );
    }
}

/// Codes that say nothing of the file (2, 20, 6 with no user key sent, one AcoustID does not list,
/// none) are Busy, never Unreadable and never Off: one alone changes no pace, a second in a row on
/// the lane backs it off once.
#[tokio::test]
async fn codes_that_say_nothing_of_the_file_are_busy_and_two_in_a_row_back_the_lane_off() {
    let mut cases: Vec<(ResponseTemplate, String)> = [2, 20, 6, 99]
        .into_iter()
        .map(|code| (refusal(code), format!("code {code}")))
        .collect();
    cases.push((
        ResponseTemplate::new(400).set_body_string(r#"{"status":"error"}"#),
        "no code".into(),
    ));
    for (response, name) in cases {
        let server = answering_with(response).await;
        let settings = settings_with("");
        let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));
        let floor = Duration::from_millis(10);
        assert_eq!(
            client.lookup_answer(LookupClass::Heart, "AQAD", 200).await,
            AcoustIdOutcome::Busy,
            "{name}"
        );
        assert_eq!(
            client.http.limiter().gap(KeyLane::BuiltIn, LookupClass::Heart),
            floor,
            "{name}: one alone changes no pace"
        );
        assert!(client.is_on(), "{name}");
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert_eq!(
            client.lookup_answer(LookupClass::Heart, "AQAD", 200).await,
            AcoustIdOutcome::Busy,
            "{name}"
        );
        assert_eq!(
            client.http.limiter().gap(KeyLane::BuiltIn, LookupClass::Heart),
            floor * 2,
            "{name}: the second backs the lane off once"
        );
    }
}

/// Codes 5, 13 and 14, a 429, a 500 (with or without code 5 inside it), a 503, a body that cannot
/// be read and a timeout are Busy, and back the lane off: overloads and outages both.
#[tokio::test]
async fn busy_answers_are_busy_and_back_the_lane_off() {
    let cases: Vec<(ResponseTemplate, &str)> = vec![
        (ResponseTemplate::new(200).set_body_string(error(5)), "code 5"),
        (refusal(13), "code 13"),
        (refusal(14), "code 14"),
        (ResponseTemplate::new(429), "429"),
        (ResponseTemplate::new(500), "500"),
        (
            ResponseTemplate::new(500).set_body_string(error(5)),
            "code 5 in a 500",
        ),
        (ResponseTemplate::new(503), "503"),
        (ResponseTemplate::new(200).set_body_string("not json"), "not json"),
        (
            ResponseTemplate::new(200)
                .set_body_string(OK)
                .set_delay(Duration::from_secs(3)),
            "a timeout",
        ),
    ];
    for (response, name) in cases {
        let server = answering_with(response).await;
        let settings = settings_with("");
        let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));
        assert_eq!(
            client.lookup_answer(LookupClass::Heart, "AQAD", 200).await,
            AcoustIdOutcome::Busy,
            "{name}"
        );
        assert_eq!(
            client.http.limiter().gap(KeyLane::BuiltIn, LookupClass::Heart),
            Duration::from_millis(20),
            "{name}"
        );
        assert!(client.is_on(), "{name}: a busy answer never sets a key aside");
    }
}

/// Answers sent one after another by a stub: each call takes the next.
struct Series {
    answers: Vec<ResponseTemplate>,
    next: AtomicUsize,
}

impl Respond for Series {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let at = self.next.fetch_add(1, Ordering::SeqCst);
        self.answers[at.min(self.answers.len() - 1)].clone()
    }
}

async fn series(answers: Vec<ResponseTemplate>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/v2/lookup"))
        .respond_with(Series {
            answers,
            next: AtomicUsize::new(0),
        })
        .mount(&server)
        .await;
    server
}

/// Against a stub answering 429, the gap doubles past where an outage stops; against one
/// answering 503 it stops at the outage cap; answers halve it again. On both lanes.
#[tokio::test]
async fn the_429_and_503_stubs_set_the_gap_series_on_both_lanes() {
    let ms = |values: &[u64]| {
        values
            .iter()
            .map(|v| Duration::from_millis(*v))
            .collect::<Vec<_>>()
    };
    let mut answers = vec![ResponseTemplate::new(429); 7];
    answers.push(ResponseTemplate::new(200).set_body_string(OK));
    let server = series(answers).await;
    let settings = settings_with("");
    let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));
    // A backed-off heart lookup never waits for its turn, so each is sent once its turn is due.
    let due = |client: &AcoustIdClient, lane: KeyLane| {
        tokio::time::sleep(client.http.limiter().gap(lane, LookupClass::Heart) + Duration::from_millis(5))
    };
    let mut gaps = Vec::new();
    for _ in 0..8 {
        due(&client, KeyLane::BuiltIn).await;
        client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
        gaps.push(client.http.limiter().gap(KeyLane::BuiltIn, LookupClass::Heart));
    }
    assert_eq!(gaps, ms(&[20, 40, 80, 160, 320, 640, 1280, 640]));

    let mut answers = vec![ResponseTemplate::new(503); 7];
    answers.push(ResponseTemplate::new(200).set_body_string(OK));
    let server = series(answers).await;
    let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));
    let mut gaps = Vec::new();
    for _ in 0..8 {
        due(&client, KeyLane::BuiltIn).await;
        client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
        gaps.push(client.http.limiter().gap(KeyLane::BuiltIn, LookupClass::Heart));
    }
    // The person outage cap scaled with the 10 ms floor: 64 s for 2 s.
    assert_eq!(gaps, ms(&[20, 40, 80, 160, 320, 320, 320, 160]));

    let server = series(vec![
        ResponseTemplate::new(503),
        ResponseTemplate::new(429),
        ResponseTemplate::new(200).set_body_string(OK),
    ])
    .await;
    let own = settings_with("user-key");
    let client = client_on(&server, &own, quick(), Some(OCTO_KEY));
    let floor = AcoustIdRateLimiter::USER_GAP;
    let mut gaps = Vec::new();
    for _ in 0..3 {
        due(&client, KeyLane::User).await;
        client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
        gaps.push(client.http.limiter().gap(KeyLane::User, LookupClass::Heart));
    }
    assert_eq!(gaps, [floor * 2, floor * 4, floor * 2]);
}

/// The turn comes before the timer: six heart lookups queued at once on a long gap all get their
/// answers, though the last waits longer than the timeout.
#[tokio::test]
async fn queued_lookups_on_a_long_gap_never_time_out_waiting() {
    let server = answering(OK).await;
    let settings = settings_with("");
    let limiter = AcoustIdRateLimiter::with_gaps(Duration::from_millis(600), Duration::from_secs(20))
        .with_jitter(|| 1.0);
    let client = Arc::new(client_on(&server, &settings, limiter, Some(OCTO_KEY)));
    let start = std::time::Instant::now();
    let lookups = (0..6).map(|_| {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.lookup_answer(LookupClass::Heart, "AQAD", 200).await })
    });
    for lookup in futures::future::join_all(lookups).await {
        let outcome = lookup.expect("the lookup ran");
        assert!(matches!(outcome, AcoustIdOutcome::Answered(_)), "{outcome:?}");
    }
    assert!(start.elapsed() >= Duration::from_secs(3), "{:?}", start.elapsed());
}

/// A turn that is not free at once is None at once when the caller cannot wait, with nothing sent.
#[tokio::test]
async fn a_lookup_only_if_free_sends_nothing_when_no_turn_is_free() {
    let server = answering(OK).await;
    let settings = settings_with("");
    let limiter = AcoustIdRateLimiter::with_gaps(Duration::from_secs(5), Duration::from_secs(20));
    let client = client_on(&server, &settings, limiter, Some(OCTO_KEY));
    let first = client.lookup_answer_if_free(LookupClass::Bulk, "AQAD", 200).await;
    assert!(matches!(first, Some(AcoustIdOutcome::Answered(_))), "{first:?}");
    let start = std::time::Instant::now();
    assert_eq!(
        client.lookup_answer_if_free(LookupClass::Bulk, "AQAD", 200).await,
        None
    );
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(server.received_requests().await.expect("recorded").len(), 1);
}

/// An idle install's held lookups resume on their own once the stub recovers: each held lookup
/// is sent again at the lane's gap, a busy answer backs it off, and the answer that finally comes
/// wakes the next held lookup.
#[tokio::test]
async fn an_idle_installs_held_lookups_resume_when_acoustid_recovers() {
    let server = series(vec![
        ResponseTemplate::new(503),
        ResponseTemplate::new(503),
        ResponseTemplate::new(503),
        ResponseTemplate::new(200).set_body_string(OK),
    ])
    .await;
    let settings = settings_with("");
    let client = Arc::new(client_on(&server, &settings, quick(), Some(OCTO_KEY)));
    let (done, mut answered) = tokio::sync::mpsc::unbounded_channel::<u32>();

    fn ask(client: Arc<AcoustIdClient>, n: u32, done: tokio::sync::mpsc::UnboundedSender<u32>) {
        tokio::spawn(async move {
            match client.lookup_answer(LookupClass::Heart, "AQAD", 200).await {
                AcoustIdOutcome::Busy => {
                    let again = Arc::clone(&client);
                    client.hold_lookup(Box::new(move || ask(again, n, done)));
                }
                _ => {
                    let _ = done.send(n);
                }
            }
        });
    }
    ask(Arc::clone(&client), 1, done.clone());
    // The second waits held from the start, behind the first.
    let (second, second_done) = (Arc::clone(&client), done.clone());
    client.hold_lookup(Box::new(move || ask(second, 2, second_done)));
    let mut finished = Vec::new();
    for _ in 0..2 {
        let n = tokio::time::timeout(Duration::from_secs(5), answered.recv())
            .await
            .expect("answered in time")
            .expect("an answer");
        finished.push(n);
    }
    finished.sort();
    assert_eq!(finished, [1, 2]);
    assert_eq!(server.received_requests().await.expect("recorded").len(), 5);
}

// ---- User keys --------------------------------------------------------------------------------

/// Both lookup paths, the recording list and a submission carry the pasted user key, trimmed; a
/// submission with only Octo's application key goes on Octo's lane at the bulk place.
#[tokio::test]
async fn every_call_carries_the_pasted_user_key() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/v2/lookup"))
        .respond_with(ResponseTemplate::new(200).set_body_string(OK))
        .mount(&server)
        .await;
    Mock::given(path("/v2/track/list_by_mbid"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok","tracks":[{"id":"t1"}]}"#))
        .mount(&server)
        .await;
    Mock::given(path("/v2/submit"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
        .mount(&server)
        .await;
    let settings = settings_of("", "  person \n");
    let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));

    assert_eq!(
        client.submit_keys(),
        Some((OCTO_KEY.to_string(), KeyLane::BuiltIn))
    );
    assert_eq!(client.submit(&items(), 2).await, SubmitEnd::Accepted);
    client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    client.lookup(OCTO_KEY, "AQAD", 200, 2).await.expect("an answer");
    let tracks = client.tracks_of_recording(OCTO_KEY, "mbid-1", 2).await;
    assert_eq!(tracks, Some(vec!["t1".to_string()]));

    let sent = bodies(&server).await;
    assert_eq!(sent.len(), 4);
    assert!(
        sent[0].starts_with("client=octo-key&user=person&format=json&clientversion="),
        "{}",
        sent[0]
    );
    assert!(
        sent[1].starts_with("client=octo-key&user=person&format=json&duration=200"),
        "{}",
        sent[1]
    );
    assert!(
        sent[2].starts_with("client=octo-key&user=person&format=json&duration=200"),
        "{}",
        sent[2]
    );
    assert_eq!(sent[3], "client=octo-key&user=person&format=json&mbid=mbid-1");
}

/// A connected key goes only with the application key it was connected through: once the owner
/// saves an application key of their own, lookups go with that key and no user key, the view says
/// so, and the key's state is still asked with Octo's key.
#[tokio::test]
async fn a_connected_key_goes_only_with_its_own_application_key() {
    let server = answering(OK).await;
    let settings = settings_with("");
    let (client, links) = with_links(client_on(&server, &settings, quick(), Some(OCTO_KEY)));
    approve(&client, &links, "K1").await;
    assert_eq!(client.link_view().state, "connected");
    client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    assert!(bodies(&server).await[0].starts_with("client=octo-key&user=K1&"));

    set_app_key(&settings, "own-key");
    assert_eq!(client.link_view().state, "otherApp");
    client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    assert!(bodies(&server).await[1].starts_with("client=own-key&format=json&"));
    client.keys.check.notify_one();
    links.then("link_status", word("approved"));
    assert!(client.check_once().await.is_ok());
    assert_eq!(
        links.sent("link_status").last().map(String::as_str),
        Some("client=octo-key&user=K1&format=json")
    );
}

/// The pasted key comes before the connected one; once AcoustID refuses the pasted key, the
/// connected one is used.
#[tokio::test]
async fn the_pasted_key_comes_first_and_the_connected_one_after_it_is_refused() {
    let server = MockServer::start().await;
    Mock::given(path("/v2/lookup"))
        .and(body_string_contains("user=pasted"))
        .respond_with(refusal(6))
        .mount(&server)
        .await;
    Mock::given(path("/v2/lookup"))
        .respond_with(ResponseTemplate::new(200).set_body_string(OK))
        .mount(&server)
        .await;
    let settings = settings_of("", "pasted");
    let (client, links) = with_links(client_on(&server, &settings, quick(), Some(OCTO_KEY)));
    approve(&client, &links, "K1").await;
    assert_eq!(client.link_view().state, "pasted");
    let outcome = client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    assert!(matches!(outcome, AcoustIdOutcome::Answered(_)), "{outcome:?}");
    let sent = bodies(&server).await;
    assert_eq!(sent.len(), 2);
    assert!(sent[0].starts_with("client=octo-key&user=pasted&"));
    assert!(sent[1].starts_with("client=octo-key&user=K1&"));
    assert_eq!(client.link_view().state, "connected");
    assert!(client.link_view().pasted_refused);
}

/// Code 6 with the pasted key: the call goes again without it and is answered; submissions stop
/// for that key; an unrelated save keeps it refused; another pasted value ends it.
#[tokio::test]
async fn a_refused_pasted_key_is_marked_and_the_call_goes_on_without_it() {
    let server = MockServer::start().await;
    Mock::given(path("/v2/lookup"))
        .and(body_string_contains("user=bad"))
        .respond_with(refusal(6))
        .mount(&server)
        .await;
    Mock::given(path("/v2/lookup"))
        .respond_with(ResponseTemplate::new(200).set_body_string(OK))
        .mount(&server)
        .await;
    let settings = settings_of("", "bad");
    let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));
    let outcome = client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    assert!(matches!(outcome, AcoustIdOutcome::Answered(_)), "{outcome:?}");
    assert!(client.submission_key_refused());
    assert_eq!(client.submit_keys(), None);
    settings.set((*settings.current()).clone());
    assert!(client.submission_key_refused(), "an unrelated save");
    client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    set_pasted(&settings, "good");
    assert!(!client.submission_key_refused());
    client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    let sent = bodies(&server).await;
    assert_eq!(sent.len(), 4);
    assert!(sent[0].contains("user=bad"));
    assert!(!sent[1].contains("user="));
    assert!(!sent[2].contains("user="));
    assert!(sent[3].contains("user=good"));
}

/// A 6 that comes back for a key replaced while the call was out marks the key that call sent,
/// never the new one.
#[tokio::test]
async fn a_late_6_for_an_old_pasted_key_does_not_mark_the_new_one() {
    let server = MockServer::start().await;
    Mock::given(path("/v2/lookup"))
        .and(body_string_contains("user=old"))
        .respond_with(refusal(6).set_delay(Duration::from_millis(300)))
        .mount(&server)
        .await;
    Mock::given(path("/v2/lookup"))
        .respond_with(ResponseTemplate::new(200).set_body_string(OK))
        .mount(&server)
        .await;
    let settings = settings_of("", "old");
    let client = Arc::new(client_on(&server, &settings, quick(), Some(OCTO_KEY)));
    let asking = Arc::clone(&client);
    let lookup = tokio::spawn(async move { asking.lookup_answer(LookupClass::Heart, "AQAD", 200).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while server.received_requests().await.expect("recorded").is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("sent in time");
    set_pasted(&settings, "new");
    let outcome = lookup.await.expect("ran");
    assert!(matches!(outcome, AcoustIdOutcome::Answered(_)), "{outcome:?}");
    assert!(!client.submission_key_refused());
    assert!(bodies(&server).await[1].contains("user=new"));
}

/// Every try ends on a refused user key (a new pasted key saved each time): five requests, then
/// Busy, never Off.
#[tokio::test]
async fn an_exhausted_lookup_loop_returns_busy() {
    struct NewKeyEachTime {
        settings: Arc<SettingsStore>,
        n: AtomicUsize,
    }
    impl Respond for NewKeyEachTime {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            let n = self.n.fetch_add(1, Ordering::SeqCst);
            set_pasted(&self.settings, &format!("key-{n}"));
            refusal(6)
        }
    }
    let settings = settings_of("", "key-start");
    let server = MockServer::start().await;
    Mock::given(path("/v2/lookup"))
        .respond_with(NewKeyEachTime {
            settings: Arc::clone(&settings),
            n: AtomicUsize::new(0),
        })
        .mount(&server)
        .await;
    let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));
    assert_eq!(
        client.lookup_answer(LookupClass::Heart, "AQAD", 200).await,
        AcoustIdOutcome::Busy
    );
    assert_eq!(server.received_requests().await.expect("recorded").len(), 5);
    assert!(client.is_on());
}

/// Code 6 on the connected key, several calls at once: it is set aside once (its wait doubled
/// once), one check is asked for, AcoustID's "approved" keeps it set aside until its retry time,
/// "revoked" ends the link. Repeated refusals at the current retry time double the wait up to six
/// hours.
#[tokio::test]
async fn a_refused_connected_key_is_set_aside_once_and_checked_once() {
    let server = MockServer::start().await;
    Mock::given(path("/v2/lookup"))
        .and(body_string_contains("user=K1"))
        .respond_with(refusal(6).set_delay(Duration::from_millis(100)))
        .mount(&server)
        .await;
    Mock::given(path("/v2/lookup"))
        .respond_with(ResponseTemplate::new(200).set_body_string(OK))
        .mount(&server)
        .await;
    // Octo's lane sends the three 10 ms apart, all before the first refusal comes back.
    let settings = settings_with("");
    let (client, links) = with_links(client_on(&server, &settings, quick(), Some(OCTO_KEY)));
    approve(&client, &links, "K1").await;
    let lookups = (0..3).map(|_| {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.lookup_answer(LookupClass::Heart, "AQAD", 200).await })
    });
    for lookup in futures::future::join_all(lookups).await {
        let outcome = lookup.expect("ran");
        assert!(matches!(outcome, AcoustIdOutcome::Answered(_)), "{outcome:?}");
    }
    assert_eq!(
        bodies(&server)
            .await
            .iter()
            .filter(|body| body.contains("user=K1"))
            .count(),
        3
    );
    let refused = client.keys.refused_linked.lock().expect("set aside");
    assert_eq!(refused.wait, LINKED_RETRY_FIRST, "doubled once, not three times");
    assert_eq!(client.link_view().state, "notTaking");
    tokio::time::timeout(Duration::from_secs(1), client.keys.check.notified())
        .await
        .expect("a check was asked for");
    let again = futures::FutureExt::now_or_never(client.keys.check.notified());
    assert!(again.is_none(), "one check for many refusals");

    links.then("link_status", word("approved"));
    assert!(client.check_once().await.is_ok());
    assert_eq!(
        client.link_view().state,
        "notTaking",
        "still set aside until its retry time"
    );
    links.then("link_status", word("revoked"));
    assert!(client.check_once().await.is_ok());
    assert_eq!(client.link_view().state, "revoked");
    assert!(client.link_view().was_approved);

    let chosen = |seen| Chosen::Linked {
        key: "K2".into(),
        seen_retry: seen,
    };
    client.keys.refuse_user_key(&chosen(None));
    let mut waits = Vec::new();
    for _ in 0..7 {
        let current = client.keys.refused_linked.lock().expect("set aside");
        client.keys.refuse_user_key(&chosen(Some(current.retry_at)));
        waits.push(client.keys.refused_linked.lock().expect("set aside").wait);
    }
    assert_eq!(waits.last(), Some(&LINKED_RETRY_MOST));
    assert_eq!(waits[0], LINKED_RETRY_FIRST * 2);
}

// ---- Code 21: a user key is needed ------------------------------------------------------------

/// Code 21 at its 400: Off, AcoustID off for every class with the listeners told, until a user
/// key is usable. An unrelated save and a Connect into a waiting link change nothing and send no
/// lookup; the approval turns AcoustID on and the next lookup carries the key.
#[tokio::test]
async fn code_21_turns_acoustid_off_until_a_user_key_is_usable() {
    let server = MockServer::start().await;
    Mock::given(path("/v2/lookup"))
        .and(body_string_contains("user="))
        .respond_with(ResponseTemplate::new(200).set_body_string(OK))
        .mount(&server)
        .await;
    Mock::given(path("/v2/lookup"))
        .respond_with(refusal(21))
        .mount(&server)
        .await;
    let settings = settings_with("");
    let (client, links) = with_links(client_on(&server, &settings, quick(), Some(OCTO_KEY)));
    let mut heard = listen(&client);
    assert_eq!(
        client.lookup_answer(LookupClass::Heart, "AQAD", 200).await,
        AcoustIdOutcome::Off
    );
    assert!(!client.is_on());
    assert!(client.needs_user_key());
    for class in [
        LookupClass::Heart,
        LookupClass::Person,
        LookupClass::Family,
        LookupClass::Bulk,
    ] {
        assert_eq!(client.key_for(class), None, "{class:?}");
    }
    assert_eq!(hear(&mut heard, SOON).await, Some(false));

    settings.set((*settings.current()).clone());
    links.then("request_link", linked("K1"));
    assert_eq!(client.connect(None).await.expect("connects").state, "pending");
    client.keys.note();
    assert_eq!(
        client.lookup_answer(LookupClass::Heart, "AQAD", 200).await,
        AcoustIdOutcome::Off
    );
    assert_eq!(server.received_requests().await.expect("recorded").len(), 1);
    assert!(heard.try_recv().is_err(), "nothing flipped");

    links.then("link_status", word("approved"));
    assert!(client.poll_once().await.is_ok());
    assert_eq!(hear(&mut heard, SOON).await, Some(true));
    let outcome = client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    assert!(matches!(outcome, AcoustIdOutcome::Answered(_)), "{outcome:?}");
    assert!(bodies(&server).await[1].starts_with("client=octo-key&user=K1&"));
}

/// The notes a final clip check keeps are read from a lookup's outcome: code 21 (no key) and code
/// 6 (a pasted key refused, the call sent again without it) never make an "AcoustID could not read
/// it" note.
#[tokio::test]
async fn codes_21_and_6_never_note_a_print_as_unreadable() {
    use crate::services::fingerprint::checked_videos::CheckedAnswer;

    let needs = answering_with(refusal(21)).await;
    let settings = settings_with("");
    let client = client_on(&needs, &settings, quick(), Some(OCTO_KEY));
    let outcome = client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    assert_eq!(CheckedAnswer::of(&outcome), Some(CheckedAnswer::Off));

    let server = MockServer::start().await;
    Mock::given(path("/v2/lookup"))
        .and(body_string_contains("user=bad"))
        .respond_with(refusal(6))
        .mount(&server)
        .await;
    Mock::given(path("/v2/lookup"))
        .respond_with(ResponseTemplate::new(200).set_body_string(OK))
        .mount(&server)
        .await;
    let pasted = settings_of("", "bad");
    let client = client_on(&server, &pasted, quick(), Some(OCTO_KEY));
    let outcome = client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    assert_eq!(CheckedAnswer::of(&outcome), Some(CheckedAnswer::Answered));
}

/// Five lookups queued on a paced lane when the first meets code 21: one request reaches AcoustID.
#[tokio::test]
async fn five_queued_lookups_send_one_request_after_a_21() {
    let server = answering_with(refusal(21)).await;
    let settings = settings_with("");
    let limiter = AcoustIdRateLimiter::with_gaps(Duration::from_millis(50), Duration::from_millis(500))
        .with_jitter(|| 1.0);
    let client = Arc::new(client_on(&server, &settings, limiter, Some(OCTO_KEY)));
    let lookups = (0..5).map(|_| {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.lookup_answer(LookupClass::Heart, "AQAD", 200).await })
    });
    for lookup in futures::future::join_all(lookups).await {
        assert_eq!(lookup.expect("ran"), AcoustIdOutcome::Off);
    }
    assert_eq!(server.received_requests().await.expect("recorded").len(), 1);
}

/// Code 21 on the older lookup: an answer that is not `ok`, and later calls send nothing.
#[tokio::test]
async fn code_21_on_the_older_lookup_stops_later_calls() {
    let server = answering_with(refusal(21)).await;
    let settings = settings_with("");
    let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));
    let lookup = client.lookup(OCTO_KEY, "AQAD", 200, 2).await.expect("an answer");
    assert!(!lookup.is_ok);
    assert!(client.lookup(OCTO_KEY, "AQAD", 200, 2).await.is_none());
    assert_eq!(client.tracks_of_recording(OCTO_KEY, "mbid", 2).await, None);
    assert_eq!(server.received_requests().await.expect("recorded").len(), 1);
}

/// What AcoustID said survives a restart for the same application key: a client reading the same
/// folder after a 21 has AcoustID off before any lookup. Another application key starts unknown.
#[tokio::test]
async fn a_21_is_remembered_across_a_restart_for_its_application_key() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let server = answering_with(refusal(21)).await;
    let settings = settings_with("");
    let first = client_on(&server, &settings, quick(), Some(OCTO_KEY));
    first.keep_link_in(link_file(dir.path()));
    first.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    assert!(!first.is_on());

    let again = client_on(&server, &settings, quick(), Some(OCTO_KEY));
    again.keep_link_in(link_file(dir.path()));
    assert!(!again.is_on(), "known before any lookup");
    assert_eq!(server.received_requests().await.expect("recorded").len(), 1);

    let own = settings_with("own-key");
    let other = client_on(&server, &own, quick(), Some(OCTO_KEY));
    other.keep_link_in(link_file(dir.path()));
    assert!(other.is_on(), "another application key starts unknown");
}

/// From the date lookups need a user key, a server that knows nothing yet has AcoustID off with no
/// lookup sent; its worker tries a keyless lookup at start. An `ok` records the exemption, turns
/// AcoustID on, and a restart stays on; a 21 keeps it off and the next try is a day later. Nothing
/// else is asked.
#[tokio::test(start_paused = true)]
async fn the_start_probe_learns_whether_keyless_lookups_are_answered() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let settings = settings_with("");
    let make = || {
        let client = client_at("http://127.0.0.1:9", &settings, quick(), Some(OCTO_KEY))
            .with_clock(at("2027-01-02T00:00:00Z"));
        let (client, links) = with_links(client);
        client.keep_link_in(link_file(dir.path()));
        (client, links)
    };
    let (client, links) = make();
    assert!(!client.is_on());
    let mut heard = listen(&client);
    links.then("probe", reply(200, json!({"status": "ok", "results": []})));
    let stopping = CancellationToken::new();
    let worker = tokio::spawn(Arc::clone(&client).run_link_poller(stopping.clone()));
    assert_eq!(hear(&mut heard, PROBE_EVERY).await, Some(true));
    assert_eq!(
        links.sent("probe"),
        ["client=octo-key&format=json&trackid=9ff43b6a-4f16-427c-93c2-92307ca505e0"]
    );
    stopping.cancel();
    worker.await.expect("ran").expect("stopped");
    let (restarted, _) = make();
    assert!(restarted.is_on(), "the exemption survives a restart");

    let dir = tempfile::tempdir().expect("a temp dir");
    let client = client_at("http://127.0.0.1:9", &settings, quick(), Some(OCTO_KEY))
        .with_clock(at("2027-01-02T00:00:00Z"));
    let (client, links) = with_links(client);
    client.keep_link_in(link_file(dir.path()));
    links.always("probe", refused_reply(400, 21, "user key required"));
    let stopping = CancellationToken::new();
    let worker = tokio::spawn(Arc::clone(&client).run_link_poller(stopping.clone()));
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(links.sent("probe").len(), 1);
    assert!(!client.is_on());
    tokio::time::sleep(PROBE_EVERY).await;
    assert_eq!(links.sent("probe").len(), 2, "a day later");
    assert!(links.sent("link_status").is_empty() && links.sent("request_link").is_empty());
    stopping.cancel();
    worker.await.expect("ran").expect("stopped");
}

/// A server running across the moment lookups need a user key: then the listeners hear AcoustID
/// turn off, and AcoustID is asked at once whether keyless lookups are still answered. An `ok`
/// turns it back on; after a 21, a key pasted later turns it on (and so re-runs the holds).
#[tokio::test(start_paused = true)]
async fn crossing_the_date_turns_acoustid_off_out_loud_and_asks_at_once() {
    for exempt in [true, false] {
        let start = Instant::now();
        let clock: Clock = Arc::new(move || {
            utc("2026-12-31T23:59:50Z")
                + chrono::Duration::from_std(Instant::now() - start).expect("a short time")
        });
        let settings = settings_with("");
        let client = client_at("http://127.0.0.1:9", &settings, quick(), Some(OCTO_KEY)).with_clock(clock);
        let (client, links) = with_links(client);
        assert!(client.is_on(), "before the date");
        let mut heard = listen(&client);
        if exempt {
            links.then("probe", reply(200, json!({"status": "ok", "results": []})));
        } else {
            links.always("probe", refused_reply(400, 21, "user key required"));
        }
        let stopping = CancellationToken::new();
        let worker = tokio::spawn(Arc::clone(&client).run_link_poller(stopping.clone()));
        assert_eq!(
            hear(&mut heard, Duration::from_secs(60)).await,
            Some(false),
            "at the date"
        );
        if exempt {
            assert_eq!(hear(&mut heard, SOON).await, Some(true), "exempted");
            assert_eq!(links.sent("probe").len(), 1);
        } else {
            until(|| links.sent("probe").len() == 1).await;
            set_pasted(&settings, "person");
            assert_eq!(
                hear(&mut heard, SOON).await,
                Some(true),
                "a key pasted after the date"
            );
        }
        stopping.cancel();
        worker.await.expect("ran").expect("stopped");
    }
}

/// A server running when a probe answers `ok` (AcoustID exempted the application) turns AcoustID
/// back on; one that never needed a key sends no probe.
#[tokio::test(start_paused = true)]
async fn the_daily_probe_turns_acoustid_back_on_and_is_not_sent_without_need() {
    let settings = settings_with("");
    let client = client_at("http://127.0.0.1:9", &settings, quick(), Some(OCTO_KEY));
    let (client, links) = with_links(client);
    let stopping = CancellationToken::new();
    let worker = tokio::spawn(Arc::clone(&client).run_link_poller(stopping.clone()));
    tokio::time::sleep(PROBE_EVERY * 2).await;
    assert!(links.sent("probe").is_empty(), "no user key needed");

    let mut heard = listen(&client);
    let app = fingerprint(OCTO_KEY);
    client.keys.link.set_keyless(&app, KeylessState::Needed);
    client.keys.note();
    assert_eq!(hear(&mut heard, SOON).await, Some(false));
    links.then("probe", reply(200, json!({"status": "ok", "results": []})));
    tokio::time::sleep(PROBE_EVERY + Duration::from_secs(1)).await;
    assert_eq!(hear(&mut heard, SOON).await, Some(true));
    assert_eq!(links.sent("probe").len(), 1);
    stopping.cancel();
    worker.await.expect("ran").expect("stopped");
}

// ---- The account link -------------------------------------------------------------------------

/// Connect stores the waiting link in a file only its owner reads before it answers, with the
/// dashboard's address and the device name; the view never carries the key.
#[tokio::test]
async fn connect_saves_the_waiting_link_before_it_answers() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let settings = settings_with("");
    let (client, links) = with_links(client_at(
        "http://127.0.0.1:9",
        &settings,
        quick(),
        Some(OCTO_KEY),
    ));
    client.keep_link_in(link_file(dir.path()));
    links.then("request_link", linked("SECRET-KEY"));
    let view = client
        .connect(Some("http://nas:8095/admin/#soulseek"))
        .await
        .expect("connects");
    assert_eq!(view.state, "pending");
    assert_eq!(view.code.as_deref(), Some("ABC123"));
    assert_eq!(view.device.as_deref(), Some("Octo at nas:8095"));
    assert!(
        !serde_json::to_string(&view)
            .expect("serializes")
            .contains("SECRET-KEY")
    );
    let file = std::fs::read_to_string(link_file(dir.path())).expect("saved");
    assert!(file.contains("SECRET-KEY"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(link_file(dir.path()))
            .expect("exists")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert_eq!(
        links.sent("request_link"),
        [
            "client=octo-key&format=json&device=Octo+at+nas%3A8095&return_url=http%3A%2F%2Fnas%3A8095%2Fadmin%2F%23soulseek"
        ]
    );
}

/// Two Connects at once send one request; the second joins the first's waiting link.
#[tokio::test]
async fn two_connects_at_once_send_one_request() {
    let settings = settings_with("");
    let (client, links) = with_links(client_at(
        "http://127.0.0.1:9",
        &settings,
        quick(),
        Some(OCTO_KEY),
    ));
    let answer = links.later("request_link");
    let (a, b) = (Arc::clone(&client), Arc::clone(&client));
    let first = tokio::spawn(async move { a.connect(None).await });
    until(|| links.sent("request_link").len() == 1).await;
    let second = tokio::spawn(async move { b.connect(None).await });
    answer.send(linked("K1")).expect("sent");
    assert_eq!(first.await.expect("ran").expect("connects").state, "pending");
    assert_eq!(second.await.expect("ran").expect("joins").state, "pending");
    assert_eq!(links.sent("request_link").len(), 1);
}

/// Cancel during a Connect ends idle; an approval that comes after Cancel is dropped; Connect
/// again while an old question is out keeps the new key.
#[tokio::test]
async fn late_answers_never_overwrite_newer_state() {
    let settings = settings_with("");
    let (client, links) = with_links(client_at(
        "http://127.0.0.1:9",
        &settings,
        quick(),
        Some(OCTO_KEY),
    ));
    let answer = links.later("request_link");
    let (a, b) = (Arc::clone(&client), Arc::clone(&client));
    let connecting = tokio::spawn(async move { a.connect(None).await });
    until(|| links.sent("request_link").len() == 1).await;
    let cancelling = tokio::spawn(async move { b.cancel_link().await });
    answer.send(linked("K1")).expect("sent");
    connecting.await.expect("ran").expect("connects");
    assert_eq!(cancelling.await.expect("ran").state, "idle");

    links.then("request_link", linked("K1"));
    client.connect(None).await.expect("connects");
    let status = links.later("link_status");
    let polling = Arc::clone(&client);
    let poll = tokio::spawn(async move { polling.poll_once().await.is_ok() });
    until(|| links.sent("link_status").len() == 1).await;
    client.cancel_link().await;
    status.send(word("approved")).expect("sent");
    assert!(poll.await.expect("ran"));
    assert_eq!(client.link_view().state, "idle", "a late approval after Cancel");

    links.then("request_link", linked("K1"));
    client.connect(None).await.expect("connects");
    let status = links.later("link_status");
    let polling = Arc::clone(&client);
    let poll = tokio::spawn(async move { polling.poll_once().await.is_ok() });
    until(|| links.sent("link_status").len() == 2).await;
    client.cancel_link().await;
    links.then("request_link", linked("K2"));
    client.connect(None).await.expect("connects again");
    status.send(word("approved")).expect("sent");
    assert!(poll.await.expect("ran"));
    assert_eq!(client.keys.link.state().key(), Some("K2"));
    assert_eq!(client.keys.link.state().kind(), LinkKind::Pending);
}

/// Connect's refusals give their words, change no state and never back the lane off: 429 or
/// code 14 about link requests, any other 429, a refused application key, no answer. Code 20 is
/// asked once more with neither the address nor the device.
#[tokio::test]
async fn connect_refusals_give_their_words() {
    let settings = settings_with("");
    let (client, links) = with_links(client_at(
        "http://127.0.0.1:9",
        &settings,
        quick(),
        Some(OCTO_KEY),
    ));
    let cases = [
        (
            refused_reply(429, 14, "too many link requests from this IP"),
            CONNECT_TOO_MANY,
        ),
        (refused_reply(400, 14, "too many link requests"), CONNECT_TOO_MANY),
        (refused_reply(429, 14, "rate limit exceeded"), CONNECT_BUSY),
        (refused_reply(400, 4, "invalid API key"), CONNECT_KEY_REFUSED),
        (LinkReply::default(), CONNECT_NO_ANSWER),
        (refused_reply(400, 99, "?"), CONNECT_NO_ANSWER),
    ];
    for (answer, words) in cases {
        links.then("request_link", answer);
        let refused = client
            .connect(Some("http://nas:8095/admin/"))
            .await
            .expect_err("refused");
        assert_eq!(refused.message, words);
        assert_eq!(client.link_view().state, "idle");
        assert!(
            !client
                .http
                .limiter()
                .backing_off(KeyLane::BuiltIn, LookupClass::Person),
            "{words}"
        );
    }

    links.then("request_link", refused_reply(400, 20, "invalid return_url"));
    links.then("request_link", linked("K1"));
    assert_eq!(
        client
            .connect(Some("http://nas:8095/admin/"))
            .await
            .expect("connects")
            .state,
        "pending"
    );
    let sent = links.sent("request_link");
    assert!(sent[sent.len() - 2].contains("return_url="));
    assert_eq!(sent[sent.len() - 1], "client=octo-key&format=json");
    assert_eq!(client.link_view().device, None);
}

/// Connect works after a 21: one request, a waiting link stored.
#[tokio::test]
async fn connect_works_after_a_21() {
    let server = answering_with(refusal(21)).await;
    let settings = settings_with("");
    let (client, links) = with_links(client_on(&server, &settings, quick(), Some(OCTO_KEY)));
    client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    assert!(!client.is_on());
    links.then("request_link", linked("K1"));
    assert_eq!(client.connect(None).await.expect("connects").state, "pending");
    assert_eq!(links.sent("request_link").len(), 1);
}

/// With AcoustID off, Connect says so and the worker asks nothing about a waiting link.
#[tokio::test(start_paused = true)]
async fn with_acoustid_off_nothing_is_asked() {
    let settings = settings_with("");
    let (client, links) = with_links(client_at(
        "http://127.0.0.1:9",
        &settings,
        quick(),
        Some(OCTO_KEY),
    ));
    links.then("request_link", linked("K1"));
    client.connect(None).await.expect("connects");
    set_app_key(&settings, "off");
    assert_eq!(client.connect(None).await.expect_err("off").message, CONNECT_OFF);
    assert_eq!(client.link_view().state, "off");
    let stopping = CancellationToken::new();
    let worker = tokio::spawn(Arc::clone(&client).run_link_poller(stopping.clone()));
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert!(links.sent("link_status").is_empty());
    stopping.cancel();
    worker.await.expect("ran").expect("stopped");
}

/// Disconnect leaves idle with no key in the file; Clear does the same for an ended link; Cancel
/// on a connected link returns it as it is.
#[tokio::test]
async fn disconnect_clear_and_a_stale_cancel() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let settings = settings_with("");
    let (client, links) = with_links(client_at(
        "http://127.0.0.1:9",
        &settings,
        quick(),
        Some(OCTO_KEY),
    ));
    client.keep_link_in(link_file(dir.path()));
    approve(&client, &links, "K1").await;
    assert_eq!(client.cancel_link().await.state, "connected");
    assert_eq!(client.disconnect_link().await.state, "idle");
    let file = std::fs::read_to_string(link_file(dir.path())).expect("saved");
    assert!(!file.contains("K1"), "{file}");

    links.then("request_link", linked("K2"));
    client.connect(None).await.expect("connects");
    links.then("link_status", word("declined"));
    assert!(client.poll_once().await.is_ok());
    assert_eq!(client.link_view().state, "declined");
    assert_eq!(client.clear_link().await.state, "idle");
    let file = std::fs::read_to_string(link_file(dir.path())).expect("saved");
    assert!(!file.contains("K2"), "{file}");
}

/// The worker asks about a waiting link every 5 s until its code's time, then from a minute
/// doubling to ten while AcoustID still says pending; "expired" ends it and nothing more is asked.
#[tokio::test(start_paused = true)]
async fn the_worker_asks_every_5s_then_backs_off_until_acoustid_answers() {
    let settings = settings_with("");
    let (client, links) = with_links(client_at(
        "http://127.0.0.1:9",
        &settings,
        quick(),
        Some(OCTO_KEY),
    ));
    links.then("request_link", linked("K1"));
    client.connect(None).await.expect("connects");
    let started = Instant::now();
    links.always("link_status", word("pending"));
    let stopping = CancellationToken::new();
    let worker = tokio::spawn(Arc::clone(&client).run_link_poller(stopping.clone()));
    tokio::time::sleep(Duration::from_secs(900 + 60 + 120 + 240 + 480 + 600 + 600 + 1)).await;
    let times = links.times("link_status");
    assert_eq!(times[0] - started, Duration::from_secs(5));
    let gaps: Vec<u64> = times
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).as_secs())
        .collect();
    let early = gaps.iter().take_while(|gap| **gap == 5).count();
    assert_eq!(early, 179, "every 5 s for the code's fifteen minutes");
    assert_eq!(gaps[early..], [60, 120, 240, 480, 600, 600]);
    assert_eq!(client.link_view().state, "checking");

    links.then("link_status", word("expired"));
    tokio::time::sleep(Duration::from_secs(601)).await;
    assert_eq!(client.link_view().state, "expired");
    let asked = links.sent("link_status").len();
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(links.sent("link_status").len(), asked);
    stopping.cancel();
    worker.await.expect("ran").expect("stopped");
}

/// A restart while a link waits: a code past its time is asked about at once; a fresh one waits
/// its 5 s.
#[tokio::test(start_paused = true)]
async fn a_restart_while_waiting_asks_at_once_only_past_the_codes_time() {
    for (now, first_after) in [
        ("2026-12-01T01:00:00Z", Duration::ZERO),
        ("2026-12-01T00:01:00Z", Duration::from_secs(5)),
    ] {
        let dir = tempfile::tempdir().expect("a temp dir");
        let settings = settings_with("");
        let (seeding, links) = with_links(client_at(
            "http://127.0.0.1:9",
            &settings,
            quick(),
            Some(OCTO_KEY),
        ));
        seeding.keep_link_in(link_file(dir.path()));
        links.then("request_link", linked("K1"));
        seeding.connect(None).await.expect("connects");

        let restarted =
            client_at("http://127.0.0.1:9", &settings, quick(), Some(OCTO_KEY)).with_clock(at(now));
        let (restarted, links) = with_links(restarted);
        restarted.keep_link_in(link_file(dir.path()));
        let started = Instant::now();
        let stopping = CancellationToken::new();
        let worker = tokio::spawn(Arc::clone(&restarted).run_link_poller(stopping.clone()));
        tokio::time::sleep(Duration::from_secs(6)).await;
        let times = links.times("link_status");
        assert_eq!(times[0] - started, first_after, "{now}");
        stopping.cancel();
        worker.await.expect("ran").expect("stopped");
    }
}

/// A connected key AcoustID refused, while lookups need a user key: AcoustID is off until the
/// key's retry time, when the worker tells the listeners it is on again.
#[tokio::test(start_paused = true)]
async fn the_retry_time_turns_acoustid_back_on() {
    let settings = settings_with("");
    let client = client_at("http://127.0.0.1:9", &settings, quick(), Some(OCTO_KEY))
        .with_clock(at("2027-01-02T00:00:00Z"));
    let (client, links) = with_links(client);
    approve(&client, &links, "K1").await;
    assert!(client.is_on());
    links.always("probe", refused_reply(400, 21, "user key required"));
    links.always("link_status", word("approved"));
    let mut heard = listen(&client);
    client.keys.refuse_user_key(&Chosen::Linked {
        key: "K1".into(),
        seen_retry: None,
    });
    client.keys.note();
    assert_eq!(hear(&mut heard, SOON).await, Some(false));
    let refused_at = Instant::now();
    let stopping = CancellationToken::new();
    let worker = tokio::spawn(Arc::clone(&client).run_link_poller(stopping.clone()));
    assert_eq!(hear(&mut heard, LINKED_RETRY_FIRST * 2).await, Some(true));
    assert!(Instant::now() - refused_at >= LINKED_RETRY_FIRST);
    assert_eq!(
        links.sent("link_status").len(),
        2,
        "the approval's question and one check"
    );
    stopping.cancel();
    worker.await.expect("ran").expect("stopped");
}

/// Link calls never move a lane's pace: on a backed-off lane, link answers of 503, 429 and ok
/// leave its gap as it was, and each reached AcoustID.
#[tokio::test]
async fn link_calls_never_move_the_pace() {
    let server = MockServer::start().await;
    Mock::given(path("/v2/lookup"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    Mock::given(path("/v2/user/request_link"))
        .respond_with(Series {
            answers: vec![
                ResponseTemplate::new(503),
                ResponseTemplate::new(429).set_body_string(error(14)),
                ResponseTemplate::new(200).set_body_string(
                    json!({"status": "ok", "user": {"apikey": "K1", "link": {
                        "code": "C1", "url": "https://acoustid.org/link",
                        "expires": "2026-12-01T00:15:00Z"}}})
                    .to_string(),
                ),
            ],
            next: AtomicUsize::new(0),
        })
        .mount(&server)
        .await;
    let settings = settings_with("");
    let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));
    client.lookup_answer(LookupClass::Heart, "AQAD", 200).await;
    let backed_off = client.http.limiter().gap(KeyLane::BuiltIn, LookupClass::Person);
    assert_eq!(backed_off, Duration::from_millis(20));
    for expected in [Err(CONNECT_NO_ANSWER), Err(CONNECT_BUSY), Ok("pending")] {
        tokio::time::sleep(backed_off + Duration::from_millis(10)).await;
        let got = client
            .connect(None)
            .await
            .map(|view| view.state)
            .map_err(|e| e.message);
        assert_eq!(got, expected);
        assert_eq!(
            client.http.limiter().gap(KeyLane::BuiltIn, LookupClass::Person),
            backed_off
        );
    }
    let link_requests = bodies(&server).await.len() - 1;
    assert_eq!(link_requests, 3);
}

// ---- Submissions ------------------------------------------------------------------------------

/// A connected key submits; AcoustID refusing it marks it and asks for one check.
#[tokio::test]
async fn a_connected_key_submits_and_a_refusal_marks_it() {
    let server = MockServer::start().await;
    Mock::given(path("/v2/submit"))
        .respond_with(refusal(6))
        .mount(&server)
        .await;
    let settings = settings_with("");
    let (client, links) = with_links(client_on(&server, &settings, quick(), Some(OCTO_KEY)));
    approve(&client, &links, "K1").await;
    assert_eq!(client.submit(&items(), 2).await, SubmitEnd::Refused);
    assert!(bodies(&server).await[0].starts_with("client=octo-key&user=K1&"));
    assert!(client.keys.linked_refused());
    tokio::time::timeout(Duration::from_secs(1), client.keys.check.notified())
        .await
        .expect("a check was asked for");
}

/// On Octo's lane a submission takes only a turn free at once: with none, nothing is sent.
#[tokio::test]
async fn a_submission_on_octos_lane_never_waits_for_a_turn() {
    let server = MockServer::start().await;
    Mock::given(path("/v2/submit"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
        .mount(&server)
        .await;
    let settings = settings_of("", "person");
    let limiter = AcoustIdRateLimiter::with_gaps(Duration::from_millis(10), Duration::from_secs(20));
    let client = client_on(&server, &settings, limiter, Some(OCTO_KEY));
    assert_eq!(client.submit(&items(), 2).await, SubmitEnd::Accepted);
    assert_eq!(client.submit(&items(), 2).await, SubmitEnd::NoTurn);
    assert_eq!(server.received_requests().await.expect("recorded").len(), 1);
}

/// Code 6 on a submission marks the pasted key: submissions stop, with nothing sent, until another
/// key is pasted; lookups go on.
#[tokio::test]
async fn a_refused_pasted_key_stops_submissions_until_another_is_pasted() {
    let server = MockServer::start().await;
    Mock::given(path("/v2/submit"))
        .respond_with(refusal(6))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/v2/submit"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
        .mount(&server)
        .await;
    let settings = settings_of("user-key", "person");
    let client = client_on(&server, &settings, quick(), Some(OCTO_KEY));
    assert_eq!(client.submit(&items(), 2).await, SubmitEnd::Refused);
    assert!(client.submission_key_refused());
    assert_eq!(client.submit(&items(), 2).await, SubmitEnd::Refused);
    assert_eq!(server.received_requests().await.expect("recorded").len(), 1);
    assert!(client.is_on(), "lookups go on");
    set_pasted(&settings, "person-2");
    assert!(!client.submission_key_refused());
    assert_eq!(client.submit(&items(), 2).await, SubmitEnd::Accepted);
}
