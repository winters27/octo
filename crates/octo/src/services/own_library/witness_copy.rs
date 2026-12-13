//! Durable witness copy at `<config>/library-witnesses.json` and the in-memory witness tracker.
//!
//! The copy lets the placement gate verify the music folder while the SQLite store is closed or
//! opening, and carries `inherited` witnesses across a store rebuild so a newly emptied store
//! cannot mistake a bare mount point for an empty library. Stricter updates (empty to non-empty,
//! dropping or changing a witness, or adding inherited entries) are written durably before the
//! SQLite commit opens; looser updates are written after commit.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "witness copy durability wake; holds no gate lock"
)]

use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use octo_library::LibPath;
use octo_store::Store;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::meta::{self, MAX_WITNESS_RESERVE, MAX_WITNESSES, Witness, WitnessSet};
use super::proof;
use super::seam::RootSeam;
use crate::services::gate::gated_fs::normalize_lexical;

/// Filename inside `<config>` holding the durable witness copy.
pub const WITNESS_COPY_FILE: &str = "library-witnesses.json";

/// Minimum number of live witnesses before a removal triggers reserve promotion.
pub const PROMOTE_BELOW: usize = 4;

/// Maximum number of recent Octo change records kept in memory.
const MAX_CHANGE_HISTORY: usize = 512;

/// JSON representation written to `<config>/library-witnesses.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WitnessCopy {
    pub store_id: String,
    pub root: PathBuf,
    pub has_rows: bool,
    pub witnesses: Vec<Witness>,
    #[serde(default)]
    pub inherited: Vec<Witness>,
}

/// Outcome of reading `<config>/library-witnesses.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadCopy {
    Present(WitnessCopy),
    Missing,
    Unreadable(String),
}

/// Low-level file operations for the witness copy so tests can assert exact durability order
/// (write temp, fsync file, rename, fsync parent dir) and inject storage errors.
pub trait WitnessCopyOps: Send + Sync {
    fn read_file(&self, path: &Path) -> io::Result<Vec<u8>>;
    fn write_temp(&self, temp_path: &Path, bytes: &[u8]) -> io::Result<()>;
    fn sync_file(&self, temp_path: &Path) -> io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
}

/// Production filesystem implementation of [`WitnessCopyOps`].
#[derive(Debug, Default)]
pub struct RealWitnessCopyOps;

impl WitnessCopyOps for RealWitnessCopyOps {
    fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
        fs::read(path)
    }

    fn write_temp(&self, temp_path: &Path, bytes: &[u8]) -> io::Result<()> {
        if let Some(parent) = temp_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new().write(true).create_new(true).open(temp_path)?;
        file.write_all(bytes)?;
        file.flush()
    }

    fn sync_file(&self, temp_path: &Path) -> io::Result<()> {
        let file = OpenOptions::new().read(true).write(true).open(temp_path)?;
        file.sync_all()
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            fs::File::open(dir)?.sync_all()
        }
        #[cfg(not(unix))]
        {
            let _ = dir;
            Ok(())
        }
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }
}

/// Returns `<config_dir>/library-witnesses.json`.
pub fn copy_path(config_dir: &Path) -> PathBuf {
    crate::services::config_folder::at(config_dir, WITNESS_COPY_FILE)
}

/// Reads and parses the witness copy at `path`.
pub fn read_copy(ops: &dyn WitnessCopyOps, path: &Path) -> ReadCopy {
    match ops.read_file(path) {
        Ok(bytes) => match serde_json::from_slice::<WitnessCopy>(&bytes) {
            Ok(copy) => ReadCopy::Present(copy),
            Err(err) => ReadCopy::Unreadable(err.to_string()),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => ReadCopy::Missing,
        Err(err) => ReadCopy::Unreadable(err.to_string()),
    }
}

/// Writes `copy` atomically and durably: write temp, fsync temp, rename over `path`, fsync dir.
pub fn write_copy_durable(ops: &dyn WitnessCopyOps, path: &Path, copy: &WitnessCopy) -> io::Result<()> {
    let bytes =
        serde_json::to_vec_pretty(copy).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let temp = parent.join(format!(
        "{WITNESS_COPY_FILE}.tmp.{}",
        uuid::Uuid::new_v4().simple()
    ));
    let outcome = (|| -> io::Result<()> {
        ops.write_temp(&temp, &bytes)?;
        ops.sync_file(&temp)?;
        ops.rename(&temp, path)?;
        ops.sync_dir(parent)?;
        Ok(())
    })();
    if outcome.is_err() {
        let _ = ops.remove_file(&temp);
    }
    outcome
}

/// Reports whether `next` is stricter than `old` and therefore must be written durably before the
/// SQLite transaction opens.
///
/// Stricter transitions:
/// - No prior copy existed and `next` carries rows, witnesses, or inherited witnesses.
/// - `has_rows` flips from `false` to `true`.
/// - Any witness in `old.witnesses` is removed or changes size/mtime in `next.witnesses`.
/// - `next.inherited` adds an entry not present in `old.inherited`.
pub fn is_stricter(old: Option<&WitnessCopy>, next: &WitnessCopy) -> bool {
    let Some(old) = old else {
        return next.has_rows || !next.witnesses.is_empty() || !next.inherited.is_empty();
    };
    if !old.has_rows && next.has_rows {
        return true;
    }
    for prev in &old.witnesses {
        if !next.witnesses.contains(prev) {
            return true;
        }
    }
    for entry in &next.inherited {
        if !old.inherited.contains(entry) {
            return true;
        }
    }
    false
}

/// Builds the copy to persist on store open, migrating witnesses from an earlier store into
/// `inherited` when the store id changed for the same normalized root and the new store is empty.
/// Opening the store never drops existing `inherited` witnesses for the same root.
pub fn merge_on_open(
    existing: Option<&WitnessCopy>,
    store_id: &str,
    root: &Path,
    has_rows: bool,
    witnesses: Vec<Witness>,
) -> WitnessCopy {
    let norm_root = normalize_lexical(root).path;
    let inherited = match existing {
        Some(prev) if normalize_lexical(&prev.root).path == norm_root => {
            if prev.store_id != store_id && !has_rows {
                dedup_witnesses(
                    prev.witnesses.iter().chain(prev.inherited.iter()).cloned(),
                    MAX_WITNESSES + MAX_WITNESS_RESERVE,
                )
            } else {
                prev.inherited.clone()
            }
        }
        _ => Vec::new(),
    };
    WitnessCopy {
        store_id: store_id.to_owned(),
        root: norm_root,
        has_rows,
        witnesses: dedup_witnesses(witnesses, MAX_WITNESSES),
        inherited,
    }
}

fn dedup_witnesses(items: impl IntoIterator<Item = Witness>, cap: usize) -> Vec<Witness> {
    let mut seen: HashSet<LibPath> = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if out.len() >= cap {
            break;
        }
        if item.size <= 0 || item.mtime_ns == 0 {
            continue;
        }
        if seen.insert(item.path.clone()) {
            out.push(item);
        }
    }
    out
}

/// Size and mtime snapshot of one library file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WitnessStamp {
    pub size: i64,
    pub mtime_ns: i64,
}

/// Mutation Octo performed on a library file, reported to [`WitnessTracker`] immediately so the
/// in-memory witness set stays accurate without waiting for the next scan pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OctoChange {
    Retagged {
        path: LibPath,
        before: WitnessStamp,
        after: WitnessStamp,
    },
    Moved {
        from: LibPath,
        to: LibPath,
    },
    Removed {
        path: LibPath,
    },
}

/// Copy state prepared before opening a SQLite commit transaction.
#[derive(Clone, Debug)]
pub struct PreparedCopy {
    pub copy: WitnessCopy,
    pub written_before_commit: bool,
}

/// Snapshot of tracker state read by gate checks and reconcile.
#[derive(Clone, Debug)]
pub struct TrackerSnapshot {
    pub store_id: String,
    pub root: PathBuf,
    pub has_rows: bool,
    pub witnesses: Vec<Witness>,
    pub reserve: Vec<Witness>,
    pub inherited: Vec<Witness>,
    pub seq: u64,
}

struct TrackerState {
    store_id: String,
    root: PathBuf,
    synced: bool,
    has_rows: bool,
    witnesses: Vec<Witness>,
    reserve: Vec<Witness>,
    inherited: Vec<Witness>,
    last_written: Option<WitnessCopy>,
    seq: u64,
    history: VecDeque<(u64, OctoChange)>,
    listing_baseline: Option<Vec<Vec<u8>>>,
}

/// Shared in-memory witness state, sequence counter, reserve promoter, and durable copy writer.
pub struct WitnessTracker {
    config_dir: PathBuf,
    ops: Mutex<Arc<dyn WitnessCopyOps>>,
    state: Mutex<TrackerState>,
    write_lock: Mutex<()>,
    copy_dirty: AtomicBool,
    copy_worker_running: AtomicBool,
    promote_running: AtomicBool,
}

impl WitnessTracker {
    pub fn new(config_dir: PathBuf, ops: Arc<dyn WitnessCopyOps>) -> Arc<Self> {
        Arc::new(Self {
            config_dir,
            ops: Mutex::new(ops),
            state: Mutex::new(TrackerState {
                store_id: String::new(),
                root: PathBuf::new(),
                synced: false,
                has_rows: false,
                witnesses: Vec::new(),
                reserve: Vec::new(),
                inherited: Vec::new(),
                last_written: None,
                seq: 0,
                history: VecDeque::new(),
                listing_baseline: None,
            }),
            write_lock: Mutex::new(()),
            copy_dirty: AtomicBool::new(false),
            copy_worker_running: AtomicBool::new(false),
            promote_running: AtomicBool::new(false),
        })
    }

    /// Replaces the copy file operations seam (used in tests for fault injection and op ordering).
    pub fn set_ops(&self, ops: Arc<dyn WitnessCopyOps>) {
        *self.ops.lock() = ops;
    }

    pub fn ops(&self) -> Arc<dyn WitnessCopyOps> {
        Arc::clone(&self.ops.lock())
    }

    pub fn copy_file_path(&self) -> PathBuf {
        copy_path(&self.config_dir)
    }

    pub fn seq(&self) -> u64 {
        self.state.lock().seq
    }

    /// Reports whether `sync_on_open` has populated in-memory witness state for the currently
    /// open store.
    pub fn is_synced(&self) -> bool {
        self.state.lock().synced
    }

    /// Marks the in-memory witness state unsynced (called on store close or library turn-off).
    pub fn reset_synced(&self) {
        self.state.lock().synced = false;
    }

    pub fn snapshot(&self) -> TrackerSnapshot {
        let state = self.state.lock();
        TrackerSnapshot {
            store_id: state.store_id.clone(),
            root: state.root.clone(),
            has_rows: state.has_rows,
            witnesses: state.witnesses.clone(),
            reserve: state.reserve.clone(),
            inherited: state.inherited.clone(),
            seq: state.seq,
        }
    }

    /// Returns all Octo changes recorded strictly after `since_seq`.
    pub fn changes_since(&self, since_seq: u64) -> Vec<OctoChange> {
        self.state
            .lock()
            .history
            .iter()
            .filter(|(seq, _)| *seq > since_seq)
            .map(|(_, change)| change.clone())
            .collect()
    }

    /// Reads the existing copy on store open, migrates or preserves `inherited` witnesses, updates
    /// in-memory state, and persists the merged copy durably.
    pub fn sync_on_open(
        &self,
        store_id: String,
        root: PathBuf,
        has_rows: bool,
        witnesses: Vec<Witness>,
        reserve: Vec<Witness>,
    ) -> io::Result<WitnessCopy> {
        let path = self.copy_file_path();
        let ops = self.ops();
        let existing = match read_copy(ops.as_ref(), &path) {
            ReadCopy::Present(copy) => Some(copy),
            ReadCopy::Missing | ReadCopy::Unreadable(_) => None,
        };
        let merged = merge_on_open(existing.as_ref(), &store_id, &root, has_rows, witnesses);
        {
            let mut state = self.state.lock();
            state.store_id = merged.store_id.clone();
            state.root = merged.root.clone();
            state.has_rows = merged.has_rows;
            state.witnesses = merged.witnesses.clone();
            state.reserve = dedup_witnesses(reserve, MAX_WITNESS_RESERVE);
            state.inherited = merged.inherited.clone();
            state.synced = true;
        }
        {
            let _write_guard = self.write_lock.lock();
            write_copy_durable(ops.as_ref(), &path, &merged)?;
        }
        self.state.lock().last_written = Some(merged.clone());
        Ok(merged)
    }

    /// Evaluates the witness copy implied by an upcoming store commit. If the new copy is stricter
    /// than what was last written, persists it durably now before the SQLite transaction opens.
    pub fn prepare_commit(
        &self,
        next_has_rows: bool,
        next_witnesses: Option<Vec<Witness>>,
        drop_inherited: bool,
    ) -> io::Result<PreparedCopy> {
        let (candidate, stricter) = {
            let state = self.state.lock();
            let witnesses = match next_witnesses {
                Some(list) => dedup_witnesses(list, MAX_WITNESSES),
                None => state.witnesses.clone(),
            };
            let inherited = if drop_inherited {
                Vec::new()
            } else {
                state.inherited.clone()
            };
            let candidate = WitnessCopy {
                store_id: state.store_id.clone(),
                root: state.root.clone(),
                has_rows: next_has_rows,
                witnesses,
                inherited,
            };
            let stricter = is_stricter(state.last_written.as_ref(), &candidate);
            (candidate, stricter)
        };
        if stricter {
            let path = self.copy_file_path();
            let ops = self.ops();
            let _write_guard = self.write_lock.lock();
            write_copy_durable(ops.as_ref(), &path, &candidate)?;
            self.state.lock().last_written = Some(candidate.clone());
            Ok(PreparedCopy {
                copy: candidate,
                written_before_commit: true,
            })
        } else {
            Ok(PreparedCopy {
                copy: candidate,
                written_before_commit: false,
            })
        }
    }

    /// Finalizes a commit after SQLite succeeds: updates in-memory state, optionally replaces the
    /// reserve and clears the root-listing baseline, and writes a looser copy after commit.
    pub fn finish_commit(
        &self,
        prepared: PreparedCopy,
        next_reserve: Option<Vec<Witness>>,
        clear_baseline: bool,
    ) {
        let needs_after_write = {
            let mut state = self.state.lock();
            state.has_rows = prepared.copy.has_rows;
            state.witnesses = prepared.copy.witnesses.clone();
            state.inherited = prepared.copy.inherited.clone();
            if let Some(reserve) = next_reserve {
                state.reserve = dedup_witnesses(reserve, MAX_WITNESS_RESERVE);
            }
            if clear_baseline {
                state.listing_baseline = None;
            }
            state.last_written.as_ref() != Some(&prepared.copy)
        };
        if needs_after_write {
            let path = self.copy_file_path();
            let ops = self.ops();
            let _write_guard = self.write_lock.lock();
            match write_copy_durable(ops.as_ref(), &path, &prepared.copy) {
                Ok(()) => {
                    self.state.lock().last_written = Some(prepared.copy);
                }
                Err(err) => {
                    warn!("own library: could not update witness copy after commit: {err}");
                }
            }
        }
    }

    /// Records an Octo-driven file change without blocking the caller on disk I/O.
    ///
    /// Updates matching entries in memory immediately, bumps the sequence counter so an in-flight
    /// reconcile re-stats candidates before writing them, schedules a coalesced background copy
    /// write when witnesses changed, and triggers reserve promotion off-thread when fewer than
    /// [`PROMOTE_BELOW`] witnesses remain.
    pub fn note_octo_change(
        self: &Arc<Self>,
        change: OctoChange,
        seam: Option<Arc<RootSeam>>,
        store_lib: Option<(Store, i64)>,
    ) {
        let (witnesses_changed, need_promote) = {
            let mut state = self.state.lock();
            state.seq += 1;
            let seq = state.seq;
            state.history.push_back((seq, change.clone()));
            while state.history.len() > MAX_CHANGE_HISTORY {
                state.history.pop_front();
            }
            let changed = apply_change_to_list(&mut state.witnesses, &change);
            let _ = apply_change_to_list(&mut state.reserve, &change);
            let promote =
                state.has_rows && state.witnesses.len() < PROMOTE_BELOW && !state.reserve.is_empty();
            (changed, promote)
        };
        if witnesses_changed {
            self.schedule_copy_flush();
        }
        if need_promote && let Some(seam) = seam {
            self.schedule_reserve_promotion(seam, store_lib);
        }
    }

    /// Compares a sorted list of non-`.octo-*` top-level entries against the stored baseline.
    /// Returns `true` and stores the new baseline when the listing changed since the previous ask.
    pub fn check_and_update_baseline(&self, non_octo_sorted: Vec<Vec<u8>>) -> bool {
        let mut state = self.state.lock();
        if state.listing_baseline.as_ref() == Some(&non_octo_sorted) {
            return false;
        }
        state.listing_baseline = Some(non_octo_sorted);
        true
    }

    /// Clears the step-7 root-listing baseline (called after a proven whole pass).
    pub fn clear_baseline(&self) {
        self.state.lock().listing_baseline = None;
    }

    fn schedule_copy_flush(self: &Arc<Self>) {
        self.copy_dirty.store(true, Ordering::Release);
        if self
            .copy_worker_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let tracker = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                if !tracker.copy_dirty.swap(false, Ordering::AcqRel) {
                    tracker.copy_worker_running.store(false, Ordering::Release);
                    if !tracker.copy_dirty.load(Ordering::Acquire) {
                        break;
                    }
                    if tracker
                        .copy_worker_running
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                let copy = {
                    let state = tracker.state.lock();
                    if state.store_id.is_empty() {
                        None
                    } else {
                        Some(WitnessCopy {
                            store_id: state.store_id.clone(),
                            root: state.root.clone(),
                            has_rows: state.has_rows,
                            witnesses: state.witnesses.clone(),
                            inherited: state.inherited.clone(),
                        })
                    }
                };
                if let Some(copy) = copy {
                    let t = Arc::clone(&tracker);
                    let _ = tokio::task::spawn_blocking(move || {
                        let path = t.copy_file_path();
                        let ops = t.ops();
                        let _write_guard = t.write_lock.lock();
                        match write_copy_durable(ops.as_ref(), &path, &copy) {
                            Ok(()) => {
                                t.state.lock().last_written = Some(copy);
                            }
                            Err(err) => {
                                warn!("own library: background witness copy write failed: {err}");
                            }
                        }
                    })
                    .await;
                }
            }
        });
    }

    fn schedule_reserve_promotion(self: &Arc<Self>, seam: Arc<RootSeam>, store_lib: Option<(Store, i64)>) {
        if self
            .promote_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let tracker = Arc::clone(self);
        tokio::spawn(async move {
            let candidates = tracker.state.lock().reserve.clone();
            let mut promoted = Vec::new();
            let mut consumed: HashSet<LibPath> = HashSet::new();
            for candidate in candidates {
                let current_len = tracker.state.lock().witnesses.len() + promoted.len();
                if current_len >= MAX_WITNESSES {
                    break;
                }
                match seam.check_stat(None, &candidate.path).await {
                    Ok(stat) if proof::witness_matches_stat(&candidate, stat.size, stat.mtime_ns) => {
                        consumed.insert(candidate.path.clone());
                        promoted.push(candidate);
                    }
                    Ok(_) => {
                        consumed.insert(candidate.path.clone());
                    }
                    Err(err) if super::seam::is_not_found(&err) => {
                        consumed.insert(candidate.path.clone());
                    }
                    Err(_) => break,
                }
            }
            let updated = if !promoted.is_empty() || !consumed.is_empty() {
                let mut state = tracker.state.lock();
                state.reserve.retain(|w| !consumed.contains(&w.path));
                for item in promoted {
                    if state.witnesses.len() >= MAX_WITNESSES {
                        break;
                    }
                    if !state.witnesses.iter().any(|w| w.path == item.path) {
                        state.witnesses.push(item);
                    }
                }
                Some((state.witnesses.clone(), state.reserve.clone()))
            } else {
                None
            };
            if let Some((witnesses, reserve)) = updated {
                tracker.schedule_copy_flush();
                if let Some((store, lib)) = store_lib {
                    let set_to = WitnessSet::List(witnesses);
                    let _ = store
                        .write(move |ctx| {
                            meta::set_witnesses(ctx, lib, &set_to).map_err(into_store_err)?;
                            meta::set_witness_reserve(ctx, lib, &reserve).map_err(into_store_err)?;
                            Ok(())
                        })
                        .await;
                }
            }
            tracker.promote_running.store(false, Ordering::Release);
        });
    }
}

fn into_store_err(err: super::error::LibraryError) -> octo_store::StoreError {
    match err {
        super::error::LibraryError::Sql(sql) => octo_store::StoreError::Sql(sql),
        other => octo_store::StoreError::Refused(other.to_string()),
    }
}

fn apply_change_to_list(list: &mut Vec<Witness>, change: &OctoChange) -> bool {
    match change {
        OctoChange::Retagged { path, before, after } => {
            let mut changed = false;
            for item in list.iter_mut() {
                if item.path == *path
                    && (before.size == 0
                        || (item.size == before.size
                            && proof::mtime_matches_stored(before.mtime_ns, item.mtime_ns)))
                {
                    item.size = after.size;
                    item.mtime_ns = after.mtime_ns;
                    changed = true;
                }
            }
            if after.size <= 0 || after.mtime_ns == 0 {
                let prev = list.len();
                list.retain(|item| item.path != *path);
                changed |= list.len() != prev;
            }
            changed
        }
        OctoChange::Moved { from, to } => {
            let mut changed = false;
            for item in list.iter_mut() {
                if item.path == *from {
                    item.path = to.clone();
                    changed = true;
                }
            }
            changed
        }
        OctoChange::Removed { path } => {
            let prev = list.len();
            list.retain(|item| item.path != *path);
            list.len() != prev
        }
    }
}
