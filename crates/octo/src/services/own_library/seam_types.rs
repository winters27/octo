//! The types of the counted filesystem seam every call on a library root goes through. The seam
//! itself, its slots, watchdog and breaker, and the real and test filesystems build on these.

use std::io::{self, Read, Seek};

use octo_library::LibPath;

use super::kinds::named;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FsKind {
    File,
    Dir,
    Symlink,
    Other,
}

/// A file's stat, times in nanoseconds since the Unix epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FsStat {
    pub kind: FsKind,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    /// The birth time, where the filesystem reports one.
    pub birth_ns: Option<i64>,
    pub dev: u64,
    pub ino: u64,
}

/// A device or inode number as the store keeps it: the same 64 bits as a signed integer.
pub fn to_stored(number: u64) -> i64 {
    i64::from_ne_bytes(number.to_ne_bytes())
}

pub fn from_stored(number: i64) -> u64 {
    u64::from_ne_bytes(number.to_ne_bytes())
}

/// One name a listing found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsEntry {
    pub name: LibPath,
    /// The kind the listing reported, when it reported one.
    pub kind: Option<FsKind>,
    /// Inline stat metadata gathered during directory listing when available (avoids per-file
    /// `stat` round-trips during walks). Always `None` for symlinks so link targets are resolved.
    pub stat: Option<FsStat>,
}

/// An open file; each read and seek on it is one counted call.
pub trait FsFile: Read + Seek + Send {
    fn stat(&self) -> io::Result<FsStat>;
}

/// What the root's filesystem keeps, judged from the mount table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountFacts {
    pub fs_type: String,
    /// Whether a rename keeps a file's inode (not FUSE).
    pub inodes_kept_across_renames: bool,
    pub birth_times: bool,
}

impl MountFacts {
    /// Returns `false` for network or FUSE mounts where recursive `inotify` watches either do not
    /// fire on remote changes or add thousands of wasted kernel/FUSE round-trips per scan.
    pub fn supports_local_watch(&self) -> bool {
        let fs = self.fs_type.trim().to_ascii_lowercase();
        if fs.is_empty() {
            return true;
        }
        !(fs.starts_with("fuse")
            || fs.starts_with("cifs")
            || fs.starts_with("smb")
            || fs.starts_with("nfs")
            || fs.starts_with("davfs")
            || fs.starts_with("rclone")
            || fs == "sshfs"
            || fs == "9p")
    }
}

/// One library root's filesystem, paths relative to the root.
pub trait RootFs: Send + Sync + 'static {
    fn list(&self, dir: &LibPath) -> io::Result<Vec<FsEntry>>;
    /// Follows symbolic links.
    fn stat(&self, path: &LibPath) -> io::Result<FsStat>;
    fn lstat(&self, path: &LibPath) -> io::Result<FsStat>;
    fn open(&self, path: &LibPath) -> io::Result<Box<dyn FsFile>>;
    /// Adds a non-recursive watch on one folder; the watcher owns how its events arrive.
    fn watch(&self, dir: &LibPath) -> io::Result<()>;
    fn mount_facts(&self) -> io::Result<MountFacts>;
    /// Resolves a folder's canonical path on platforms/filesystems where `(dev, ino)` is `(0, 0)`
    /// (such as Windows), used for symlink-loop detection without rejecting valid symlinks.
    fn canonical_path(&self, _path: &LibPath) -> io::Result<Option<std::path::PathBuf>> {
        Ok(None)
    }
    /// True when filesystem calls target a real OS directory and gate checks must execute relative
    /// to an opened `RootDir` descriptor rather than joining paths from `/`.
    fn uses_root_dir(&self) -> bool {
        false
    }
}

named! {
    /// Who holds a slot of the root.
    SlotClass {
        Pass = "pass",
        Ingest = "ingest",
        Probe = "probe",
    }
}

named! {
    /// The kinds of call a strike counts against.
    CallKind {
        List = "list",
        Stat = "stat",
        Read = "read",
    }
}

pub const PASS_SLOTS: usize = 6;
pub const INGEST_SLOTS: usize = 1;
pub const PROBE_SLOTS: usize = 1;
pub const ROOT_SLOTS: usize = 8;

const _: () = assert!(PASS_SLOTS + INGEST_SLOTS + PROBE_SLOTS == ROOT_SLOTS);

#[derive(Debug, thiserror::Error)]
pub enum SeamError {
    /// The breaker is open, or every slot the caller may use is held by a call past the watchdog.
    #[error("the music folder is not answering")]
    Wait,
    /// The call ran past the watchdog; it holds a strike of its kind until it returns.
    #[error("a {} call ran past the watchdog", .kind.name())]
    TimedOut { kind: CallKind },
    #[error("the parse ran past its deadline")]
    ParseDeadline,
    /// The read panicked; caught on its reader thread.
    #[error("the read failed unexpectedly")]
    Panicked,
    #[error(transparent)]
    Io(#[from] io::Error),
}
