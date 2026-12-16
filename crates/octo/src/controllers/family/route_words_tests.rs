//! Every family and import route answers in the language asked for (PLAN §4.14b B11, §4.14e
//! "Route test", §4.14f F6): the routes come from `controllers::family::routes()`,
//! `controllers::subsonic::family::routes()` and `controllers::subsonic::imports::routes()`
//! (the dashboard's `/api/admin/*` left out), so a route added without a case here fails. Each
//! case is asked in English, Russian and the pseudo-language: an answer with words says so in
//! `Content-Language` and `Vary`, its Russian word fields hold no Latin word outside the brand
//! list and this test's own seed names, and no pseudo-language word field is its English one.
//! A wordless answer claims no language. `getPlaylist` of an `oi` playlist is asked too.

use std::collections::BTreeSet;

use crate::middleware::language::tests::word_fields;
use octo_core::i18n::{brands, latin_left};

use super::*;

/// The word fields of the family and import routes (CONTRACTS "S1f-s", per route).
const WORD_FIELDS: [&str; 13] = [
    "message",
    "error",
    "label",
    "failure",
    "detail",
    "titleWords",
    "linksMessage",
    "linksFix",
    "removeProblem",
    "proxyWarning",
    "libraryProblem",
    "playlistNote",
    "partial",
];

/// The names this test seeds, the only Latin words a Russian answer may carry beside brands.
const SEEDS: [&str; 7] = ["alex", "Alex", "sam", "Sam", "winters", "nope", "of-nobody"];

/// The Subsonic parameters a refusal names, as the client sends them.
const PARAMETERS: [&str; 4] = ["u", "id", "name", "token"];

/// Who asks.
#[derive(Clone, Copy)]
enum Who {
    Nobody,
    Alex,
    Owner,
    AlexApp,
}

/// What a case expects: words, no words, or words only in some states (a list that is empty
/// here, a setting not made), whose answer still names its language when it names one.
#[derive(Clone, Copy)]
enum Says {
    Words,
    Wordless,
    Maybe,
}

struct Case {
    template: &'static str,
    method: Method,
    uri: &'static str,
    who: Who,
    body: Option<Value>,
    says: Says,
}

fn case(template: &'static str, method: Method, uri: &'static str, who: Who) -> Case {
    Case {
        template,
        method,
        uri,
        who,
        body: None,
        says: Says::Words,
    }
}

fn signed_out(template: &'static str, method: Method, uri: &'static str) -> Case {
    case(template, method, uri, Who::Nobody)
}

fn app(template: &'static str, uri: &'static str) -> Case {
    case(template, Method::GET, uri, Who::AlexApp)
}

impl Case {
    fn with(mut self, body: Value) -> Case {
        self.body = Some(body);
        self
    }

    fn wordless(mut self) -> Case {
        self.says = Says::Wordless;
        self
    }

    fn maybe(mut self) -> Case {
        self.says = Says::Maybe;
        self
    }
}

fn cases() -> Vec<Case> {
    use Method as M;
    vec![
        case("/api/family/auth", M::POST, "/api/family/auth", Who::Nobody)
            .with(json!({ "username": "alex", "password": "nope" })),
        signed_out("/api/family/session", M::GET, "/api/family/session"),
        case("/api/family/session", M::GET, "/api/family/session", Who::Owner),
        signed_out("/api/family/handoff", M::POST, "/api/family/handoff").with(json!({ "token": "nope" })),
        signed_out("/api/family/public-address", M::PUT, "/api/family/public-address")
            .with(json!({ "url": "" })),
        signed_out(
            "/api/family/public-address/check",
            M::POST,
            "/api/family/public-address/check",
        )
        .with(json!({})),
        case("/family/hello", M::GET, "/family/hello", Who::Nobody).wordless(),
        signed_out("/api/family/signout", M::POST, "/api/family/signout").wordless(),
        case("/api/family/join", M::POST, "/api/family/join", Who::Nobody)
            .with(json!({ "token": "nope", "password": "nope" })),
        signed_out("/api/family/me", M::GET, "/api/family/me"),
        signed_out("/api/family/me/login", M::GET, "/api/family/me/login"),
        signed_out("/api/family/me/devices", M::GET, "/api/family/me/devices"),
        case(
            "/api/family/me/devices/{id}",
            M::DELETE,
            "/api/family/me/devices/nope",
            Who::Alex,
        ),
        case(
            "/api/family/me/requests",
            M::GET,
            "/api/family/me/requests",
            Who::Alex,
        )
        .maybe(),
        case(
            "/api/family/me/requests/{id}",
            M::DELETE,
            "/api/family/me/requests/nope",
            Who::Alex,
        ),
        signed_out("/api/family/me/saved", M::GET, "/api/family/me/saved"),
        signed_out(
            "/api/family/me/saved/{id}",
            M::DELETE,
            "/api/family/me/saved/nope",
        ),
        signed_out("/api/family/me/library", M::GET, "/api/family/me/library"),
        signed_out(
            "/api/family/me/library/{id}",
            M::DELETE,
            "/api/family/me/library/nope",
        ),
        signed_out("/api/family/me/password", M::PUT, "/api/family/me/password").with(json!({})),
        signed_out("/api/family/me/leave", M::POST, "/api/family/me/leave").with(json!({})),
        signed_out("/api/family/me/quality", M::PUT, "/api/family/me/quality").with(json!({})),
        case("/api/family/me/ntfy", M::PUT, "/api/family/me/ntfy", Who::Alex).with(json!({ "topic": "a/b" })),
        signed_out("/api/family/me/lastfm", M::GET, "/api/family/me/lastfm"),
        case(
            "/api/family/me/listenbrainz",
            M::GET,
            "/api/family/me/listenbrainz",
            Who::Alex,
        )
        .maybe(),
        signed_out(
            "/api/family/me/listenbrainz/validate",
            M::POST,
            "/api/family/me/listenbrainz/validate",
        )
        .with(json!({})),
        signed_out("/api/family/me/listening", M::GET, "/api/family/me/listening"),
        signed_out("/api/family/me/keep-ready", M::GET, "/api/family/me/keep-ready"),
        case(
            "/api/family/me/imports",
            M::GET,
            "/api/family/me/imports",
            Who::Alex,
        ),
        case(
            "/api/family/me/imports/text",
            M::POST,
            "/api/family/me/imports/text",
            Who::Alex,
        )
        .with(json!({ "text": " " })),
        case(
            "/api/family/me/imports/file",
            M::POST,
            "/api/family/me/imports/file",
            Who::Alex,
        ),
        case(
            "/api/family/me/imports/get-missing",
            M::POST,
            "/api/family/me/imports/get-missing",
            Who::Alex,
        )
        .with(json!({ "on": false })),
        case(
            "/api/family/me/imports/pause",
            M::POST,
            "/api/family/me/imports/pause",
            Who::Alex,
        )
        .with(json!({ "paused": true })),
        case(
            "/api/family/me/imports/stream",
            M::POST,
            "/api/family/me/imports/stream",
            Who::Alex,
        ),
        case(
            "/api/family/me/imports/{id}/stream",
            M::POST,
            "/api/family/me/imports/nope/stream",
            Who::Alex,
        )
        .with(json!({ "on": true })),
        case(
            "/api/family/me/imports/{id}/get-missing",
            M::POST,
            "/api/family/me/imports/nope/get-missing",
            Who::Alex,
        )
        .with(json!({ "on": true })),
        signed_out("/api/family/cover/{id}", M::GET, "/api/family/cover/nope"),
        signed_out(
            "/api/family/me/lastfm/{action}",
            M::POST,
            "/api/family/me/lastfm/nope",
        )
        .with(json!({})),
        case("/api/family/accounts", M::GET, "/api/family/accounts", Who::Alex),
        case("/api/family/members", M::GET, "/api/family/members", Who::Alex),
        case(
            "/api/family/members/{name}",
            M::DELETE,
            "/api/family/members/of-nobody",
            Who::Owner,
        )
        .with(json!({ "confirm": "of-nobody" })),
        case(
            "/api/family/members/{name}/invite",
            M::POST,
            "/api/family/members/of-nobody/invite",
            Who::Owner,
        ),
        case(
            "/api/family/members/{name}/repair",
            M::POST,
            "/api/family/members/of-nobody/repair",
            Who::Owner,
        ),
        case(
            "/api/family/members/{name}/reset",
            M::POST,
            "/api/family/members/of-nobody/reset",
            Who::Owner,
        ),
        case("/api/family/requests", M::GET, "/api/family/requests", Who::Owner).maybe(),
        case(
            "/api/family/requests/{id}/approve",
            M::POST,
            "/api/family/requests/nope/approve",
            Who::Owner,
        )
        .with(json!({})),
        case(
            "/api/family/requests/{id}/decline",
            M::POST,
            "/api/family/requests/nope/decline",
            Who::Owner,
        )
        .with(json!({})),
        case("/api/family/devices", M::GET, "/api/family/devices", Who::Alex),
        signed_out("/api/family/listening", M::GET, "/api/family/listening"),
        case(
            "/api/family/devices/{id}",
            M::DELETE,
            "/api/family/devices/nope",
            Who::Owner,
        ),
        case(
            "/api/family/playlists",
            M::POST,
            "/api/family/playlists",
            Who::Alex,
        )
        .with(json!({ "name": " " })),
        case(
            "/api/family/playlists/{id}",
            M::DELETE,
            "/api/family/playlists/nope",
            Who::Alex,
        ),
        case("/api/family/load", M::GET, "/api/family/load", Who::Alex),
        case("/api/family/enable", M::POST, "/api/family/enable", Who::Alex).with(json!({})),
        case(
            "/api/family/libraries",
            M::GET,
            "/api/family/libraries",
            Who::Alex,
        ),
        case("/api/family/unrated", M::GET, "/api/family/unrated", Who::Alex),
        case(
            "/api/family/unrated/mark",
            M::POST,
            "/api/family/unrated/mark",
            Who::Alex,
        ),
        signed_out("/api/family/signin/start", M::POST, "/api/family/signin/start").with(json!({})),
        case(
            "/api/family/signin/redeem",
            M::POST,
            "/api/family/signin/redeem",
            Who::Nobody,
        )
        .with(json!({ "token": " " })),
        case(
            "/api/family/signin/redeem/{id}",
            M::GET,
            "/api/family/signin/redeem/nope",
            Who::Nobody,
        )
        .wordless(),
        signed_out(
            "/api/family/signin/{token}/pending",
            M::GET,
            "/api/family/signin/nope/pending",
        ),
        signed_out(
            "/api/family/signin/{token}/decide",
            M::POST,
            "/api/family/signin/nope/decide",
        )
        .with(json!({})),
        signed_out(
            "/api/family/signin/{token}/box",
            M::PUT,
            "/api/family/signin/nope/box",
        )
        .with(json!({}))
        .wordless(),
        app("/rest/getFamily", "/rest/getFamily").maybe(),
        app("/rest/setFamilyQuality", "/rest/setFamilyQuality?home=Loud"),
        app(
            "/rest/setFamilyDeviceQuality",
            "/rest/setFamilyDeviceQuality?id=nope&mode=Account",
        ),
        app("/rest/getFamilyRequests", "/rest/getFamilyRequests?state=Nope"),
        app("/rest/requestCopy", "/rest/requestCopy?id=nope").maybe(),
        app("/rest/cancelFamilyRequest", "/rest/cancelFamilyRequest?id=nope"),
        app(
            "/rest/decideFamilyRequest",
            "/rest/decideFamilyRequest?id=nope&approve=true",
        ),
        app("/rest/getFamilyDevices", "/rest/getFamilyDevices?all=true"),
        app("/rest/forgetFamilyDevice", "/rest/forgetFamilyDevice?id=nope"),
        app("/rest/getFamilyLogin", "/rest/getFamilyLogin").wordless(),
        app(
            "/rest/changeFamilyPassword",
            "/rest/changeFamilyPassword?current=nope&next=nope",
        ),
        app("/rest/removeFromMyLibrary", "/rest/removeFromMyLibrary?id=nope").wordless(),
        app(
            "/rest/createFamilyPlaylist",
            "/rest/createFamilyPlaylist?name=%20",
        ),
        app("/rest/startFamilySignIn", "/rest/startFamilySignIn").wordless(),
        case(
            "/rest/redeemFamilySignIn",
            M::GET,
            "/rest/redeemFamilySignIn?f=json&token=%20",
            Who::Nobody,
        ),
        app(
            "/rest/getFamilySignInPending",
            "/rest/getFamilySignInPending?token=nope",
        ),
        app(
            "/rest/decideFamilySignIn",
            "/rest/decideFamilySignIn?token=nope&allow=true",
        ),
        app(
            "/rest/putFamilySignInBox",
            "/rest/putFamilySignInBox?token=nope&box=nope",
        ),
        case(
            "/rest/getFamilySignInRedeem",
            M::GET,
            "/rest/getFamilySignInRedeem?f=json&id=nope",
            Who::Nobody,
        )
        .wordless(),
        app("/rest/getImports", "/rest/getImports"),
        app("/rest/getImport", "/rest/getImport?id=nope"),
        app(
            "/rest/importAction",
            "/rest/importAction?id=nope&action=stream&on=true",
        ),
        app("/rest/getImportServices", "/rest/getImportServices").maybe(),
        app("/rest/importText", "/rest/importText?text=%20"),
        case("/rest/importFile", M::POST, "/rest/importFile", Who::AlexApp),
    ]
}

impl Fam {
    /// One case asked in `language`.
    async fn ask_case(&self, case: &Case, language: &str) -> Reply {
        match case.who {
            Who::AlexApp => {
                let joiner = if case.uri.contains('?') { '&' } else { '?' };
                let uri = format!("{}{joiner}u=alex&p={ALEX_APP}&v=1.16.1&c=test&f=json", case.uri);
                let headers = [("x-octo-language", language.to_string())];
                raw(
                    &self.app,
                    case.method.clone(),
                    &uri,
                    &headers,
                    String::new(),
                    HOME,
                )
                .await
            }
            who => {
                let cookie = match who {
                    Who::Alex => Some(self.alex()),
                    Who::Owner => Some(self.owner_cookie()),
                    _ => None,
                };
                self.call_in(
                    Some(language),
                    case.method.clone(),
                    case.uri,
                    cookie.as_deref(),
                    case.body.clone(),
                    HOME,
                )
                .await
            }
        }
    }
}

fn language_of(reply: &Reply) -> Option<String> {
    reply
        .headers
        .get("content-language")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn varies(reply: &Reply) -> bool {
    reply
        .headers
        .get_all("vary")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|name| name.trim().eq_ignore_ascii_case("x-octo-language"))
}

/// A sentence without the folder paths it names: a path is the server's own data.
fn without_paths(text: &str) -> String {
    text.split(' ')
        .filter(|word| !word.starts_with('/'))
        .collect::<Vec<_>>()
        .join(" ")
}

fn body_of(reply: &Reply) -> Value {
    serde_json::from_str(&reply.body).unwrap_or(Value::Null)
}

/// What is wrong with one case.
async fn problems_of(f: &Fam, case: &Case) -> Vec<String> {
    let at = format!("{} {}", case.method, case.uri);
    let en = f.ask_case(case, "en").await;
    let ru = f.ask_case(case, "ru").await;
    let pseudo = f.ask_case(case, "qps").await;
    let mut problems = Vec::new();
    if let Says::Maybe = case.says {
        for (reply, code) in [(&en, "en"), (&ru, "ru"), (&pseudo, "qps")] {
            if let Some(said) = language_of(reply)
                && (said != code || !varies(reply))
            {
                problems.push(format!(
                    "{at} in {code}: Content-Language {said} (Vary named: {})",
                    varies(reply)
                ));
            }
        }
    }
    if let Says::Wordless = case.says {
        for (reply, code) in [(&en, "en"), (&ru, "ru")] {
            if let Some(said) = language_of(reply) {
                problems.push(format!(
                    "{at} in {code}: a wordless answer says Content-Language {said}"
                ));
            }
        }
        return problems;
    }
    for (reply, code) in [(&en, "en"), (&ru, "ru"), (&pseudo, "qps")] {
        if matches!(case.says, Says::Maybe) {
            continue;
        }
        if language_of(reply).as_deref() != Some(code) {
            problems.push(format!(
                "{at} in {code}: Content-Language {:?} ({} {})",
                language_of(reply),
                reply.status,
                reply.body
            ));
        }
        if !varies(reply) {
            problems.push(format!("{at} in {code}: no Vary: X-Octo-Language"));
        }
    }
    let english = word_fields(&body_of(&en), &WORD_FIELDS);
    if english.is_empty() && matches!(case.says, Says::Words) {
        problems.push(format!("{at}: no word field in {}", en.body));
    }
    let mut allowed = brands();
    allowed.extend(SEEDS.iter().chain(&PARAMETERS).map(|seed| (*seed).to_string()));
    for (path, text) in word_fields(&body_of(&ru), &WORD_FIELDS) {
        if let Some(word) = latin_left(&without_paths(&text), &allowed) {
            problems.push(format!("{at} in ru: {path} says {word:?} in {text:?}"));
        }
    }
    for (path, text) in word_fields(&body_of(&pseudo), &WORD_FIELDS) {
        let same = english.iter().any(|(was, said)| *was == path && *said == text);
        if same && !text.trim().is_empty() && !SEEDS.contains(&text.as_str()) {
            problems.push(format!(
                "{at} in the pseudo-language: {path} is the English {text:?}"
            ));
        }
    }
    problems
}

/// The routes the test must cover: every template of the three route sets but the dashboard's,
/// each Subsonic endpoint once (its `.view` twin answers the same).
fn covered_templates() -> BTreeSet<String> {
    crate::controllers::family::routes()
        .merge(crate::controllers::subsonic::family::routes())
        .merge(crate::controllers::subsonic::imports::routes())
        .templates()
        .into_iter()
        .filter(|template| !template.starts_with("/api/admin/") && !template.ends_with(".view"))
        .collect()
}

#[test]
fn every_family_and_import_route_has_a_language_case() {
    let asked: BTreeSet<String> = cases().iter().map(|case| case.template.to_string()).collect();
    let routes = covered_templates();
    let missing: Vec<&String> = routes.difference(&asked).collect();
    assert!(missing.is_empty(), "routes with no language case: {missing:?}");
    let stray: Vec<&String> = asked.difference(&routes).collect();
    assert!(stray.is_empty(), "cases for routes that do not exist: {stray:?}");
}

#[tokio::test]
async fn every_family_and_import_route_answers_in_the_language_asked_for() {
    let f = fam().await;
    let mut problems = Vec::new();
    for case in cases() {
        problems.extend(problems_of(&f, &case).await);
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[tokio::test]
async fn an_answer_without_the_header_is_english_and_remembers_nothing() {
    let f = fam().await;
    let english = f
        .call(
            Method::DELETE,
            "/api/family/me/requests/nope",
            Some(&f.alex()),
            None,
            HOME,
        )
        .await;
    assert_eq!(language_of(&english).as_deref(), Some("en"), "{}", english.body);
    assert_eq!(f.state.family_store.language("alex"), Lang::En);
    assert!(!f.state.family_store.snapshot().languages.contains_key("alex"));
    let russian = f
        .call_in(
            Some("ru"),
            Method::GET,
            "/api/family/me",
            Some(&f.alex()),
            None,
            HOME,
        )
        .await;
    assert_eq!(russian.status, StatusCode::OK, "{}", russian.body);
    assert_eq!(f.state.family_store.language("alex"), Lang::Ru);
    let unknown = f
        .call_in(
            Some("de"),
            Method::GET,
            "/api/family/me",
            Some(&f.alex()),
            None,
            HOME,
        )
        .await;
    assert_eq!(unknown.status, StatusCode::OK, "{}", unknown.body);
    assert_eq!(
        f.state.family_store.language("alex"),
        Lang::Ru,
        "a language Octo does not speak changes nothing"
    );
}

#[tokio::test]
async fn an_app_call_remembers_the_language_its_member_asked_in() {
    let f = fam().await;
    let uri = format!("/rest/getFamily?u=alex&p={ALEX_APP}&v=1.16.1&c=test&f=json");
    let reply = raw(
        &f.app,
        Method::GET,
        &uri,
        &[("x-octo-language", "ru-RU".to_string())],
        String::new(),
        HOME,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(f.state.family_store.language("alex"), Lang::Ru);
}
