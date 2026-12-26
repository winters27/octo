//! OpenID Connect (OIDC) sign-in routes for both the admin dashboard (`/api/admin/auth/oidc/*`)
//! and the web player (`/api/auth/oidc/*`).

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use octo_core::settings::ServerMode;
use serde::Deserialize;
use serde_json::json;
use tracing::{info, warn};

use super::libraries;
use super::plumbing::{browse_cookie, error_json, is_https, ok};
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::middleware::forwarded::RequestScheme;
use crate::services::accounts::{CreateUserInput, UserRoles};
use crate::services::admin::oidc::{OidcError, OidcIdentity, OidcTarget, validate_http_url};

/// Label used for web-player API keys minted by OIDC sign-in.
const OIDC_API_KEY_LABEL: &str = "OIDC SSO";
/// Maximum active `"OIDC SSO"` keys kept per user (oldest excess keys are revoked automatically).
const MAX_OIDC_API_KEYS_PER_USER: usize = 5;

/// Public OIDC endpoints used by the web player (`/player/`) and as the single shared callback URL.
pub fn public_routes() -> RouteSet {
    RouteSet::new()
        .route("/api/auth/oidc/status", get(oidc_status))
        .route("/api/auth/oidc/login", get(player_oidc_login))
        .route("/api/auth/oidc/callback", get(player_oidc_callback))
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate"),
    );
    res
}

fn error_response_for(
    headers: &HeaderMap,
    base_path: &str,
    status: StatusCode,
    message: &str,
) -> Response {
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
    match state.oidc.begin_login_for(&settings.oidc, &fallback, target).await {
        Ok(url) => match HeaderValue::from_str(url.as_str()) {
            Ok(location) => no_store((StatusCode::FOUND, [(header::LOCATION, location)]).into_response()),
            Err(_) => no_store(error_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Invalid authorization URL returned by OIDC provider.",
            )),
        },
        Err(OidcError::Disabled) => no_store(error_json(StatusCode::NOT_FOUND, "OIDC sign-in is not enabled.")),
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
    res.headers_mut().append(
        header::SET_COOKIE,
        browse_cookie(&token, is_https(scheme)),
    );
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
            warn!("OIDC player sign-in denied: no Octo account for '{}'", identity.username);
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
    let encoded_key = url::form_urlencoded::byte_serialize(api_key.raw_key.as_bytes()).collect::<String>();
    no_store(Redirect::to(&format!("/player/#oidc=1&apiKey={encoded_key}")).into_response())
}
