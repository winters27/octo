//! Needs attention: one list of what in the library wants a person's look, each item with the
//! fixes that apply to it. The list is worked out on demand from the library database and the
//! checks that already ran; only the "This is fine" marks are stored (`attention_dismissed`).

pub mod app_host;
pub mod host;
pub mod hub;
pub mod sql;

use std::borrow::Cow;
use std::hash::{DefaultHasher, Hash, Hasher};

use serde::Serialize;

/// Every kind, in the order the list shows them.
pub const KINDS: [&str; 16] = [
    "missing",
    "unreadable",
    "no-cover",
    "missing-tags",
    "no-length",
    "tag-mismatch",
    "versions",
    "duplicates",
    "split-album",
    "no-lyrics",
    "better-copy",
    "held",
    "failed-download",
    "not-found-import",
    "interrupted-edit",
    "old-trash",
];

/// The Trash chip, beside the kinds.
pub const TRASH: &str = "trash";
/// Items kept per kind; the count past it stays exact.
pub const KIND_CAP: usize = 5_000;
pub const PAGE_DEFAULT: usize = 100;
pub const PAGE_MAX: usize = 500;
/// Trash removed longer ago than this is named in the list. Nothing in the trash is deleted on
/// its own.
pub const OLD_TRASH_DAYS: i64 = 30;
/// Songs one Find lyrics ask looks up.
pub const LYRICS_BATCH: usize = 50;
pub const DAY_MS: i64 = 86_400_000;

pub fn kind_index(kind: &str) -> Option<usize> {
    KINDS.iter().position(|known| *known == kind)
}

/// The kind a link or the player names: its id, or `covers` and `lyrics` for short.
pub fn canonical_kind(name: &str) -> Option<&'static str> {
    let name = match name {
        "covers" => "no-cover",
        "lyrics" => "no-lyrics",
        other => other,
    };
    KINDS.iter().copied().find(|known| *known == name)
}

/// The fixes and actions `attentionAction` takes.
pub mod fix_ids {
    pub const LOOK_FOR_IT: &str = "lookForIt";
    pub const REMOVE: &str = "remove";
    pub const TRY_AGAIN: &str = "tryAgain";
    pub const FIND_REPLACEMENT: &str = "findReplacement";
    pub const TRASH: &str = "trash";
    pub const FIND_COVER: &str = "findCover";
    pub const LOOK_UP: &str = "lookUp";
    pub const EDIT: &str = "edit";
    pub const READ_AGAIN: &str = "readAgain";
    pub const KEEP_THIS: &str = "keepThis";
    pub const KEEP_BOTH: &str = "keepBoth";
    pub const JOIN: &str = "join";
    pub const FIND_LYRICS: &str = "findLyrics";
    pub const GET_BETTER: &str = "getBetter";
    pub const CANCEL: &str = "cancel";
    pub const CHECK_NOW: &str = "checkNow";
    pub const RETRY: &str = "retry";
    pub const FIND_ANOTHER: &str = "findAnother";
    pub const FINISH: &str = "finish";
    pub const PUT_BACK: &str = "putBack";
    pub const KEEP: &str = "keep";
    pub const OPEN_TRASH: &str = "openTrash";
    pub const DISMISS: &str = "dismiss";
    pub const UNDISMISS: &str = "undismiss";
    pub const RESTORE: &str = "restore";
    pub const ALLOW_DOWNLOADS: &str = "allowDownloads";
    pub const EMPTY: &str = "empty";
}

/// The `octoCode` of each refusal.
pub mod octo_codes {
    pub const CHANGED: &str = "attention_changed";
    pub const BAD_PARAM: &str = "bad_param";
    pub const NOT_OCTO: &str = "not_octo";
    pub const NOT_ADMIN: &str = "not_admin";
    pub const NOT_READY: &str = "not_ready";
    pub const FAILED: &str = "attention_failed";
}

/// What the list and its fixes say.
pub mod words {
    pub const CHANGED: &str = "This changed. Refresh to see it now.";
    pub const UNKNOWN_KIND: &str = "Unknown kind.";
    pub const NOT_HERE: &str = "That fix doesn't apply here.";
    pub const NOT_READY: &str = "That isn't ready on this server yet.";
    pub const NOT_OPEN: &str = "Octo's library is not open yet.";
    pub const BAD_CURSOR: &str = "That page marker isn't one Octo gave out. Refresh the list.";
    pub const TRY_AGAIN: &str = "Something went wrong. Try again.";
    pub const LYRICS_BUSY: &str = "Octo is already looking for lyrics.";
    pub const NOT_KEPT: &str = "That song is not kept from downloading.";
    pub const TRASH_EMPTY: &str = "The trash is empty.";
    pub const STILL_THERE: &str = "Octo read it again, and it still has this problem.";
    pub const TOO_MANY: &str = "Send at most 50 songs at once.";
    pub const NOT_ALL_DELETED: &str = "Octo couldn't delete everything in the trash. Try again.";
    pub const UNREADABLE_WHY: &str = "Octo couldn't read this file.";

    pub const MARKED_FINE: &str = "Marked as fine.";
    pub const KEPT_BOTH: &str = "Kept as they are.";
    pub const BACK_ON_LIST: &str = "Back on the list.";
    pub const LOOKING_THERE: &str = "Octo is looking in that folder now.";
    pub const REMOVED: &str = "Removed from the library.";
    pub const READ_DONE: &str = "Read again.";
    pub const LOOKING_BETTER: &str = "Looking for a better copy.";
    pub const CANCELLED: &str = "Cancelled.";
    pub const KEPT: &str = "Kept as it is.";
    pub const CHECKING: &str = "Checking the folders now.";
    pub const PUT_BACK: &str = "Put back.";
    pub const ALLOWED: &str = "Downloads of that song are allowed again.";
    pub const MOVING_TO_TRASH: &str = "Moving it to the library's trash.";
    pub const KEEPING_ONE: &str = "Keeping that copy. The others go to the library's trash.";
    pub const JOINING: &str = "Joining the album.";

    pub const FINE_DOES: &str = "Hides it from this list. Nothing in the library changes.";
    pub const LOOK_FOR_IT_DOES: &str =
        "Checks that folder again now, in case the file is back or was renamed there.";
    pub const REMOVE_DOES: &str =
        "Takes the song out of the library for good, with its stars, plays and playlist places.";
    pub const REMOVE_BODY: &str = "Its stars, plays and playlist places go with it. The file is \
        already gone, so there's nothing to put back.";
    pub const TRY_AGAIN_DOES: &str = "Reads the file again now.";
    pub const FIND_REPLACEMENT_DOES: &str = "Looks for another copy of this song to put in its place.";
    pub const TRASH_DOES: &str = "Moves the file to the library's trash. You can put it back from Trash.";
    pub const FIND_COVER_DOES: &str =
        "Opens the album's cover, where you can search for one or choose an image.";
    pub const LOOK_UP_DOES: &str = "Finds this song on MusicBrainz so you can fill in its tags.";
    pub const EDIT_DOES: &str = "Opens this song's tags so you can fix them yourself.";
    pub const READ_AGAIN_DOES: &str = "Reads the file again now, in case it was still being copied.";
    pub const KEEP_VERSION_DOES: &str = "Keeps this recording as it is and stops flagging it.";
    pub const KEEP_COPY_DOES: &str = "Keeps this copy and moves the others to the library's trash. \
        Stars, plays and playlist places move to the kept copy.";
    pub const KEEP_BOTH_COPIES_DOES: &str =
        "Keeps every copy and stops flagging them. A new copy brings them back.";
    pub const KEEP_BOTH_VERSIONS_DOES: &str =
        "Keeps this song and the recording it really is, both as they are, and stops flagging them.";
    pub const FIND_LYRICS_DOES: &str =
        "Looks for lyrics for the songs in this list, 50 at a time. You can stop it.";
    pub const GET_BETTER_DOES: &str = "Looks again for a better copy of this song.";
    pub const CANCEL_DOES: &str = "Stops looking for a better copy of this song.";
    pub const CHECK_NOW_DOES: &str = "Checks every folder now instead of waiting.";
    pub const RETRY_DOES: &str = "Tries the same download again.";
    pub const SEARCH_AGAIN_DOES: &str =
        "Octo looks again. It may find the same copy if nothing better is out there.";
    pub const OPEN_TRASH_DOES: &str = "Opens the trash, where you can put songs back or empty it.";
    pub const FINISH_DOES: &str = "Finishes the songs this change had not reached.";
    pub const PUT_BACK_RUN_DOES: &str = "Puts back the songs this change already changed.";
    pub const KEEP_RUN_DOES: &str = "Keeps what already changed and stops here. You can still undo it.";

    pub const UNKNOWN_ALBUM: &str = "Unknown album";
    pub const NO_COVER_WHY: &str = "No song on this album has a picture, and its folder has no image.";
    pub const NO_LENGTH_WHY: &str =
        "Octo read no length from this file, so apps can't show how far along it is.";
    pub const NO_LYRICS_WHY: &str = "No lyrics in the file and no lyrics file beside it.";
    pub const HELD_TITLE: &str = "Songs waiting for a folder check";
    pub const HELD_WHY: &str = "These songs look gone. Octo waits for its next full folder check \
        before it calls them missing.";
    pub const DUPLICATES_WHY: &str = "These files are the same recording.";
    pub const VERSION_WHY: &str = "This recording may not be the version its tags name.";
    pub const INTERRUPTED_WHY: &str = "Octo stopped before this change finished.";
    pub const CHANGED_OUTSIDE: &str = "Changed outside Octo during an edit";
    pub const OLD_TRASH_WHY: &str =
        "Nothing in the trash is deleted on its own. Put songs back, or empty the trash, from Trash.";
}

/// Why an ask was refused: the Subsonic code, the `octoCode` and the words to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: u32,
    pub octo_code: &'static str,
    pub words: String,
}

impl Refusal {
    /// The item was not there, or no longer matched what the person saw.
    pub fn changed() -> Refusal {
        Refusal {
            code: 70,
            octo_code: octo_codes::CHANGED,
            words: words::CHANGED.to_string(),
        }
    }

    pub fn bad(words: impl Into<String>) -> Refusal {
        Refusal {
            code: 10,
            octo_code: octo_codes::BAD_PARAM,
            words: words.into(),
        }
    }

    /// A fix that ran and did not work, with its own words.
    pub fn failed(words: impl Into<String>) -> Refusal {
        Refusal {
            code: 0,
            octo_code: octo_codes::FAILED,
            words: words.into(),
        }
    }

    pub fn not_ready() -> Refusal {
        Refusal {
            code: 0,
            octo_code: octo_codes::NOT_READY,
            words: words::NOT_READY.to_string(),
        }
    }
}

/// The question a fix asks before it runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ask {
    pub title: String,
    pub body: String,
    pub go: String,
}

/// One fix of one item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Fix {
    pub id: &'static str,
    pub label: &'static str,
    /// What the fix does, in one line; the list shows it before the fix runs.
    pub does: Cow<'static, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask: Option<Ask>,
    /// Set when the player does this fix itself: `edit`, `lookup` and `cover` open the
    /// inspector there; `finish`, `putBack` and `keep` call the Manage run actions; `lyrics`
    /// runs Find lyrics a batch at a time; `trash` opens the trash.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<&'static str>,
}

impl Fix {
    pub fn new(id: &'static str, label: &'static str, does: impl Into<Cow<'static, str>>) -> Fix {
        Fix {
            id,
            label,
            does: does.into(),
            ask: None,
            client: None,
        }
    }

    pub fn on_client(
        id: &'static str,
        label: &'static str,
        does: impl Into<Cow<'static, str>>,
        client: &'static str,
    ) -> Fix {
        Fix {
            client: Some(client),
            ..Fix::new(id, label, does)
        }
    }

    pub fn asking(mut self, ask: Ask) -> Fix {
        self.ask = Some(ask);
        self
    }

    /// "This is fine", the last fix of every item but duplicates and versions.
    pub fn fine() -> Fix {
        Fix::new(fix_ids::DISMISS, "This is fine", words::FINE_DOES)
    }

    /// "Keep both" ("Keep all" past two), the last fix of duplicates and versions: a mark keyed
    /// by the pair.
    pub fn keep_both(label: &'static str, does: &'static str) -> Fix {
        Fix::new(fix_ids::KEEP_BOTH, label, does)
    }
}

/// One copy of a duplicated song.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyRow {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub path: String,
    pub suffix: String,
    pub bit_rate: i32,
    /// The copy the health check rates best.
    pub best: bool,
}

/// What a server fix works on; never sent to the player.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Target {
    #[default]
    None,
    Song {
        lib: i64,
        id: String,
        rel: Vec<u8>,
    },
    Version {
        id: String,
    },
    Duplicates {
        ids: Vec<String>,
    },
    Join {
        lead: String,
        moving: Vec<String>,
    },
    Upgrade {
        id: String,
    },
    Held,
    Failure {
        user: String,
        key: String,
    },
}

/// One thing in the list.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub kind: &'static str,
    pub key: String,
    /// Moves when anything shown or acted on changes; a fix must name the check it saw.
    pub check: String,
    pub title: String,
    pub detail: String,
    pub why: String,
    pub song_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// When it happened, in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub copies: Vec<CopyRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    pub fixes: Vec<Fix>,
    #[serde(skip)]
    pub target: Target,
    /// A duplicate group's song ids, kept with its mark.
    #[serde(skip)]
    pub members: Vec<String>,
    /// What the source last said of it (a time, a state); part of the check.
    #[serde(skip)]
    pub state: String,
}

impl Item {
    pub fn new(kind: &'static str, key: String) -> Item {
        Item {
            kind,
            key,
            ..Item::default()
        }
    }

    /// The item with its check worked out from everything it shows and acts on.
    pub fn seal(mut self) -> Item {
        let mut hasher = DefaultHasher::new();
        (
            self.kind,
            &self.key,
            &self.title,
            &self.detail,
            &self.why,
            &self.song_ids,
            &self.album_id,
            &self.run_id,
            &self.state,
            &self.members,
            &self.notes,
        )
            .hash(&mut hasher);
        for fix in &self.fixes {
            (fix.id, &fix.does).hash(&mut hasher);
        }
        for copy in &self.copies {
            (&copy.id, &copy.path, copy.best).hash(&mut hasher);
        }
        self.check = format!("{:016x}", hasher.finish());
        self
    }
}

/// One "This is fine" mark.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dismissal {
    pub kind: String,
    pub key: String,
    /// A duplicate group's song ids, sorted and comma-joined.
    pub members: Option<String>,
    pub by: String,
    pub at: i64,
}

/// Whether a `size:ticks` stamp (ticks of 100 ns since year 1, as the identity sweep writes it)
/// names a file of `size` bytes last written in the same whole second as `mtime_ns`.
pub fn stamp_matches(stamp: &str, size: i64, mtime_ns: i64) -> bool {
    const UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;
    let Some((stamp_size, ticks)) = stamp.split_once(':') else {
        return false;
    };
    let (Ok(stamp_size), Ok(ticks)) = (stamp_size.parse::<i64>(), ticks.parse::<i64>()) else {
        return false;
    };
    stamp_size == size
        && (ticks - UNIX_EPOCH_TICKS).div_euclid(10_000_000) == mtime_ns.div_euclid(1_000_000_000)
}

/// The non-blank parts joined with a middle dot.
pub fn meta_line(first: &str, second: &str) -> String {
    [first.trim(), second.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// "1 song", "1,204 songs".
pub fn plural(n: usize, one: &str, many: &str) -> String {
    let digits = n.to_string();
    let mut grouped = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    format!("{grouped} {}", if n == 1 { one } else { many })
}
