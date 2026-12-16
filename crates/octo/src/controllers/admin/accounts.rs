//! Admin REST API for Octo independent user accounts and API keys (`/api/admin/accounts/*`).
//!
//! Every route except `POST /api/admin/accounts/bootstrap` is deny-by-default protected by
//! `admin_sign_in_gate` and `admin_guard`. `bootstrap` is open only while zero accounts exist
//! (returning `409 Conflict` once an owner has been created) and still requires `X-Octo-Admin`.
//! `POST /api/admin/accounts/{id}/password` is allowed for both Dashboard admin sessions and
//! Recovery-code sessions so an admin locked out by a forgotten password can recover cleanly.

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use octo_core::settings::ServerMode;
use serde::Deserialize;
use serde_json::json;
use tracing::info;

use super::libraries;
use super::plumbing::{browse_cookie, error_json, is_https, ok};
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::middleware::forwarded::RequestScheme;
use crate::services::accounts::{AccountError, CreateUserInput, UpdateUserInput, UserRoles};
use crate::services::admin::AdminCaller;

pub fn routes() -> RouteSet {
    RouteSet::new()
        .route("/api/admin/accounts/bootstrap", post(bootstrap))
        .route("/api/admin/accounts", get(list_accounts).post(create_account))
        .route(
            "/api/admin/accounts/{id}",
            put(update_account).delete(delete_account),
        )
        .route("/api/admin/accounts/{id}/password", post(reset_password))
        .route(
            "/api/admin/accounts/{id}/api-keys",
            get(list_api_keys).post(create_api_key),
        )
        .route(
            "/api/admin/accounts/{id}/api-keys/{keyId}",
            delete(revoke_api_key),
        )
}

fn account_error(err: &AccountError) -> Response {
    error_json(err.status_code(), &err.to_string())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BootstrapBody {
    username: String,
    password: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

/// Recovery-code sessions may only reset a locked-out admin's password; creating, editing, or
/// deleting accounts and minting/revoking API keys require a real dashboard admin sign-in.
fn refuse_recovery_caller(caller: Option<&AdminCaller>) -> Option<Response> {
    if caller.is_some_and(|c| c.kind == crate::services::admin::AdminCallerKind::Recovery) {
        return Some(error_json(
            StatusCode::FORBIDDEN,
            "Sign in with your admin account to manage accounts or API keys.",
        ));
    }
    None
}

/// `POST /api/admin/accounts/bootstrap`: creates the initial owner account when zero users exist,
/// opening a dashboard session cookie for the new owner. Strictly gated on `ServerMode::Octo` and
/// refuses with `409 Conflict` once any user exists.
async fn bootstrap(
    State(state): State<AppState>,
    scheme: Option<Extension<RequestScheme>>,
    body: Bytes,
) -> Response {
    if state.settings.current().server.mode != ServerMode::Octo {
        return error_json(
            StatusCode::FORBIDDEN,
            "Owner account bootstrap is only available in Octo server mode.",
        );
    }
    let req: BootstrapBody = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "Send JSON with username and password fields.",
            );
        }
    };
    match state
        .accounts
        .bootstrap_owner(
            &req.username,
            &req.password,
            req.display_name.as_deref(),
            req.email.as_deref(),
        )
        .await
    {
        Ok(user) => {
            info!("Bootstrapped initial Octo owner account {}", user.username);
            let token = state.browse_sessions.create(&user.username);
            let mut res = ok(&json!({ "ok": true, "user": user }));
            res.headers_mut().append(
                header::SET_COOKIE,
                browse_cookie(&token, is_https(scheme.as_deref())),
            );
            res
        }
        Err(err) => account_error(&err),
    }
}

/// `GET /api/admin/accounts`: lists all accounts along with current `serverMode` and
/// `needsBootstrap` status. Never exposes sealed passwords.
async fn list_accounts(State(state): State<AppState>) -> Response {
    let mode = state.settings.current().server.mode;
    match state.accounts.list_users().await {
        Ok(users) => {
            let needs_bootstrap = mode == ServerMode::Octo && users.is_empty();
            ok(&json!({
                "serverMode": mode.as_str(),
                "needsBootstrap": needs_bootstrap,
                "users": users,
                "familyUserIds": libraries::family_user_ids(&state),
            }))
        }
        Err(err) => account_error(&err),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateAccountBody {
    username: String,
    password: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    is_admin: bool,
    #[serde(default)]
    roles: Option<UserRoles>,
    #[serde(default)]
    library_ids: Option<Vec<i64>>,
}

/// `POST /api/admin/accounts`: creates a new Octo account.
async fn create_account(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    if let Some(refused) = refuse_recovery_caller(caller.as_ref().map(|Extension(c)| c)) {
        return refused;
    }
    let req: CreateAccountBody = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "Send JSON with username and password fields.",
            );
        }
    };
    let library_ids = match req.library_ids {
        Some(ids) => match libraries::checked_library_ids(&state, None, req.is_admin, ids).await {
            Ok(ids) => ids,
            Err(refused) => return refused.reply(),
        },
        None => libraries::default_library_ids(&state).await,
    };
    let input = CreateUserInput {
        username: req.username,
        password: req.password,
        display_name: req.display_name,
        email: req.email,
        is_admin: req.is_admin,
        roles: req.roles.unwrap_or_default(),
        library_ids,
    };
    match state.accounts.create_user(input).await {
        Ok(user) => {
            info!(
                "{} created Octo account {} (admin={})",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
                user.username,
                user.is_admin
            );
            ok(&json!({ "user": user }))
        }
        Err(err) => account_error(&err),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct UpdateAccountBody {
    display_name: Option<String>,
    email: Option<String>,
    is_admin: Option<bool>,
    disabled: Option<bool>,
    roles: Option<UserRoles>,
    library_ids: Option<Vec<i64>>,
}

/// `PUT /api/admin/accounts/{id}`: updates profile, admin status, disabled state, roles, and
/// library assignments. Enforces last-active-admin protection and revokes dashboard sessions
/// immediately on demotion or disable.
async fn update_account(
    State(state): State<AppState>,
    Path(id): Path<String>,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    if let Some(refused) = refuse_recovery_caller(caller.as_ref().map(|Extension(c)| c)) {
        return refused;
    }
    let req: UpdateAccountBody = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => return error_json(StatusCode::BAD_REQUEST, "Invalid JSON account update payload."),
    };
    let library_ids = match req.library_ids {
        Some(ids) => {
            let existing = match state.accounts.get_user_by_id(&id).await {
                Ok(Some(user)) => user,
                Ok(None) => return account_error(&AccountError::NotFound),
                Err(err) => return account_error(&err),
            };
            let is_admin = req.is_admin.unwrap_or(existing.is_admin);
            match libraries::checked_library_ids(&state, Some(&existing), is_admin, ids).await {
                Ok(ids) => Some(ids),
                Err(refused) => return refused.reply(),
            }
        }
        None => None,
    };
    let input = UpdateUserInput {
        display_name: req.display_name,
        email: req.email,
        is_admin: req.is_admin,
        disabled: req.disabled,
        password: None,
        roles: req.roles,
        library_ids,
    };
    match state.accounts.update_user_by_id(&id, input).await {
        Ok(outcome) => {
            if outcome.revoke_sessions {
                state.browse_sessions.revoke_user(&outcome.summary.username);
                state.connect.revoke_user(&outcome.summary.username);
            }
            info!(
                "{} updated Octo account {} (admin={}, disabled={})",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
                outcome.summary.username,
                outcome.summary.is_admin,
                outcome.summary.disabled
            );
            ok(&json!({ "user": outcome.summary }))
        }
        Err(err) => account_error(&err),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResetPasswordBody {
    password: String,
}

/// `POST /api/admin/accounts/{id}/password`: sets a new password for the account (allowed for
/// both Dashboard admin and Recovery sessions), bumps `password_epoch`, and revokes dashboard
/// sessions immediately.
async fn reset_password(
    State(state): State<AppState>,
    Path(id): Path<String>,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    let req: ResetPasswordBody = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return error_json(StatusCode::BAD_REQUEST, r#"Send JSON with a "password" field."#);
        }
    };
    match state.accounts.reset_password_by_id(&id, &req.password).await {
        Ok(username) => {
            state.browse_sessions.revoke_user(&username);
            state.connect.revoke_user(&username);
            info!(
                "{} reset password for Octo account {username}",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c))
            );
            ok(&json!({ "ok": true }))
        }
        Err(err) => account_error(&err),
    }
}

/// `DELETE /api/admin/accounts/{id}`: deletes an account (refusing to delete the last active
/// administrator) and revokes its dashboard sessions.
async fn delete_account(
    State(state): State<AppState>,
    Path(id): Path<String>,
    caller: Option<Extension<AdminCaller>>,
) -> Response {
    if let Some(refused) = refuse_recovery_caller(caller.as_ref().map(|Extension(c)| c)) {
        return refused;
    }
    match state.accounts.delete_user_by_id(&id).await {
        Ok(username) => {
            state.browse_sessions.revoke_user(&username);
            state.connect.revoke_user(&username);
            let _ = state.user_data.purge_user(&username).await;
            state.imports.forget_person(&username).await;
            state.family.forget_stopped_removal(&username);
            info!(
                "{} deleted Octo account {username}",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c))
            );
            ok(&json!({ "ok": true }))
        }
        Err(err) => account_error(&err),
    }
}

/// `GET /api/admin/accounts/{id}/api-keys`: lists API key metadata for an account.
async fn list_api_keys(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.accounts.list_api_keys(&id).await {
        Ok(keys) => ok(&json!({ "apiKeys": keys })),
        Err(err) => account_error(&err),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateApiKeyBody {
    label: String,
}

/// `POST /api/admin/accounts/{id}/api-keys`: mints a new API key, returning `rawKey` once.
async fn create_api_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    if let Some(refused) = refuse_recovery_caller(caller.as_ref().map(|Extension(c)| c)) {
        return refused;
    }
    let req: CreateApiKeyBody = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return error_json(StatusCode::BAD_REQUEST, r#"Send JSON with a "label" field."#);
        }
    };
    match state.accounts.create_api_key(&id, &req.label).await {
        Ok(created) => {
            info!(
                "{} created API key {} ({}) for account {id}",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
                created.id,
                created.key_prefix
            );
            ok(&json!({ "apiKey": created }))
        }
        Err(err) => account_error(&err),
    }
}

/// `DELETE /api/admin/accounts/{id}/api-keys/{keyId}`: revokes an API key immediately.
async fn revoke_api_key(
    State(state): State<AppState>,
    Path((id, key_id)): Path<(String, String)>,
    caller: Option<Extension<AdminCaller>>,
) -> Response {
    if let Some(refused) = refuse_recovery_caller(caller.as_ref().map(|Extension(c)| c)) {
        return refused;
    }
    match state.accounts.revoke_api_key(&id, &key_id).await {
        Ok(()) => {
            state.connect.revoke_api_key(&key_id);
            info!(
                "{} revoked API key {key_id} for account {id}",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c))
            );
            ok(&json!({ "ok": true }))
        }
        Err(err) => account_error(&err),
    }
}
