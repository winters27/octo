//! Everything the store asks of the machine, behind one trait so tests can script it.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

/// A file's size and last change time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub len: u64,
    /// Nanoseconds since the Unix epoch, as the file system keeps them.
    pub modified_ns: u128,
}

/// Who this server is, for the holder record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub host: String,
    pub boot_id: String,
    pub pid: u32,
    pub start_ticks: u64,
}

/// A held lock on the lock file. Dropping it releases the lock.
pub trait LockHandle: Send {
    /// Replaces the lock file's text with `record`.
    fn write_record(&mut self, record: &[u8]) -> io::Result<()>;
}

/// The answer to a lock request.
pub enum LockTry {
    /// Locked; hold the handle for as long as the store is open.
    Locked(Box<dyn LockHandle>),
    /// Another open file holds the lock.
    Held,
    /// The folder takes no locks (the reason).
    Unsupported(String),
    /// Not Linux: no lock is taken and no owner file is kept.
    NotLinux,
    /// The lock file could not be opened.
    Failed(io::Error),
}

/// The machine, as the store sees it. Every call may block; the keeper bounds each one.
pub trait StoreHost: Send + Sync + 'static {
    /// The text of `/proc/self/mountinfo`.
    fn mountinfo(&self) -> io::Result<String>;
    /// `path` resolved to an absolute path with no links.
    fn canonical(&self, path: &Path) -> io::Result<PathBuf>;
    /// Whether `path` can be seen from here.
    fn visible(&self, path: &str) -> bool;
    /// Asks for the lock on `path` without waiting for another holder.
    fn try_lock(&self, path: &Path) -> LockTry;
    fn identity(&self) -> Identity;
    /// Milliseconds on a clock that counts time asleep and ignores wall clock changes.
    fn boot_ms(&self) -> u64;
    /// Creates `path`, failing with `AlreadyExists` when it is there, and writes `bytes` to it.
    fn create_new(&self, path: &Path, bytes: &[u8]) -> io::Result<()>;
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;
    /// Writes `bytes` over the start of the existing file `path` (never creating it) and syncs it.
    fn overwrite(&self, path: &Path, bytes: &[u8]) -> io::Result<()>;
    fn exists(&self, path: &Path) -> io::Result<bool>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    /// Makes `to` a hard link to `from`, failing with `AlreadyExists` when `to` is there.
    fn link(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove(&self, path: &Path) -> io::Result<()>;
    /// The file names in `dir`.
    fn list(&self, dir: &Path) -> io::Result<Vec<String>>;
    fn size(&self, path: &Path) -> io::Result<u64>;
    /// The size and change time of `path`, read through an open of the file so a network folder answers fresh; None
    /// when it is not there.
    fn stamp(&self, path: &Path) -> io::Result<Option<FileStamp>>;
    /// Up to the first `len` bytes of `path`.
    fn head(&self, path: &Path, len: usize) -> io::Result<Vec<u8>>;
    /// Makes the names in `dir` (a created or renamed file) durable.
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
    /// An error the generation copy's step `step` (counted from 1) answers instead of copying, so a test can make a
    /// copy meet a full disk; a real host answers none and every step copies.
    fn copy_step_fault(&self, _step: u32) -> Option<rusqlite::Error> {
        None
    }
    /// Called between a write's last lease check and its commit, so a test can stop a server there; a real host does
    /// nothing.
    fn before_commit(&self) {}
}

/// The size and change time of a real file; None when it is not there. The file is opened first and its metadata
/// read from the open handle: on NFS a plain `stat` can answer from the attribute cache, while an open makes the
/// client ask the server.
pub(crate) fn stamp_of(path: &Path) -> io::Result<Option<FileStamp>> {
    match File::open(path).and_then(|file| file.metadata()) {
        Ok(meta) => Ok(Some(FileStamp {
            len: meta.len(),
            modified_ns: meta
                .modified()?
                .duration_since(UNIX_EPOCH)
                .map(|since| since.as_nanos())
                .unwrap_or(0),
        })),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Up to the first `len` bytes of a real file.
pub(crate) fn head_of(path: &Path, len: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(len);
    File::open(path)?
        .take(u64::try_from(len).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The real machine.
pub struct RealHost {
    started: Instant,
}

impl RealHost {
    pub fn new() -> RealHost {
        RealHost {
            started: Instant::now(),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

impl Default for RealHost {
    fn default() -> Self {
        RealHost::new()
    }
}

impl StoreHost for RealHost {
    fn mountinfo(&self) -> io::Result<String> {
        if cfg!(target_os = "linux") {
            std::fs::read_to_string("/proc/self/mountinfo")
        } else {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no mount table on this system",
            ))
        }
    }

    fn canonical(&self, path: &Path) -> io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }

    fn visible(&self, path: &str) -> bool {
        Path::new(path).try_exists().unwrap_or(false)
    }

    fn try_lock(&self, path: &Path) -> LockTry {
        #[cfg(target_os = "linux")]
        {
            linux::try_lock(path)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            LockTry::NotLinux
        }
    }

    fn identity(&self) -> Identity {
        #[cfg(target_os = "linux")]
        {
            linux::identity()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Identity {
                host: std::env::var("COMPUTERNAME")
                    .or_else(|_| std::env::var("HOSTNAME"))
                    .unwrap_or_default(),
                boot_id: String::new(),
                pid: std::process::id(),
                start_ticks: 0,
            }
        }
    }

    fn boot_ms(&self) -> u64 {
        #[cfg(target_os = "linux")]
        {
            linux::boot_ms().unwrap_or_else(|| self.elapsed_ms())
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.elapsed_ms()
        }
    }

    fn create_new(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
        if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(e);
        }
        Ok(())
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(path)
    }

    fn overwrite(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut file = OpenOptions::new().write(true).open(path)?;
        file.write_all(bytes)?;
        file.sync_data()
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        path.try_exists()
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn link(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::hard_link(from, to)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)
    }

    fn list(&self, dir: &Path) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            if let Ok(name) = entry?.file_name().into_string() {
                names.push(name);
            }
        }
        Ok(names)
    }

    fn size(&self, path: &Path) -> io::Result<u64> {
        Ok(std::fs::metadata(path)?.len())
    }

    fn stamp(&self, path: &Path) -> io::Result<Option<FileStamp>> {
        stamp_of(path)
    }

    fn head(&self, path: &Path, len: usize) -> io::Result<Vec<u8>> {
        head_of(path, len)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            File::open(dir)?.sync_all()
        }
        // Windows keeps a renamed name without a sync of its folder.
        #[cfg(not(unix))]
        {
            let _ = dir;
            Ok(())
        }
    }
}

/// A process's start time in clock ticks: field 22 of `/proc/<pid>/stat`, counted after the command name, which may
/// itself hold spaces and brackets.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn start_ticks_of(stat: &str) -> Option<u64> {
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Seek, SeekFrom, Write};
    use std::path::Path;

    use nix::errno::Errno;
    use nix::fcntl::{FcntlArg, fcntl};
    use nix::libc;
    use nix::time::{ClockId, clock_gettime};

    use super::{Identity, LockHandle, LockTry, start_ticks_of};

    /// An open-file-description lock: it belongs to this open file, so no other descriptor of the file (in this
    /// process or another) releases it or shares it.
    struct OfdLock {
        file: File,
    }

    impl LockHandle for OfdLock {
        fn write_record(&mut self, record: &[u8]) -> io::Result<()> {
            self.file.set_len(0)?;
            self.file.seek(SeekFrom::Start(0))?;
            self.file.write_all(record)?;
            self.file.sync_data()
        }
    }

    pub(super) fn try_lock(path: &Path) -> LockTry {
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
        {
            Ok(file) => file,
            Err(e) => return LockTry::Failed(e),
        };
        let lock = libc::flock {
            l_type: libc::F_WRLCK as libc::c_short,
            l_whence: libc::SEEK_SET as libc::c_short,
            l_start: 0,
            l_len: 0,
            l_pid: 0,
        };
        match fcntl(&file, FcntlArg::F_OFD_SETLK(&lock)) {
            Ok(_) => LockTry::Locked(Box::new(OfdLock { file })),
            Err(Errno::EAGAIN | Errno::EACCES) => LockTry::Held,
            Err(e @ (Errno::ENOLCK | Errno::EOPNOTSUPP | Errno::ENOSYS | Errno::EINVAL)) => {
                LockTry::Unsupported(e.desc().to_string())
            }
            Err(e) => LockTry::Failed(io::Error::from(e)),
        }
    }

    fn read_trimmed(path: &str) -> String {
        std::fs::read_to_string(path)
            .map(|text| text.trim().to_string())
            .unwrap_or_default()
    }

    pub(super) fn identity() -> Identity {
        Identity {
            host: read_trimmed("/proc/sys/kernel/hostname"),
            boot_id: read_trimmed("/proc/sys/kernel/random/boot_id"),
            pid: std::process::id(),
            start_ticks: std::fs::read_to_string("/proc/self/stat")
                .ok()
                .and_then(|stat| start_ticks_of(&stat))
                .unwrap_or(0),
        }
    }

    pub(super) fn boot_ms() -> Option<u64> {
        let now = clock_gettime(ClockId::CLOCK_BOOTTIME).ok()?;
        let seconds = u64::try_from(now.tv_sec()).ok()?;
        let nanos = u64::try_from(now.tv_nsec()).ok()?;
        seconds.checked_mul(1000)?.checked_add(nanos / 1_000_000)
    }
}
