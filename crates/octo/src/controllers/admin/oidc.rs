//! OpenID Connect (OIDC) sign-in routes for both the admin dashboard (`/api/admin/auth/oidc/*`)
//! and the web player (`/api/auth/oidc/*`), plus self-service user App keys & SSO app-password
//! endpoints (`/api/auth/me/*`).

use std::net::{IpAddr, Ipv4Addr};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use indexmap::IndexMap;
use octo_core::settings::ServerMode;
use serde::Deserialize;
use serde_json::json;
use tracing::{info, warn};

use super::libraries;
use super::plumbing::{browse_cookie, error_json, is_https, ok};
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::middleware::client_address::ClientAddress;
use crate::middleware::forwarded::RequestScheme;
use crate::services::accounts::{AccountAuthOutcome, AccountError, AuthUser, CreateUserInput, UserRoles};
use crate::services::admin::oidc::{OidcError, OidcIdentity, OidcTarget, validate_http_url};

/// Label used for web-player API keys minted by OIDC sign-in.
const OIDC_API_KEY_LABEL: &str = "OIDC SSO";
/// Maximum active `"OIDC SSO"` keys kept per user (oldest excess keys are revoked automatically).
const MAX_OIDC_API_KEYS_PER_USER: usize = 5;

/// Public OIDC endpoints used by the web player (`/player/`), the single shared callback URL,
/// and the user-authenticated self-service `/api/auth/me/*` routes.
pub fn public_routes() -> RouteSet {
    RouteSet::new()
        .route("/api/auth/oidc/status", get(oidc_status))
        .route("/api/auth/oidc/login", get(player_oidc_login))
        .route("/api/auth/oidc/callback", get(player_oidc_callback))
        .route(
            "/api/auth/me/api-keys",
            get(me_list_api_keys).post(me_create_api_key),
        )
        .route("/api/auth/me/api-keys/{keyId}", delete(me_revoke_api_key))
        .route("/api/auth/me/password", post(me_set_app_password))
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate"),
    );
    res
}

fn error_response_for(headers: &HeaderMap, base_path: &str, status: StatusCode, message: &str) -> Response {
    let wants_html = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|accept| accept.contains("text/html"));
    if wants_html {
        let encoded = url::form_urlencoded::byte_serialize(message.as_bytes()).collect::<String>();
        return no_store(Redirect::to(&format!("{base_path}?oidc_error={encoded}")).into_response());
    }
    no_store(error_json(status, message))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TestDiscoveryBody {
    #[serde(default)]
    issuer_url: String,
}

/// `POST /api/admin/auth/oidc/test`: admin-only helper that verifies OIDC discovery against
/// `{issuerUrl}/.well-known/openid-configuration` (falls back to the saved `Oidc.IssuerUrl`).
pub async fn oidc_test_discovery(State(state): State<AppState>, body: Bytes) -> Response {
    let requested = serde_json::from_slice::<TestDiscoveryBody>(&body)
        .ok()
        .map(|b| b.issuer_url.trim().to_string())
        .filter(|s| !s.is_empty());
    let issuer = requested.unwrap_or_else(|| state.settings.current().oidc.issuer_url.clone());
    if issuer.trim().is_empty() {
        return error_json(StatusCode::BAD_REQUEST, "Enter an Issuer URL first.");
    }
    if let Err(err) = validate_http_url(&issuer, "Issuer URL") {
        return error_json(StatusCode::BAD_REQUEST, &err.to_string());
    }
    match state.oidc.discover(&issuer).await {
        Ok(doc) => ok(&json!({
            "ok": true,
            "issuer": doc.issuer,
            "authorizationEndpoint": doc.authorization_endpoint,
            "tokenEndpoint": doc.token_endpoint,
            "userinfoEndpoint": doc.userinfo_endpoint,
        })),
        Err(err) => error_json(StatusCode::BAD_GATEWAY, &err.to_string()),
    }
}

/// `GET /api/admin/auth/oidc/status` and `GET /api/auth/oidc/status`: public status so the login
/// screens know whether to offer an SSO button without exposing any secrets or endpoints.
pub async fn oidc_status(State(state): State<AppState>) -> Response {
    let oidc = &state.settings.current().oidc;
    no_store(ok(&json!({
        "enabled": oidc.is_configured(),
        "providerName": oidc.effective_provider_name(),
        "disablePasswordLogin": oidc.effective_disable_password_login(),
    })))
}

fn default_redirect_uri(headers: &HeaderMap, scheme: Option<&RequestScheme>, callback_path: &str) -> String {
    let proto = scheme
        .map(|s| s.0.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("http");
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost:5274");
    format!("{proto}://{host}{callback_path}")
}

async fn start_login(
    state: &AppState,
    scheme: Option<&RequestScheme>,
    headers: &HeaderMap,
    target: OidcTarget,
    fallback_path: &str,
) -> Response {
    let settings = state.settings.current();
    let fallback = default_redirect_uri(headers, scheme, fallback_path);
    match state
        .oidc
        .begin_login_for(&settings.oidc, &fallback, target)
        .await
    {
        Ok(url) => match HeaderValue::from_str(url.as_str()) {
            Ok(location) => no_store((StatusCode::FOUND, [(header::LOCATION, location)]).into_response()),
            Err(_) => no_store(error_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Invalid authorization URL returned by OIDC provider.",
            )),
        },
        Err(OidcError::Disabled) => {
            no_store(error_json(StatusCode::NOT_FOUND, "OIDC sign-in is not enabled."))
        }
        Err(err) => {
            warn!("OIDC login start failed: {err}");
            no_store(error_json(StatusCode::BAD_GATEWAY, &err.to_string()))
        }
    }
}

/// `GET /api/admin/auth/oidc/login`: starts an OIDC login targeting the admin dashboard.
pub async fn oidc_login(
    State(state): State<AppState>,
    scheme: Option<Extension<RequestScheme>>,
    headers: HeaderMap,
) -> Response {
    start_login(
        &state,
        scheme.as_deref(),
        &headers,
        OidcTarget::Admin,
        "/api/auth/oidc/callback",
    )
    .await
}

/// `GET /api/auth/oidc/login`: starts an OIDC login targeting the web player (`/player/`).
pub async fn player_oidc_login(
    State(state): State<AppState>,
    scheme: Option<Extension<RequestScheme>>,
    headers: HeaderMap,
) -> Response {
    start_login(
        &state,
        scheme.as_deref(),
        &headers,
        OidcTarget::Player,
        "/api/auth/oidc/callback",
    )
    .await
}

#[derive(Debug, Deserialize)]
pub struct OidcCallbackQuery {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_description: Option<String>,
}

/// `GET /api/admin/auth/oidc/callback`: completes an OIDC flow (honors stored `OidcTarget`).
pub async fn oidc_callback(
    State(state): State<AppState>,
    scheme: Option<Extension<RequestScheme>>,
    headers: HeaderMap,
    Query(query): Query<OidcCallbackQuery>,
) -> Response {
    handle_callback(&state, scheme.as_deref(), &headers, query, "/admin/").await
}

/// `GET /api/auth/oidc/callback`: shared callback URL for player and admin OIDC flows.
pub async fn player_oidc_callback(
    State(state): State<AppState>,
    scheme: Option<Extension<RequestScheme>>,
    headers: HeaderMap,
    Query(query): Query<OidcCallbackQuery>,
) -> Response {
    handle_callback(&state, scheme.as_deref(), &headers, query, "/player/").await
}

async fn handle_callback(
    state: &AppState,
    scheme: Option<&RequestScheme>,
    headers: &HeaderMap,
    query: OidcCallbackQuery,
    fallback_error_page: &str,
) -> Response {
    if let Some(err) = query.error {
        let detail = query.error_description.unwrap_or_default();
        warn!("OIDC provider returned error '{err}': {detail}");
        return error_response_for(
            headers,
            fallback_error_page,
            StatusCode::UNAUTHORIZED,
            "OIDC sign-in was refused by the provider.",
        );
    }
    let (Some(code), Some(req_state)) = (
        query.code.as_deref().filter(|s| !s.is_empty()),
        query.state.as_deref().filter(|s| !s.is_empty()),
    ) else {
        return error_response_for(
            headers,
            fallback_error_page,
            StatusCode::BAD_REQUEST,
            "OIDC callback requires 'code' and 'state' parameters.",
        );
    };

    let settings = state.settings.current();
    let (identity, target) = match state
        .oidc
        .complete_login_with_target(&settings.oidc, code, req_state)
        .await
    {
        Ok(res) => res,
        Err(OidcError::Disabled) => {
            return error_response_for(
                headers,
                fallback_error_page,
                StatusCode::NOT_FOUND,
                "OIDC sign-in is not enabled.",
            );
        }
        Err(OidcError::InvalidState) => {
            return error_response_for(
                headers,
                fallback_error_page,
                StatusCode::BAD_REQUEST,
                &OidcError::InvalidState.to_string(),
            );
        }
        Err(err) => {
            warn!("OIDC callback failed: {err}");
            return error_response_for(
                headers,
                fallback_error_page,
                StatusCode::UNAUTHORIZED,
                &err.to_string(),
            );
        }
    };

    match target {
        OidcTarget::Admin => finish_admin_login(state, scheme, headers, &settings.oidc, identity).await,
        OidcTarget::Player => finish_player_login(state, headers, &settings.oidc, identity).await,
    }
}

async fn finish_admin_login(
    state: &AppState,
    scheme: Option<&RequestScheme>,
    headers: &HeaderMap,
    oidc: &octo_core::settings::OidcSettings,
    identity: OidcIdentity,
) -> Response {
    let required_groups = oidc.admin_group_list();
    let allowed = if !required_groups.is_empty() {
        identity.has_any_group(&required_groups)
    } else if state.settings.startup_mode().mode() == ServerMode::Octo {
        match state.accounts.list_users().await {
            Ok(users) => users.iter().any(|u| {
                u.is_admin
                    && !u.disabled
                    && (u.username.eq_ignore_ascii_case(&identity.username)
                        || identity
                            .email
                            .as_deref()
                            .is_some_and(|e| !u.email.is_empty() && u.email.eq_ignore_ascii_case(e)))
            }),
            Err(err) => {
                warn!("OIDC account lookup failed: {err}");
                false
            }
        }
    } else {
        false
    };

    if !allowed {
        warn!(
            "OIDC admin sign-in denied for '{}' (sub={}, groups={:?})",
            identity.username, identity.subject, identity.groups
        );
        return error_response_for(
            headers,
            "/admin/",
            StatusCode::FORBIDDEN,
            "Your SSO account is not authorized to open Octo's dashboard.",
        );
    }

    info!("OIDC admin sign-in accepted for '{}'", identity.username);
    let token = state.browse_sessions.create(&identity.username);
    let mut res = Redirect::to("/admin/").into_response();
    res.headers_mut()
        .append(header::SET_COOKIE, browse_cookie(&token, is_https(scheme)));
    no_store(res)
}

async fn prune_old_oidc_keys(state: &AppState, user_id: &str) {
    let Ok(keys) = state.accounts.list_api_keys(user_id).await else {
        return;
    };
    let mut active: Vec<_> = keys
        .into_iter()
        .filter(|k| k.revoked_utc.is_none() && k.label == OIDC_API_KEY_LABEL)
        .collect();
    if active.len() < MAX_OIDC_API_KEYS_PER_USER {
        return;
    }
    active.sort_by(|a, b| a.created_utc.cmp(&b.created_utc));
    let excess = active.len() + 1 - MAX_OIDC_API_KEYS_PER_USER;
    for old in active.into_iter().take(excess) {
        let _ = state.accounts.revoke_api_key(user_id, &old.id).await;
    }
}

async fn finish_player_login(
    state: &AppState,
    headers: &HeaderMap,
    oidc: &octo_core::settings::OidcSettings,
    identity: OidcIdentity,
) -> Response {
    if state.settings.startup_mode().mode() != ServerMode::Octo {
        return error_response_for(
            headers,
            "/player/",
            StatusCode::BAD_REQUEST,
            "Web player SSO sign-in is only supported in Octo server mode.",
        );
    }

    let users = match state.accounts.list_users().await {
        Ok(users) => users,
        Err(err) => {
            warn!("OIDC player account lookup failed: {err}");
            return error_response_for(
                headers,
                "/player/",
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not look up your Octo account.",
            );
        }
    };

    let matched = users.into_iter().find(|u| {
        u.username.eq_ignore_ascii_case(&identity.username)
            || identity
                .email
                .as_deref()
                .is_some_and(|e| !u.email.is_empty() && u.email.eq_ignore_ascii_case(e))
    });

    let user = match matched {
        Some(u) if u.disabled => {
            warn!("OIDC player sign-in denied for disabled user '{}'", u.username);
            return error_response_for(
                headers,
                "/player/",
                StatusCode::FORBIDDEN,
                "This Octo account is disabled.",
            );
        }
        Some(u) => u,
        None if oidc.auto_create_users => {
            let admin_groups = oidc.admin_group_list();
            let is_admin = !admin_groups.is_empty() && identity.has_any_group(&admin_groups);
            let random_password = format!("sso_{}", URL_SAFE_NO_PAD.encode(rand::random::<[u8; 24]>()));
            let library_ids = libraries::default_library_ids(state).await;
            let input = CreateUserInput {
                username: identity.username.clone(),
                password: random_password,
                display_name: identity.display_name.clone().unwrap_or_default(),
                email: identity.email.clone().unwrap_or_default(),
                is_admin,
                roles: UserRoles::default(),
                library_ids,
            };
            match state.accounts.create_user(input).await {
                Ok(created) => {
                    info!(
                        "Auto-created Octo account '{}' via OIDC (admin={})",
                        created.username, created.is_admin
                    );
                    created
                }
                Err(err) => {
                    warn!("OIDC auto-provisioning failed for '{}': {err}", identity.username);
                    return error_response_for(
                        headers,
                        "/player/",
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not create your Octo account automatically.",
                    );
                }
            }
        }
        None => {
            warn!(
                "OIDC player sign-in denied: no Octo account for '{}'",
                identity.username
            );
            return error_response_for(
                headers,
                "/player/",
                StatusCode::FORBIDDEN,
                "No Octo account matches your SSO login. Ask an admin to create one or enable auto-create.",
            );
        }
    };

    prune_old_oidc_keys(state, &user.id).await;
    let api_key = match state.accounts.create_api_key(&user.id, OIDC_API_KEY_LABEL).await {
        Ok(k) => k,
        Err(err) => {
            warn!("OIDC API key creation failed for '{}': {err}", user.username);
            return error_response_for(
                headers,
                "/player/",
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not issue a web player session key.",
            );
        }
    };

    info!("OIDC player sign-in accepted for '{}'", user.username);
    // Use the URL fragment (#) so the key is never sent back to servers or logged by proxies.
    let encoded_user = url::form_urlencoded::byte_serialize(user.username.as_bytes()).collect::<String>();
    let encoded_key = url::form_urlencoded::byte_serialize(api_key.raw_key.as_bytes()).collect::<String>();
    no_store(
        Redirect::to(&format!(
            "/player/#oidc=1&user={encoded_user}&apiKey={encoded_key}"
        ))
        .into_response(),
    )
}

// ---- Self-service user App keys & SSO app-password (`/api/auth/me/*`) ---------------------------

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn bearer_from_headers(headers: &HeaderMap) -> Option<&str> {
    let raw = header_str(headers, "authorization")?;
    let (scheme, token) = raw.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
        .filter(|t| !t.is_empty())
}

async fn authenticate_me(
    state: &AppState,
    headers: &HeaderMap,
    client: Option<&Extension<ClientAddress>>,
) -> Result<AuthUser, Response> {
    if state.settings.startup_mode().mode() != ServerMode::Octo {
        return Err(no_store(error_json(
            StatusCode::NOT_FOUND,
            "Self-service API keys are only available in Octo server mode.",
        )));
    }
    let mut params = IndexMap::new();
    if let Some(api_key) = header_str(headers, "x-octo-api-key") {
        params.insert("apiKey".to_string(), api_key.to_string());
    } else if let (Some(u), Some(t), Some(s)) = (
        header_str(headers, "x-octo-user"),
        header_str(headers, "x-octo-token"),
        header_str(headers, "x-octo-salt"),
    ) {
        params.insert("u".to_string(), u.to_string());
        params.insert("t".to_string(), t.to_string());
        params.insert("s".to_string(), s.to_string());
    }
    let bearer = bearer_from_headers(headers);
    let ip = client.map_or(
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        |Extension(ClientAddress(addr))| *addr,
    );
    match state.accounts.authenticate_params(&params, bearer, ip).await {
        AccountAuthOutcome::Accepted(user) => Ok(user),
        AccountAuthOutcome::Disabled => Err(no_store(error_json(
            StatusCode::FORBIDDEN,
            "This Octo account is disabled.",
        ))),
        AccountAuthOutcome::RateLimited(_) => Err(no_store(error_json(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many sign-in attempts. Try again later.",
        ))),
        _ => Err(no_store(error_json(
            StatusCode::UNAUTHORIZED,
            "Sign in first to manage your app keys.",
        ))),
    }
}

fn is_sso_session(state: &AppState, user: &AuthUser, keys: &[crate::services::accounts::ApiKeyInfo]) -> bool {
    let Some(ref current_id) = user.api_key_id else {
        return false;
    };
    state.settings.current().oidc.is_configured()
        && keys
            .iter()
            .any(|k| k.id == *current_id && k.revoked_utc.is_none() && k.label == OIDC_API_KEY_LABEL)
}

fn account_err(err: &AccountError) -> Response {
    no_store(error_json(err.status_code(), &err.to_string()))
}

/// `GET /api/auth/me/api-keys`: lists the signed-in user's own OpenSubsonic API keys and whether
/// this browser session is an OIDC SSO session allowed to set an app password without the old one.
pub async fn me_list_api_keys(
    State(state): State<AppState>,
    client: Option<Extension<ClientAddress>>,
    headers: HeaderMap,
) -> Response {
    let user = match authenticate_me(&state, &headers, client.as_ref()).await {
        Ok(u) => u,
        Err(res) => return res,
    };
    match state.accounts.list_api_keys(&user.id).await {
        Ok(keys) => {
            let can_set_app_password = is_sso_session(&state, &user, &keys);
            no_store(ok(&json!({
                "username": user.username,
                "currentKeyId": user.api_key_id,
                "canSetAppPassword": can_set_app_password,
                "keys": keys,
            })))
        }
        Err(err) => account_err(&err),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MeCreateApiKeyBody {
    label: String,
}

/// `POST /api/auth/me/api-keys`: lets the signed-in user mint a dedicated OpenSubsonic API key
/// for their own mobile or desktop app (returned once in `key.rawKey`).
pub async fn me_create_api_key(
    State(state): State<AppState>,
    client: Option<Extension<ClientAddress>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let user = match authenticate_me(&state, &headers, client.as_ref()).await {
        Ok(u) => u,
        Err(res) => return res,
    };
    let req: MeCreateApiKeyBody = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return no_store(error_json(
                StatusCode::BAD_REQUEST,
                "Send JSON with a label field.",
            ));
        }
    };
    if req.label.trim().eq_ignore_ascii_case(OIDC_API_KEY_LABEL) {
        return no_store(error_json(
            StatusCode::BAD_REQUEST,
            "The label 'OIDC SSO' is reserved for SSO browser sessions.",
        ));
    }
    match state.accounts.create_api_key(&user.id, &req.label).await {
        Ok(created) => {
            info!(
                "User '{}' created self-service API key '{}' ({})",
                user.username, created.label, created.key_prefix
            );
            no_store(ok(&json!({ "key": created })))
        }
        Err(err) => account_err(&err),
    }
}

/// `DELETE /api/auth/me/api-keys/{keyId}`: revokes one of the signed-in user's own API keys.
/// Passing `keyId = "current"` revokes the active session key only when it is an `"OIDC SSO"`
/// browser session key (leaving manually created API keys untouched on sign-out).
pub async fn me_revoke_api_key(
    State(state): State<AppState>,
    client: Option<Extension<ClientAddress>>,
    headers: HeaderMap,
    Path(key_id): Path<String>,
) -> Response {
    let user = match authenticate_me(&state, &headers, client.as_ref()).await {
        Ok(u) => u,
        Err(res) => return res,
    };
    let target_id = if key_id == "current" {
        let Some(ref current_id) = user.api_key_id else {
            return no_store(ok(&json!({ "ok": true, "revoked": false })));
        };
        let keys = match state.accounts.list_api_keys(&user.id).await {
            Ok(k) => k,
            Err(err) => return account_err(&err),
        };
        let is_oidc_key = keys
            .iter()
            .any(|k| k.id == *current_id && k.revoked_utc.is_none() && k.label == OIDC_API_KEY_LABEL);
        if !is_oidc_key {
            return no_store(ok(&json!({ "ok": true, "revoked": false })));
        }
        current_id.clone()
    } else {
        key_id
    };
    match state.accounts.revoke_api_key(&user.id, &target_id).await {
        Ok(()) => {
            info!(
                "User '{}' revoked self-service API key {}",
                user.username, target_id
            );
            no_store(ok(&json!({ "ok": true, "revoked": true })))
        }
        Err(err) => account_err(&err),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MeSetPasswordBody {
    new_password: String,
}

/// `POST /api/auth/me/password`: lets a user authenticated via an active `"OIDC SSO"` session set
/// an app password for legacy Subsonic clients without knowing their random initial password.
pub async fn me_set_app_password(
    State(state): State<AppState>,
    client: Option<Extension<ClientAddress>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let user = match authenticate_me(&state, &headers, client.as_ref()).await {
        Ok(u) => u,
        Err(res) => return res,
    };
    let keys = match state.accounts.list_api_keys(&user.id).await {
        Ok(k) => k,
        Err(err) => return account_err(&err),
    };
    if !is_sso_session(&state, &user, &keys) {
        return no_store(error_json(
            StatusCode::FORBIDDEN,
            "Setting an app password without your current password requires an active SSO session.",
        ));
    }
    let req: MeSetPasswordBody = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return no_store(error_json(
                StatusCode::BAD_REQUEST,
                "Send JSON with a newPassword field.",
            ));
        }
    };
    match state
        .accounts
        .reset_password_by_id(&user.id, &req.new_password)
        .await
    {
        Ok(_) => {
            info!("User '{}' set an app password from an SSO session", user.username);
            no_store(ok(&json!({ "ok": true })))
        }
        Err(err) => account_err(&err),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::Method;
    use octo_core::settings::{AppSettings, OidcSettings, ServerMode, ServerSettings};

    use super::OIDC_API_KEY_LABEL;
    use crate::app::AppState;
    use crate::controllers::admin::test_app::{app, send};
    use crate::services::accounts::{CreateUserInput, UserRoles};

    fn octo_oidc_settings() -> AppSettings {
        AppSettings {
            server: ServerSettings {
                mode: ServerMode::Octo,
                ..Default::default()
            },
            oidc: OidcSettings {
                enabled: true,
                issuer_url: "https://auth.example.com".into(),
                client_id: "octo".into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn self_service_api_keys_and_sso_app_password_work_and_isolate_users() {
        let state = AppState::for_tests(octo_oidc_settings());
        let alice = state
            .accounts
            .create_user(CreateUserInput {
                username: "alice".into(),
                password: "initial-random-password".into(),
                display_name: "Alice".into(),
                email: "alice@example.com".into(),
                is_admin: false,
                roles: UserRoles::default(),
                library_ids: vec![],
            })
            .await
            .expect("alice");
        let bob = state
            .accounts
            .create_user(CreateUserInput {
                username: "bob".into(),
                password: "bobs-password-123".into(),
                display_name: "Bob".into(),
                email: "bob@example.com".into(),
                is_admin: false,
                roles: UserRoles::default(),
                library_ids: vec![],
            })
            .await
            .expect("bob");

        let sso_key = state
            .accounts
            .create_api_key(&alice.id, OIDC_API_KEY_LABEL)
            .await
            .expect("sso key");
        let normal_key = state
            .accounts
            .create_api_key(&bob.id, "Phone")
            .await
            .expect("bob key");

        let router = app((*state).clone());

        // Unauthenticated is rejected.
        let unauth = send(&router, Method::GET, "/api/auth/me/api-keys", &[], None).await;
        assert_eq!(unauth.status, axum::http::StatusCode::UNAUTHORIZED);

        // Alice (SSO session) sees canSetAppPassword = true and can create/revoke her own app key.
        let alice_hdrs = [("x-octo-api-key", sso_key.raw_key.as_str())];
        let list = send(&router, Method::GET, "/api/auth/me/api-keys", &alice_hdrs, None).await;
        assert_eq!(list.status, axum::http::StatusCode::OK);
        let list_json = list.json();
        assert_eq!(list_json["username"], "alice");
        assert_eq!(list_json["canSetAppPassword"], true);

        let created = send(
            &router,
            Method::POST,
            "/api/auth/me/api-keys",
            &alice_hdrs,
            Some(r#"{"label":"iPhone Octo"}"#),
        )
        .await;
        assert_eq!(created.status, axum::http::StatusCode::OK);
        let new_id = created.json()["key"]["id"].as_str().unwrap().to_string();
        assert!(
            created.json()["key"]["rawKey"]
                .as_str()
                .unwrap()
                .starts_with("octo_")
        );

        // Alice cannot revoke Bob's key.
        let cross = send(
            &router,
            Method::DELETE,
            &format!("/api/auth/me/api-keys/{}", normal_key.id),
            &alice_hdrs,
            None,
        )
        .await;
        assert_eq!(cross.status, axum::http::StatusCode::NOT_FOUND);

        // Alice CAN revoke her own newly created key.
        let revoked = send(
            &router,
            Method::DELETE,
            &format!("/api/auth/me/api-keys/{new_id}"),
            &alice_hdrs,
            None,
        )
        .await;
        assert_eq!(revoked.status, axum::http::StatusCode::OK);

        // Alice (SSO session) CAN set an app password without knowing the initial random one.
        let set_pw = send(
            &router,
            Method::POST,
            "/api/auth/me/password",
            &alice_hdrs,
            Some(r#"{"newPassword":"my-mobile-app-pass"}"#),
        )
        .await;
        assert_eq!(set_pw.status, axum::http::StatusCode::OK);

        // Reserved "OIDC SSO" label cannot be forged manually.
        let reserved = send(
            &router,
            Method::POST,
            "/api/auth/me/api-keys",
            &alice_hdrs,
            Some(r#"{"label":"oidc sso"}"#),
        )
        .await;
        assert_eq!(reserved.status, axum::http::StatusCode::BAD_REQUEST);

        // Bob (non-SSO API key) CANNOT set a password via /api/auth/me/password, and
        // DELETE /current leaves his manual API key intact.
        let bob_hdrs = [("x-octo-api-key", normal_key.raw_key.as_str())];
        let bob_pw = send(
            &router,
            Method::POST,
            "/api/auth/me/password",
            &bob_hdrs,
            Some(r#"{"newPassword":"trying-bypass-123"}"#),
        )
        .await;
        assert_eq!(bob_pw.status, axum::http::StatusCode::FORBIDDEN);
        let bob_signout = send(
            &router,
            Method::DELETE,
            "/api/auth/me/api-keys/current",
            &bob_hdrs,
            None,
        )
        .await;
        assert_eq!(bob_signout.status, axum::http::StatusCode::OK);
        assert_eq!(bob_signout.json()["revoked"], false);

        // Alice (SSO session) signing out via DELETE /current revokes her SSO session key.
        let alice_signout = send(
            &router,
            Method::DELETE,
            "/api/auth/me/api-keys/current",
            &alice_hdrs,
            None,
        )
        .await;
        assert_eq!(alice_signout.status, axum::http::StatusCode::OK);
        assert_eq!(alice_signout.json()["revoked"], true);
        let after_signout = send(&router, Method::GET, "/api/auth/me/api-keys", &alice_hdrs, None).await;
        assert_eq!(after_signout.status, axum::http::StatusCode::UNAUTHORIZED);
    }
}
