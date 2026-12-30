//! Files in the library something else keeps, such as the albums Lidarr keeps. Every change Octo
//! makes to the music folder goes through the gate's [`FileOps`], and [`KeptOps`] stands in front
//! of them: a song the keeper names is never renamed, replaced, written to or deleted there,
//! whichever worker asks, nor is a picture beside such a song, and the refusal says why. A file
//! Octo puts in place itself is told to the keeper, so Octo can go on working with it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use octo_core::common::layout::is_audio_extension;

use super::gated_fs::{DirEntryInfo, FileOps, FileStat, OpError, OpPath, OpenMode, OsErrno};

/// Who says which songs Octo leaves alone.
pub trait FileKeeper: Send + Sync {
    /// Whether it keeps anything now; while it does not, nothing else is asked of it.
    fn watches(&self) -> bool;

    /// Why Octo leaves the song at `path` as it is, or None when it may change it.
    fn keeps(&self, path: &Path) -> Option<&'static str>;

    /// Octo put a file of its own at `path`.
    fn made(&self, path: &Path);

    /// Octo took the file at `path` away: what lies there next is not Octo's because of it.
    fn gone(&self, path: &Path);
}

/// The keeper, once the server has one.
#[derive(Clone, Default)]
pub struct KeeperSlot(Arc<OnceLock<Arc<dyn FileKeeper>>>);

impl KeeperSlot {
    /// Gives the gate its keeper. Once only.
    pub fn set(&self, keeper: Arc<dyn FileKeeper>) {
        let _ = self.0.set(keeper);
    }

    fn watching(&self) -> Option<&Arc<dyn FileKeeper>> {
        self.0.get().filter(|keeper| keeper.watches())
    }

    /// Whether anything is kept now.
    pub fn watches(&self) -> bool {
        self.watching().is_some()
    }

    pub fn keeps(&self, path: &Path) -> Option<&'static str> {
        self.watching()?.keeps(path)
    }
}

/// [`FileOps`] that leave the keeper's songs alone.
pub struct KeptOps {
    inner: Arc<dyn FileOps>,
    keeper: KeeperSlot,
}

fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(is_audio_extension)
}

fn is_picture(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| {
        ["jpg", "jpeg", "png", "webp"]
            .iter()
            .any(|known| known.eq_ignore_ascii_case(ext))
    })
}

fn guarded(path: &Path) -> bool {
    is_audio(path) || is_picture(path)
}

/// First kept song beneath `folder`, if any.
fn first_kept_song_in(keeper: &dyn FileKeeper, folder: &Path) -> Option<&'static str> {
    let mut folders = vec![folder.to_path_buf()];
    while let Some(current) = folders.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let at = entry.path();
            if kind.is_dir() {
                folders.push(at);
            } else if is_audio(&at)
                && let Some(why) = keeper.keeps(&at)
            {
                return Some(why);
            }
        }
    }
    None
}

/// Why the keeper leaves the song or the picture at `path` as it is. A picture is as the songs in
/// its folder tree are.
fn why_kept(keeper: &dyn FileKeeper, path: &Path) -> Option<&'static str> {
    if is_audio(path) {
        return keeper.keeps(path);
    }
    if !is_picture(path) {
        return None;
    }
    first_kept_song_in(keeper, path.parent()?)
}

fn full(path: &OpPath<'_>) -> PathBuf {
    match path {
        OpPath::Rooted { root, rel } => root.root_path().join(rel),
        OpPath::Unrooted(path) => path.to_path_buf(),
    }
}

/// A change refused because the keeper keeps the song.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct KeptRefusal(&'static str);

fn refused(why: &'static str) -> OpError {
    OpError {
        errno: OsErrno::Perm,
        io: io::Error::new(io::ErrorKind::PermissionDenied, KeptRefusal(why)),
    }
}

/// The keeper's words, when `error` is its refusal.
pub fn kept_words(error: &io::Error) -> Option<&'static str> {
    error
        .get_ref()?
        .downcast_ref::<KeptRefusal>()
        .map(|refusal| refusal.0)
}

impl KeptOps {
    pub fn new(inner: Arc<dyn FileOps>, keeper: KeeperSlot) -> Self {
        Self { inner, keeper }
    }

    fn watching(&self) -> Option<&Arc<dyn FileKeeper>> {
        self.keeper.watching()
    }

    /// Err when the keeper keeps the song at `path`.
    fn check(&self, path: &OpPath<'_>) -> Result<(), OpError> {
        let Some(keeper) = self.watching() else {
            return Ok(());
        };
        why_kept(keeper.as_ref(), &full(path)).map_or(Ok(()), |why| Err(refused(why)))
    }

    /// [`Self::check`] for a path that may have nothing at it: only a file there is replaced.
    fn check_replaced(&self, path: &OpPath<'_>) -> Result<(), OpError> {
        if self.watching().is_none() || !guarded(&full(path)) || self.inner.lstat_at(*path).is_err() {
            return Ok(());
        }
        self.check(path)
    }

    /// [`Self::check`] for every song in the folder at `path`.
    fn check_folder(&self, path: &OpPath<'_>) -> Result<(), OpError> {
        let Some(keeper) = self.watching() else {
            return Ok(());
        };
        if let Some(why) = first_kept_song_in(keeper.as_ref(), &full(path)) {
            return Err(refused(why));
        }
        Ok(())
    }

    fn made(&self, path: &OpPath<'_>) {
        if let Some(keeper) = self.watching() {
            let path = full(path);
            if is_audio(&path) {
                keeper.made(&path);
            }
        }
    }

    fn gone(&self, path: &OpPath<'_>) {
        if let Some(keeper) = self.watching() {
            let path = full(path);
            if is_audio(&path) {
                keeper.gone(&path);
            }
        }
    }

    fn check_moved(&self, from: &OpPath<'_>, to: &OpPath<'_>) -> Result<(), OpError> {
        if self.watching().is_none() {
            return Ok(());
        }
        if self.inner.lstat_at(*from).is_ok_and(|stat| stat.is_dir()) {
            self.check_folder(from)?;
        } else {
            self.check(from)?;
        }
        self.check_replaced(to)
    }
}

impl FileOps for KeptOps {
    fn stat_at(&self, path: OpPath<'_>) -> Result<FileStat, OpError> {
        self.inner.stat_at(path)
    }

    fn lstat_at(&self, path: OpPath<'_>) -> Result<FileStat, OpError> {
        self.inner.lstat_at(path)
    }

    fn open_at(&self, path: OpPath<'_>, mode: OpenMode) -> Result<fs::File, OpError> {
        match mode {
            OpenMode::Read | OpenMode::ReadNoFollow => return self.inner.open_at(path, mode),
            OpenMode::ReadWrite => self.check(&path)?,
            OpenMode::CreateTrunc => self.check_replaced(&path)?,
            OpenMode::CreateNew | OpenMode::CreateNewReadWrite => {}
        }
        let file = self.inner.open_at(path, mode)?;
        self.made(&path);
        Ok(file)
    }

    fn read_dir_at(&self, path: OpPath<'_>) -> Result<Vec<DirEntryInfo>, OpError> {
        self.inner.read_dir_at(path)
    }

    fn read_link_at(&self, path: OpPath<'_>) -> Result<PathBuf, OpError> {
        self.inner.read_link_at(path)
    }

    fn mkdir_at(&self, path: OpPath<'_>, mode: u32) -> Result<(), OpError> {
        self.inner.mkdir_at(path, mode)
    }

    fn set_mode_at(&self, path: OpPath<'_>, mode: u32) -> Result<(), OpError> {
        self.check(&path)?;
        self.inner.set_mode_at(path, mode)
    }

    fn set_owner_of(&self, file: &fs::File, uid: u32, gid: u32) -> Result<(), OpError> {
        self.inner.set_owner_of(file, uid, gid)
    }

    fn set_mode_of(&self, file: &fs::File, mode: u32) -> Result<(), OpError> {
        self.inner.set_mode_of(file, mode)
    }

    fn set_modified_at(&self, path: OpPath<'_>, time: SystemTime) -> Result<(), OpError> {
        self.inner.set_modified_at(path, time)
    }

    fn unlink_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        self.check(&path)?;
        self.inner.unlink_at(path)?;
        self.gone(&path);
        Ok(())
    }

    fn rmdir_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        self.inner.rmdir_at(path)
    }

    fn remove_dir_all_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        self.check_folder(&path)?;
        self.inner.remove_dir_all_at(path)
    }

    fn rename_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        self.check_moved(&from, &to)?;
        self.inner.rename_at(from, to)?;
        self.gone(&from);
        self.made(&to);
        Ok(())
    }

    fn rename_noreplace_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        self.check_moved(&from, &to)?;
        self.inner.rename_noreplace_at(from, to)?;
        self.gone(&from);
        self.made(&to);
        Ok(())
    }

    fn link_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        self.inner.link_at(from, to)?;
        self.made(&to);
        Ok(())
    }

    fn symlink_at(&self, link_target: &Path, link_path: OpPath<'_>) -> Result<(), OpError> {
        self.inner.symlink_at(link_target, link_path)?;
        self.made(&link_path);
        Ok(())
    }

    fn sync_dir_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        self.inner.sync_dir_at(path)
    }

    fn kept(&self, path: &Path) -> Option<&'static str> {
        let keeper = self.keeper.watching()?;
        why_kept(keeper.as_ref(), path)
    }
}

#[cfg(test)]
#[path = "kept_files_tests.rs"]
mod tests;
