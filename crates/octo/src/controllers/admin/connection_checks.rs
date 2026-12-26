//! The dashboard's connection tests that save nothing: the notification test over the card's
//! typed values, and the Navidrome and Soulseek checks, each answered in plain words.

use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use octo_core::common::dotnet::eq_ignore_case;
use octo_core::settings::NotificationSettings;
use octo_core::soulseek::SoulseekLinkState;
use octo_core::soulseek::soulseek_client::{parse_server_reading, parse_session, session_payload};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::warn;

use super::json_body::{FromBody, Shape, bind_body, bind_optional_body, text_record};
use super::plumbing::{SECRET_PLACEHOLDER, error_json, object_result, ok};
use crate::app::AppState;
use crate::services::library::navidrome_song_walk::NAVIDROME_HAD_AN_ERROR;
use crate::services::notifications::SinkFailure;
use crate::services::subsonic::navidrome_version::ServerInfo;

/// Check 1's failure when nothing answers at the Navidrome address.
pub(crate) const NAVIDROME_UNREACHABLE: &str = "Nothing answered at this address. If Navidrome runs in Octo's docker-compose, use http://navidrome:4533. Otherwise use the server's network address, such as http://192.168.1.10:4533.";
/// Check 1's failure when nothing answers at the slskd address.
const SLSKD_UNREACHABLE: &str = "Nothing answered at this address. If Soulseek runs in Octo's docker-compose, use http://slskd:5030. Otherwise use the address you open slskd at.";
/// How long each request of a test waits for an answer.
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct NotificationTestRequest {
    pub ntfy_url: Option<String>,
    pub ntfy_token: Option<String>,
    pub discord_webhook_url: Option<String>,
}

impl FromBody for NotificationTestRequest {
    const SHAPE: &'static Shape = text_record!(
        "Octo.Controllers.AdminController+NotificationTestRequest",
        "ntfyUrl",
        "ntfyToken",
        "discordWebhookUrl"
    );
}

/// `POST /api/admin/test-notification`: sends a test notification through every sink, over the
/// card's typed values when the page sends them and over the saved ones when it sends no body.
/// Each sink's outcome keeps the transport's own `detail` and adds plain `words`.
pub async fn test_notification(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let request: Option<NotificationTestRequest> = match bind_optional_body(&headers, &body) {
        Ok(request) => request,
        Err(res) => return res,
    };
    let saved = state.settings.current().notifications.clone();
    let typed = match request {
        None => None,
        Some(request) => match typed_notifications(&request, &saved) {
            Ok(typed) => Some(typed),
            Err(words) => return error_json(StatusCode::BAD_REQUEST, words),
        },
    };
    let outcomes = state.notifications.send_test_with(typed).await;
    let results: Vec<Value> = outcomes
        .iter()
        .map(|outcome| {
            let result = &outcome.result;
            json!({
                "sink": result.sink,
                "configured": result.configured,
                "ok": result.ok,
                "detail": result.detail,
                "words": sink_words(&result.sink, result.configured, result.ok, outcome.failure),
            })
        })
        .collect();
    let nothing_set_up = outcomes.iter().all(|outcome| !outcome.result.configured);
    ok(&json!({
        "results": results,
        "words": nothing_set_up.then_some("Add an ntfy topic or a Discord webhook first."),
    }))
}

/// The saved notification settings with the card's three fields in place of the saved ones. A
/// field left out is blank. The placeholder means the saved secret: the token only at the saved
/// ntfy address, the webhook as saved.
fn typed_notifications(
    request: &NotificationTestRequest,
    saved: &NotificationSettings,
) -> Result<NotificationSettings, &'static str> {
    let field = |value: Option<&str>| value.unwrap_or("").trim().to_string();
    let ntfy_url = field(request.ntfy_url.as_deref());
    let typed_token = field(request.ntfy_token.as_deref());
    let ntfy_token = if typed_token == SECRET_PLACEHOLDER {
        if !same_address(&ntfy_url, &saved.ntfy_url) {
            return Err("Retype the ntfy access token for the new address.");
        }
        saved.ntfy_token.clone()
    } else if typed_token.contains(SECRET_PLACEHOLDER) {
        return Err("Retype the whole ntfy access token.");
    } else {
        typed_token
    };
    let typed_webhook = field(request.discord_webhook_url.as_deref());
    let discord_webhook_url = if typed_webhook == SECRET_PLACEHOLDER {
        saved.discord_webhook_url.clone()
    } else {
        typed_webhook
    };
    Ok(NotificationSettings {
        ntfy_url,
        ntfy_token,
        discord_webhook_url,
        ..saved.clone()
    })
}

/// Two addresses or names compared as a save compares them: trimmed, without a last `/`,
/// ignoring case.
fn same_address(typed: &str, saved: &str) -> bool {
    let address = |url: &str| url.trim().trim_end_matches('/').to_string();
    eq_ignore_case(&address(typed), &address(saved))
}

/// The plain words for one sink's outcome, never holding a status code; None for a sink the
/// page has no words for.
fn sink_words(sink: &str, configured: bool, ok: bool, failure: Option<SinkFailure>) -> Option<&'static str> {
    let refused =
        |codes: &[u16]| matches!(failure, Some(SinkFailure::Status(status)) if codes.contains(&status));
    Some(match (sink, configured, ok) {
        ("ntfy", false, _) => "ntfy: not set up.",
        ("ntfy", true, true) => "ntfy: sent. Check your phone.",
        ("ntfy", true, false) if refused(&[401, 403]) => {
            "ntfy refused the access token. Check it, or clear it if your ntfy server needs no sign-in."
        }
        ("ntfy", true, false) if refused(&[404]) => "ntfy has no such topic. Check the address.",
        ("ntfy", true, false) => "Octo can't reach ntfy. Check the address.",
        ("discord", false, _) => "Discord: not set up.",
        ("discord", true, true) => "Discord: sent. Check the channel.",
        ("discord", true, false) if refused(&[401, 403, 404]) => {
            "Discord refused the webhook. Copy it again from the channel's settings."
        }
        ("discord", true, false) => "Octo can't reach Discord. Check the webhook address.",
        _ => return None,
    })
}

/// The secret a test uses: the typed one, or the saved one when the page sent the placeholder
/// and each (typed, saved) pair names the same place. None when the placeholder came with a
/// change.
fn saved_secret(typed: Option<&str>, same: &[(&str, Option<&str>)], saved: Option<&str>) -> Option<String> {
    let typed = typed.unwrap_or("");
    if typed != SECRET_PLACEHOLDER {
        return Some(typed.to_string());
    }
    same.iter()
        .all(|(now, before)| same_address(now, before.unwrap_or("")))
        .then(|| saved.unwrap_or("").to_string())
}

/// One line of a test's answer.
fn check(state: &'static str, text: impl Into<String>) -> Value {
    json!({ "state": state, "text": text.into() })
}

/// True when a check failed, which stops the later ones.
fn failed(checks: &[Value]) -> bool {
    checks.iter().any(|check| check["state"] == "fail")
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct NavidromeTestRequest {
    pub url: Option<String>,
    pub admin_username: Option<String>,
    pub admin_password: Option<String>,
}

impl FromBody for NavidromeTestRequest {
    const SHAPE: &'static Shape = text_record!(
        "Octo.Controllers.AdminController+NavidromeTestRequest",
        "url",
        "adminUsername",
        "adminPassword"
    );
}

/// `POST /api/admin/navidrome/test`: whether Navidrome answers at the typed address, and, with a
/// username, whether it signs in as an admin. It never counts toward the sign-in throttle and
/// never keeps the sign-in.
pub async fn test_navidrome(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let request: NavidromeTestRequest = match bind_body(&headers, &body, "request") {
        Ok(request) => request,
        Err(res) => return res,
    };
    let url = request
        .url
        .as_deref()
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_string();
    if crate::services::address_guard::is_blocked_url(&url) {
        return object_result(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": "That address is not allowed." }),
        );
    }
    let username = request.admin_username.as_deref().unwrap_or("").trim().to_string();
    let saved = state.settings.current().subsonic.clone();
    let Some(password) = saved_secret(
        request.admin_password.as_deref(),
        &[
            (&url, saved.url.as_deref()),
            (&username, saved.admin_username.as_deref()),
        ],
        saved.admin_password.as_deref(),
    ) else {
        return object_result(
            StatusCode::BAD_REQUEST,
            &json!({
                "ok": false,
                "error": "Retype the Navidrome admin password for the new address or user name.",
            }),
        );
    };

    let mut checks = Vec::new();
    let ping = state
        .http
        .get(format!("{url}/rest/ping?f=json&v=1.16.1&c=octo"))
        .timeout(TEST_TIMEOUT)
        .send()
        .await;
    let ping_answered = ping.is_ok();
    let version = match ping {
        Err(e) => {
            warn!("The Navidrome test reached nothing at {url}: {e}");
            checks.push(check("fail", NAVIDROME_UNREACHABLE));
            None
        }
        Ok(response) => match navidrome_version(&response.bytes().await.unwrap_or_default()) {
            Some(version) => {
                checks.push(check("ok", "Navidrome answers at this address."));
                version
            }
            None => {
                checks.push(check(
                    "fail",
                    "Something answered, but it isn't Navidrome. Check the address and port.",
                ));
                None
            }
        },
    };
    let saved_url = saved.url.as_deref().unwrap_or("").trim().trim_end_matches('/');
    if ping_answered && !url.is_empty() && url == saved_url {
        state.subsonic_proxy.navidrome_proof().forget();
    }
    if !failed(&checks) && !username.is_empty() {
        checks.push(navidrome_sign_in(&state, &url, &username, &password).await);
    }

    let passed = !failed(&checks);
    let message = version
        .as_deref()
        .filter(|_| passed)
        .map(|version| format!("Connected to Navidrome {version}."));
    ok(&json!({
        "ok": passed,
        "message": message,
        "version": version,
        "checks": checks,
    }))
}

/// Navidrome's version from a ping answer: None when the answer is not Navidrome's, Some(None)
/// when it is Navidrome's and names no version. Navidrome answers a ping without credentials
/// with an error that still carries `type` and `serverVersion`.
fn navidrome_version(body: &[u8]) -> Option<Option<String>> {
    let document: Value = serde_json::from_slice(body).ok()?;
    let server = ServerInfo::read(&document).filter(ServerInfo::is_navidrome)?;
    Some(
        server
            .server_version
            .as_deref()
            .and_then(|version| version.split_whitespace().next())
            .map(str::to_string),
    )
}

/// Check 2: one sign-in at Navidrome's `/auth/login`, as the dashboard's sign-in makes it, with
/// nothing kept and nothing counted.
async fn navidrome_sign_in(state: &AppState, url: &str, username: &str, password: &str) -> Value {
    let payload = octo_core::json::to_string(&json!({ "username": username, "password": password }));
    let reply = state
        .http
        .post(format!("{url}/auth/login"))
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .timeout(TEST_TIMEOUT)
        .body(payload)
        .send()
        .await;
    let response = match reply {
        Ok(response) => response,
        Err(e) => {
            warn!("The Navidrome test could not sign in at {url}: {e}");
            return check("fail", NAVIDROME_UNREACHABLE);
        }
    };
    match response.status().as_u16() {
        429 => {
            return check(
                "warn",
                "Navidrome is limiting sign-ins. Wait half a minute and test again.",
            );
        }
        401 | 403 => return check("fail", "That username or password is wrong."),
        status if !(200..300).contains(&status) => {
            warn!("The Navidrome test's sign-in at {url} answered {status}");
            return check("fail", NAVIDROME_HAD_AN_ERROR);
        }
        _ => {}
    }
    let Ok(document) = serde_json::from_slice::<Value>(&response.bytes().await.unwrap_or_default()) else {
        return check("fail", NAVIDROME_HAD_AN_ERROR);
    };
    if document.get("isAdmin") != Some(&Value::Bool(true)) {
        return check("fail", "That account isn't a Navidrome admin.");
    }
    let name = document
        .get("username")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(username);
    check("ok", format!("Signed in as {name}, a Navidrome admin."))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct SoulseekTestRequest {
    pub base_url: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl FromBody for SoulseekTestRequest {
    const SHAPE: &'static Shape = text_record!(
        "Octo.Controllers.AdminController+SoulseekTestRequest",
        "baseUrl",
        "username",
        "password"
    );
}

/// `POST /api/admin/soulseek/test`: whether slskd answers at the typed address, takes the typed
/// web sign-in, and is logged in to Soulseek. It works while Soulseek is switched off, and keeps
/// nothing.
pub async fn test_soulseek(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let request: SoulseekTestRequest = match bind_body(&headers, &body, "request") {
        Ok(request) => request,
        Err(res) => return res,
    };
    let base = request
        .base_url
        .as_deref()
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_string();
    if crate::services::address_guard::is_blocked_url(&base) {
        return object_result(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": "That address is not allowed." }),
        );
    }
    let username = request.username.as_deref().unwrap_or("").trim().to_string();
    let saved = state.settings.current().soulseek.clone();
    let Some(password) = saved_secret(
        request.password.as_deref(),
        &[
            (&base, saved.base_url.as_deref()),
            (&username, saved.username.as_deref()),
        ],
        saved.password.as_deref(),
    ) else {
        return object_result(
            StatusCode::BAD_REQUEST,
            &json!({
                "ok": false,
                "error": "Retype the slskd password for the new address or user name.",
            }),
        );
    };

    let application = format!("{base}/api/v0/application");
    let mut checks = Vec::new();
    match state.http.get(&application).timeout(TEST_TIMEOUT).send().await {
        Ok(_) => checks.push(check("ok", "slskd answers at this address.")),
        Err(e) => {
            warn!("The Soulseek test reached nothing at {base}: {e}");
            checks.push(check("fail", SLSKD_UNREACHABLE));
        }
    }
    let token = if failed(&checks) {
        None
    } else {
        let token = slskd_token(&state, &base, &username, &password).await;
        checks.push(match token {
            Some(_) => check("ok", "Signed in to slskd."),
            None => check(
                "fail",
                "slskd refused this user name and password. They are slskd's web sign-in, not your Soulseek account.",
            ),
        });
        token
    };
    if let Some(token) = token {
        let text = match state
            .http
            .get(&application)
            .bearer_auth(token)
            .timeout(TEST_TIMEOUT)
            .send()
            .await
        {
            Ok(response) => response.text().await.unwrap_or_default(),
            Err(_) => String::new(),
        };
        let reading = parse_server_reading(&text);
        checks.push(match (reading.link, reading.username.as_deref()) {
            (SoulseekLinkState::LoggedIn, Some(name)) if !name.is_empty() => {
                check("ok", format!("slskd is logged in to Soulseek as {name}."))
            }
            (SoulseekLinkState::LoggedIn, _) => check("ok", "slskd is logged in to Soulseek."),
            _ => check(
                "warn",
                "slskd is not logged in to Soulseek. Check SLSKD_SOULSEEK_USERNAME and SLSKD_SOULSEEK_PASSWORD in .env.",
            ),
        });
    }

    let all_passed = checks.len() == 3 && checks.iter().all(|check| check["state"] == "ok");
    ok(&json!({
        "ok": !failed(&checks),
        "message": all_passed.then_some("slskd is ready."),
        "checks": checks,
    }))
}

/// Check 2: slskd's token for the typed web sign-in, or None when slskd refused it or answered
/// something else.
async fn slskd_token(state: &AppState, base: &str, username: &str, password: &str) -> Option<String> {
    let response = state
        .http
        .post(format!("{base}/api/v0/session"))
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .timeout(TEST_TIMEOUT)
        .body(session_payload(username, password))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let (token, _) = parse_session(&response.text().await.ok()?).ok()?;
    token.filter(|token| !token.is_empty())
}
