//! Family page and app answers in the language the request asks for: every controller's
//! refusals in Russian, the add-member conflict's code beside its words, and the Account page's
//! ListenBrainz sentences said by kind.

use octo_core::i18n::{brands, latin_left};

use super::*;
use crate::controllers::family::manage::NAVIDROME_ACCOUNT;

const RU: Option<&str> = Some("ru");

fn assert_russian(reply: &Reply, text: &str) {
    assert_eq!(
        reply
            .headers
            .get("content-language")
            .and_then(|v| v.to_str().ok()),
        Some("ru"),
        "{}",
        reply.body
    );
    assert!(
        text.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)),
        "not Russian: {text}"
    );
    assert_eq!(latin_left(text, &brands()), None, "{text}");
}

#[tokio::test]
async fn keep_ready_refuses_a_list_in_russian() {
    let f = fam().await;
    let refused = f
        .call_in(
            RU,
            Method::PUT,
            "/api/family/me/keep-ready",
            Some(&f.alex()),
            Some(json!({ "lists": ["of-not-alexs"] })),
            HOME,
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    let error = refused.error();
    assert_eq!(error, "Это не ваш плейлист: of-not-alexs.");
    assert_russian(&refused, &error.replace("of-not-alexs", ""));
}

#[tokio::test]
async fn keep_ready_refuses_a_list_in_english_as_before() {
    let f = fam().await;
    let refused = f
        .put(
            "/api/family/me/keep-ready",
            Some(&f.alex()),
            json!({ "lists": ["of-not-alexs"] }),
        )
        .await;
    assert_eq!(refused.error(), "of-not-alexs is not one of your playlists.");
}

#[tokio::test]
async fn listening_asks_for_a_sign_in_in_russian() {
    let f = fam().await;
    let refused = f
        .call_in(RU, Method::GET, "/api/family/me/listening", None, None, HOME)
        .await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{}", refused.body);
    assert_russian(&refused, &refused.error());
}

#[tokio::test]
async fn a_wrong_public_address_is_refused_in_russian() {
    let f = fam().await;
    let refused = f
        .call_in(
            RU,
            Method::PUT,
            "/api/family/public-address",
            Some(&f.owner_cookie()),
            Some(json!({ "url": "https://user:pw@example.com" })),
            HOME,
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert_eq!(refused.error(), "Уберите из адреса данные для входа.");
    assert_russian(&refused, &refused.error());
}

#[tokio::test]
async fn a_hand_over_without_a_code_is_refused_in_russian() {
    let f = fam().await;
    let refused = f
        .call_in(
            RU,
            Method::POST,
            "/api/family/signin/redeem",
            None,
            Some(json!({ "token": " " })),
            HOME,
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert_russian(&refused, &refused.error());
}

#[tokio::test]
async fn the_dashboard_switch_asks_for_on_or_off_in_russian() {
    let f = fam().await;
    let admin = format!("octo_browse={}", f.state.browse_sessions.create("winters"));
    let refused = f
        .call_in(
            RU,
            Method::POST,
            "/api/admin/family/enable",
            Some(&admin),
            Some(json!({})),
            HOME,
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert_russian(&refused, &refused.error());
}

/// Fails without the change: the page could only tell an existing Navidrome account apart by
/// matching English words, which a Russian answer never has.
#[tokio::test]
async fn adding_someone_with_a_navidrome_account_answers_its_code_in_every_language() {
    let f = fam().await;
    for language in [None, RU] {
        let refused = f
            .call_in(
                language,
                Method::POST,
                "/api/family/members",
                Some(&f.owner_cookie()),
                Some(json!({ "username": "bob" })),
                HOME,
            )
            .await;
        assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
        assert_eq!(refused.json()["code"], NAVIDROME_ACCOUNT, "{}", refused.body);
        let error = refused.error();
        if language.is_none() {
            assert!(error.contains("will have to sign in again"), "{error}");
        } else {
            assert_russian(&refused, &error.replace("bob", ""));
        }
    }
    let other = f
        .call_in(
            RU,
            Method::POST,
            "/api/family/members",
            Some(&f.owner_cookie()),
            Some(json!({ "username": "alex" })),
            HOME,
        )
        .await;
    assert!(other.json().get("code").is_none(), "{}", other.body);
}

#[tokio::test]
async fn signing_in_without_a_password_is_refused_in_russian() {
    let f = fam().await;
    let refused = f
        .call_in(
            RU,
            Method::POST,
            "/api/family/auth",
            None,
            Some(json!({ "username": "alex" })),
            HOME,
        )
        .await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{}", refused.body);
    assert_eq!(refused.error(), "Введите имя пользователя и пароль.");
    assert_russian(&refused, &refused.error());
}

/// Fails without the change: the Account page's ListenBrainz lines were the check's English,
/// whatever language the member reads.
#[tokio::test]
async fn listen_brainz_checks_and_trouble_are_said_in_russian() {
    use wiremock::matchers::header;

    let lb = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/1/validate-token"))
        .and(header("authorization", "Token alex-good"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"valid":true,"user_name":"alex_lb"}"#))
        .mount(&lb)
        .await;
    Mock::given(method("GET"))
        .and(path("/1/validate-token"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&lb)
        .await;
    Mock::given(method("POST"))
        .and(path("/1/submit-listens"))
        .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
        .mount(&lb)
        .await;
    let f = fam_on_with(|_| {}, None, None, Some(lb.uri())).await;
    let alex = f.alex();

    let none = f
        .call_in(
            RU,
            Method::POST,
            "/api/family/me/listenbrainz/validate",
            Some(&alex),
            Some(json!({})),
            HOME,
        )
        .await;
    assert_eq!(none.status, StatusCode::OK, "{}", none.body);
    assert_eq!(none.json()["detail"], "Токен не задан.");
    assert_russian(&none, none.json()["detail"].as_str().unwrap_or_default());

    let bad = f
        .call_in(
            RU,
            Method::PUT,
            "/api/family/me/listenbrainz",
            Some(&alex),
            Some(json!({ "token": "alex-bad" })),
            HOME,
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{}", bad.body);
    assert_eq!(
        bad.error(),
        "Сервер ListenBrainz отклонил этот токен. Проверьте его или создайте новый."
    );

    let good = f
        .call_in(
            RU,
            Method::PUT,
            "/api/family/me/listenbrainz",
            Some(&alex),
            Some(json!({ "token": "alex-good" })),
            HOME,
        )
        .await;
    assert_eq!(good.status, StatusCode::OK, "{}", good.body);
    assert_eq!(good.json()["detail"], "Токен действует. Владелец: alex_lb.");

    assert!(
        !f.state
            .listen_brainz
            .submit_listen("alex", "Artist", "Song", None, None, Utc::now())
            .await
    );
    let english = f.get("/api/family/me/listenbrainz", Some(&alex)).await.json();
    let russian = f
        .call_in(
            RU,
            Method::GET,
            "/api/family/me/listenbrainz",
            Some(&alex),
            None,
            HOME,
        )
        .await;
    let trouble = russian.json()["trouble"].clone();
    assert_eq!(trouble["status"], 401);
    assert_eq!(trouble["kind"], english["trouble"]["kind"]);
    assert_eq!(
        trouble["message"],
        "Сервер прослушиваний отклонил ваш токен. Проверьте или замените его."
    );
    assert_ne!(english["trouble"]["message"], trouble["message"]);
    assert_russian(&russian, trouble["message"].as_str().unwrap_or_default());
}

#[tokio::test]
async fn the_app_refuses_in_russian() {
    let f = fam().await;
    let uri = format!("/rest/getFamilyRequests?u=alex&p={ALEX_APP}&v=1.16.1&c=test&f=json&all=true");
    let refused = raw(
        &f.app,
        Method::GET,
        &uri,
        &[("x-octo-language", "ru".to_string())],
        String::new(),
        HOME,
    )
    .await;
    let error = refused.subsonic()["error"].clone();
    assert_eq!(error["code"], 50, "{}", refused.body);
    assert_eq!(
        error["message"],
        "Запросы всех видят только те, кто одобряет запросы."
    );
    assert_russian(&refused, error["message"].as_str().unwrap_or_default());
}
