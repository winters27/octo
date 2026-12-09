//! What the Needs attention list reads and what its fixes do, as one seam: the running server
//! answers through `app_host::AppHost`, the tests through a fake over a real `library.db`.

use futures::future::BoxFuture;

use super::sql::LibraryFindings;
use super::{CopyRow, Dismissal, Refusal};
use crate::services::accounts::Principal;

/// What one read of Octo's library found.
#[derive(Clone, Debug, Default)]
pub enum LibraryRead {
    /// Octo's library is not open.
    #[default]
    NotOpen,
    /// The library is open, and reading it failed.
    Failed,
    Read(LibraryFindings),
}

/// Everything one snapshot is built from.
#[derive(Clone, Debug)]
pub struct Sources {
    pub library: LibraryRead,
    pub health: Option<HealthFindings>,
    pub tags: Vec<SweepSong>,
    pub versions: Vec<SweepSong>,
    pub upgrades: Vec<UpgradeRow>,
    /// Wanted's failures; a read that failed carries the refusal the list answers.
    pub failures: Result<Vec<FailureRow>, Refusal>,
    pub runs: Vec<InterruptedRun>,
    pub changed: Vec<ChangedFile>,
    pub trash: TrashList,
    /// When the sources were read, for the trash's age.
    pub now_ms: i64,
}

/// The health check's duplicate groups (best copy first) and the split albums one library holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HealthFindings {
    pub duplicates: Vec<Vec<CopyRow>>,
    pub splits: Vec<SplitRow>,
}

/// One split album and how joining it goes: every `moving` song takes the `lead` song's album.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SplitRow {
    pub title: String,
    pub artist: String,
    pub album_ids: Vec<String>,
    pub lead: String,
    pub moving: Vec<String>,
    /// What joining does, in one line.
    pub does: String,
}

/// One identity sweep finding, with the file stamp it was made against.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SweepSong {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub stamp: String,
    pub why: String,
    /// For a version finding, the recording the file really is, when known; empty otherwise.
    pub is_id: String,
}

/// One better-copy job: queued, waiting, working, failed or not found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpgradeRow {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub state: String,
    pub detail: Option<String>,
    /// What was checked: the source, AcoustID, what was tried.
    pub checks: Vec<String>,
    pub updated_ms: i64,
}

/// One failed download or import Wanted keeps.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FailureRow {
    pub user: String,
    pub key: String,
    /// An import song that was not found, rather than a download that failed.
    pub import: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub why: String,
    pub at_ms: i64,
}

/// A Manage run that stopped part way.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InterruptedRun {
    pub run_id: String,
    pub label: String,
    pub started_by: String,
    pub at_ms: i64,
    pub done: u64,
    pub total: u64,
}

/// A song a Manage run found changed by something else and left alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChangedFile {
    pub run_id: String,
    pub pk: i64,
    pub song_id: String,
    pub title: String,
    pub artist: String,
    pub at_ms: i64,
}

/// The library's trash: what Manage runs moved there, what the apps removed, and the Family
/// trash no other list names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrashList {
    pub run: Vec<RunTrashRow>,
    pub app: Vec<AppTrashRow>,
    pub pool: Vec<PoolTrashRow>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunTrashRow {
    /// The run item (`edit_file.pk`) Put back and Empty trash name.
    pub pk: i64,
    pub run_id: String,
    pub song_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub removed_by: String,
    pub removed_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppTrashRow {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub removed_by: String,
    pub removed_ms: i64,
    /// The download ledger key that keeps it from coming back.
    pub key: Option<String>,
    pub blocks_downloads: bool,
}

/// One file of the Family members' trash that the app removals do not list: a pool file no
/// member had any more, or an app removal whose history row aged out (L2's `app_trashed`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PoolTrashRow {
    /// Where the file waits; Put back and Empty trash name it.
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub removed_by: String,
    pub removed_ms: i64,
}

/// What one fix does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// A scoped pass over one folder.
    LookFor {
        lib: i64,
        dir: Vec<u8>,
    },
    /// The song leaves the library for good.
    Forget {
        lib: i64,
        id: String,
    },
    /// Reads the file again, then checks the song against `kind` once more.
    ReadAgain {
        lib: i64,
        rel: Vec<u8>,
        id: String,
        kind: &'static str,
    },
    Upgrade {
        id: String,
    },
    CancelUpgrade {
        id: String,
    },
    Trash {
        ids: Vec<String>,
    },
    KeepThis {
        keep: String,
        others: Vec<String>,
    },
    KeepVersion {
        id: String,
    },
    Join {
        lead: String,
        moving: Vec<String>,
    },
    /// Looks up lyrics for these songs now, at most `LYRICS_BATCH` of them.
    FindLyrics {
        ids: Vec<String>,
    },
    CheckNow,
    Retry {
        user: String,
        key: String,
        another: bool,
    },
    PutBackApp {
        id: String,
    },
    /// Puts one Family trash file back where it was.
    PutBackPool {
        path: String,
    },
    AllowDownloads {
        key: String,
    },
    /// Deletes these run trash items and these Family trash files and, when `app` (the app trash
    /// rows shown) is above 0, everything in the app trash, for good.
    EmptyTrash {
        items: Vec<i64>,
        pool: Vec<String>,
        app: usize,
    },
}

/// `Done::state` when the fix is finished and the problem is gone.
pub const FIXED: &str = "fixed";
/// `Done::state` when the fix started work that ends later.
pub const STARTED: &str = "started";

/// How a fix went: the run it started, if any, the words to show and whether it is finished.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Done {
    pub run_id: Option<String>,
    pub words: String,
    pub state: &'static str,
    /// Find lyrics: songs found lyrics for, and songs looked up.
    pub counts: Option<(usize, usize)>,
}

impl Done {
    /// Work started that finishes later; the list shows the truth on its next load.
    pub fn words(words: impl Into<String>) -> Done {
        Done {
            run_id: None,
            words: words.into(),
            state: STARTED,
            counts: None,
        }
    }

    /// The fix is finished and the problem is gone.
    pub fn fixed(words: impl Into<String>) -> Done {
        Done {
            state: FIXED,
            ..Done::words(words)
        }
    }

    /// A Manage run took the fix; its Undo puts it back.
    pub fn run(run_id: String, words: impl Into<String>) -> Done {
        Done {
            run_id: Some(run_id),
            state: FIXED,
            ..Done::words(words)
        }
    }
}

/// The admin a fix runs for.
#[derive(Clone)]
pub struct Caller {
    pub username: String,
    pub principal: Principal,
}

/// The list's sources and the fixes' doors.
pub trait AttentionHost: Send + Sync {
    /// Moves whenever anything a snapshot reads may have changed; the hub adds its own counter.
    fn key(&self) -> BoxFuture<'_, u64>;
    fn gather(&self) -> BoxFuture<'_, Sources>;
    fn trash(&self) -> BoxFuture<'_, Result<TrashList, Refusal>>;
    fn dismiss(&self, mark: Dismissal) -> BoxFuture<'_, Result<(), Refusal>>;
    fn undismiss(&self, kind: String, key: String) -> BoxFuture<'_, Result<bool, Refusal>>;
    fn apply(&self, effect: Effect, caller: Caller) -> BoxFuture<'_, Result<Done, Refusal>>;
    fn now_ms(&self) -> i64;
}

/// Wanted's failed downloads and imports. Wanted registers it with
/// `AttentionHub::set_failures` and bumps the hub after each change.
pub trait FailureSource: Send + Sync {
    /// The failures now; a read that failed answers the refusal the list shows instead.
    fn failures(&self) -> BoxFuture<'_, Result<Vec<FailureRow>, Refusal>>;
    /// Retries the same copy, or another one when `another`; answers the words to show.
    fn retry(
        &self,
        user: String,
        key: String,
        another: bool,
        by: String,
    ) -> BoxFuture<'_, Result<String, Refusal>>;
}
