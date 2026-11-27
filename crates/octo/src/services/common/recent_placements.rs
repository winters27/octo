//! The files downloads placed lately, kept until the library server lists them, so the next song
//! of the same album joins them before any scan has run. Kept in `recent-placements.json`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use octo_core::common::dotnet;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::services::library::navidrome_song_path_resolver::get_full_path;
use crate::services::state_file;

/// The newest placements kept for one album, by its album key, album artist key and written
/// album id.
pub const PER_GROUP: usize = 8;

/// The placements kept in all, the oldest going first.
pub const IN_TOTAL: usize = 2_000;

/// Who sees a placed file: everyone, in the shared library, or the members its copy in the family
/// pool is linked for.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum PlacedScope {
    #[default]
    Shared,
    /// The members' names in lower case, sorted, none twice.
    Members(Vec<String>),
}

impl PlacedScope {
    /// The scope of a file placed for `members`: the shared library when there are none.
    pub fn of(members: Option<&[String]>) -> PlacedScope {
        let mut names: Vec<String> = members
            .unwrap_or_default()
            .iter()
            .map(|name| name.trim().to_lowercase())
            .filter(|name| !name.is_empty())
            .collect();
        names.sort();
        names.dedup();
        if names.is_empty() {
            PlacedScope::Shared
        } else {
            PlacedScope::Members(names)
        }
    }

    /// The members' names; none for the shared library.
    fn names(&self) -> &[String] {
        match self {
            PlacedScope::Shared => &[],
            PlacedScope::Members(names) => names,
        }
    }
}

/// One placed file as it is kept: where it is, who it is for, and two hints of which album it is
/// of (the album's key and the album artist's key). The hints only say which files to open; what
/// the files hold decides.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Placed {
    pub path: String,
    /// The members it is for, lower case and sorted; none for the shared library.
    pub members: Vec<String>,
    pub album: String,
    pub album_artist: String,
    /// The album id its tags were written with, in lower case, when it joined an album that has
    /// one.
    pub album_id: Option<String>,
}

impl Placed {
    pub fn new(
        path: &str,
        scope: &PlacedScope,
        album: &str,
        album_artist: &str,
        album_id: Option<&str>,
    ) -> Placed {
        Placed {
            path: path.to_string(),
            members: scope.names().to_vec(),
            album: album.to_string(),
            album_artist: album_artist.to_string(),
            album_id: album_id
                .map(|id| id.trim().to_lowercase())
                .filter(|id| !id.is_empty()),
        }
    }

    /// The album group the cap counts: its two keys and its written album id.
    fn group(&self) -> (String, String, String) {
        (
            self.album.clone(),
            self.album_artist.clone(),
            self.album_id.clone().unwrap_or_default(),
        )
    }
}

struct State {
    /// Oldest first.
    entries: Vec<Placed>,
    /// The file could not be read at start: nothing is written over it until it can be.
    unread: bool,
}

/// What is saved, and what is on disk of it. Only the newest text waiting is ever written.
#[derive(Default)]
struct Saves {
    next: AtomicU64,
    newest: Mutex<Option<(u64, String)>>,
    written: Mutex<u64>,
}

/// The files placed lately, newest last, kept to [`PER_GROUP`] for each album and [`IN_TOTAL`] in
/// all. One writer: every change saves the whole list, on a blocking thread inside a runtime, and
/// only the newest of several waiting saves is written.
pub struct RecentPlacements {
    path: Option<PathBuf>,
    state: Mutex<State>,
    saves: Arc<Saves>,
}

impl RecentPlacements {
    /// The placements kept at `path`; none kept in a file with `None`. A file that does not parse
    /// (invalid UTF-8 included) is read as empty, and the next save replaces it; a file that
    /// cannot be read at all is left alone until it can be.
    pub fn new(path: Option<PathBuf>) -> RecentPlacements {
        let (entries, unread) = match &path {
            Some(path) => load(path),
            None => (Vec::new(), false),
        };
        let mut state = State { entries, unread };
        trim(&mut state.entries);
        RecentPlacements {
            path,
            state: Mutex::new(state),
            saves: Arc::default(),
        }
    }

    /// Keeps `entry` as the newest placement, in the place of any earlier one of the same file.
    pub fn note(&self, entry: Placed) {
        if dotnet::is_blank(&entry.path) || entry.album.is_empty() {
            return;
        }
        let mut state = self.state.lock();
        state.entries.retain(|kept| !same_path(&kept.path, &entry.path));
        state.entries.push(entry);
        trim(&mut state.entries);
        self.save(&mut state);
    }

    /// Forgets the placement of the file at `path`.
    pub fn forget(&self, path: &str) {
        let mut state = self.state.lock();
        let before = state.entries.len();
        state.entries.retain(|kept| !same_path(&kept.path, path));
        if state.entries.len() != before {
            self.save(&mut state);
        }
    }

    /// The placements for exactly `scope` whose hints are these two keys, newest first.
    pub fn of(&self, scope: &PlacedScope, album: &str, album_artist: &str) -> Vec<Placed> {
        self.state
            .lock()
            .entries
            .iter()
            .rev()
            .filter(|kept| {
                kept.album == album
                    && kept.album_artist == album_artist
                    && kept.members.as_slice() == scope.names()
            })
            .cloned()
            .collect()
    }

    /// How many placements are kept.
    pub fn len(&self) -> usize {
        self.state.lock().entries.len()
    }

    /// Whether none is kept.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Saves the list as it stands. Called with the state locked, so saves are numbered in the
    /// order the changes were made.
    fn save(&self, state: &mut State) {
        let Some(path) = &self.path else {
            return;
        };
        if state.unread {
            match load(path) {
                (_, true) => return,
                (on_disk, false) => {
                    let mut merged = on_disk;
                    for entry in state.entries.drain(..) {
                        merged.retain(|kept| !same_path(&kept.path, &entry.path));
                        merged.push(entry);
                    }
                    trim(&mut merged);
                    state.entries = merged;
                    state.unread = false;
                }
            }
        }
        let text = match serde_json::to_string_pretty(&state.entries) {
            Ok(text) => text,
            Err(e) => {
                warn!("Could not save {}: {e}", path.display());
                return;
            }
        };
        let number = self.saves.next.fetch_add(1, Ordering::SeqCst) + 1;
        *self.saves.newest.lock() = Some((number, text));
        let (saves, path) = (Arc::clone(&self.saves), path.clone());
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn_blocking(move || write_newest(&saves, &path));
            }
            Err(_) => write_newest(&saves, &path),
        }
    }

    /// Writes any save still waiting, for a test that reads the file back.
    #[cfg(test)]
    pub(crate) fn flush(&self) {
        if let Some(path) = &self.path {
            write_newest(&self.saves, path);
        }
    }
}

/// Writes the newest save not written yet, if any: one writer at a time, never an older text
/// after a newer one.
fn write_newest(saves: &Saves, path: &Path) {
    let mut written = saves.written.lock();
    let Some((number, text)) = saves.newest.lock().take() else {
        return;
    };
    if number <= *written {
        return;
    }
    match state_file::save_atomic(path, &text) {
        Ok(()) => *written = number,
        Err(e) => warn!("Could not save {}: {e}", path.display()),
    }
}

/// The placements in the file, and whether the file could not be read (an error other than text
/// that does not parse).
fn load(path: &Path) -> (Vec<Placed>, bool) {
    match state_file::read_text(path) {
        Ok(None) => (Vec::new(), false),
        Ok(Some(text)) => match serde_json::from_str::<Option<Vec<Placed>>>(&text) {
            Ok(entries) => (
                entries
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|entry| !dotnet::is_blank(&entry.path))
                    .collect(),
                false,
            ),
            Err(e) => {
                warn!(
                    "{} does not parse, so no recent placement is known: {e}",
                    path.display()
                );
                (Vec::new(), false)
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            warn!(
                "{} is not text, so no recent placement is known: {e}",
                path.display()
            );
            (Vec::new(), false)
        }
        Err(e) => {
            warn!(
                "{} could not be read, so placements are kept in memory only: {e}",
                path.display()
            );
            (Vec::new(), true)
        }
    }
}

/// Keeps the newest [`PER_GROUP`] of each album and the newest [`IN_TOTAL`] in all. `entries` are
/// oldest first.
fn trim(entries: &mut Vec<Placed>) {
    let mut counts: HashMap<(String, String, String), usize> = HashMap::new();
    let mut keep = vec![true; entries.len()];
    for (index, entry) in entries.iter().enumerate().rev() {
        let count = counts.entry(entry.group()).or_default();
        *count += 1;
        if *count > PER_GROUP {
            keep[index] = false;
        }
    }
    let mut index = 0;
    entries.retain(|_| {
        let kept = keep[index];
        index += 1;
        kept
    });
    if entries.len() > IN_TOTAL {
        entries.drain(..entries.len() - IN_TOTAL);
    }
}

/// Whether two paths are the same file by name, whatever their capitals.
fn same_path(a: &str, b: &str) -> bool {
    dotnet::eq_ignore_case(&get_full_path(a), &get_full_path(b))
}
