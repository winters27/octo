//! The crash report store: `config/crash-reports/index.json` and one `texts/<id>.txt` per kept
//! report, behind one mutex.
//!
//! Every change is a copy-save-swap: the new text files are written first, the change and the
//! limits are applied to a copy of the index, the copy is saved, and only then does the copy
//! replace the index in memory and the evicted text files go. A failed save deletes the new
//! texts and leaves memory as it was. Every method here does blocking file IO: call them from
//! `spawn_blocking`.
//!
//! The store is **unavailable** when `index.json` cannot be read (anything but a missing file):
//! reads and uploads answer an error, nothing is renamed or deleted, and the next call tries
//! again. A file that does not parse is set aside and the store starts empty.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use octo_core::common::Clock;
use parking_lot::{Mutex, RwLock};

use super::issue_draft::{Draft, build_draft, draft_input_for_group};
use super::model::{
    Decision, Group, INDEX_VERSION, Index, IssueLink, Limits, LimitsView, ListGroup, ListView, NewReport,
    RemovedGroup, StatusView, UploadOutcome, is_file_safe_id, parse_issue_link, repo_for,
};
use super::server_panic::{
    self, IngestMode, IngestReport, IngestScrub, NOTE_SCHEMA, Note, Prepared, ServerPanics, prepare_note,
};
use crate::services::state_file;

/// Why the store could not do what was asked. Both answer HTTP 503.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// `index.json` could not be read; the store changes nothing until it can be.
    Unavailable(String),
    /// A text or the index could not be written; memory and the files are as they were.
    SaveFailed(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Unavailable(why) => write!(f, "The crash report store is unavailable: {why}"),
            StoreError::SaveFailed(why) => write!(f, "The crash report store could not save: {why}"),
        }
    }
}

impl std::error::Error for StoreError {}

/// What setting a group's issue link did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueChange {
    Set(IssueLink),
    NoGroup,
    BadLink,
}

/// One group with its newest kept text and the issue draft made from them.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Detail {
    pub group: Group,
    pub text: Option<String>,
    pub draft: Draft,
}

/// Called after a change was saved, with the groups that left the index in it.
pub type RemovedHook = Arc<dyn Fn(&[RemovedGroup]) + Send + Sync>;

enum State {
    Ready(Index),
    Unavailable(String),
}

pub struct CrashStore {
    folder: PathBuf,
    clock: Clock,
    limits: Limits,
    state: Mutex<State>,
    saves: AtomicU64,
    removed_hook: RwLock<Option<RemovedHook>>,
}

impl CrashStore {
    /// Opens the store in `folder` (created by the first write) with the standard limits.
    pub fn open(folder: PathBuf, clock: Clock) -> CrashStore {
        CrashStore::open_with(folder, clock, Limits::standard())
    }

    /// [`CrashStore::open`] with other limits, for tests.
    pub fn open_with(folder: PathBuf, clock: Clock, limits: Limits) -> CrashStore {
        let store = CrashStore {
            folder,
            clock,
            limits,
            state: Mutex::new(State::Unavailable("not loaded".to_string())),
            saves: AtomicU64::new(0),
            removed_hook: RwLock::new(None),
        };
        let loaded = store.load();
        *store.state.lock() = loaded;
        store
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Where server panic notes wait to be ingested.
    pub fn pending_dir(&self) -> PathBuf {
        self.folder.join("pending")
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// The time now in milliseconds, by the store's clock.
    pub fn now_ms(&self) -> i64 {
        self.clock.now().timestamp_millis()
    }

    /// How many times the index was saved since the store opened.
    pub fn saves(&self) -> u64 {
        self.saves.load(Ordering::SeqCst)
    }

    /// Whether the index is readable; an unavailable store tries to load again first.
    pub fn is_available(&self) -> bool {
        let mut state = self.state.lock();
        self.ensure_ready(&mut state).is_ok()
    }

    /// Sets what runs after a saved change that removed groups from the index, outside the store's
    /// lock. The server's panic slots are released from it.
    pub fn set_removed_hook(&self, hook: RemovedHook) {
        *self.removed_hook.write() = Some(hook);
    }

    // -----------------------------------------------------------------------------------------
    // Uploads
    // -----------------------------------------------------------------------------------------

    /// Stores, counts or refuses one report (see [`Decision`]); the text goes to
    /// `texts/<id>.txt` only when the report is stored.
    pub fn upload(&self, report: &NewReport) -> Result<UploadOutcome, StoreError> {
        let now = self.now_ms();
        let (outcome, removed) = {
            let mut state = self.state.lock();
            self.ensure_ready(&mut state)?;
            let mut removed = self.age_locked(&mut state, now);
            let decision = match &*state {
                State::Ready(index) => index.decide(report, now, &self.limits),
                State::Unavailable(why) => return Err(StoreError::Unavailable(why.clone())),
            };
            let outcome = match decision {
                Decision::Duplicate { count } => UploadOutcome::Duplicate { count },
                Decision::Limited { retry_after } => UploadOutcome::Limited { retry_after },
                Decision::CountOnly => {
                    let (count, gone) =
                        self.commit_locked(&mut state, now, &[], |index, now, limits, _| {
                            index.count_only(report, now, limits)
                        })?;
                    removed.extend(gone);
                    UploadOutcome::Counted { count }
                }
                Decision::Store => {
                    let texts = [(report.id.clone(), report.details.clone())];
                    let (count, gone) =
                        self.commit_locked(&mut state, now, &texts, |index, now, limits, evicted| {
                            index.add_report(report, now, limits, evicted)
                        })?;
                    removed.extend(gone);
                    UploadOutcome::Stored { count }
                }
            };
            (outcome, removed)
        };
        self.notify_removed(&removed);
        Ok(outcome)
    }

    // -----------------------------------------------------------------------------------------
    // Reads
    // -----------------------------------------------------------------------------------------

    /// The groups, newest last report first, with what is new, the limits and the server time.
    pub fn list(&self) -> Result<ListView, StoreError> {
        self.read(|index, now| {
            let mut groups: Vec<ListGroup> = index
                .groups
                .iter()
                .map(|group| ListGroup {
                    group: group.clone(),
                    new: group.last_seen > index.viewed_at,
                })
                .collect();
            groups.sort_by(|a, b| {
                b.group
                    .last_seen
                    .cmp(&a.group.last_seen)
                    .then_with(|| a.group.signature.cmp(&b.group.signature))
            });
            ListView {
                new: groups.iter().filter(|group| group.new).count(),
                groups,
                limits: LimitsView::of(&self.limits),
                server_time: now,
            }
        })
    }

    /// What the status answer shows: how many groups are new.
    pub fn status(&self) -> Result<StatusView, StoreError> {
        self.read(|index, _| StatusView {
            new: index.new_count(),
        })
    }

    /// A group, its newest kept text and the issue draft made from both.
    pub fn detail(&self, signature: &str) -> Result<Option<Detail>, StoreError> {
        let found = self.read(|index, _| {
            index.group(signature).map(|group| {
                let newest = group
                    .reports
                    .iter()
                    .find(|row| row.text)
                    .map(|row| row.id.clone());
                (group.clone(), newest)
            })
        })?;
        let Some((group, newest)) = found else {
            return Ok(None);
        };
        let text = newest.and_then(|id| self.read_text_file(&id));
        let draft = build_draft(&draft_input_for_group(&group, text.clone()));
        Ok(Some(Detail { group, text, draft }))
    }

    /// The text of one report of a group: the id must be normalized (`model::normalize_id`).
    /// None when the group or report is unknown or its text is gone.
    pub fn report_text(&self, signature: &str, id: &str) -> Result<Option<(String, i64)>, StoreError> {
        let row = self.read(|index, _| {
            index
                .group(signature)
                .and_then(|group| group.reports.iter().find(|row| row.id == id && row.text))
                .map(|row| row.received_at)
        })?;
        Ok(row.and_then(|received_at| self.read_text_file(id).map(|text| (text, received_at))))
    }

    // -----------------------------------------------------------------------------------------
    // Changes from the dashboard
    // -----------------------------------------------------------------------------------------

    /// `viewedAt = max(viewedAt, up_to)`; returns the value now. Saves only when it moved.
    pub fn viewed(&self, up_to: i64) -> Result<i64, StoreError> {
        let current = self.read(|index, _| index.viewed_at)?;
        if up_to <= current {
            return Ok(current);
        }
        self.commit(&[], |index, _, _, _| {
            index.viewed_at = index.viewed_at.max(up_to);
            index.viewed_at
        })
    }

    /// Records that the dashboard opened GitHub for this group.
    pub fn opened(&self, signature: &str) -> Result<bool, StoreError> {
        if !self.read(|index, _| index.group(signature).is_some())? {
            return Ok(false);
        }
        self.commit(&[], |index, now, _, _| match index.group_mut(signature) {
            Some(group) => {
                group.opened_on_github_at = Some(now);
                true
            }
            None => false,
        })
    }

    /// Sets the group's issue from what a person pasted (`model::parse_issue_link`).
    pub fn set_issue(&self, signature: &str, link: &str) -> Result<IssueChange, StoreError> {
        let platform = self.read(|index, _| index.group(signature).map(|group| group.platform.clone()))?;
        let Some(platform) = platform else {
            return Ok(IssueChange::NoGroup);
        };
        let Some((repo, number)) = parse_issue_link(link, repo_for(&platform)) else {
            return Ok(IssueChange::BadLink);
        };
        self.commit(&[], |index, now, _, _| match index.group_mut(signature) {
            Some(group) => {
                let issue = IssueLink::new(&repo, number, now);
                group.issue = Some(issue.clone());
                IssueChange::Set(issue)
            }
            None => IssueChange::NoGroup,
        })
    }

    /// Forgets the group's issue link; false when the group is unknown.
    pub fn clear_issue(&self, signature: &str) -> Result<bool, StoreError> {
        if !self.read(|index, _| index.group(signature).is_some())? {
            return Ok(false);
        }
        self.commit(&[], |index, _, _, _| match index.group_mut(signature) {
            Some(group) => {
                group.issue = None;
                true
            }
            None => false,
        })
    }

    /// Removes a group and its texts; false when it is unknown.
    pub fn remove(&self, signature: &str) -> Result<bool, StoreError> {
        if !self.read(|index, _| index.group(signature).is_some())? {
            return Ok(false);
        }
        self.commit(&[], |index, _, _, evicted| {
            let before = index.groups.len();
            index.groups.retain(|group| {
                if group.signature == signature {
                    evicted.extend(
                        group
                            .reports
                            .iter()
                            .filter(|row| row.text)
                            .map(|row| row.id.clone()),
                    );
                    false
                } else {
                    true
                }
            });
            index.groups.len() != before
        })
    }

    // -----------------------------------------------------------------------------------------
    // The copy-save-swap primitives (ingest and drain are built on them)
    // -----------------------------------------------------------------------------------------

    /// Applies one change: writes `texts` (id, text) first, runs the age limit and then `change`
    /// on a copy of the index (`change` gets the copy, the time, the limits and the list of text
    /// ids to delete), saves the copy once, then swaps it in and deletes the evicted texts. On any
    /// failure the texts written are deleted and nothing changes.
    pub fn commit<T>(
        &self,
        texts: &[(String, String)],
        change: impl FnOnce(&mut Index, i64, &Limits, &mut Vec<String>) -> T,
    ) -> Result<T, StoreError> {
        let now = self.now_ms();
        let (value, removed) = {
            let mut state = self.state.lock();
            self.commit_locked(&mut state, now, texts, change)?
        };
        self.notify_removed(&removed);
        Ok(value)
    }

    /// Reads the index with the age limit applied (saved when something aged out; a failed save
    /// leaves memory as it was and the answer is still the aged view).
    pub fn read<R>(&self, f: impl FnOnce(&Index, i64) -> R) -> Result<R, StoreError> {
        let now = self.now_ms();
        let (value, removed) = {
            let mut state = self.state.lock();
            self.ensure_ready(&mut state)?;
            let removed = self.age_locked(&mut state, now);
            let State::Ready(index) = &*state else {
                return Err(StoreError::Unavailable("not loaded".to_string()));
            };
            let value = if index.any_aged(now, &self.limits) {
                let mut view = index.clone();
                view.age_out(now, &self.limits, &mut Vec::new());
                f(&view, now)
            } else {
                f(index, now)
            };
            (value, removed)
        };
        self.notify_removed(&removed);
        Ok(value)
    }

    // -----------------------------------------------------------------------------------------
    // Inside the lock
    // -----------------------------------------------------------------------------------------

    fn ensure_ready(&self, state: &mut State) -> Result<(), StoreError> {
        if matches!(state, State::Unavailable(_)) {
            *state = self.load();
        }
        match state {
            State::Ready(_) => Ok(()),
            State::Unavailable(why) => Err(StoreError::Unavailable(why.clone())),
        }
    }

    fn age_locked(&self, state: &mut State, now: i64) -> Vec<RemovedGroup> {
        let aged = match state {
            State::Ready(index) => index.any_aged(now, &self.limits),
            State::Unavailable(_) => false,
        };
        if !aged {
            return Vec::new();
        }
        match self.commit_locked(state, now, &[], |_, _, _, _| ()) {
            Ok(((), removed)) => removed,
            Err(_) => Vec::new(),
        }
    }

    fn commit_locked<T>(
        &self,
        state: &mut State,
        now: i64,
        texts: &[(String, String)],
        change: impl FnOnce(&mut Index, i64, &Limits, &mut Vec<String>) -> T,
    ) -> Result<(T, Vec<RemovedGroup>), StoreError> {
        self.ensure_ready(state)?;
        let (mut copy, before) = match &*state {
            State::Ready(index) => (index.clone(), index.signatures()),
            State::Unavailable(why) => return Err(StoreError::Unavailable(why.clone())),
        };
        let mut written: Vec<PathBuf> = Vec::new();
        for (id, text) in texts {
            let Some(path) = self.text_path(id) else {
                self.delete_all(&written);
                return Err(StoreError::SaveFailed(format!("{id} is not a report id")));
            };
            if let Err(error) = state_file::write_atomic(&path, text.as_bytes()) {
                written.push(path);
                self.delete_all(&written);
                return Err(StoreError::SaveFailed(format!("text {id}: {error}")));
            }
            written.push(path);
        }
        let mut evicted: Vec<String> = Vec::new();
        copy.age_out(now, &self.limits, &mut evicted);
        let value = change(&mut copy, now, &self.limits, &mut evicted);
        let removed: Vec<RemovedGroup> = before
            .into_iter()
            .filter(|(signature, _)| copy.group(signature).is_none())
            .map(|(signature, platform)| RemovedGroup { signature, platform })
            .collect();
        if let Err(error) = self.save_index(&copy) {
            self.delete_all(&written);
            return Err(StoreError::SaveFailed(format!("index.json: {error}")));
        }
        *state = State::Ready(copy);
        for id in &evicted {
            if let Some(path) = self.text_path(id) {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok((value, removed))
    }

    fn notify_removed(&self, removed: &[RemovedGroup]) {
        if removed.is_empty() {
            return;
        }
        let hook = self.removed_hook.read().clone();
        if let Some(hook) = hook {
            hook(removed);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Files
    // -----------------------------------------------------------------------------------------

    fn index_path(&self) -> PathBuf {
        self.folder.join("index.json")
    }

    fn texts_dir(&self) -> PathBuf {
        self.folder.join("texts")
    }

    /// `texts/<id>.txt`; None for an id that is not a safe file name.
    pub fn text_path(&self, id: &str) -> Option<PathBuf> {
        is_file_safe_id(id).then(|| self.texts_dir().join(format!("{id}.txt")))
    }

    fn read_text_file(&self, id: &str) -> Option<String> {
        let path = self.text_path(id)?;
        let bytes = std::fs::read(path).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn delete_all(&self, paths: &[PathBuf]) {
        for path in paths {
            let _ = std::fs::remove_file(path);
        }
    }

    fn save_index(&self, index: &Index) -> std::io::Result<()> {
        let text = serde_json::to_string(index).map_err(std::io::Error::other)?;
        state_file::save_atomic(&self.index_path(), &text)?;
        self.saves.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn load(&self) -> State {
        let path = self.index_path();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return State::Ready(Index::empty()),
            Err(error) => return State::Unavailable(format!("index.json could not be read: {error}")),
        };
        let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
        let mut index = match serde_json::from_slice::<Index>(body) {
            Ok(index) => index,
            Err(_) => return self.set_aside(),
        };
        if index.version != INDEX_VERSION {
            return State::Unavailable(format!("index.json has version {}", index.version));
        }
        let now = self.now_ms();
        let aged = index.age_out(now, &self.limits, &mut Vec::new());
        self.sweep(&mut index);
        if aged {
            let _ = self.save_index(&index);
        }
        State::Ready(index)
    }

    /// A parse error: the index and the texts folder are renamed with the time, and the store
    /// starts empty. When the index cannot be renamed the store is unavailable instead.
    fn set_aside(&self) -> State {
        let stamp = self.now_ms();
        let bad_index = self.folder.join(format!("index.json.bad-{stamp}"));
        if let Err(error) = std::fs::rename(self.index_path(), bad_index) {
            return State::Unavailable(format!("index.json could not be set aside: {error}"));
        }
        let texts = self.texts_dir();
        if texts.exists() {
            let _ = std::fs::rename(texts, self.folder.join(format!("texts.bad-{stamp}")));
        }
        State::Ready(Index::empty())
    }

    /// Deletes `*.tmp` files and text files no report row names, and marks rows whose text file
    /// is missing.
    fn sweep(&self, index: &mut Index) {
        let _ = std::fs::remove_file(state_file::tmp_path(&self.index_path()));
        let mut on_disk: HashSet<String> = HashSet::new();
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(self.texts_dir()) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with(".tmp") {
                    let _ = std::fs::remove_file(entry.path());
                } else if let Some(id) = name.strip_suffix(".txt") {
                    on_disk.insert(id.to_string());
                    files.push((id.to_string(), entry.path()));
                }
            }
        }
        let referenced: HashSet<String> = index
            .groups
            .iter()
            .flat_map(|group| group.reports.iter())
            .filter(|row| row.text)
            .map(|row| row.id.clone())
            .collect();
        for (id, path) in files {
            if !referenced.contains(&id) {
                let _ = std::fs::remove_file(path);
            }
        }
        for group in &mut index.groups {
            for row in &mut group.reports {
                if row.text && !on_disk.contains(&row.id) {
                    row.text = false;
                }
            }
        }
    }
}

/// A note taken for reading: its stem and where it is now (`<stem>.taking`).
struct Taken {
    stem: String,
    taking: PathBuf,
}

impl CrashStore {
    /// Reads the waiting server panic notes into the store and adds the repeats the hook
    /// counted to their groups, all in one save. Notes are renamed to `.taking` first, so a
    /// failed save or a panic leaves them to be read again; an unreadable note becomes `.bad`.
    /// `scrub` is called at most once, and only when a note needs it. The start and the stop
    /// keep reading until no note waits; a dashboard read takes one batch. A store that cannot
    /// answer leaves every note where it is.
    pub fn ingest(
        &self,
        panics: &ServerPanics,
        mode: IngestMode,
        scrub: impl FnOnce() -> IngestScrub,
    ) -> Result<IngestReport, StoreError> {
        let _gate = panics.ingest_guard();
        self.read(|_, _| ())?;
        let make = std::cell::Cell::new(Some(scrub));
        let cell: std::cell::OnceCell<IngestScrub> = std::cell::OnceCell::new();
        let lazy = || cell.get_or_init(|| make.take().map(|build| build()).unwrap_or_default());
        let rounds = if mode == IngestMode::Read {
            1
        } else {
            server_panic::MAX_ROUNDS
        };
        let mut total = IngestReport::default();
        for _ in 0..rounds {
            let one = self.ingest_batch(panics, mode, true, &lazy)?;
            let more = one.taken >= server_panic::BATCH_NOTES;
            total.merge(&one);
            if !more {
                break;
            }
        }
        Ok(total)
    }

    /// Adds the counted repeats to their groups without taking any note; the number added.
    pub fn drain(&self, panics: &ServerPanics) -> Result<u64, StoreError> {
        let _gate = panics.ingest_guard();
        self.read(|_, _| ())?;
        let cell: std::cell::OnceCell<IngestScrub> = std::cell::OnceCell::new();
        let lazy = || cell.get_or_init(IngestScrub::default);
        Ok(self.ingest_batch(panics, IngestMode::Read, false, &lazy)?.drained)
    }

    fn ingest_batch<'a>(
        &self,
        panics: &ServerPanics,
        mode: IngestMode,
        take_notes: bool,
        scrub: &dyn Fn() -> &'a IngestScrub,
    ) -> Result<IngestReport, StoreError> {
        let dir = self.pending_dir();
        let table = panics.table();
        let mut report = IngestReport::default();

        let mut taken: Vec<Taken> = Vec::new();
        if take_notes {
            for (stem, path) in server_panic::list_notes(&dir, mode != IngestMode::Read) {
                let taking = dir.join(format!("{stem}.taking"));
                if path != taking && std::fs::rename(&path, &taking).is_err() {
                    continue;
                }
                taken.push(Taken { stem, taking });
            }
        }
        report.taken = taken.len();
        panics.begin_batch(taken.iter().map(|note| note.stem.clone()).collect());

        let restore = |taken: &[Taken]| {
            for note in taken {
                if note.taking.exists() {
                    let _ = std::fs::rename(&note.taking, dir.join(format!("{}.json", note.stem)));
                }
            }
        };

        let mut fresh: Vec<(String, Prepared)> = Vec::new();
        for note in &taken {
            panics.set_current(Some(&note.stem));
            panics.check_seam(&note.stem);
            let parsed = std::fs::read(&note.taking)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Note>(&bytes).ok())
                .filter(|parsed| parsed.schema == NOTE_SCHEMA);
            let Some(parsed) = parsed else {
                server_panic::mark_bad(&dir, &note.stem, &note.taking);
                table.sub_waiting(1);
                report.bad += 1;
                continue;
            };
            let prepared = prepare_note(&note.stem, &parsed, scrub());
            match self.read(|index, _| index.knows_id(&prepared.report.id)) {
                Ok(true) => report.duplicates += 1,
                Ok(false) => fresh.push((note.stem.clone(), prepared)),
                Err(error) => {
                    restore(&taken);
                    panics.end_batch();
                    return Err(error);
                }
            }
        }
        panics.set_current(None);

        let mut candidates: Vec<(u64, String)> = panics.known_snapshot();
        candidates.extend(fresh.iter().map(|(_, note)| (note.hash, note.signature.clone())));
        let has_drain = candidates
            .iter()
            .any(|(hash, _)| table.find(*hash).is_some_and(|slot| table.count_at(slot) > 0));

        let mut swaps: Vec<(usize, u32)> = Vec::new();
        let mut missing: Vec<u64> = Vec::new();
        let mut overflow: u32 = 0;
        if fresh.is_empty() && !has_drain {
            overflow = table.take_overflow();
        } else {
            let texts: Vec<(String, String)> = fresh
                .iter()
                .map(|(_, note)| (note.report.id.clone(), note.report.details.clone()))
                .collect();
            let committed = self.commit(&texts, |index, now, limits, evicted| {
                for (_, note) in &fresh {
                    index.add_report(&note.report, now, limits, evicted);
                }
                for (hash, signature) in &candidates {
                    let Some(slot) = table.find(*hash) else {
                        continue;
                    };
                    match index.group_mut(signature) {
                        Some(group) => {
                            let count = table.take_count(slot);
                            if count > 0 {
                                group.count = group.count.saturating_add(u64::from(count));
                                group.last_seen = now;
                                swaps.push((slot, count));
                            }
                        }
                        None => missing.push(*hash),
                    }
                }
                overflow = table.take_overflow();
            });
            if let Err(error) = committed {
                for (slot, count) in &swaps {
                    table.add_count(*slot, *count);
                }
                table.add_overflow(overflow);
                restore(&taken);
                panics.end_batch();
                return Err(error);
            }
            report.saved = true;
        }

        for note in &taken {
            let _ = std::fs::remove_file(&note.taking);
        }
        let finished = u32::try_from(fresh.len() + report.duplicates).unwrap_or(u32::MAX);
        table.sub_waiting(finished);
        for (_, note) in &fresh {
            panics.learn(note.hash, &note.signature);
            if let Some(slot) = table.find(note.hash) {
                table.set_known(slot, true);
            }
        }
        for hash in missing {
            panics.forget(hash);
        }
        report.stored = fresh.len();
        report.drained = swaps.iter().map(|(_, count)| u64::from(*count)).sum();
        report.overflow = overflow;
        if report.taken > 0 {
            server_panic::prune_bad(&dir);
        }
        report.remaining = server_panic::count_waiting(&dir);
        panics.end_batch();
        Ok(report)
    }
}
