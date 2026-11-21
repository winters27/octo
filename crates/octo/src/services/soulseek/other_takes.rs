//! The other takes of catalog tracks: the videos an imitation proved to be another recording than
//! the catalog track their song is, filed by the track's ISRC in `other-takes.json` beside the
//! registry's file. One entry per track: its choice key and catalog length (so a routing with no
//! ISRC finds it when exactly one track of its names fits its length), the MusicBrainz recordings of
//! the ISRC (saved at the first mark), the marked videos (oldest first, at most
//! [`MAX_TAKES_PER_SONG`]) and a video an imitation proved to be one of those recordings. Every
//! change raises the entry's own change number. Entries are never put out.
//!
//! A mark never refuses: a person may still choose a marked video, and a song whose videos are all
//! marked still plays one.
//!
//! Lock order: the store's one lock is taken last. Nothing else is locked while it is held, and the
//! store never takes another lock.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use octo_core::common::SongIdentity;
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::stream_choices::{LENGTH_TOLERANCE, StreamChoices};
use crate::services::family::store_file;
use crate::services::state_file;

/// The words the store's messages name it by.
const AREA: &str = "Other takes";

/// The store's file, beside the registry's.
const FILE_NAME: &str = "other-takes.json";

/// How many marked videos one track keeps; the oldest goes first.
pub const MAX_TAKES_PER_SONG: usize = 64;

/// What the take store knows of one routing's catalog track. Empty when the routing has no take.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Takes {
    /// The entry's ISRC, in its one spelling.
    pub isrc: Option<String>,
    /// The marked videos, oldest first.
    pub videos: Vec<String>,
    /// The MusicBrainz recordings of the ISRC, saved at the first mark.
    pub recordings: Vec<String>,
    /// A video an imitation proved to be one of `recordings`.
    pub proven: Option<String>,
    /// The entry's own change number.
    pub seq: u64,
}

impl Takes {
    /// Whether `video` is one of the marked videos.
    pub fn marks(&self, video: &str) -> bool {
        !video.is_empty() && self.videos.iter().any(|known| known == video)
    }

    /// Whether no video is marked.
    pub fn is_empty(&self) -> bool {
        self.videos.is_empty()
    }

    fn of(entry: &TakeEntry) -> Self {
        Takes {
            isrc: Some(entry.isrc.clone()),
            videos: entry.videos.clone(),
            recordings: entry.recordings.clone(),
            proven: entry.proven.clone(),
            seq: entry.seq,
        }
    }
}

/// One track's entry as `other-takes.json` keeps it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct TakeEntry {
    #[serde(deserialize_with = "state_file::null_as_default")]
    isrc: String,
    /// The routing's choice key ([`StreamChoices::key_of`]) at the first mark that had one.
    #[serde(deserialize_with = "state_file::null_as_default")]
    key: String,
    /// The track's catalog length ([`StreamChoices::catalog_seconds`]) at the first mark that knew it.
    #[serde(skip_serializing_if = "Option::is_none")]
    seconds: Option<i32>,
    #[serde(deserialize_with = "state_file::null_as_default")]
    recordings: Vec<String>,
    #[serde(deserialize_with = "state_file::null_as_default")]
    videos: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proven: Option<String>,
    seq: u64,
}

/// `other-takes.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct TakesFile {
    /// The last change number handed out.
    seq: u64,
    #[serde(deserialize_with = "state_file::null_as_default")]
    takes: Vec<TakeEntry>,
}

#[derive(Default)]
struct State {
    seq: u64,
    /// By ISRC, in the order first marked.
    by_isrc: IndexMap<String, TakeEntry>,
    /// The ISRCs filed under each choice key.
    by_key: HashMap<String, Vec<String>>,
    /// A change not written yet (a save failed); the registry's flush writes it.
    dirty: bool,
}

impl State {
    fn file(&self) -> TakesFile {
        TakesFile {
            seq: self.seq,
            takes: self.by_isrc.values().cloned().collect(),
        }
    }

    fn index(&mut self, key: &str, isrc: &str) {
        if key.is_empty() {
            return;
        }
        let isrcs = self.by_key.entry(key.to_string()).or_default();
        if !isrcs.iter().any(|known| known == isrc) {
            isrcs.push(isrc.to_string());
        }
    }
}

/// The take store.
pub struct OtherTakes {
    path: Option<PathBuf>,
    state: Mutex<State>,
    /// Held by a write of the file, so writes go out in order.
    saving: Mutex<()>,
}

impl OtherTakes {
    /// The store beside the registry's file at `registry_path`, loaded now; in memory only with no
    /// path. A file that cannot be read is kept aside ([`store_file::load_in`]) and the store starts
    /// empty.
    pub fn open(registry_path: Option<&Path>) -> Self {
        let path = registry_path.map(|path| path.with_file_name(FILE_NAME));
        let (file, _) = store_file::load_in::<TakesFile>(path.as_deref(), AREA);
        let mut state = State {
            seq: file.seq,
            ..State::default()
        };
        for entry in file.takes {
            let Some(isrc) = SongIdentity::normalize_isrc(&entry.isrc) else {
                continue;
            };
            let mut entry = TakeEntry {
                isrc: isrc.clone(),
                ..entry
            };
            entry.videos.retain(|video| !video.is_empty());
            let excess = entry.videos.len().saturating_sub(MAX_TAKES_PER_SONG);
            entry.videos.drain(..excess);
            state.seq = state.seq.max(entry.seq);
            let key = entry.key.clone();
            state.by_isrc.insert(isrc.clone(), entry);
            state.index(&key, &isrc);
        }
        OtherTakes {
            path,
            state: Mutex::new(state),
            saving: Mutex::new(()),
        }
    }

    /// What the store knows of the track `routing` names: the entry of its ISRC; with no ISRC, the
    /// one entry of its choice key whose catalog length is known and within [`LENGTH_TOLERANCE`] of
    /// the routing's known catalog length, only when exactly one such entry exists. Empty otherwise.
    pub fn for_routing(&self, routing: &SoulseekRouting) -> Takes {
        if routing.kind != RoutingKind::Song {
            return Takes::default();
        }
        let isrc = routing.isrc.as_deref().and_then(SongIdentity::normalize_isrc);
        let key = StreamChoices::key_of(routing);
        let seconds = StreamChoices::catalog_seconds(routing);
        let state = self.state.lock();
        if let Some(isrc) = isrc {
            return state.by_isrc.get(&isrc).map(Takes::of).unwrap_or_default();
        }
        let (Some(key), Some(seconds)) = (key, seconds) else {
            return Takes::default();
        };
        let mut fits = state
            .by_key
            .get(&key)
            .into_iter()
            .flatten()
            .filter_map(|isrc| state.by_isrc.get(isrc))
            .filter(|entry| {
                entry
                    .seconds
                    .is_some_and(|known| (known - seconds).abs() <= LENGTH_TOLERANCE)
            });
        match (fits.next(), fits.next()) {
            (Some(only), None) => Takes::of(only),
            _ => Takes::default(),
        }
    }

    /// The entry of `isrc` (any spelling), for a library file that names its ISRC.
    pub fn for_isrc(&self, isrc: &str) -> Takes {
        let Some(isrc) = SongIdentity::normalize_isrc(isrc) else {
            return Takes::default();
        };
        self.state
            .lock()
            .by_isrc
            .get(&isrc)
            .map(Takes::of)
            .unwrap_or_default()
    }

    /// Every marked video of every track.
    pub fn marked_videos(&self) -> HashSet<String> {
        self.state
            .lock()
            .by_isrc
            .values()
            .flat_map(|entry| entry.videos.iter().cloned())
            .collect()
    }

    /// Marks `video` another take of the track `routing` names, by the routing's ISRC: the entry is
    /// made with the routing's choice key, catalog length and `recordings` (S) when it is new, and a
    /// blank key, length or S is filled; the video is added once (the oldest out past
    /// [`MAX_TAKES_PER_SONG`]); a proven video that is `video` is cleared. Written at once. True when
    /// anything changed. A routing with no ISRC marks nothing.
    pub fn mark(&self, routing: &SoulseekRouting, video: &str, recordings: &[String]) -> bool {
        if video.is_empty() || routing.kind != RoutingKind::Song {
            return false;
        }
        let Some(isrc) = routing.isrc.as_deref().and_then(SongIdentity::normalize_isrc) else {
            return false;
        };
        let key = StreamChoices::key_of(routing).unwrap_or_default();
        let seconds = StreamChoices::catalog_seconds(routing);
        let mut once: Vec<String> = Vec::new();
        for recording in recordings {
            let recording = recording.trim();
            if !recording.is_empty() && !once.iter().any(|known| known == recording) {
                once.push(recording.to_string());
            }
        }
        let changed = {
            let mut guard = self.state.lock();
            let state = &mut *guard;
            let next = state.seq + 1;
            let created = !state.by_isrc.contains_key(&isrc);
            let entry = state.by_isrc.entry(isrc.clone()).or_insert_with(|| TakeEntry {
                isrc: isrc.clone(),
                ..TakeEntry::default()
            });
            let mut changed = created;
            if entry.key.is_empty() && !key.is_empty() {
                entry.key = key;
                changed = true;
            }
            if entry.seconds.is_none() && seconds.is_some() {
                entry.seconds = seconds;
                changed = true;
            }
            if entry.recordings.is_empty() && !once.is_empty() {
                entry.recordings = once;
                changed = true;
            }
            if !entry.videos.iter().any(|known| known == video) {
                entry.videos.push(video.to_string());
                let excess = entry.videos.len().saturating_sub(MAX_TAKES_PER_SONG);
                entry.videos.drain(..excess);
                changed = true;
            }
            if entry.proven.as_deref() == Some(video) {
                entry.proven = None;
                changed = true;
            }
            if changed {
                entry.seq = next;
            }
            let entry_key = entry.key.clone();
            if changed {
                state.seq = next;
                state.dirty = true;
                state.index(&entry_key, &isrc);
            }
            changed
        };
        if changed {
            self.save();
        }
        changed
    }

    /// Takes `video` off the track of `isrc` (any spelling). Written at once. True when it was marked.
    pub fn unmark(&self, isrc: &str, video: &str) -> bool {
        let Some(isrc) = SongIdentity::normalize_isrc(isrc) else {
            return false;
        };
        let changed = {
            let mut guard = self.state.lock();
            let state = &mut *guard;
            let next = state.seq + 1;
            match state.by_isrc.get_mut(&isrc) {
                Some(entry) if entry.videos.iter().any(|known| known == video) => {
                    entry.videos.retain(|known| known != video);
                    entry.seq = next;
                    state.seq = next;
                    state.dirty = true;
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.save();
        }
        changed
    }

    /// Keeps `video` as the video an imitation proved to be one of the recordings of the track of
    /// `isrc` (any spelling). Never a marked video, and only for a track with an entry. Written at
    /// once. True when it changed.
    pub fn set_proven_video(&self, isrc: &str, video: &str) -> bool {
        let Some(isrc) = SongIdentity::normalize_isrc(isrc) else {
            return false;
        };
        if video.is_empty() {
            return false;
        }
        let changed = {
            let mut guard = self.state.lock();
            let state = &mut *guard;
            let next = state.seq + 1;
            match state.by_isrc.get_mut(&isrc) {
                Some(entry)
                    if !entry.videos.iter().any(|known| known == video)
                        && entry.proven.as_deref() != Some(video) =>
                {
                    entry.proven = Some(video.to_string());
                    entry.seq = next;
                    state.seq = next;
                    state.dirty = true;
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.save();
        }
        changed
    }

    /// Forgets `video` as every track's proven video: YouTube confirmed it gone, or a song refused
    /// it. Written at once. True when any entry named it.
    pub fn clear_proven_video(&self, video: &str) -> bool {
        if video.is_empty() {
            return false;
        }
        let changed = {
            let mut guard = self.state.lock();
            let state = &mut *guard;
            let mut seq = state.seq;
            for entry in state.by_isrc.values_mut() {
                if entry.proven.as_deref() == Some(video) {
                    entry.proven = None;
                    seq += 1;
                    entry.seq = seq;
                }
            }
            let changed = seq != state.seq;
            if changed {
                state.seq = seq;
                state.dirty = true;
            }
            changed
        };
        if changed {
            self.save();
        }
        changed
    }

    /// Writes a change a failed save left unwritten. Called by the registry's flush.
    pub fn flush(&self) {
        if self.state.lock().dirty {
            self.save();
        }
    }

    fn save(&self) {
        let Some(path) = self.path.as_deref() else {
            self.state.lock().dirty = false;
            return;
        };
        let result = store_file::try_save_with(Some(path), &self.saving, AREA, || {
            let mut state = self.state.lock();
            state.dirty = false;
            state.file()
        });
        if result.is_err() {
            self.state.lock().dirty = true;
        }
    }
}

#[cfg(test)]
#[path = "other_takes_tests.rs"]
mod tests;
