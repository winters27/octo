//! Errors returned by Octo's `userdata.db` user-state subsystem.

use axum::http::StatusCode;
use octo_store::StoreError;
use thiserror::Error;

/// Failures from user-data persistence, validation, and authorization checks.
#[derive(Debug, Error)]
pub enum UserDataError {
    #[error("Item not found.")]
    NotFound,

    #[error("User is not authorized for the given operation.")]
    Forbidden,

    #[error("{0}")]
    InvalidInput(String),

    #[error("Smart playlists are generated dynamically and cannot have tracks edited manually.")]
    SmartPlaylistImmutable,

    #[error("User data store error: {0}")]
    Store(String),

    #[error("User data I/O error: {0}")]
    Io(String),
}

impl UserDataError {
    /// HTTP status code for Admin REST endpoints.
    pub fn status_code(&self) -> StatusCode {
        match self {
            UserDataError::InvalidInput(_) | UserDataError::SmartPlaylistImmutable => StatusCode::BAD_REQUEST,
            UserDataError::Forbidden => StatusCode::FORBIDDEN,
            UserDataError::NotFound => StatusCode::NOT_FOUND,
            UserDataError::Store(_) | UserDataError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Subsonic error code for Subsonic/OpenSubsonic endpoints.
    pub fn subsonic_code(&self) -> i32 {
        match self {
            UserDataError::InvalidInput(_) => 10,
            UserDataError::Forbidden => 50,
            UserDataError::NotFound => 70,
            UserDataError::SmartPlaylistImmutable | UserDataError::Store(_) | UserDataError::Io(_) => 0,
        }
    }
}

impl From<StoreError> for UserDataError {
    fn from(err: StoreError) -> Self {
        UserDataError::Store(err.to_string())
    }
}

impl From<std::io::Error> for UserDataError {
    fn from(err: std::io::Error) -> Self {
        UserDataError::Io(err.to_string())
    }
}
