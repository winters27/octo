//! Errors returned by the independent Octo accounts subsystem.

use axum::http::StatusCode;
use octo_store::StoreError;
use thiserror::Error;

/// Failures from account creation, updates, bootstrap, key management, and storage.
#[derive(Debug, Error)]
pub enum AccountError {
    #[error("An owner account has already been created.")]
    AlreadyBootstrapped,

    #[error("{0}")]
    InvalidUsername(String),

    #[error("{0}")]
    InvalidPassword(String),

    #[error("{0}")]
    InvalidInput(String),

    #[error("Username \"{0}\" is already taken.")]
    UsernameTaken(String),

    #[error("Account not found.")]
    NotFound,

    #[error("API key not found.")]
    ApiKeyNotFound,

    #[error("{0}")]
    LastAdmin(String),

    #[error("Accounts encryption key is unavailable or unreadable; refusing to overwrite it.")]
    VaultUnavailable,

    #[error("Accounts store error: {0}")]
    Store(String),

    #[error("Accounts I/O error: {0}")]
    Io(String),
}

impl AccountError {
    /// HTTP status code for Admin REST endpoints.
    pub fn status_code(&self) -> StatusCode {
        match self {
            AccountError::InvalidUsername(_)
            | AccountError::InvalidPassword(_)
            | AccountError::InvalidInput(_) => StatusCode::BAD_REQUEST,
            AccountError::AlreadyBootstrapped
            | AccountError::UsernameTaken(_)
            | AccountError::LastAdmin(_) => StatusCode::CONFLICT,
            AccountError::NotFound | AccountError::ApiKeyNotFound => StatusCode::NOT_FOUND,
            AccountError::VaultUnavailable | AccountError::Store(_) | AccountError::Io(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }

    /// Subsonic error code for Subsonic user management endpoints.
    pub fn subsonic_code(&self) -> i32 {
        match self {
            AccountError::InvalidUsername(_)
            | AccountError::InvalidPassword(_)
            | AccountError::InvalidInput(_)
            | AccountError::UsernameTaken(_)
            | AccountError::AlreadyBootstrapped
            | AccountError::VaultUnavailable
            | AccountError::Store(_)
            | AccountError::Io(_) => 0,
            AccountError::LastAdmin(_) => 50,
            AccountError::NotFound | AccountError::ApiKeyNotFound => 70,
        }
    }
}

impl From<StoreError> for AccountError {
    fn from(err: StoreError) -> Self {
        AccountError::Store(err.to_string())
    }
}

impl From<std::io::Error> for AccountError {
    fn from(err: std::io::Error) -> Self {
        AccountError::Io(err.to_string())
    }
}
