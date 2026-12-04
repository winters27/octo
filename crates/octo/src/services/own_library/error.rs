//! What the own library's operations answer when they cannot do their work.

/// The status line, and the answer to an ingest, while the music folder is not proven.
pub const NOT_MOUNTED_LINE: &str = "music folder not mounted or empty";

#[derive(Debug, thiserror::Error)]
pub enum LibraryError {
    /// The root is unproven or its breaker is open.
    #[error("{}", NOT_MOUNTED_LINE)]
    NotMounted,
    #[error("Octo's own library is off")]
    Off,
    #[error("the library store is held by {holder}")]
    StoreHeld { holder: String },
    #[error("the library store could not be written ({code})")]
    WriteFailed { code: String },
    #[error("the library store is damaged")]
    Corrupt,
    #[error("another Octo ({host}) took over the library store")]
    Fenced { host: String },
    /// The row is gone or changed since the caller read it.
    #[error("the row changed since it was read")]
    Changed,
    #[error("no free id after the most draws allowed")]
    NoFreeId,
    #[error("the id {id} is live on another row")]
    IdLiveElsewhere { id: String },
    #[error("the stored value {key} does not read: {reason}")]
    Stored { key: String, reason: String },
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
}
