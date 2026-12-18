//! Persistent store for `<config>/gate-parked.json`: parked requests, pending member settles,
//! and leftover folders from interrupted moves.
//!
//! One writer serializes compact JSON outside the in-memory lock and writes atomically through
//! `state_file::save_atomic` on a blocking thread. Changes while a write is in flight coalesce
//! into the next pass. Unparseable files are copied aside as `gate-parked.json.bad-<ticks>`
//! without deleting them. Files that fail to read with an I/O error keep the store in
//! memory-only mode with tombstones until a later change reads and merges the file.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use octo_core::common::dotnet::to_lower_invariant;
use octo_core::fingerprint::heart_gate::{AcquisitionOrigin, HeartGate};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::services::common::acquisition_tracker::key_of;
use crate::services::common::download_picks::PickedCopy;
use crate::services::common::track_acquisition_queue::AcquisitionTarget;
use crate::services::gate::{Target, TargetSet};
use crate::services::state_file;

const STORE_VERSION: u32 = 1;

fn default_version() -> u32 {
    STORE_VERSION
}

/// Stored form of [`AcquisitionTarget`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "member", rename_all = "camelCase")]
pub enum StoredAcquisitionTarget {
    Shared,
    Member(String),
}

impl From<&AcquisitionTarget> for StoredAcquisitionTarget {
    fn from(target: &AcquisitionTarget) -> Self {
        match target {
            AcquisitionTarget::Shared => Self::Shared,
            AcquisitionTarget::Member(user) => Self::Member(user.clone()),
        }
    }
}

impl StoredAcquisitionTarget {
    pub fn to_acquisition_target(&self) -> AcquisitionTarget {
        match self {
            Self::Shared => AcquisitionTarget::Shared,
            Self::Member(user) => AcquisitionTarget::Member(user.clone()),
        }
    }

    pub fn default_targets(&self) -> TargetSet {
        match self {
            Self::Shared => TargetSet::music_root(),
            Self::Member(_) => TargetSet::both(),
        }
    }
}

/// Which wait point a stored request chain currently rests at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RequestWait {
    #[default]
    Request,
    Lidarr,
    Settle,
}

/// Origin of a parked member settle link.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SettleOrigin {
    Heart,
    Request { request_id: String },
}

/// Stable deduplication key for a stored request record.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RequestRecordKey {
    pub song_key: String,
    pub person: String,
    pub origin: AcquisitionOrigin,
}

impl RequestRecordKey {
    pub fn new(provider: &str, external_id: &str, person: &str, origin: AcquisitionOrigin) -> Self {
        Self {
            song_key: key_of(provider, external_id),
            person: to_lower_invariant(person.trim()),
            origin,
        }
    }
}

/// Stable deduplication key for a stored member settle record.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SettleRecordKey {
    pub song_key: String,
    pub person: String,
    pub pool_path: String,
}

impl SettleRecordKey {
    pub fn new(provider: &str, external_id: &str, person: &str, pool_path: &str) -> Self {
        Self {
            song_key: key_of(provider, external_id),
            person: to_lower_invariant(person.trim()),
            pool_path: pool_path.to_string(),
        }
    }
}

/// A parked acquisition chain record saved in `gate-parked.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParkedRequestRecord {
    pub provider: String,
    pub external_id: String,
    #[serde(default)]
    pub person: String,
    pub origin: AcquisitionOrigin,
    pub target: StoredAcquisitionTarget,
    #[serde(default)]
    pub flac_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<Target>>,
    #[serde(default)]
    pub kept_arrival: u64,
    pub held_since_utc: DateTime<Utc>,
    #[serde(default)]
    pub lidarr_checked: bool,
    #[serde(default)]
    pub wait: RequestWait,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picked_copy: Option<PickedCopy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<HeartGate>,
}

impl ParkedRequestRecord {
    pub fn key(&self) -> RequestRecordKey {
        RequestRecordKey::new(&self.provider, &self.external_id, &self.person, self.origin)
    }

    pub fn song_key(&self) -> String {
        key_of(&self.provider, &self.external_id)
    }

    /// Returns the stored target set, or derives it from `target` when an older record omitted it.
    pub fn effective_targets(&self) -> TargetSet {
        match &self.targets {
            Some(list) if !list.is_empty() => list.iter().copied().collect(),
            _ => self.target.default_targets(),
        }
    }
}

/// A parked member link settle record saved in `gate-parked.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParkedSettleRecord {
    pub provider: String,
    pub external_id: String,
    pub person: String,
    pub pool_path: String,
    pub placed_path: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub origin: SettleOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<Target>>,
}

impl ParkedSettleRecord {
    pub fn key(&self) -> SettleRecordKey {
        SettleRecordKey::new(&self.provider, &self.external_id, &self.person, &self.pool_path)
    }

    pub fn song_key(&self) -> String {
        key_of(&self.provider, &self.external_id)
    }

    /// Returns the stored target set, defaulting to both `MusicRoot` and `Pool`.
    pub fn effective_targets(&self) -> TargetSet {
        match &self.targets {
            Some(list) if !list.is_empty() => list.iter().copied().collect(),
            _ => TargetSet::both(),
        }
    }
}

/// Folders created by an interrupted move, queued for removal at the target's next open edge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParkedLeftoverRecord {
    pub id: String,
    pub target: Target,
    pub folders: Vec<String>,
}

/// One durable record in `<config>/gate-parked.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "PascalCase")]
pub enum GateParkedRecord {
    Request(ParkedRequestRecord),
    Settle(ParkedSettleRecord),
    Leftover(ParkedLeftoverRecord),
}

impl GateParkedRecord {
    pub fn target_set(&self) -> TargetSet {
        match self {
            Self::Request(r) => r.effective_targets(),
            Self::Settle(s) => s.effective_targets(),
            Self::Leftover(l) => TargetSet::single(l.target),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GateParkedFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    records: Vec<GateParkedRecord>,
}

/// Observable status of `GateParkedStore` for the dashboard card and activity endpoints.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateParkedStatus {
    pub memory_only: bool,
    pub io_error: Option<String>,
    pub last_write_error: Option<String>,
    pub bad_copies: Vec<String>,
    pub request_count: usize,
    pub settle_count: usize,
    pub leftover_count: usize,
}

/// Callback invoked when a store that started memory-only later reads and merges file records.
pub type LateLoadHandler = Arc<dyn Fn(Vec<GateParkedRecord>) + Send + Sync>;

/// Low-level file I/O seam for `GateParkedStore` so tests can hold renames, capture kill images,
/// and inject read/write I/O errors without touching OS permissions.
pub trait StoreIo: Send + Sync {
    fn read_text(&self, path: &Path) -> io::Result<Option<String>>;
    fn write_atomic(&self, path: &Path, contents: &str) -> io::Result<()>;
    fn copy_aside(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn list_bad_copies(&self, path: &Path) -> Vec<String>;
}

/// Production file I/O using `state_file`.
pub struct RealStoreIo;

impl StoreIo for RealStoreIo {
    fn read_text(&self, path: &Path) -> io::Result<Option<String>> {
        state_file::read_text(path)
    }

    fn write_atomic(&self, path: &Path, contents: &str) -> io::Result<()> {
        state_file::save_atomic(path, contents)
    }

    fn copy_aside(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::copy(from, to)?;
        Ok(())
    }

    fn list_bad_copies(&self, path: &Path) -> Vec<String> {
        let Some(parent) = path.parent() else {
            return Vec::new();
        };
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            return Vec::new();
        };
        let prefix = format!("{file_name}.bad-");
        let Ok(entries) = std::fs::read_dir(parent) else {
            return Vec::new();
        };
        let mut found: Vec<String> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.starts_with(&prefix)
                    .then(|| entry.path().to_string_lossy().into_owned())
            })
            .collect();
        found.sort();
        found
    }
}

#[derive(Default)]
struct StoreState {
    armed: HashMap<RequestRecordKey, ParkedRequestRecord>,
    live_requests: HashMap<RequestRecordKey, ParkedRequestRecord>,
    live_settles: HashMap<SettleRecordKey, ParkedSettleRecord>,
    live_leftovers: HashMap<String, ParkedLeftoverRecord>,
    pending_requests: HashMap<RequestRecordKey, ParkedRequestRecord>,
    pending_settles: HashMap<SettleRecordKey, ParkedSettleRecord>,
    pending_leftovers: HashMap<String, ParkedLeftoverRecord>,

    /// Tombstones recorded while memory-only so a later merge never resurrects removed work.
    removed_requests: HashSet<RequestRecordKey>,
    removed_settles: HashSet<SettleRecordKey>,
    removed_leftovers: HashSet<String>,
    /// Take-back tombstones keyed by `(song_key, person_lower)`, recorded even when memory held
    /// no matching record (because the file itself could not be read at startup).
    taken_back_pairs: HashSet<(String, String)>,
    /// Whole-song cancel tombstones keyed by `song_key` (admin cancel while memory-only).
    taken_back_songs: HashSet<String>,

    memory_only: bool,
    io_error: Option<String>,
    last_write_error: Option<String>,
    bad_copies: Vec<String>,

    write_gen: u64,
    flushed_gen: u64,
    dirty: bool,
}

impl StoreState {
    fn mark_dirty(&mut self) -> u64 {
        self.write_gen += 1;
        self.dirty = true;
        self.write_gen
    }

    fn clear_tombstones(&mut self) {
        self.removed_requests.clear();
        self.removed_settles.clear();
        self.removed_leftovers.clear();
        self.taken_back_pairs.clear();
        self.taken_back_songs.clear();
    }

    fn snapshot_records(&self) -> Vec<GateParkedRecord> {
        let mut requests: Vec<&ParkedRequestRecord> = self.live_requests.values().collect();
        for (key, rec) in &self.pending_requests {
            if !self.live_requests.contains_key(key) {
                requests.push(rec);
            }
        }
        requests.sort_by(|a, b| {
            a.kept_arrival
                .cmp(&b.kept_arrival)
                .then_with(|| a.provider.cmp(&b.provider))
                .then_with(|| a.external_id.cmp(&b.external_id))
                .then_with(|| a.person.cmp(&b.person))
        });

        let mut settles: Vec<&ParkedSettleRecord> = self.live_settles.values().collect();
        for (key, rec) in &self.pending_settles {
            if !self.live_settles.contains_key(key) {
                settles.push(rec);
            }
        }
        settles.sort_by(|a, b| {
            a.provider
                .cmp(&b.provider)
                .then_with(|| a.external_id.cmp(&b.external_id))
                .then_with(|| a.person.cmp(&b.person))
                .then_with(|| a.pool_path.cmp(&b.pool_path))
        });

        let mut leftovers: Vec<&ParkedLeftoverRecord> = self.live_leftovers.values().collect();
        for (key, rec) in &self.pending_leftovers {
            if !self.live_leftovers.contains_key(key) {
                leftovers.push(rec);
            }
        }
        leftovers.sort_by(|a, b| a.id.cmp(&b.id));

        let mut out = Vec::with_capacity(requests.len() + settles.len() + leftovers.len());
        out.extend(requests.into_iter().cloned().map(GateParkedRecord::Request));
        out.extend(settles.into_iter().cloned().map(GateParkedRecord::Settle));
        out.extend(leftovers.into_iter().cloned().map(GateParkedRecord::Leftover));
        out
    }

    fn counts(&self) -> (usize, usize, usize) {
        let reqs = self.live_requests.len()
            + self
                .pending_requests
                .keys()
                .filter(|k| !self.live_requests.contains_key(*k))
                .count();
        let settles = self.live_settles.len()
            + self
                .pending_settles
                .keys()
                .filter(|k| !self.live_settles.contains_key(*k))
                .count();
        let leftovers = self.live_leftovers.len()
            + self
                .pending_leftovers
                .keys()
                .filter(|k| !self.live_leftovers.contains_key(*k))
                .count();
        (reqs, settles, leftovers)
    }
}

enum LoadOutcome {
    Empty,
    Loaded(Vec<GateParkedRecord>),
    ParseFailed(String),
    IoFailed(io::Error),
}

fn read_and_parse(io_ops: &dyn StoreIo, path: &Path) -> LoadOutcome {
    match io_ops.read_text(path) {
        Ok(None) => LoadOutcome::Empty,
        Ok(Some(text)) => {
            if text.trim().is_empty() {
                return LoadOutcome::Empty;
            }
            match serde_json::from_str::<GateParkedFile>(&text) {
                Ok(parsed) => LoadOutcome::Loaded(parsed.records),
                Err(err) => LoadOutcome::ParseFailed(err.to_string()),
            }
        }
        Err(err) if err.kind() == io::ErrorKind::InvalidData => LoadOutcome::ParseFailed(err.to_string()),
        Err(err) => LoadOutcome::IoFailed(err),
    }
}

fn bad_copy_path(path: &Path) -> PathBuf {
    let ticks = Utc::now()
        .timestamp_nanos_opt()
        .unwrap_or_else(|| Utc::now().timestamp_millis().saturating_mul(1_000_000));
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".bad-{ticks}"));
    PathBuf::from(name)
}

/// Durable single-writer store for `<config>/gate-parked.json`.
pub struct GateParkedStore {
    path: Option<PathBuf>,
    io: Arc<dyn StoreIo>,
    state: Mutex<StoreState>,
    save_lock: tokio::sync::Mutex<()>,
    late_load_handler: Mutex<Option<LateLoadHandler>>,
    writes_completed: AtomicU64,
    next_leftover_seq: AtomicU64,
}

impl GateParkedStore {
    /// Opens the store at `path` (or in memory when `None`) and loads any existing records as
    /// pending re-entry work.
    pub fn new(path: Option<PathBuf>) -> Self {
        Self::with_io(path, Arc::new(RealStoreIo))
    }

    /// Opens the store with a custom [`StoreIo`] implementation.
    pub fn with_io(path: Option<PathBuf>, io_ops: Arc<dyn StoreIo>) -> Self {
        let mut state = StoreState::default();
        if let Some(file_path) = path.as_deref() {
            state.bad_copies = io_ops.list_bad_copies(file_path);
            match read_and_parse(io_ops.as_ref(), file_path) {
                LoadOutcome::Empty => {}
                LoadOutcome::Loaded(records) => {
                    install_pending(&mut state, records);
                }
                LoadOutcome::ParseFailed(err) => {
                    let bad_path = bad_copy_path(file_path);
                    warn!(
                        "Could not parse {}: {err}; copying aside to {}",
                        file_path.display(),
                        bad_path.display()
                    );
                    if let Err(copy_err) = io_ops.copy_aside(file_path, &bad_path) {
                        warn!(
                            "Could not copy corrupt {} aside to {}: {copy_err}",
                            file_path.display(),
                            bad_path.display()
                        );
                    } else {
                        let bad_str = bad_path.to_string_lossy().into_owned();
                        if !state.bad_copies.contains(&bad_str) {
                            state.bad_copies.push(bad_str);
                            state.bad_copies.sort();
                        }
                    }
                }
                LoadOutcome::IoFailed(err) => {
                    warn!(
                        "Could not read {}: {err}; keeping parked work in memory only until the file reads again",
                        file_path.display()
                    );
                    state.memory_only = true;
                    state.io_error = Some(err.to_string());
                }
            }
        }
        Self {
            path,
            io: io_ops,
            state: Mutex::new(state),
            save_lock: tokio::sync::Mutex::new(()),
            late_load_handler: Mutex::new(None),
            writes_completed: AtomicU64::new(0),
            next_leftover_seq: AtomicU64::new(1),
        }
    }

    /// Registers a callback that receives newly merged records if a memory-only store later reads
    /// its file cleanly.
    pub fn set_late_load_handler(&self, handler: LateLoadHandler) {
        *self.late_load_handler.lock() = Some(handler);
    }

    /// Allocates a unique leftover batch id.
    pub fn next_leftover_id(&self) -> String {
        let seq = self.next_leftover_seq.fetch_add(1, Ordering::Relaxed);
        format!("left-{seq}")
    }

    /// Arms a chain's record in memory without writing to disk yet. If the request or a request
    /// ahead of it later parks, [`Self::commit_armed_for_request`] persists it.
    pub fn arm_request(&self, record: ParkedRequestRecord) {
        let mut state = self.state.lock();
        state.armed.insert(record.key(), record);
    }

    /// Removes an armed record that finished without ever parking (zero disk writes).
    pub fn disarm_request(&self, provider: &str, external_id: &str, person: &str, origin: AcquisitionOrigin) {
        let key = RequestRecordKey::new(provider, external_id, person, origin);
        self.state.lock().armed.remove(&key);
    }

    /// Moves all armed records matching `(provider, external_id)` for any person in `people` (or
    /// the anonymous `""` person when `people` is empty) into live parked records, updating
    /// `targets` and `kept_arrival`, and marks the store dirty. Returns how many records moved.
    pub fn commit_armed_for_request(
        &self,
        provider: &str,
        external_id: &str,
        people: &[String],
        targets: TargetSet,
        kept_arrival: u64,
    ) -> usize {
        let song_key = key_of(provider, external_id);
        let filter: HashSet<String> = people
            .iter()
            .map(|p| to_lower_invariant(p.trim()))
            .filter(|p| !p.is_empty())
            .collect();
        let target_vec: Vec<Target> = targets.iter().collect();

        let mut state = self.state.lock();
        let matching_keys: Vec<RequestRecordKey> = state
            .armed
            .keys()
            .filter(|k| {
                k.song_key == song_key
                    && if filter.is_empty() {
                        k.person.is_empty()
                    } else {
                        filter.contains(&k.person)
                    }
            })
            .cloned()
            .collect();

        let mut moved = 0;
        for key in matching_keys {
            if let Some(mut rec) = state.armed.remove(&key) {
                rec.targets = Some(target_vec.clone());
                if rec.kept_arrival == 0 && kept_arrival > 0 {
                    rec.kept_arrival = kept_arrival;
                }
                state.removed_requests.remove(&key);
                state.pending_requests.remove(&key);
                state.live_requests.insert(key, rec);
                moved += 1;
            }
        }
        if moved > 0 {
            state.mark_dirty();
        }
        moved
    }

    /// Inserts or updates a live `Request` record and removes any matching pending loaded copy.
    /// Returns the write generation to pass to [`Self::flush_through`].
    pub fn upsert_request(&self, record: ParkedRequestRecord) -> u64 {
        let key = record.key();
        let mut state = self.state.lock();
        state.armed.remove(&key);
        state.removed_requests.remove(&key);
        state.pending_requests.remove(&key);
        state.live_requests.insert(key, record);
        state.mark_dirty()
    }

    /// Inserts or updates a live `Settle` record and removes any matching pending loaded copy.
    pub fn upsert_settle(&self, record: ParkedSettleRecord) -> u64 {
        let key = record.key();
        let mut state = self.state.lock();
        state.removed_settles.remove(&key);
        state.pending_settles.remove(&key);
        state.live_settles.insert(key, record);
        state.mark_dirty()
    }

    /// Inserts or updates a live `Leftover` record and removes any matching pending loaded copy.
    pub fn upsert_leftover(&self, record: ParkedLeftoverRecord) -> u64 {
        let id = record.id.clone();
        let mut state = self.state.lock();
        state.removed_leftovers.remove(&id);
        state.pending_leftovers.remove(&id);
        state.live_leftovers.insert(id, record);
        state.mark_dirty()
    }

    /// Removes a `Request` record (both live and pending) at its chain's final outcome.
    pub fn remove_request(
        &self,
        provider: &str,
        external_id: &str,
        person: &str,
        origin: AcquisitionOrigin,
    ) -> Option<u64> {
        let key = RequestRecordKey::new(provider, external_id, person, origin);
        let mut state = self.state.lock();
        state.armed.remove(&key);
        let removed_live = state.live_requests.remove(&key).is_some();
        let removed_pending = state.pending_requests.remove(&key).is_some();
        if state.memory_only {
            state.removed_requests.insert(key);
            return Some(state.mark_dirty());
        }
        (removed_live || removed_pending).then(|| state.mark_dirty())
    }

    /// Removes a `Settle` record (both live and pending) once its link lands or is dropped.
    pub fn remove_settle(
        &self,
        provider: &str,
        external_id: &str,
        person: &str,
        pool_path: &str,
    ) -> Option<u64> {
        let key = SettleRecordKey::new(provider, external_id, person, pool_path);
        let mut state = self.state.lock();
        let removed_live = state.live_settles.remove(&key).is_some();
        let removed_pending = state.pending_settles.remove(&key).is_some();
        if state.memory_only {
            state.removed_settles.insert(key);
            return Some(state.mark_dirty());
        }
        (removed_live || removed_pending).then(|| state.mark_dirty())
    }

    /// Removes a `Leftover` record once its folders are handled.
    pub fn remove_leftover(&self, id: &str) -> Option<u64> {
        let mut state = self.state.lock();
        let removed_live = state.live_leftovers.remove(id).is_some();
        let removed_pending = state.pending_leftovers.remove(id).is_some();
        if state.memory_only {
            state.removed_leftovers.insert(id.to_string());
            return Some(state.mark_dirty());
        }
        (removed_live || removed_pending).then(|| state.mark_dirty())
    }

    /// Removes every record (`armed`, `live`, `pending`, `Request`, and `Settle`) for
    /// `(provider:external_id, person)`. In memory-only mode, always records a take-back tombstone
    /// even when memory held no record so a later merge never resurrects a file-only entry.
    pub fn take_back_person(&self, provider: &str, external_id: &str, person: &str) -> Option<u64> {
        let song_key = key_of(provider, external_id);
        let person_lower = to_lower_invariant(person.trim());
        let mut state = self.state.lock();

        let mut removed_any = false;
        state
            .armed
            .retain(|k, _| !(k.song_key == song_key && k.person == person_lower));

        let req_keys: Vec<RequestRecordKey> = state
            .live_requests
            .keys()
            .chain(state.pending_requests.keys())
            .filter(|k| k.song_key == song_key && k.person == person_lower)
            .cloned()
            .collect();
        for key in req_keys {
            if state.live_requests.remove(&key).is_some() | state.pending_requests.remove(&key).is_some() {
                removed_any = true;
            }
            if state.memory_only {
                state.removed_requests.insert(key);
            }
        }

        let settle_keys: Vec<SettleRecordKey> = state
            .live_settles
            .keys()
            .chain(state.pending_settles.keys())
            .filter(|k| k.song_key == song_key && k.person == person_lower)
            .cloned()
            .collect();
        for key in settle_keys {
            if state.live_settles.remove(&key).is_some() | state.pending_settles.remove(&key).is_some() {
                removed_any = true;
            }
            if state.memory_only {
                state.removed_settles.insert(key);
            }
        }

        if state.memory_only {
            state.taken_back_pairs.insert((song_key, person_lower));
            return Some(state.mark_dirty());
        }
        removed_any.then(|| state.mark_dirty())
    }

    /// Removes every record (`armed`, `live`, `pending`, `Request`, and `Settle`) for
    /// `provider:external_id` across all people (used by admin cancel).
    pub fn take_back_song(&self, provider: &str, external_id: &str) -> Option<u64> {
        let song_key = key_of(provider, external_id);
        let mut state = self.state.lock();

        let mut removed_any = false;
        state.armed.retain(|k, _| k.song_key != song_key);

        let req_keys: Vec<RequestRecordKey> = state
            .live_requests
            .keys()
            .chain(state.pending_requests.keys())
            .filter(|k| k.song_key == song_key)
            .cloned()
            .collect();
        for key in req_keys {
            if state.live_requests.remove(&key).is_some() | state.pending_requests.remove(&key).is_some() {
                removed_any = true;
            }
            if state.memory_only {
                state.removed_requests.insert(key);
            }
        }

        let settle_keys: Vec<SettleRecordKey> = state
            .live_settles
            .keys()
            .chain(state.pending_settles.keys())
            .filter(|k| k.song_key == song_key)
            .cloned()
            .collect();
        for key in settle_keys {
            if state.live_settles.remove(&key).is_some() | state.pending_settles.remove(&key).is_some() {
                removed_any = true;
            }
            if state.memory_only {
                state.removed_settles.insert(key);
            }
        }

        if state.memory_only {
            state.taken_back_songs.insert(song_key);
            return Some(state.mark_dirty());
        }
        removed_any.then(|| state.mark_dirty())
    }

    /// Flushes all changes up through `target_gen`, coalescing concurrent callers behind one
    /// writer. Returns immediately when `target_gen` is already covered or nothing is dirty.
    pub async fn flush_through(&self, target_gen: u64) {
        {
            let state = self.state.lock();
            if !state.dirty && state.flushed_gen >= target_gen {
                return;
            }
        }
        let _guard = self.save_lock.lock().await;
        loop {
            let (is_memory_only, should_write, snap_gen) = {
                let state = self.state.lock();
                if !state.dirty && state.flushed_gen >= target_gen {
                    return;
                }
                (state.memory_only, state.dirty, state.write_gen)
            };

            let Some(file_path) = self.path.clone() else {
                let mut state = self.state.lock();
                state.dirty = false;
                state.flushed_gen = state.flushed_gen.max(snap_gen);
                return;
            };

            // If we started memory-only due to an I/O read error, retry reading before writing so
            // we never overwrite an unreadable file.
            let mut merged_for_reentry: Vec<GateParkedRecord> = Vec::new();
            let mut cleared_memory_only = false;
            if is_memory_only {
                let io_ops = Arc::clone(&self.io);
                let path_for_read = file_path.clone();
                let outcome =
                    tokio::task::spawn_blocking(move || read_and_parse(io_ops.as_ref(), &path_for_read))
                        .await;
                match outcome {
                    Ok(LoadOutcome::IoFailed(err)) => {
                        let mut state = self.state.lock();
                        state.io_error = Some(err.to_string());
                        state.dirty = false;
                        state.flushed_gen = state.flushed_gen.max(snap_gen);
                        return;
                    }
                    Ok(LoadOutcome::ParseFailed(err)) => {
                        let io_ops = Arc::clone(&self.io);
                        let from = file_path.clone();
                        let to = bad_copy_path(&file_path);
                        let copy_res =
                            tokio::task::spawn_blocking(move || io_ops.copy_aside(&from, &to).map(|()| to))
                                .await;
                        let mut state = self.state.lock();
                        warn!("Late read of {} failed to parse: {err}", file_path.display());
                        if let Ok(Ok(bad_path)) = copy_res {
                            let bad_str = bad_path.to_string_lossy().into_owned();
                            if !state.bad_copies.contains(&bad_str) {
                                state.bad_copies.push(bad_str);
                                state.bad_copies.sort();
                            }
                        }
                        state.memory_only = false;
                        state.io_error = None;
                        cleared_memory_only = true;
                    }
                    Ok(LoadOutcome::Empty) => {
                        let mut state = self.state.lock();
                        state.memory_only = false;
                        state.io_error = None;
                        cleared_memory_only = true;
                    }
                    Ok(LoadOutcome::Loaded(file_records)) => {
                        let mut state = self.state.lock();
                        merged_for_reentry = merge_late_loaded(&mut state, file_records);
                        state.memory_only = false;
                        state.io_error = None;
                        cleared_memory_only = true;
                        info!(
                            "Recovered {} from memory-only mode; merged {} pending record(s)",
                            file_path.display(),
                            merged_for_reentry.len()
                        );
                    }
                    Err(_) => {
                        let mut state = self.state.lock();
                        state.dirty = false;
                        state.flushed_gen = state.flushed_gen.max(snap_gen);
                        return;
                    }
                }
            }

            if !should_write && !cleared_memory_only {
                return;
            }

            // Snapshot records under the lock and serialize compact JSON outside the lock.
            let (records, current_gen) = {
                let mut state = self.state.lock();
                state.dirty = false;
                (state.snapshot_records(), state.write_gen)
            };
            let payload = GateParkedFile {
                version: STORE_VERSION,
                records,
            };
            let json = match serde_json::to_string(&payload) {
                Ok(text) => text,
                Err(err) => {
                    let mut state = self.state.lock();
                    state.last_write_error = Some(err.to_string());
                    state.dirty = true;
                    state.flushed_gen = state.flushed_gen.max(current_gen);
                    return;
                }
            };

            let io_ops = Arc::clone(&self.io);
            let path_for_write = file_path.clone();
            let write_res =
                tokio::task::spawn_blocking(move || io_ops.write_atomic(&path_for_write, &json)).await;

            match write_res {
                Ok(Ok(())) => {
                    self.writes_completed.fetch_add(1, Ordering::AcqRel);
                    let mut state = self.state.lock();
                    state.last_write_error = None;
                    state.flushed_gen = state.flushed_gen.max(current_gen);
                    if cleared_memory_only {
                        state.clear_tombstones();
                    }
                }
                Ok(Err(err)) => {
                    warn!("Could not write {}: {err}", file_path.display());
                    let mut state = self.state.lock();
                    state.last_write_error = Some(err.to_string());
                    state.dirty = true;
                    state.flushed_gen = state.flushed_gen.max(current_gen);
                    // Stop looping on a write failure; the next change retries.
                    if !merged_for_reentry.is_empty() {
                        drop(state);
                        if let Some(handler) = self.late_load_handler.lock().clone() {
                            handler(merged_for_reentry);
                        }
                    }
                    return;
                }
                Err(err) => {
                    warn!("Write task for {} failed: {err}", file_path.display());
                    let mut state = self.state.lock();
                    state.last_write_error = Some(err.to_string());
                    state.dirty = true;
                    state.flushed_gen = state.flushed_gen.max(current_gen);
                    return;
                }
            }

            if !merged_for_reentry.is_empty()
                && let Some(handler) = self.late_load_handler.lock().clone()
            {
                handler(merged_for_reentry);
            }

            // Loop once more only if new changes arrived during our write.
            let more = {
                let state = self.state.lock();
                state.dirty
            };
            if !more {
                return;
            }
        }
    }

    /// Flushes all pending changes right now if dirty (zero writes when clean).
    pub async fn flush_now(&self) {
        let gen_now = {
            let state = self.state.lock();
            if !state.dirty {
                return;
            }
            state.write_gen
        };
        self.flush_through(gen_now).await;
    }

    /// Waits until every write already queued (dirty or in flight) has finished.
    pub async fn writes_done(&self) {
        let target = {
            let state = self.state.lock();
            state.write_gen
        };
        self.flush_through(target).await;
    }

    /// Spawns a background flush task if a Tokio runtime is active (used by synchronous callers
    /// such as take-back after dropping locks).
    pub fn trigger_background_flush(self: &Arc<Self>) {
        let target = {
            let state = self.state.lock();
            if !state.dirty {
                return;
            }
            state.write_gen
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let store = Arc::clone(self);
            handle.spawn(async move {
                store.flush_through(target).await;
            });
        }
    }

    /// Snapshot of records loaded from disk (or recovered from memory-only mode) that have not
    /// yet reported a re-park or final outcome.
    pub fn pending_records(&self) -> Vec<GateParkedRecord> {
        let state = self.state.lock();
        let mut reqs: Vec<&ParkedRequestRecord> = state.pending_requests.values().collect();
        reqs.sort_by(|a, b| {
            a.kept_arrival
                .cmp(&b.kept_arrival)
                .then_with(|| a.provider.cmp(&b.provider))
                .then_with(|| a.external_id.cmp(&b.external_id))
        });
        let mut out =
            Vec::with_capacity(reqs.len() + state.pending_settles.len() + state.pending_leftovers.len());
        out.extend(reqs.into_iter().cloned().map(GateParkedRecord::Request));
        out.extend(
            state
                .pending_settles
                .values()
                .cloned()
                .map(GateParkedRecord::Settle),
        );
        out.extend(
            state
                .pending_leftovers
                .values()
                .cloned()
                .map(GateParkedRecord::Leftover),
        );
        out
    }

    /// Returns whether a request record (live or pending) currently exists for `key`.
    pub fn has_request_record(&self, key: &RequestRecordKey) -> bool {
        let state = self.state.lock();
        state.live_requests.contains_key(key) || state.pending_requests.contains_key(key)
    }

    /// Returns whether a settle record (live or pending) currently exists for `key`.
    pub fn has_settle_record(&self, key: &SettleRecordKey) -> bool {
        let state = self.state.lock();
        state.live_settles.contains_key(key) || state.pending_settles.contains_key(key)
    }

    /// Highest `kept_arrival` across all loaded/live `Request` records (0 when none exist).
    pub fn highest_kept_arrival(&self) -> u64 {
        let state = self.state.lock();
        state
            .pending_requests
            .values()
            .chain(state.live_requests.values())
            .map(|r| r.kept_arrival)
            .max()
            .unwrap_or(0)
    }

    /// Union of every `Target` referenced by pending loaded `Request`, `Settle`, and `Leftover`
    /// records.
    pub fn loaded_targets(&self) -> TargetSet {
        let state = self.state.lock();
        let mut set = TargetSet::empty();
        for rec in state.pending_requests.values() {
            for target in rec.effective_targets().iter() {
                set.insert(target);
            }
        }
        for rec in state.pending_settles.values() {
            for target in rec.effective_targets().iter() {
                set.insert(target);
            }
        }
        for rec in state.pending_leftovers.values() {
            set.insert(rec.target);
        }
        set
    }

    /// Snapshot of pending loaded `Leftover` records.
    pub fn loaded_leftovers(&self) -> Vec<ParkedLeftoverRecord> {
        self.state.lock().pending_leftovers.values().cloned().collect()
    }

    /// Snapshot of all current records (live merged over pending).
    pub fn all_records(&self) -> Vec<GateParkedRecord> {
        self.state.lock().snapshot_records()
    }

    /// Current status snapshot for the dashboard card and admin endpoints.
    pub fn status(&self) -> GateParkedStatus {
        let state = self.state.lock();
        let (request_count, settle_count, leftover_count) = state.counts();
        GateParkedStatus {
            memory_only: state.memory_only,
            io_error: state.io_error.clone(),
            last_write_error: state.last_write_error.clone(),
            bad_copies: state.bad_copies.clone(),
            request_count,
            settle_count,
            leftover_count,
        }
    }

    /// Number of successful atomic disk writes completed since this store was opened.
    pub fn write_count(&self) -> u64 {
        self.writes_completed.load(Ordering::Acquire)
    }
}

fn install_pending(state: &mut StoreState, records: Vec<GateParkedRecord>) {
    let mut fallback_arrival = 1u64;
    for record in records {
        match record {
            GateParkedRecord::Request(mut r) => {
                if r.kept_arrival == 0 {
                    r.kept_arrival = fallback_arrival;
                }
                fallback_arrival = fallback_arrival.max(r.kept_arrival) + 1;
                state.pending_requests.insert(r.key(), r);
            }
            GateParkedRecord::Settle(s) => {
                state.pending_settles.insert(s.key(), s);
            }
            GateParkedRecord::Leftover(l) => {
                state.pending_leftovers.insert(l.id.clone(), l);
            }
        }
    }
}

fn merge_late_loaded(state: &mut StoreState, file_records: Vec<GateParkedRecord>) -> Vec<GateParkedRecord> {
    let mut newly_merged = Vec::new();
    let mut fallback_arrival = state
        .live_requests
        .values()
        .chain(state.pending_requests.values())
        .map(|r| r.kept_arrival)
        .max()
        .unwrap_or(0)
        + 1;

    for record in file_records {
        match record {
            GateParkedRecord::Request(mut r) => {
                let key = r.key();
                if state.removed_requests.contains(&key)
                    || state.taken_back_songs.contains(&key.song_key)
                    || state
                        .taken_back_pairs
                        .contains(&(key.song_key.clone(), key.person.clone()))
                {
                    continue;
                }
                // In-memory record wins over the file's record for the same key.
                if state.live_requests.contains_key(&key) || state.pending_requests.contains_key(&key) {
                    continue;
                }
                if r.kept_arrival == 0 {
                    r.kept_arrival = fallback_arrival;
                }
                fallback_arrival = fallback_arrival.max(r.kept_arrival) + 1;
                state.pending_requests.insert(key, r.clone());
                newly_merged.push(GateParkedRecord::Request(r));
            }
            GateParkedRecord::Settle(s) => {
                let key = s.key();
                if state.removed_settles.contains(&key)
                    || state.taken_back_songs.contains(&key.song_key)
                    || state
                        .taken_back_pairs
                        .contains(&(key.song_key.clone(), key.person.clone()))
                {
                    continue;
                }
                if state.live_settles.contains_key(&key) || state.pending_settles.contains_key(&key) {
                    continue;
                }
                state.pending_settles.insert(key, s.clone());
                newly_merged.push(GateParkedRecord::Settle(s));
            }
            GateParkedRecord::Leftover(l) => {
                if state.removed_leftovers.contains(&l.id) {
                    continue;
                }
                if state.live_leftovers.contains_key(&l.id) || state.pending_leftovers.contains_key(&l.id) {
                    continue;
                }
                state.pending_leftovers.insert(l.id.clone(), l.clone());
                newly_merged.push(GateParkedRecord::Leftover(l));
            }
        }
    }
    newly_merged
}

#[cfg(test)]
#[path = "gate_parked_store_tests.rs"]
mod tests;
