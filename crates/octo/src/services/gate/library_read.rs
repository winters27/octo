//! Reads of library song files under the file's shared lock, so a tag write in place never
//! overlaps them. A source scan in `octo-gate-ticket` (`library_reads_scan.rs`) fails on a raw
//! read of a song file anywhere else.
//!
//! - Never take the same file's shared side twice in one scope. The lock is fair and not
//!   reentrant: a second take queues behind a waiting writer that waits on the first.
//! - The blocking forms are safe on an async worker: the wait and the read run in
//!   `block_in_place` on a multi-thread runtime.
//! - A path that cannot be stat'd is read unlocked; the read then fails on its own.
//! - A child process that opens the file by its path holds the lock for its whole life: the
//!   guard is taken before the child starts and dropped after it was waited on or killed.

use std::future::Future;
use std::path::Path;

use octo_core::tagging::{FileFacts, FileFactsReader};
use octo_media::tags::tag_writer_extras;
use octo_media::tags::{KeptIdentity, KeptIdentityTags, TagError, TagFile, TagWriterExtras};

use super::file_lock::{FileKey, FileReadGuard, file_locks};
use crate::services::family::store_file::blocking;

/// The lock key of the file at `path`, derived as `with_header_lock` derives it.
fn key_of(path: &Path) -> Option<FileKey> {
    std::fs::metadata(path)
        .ok()
        .map(|meta| FileKey::of_path(path, &meta))
}

/// The lock key of the file an open handle reads; `path` is the name it was opened by.
fn key_of_handle(path: &Path, handle: &std::fs::File) -> Option<FileKey> {
    handle.metadata().ok().map(|meta| FileKey::of_path(path, &meta))
}

/// Runs `read` holding the shared side of the file `key` names; `None` runs it unlocked.
fn with_key<T>(key: Option<FileKey>, read: impl FnOnce() -> T) -> T {
    blocking(|| {
        let _held = key.map(|key| file_locks().shared_blocking(key));
        read()
    })
}

/// Runs `read` holding the shared side of the file at `path`.
pub fn with_file_lock<T>(path: impl AsRef<Path>, read: impl FnOnce() -> T) -> T {
    with_key(key_of(path.as_ref()), read)
}

/// The shared side of each distinct file in `paths`, taken in key order. One file under two names
/// is held once.
pub fn hold_paths(paths: &[&Path]) -> Vec<FileReadGuard> {
    let mut keys: Vec<FileKey> = paths.iter().filter_map(|path| key_of(path)).collect();
    keys.sort_by_key(|key| (key.dev, key.ino));
    keys.dedup();
    blocking(|| {
        keys.into_iter()
            .map(|key| file_locks().shared_blocking(key))
            .collect()
    })
}

/// [`TagFile::open`] under the file's shared lock.
pub fn open_tags(path: impl AsRef<Path>) -> Result<TagFile, TagError> {
    let path = path.as_ref();
    with_file_lock(path, || TagFile::open(path))
}

/// [`TagFile::open_handle`] under the shared lock of the file `handle` reads.
pub fn open_tags_handle(path: impl AsRef<Path>, handle: &mut std::fs::File) -> Result<TagFile, TagError> {
    let path = path.as_ref();
    let key = key_of_handle(path, handle);
    with_key(key, || TagFile::open_handle(path, handle))
}

/// [`KeptIdentityTags::read`] under the file's shared lock.
pub fn read_kept_identity(path: &Path, album_artist: Option<&str>) -> Option<KeptIdentity> {
    with_file_lock(path, || KeptIdentityTags::read(path, album_artist))
}

/// [`KeptIdentityTags::read_handle`] under the shared lock of the file `handle` reads.
pub fn read_kept_identity_handle(
    path: &Path,
    handle: &mut std::fs::File,
    album_artist: Option<&str>,
) -> Option<KeptIdentity> {
    let key = key_of_handle(path, handle);
    with_key(key, || KeptIdentityTags::read_handle(path, handle, album_artist))
}

/// `tag_writer_extras::read_facts` under the file's shared lock.
pub fn read_file_facts(path: &str, tags_are_evidence: bool) -> FileFacts {
    with_file_lock(path, || tag_writer_extras::read_facts(path, tags_are_evidence))
}

/// `tag_writer_extras::read_album` under the file's shared lock.
pub fn read_album_tags(path: &Path) -> (Option<String>, Option<String>, bool) {
    with_file_lock(path, || tag_writer_extras::read_album(path))
}

/// `tag_writer_extras::read_identity` under the file's shared lock.
pub fn read_identity_tags(path: &Path) -> (Option<String>, i32) {
    with_file_lock(path, || tag_writer_extras::read_identity(path))
}

/// The lyrics in the file's own tags, read under its shared lock.
pub fn read_lyrics_tags(path: &Path) -> Result<Option<String>, TagError> {
    with_file_lock(path, || octo_media::tags::read_lyrics(path))
}

/// Runs `work`, which starts a child process that opens `path` and waits for or kills it before
/// it completes, holding the file's shared side from before the child starts until `work` ends.
pub async fn while_child_reads<F: Future>(path: &Path, work: F) -> F::Output {
    let _held = match tokio::fs::metadata(path).await {
        Ok(meta) => Some(file_locks().shared(FileKey::of_path(path, &meta)).await),
        Err(_) => None,
    };
    work.await
}

/// The file facts reader the release identifier and the tag preview use: [`TagWriterExtras`]
/// with each read under the file's shared lock.
#[derive(Debug, Clone, Copy, Default)]
pub struct LockedFacts;

impl FileFactsReader for LockedFacts {
    fn read_facts(&self, path: &str, tags_are_evidence: bool) -> FileFacts {
        read_file_facts(path, tags_are_evidence)
    }

    fn would_take_off(&self, path: &str, album: &str) -> Vec<String> {
        with_file_lock(path, || TagWriterExtras.would_take_off(path, album))
    }
}
