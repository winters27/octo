//! Handle-rooted filesystem operations for the placement gate.
//!
//! Every write, move, link, remove, or deciding read under a gated root runs through this module
//! using a borrowed `GatePass` or `PassSet` (or a `CommittedPass` for post-commit cleanup and
//! sidecar writes). On Unix, every rooted operation executes via `rustix::fs::*at` calls relative
//! to the directory descriptor opened when the gate checked the root, so operations cannot land on
//! a bare mount point. On non-Unix targets, the portable backend validates each relative path to
//! refuse absolute paths and `..` segments before joining onto the root path.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use crate::services::common::music_folder::MusicFolder;
use crate::services::soulseek::soulseek_download_service::is_shared_incoming_folder;

#[cfg(any(not(unix), test))]
pub(crate) mod portable;
#[cfg(unix)]
mod unix;

/// A filesystem root guarded by the placement gate.
///
/// Ordered `MusicRoot` before `Pool` so multi-target sets always check and park in one fixed order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Target {
    MusicRoot,
    Pool,
}

impl Target {
    /// All gated targets in their fixed evaluation order.
    pub const ALL: [Target; 2] = [Self::MusicRoot, Self::Pool];

    /// Plain-language label used in user-facing lines and logs.
    pub fn label(self) -> &'static str {
        match self {
            Self::MusicRoot => "music folder",
            Self::Pool => "members folder",
        }
    }

    /// Stable machine code used in structured outcomes and detail keys.
    pub fn code(self) -> &'static str {
        match self {
            Self::MusicRoot => "music_root",
            Self::Pool => "pool",
        }
    }

    pub(in crate::services::gate) const fn index(self) -> usize {
        match self {
            Self::MusicRoot => 0,
            Self::Pool => 1,
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Platform-independent OS error classification shared across Unix, portable, and test-seam paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OsErrno {
    // Lost-disk errors (17 OS errnos plus the seam watchdog): each advances `lease_epoch`.
    Io,
    NotConn,
    Stale,
    HostDown,
    HostUnreach,
    TimedOut,
    NoDev,
    Nxio,
    ConnAborted,
    ConnReset,
    Again,
    NetUnreach,
    NetDown,
    ConnRefused,
    RemoteIo,
    KeyExpired,
    NoMedium,
    Watchdog,
    // Disk-answered errors: never advance `lease_epoch`.
    NoEnt,
    Exist,
    XDev,
    Perm,
    Acces,
    NoSpc,
    NotEmpty,
    Inval,
    NoSys,
    NotSup,
    BadMsg,
    IsDir,
    NotDir,
    /// Any other OS error code. Never advances `lease_epoch`.
    Other(Option<i32>),
}

impl OsErrno {
    /// Every lost-disk error classification that moves a target's `lease_epoch`.
    pub const ALL_LOST_DISK: [OsErrno; 18] = [
        Self::Io,
        Self::NotConn,
        Self::Stale,
        Self::HostDown,
        Self::HostUnreach,
        Self::TimedOut,
        Self::NoDev,
        Self::Nxio,
        Self::ConnAborted,
        Self::ConnReset,
        Self::Again,
        Self::NetUnreach,
        Self::NetDown,
        Self::ConnRefused,
        Self::RemoteIo,
        Self::KeyExpired,
        Self::NoMedium,
        Self::Watchdog,
    ];

    /// Whether this error signals a lost, detached, or hung storage mount rather than a normal
    /// response from a healthy filesystem.
    pub const fn is_lost_disk(self) -> bool {
        matches!(
            self,
            Self::Io
                | Self::NotConn
                | Self::Stale
                | Self::HostDown
                | Self::HostUnreach
                | Self::TimedOut
                | Self::NoDev
                | Self::Nxio
                | Self::ConnAborted
                | Self::ConnReset
                | Self::Again
                | Self::NetUnreach
                | Self::NetDown
                | Self::ConnRefused
                | Self::RemoteIo
                | Self::KeyExpired
                | Self::NoMedium
                | Self::Watchdog
        )
    }

    /// Classifies a `std::io::Error` into an `OsErrno`.
    pub fn from_io_error(err: &io::Error) -> Self {
        #[cfg(unix)]
        if let Some(raw) = rustix::io::Errno::from_io_error(err) {
            return unix::os_errno_from_rustix(raw);
        }
        match err.kind() {
            io::ErrorKind::NotFound => Self::NoEnt,
            io::ErrorKind::AlreadyExists => Self::Exist,
            io::ErrorKind::PermissionDenied => Self::Acces,
            io::ErrorKind::DirectoryNotEmpty => Self::NotEmpty,
            io::ErrorKind::StorageFull => Self::NoSpc,
            io::ErrorKind::CrossesDevices => Self::XDev,
            io::ErrorKind::InvalidInput => Self::Inval,
            io::ErrorKind::Unsupported => Self::NoSys,
            io::ErrorKind::TimedOut => Self::TimedOut,
            io::ErrorKind::ConnectionReset => Self::ConnReset,
            io::ErrorKind::ConnectionAborted => Self::ConnAborted,
            io::ErrorKind::ConnectionRefused => Self::ConnRefused,
            io::ErrorKind::NotConnected => Self::NotConn,
            io::ErrorKind::HostUnreachable => Self::HostUnreach,
            io::ErrorKind::NetworkUnreachable => Self::NetUnreach,
            io::ErrorKind::NetworkDown => Self::NetDown,
            io::ErrorKind::WouldBlock => Self::Again,
            io::ErrorKind::IsADirectory => Self::IsDir,
            io::ErrorKind::NotADirectory => Self::NotDir,
            _ => Self::Other(err.raw_os_error()),
        }
    }

    /// Builds a matching `std::io::Error` for this classification (used by test seams and
    /// synthetic validation failures).
    pub fn to_io_error(self) -> io::Error {
        #[cfg(unix)]
        if let Some(raw) = unix::rustix_errno_from_os(self) {
            return io::Error::from(raw);
        }
        match self {
            Self::Watchdog => io::Error::new(io::ErrorKind::TimedOut, "root filesystem watchdog expired"),
            Self::NoEnt => io::Error::from(io::ErrorKind::NotFound),
            Self::Exist => io::Error::from(io::ErrorKind::AlreadyExists),
            Self::Perm | Self::Acces => io::Error::from(io::ErrorKind::PermissionDenied),
            Self::NotEmpty => io::Error::from(io::ErrorKind::DirectoryNotEmpty),
            Self::NoSpc => io::Error::from(io::ErrorKind::StorageFull),
            Self::XDev => io::Error::from(io::ErrorKind::CrossesDevices),
            Self::Inval => io::Error::from(io::ErrorKind::InvalidInput),
            Self::NoSys | Self::NotSup => io::Error::from(io::ErrorKind::Unsupported),
            Self::TimedOut => io::Error::from(io::ErrorKind::TimedOut),
            Self::ConnReset => io::Error::from(io::ErrorKind::ConnectionReset),
            Self::ConnAborted => io::Error::from(io::ErrorKind::ConnectionAborted),
            Self::ConnRefused => io::Error::from(io::ErrorKind::ConnectionRefused),
            Self::NotConn => io::Error::from(io::ErrorKind::NotConnected),
            Self::HostUnreach => io::Error::from(io::ErrorKind::HostUnreachable),
            Self::NetUnreach => io::Error::from(io::ErrorKind::NetworkUnreachable),
            Self::NetDown => io::Error::from(io::ErrorKind::NetworkDown),
            Self::Again => io::Error::from(io::ErrorKind::WouldBlock),
            Self::IsDir => io::Error::from(io::ErrorKind::IsADirectory),
            Self::NotDir => io::Error::from(io::ErrorKind::NotADirectory),
            Self::Other(Some(code)) => io::Error::from_raw_os_error(code),
            other => io::Error::other(format!("{other:?}")),
        }
    }
}

/// Low-level error returned by a `FileOps` implementation.
#[derive(Debug)]
pub struct OpError {
    pub errno: OsErrno,
    pub io: io::Error,
}

impl OpError {
    pub fn from_io(io: io::Error) -> Self {
        let errno = OsErrno::from_io_error(&io);
        Self { errno, io }
    }

    pub fn from_errno(errno: OsErrno) -> Self {
        Self {
            errno,
            io: errno.to_io_error(),
        }
    }

    /// Whether the system refused the change for want of rights or support: a file owned by
    /// someone else, or a filesystem that keeps no owners.
    pub fn is_refused(&self) -> bool {
        refused_errno(self.errno)
    }
}

fn refused_errno(errno: OsErrno) -> bool {
    matches!(
        errno,
        OsErrno::Perm | OsErrno::Acces | OsErrno::NotSup | OsErrno::NoSys
    )
}

/// A filesystem error returned by a gated operation under a pass root.
///
/// Candidate loops inspect `error.downcast_ref::<RootFileError>()` to distinguish local storage
/// failures under a gated root from remote peer misses.
#[derive(Debug)]
pub struct RootFileError {
    pub target: Target,
    pub errno: OsErrno,
    pub op: &'static str,
    pub path: PathBuf,
    pub source: io::Error,
}

impl RootFileError {
    pub fn is_lost_disk(&self) -> bool {
        self.errno.is_lost_disk()
    }

    /// Whether the system refused the call for want of rights or support: the same test as
    /// [`OpError::is_refused`].
    pub fn is_refused(&self) -> bool {
        refused_errno(self.errno)
    }

    pub fn is_not_found(&self) -> bool {
        self.errno == OsErrno::NoEnt
    }

    pub fn is_already_exists(&self) -> bool {
        self.errno == OsErrno::Exist
    }

    pub fn is_not_empty(&self) -> bool {
        self.errno == OsErrno::NotEmpty
    }

    pub fn is_cross_device(&self) -> bool {
        self.errno == OsErrno::XDev
    }
}

impl fmt::Display for RootFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} on {} ({:?}) at {}: {}",
            self.op,
            self.target,
            self.errno,
            self.path.display(),
            self.source
        )
    }
}

impl std::error::Error for RootFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Returned when a path kept across steps lies under an earlier root after the target moved at
/// runtime (for example, Navidrome's detected music folder changed mid-transfer).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("root {target} moved from {} to {} (path {})", previous.display(), current.display(), path.display())]
pub struct RootMoved {
    pub target: Target,
    pub previous: PathBuf,
    pub current: PathBuf,
    pub path: PathBuf,
}

/// Error returned by any `gated_fs` operation.
#[derive(Debug, thiserror::Error)]
pub enum GatedFsError {
    /// The pass's `lease_epoch` moved before this operation started; no file call ran.
    #[error("gate pass for {0} is stale")]
    Stale(Target),
    /// A path named by this operation lies under a root with no pass in the pass set; no file
    /// call ran.
    #[error("operation needs a gate pass for {0}")]
    NeedsGate(Target),
    /// A path escaped its root via `..` or lies outside every gated root and is not on the
    /// `UNROOTED` allowlist; no file call ran.
    #[error("path refused outside gated roots and allowlist: {} ({reason})", path.display())]
    UnrootedRefused { path: PathBuf, reason: &'static str },
    /// A file call under a pass root returned an OS error or watchdog failure. If
    /// `errno.is_lost_disk()`, the target's `lease_epoch` was already advanced before returning.
    #[error(transparent)]
    RootFile(#[from] RootFileError),
    /// A file call on an `UNROOTED` allowlisted path returned an OS error.
    #[error("unrooted file op {op} failed at {}: {source}", path.display())]
    UnrootedIo {
        op: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// An undo helper received the wrong kind of receipt.
    #[error("invalid receipt for {op}: {reason}")]
    InvalidReceipt { op: &'static str, reason: &'static str },
}

impl GatedFsError {
    /// Converts this error into `anyhow::Error`, unwrapping `RootFile(err)` directly so callers
    /// can match `error.downcast_ref::<RootFileError>()`.
    pub fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::RootFile(err) => anyhow::Error::new(err),
            other => anyhow::Error::new(other),
        }
    }

    pub fn as_root_file(&self) -> Option<&RootFileError> {
        match self {
            Self::RootFile(err) => Some(err),
            _ => None,
        }
    }

    pub fn is_stale(&self) -> bool {
        matches!(self, Self::Stale(_))
    }

    pub fn is_needs_gate(&self) -> bool {
        matches!(self, Self::NeedsGate(_))
    }

    pub fn is_not_found(&self) -> bool {
        match self {
            Self::RootFile(err) => err.is_not_found(),
            Self::UnrootedIo { source, .. } => source.kind() == io::ErrorKind::NotFound,
            _ => false,
        }
    }

    pub fn is_already_exists(&self) -> bool {
        match self {
            Self::RootFile(err) => err.is_already_exists(),
            Self::UnrootedIo { source, .. } => source.kind() == io::ErrorKind::AlreadyExists,
            _ => false,
        }
    }

    pub fn is_cross_device(&self) -> bool {
        match self {
            Self::RootFile(err) => err.is_cross_device(),
            Self::UnrootedIo { source, .. } => source.kind() == io::ErrorKind::CrossesDevices,
            _ => false,
        }
    }
}

/// Device and inode identity of a file on Unix filesystems.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId {
    pub dev: u64,
    pub ino: u64,
}

/// Filesystem object kind returned by handle-based stat and directory listing calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
}

/// File metadata read through a `RootDir` handle or an allowlisted unrooted path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub mode: u32,
    /// The owner's user id; 0 on systems without owners.
    pub uid: u32,
    /// The owner's group id; 0 on systems without owners.
    pub gid: u32,
    pub id: Option<FileId>,
}

impl FileStat {
    pub fn is_file(&self) -> bool {
        self.kind == EntryKind::File
    }

    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }

    pub fn is_symlink(&self) -> bool {
        self.kind == EntryKind::Symlink
    }

    pub fn len(&self) -> u64 {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    pub fn modified_system_time(&self) -> Option<SystemTime> {
        if self.mtime_ns >= 0 {
            let ns = u64::try_from(self.mtime_ns).ok()?;
            UNIX_EPOCH.checked_add(Duration::from_nanos(ns))
        } else {
            let abs = self.mtime_ns.unsigned_abs();
            UNIX_EPOCH.checked_sub(Duration::from_nanos(abs))
        }
    }
}

impl FileStat {
    /// A stat from `std` metadata; a missing one reads as an absent file of size zero.
    pub fn from_metadata(meta: Option<&fs::Metadata>) -> FileStat {
        let Some(meta) = meta else {
            return FileStat {
                kind: EntryKind::Other,
                size: 0,
                mtime_ns: 0,
                ctime_ns: 0,
                mode: 0,
                uid: 0,
                gid: 0,
                id: None,
            };
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            FileStat {
                kind: if meta.is_dir() {
                    EntryKind::Dir
                } else if meta.is_symlink() {
                    EntryKind::Symlink
                } else {
                    EntryKind::File
                },
                size: meta.len(),
                mtime_ns: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
                ctime_ns: meta.ctime() * 1_000_000_000 + meta.ctime_nsec(),
                mode: meta.mode(),
                uid: meta.uid(),
                gid: meta.gid(),
                id: Some(FileId {
                    dev: meta.dev(),
                    ino: meta.ino(),
                }),
            }
        }
        #[cfg(not(unix))]
        {
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos() as i64);
            FileStat {
                kind: if meta.is_dir() {
                    EntryKind::Dir
                } else {
                    EntryKind::File
                },
                size: meta.len(),
                mtime_ns,
                ctime_ns: mtime_ns,
                mode: 0,
                uid: 0,
                gid: 0,
                id: None,
            }
        }
    }

    /// `found` when there is one, else this stat.
    pub fn with_stat_from(self, found: Option<FileStat>) -> FileStat {
        found.unwrap_or(self)
    }
}

/// One entry returned by `read_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: OsString,
    pub kind: Option<EntryKind>,
}

/// Open mode for `FileOps::open_at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    Read,
    /// Inspect a file itself, never the song a member link names.
    ReadNoFollow,
    ReadWrite,
    CreateTrunc,
    CreateNew,
    /// `O_CREAT | O_EXCL` opened read-write.
    CreateNewReadWrite,
}

/// A resolved path handed to `FileOps`: either relative to a proven `RootDir` handle, or an
/// allowlisted unrooted path outside every gated root.
#[derive(Clone, Copy)]
pub enum OpPath<'a> {
    Rooted { root: &'a RootDir, rel: &'a Path },
    Unrooted(&'a Path),
}

impl<'a> OpPath<'a> {
    /// Returns the relative path for a rooted target or the path itself for an unrooted target.
    pub fn display_path(&self) -> &'a Path {
        match self {
            Self::Rooted { rel, .. } => rel,
            Self::Unrooted(path) => path,
        }
    }
}

/// Low-level filesystem seam used by `gated_fs`. Production uses `RealFileOps`; tests install a
/// wrapper to count calls, inject errnos, or simulate reconnect replays.
pub trait FileOps: Send + Sync {
    fn stat_at(&self, path: OpPath<'_>) -> Result<FileStat, OpError> {
        RealFileOps.stat_at(path)
    }

    fn lstat_at(&self, path: OpPath<'_>) -> Result<FileStat, OpError> {
        RealFileOps.lstat_at(path)
    }

    fn open_at(&self, path: OpPath<'_>, mode: OpenMode) -> Result<fs::File, OpError> {
        RealFileOps.open_at(path, mode)
    }

    fn read_dir_at(&self, path: OpPath<'_>) -> Result<Vec<DirEntryInfo>, OpError> {
        RealFileOps.read_dir_at(path)
    }

    fn read_link_at(&self, path: OpPath<'_>) -> Result<PathBuf, OpError> {
        RealFileOps.read_link_at(path)
    }

    fn mkdir_at(&self, path: OpPath<'_>, mode: u32) -> Result<(), OpError> {
        RealFileOps.mkdir_at(path, mode)
    }

    fn set_mode_at(&self, path: OpPath<'_>, mode: u32) -> Result<(), OpError> {
        RealFileOps.set_mode_at(path, mode)
    }

    fn set_owner_of(&self, file: &fs::File, uid: u32, gid: u32) -> Result<(), OpError> {
        RealFileOps.set_owner_of(file, uid, gid)
    }

    fn set_mode_of(&self, file: &fs::File, mode: u32) -> Result<(), OpError> {
        RealFileOps.set_mode_of(file, mode)
    }

    fn set_modified_at(&self, path: OpPath<'_>, time: SystemTime) -> Result<(), OpError> {
        RealFileOps.set_modified_at(path, time)
    }

    fn unlink_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        RealFileOps.unlink_at(path)
    }

    fn rmdir_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        RealFileOps.rmdir_at(path)
    }

    fn remove_dir_all_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        RealFileOps.remove_dir_all_at(path)
    }

    fn rename_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        RealFileOps.rename_at(from, to)
    }

    fn rename_noreplace_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        RealFileOps.rename_noreplace_at(from, to)
    }

    fn link_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        RealFileOps.link_at(from, to)
    }

    fn symlink_at(&self, link_target: &Path, link_path: OpPath<'_>) -> Result<(), OpError> {
        RealFileOps.symlink_at(link_target, link_path)
    }

    fn sync_dir_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        RealFileOps.sync_dir_at(path)
    }

    /// Why Octo leaves the song at `path` as it is, or None when it may change it.
    fn kept(&self, path: &Path) -> Option<&'static str> {
        let _ = path;
        None
    }
}

/// Production `FileOps` delegating to the Unix `rustix` `*at` backend or the portable backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealFileOps;

impl FileOps for RealFileOps {
    fn stat_at(&self, path: OpPath<'_>) -> Result<FileStat, OpError> {
        #[cfg(unix)]
        {
            unix::stat_at(path)
        }
        #[cfg(not(unix))]
        {
            portable::stat_at(path)
        }
    }

    fn lstat_at(&self, path: OpPath<'_>) -> Result<FileStat, OpError> {
        #[cfg(unix)]
        {
            unix::lstat_at(path)
        }
        #[cfg(not(unix))]
        {
            portable::lstat_at(path)
        }
    }

    fn open_at(&self, path: OpPath<'_>, mode: OpenMode) -> Result<fs::File, OpError> {
        #[cfg(unix)]
        {
            unix::open_at(path, mode)
        }
        #[cfg(not(unix))]
        {
            portable::open_at(path, mode)
        }
    }

    fn read_dir_at(&self, path: OpPath<'_>) -> Result<Vec<DirEntryInfo>, OpError> {
        #[cfg(unix)]
        {
            unix::read_dir_at(path)
        }
        #[cfg(not(unix))]
        {
            portable::read_dir_at(path)
        }
    }

    fn read_link_at(&self, path: OpPath<'_>) -> Result<PathBuf, OpError> {
        #[cfg(unix)]
        {
            unix::read_link_at(path)
        }
        #[cfg(not(unix))]
        {
            portable::read_link_at(path)
        }
    }

    fn mkdir_at(&self, path: OpPath<'_>, mode: u32) -> Result<(), OpError> {
        #[cfg(unix)]
        {
            unix::mkdir_at(path, mode)
        }
        #[cfg(not(unix))]
        {
            portable::mkdir_at(path, mode)
        }
    }

    fn set_mode_at(&self, path: OpPath<'_>, mode: u32) -> Result<(), OpError> {
        #[cfg(unix)]
        {
            unix::set_mode_at(path, mode)
        }
        #[cfg(not(unix))]
        {
            portable::set_mode_at(path, mode)
        }
    }

    fn set_owner_of(&self, file: &fs::File, uid: u32, gid: u32) -> Result<(), OpError> {
        #[cfg(unix)]
        {
            unix::set_owner_of(file, uid, gid)
        }
        #[cfg(not(unix))]
        {
            portable::set_owner_of(file, uid, gid)
        }
    }

    fn set_mode_of(&self, file: &fs::File, mode: u32) -> Result<(), OpError> {
        #[cfg(unix)]
        {
            unix::set_mode_of(file, mode)
        }
        #[cfg(not(unix))]
        {
            portable::set_mode_of(file, mode)
        }
    }

    fn set_modified_at(&self, path: OpPath<'_>, time: SystemTime) -> Result<(), OpError> {
        #[cfg(unix)]
        {
            unix::set_modified_at(path, time)
        }
        #[cfg(not(unix))]
        {
            portable::set_modified_at(path, time)
        }
    }

    fn unlink_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        #[cfg(unix)]
        {
            unix::unlink_at(path)
        }
        #[cfg(not(unix))]
        {
            portable::unlink_at(path)
        }
    }

    fn rmdir_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        #[cfg(unix)]
        {
            unix::rmdir_at(path)
        }
        #[cfg(not(unix))]
        {
            portable::rmdir_at(path)
        }
    }

    fn remove_dir_all_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        #[cfg(unix)]
        {
            unix::remove_dir_all_at(path)
        }
        #[cfg(not(unix))]
        {
            portable::remove_dir_all_at(path)
        }
    }

    fn rename_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        #[cfg(unix)]
        {
            unix::rename_at(from, to)
        }
        #[cfg(not(unix))]
        {
            portable::rename_at(from, to)
        }
    }

    fn rename_noreplace_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        #[cfg(unix)]
        {
            unix::rename_noreplace_at(from, to)
        }
        #[cfg(not(unix))]
        {
            portable::rename_noreplace_at(from, to)
        }
    }

    fn link_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        #[cfg(unix)]
        {
            unix::link_at(from, to)
        }
        #[cfg(not(unix))]
        {
            portable::link_at(from, to)
        }
    }

    fn symlink_at(&self, link_target: &Path, link_path: OpPath<'_>) -> Result<(), OpError> {
        #[cfg(unix)]
        {
            unix::symlink_at(link_target, link_path)
        }
        #[cfg(not(unix))]
        {
            portable::symlink_at(link_target, link_path)
        }
    }

    fn sync_dir_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        #[cfg(unix)]
        {
            unix::sync_dir_at(path)
        }
        #[cfg(not(unix))]
        {
            portable::sync_dir_at(path)
        }
    }
}

/// Counts live, opened, and closed `RootDir` handles for lifecycle verification.
#[derive(Debug, Default)]
pub struct HandleTracker {
    open: AtomicUsize,
    opened_total: AtomicUsize,
    closed_total: AtomicUsize,
}

impl HandleTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open(&self) -> usize {
        self.open.load(Ordering::Acquire)
    }

    pub fn opened_total(&self) -> usize {
        self.opened_total.load(Ordering::Acquire)
    }

    pub fn closed_total(&self) -> usize {
        self.closed_total.load(Ordering::Acquire)
    }

    fn record_open(&self) {
        self.open.fetch_add(1, Ordering::AcqRel);
        self.opened_total.fetch_add(1, Ordering::AcqRel);
    }

    fn record_close(&self) {
        self.open.fetch_sub(1, Ordering::AcqRel);
        self.closed_total.fetch_add(1, Ordering::AcqRel);
    }
}

/// Directory handle pinning a proven filesystem root.
///
/// On Unix, holds an `OwnedFd` opened with `O_PATH | O_DIRECTORY | O_CLOEXEC` (Linux) or
/// `O_RDONLY | O_DIRECTORY | O_CLOEXEC` (other Unix) so every rooted operation executes relative
/// to the descriptor and cannot touch a bare mount point. On non-Unix targets, holds the root path
/// and validates every relative path before joining.
#[derive(Debug)]
pub struct RootDir {
    root: PathBuf,
    #[cfg(unix)]
    inner: unix::UnixRootDir,
    #[cfg(not(unix))]
    inner: portable::PortableRootDir,
    tracker: Option<Arc<HandleTracker>>,
}

impl Drop for RootDir {
    fn drop(&mut self) {
        if let Some(tracker) = &self.tracker {
            tracker.record_close();
        }
    }
}

impl RootDir {
    /// Opens a handle to `path`, verifying it is a directory.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_inner(path.as_ref(), None)
    }

    /// Opens a handle to `path` and tracks its open/close lifecycle in `tracker`.
    pub fn open_tracked(path: impl AsRef<Path>, tracker: Arc<HandleTracker>) -> io::Result<Self> {
        Self::open_inner(path.as_ref(), Some(tracker))
    }

    fn open_inner(path: &Path, tracker: Option<Arc<HandleTracker>>) -> io::Result<Self> {
        let normalized = normalize_lexical(path).path;
        #[cfg(unix)]
        let inner = unix::UnixRootDir::open(path)?;
        #[cfg(not(unix))]
        let inner = portable::PortableRootDir::open(path)?;
        if let Some(tracker) = &tracker {
            tracker.record_open();
        }
        Ok(Self {
            root: normalized,
            inner,
            tracker,
        })
    }

    /// Normalized path of this root as opened.
    pub fn root_path(&self) -> &Path {
        &self.root
    }

    #[cfg(unix)]
    fn unix(&self) -> &unix::UnixRootDir {
        &self.inner
    }

    #[cfg(not(unix))]
    fn portable(&self) -> &portable::PortableRootDir {
        &self.inner
    }

    /// Creates a top-level folder chain (for example `.octo-incoming` or `.octo-family`) through
    /// this handle after the gate's check has proven the root.
    pub fn ensure_top_dir(&self, rel: impl AsRef<Path>) -> io::Result<()> {
        let rel = rel.as_ref();
        let lex = normalize_lexical(rel);
        if lex.escaped || lex.path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "top folder path must stay inside root",
            ));
        }
        let mut cur = PathBuf::new();
        for component in lex.path.components() {
            let Component::Normal(part) = component else {
                continue;
            };
            cur.push(part);
            let op_path = OpPath::Rooted {
                root: self,
                rel: &cur,
            };
            match RealFileOps.mkdir_at(op_path, 0o777) {
                Ok(()) => {}
                Err(err) if err.errno == OsErrno::Exist => {
                    let st = RealFileOps.stat_at(op_path).map_err(|e| e.io)?;
                    if !st.is_dir() {
                        return Err(err.io);
                    }
                }
                Err(err) => return Err(err.io),
            }
        }
        Ok(())
    }

    /// Check-time `stat` relative to this handle (follows symlinks).
    pub fn stat_at(&self, rel: impl AsRef<Path>) -> io::Result<FileStat> {
        RealFileOps
            .stat_at(OpPath::Rooted {
                root: self,
                rel: rel.as_ref(),
            })
            .map_err(|e| e.io)
    }

    /// Check-time `lstat` relative to this handle (does not follow symlinks).
    pub fn lstat_at(&self, rel: impl AsRef<Path>) -> io::Result<FileStat> {
        RealFileOps
            .lstat_at(OpPath::Rooted {
                root: self,
                rel: rel.as_ref(),
            })
            .map_err(|e| e.io)
    }

    /// Check-time read-only file open relative to this handle.
    pub fn open_read_at(&self, rel: impl AsRef<Path>) -> io::Result<fs::File> {
        RealFileOps
            .open_at(
                OpPath::Rooted {
                    root: self,
                    rel: rel.as_ref(),
                },
                OpenMode::Read,
            )
            .map_err(|e| e.io)
    }

    /// Check-time whole-file read relative to this handle.
    pub fn read_at(&self, rel: impl AsRef<Path>) -> io::Result<Vec<u8>> {
        let mut file = self.open_read_at(rel)?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;
        Ok(buf)
    }

    /// Check-time directory listing relative to this handle.
    pub fn read_dir_at(&self, rel: impl AsRef<Path>) -> io::Result<Vec<DirEntryInfo>> {
        RealFileOps
            .read_dir_at(OpPath::Rooted {
                root: self,
                rel: rel.as_ref(),
            })
            .map_err(|e| e.io)
    }
}

/// Result of lexically normalizing a path without touching the filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexicalPath {
    pub path: PathBuf,
    /// True when a `..` segment attempted to climb above the filesystem root or above the base of
    /// a relative path.
    pub escaped: bool,
}

/// Lexically normalizes `path`: resolves `.` and `..`, drops repeated and trailing separators,
/// and never issues a filesystem call. Sets `escaped = true` if `..` climbs above the path's base.
pub fn normalize_lexical(path: &Path) -> LexicalPath {
    let mut stack: Vec<Component<'_>> = Vec::new();
    let mut escaped = false;
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => stack.push(component),
            Component::CurDir => {}
            Component::Normal(_) => stack.push(component),
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                _ => {
                    escaped = true;
                    if !matches!(stack.last(), Some(Component::RootDir | Component::Prefix(_))) {
                        stack.push(Component::ParentDir);
                    }
                }
            },
        }
    }
    let mut normalized = PathBuf::new();
    for component in stack {
        normalized.push(component.as_os_str());
    }
    LexicalPath {
        path: normalized,
        escaped,
    }
}

/// Snapshot of the normalized root paths known for `MusicRoot` and `Pool`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Roots {
    music: Option<PathBuf>,
    pool: Option<PathBuf>,
}

/// Result of matching a path against a `Roots` snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootMatch {
    /// The path lies inside `target`'s root, with `rel` as its normalized relative path.
    Under {
        target: Target,
        root: PathBuf,
        rel: PathBuf,
    },
    /// The path is well-formed but lies outside every gated root.
    Outside { normalized: PathBuf },
    /// A `..` segment tried to escape above the root or relative base.
    Escaped { path: PathBuf },
}

fn clean_root_opt(path: Option<&Path>) -> Option<PathBuf> {
    let p = path?;
    let lex = normalize_lexical(p);
    if lex.escaped || lex.path.as_os_str().is_empty() {
        return None;
    }
    Some(lex.path)
}

impl Roots {
    /// Builds a `Roots` snapshot from explicit paths.
    pub fn new(music: impl AsRef<Path>, pool: Option<&Path>) -> Self {
        Self {
            music: clean_root_opt(Some(music.as_ref())),
            pool: clean_root_opt(pool),
        }
    }

    /// Builds a `Roots` snapshot from the live `MusicFolder` and optional pool root.
    pub fn from_music_folder(music: &MusicFolder, pool: Option<&Path>) -> Self {
        let current = music.current();
        Self::new(&current, pool)
    }

    /// Empty root table (matches no gated root).
    pub fn empty() -> Self {
        Self::default()
    }

    /// Returns the normalized root path registered for `target`, if any.
    pub fn path_for(&self, target: Target) -> Option<&Path> {
        match target {
            Target::MusicRoot => self.music.as_deref(),
            Target::Pool => self.pool.as_deref(),
        }
    }

    /// Returns a copy with `target`'s root path set to `path`.
    pub fn with_root(mut self, target: Target, path: impl AsRef<Path>) -> Self {
        let cleaned = clean_root_opt(Some(path.as_ref()));
        match target {
            Target::MusicRoot => self.music = cleaned,
            Target::Pool => self.pool = cleaned,
        }
        self
    }

    /// Lexically matches `path` against all known roots, choosing the longest matching root so a
    /// pool nested beneath the music root resolves to `Target::Pool`.
    pub fn match_path(&self, path: &Path) -> RootMatch {
        let lex = normalize_lexical(path);
        if lex.escaped {
            return RootMatch::Escaped {
                path: path.to_path_buf(),
            };
        }
        let candidates = [
            (Target::MusicRoot, self.music.as_deref()),
            (Target::Pool, self.pool.as_deref()),
        ];
        let mut best: Option<(Target, &Path, PathBuf, usize, usize)> = None;
        for (target, root_opt) in candidates {
            let Some(root) = root_opt else {
                continue;
            };
            if let Ok(rel) = lex.path.strip_prefix(root) {
                let depth = root.components().count();
                let len = root.as_os_str().len();
                let replace = match &best {
                    None => true,
                    Some((_, _, _, best_depth, best_len)) => (depth, len) > (*best_depth, *best_len),
                };
                if replace {
                    best = Some((target, root, rel.to_path_buf(), depth, len));
                }
            }
        }
        match best {
            Some((target, root, rel, _, _)) => RootMatch::Under {
                target,
                root: root.to_path_buf(),
                rel,
            },
            None => RootMatch::Outside { normalized: lex.path },
        }
    }

    /// Returns the longest gated root containing `path`, or `None` if `path` is outside all gated
    /// roots or escapes via `..`.
    pub fn target_of(&self, path: &Path) -> Option<Target> {
        match self.match_path(path) {
            RootMatch::Under { target, .. } => Some(target),
            RootMatch::Outside { .. } | RootMatch::Escaped { .. } => None,
        }
    }
}

/// Resolves which gated root owns `path` using the live `MusicFolder` and optional pool root.
pub fn root_of(path: impl AsRef<Path>, music: &MusicFolder, pool: Option<&Path>) -> Option<Target> {
    Roots::from_music_folder(music, pool).target_of(path.as_ref())
}

#[derive(Debug, Clone)]
struct UnrootedEntry {
    id: u64,
    prefix: PathBuf,
}

/// Allowlist of folder prefixes outside every gated root (config folder, external hold folder,
/// external quarantine folder, explicit scratch folders).
pub struct UnrootedAllowlist {
    next_id: AtomicU64,
    entries: LazyLock<RwLock<Vec<UnrootedEntry>>>,
}

impl Default for UnrootedAllowlist {
    fn default() -> Self {
        Self::new()
    }
}

impl UnrootedAllowlist {
    pub const fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            entries: LazyLock::new(|| RwLock::new(Vec::new())),
        }
    }

    /// Temporarily registers `path` on the allowlist until the returned guard drops.
    pub fn allow(&self, path: impl AsRef<Path>) -> UnrootedGuard<'_> {
        let Some(prefix) = clean_root_opt(Some(path.as_ref())) else {
            return UnrootedGuard { list: self, id: 0 };
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.entries.write().push(UnrootedEntry { id, prefix });
        UnrootedGuard { list: self, id }
    }

    /// Permanently registers `path` on the allowlist (deduplicated). Used at server startup for
    /// the config directory and any configured external hold or quarantine directory.
    pub fn allow_permanent(&self, path: impl AsRef<Path>) {
        let Some(prefix) = clean_root_opt(Some(path.as_ref())) else {
            return;
        };
        let mut entries = self.entries.write();
        if entries.iter().any(|entry| entry.prefix == prefix) {
            return;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        entries.push(UnrootedEntry { id, prefix });
    }

    /// Whether `normalized` lies at or beneath any allowlisted unrooted prefix.
    pub fn contains(&self, normalized: &Path) -> bool {
        let entries = self.entries.read();
        entries
            .iter()
            .any(|entry| normalized.strip_prefix(&entry.prefix).is_ok())
    }

    fn remove(&self, id: u64) {
        if id == 0 {
            return;
        }
        let mut entries = self.entries.write();
        if let Some(pos) = entries.iter().position(|entry| entry.id == id) {
            entries.swap_remove(pos);
        }
    }
}

/// RAII registration removing an allowlisted unrooted prefix when dropped.
pub struct UnrootedGuard<'a> {
    list: &'a UnrootedAllowlist,
    id: u64,
}

impl Drop for UnrootedGuard<'_> {
    fn drop(&mut self) {
        self.list.remove(self.id);
    }
}

/// Process-wide allowlist of folders outside every gated root.
pub static UNROOTED: UnrootedAllowlist = UnrootedAllowlist::new();

static LIVE_ROOTS: LazyLock<RwLock<Roots>> = LazyLock::new(|| RwLock::new(Roots::empty()));

/// Publishes the process's live gated roots so `gate::unrooted` can refuse paths under any gated
/// root without requiring a `PassSet`.
pub fn set_live_roots(roots: Roots) {
    #[cfg(test)]
    assert!(
        roots.target_of(&std::env::temp_dir().join("a-test")).is_none(),
        "a test's gate covers the temp folder every other test keeps its files in: {roots:?}"
    );
    *LIVE_ROOTS.write() = roots;
}

/// Roots tests hold live beside `LIVE_ROOTS`. Every placement gate a test process builds publishes
/// its own roots over the last ones, so a test keeps its roots here, where no other gate moves them.
#[cfg(test)]
static HELD_ROOTS: RwLock<Vec<(u64, Roots)>> = RwLock::new(Vec::new());

/// The live gated roots `path` is judged by.
#[cfg(not(test))]
fn live_roots_for(_path: &Path) -> Roots {
    live_roots_snapshot()
}

/// The live gated roots `path` is judged by: the ones a test holds over it, else the process's.
#[cfg(test)]
fn live_roots_for(path: &Path) -> Roots {
    let held = HELD_ROOTS
        .read()
        .iter()
        .map(|(_, roots)| roots)
        .find(|roots| roots.target_of(path).is_some())
        .cloned();
    held.unwrap_or_else(live_roots_snapshot)
}

/// Where `path` lies among the process's live gated roots.
pub fn match_live_roots(path: &Path) -> RootMatch {
    live_roots_for(path).match_path(path)
}

/// Keeps a test's roots live until it drops.
#[cfg(test)]
pub struct LiveRootsGuard {
    id: u64,
}

#[cfg(test)]
impl Drop for LiveRootsGuard {
    fn drop(&mut self) {
        HELD_ROOTS.write().retain(|(id, _)| *id != self.id);
    }
}

/// Holds `roots` live for the paths under them until the returned guard drops.
#[cfg(test)]
pub fn set_live_roots_guard(roots: Roots) -> LiveRootsGuard {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    HELD_ROOTS.write().push((id, roots));
    LiveRootsGuard { id }
}

/// Sink installed by test harnesses to record gate invariant violations (undeclared `NeedsGate`
/// targets, escaped `..` paths, and unrooted operations outside `UNROOTED`).
pub type ViolationSink = Arc<dyn Fn(String) + Send + Sync>;

/// Non-`Clone` generation lease bound to one target, its checked root path, its open `RootDir`
/// handle, and the target's shared `lease_epoch` atomic.
pub struct GatePass {
    target: Target,
    root: PathBuf,
    root_dir: Arc<RootDir>,
    lease_epoch: Arc<AtomicU64>,
    issued_epoch: u64,
    roots: Roots,
    ops: Arc<dyn FileOps>,
    violations: Option<ViolationSink>,
}

impl fmt::Debug for GatePass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatePass")
            .field("target", &self.target)
            .field("root", &self.root)
            .field("issued_epoch", &self.issued_epoch)
            .field("current_epoch", &self.current_epoch())
            .finish()
    }
}

impl GatePass {
    /// Constructs a new `GatePass` from a passing check. Private to `services::gate` so callers
    /// outside the gate cannot mint passes.
    #[allow(dead_code)]
    pub(in crate::services::gate) fn new(
        target: Target,
        root: PathBuf,
        root_dir: Arc<RootDir>,
        lease_epoch: Arc<AtomicU64>,
        issued_epoch: u64,
    ) -> Self {
        let normalized_root = normalize_lexical(&root).path;
        let roots = Roots::empty().with_root(target, &normalized_root);
        Self {
            target,
            root: normalized_root,
            root_dir,
            lease_epoch,
            issued_epoch,
            roots,
            ops: Arc::new(RealFileOps),
            violations: None,
        }
    }

    #[allow(dead_code)]
    pub(in crate::services::gate) fn with_roots(mut self, roots: Roots) -> Self {
        self.roots = roots.with_root(self.target, &self.root);
        self
    }

    #[allow(dead_code)]
    pub(in crate::services::gate) fn with_file_ops(mut self, ops: Arc<dyn FileOps>) -> Self {
        self.ops = ops;
        self
    }

    #[allow(dead_code)]
    pub(in crate::services::gate) fn with_violations(mut self, violations: Option<ViolationSink>) -> Self {
        self.violations = violations;
        self
    }

    pub(in crate::services::gate) fn duplicate_for_child(&self) -> Self {
        Self {
            target: self.target,
            root: self.root.clone(),
            root_dir: Arc::clone(&self.root_dir),
            lease_epoch: Arc::clone(&self.lease_epoch),
            issued_epoch: self.issued_epoch,
            roots: self.roots.clone(),
            ops: Arc::clone(&self.ops),
            violations: self.violations.clone(),
        }
    }

    #[allow(dead_code)]
    pub(in crate::services::gate) fn bump_epoch(&self) {
        self.lease_epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub fn target(&self) -> Target {
        self.target
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn root_dir(&self) -> &Arc<RootDir> {
        &self.root_dir
    }

    pub fn issued_epoch(&self) -> u64 {
        self.issued_epoch
    }

    pub fn current_epoch(&self) -> u64 {
        self.lease_epoch.load(Ordering::Acquire)
    }

    pub fn is_stale(&self) -> bool {
        self.current_epoch() != self.issued_epoch
    }
}

/// Non-`Clone` post-commit pass handed back only by a placement's or reveal's commit move.
///
/// Operations borrowing `CommittedPass` skip the `lease_epoch` check while still running through
/// the root's `RootDir` handle and still advancing `lease_epoch` on a lost-disk error. It does not
/// implement `CreateAccess`, so it cannot create folders or license another commit move.
pub struct CommittedPass {
    target: Target,
    root: PathBuf,
    root_dir: Arc<RootDir>,
    lease_epoch: Arc<AtomicU64>,
    roots: Roots,
    ops: Arc<dyn FileOps>,
    violations: Option<ViolationSink>,
    extra_unrooted: Vec<PathBuf>,
    hooks: Option<Arc<WriteHooks>>,
}

impl fmt::Debug for CommittedPass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommittedPass")
            .field("target", &self.target)
            .field("root", &self.root)
            .finish()
    }
}

impl CommittedPass {
    pub fn target(&self) -> Target {
        self.target
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn root_dir(&self) -> &Arc<RootDir> {
        &self.root_dir
    }
}

/// Non-`Clone` set of at most one `GatePass` per target, carried into an outer loop's part and
/// forked to awaited children via `for_child`.
pub struct PassSet {
    passes: [Option<GatePass>; 2],
    roots: Roots,
    declared: Option<[bool; 2]>,
    extra_unrooted: Vec<PathBuf>,
    ops: Arc<dyn FileOps>,
    violations: Option<ViolationSink>,
    hooks: Option<Arc<WriteHooks>>,
}

impl fmt::Debug for PassSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PassSet")
            .field("music_root", &self.passes[Target::MusicRoot.index()])
            .field("pool", &self.passes[Target::Pool.index()])
            .field("roots", &self.roots)
            .finish()
    }
}

impl PassSet {
    /// Builds a `PassSet` from checked passes and the live `Roots` snapshot. Private to
    /// `services::gate`.
    #[allow(dead_code)]
    pub(in crate::services::gate) fn new(
        passes: impl IntoIterator<Item = GatePass>,
        mut roots: Roots,
    ) -> Self {
        let mut slots: [Option<GatePass>; 2] = [None, None];
        for pass in passes {
            let target = pass.target;
            roots = roots.with_root(target, &pass.root);
            slots[target.index()] = Some(pass);
        }
        Self {
            passes: slots,
            roots,
            declared: None,
            extra_unrooted: Vec::new(),
            ops: Arc::new(RealFileOps),
            violations: None,
            hooks: None,
        }
    }

    /// Attaches the music write hooks every operation through this pass set reports to.
    pub(in crate::services::gate) fn with_write_hooks(mut self, hooks: Option<Arc<WriteHooks>>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Builds an empty `PassSet` knowing `roots`. Private to `services::gate`.
    #[allow(dead_code)]
    pub(in crate::services::gate) fn empty(roots: Roots) -> Self {
        Self::new(std::iter::empty(), roots)
    }

    /// Replaces the `FileOps` seam used by operations borrowing this pass set.
    #[allow(dead_code)]
    pub(in crate::services::gate) fn with_file_ops(mut self, ops: Arc<dyn FileOps>) -> Self {
        self.ops = ops;
        self
    }

    #[cfg(test)]
    pub(crate) fn music_root_for_tests(
        root: &Path,
        lease_epoch: Arc<AtomicU64>,
        ops: Arc<dyn FileOps>,
    ) -> Self {
        let roots = Roots::new(root, None);
        let root_dir = Arc::new(RootDir::open(root).expect("open test root"));
        let issued_epoch = lease_epoch.load(Ordering::Acquire);
        let pass = GatePass::new(
            Target::MusicRoot,
            root.to_path_buf(),
            root_dir,
            lease_epoch,
            issued_epoch,
        )
        .with_file_ops(Arc::clone(&ops));
        Self::new([pass], roots).with_file_ops(ops)
    }

    /// Attaches a violation sink that records undeclared `NeedsGate`, escaped `..`, and unrooted
    /// refusals.
    #[allow(dead_code)]
    pub(in crate::services::gate) fn with_violations(mut self, violations: Option<ViolationSink>) -> Self {
        self.violations = violations;
        self
    }

    /// Declares the targets this part's outer loop expected to touch; a `NeedsGate` for any target
    /// outside this list records a violation when a sink is installed.
    #[allow(dead_code)]
    pub(in crate::services::gate) fn with_declared(
        mut self,
        targets: impl IntoIterator<Item = Target>,
    ) -> Self {
        let mut flags = [false, false];
        for target in targets {
            flags[target.index()] = true;
        }
        self.declared = Some(flags);
        self
    }

    /// Adds a local allowlisted unrooted prefix scoped to this pass set.
    #[allow(dead_code)]
    pub(in crate::services::gate) fn with_unrooted(mut self, path: impl AsRef<Path>) -> Self {
        if let Some(clean) = clean_root_opt(Some(path.as_ref())) {
            self.extra_unrooted.push(clean);
        }
        self
    }

    /// Adds multiple local allowlisted unrooted prefixes scoped to this pass set.
    #[allow(dead_code)]
    pub(crate) fn with_unrooted_paths<I, P>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        for path in paths {
            if let Some(clean) = clean_root_opt(Some(path.as_ref())) {
                self.extra_unrooted.push(clean);
            }
        }
        self
    }

    /// Forks this pass set for a child task spawned via the gate's child helper, sharing the same
    /// `Arc<RootDir>` handles and `lease_epoch` atomics.
    pub fn for_child(&self) -> Self {
        let slots = [
            self.passes[0].as_ref().map(GatePass::duplicate_for_child),
            self.passes[1].as_ref().map(GatePass::duplicate_for_child),
        ];
        Self {
            passes: slots,
            roots: self.roots.clone(),
            declared: self.declared,
            extra_unrooted: self.extra_unrooted.clone(),
            ops: Arc::clone(&self.ops),
            violations: self.violations.clone(),
            hooks: self.hooks.clone(),
        }
    }

    /// Forks a child pass set scoped solely to `Target::MusicRoot` (ignoring any `Target::Pool`
    /// prefix nested inside the music root). Used when bootstrapping the pool root folder inside
    /// `MusicRoot` before the pool marker exists.
    pub(crate) fn for_music_root_bootstrap(&self) -> Self {
        let music_pass = self.passes[Target::MusicRoot.index()]
            .as_ref()
            .map(GatePass::duplicate_for_child);
        let music_root = music_pass
            .as_ref()
            .map(|p| p.root().to_path_buf())
            .or_else(|| self.roots.path_for(Target::MusicRoot).map(Path::to_path_buf));
        Self {
            passes: [music_pass, None],
            roots: Roots {
                music: music_root,
                pool: None,
            },
            declared: Some([true, false]),
            extra_unrooted: self.extra_unrooted.clone(),
            ops: Arc::clone(&self.ops),
            violations: self.violations.clone(),
            hooks: self.hooks.clone(),
        }
    }

    pub fn get(&self, target: Target) -> Option<&GatePass> {
        self.passes[target.index()].as_ref()
    }

    pub fn root_for(&self, target: Target) -> Option<&Path> {
        self.get(target)
            .map(GatePass::root)
            .or_else(|| self.roots.path_for(target))
    }

    pub fn roots(&self) -> &Roots {
        &self.roots
    }

    pub fn len(&self) -> usize {
        self.passes.iter().filter(|p| p.is_some()).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Verifies that a path remembered from an earlier step (`previous_root`) has not been
    /// orphaned by `target` moving to a different root path. Returns `Err(RootMoved)` before any
    /// file operation runs if the target's root changed and `path` still points under the old root.
    pub fn check_root_moved(
        &self,
        target: Target,
        previous_root: impl AsRef<Path>,
        path: impl AsRef<Path>,
    ) -> Result<(), RootMoved> {
        let prev = normalize_lexical(previous_root.as_ref()).path;
        let Some(current) = self.root_for(target) else {
            return Ok(());
        };
        if prev == current {
            return Ok(());
        }
        let lex_path = normalize_lexical(path.as_ref()).path;
        if lex_path.strip_prefix(&prev).is_ok() && lex_path.strip_prefix(current).is_err() {
            return Err(RootMoved {
                target,
                previous: prev,
                current: current.to_path_buf(),
                path: path.as_ref().to_path_buf(),
            });
        }
        Ok(())
    }
}

mod private {
    pub trait Sealed {}
    impl Sealed for super::GatePass {}
    impl Sealed for super::PassSet {}
    impl Sealed for super::CommittedPass {}
}

#[doc(hidden)]
pub struct PassBinding<'a> {
    target: Target,
    root: &'a Path,
    root_dir: &'a Arc<RootDir>,
    lease_epoch: &'a Arc<AtomicU64>,
    issued_epoch: u64,
    skip_epoch_check: bool,
}

/// Sealed trait implemented by `GatePass`, `PassSet`, and `CommittedPass` for operations allowed
/// both before and after a placement's commit point.
pub trait GateAccess: private::Sealed {
    #[doc(hidden)]
    fn roots_view(&self) -> &Roots;
    #[doc(hidden)]
    fn binding_for(&self, target: Target) -> Option<PassBinding<'_>>;
    #[doc(hidden)]
    fn check_all_epochs(&self) -> Result<(), Target>;
    #[doc(hidden)]
    fn file_ops(&self) -> &Arc<dyn FileOps>;
    #[doc(hidden)]
    fn violation_sink(&self) -> Option<&ViolationSink>;
    #[doc(hidden)]
    fn is_target_declared(&self, target: Target) -> bool;
    #[doc(hidden)]
    fn extra_unrooted_prefixes(&self) -> &[PathBuf];
    /// Where music writes are reported, and the tag funnel's setup. None outside a pass set.
    #[doc(hidden)]
    fn write_hooks(&self) -> Option<&Arc<WriteHooks>> {
        None
    }
}

/// One change to a file or folder on a music, member or pool root, with the absolute path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MusicEvent {
    /// A handle opened to write was closed; `stat` is the file as it was closed.
    Wrote {
        path: PathBuf,
        stat: FileStat,
    },
    /// A file or folder was made.
    Created {
        path: PathBuf,
        stat: Option<FileStat>,
    },
    Moved {
        from: PathBuf,
        to: PathBuf,
        stat: Option<FileStat>,
    },
    Linked {
        path: PathBuf,
    },
    Removed {
        path: PathBuf,
        dir: bool,
    },
    /// Only the modification time changed.
    Touched {
        path: PathBuf,
    },
}

/// Takes the reports of music writes. Implementations return at once and never fail.
pub trait MusicReports: Send + Sync {
    fn report(&self, event: MusicEvent);
}

pub type MusicSink = Arc<dyn MusicReports>;

/// What a pass set carries for music writes: the sink, and the tag funnel's setup.
pub struct WriteHooks {
    pub sink: MusicSink,
    pub tags: Option<Arc<crate::services::gate::tag_commit::TagCommitEnv>>,
}

impl fmt::Debug for WriteHooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteHooks")
            .field("tags", &self.tags.is_some())
            .finish()
    }
}

fn report_at<A: GateAccess + ?Sized>(access: &A, event: impl FnOnce() -> Option<MusicEvent>) {
    if let Some(hooks) = access.write_hooks()
        && let Some(event) = event()
    {
        hooks.sink.report(event);
    }
}

impl MadeLocation {
    /// The absolute path of a location inside a gated root; None for unrooted paths.
    fn rooted_abs(&self) -> Option<PathBuf> {
        match self {
            MadeLocation::Rooted { root, rel, .. } => Some(root.join(rel)),
            MadeLocation::Unrooted { .. } => None,
        }
    }
}

/// Sealed marker trait implemented only by `GatePass` and `PassSet` (never `CommittedPass`) for
/// operations that create directories or establish a commit point.
pub trait CreateAccess: GateAccess {}

impl GateAccess for GatePass {
    fn roots_view(&self) -> &Roots {
        &self.roots
    }

    fn binding_for(&self, target: Target) -> Option<PassBinding<'_>> {
        if self.target == target {
            Some(PassBinding {
                target: self.target,
                root: &self.root,
                root_dir: &self.root_dir,
                lease_epoch: &self.lease_epoch,
                issued_epoch: self.issued_epoch,
                skip_epoch_check: false,
            })
        } else {
            None
        }
    }

    fn check_all_epochs(&self) -> Result<(), Target> {
        if self.is_stale() { Err(self.target) } else { Ok(()) }
    }

    fn file_ops(&self) -> &Arc<dyn FileOps> {
        &self.ops
    }

    fn violation_sink(&self) -> Option<&ViolationSink> {
        self.violations.as_ref()
    }

    fn is_target_declared(&self, target: Target) -> bool {
        self.target == target
    }

    fn extra_unrooted_prefixes(&self) -> &[PathBuf] {
        &[]
    }
}

impl CreateAccess for GatePass {}

impl GateAccess for PassSet {
    fn roots_view(&self) -> &Roots {
        &self.roots
    }

    fn binding_for(&self, target: Target) -> Option<PassBinding<'_>> {
        self.passes[target.index()].as_ref().map(|p| PassBinding {
            target: p.target,
            root: &p.root,
            root_dir: &p.root_dir,
            lease_epoch: &p.lease_epoch,
            issued_epoch: p.issued_epoch,
            skip_epoch_check: false,
        })
    }

    fn check_all_epochs(&self) -> Result<(), Target> {
        for pass in self.passes.iter().flatten() {
            if pass.is_stale() {
                return Err(pass.target);
            }
        }
        Ok(())
    }

    fn file_ops(&self) -> &Arc<dyn FileOps> {
        &self.ops
    }

    fn violation_sink(&self) -> Option<&ViolationSink> {
        self.violations.as_ref()
    }

    fn is_target_declared(&self, target: Target) -> bool {
        match self.declared {
            Some(flags) => flags[target.index()],
            None => self.passes[target.index()].is_some(),
        }
    }

    fn extra_unrooted_prefixes(&self) -> &[PathBuf] {
        &self.extra_unrooted
    }

    fn write_hooks(&self) -> Option<&Arc<WriteHooks>> {
        self.hooks.as_ref()
    }
}

impl CreateAccess for PassSet {}

impl GateAccess for CommittedPass {
    fn roots_view(&self) -> &Roots {
        &self.roots
    }

    fn binding_for(&self, target: Target) -> Option<PassBinding<'_>> {
        if self.target == target {
            Some(PassBinding {
                target: self.target,
                root: &self.root,
                root_dir: &self.root_dir,
                lease_epoch: &self.lease_epoch,
                issued_epoch: 0,
                skip_epoch_check: true,
            })
        } else {
            None
        }
    }

    fn check_all_epochs(&self) -> Result<(), Target> {
        Ok(())
    }

    fn file_ops(&self) -> &Arc<dyn FileOps> {
        &self.ops
    }

    fn violation_sink(&self) -> Option<&ViolationSink> {
        self.violations.as_ref()
    }

    fn is_target_declared(&self, target: Target) -> bool {
        self.target == target
    }

    fn extra_unrooted_prefixes(&self) -> &[PathBuf] {
        &self.extra_unrooted
    }

    fn write_hooks(&self) -> Option<&Arc<WriteHooks>> {
        self.hooks.as_ref()
    }
}

#[derive(Clone)]
enum MadeLocation {
    Rooted {
        target: Target,
        root: PathBuf,
        root_dir: Arc<RootDir>,
        lease_epoch: Arc<AtomicU64>,
        rel: PathBuf,
    },
    Unrooted {
        path: PathBuf,
    },
}

impl MadeLocation {
    fn as_op_path(&self) -> OpPath<'_> {
        match self {
            Self::Rooted { root_dir, rel, .. } => OpPath::Rooted { root: root_dir, rel },
            Self::Unrooted { path } => OpPath::Unrooted(path),
        }
    }

    fn parent_op_path(&self) -> Option<OpPath<'_>> {
        match self {
            Self::Rooted { root_dir, rel, .. } => Some(OpPath::Rooted {
                root: root_dir,
                rel: rel.parent().unwrap_or_else(|| Path::new("")),
            }),
            Self::Unrooted { path } => path.parent().map(OpPath::Unrooted),
        }
    }

    fn full_path(&self) -> PathBuf {
        match self {
            Self::Rooted { root, rel, .. } => {
                if rel.as_os_str().is_empty() {
                    root.clone()
                } else {
                    root.join(rel)
                }
            }
            Self::Unrooted { path } => path.clone(),
        }
    }

    fn map_err(&self, op: &'static str, err: OpError) -> GatedFsError {
        match self {
            Self::Rooted {
                target, lease_epoch, ..
            } => {
                if err.errno.is_lost_disk() {
                    lease_epoch.fetch_add(1, Ordering::AcqRel);
                }
                GatedFsError::RootFile(RootFileError {
                    target: *target,
                    errno: err.errno,
                    op,
                    path: self.full_path(),
                    source: err.io,
                })
            }
            Self::Unrooted { path } => GatedFsError::UnrootedIo {
                op,
                path: path.clone(),
                source: err.io,
            },
        }
    }

    fn bump_if_lost_disk(&self, errno: OsErrno) {
        if errno.is_lost_disk()
            && let Self::Rooted { lease_epoch, .. } = self
        {
            lease_epoch.fetch_add(1, Ordering::AcqRel);
        }
    }
}

/// Kind of filesystem change recorded by a `Made` receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MadeKind {
    File,
    /// A regular directory created by `create_dir` or `create_dir_all`; undone only when empty.
    Folder,
    /// A fresh staging job directory created by `make_job_folder`; undone recursively.
    JobFolder,
    Link,
    /// A file or folder moved from `from_rel` to `Made.rel`; undone without overwriting.
    Moved {
        from_rel: PathBuf,
        is_dir: bool,
    },
}

/// Receipt returned by every create, move, or link operation so `undo_create` and `undo_move` can
/// revert only what this call made, through the same `RootDir` handle, without an epoch check.
pub struct Made {
    pub rel: PathBuf,
    pub kind: MadeKind,
    pub target: Option<Target>,
    location: MadeLocation,
    from_location: Option<MadeLocation>,
    ops: Arc<dyn FileOps>,
}

impl fmt::Debug for Made {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Made")
            .field("rel", &self.rel)
            .field("kind", &self.kind)
            .field("target", &self.target)
            .finish()
    }
}

impl Made {
    /// Full normalized path of the created or moved destination.
    pub fn full_path(&self) -> PathBuf {
        self.location.full_path()
    }
}

fn record_violation(sink: Option<&ViolationSink>, message: String) {
    if let Some(sink) = sink {
        sink(message);
    }
}

fn is_unrooted_allowed<A: GateAccess + ?Sized>(access: &A, normalized: &Path) -> bool {
    if UNROOTED.contains(normalized) {
        return true;
    }
    access
        .extra_unrooted_prefixes()
        .iter()
        .any(|prefix| normalized.strip_prefix(prefix).is_ok())
}

fn resolve_location<A: GateAccess + ?Sized>(access: &A, path: &Path) -> Result<MadeLocation, GatedFsError> {
    match access.roots_view().match_path(path) {
        RootMatch::Escaped { path } => {
            record_violation(
                access.violation_sink(),
                format!("gated_fs refused path escaping root: {}", path.display()),
            );
            Err(GatedFsError::UnrootedRefused {
                path,
                reason: "path escapes root via parent directory segment",
            })
        }
        RootMatch::Under { target, rel, .. } => {
            let Some(binding) = access.binding_for(target) else {
                if !access.is_target_declared(target) {
                    record_violation(
                        access.violation_sink(),
                        format!(
                            "gated_fs op needed undeclared target {target} for {}",
                            path.display()
                        ),
                    );
                }
                return Err(GatedFsError::NeedsGate(target));
            };
            if !binding.skip_epoch_check
                && binding.lease_epoch.load(Ordering::Acquire) != binding.issued_epoch
            {
                return Err(GatedFsError::Stale(target));
            }
            Ok(MadeLocation::Rooted {
                target: binding.target,
                root: binding.root.to_path_buf(),
                root_dir: Arc::clone(binding.root_dir),
                lease_epoch: Arc::clone(binding.lease_epoch),
                rel,
            })
        }
        RootMatch::Outside { normalized } => {
            if is_unrooted_allowed(access, &normalized) {
                if let Err(stale_target) = access.check_all_epochs() {
                    return Err(GatedFsError::Stale(stale_target));
                }
                Ok(MadeLocation::Unrooted { path: normalized })
            } else {
                record_violation(
                    access.violation_sink(),
                    format!(
                        "gated_fs refused unrooted path outside UNROOTED allowlist: {}",
                        normalized.display()
                    ),
                );
                Err(GatedFsError::UnrootedRefused {
                    path: normalized,
                    reason: "path is outside all gated roots and not on UNROOTED allowlist",
                })
            }
        }
    }
}

fn normalize_link_error(ops: &dyn FileOps, from: &MadeLocation, to: &MadeLocation, err: OpError) -> OpError {
    if err.errno != OsErrno::Io {
        return err;
    }
    let Some(to_parent) = to.parent_op_path() else {
        return err;
    };
    if ops.stat_at(from.as_op_path()).is_ok() && ops.stat_at(to_parent).is_ok() {
        OpError::from_errno(OsErrno::NotSup)
    } else {
        err
    }
}

fn map_two_path_err(op: &'static str, from: &MadeLocation, to: &MadeLocation, err: OpError) -> GatedFsError {
    if err.errno.is_lost_disk() {
        from.bump_if_lost_disk(err.errno);
        to.bump_if_lost_disk(err.errno);
    }
    match (to, from) {
        (MadeLocation::Rooted { target, .. }, _) => GatedFsError::RootFile(RootFileError {
            target: *target,
            errno: err.errno,
            op,
            path: to.full_path(),
            source: err.io,
        }),
        (_, MadeLocation::Rooted { target, .. }) => GatedFsError::RootFile(RootFileError {
            target: *target,
            errno: err.errno,
            op,
            path: from.full_path(),
            source: err.io,
        }),
        (MadeLocation::Unrooted { path }, _) => GatedFsError::UnrootedIo {
            op,
            path: path.clone(),
            source: err.io,
        },
    }
}

fn make_receipt(
    location: MadeLocation,
    from_location: Option<MadeLocation>,
    kind: MadeKind,
    ops: &Arc<dyn FileOps>,
) -> Made {
    let (rel, target) = match &location {
        MadeLocation::Rooted { target, rel, .. } => (rel.clone(), Some(*target)),
        MadeLocation::Unrooted { path } => (path.clone(), None),
    };
    Made {
        rel,
        kind,
        target,
        location,
        from_location,
        ops: Arc::clone(ops),
    }
}

fn build_committed_pass<A: CreateAccess + ?Sized>(
    access: &A,
    dest: &MadeLocation,
) -> Result<CommittedPass, GatedFsError> {
    match dest {
        MadeLocation::Rooted {
            target,
            root,
            root_dir,
            lease_epoch,
            ..
        } => Ok(CommittedPass {
            target: *target,
            root: root.clone(),
            root_dir: Arc::clone(root_dir),
            lease_epoch: Arc::clone(lease_epoch),
            roots: access.roots_view().clone(),
            ops: Arc::clone(access.file_ops()),
            violations: access.violation_sink().cloned(),
            extra_unrooted: access.extra_unrooted_prefixes().to_vec(),
            hooks: access.write_hooks().cloned(),
        }),
        MadeLocation::Unrooted { path } => Err(GatedFsError::UnrootedRefused {
            path: path.clone(),
            reason: "commit move destination must lie inside a gated root",
        }),
    }
}

// ---------------------------------------------------------------------------
// Music file handles
// ---------------------------------------------------------------------------

/// An open file on a gated root (or an allowlisted unrooted path). A handle opened to write
/// reports its final stat to the pass set's sink when it is dropped or closed.
pub struct MusicFile {
    file: fs::File,
    report: Option<(MusicSink, PathBuf)>,
    staged: bool,
}

impl fmt::Debug for MusicFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MusicFile")
            .field("file", &self.file)
            .field("reports_to", &self.report.as_ref().map(|(_, path)| path))
            .field("staged", &self.staged)
            .finish()
    }
}

impl MusicFile {
    fn new<A: GateAccess + ?Sized>(access: &A, loc: &MadeLocation, file: fs::File, writes: bool) -> Self {
        let report = if writes {
            access
                .write_hooks()
                .zip(loc.rooted_abs())
                .map(|(hooks, abs)| (Arc::clone(&hooks.sink), abs))
        } else {
            None
        };
        let staged = loc.rooted_abs().is_some_and(|abs| is_octo_staged(&abs));
        Self { file, report, staged }
    }

    /// Syncs data and metadata and answers the file's stat as it is now.
    pub fn sync_and_stat(&self) -> io::Result<FileStat> {
        self.file.sync_all()?;
        Ok(stat_of_handle(&self.file))
    }

    /// Closes the handle, reporting its final stat, and answers that stat.
    pub fn close(mut self) -> io::Result<FileStat> {
        let stat = stat_of_handle(&self.file);
        if let Some((sink, path)) = self.report.take() {
            sink.report(MusicEvent::Wrote { path, stat });
        }
        Ok(stat)
    }

    /// Closes a handle that wrote nothing, with no write report, so the library is not asked to
    /// read a file that did not change.
    pub fn close_unwritten(mut self) {
        self.report = None;
    }

    /// The plain file, for a caller that hands it to an API taking `std::fs::File`. The write
    /// report is sent now, with the stat as it is now.
    pub fn into_std(mut self) -> fs::File {
        if let Some((sink, path)) = self.report.take() {
            sink.report(MusicEvent::Wrote {
                path,
                stat: stat_of_handle(&self.file),
            });
        }
        let file = self.file.try_clone().expect("duplicate a handle Octo holds open");
        drop(self);
        file
    }

    /// This handle as a target tag saves may write through, when its path is one of Octo's own
    /// staged copies (a name or folder starting with `.octo-`).
    pub fn into_staged(self) -> Result<StagedCopy, Self> {
        if self.staged {
            Ok(StagedCopy(self))
        } else {
            Err(self)
        }
    }
}

impl Drop for MusicFile {
    fn drop(&mut self) {
        if let Some((sink, path)) = self.report.take() {
            sink.report(MusicEvent::Wrote {
                path,
                stat: stat_of_handle(&self.file),
            });
        }
    }
}

impl std::ops::Deref for MusicFile {
    type Target = fs::File;
    fn deref(&self) -> &fs::File {
        &self.file
    }
}

impl io::Read for MusicFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}

impl io::Write for MusicFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl io::Seek for MusicFile {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

impl octo_media::tags::Truncate for MusicFile {
    fn truncate(&mut self, new_len: u64) -> io::Result<()> {
        self.file.set_len(new_len)
    }
}

impl octo_media::tags::Length for MusicFile {
    fn len(&self) -> io::Result<u64> {
        self.file.metadata().map(|m| m.len())
    }
}

/// One of Octo's own staged copies, open read-write: the only kind of music handle a tag save
/// may write through.
#[derive(Debug)]
pub struct StagedCopy(MusicFile);

impl StagedCopy {
    pub fn into_music_file(self) -> MusicFile {
        self.0
    }
    pub fn file(&self) -> &MusicFile {
        &self.0
    }
}

impl io::Read for StagedCopy {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}
impl io::Write for StagedCopy {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
impl io::Seek for StagedCopy {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}
impl octo_media::tags::Truncate for StagedCopy {
    fn truncate(&mut self, new_len: u64) -> io::Result<()> {
        octo_media::tags::Truncate::truncate(&mut self.0, new_len)
    }
}
impl octo_media::tags::Length for StagedCopy {
    fn len(&self) -> io::Result<u64> {
        octo_media::tags::Length::len(&self.0)
    }
}
impl octo_media::tags::SaveTarget for StagedCopy {}

/// Whether `abs` names one of Octo's own staged files: its name or a folder above it starts with
/// `.octo-`.
pub fn is_octo_staged(abs: &Path) -> bool {
    abs.components().any(|part| match part {
        Component::Normal(name) => name.to_string_lossy().starts_with(".octo-"),
        _ => false,
    })
}

fn stat_of_handle(file: &fs::File) -> FileStat {
    let meta = file.metadata().ok();
    FileStat::from_metadata(meta.as_ref())
}

/// How [`copy_for_edit`] made its copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyKind {
    /// The filesystem shares the blocks (`FICLONE`).
    Reflink,
    /// The bytes were streamed in 64 KiB pieces.
    Streamed,
}

/// Copies `from` to the new staged file `to` (its name starts with `.octo-edit-`), by reflink
/// where the filesystem has it and otherwise by a 64 KiB streaming copy, and answers the copy
/// open read-write. The caller's copy intent covers cleanup of a partial copy on error.
pub fn copy_for_edit<A: GateAccess + ?Sized>(
    access: &A,
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> Result<(StagedCopy, CopyKind), GatedFsError> {
    let from_loc = resolve_location(access, from.as_ref())?;
    let to_loc = resolve_location(access, to.as_ref())?;
    let ops = access.file_ops();
    let mut reader = ops
        .open_at(from_loc.as_op_path(), OpenMode::Read)
        .map_err(|err| from_loc.map_err("edit_copy_open_src", err))?;
    let writer = ops
        .open_at(to_loc.as_op_path(), OpenMode::CreateNewReadWrite)
        .map_err(|err| to_loc.map_err("edit_copy_open_dst", err))?;
    #[cfg(unix)]
    let cloned = unix::reflink(&reader, &writer);
    #[cfg(not(unix))]
    let cloned = portable::reflink(&reader, &writer);
    let kind = if cloned {
        CopyKind::Reflink
    } else {
        let mut writer_ref = &writer;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = match io::Read::read(&mut reader, &mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err(to_loc.map_err("edit_copy", OpError::from_io(e)));
                }
            };
            if let Err(e) = io::Write::write_all(&mut writer_ref, &buf[..n]) {
                return Err(to_loc.map_err("edit_copy", OpError::from_io(e)));
            }
        }
        CopyKind::Streamed
    };
    let file = MusicFile::new(access, &to_loc, writer, false);
    match file.into_staged() {
        Ok(staged) => Ok((staged, kind)),
        Err(_) => {
            let _ = ops.unlink_at(to_loc.as_op_path());
            Err(GatedFsError::UnrootedRefused {
                path: to.as_ref().to_path_buf(),
                reason: "an edit copy must be one of Octo's staged names",
            })
        }
    }
}

/// Opens one of Octo's own staged files read-write as a save target. Refused for any other path.
pub fn open_staged<A: GateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
) -> Result<StagedCopy, GatedFsError> {
    let file = open_read_write(access, path.as_ref())?;
    file.into_staged().map_err(|_| GatedFsError::UnrootedRefused {
        path: path.as_ref().to_path_buf(),
        reason: "only Octo's staged copies are saved through directly",
    })
}

// ---------------------------------------------------------------------------
// Moves, links, creates, writes, removes
// ---------------------------------------------------------------------------

/// Renames `from` to `to` through their passes' handles and returns a `Moved` receipt.
pub fn rename<A: GateAccess + ?Sized>(
    access: &A,
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> Result<Made, GatedFsError> {
    let from_loc = resolve_location(access, from.as_ref())?;
    let to_loc = resolve_location(access, to.as_ref())?;
    let ops = access.file_ops();
    let is_dir = ops
        .lstat_at(from_loc.as_op_path())
        .map(|st| st.is_dir())
        .unwrap_or(false);
    ops.rename_at(from_loc.as_op_path(), to_loc.as_op_path())
        .map_err(|err| map_two_path_err("rename", &from_loc, &to_loc, err))?;
    report_moved(access, &from_loc, &to_loc);
    let from_rel = match &from_loc {
        MadeLocation::Rooted { rel, .. } => rel.clone(),
        MadeLocation::Unrooted { path } => path.clone(),
    };
    Ok(make_receipt(
        to_loc,
        Some(from_loc),
        MadeKind::Moved { from_rel, is_dir },
        ops,
    ))
}

/// Moves a file only if the destination is free. No replacing fallback on unsupported disks.
pub(super) fn rename_noreplace(access: &PassSet, from: &Path, to: &Path) -> Result<(), GatedFsError> {
    let from = resolve_location(access, from)?;
    let to = resolve_location(access, to)?;
    access
        .file_ops()
        .rename_noreplace_at(from.as_op_path(), to.as_op_path())
        .map_err(|err| map_two_path_err("rename_noreplace", &from, &to, err))?;
    report_moved(access, &from, &to);
    Ok(())
}

fn report_moved<A: GateAccess + ?Sized>(access: &A, from: &MadeLocation, to: &MadeLocation) {
    report_at(access, || {
        let to_abs = to.rooted_abs();
        let from_abs = from.rooted_abs();
        let stat = access.file_ops().lstat_at(to.as_op_path()).ok();
        match (from_abs, to_abs) {
            (Some(from), Some(to)) => Some(MusicEvent::Moved { from, to, stat }),
            (None, Some(to)) => Some(MusicEvent::Created { path: to, stat }),
            (Some(from), None) => Some(MusicEvent::Removed {
                path: from,
                dir: false,
            }),
            (None, None) => None,
        }
    });
}

/// Performs a placement or reveal commit rename and returns both the receipt and a
/// `CommittedPass` for post-commit cleanup and sidecar writes on `to`'s root.
pub fn commit_rename<A: CreateAccess + ?Sized>(
    access: &A,
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> Result<(Made, CommittedPass), GatedFsError> {
    let from_loc = resolve_location(access, from.as_ref())?;
    let to_loc = resolve_location(access, to.as_ref())?;
    let committed = build_committed_pass(access, &to_loc)?;
    let ops = access.file_ops();
    let is_dir = ops
        .lstat_at(from_loc.as_op_path())
        .map(|st| st.is_dir())
        .unwrap_or(false);
    ops.rename_at(from_loc.as_op_path(), to_loc.as_op_path())
        .map_err(|err| map_two_path_err("commit_rename", &from_loc, &to_loc, err))?;
    report_moved(access, &from_loc, &to_loc);
    let from_rel = match &from_loc {
        MadeLocation::Rooted { rel, .. } => rel.clone(),
        MadeLocation::Unrooted { path } => path.clone(),
    };
    let made = make_receipt(to_loc, Some(from_loc), MadeKind::Moved { from_rel, is_dir }, ops);
    Ok((made, committed))
}

/// Creates a hard link at `to` pointing to `from` through their passes' handles.
pub fn hard_link<A: GateAccess + ?Sized>(
    access: &A,
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> Result<Made, GatedFsError> {
    let from_loc = resolve_location(access, from.as_ref())?;
    let to_loc = resolve_location(access, to.as_ref())?;
    let ops = access.file_ops();
    ops.link_at(from_loc.as_op_path(), to_loc.as_op_path())
        .map_err(|err| {
            let err = normalize_link_error(ops.as_ref(), &from_loc, &to_loc, err);
            map_two_path_err("hard_link", &from_loc, &to_loc, err)
        })?;
    report_at(access, || {
        to_loc.rooted_abs().map(|path| MusicEvent::Linked { path })
    });
    Ok(make_receipt(to_loc, None, MadeKind::Link, ops))
}

/// Performs a placement commit hard link and returns both the receipt and a `CommittedPass`.
pub fn commit_hard_link<A: CreateAccess + ?Sized>(
    access: &A,
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> Result<(Made, CommittedPass), GatedFsError> {
    let from_loc = resolve_location(access, from.as_ref())?;
    let to_loc = resolve_location(access, to.as_ref())?;
    let committed = build_committed_pass(access, &to_loc)?;
    let ops = access.file_ops();
    ops.link_at(from_loc.as_op_path(), to_loc.as_op_path())
        .map_err(|err| {
            let err = normalize_link_error(ops.as_ref(), &from_loc, &to_loc, err);
            map_two_path_err("commit_hard_link", &from_loc, &to_loc, err)
        })?;
    report_at(access, || {
        to_loc.rooted_abs().map(|path| MusicEvent::Linked { path })
    });
    let made = make_receipt(to_loc, None, MadeKind::Link, ops);
    Ok((made, committed))
}

/// Creates a symbolic link at `link_path` pointing to `link_target` through `link_path`'s handle.
pub fn symlink<A: GateAccess + ?Sized>(
    access: &A,
    link_target: impl AsRef<Path>,
    link_path: impl AsRef<Path>,
) -> Result<Made, GatedFsError> {
    let loc = resolve_location(access, link_path.as_ref())?;
    let ops = access.file_ops();
    ops.symlink_at(link_target.as_ref(), loc.as_op_path())
        .map_err(|err| loc.map_err("symlink", err))?;
    Ok(make_receipt(loc, None, MadeKind::Link, ops))
}

/// Copies `from` to `to`, opening both ends through their passes' handles (supporting cross-device
/// copies across roots or between an allowlisted unrooted path and a gated root).
pub fn copy<A: GateAccess + ?Sized>(
    access: &A,
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> Result<(u64, Made), GatedFsError> {
    let from_loc = resolve_location(access, from.as_ref())?;
    let to_loc = resolve_location(access, to.as_ref())?;
    let ops = access.file_ops();
    let mut reader = ops
        .open_at(from_loc.as_op_path(), OpenMode::Read)
        .map_err(|err| from_loc.map_err("copy_open_src", err))?;
    let mut writer = ops
        .open_at(to_loc.as_op_path(), OpenMode::CreateTrunc)
        .map_err(|err| to_loc.map_err("copy_open_dst", err))?;
    match io::copy(&mut reader, &mut writer) {
        Ok(bytes) => {
            report_at(access, || {
                to_loc.rooted_abs().map(|path| MusicEvent::Wrote {
                    path,
                    stat: FileStat::from_metadata(writer.metadata().ok().as_ref()),
                })
            });
            let made = make_receipt(to_loc, None, MadeKind::File, ops);
            Ok((bytes, made))
        }
        Err(io_err) => {
            let op_err = OpError::from_io(io_err);
            if !op_err.errno.is_lost_disk() {
                let _ = ops.unlink_at(to_loc.as_op_path());
            }
            Err(map_two_path_err("copy", &from_loc, &to_loc, op_err))
        }
    }
}

/// Creates a single directory through its pass's handle and returns a `Folder` receipt.
pub fn create_dir<A: CreateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
) -> Result<Made, GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    let ops = access.file_ops();
    ops.mkdir_at(loc.as_op_path(), 0o777)
        .map_err(|err| loc.map_err("create_dir", err))?;
    Ok(make_receipt(loc, None, MadeKind::Folder, ops))
}

/// Creates missing directory levels along `path` through its pass's handle, returning one `Folder`
/// receipt per level actually created and none for levels that already existed.
pub fn create_dir_all<A: CreateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
) -> Result<Vec<Made>, GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    let ops = access.file_ops();
    let mut made = Vec::new();
    match loc {
        MadeLocation::Rooted {
            target,
            root,
            root_dir,
            lease_epoch,
            rel,
        } => {
            let mut cur = PathBuf::new();
            for component in rel.components() {
                let Component::Normal(part) = component else {
                    continue;
                };
                cur.push(part);
                let step_loc = MadeLocation::Rooted {
                    target,
                    root: root.clone(),
                    root_dir: Arc::clone(&root_dir),
                    lease_epoch: Arc::clone(&lease_epoch),
                    rel: cur.clone(),
                };
                match ops.mkdir_at(step_loc.as_op_path(), 0o777) {
                    Ok(()) => {
                        made.push(make_receipt(step_loc, None, MadeKind::Folder, ops));
                    }
                    Err(err) if err.errno == OsErrno::Exist => {
                        let st = ops
                            .stat_at(step_loc.as_op_path())
                            .map_err(|stat_err| step_loc.map_err("create_dir_all", stat_err))?;
                        if !st.is_dir() {
                            return Err(step_loc.map_err("create_dir_all", err));
                        }
                    }
                    Err(err) => return Err(step_loc.map_err("create_dir_all", err)),
                }
            }
        }
        MadeLocation::Unrooted { path } => {
            let mut cur = PathBuf::new();
            for component in path.components() {
                cur.push(component.as_os_str());
                if matches!(component, Component::Prefix(_) | Component::RootDir) {
                    continue;
                }
                let step_loc = MadeLocation::Unrooted { path: cur.clone() };
                match ops.mkdir_at(step_loc.as_op_path(), 0o777) {
                    Ok(()) => {
                        made.push(make_receipt(step_loc, None, MadeKind::Folder, ops));
                    }
                    Err(err) if err.errno == OsErrno::Exist => {
                        let st = ops
                            .stat_at(step_loc.as_op_path())
                            .map_err(|stat_err| step_loc.map_err("create_dir_all", stat_err))?;
                        if !st.is_dir() {
                            return Err(step_loc.map_err("create_dir_all", err));
                        }
                    }
                    Err(err) => return Err(step_loc.map_err("create_dir_all", err)),
                }
            }
        }
    }
    Ok(made)
}

/// Creates a fresh unique staging job directory (refusing `EEXIST` with no receipt) and returns a
/// `JobFolder` receipt that `undo_create` removes recursively.
pub fn make_job_folder<A: CreateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
) -> Result<Made, GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    let ops = access.file_ops();
    ops.mkdir_at(loc.as_op_path(), 0o777)
        .map_err(|err| loc.map_err("make_job_folder", err))?;
    Ok(make_receipt(loc, None, MadeKind::JobFolder, ops))
}

/// Sets Unix permission bits on `path` through its pass's handle (`fchmodat` on Unix,
/// `set_permissions` on portable).
pub fn set_mode<A: GateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
    mode: u32,
) -> Result<(), GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    access
        .file_ops()
        .set_mode_at(loc.as_op_path(), mode)
        .map_err(|err| loc.map_err("set_mode", err))
}

/// Gives `file`, an edit copy Octo holds open, the owner, group and permission bits of `like`,
/// through the pass set's file seam (`fchown`, then `fchmod`, on Unix). The owner goes first,
/// since a change of owner can clear the set-id bits.
pub fn match_owner_and_mode<A: GateAccess + ?Sized>(
    access: &A,
    file: &fs::File,
    like: &FileStat,
) -> Result<(), OpError> {
    let ops = access.file_ops();
    ops.set_owner_of(file, like.uid, like.gid)?;
    ops.set_mode_of(file, like.mode & 0o7777)
}

/// Updates the modification timestamp of `path` through its pass's handle.
pub fn set_modified<A: GateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
    time: SystemTime,
) -> Result<(), GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    access
        .file_ops()
        .set_modified_at(loc.as_op_path(), time)
        .map_err(|err| loc.map_err("set_modified", err))?;
    report_at(access, || {
        loc.rooted_abs().map(|path| MusicEvent::Touched { path })
    });
    Ok(())
}

/// Creates or truncates a file through its pass's handle and returns the open file plus its
/// receipt.
pub fn create<A: GateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
) -> Result<(MusicFile, Made), GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    let ops = access.file_ops();
    let file = ops
        .open_at(loc.as_op_path(), OpenMode::CreateTrunc)
        .map_err(|err| loc.map_err("create", err))?;
    let file = MusicFile::new(access, &loc, file, true);
    Ok((file, make_receipt(loc, None, MadeKind::File, ops)))
}

/// Atomically creates a brand-new file (`O_CREAT | O_EXCL`), failing with `Exist` if present.
pub fn create_new<A: GateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
) -> Result<(MusicFile, Made), GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    let ops = access.file_ops();
    let file = ops
        .open_at(loc.as_op_path(), OpenMode::CreateNew)
        .map_err(|err| loc.map_err("create_new", err))?;
    let file = MusicFile::new(access, &loc, file, true);
    Ok((file, make_receipt(loc, None, MadeKind::File, ops)))
}

/// Writes `contents` to `path` (creating or truncating it) through its pass's handle.
pub fn write<A: GateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
    contents: &[u8],
) -> Result<Made, GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    let ops = access.file_ops();
    let mut file = ops
        .open_at(loc.as_op_path(), OpenMode::CreateTrunc)
        .map_err(|err| loc.map_err("write_open", err))?;
    if let Err(io_err) = file.write_all(contents) {
        return Err(loc.map_err("write", OpError::from_io(io_err)));
    }
    report_at(access, || {
        loc.rooted_abs().map(|path| MusicEvent::Wrote {
            path,
            stat: FileStat::from_metadata(file.metadata().ok().as_ref()),
        })
    });
    Ok(make_receipt(loc, None, MadeKind::File, ops))
}

/// Atomically persists `temp_path` onto `target_path` by renaming through their handles and
/// best-effort syncing the destination's parent directory.
pub fn persist<A: GateAccess + ?Sized>(
    access: &A,
    temp_path: impl AsRef<Path>,
    target_path: impl AsRef<Path>,
) -> Result<Made, GatedFsError> {
    let made = rename(access, temp_path, target_path.as_ref())?;
    if let Some(parent) = target_path.as_ref().parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = sync_dir(access, parent);
    }
    Ok(made)
}

static ATOMIC_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

const ATOMIC_TEMP_ATTEMPTS: usize = 8;

fn unique_atomic_temp_path(target_path: &Path) -> PathBuf {
    let pid = std::process::id();
    let seq = ATOMIC_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_os = target_path.as_os_str().to_os_string();
    tmp_os.push(format!(".octo-tmp-{pid}-{seq}"));
    PathBuf::from(tmp_os)
}

fn open_unique_atomic_temp<A: GateAccess + ?Sized>(
    access: &A,
    target_path: &Path,
    op_name: &'static str,
) -> Result<(MadeLocation, fs::File), GatedFsError> {
    let ops = access.file_ops();
    let mut last_err = None;
    for _ in 0..ATOMIC_TEMP_ATTEMPTS {
        let tmp_path = unique_atomic_temp_path(target_path);
        let tmp_loc = resolve_location(access, &tmp_path)?;
        match ops.open_at(tmp_loc.as_op_path(), OpenMode::CreateNew) {
            Ok(file) => return Ok((tmp_loc, file)),
            Err(err) if err.errno == OsErrno::Exist => {
                last_err = Some((tmp_loc, err));
            }
            Err(err) => return Err(tmp_loc.map_err(op_name, err)),
        }
    }
    let (tmp_loc, err) = last_err.expect("at least one attempt ran");
    Err(tmp_loc.map_err(op_name, err))
}

/// Writes `contents` to a unique temporary file beside `path`, syncs it to disk, renames it onto
/// `path` through the pass's handle, and best-effort syncs the parent directory.
pub fn write_atomic<A: GateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
    contents: &[u8],
) -> Result<Made, GatedFsError> {
    let target_path = path.as_ref();
    let dst_loc = resolve_location(access, target_path)?;
    let ops = access.file_ops();
    let (tmp_loc, mut file) = open_unique_atomic_temp(access, &dst_loc.full_path(), "write_atomic_open")?;

    if let Err(io_err) = file.write_all(contents).and_then(|()| file.sync_all()) {
        drop(file);
        let op_err = OpError::from_io(io_err);
        if !op_err.errno.is_lost_disk() {
            let _ = ops.unlink_at(tmp_loc.as_op_path());
        }
        return Err(tmp_loc.map_err("write_atomic_write", op_err));
    }
    drop(file);

    if let Err(err) = ops.rename_at(tmp_loc.as_op_path(), dst_loc.as_op_path()) {
        if !err.errno.is_lost_disk() {
            let _ = ops.unlink_at(tmp_loc.as_op_path());
        }
        return Err(map_two_path_err("write_atomic_rename", &tmp_loc, &dst_loc, err));
    }
    report_at(access, || {
        dst_loc.rooted_abs().map(|path| MusicEvent::Wrote {
            path,
            stat: FileStat::from_metadata(None).with_stat_from(ops.stat_at(dst_loc.as_op_path()).ok()),
        })
    });

    if let Some(parent) = target_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = sync_dir(access, parent);
    }

    let from_rel = match &tmp_loc {
        MadeLocation::Rooted { rel, .. } => rel.clone(),
        MadeLocation::Unrooted { path } => path.clone(),
    };
    Ok(make_receipt(
        dst_loc,
        Some(tmp_loc),
        MadeKind::Moved {
            from_rel,
            is_dir: false,
        },
        ops,
    ))
}

/// Copies `from` to a unique temporary file beside `to`, verifies the byte length, syncs it to
/// disk, renames it onto `to` through the pass's handle, and best-effort syncs the parent
/// directory.
pub fn copy_atomic<A: GateAccess + ?Sized>(
    access: &A,
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> Result<u64, GatedFsError> {
    let from_path = from.as_ref();
    let target_path = to.as_ref();
    let from_loc = resolve_location(access, from_path)?;
    let dst_loc = resolve_location(access, target_path)?;
    let ops = access.file_ops();

    let mut src = open_read(access, from_path)?;
    let expected_len = src
        .metadata()
        .map_err(|io_err| from_loc.map_err("copy_atomic_stat_src", OpError::from_io(io_err)))?
        .len();

    let (tmp_loc, mut dst) = open_unique_atomic_temp(access, &dst_loc.full_path(), "copy_atomic_open")?;

    let copied = match io::copy(&mut src, &mut dst) {
        Ok(bytes) if bytes != expected_len => {
            drop(dst);
            let _ = ops.unlink_at(tmp_loc.as_op_path());
            let io_err = io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("short copy: wrote {bytes} of {expected_len} bytes"),
            );
            return Err(map_two_path_err(
                "copy_atomic_copy",
                &from_loc,
                &dst_loc,
                OpError::from_io(io_err),
            ));
        }
        Ok(bytes) => bytes,
        Err(io_err) => {
            drop(dst);
            let op_err = OpError::from_io(io_err);
            if !op_err.errno.is_lost_disk() {
                let _ = ops.unlink_at(tmp_loc.as_op_path());
            }
            return Err(map_two_path_err("copy_atomic_copy", &from_loc, &dst_loc, op_err));
        }
    };

    if let Err(io_err) = dst.sync_all() {
        drop(dst);
        let op_err = OpError::from_io(io_err);
        if !op_err.errno.is_lost_disk() {
            let _ = ops.unlink_at(tmp_loc.as_op_path());
        }
        return Err(tmp_loc.map_err("copy_atomic_sync", op_err));
    }
    drop(dst);

    if let Err(err) = ops.rename_at(tmp_loc.as_op_path(), dst_loc.as_op_path()) {
        if !err.errno.is_lost_disk() {
            let _ = ops.unlink_at(tmp_loc.as_op_path());
        }
        return Err(map_two_path_err("copy_atomic_rename", &tmp_loc, &dst_loc, err));
    }

    report_at(access, || {
        dst_loc.rooted_abs().map(|path| MusicEvent::Wrote {
            path,
            stat: FileStat::from_metadata(None).with_stat_from(ops.stat_at(dst_loc.as_op_path()).ok()),
        })
    });

    if let Some(parent) = target_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = sync_dir(access, parent);
    }

    Ok(copied)
}

/// Removes a file or symlink through its pass's handle.
pub fn remove_file<A: GateAccess + ?Sized>(access: &A, path: impl AsRef<Path>) -> Result<(), GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    access
        .file_ops()
        .unlink_at(loc.as_op_path())
        .map_err(|err| loc.map_err("remove_file", err))?;
    report_at(access, || {
        loc.rooted_abs()
            .map(|path| MusicEvent::Removed { path, dir: false })
    });
    Ok(())
}

/// Removes an empty directory through its pass's handle. A folder downloads share is refused as
/// `NotEmpty` ([`is_shared_incoming_folder`]).
pub fn remove_dir<A: GateAccess + ?Sized>(access: &A, path: impl AsRef<Path>) -> Result<(), GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    if is_shared_incoming_folder(path.as_ref()) {
        return Err(loc.map_err("remove_dir", OpError::from_errno(OsErrno::NotEmpty)));
    }
    access
        .file_ops()
        .rmdir_at(loc.as_op_path())
        .map_err(|err| loc.map_err("remove_dir", err))?;
    report_at(access, || {
        loc.rooted_abs()
            .map(|path| MusicEvent::Removed { path, dir: true })
    });
    Ok(())
}

/// Recursively removes a directory tree through its pass's handle (without following symlinks).
pub fn remove_dir_all<A: GateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
) -> Result<(), GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    access
        .file_ops()
        .remove_dir_all_at(loc.as_op_path())
        .map_err(|err| loc.map_err("remove_dir_all", err))?;
    report_at(access, || {
        loc.rooted_abs()
            .map(|path| MusicEvent::Removed { path, dir: true })
    });
    Ok(())
}

/// Flushes directory entries at `path` to disk through its pass's handle.
pub fn sync_dir<A: GateAccess + ?Sized>(access: &A, path: impl AsRef<Path>) -> Result<(), GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    access
        .file_ops()
        .sync_dir_at(loc.as_op_path())
        .map_err(|err| loc.map_err("sync_dir", err))
}

// ---------------------------------------------------------------------------
// Handle-based reads
// ---------------------------------------------------------------------------

/// How many names the file at `path` has.
pub fn link_count<A: GateAccess + ?Sized>(access: &A, path: impl AsRef<Path>) -> Result<u64, GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    let file = access
        .file_ops()
        .open_at(loc.as_op_path(), OpenMode::Read)
        .map_err(|err| loc.map_err("link_count_open", err))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file
            .metadata()
            .map_err(|err| loc.map_err("link_count", OpError::from_io(err)))?;
        Ok(meta.nlink())
    }
    #[cfg(not(unix))]
    {
        drop(file);
        Ok(1)
    }
}

/// A fresh read of a regular file, with the stat of the handle rather than a possibly cached
/// directory entry. Only an absent name answers None.
pub(super) fn open_regular(
    access: &PassSet,
    path: &Path,
) -> Result<Option<(fs::File, FileStat)>, GatedFsError> {
    let loc = resolve_location(access, path)?;
    let file = match access
        .file_ops()
        .open_at(loc.as_op_path(), OpenMode::ReadNoFollow)
    {
        Ok(file) => file,
        Err(err) if err.errno == OsErrno::NoEnt => return Ok(None),
        Err(err) => return Err(loc.map_err("open_regular", err)),
    };
    let meta = file
        .metadata()
        .map_err(|err| loc.map_err("open_regular", OpError::from_io(err)))?;
    #[cfg(unix)]
    let unlinked = std::os::unix::fs::MetadataExt::nlink(&meta) == 0;
    #[cfg(not(unix))]
    let unlinked = false;
    if !meta.is_file() || meta.len() == 0 || unlinked {
        return Err(loc.map_err("open_regular", OpError::from_errno(OsErrno::Inval)));
    }
    Ok(Some((file, FileStat::from_metadata(Some(&meta)))))
}

/// Opens `path` read-only through its pass's handle.
pub fn open_read<A: GateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
) -> Result<fs::File, GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    access
        .file_ops()
        .open_at(loc.as_op_path(), OpenMode::Read)
        .map_err(|err| loc.map_err("open_read", err))
}

/// Opens `path` read-write through its pass's handle.
pub fn open_read_write<A: GateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
) -> Result<MusicFile, GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    let file = access
        .file_ops()
        .open_at(loc.as_op_path(), OpenMode::ReadWrite)
        .map_err(|err| loc.map_err("open_read_write", err))?;
    Ok(MusicFile::new(access, &loc, file, true))
}

/// Reads the full bytes of `path` through its pass's handle.
pub fn read<A: GateAccess + ?Sized>(access: &A, path: impl AsRef<Path>) -> Result<Vec<u8>, GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    let mut file = access
        .file_ops()
        .open_at(loc.as_op_path(), OpenMode::Read)
        .map_err(|err| loc.map_err("read_open", err))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .map_err(|io_err| loc.map_err("read", OpError::from_io(io_err)))?;
    Ok(buf)
}

/// Reads the full UTF-8 text of `path` through its pass's handle.
pub fn read_to_string<A: GateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
) -> Result<String, GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    let mut file = access
        .file_ops()
        .open_at(loc.as_op_path(), OpenMode::Read)
        .map_err(|err| loc.map_err("read_to_string_open", err))?;
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|io_err| loc.map_err("read_to_string", OpError::from_io(io_err)))?;
    Ok(text)
}

/// Reads metadata for `path` (following symlinks) through its pass's handle.
pub fn stat<A: GateAccess + ?Sized>(access: &A, path: impl AsRef<Path>) -> Result<FileStat, GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    access
        .file_ops()
        .stat_at(loc.as_op_path())
        .map_err(|err| loc.map_err("stat", err))
}

/// Reads metadata for `path` without following symlinks through its pass's handle.
pub fn lstat<A: GateAccess + ?Sized>(access: &A, path: impl AsRef<Path>) -> Result<FileStat, GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    access
        .file_ops()
        .lstat_at(loc.as_op_path())
        .map_err(|err| loc.map_err("lstat", err))
}

/// Returns whether `path` exists through its pass's handle, propagating non-`ENOENT` errors
/// (including stale passes and lost-disk errors) instead of answering `false`.
pub fn exists<A: GateAccess + ?Sized>(access: &A, path: impl AsRef<Path>) -> Result<bool, GatedFsError> {
    match stat(access, path) {
        Ok(_) => Ok(true),
        Err(err) if err.is_not_found() => Ok(false),
        Err(err) => Err(err),
    }
}

/// Returns whether `path` is an existing directory through its pass's handle.
pub fn is_dir<A: GateAccess + ?Sized>(access: &A, path: impl AsRef<Path>) -> Result<bool, GatedFsError> {
    match stat(access, path) {
        Ok(st) => Ok(st.is_dir()),
        Err(err) if err.is_not_found() => Ok(false),
        Err(err) => Err(err),
    }
}

/// Returns whether `path` is an existing regular file through its pass's handle.
pub fn is_file<A: GateAccess + ?Sized>(access: &A, path: impl AsRef<Path>) -> Result<bool, GatedFsError> {
    match stat(access, path) {
        Ok(st) => Ok(st.is_file()),
        Err(err) if err.is_not_found() => Ok(false),
        Err(err) => Err(err),
    }
}

/// Lists entries of directory `path` through its pass's handle.
pub fn read_dir<A: GateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
) -> Result<Vec<DirEntryInfo>, GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    access
        .file_ops()
        .read_dir_at(loc.as_op_path())
        .map_err(|err| loc.map_err("read_dir", err))
}

/// Reads the target of symlink `path` through its pass's handle.
pub fn read_link<A: GateAccess + ?Sized>(
    access: &A,
    path: impl AsRef<Path>,
) -> Result<PathBuf, GatedFsError> {
    let loc = resolve_location(access, path.as_ref())?;
    access
        .file_ops()
        .read_link_at(loc.as_op_path())
        .map_err(|err| loc.map_err("read_link", err))
}

// ---------------------------------------------------------------------------
// Receipt-based undo (never refused by a moved lease_epoch)
// ---------------------------------------------------------------------------

/// Reverts a create receipt through the receipt's own `RootDir` handle without checking
/// `lease_epoch`:
/// - `File` and `Link`: `unlink`
/// - `Folder`: `rmdir` (only when empty; leaves non-empty folders, and those downloads share, with
///   `NotEmpty`)
/// - `JobFolder`: recursive `remove_dir_all`
pub fn undo_create(made: &Made) -> Result<(), GatedFsError> {
    let op_path = made.location.as_op_path();
    match made.kind {
        MadeKind::File | MadeKind::Link => made
            .ops
            .unlink_at(op_path)
            .map_err(|err| made.location.map_err("undo_create_file", err)),
        MadeKind::Folder if is_shared_incoming_folder(&made.full_path()) => Err(made
            .location
            .map_err("undo_create_folder", OpError::from_errno(OsErrno::NotEmpty))),
        MadeKind::Folder => made
            .ops
            .rmdir_at(op_path)
            .map_err(|err| made.location.map_err("undo_create_folder", err)),
        MadeKind::JobFolder => made
            .ops
            .remove_dir_all_at(op_path)
            .map_err(|err| made.location.map_err("undo_create_job_folder", err)),
        MadeKind::Moved { .. } => Err(GatedFsError::InvalidReceipt {
            op: "undo_create",
            reason: "receipt is a move, not a create",
        }),
    }
}

fn dest_matches_hidden(ops: &Arc<dyn FileOps>, dest: &MadeLocation, hidden_id: Option<FileId>) -> bool {
    let Some(expected) = hidden_id else {
        return false;
    };
    match ops.lstat_at(dest.as_op_path()) {
        Ok(stat) => stat.id == Some(expected),
        Err(err) => {
            dest.bump_if_lost_disk(err.errno);
            false
        }
    }
}

/// Reverts a `Moved` receipt through its `RootDir` handle without checking `lease_epoch`, never
/// overwriting a file that landed at the original name meanwhile.
///
/// Order of steps:
/// 1. Read the hidden file's `(dev, ino)` identity before step 1.
/// 2. Try `rename_noreplace` (`renameat2(RENAME_NOREPLACE)`). On `EINVAL`/`ENOSYS`, fall through.
/// 3. For regular files, try `link` + `unlink` of the hidden name. On `EPERM`/`ENOTSUP`/`ENOSYS`,
///    fall through. When `link` succeeds and `unlink` fails, the original is already restored so
///    the undo reports `Ok(())` (advancing `lease_epoch` if `unlink` hit a lost-disk error).
/// 4. Under the caller's path claim, `lstat` the destination (refusing with `Exist` if occupied)
///    and then `rename`.
///
/// On `EEXIST` or `ENOENT` at any step, checks whether the destination already holds the hidden
/// file's `(dev, ino)` identity (a CIFS/NFS reconnect replay whose first call succeeded).
pub fn undo_move(made: &Made) -> Result<(), GatedFsError> {
    let MadeKind::Moved {
        is_dir: moved_dir, ..
    } = made.kind
    else {
        return Err(GatedFsError::InvalidReceipt {
            op: "undo_move",
            reason: "receipt is not a move",
        });
    };
    let Some(dest) = &made.from_location else {
        return Err(GatedFsError::InvalidReceipt {
            op: "undo_move",
            reason: "move receipt lacks its source location",
        });
    };
    let hidden = &made.location;
    let ops = &made.ops;

    // Step 0: read the hidden entry's identity before attempting the move back.
    let hidden_stat = ops
        .lstat_at(hidden.as_op_path())
        .map_err(|err| hidden.map_err("undo_move_lstat_hidden", err))?;
    let hidden_id = hidden_stat.id;
    let is_dir = moved_dir || hidden_stat.is_dir();

    // Step 1: atomic rename without replacement (ext4, xfs, btrfs, tmpfs, CIFS).
    match ops.rename_noreplace_at(hidden.as_op_path(), dest.as_op_path()) {
        Ok(()) => return Ok(()),
        Err(err) if matches!(err.errno, OsErrno::Exist | OsErrno::NoEnt) => {
            if dest_matches_hidden(ops, dest, hidden_id) {
                return Ok(());
            }
            return Err(map_two_path_err("undo_move_noreplace", hidden, dest, err));
        }
        Err(err) if matches!(err.errno, OsErrno::Inval | OsErrno::NoSys | OsErrno::NotSup) => {}
        Err(err) => return Err(map_two_path_err("undo_move_noreplace", hidden, dest, err)),
    }

    // Step 2: atomic link + unlink for files (NFS, FUSE with LINK, portable backend).
    if !is_dir {
        match ops
            .link_at(hidden.as_op_path(), dest.as_op_path())
            .map_err(|err| normalize_link_error(ops.as_ref(), hidden, dest, err))
        {
            Ok(()) => {
                if let Err(uerr) = ops.unlink_at(hidden.as_op_path()) {
                    hidden.bump_if_lost_disk(uerr.errno);
                    tracing::warn!(
                        "undo_move restored {} but could not remove hidden link {}: {}",
                        dest.full_path().display(),
                        hidden.full_path().display(),
                        uerr.io
                    );
                }
                return Ok(());
            }
            Err(err) if err.errno == OsErrno::Exist => {
                if dest_matches_hidden(ops, dest, hidden_id) {
                    if let Err(uerr) = ops.unlink_at(hidden.as_op_path()) {
                        hidden.bump_if_lost_disk(uerr.errno);
                    }
                    return Ok(());
                }
                return Err(map_two_path_err("undo_move_link", hidden, dest, err));
            }
            Err(err) if err.errno == OsErrno::NoEnt => {
                if dest_matches_hidden(ops, dest, hidden_id) {
                    return Ok(());
                }
                return Err(map_two_path_err("undo_move_link", hidden, dest, err));
            }
            Err(err) if matches!(err.errno, OsErrno::Perm | OsErrno::NotSup | OsErrno::NoSys) => {}
            Err(err) => return Err(map_two_path_err("undo_move_link", hidden, dest, err)),
        }
    }

    // Step 3: stat-then-rename under the caller's path claim (directories, or FUSE/CIFS shares
    // without hard links).
    match ops.lstat_at(dest.as_op_path()) {
        Ok(dest_stat) => {
            if hidden_id.is_some() && dest_stat.id == hidden_id {
                if let Err(uerr) = ops.unlink_at(hidden.as_op_path()) {
                    hidden.bump_if_lost_disk(uerr.errno);
                }
                return Ok(());
            }
            return Err(map_two_path_err(
                "undo_move_stat_dest",
                hidden,
                dest,
                OpError::from_errno(OsErrno::Exist),
            ));
        }
        Err(err) if err.errno == OsErrno::NoEnt => {}
        Err(err) => return Err(dest.map_err("undo_move_stat_dest", err)),
    }

    match ops.rename_at(hidden.as_op_path(), dest.as_op_path()) {
        Ok(()) => Ok(()),
        Err(err)
            if matches!(err.errno, OsErrno::Exist | OsErrno::NoEnt)
                && dest_matches_hidden(ops, dest, hidden_id) =>
        {
            Ok(())
        }
        Err(err) => Err(map_two_path_err("undo_move_rename", hidden, dest, err)),
    }
}

// ---------------------------------------------------------------------------
// Blocking-thread runners for unrooted (config/external) and gated operations
// ---------------------------------------------------------------------------

/// Runs a filesystem closure on a blocking thread for an allowlisted unrooted path (config folder,
/// external hold or quarantine folder), checking against the live gated roots snapshot. Refuses
/// any path under a gated root or outside `UNROOTED`.
pub async fn unrooted<T, F>(path: impl AsRef<Path>, op: F) -> Result<T, GatedFsError>
where
    T: Send + 'static,
    F: FnOnce(&Path) -> io::Result<T> + Send + 'static,
{
    let roots = live_roots_for(path.as_ref());
    unrooted_with_roots(&roots, path, None, op).await
}

/// Runs a filesystem closure on a blocking thread for an allowlisted unrooted path against an
/// explicit `Roots` snapshot and optional `ViolationSink`.
pub async fn unrooted_with_roots<T, F>(
    roots: &Roots,
    path: impl AsRef<Path>,
    violations: Option<&ViolationSink>,
    op: F,
) -> Result<T, GatedFsError>
where
    T: Send + 'static,
    F: FnOnce(&Path) -> io::Result<T> + Send + 'static,
{
    let normalized = match roots.match_path(path.as_ref()) {
        RootMatch::Escaped { path } => {
            record_violation(
                violations,
                format!("gate::unrooted refused escaped path: {}", path.display()),
            );
            return Err(GatedFsError::UnrootedRefused {
                path,
                reason: "path escapes root via parent directory segment",
            });
        }
        RootMatch::Under { target, .. } => {
            let p = path.as_ref().to_path_buf();
            record_violation(
                violations,
                format!(
                    "gate::unrooted called for path under gated root {target}: {}",
                    p.display()
                ),
            );
            return Err(GatedFsError::UnrootedRefused {
                path: p,
                reason: "path lies under a gated root; use gated_fs with a GatePass",
            });
        }
        RootMatch::Outside { normalized } => {
            if !UNROOTED.contains(&normalized) {
                record_violation(
                    violations,
                    format!(
                        "gate::unrooted refused path outside UNROOTED allowlist: {}",
                        normalized.display()
                    ),
                );
                return Err(GatedFsError::UnrootedRefused {
                    path: normalized,
                    reason: "path is not on UNROOTED allowlist",
                });
            }
            normalized
        }
    };

    let op_path = normalized.clone();
    match tokio::task::spawn_blocking(move || op(&op_path)).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(source)) => Err(GatedFsError::UnrootedIo {
            op: "unrooted",
            path: normalized,
            source,
        }),
        Err(join_err) => Err(GatedFsError::UnrootedIo {
            op: "unrooted_join",
            path: normalized,
            source: io::Error::other(join_err),
        }),
    }
}

/// Offloads a synchronous `gated_fs` closure onto a Tokio blocking thread.
pub async fn run_blocking<T, F>(op: F) -> Result<T, GatedFsError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, GatedFsError> + Send + 'static,
{
    match tokio::task::spawn_blocking(op).await {
        Ok(result) => result,
        Err(join_err) => Err(GatedFsError::UnrootedIo {
            op: "run_blocking",
            path: PathBuf::new(),
            source: io::Error::other(join_err),
        }),
    }
}

impl GatedFsError {
    /// Converts this gated filesystem error into an [`io::Error`], preserving the underlying I/O
    /// error kind whenever one is present.
    pub fn into_io_error(self) -> io::Error {
        match self {
            GatedFsError::RootFile(err) => err.source,
            GatedFsError::UnrootedIo { source, .. } => source,
            other => io::Error::new(io::ErrorKind::PermissionDenied, other.to_string()),
        }
    }
}

/// Returns a cloned snapshot of the process's live gated roots.
pub fn live_roots_snapshot() -> Roots {
    LIVE_ROOTS.read().clone()
}

fn check_unrooted_path(
    roots: &Roots,
    path: &Path,
    violations: Option<&ViolationSink>,
) -> Result<PathBuf, GatedFsError> {
    match roots.match_path(path) {
        RootMatch::Escaped { path } => {
            record_violation(
                violations,
                format!("gate::unrooted refused escaped path: {}", path.display()),
            );
            Err(GatedFsError::UnrootedRefused {
                path,
                reason: "path escapes root via parent directory segment",
            })
        }
        RootMatch::Under { target, .. } => {
            let p = path.to_path_buf();
            record_violation(
                violations,
                format!(
                    "gate::unrooted called for path under gated root {target}: {}",
                    p.display()
                ),
            );
            Err(GatedFsError::UnrootedRefused {
                path: p,
                reason: "path lies under a gated root; use gated_fs with a GatePass",
            })
        }
        RootMatch::Outside { normalized } => {
            if !UNROOTED.contains(&normalized) {
                record_violation(
                    violations,
                    format!(
                        "gate::unrooted refused path outside UNROOTED allowlist: {}",
                        normalized.display()
                    ),
                );
                return Err(GatedFsError::UnrootedRefused {
                    path: normalized,
                    reason: "path is not on UNROOTED allowlist",
                });
            }
            Ok(normalized)
        }
    }
}

fn check_live_unrooted_path(path: &Path) -> Result<PathBuf, GatedFsError> {
    check_unrooted_path(&live_roots_for(path), path, None)
}

/// Runs a synchronous filesystem closure for an allowlisted unrooted path against an explicit
/// [`Roots`] snapshot and optional [`ViolationSink`]. Refuses any path under a gated root or
/// outside [`UNROOTED`].
pub fn unrooted_sync_with_roots<T, F>(
    roots: &Roots,
    path: impl AsRef<Path>,
    violations: Option<&ViolationSink>,
    op: F,
) -> Result<T, GatedFsError>
where
    F: FnOnce(&Path) -> io::Result<T>,
{
    let normalized = check_unrooted_path(roots, path.as_ref(), violations)?;
    op(&normalized).map_err(|source| GatedFsError::UnrootedIo {
        op: "unrooted_sync",
        path: normalized,
        source,
    })
}

/// Runs a synchronous filesystem closure for an allowlisted unrooted path against the live gated
/// roots snapshot. Refuses any path under a gated root or outside [`UNROOTED`].
pub fn unrooted_sync<T, F>(path: impl AsRef<Path>, op: F) -> Result<T, GatedFsError>
where
    F: FnOnce(&Path) -> io::Result<T>,
{
    let roots = live_roots_for(path.as_ref());
    unrooted_sync_with_roots(&roots, path, None, op)
}

/// Creates directory levels for an allowlisted unrooted folder.
pub fn unrooted_create_dir_all(path: impl AsRef<Path>) -> Result<(), GatedFsError> {
    unrooted_sync(path, |p| fs::create_dir_all(p))
}

/// Removes an allowlisted unrooted empty folder, refusing the ones downloads share as [`remove_dir`]
/// does.
pub fn unrooted_remove_dir(path: impl AsRef<Path>) -> Result<(), GatedFsError> {
    unrooted_sync(path, |p| {
        if is_shared_incoming_folder(p) {
            return Err(io::ErrorKind::DirectoryNotEmpty.into());
        }
        fs::remove_dir(p)
    })
}

/// Writes `contents` to an allowlisted unrooted file path.
pub fn unrooted_write(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> Result<(), GatedFsError> {
    let bytes = contents.as_ref();
    unrooted_sync(path, |p| fs::write(p, bytes))
}

/// Renames `from` to `to` when both endpoints are allowlisted unrooted paths.
pub fn unrooted_rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<(), GatedFsError> {
    let from_norm = check_live_unrooted_path(from.as_ref())?;
    let to_norm = check_live_unrooted_path(to.as_ref())?;
    fs::rename(&from_norm, &to_norm).map_err(|source| GatedFsError::UnrootedIo {
        op: "unrooted_rename",
        path: to_norm,
        source,
    })
}

/// Copies `from` to `to` when both endpoints are allowlisted unrooted paths.
pub fn unrooted_copy(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<u64, GatedFsError> {
    let from_norm = check_live_unrooted_path(from.as_ref())?;
    let to_norm = check_live_unrooted_path(to.as_ref())?;
    fs::copy(&from_norm, &to_norm).map_err(|source| GatedFsError::UnrootedIo {
        op: "unrooted_copy",
        path: to_norm,
        source,
    })
}

/// Removes an allowlisted unrooted file.
pub fn unrooted_remove_file(path: impl AsRef<Path>) -> Result<(), GatedFsError> {
    unrooted_sync(path, |p| fs::remove_file(p))
}

/// Updates the modification time of an allowlisted unrooted file without truncating it.
pub fn unrooted_set_modified(path: impl AsRef<Path>, time: SystemTime) -> Result<(), GatedFsError> {
    unrooted_sync(path, |p| {
        let file = fs::File::options().write(true).open(p)?;
        file.set_modified(time)
    })
}

/// Async counterpart of [`unrooted_create_dir_all`].
pub async fn unrooted_create_dir_all_async(path: impl AsRef<Path>) -> Result<(), GatedFsError> {
    let normalized = check_live_unrooted_path(path.as_ref())?;
    tokio::fs::create_dir_all(&normalized)
        .await
        .map_err(|source| GatedFsError::UnrootedIo {
            op: "unrooted_create_dir_all_async",
            path: normalized,
            source,
        })
}

/// Async counterpart of [`unrooted_rename`].
pub async fn unrooted_rename_async(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<(), GatedFsError> {
    let from_norm = check_live_unrooted_path(from.as_ref())?;
    let to_norm = check_live_unrooted_path(to.as_ref())?;
    tokio::fs::rename(&from_norm, &to_norm)
        .await
        .map_err(|source| GatedFsError::UnrootedIo {
            op: "unrooted_rename_async",
            path: to_norm,
            source,
        })
}

/// Async counterpart of [`unrooted_remove_file`].
pub async fn unrooted_remove_file_async(path: impl AsRef<Path>) -> Result<(), GatedFsError> {
    let normalized = check_live_unrooted_path(path.as_ref())?;
    tokio::fs::remove_file(&normalized)
        .await
        .map_err(|source| GatedFsError::UnrootedIo {
            op: "unrooted_remove_file_async",
            path: normalized,
            source,
        })
}

/// Creates or truncates an allowlisted unrooted file asynchronously.
pub async fn unrooted_create_file_async(path: impl AsRef<Path>) -> Result<tokio::fs::File, GatedFsError> {
    let normalized = check_live_unrooted_path(path.as_ref())?;
    tokio::fs::File::create(&normalized)
        .await
        .map_err(|source| GatedFsError::UnrootedIo {
            op: "unrooted_create_file_async",
            path: normalized,
            source,
        })
}
