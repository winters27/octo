//! Authentication engine for Octo's independent accounts.
//!
//! Supports all four Subsonic / OpenSubsonic auth mechanisms in-process directly against
//! `accounts.db` and `accounts.key` (zero stale cache):
//! 1. `u` + `p` (plain password or `enc:<hex>` UTF-8)
//! 2. `u` + `t` + `s` (`t == md5(password + s)` lowercase hex)
//! 3. `apiKey` (SHA-256 lookup against active non-revoked keys; refuses `apiKey` + `u` with error 43)
//! 4. `jwt` query parameter or `Authorization: Bearer <token>` (HS256 signed by `accounts.key`,
//!    with live `password_epoch` and `!disabled` verification)

use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::store::{UserRecord, UserRoles};

/// In-process authenticated caller stored in request extensions only.
///
/// Never constructed from wire HTTP headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    User(AuthUser),
    System,
}

impl Principal {
    pub fn is_admin(&self) -> bool {
        match self {
            Principal::User(u) => u.is_admin,
            Principal::System => true,
        }
    }

    pub fn username(&self) -> Option<&str> {
        match self {
            Principal::User(u) => Some(&u.username),
            Principal::System => None,
        }
    }

    pub fn as_user(&self) -> Option<&AuthUser> {
        match self {
            Principal::User(u) => Some(u),
            Principal::System => None,
        }
    }
}

/// Authenticated Octo account snapshot returned by verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthUser {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub email: String,
    pub is_admin: bool,
    pub roles: UserRoles,
    pub library_ids: Vec<i64>,
    /// The API key the request signed in with, when it used one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_id: Option<String>,
}

impl From<&UserRecord> for AuthUser {
    fn from(rec: &UserRecord) -> Self {
        Self {
            id: rec.id.clone(),
            username: rec.username.clone(),
            display_name: rec.display_name.clone(),
            email: rec.email.clone(),
            is_admin: rec.is_admin,
            roles: rec.roles.clone(),
            library_ids: rec.library_ids.clone(),
            api_key_id: None,
        }
    }
}

/// Outcome of verifying Subsonic/OpenSubsonic or password credentials against `AccountService`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountAuthOutcome {
    Accepted(AuthUser),
    MissingCredentials,
    InvalidCredentials,
    /// OpenSubsonic error 43 (for example `apiKey` combined with `u`).
    MultipleAuthMechanisms,
    Disabled,
    RateLimited(Duration),
}

/// Decodes a Subsonic `p` parameter: plain text, or `enc:<hex>` decoded as UTF-8.
/// Returns `None` if the value starts with `enc:` but is not valid hex or valid UTF-8.
pub fn decode_subsonic_password(raw: &str) -> Option<String> {
    if let Some(hex_part) = raw.strip_prefix("enc:") {
        let bytes = hex::decode(hex_part).ok()?;
        String::from_utf8(bytes).ok()
    } else {
        Some(raw.to_string())
    }
}

/// Extracts a `Bearer <token>` header value (case-insensitive scheme), if present and non-empty.
pub fn extract_bearer_header(headers: &axum::http::HeaderMap) -> Option<String> {
    for name in ["authorization", "x-nd-authorization"] {
        if let Some(value) = headers.get(name).and_then(|v| v.to_str().ok())
            && let Some(token) = crate::services::family::web_session::bearer(value)
        {
            return Some(token.to_string());
        }
    }
    None
}
