//! A person's own Last.fm and ListenBrainz links, from their own settings while Octo runs its own
//! music server: what is linked (`getScrobbleLinks`), Last.fm's web approval (`linkLastFm`, after
//! which last.fm sends the person to `/scrobble/lastfm/callback`), a ListenBrainz token checked
//! with ListenBrainz before it is kept (`linkListenBrainz`), and unlinking either. Each acts on the
//! signed-in person only. Sessions and tokens are kept where the admin's own linking keeps them,
//! and never leave the server.

use axum::extract::{RawQuery, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use octo_core::common::dotnet::{eq_ignore_case, is_blank};
use octo_core::settings::{AppSettings, ListenDestination, ServerMode};
use serde_json::{Value, json};
use tracing::{info, warn};

use super::accounts::authenticate_octo_call;
use super::action_helpers::SubsonicCall;
use super::dashboard_address::may_open_dashboard;
use super::manage::common::{manage_err, manage_ok};
use crate::app::AppState;
use crate::controllers::family::account::save_member_listen_brainz_token;
use crate::http::routes::RouteSet;
use crate::services::accounts::Principal;
use crate::services::last_fm::LastFmConnectError;
use crate::services::listen_brainz::listen_server;
use crate::services::manage::errors::ManageError;

/// Where last.fm sends a person back to once they have approved Octo.
pub const LAST_FM_CALLBACK_PATH: &str = "/scrobble/lastfm/callback";
/// Where a person finds their ListenBrainz user token.
pub const LISTEN_BRAINZ_TOKEN_PAGE: &str = "https://listenbrainz.org/settings/";

/// The `octoCode` of each refusal, which the web player keys on.
pub mod octo_code {
    pub const NOT_OCTO: &str = "scrobble-links-not-octo";
    pub const NO_LAST_FM_KEY: &str = "lastfm-no-key";
    pub const LAST_FM_REFUSED: &str = "lastfm-refused";
    pub const TOKEN_MISSING: &str = "listenbrainz-token-missing";
    pub const TOKEN_REFUSED: &str = "listenbrainz-token-refused";
    pub const NOT_SAVED: &str = "scrobble-link-not-saved";
    pub const BAD_CALLBACK: &str = "lastfm-callback-invalid";
}

/// A sentence in two voices: what to do, for an admin who can do it, and whom to ask, for
/// everyone else.
pub struct Words {
    pub admin: &'static str,
    pub others: &'static str,
}

impl Words {
    fn to(&self, admin: bool) -> &'static str {
        if admin { self.admin } else { self.others }
    }
}

/// What a person reads when the server has no Last.fm key.
pub const NO_LAST_FM_KEY: Words = Words {
    admin: "Last.fm needs an API key and shared secret first. Add them on the dashboard's Last.fm page, then link your account here.",
    others: "Last.fm isn't set up on this server yet. Ask your admin to add a Last.fm API key and shared secret in Octo's settings, then link your account here.",
};
/// What a person reads in Navidrome mode, where an admin links everyone on the dashboard.
pub const NOT_OCTO: Words = Words {
    admin: "In Navidrome mode, Last.fm and ListenBrainz are linked on the dashboard, for you and for everyone else. Open its Last.fm or ListenBrainz page.",
    others: "Linking from here needs Octo to run its own music server. Ask your admin to link Last.fm or ListenBrainz for you.",
};
const TOKEN_MISSING: &str =
    "Paste your ListenBrainz user token. You'll find it on listenbrainz.org under Settings.";
const NOT_SAVED: Words = Words {
    admin: "Octo could not save your link. Check that Octo can write its settings file, then try again.",
    others: "Octo could not save your link. Ask your admin to check Octo's settings file.",
};
const SCROBBLING_OFF: Words = Words {
    admin: "Scrobbling is turned off for your account, so nothing is sent. Turn it on under your name on the dashboard's Users page.",
    others: "Your admin has turned off scrobbling for your account, so nothing is sent until they turn it back on.",
};
const SET_IN_ENVIRONMENT: Words = Words {
    admin: "Unlinked for now. This link is set in Octo's environment, so it comes back after Octo restarts. Remove it there to end it for good.",
    others: "Unlinked for now. Your admin set this link in Octo's environment, so it comes back after Octo restarts. Ask them to remove it there.",
};

pub fn routes() -> RouteSet {
    RouteSet::new()
        .subsonic(
            "getScrobbleLinks",
            get(get_scrobble_links).post(get_scrobble_links),
        )
        .subsonic("linkLastFm", get(link_last_fm).post(link_last_fm))
        .subsonic("unlinkLastFm", get(unlink_last_fm).post(unlink_last_fm))
        .subsonic(
            "linkListenBrainz",
            get(link_listen_brainz_in_address).post(link_listen_brainz),
        )
        .subsonic(
            "unlinkListenBrainz",
            get(unlink_listen_brainz).post(unlink_listen_brainz),
        )
        .route(LAST_FM_CALLBACK_PATH, get(last_fm_callback))
}

/// One call, signed in as the person it acts for.
struct Person {
    call: SubsonicCall,
    username: String,
    admin: bool,
    scrobbling_allowed: bool,
}

#[allow(
    clippy::result_large_err,
    reason = "the error is the answer itself, sent at once"
)]
async fn person(state: &AppState, req: Request) -> Result<Person, Response> {
    let call = SubsonicCall::read(state, req).await?;
    if state.settings.startup_mode().mode() != ServerMode::Octo {
        let admin = may_open_dashboard(state, &call).await.unwrap_or(false);
        return Err(refuse(&call, 0, octo_code::NOT_OCTO, NOT_OCTO.to(admin)));
    }
    let principal = authenticate_octo_call(state, &call)
        .await
        .map_err(|refused| *refused)?;
    let Some(username) = principal.username().map(str::to_string) else {
        return Err(refuse(
            &call,
            50,
            octo_code::NOT_OCTO,
            "Sign in with your own account to link Last.fm or ListenBrainz.",
        ));
    };
    let scrobbling_allowed = match &principal {
        Principal::User(user) => user.roles.scrobbling_enabled,
        _ => true,
    };
    Ok(Person {
        call,
        username,
        admin: principal.is_admin(),
        scrobbling_allowed,
    })
}

fn refuse(call: &SubsonicCall, code: i32, octo_code: &'static str, message: &str) -> Response {
    manage_err(call, &ManageError::new(code, octo_code, message))
}

fn last_fm_ready(settings: &AppSettings) -> bool {
    !is_blank(&settings.last_fm.api_key) && !is_blank(&settings.last_fm.api_secret)
}

fn last_fm_status(state: &AppState, settings: &AppSettings, person: &Person) -> Value {
    let user = person.username.as_str();
    let available = last_fm_ready(settings);
    let found = state
        .last_fm_scrobbles
        .users([user])
        .into_iter()
        .find(|entry| eq_ignore_case(&entry.user, user));
    let linked = found.as_ref().is_some_and(|entry| entry.connected);
    json!({
        "available": available,
        "message": (!available).then_some(NO_LAST_FM_KEY.to(person.admin)),
        "linked": linked,
        "account": found.as_ref().and_then(|entry| entry.last_fm_user.clone()),
        "notice": found.as_ref().and_then(|entry| entry.notice.clone()),
        "lastSent": found.as_ref().and_then(|entry| entry.last_sent.clone()),
        "sending": settings.last_fm.scrobble_external_plays,
    })
}

fn own_listen_brainz_token(settings: &AppSettings, user: &str) -> Option<String> {
    settings
        .listen_brainz
        .user_token(user)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
}

/// `getScrobbleLinks`: what the signed-in person has linked. With `verify=true`, their own
/// ListenBrainz token is checked with the server it belongs to, which names its account.
/// `listenBrainz.servers` names the servers `linkListenBrainz` takes a token for.
pub async fn get_scrobble_links(State(state): State<AppState>, req: Request) -> Response {
    let person = match person(&state, req).await {
        Ok(person) => person,
        Err(refused) => return refused,
    };
    let user = person.username.as_str();
    let settings = state.settings.current();
    let own = own_listen_brainz_token(&settings, user);
    let managed = state.family_credentials.is_member(user);
    let shared = own.is_none() && !managed && !is_blank(&settings.listen_brainz.token);
    let verify = person
        .call
        .param("verify")
        .is_some_and(|value| value.eq_ignore_ascii_case("true") || value == "1");
    let servers: Vec<String> = listen_server::servers_for(&settings.listen_brainz, user)
        .into_iter()
        .map(|server| server.name)
        .collect();
    let server = if shared {
        listen_server::server_name(&settings.listen_brainz.url)
    } else {
        listen_server::current_server(&settings.listen_brainz, user).name
    };
    let mut listen_brainz = json!({
        "linked": own.is_some(),
        "sharedToken": shared,
        "server": server,
        "servers": servers,
        "sending": settings.listen_brainz.submit_external_plays,
        "trouble": state.listen_brainz.trouble_for(user),
        "tokenPage": LISTEN_BRAINZ_TOKEN_PAGE,
        "valid": Value::Null,
        "account": Value::Null,
        "detail": Value::Null,
    });
    if verify && let Some(token) = &own {
        let destination = ListenDestination::new(token, settings.listen_brainz.user_url(user));
        let check = state.listen_brainz.validate(&destination).await;
        if check.valid {
            state.listen_brainz.clear_trouble(user);
            listen_brainz["trouble"] = Value::Null;
        }
        listen_brainz["valid"] = json!(check.valid);
        listen_brainz["account"] = json!(check.user_name);
        listen_brainz["detail"] = json!(check.detail);
    }
    manage_ok(
        &person.call,
        "scrobbleLinks",
        json!({
            "user": user,
            "scrobblingAllowed": person.scrobbling_allowed,
            "scrobblingOffMessage": (!person.scrobbling_allowed).then_some(SCROBBLING_OFF.to(person.admin)),
            "lastFm": last_fm_status(&state, &settings, &person),
            "listenBrainz": listen_brainz,
        }),
    )
}

/// The address last.fm sends the person back to: `callbackBase` when the page sends one (its own
/// origin, which is right behind a proxy), else this request's own scheme and host.
fn callback_base(call: &SubsonicCall) -> Option<String> {
    if let Some(given) = call
        .param("callbackBase")
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        let parsed = url::Url::parse(given).ok()?;
        let usable = matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some()
            && parsed.query().is_none()
            && parsed.fragment().is_none()
            && parsed.username().is_empty()
            && parsed.password().is_none();
        return usable.then(|| given.trim_end_matches('/').to_string());
    }
    let host = call.host();
    (!host.is_empty()).then(|| format!("{}://{host}", call.scheme()))
}

/// `linkLastFm`: starts Last.fm's web approval for the signed-in person and answers the last.fm
/// page to open. With no Last.fm key on the server it says so plainly and asks for nothing.
pub async fn link_last_fm(State(state): State<AppState>, req: Request) -> Response {
    let person = match person(&state, req).await {
        Ok(person) => person,
        Err(refused) => return refused,
    };
    if !last_fm_ready(&state.settings.current()) {
        return refuse(
            &person.call,
            0,
            octo_code::NO_LAST_FM_KEY,
            NO_LAST_FM_KEY.to(person.admin),
        );
    }
    let Some(base) = callback_base(&person.call) else {
        return refuse(
            &person.call,
            10,
            octo_code::BAD_CALLBACK,
            "Octo could not tell its own address. Open Octo from its usual address and try again.",
        );
    };
    let code = match state.last_fm_scrobbles.begin_web_link(&person.username) {
        Ok(code) => code,
        Err(refused) => return refuse(&person.call, 0, octo_code::LAST_FM_REFUSED, &refused.message),
    };
    let callback = format!("{base}{LAST_FM_CALLBACK_PATH}?code={code}");
    let url = state.last_fm_scrobbles.web_approval_url(&callback);
    manage_ok(
        &person.call,
        "lastFmLink",
        json!({
            "url": url,
            "expiresInSeconds": crate::services::last_fm::LastFmScrobbleService::WEB_LINK_LIFETIME.num_seconds(),
        }),
    )
}

/// `unlinkLastFm`: stops scrobbling the signed-in person's plays to Last.fm and forgets the
/// session.
pub async fn unlink_last_fm(State(state): State<AppState>, req: Request) -> Response {
    let person = match person(&state, req).await {
        Ok(person) => person,
        Err(refused) => return refused,
    };
    let user = person.username.as_str();
    let from_file = match state.last_fm_scrobbles.disconnect(user) {
        Ok(from_file) => from_file,
        Err(refused) => return refuse(&person.call, 0, octo_code::NOT_SAVED, &refused.message),
    };
    let from_environment = !from_file && state.settings.current().last_fm.session_for(user).is_some();
    let message = if from_environment {
        SET_IN_ENVIRONMENT.to(person.admin)
    } else {
        "Unlinked. To remove Octo from your Last.fm account too, open Settings, Applications on last.fm."
    };
    info!("{user} unlinked their Last.fm account");
    manage_ok(
        &person.call,
        "scrobbleLink",
        json!({ "service": "lastfm", "linked": false, "message": message }),
    )
}

/// `linkListenBrainz` (POST, `token` in the body): checks the token with the server it is from and
/// keeps it for the signed-in person only when that server says it is valid. `server` is one of
/// the names in `getScrobbleLinks`; left out, the server the person is linked to now, else
/// ListenBrainz.
pub async fn link_listen_brainz(State(state): State<AppState>, req: Request) -> Response {
    let person = match person(&state, req).await {
        Ok(person) => person,
        Err(refused) => return refused,
    };
    let user = person.username.clone();
    let token = person
        .call
        .param("token")
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if token.is_empty() {
        return refuse(&person.call, 10, octo_code::TOKEN_MISSING, TOKEN_MISSING);
    }
    let server = match listen_server::chosen_server(
        &state.settings.current().listen_brainz,
        &user,
        person.call.param("server"),
    ) {
        Ok(server) => server,
        Err(words) => return refuse(&person.call, 0, octo_code::TOKEN_REFUSED, &words),
    };
    let destination = ListenDestination::new(&token, &server.url);
    let check = state.listen_brainz.validate(&destination).await;
    if !check.valid {
        return refuse(&person.call, 0, octo_code::TOKEN_REFUSED, &check.detail);
    }
    match save_member_listen_brainz_token(&state, &user, Some(&destination)).await {
        Ok(true) => {}
        Ok(false) => {
            warn!("The ListenBrainz token {user} linked was not saved");
            return refuse(&person.call, 0, octo_code::NOT_SAVED, NOT_SAVED.to(person.admin));
        }
        Err(error) => {
            warn!("The ListenBrainz token {user} linked could not be saved: {error}");
            return refuse(&person.call, 0, octo_code::NOT_SAVED, NOT_SAVED.to(person.admin));
        }
    }
    state.listen_brainz.clear_trouble(&user);
    info!("{user} linked their ListenBrainz account");
    manage_ok(
        &person.call,
        "scrobbleLink",
        json!({
            "service": "listenbrainz",
            "linked": true,
            "server": server.name,
            "account": check.user_name,
            "detail": check.detail,
        }),
    )
}

/// `linkListenBrainz` sent as a GET: refused, so a token never sits in an address, a proxy log
/// or the browser's history.
pub async fn link_listen_brainz_in_address(State(state): State<AppState>, req: Request) -> Response {
    let person = match person(&state, req).await {
        Ok(person) => person,
        Err(refused) => return refused,
    };
    refuse(
        &person.call,
        10,
        octo_code::TOKEN_MISSING,
        "Send the ListenBrainz token in a POST body, never in the address.",
    )
}

/// `unlinkListenBrainz`: forgets the signed-in person's own ListenBrainz token.
pub async fn unlink_listen_brainz(State(state): State<AppState>, req: Request) -> Response {
    let person = match person(&state, req).await {
        Ok(person) => person,
        Err(refused) => return refused,
    };
    let user = person.username.clone();
    let left = listen_server::current_server(&state.settings.current().listen_brainz, &user).name;
    if let Err(error) = save_member_listen_brainz_token(&state, &user, None).await {
        warn!("The ListenBrainz token of {user} could not be removed: {error}");
        return refuse(&person.call, 0, octo_code::NOT_SAVED, NOT_SAVED.to(person.admin));
    }
    state.listen_brainz.clear_trouble(&user);
    info!("{user} unlinked their ListenBrainz account");
    let settings = state.settings.current();
    let shared = !state.family_credentials.is_member(&user) && !is_blank(&settings.listen_brainz.token);
    let message = if shared {
        format!(
            "Unlinked. Your plays now go to the {} account set for this server.",
            listen_server::server_name(&settings.listen_brainz.url)
        )
    } else {
        format!("Unlinked. Your plays are no longer sent to {left}.")
    };
    manage_ok(
        &person.call,
        "scrobbleLink",
        json!({
            "service": "listenbrainz",
            "linked": false,
            "sharedToken": shared,
            "message": message,
        }),
    )
}

/// `GET /scrobble/lastfm/callback?code=&token=`: where last.fm sends the person once they have
/// approved Octo. The one-use code says who started the link; nothing else is trusted. Answers a
/// small page that tells the Octo tab it came from and closes itself.
pub async fn last_fm_callback(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let mut code = String::new();
    let mut token = String::new();
    for (name, value) in url::form_urlencoded::parse(query.as_deref().unwrap_or("").as_bytes()) {
        if name.eq_ignore_ascii_case("code") && code.is_empty() {
            code = value.into_owned();
        } else if name.eq_ignore_ascii_case("token") && token.is_empty() {
            token = value.into_owned();
        }
    }
    if code.trim().is_empty() {
        return callback_page(
            StatusCode::BAD_REQUEST,
            false,
            "This link is missing its code. Start again from your settings in Octo.",
        );
    }
    match state.last_fm_scrobbles.finish_web_link(&code, &token).await {
        Ok((user, session)) => {
            info!("{user} linked their Last.fm account");
            let account = session.last_fm_user.trim();
            let message = if account.is_empty() {
                "Your Last.fm account is linked. You can close this tab.".to_string()
            } else {
                format!("Linked to Last.fm as {account}. You can close this tab.")
            };
            callback_page(StatusCode::OK, true, &message)
        }
        Err(LastFmConnectError::Refused(refused)) => {
            callback_page(StatusCode::BAD_REQUEST, false, &refused.message)
        }
        Err(LastFmConnectError::Settings(error)) => {
            warn!("A Last.fm link was approved but could not be saved: {error}");
            callback_page(StatusCode::SERVICE_UNAVAILABLE, false, NOT_SAVED.to(false))
        }
    }
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// The page the Last.fm callback answers: the outcome in plain words, a message to the Octo tab
/// that opened it (same origin only), and on success a close a moment later.
fn callback_page(status: StatusCode, linked: bool, message: &str) -> Response {
    let title = if linked {
        "Last.fm linked"
    } else {
        "Last.fm not linked"
    };
    let close = if linked {
        "setTimeout(function(){window.close();},1200);"
    } else {
        ""
    };
    let body = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="referrer" content="no-referrer">
<title>{title}</title>
<style>
:root{{color-scheme:dark}}
body{{margin:0;min-height:100vh;display:grid;place-items:center;background:#141418;color:#EDEDF0;font:15px/1.5 "Segoe UI Variable","Segoe UI",Inter,system-ui,sans-serif}}
main{{max-width:420px;margin:24px;padding:28px 28px 24px;background:#1F1F25;border:1px solid #2C2C34;border-radius:16px}}
h1{{margin:0 0 8px;font-size:18px;font-weight:600}}
p{{margin:0;color:#B8B8C2}}
</style>
</head>
<body>
<main><h1>{title}</h1><p>{message}</p></main>
<script>
try{{if(window.opener&&!window.opener.closed){{window.opener.postMessage({{octo:"lastfm-link",linked:{linked}}},window.location.origin);}}}}catch(e){{}}
{close}
</script>
</body>
</html>
"#,
        title = title,
        message = escape_html(message),
        linked = linked,
        close = close,
    );
    let mut response = (status, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}
