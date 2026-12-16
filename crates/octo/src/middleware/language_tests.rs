//! The request language end to end (PLAN §4.14b B1, B11; §4.14f F5, F6): the header read by the
//! layer, the language in the handler, `Content-Language` and `Vary` on an answer with words and
//! nothing on one without, the pseudo-language run, the web catalogs served as files, and the
//! placeholder guard of octo-core firing in this crate's tests. The route harness here ([`ask`],
//! [`word_fields`], [`words_problems`]) is the one the family and import route test runs over
//! every route.

use std::path::Path;

use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::get;
use http_body_util::BodyExt;
use octo_core::i18n::words::{self, Words};
use octo_core::i18n::{Lang, brands, latin_left};
use octo_core::key;
use octo_core::settings::AppSettings;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::*;
use crate::app::AppState;
use crate::http::error::json_ok;
use crate::http::pipeline::{App, build_with};
use crate::http::routes::RouteSet;
use crate::http::static_files::StaticAssets;

const SEED_NAME: &str = "Anna";

/// One answer as the route harness reads it.
pub(crate) struct Heard {
    pub(crate) status: StatusCode,
    pub(crate) content_language: Option<String>,
    pub(crate) vary: Vec<String>,
    pub(crate) body: Value,
}

/// Sends `method uri` (with `body` as JSON when given), asking for `language` (no header when
/// None).
pub(crate) async fn ask(
    app: &App,
    method: Method,
    uri: &str,
    language: Option<&str>,
    body: Option<&Value>,
) -> Heard {
    let mut req = axum::http::Request::builder().method(method).uri(uri);
    if let Some(language) = language {
        req = req.header(LANGUAGE_HEADER, language);
    }
    let req = match body {
        Some(body) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => req.body(Body::empty()),
    }
    .expect("a request");
    let res = app.clone().oneshot(req).await.expect("infallible");
    let (parts, body) = res.into_parts();
    let bytes = body.collect().await.expect("a body").to_bytes();
    Heard {
        status: parts.status,
        content_language: parts
            .headers
            .get(header::CONTENT_LANGUAGE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
        vary: parts
            .headers
            .get_all(header::VARY)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(str::to_string)
            .collect(),
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

/// Every string under a key named in `fields`, anywhere in `body`, with its JSON path.
pub(crate) fn word_fields(body: &Value, fields: &[&str]) -> Vec<(String, String)> {
    fn walk(value: &Value, path: &str, fields: &[&str], out: &mut Vec<(String, String)>) {
        match value {
            Value::Object(map) => {
                for (name, inner) in map {
                    let here = format!("{path}/{name}");
                    if let Value::String(text) = inner
                        && fields.contains(&name.as_str())
                    {
                        out.push((here.clone(), text.clone()));
                    }
                    walk(inner, &here, fields, out);
                }
            }
            Value::Array(items) => {
                for (at, inner) in items.iter().enumerate() {
                    walk(inner, &format!("{path}/{at}"), fields, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(body, "", fields, &mut out);
    out
}

fn varies_by_language(vary: &[String]) -> bool {
    vary.iter()
        .flat_map(|value| value.split(','))
        .any(|name| name.trim().eq_ignore_ascii_case(LANGUAGE_HEADER))
}

/// What is wrong with one route's words, asked for in English, Russian and the pseudo-language:
/// each answer says `Content-Language` in the language asked for and varies by the header; it
/// has at least one word field; no Russian word field has a Latin word outside the brands and
/// `seeds` (the test's own data); no pseudo-language word field is its English one, unless it
/// is seed data.
pub(crate) async fn words_problems(
    app: &App,
    method: Method,
    uri: &str,
    body: Option<&Value>,
    fields: &[&str],
    seeds: &[&str],
) -> Vec<String> {
    let en = ask(app, method.clone(), uri, Some("en"), body).await;
    let ru = ask(app, method.clone(), uri, Some("ru"), body).await;
    let pseudo = ask(app, method, uri, Some("qps"), body).await;
    let mut problems = Vec::new();
    for (heard, code) in [(&en, "en"), (&ru, "ru"), (&pseudo, "qps")] {
        if heard.content_language.as_deref() != Some(code) {
            problems.push(format!(
                "{uri} in {code}: Content-Language is {:?}",
                heard.content_language
            ));
        }
        if !varies_by_language(&heard.vary) {
            problems.push(format!("{uri} in {code}: no Vary: X-Octo-Language"));
        }
    }
    let english = word_fields(&en.body, fields);
    if english.is_empty() {
        problems.push(format!("{uri}: no word field of {fields:?} in {}", en.body));
    }
    let mut allowed = brands();
    allowed.extend(seeds.iter().map(|seed| (*seed).to_string()));
    for (path, text) in word_fields(&ru.body, fields) {
        if let Some(word) = latin_left(&text, &allowed) {
            problems.push(format!("{uri} in ru: {path} says {word:?} in {text:?}"));
        }
    }
    for (path, text) in word_fields(&pseudo.body, fields) {
        let same = english.iter().any(|(at, said)| *at == path && *said == text);
        if same && !seeds.contains(&text.as_str()) {
            problems.push(format!(
                "{uri} in the pseudo-language: {path} is the English {text:?}"
            ));
        }
    }
    problems
}

async fn sample(asked: RequestLanguage) -> Response {
    let message = words::t(
        asked.lang,
        key!("shared.probe.sample"),
        &[("name", SEED_NAME.into())],
    );
    let label = Words::plural(key!("shared.probe.songs"), 5661).render(asked.lang);
    let answer =
        json_ok(&json!({ "message": message, "label": label, "id": "probe-1", "explicit": asked.explicit }));
    with_content_language(answer, asked.lang)
}

async fn literal(asked: RequestLanguage) -> Response {
    with_content_language(json_ok(&json!({ "message": "Saved." })), asked.lang)
}

fn app() -> octo_gate_ticket::Guarded<App> {
    let routes = RouteSet::new()
        .route("/test/words", get(sample))
        .route("/test/words-literal", get(literal))
        .subsonic("testPing", get(|| async { "pong" }));
    AppState::for_tests(AppSettings::default()).map(|state| build_with(state, routes))
}

#[test]
fn the_header_names_the_language_by_its_primary_subtag() {
    let cases: [(&[&str], Lang, bool); 7] = [
        (&[], Lang::En, false),
        (&["ru"], Lang::Ru, true),
        (&["RU-ru"], Lang::Ru, true),
        (&["en"], Lang::En, true),
        (&["de"], Lang::En, false),
        (&[""], Lang::En, false),
        (&["xx", "ru"], Lang::Ru, true),
    ];
    for (values, lang, explicit) in cases {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(LANGUAGE_HEADER, HeaderValue::from_static(value));
        }
        assert_eq!(
            RequestLanguage::from_headers(&headers),
            RequestLanguage { lang, explicit },
            "{values:?}"
        );
    }
    let mut odd = HeaderMap::new();
    odd.insert(
        LANGUAGE_HEADER,
        HeaderValue::from_bytes(b"r\xffu").expect("a value"),
    );
    assert_eq!(RequestLanguage::from_headers(&odd), RequestLanguage::default());
    assert_eq!(
        RequestLanguage::of(&Extensions::new()),
        RequestLanguage {
            lang: Lang::En,
            explicit: false
        }
    );
}

#[tokio::test]
async fn the_layer_hands_the_language_to_the_handler_and_the_answer_says_which() {
    let app = app();
    let cases: [(Option<&str>, &str, &str, &str, bool); 4] = [
        (
            None,
            "en",
            "Anna: this answer is in your language.",
            "5,661 songs are ready.",
            false,
        ),
        (
            Some("ru-RU"),
            "ru",
            "Anna: этот ответ на вашем языке.",
            "5\u{a0}661 трек готов.",
            true,
        ),
        (
            Some("RU"),
            "ru",
            "Anna: этот ответ на вашем языке.",
            "5\u{a0}661 трек готов.",
            true,
        ),
        (
            Some("de"),
            "en",
            "Anna: this answer is in your language.",
            "5,661 songs are ready.",
            false,
        ),
    ];
    for (language, code, message, label, explicit) in cases {
        let heard = ask(&app, Method::GET, "/test/words", language, None).await;
        assert_eq!(heard.status, StatusCode::OK, "{language:?}");
        assert_eq!(heard.content_language.as_deref(), Some(code), "{language:?}");
        assert_eq!(heard.vary, ["X-Octo-Language"], "{language:?}");
        assert_eq!(heard.body["message"], message, "{language:?}");
        assert_eq!(heard.body["label"], label, "{language:?}");
        assert_eq!(heard.body["explicit"], explicit, "{language:?}");
    }
}

#[tokio::test]
async fn an_answer_without_words_claims_no_language() {
    let app = app();
    let req = axum::http::Request::builder()
        .uri("/rest/testPing")
        .header(LANGUAGE_HEADER, "ru")
        .header("Origin", "http://player.example");
    let res = app
        .clone()
        .oneshot(req.body(Body::empty()).expect("a request"))
        .await
        .expect("infallible");
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers().get(header::CONTENT_LANGUAGE).is_none());
    assert!(res.headers().get(header::VARY).is_none());
}

#[test]
fn vary_keeps_what_is_there_and_names_the_header_once() {
    let mut headers = HeaderMap::new();
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    set_content_language(&mut headers, Lang::Ru);
    set_content_language(&mut headers, Lang::Ru);
    let vary: Vec<&str> = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    assert_eq!(vary, ["Origin", "X-Octo-Language"]);
    assert_eq!(headers[header::CONTENT_LANGUAGE], "ru");

    for already in ["*", "Accept-Encoding, x-octo-language"] {
        let mut headers = HeaderMap::new();
        headers.insert(header::VARY, HeaderValue::from_static(already));
        set_content_language(&mut headers, Lang::En);
        assert_eq!(headers.get_all(header::VARY).iter().count(), 1, "{already}");
        assert_eq!(headers[header::VARY], already);
        assert_eq!(headers[header::CONTENT_LANGUAGE], "en");
    }
}

#[tokio::test]
async fn the_route_harness_passes_a_route_that_says_every_word_through_the_catalogs() {
    let app = app();
    let problems = words_problems(
        &app,
        Method::GET,
        "/test/words",
        None,
        &["message", "label"],
        &[SEED_NAME],
    )
    .await;
    assert!(problems.is_empty(), "{problems:#?}");
    let pseudo = ask(&app, Method::GET, "/test/words", Some("qps"), None).await;
    assert_eq!(pseudo.content_language.as_deref(), Some("qps"));
    assert_eq!(
        pseudo.body["message"],
        "\u{27e6}Anna: this answer is in your language.\u{27e7}"
    );
}

#[tokio::test]
async fn the_route_harness_catches_an_english_literal() {
    let app = app();
    let problems = words_problems(
        &app,
        Method::GET,
        "/test/words-literal",
        None,
        &["message"],
        &[SEED_NAME],
    )
    .await;
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("in ru: /message says \"Saved\"")),
        "{problems:#?}"
    );
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("in the pseudo-language: /message is the English \"Saved.\"")),
        "{problems:#?}"
    );
    let none = words_problems(&app, Method::GET, "/rest/testPing", None, &["message"], &[]).await;
    assert!(
        none.iter()
            .any(|problem| problem.contains("Content-Language is None")),
        "{none:#?}"
    );
    assert!(
        none.iter().any(|problem| problem.contains("no word field")),
        "{none:#?}"
    );
}

#[test]
fn word_fields_are_found_at_any_depth_with_their_path() {
    let body = json!({
        "message": "A",
        "id": "x",
        "lists": [{ "label": "B", "name": "data" }, { "label": 3 }],
        "nested": { "deeper": { "message": "C" } }
    });
    assert_eq!(
        word_fields(&body, &["message", "label"]),
        [
            ("/message".to_string(), "A".to_string()),
            ("/lists/0/label".to_string(), "B".to_string()),
            ("/nested/deeper/message".to_string(), "C".to_string()),
        ]
    );
}

#[test]
#[should_panic(expected = "shared.probe.sample: no value for {name}")]
fn a_missing_placeholder_panics_in_this_crates_tests() {
    let _ = words::t(Lang::En, key!("shared.probe.sample"), &[]);
}

#[tokio::test]
async fn the_web_catalogs_and_loader_are_served_as_files() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("the repository root")
        .join("wwwroot");
    let mut assets = StaticAssets::default();
    assets.add_dir(&root, "");
    let app = AppState::for_tests(AppSettings::default()).map(|state| build_with(state, assets.routes()));
    for (uri, kind) in [
        ("/i18n/shared/en.json", "application/json"),
        ("/i18n/shared/ru.json", "application/json"),
        ("/i18n/family/ru.json", "application/json"),
        ("/i18n/player/en.json", "application/json"),
        ("/i18n/admin/ru.json", "application/json"),
        ("/i18n/i18n.js", "text/javascript"),
    ] {
        let res = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(uri)
                    .body(Body::empty())
                    .expect("a request"),
            )
            .await
            .expect("infallible");
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        assert_eq!(res.headers()[header::CONTENT_TYPE], kind, "{uri}");
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-cache", "{uri}");
        if kind == "application/json" {
            let bytes = res.into_body().collect().await.expect("a body").to_bytes();
            let catalog: Value = serde_json::from_slice(&bytes).expect("JSON");
            assert!(
                catalog["strings"].is_object() && catalog["plurals"].is_object(),
                "{uri}"
            );
        }
    }
}
