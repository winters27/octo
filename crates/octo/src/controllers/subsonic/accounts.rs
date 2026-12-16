//! Octo-mode Subsonic/OpenSubsonic authentication and user-management endpoints:
//! `tokenInfo`, `getUser`, `getUsers`, `createUser`, `updateUser`, `deleteUser`, `changePassword`,
//! plus the Octo-mode `ping` handler and envelope helpers.
//!
//! In `ServerMode::Navidrome`, every user-management route relays faithfully to Navidrome so
//! existing Navidrome behavior is completely unchanged.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::TimeDelta;
use octo_core::settings::ServerMode;
use octo_subsonic::SubsonicReply;
use octo_subsonic::subsonic_response_builder::{SUBSONIC_NAMESPACE, SUBSONIC_VERSION};
use octo_subsonic::xml::XElement;
use serde_json::{Map, Value, json};

use super::action_helpers::SubsonicCall;
use crate::app::AppState;
use crate::http::catch_all::write_raw_relay;
use crate::http::routes::RouteSet;
use crate::services::accounts::{
    AccountAuthOutcome, CreateUserInput, Principal, UpdateUserInput, UserRoles, UserSummary,
    decode_subsonic_password, extract_bearer_header,
};
use crate::services::admin::SignInThrottle;

/// Server compatibility metadata emitted in Octo-mode Subsonic envelopes.
pub const OCTO_SUBSONIC_TYPE: &str = "navidrome";
pub const OCTO_SUBSONIC_SERVER_VERSION: &str = "0.65.0";

pub fn routes() -> RouteSet {
    RouteSet::new()
        .subsonic("tokenInfo", get(token_info).post(token_info))
        .subsonic("getUser", get(get_user).post(get_user))
        .subsonic("getUsers", get(get_users).post(get_users))
        .subsonic("createUser", get(create_user).post(create_user))
        .subsonic("updateUser", get(update_user).post(update_user))
        .subsonic("deleteUser", get(delete_user).post(delete_user))
        .subsonic("changePassword", get(change_password).post(change_password))
}

/// Handles `rest/ping` in `ServerMode::Octo` directly in-process against `AccountService`.
pub async fn handle_octo_ping(state: &AppState, call: &SubsonicCall) -> Response {
    match authenticate_octo_call(state, call).await {
        Ok(_) => subsonic_ok(call, None, None),
        Err(refused) => *refused,
    }
}

/// Builds the Octo-mode base `getOpenSubsonicExtensions` reply including `apiKeyAuthentication` v1
/// so Octo's own extensions merge on top without relaying to Navidrome.
pub fn octo_base_extensions_reply(format: &str) -> SubsonicReply {
    if format.eq_ignore_ascii_case("json") {
        let body = json!({
            "subsonic-response": {
                "status": "ok",
                "version": SUBSONIC_VERSION,
                "type": OCTO_SUBSONIC_TYPE,
                "serverVersion": OCTO_SUBSONIC_SERVER_VERSION,
                "openSubsonic": true,
                "openSubsonicExtensions": [
                    { "name": "apiKeyAuthentication", "versions": [1] },
                    { "name": "formPost", "versions": [1] },
                    { "name": "indexBasedQueue", "versions": [1] },
                    { "name": "transcodeOffset", "versions": [1] },
                    { "name": "transcoding", "versions": [1] }
                ]
            }
        });
        return SubsonicReply::json(&body);
    }
    let root = xml_envelope("ok")
        .child(
            XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "openSubsonicExtensions")
                .attr("name", "apiKeyAuthentication")
                .child(XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "versions").text("1")),
        )
        .child(
            XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "openSubsonicExtensions")
                .attr("name", "formPost")
                .child(XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "versions").text("1")),
        )
        .child(
            XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "openSubsonicExtensions")
                .attr("name", "indexBasedQueue")
                .child(XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "versions").text("1")),
        )
        .child(
            XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "openSubsonicExtensions")
                .attr("name", "transcodeOffset")
                .child(XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "versions").text("1")),
        )
        .child(
            XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "openSubsonicExtensions")
                .attr("name", "transcoding")
                .child(XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "versions").text("1")),
        );
    SubsonicReply::xml(&root)
}

async fn token_info(State(state): State<AppState>, req: Request) -> Response {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return response,
    };
    if state.settings.startup_mode().mode() != ServerMode::Octo {
        return relay_passthrough(&state, &call).await;
    }

    let api_key = call.param("apiKey").filter(|v| !v.is_empty());
    let has_user = call.param("u").is_some_and(|v| !v.is_empty());
    if api_key.is_some() && has_user {
        return subsonic_err(&call, 43, "Multiple authentication mechanisms provided");
    }
    if api_key.is_none() {
        return subsonic_err(&call, 10, "Required parameter is missing: apiKey");
    }

    let principal = match authenticate_octo_call(&state, &call).await {
        Ok(p) => p,
        Err(refused) => return *refused,
    };
    let Some(username) = principal.username() else {
        return subsonic_err(&call, 40, "Wrong username or password");
    };

    let xml = XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "tokenInfo").attr("username", username);
    subsonic_ok(
        &call,
        Some(("tokenInfo", json!({ "username": username }))),
        Some(xml),
    )
}

async fn get_user(State(state): State<AppState>, req: Request) -> Response {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return response,
    };
    if state.settings.startup_mode().mode() != ServerMode::Octo {
        return relay_passthrough(&state, &call).await;
    }

    let principal = match authenticate_octo_call(&state, &call).await {
        Ok(p) => p,
        Err(refused) => return *refused,
    };

    let target = call
        .param("username")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| principal.username());
    let Some(target) = target else {
        return subsonic_err(&call, 10, "Required parameter is missing: username");
    };

    if !principal.is_admin()
        && !principal
            .username()
            .is_some_and(|u| u.eq_ignore_ascii_case(target))
    {
        return subsonic_err(&call, 50, "User is not authorized for the given operation");
    }

    match state.accounts.get_user_by_username(target).await {
        Ok(Some(user)) => subsonic_ok(
            &call,
            Some(("user", user_to_subsonic_json(&user))),
            Some(user_to_subsonic_xml(&user)),
        ),
        Ok(None) => subsonic_err(&call, 70, "User not found"),
        Err(err) => subsonic_err(&call, err.subsonic_code(), &err.to_string()),
    }
}

async fn get_users(State(state): State<AppState>, req: Request) -> Response {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return response,
    };
    if state.settings.startup_mode().mode() != ServerMode::Octo {
        return relay_passthrough(&state, &call).await;
    }

    let principal = match authenticate_octo_call(&state, &call).await {
        Ok(p) => p,
        Err(refused) => return *refused,
    };
    if !principal.is_admin() {
        return subsonic_err(&call, 50, "User is not authorized for the given operation");
    }

    match state.accounts.list_users().await {
        Ok(users) => {
            let json_users: Vec<Value> = users.iter().map(user_to_subsonic_json).collect();
            let mut xml_users = XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "users");
            for u in &users {
                xml_users.push(user_to_subsonic_xml(u));
            }
            subsonic_ok(
                &call,
                Some(("users", json!({ "user": json_users }))),
                Some(xml_users),
            )
        }
        Err(err) => subsonic_err(&call, err.subsonic_code(), &err.to_string()),
    }
}

async fn create_user(State(state): State<AppState>, req: Request) -> Response {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return response,
    };
    if state.settings.startup_mode().mode() != ServerMode::Octo {
        return relay_passthrough(&state, &call).await;
    }

    let principal = match authenticate_octo_call(&state, &call).await {
        Ok(p) => p,
        Err(refused) => return *refused,
    };
    if !principal.is_admin() {
        return subsonic_err(&call, 50, "User is not authorized for the given operation");
    }

    let Some(username) = call.param("username").map(str::trim).filter(|s| !s.is_empty()) else {
        return subsonic_err(&call, 10, "Required parameter is missing: username");
    };
    let Some(raw_password) = call.param("password").filter(|s| !s.is_empty()) else {
        return subsonic_err(&call, 10, "Required parameter is missing: password");
    };
    let Some(password) = decode_subsonic_password(raw_password) else {
        return subsonic_err(&call, 0, "Invalid hex-encoded password");
    };

    let email = call.param("email").map(str::trim).unwrap_or("").to_string();
    let is_admin = parse_bool_param(&call, "adminRole").unwrap_or(false);
    let mut roles = UserRoles::default();
    apply_role_params(&call, &mut roles);
    let library_ids = parse_library_ids(&call).unwrap_or_else(|| vec![1]);

    let input = CreateUserInput {
        username: username.to_string(),
        password,
        display_name: String::new(),
        email,
        is_admin,
        roles,
        library_ids,
    };
    match state.accounts.create_user(input).await {
        Ok(_) => subsonic_ok(&call, None, None),
        Err(err) => subsonic_err(&call, err.subsonic_code(), &err.to_string()),
    }
}

async fn update_user(State(state): State<AppState>, req: Request) -> Response {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return response,
    };
    if state.settings.startup_mode().mode() != ServerMode::Octo {
        return relay_passthrough(&state, &call).await;
    }

    let principal = match authenticate_octo_call(&state, &call).await {
        Ok(p) => p,
        Err(refused) => return *refused,
    };
    if !principal.is_admin() {
        return subsonic_err(&call, 50, "User is not authorized for the given operation");
    }

    let Some(username) = call.param("username").map(str::trim).filter(|s| !s.is_empty()) else {
        return subsonic_err(&call, 10, "Required parameter is missing: username");
    };

    let existing = match state.accounts.get_user_by_username(username).await {
        Ok(Some(u)) => u,
        Ok(None) => return subsonic_err(&call, 70, "User not found"),
        Err(err) => return subsonic_err(&call, err.subsonic_code(), &err.to_string()),
    };

    let password = match call.param("password").filter(|s| !s.is_empty()) {
        Some(raw) => match decode_subsonic_password(raw) {
            Some(decoded) => Some(decoded),
            None => return subsonic_err(&call, 0, "Invalid hex-encoded password"),
        },
        None => None,
    };
    let email = call.param("email").map(|e| e.trim().to_string());
    let is_admin = parse_bool_param(&call, "adminRole");
    let mut roles = existing.roles.clone();
    let roles_changed = apply_role_params(&call, &mut roles);
    let library_ids = parse_library_ids(&call);

    let input = UpdateUserInput {
        display_name: None,
        email,
        is_admin,
        disabled: None,
        password,
        roles: roles_changed.then_some(roles),
        library_ids,
    };
    match state.accounts.update_user_by_username(username, input).await {
        Ok(outcome) => {
            if outcome.revoke_sessions {
                state.browse_sessions.revoke_user(&outcome.summary.username);
                state.connect.revoke_user(&outcome.summary.username);
            }
            subsonic_ok(&call, None, None)
        }
        Err(err) => subsonic_err(&call, err.subsonic_code(), &err.to_string()),
    }
}

async fn delete_user(State(state): State<AppState>, req: Request) -> Response {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return response,
    };
    if state.settings.startup_mode().mode() != ServerMode::Octo {
        return relay_passthrough(&state, &call).await;
    }

    let principal = match authenticate_octo_call(&state, &call).await {
        Ok(p) => p,
        Err(refused) => return *refused,
    };
    if !principal.is_admin() {
        return subsonic_err(&call, 50, "User is not authorized for the given operation");
    }

    let Some(username) = call.param("username").map(str::trim).filter(|s| !s.is_empty()) else {
        return subsonic_err(&call, 10, "Required parameter is missing: username");
    };

    match state.accounts.delete_user_by_username(username).await {
        Ok(deleted_username) => {
            state.browse_sessions.revoke_user(&deleted_username);
            state.connect.revoke_user(&deleted_username);
            let _ = state.user_data.purge_user(&deleted_username).await;
            state.imports.forget_person(&deleted_username).await;
            state.family.forget_stopped_removal(&deleted_username);
            subsonic_ok(&call, None, None)
        }
        Err(err) => subsonic_err(&call, err.subsonic_code(), &err.to_string()),
    }
}

async fn change_password(State(state): State<AppState>, req: Request) -> Response {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return response,
    };
    if state.settings.startup_mode().mode() != ServerMode::Octo {
        return relay_passthrough(&state, &call).await;
    }

    let principal = match authenticate_octo_call(&state, &call).await {
        Ok(p) => p,
        Err(refused) => return *refused,
    };

    let Some(target) = call.param("username").map(str::trim).filter(|s| !s.is_empty()) else {
        return subsonic_err(&call, 10, "Required parameter is missing: username");
    };
    let Some(raw_password) = call.param("password").filter(|s| !s.is_empty()) else {
        return subsonic_err(&call, 10, "Required parameter is missing: password");
    };
    let Some(password) = decode_subsonic_password(raw_password) else {
        return subsonic_err(&call, 0, "Invalid hex-encoded password");
    };

    if !principal.is_admin()
        && !principal
            .username()
            .is_some_and(|u| u.eq_ignore_ascii_case(target))
    {
        return subsonic_err(&call, 50, "User is not authorized for the given operation");
    }

    match state
        .accounts
        .change_password_by_username(target, &password)
        .await
    {
        Ok(canonical) => {
            state.browse_sessions.revoke_user(&canonical);
            state.connect.revoke_user(&canonical);
            subsonic_ok(&call, None, None)
        }
        Err(err) => subsonic_err(&call, err.subsonic_code(), &err.to_string()),
    }
}

/// Authenticates an Octo-mode Subsonic call: uses an in-process `Principal` extension if already
/// attached, otherwise verifies credentials directly against `state.accounts`.
pub async fn authenticate_octo_call(
    state: &AppState,
    call: &SubsonicCall,
) -> Result<Principal, Box<Response>> {
    if let Some(principal) = call.parts.extensions.get::<Principal>() {
        return Ok(principal.clone());
    }
    let bearer = extract_bearer_header(&call.parts.headers);
    let client_ip = call
        .incoming
        .client()
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    match state
        .accounts
        .authenticate_params(&call.parameters, bearer.as_deref(), client_ip)
        .await
    {
        AccountAuthOutcome::Accepted(user) => Ok(Principal::User(user)),
        AccountAuthOutcome::MissingCredentials => {
            Err(Box::new(subsonic_err(call, 10, "Required parameter is missing")))
        }
        AccountAuthOutcome::MultipleAuthMechanisms => Err(Box::new(subsonic_err(
            call,
            43,
            "Multiple authentication mechanisms provided",
        ))),
        AccountAuthOutcome::InvalidCredentials | AccountAuthOutcome::Disabled => {
            Err(Box::new(subsonic_err(call, 40, "Wrong username or password")))
        }
        AccountAuthOutcome::RateLimited(wait) => {
            Err(Box::new(subsonic_err(call, 0, &too_many_passwords(wait))))
        }
    }
}

/// What a person reads once their wrong passwords are used up, with how long to wait. It fits a
/// sign-in and a password change by someone already signed in.
pub(crate) fn too_many_passwords(wait: Duration) -> String {
    let wait = TimeDelta::from_std(wait).unwrap_or(SignInThrottle::WINDOW);
    format!(
        "Too many password attempts. Try again in {}.",
        SignInThrottle::minutes(wait)
    )
}

async fn relay_passthrough(state: &AppState, call: &SubsonicCall) -> Response {
    let endpoint = call.endpoint();
    match call.proxy.relay_raw(&endpoint, &call.parameters).await {
        Ok(raw) => write_raw_relay(raw, &call.format, &state.subsonic_response_builder),
        Err(error) => state
            .subsonic_response_builder
            .create_error(
                &call.format,
                0,
                &format!("Error connecting to Subsonic server: {error}"),
            )
            .into_response(),
    }
}

fn parse_bool_param(call: &SubsonicCall, key: &str) -> Option<bool> {
    let val = call.param(key)?.trim();
    if val.eq_ignore_ascii_case("true") || val == "1" {
        Some(true)
    } else if val.eq_ignore_ascii_case("false") || val == "0" {
        Some(false)
    } else {
        None
    }
}

fn apply_role_params(call: &SubsonicCall, roles: &mut UserRoles) -> bool {
    let mut changed = false;
    if let Some(v) = parse_bool_param(call, "downloadRole") {
        roles.download_role = v;
        changed = true;
    }
    if let Some(v) = parse_bool_param(call, "uploadRole") {
        roles.upload_role = v;
        changed = true;
    }
    if let Some(v) = parse_bool_param(call, "playlistRole") {
        roles.playlist_role = v;
        changed = true;
    }
    if let Some(v) = parse_bool_param(call, "coverArtRole") {
        roles.cover_art_role = v;
        changed = true;
    }
    if let Some(v) = parse_bool_param(call, "commentRole") {
        roles.comment_role = v;
        changed = true;
    }
    if let Some(v) = parse_bool_param(call, "podcastRole") {
        roles.podcast_role = v;
        changed = true;
    }
    if let Some(v) = parse_bool_param(call, "streamRole") {
        roles.stream_role = v;
        changed = true;
    }
    if let Some(v) = parse_bool_param(call, "jukeboxRole") {
        roles.jukebox_role = v;
        changed = true;
    }
    if let Some(v) = parse_bool_param(call, "shareRole") {
        roles.share_role = v;
        changed = true;
    }
    if let Some(v) = parse_bool_param(call, "videoConversionRole") {
        roles.video_conversion_role = v;
        changed = true;
    }
    if let Some(v) = parse_bool_param(call, "scrobblingEnabled") {
        roles.scrobbling_enabled = v;
        changed = true;
    }
    if let Some(raw) = call.param("maxBitRate")
        && let Ok(rate) = raw.trim().parse::<i32>()
    {
        roles.max_bit_rate = rate.max(0);
        changed = true;
    }
    changed
}

fn parse_library_ids(call: &SubsonicCall) -> Option<Vec<i64>> {
    let raw_values = call.incoming.parameter_values("musicFolderId");
    if raw_values.is_empty() {
        return None;
    }
    let mut ids = Vec::new();
    for val in raw_values {
        for part in val.split(',') {
            if let Ok(id) = part.trim().parse::<i64>()
                && id > 0
            {
                ids.push(id);
            }
        }
    }
    if ids.is_empty() { None } else { Some(ids) }
}

fn user_to_subsonic_json(user: &UserSummary) -> Value {
    json!({
        "username": user.username,
        "email": user.email,
        "scrobblingEnabled": user.roles.scrobbling_enabled,
        "adminRole": user.is_admin,
        "settingsRole": user.is_admin,
        "downloadRole": user.roles.download_role,
        "uploadRole": user.roles.upload_role,
        "playlistRole": user.roles.playlist_role,
        "coverArtRole": user.roles.cover_art_role,
        "commentRole": user.roles.comment_role,
        "podcastRole": user.roles.podcast_role,
        "streamRole": user.roles.stream_role,
        "jukeboxRole": user.roles.jukebox_role,
        "shareRole": user.roles.share_role,
        "videoConversionRole": user.roles.video_conversion_role,
        "maxBitRate": user.roles.max_bit_rate,
        "folder": user.library_ids,
    })
}

fn user_to_subsonic_xml(user: &UserSummary) -> XElement {
    let mut el = XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "user")
        .attr("username", user.username.as_str())
        .attr("email", user.email.as_str())
        .attr("scrobblingEnabled", user.roles.scrobbling_enabled)
        .attr("adminRole", user.is_admin)
        .attr("settingsRole", user.is_admin)
        .attr("downloadRole", user.roles.download_role)
        .attr("uploadRole", user.roles.upload_role)
        .attr("playlistRole", user.roles.playlist_role)
        .attr("coverArtRole", user.roles.cover_art_role)
        .attr("commentRole", user.roles.comment_role)
        .attr("podcastRole", user.roles.podcast_role)
        .attr("streamRole", user.roles.stream_role)
        .attr("jukeboxRole", user.roles.jukebox_role)
        .attr("shareRole", user.roles.share_role)
        .attr("videoConversionRole", user.roles.video_conversion_role)
        .attr("maxBitRate", user.roles.max_bit_rate);
    for folder_id in &user.library_ids {
        el.push(XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "folder").text(folder_id.to_string()));
    }
    el
}

fn xml_envelope(status: &str) -> XElement {
    XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "subsonic-response")
        .attr("status", status)
        .attr("version", SUBSONIC_VERSION)
        .attr("type", OCTO_SUBSONIC_TYPE)
        .attr("serverVersion", OCTO_SUBSONIC_SERVER_VERSION)
        .attr("openSubsonic", true)
}

fn json_envelope(status: &str, payload: Option<(&str, Value)>) -> Value {
    let mut inner = Map::new();
    inner.insert("status".into(), Value::String(status.to_string()));
    inner.insert("version".into(), Value::String(SUBSONIC_VERSION.to_string()));
    inner.insert("type".into(), Value::String(OCTO_SUBSONIC_TYPE.to_string()));
    inner.insert(
        "serverVersion".into(),
        Value::String(OCTO_SUBSONIC_SERVER_VERSION.to_string()),
    );
    inner.insert("openSubsonic".into(), Value::Bool(true));
    if let Some((key, val)) = payload {
        inner.insert(key.to_string(), val);
    }
    let mut root = Map::new();
    root.insert("subsonic-response".into(), Value::Object(inner));
    Value::Object(root)
}

fn render_json_or_jsonp(call: &SubsonicCall, value: &Value) -> Response {
    let reply = SubsonicReply::json(value);
    if call.format.eq_ignore_ascii_case("jsonp") {
        let callback = call.param("callback").filter(|c| {
            !c.is_empty()
                && c.chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '$'))
        });
        if let Some(cb) = callback {
            let body = format!("{cb}({});", reply.text());
            let mut res = Response::new(Body::from(body));
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/javascript"),
            );
            return res;
        }
    }
    reply.into_response()
}

/// Builds a Subsonic `ok` envelope matching `call.format` (`json`, `jsonp`, or `xml`).
pub fn subsonic_ok(
    call: &SubsonicCall,
    json_payload: Option<(&str, Value)>,
    xml_child: Option<XElement>,
) -> Response {
    if call.format.eq_ignore_ascii_case("json") || call.format.eq_ignore_ascii_case("jsonp") {
        return render_json_or_jsonp(call, &json_envelope("ok", json_payload));
    }
    let mut root = xml_envelope("ok");
    if let Some(child) = xml_child {
        root.push(child);
    }
    SubsonicReply::xml(&root).into_response()
}

/// Builds a Subsonic `failed` error envelope matching `call.format` (`json`, `jsonp`, or `xml`).
pub fn subsonic_err(call: &SubsonicCall, code: i32, message: &str) -> Response {
    if call.format.eq_ignore_ascii_case("json") || call.format.eq_ignore_ascii_case("jsonp") {
        return render_json_or_jsonp(
            call,
            &json_envelope(
                "failed",
                Some(("error", json!({ "code": code, "message": message }))),
            ),
        );
    }
    let root = xml_envelope("failed").child(
        XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "error")
            .attr("code", code)
            .attr("message", message),
    );
    SubsonicReply::xml(&root).into_response()
}
