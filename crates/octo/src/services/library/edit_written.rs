//! The exact files Octo wrote in place that Navidrome has not read yet, by Navidrome id.
//!
//! Navidrome reports a file's old size until it scans, so a song Octo just wrote cannot be proved
//! the strict way. A second edit of it (or a download that wants its album) still has to find that
//! very file, so each write is remembered whole (the resolved file, its Navidrome path and its
//! library) with the size and last write Octo left. An entry is served only while the file still
//! carries that stamp, and it ends when a still read of the library shows Navidrome has read the
//! write, when the file changed again or is gone, and after 30 days. Kept in `<config>/edit-written.json`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use chrono::{DateTime, TimeDelta, Utc};
use octo_core::common::Clock;
use octo_core::json::datetime;
use octo_core::library::generated_playlist_service::dotnet_ticks;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::album_ownership::LibraryAlbumIndex;
use super::album_rule::updated_at_is;
use super::library_snapshot::LibrarySnapshot;
use super::navidrome_song_path_resolver::{
    NavidromeSongPathResolver, PathSource, ResolvedSongFile, get_full_path, is_inside,
};
use super::quality_upgrade_worker::LibrarySongRow;
use crate::services::state_file;

/// How many writes are remembered; the oldest go first.
const MAX_ENTRIES: usize = 20_000;

/// How long a write is remembered when nothing ends it sooner.
const KEEP_FOR: TimeDelta = TimeDelta::days(30);

/// How often the memory is written to its file.
const SAVE_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// What the memory asks of the library besides its own entries.
pub trait WrittenSources: Send + Sync {
    /// The library as last read, of any age, or None before the first read. Never waits.
    fn rows(&self) -> Option<Arc<LibraryAlbumIndex>>;
    /// The file a row of Navidrome's song list names on disk, whatever size it has now.
    fn path_of(&self, row: &LibrarySongRow) -> Option<String>;
    /// The music folder.
    fn root(&self) -> String;
}

/// The running server's sources: the library snapshot's latest copy and the resolver.
pub struct LibraryWrittenSources {
    snapshot: Arc<LibrarySnapshot>,
    resolver: Arc<NavidromeSongPathResolver>,
}

impl LibraryWrittenSources {
    pub fn new(snapshot: Arc<LibrarySnapshot>, resolver: Arc<NavidromeSongPathResolver>) -> Self {
        LibraryWrittenSources { snapshot, resolver }
    }
}

impl WrittenSources for LibraryWrittenSources {
    fn rows(&self) -> Option<Arc<LibraryAlbumIndex>> {
        self.snapshot.latest()
    }

    fn path_of(&self, row: &LibrarySongRow) -> Option<String> {
        self.resolver.row_path(row)
    }

    fn root(&self) -> String {
        self.resolver.music_root()
    }
}

/// One remembered write.
#[derive(Debug, Clone)]
struct Entry {
    file: ResolvedSongFile,
    /// The file's size and last write (.NET ticks) as Octo left it.
    size: i64,
    write_ticks: i64,
    written_utc: DateTime<Utc>,
}

/// `<config>/edit-written.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    #[serde(default)]
    entries: BTreeMap<String, SavedEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedEntry {
    file: SavedFile,
    size: i64,
    write_ticks: i64,
    #[serde(with = "datetime::utc")]
    written_utc: DateTime<Utc>,
}

/// A [`ResolvedSongFile`] as the file keeps it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedFile {
    navidrome_id: String,
    absolute_path: String,
    size_bytes: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    artist: String,
    #[serde(default)]
    album: String,
    #[serde(default)]
    suffix: String,
    #[serde(default)]
    duration_seconds: Option<i32>,
    #[serde(default)]
    source: String,
    #[serde(default)]
    album_artist: Option<String>,
    #[serde(default)]
    raw_path: Option<String>,
    #[serde(default)]
    library_id: Option<i64>,
}

fn source_name(source: PathSource) -> &'static str {
    match source {
        PathSource::NativeApi => "nativeApi",
        PathSource::SubsonicGetSong => "subsonicGetSong",
        PathSource::LocalMappings => "localMappings",
        PathSource::None => "none",
    }
}

fn source_of(name: &str) -> PathSource {
    match name {
        "nativeApi" => PathSource::NativeApi,
        "subsonicGetSong" => PathSource::SubsonicGetSong,
        "none" => PathSource::None,
        _ => PathSource::LocalMappings,
    }
}

impl Entry {
    fn saved(&self) -> SavedEntry {
        let file = &self.file;
        SavedEntry {
            file: SavedFile {
                navidrome_id: file.navidrome_id.clone(),
                absolute_path: file.absolute_path.clone(),
                size_bytes: file.size_bytes,
                title: file.title.clone(),
                artist: file.artist.clone(),
                album: file.album.clone(),
                suffix: file.suffix.clone(),
                duration_seconds: file.duration_seconds,
                source: source_name(file.source).to_string(),
                album_artist: file.album_artist.clone(),
                raw_path: file.raw_path.clone(),
                library_id: file.library_id,
            },
            size: self.size,
            write_ticks: self.write_ticks,
            written_utc: self.written_utc,
        }
    }

    fn same_write(&self, other: &Entry) -> bool {
        self.written_utc == other.written_utc
            && self.size == other.size
            && self.write_ticks == other.write_ticks
    }
}

impl SavedEntry {
    /// The entry for `id`, or None when the file names another song.
    fn entry(self, id: &str) -> Option<Entry> {
        let file = self.file;
        (file.navidrome_id == id).then(|| Entry {
            file: ResolvedSongFile {
                navidrome_id: file.navidrome_id,
                absolute_path: file.absolute_path,
                size_bytes: file.size_bytes,
                title: file.title,
                artist: file.artist,
                album: file.album,
                suffix: file.suffix,
                duration_seconds: file.duration_seconds,
                source: source_of(&file.source),
                album_artist: file.album_artist,
                raw_path: file.raw_path,
                library_id: file.library_id,
            },
            size: self.size,
            write_ticks: self.write_ticks,
            written_utc: self.written_utc,
        })
    }
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    /// Entries changed since the file was written.
    dirty: bool,
    /// The file could not be read at boot (an IO error, not a damaged file): it is read again
    /// before the next save, and never written over while it cannot be.
    boot_failed: bool,
}

/// Reads the file into `state`: what is already held stays, and a damaged file (bad JSON or bytes
/// that are not UTF-8) adds nothing.
fn read_into(path: &Path, state: &mut State) {
    match state_file::read_text(path) {
        Ok(None) => state.boot_failed = false,
        Ok(Some(text)) => {
            state.boot_failed = false;
            match serde_json::from_str::<Option<Saved>>(&text) {
                Ok(saved) => {
                    for (id, saved) in saved.unwrap_or_default().entries {
                        if let Some(entry) = saved.entry(&id) {
                            state.entries.entry(id).or_insert(entry);
                        }
                    }
                }
                Err(e) => warn!("edit-written.json could not be read, starting empty: {e}"),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            state.boot_failed = false;
            warn!("edit-written.json could not be read, starting empty: {e}");
        }
        Err(e) => {
            state.boot_failed = true;
            warn!("edit-written.json could not be read, keeping what was written in memory only: {e}");
        }
    }
}

fn ticks_of(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .map(|modified| dotnet_ticks(DateTime::<Utc>::from(modified)))
        .unwrap_or(0)
}

/// A file's size and last write, or None when it is not a file Octo can stat.
fn stamp_of(path: &str) -> Option<(i64, i64)> {
    let metadata = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    Some((metadata.len() as i64, ticks_of(&metadata)))
}

/// Whether a row's library-relative path is the tail of a file's full path, folder by folder.
fn ends_with_path(full: &str, row_path: &str) -> bool {
    let tail = row_path.replace('\\', "/");
    let tail = tail.trim_start_matches('/');
    !tail.is_empty()
        && full.len() > tail.len()
        && full.ends_with(tail)
        && full.as_bytes()[full.len() - tail.len() - 1] == b'/'
}

/// How an entry's file stands against the stamp Octo left.
enum Standing {
    /// The file carries the stamp.
    Same,
    /// Another write, or something that is no file: Octo's write is no longer what is there.
    Changed,
    /// The file is gone while the music folder can be read.
    Gone,
    /// The file could not be looked at (an IO error, or a music folder that cannot be read).
    Unsure,
}

fn standing(entry: &Entry, root: Option<&str>) -> Standing {
    match std::fs::metadata(&entry.file.absolute_path) {
        Ok(metadata) if metadata.is_file() => {
            if metadata.len() as i64 == entry.size && ticks_of(&metadata) == entry.write_ticks {
                Standing::Same
            } else {
                Standing::Changed
            }
        }
        Ok(_) => Standing::Changed,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if root.is_some_and(|root| std::fs::read_dir(root).is_ok()) {
                Standing::Gone
            } else {
                Standing::Unsure
            }
        }
        Err(_) => Standing::Unsure,
    }
}

/// The files Octo wrote that Navidrome has not read yet. Cheap to share.
pub struct EditWritten {
    path: Option<PathBuf>,
    clock: Clock,
    state: Mutex<State>,
    /// Serializes saves, so two never write the file at once.
    saving: Mutex<()>,
    sources: OnceLock<Arc<dyn WrittenSources>>,
}

impl EditWritten {
    /// The memory kept in `path`, read back from it; None keeps it in memory only.
    pub fn load(path: Option<PathBuf>) -> Arc<EditWritten> {
        Self::load_with(path, Clock::system())
    }

    /// [`Self::load`] with the time from `clock` (the test seam).
    pub fn load_with(path: Option<PathBuf>, clock: Clock) -> Arc<EditWritten> {
        let mut state = State::default();
        if let Some(path) = &path {
            read_into(path, &mut state);
        }
        Arc::new(EditWritten {
            path,
            clock,
            state: Mutex::new(state),
            saving: Mutex::new(()),
            sources: OnceLock::new(),
        })
    }

    /// Tells the memory where the library is. Once only; until then nothing is served and no path
    /// is mapped to a song.
    pub fn bind(&self, sources: Arc<dyn WrittenSources>) {
        let _ = self.sources.set(sources);
    }

    /// How many writes are remembered.
    pub fn count(&self) -> usize {
        self.state.lock().entries.len()
    }

    /// Whether a write of this song is remembered: its row in the library is older than its file.
    pub fn holds(&self, navidrome_id: &str) -> bool {
        self.state.lock().entries.contains_key(navidrome_id)
    }

    /// Remembers the file just written for its song, with the stamp it carries now. A later write
    /// of the same song replaces the entry.
    pub fn note(&self, file: &ResolvedSongFile) {
        if file.navidrome_id.trim().is_empty() {
            return;
        }
        let Some((size, write_ticks)) = stamp_of(&file.absolute_path) else {
            return;
        };
        self.insert(
            ResolvedSongFile {
                size_bytes: size,
                ..file.clone()
            },
            size,
            write_ticks,
        );
    }

    /// Remembers a file a writer changed that knows its path and not its song: the song is the
    /// one this memory already holds for this very file at the size it had before the write (a
    /// second write before Navidrome read the first, whose row still shows the size from before
    /// both), else the one row of the library that names this very file and had the size the file
    /// had before the write. Notes nothing when the size did not change (the row still proves the
    /// file), when no entry and no row or several match, or while the library has not been read.
    pub fn note_path(&self, path: &str, size_before: u64) {
        let Some((size, write_ticks)) = stamp_of(path) else {
            return;
        };
        if size == size_before as i64 {
            return;
        }
        let full = get_full_path(path);
        let earlier = {
            let state = self.state.lock();
            let mut same = state.entries.values().filter(|entry| {
                entry.size == size_before as i64 && get_full_path(&entry.file.absolute_path) == full
            });
            match (same.next(), same.next()) {
                (Some(entry), None) => Some(entry.file.clone()),
                _ => None,
            }
        };
        if let Some(file) = earlier {
            self.insert(
                ResolvedSongFile {
                    size_bytes: size,
                    ..file
                },
                size,
                write_ticks,
            );
            return;
        }
        let Some(sources) = self.sources.get() else {
            return;
        };
        let Some(index) = sources.rows() else {
            return;
        };
        let mut found: Option<&Arc<LibrarySongRow>> = None;
        for row in index.rows() {
            if row.size != size_before as i64 || !ends_with_path(&full, &row.path) {
                continue;
            }
            if sources
                .path_of(row)
                .is_none_or(|named| get_full_path(&named) != full)
            {
                continue;
            }
            if found.is_some() {
                return;
            }
            found = Some(row);
        }
        let Some(row) = found else {
            return;
        };
        self.insert(
            ResolvedSongFile {
                navidrome_id: row.id.clone(),
                absolute_path: full,
                size_bytes: size,
                title: row.title.clone(),
                artist: row.artist.clone(),
                album: row.album.clone().unwrap_or_default(),
                suffix: row.suffix.clone(),
                duration_seconds: row.duration,
                source: PathSource::NativeApi,
                album_artist: row.album_artist.clone(),
                raw_path: Some(row.path.clone()),
                library_id: row.library_id,
            },
            size,
            write_ticks,
        );
    }

    fn insert(&self, file: ResolvedSongFile, size: i64, write_ticks: i64) {
        let entry = Entry {
            file,
            size,
            write_ticks,
            written_utc: self.clock.now(),
        };
        let mut state = self.state.lock();
        state.entries.insert(entry.file.navidrome_id.clone(), entry);
        while state.entries.len() > MAX_ENTRIES {
            let oldest = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.written_utc)
                .map(|(id, _)| id.clone());
            match oldest {
                Some(id) => state.entries.remove(&id),
                None => break,
            };
        }
        state.dirty = true;
    }

    /// The file Octo wrote for this song, while it still carries the stamp Octo left, is inside
    /// the music folder and is younger than 30 days. A changed or vanished file ends the entry.
    pub fn find(&self, navidrome_id: &str) -> Option<ResolvedSongFile> {
        let entry = self.state.lock().entries.get(navidrome_id).cloned()?;
        let root = self.sources.get()?.root();
        match standing(&entry, Some(root.as_str())) {
            Standing::Same => {}
            Standing::Changed | Standing::Gone => {
                self.end(navidrome_id, &entry);
                return None;
            }
            Standing::Unsure => return None,
        }
        if self.clock.now() - entry.written_utc > KEEP_FOR {
            self.end(navidrome_id, &entry);
            return None;
        }
        if !is_inside(&get_full_path(&entry.file.absolute_path), &root) {
            return None;
        }
        Some(ResolvedSongFile {
            size_bytes: entry.size,
            ..entry.file
        })
    }

    /// Ends the entry of this song unless another write replaced it since `seen`.
    fn end(&self, navidrome_id: &str, seen: &Entry) {
        let mut state = self.state.lock();
        if state
            .entries
            .get(navidrome_id)
            .is_some_and(|now| now.same_write(seen))
        {
            state.entries.remove(navidrome_id);
            state.dirty = true;
        }
    }

    /// Takes a read of the library no scan touched (any other is left alone): a write whose row now shows its last write
    /// and its size has been read by Navidrome, so it needs no memory. A write that changed or
    /// vanished since, and one older than 30 days, ends too.
    pub fn settle(&self, index: &LibraryAlbumIndex) {
        // A read a scan ran through or changed shows a row from before or after, whichever.
        if !index.still {
            return;
        }
        let entries: Vec<(String, Entry)> = {
            let state = self.state.lock();
            state
                .entries
                .iter()
                .map(|(id, entry)| (id.clone(), entry.clone()))
                .collect()
        };
        if entries.is_empty() {
            return;
        }
        let rows: HashMap<&str, &Arc<LibrarySongRow>> =
            index.rows().iter().map(|row| (row.id.as_str(), row)).collect();
        let root = self.sources.get().map(|sources| sources.root());
        let now = self.clock.now();
        for (id, entry) in &entries {
            let ended = now - entry.written_utc > KEEP_FOR
                || match standing(entry, root.as_deref()) {
                    Standing::Changed | Standing::Gone => true,
                    Standing::Unsure => false,
                    Standing::Same => rows.get(id.as_str()).is_some_and(|row| {
                        row.size == entry.size && updated_at_is(row.updated_at.as_deref(), entry.write_ticks)
                    }),
                };
            if ended {
                self.end(id, entry);
            }
        }
    }

    /// Writes the memory to its file when it changed since the last write. A file that could not
    /// be read at boot is read again first, and never written over while it still cannot be.
    pub fn flush(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let _saving = self.saving.lock();
        let text = {
            let mut state = self.state.lock();
            if state.boot_failed {
                read_into(path, &mut state);
                if state.boot_failed {
                    return;
                }
                state.dirty = true;
            }
            if !state.dirty {
                return;
            }
            state.dirty = false;
            let saved = Saved {
                entries: state
                    .entries
                    .iter()
                    .map(|(id, entry)| (id.clone(), entry.saved()))
                    .collect(),
            };
            serde_json::to_string_pretty(&saved).unwrap_or_default()
        };
        if let Err(e) = state_file::save_atomic(path, &text) {
            warn!("edit-written.json could not be saved: {e}");
            self.state.lock().dirty = true;
        }
    }

    /// The timer the file is written from, and the last write on shutdown, as a worker.
    pub async fn run_flusher(self: Arc<Self>, token: CancellationToken) -> anyhow::Result<()> {
        let written = Arc::clone(&self);
        state_file::flush_every(SAVE_EVERY, token, Arc::new(move || written.flush())).await
    }
}

/// Sources over a folder, for tests: the rows are the test's own, and a row names the file at its
/// path under the folder.
#[cfg(test)]
pub(crate) struct FolderSources {
    root: String,
    rows: Mutex<Option<Arc<LibraryAlbumIndex>>>,
}

#[cfg(test)]
impl FolderSources {
    pub(crate) fn new(root: &Path) -> Arc<FolderSources> {
        Arc::new(FolderSources {
            root: root.to_string_lossy().into_owned(),
            rows: Mutex::new(None),
        })
    }

    /// The library as read now.
    pub(crate) fn read(&self, rows: Vec<LibrarySongRow>) {
        *self.rows.lock() = Some(Arc::new(LibraryAlbumIndex::new(rows)));
    }
}

#[cfg(test)]
impl WrittenSources for FolderSources {
    fn rows(&self) -> Option<Arc<LibraryAlbumIndex>> {
        self.rows.lock().clone()
    }

    fn path_of(&self, row: &LibrarySongRow) -> Option<String> {
        let full = format!("{}/{}", self.root, row.path);
        std::fs::metadata(&full)
            .ok()
            .filter(|m| m.is_file())
            .map(|_| full)
    }

    fn root(&self) -> String {
        self.root.clone()
    }
}

#[cfg(test)]
#[path = "edit_written_tests.rs"]
mod tests;
