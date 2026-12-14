//! The placement gate, its borrow-checked lock bundle, root spawner, probe loop, outer loop, and
//! handle-rooted filesystem layer.

pub mod check;
pub mod file_lock;
pub mod gated_fs;
pub mod kept_files;
pub mod library_read;
pub mod locks;
pub mod outer_loop;
pub mod probe;
pub mod spawner;
pub mod tag_commit;
pub mod tag_journal;

#[cfg(test)]
pub mod test_kit;

#[cfg(test)]
mod check_tests;
#[cfg(test)]
mod file_lock_tests;
#[cfg(test)]
mod gated_fs_tests;
#[cfg(test)]
mod library_read_tests;
#[cfg(test)]
mod lint_canary;
#[cfg(test)]
mod locks_tests;
#[cfg(test)]
mod manage_commit_tests;
#[cfg(test)]
mod music_file_tests;
#[cfg(test)]
mod outer_loop_tests;
#[cfg(test)]
mod probe_tests;
#[cfg(test)]
pub(crate) mod reader_lock_tests;
#[cfg(test)]
mod spawner_tests;
#[cfg(test)]
mod tag_commit_tests;
#[cfg(test)]
mod test_kit_tests;

pub use check::{
    CheckAbort, CheckAnswer, CheckVerdict, DeadlineEnd, DefaultTargetChecker, GateCancel, GateCancelled,
    GateDeadline, GateOptions, JudgeOutcome, JudgeWithPasses, LastAnswer, PlacementGate, PlayAnswer,
    PlayResolved, PlayWait, PointOneOutcome, PointOnePass, ReadAnswers, TargetChecker, TargetSet, WaitAnswer,
    is_gate_cancelled,
};
pub use gated_fs::{
    CommittedPass, CreateAccess, DirEntryInfo, EntryKind, FileId, FileOps, FileStat, GateAccess, GatePass,
    GatedFsError, HandleTracker, LexicalPath, Made, MadeKind, OpError, OpPath, OpenMode, OsErrno, PassSet,
    RealFileOps, RootDir, RootFileError, RootMatch, RootMoved, Roots, Target, UNROOTED, UnrootedAllowlist,
    UnrootedGuard, ViolationSink, normalize_lexical, root_of, run_blocking, set_live_roots, unrooted,
    unrooted_with_roots,
};
#[cfg(test)]
pub use gated_fs::{LiveRootsGuard, set_live_roots_guard};
pub use kept_files::{FileKeeper, KeeperSlot, KeptOps, kept_words};
pub use locks::{GateKey, GateParts, LockOnly, Locks, LocksRef, Park, Unlocked, WakeTicket};
pub use octo_gate_ticket::{
    Guarded, MailboxSend, Once, OnceSend, RootEnded, RootHandle, RootMailbox, RootRef, RootSend, RootSignal,
    ViolationGuard, ViolationLog, once_channel, root_channel, root_mailbox,
};
pub use outer_loop::{Exit, LoopOutcome, PartFuture};
pub use probe::{ProbeSleeper, RealProbeSleeper};
pub use spawner::{HeldTasks, RootSpawner, child};
#[cfg(test)]
pub use test_kit::{ManualProbeSleeper, ScriptedChecker, TestGate, mint_unlocked};
