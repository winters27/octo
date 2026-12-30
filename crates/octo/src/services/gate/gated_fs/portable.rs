//! Portable `RootDir` backend used on non-Unix targets (Windows) and exercised directly by unit
//! tests on every target. Every relative path is validated to reject absolute paths and `..`
//! components before joining onto the root path and issuing any OS call.

use std::fs;
#[cfg(not(unix))]
use std::fs::FileTimes;
use std::io;
use std::path::{Component, Path, PathBuf};
#[cfg(not(unix))]
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(not(unix))]
use super::{DirEntryInfo, EntryKind, FileStat, OpenMode};
use super::{OpError, OsErrno};

/// Portable root handle holding the root directory path and validating every relative path before
/// joining it.
#[derive(Debug, Clone)]
pub(crate) struct PortableRootDir {
    root: PathBuf,
}

impl PortableRootDir {
    /// Opens a portable root handle after confirming `path` is an existing directory.
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let meta = fs::metadata(path)?;
        if !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("root path is not a directory: {}", path.display()),
            ));
        }
        Ok(Self {
            root: path.to_path_buf(),
        })
    }

    /// Validates `rel` and joins it onto the root path. Refuses any absolute path, prefix, or `..`
    /// segment before touching the filesystem.
    pub(crate) fn checked_join(&self, rel: &Path, allow_empty: bool) -> Result<PathBuf, OpError> {
        if rel.is_absolute() {
            return Err(OpError::from_errno(OsErrno::Inval));
        }
        let mut clean = PathBuf::new();
        for component in rel.components() {
            match component {
                Component::Normal(part) => clean.push(part),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(OpError::from_errno(OsErrno::Inval));
                }
            }
        }
        if clean.as_os_str().is_empty() {
            if allow_empty {
                return Ok(self.root.clone());
            }
            return Err(OpError::from_errno(OsErrno::Inval));
        }
        Ok(self.root.join(clean))
    }
}

#[cfg(not(unix))]
fn nanos(time: io::Result<SystemTime>) -> i64 {
    let Ok(time) = time else {
        return 0;
    };
    match time.duration_since(UNIX_EPOCH) {
        Ok(dur) => i64::try_from(dur.as_nanos()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_nanos()).unwrap_or(i64::MAX),
    }
}

#[cfg(not(unix))]
fn kind_of(ft: fs::FileType) -> EntryKind {
    if ft.is_symlink() {
        EntryKind::Symlink
    } else if ft.is_dir() {
        EntryKind::Dir
    } else if ft.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    }
}

#[cfg(not(unix))]
fn meta_to_file_stat(meta: &fs::Metadata) -> FileStat {
    let mtime_ns = nanos(meta.modified());
    FileStat {
        kind: kind_of(meta.file_type()),
        size: meta.len(),
        mtime_ns,
        ctime_ns: mtime_ns,
        mode: 0,
        uid: 0,
        gid: 0,
        id: None,
    }
}

#[cfg(not(unix))]
fn stat_path(path: &Path) -> Result<FileStat, OpError> {
    let meta = fs::metadata(path).map_err(OpError::from_io)?;
    Ok(meta_to_file_stat(&meta))
}

#[cfg(not(unix))]
fn lstat_path(path: &Path) -> Result<FileStat, OpError> {
    let meta = fs::symlink_metadata(path).map_err(OpError::from_io)?;
    Ok(meta_to_file_stat(&meta))
}

#[cfg(not(unix))]
fn open_path(path: &Path, mode: OpenMode) -> Result<fs::File, OpError> {
    let mut opts = fs::OpenOptions::new();
    match mode {
        OpenMode::ReadNoFollow => {
            if lstat_path(path)?.is_symlink() {
                return Err(OpError::from_errno(OsErrno::Inval));
            }
            opts.read(true);
        }
        OpenMode::Read => {
            opts.read(true);
        }
        OpenMode::ReadWrite => {
            opts.read(true).write(true);
        }
        OpenMode::CreateTrunc => {
            opts.write(true).create(true).truncate(true);
        }
        OpenMode::CreateNew => {
            opts.write(true).create_new(true);
        }
        OpenMode::CreateNewReadWrite => {
            opts.read(true).write(true).create_new(true);
        }
    }
    opts.open(path).map_err(OpError::from_io)
}

#[cfg(not(unix))]
fn read_dir_path(path: &Path) -> Result<Vec<DirEntryInfo>, OpError> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(path).map_err(OpError::from_io)? {
        let entry = entry.map_err(OpError::from_io)?;
        entries.push(DirEntryInfo {
            name: entry.file_name(),
            kind: entry.file_type().ok().map(kind_of),
        });
    }
    Ok(entries)
}

#[cfg(not(unix))]
fn set_mode_path(path: &Path, mode: u32) -> Result<(), OpError> {
    let mut perms = fs::metadata(path).map_err(OpError::from_io)?.permissions();
    perms.set_readonly((mode & 0o222) == 0);
    fs::set_permissions(path, perms).map_err(OpError::from_io)
}

#[cfg(not(unix))]
fn set_modified_path(path: &Path, time: SystemTime) -> Result<(), OpError> {
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(OpError::from_io)?;
    file.set_times(FileTimes::new().set_modified(time))
        .map_err(OpError::from_io)
}

#[cfg(not(unix))]
fn symlink_path(link_target: &Path, link_path: &Path) -> Result<(), OpError> {
    #[cfg(windows)]
    {
        if link_target.is_dir() {
            std::os::windows::fs::symlink_dir(link_target, link_path).map_err(OpError::from_io)
        } else {
            std::os::windows::fs::symlink_file(link_target, link_path).map_err(OpError::from_io)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (link_target, link_path);
        Err(OpError::from_errno(OsErrno::NoSys))
    }
}

#[cfg(not(unix))]
fn resolve_portable(path: super::OpPath<'_>, allow_empty: bool) -> Result<PathBuf, OpError> {
    match path {
        super::OpPath::Rooted { root, rel } => root.portable().checked_join(rel, allow_empty),
        super::OpPath::Unrooted(p) => Ok(p.to_path_buf()),
    }
}

#[cfg(not(unix))]
pub(super) fn stat_at(path: super::OpPath<'_>) -> Result<FileStat, OpError> {
    stat_path(&resolve_portable(path, true)?)
}

#[cfg(not(unix))]
pub(super) fn lstat_at(path: super::OpPath<'_>) -> Result<FileStat, OpError> {
    lstat_path(&resolve_portable(path, true)?)
}

#[cfg(not(unix))]
pub(super) fn open_at(path: super::OpPath<'_>, mode: OpenMode) -> Result<fs::File, OpError> {
    open_path(&resolve_portable(path, false)?, mode)
}

#[cfg(not(unix))]
pub(super) fn read_dir_at(path: super::OpPath<'_>) -> Result<Vec<DirEntryInfo>, OpError> {
    read_dir_path(&resolve_portable(path, true)?)
}

#[cfg(not(unix))]
pub(super) fn read_link_at(path: super::OpPath<'_>) -> Result<PathBuf, OpError> {
    fs::read_link(resolve_portable(path, false)?).map_err(OpError::from_io)
}

#[cfg(not(unix))]
pub(super) fn mkdir_at(path: super::OpPath<'_>, _mode: u32) -> Result<(), OpError> {
    fs::create_dir(resolve_portable(path, false)?).map_err(OpError::from_io)
}

#[cfg(not(unix))]
pub(super) fn set_mode_at(path: super::OpPath<'_>, mode: u32) -> Result<(), OpError> {
    set_mode_path(&resolve_portable(path, true)?, mode)
}

#[cfg(not(unix))]
pub(super) fn set_modified_at(path: super::OpPath<'_>, time: SystemTime) -> Result<(), OpError> {
    set_modified_path(&resolve_portable(path, true)?, time)
}

#[cfg(not(unix))]
pub(super) fn unlink_at(path: super::OpPath<'_>) -> Result<(), OpError> {
    fs::remove_file(resolve_portable(path, false)?).map_err(OpError::from_io)
}

#[cfg(not(unix))]
pub(super) fn rmdir_at(path: super::OpPath<'_>) -> Result<(), OpError> {
    fs::remove_dir(resolve_portable(path, false)?).map_err(OpError::from_io)
}

#[cfg(not(unix))]
pub(super) fn remove_dir_all_at(path: super::OpPath<'_>) -> Result<(), OpError> {
    fs::remove_dir_all(resolve_portable(path, false)?).map_err(OpError::from_io)
}

#[cfg(not(unix))]
pub(super) fn rename_at(from: super::OpPath<'_>, to: super::OpPath<'_>) -> Result<(), OpError> {
    let from_path = resolve_portable(from, false)?;
    let to_path = resolve_portable(to, false)?;
    fs::rename(&from_path, &to_path).map_err(OpError::from_io)
}

#[cfg(not(unix))]
pub(super) fn rename_noreplace_at(from: super::OpPath<'_>, to: super::OpPath<'_>) -> Result<(), OpError> {
    let _ = (resolve_portable(from, false)?, resolve_portable(to, false)?);
    // Portable backend delegates no-replace moves to hard_link + remove_file (files) or
    // stat + rename (directories) in the shared undo_move pipeline.
    Err(OpError::from_errno(OsErrno::NoSys))
}

#[cfg(not(unix))]
pub(super) fn link_at(from: super::OpPath<'_>, to: super::OpPath<'_>) -> Result<(), OpError> {
    let from_path = resolve_portable(from, false)?;
    let to_path = resolve_portable(to, false)?;
    fs::hard_link(&from_path, &to_path).map_err(OpError::from_io)
}

#[cfg(not(unix))]
pub(super) fn symlink_at(link_target: &Path, link_path: super::OpPath<'_>) -> Result<(), OpError> {
    symlink_path(link_target, &resolve_portable(link_path, false)?)
}

#[cfg(not(unix))]
pub(super) fn sync_dir_at(path: super::OpPath<'_>) -> Result<(), OpError> {
    let _ = resolve_portable(path, true)?;
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn reflink(_src: &fs::File, _dst: &fs::File) -> bool {
    false
}

#[cfg(not(unix))]
pub(super) fn set_owner_of(_file: &fs::File, _uid: u32, _gid: u32) -> Result<(), OpError> {
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn set_mode_of(_file: &fs::File, _mode: u32) -> Result<(), OpError> {
    Ok(())
}
