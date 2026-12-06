//! The placement gate and its handle-rooted filesystem layer.

pub mod gated_fs;

#[cfg(test)]
mod gated_fs_tests;

pub use gated_fs::{
    CommittedPass, CreateAccess, DirEntryInfo, EntryKind, FileId, FileOps, FileStat, GateAccess, GatePass,
    GatedFsError, HandleTracker, LexicalPath, Made, MadeKind, OpError, OpPath, OpenMode, OsErrno, PassSet,
    RealFileOps, RootDir, RootFileError, RootMatch, RootMoved, Roots, Target, UNROOTED, UnrootedAllowlist,
    UnrootedGuard, ViolationSink, normalize_lexical, root_of, run_blocking, set_live_roots, unrooted,
    unrooted_with_roots,
};
