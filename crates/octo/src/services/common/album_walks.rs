//! Persisted journal of Album-mode background walks (`<config>/album-walks.json`).
//!
//! Each single-track heart that triggers an Album-mode walk records its remaining track ids here
//! before the first track starts. As each track finishes, that track is removed from `remaining`;
//! when the last track finishes, the record is removed. Taking back the trigger song's heart
//! cancels the walk and deletes its record; a track finishing afterward never recreates a removed
//! record.
//!
//! File failure rules:
//! - A parse error copies the broken file aside as `album-walks.json.bad-<ticks>`, loads empty,
//!   and reports `AlbumWalksStatus::BadFile`.
//! - An I/O error on read keeps the store memory-only without overwriting the file on disk. Each
//!   later mutation retries reading the file once; if it succeeds, late-loaded records merge with
//!   live records (minus tombstones for walks removed while memory-only) and notify any registered
//!   late-load handler.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use octo_core::common::dotnet::eq_ignore_case;
use octo_core::fingerprint::heart_gate::AcquisitionOrigin;
use octo_core::json::datetime;
use octo_core::settings::DownloadSource;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::gate_parked_store::{RealStoreIo, StoreIo};

const STORE_VERSION: u32 = 1;

/// One persisted Album-mode background walk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct AlbumWalkRecord {
    /// Unique record id assigned when the walk begins.
    pub id: String,
    pub provider: String,
    pub album_id: String,
    /// External id of the song whose heart triggered this Album-mode walk.
    pub trigger_song: String,
    /// Person whose heart triggered the walk (empty when anonymous).
    #[serde(default)]
    pub person: String,
    /// Acquisition origin of the trigger heart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<AcquisitionOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_override: Option<DownloadSource>,
    #[serde(with = "datetime::utc")]
    pub started_utc: DateTime<Utc>,
    /// External track ids still remaining to download in album order.
    #[serde(default)]
    pub remaining: Vec<String>,
}

/// Health status of `album-walks.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlbumWalksStatus {
    /// Healthy (or in-memory only).
    Ok,
    /// A corrupt file was copied aside as `.bad-<ticks>` and remains on disk.
    BadFile { copies: Vec<String> },
    /// Initial load hit an I/O error; the store is memory-only until the file becomes readable.
    ReadError { message: String },
    /// A write hit an I/O error; in-memory state stays live.
    WriteError { message: String },
}

/// Hook wired by the heart take-back book so an Album-mode walk registers its child cancellation
/// token under its trigger song's heart and is cancelled when that heart is taken back.
pub trait WalkTakeBackHook: Send + Sync {
    /// Registers a running Album-mode walk's cancellation token for `(provider, trigger_song,
    /// person)`. Returns a drop guard that unregisters the walk when the walk task ends.
    fn register_walk(
        &self,
        provider: &str,
        trigger_song: &str,
        person: &str,
        stop: CancellationToken,
    ) -> Box<dyn Send + Sync>;
}

/// Callback notified when an `EIO` read recovers later and yields saved walk records to resume.
pub type WalkLateLoadHandler = Arc<dyn Fn(Vec<AlbumWalkRecord>) + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WalksFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    walks: Vec<AlbumWalkRecord>,
}

fn default_version() -> u32 {
    STORE_VERSION
}

impl Default for WalksFile {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            walks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TriggerKey {
    provider: String,
    trigger_song: String,
    person: String,
}

impl TriggerKey {
    fn new(provider: &str, trigger_song: &str, person: &str) -> Self {
        Self {
            provider: provider.to_string(),
            trigger_song: trigger_song.to_string(),
            person: person.trim().to_ascii_lowercase(),
        }
    }
}

struct InnerState {
    /// Records live in this process (added or resumed).
    live: HashMap<String, AlbumWalkRecord>,
    /// Loaded records not yet claimed by startup resumption; always unioned into writes so a
    /// live write never drops an unresumed record.
    pending_loaded: HashMap<String, AlbumWalkRecord>,
    /// Record ids explicitly removed while `io_memory_only` is active.
    tombstone_ids: HashSet<String>,
    /// Trigger keys explicitly removed while `io_memory_only` is active.
    tombstone_triggers: HashSet<TriggerKey>,
    /// True when initial read failed with an I/O error; suppresses writes until a retry reads.
    io_memory_only: bool,
    status: AlbumWalksStatus,
    dirty_gen: u64,
    flushed_gen: u64,
    last_write_error: Option<String>,
}

impl InnerState {
    fn snapshot_records(&self) -> Vec<AlbumWalkRecord> {
        let mut by_id: HashMap<&str, &AlbumWalkRecord> = HashMap::new();
        for (id, rec) in &self.pending_loaded {
            by_id.insert(id.as_str(), rec);
        }
        for (id, rec) in &self.live {
            by_id.insert(id.as_str(), rec);
        }
        let mut records: Vec<AlbumWalkRecord> = by_id.into_values().cloned().collect();
        records.sort_by(|a, b| a.started_utc.cmp(&b.started_utc).then_with(|| a.id.cmp(&b.id)));
        records
    }

    fn bump_dirty(&mut self) -> u64 {
        self.dirty_gen = self.dirty_gen.wrapping_add(1);
        self.dirty_gen
    }
}

/// Persisted journal of Album-mode background walks (`album-walks.json`).
pub struct AlbumWalks {
    path: Option<PathBuf>,
    io: Arc<dyn StoreIo>,
    state: Mutex<InnerState>,
    write_lock: AsyncMutex<()>,
    write_done: tokio::sync::Notify,
    next_id: AtomicU64,
    late_load_handler: Mutex<Option<WalkLateLoadHandler>>,
}

impl AlbumWalks {
    /// Opens the journal at `path`, or creates an in-memory journal when `None`.
    pub fn new(path: Option<PathBuf>) -> Self {
        Self::with_io(path, Arc::new(RealStoreIo))
    }

    /// Opens the journal with a custom [`StoreIo`] implementation (for tests).
    pub fn with_io(path: Option<PathBuf>, io: Arc<dyn StoreIo>) -> Self {
        let path = path.filter(|p| !p.as_os_str().to_string_lossy().trim().is_empty());
        let mut state = InnerState {
            live: HashMap::new(),
            pending_loaded: HashMap::new(),
            tombstone_ids: HashSet::new(),
            tombstone_triggers: HashSet::new(),
            io_memory_only: false,
            status: AlbumWalksStatus::Ok,
            dirty_gen: 0,
            flushed_gen: 0,
            last_write_error: None,
        };

        if let Some(file_path) = path.as_deref() {
            Self::load_initial(file_path, io.as_ref(), &mut state);
        }

        Self {
            path,
            io,
            state: Mutex::new(state),
            write_lock: AsyncMutex::new(()),
            write_done: tokio::sync::Notify::new(),
            next_id: AtomicU64::new(1),
            late_load_handler: Mutex::new(None),
        }
    }

    fn load_initial(path: &Path, io: &dyn StoreIo, state: &mut InnerState) {
        let existing_bad = io.list_bad_copies(path);
        match io.read_text(path) {
            Ok(None) => {
                if !existing_bad.is_empty() {
                    state.status = AlbumWalksStatus::BadFile { copies: existing_bad };
                }
            }
            Ok(Some(text)) => match serde_json::from_str::<WalksFile>(&text) {
                Ok(file) => {
                    for rec in file.walks {
                        if !rec.id.is_empty() && !rec.album_id.is_empty() && !rec.remaining.is_empty() {
                            state.pending_loaded.insert(rec.id.clone(), rec);
                        }
                    }
                    if !existing_bad.is_empty() {
                        state.status = AlbumWalksStatus::BadFile { copies: existing_bad };
                    }
                }
                Err(parse_err) => {
                    warn!(
                        "Album walks file {} failed to parse ({parse_err}); copying aside and starting empty",
                        path.display()
                    );
                    let ticks = Utc::now().timestamp_nanos_opt().unwrap_or_default();
                    let bad_path = PathBuf::from(format!("{}.bad-{ticks}", path.display()));
                    if let Err(copy_err) = io.copy_aside(path, &bad_path) {
                        warn!(
                            "Could not copy broken album walks file {} aside: {copy_err}",
                            path.display()
                        );
                    }
                    let mut copies = io.list_bad_copies(path);
                    if copies.is_empty()
                        && let Some(name) = bad_path.file_name().and_then(|n| n.to_str())
                    {
                        copies.push(name.to_string());
                    }
                    state.status = AlbumWalksStatus::BadFile { copies };
                }
            },
            Err(io_err) => {
                warn!(
                    "Album walks file {} could not be read ({io_err}); staying memory-only without overwriting",
                    path.display()
                );
                state.io_memory_only = true;
                state.status = AlbumWalksStatus::ReadError {
                    message: io_err.to_string(),
                };
            }
        }
    }

    /// Registers a handler invoked if a previously unreadable `album-walks.json` becomes readable
    /// on a later mutation and yields saved walk records to resume.
    pub fn set_late_load_handler(&self, handler: WalkLateLoadHandler) {
        *self.late_load_handler.lock() = Some(handler);
    }

    /// Current file health status.
    pub fn status(&self) -> AlbumWalksStatus {
        self.state.lock().status.clone()
    }

    /// Returns the on-disk path, if any.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Allocates a unique walk id.
    pub fn next_walk_id(&self) -> String {
        let seq = self.next_id.fetch_add(1, Ordering::AcqRel);
        format!("walk-{}-{seq}", uuid::Uuid::new_v4().simple())
    }

    /// Claims all walk records loaded from disk at startup so the caller can resume them.
    /// Claimed records move from `pending_loaded` into `live` so they remain persisted until each
    /// finishes or is cancelled.
    pub fn take_loaded_for_resume(&self) -> Vec<AlbumWalkRecord> {
        let mut state = self.state.lock();
        let drained: Vec<(String, AlbumWalkRecord)> = state.pending_loaded.drain().collect();
        let mut claimed = Vec::with_capacity(drained.len());
        for (id, rec) in drained {
            state.live.insert(id, rec.clone());
            claimed.push(rec);
        }
        claimed.sort_by(|a, b| a.started_utc.cmp(&b.started_utc).then_with(|| a.id.cmp(&b.id)));
        claimed
    }

    /// Returns all currently active and unresumed walk records (sorted oldest first).
    pub fn snapshot(&self) -> Vec<AlbumWalkRecord> {
        self.state.lock().snapshot_records()
    }

    /// Inserts or replaces `record` and schedules an atomic write-through save.
    pub fn upsert(self: &Arc<Self>, record: AlbumWalkRecord) -> u64 {
        let (generation, late_loaded) = {
            let mut state = self.state.lock();
            let late = self.try_recover_io_locked(&mut state);
            state.tombstone_ids.remove(&record.id);
            let trig = TriggerKey::new(&record.provider, &record.trigger_song, &record.person);
            state.tombstone_triggers.remove(&trig);
            state.pending_loaded.remove(&record.id);
            state.live.insert(record.id.clone(), record);
            (state.bump_dirty(), late)
        };
        self.dispatch_late_loaded(late_loaded);
        self.schedule_flush(generation);
        generation
    }

    /// Removes `track_id` from `walk_id`'s `remaining` list, removing the whole record when
    /// `remaining` becomes empty. Never recreates a record that was already removed (for example by
    /// taking back the trigger heart while a track was still in flight).
    pub fn track_ended(self: &Arc<Self>, walk_id: &str, track_id: &str) -> bool {
        let (changed, generation, late_loaded) = {
            let mut state = self.state.lock();
            let late = self.try_recover_io_locked(&mut state);
            let Some(rec) = state.live.get_mut(walk_id) else {
                return false;
            };
            let before = rec.remaining.len();
            rec.remaining.retain(|id| id != track_id);
            if rec.remaining.len() == before {
                (false, state.dirty_gen, late)
            } else {
                if rec.remaining.is_empty() {
                    state.live.remove(walk_id);
                    if state.io_memory_only {
                        state.tombstone_ids.insert(walk_id.to_string());
                    }
                }
                (true, state.bump_dirty(), late)
            }
        };
        self.dispatch_late_loaded(late_loaded);
        if changed {
            self.schedule_flush(generation);
        }
        changed
    }

    /// Removes a walk record by `walk_id`. Returns `true` if a record was removed.
    pub fn remove(self: &Arc<Self>, walk_id: &str) -> bool {
        let (removed, generation, late_loaded) = {
            let mut state = self.state.lock();
            let late = self.try_recover_io_locked(&mut state);
            let removed =
                state.live.remove(walk_id).is_some() || state.pending_loaded.remove(walk_id).is_some();
            if state.io_memory_only {
                state.tombstone_ids.insert(walk_id.to_string());
            }
            let generation = if removed {
                state.bump_dirty()
            } else {
                state.dirty_gen
            };
            (removed, generation, late)
        };
        self.dispatch_late_loaded(late_loaded);
        if removed {
            self.schedule_flush(generation);
        }
        removed
    }

    /// Removes every walk triggered by `(provider, trigger_song)` for `person` (case-insensitive).
    /// Non-blocking under a short mutex so take-back callers can invoke it without awaiting I/O.
    /// Returns the removed walk ids.
    pub fn remove_for_trigger(
        self: &Arc<Self>,
        provider: &str,
        trigger_song: &str,
        person: &str,
    ) -> Vec<String> {
        let person_trimmed = person.trim();
        let matches_record = |rec: &AlbumWalkRecord| {
            rec.provider == provider
                && rec.trigger_song == trigger_song
                && (person_trimmed.is_empty() || eq_ignore_case(&rec.person, person_trimmed))
        };
        let (removed_ids, generation, late_loaded) = {
            let mut state = self.state.lock();
            let late = self.try_recover_io_locked(&mut state);
            let mut removed_ids = Vec::new();
            state.live.retain(|id, rec| {
                if matches_record(rec) {
                    removed_ids.push(id.clone());
                    false
                } else {
                    true
                }
            });
            state.pending_loaded.retain(|id, rec| {
                if matches_record(rec) {
                    removed_ids.push(id.clone());
                    false
                } else {
                    true
                }
            });
            if state.io_memory_only {
                state
                    .tombstone_triggers
                    .insert(TriggerKey::new(provider, trigger_song, person_trimmed));
                for id in &removed_ids {
                    state.tombstone_ids.insert(id.clone());
                }
            }
            let generation = if !removed_ids.is_empty() {
                state.bump_dirty()
            } else {
                state.dirty_gen
            };
            (removed_ids, generation, late)
        };
        self.dispatch_late_loaded(late_loaded);
        if !removed_ids.is_empty() {
            self.schedule_flush(generation);
        }
        removed_ids
    }

    /// Awaits completion of all writes queued up to now.
    pub async fn writes_done(&self) {
        let target = self.state.lock().dirty_gen;
        self.flush_through(target).await;
    }

    /// Flushes all pending changes synchronously through `target_gen`.
    pub async fn flush_through(&self, target_gen: u64) {
        if self.path.is_none() {
            let mut state = self.state.lock();
            state.flushed_gen = state.dirty_gen;
            return;
        }
        let _guard = self.write_lock.lock().await;
        loop {
            let (snapshot, current_gen, skip) = {
                let state = self.state.lock();
                if state.io_memory_only || state.flushed_gen == state.dirty_gen {
                    (None, state.dirty_gen, true)
                } else {
                    (Some(state.snapshot_records()), state.dirty_gen, false)
                }
            };
            if skip {
                break;
            }
            let Some(records) = snapshot else {
                break;
            };
            if let Some(path) = self.path.clone() {
                let io = Arc::clone(&self.io);
                let write_res = tokio::task::spawn_blocking(move || write_file(&path, io.as_ref(), records))
                    .await
                    .unwrap_or_else(|err| Err(io::Error::other(err.to_string())));
                let mut state = self.state.lock();
                match write_res {
                    Ok(()) => {
                        state.flushed_gen = current_gen;
                        state.last_write_error = None;
                        if matches!(state.status, AlbumWalksStatus::WriteError { .. }) {
                            state.status = AlbumWalksStatus::Ok;
                        }
                    }
                    Err(err) => {
                        warn!("Failed to write album-walks.json: {err}");
                        state.flushed_gen = current_gen;
                        state.last_write_error = Some(err.to_string());
                        state.status = AlbumWalksStatus::WriteError {
                            message: err.to_string(),
                        };
                    }
                }
                self.write_done.notify_waiters();
                if current_gen >= target_gen && state.flushed_gen == state.dirty_gen {
                    break;
                }
            } else {
                break;
            }
        }
    }

    fn schedule_flush(self: &Arc<Self>, generation: u64) {
        if self.path.is_none() {
            return;
        }
        if self.state.lock().io_memory_only {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let me = Arc::clone(self);
            handle.spawn(async move {
                me.flush_through(generation).await;
            });
        } else if let Some(path) = self.path.as_deref() {
            let records = self.state.lock().snapshot_records();
            match write_file(path, self.io.as_ref(), records) {
                Ok(()) => {
                    let mut state = self.state.lock();
                    state.flushed_gen = state.dirty_gen;
                    state.last_write_error = None;
                }
                Err(err) => {
                    warn!("Failed to write album-walks.json synchronously: {err}");
                    let mut state = self.state.lock();
                    state.last_write_error = Some(err.to_string());
                    state.status = AlbumWalksStatus::WriteError {
                        message: err.to_string(),
                    };
                }
            }
        }
    }

    fn try_recover_io_locked(&self, state: &mut InnerState) -> Vec<AlbumWalkRecord> {
        if !state.io_memory_only {
            return Vec::new();
        }
        let Some(path) = self.path.as_deref() else {
            state.io_memory_only = false;
            return Vec::new();
        };
        match self.io.read_text(path) {
            Ok(None) => {
                state.io_memory_only = false;
                state.tombstone_ids.clear();
                state.tombstone_triggers.clear();
                state.status = AlbumWalksStatus::Ok;
                Vec::new()
            }
            Ok(Some(text)) => match serde_json::from_str::<WalksFile>(&text) {
                Ok(file) => {
                    info!(
                        "Album walks file {} became readable; merging {} saved record(s)",
                        path.display(),
                        file.walks.len()
                    );
                    state.io_memory_only = false;
                    let mut late_records = Vec::new();
                    for rec in file.walks {
                        if rec.id.is_empty() || rec.album_id.is_empty() || rec.remaining.is_empty() {
                            continue;
                        }
                        if state.tombstone_ids.contains(&rec.id) {
                            continue;
                        }
                        let trig = TriggerKey::new(&rec.provider, &rec.trigger_song, &rec.person);
                        if state.tombstone_triggers.contains(&trig) {
                            continue;
                        }
                        if state.live.contains_key(&rec.id) {
                            continue;
                        }
                        state.live.insert(rec.id.clone(), rec.clone());
                        late_records.push(rec);
                    }
                    state.tombstone_ids.clear();
                    state.tombstone_triggers.clear();
                    let bad = self.io.list_bad_copies(path);
                    state.status = if bad.is_empty() {
                        AlbumWalksStatus::Ok
                    } else {
                        AlbumWalksStatus::BadFile { copies: bad }
                    };
                    late_records
                }
                Err(parse_err) => {
                    warn!(
                        "Album walks file {} became readable but failed to parse ({parse_err}); copying aside",
                        path.display()
                    );
                    let ticks = Utc::now().timestamp_nanos_opt().unwrap_or_default();
                    let bad_path = PathBuf::from(format!("{}.bad-{ticks}", path.display()));
                    let _ = self.io.copy_aside(path, &bad_path);
                    state.io_memory_only = false;
                    state.tombstone_ids.clear();
                    state.tombstone_triggers.clear();
                    let copies = self.io.list_bad_copies(path);
                    state.status = AlbumWalksStatus::BadFile { copies };
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        }
    }

    fn dispatch_late_loaded(&self, late_loaded: Vec<AlbumWalkRecord>) {
        if late_loaded.is_empty() {
            return;
        }
        let handler = self.late_load_handler.lock().clone();
        if let Some(handler) = handler {
            handler(late_loaded);
        }
    }
}

fn write_file(path: &Path, io: &dyn StoreIo, walks: Vec<AlbumWalkRecord>) -> io::Result<()> {
    let payload = WalksFile {
        version: STORE_VERSION,
        walks,
    };
    let json = serde_json::to_string_pretty(&payload).map_err(io::Error::other)?;
    io.write_atomic(path, &json)
}

#[cfg(test)]
#[path = "album_walks_tests.rs"]
mod tests;
