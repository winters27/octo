//! What a Manage action answers when it cannot do what was asked: a Subsonic code, words a person
//! reads, and an `octoCode` the player acts on (with `octoPart` for a missing staged part).

use std::fmt;

use octo_store::StoreError;
use tracing::warn;

use super::paging::ListError;
use super::rules::RuleError;
use crate::services::user_data::UserDataError;

/// The `octoCode` values. The player decides on these, never on the words.
pub mod octo_code {
    pub const NOT_OCTO: &str = "not_octo";
    pub const NOT_OPEN: &str = "not_open";
    pub const NOT_ADMIN: &str = "not_admin";
    pub const NOT_OWNER: &str = "not_owner";
    pub const MISSING_PARAM: &str = "missing_param";
    pub const BAD_PARAM: &str = "bad_param";
    pub const RULES_INVALID: &str = "rules_invalid";
    pub const TOO_LARGE: &str = "too_large";
    pub const STAGE_TWICE: &str = "stage_twice";
    pub const STAGE_STARTED: &str = "stage_started";
    pub const STAGE_OPEN_LIMIT: &str = "stage_open_limit";
    pub const STAGE_BUSY: &str = "stage_busy";
    pub const STAGE_OWNER: &str = "stage_owner";
    pub const STAGE_EXPIRED: &str = "stage_expired";
    pub const STAGE_PART_MISSING: &str = "stage_part_missing";
    pub const RUN_BUSY: &str = "run_busy";
    pub const RUN_NOT_FOUND: &str = "run_not_found";
    pub const NOT_FOUND: &str = "not_found";
    pub const SMART_PLAYLIST: &str = "smart_playlist";
    pub const READ_ONLY: &str = "read_only";
    pub const NOT_EDITABLE: &str = "not_editable";
    pub const SET_INVALID: &str = "set_invalid";
    pub const PICTURE_TYPE: &str = "picture_type";
    pub const PICTURE_SIZE: &str = "picture_size";
    pub const PICTURE_PIXELS: &str = "picture_pixels";
    pub const PICTURE_BOTH: &str = "picture_both";
    pub const CANDIDATE_GONE: &str = "candidate_gone";
    pub const SAVED_GONE: &str = "saved_gone";
    pub const LOOKUP_BUSY: &str = "lookup_busy";
    pub const STORE_ERROR: &str = "store_error";
}

/// The words of the Manage answers.
pub mod words {
    pub const NOT_OCTO: &str = "This needs Octo to run its own library";
    pub const NOT_OPEN: &str = "Octo's library is not open yet.";
    pub const NOT_ADMIN: &str = "Only an admin can change the library.";
    pub const NOT_AUTHORIZED: &str = "User is not authorized for the given operation";
    pub const MISSING: &str = "Required parameter is missing";
    pub const TOO_LARGE: &str = "Select fewer than 5,000 at once, or send the selection in parts.";
    pub const STAGE_TWICE: &str = "Send the selection once.";
    pub const STAGE_STARTED: &str = "That change was already started.";
    pub const STAGE_OPEN_LIMIT: &str = "Finish your other selection first.";
    pub const STAGE_BUSY: &str = "Octo is busy with other selections. Try again shortly.";
    pub const STAGE_OWNER: &str = "Only the person who selected these can start this change.";
    pub const STAGE_EXPIRED: &str = "That selection took too long and was dropped. Select again.";
    pub const RUN_BUSY: &str = "That change is still running. Try again when it ends.";
    pub const RUN_NOT_FOUND: &str = "That change was not found.";
    pub const SONG_NOT_FOUND: &str = "Song not found";
    pub const ALBUM_NOT_FOUND: &str = "Album not found";
    pub const ARTIST_NOT_FOUND: &str = "Artist not found";
    pub const PLAYLIST_NOT_FOUND: &str = "Playlist not found";
    pub const SMART_PLAYLIST: &str =
        "Smart playlists are generated dynamically and cannot have tracks edited manually.";
    /// A selection id that is not 16 to 64 letters, digits, `-` or `_`.
    pub const BAD_RUN_ID: &str = "A selection id is 16 to 64 letters, digits, - or _.";
    /// A part number outside the selection's parts.
    pub const BAD_PART: &str = "That part number doesn't fit the selection.";
    /// Change marks (`stamps`) that do not parse.
    pub const BAD_STAMPS: &str = "The selection's change marks can't be read. Select again.";
    /// A `kind` other than songs, albums or artists.
    pub const BAD_KIND: &str = "Choose songs, albums or artists.";
    /// A list cursor that no longer fits its list (the paging module's words).
    pub const BAD_CURSOR: &str = crate::services::manage::paging::BAD_CURSOR;
    /// The library store could not be read.
    pub const STORE_ERROR: &str = "Octo couldn't read its library right now. Try again shortly.";

    /// A parameter that must be a whole number in a range.
    pub fn bad_number(name: &str) -> String {
        format!("The {name} value must be a whole number in range.")
    }

    /// A parameter that must be true or false.
    pub fn bad_flag(name: &str) -> String {
        format!("The {name} value must be true or false.")
    }

    pub fn part_missing(part: u32, parts: u32) -> String {
        format!("Part {part} of {parts} didn't arrive. Send it again.")
    }
}

/// A refused Manage action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManageError {
    /// The Subsonic error code: 0, 10, 50 or 70.
    pub code: i32,
    pub message: String,
    pub octo_code: &'static str,
    /// The missing part's number, for `stage_part_missing`.
    pub octo_part: Option<u32>,
}

impl ManageError {
    pub fn new(code: i32, octo_code: &'static str, message: impl Into<String>) -> ManageError {
        ManageError {
            code,
            message: message.into(),
            octo_code,
            octo_part: None,
        }
    }

    pub fn part_missing(part: u32, parts: u32) -> ManageError {
        ManageError {
            octo_part: Some(part),
            ..ManageError::new(
                10,
                octo_code::STAGE_PART_MISSING,
                words::part_missing(part, parts),
            )
        }
    }

    /// A required parameter that was not sent.
    pub fn missing() -> ManageError {
        ManageError::new(10, octo_code::MISSING_PARAM, words::MISSING)
    }

    pub fn bad_param(message: impl Into<String>) -> ManageError {
        ManageError::new(10, octo_code::BAD_PARAM, message)
    }

    pub fn not_found(message: &str) -> ManageError {
        ManageError::new(70, octo_code::NOT_FOUND, message)
    }

    /// The caller may not act on someone else's playlist.
    pub fn not_owner() -> ManageError {
        ManageError::new(50, octo_code::NOT_OWNER, words::NOT_AUTHORIZED)
    }

    pub fn not_admin() -> ManageError {
        ManageError::new(50, octo_code::NOT_ADMIN, words::NOT_ADMIN)
    }

    /// A library read or write that failed; the detail goes to the log only.
    pub fn store(error: &StoreError) -> ManageError {
        warn!("manage: library store error: {error}");
        ManageError::new(0, octo_code::STORE_ERROR, words::STORE_ERROR)
    }

    pub fn user_data(error: UserDataError) -> ManageError {
        match error {
            UserDataError::NotFound => ManageError::not_found(words::PLAYLIST_NOT_FOUND),
            UserDataError::Forbidden => ManageError::not_owner(),
            UserDataError::InvalidInput(message) => ManageError::bad_param(message),
            UserDataError::SmartPlaylistImmutable => {
                ManageError::new(10, octo_code::SMART_PLAYLIST, words::SMART_PLAYLIST)
            }
            UserDataError::Store(detail) | UserDataError::Io(detail) => {
                warn!("manage: user data error: {detail}");
                ManageError::new(0, octo_code::STORE_ERROR, words::STORE_ERROR)
            }
        }
    }
}

impl From<RuleError> for ManageError {
    fn from(error: RuleError) -> ManageError {
        ManageError::new(10, octo_code::RULES_INVALID, error.message)
    }
}

impl From<StoreError> for ManageError {
    fn from(error: StoreError) -> ManageError {
        ManageError::store(&error)
    }
}

impl From<UserDataError> for ManageError {
    fn from(error: UserDataError) -> ManageError {
        ManageError::user_data(error)
    }
}

/// A list read that failed: rule words and a stale cursor reach the person, the rest is logged.
impl From<ListError> for ManageError {
    fn from(error: ListError) -> ManageError {
        match error {
            ListError::Rule(rule) => ManageError::from(rule),
            ListError::BadCursor => ManageError::bad_param(words::BAD_CURSOR),
            ListError::Store(store) => ManageError::store(&store),
            ListError::UserData(user_data) => ManageError::user_data(user_data),
        }
    }
}

impl fmt::Display for ManageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({}): {}", self.code, self.octo_code, self.message)
    }
}

impl std::error::Error for ManageError {}
