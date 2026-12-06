//! Concrete in-memory ledger for library actions, busy guards, open-action rows and rename
//! licensing.
//!
//! Every mutation enters through one closed `Edit` enum and every read through one closed
//! `Query` enum, protected by a `DataMutex<Ledger, LedgerKey>` that only this crate can lock.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;

use octo_gate_ticket::{DataMutex, RootSend, RootSignal};

use crate::busy::BusyGuard;
use crate::types::{
    ActionKey, ActionKind, Answer, ApplyOutcome, BusyKey, Edit, EntryState, EntryTarget, GuardId, GuardRow,
    LedgerEntry, LedgerKey, OpenKey, OpenResult, OpenRow, PICK_SUFFIX, PathMove, Query, RefuseOutcome,
    Snapshot,
};

/// Maximum number of non-pending entries retained by [`Ledger`] after a record or load trim.
pub const MAX_ENTRIES: usize = 2000;

/// In-memory state of the action journal, busy-key set, open-action index and rename license.
pub struct Ledger {
    entries: BTreeMap<ActionKey, LedgerEntry>,
    by_key: BTreeMap<String, ActionKey>,
    order: VecDeque<ActionKey>,
    seq: u64,
    busy: BTreeSet<BusyKey>,
    next_guard_id: u64,
    guards: BTreeMap<GuardId, GuardRow>,
    open: BTreeMap<OpenKey, OpenRow>,
    rename_started_through: u64,
    tombstones: BTreeMap<ActionKey, u64>,
    max_entries: usize,
}

impl fmt::Debug for Ledger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ledger")
            .field("entries", &self.entries.len())
            .field("seq", &self.seq)
            .field("busy", &self.busy.len())
            .field("guards", &self.guards.len())
            .field("open", &self.open.len())
            .field("rename_started_through", &self.rename_started_through)
            .field("tombstones", &self.tombstones.len())
            .finish()
    }
}

impl Default for Ledger {
    fn default() -> Self {
        Self::new()
    }
}

impl Ledger {
    /// Creates an empty ledger with the standard [`MAX_ENTRIES`] retention limit.
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            by_key: BTreeMap::new(),
            order: VecDeque::new(),
            seq: 0,
            busy: BTreeSet::new(),
            next_guard_id: 1,
            guards: BTreeMap::new(),
            open: BTreeMap::new(),
            rename_started_through: 0,
            tombstones: BTreeMap::new(),
            max_entries: MAX_ENTRIES,
        }
    }

    fn resolve_target(&self, target: &EntryTarget) -> Option<ActionKey> {
        match target {
            EntryTarget::Id(id) => {
                if self.entries.contains_key(id) {
                    Some(id.clone())
                } else {
                    None
                }
            }
            EntryTarget::Key(key) => self.by_key.get(key).cloned(),
        }
    }

    fn remove_from_order(&mut self, id: &ActionKey) {
        if let Some(pos) = self.order.iter().position(|existing| existing == id) {
            self.order.remove(pos);
        }
    }

    fn close_open_row_if_matching(&mut self, key: &OpenKey, id: &ActionKey) -> bool {
        if self.open.get(key).is_some_and(|row| &row.id == id) {
            self.open.remove(key);
            true
        } else {
            false
        }
    }

    fn trim(&mut self, spare: Option<&ActionKey>) {
        while self.order.len() > self.max_entries {
            let candidate_pos = self.order.iter().position(|id| {
                if spare == Some(id) {
                    return false;
                }
                self.entries
                    .get(id)
                    .is_some_and(|entry| entry.state != EntryState::Pending)
            });
            let Some(pos) = candidate_pos else {
                break;
            };
            if let Some(removed_id) = self.order.remove(pos)
                && let Some(removed) = self.entries.remove(&removed_id)
                && self.by_key.get(&removed.key) == Some(&removed_id)
            {
                self.by_key.remove(&removed.key);
            }
        }
    }

    fn insert_record_inner(&mut self, entry: LedgerEntry) -> ActionKey {
        let storage_id = if !entry.id.is_empty() {
            entry.id.clone()
        } else {
            ActionKey::new(entry.key.clone())
        };

        if !entry.key.is_empty()
            && let Some(other_id) = self.by_key.get(&entry.key).cloned()
            && other_id != storage_id
        {
            self.entries.remove(&other_id);
            self.remove_from_order(&other_id);
        }

        if let Some(existing) = self.entries.get(&storage_id) {
            if existing.key != entry.key && self.by_key.get(&existing.key) == Some(&storage_id) {
                self.by_key.remove(&existing.key);
            }
        } else {
            self.order.push_back(storage_id.clone());
        }

        if !entry.key.is_empty() {
            self.by_key.insert(entry.key.clone(), storage_id.clone());
        }
        self.entries.insert(storage_id.clone(), entry);
        storage_id
    }

    fn open_inner(&mut self, key: OpenKey, mut entry: LedgerEntry, row: OpenRow) -> OpenResult {
        if let Some(existing) = self.open.get(&key) {
            return OpenResult::Joined(existing.clone());
        }
        let id = entry.id.clone();
        if entry.key.is_empty() {
            entry.key = id.0.clone();
        }
        self.insert_record_inner(entry);
        self.open.insert(key, row);
        self.seq = self.seq.saturating_add(1);
        OpenResult::Opened { seq: self.seq }
    }

    fn apply_inner(&mut self, edit: Edit) -> ApplyOutcome {
        match edit {
            Edit::Open { key, entry, row } => {
                if entry.id.is_empty() || self.open.contains_key(&key) || self.entries.contains_key(&entry.id)
                {
                    return ApplyOutcome {
                        seq: self.seq,
                        changed: 0,
                    };
                }
                match self.open_inner(key, entry, row) {
                    OpenResult::Opened { seq } => ApplyOutcome { seq, changed: 1 },
                    OpenResult::Joined(_) => ApplyOutcome {
                        seq: self.seq,
                        changed: 0,
                    },
                }
            }
            Edit::Update { id, patch } => {
                let Some(entry) = self.entries.get_mut(&id) else {
                    return ApplyOutcome {
                        seq: self.seq,
                        changed: 0,
                    };
                };
                if let Some(detail) = patch.detail {
                    entry.detail = detail;
                }
                if let Some(waiting) = patch.waiting_for_folder {
                    entry.waiting_for_folder = waiting;
                }
                if let Some(quarantine_path) = patch.quarantine_path {
                    entry.quarantine_path = quarantine_path;
                }
                if let Some(revealed_path) = patch.revealed_path {
                    entry.revealed_path = revealed_path;
                }
                if let Some(history_kept) = patch.history_kept {
                    entry.history_kept = Some(history_kept);
                }
                if let Some(queued) = patch.queued {
                    entry.queued = Some(queued);
                }
                if let Some(denied) = patch.denied_source {
                    entry.denied_source = Some(denied);
                }
                if let Some(at_ms) = patch.at_ms {
                    entry.at_ms = at_ms;
                }
                self.seq = self.seq.saturating_add(1);
                ApplyOutcome {
                    seq: self.seq,
                    changed: 1,
                }
            }
            Edit::Rekey {
                id,
                facts,
                state,
                detail,
                at_ms,
                close_row,
            } => {
                if !self.entries.contains_key(&id) {
                    return ApplyOutcome {
                        seq: self.seq,
                        changed: 0,
                    };
                }
                let old_key = self.entries.get(&id).map(|e| e.key.clone()).unwrap_or_default();
                if !facts.key.is_empty() && facts.key != old_key {
                    if self.by_key.get(&old_key) == Some(&id) {
                        self.by_key.remove(&old_key);
                    }
                    if let Some(superseded_id) = self.by_key.get(&facts.key).cloned()
                        && superseded_id != id
                    {
                        self.entries.remove(&superseded_id);
                        self.remove_from_order(&superseded_id);
                    }
                    self.by_key.insert(facts.key.clone(), id.clone());
                }
                if let Some(entry) = self.entries.get_mut(&id) {
                    if !facts.key.is_empty() {
                        entry.key = facts.key;
                    }
                    entry.source_path = facts.source_path;
                    entry.title = facts.title;
                    entry.artist = facts.artist;
                    entry.album = facts.album;
                    entry.match_key = facts.match_key;
                    entry.resolution = facts.resolution;
                    if let Some(new_state) = state {
                        entry.state = new_state;
                        if new_state.is_terminal() {
                            entry.waiting_for_folder = None;
                        }
                    }
                    if let Some(new_detail) = detail {
                        entry.detail = Some(new_detail);
                    }
                    if let Some(ts) = at_ms {
                        entry.at_ms = ts;
                    }
                }
                if let Some(row_key) = close_row {
                    self.close_open_row_if_matching(&row_key, &id);
                }
                self.seq = self.seq.saturating_add(1);
                ApplyOutcome {
                    seq: self.seq,
                    changed: 1,
                }
            }
            Edit::Complete {
                target,
                state,
                detail,
                quarantine_path,
                history_kept,
                revealed_path,
                at_ms,
                close_row,
            } => {
                let Some(resolved_id) = self.resolve_target(&target) else {
                    return ApplyOutcome {
                        seq: self.seq,
                        changed: 0,
                    };
                };
                if let Some(entry) = self.entries.get_mut(&resolved_id) {
                    entry.state = state;
                    if state.is_terminal() {
                        entry.waiting_for_folder = None;
                    }
                    if let Some(new_detail) = detail {
                        entry.detail = Some(new_detail);
                    }
                    if let Some(qp) = quarantine_path {
                        entry.quarantine_path = Some(qp);
                    }
                    if let Some(hk) = history_kept {
                        entry.history_kept = Some(hk);
                    }
                    if let Some(rp) = revealed_path {
                        entry.revealed_path = Some(rp);
                    }
                    if let Some(ts) = at_ms {
                        entry.at_ms = ts;
                    }
                }
                if let Some(row_key) = close_row {
                    self.close_open_row_if_matching(&row_key, &resolved_id);
                }
                self.seq = self.seq.saturating_add(1);
                ApplyOutcome {
                    seq: self.seq,
                    changed: 1,
                }
            }
            Edit::Forget { id, close_row } => {
                let Some(removed) = self.entries.remove(&id) else {
                    return ApplyOutcome {
                        seq: self.seq,
                        changed: 0,
                    };
                };
                self.remove_from_order(&id);
                if self.by_key.get(&removed.key) == Some(&id) {
                    self.by_key.remove(&removed.key);
                }
                if let Some(row_key) = close_row {
                    self.close_open_row_if_matching(&row_key, &id);
                }
                self.seq = self.seq.saturating_add(1);
                ApplyOutcome {
                    seq: self.seq,
                    changed: 1,
                }
            }
            Edit::Record { entry } => {
                if entry.key.is_empty() && entry.id.is_empty() {
                    return ApplyOutcome {
                        seq: self.seq,
                        changed: 0,
                    };
                }
                let storage_id = self.insert_record_inner(entry);
                self.trim(Some(&storage_id));
                self.seq = self.seq.saturating_add(1);
                ApplyOutcome {
                    seq: self.seq,
                    changed: 1,
                }
            }
            Edit::SetDenied { target, denied } => {
                let Some(resolved_id) = self.resolve_target(&target) else {
                    return ApplyOutcome {
                        seq: self.seq,
                        changed: 0,
                    };
                };
                if let Some(entry) = self.entries.get_mut(&resolved_id) {
                    entry.denied_source = Some(denied);
                }
                self.seq = self.seq.saturating_add(1);
                ApplyOutcome {
                    seq: self.seq,
                    changed: 1,
                }
            }
            Edit::MovePaths { moves } => {
                let changed = self.apply_move_paths(&moves);
                if changed > 0 {
                    self.seq = self.seq.saturating_add(1);
                }
                ApplyOutcome {
                    seq: self.seq,
                    changed,
                }
            }
            Edit::AllowDownloads { key } => {
                let Some(chosen_id) = self.by_key.get(&key).cloned() else {
                    return ApplyOutcome {
                        seq: self.seq,
                        changed: 0,
                    };
                };
                let song = match self.entries.get(&chosen_id) {
                    Some(entry) if entry.blocks_downloads() => entry.match_key.clone(),
                    _ => {
                        return ApplyOutcome {
                            seq: self.seq,
                            changed: 0,
                        };
                    }
                };
                let changed = if song.is_empty() {
                    if let Some(entry) = self.entries.get_mut(&chosen_id) {
                        entry.download_allowed = true;
                        1
                    } else {
                        0
                    }
                } else {
                    self.lift_match_key(&song)
                };
                if changed > 0 {
                    self.seq = self.seq.saturating_add(1);
                }
                ApplyOutcome {
                    seq: self.seq,
                    changed,
                }
            }
            Edit::AllowSong { match_key } | Edit::Lift { match_key } => {
                if match_key.is_empty() {
                    return ApplyOutcome {
                        seq: self.seq,
                        changed: 0,
                    };
                }
                let changed = self.lift_match_key(&match_key);
                if changed > 0 {
                    self.seq = self.seq.saturating_add(1);
                }
                ApplyOutcome {
                    seq: self.seq,
                    changed,
                }
            }
            Edit::Promise { id } => {
                let Some(entry) = self.entries.get_mut(&id) else {
                    return ApplyOutcome {
                        seq: self.seq,
                        changed: 0,
                    };
                };
                if entry.refused {
                    return ApplyOutcome {
                        seq: self.seq,
                        changed: 0,
                    };
                }
                entry.promised = true;
                self.seq = self.seq.saturating_add(1);
                ApplyOutcome {
                    seq: self.seq,
                    changed: 1,
                }
            }
            Edit::Refuse { id } => {
                let Some(entry) = self.entries.get_mut(&id) else {
                    return ApplyOutcome {
                        seq: self.seq,
                        changed: 0,
                    };
                };
                entry.promised = false;
                entry.refused = true;
                self.seq = self.seq.saturating_add(1);
                self.tombstones.insert(id, self.seq);
                ApplyOutcome {
                    seq: self.seq,
                    changed: 1,
                }
            }
            Edit::Unpromise { id } => {
                let Some(entry) = self.entries.get_mut(&id) else {
                    return ApplyOutcome {
                        seq: self.seq,
                        changed: 0,
                    };
                };
                entry.promised = false;
                self.seq = self.seq.saturating_add(1);
                ApplyOutcome {
                    seq: self.seq,
                    changed: 1,
                }
            }
            Edit::CloseRow { key, id } => {
                let changed = usize::from(self.close_open_row_if_matching(&key, &id));
                ApplyOutcome {
                    seq: self.seq,
                    changed,
                }
            }
        }
    }

    fn apply_move_paths(&mut self, moves: &[PathMove]) -> usize {
        let mut moved = 0;
        for step in moves {
            for entry in self.entries.values_mut() {
                let mut entry_changed = false;
                if let Some(old) = entry.source_path.as_deref()
                    && let Some(now) = moved_path(old, &step.from, &step.to)
                {
                    entry.source_path = Some(now);
                    entry_changed = true;
                }
                if let Some(old) = entry.revealed_path.as_deref()
                    && let Some(now) = moved_path(old, &step.from, &step.to)
                {
                    entry.revealed_path = Some(now);
                    entry_changed = true;
                }
                if entry_changed {
                    moved += 1;
                }
            }
        }
        moved
    }

    fn lift_match_key(&mut self, match_key: &str) -> usize {
        let mut changed = 0;
        for entry in self.entries.values_mut() {
            if entry.blocks_downloads() && entry.match_key == match_key {
                entry.download_allowed = true;
                changed += 1;
            }
        }
        changed
    }

    fn query_inner(&self, query: Query) -> Answer {
        match query {
            Query::AlreadyApplied { key } => {
                let applied = self
                    .by_key
                    .get(&key)
                    .and_then(|id| self.entries.get(id))
                    .is_some_and(|entry| {
                        !entry.dry_run && matches!(entry.state, EntryState::Applied | EntryState::Skipped)
                    });
                Answer::Bool(applied)
            }
            Query::WrongVersionAsked { navidrome_id, asked } => {
                let is_asked = self
                    .order
                    .iter()
                    .filter_map(|id| self.entries.get(id))
                    .filter(|entry| entry.navidrome_id == navidrome_id && !entry.dry_run)
                    .filter(|entry| !(entry.key.ends_with(PICK_SUFFIX) && entry.state != EntryState::Applied))
                    .max_by_key(|entry| entry.at_ms)
                    .is_some_and(|latest| {
                        latest.action == ActionKind::WrongVersion
                            && latest.state == EntryState::Skipped
                            && latest.detail.as_deref() == Some(asked.as_str())
                    });
                Answer::Bool(is_asked)
            }
            Query::NeverRequested { match_key } => {
                if match_key.is_empty() {
                    return Answer::Bool(false);
                }
                let blocked = self
                    .entries
                    .values()
                    .any(|entry| entry.blocks_downloads() && entry.match_key == match_key);
                Answer::Bool(blocked)
            }
            Query::Pending => {
                let pending = self
                    .order
                    .iter()
                    .filter_map(|id| self.entries.get(id))
                    .filter(|entry| entry.state == EntryState::Pending)
                    .cloned()
                    .collect();
                Answer::Entries(pending)
            }
            Query::Recent { limit } => {
                let recent = self
                    .order
                    .iter()
                    .rev()
                    .filter_map(|id| self.entries.get(id))
                    .take(limit)
                    .cloned()
                    .collect();
                Answer::Entries(recent)
            }
            Query::Open { key } => Answer::Open(self.open.get(&key).cloned()),
            Query::Entry(id) => Answer::Entry(self.entries.get(&id).cloned()),
        }
    }

    fn snapshot_inner(&self) -> Snapshot {
        Snapshot {
            seq: self.seq,
            entries: self
                .order
                .iter()
                .filter_map(|id| self.entries.get(id))
                .cloned()
                .collect(),
        }
    }

    fn refuse_unless_renaming_inner(&mut self, id: &ActionKey, promise_seq: u64) -> RefuseOutcome {
        if self.rename_started_through >= promise_seq {
            return RefuseOutcome::MayBeSaved;
        }
        if let Some(entry) = self.entries.get_mut(id) {
            entry.promised = false;
            entry.waiting_for_folder = None;
            entry.refused = true;
        }
        self.seq = self.seq.saturating_add(1);
        let refused_seq = self.seq;
        self.tombstones.insert(id.clone(), refused_seq);
        RefuseOutcome::Refused { seq: refused_seq }
    }

    fn license_inner(&mut self, snap: &Snapshot) -> bool {
        for entry in &snap.entries {
            if !entry.promised && entry.waiting_for_folder.is_none() {
                continue;
            }
            if self.tombstones.contains_key(&entry.id) {
                return false;
            }
            if self.entries.get(&entry.id).is_some_and(|live| live.refused) {
                return false;
            }
        }
        if snap.seq > self.rename_started_through {
            self.rename_started_through = snap.seq;
        }
        true
    }

    fn saved_through_inner(&mut self, seq: u64) {
        self.tombstones.retain(|_, refused_seq| *refused_seq > seq);
    }

    fn take_inner(&mut self, keys: &[BusyKey]) -> Option<GuardId> {
        for key in keys {
            if self.busy.contains(key) {
                return None;
            }
        }
        let id = GuardId::new(self.next_guard_id);
        self.next_guard_id = self.next_guard_id.saturating_add(1);
        let mut row_keys = BTreeSet::new();
        for key in keys {
            self.busy.insert(key.clone());
            row_keys.insert(key.clone());
        }
        self.guards.insert(
            id,
            GuardRow {
                keys: row_keys,
                shares: 1,
                freed: RootSend::new(false),
            },
        );
        Some(id)
    }

    fn extend_guard_inner(&mut self, id: GuardId, keys: &[BusyKey]) -> bool {
        let Some(row) = self.guards.get(&id) else {
            return false;
        };
        let mut needed = BTreeSet::new();
        let mut has_new_path = false;
        for key in keys {
            if matches!(key, BusyKey::Path(_)) {
                has_new_path = true;
            }
            if !row.keys.contains(key) {
                needed.insert(key.clone());
            }
        }
        for key in &needed {
            if self.busy.contains(key) {
                return false;
            }
        }
        let mut old_paths = Vec::new();
        if has_new_path {
            for existing in &row.keys {
                if matches!(existing, BusyKey::Path(_)) && !keys.contains(existing) {
                    old_paths.push(existing.clone());
                }
            }
        }
        if let Some(row) = self.guards.get_mut(&id) {
            for key in needed {
                self.busy.insert(key.clone());
                row.keys.insert(key);
            }
            for old in old_paths {
                row.keys.remove(&old);
                self.busy.remove(&old);
            }
            true
        } else {
            false
        }
    }

    fn adopt_entry_inner(
        &mut self,
        target: EntryTarget,
        id: ActionKey,
        open_key: OpenKey,
        row: OpenRow,
    ) -> bool {
        if id.is_empty() || self.open.contains_key(&open_key) {
            return false;
        }
        let Some(existing_storage_id) = self.resolve_target(&target) else {
            return false;
        };
        if existing_storage_id != id && self.entries.contains_key(&id) {
            return false;
        }
        if existing_storage_id != id {
            let Some(mut entry) = self.entries.remove(&existing_storage_id) else {
                return false;
            };
            entry.id = id.clone();
            if let Some(slot) = self
                .order
                .iter_mut()
                .find(|existing| *existing == &existing_storage_id)
            {
                *slot = id.clone();
            }
            if !entry.key.is_empty() {
                self.by_key.insert(entry.key.clone(), id.clone());
            }
            self.entries.insert(id, entry);
        } else if let Some(entry) = self.entries.get_mut(&id)
            && entry.id.is_empty()
        {
            entry.id = id;
        }
        self.open.insert(open_key, row);
        true
    }
}

/// Shared handle to the in-memory action [`Ledger`].
///
/// Only methods in this crate can construct [`LedgerKey`] and lock the underlying `DataMutex`.
#[derive(Clone)]
pub struct LedgerHandle {
    inner: Arc<DataMutex<Ledger, LedgerKey>>,
}

impl fmt::Debug for LedgerHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LedgerHandle").finish()
    }
}

impl Default for LedgerHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl LedgerHandle {
    /// Creates an empty ledger handle.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(DataMutex::new(Ledger::new())),
        }
    }

    /// Returns the current monotonic ledger sequence number.
    pub fn seq(&self) -> u64 {
        let key = LedgerKey::new();
        self.inner.lock(&key).seq
    }

    /// Atomically opens a new action entry and open-action row, or joins an already open row
    /// with the same [`OpenKey`].
    pub fn open(&self, key: OpenKey, entry: LedgerEntry, row: OpenRow) -> OpenResult {
        let lock_key = LedgerKey::new();
        self.inner.lock(&lock_key).open_inner(key, entry, row)
    }

    /// Applies one closed [`Edit`] under one hold of the ledger mutex.
    pub fn apply(&self, edit: Edit) -> ApplyOutcome {
        let key = LedgerKey::new();
        self.inner.lock(&key).apply_inner(edit)
    }

    /// Answers one closed [`Query`] with owned data under one hold of the ledger mutex.
    pub fn query(&self, query: Query) -> Answer {
        let key = LedgerKey::new();
        self.inner.lock(&key).query_inner(query)
    }

    /// Copies the ledger's ordered entries and current sequence number for serialization.
    pub fn snapshot(&self) -> Snapshot {
        let key = LedgerKey::new();
        self.inner.lock(&key).snapshot_inner()
    }

    /// Refuses a promise at `promise_seq` unless a snapshot covering it has already been licensed
    /// to rename.
    pub fn refuse_unless_renaming(&self, id: &ActionKey, promise_seq: u64) -> RefuseOutcome {
        let key = LedgerKey::new();
        self.inner
            .lock(&key)
            .refuse_unless_renaming_inner(id, promise_seq)
    }

    /// Checks whether `snap` may be renamed into place.
    ///
    /// Returns `false` if any entry promised in `snap` is currently refused or tombstoned. On a
    /// grant, raises `rename_started_through` to at least `snap.seq` so later refusal checks
    /// know this snapshot may have reached disk.
    pub fn license(&self, snap: &Snapshot) -> bool {
        let key = LedgerKey::new();
        self.inner.lock(&key).license_inner(snap)
    }

    /// Drops refusal tombstones whose refusal sequence is at or below `seq`.
    pub fn saved_through(&self, seq: u64) {
        let key = LedgerKey::new();
        self.inner.lock(&key).saved_through_inner(seq);
    }

    /// Atomically reserves every key in `keys`, returning a [`BusyGuard`] only when none of them
    /// are currently held.
    pub fn take(&self, keys: &[BusyKey]) -> Option<BusyGuard> {
        let key = LedgerKey::new();
        let guard_id = self.inner.lock(&key).take_inner(keys)?;
        Some(BusyGuard::from_parts(self.clone(), guard_id))
    }

    /// Loads entries read from disk at startup and trims non-pending excess without bumping
    /// `seq`.
    pub fn load_entries(&self, entries: Vec<LedgerEntry>) {
        let key = LedgerKey::new();
        let mut ledger = self.inner.lock(&key);
        for entry in entries {
            if entry.key.is_empty() && entry.id.is_empty() {
                continue;
            }
            ledger.insert_record_inner(entry);
        }
        ledger.trim(None);
    }

    /// Attaches an open-action row and minted `id` to an already-loaded entry at startup
    /// adoption.
    pub fn adopt_entry(&self, target: EntryTarget, id: ActionKey, open_key: OpenKey, row: OpenRow) -> bool {
        let key = LedgerKey::new();
        self.inner.lock(&key).adopt_entry_inner(target, id, open_key, row)
    }

    /// Returns the number of keys currently held in the busy set.
    pub fn busy_count(&self) -> usize {
        let key = LedgerKey::new();
        self.inner.lock(&key).busy.len()
    }

    /// Reports whether `busy_key` is currently held in the busy set.
    pub fn busy_contains(&self, busy_key: &BusyKey) -> bool {
        let key = LedgerKey::new();
        self.inner.lock(&key).busy.contains(busy_key)
    }

    /// Returns a cloned snapshot of all currently held busy keys.
    pub fn busy_snapshot(&self) -> BTreeSet<BusyKey> {
        let key = LedgerKey::new();
        self.inner.lock(&key).busy.clone()
    }

    /// Returns the number of live open-action rows.
    pub fn open_count(&self) -> usize {
        let key = LedgerKey::new();
        self.inner.lock(&key).open.len()
    }

    /// Returns the number of active refusal tombstones awaiting persistence.
    pub fn tombstone_count(&self) -> usize {
        let key = LedgerKey::new();
        self.inner.lock(&key).tombstones.len()
    }

    /// Returns the highest snapshot sequence licensed to rename so far.
    pub fn rename_started_through(&self) -> u64 {
        let key = LedgerKey::new();
        self.inner.lock(&key).rename_started_through
    }

    pub(crate) fn share_guard(&self, id: GuardId) {
        let key = LedgerKey::new();
        let mut ledger = self.inner.lock(&key);
        if let Some(row) = ledger.guards.get_mut(&id) {
            row.shares = row.shares.saturating_add(1);
        }
    }

    pub(crate) fn extend_guard(&self, id: GuardId, keys: &[BusyKey]) -> bool {
        let key = LedgerKey::new();
        self.inner.lock(&key).extend_guard_inner(id, keys)
    }

    pub(crate) fn guard_freed(&self, id: GuardId) -> RootSignal<bool> {
        let key = LedgerKey::new();
        let ledger = self.inner.lock(&key);
        if let Some(row) = ledger.guards.get(&id) {
            row.freed.subscribe()
        } else {
            RootSend::new(true).subscribe()
        }
    }

    pub(crate) fn guard_keys(&self, id: GuardId) -> Vec<BusyKey> {
        let key = LedgerKey::new();
        let ledger = self.inner.lock(&key);
        ledger
            .guards
            .get(&id)
            .map(|row| row.keys.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub(crate) fn release_guard_share(&self, id: GuardId) {
        let freed_sender = {
            let key = LedgerKey::new();
            let mut ledger = self.inner.lock(&key);
            let should_remove = match ledger.guards.get_mut(&id) {
                Some(row) => {
                    row.shares = row.shares.saturating_sub(1);
                    row.shares == 0
                }
                None => false,
            };
            if should_remove {
                ledger.guards.remove(&id).map(|removed| {
                    for busy_key in &removed.keys {
                        ledger.busy.remove(busy_key);
                    }
                    removed.freed
                })
            } else {
                None
            }
        };
        if let Some(freed) = freed_sender {
            freed.send(true);
        }
    }
}

/// Computes `path`'s relocated location when folder `from` moves to `to`, matching exact paths
/// and direct or nested children separated by `/`.
fn moved_path(path: &str, from: &str, to: &str) -> Option<String> {
    let from = from.trim_end_matches('/');
    let to = to.trim_end_matches('/');
    if from.is_empty() {
        return None;
    }
    if path == from {
        return Some(String::from(to));
    }
    let rest = path.strip_prefix(from)?;
    if !rest.starts_with('/') {
        return None;
    }
    let mut out = String::with_capacity(to.len() + rest.len());
    out.push_str(to);
    out.push_str(rest);
    Some(out)
}
