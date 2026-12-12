//! Calls that arrive while the library database is opening: they wait for it, for no longer than
//! their bound, and answer at once with the store's own words when it cannot open.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

use super::opening_kit::{Ending, LOCK_FAILED, OpeningKit};
use super::*;
use crate::http::pipeline;
use crate::http::static_files::StaticAssets;

async fn words(kit: &OpeningKit) -> String {
    let refusal = kit
        .library()
        .opened_store(REQUEST_OPEN_WAIT)
        .await
        .map(|_| ())
        .expect_err("not open");
    assert!(matches!(refusal, Refusal::NotOpen(_)), "{refusal:?}");
    refusal.reason()
}

#[tokio::test]
async fn a_call_made_while_the_library_opens_gets_the_open_store() {
    let kit = OpeningKit::start().await;
    let library = kit.library();
    let store = kit
        .while_waiting(library.opened_store(REQUEST_OPEN_WAIT), async || {
            kit.end(Ending::Open);
        })
        .await
        .map_err(|refusal| refusal.words())
        .expect("the store opened");
    let libraries = store
        .read(|conn| conn.query_row("SELECT COUNT(*) FROM library", [], |row| row.get::<_, i64>(0)))
        .await
        .expect("it answers reads");
    assert_eq!(libraries, 1, "its main library is there at once, and only once");
}

#[tokio::test]
async fn a_library_another_octo_holds_answers_at_once_in_its_own_words() {
    let kit = OpeningKit::start().await;
    let first = kit
        .while_waiting(words(&kit), async || kit.end(Ending::Held))
        .await;
    assert!(
        first.starts_with("library database is in use by "),
        "the words of a held library: {first}"
    );
    assert_eq!(words(&kit).await, first);
}

#[tokio::test]
async fn a_library_that_fails_to_open_answers_at_once_in_its_own_words() {
    let kit = OpeningKit::start().await;
    let first = kit
        .while_waiting(words(&kit), async || kit.end(Ending::Failed))
        .await;
    assert!(
        first.starts_with("library database could not be opened: ") && first.contains(LOCK_FAILED),
        "the words of a failed open: {first}"
    );
    assert_eq!(words(&kit).await, first);
}

#[tokio::test]
async fn a_call_waits_no_longer_than_its_bound() {
    let kit = OpeningKit::start().await;
    let answer = kit
        .while_waiting(words(&kit), async || kit.advance(REQUEST_OPEN_WAIT))
        .await;
    assert_eq!(answer, "library database is opening");
}

#[tokio::test]
async fn a_shutdown_ends_the_wait() {
    let kit = OpeningKit::start().await;
    let answer = kit
        .while_waiting(words(&kit), async || kit.shut_down().await)
        .await;
    assert_eq!(answer, "library database is opening");
}

async fn rest(kit: &OpeningKit, path: &str) -> (StatusCode, String) {
    let app = pipeline::build((*kit.state).clone(), &StaticAssets::default(), 0);
    let request = Request::builder()
        .uri(format!(
            "/rest/{path}?u=owner&p=owner-secret-123&v=1.16.1&c=test&f=json"
        ))
        .body(Body::empty())
        .expect("a request");
    let answer = app.oneshot(request).await.expect("an answer");
    let status = answer.status();
    let body = answer.into_body().collect().await.expect("a body").to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

async fn with_owner() -> OpeningKit {
    let kit = OpeningKit::start().await;
    kit.state.accounts.open_store().await.expect("open accounts");
    kit.state
        .accounts
        .bootstrap_owner("owner", "owner-secret-123", Some("Owner"), None)
        .await
        .expect("an owner");
    kit
}

#[tokio::test]
async fn an_app_that_asks_for_music_while_the_library_opens_gets_it() {
    let kit = with_owner().await;
    let (status, body) = kit
        .while_waiting(rest(&kit, "getArtists"), async || kit.end(Ending::Open))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#""status":"ok""#), "{body}");
}

#[tokio::test]
async fn an_apps_ping_never_waits_for_the_library() {
    let kit = with_owner().await;
    let (status, body) = rest(&kit, "ping").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#""status":"ok""#), "{body}");
}
