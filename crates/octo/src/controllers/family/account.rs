//! Signing in, joining, and everything a person does for themselves on the Family page: their
//! plan, their login, the devices Octo saw them use, requests, saved songs, own library,
//! password, audio quality, push topic and Last.fm.

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use octo_core::common::dotnet::{eq_ignore_case, is_blank};
use octo_core::family::abilities::{RequestQuality, Role};
use octo_core::family::quality::{DeviceQualityMode, QualityPreference, StreamQuality};
use octo_core::i18n::Lang;
use octo_core::i18n::words::Words;
use octo_core::json::dom::Node;
use octo_core::key;
use octo_core::settings::{JsonObject, ListenDestination, ServerMode};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use super::{Web, answer_in, no_content, ok, still_working};
use crate::app::AppState;
use crate::services::admin::{SessionKind, SignInThrottle};
use crate::services::family::FamilyService;
use crate::services::family::family_service::{FamilyError, NewRequest, Removal, quality_json, wait_minutes};
use crate::services::last_fm::LastFmConnectError;
use crate::services::listen_brainz::listen_brainz_service::SubmissionTrouble;
use crate::services::listen_brainz::listen_server;
use crate::services::listen_brainz::{TokenCheck, TokenValidation};
use crate::services::notifications::notification_service::is_member_topic;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct SignInBody {
    pub username: String,
    pub password: String,
}

/// What an admin's sign-in answers while the server behind Octo is not Navidrome.
pub const NOT_NAVIDROME: &str = "The server Octo uses doesn't say it's Navidrome, so its admins can't manage Family. Whoever runs Octo can check the address on the dashboard's Music server page.";

/// What Navidrome said of a sign-in.
enum NavidromeSignIn {
    Admin(Bytes),
    NotAdmin,
    Wrong,
    Limited,
    NoAddress,
    /// The server has not shown it is Navidrome.
    NotNavidrome,
    Unreachable(String),
}

async fn navidrome_sign_in(
    state: &AppState,
    client: std::net::IpAddr,
    username: &str,
    password: &str,
) -> NavidromeSignIn {
    let url = state
        .settings
        .current()
        .subsonic
        .url
        .as_deref()
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_string();
    if url.is_empty() {
        return NavidromeSignIn::NoAddress;
    }
    let proof = state.subsonic_proxy.navidrome_proof();
    match proof.ask_signing_in(username, password).await.is_navidrome() {
        Some(true) => {}
        Some(false) => return NavidromeSignIn::NotNavidrome,
        None => {
            return NavidromeSignIn::Unreachable("It did not answer when asked what it is.".into());
        }
    }
    let payload = json!({ "username": username, "password": password }).to_string();
    // Navidrome limits sign-ins by address, so the call is made for the person signing in.
    let reply = crate::services::subsonic::subsonic_proxy_service::with_client_address(
        state
            .http
            .post(format!("{url}/auth/login"))
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .body(payload),
        Some(client),
    )
    .send()
    .await;
    match reply {
        Err(e) => {
            NavidromeSignIn::Unreachable(crate::services::http_client_factory::connect_failure_message(&e))
        }
        Ok(r) if r.status() == reqwest::StatusCode::TOO_MANY_REQUESTS => NavidromeSignIn::Limited,
        Ok(r) if !r.status().is_success() => NavidromeSignIn::Wrong,
        Ok(r) => match r.bytes().await {
            Err(e) => NavidromeSignIn::Unreachable(e.to_string()),
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(document) if document.get("isAdmin") == Some(&Value::Bool(true)) => {
                    NavidromeSignIn::Admin(bytes)
                }
                Ok(_) => NavidromeSignIn::NotAdmin,
                Err(e) => NavidromeSignIn::Unreachable(e.to_string()),
            },
        },
    }
}

fn signed_in_answer(web: &Web, token: &str, value: &Value) -> Response {
    let mut res = ok(value);
    res.headers_mut().append(header::SET_COOKIE, web.cookie(token));
    res
}

/// Words that came from another service: an English reader reads them as that service said
/// them, anyone else reads `words` (the raw text is logged where it arrives).
fn english_or(lang: Lang, english: &str, words: Words) -> String {
    if lang == Lang::En {
        english.to_string()
    } else {
        words.render(lang)
    }
}

/// A refusal whose English is another service's own sentence; see [`english_or`].
fn relayed_refusal(web: &Web, status: StatusCode, english: &str, words: Words) -> Response {
    answer_in(
        web.lang,
        status,
        &json!({ "error": english_or(web.lang, english, words) }),
    )
}

/// What a wrong username or password reads.
fn wrong_password() -> Words {
    Words::new(key!("family.page.signin.wrong"))
}

/// What a sign-in to a family that is off reads.
fn family_off() -> Words {
    Words::new(key!("family.web.family_off"))
}

/// `POST /api/family/auth`: a member signs in with their account password; the owner, or
/// anyone with a Navidrome account, with their Navidrome password.
pub async fn sign_in(State(state): State<AppState>, web: Web, body: Bytes) -> Response {
    let request: SignInBody = match web.body(&body) {
        Ok(request) => request,
        Err(res) => return res,
    };
    let username = request.username.trim().to_string();
    if is_blank(&username) || request.password.is_empty() {
        return web.refuse(
            StatusCode::UNAUTHORIZED,
            Words::new(key!("family.page.signin.type_both")),
        );
    }
    let throttle = &state.family.sign_in_throttle;
    // Tries count per address and account (so signing in to one account never clears the
    // wrong tries at another), per peer Octo can vouch for, and per account from everywhere,
    // where an address that signed in to the account before counts apart from new ones.
    let keys = state
        .family_bridge
        .try_keys(&web.address, &web.peer, &username, SignInThrottle::MAX_FAILURES);
    let keys = keys.keys();
    let known = |user: &str| state.family_bridge.known.signed_in(&web.address, user);
    let throttled = |wait| {
        web.failure(&FamilyError::Throttled(
            Words::plural(key!("family.page.signin.too_many"), wait_minutes(wait)),
            wait,
        ))
    };
    if let Some(wait) = throttle.retry_after_any(keys) {
        return throttled(wait);
    }
    let enabled = state.settings.current().family.enabled;
    if let Some(member) = state.family_store.member(&username) {
        if !enabled {
            return web.refuse(StatusCode::NOT_FOUND, family_off());
        }
        if !member.has_password() {
            return web.refuse(
                StatusCode::UNAUTHORIZED,
                if member.signed_up() {
                    Words::new(key!("family.page.signin.choose_again"))
                } else {
                    Words::new(key!("family.page.signin.open_invite"))
                },
            );
        }
        // The try counts before the password is checked, so tries sent all at once cannot each
        // pass the throttle while the others are still being checked. It counts with the
        // member's sign-ins everywhere else too (the apps, the web player, signed calls), so
        // guesses spread over every surface share one account limit.
        if let Some(wait) = throttle.attempt_all(keys) {
            return throttled(wait);
        }
        let everywhere = state.family_bridge.try_keys(
            &web.address,
            &web.peer,
            &member.username,
            crate::services::family::member_bridge::MAX_FAILURES,
        );
        if !state.family_bridge.throttle.attempt_by(&everywhere) {
            throttle.forgive_all(keys);
            return throttled(crate::services::family::member_bridge::FAILURE_WINDOW);
        }
        if !FamilyService::check_member_password(&state, &member, &request.password) {
            return web.refuse(StatusCode::UNAUTHORIZED, wrong_password());
        }
        if member.suspended {
            return web.refuse(StatusCode::FORBIDDEN, Words::new(key!("family.web.paused")));
        }
        // This try was right: it is taken back everywhere, and the address's wrong tries at
        // this account are cleared.
        throttle.forgive_all(keys);
        state.family_bridge.throttle.forgive_by(&everywhere);
        throttle.succeeded(&keys[0].0);
        known(&member.username);
        let token = state
            .browse_sessions
            .create_family(&member.username, SessionKind::Member);
        info!("FAMILY page sign-in for {}", member.username);
        return signed_in_answer(
            &web,
            &token,
            &json!({ "username": member.username, "role": Role::from(member.preset) }),
        );
    }
    if state.settings.startup_mode().mode() == ServerMode::Octo {
        if let Some(wait) = throttle.attempt_all(keys) {
            return throttled(wait);
        }
        return match state
            .accounts
            .verify_password(&username, &request.password, web.peer)
            .await
        {
            crate::services::accounts::AccountAuthOutcome::Accepted(user) => {
                throttle.forgive_all(keys);
                throttle.succeeded(&keys[0].0);
                known(&user.username);
                if user.is_admin {
                    let owner = state.family_store.owner();
                    let role = if owner.is_empty() || eq_ignore_case(&owner, &user.username) {
                        Role::Owner
                    } else {
                        Role::Unmanaged
                    };
                    let token = state
                        .browse_sessions
                        .create_family(&user.username, SessionKind::FamilyNavidrome);
                    info!("FAMILY page sign-in for {} (Octo admin)", user.username);
                    signed_in_answer(&web, &token, &json!({ "username": user.username, "role": role }))
                } else if !enabled {
                    web.refuse(StatusCode::NOT_FOUND, family_off())
                } else {
                    let token = state
                        .browse_sessions
                        .create_family(&user.username, SessionKind::FamilyGuest);
                    signed_in_answer(
                        &web,
                        &token,
                        &json!({ "username": user.username, "role": Role::Unmanaged }),
                    )
                }
            }
            _ => {
                throttle.failed_all(keys);
                web.refuse(StatusCode::UNAUTHORIZED, wrong_password())
            }
        };
    }
    match navidrome_sign_in(&state, web.peer, &username, &request.password).await {
        NavidromeSignIn::NoAddress => web.refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            Words::new(key!("family.page.signin.no_address")),
        ),
        NavidromeSignIn::Unreachable(why) => {
            warn!("FAMILY page sign-in could not reach Navidrome: {why}");
            web.refuse(
                StatusCode::BAD_GATEWAY,
                Words::new(key!("family.page.signin.unreachable")),
            )
        }
        NavidromeSignIn::Limited => web.refuse(
            StatusCode::TOO_MANY_REQUESTS,
            Words::new(key!("family.page.signin.limited")),
        ),
        NavidromeSignIn::NotNavidrome => web.refuse(
            StatusCode::FORBIDDEN,
            Words::new(key!("family.page.signin.not_navidrome")),
        ),
        NavidromeSignIn::Wrong => {
            throttle.failed_all(keys);
            web.refuse(StatusCode::UNAUTHORIZED, wrong_password())
        }
        NavidromeSignIn::NotAdmin if !enabled => web.refuse(StatusCode::NOT_FOUND, family_off()),
        NavidromeSignIn::NotAdmin => {
            throttle.succeeded(&keys[0].0);
            known(&username);
            let token = state
                .browse_sessions
                .create_family(&username, SessionKind::FamilyGuest);
            signed_in_answer(
                &web,
                &token,
                &json!({ "username": username, "role": Role::Unmanaged }),
            )
        }
        NavidromeSignIn::Admin(login) => {
            throttle.succeeded(&keys[0].0);
            known(&username);
            state.navidrome_identity.capture_login(&login);
            let owner = state.family_store.owner();
            let role = if owner.is_empty() || eq_ignore_case(&owner, &username) {
                Role::Owner
            } else {
                Role::Unmanaged
            };
            let token = state
                .browse_sessions
                .create_family(&username, SessionKind::FamilyNavidrome);
            info!("FAMILY page sign-in for {username} (Navidrome admin)");
            signed_in_answer(&web, &token, &json!({ "username": username, "role": role }))
        }
    }
}

/// `GET /api/family/session`: who is signed in, and what the page should show them.
pub async fn session(State(state): State<AppState>, web: Web) -> Response {
    let signed = match web.signed(&state).await {
        Ok(signed) => signed,
        Err(res) => return res,
    };
    let settings = state.settings.current();
    let member = state.family_store.member(signed.user());
    let manager = settings.family.enabled && FamilyService::may_manage(&state, &signed.actor);
    let approver = settings.family.enabled && FamilyService::may_approve(&state, &signed.actor);
    let links = state.family.link_status(&state, web.lang);
    let place = crate::services::family::members_place::place(&state, None, web.lang);
    let members_path = place.path.clone();
    // Only the people who manage the family are told where its music lives.
    let members_place = (manager || signed.actor.is_owner()).then_some(place);
    // Only the people who can change the server's settings are told how.
    let proxy_warning = web
        .untrusted_proxy
        .filter(|_| manager || signed.actor.is_owner())
        .map(|proxy| settings.family.untrusted_proxy_words(proxy).render(web.lang));
    web.ok(&json!({
        "serverMode": if settings.server.mode == ServerMode::Octo { "octo" } else { "navidrome" },
        "username": member.as_ref().map_or(signed.user().to_string(), |m| m.username.clone()),
        "role": signed.actor.role,
        "displayName": member.as_ref().map_or(signed.user().to_string(), |m| m.shown_name().to_string()),
        "managed": member.is_some(),
        "importPlaylists": member.as_ref().is_some_and(|m| m.abilities().import_playlists),
        "manager": manager,
        "approver": approver,
        "owner": signed.actor.is_owner(),
        "familyEnabled": settings.family.enabled,
        "place": web.place,
        "manageFromAway": settings.family.manage_from_away,
        "membersPath": members_path,
        "membersPlace": members_place,
        "links": links.as_ref().map(|status| status.links),
        "linksMessage": links.as_ref().and_then(|status| status.message.clone()),
        "linksFix": links.as_ref().and_then(|status| status.fix.clone()),
        "proxyWarning": proxy_warning,
        "server": web.base(&state),
        "publicUrl": crate::services::family::public_address::public_url(&state),
        "homeOnly": web.link_bases(&state, signed.user()).home_only,
        // Only the owner saves the outside address, so only the owner is offered one.
        "suggestedPublicUrl": signed
            .actor
            .is_owner()
            .then(|| state.family.suggested_public_url())
            .flatten(),
        "dashboardPort": signed
            .actor
            .is_owner()
            .then(|| crate::controllers::subsonic::dashboard_address::dashboard_port(&state))
            .flatten(),
    }))
}

/// `POST /api/family/signout`.
pub async fn sign_out(State(state): State<AppState>, web: Web) -> Response {
    state.browse_sessions.revoke(web.token().as_deref());
    let mut res = no_content();
    res.headers_mut().append(header::SET_COOKIE, Web::cookie_gone());
    res
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct JoinBody {
    pub token: String,
    pub password: String,
    pub display_name: Option<String>,
}

/// `POST /api/family/join`: an invite link's holder sets their account password and is signed
/// in.
pub async fn join(State(state): State<AppState>, web: Web, body: Bytes) -> Response {
    if let Err(res) = super::require_on(&state, web.lang) {
        return res;
    }
    let request: JoinBody = match web.body(&body) {
        Ok(request) => request,
        Err(res) => return res,
    };
    if request.token.trim().is_empty() {
        return web.refuse(
            StatusCode::BAD_REQUEST,
            Words::new(key!("family.page.join.incomplete")),
        );
    }
    match state
        .family
        .join(
            &state,
            &web.throttle_key(),
            &request.token,
            &request.password,
            request.display_name.as_deref(),
        )
        .await
    {
        Ok(username) => {
            let token = state
                .browse_sessions
                .create_family(&username, SessionKind::Member);
            signed_in_answer(&web, &token, &json!({ "username": username }))
        }
        Err(e) => web.failure(&e),
    }
}

/// `GET /api/family/me`: the `family.me` object, with the member's push topic.
pub async fn me(State(state): State<AppState>, web: Web) -> Response {
    let signed = match web.anyone(&state).await {
        Ok(signed) => signed,
        Err(res) => return res,
    };
    let mut me = state
        .family
        .me_json(&state, signed.user(), signed.device_id.as_deref(), web.place);
    if let (Value::Object(map), Some(member)) = (&mut me, state.family_store.member(signed.user())) {
        map.insert("ntfyTopic".into(), json!(member.ntfy_topic));
    }
    ok(&me)
}

/// `GET /api/family/me/devices`.
pub async fn my_devices(State(state): State<AppState>, web: Web) -> Response {
    let signed = match web.anyone(&state).await {
        Ok(signed) => signed,
        Err(res) => return res,
    };
    let devices: Vec<Value> = FamilyService::devices_of(&state, signed.user())
        .iter()
        .map(|d| state.family.device_json(&state, d, signed.device_id.as_deref()))
        .collect();
    ok(&Value::Array(devices))
}

/// `GET /api/family/me/login`: what the signed-in person types into any app: their username
/// and the server addresses (their password is the one they chose).
pub async fn my_login(State(state): State<AppState>, web: Web) -> Response {
    let signed = match web.anyone(&state).await {
        Ok(signed) => signed,
        Err(res) => return res,
    };
    let bases = web.link_bases(&state, signed.user());
    ok(&FamilyService::login_json(&state, signed.user(), &bases))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct DeviceChangeBody {
    pub quality: Option<String>,
    pub name: Option<String>,
}

/// Reads `Account` or `App`.
pub fn quality_mode(text: &str) -> Option<DeviceQualityMode> {
    match text.trim().to_ascii_lowercase().as_str() {
        "account" => Some(DeviceQualityMode::Account),
        "app" => Some(DeviceQualityMode::App),
        _ => None,
    }
}

/// `PUT /api/family/me/devices/{id}`: how the device picks its quality, and its name.
pub async fn change_my_device(
    State(state): State<AppState>,
    web: Web,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let signed = match web.anyone(&state).await {
        Ok(signed) => signed,
        Err(res) => return res,
    };
    let request: DeviceChangeBody = match web.body(&body) {
        Ok(request) => request,
        Err(res) => return res,
    };
    let mode = match request.quality.as_deref() {
        None => None,
        Some(text) => match quality_mode(text) {
            Some(mode) => Some(mode),
            None => {
                return web.refuse(
                    StatusCode::BAD_REQUEST,
                    Words::new(key!("family.page.devices.choose_mode")),
                );
            }
        },
    };
    match state
        .family
        .set_device(&state, signed.user(), &id, mode, request.name.as_deref())
    {
        Ok(device) => ok(&state.family.device_json(&state, &device, None)),
        Err(e) => web.failure(&e),
    }
}

/// `DELETE /api/family/me/devices/{id}`: "Remove from list". The device is recorded again if
/// it signs in again.
pub async fn forget_my_device(State(state): State<AppState>, web: Web, Path(id): Path<String>) -> Response {
    let signed = match web.anyone(&state).await {
        Ok(signed) => signed,
        Err(res) => return res,
    };
    match state.family.forget_device(&state, &signed.actor, &id, false) {
        Ok(()) => no_content(),
        Err(e) => web.failure(&e),
    }
}

/// `GET /api/family/me/requests`.
pub async fn my_requests(State(state): State<AppState>, web: Web) -> Response {
    let signed = match web.anyone(&state).await {
        Ok(signed) => signed,
        Err(res) => return res,
    };
    let list: Vec<Value> = FamilyService::requests(&state, Some(signed.user()), None)
        .iter()
        .map(|r| FamilyService::request_json(&state, r, web.lang))
        .collect();
    web.ok(&Value::Array(list))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AskBody {
    pub id: String,
    pub quality: Option<String>,
}

/// `POST /api/family/me/requests`: asks for a copy.
pub async fn ask(State(state): State<AppState>, web: Web, body: Bytes) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let request: AskBody = match web.body(&body) {
        Ok(request) => request,
        Err(res) => return res,
    };
    if request.id.trim().is_empty() {
        return web.refuse(
            StatusCode::BAD_REQUEST,
            Words::new(key!("family.page.requests.say_song")),
        );
    }
    let quality = match request.quality.as_deref() {
        None | Some("") => RequestQuality::Best,
        Some(text) => match RequestQuality::parse(text) {
            Some(quality) => quality,
            None => {
                return web.refuse(
                    StatusCode::BAD_REQUEST,
                    Words::new(key!("family.page.requests.choose_quality")),
                );
            }
        },
    };
    let hooks = state.family.hooks(&state);
    match hooks
        .requests
        .create(NewRequest {
            username: signed.user().to_string(),
            target: request.id.trim().to_string(),
            quality,
            kind: None,
        })
        .await
    {
        Ok(made) => web.ok(&FamilyService::request_json(&state, &made, web.lang)),
        Err(e) => web.failure(&e),
    }
}

/// `DELETE /api/family/me/requests/{id}`: cancels one of the member's own waiting requests.
pub async fn cancel_my_request(State(state): State<AppState>, web: Web, Path(id): Path<String>) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    match state
        .family
        .hooks(&state)
        .requests
        .cancel(&id, signed.user())
        .await
    {
        Ok(request) => web.ok(&FamilyService::request_json(&state, &request, web.lang)),
        Err(e) => web.failure(&e),
    }
}

/// `GET /api/family/me/saved`.
pub async fn my_saved(State(state): State<AppState>, web: Web) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    ok(&state.family.hooks(&state).saved.list(signed.user()))
}

/// `DELETE /api/family/me/saved/{id}`.
pub async fn forget_saved(State(state): State<AppState>, web: Web, Path(id): Path<String>) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    if state.family.hooks(&state).saved.remove(signed.user(), &id).await {
        no_content()
    } else {
        web.refuse(
            StatusCode::NOT_FOUND,
            Words::new(key!("family.page.saved.not_saved")),
        )
    }
}

/// `GET /api/family/me/library?offset=&size=`.
pub async fn my_library(State(state): State<AppState>, web: Web, RawQuery(query): RawQuery) -> Response {
    let (signed, member) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let number = |name: &str, default: usize| {
        url::form_urlencoded::parse(query.as_deref().unwrap_or("").as_bytes())
            .find(|(k, _)| k == name)
            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
            .unwrap_or(default)
    };
    let (offset, size) = (number("offset", 0), number("size", 100).clamp(1, 500));
    let hooks = state.family.hooks(&state);
    let page = hooks.my_library.list(signed.user(), offset, size);
    ok(&json!({
        "songs": page.songs,
        "total": page.total,
        "usedBytes": hooks.storage.used_bytes(signed.user()),
        "limitBytes": member.abilities().storage_limit_bytes().unwrap_or(0),
    }))
}

/// `DELETE /api/family/me/library/{id}`.
pub async fn remove_from_my_library(
    State(state): State<AppState>,
    web: Web,
    Path(id): Path<String>,
) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    match state
        .family
        .hooks(&state)
        .my_library
        .remove(signed.user(), &id)
        .await
    {
        Ok(()) => no_content(),
        Err(e) => web.failure(&e),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PasswordBody {
    pub current: String,
    pub next: String,
}

/// `PUT /api/family/me/password`: "Sign out everywhere". Every app needs the new password,
/// and every web player and Family page session ends; the page that asked gets a new sign-in
/// of its own.
pub async fn change_password(State(state): State<AppState>, web: Web, body: Bytes) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let request: PasswordBody = match web.body(&body) {
        Ok(request) => request,
        Err(res) => return res,
    };
    let keys = state.family_bridge.try_keys(
        &web.address,
        &web.peer,
        signed.user(),
        crate::services::family::member_bridge::MAX_FAILURES,
    );
    match state
        .family
        .change_password(&state, signed.user(), &request.current, &request.next, &keys)
        .await
    {
        Ok(()) => {
            let mut res = no_content();
            if web.signed_call.is_none() {
                let token = state
                    .browse_sessions
                    .create_family(signed.user(), SessionKind::Member);
                res.headers_mut().append(header::SET_COOKIE, web.cookie(&token));
            }
            res
        }
        Err(e) => web.failure(&e),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LeaveBody {
    pub confirm: String,
}

/// `POST /api/family/me/leave`: a member leaves the family, with their username typed as
/// `confirm`. Their account is deleted, so the Family page's own sign-in cookie goes with it
/// (an app's signed call gets no cookie). 202 `{"working": true}` when it is still finishing.
pub async fn leave_family(State(state): State<AppState>, web: Web, body: Bytes) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let request: LeaveBody = match web.body(&body) {
        Ok(request) => request,
        Err(res) => return res,
    };
    match state
        .family
        .leave_family(&state, &signed.actor, &request.confirm)
        .await
    {
        Ok(removal) => {
            let mut res = match removal {
                Removal::Done => no_content(),
                Removal::Working => still_working(),
            };
            if web.signed_call.is_none() {
                res.headers_mut().append(header::SET_COOKIE, Web::cookie_gone());
            }
            res
        }
        Err(e) => web.failure(&e),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct QualityBody {
    pub home: Option<String>,
    pub away: Option<String>,
}

/// Parses an audio quality choice, or None when it is left out; the words to answer with when
/// it is not one.
pub fn quality_choice(text: Option<&str>) -> Result<Option<StreamQuality>, Words> {
    match text.map(str::trim).filter(|t| !t.is_empty()) {
        None => Ok(None),
        Some(text) => StreamQuality::parse(text)
            .map(Some)
            .ok_or_else(|| Words::new(key!("family.page.quality.choose"))),
    }
}

/// Sets `user`'s audio quality, keeping what is left out. Answers the new preference.
pub fn set_preference(
    state: &AppState,
    user: &str,
    home: Option<StreamQuality>,
    away: Option<StreamQuality>,
) -> QualityPreference {
    let mut preference = state.family_store.preference(user);
    if let Some(home) = home {
        preference.home = home;
    }
    if let Some(away) = away {
        preference.away = away;
    }
    state.family_store.set_preference(user, preference);
    preference
}

/// `PUT /api/family/me/quality`: anyone signed in, the owner included.
pub async fn set_quality(State(state): State<AppState>, web: Web, body: Bytes) -> Response {
    let signed = match web.anyone(&state).await {
        Ok(signed) => signed,
        Err(res) => return res,
    };
    let request: QualityBody = match web.body(&body) {
        Ok(request) => request,
        Err(res) => return res,
    };
    let (home, away) = match (
        quality_choice(request.home.as_deref()),
        quality_choice(request.away.as_deref()),
    ) {
        (Ok(home), Ok(away)) => (home, away),
        (Err(words), _) | (_, Err(words)) => return web.refuse(StatusCode::BAD_REQUEST, words),
    };
    let preference = set_preference(&state, signed.user(), home, away);
    ok(&quality_json(
        &preference,
        &FamilyService::abilities_of(&state, signed.user()),
    ))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct NtfyBody {
    pub topic: String,
}

/// `PUT /api/family/me/ntfy`: the member's own push topic (empty turns pushes off).
pub async fn set_ntfy(State(state): State<AppState>, web: Web, body: Bytes) -> Response {
    let (_, mut member) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let request: NtfyBody = match web.body(&body) {
        Ok(request) => request,
        Err(res) => return res,
    };
    let topic = request.topic.trim();
    if !topic.is_empty() && !is_member_topic(topic) {
        return web.refuse(
            StatusCode::BAD_REQUEST,
            Words::new(key!("family.page.ntfy.topic_shape")),
        );
    }
    member.ntfy_topic = topic.to_string();
    state.family_store.upsert_member(member);
    no_content()
}

/// `GET /api/family/cover/{id}?size=`: a cover for the page (requests, saved songs), fetched
/// as the person signed in: a member with their own sign-in, the owner with Octo's admin one.
pub async fn cover(
    State(state): State<AppState>,
    web: Web,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    let signed = match web.anyone(&state).await {
        Ok(signed) => signed,
        Err(res) => return res,
    };
    let size = url::form_urlencoded::parse(query.as_deref().unwrap_or("").as_bytes())
        .find(|(k, _)| k == "size")
        .and_then(|(_, v)| v.trim().parse::<u32>().ok())
        .unwrap_or(120)
        .clamp(32, 600)
        .to_string();
    let mut parameters: Vec<(String, String)> = match state.family_credentials.fresh(signed.user()) {
        Some(credential) => credential.parameters(&[]).into_iter().collect(),
        None => match state.navidrome_identity.get_scan_auth() {
            Some((user, token, salt)) => vec![
                ("u".into(), user),
                ("t".into(), token),
                ("s".into(), salt),
                ("v".into(), "1.16.1".into()),
                ("c".into(), "octo".into()),
            ],
            None => Vec::new(),
        },
    };
    parameters.push(("id".into(), id));
    parameters.push(("size".into(), size));
    let encoded: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(parameters)
        .finish();
    let Ok(req) = axum::http::Request::builder()
        .method(axum::http::Method::GET)
        .uri(format!("/rest/getCoverArt?{encoded}"))
        .body(axum::body::Body::empty())
    else {
        return web.refuse(
            StatusCode::BAD_REQUEST,
            Words::new(key!("family.page.cover.not_a_cover")),
        );
    };
    let mut res = match crate::controllers::subsonic::media::get_cover_art(State(state.clone()), req).await {
        Ok(res) => res,
        Err(e) => axum::response::IntoResponse::into_response(e),
    };
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, max-age=86400"),
    );
    res
}

/// `GET /api/family/me/lastfm`: whether the member's plays go to Last.fm.
pub async fn my_last_fm(State(state): State<AppState>, web: Web) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let settings = state.settings.current();
    let ready = !is_blank(&settings.last_fm.api_key) && !is_blank(&settings.last_fm.api_secret);
    let user = state
        .last_fm_scrobbles
        .users([signed.user()])
        .into_iter()
        .find(|u| eq_ignore_case(&u.user, signed.user()));
    ok(&json!({
        "available": ready,
        "user": user,
    }))
}

/// `POST /api/family/me/lastfm/{action}`: connect (the page to approve Octo on last.fm),
/// finish, cancel or disconnect, for the member signed in.
pub async fn last_fm_action(State(state): State<AppState>, web: Web, Path(action): Path<String>) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let user = signed.user().to_string();
    let scrobbles = &state.last_fm_scrobbles;
    match action.to_ascii_lowercase().as_str() {
        "connect" => match scrobbles.begin_connect(&user).await {
            Ok(url) => ok(&json!({ "url": url })),
            Err(e) => {
                warn!("FAMILY Last.fm connect for {user} did not start: {}", e.message);
                relayed_refusal(
                    &web,
                    StatusCode::BAD_REQUEST,
                    &e.message,
                    Words::new(key!("family.page.lastfm.connect_failed")),
                )
            }
        },
        "finish" => match scrobbles.finish_connect(&user).await {
            Ok(session) => ok(&json!({ "lastFmUser": session.last_fm_user })),
            Err(LastFmConnectError::Refused(e)) => {
                warn!("FAMILY Last.fm connect for {user} was refused: {}", e.message);
                relayed_refusal(
                    &web,
                    StatusCode::CONFLICT,
                    &e.message,
                    Words::new(key!("family.page.lastfm.finish_refused")),
                )
            }
            Err(e) => {
                warn!("FAMILY Last.fm connect for {user} could not be saved: {e}");
                web.refuse(
                    StatusCode::SERVICE_UNAVAILABLE,
                    Words::new(key!("family.page.lastfm.not_saved")),
                )
            }
        },
        "cancel" => {
            scrobbles.cancel_connect(&user);
            no_content()
        }
        "disconnect" => match scrobbles.disconnect(&user) {
            Ok(_) => no_content(),
            Err(e) => {
                warn!("FAMILY Last.fm disconnect for {user} failed: {}", e.message);
                relayed_refusal(
                    &web,
                    StatusCode::BAD_REQUEST,
                    &e.message,
                    Words::new(key!("family.page.lastfm.disconnect_failed")),
                )
            }
        },
        _ => web.refuse(
            StatusCode::NOT_FOUND,
            Words::new(key!("family.page.lastfm.actions")),
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ListenBrainzTokenBody {
    pub token: Option<String>,
    /// The name of the server the token is from, one of the GET's `servers`; left out, the one
    /// the member has now.
    pub server: Option<String>,
}

/// `GET /api/family/me/listenbrainz`: whether the signed-in member has their own ListenBrainz
/// token configured, whether the server submits plays to ListenBrainz, and any recent submission
/// trouble (such as a rejected or rate-limited token). The saved token itself is never returned.
pub async fn my_listen_brainz(State(state): State<AppState>, web: Web) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let settings = state.settings.current();
    let configured = settings
        .listen_brainz
        .saved_token_for_listener(signed.user(), true)
        .is_some();
    let trouble = state
        .listen_brainz
        .trouble_for(signed.user())
        .map(|trouble| trouble_json(&trouble, web.lang));
    let servers: Vec<String> = listen_server::servers_for(&settings.listen_brainz, signed.user())
        .into_iter()
        .map(|server| server.name)
        .collect();
    web.ok(&json!({
        "configured": configured,
        "server": listen_server::current_server(&settings.listen_brainz, signed.user()).name,
        "servers": servers,
        "enabled": settings.listen_brainz.submit_external_plays,
        "libraryPlays": settings.listen_brainz.submit_library_plays,
        "trouble": trouble,
    }))
}

/// `PUT /api/family/me/listenbrainz`: validates and saves the signed-in member's own ListenBrainz
/// user token, or removes it when `token` is blank. Never touches any other listener's token.
pub async fn set_my_listen_brainz(State(state): State<AppState>, web: Web, body: Bytes) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let input: ListenBrainzTokenBody = match web.body(&body) {
        Ok(input) => input,
        Err(res) => return res,
    };
    let user = signed.user().to_string();
    let token = input.token.unwrap_or_default().trim().to_string();
    if token.is_empty() {
        return remove_member_listen_brainz_token(&state, &web, &user).await;
    }
    let server = match listen_server::chosen_server(
        &state.settings.current().listen_brainz,
        &user,
        input.server.as_deref(),
    ) {
        Ok(server) => server,
        Err(_) => return web.refuse(StatusCode::BAD_REQUEST, server_not_set()),
    };
    let destination = ListenDestination::new(&token, &server.url);
    let check = state.listen_brainz.validate(&destination).await;
    if !check.valid {
        return answer_in(
            web.lang,
            StatusCode::BAD_REQUEST,
            &json!({ "error": check_detail(&check, web.lang) }),
        );
    }
    let saved = match save_member_listen_brainz_token(&state, &user, Some(&destination)).await {
        Ok(true) => true,
        Ok(false) => {
            warn!("FAMILY ListenBrainz token for {user} was not persisted");
            false
        }
        Err(err) => {
            warn!("FAMILY ListenBrainz token for {user} could not be saved: {err}");
            false
        }
    };
    if !saved {
        return web.refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            Words::new(key!("family.page.listen.not_saved")),
        );
    }
    state.listen_brainz.clear_trouble(&user);
    info!("FAMILY {user} saved their ListenBrainz token");
    web.ok(&json!({
        "configured": true,
        "valid": true,
        "userName": check.user_name,
        "detail": check_detail(&check, web.lang),
    }))
}

/// What the member reads when the server they named is not one their admin set up.
fn server_not_set() -> Words {
    Words::new(key!("family.page.listen.server_not_set"))
}

/// A token check in the reader's language. English readers read the check's own sentence,
/// which names why a server could not be reached; everyone else reads its kind.
fn check_detail(check: &TokenValidation, lang: Lang) -> String {
    let server = check.server.as_str();
    let words = match check.kind {
        TokenCheck::NoToken => Words::new(key!("family.page.listen.no_token")),
        TokenCheck::Valid => match check
            .user_name
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            Some(user) => Words::new(key!("family.page.listen.valid_named")).arg("user", user),
            None => Words::new(key!("family.page.listen.valid")),
        },
        TokenCheck::Rejected => Words::new(key!("family.page.listen.rejected")).arg("server", server),
        TokenCheck::RateLimited => Words::new(key!("family.page.listen.rate_limited")).arg("server", server),
        TokenCheck::ServerError => Words::new(key!("family.page.listen.server_error")).arg("server", server),
        TokenCheck::NotValid => Words::new(key!("family.page.listen.not_valid")).arg("server", server),
        TokenCheck::Unreadable => Words::new(key!("family.page.listen.unreadable")).arg("server", server),
        TokenCheck::Unreachable => Words::new(key!("family.page.listen.unreachable")).arg("server", server),
    };
    english_or(lang, &check.detail, words)
}

/// The member's submission trouble with its message in the reader's language: English readers
/// read what the server's answer came to, everyone else reads its kind.
fn trouble_json(trouble: &SubmissionTrouble, lang: Lang) -> Value {
    let words = match (trouble.status, trouble.kind.as_str()) {
        (Some(401 | 403), _) => Words::new(key!("family.page.listen.trouble_rejected")),
        (Some(429), _) => Words::new(key!("family.page.listen.trouble_limited")),
        (_, "lost") => Words::new(key!("family.page.listen.trouble_lost")),
        _ => Words::new(key!("family.page.listen.trouble_other")),
    };
    let mut value = json!(trouble);
    value["message"] = json!(english_or(lang, &trouble.message, words));
    value
}

/// `DELETE /api/family/me/listenbrainz`: removes the signed-in member's own ListenBrainz token.
pub async fn delete_my_listen_brainz(State(state): State<AppState>, web: Web) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    remove_member_listen_brainz_token(&state, &web, signed.user()).await
}

/// `POST /api/family/me/listenbrainz/validate`: validates either a typed token or the signed-in
/// member's saved token against ListenBrainz.
pub async fn validate_my_listen_brainz(State(state): State<AppState>, web: Web, body: Bytes) -> Response {
    let (signed, _) = match web.member(&state).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let input: ListenBrainzTokenBody = if body.is_empty() {
        ListenBrainzTokenBody::default()
    } else {
        match web.body(&body) {
            Ok(input) => input,
            Err(res) => return res,
        }
    };
    let typed = input.token.as_deref().map(str::trim).filter(|t| !t.is_empty());
    let settings = state.settings.current();
    let candidate = match typed {
        Some(token) => {
            match listen_server::chosen_server(
                &settings.listen_brainz,
                signed.user(),
                input.server.as_deref(),
            ) {
                Ok(server) => Some(ListenDestination::new(token, &server.url)),
                Err(_) => return web.refuse(StatusCode::BAD_REQUEST, server_not_set()),
            }
        }
        None => settings.listen_brainz.saved_destination(signed.user(), true),
    };
    let Some(candidate) = candidate else {
        return web.ok(&json!({
            "configured": false,
            "valid": false,
            "detail": Words::new(key!("family.page.listen.no_token")).render(web.lang),
        }));
    };
    let check = state.listen_brainz.validate(&candidate).await;
    if check.valid && typed.is_none() {
        state.listen_brainz.clear_trouble(signed.user());
    }
    web.ok(&json!({
        "configured": true,
        "valid": check.valid,
        "userName": check.user_name,
        "detail": check_detail(&check, web.lang),
    }))
}

async fn remove_member_listen_brainz_token(state: &AppState, web: &Web, user: &str) -> Response {
    if let Err(err) = save_member_listen_brainz_token(state, user, None).await {
        warn!("FAMILY ListenBrainz token for {user} could not be removed: {err}");
        return web.refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            Words::new(key!("family.page.listen.settings_not_updated")),
        );
    }
    state.listen_brainz.clear_trouble(user);
    info!("FAMILY {user} removed their ListenBrainz token");
    web.ok(&json!({
        "configured": false,
        "valid": false,
        "detail": Words::new(key!("family.page.listen.disconnected")).render(web.lang),
    }))
}

/// Writes the address a listener's token belongs to beside it, or takes the saved one away when
/// the token is ListenBrainz's own or gone.
fn set_listener_address(section: &mut JsonObject, user: &str, address: &str) {
    let map_key = section
        .keys()
        .find(|key| eq_ignore_case(key, "UserUrls"))
        .cloned()
        .unwrap_or_else(|| "UserUrls".to_string());
    let mut addresses = match section.shift_remove(&map_key) {
        Some(Node::Object(addresses)) => addresses,
        _ => JsonObject::new(),
    };
    addresses.retain(|key, _| !eq_ignore_case(key, user));
    if !address.is_empty() {
        addresses.insert(user.to_string(), Node::String(address.to_string()));
    }
    if !addresses.is_empty() {
        section.insert(map_key, Node::Object(addresses));
    }
}

/// Keeps a listener's own token with the server it belongs to, or removes both.
pub(crate) async fn save_member_listen_brainz_token(
    state: &AppState,
    user: &str,
    destination: Option<&ListenDestination>,
) -> Result<bool, String> {
    let writer = std::sync::Arc::clone(&state.settings_writer);
    let settings_store = std::sync::Arc::clone(&state.settings);
    let user = user.to_string();
    let token = destination.map(|to| to.token.clone());
    let address = destination.map(|to| to.url.clone()).unwrap_or_default();
    tokio::task::spawn_blocking(move || -> Result<bool, String> {
        let mut shape_error: Option<&'static str> = None;
        let changed = writer
            .update(|root| {
                octo_core::settings::writer::canonical_sections(root);
                let section_key = root.keys().find(|k| eq_ignore_case(k, "ListenBrainz")).cloned();
                let section_key = match (section_key, token.as_deref()) {
                    (Some(key), _) => key,
                    (None, Some(_)) => {
                        root.insert("ListenBrainz".into(), Node::object());
                        "ListenBrainz".to_string()
                    }
                    (None, None) => return false,
                };
                if matches!(root.get(&section_key), Some(Node::Null)) {
                    if token.is_some() {
                        root.insert(section_key.clone(), Node::object());
                    } else {
                        return false;
                    }
                }
                let Some(Node::Object(section)) = root.get_mut(&section_key) else {
                    shape_error = Some("ListenBrainz in settings.json is not a JSON object.");
                    return false;
                };
                let map_key = section.keys().find(|k| eq_ignore_case(k, "UserTokens")).cloned();
                let map_key = match (map_key, token.as_deref()) {
                    (Some(key), _) => key,
                    (None, Some(_)) => {
                        section.insert("UserTokens".into(), Node::object());
                        "UserTokens".to_string()
                    }
                    (None, None) => return false,
                };
                if matches!(section.get(&map_key), Some(Node::Null)) {
                    if token.is_some() {
                        section.insert(map_key.clone(), Node::object());
                    } else {
                        return false;
                    }
                }
                let write_library_plays = token.is_some()
                    && !section.keys().any(|k| eq_ignore_case(k, "SubmitLibraryPlays"))
                    && settings_store
                        .env_value("ListenBrainz:SubmitLibraryPlays")
                        .is_none();
                let Some(Node::Object(tokens)) = section.get_mut(&map_key) else {
                    shape_error = Some("ListenBrainz.UserTokens in settings.json is not a JSON object.");
                    return false;
                };
                let existing: Vec<String> = tokens
                    .keys()
                    .filter(|k| eq_ignore_case(k, &user))
                    .cloned()
                    .collect();
                match token.as_deref() {
                    Some(value) => {
                        for key in existing {
                            tokens.shift_remove(&key);
                        }
                        tokens.insert(user.clone(), Node::String(value.to_string()));
                        if write_library_plays {
                            section.insert(
                                "SubmitLibraryPlays".into(),
                                Node::Bool(settings_store.current().listen_brainz.submit_library_plays),
                            );
                        }
                        set_listener_address(section, &user, &address);
                        true
                    }
                    None => {
                        if existing.is_empty() {
                            return false;
                        }
                        for key in existing {
                            tokens.shift_remove(&key);
                        }
                        if tokens.is_empty() {
                            section.shift_remove(&map_key);
                        }
                        set_listener_address(section, &user, "");
                        if section.is_empty() {
                            root.shift_remove(&section_key);
                        }
                        true
                    }
                }
            })
            .map_err(|err| err.to_string())?;
        if let Some(msg) = shape_error {
            return Err(msg.to_string());
        }
        if changed {
            if settings_store.settings_path().is_some() {
                let _ = settings_store.reload_now();
            } else {
                let mut settings = (*settings_store.current()).clone();
                settings
                    .listen_brainz
                    .user_tokens
                    .retain(|k, _| !eq_ignore_case(k, &user));
                settings
                    .listen_brainz
                    .user_urls
                    .retain(|k, _| !eq_ignore_case(k, &user));
                if !address.is_empty() {
                    settings
                        .listen_brainz
                        .user_urls
                        .insert(user.clone(), address.clone());
                }
                if let Some(value) = token.as_deref() {
                    settings
                        .listen_brainz
                        .user_tokens
                        .insert(user.clone(), value.to_string());
                }
                settings_store.set(settings);
            }
        }
        Ok(changed)
    })
    .await
    .map_err(|err| err.to_string())?
}
