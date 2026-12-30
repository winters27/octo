//! Unix `RootDir` backend backed by an open directory descriptor (`O_PATH | O_DIRECTORY` on Linux)
//! and `rustix::fs::*at` calls so rooted operations never resolve paths from `/`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Gid, Mode, Nsecs, OFlags, Timespec, Timestamps, UTIME_OMIT, Uid, chmodat,
    fchmod, fchown, linkat, mkdirat, open, openat, readlinkat, renameat, statat, symlinkat, unlinkat,
    utimensat,
};
use rustix::io::Errno;

use super::{DirEntryInfo, EntryKind, FileId, FileStat, OpError, OpPath, OpenMode, OsErrno};

/// An open Unix directory descriptor pinning a proven root.
#[derive(Debug)]
pub(super) struct UnixRootDir {
    fd: OwnedFd,
}

impl UnixRootDir {
    /// Opens `path` as a directory descriptor without allowing symlinks to silently point at a
    /// non-directory. On Linux uses `O_PATH | O_DIRECTORY | O_CLOEXEC` so the handle works as a
    /// `*at` anchor without requiring read permissions on the directory itself.
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;

        let fd = open(path, flags, Mode::empty()).map_err(io::Error::from)?;
        Ok(Self { fd })
    }

    pub(super) fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// Rejects absolute paths and `..` segments in a relative path before any `*at` syscall.
fn validate_rel(rel: &Path, allow_empty: bool) -> Result<&Path, OpError> {
    if rel.is_absolute() {
        return Err(OpError::from_errno(OsErrno::Inval));
    }
    let mut has_normal = false;
    for component in rel.components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(OpError::from_errno(OsErrno::Inval));
            }
        }
    }
    if !has_normal && !allow_empty {
        return Err(OpError::from_errno(OsErrno::Inval));
    }
    if !has_normal { Ok(Path::new(".")) } else { Ok(rel) }
}

/// Walks every parent component of `rel` one by one from `root_fd` with `O_DIRECTORY | O_NOFOLLOW`
/// (and `O_PATH` on Linux) so no intermediate symlink can escape the proven root, returning the
/// immediate parent directory descriptor and single-component leaf name.
fn resolve_parent_dir(root_fd: BorrowedFd<'_>, rel: &Path) -> io::Result<(OwnedFd, OsString)> {
    if rel.is_absolute() {
        return Err(io::Error::from(Errno::INVAL));
    }
    let mut segments: Vec<&OsStr> = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(seg) => segments.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::from(Errno::INVAL));
            }
        }
    }
    let Some((&leaf, parents)) = segments.split_last() else {
        return Err(io::Error::from(Errno::INVAL));
    };

    #[cfg(target_os = "linux")]
    let step_flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let step_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;

    let mut current = root_fd.try_clone_to_owned()?;
    for seg in parents {
        current = openat(&current, *seg, step_flags, Mode::empty()).map_err(io::Error::from)?;
    }
    Ok((current, leaf.to_os_string()))
}

enum ResolvedTarget<'a> {
    Unrooted(&'a Path),
    RootSelf(BorrowedFd<'a>),
    RootedLeaf { parent: OwnedFd, leaf: OsString },
}

impl ResolvedTarget<'_> {
    fn as_dirfd_and_path(&self) -> (BorrowedFd<'_>, &Path) {
        match self {
            Self::Unrooted(path) => (CWD, path),
            Self::RootSelf(fd) => (*fd, Path::new(".")),
            Self::RootedLeaf { parent, leaf } => (parent.as_fd(), Path::new(leaf)),
        }
    }

    fn is_rooted(&self) -> bool {
        !matches!(self, Self::Unrooted(_))
    }
}

/// Resolves an `OpPath` for `*at` syscalls, walking every intermediate parent component under a
/// proven root with `O_DIRECTORY | O_NOFOLLOW`.
fn resolve_rooted_target(path: OpPath<'_>, allow_empty: bool) -> Result<ResolvedTarget<'_>, OpError> {
    match path {
        OpPath::Unrooted(abs_or_rel) => Ok(ResolvedTarget::Unrooted(abs_or_rel)),
        OpPath::Rooted { root, rel } => {
            let checked = validate_rel(rel, allow_empty)?;
            if checked == Path::new(".") {
                return Ok(ResolvedTarget::RootSelf(root.unix().as_fd()));
            }
            let (parent, leaf) =
                resolve_parent_dir(root.unix().as_fd(), checked).map_err(OpError::from_io)?;
            Ok(ResolvedTarget::RootedLeaf { parent, leaf })
        }
    }
}

fn entry_kind_from_file_type(ft: FileType) -> EntryKind {
    match ft {
        FileType::RegularFile => EntryKind::File,
        FileType::Directory => EntryKind::Dir,
        FileType::Symlink => EntryKind::Symlink,
        _ => EntryKind::Other,
    }
}

#[allow(
    clippy::useless_conversion,
    reason = "stat field widths differ across Unix targets"
)]
fn stat_to_file_stat(stat: rustix::fs::Stat) -> FileStat {
    let kind = entry_kind_from_file_type(FileType::from_raw_mode(stat.st_mode));
    let mtime_sec = i64::try_from(stat.st_mtime).unwrap_or(0);
    let mtime_nsec = i64::try_from(stat.st_mtime_nsec).unwrap_or(0);
    let ctime_sec = i64::try_from(stat.st_ctime).unwrap_or(0);
    let ctime_nsec = i64::try_from(stat.st_ctime_nsec).unwrap_or(0);
    FileStat {
        kind,
        size: u64::try_from(stat.st_size).unwrap_or(0),
        mtime_ns: mtime_sec.saturating_mul(1_000_000_000).saturating_add(mtime_nsec),
        ctime_ns: ctime_sec.saturating_mul(1_000_000_000).saturating_add(ctime_nsec),
        mode: u32::try_from(stat.st_mode).unwrap_or(0) & 0o7777,
        uid: u32::try_from(stat.st_uid).unwrap_or(0),
        gid: u32::try_from(stat.st_gid).unwrap_or(0),
        id: Some(FileId {
            dev: u64::try_from(stat.st_dev).unwrap_or(0),
            ino: u64::try_from(stat.st_ino).unwrap_or(0),
        }),
    }
}

pub(super) fn os_errno_from_rustix(err: Errno) -> OsErrno {
    #[cfg(target_os = "linux")]
    match err {
        Errno::REMOTEIO => return OsErrno::RemoteIo,
        Errno::KEYEXPIRED => return OsErrno::KeyExpired,
        Errno::NOMEDIUM => return OsErrno::NoMedium,
        _ => {}
    }
    match err {
        Errno::IO => OsErrno::Io,
        Errno::NOTCONN => OsErrno::NotConn,
        Errno::STALE => OsErrno::Stale,
        Errno::HOSTDOWN => OsErrno::HostDown,
        Errno::HOSTUNREACH => OsErrno::HostUnreach,
        Errno::TIMEDOUT => OsErrno::TimedOut,
        Errno::NODEV => OsErrno::NoDev,
        Errno::NXIO => OsErrno::Nxio,
        Errno::CONNABORTED => OsErrno::ConnAborted,
        Errno::CONNRESET => OsErrno::ConnReset,
        Errno::AGAIN => OsErrno::Again,
        Errno::NETUNREACH => OsErrno::NetUnreach,
        Errno::NETDOWN => OsErrno::NetDown,
        Errno::CONNREFUSED => OsErrno::ConnRefused,
        Errno::NOENT => OsErrno::NoEnt,
        Errno::EXIST => OsErrno::Exist,
        Errno::XDEV => OsErrno::XDev,
        Errno::PERM => OsErrno::Perm,
        Errno::ACCESS => OsErrno::Acces,
        Errno::NOSPC => OsErrno::NoSpc,
        Errno::NOTEMPTY => OsErrno::NotEmpty,
        Errno::INVAL => OsErrno::Inval,
        Errno::NOSYS => OsErrno::NoSys,
        Errno::NOTSUP => OsErrno::NotSup,
        Errno::BADMSG => OsErrno::BadMsg,
        Errno::ISDIR => OsErrno::IsDir,
        Errno::NOTDIR => OsErrno::NotDir,
        other => OsErrno::Other(Some(other.raw_os_error())),
    }
}

pub(super) fn rustix_errno_from_os(errno: OsErrno) -> Option<Errno> {
    #[cfg(target_os = "linux")]
    match errno {
        OsErrno::RemoteIo => return Some(Errno::REMOTEIO),
        OsErrno::KeyExpired => return Some(Errno::KEYEXPIRED),
        OsErrno::NoMedium => return Some(Errno::NOMEDIUM),
        _ => {}
    }
    match errno {
        OsErrno::Io => Some(Errno::IO),
        OsErrno::NotConn => Some(Errno::NOTCONN),
        OsErrno::Stale => Some(Errno::STALE),
        OsErrno::HostDown => Some(Errno::HOSTDOWN),
        OsErrno::HostUnreach => Some(Errno::HOSTUNREACH),
        OsErrno::TimedOut => Some(Errno::TIMEDOUT),
        OsErrno::NoDev => Some(Errno::NODEV),
        OsErrno::Nxio => Some(Errno::NXIO),
        OsErrno::ConnAborted => Some(Errno::CONNABORTED),
        OsErrno::ConnReset => Some(Errno::CONNRESET),
        OsErrno::Again => Some(Errno::AGAIN),
        OsErrno::NetUnreach => Some(Errno::NETUNREACH),
        OsErrno::NetDown => Some(Errno::NETDOWN),
        OsErrno::ConnRefused => Some(Errno::CONNREFUSED),
        OsErrno::NoEnt => Some(Errno::NOENT),
        OsErrno::Exist => Some(Errno::EXIST),
        OsErrno::XDev => Some(Errno::XDEV),
        OsErrno::Perm => Some(Errno::PERM),
        OsErrno::Acces => Some(Errno::ACCESS),
        OsErrno::NoSpc => Some(Errno::NOSPC),
        OsErrno::NotEmpty => Some(Errno::NOTEMPTY),
        OsErrno::Inval => Some(Errno::INVAL),
        OsErrno::NoSys => Some(Errno::NOSYS),
        OsErrno::NotSup => Some(Errno::NOTSUP),
        OsErrno::BadMsg => Some(Errno::BADMSG),
        OsErrno::IsDir => Some(Errno::ISDIR),
        OsErrno::NotDir => Some(Errno::NOTDIR),
        OsErrno::Watchdog | OsErrno::RemoteIo | OsErrno::KeyExpired | OsErrno::NoMedium => None,
        OsErrno::Other(Some(code)) => Some(Errno::from_raw_os_error(code)),
        OsErrno::Other(None) => None,
    }
}

fn map_err(err: Errno) -> OpError {
    OpError {
        errno: os_errno_from_rustix(err),
        io: io::Error::from(err),
    }
}

pub(super) fn stat_at(path: OpPath<'_>) -> Result<FileStat, OpError> {
    // Intermediate symlinks under a proven root are refused by `resolve_parent_dir`; this
    // read-only stat intentionally follows a final symlink (for example, member links to the pool).
    let target = resolve_rooted_target(path, true)?;
    let (fd, rel) = target.as_dirfd_and_path();
    let st = statat(fd, rel, AtFlags::empty()).map_err(map_err)?;
    Ok(stat_to_file_stat(st))
}

pub(super) fn lstat_at(path: OpPath<'_>) -> Result<FileStat, OpError> {
    let target = resolve_rooted_target(path, true)?;
    let (fd, rel) = target.as_dirfd_and_path();
    let st = statat(fd, rel, AtFlags::SYMLINK_NOFOLLOW).map_err(map_err)?;
    Ok(stat_to_file_stat(st))
}

pub(super) fn open_at(path: OpPath<'_>, mode: OpenMode) -> Result<fs::File, OpError> {
    let target = resolve_rooted_target(path, false)?;
    let (fd, rel) = target.as_dirfd_and_path();
    let nofollow_mut = if target.is_rooted() {
        OFlags::NOFOLLOW
    } else {
        OFlags::empty()
    };
    let (oflags, create_mode) = match mode {
        // Intermediate parent symlinks are refused by `resolve_parent_dir`; read-only opens allow
        // following a final symlink (for example, member links to the pool).
        OpenMode::Read => (OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()),
        OpenMode::ReadNoFollow => (
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        ),
        OpenMode::ReadWrite => (OFlags::RDWR | OFlags::CLOEXEC | nofollow_mut, Mode::empty()),
        OpenMode::CreateTrunc => (
            OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::CLOEXEC | nofollow_mut,
            Mode::from_raw_mode(0o666),
        ),
        OpenMode::CreateNew => (
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | nofollow_mut,
            Mode::from_raw_mode(0o666),
        ),
        OpenMode::CreateNewReadWrite => (
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | nofollow_mut,
            Mode::from_raw_mode(0o666),
        ),
    };
    let owned = openat(fd, rel, oflags, create_mode).map_err(map_err)?;
    Ok(fs::File::from(owned))
}

pub(super) fn read_dir_at(path: OpPath<'_>) -> Result<Vec<DirEntryInfo>, OpError> {
    let target = resolve_rooted_target(path, true)?;
    let (fd, rel) = target.as_dirfd_and_path();
    let nofollow = if matches!(target, ResolvedTarget::RootedLeaf { .. }) {
        OFlags::NOFOLLOW
    } else {
        OFlags::empty()
    };
    // Explicitly open with O_RDONLY | O_DIRECTORY because the root descriptor may carry O_PATH,
    // which does not permit getdents directly.
    let dir_fd = openat(
        fd,
        rel,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | nofollow,
        Mode::empty(),
    )
    .map_err(map_err)?;
    let mut dir = Dir::new(dir_fd).map_err(map_err)?;
    let mut entries = Vec::new();
    while let Some(entry_res) = dir.read() {
        let entry = entry_res.map_err(map_err)?;
        let raw_name = entry.file_name().to_bytes();
        if raw_name == b"." || raw_name == b".." {
            continue;
        }
        let kind = match entry.file_type() {
            FileType::Unknown => None,
            other => Some(entry_kind_from_file_type(other)),
        };
        entries.push(DirEntryInfo {
            name: OsStr::from_bytes(raw_name).to_os_string(),
            kind,
        });
    }
    Ok(entries)
}

pub(super) fn read_link_at(path: OpPath<'_>) -> Result<PathBuf, OpError> {
    let target = resolve_rooted_target(path, false)?;
    let (fd, rel) = target.as_dirfd_and_path();
    let link_target = readlinkat(fd, rel, Vec::new()).map_err(map_err)?;
    Ok(PathBuf::from(OsStr::from_bytes(link_target.as_bytes())))
}

pub(super) fn mkdir_at(path: OpPath<'_>, mode: u32) -> Result<(), OpError> {
    let target = resolve_rooted_target(path, false)?;
    let (fd, rel) = target.as_dirfd_and_path();
    mkdirat(fd, rel, Mode::from_raw_mode(mode)).map_err(map_err)
}

pub(super) fn set_mode_at(path: OpPath<'_>, mode: u32) -> Result<(), OpError> {
    let target = resolve_rooted_target(path, true)?;
    let (fd, rel) = target.as_dirfd_and_path();
    let mode = Mode::from_raw_mode(mode);
    if !target.is_rooted() {
        return chmodat(fd, rel, mode, AtFlags::empty()).map_err(map_err);
    }
    match chmodat(fd, rel, mode, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(()) => Ok(()),
        Err(Errno::NOTSUP | Errno::NOSYS | Errno::INVAL) => {
            let st = statat(fd, rel, AtFlags::SYMLINK_NOFOLLOW).map_err(map_err)?;
            if FileType::from_raw_mode(st.st_mode) == FileType::Symlink {
                return Err(map_err(Errno::LOOP));
            }
            chmodat(fd, rel, mode, AtFlags::empty()).map_err(map_err)
        }
        Err(err) => Err(map_err(err)),
    }
}

pub(super) fn set_owner_of(file: &fs::File, uid: u32, gid: u32) -> Result<(), OpError> {
    fchown(file, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid))).map_err(map_err)
}

pub(super) fn set_mode_of(file: &fs::File, mode: u32) -> Result<(), OpError> {
    fchmod(file, Mode::from_raw_mode(mode)).map_err(map_err)
}

#[allow(
    clippy::unnecessary_fallible_conversions,
    reason = "Nsecs width differs across Unix targets"
)]
pub(super) fn set_modified_at(path: OpPath<'_>, time: SystemTime) -> Result<(), OpError> {
    let target = resolve_rooted_target(path, true)?;
    let (fd, rel) = target.as_dirfd_and_path();
    let (tv_sec, tv_nsec) = match time.duration_since(UNIX_EPOCH) {
        Ok(dur) => (
            i64::try_from(dur.as_secs()).unwrap_or(i64::MAX),
            Nsecs::try_from(dur.subsec_nanos()).unwrap_or(0),
        ),
        Err(before) => {
            let dur = before.duration();
            let secs = i64::try_from(dur.as_secs()).unwrap_or(0);
            let nanos = dur.subsec_nanos();
            if nanos == 0 {
                (-secs, 0)
            } else {
                (-secs - 1, Nsecs::try_from(1_000_000_000 - nanos).unwrap_or(0))
            }
        }
    };
    let times = Timestamps {
        last_access: Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_OMIT,
        },
        last_modification: Timespec { tv_sec, tv_nsec },
    };
    let flags = if target.is_rooted() {
        AtFlags::SYMLINK_NOFOLLOW
    } else {
        AtFlags::empty()
    };
    utimensat(fd, rel, &times, flags).map_err(map_err)
}

pub(super) fn unlink_at(path: OpPath<'_>) -> Result<(), OpError> {
    let target = resolve_rooted_target(path, false)?;
    let (fd, rel) = target.as_dirfd_and_path();
    unlinkat(fd, rel, AtFlags::empty()).map_err(map_err)
}

pub(super) fn rmdir_at(path: OpPath<'_>) -> Result<(), OpError> {
    let target = resolve_rooted_target(path, false)?;
    let (fd, rel) = target.as_dirfd_and_path();
    unlinkat(fd, rel, AtFlags::REMOVEDIR).map_err(map_err)
}

fn remove_dir_contents(parent_fd: BorrowedFd<'_>, name: &Path) -> Result<(), OpError> {
    let sub_fd = openat(
        parent_fd,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(map_err)?;
    let mut dir = Dir::new(sub_fd).map_err(map_err)?;
    let mut children: Vec<(OsString, FileType)> = Vec::new();
    while let Some(entry_res) = dir.read() {
        let entry = entry_res.map_err(map_err)?;
        let raw_name = entry.file_name().to_bytes();
        if raw_name == b"." || raw_name == b".." {
            continue;
        }
        children.push((OsStr::from_bytes(raw_name).to_os_string(), entry.file_type()));
    }
    let dir_fd = dir.fd().map_err(map_err)?;
    for (child_name, kind) in children {
        let child_path = Path::new(&child_name);
        let is_dir = match kind {
            FileType::Directory => true,
            FileType::Unknown => {
                let st = statat(dir_fd, child_path, AtFlags::SYMLINK_NOFOLLOW).map_err(map_err)?;
                FileType::from_raw_mode(st.st_mode) == FileType::Directory
            }
            _ => false,
        };
        if is_dir {
            remove_dir_contents(dir_fd, child_path)?;
            unlinkat(dir_fd, child_path, AtFlags::REMOVEDIR).map_err(map_err)?;
        } else {
            unlinkat(dir_fd, child_path, AtFlags::empty()).map_err(map_err)?;
        }
    }
    Ok(())
}

pub(super) fn remove_dir_all_at(path: OpPath<'_>) -> Result<(), OpError> {
    let target = resolve_rooted_target(path, false)?;
    let (fd, rel) = target.as_dirfd_and_path();
    let st = statat(fd, rel, AtFlags::SYMLINK_NOFOLLOW).map_err(map_err)?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return Err(OpError::from_errno(OsErrno::NotDir));
    }
    remove_dir_contents(fd, rel)?;
    unlinkat(fd, rel, AtFlags::REMOVEDIR).map_err(map_err)
}

pub(super) fn rename_at(from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
    let from_target = resolve_rooted_target(from, false)?;
    let to_target = resolve_rooted_target(to, false)?;
    let (from_fd, from_rel) = from_target.as_dirfd_and_path();
    let (to_fd, to_rel) = to_target.as_dirfd_and_path();
    renameat(from_fd, from_rel, to_fd, to_rel).map_err(map_err)
}

pub(super) fn rename_noreplace_at(from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
    let from_target = resolve_rooted_target(from, false)?;
    let to_target = resolve_rooted_target(to, false)?;
    let (from_fd, from_rel) = from_target.as_dirfd_and_path();
    let (to_fd, to_rel) = to_target.as_dirfd_and_path();
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    {
        rustix::fs::renameat_with(
            from_fd,
            from_rel,
            to_fd,
            to_rel,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(map_err)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    {
        let _ = (from_fd, from_rel, to_fd, to_rel);
        Err(OpError::from_errno(OsErrno::NoSys))
    }
}

pub(super) fn link_at(from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
    let from_target = resolve_rooted_target(from, false)?;
    let to_target = resolve_rooted_target(to, false)?;
    let (from_fd, from_rel) = from_target.as_dirfd_and_path();
    let (to_fd, to_rel) = to_target.as_dirfd_and_path();
    linkat(from_fd, from_rel, to_fd, to_rel, AtFlags::empty()).map_err(map_err)
}

pub(super) fn symlink_at(link_target: &Path, link_path: OpPath<'_>) -> Result<(), OpError> {
    let target = resolve_rooted_target(link_path, false)?;
    let (fd, rel) = target.as_dirfd_and_path();
    symlinkat(link_target, fd, rel).map_err(map_err)
}

pub(super) fn sync_dir_at(path: OpPath<'_>) -> Result<(), OpError> {
    let target = resolve_rooted_target(path, true)?;
    let (fd, rel) = target.as_dirfd_and_path();
    let nofollow = if matches!(target, ResolvedTarget::RootedLeaf { .. }) {
        OFlags::NOFOLLOW
    } else {
        OFlags::empty()
    };
    let dir_fd = openat(
        fd,
        rel,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | nofollow,
        Mode::empty(),
    )
    .map_err(map_err)?;
    let file = fs::File::from(dir_fd);
    file.sync_all().map_err(OpError::from_io)
}

/// Shares `src`'s blocks with the empty `dst` (`FICLONE`). False where the filesystem cannot.
pub(super) fn reflink(src: &fs::File, dst: &fs::File) -> bool {
    #[cfg(target_os = "linux")]
    {
        rustix::fs::ioctl_ficlone(dst, src).is_ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (src, dst);
        false
    }
}
