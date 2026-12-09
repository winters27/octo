use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use octo_core::settings::{AppSettings, ServerMode, ServerSettings};
use serde_json::Value;
use tower::ServiceExt;

use crate::app::AppState;
use crate::http::pipeline::{App, build_with};
use crate::services::manage::image_in::{BOTH, UPLOAD_LIMIT, WRONG_TYPE};

const CHUNK: usize = 64 * 1024;

fn counted_body(total: usize, read: Arc<AtomicUsize>) -> Body {
    let pieces = total.div_ceil(CHUNK);
    let stream = futures::stream::iter((0..pieces).map(move |n| {
        let len = CHUNK.min(total - n * CHUNK);
        read.fetch_add(len, Ordering::SeqCst);
        Ok::<_, std::io::Error>(bytes::Bytes::from(vec![b'a'; len]))
    }));
    Body::from_stream(stream)
}

fn app() -> App {
    let state = AppState::for_tests(AppSettings {
        server: ServerSettings {
            mode: ServerMode::Octo,
            ..Default::default()
        },
        ..Default::default()
    });
    build_with((*state).clone(), crate::controllers::subsonic::routes())
}

struct Reply {
    status: StatusCode,
    body: String,
}

impl Reply {
    fn error(&self) -> Value {
        let value: Value = serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body));
        value["subsonic-response"]["error"].clone()
    }
}

async fn send(app: &App, method: Method, uri: &str, headers: &[(&str, String)], body: Body) -> Reply {
    let mut req = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        req = req.header(*name, value);
    }
    let res = app
        .clone()
        .oneshot(req.body(body).expect("request"))
        .await
        .expect("infallible");
    let status = res.status();
    let body = res.into_body().collect().await.expect("a body").to_bytes();
    Reply {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

const SPELLINGS: [&str; 4] = [
    "/rest/setCover",
    "/rest/setCover.view",
    "/rest/setArtistImage",
    "/rest/setArtistImage.view",
];

#[tokio::test]
async fn a_wrong_sign_in_is_refused_before_one_byte_of_the_picture() {
    let app = app();
    for route in SPELLINGS {
        let read = Arc::new(AtomicUsize::new(0));
        let reply = send(
            &app,
            Method::POST,
            &format!("{route}?u=nobody&p=wrong&id=al-1&f=json"),
            &[
                ("content-type", "image/jpeg".into()),
                ("content-length", UPLOAD_LIMIT.to_string()),
            ],
            counted_body(UPLOAD_LIMIT, Arc::clone(&read)),
        )
        .await;
        assert_ne!(reply.status, StatusCode::NOT_FOUND, "{route} is mounted");
        assert_eq!(reply.error()["code"], 40, "{route}: {}", reply.body);
        assert_eq!(read.load(Ordering::SeqCst), 0, "{route} read the picture");
    }
}

#[tokio::test]
async fn a_form_or_multipart_body_is_refused_unread() {
    let app = app();
    for route in SPELLINGS {
        for kind in [
            "application/x-www-form-urlencoded",
            "multipart/form-data; boundary=x",
        ] {
            let read = Arc::new(AtomicUsize::new(0));
            let reply = send(
                &app,
                Method::POST,
                &format!("{route}?u=nobody&p=wrong&id=al-1&f=json"),
                &[
                    ("content-type", kind.into()),
                    ("content-length", (1 << 20).to_string()),
                ],
                counted_body(1 << 20, Arc::clone(&read)),
            )
            .await;
            assert_eq!(reply.error()["code"], 10, "{route} {kind}: {}", reply.body);
            assert_eq!(reply.error()["message"], WRONG_TYPE, "{route} {kind}");
            assert_eq!(read.load(Ordering::SeqCst), 0, "{route} {kind} read the body");
        }
    }
}

#[tokio::test]
async fn a_candidate_with_a_body_is_refused_unread() {
    let app = app();
    for route in ["/rest/setCover", "/rest/setCover.view"] {
        let read = Arc::new(AtomicUsize::new(0));
        let reply = send(
            &app,
            Method::POST,
            &format!("{route}?u=nobody&p=wrong&id=al-1&candidate=abc&f=json"),
            &[("content-length", "5".into())],
            counted_body(5, Arc::clone(&read)),
        )
        .await;
        assert_eq!(reply.error()["message"], BOTH, "{route}: {}", reply.body);
        assert_eq!(read.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn a_picture_link_needs_no_sign_in_but_a_good_signature() {
    let app = app();
    let reply = send(
        &app,
        Method::GET,
        "/rest/getArtistImage?id=abc&v=00ff&size=300&sig=00",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    assert_eq!(reply.body, super::art::LINK_NOT_VALID);
    let reply = send(
        &app,
        Method::GET,
        "/rest/getArtistImage?id=../x&v=0&size=0&sig=00",
        &[],
        Body::empty(),
    )
    .await;
    assert_ne!(reply.status, StatusCode::OK);
}
