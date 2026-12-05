//! The server's own panics: a hook that leaves a small note on disk without taking a lock, the
//! table that keeps a panic loop from writing thousands of notes, and what turns the notes into
//! reports in the crash store (details text, signature, drain of the counts).
//!
//! The hook runs on the panicking thread, possibly while that thread holds any lock in the
//! process, so everything between the two marker comments below uses atomics and plain file
//! calls only. The notes are read later, on a blocking thread, by `CrashStore::ingest`.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, MutexGuard};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::model::{
    DETAILS_BYTES, DetailsHeading, MESSAGE_UNITS, NewReport, RemovedGroup, SYSTEM_UNITS, TITLE_UNITS,
    TOP_LINE_UNITS, VERSION_CHARS, clean_token, cut_at_word, cut_bytes, cut_units, single_line,
};
use super::needles::{scrub_server_tail, scrub_server_text};
use super::signature::{normalize_panic_file, server_panic_signature};
use super::store::CrashStore;
use crate::logging::{LogFile, TAIL_BYTES};
use crate::workers::WorkerSupervisor;

/// How many different panic locations are tracked at once.
pub const SLOT_COUNT: usize = 64;
/// How many notes one run of the process writes.
pub const NOTES_PER_RUN: u32 = 20;
/// How many notes may wait to be read at once.
pub const WAITING_LIMIT: u32 = 50;
/// How many notes one ingest reads.
pub const BATCH_NOTES: usize = 50;
/// How much of a panic message a note keeps.
pub const MESSAGE_CAP_UNITS: usize = 4_000;
/// How many unreadable notes are kept for a look.
pub const BAD_KEPT: usize = 10;
/// The `schema` of a note this build reads.
pub const NOTE_SCHEMA: u32 = 1;
/// The worker that reads the last notes and counts while the server stops.
pub const STOP_WORKER: &str = "CrashReportsStop";
/// The thread name of a thread nothing named.
pub const UNNAMED: &str = "unnamed";
/// The line a server panic's detail and the for-issue log text carry: the panic message is the
/// server's own text, scrubbed only of the names the server knows.
pub const FOR_ISSUE_NOTICE: &str = "Song, artist, album or playlist names in these lines can stay.";

const SLOT_MASK: u64 = (SLOT_COUNT as u64) - 1;
/// The most batches the start and the stop read before they leave the rest for later.
pub const MAX_ROUNDS: usize = 20;

thread_local! {
    static THREAD_NAME: Cell<&'static str> = const { Cell::new(UNNAMED) };
}

/// Names the calling thread for panic notes. The name is kept in a thread-local of its own
/// because the hook must not ask `std::thread` for the current thread (that allocates).
pub fn set_thread_name(name: &'static str) {
    let _ = THREAD_NAME.try_with(|cell| cell.set(name));
}

/// The name [`set_thread_name`] gave this thread, or [`UNNAMED`] (also while the thread's
/// locals are being destroyed).
pub fn thread_name() -> &'static str {
    THREAD_NAME.try_with(Cell::get).unwrap_or(UNNAMED)
}

fn fnv_step(hash: u64, byte: u8) -> u64 {
    (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
}

/// FNV-1a 64 over the file, the line and the column; never 0 (0 marks a free slot).
pub fn location_hash(file: &str, line: u32, column: u32) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in file.bytes() {
        hash = fnv_step(hash, byte);
    }
    hash = fnv_step(hash, b':');
    for byte in line.to_le_bytes() {
        hash = fnv_step(hash, byte);
    }
    hash = fnv_step(hash, b':');
    for byte in column.to_le_bytes() {
        hash = fnv_step(hash, byte);
    }
    if hash == 0 { 1 } else { hash }
}

/// What the hook does with one panic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotDecision {
    /// First panic at this location (or the first since its slot was freed): write a note.
    Note { slot: usize },
    /// A repeat: only the count in the slot grew.
    Counted { slot: usize },
    /// Every slot is used by another location: only the overflow count grew.
    Overflow,
}

/// Sixty-four locations, each a hash, a count of repeats and a flag that its group is in the
/// store. Everything is an atomic, so the hook never waits.
pub struct SlotTable {
    hashes: [AtomicU64; SLOT_COUNT],
    counts: [AtomicU32; SLOT_COUNT],
    known: [AtomicBool; SLOT_COUNT],
    overflow: AtomicU32,
    notes: AtomicU32,
    waiting: AtomicU32,
    note_cap: u32,
    waiting_cap: u32,
}

impl Default for SlotTable {
    fn default() -> Self {
        SlotTable::new()
    }
}

impl SlotTable {
    pub const fn new() -> SlotTable {
        SlotTable::with_caps(NOTES_PER_RUN, WAITING_LIMIT)
    }

    pub const fn with_caps(note_cap: u32, waiting_cap: u32) -> SlotTable {
        SlotTable {
            hashes: [const { AtomicU64::new(0) }; SLOT_COUNT],
            counts: [const { AtomicU32::new(0) }; SLOT_COUNT],
            known: [const { AtomicBool::new(false) }; SLOT_COUNT],
            overflow: AtomicU32::new(0),
            notes: AtomicU32::new(0),
            waiting: AtomicU32::new(0),
            note_cap,
            waiting_cap,
        }
    }

    fn slot(&self, index: usize) -> Option<(&AtomicU64, &AtomicU32, &AtomicBool)> {
        Some((
            self.hashes.get(index)?,
            self.counts.get(index)?,
            self.known.get(index)?,
        ))
    }

    fn start_of(hash: u64) -> usize {
        usize::try_from(hash & SLOT_MASK).unwrap_or(0)
    }

    /// Whether a note may be written now: fewer than the cap waiting and written this run.
    fn reserve_note(&self) -> bool {
        let waiting = self.waiting.try_update(Ordering::AcqRel, Ordering::Acquire, |w| {
            (w < self.waiting_cap).then_some(w + 1)
        });
        if waiting.is_err() {
            return false;
        }
        let notes = self.notes.try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < self.note_cap).then_some(n + 1)
        });
        if notes.is_err() {
            self.sub_waiting(1);
            return false;
        }
        true
    }

    /// Gives back a reserved note whose file could not be written.
    pub fn undo_note(&self) {
        let _ = self
            .notes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| Some(n.saturating_sub(1)));
        self.sub_waiting(1);
    }

    /// Decides what one panic at `hash` (never 0) does. An existing slot is found first, so a
    /// slot freed in the middle of a probe run never gives a location a second slot; only then
    /// is the first free slot claimed. The thread that claims a slot writes the note and is not
    /// counted; every other thread at the location adds one to the count.
    pub fn decide(&self, hash: u64) -> SlotDecision {
        let start = SlotTable::start_of(hash);
        for step in 0..SLOT_COUNT {
            let index = start.wrapping_add(step) % SLOT_COUNT;
            if let Some((slot_hash, count, _)) = self.slot(index)
                && slot_hash.load(Ordering::Acquire) == hash
            {
                count.fetch_add(1, Ordering::AcqRel);
                return SlotDecision::Counted { slot: index };
            }
        }
        for step in 0..SLOT_COUNT {
            let index = start.wrapping_add(step) % SLOT_COUNT;
            let Some((slot_hash, count, _)) = self.slot(index) else {
                continue;
            };
            match slot_hash.compare_exchange(0, hash, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    if self.reserve_note() {
                        return SlotDecision::Note { slot: index };
                    }
                    count.fetch_add(1, Ordering::AcqRel);
                    return SlotDecision::Counted { slot: index };
                }
                Err(current) if current == hash => {
                    count.fetch_add(1, Ordering::AcqRel);
                    return SlotDecision::Counted { slot: index };
                }
                Err(_) => {}
            }
        }
        self.overflow.fetch_add(1, Ordering::AcqRel);
        SlotDecision::Overflow
    }

    /// The slot holding `hash`.
    pub fn find(&self, hash: u64) -> Option<usize> {
        let start = SlotTable::start_of(hash);
        (0..SLOT_COUNT)
            .map(|step| start.wrapping_add(step) % SLOT_COUNT)
            .find(|index| {
                self.slot(*index)
                    .is_some_and(|(slot_hash, _, _)| slot_hash.load(Ordering::Acquire) == hash)
            })
    }

    /// Takes the repeats counted in a slot, leaving 0.
    pub fn take_count(&self, slot: usize) -> u32 {
        self.slot(slot)
            .map_or(0, |(_, count, _)| count.swap(0, Ordering::AcqRel))
    }

    pub fn add_count(&self, slot: usize, extra: u32) {
        if let Some((_, count, _)) = self.slot(slot) {
            count.fetch_add(extra, Ordering::AcqRel);
        }
    }

    pub fn count_at(&self, slot: usize) -> u32 {
        self.slot(slot)
            .map_or(0, |(_, count, _)| count.load(Ordering::Acquire))
    }

    pub fn set_known(&self, slot: usize, known: bool) {
        if let Some((_, _, flag)) = self.slot(slot) {
            flag.store(known, Ordering::Release);
        }
    }

    pub fn is_known(&self, slot: usize) -> bool {
        self.slot(slot)
            .is_some_and(|(_, _, flag)| flag.load(Ordering::Acquire))
    }

    /// Frees a slot (its group left the store): the flag and the count go first, the hash last,
    /// so a new location claims a clean slot.
    pub fn release_index(&self, slot: usize) {
        if let Some((hash, count, known)) = self.slot(slot) {
            known.store(false, Ordering::Release);
            count.store(0, Ordering::Release);
            hash.store(0, Ordering::Release);
        }
    }

    /// Frees the slot holding `hash`; false when no slot does.
    pub fn release_hash(&self, hash: u64) -> bool {
        match self.find(hash) {
            Some(slot) => {
                self.release_index(slot);
                true
            }
            None => false,
        }
    }

    pub fn take_overflow(&self) -> u32 {
        self.overflow.swap(0, Ordering::AcqRel)
    }

    pub fn add_overflow(&self, extra: u32) {
        self.overflow.fetch_add(extra, Ordering::AcqRel);
    }

    pub fn waiting(&self) -> u32 {
        self.waiting.load(Ordering::Acquire)
    }

    pub fn set_waiting(&self, count: u32) {
        self.waiting.store(count, Ordering::Release);
    }

    pub fn add_waiting(&self, extra: u32) {
        self.waiting.fetch_add(extra, Ordering::AcqRel);
    }

    pub fn sub_waiting(&self, less: u32) {
        let _ = self.waiting.try_update(Ordering::AcqRel, Ordering::Acquire, |w| {
            Some(w.saturating_sub(less))
        });
    }
}

static GLOBAL: OnceLock<Arc<SlotTable>> = OnceLock::new();

/// The process's one table: the hook writes it, `AppState::build` hands it to `ServerPanics`.
pub fn global_table() -> Arc<SlotTable> {
    Arc::clone(GLOBAL.get_or_init(|| Arc::new(SlotTable::new())))
}

/// What a panic leaves on disk (`pending/<name>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Note {
    pub schema: u32,
    pub thread: String,
    pub file: String,
    pub line: u32,
    pub column: u32,
    pub message: String,
    pub tail: String,
    pub version: String,
    pub started_ms: i64,
    pub panicked_ms: i64,
}

impl Note {
    pub fn location_hash(&self) -> u64 {
        location_hash(&self.file, self.line, self.column)
    }
}

static NOTE_COUNTER: AtomicU64 = AtomicU64::new(0);

// ---- hook path: no locks ----
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| i64::try_from(since.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn note_name(ms: i64) -> String {
    let counter = NOTE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{ms:013}-{}-{counter}", std::process::id())
}

/// Writes `<name>.part`, then renames it to `<name>.json`, so a reader never sees half a note.
/// Never locks and never panics: every error is dropped and answered with `false`. A missing
/// folder is made once and the write tried again.
pub fn write_note(dir: &Path, name: &str, note: &Note) -> bool {
    let Ok(bytes) = serde_json::to_vec(note) else {
        return false;
    };
    let part = dir.join(format!("{name}.part"));
    let done = dir.join(format!("{name}.json"));
    let open = |path: &Path| fs::OpenOptions::new().write(true).create_new(true).open(path);
    let mut opened = open(&part);
    if matches!(&opened, Err(error) if error.kind() == std::io::ErrorKind::NotFound) {
        let _ = fs::create_dir_all(dir);
        opened = open(&part);
    }
    let Ok(mut file) = opened else {
        return false;
    };
    if file.write_all(&bytes).is_err() {
        drop(file);
        let _ = fs::remove_file(&part);
        return false;
    }
    drop(file);
    if fs::rename(&part, &done).is_err() {
        let _ = fs::remove_file(&part);
        return false;
    }
    true
}

/// What the hook does for one panic, without the hook: decides in the table, writes the note
/// when this panic is the first at its location, and counts it when the note cannot be written.
#[allow(clippy::too_many_arguments)]
pub fn record_panic(
    table: &SlotTable,
    pending: &Path,
    log: &LogFile,
    started_ms: i64,
    thread: &str,
    file: &str,
    line: u32,
    column: u32,
    message: &str,
) -> SlotDecision {
    let decision = table.decide(location_hash(file, line, column));
    let SlotDecision::Note { slot } = decision else {
        return decision;
    };
    let panicked_ms = now_ms();
    let note = Note {
        schema: NOTE_SCHEMA,
        thread: thread.to_string(),
        file: file.to_string(),
        line,
        column,
        message: cut_units(message, MESSAGE_CAP_UNITS),
        tail: log.tail_text(TAIL_BYTES),
        version: octo_core::VERSION.to_string(),
        started_ms,
        panicked_ms,
    };
    if write_note(pending, &note_name(panicked_ms), &note) {
        decision
    } else {
        table.undo_note();
        table.add_count(slot, 1);
        SlotDecision::Counted { slot }
    }
}

struct Hook {
    pending: PathBuf,
    log: LogFile,
    table: Arc<SlotTable>,
    started_ms: i64,
    previous: Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>,
}

static HOOK: OnceLock<Hook> = OnceLock::new();

fn payload_text(info: &std::panic::PanicHookInfo<'_>) -> String {
    let payload = info.payload();
    if let Some(text) = payload.downcast_ref::<&str>() {
        return (*text).to_string();
    }
    payload.downcast_ref::<String>().cloned().unwrap_or_default()
}

fn on_panic(info: &std::panic::PanicHookInfo<'_>) {
    let Some(hook) = HOOK.get() else {
        return;
    };
    (hook.previous)(info);
    let (file, line, column) = match info.location() {
        Some(place) => (place.file(), place.line(), place.column()),
        None => ("unknown", 0, 0),
    };
    let _ = record_panic(
        &hook.table,
        &hook.pending,
        &hook.log,
        hook.started_ms,
        thread_name(),
        file,
        line,
        column,
        &payload_text(info),
    );
}
// ---- end of hook path ----

/// Makes the folder, adopts every note a dead process left half-renamed (`.part` becomes
/// `.json`), and seeds the waiting total with the notes there. False when the folder could not
/// be made (a write retries once later).
pub fn start_pending(dir: &Path, table: &SlotTable) -> bool {
    let made = fs::create_dir_all(dir).is_ok();
    let mut waiting: u32 = 0;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            match path.extension().and_then(|extension| extension.to_str()) {
                Some("part") => {
                    if fs::rename(&path, path.with_extension("json")).is_ok() {
                        waiting += 1;
                    }
                }
                Some("json" | "taking") => waiting += 1,
                _ => {}
            }
        }
    }
    table.set_waiting(waiting);
    made
}

/// `<settings folder>/crash-reports/pending`, where the store keeps it.
pub fn pending_dir_in(settings_path: &Path) -> PathBuf {
    settings_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
        .join("crash-reports")
        .join("pending")
}

/// Installs the panic hook once: the folder first, then the adopted notes, then the hook, which
/// calls whatever hook was set before it and then leaves a note. False when already installed.
pub fn install_panic_hook(pending_dir: PathBuf, log: LogFile) -> bool {
    if HOOK.get().is_some() {
        return false;
    }
    let table = global_table();
    start_pending(&pending_dir, &table);
    let hook = Hook {
        pending: pending_dir,
        log,
        table,
        started_ms: now_ms(),
        previous: std::panic::take_hook(),
    };
    match HOOK.set(hook) {
        Ok(()) => {
            std::panic::set_hook(Box::new(on_panic));
            true
        }
        Err(refused) => {
            std::panic::set_hook(refused.previous);
            false
        }
    }
}

/// The notes waiting in `dir` (`*.json`, and `*.taking` when `include_taking`), oldest name
/// first, at most [`BATCH_NOTES`], as (stem, path).
pub fn list_notes(dir: &Path, include_taking: bool) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let stem = match name.strip_suffix(".json") {
            Some(stem) => Some(stem),
            None if include_taking => name.strip_suffix(".taking"),
            None => None,
        };
        if let Some(stem) = stem {
            found.push((stem.to_string(), entry.path()));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.truncate(BATCH_NOTES);
    found
}

/// How many notes wait in `dir`.
pub fn count_waiting(dir: &Path) -> usize {
    fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
            .count()
    })
}

/// Keeps the newest [`BAD_KEPT`] `.bad` notes in `dir`.
pub fn prune_bad(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut bad: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".bad"))
        .collect();
    bad.sort();
    let extra = bad.len().saturating_sub(BAD_KEPT);
    for name in bad.into_iter().take(extra) {
        let _ = fs::remove_file(dir.join(name));
    }
}

/// Sets a note aside as `<stem>.bad` (deleted when it cannot be renamed).
pub fn mark_bad(dir: &Path, stem: &str, from: &Path) {
    if fs::rename(from, dir.join(format!("{stem}.bad"))).is_err() {
        let _ = fs::remove_file(from);
    }
}

/// The words for the one log line a drain writes when panics were counted with no slot to hold
/// them.
pub fn overflow_words(count: u32) -> String {
    format!(
        "{count} server panics were counted but could not be listed, because every panic slot was in use."
    )
}

/// Which read of the notes this is. A read from the dashboard takes the waiting notes; the
/// start also takes notes an earlier run left half-read (`.taking`) and keeps going until none
/// wait; the stop does the same while the server shuts down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestMode {
    Read,
    Startup,
    Stop,
}

/// What the report text is scrubbed for: the server's folders and the names it knows.
#[derive(Debug, Clone, Default)]
pub struct IngestScrub {
    pub folders: Vec<String>,
    pub needles: Vec<String>,
}

/// What one ingest did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestReport {
    pub taken: usize,
    pub stored: usize,
    pub duplicates: usize,
    pub bad: usize,
    pub drained: u64,
    pub overflow: u32,
    pub remaining: usize,
    pub saved: bool,
}

impl IngestReport {
    pub fn merge(&mut self, other: &IngestReport) {
        self.taken += other.taken;
        self.stored += other.stored;
        self.duplicates += other.duplicates;
        self.bad += other.bad;
        self.drained += other.drained;
        self.overflow += other.overflow;
        self.remaining = other.remaining;
        self.saved |= other.saved;
    }
}

/// A note made into a report, with the signature and the slot hash it belongs to.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub report: NewReport,
    pub signature: String,
    pub hash: u64,
}

/// How long the server had been up, in words: `25 d 3 h`, `3 h 5 min`, `1 min`, `42 s`.
pub fn uptime_words(ms: i64) -> String {
    let seconds = ms.max(0) / 1_000;
    if seconds < 60 {
        return format!("{seconds} s");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes} min");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours} h {} min", minutes % 60);
    }
    format!("{} d {} h", hours / 24, hours % 24)
}

fn details_text(note: &Note, file: &str, scrub: &IngestScrub) -> String {
    let mut head = format!(
        "{}\nOcto {}\nUp for {}\n\n{}\nthread '{}' panicked at {}:{}:{}",
        DetailsHeading::Server.line(),
        note.version,
        uptime_words(note.panicked_ms - note.started_ms),
        DetailsHeading::Panic.line(),
        note.thread,
        file,
        note.line,
        note.column,
    );
    for line in note.message.lines().filter(|line| !line.trim().is_empty()) {
        head.push('\n');
        head.push_str(line);
    }
    let mut text = scrub_server_text(&head, &scrub.folders, &scrub.needles, None);
    text.push('\n');
    text.push_str(FOR_ISSUE_NOTICE);
    let tail = scrub_server_tail(&note.tail, &scrub.folders, &scrub.needles, None);
    if !tail.trim().is_empty() {
        text.push_str("\n\n");
        text.push_str(DetailsHeading::ServerLog.line());
        text.push('\n');
        text.push_str(tail.trim_end());
    }
    cut_bytes(&text, DETAILS_BYTES)
}

/// A note as the report the store takes: platform `server`, kind `panic`, no person (so it adds
/// no one to the names the scrub looks for), its id made from the note's file name so reading
/// the same note twice stores it once, the signature from the raw file and message, and a
/// details text that holds only the three headings the dashboard's table knows.
pub fn prepare_note(name: &str, note: &Note, scrub: &IngestScrub) -> Prepared {
    let file = normalize_panic_file(&note.file);
    let place = file.rsplit('/').next().unwrap_or("").to_string();
    let version = clean_token(&note.version, true, VERSION_CHARS);
    let message = cut_at_word(
        &single_line(&scrub_server_text(
            &note.message,
            &scrub.folders,
            &scrub.needles,
            None,
        )),
        MESSAGE_UNITS,
    );
    let top = scrub_server_text(
        &format!(
            "thread '{}' panicked at {}:{}:{}",
            note.thread, file, note.line, note.column
        ),
        &scrub.folders,
        &scrub.needles,
        None,
    );
    let happened_at = chrono::DateTime::from_timestamp_millis(note.panicked_ms)
        .map(|at| at.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default();
    let signature = server_panic_signature(&note.file, &note.message);
    let report = NewReport {
        id: Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes())
            .hyphenated()
            .to_string(),
        platform: "server".to_string(),
        os: None,
        app_version: version.clone(),
        build: String::new(),
        system: cut_units(&format!("Linux {}", std::env::consts::ARCH), SYSTEM_UNITS),
        kind: "panic".to_string(),
        happened_at,
        signature: signature.clone(),
        title: cut_at_word(&format!("Server {version}: panic in {place}"), TITLE_UNITS),
        problem: "panic".to_string(),
        place,
        message: (!message.is_empty()).then_some(message),
        top: vec![cut_units(&single_line(&top), TOP_LINE_UNITS)],
        details: details_text(note, &file, scrub),
        user: String::new(),
    };
    Prepared {
        report,
        signature,
        hash: note.location_hash(),
    }
}

#[derive(Default)]
struct Batch {
    names: Vec<String>,
    current: Option<String>,
}

/// The server's panic bookkeeping that lives beside the store: the slot table, which hash
/// belongs to which signature, and the notes of the read in progress.
pub struct ServerPanics {
    table: Arc<SlotTable>,
    known: Mutex<HashMap<u64, String>>,
    ingest_lock: Mutex<()>,
    batch: Mutex<Batch>,
    #[cfg(test)]
    panic_on: Mutex<Option<String>>,
}

impl ServerPanics {
    pub fn new(table: Arc<SlotTable>) -> ServerPanics {
        ServerPanics {
            table,
            known: Mutex::new(HashMap::new()),
            ingest_lock: Mutex::new(()),
            batch: Mutex::new(Batch::default()),
            #[cfg(test)]
            panic_on: Mutex::new(None),
        }
    }

    pub fn table(&self) -> &Arc<SlotTable> {
        &self.table
    }

    /// One ingest at a time.
    pub fn ingest_guard(&self) -> MutexGuard<'_, ()> {
        self.ingest_lock.lock()
    }

    /// Remembers that the group `signature` is in the store for the location `hash`.
    pub fn learn(&self, hash: u64, signature: &str) {
        self.known.lock().insert(hash, signature.to_string());
    }

    pub fn forget(&self, hash: u64) {
        self.known.lock().remove(&hash);
        self.table.release_hash(hash);
    }

    pub fn known_snapshot(&self) -> Vec<(u64, String)> {
        self.known
            .lock()
            .iter()
            .map(|(hash, signature)| (*hash, signature.clone()))
            .collect()
    }

    /// The store's removed hook: a server group that left the store frees its slots, so the
    /// next panic there is listed again with a new note.
    pub fn release_removed(&self, removed: &[RemovedGroup]) {
        let mut known = self.known.lock();
        for group in removed.iter().filter(|group| group.platform == "server") {
            let hashes: Vec<u64> = known
                .iter()
                .filter(|(_, signature)| **signature == group.signature)
                .map(|(hash, _)| *hash)
                .collect();
            for hash in hashes {
                known.remove(&hash);
                self.table.release_hash(hash);
            }
        }
    }

    pub fn begin_batch(&self, names: Vec<String>) {
        *self.batch.lock() = Batch { names, current: None };
    }

    pub fn set_current(&self, stem: Option<&str>) {
        self.batch.lock().current = stem.map(str::to_string);
    }

    pub fn end_batch(&self) {
        *self.batch.lock() = Batch::default();
    }

    /// After a read stopped by a panic: the note being processed becomes `.bad`, the others go
    /// back to `.json`. When the panic was outside any one note, the whole batch becomes `.bad`
    /// so it cannot stop the next read the same way.
    pub fn recover_after_panic(&self, pending: &Path) {
        let batch = std::mem::take(&mut *self.batch.lock());
        let mut bad: u32 = 0;
        for stem in &batch.names {
            let taking = pending.join(format!("{stem}.taking"));
            if !taking.exists() {
                continue;
            }
            let goes_bad = batch.current.as_deref().is_none_or(|current| current == stem);
            let extension = if goes_bad { "bad" } else { "json" };
            if fs::rename(&taking, pending.join(format!("{stem}.{extension}"))).is_ok() && goes_bad {
                bad += 1;
            }
        }
        self.table.sub_waiting(bad);
        prune_bad(pending);
    }

    /// Reads the last notes and counts into the store (what the stop worker does).
    pub fn ingest_on_stop(
        &self,
        store: &CrashStore,
        scrub: impl FnOnce() -> IngestScrub,
    ) -> Result<IngestReport, super::store::StoreError> {
        store.ingest(self, IngestMode::Stop, scrub)
    }

    /// A test makes the read of one named note panic.
    #[cfg(test)]
    pub fn set_panic_on(&self, stem: Option<&str>) {
        *self.panic_on.lock() = stem.map(str::to_string);
    }

    #[cfg(test)]
    #[allow(clippy::panic)]
    pub fn check_seam(&self, stem: &str) {
        if self.panic_on.lock().as_deref() == Some(stem) {
            std::panic::panic_any(format!("a test stopped the read at {stem}"));
        }
    }

    #[cfg(not(test))]
    pub fn check_seam(&self, _stem: &str) {}
}

/// Registers the worker that waits for the stop and then runs `run` once. The supervisor
/// cancels the token when the server stops, so the work happens while the runtime is still up.
pub fn register_stop_worker<F, Fut>(workers: &WorkerSupervisor, run: F)
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let run = Arc::new(run);
    workers.register(STOP_WORKER, move |token| {
        let run = Arc::clone(&run);
        async move {
            token.cancelled().await;
            run().await;
            Ok(())
        }
    });
}
