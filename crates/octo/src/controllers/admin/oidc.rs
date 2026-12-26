//! OpenID Connect (OIDC) admin dashboard sign-in routes (`/api/admin/auth/oidc/*`).

use axum::Extension;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use octo_core::settings::ServerMode;
use serde::Deserialize;
use serde_json::json;
use tracing::{info, warn};

use super::plumbing::{browse_cookie, error_json, is_https, ok};
use crate::app::AppState;
use crate::middleware::forwarded::RequestScheme;
use crate::services::admin::oidc::OidcError;

/// `GET /api/admin/auth/oidc/status`: public status so the login screen knows whether to offer
/// an SSO button without exposing any secrets or endpoints.
pub async fn oidc_status(State(state): State<AppState>) -> Response {
    let oidc = &state.settings.current().oidc;
    ok(&json!({
        "enabled": oidc.is_configured(),
        "providerName": oidc.effective_provider_name(),
    }))
}

fn default_redirect_uri(headers: &HeaderMap, scheme: Option<&RequestScheme>) -> String {
    let proto = scheme
        .map(|s| s.0.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("http");
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost:5274");
    format!("{proto}://{host}/api/admin/auth/oidc/callback")
}

/// `GET /api/admin/auth/oidc/login`: starts the Authorization Code + PKCE flow and redirects the
/// browser to the identity provider.
pub async fn oidc_login(
    State(state): State<AppState>,
    scheme: Option<Extension<RequestScheme>>,
    headers: HeaderMap,
) -> Response {
    let settings = state.settings.current();
    let fallback = default_redirect_uri(&headers, scheme.as_deref());
    match state.oidc.begin_login(&settings.oidc, &fallback).await {
        Ok(url) => match HeaderValue::from_str(url.as_str()) {
            Ok(location) => (StatusCode::FOUND, [(header::LOCATION, location)]).into_response(),
            Err(_) => error_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Invalid authorization URL returned by OIDC provider.",
            ),
        },
        Err(OidcError::Disabled) => error_json(StatusCode::NOT_FOUND, "OIDC sign-in is not enabled."),
        Err(err) => {
            warn!("OIDC login start failed: {err}");
            error_json(StatusCode::BAD_GATEWAY, &err.to_string())
        }
    }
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

/// `GET /api/admin/auth/oidc/callback`: completes the OIDC flow, verifies admin authorization,
/// creates a dashboard session cookie, and redirects to `/admin/`.
pub async fn oidc_callback(
    State(state): State<AppState>,
    scheme: Option<Extension<RequestScheme>>,
    Query(query): Query<OidcCallbackQuery>,
) -> Response {
    if let Some(err) = query.error {
        let detail = query.error_description.unwrap_or_default();
        warn!("OIDC provider returned error '{err}': {detail}");
        return error_json(StatusCode::UNAUTHORIZED, "OIDC sign-in was refused by the provider.");
    }
    let (Some(code), Some(req_state)) = (
        query.code.as_deref().filter(|s| !s.is_empty()),
        query.state.as_deref().filter(|s| !s.is_empty()),
    ) else {
        return error_json(
            StatusCode::BAD_REQUEST,
            "OIDC callback requires 'code' and 'state' parameters.",
        );
    };

    let settings = state.settings.current();
    let identity = match state.oidc.complete_login(&settings.oidc, code, req_state).await {
        Ok(id) => id,
        Err(OidcError::Disabled) => {
            return error_json(StatusCode::NOT_FOUND, "OIDC sign-in is not enabled.");
        }
        Err(OidcError::InvalidState) => {
            return error_json(StatusCode::BAD_REQUEST, &OidcError::InvalidState.to_string());
        }
        Err(err) => {
            warn!("OIDC callback failed: {err}");
            return error_json(StatusCode::UNAUTHORIZED, &err.to_string());
        }
    };

    let required_groups = settings.oidc.admin_group_list();
    let allowed = if !required_groups.is_empty() {
        identity.has_any_group(&required_groups)
    } else if state.settings.startup_mode().mode() == ServerMode::Octo {
        match state.accounts.list_users().await {
            Ok(users) => users.iter().any(|u| {
                u.is_admin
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
        // Without configured AdminGroups or local Octo accounts, refuse by default rather than
        // granting every authenticated IdP user admin rights.
        false
    };

    if !allowed {
        warn!(
            "OIDC sign-in denied for '{}' (sub={}, groups={:?})",
            identity.username, identity.subject, identity.groups
        );
        return error_json(
            StatusCode::FORBIDDEN,
            "Your SSO account is not authorized to open Octo's dashboard.",
        );
    }

    info!("OIDC sign-in accepted for '{}'", identity.username);
    let token = state.browse_sessions.create(&identity.username);
    let mut res = Redirect::to("/admin/").into_response();
    res.headers_mut().append(
        header::SET_COOKIE,
        browse_cookie(&token, is_https(scheme.as_deref())),
    );
    res
}
