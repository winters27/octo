//! Error types for Octo's backup, snapshot, and restore service.

use axum::http::StatusCode;
use thiserror::Error;

/// Plain-language errors returned by backup, snapshot, and restore operations.
#[derive(Debug, Error)]
pub enum BackupError {
    #[error("{0}")]
    InvalidPassphrase(String),

    #[error("This file is not an Octo backup.")]
    NotBackup,

    #[error("This backup uses a newer Octo backup format (version {0}) that this server cannot read.")]
    UnsupportedVersion(u16),

    #[error("The backup header is damaged or uses unsupported encryption parameters: {0}")]
    CorruptHeader(String),

    #[error("Could not unlock backup. Check the passphrase and make sure the file is not damaged.")]
    WrongPassphraseOrCorrupt,

    #[error("The backup archive is damaged or invalid: {0}")]
    InvalidArchive(String),

    #[error("A database inside the backup failed integrity checks: {0}")]
    DatabaseCorrupt(String),

    #[error("This backup would be too large to restore: {0}.")]
    TooLarge(String),

    #[error("Another backup or restore operation is already running. Try again in a moment.")]
    Busy,

    #[error("Could not snapshot database: {0}")]
    Store(String),

    #[error("Backup storage error: {0}")]
    Io(String),
}

impl BackupError {
    pub fn status_code(&self) -> StatusCode {
        match self {
            BackupError::InvalidPassphrase(_)
            | BackupError::NotBackup
            | BackupError::UnsupportedVersion(_)
            | BackupError::CorruptHeader(_)
            | BackupError::WrongPassphraseOrCorrupt
            | BackupError::InvalidArchive(_)
            | BackupError::DatabaseCorrupt(_) => StatusCode::BAD_REQUEST,
            BackupError::Busy => StatusCode::CONFLICT,
            BackupError::Store(_) | BackupError::Io(_) | BackupError::TooLarge(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }
}

impl From<std::io::Error> for BackupError {
    fn from(err: std::io::Error) -> Self {
        BackupError::Io(err.to_string())
    }
}
