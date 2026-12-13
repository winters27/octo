//! Every song's transition profile from octo-sonic: one small file per song under
//! `transition-profiles/`, and an index (`transition-profiles.json`) of which song has one,
//! of which file stamp, analysis version and revision. The index is written at most once a
//! minute, like `sonic-features.json`, and every few songs read again for a newer revision; a
//! profile's own file is written as it comes.
//!
//! Library songs are kept by their Navidrome id, songs from outside the library by their
//! acquisition key (`provider:id`) with the path of their file.
//!
//! A revision is a pass of the analysis within one version: players read every revision of a
//! version alike, so a profile of a lower revision is served until its song is read again.
//!
//! Each entry also keeps the song's tempo (`Bpm`, rounded) when its profile's whole-song tempo
//! is trusted, when that tempo last changed (`BpmAt`) and whether it was read (`TempoRead`):
//! every save reads it, and one paced pass reads the profiles saved before entries kept it. The
//! three are written only when set, so an older build still reads the index.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use indexmap::IndexMap;
use octo_core::json::datetime;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
#[allow(clippy::disallowed_types, reason = "a worker's own round or resume signal")]
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::services::common::acquisition_tracker::key_of;
use crate::services::state_file::{self, null_as_default};

/// The revision of a profile that does not say, and of an index no pass has completed.
pub const FIRST_REVISION: i32 = 1;

fn first_revision() -> i32 {
    FIRST_REVISION
}

/// One song's profile, as the index knows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct TransitionEntry {
    /// What the song's file was when it was read, so a changed file is read again.
    #[serde(deserialize_with = "null_as_default")]
    pub stamp: String,
    /// The analysis version the profile comes from.
    pub version: i32,
    /// The revision of that version the profile comes from.
    #[serde(default = "first_revision")]
    pub revision: i32,
    /// For a song from outside the library: its file.
    pub path: Option<String>,
    /// The last reading of it for its profile alone that failed: a song from outside the
    /// library, or a library song read again for a newer revision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed: Option<TransitionFailure>,
    /// The song's tempo, rounded to a whole beat a minute, when its profile's tempo is trusted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bpm: Option<u16>,
    /// When `bpm` last appeared, changed or went.
    #[serde(with = "datetime::utc_option", skip_serializing_if = "Option::is_none")]
    pub bpm_at: Option<DateTime<Utc>>,
    /// Whether the tempo was read from the profile: by its save, or by the one pass over the
    /// profiles saved before entries kept it.
    #[serde(skip_serializing_if = "is_false")]
    pub tempo_read: bool,
}

impl Default for TransitionEntry {
    fn default() -> Self {
        TransitionEntry {
            stamp: String::new(),
            version: 0,
            revision: FIRST_REVISION,
            path: None,
            failed: None,
            bpm: None,
            bpm_at: None,
            tempo_read: false,
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// A reading of a song for its profile alone that failed: its file then, the revision it was
/// read for, and when.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct TransitionFailure {
    #[serde(deserialize_with = "null_as_default")]
    pub stamp: String,
    pub revision: i32,
    #[serde(with = "datetime::utc")]
    pub at_utc: DateTime<Utc>,
}

impl Default for TransitionFailure {
    fn default() -> Self {
        TransitionFailure {
            stamp: String::new(),
            revision: 0,
            at_utc: datetime::min_value(),
        }
    }
}

/// The index file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct TransitionIndex {
    /// The analysis version octo-sonic writes, as it last said; 0 before it has.
    pub version: i32,
    /// The revision octo-sonic said when the last complete pass over the songs began, so every
    /// song it read is at least at it; [`FIRST_REVISION`] until then.
    #[serde(default = "first_revision")]
    pub revision: i32,
    #[serde(deserialize_with = "null_as_default")]
    pub songs: IndexMap<String, TransitionEntry>,
}

impl Default for TransitionIndex {
    fn default() -> Self {
        TransitionIndex {
            version: 0,
            revision: FIRST_REVISION,
            songs: IndexMap::new(),
        }
    }
}

/// How far a re-reading of profiles has come: of the `total` profiles of the version served
/// that are read again or still can be, `done` are at the revision octo-sonic writes now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RevisionProgress {
    pub done: usize,
    pub total: usize,
}

/// What there is for a song.
#[derive(Debug, Clone, PartialEq)]
pub enum TransitionLookup {
    /// The profile, as octo-sonic wrote it.
    Ready(Value),
    /// None yet, or only one from an older analysis.
    NotReady,
}

/// What the next play of a song found online serves, as the row that shows it decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextPlay<'a> {
    /// A file Octo holds: its path, and its size when that is known.
    File { path: &'a str, size: Option<u64> },
    /// The video, or the FLAC stand-in made from it: the copy fetched ahead that was judged to
    /// be that video, when there is one.
    Video { judged_copy: Option<&'a str> },
    /// Anything else: the lossless file a wait serves, or nothing known.
    Other,
}

/// The tempo a song found online's row carries: the one measured from the copy its next play
/// serves, with when it last changed. `id` is the row's id; `provider` and `external` name the
/// song.
pub trait RowBpm: Send + Sync {
    fn bpm(
        &self,
        id: &str,
        provider: &str,
        external: &str,
        next: NextPlay<'_>,
    ) -> Option<(u16, DateTime<Utc>)>;
}

impl RowBpm for TransitionStore {
    fn bpm(
        &self,
        id: &str,
        provider: &str,
        external: &str,
        next: NextPlay<'_>,
    ) -> Option<(u16, DateTime<Utc>)> {
        self.outside_bpm(id, provider, external, next)
    }
}

/// Told the ids of the rows whose tempo changed, once the store's locks are let go.
pub type IdStamper = Arc<dyn Fn(&[String]) + Send + Sync>;

/// Whether the pass over older profiles may read now.
pub type BackfillOn = Arc<dyn Fn() -> bool + Send + Sync>;

/// How the pass over the profiles saved before tempos were kept goes: it starts `start` after
/// Octo does and reads `batch` profiles at a time with `pause` between batches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackfillPace {
    pub start: Duration,
    pub batch: usize,
    pub pause: Duration,
}

impl Default for BackfillPace {
    fn default() -> Self {
        BackfillPace {
            start: Duration::from_secs(180),
            batch: 25,
            pause: Duration::from_secs(1),
        }
    }
}

#[cfg(test)]
impl BackfillPace {
    /// No waits, `batch` profiles at a time.
    pub(crate) fn immediate(batch: usize) -> BackfillPace {
        BackfillPace {
            start: Duration::ZERO,
            batch,
            pause: Duration::ZERO,
        }
    }
}

/// Why a pass over older profiles ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackfillEnd {
    /// Every profile listed was read.
    #[default]
    Done,
    /// Profiles are not read now; the rest waits.
    Off,
    /// Octo is stopping.
    Stopping,
}

/// What a pass over older profiles came to: profiles read, tempos that changed, and why it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BackfillOutcome {
    pub read: usize,
    pub changed: usize,
    pub end: BackfillEnd,
}

/// Song keys the reverse index keeps ids for; when full, the oldest eighth is forgotten.
const KEYS_NOTED: usize = 65_536;
/// Ids kept for one key, the newest.
const IDS_PER_KEY: usize = 16;

/// The whole song's tempo of a profile, rounded, when octo-sonic trusts it: the top-level
/// `tempo.bpm` while `tempo.trusted` is true, at least 1. None for a tempo that is not a number,
/// not above 0, or past what a `u16` holds.
pub fn profile_bpm(profile: &Value) -> Option<u16> {
    let tempo = profile.get("tempo")?;
    if tempo.get("trusted").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let bpm = tempo.get("bpm").and_then(Value::as_f64)?;
    if !bpm.is_finite() || bpm <= 0.0 {
        return None;
    }
    let rounded = bpm.round();
    (rounded <= f64::from(u16::MAX)).then(|| (rounded as u16).max(1))
}

/// The two keys a song found online is kept under: `provider:id`, and the same with `:flac`
/// for a request that wanted only a real FLAC copy.
pub fn outside_keys(provider: &str, external_id: &str) -> [String; 2] {
    let plain = key_of(provider, external_id);
    let flac = format!("{plain}:flac");
    [plain, flac]
}

/// Sets an entry's tempo, moving `bpm_at` and the count of entries with one when it changes.
/// True when it changed.
fn set_bpm(
    entry: &mut TransitionEntry,
    bpm: Option<u16>,
    now: DateTime<Utc>,
    with_bpm: &AtomicUsize,
) -> bool {
    if entry.bpm == bpm {
        return false;
    }
    match (entry.bpm.is_some(), bpm.is_some()) {
        (false, true) => {
            with_bpm.fetch_add(1, Ordering::SeqCst);
        }
        (true, false) => {
            with_bpm.fetch_sub(1, Ordering::SeqCst);
        }
        _ => {}
    }
    entry.bpm = bpm;
    entry.bpm_at = Some(now);
    true
}

/// Whether an entry's profile was read from the copy the next play serves.
fn read_from_served(entry: &TransitionEntry, next: NextPlay<'_>) -> bool {
    let Some(read_from) = entry.path.as_deref() else {
        return false;
    };
    match next {
        NextPlay::File { path, size } => {
            read_from == path
                && size.is_none_or(|size| stamp_length(&entry.stamp).is_none_or(|length| length == size))
        }
        NextPlay::Video { judged_copy } => judged_copy == Some(read_from),
        NextPlay::Other => false,
    }
}

/// The file length a profile's stamp (`length:ticks`) names.
fn stamp_length(stamp: &str) -> Option<u64> {
    stamp.split_once(':')?.0.parse().ok()
}

/// An entry as the pass over older profiles listed it, so a mark lands only on the entry it read.
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    stamp: String,
    version: i32,
    revision: i32,
    path: Option<String>,
}

impl Seen {
    fn of(entry: &TransitionEntry) -> Seen {
        Seen {
            stamp: entry.stamp.clone(),
            version: entry.version,
            revision: entry.revision,
            path: entry.path.clone(),
        }
    }
}

// The index of a whole library is a few megabytes; once a minute is plenty.
const FLUSH_EVERY: TimeDelta = TimeDelta::minutes(1);

/// Songs read again for a newer revision that may wait in memory before the index is saved,
/// in an index of up to [`SONGS_PER_REREAD`] times as many songs.
const REREADS_PER_SAVE: usize = 5;
/// A save rewrites the whole index, some 100 bytes a song: in a larger index one song read
/// again per this many songs may wait, so a song read again costs at most some 400 KB of
/// writing, and the minute's save bounds the loss in time.
const SONGS_PER_REREAD: usize = 4000;

/// How many songs read again may wait before an index of `songs` songs is saved: as many as a
/// crash would lose, and then read once more.
fn rereads_per_save(songs: usize) -> usize {
    (songs / SONGS_PER_REREAD).max(REREADS_PER_SAVE)
}

struct Inner {
    index: TransitionIndex,
    dirty: bool,
    last_flush: DateTime<Utc>,
    /// Songs read again for a newer revision since the index was last saved.
    rereads: usize,
}

pub struct TransitionStore {
    dir: PathBuf,
    index_path: PathBuf,
    inner: Mutex<Inner>,
    /// Held from the snapshot to the file move, so an older snapshot never lands last.
    file_lock: Mutex<()>,
    /// How many entries have a tempo, changed under `inner`'s lock.
    with_bpm: AtomicUsize,
    /// The ids of the rows that read each outside key's tempo, oldest key first. Its lock is
    /// never held with `inner`'s.
    ids: Mutex<IndexMap<String, Vec<String>>>,
    /// Told the ids whose tempo changed, after both locks are let go.
    stamper: OnceLock<IdStamper>,
}

impl TransitionStore {
    /// The store in `dir` (`<dir>/transition-profiles.json` and `<dir>/transition-profiles/`).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        let index_path = crate::services::config_folder::at(&dir, "transition-profiles.json");
        let index = load(&index_path);
        let with_bpm = AtomicUsize::new(count_bpm(&index));
        TransitionStore {
            dir: crate::services::config_folder::at(&dir, "transition-profiles"),
            index_path,
            inner: Mutex::new(Inner {
                index,
                dirty: false,
                last_flush: datetime::min_value(),
                rereads: 0,
            }),
            file_lock: Mutex::new(()),
            with_bpm,
            ids: Mutex::new(IndexMap::new()),
            stamper: OnceLock::new(),
        }
    }

    pub fn index_path(&self) -> &Path {
        &self.index_path
    }

    /// The analysis version octo-sonic writes, when it has said.
    pub fn current_version(&self) -> Option<i32> {
        Some(self.inner.lock().index.version).filter(|&v| v > 0)
    }

    /// What octo-sonic said it writes now; profiles of other versions are no longer served.
    /// Revisions count within a version, so a new version has had no pass at any of them.
    pub fn set_current_version(&self, version: i32) {
        let mut inner = self.inner.lock();
        if inner.index.version != version {
            inner.index.version = version;
            inner.index.revision = FIRST_REVISION;
            inner.dirty = true;
        }
    }

    /// The revision the last complete pass over the songs read them at.
    pub fn revision(&self) -> i32 {
        self.inner.lock().index.revision
    }

    /// A pass over the songs that began at `revision` is complete.
    pub fn set_revision(&self, revision: i32) {
        let mut inner = self.inner.lock();
        if inner.index.revision != revision {
            inner.index.revision = revision;
            inner.dirty = true;
        }
    }

    /// Of the profiles of the version served, how many are at `revision` or above (`done`), out
    /// of those and the ones below it that `still_read` says will be read again (`total`).
    pub fn progress(
        &self,
        revision: i32,
        still_read: impl Fn(&str, &TransitionEntry) -> bool,
    ) -> RevisionProgress {
        let inner = self.inner.lock();
        let version = inner.index.version;
        let (mut done, mut total) = (0, 0);
        for (key, entry) in inner.index.songs.iter().filter(|(_, e)| e.version == version) {
            if entry.revision >= revision {
                done += 1;
                total += 1;
            } else if still_read(key, entry) {
                total += 1;
            }
        }
        RevisionProgress { done, total }
    }

    /// A song read again for a newer revision was kept, its profile or its failure: once a few
    /// wait, the index is saved, so a crash loses no more of them than that.
    pub fn reread_kept(&self) {
        let due = {
            let mut inner = self.inner.lock();
            inner.rereads += 1;
            inner.rereads >= rereads_per_save(inner.index.songs.len())
        };
        if due {
            self.flush();
        }
    }

    /// The songs from outside the library, by key and file, whose profile comes from a revision
    /// below `revision`.
    pub fn outside_below(&self, revision: i32) -> Vec<(String, String)> {
        let inner = self.inner.lock();
        inner
            .index
            .songs
            .iter()
            .filter(|(_, e)| e.revision < revision)
            .filter_map(|(key, e)| Some((key.clone(), e.path.clone()?)))
            .collect()
    }

    /// A reading for its profile alone of a song that has an entry failed: its file was at
    /// `stamp`, it was read for `revision`. The profile it has is kept and served.
    pub fn record_failure(&self, key: &str, stamp: &str, revision: i32, at_utc: DateTime<Utc>) {
        if !self.inner.lock().index.songs.contains_key(key) {
            return;
        }
        self.write(|index| {
            if let Some(entry) = index.songs.get_mut(key) {
                entry.failed = Some(TransitionFailure {
                    stamp: stamp.to_string(),
                    revision,
                    at_utc,
                });
            }
        });
    }

    pub fn entry(&self, key: &str) -> Option<TransitionEntry> {
        self.inner.lock().index.songs.get(key).cloned()
    }

    /// How many songs have a profile of the current version.
    pub fn ready_count(&self) -> usize {
        let inner = self.inner.lock();
        let version = inner.index.version;
        inner
            .index
            .songs
            .values()
            .filter(|e| e.version == version)
            .count()
    }

    /// Keeps a song's profile, of the version and revision it says (a profile that does not say
    /// its revision is of the first), with its trusted tempo. A tempo that appears, changes or
    /// goes stamps the rows that read it. False (with a warning) when its file could not be
    /// written.
    pub fn put(&self, key: &str, stamp: &str, path: Option<&str>, profile: &Value) -> bool {
        let number = |name: &str| {
            profile
                .get(name)
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok())
        };
        let version = number("version").unwrap_or(0);
        let revision = number("revision").filter(|&r| r > 0).unwrap_or(FIRST_REVISION);
        let file = self.file_of(key);
        if let Err(e) = state_file::save_atomic(&file, &profile.to_string()) {
            warn!("Could not save {}: {e}", file.display());
            return false;
        }
        let bpm = profile_bpm(profile);
        let now = Utc::now();
        let mut changed = false;
        self.write(|index| {
            let old = index.songs.get(key);
            let mut entry = TransitionEntry {
                stamp: stamp.to_string(),
                version,
                revision,
                path: path.map(str::to_string),
                failed: None,
                bpm: old.and_then(|e| e.bpm),
                bpm_at: old.and_then(|e| e.bpm_at),
                tempo_read: true,
            };
            changed = set_bpm(&mut entry, bpm, now, &self.with_bpm);
            index.songs.insert(key.to_string(), entry);
        });
        if changed {
            self.stamp_keys(&[key.to_string()]);
        }
        true
    }

    /// The song's profile when there is one of the analysis version octo-sonic writes now.
    pub fn lookup(&self, key: &str) -> TransitionLookup {
        let current = {
            let inner = self.inner.lock();
            match inner.index.songs.get(key) {
                Some(entry) if inner.index.version == 0 || entry.version == inner.index.version => {
                    entry.version
                }
                _ => return TransitionLookup::NotReady,
            }
        };
        let read = state_file::read_text(&self.file_of(key))
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        match read {
            Some(profile @ Value::Object(_))
                if profile.get("version").and_then(Value::as_i64) == Some(i64::from(current)) =>
            {
                TransitionLookup::Ready(profile)
            }
            _ => TransitionLookup::NotReady,
        }
    }

    /// Forgets the library songs not in `present`, and the outside songs whose file is gone.
    pub fn keep_only(&self, present: &HashSet<String>) {
        let mut gone = Vec::new();
        let mut tempo_gone = Vec::new();
        self.write(|index| {
            index.songs.retain(|key, entry| {
                let keep = match &entry.path {
                    Some(path) => Path::new(path).is_file(),
                    None => present.contains(key),
                };
                if !keep {
                    if entry.bpm.is_some() {
                        tempo_gone.push(key.clone());
                    }
                    gone.push(key.clone());
                }
                keep
            });
            self.with_bpm.store(count_bpm(index), Ordering::SeqCst);
        });
        for key in gone {
            let _ = std::fs::remove_file(self.file_of(&key));
        }
        self.stamp_keys(&tempo_gone);
    }

    /// Forgets every profile.
    pub fn clear(&self) {
        let (keys, tempo_gone): (Vec<String>, Vec<String>) = {
            let inner = self.inner.lock();
            (
                inner.index.songs.keys().cloned().collect(),
                inner
                    .index
                    .songs
                    .iter()
                    .filter(|(_, entry)| entry.bpm.is_some())
                    .map(|(key, _)| key.clone())
                    .collect(),
            )
        };
        self.write(|index| {
            index.songs.clear();
            self.with_bpm.store(0, Ordering::SeqCst);
        });
        for key in keys {
            let _ = std::fs::remove_file(self.file_of(&key));
        }
        self.flush();
        self.stamp_keys(&tempo_gone);
    }

    /// The song's tempo and when it last changed, when its profile's tempo is trusted.
    pub fn bpm(&self, key: &str) -> Option<(u16, DateTime<Utc>)> {
        let inner = self.inner.lock();
        let entry = inner.index.songs.get(key)?;
        entry.bpm.zip(entry.bpm_at)
    }

    /// When the song's tempo last appeared, changed or went.
    pub fn bpm_at(&self, key: &str) -> Option<DateTime<Utc>> {
        self.inner
            .lock()
            .index
            .songs
            .get(key)
            .and_then(|entry| entry.bpm_at)
    }

    /// The tempos of those of `keys` that have one, in one look.
    pub fn bpms(&self, keys: &[&str]) -> HashMap<String, u16> {
        let inner = self.inner.lock();
        keys.iter()
            .filter_map(|key| Some((key.to_string(), inner.index.songs.get(*key)?.bpm?)))
            .collect()
    }

    /// Whether any song has a tempo.
    pub fn has_bpm(&self) -> bool {
        self.with_bpm.load(Ordering::SeqCst) > 0
    }

    /// The tempo of the song found online that `provider` and `external_id` name (either key
    /// form, the plain one first), only when its profile was read from the copy its next play
    /// serves. `id`, the row's id, is noted under both keys either way, so a later change of
    /// either tempo stamps it.
    pub fn outside_bpm(
        &self,
        id: &str,
        provider: &str,
        external_id: &str,
        next: NextPlay<'_>,
    ) -> Option<(u16, DateTime<Utc>)> {
        let keys = outside_keys(provider, external_id);
        for key in &keys {
            self.note_id(key, id);
        }
        let inner = self.inner.lock();
        keys.iter().find_map(|key| {
            let entry = inner.index.songs.get(key)?;
            let found = entry.bpm.zip(entry.bpm_at)?;
            read_from_served(entry, next).then_some(found)
        })
    }

    /// Notes that the row `id` reads the tempo kept under `key`.
    pub fn note_id(&self, key: &str, id: &str) {
        let mut noted = self.ids.lock();
        if let Some(ids) = noted.get_mut(key) {
            if !ids.iter().any(|known| known == id) {
                if ids.len() >= IDS_PER_KEY {
                    ids.remove(0);
                }
                ids.push(id.to_string());
            }
            return;
        }
        if noted.len() >= KEYS_NOTED {
            noted.drain(..KEYS_NOTED / 8);
        }
        noted.insert(key.to_string(), vec![id.to_string()]);
    }

    /// The ids of the rows noted as reading `key`'s tempo, oldest first.
    pub fn ids_for_key(&self, key: &str) -> Vec<String> {
        self.ids.lock().get(key).cloned().unwrap_or_default()
    }

    /// Where the ids of rows whose tempo changed are told. The first one set stays.
    pub fn stamp_with(&self, stamper: IdStamper) {
        let _ = self.stamper.set(stamper);
    }

    /// Whether changed tempos are told anywhere.
    pub fn stamps_ids(&self) -> bool {
        self.stamper.get().is_some()
    }

    /// Tells the stamper the ids noted for `keys`, each once, with no lock of this store held.
    fn stamp_keys(&self, keys: &[String]) {
        if keys.is_empty() {
            return;
        }
        let Some(stamper) = self.stamper.get() else {
            return;
        };
        let ids: Vec<String> = {
            let noted = self.ids.lock();
            let mut ids: Vec<String> = Vec::new();
            for id in keys.iter().filter_map(|key| noted.get(key)).flatten() {
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
            ids
        };
        if !ids.is_empty() {
            stamper(&ids);
        }
    }

    /// Reads the tempo of every profile saved before entries kept it, once: after `pace.start`,
    /// one pass; while profiles are not read (`on` says no) it waits for `resumed` and goes on
    /// until the pass is done. Ends at once when `stopping` is canceled.
    #[allow(clippy::disallowed_types, reason = "a worker's own round or resume signal")]
    pub async fn run_bpm_backfill(
        self: Arc<Self>,
        on: BackfillOn,
        resumed: Arc<Notify>,
        pace: BackfillPace,
        stopping: CancellationToken,
    ) -> anyhow::Result<()> {
        // A start of nothing goes at once: a timer, even of nothing, waits for the clock's next tick.
        if pace.start.is_zero() {
            if stopping.is_cancelled() {
                return Ok(());
            }
        } else {
            tokio::select! {
                biased;
                _ = stopping.cancelled() => return Ok(()),
                _ = tokio::time::sleep(pace.start) => {}
            }
        }
        loop {
            let outcome = self.backfill_tempos(pace, on.as_ref(), &stopping).await;
            if outcome.read > 0 {
                info!(
                    "Read the tempo of {} transition profile(s) saved before tempos were kept",
                    outcome.read
                );
            }
            match outcome.end {
                BackfillEnd::Done | BackfillEnd::Stopping => return Ok(()),
                BackfillEnd::Off => {
                    #[allow(
                        clippy::disallowed_methods,
                        reason = "a worker's own wake, awaited at its top holding nothing"
                    )]
                    {
                        tokio::select! {
                            biased;
                            _ = stopping.cancelled() => return Ok(()),
                            _ = resumed.notified() => {}
                        }
                    }
                }
            }
        }
    }

    /// One pass over the entries whose tempo was never read: each profile file read once, a
    /// batch at a time off the async threads, `pace.pause` between batches. It ends early while
    /// `on` says no or once `stopping` is canceled. What it read is saved.
    pub async fn backfill_tempos(
        self: &Arc<Self>,
        pace: BackfillPace,
        on: &(dyn Fn() -> bool + Send + Sync),
        stopping: &CancellationToken,
    ) -> BackfillOutcome {
        let unread = self.unread_tempos();
        let mut outcome = BackfillOutcome::default();
        for (at, batch) in unread.chunks(pace.batch.max(1)).enumerate() {
            if at > 0 && !pace.pause.is_zero() {
                let stopped = tokio::select! {
                    biased;
                    _ = stopping.cancelled() => true,
                    _ = tokio::time::sleep(pace.pause) => false,
                };
                if stopped {
                    outcome.end = BackfillEnd::Stopping;
                    break;
                }
            }
            if stopping.is_cancelled() {
                outcome.end = BackfillEnd::Stopping;
                break;
            }
            if !on() {
                outcome.end = BackfillEnd::Off;
                break;
            }
            let store = Arc::clone(self);
            let batch = batch.to_vec();
            let read = tokio::task::spawn_blocking(move || {
                batch
                    .into_iter()
                    .map(|(key, seen)| {
                        let bpm = store.read_bpm(&key);
                        (key, seen, bpm)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            outcome.read += read.len();
            outcome.changed += self.mark_tempos(read);
        }
        if outcome.read > 0 {
            self.flush();
        }
        outcome
    }

    /// The entries whose tempo was never read, as they are now.
    fn unread_tempos(&self) -> Vec<(String, Seen)> {
        self.inner
            .lock()
            .index
            .songs
            .iter()
            .filter(|(_, entry)| !entry.tempo_read)
            .map(|(key, entry)| (key.clone(), Seen::of(entry)))
            .collect()
    }

    /// The trusted tempo in the song's saved profile; None when it has none or the file cannot
    /// be read.
    fn read_bpm(&self, key: &str) -> Option<u16> {
        let text = state_file::read_text(&self.file_of(key)).ok().flatten()?;
        profile_bpm(&serde_json::from_str::<Value>(&text).ok()?)
    }

    /// Marks what a pass read, on each entry still as it was listed and not yet read, and
    /// stamps the rows whose tempo changed. The count of changed tempos.
    fn mark_tempos(&self, read: Vec<(String, Seen, Option<u16>)>) -> usize {
        if read.is_empty() {
            return 0;
        }
        let now = Utc::now();
        let mut changed = Vec::new();
        self.write(|index| {
            for (key, seen, bpm) in read {
                let Some(entry) = index.songs.get_mut(&key) else {
                    continue;
                };
                if entry.tempo_read || Seen::of(entry) != seen {
                    continue;
                }
                entry.tempo_read = true;
                if set_bpm(entry, bpm, now, &self.with_bpm) {
                    changed.push(key);
                }
            }
        });
        self.stamp_keys(&changed);
        changed.len()
    }

    fn write(&self, write: impl FnOnce(&mut TransitionIndex)) {
        let due = {
            let mut inner = self.inner.lock();
            write(&mut inner.index);
            inner.dirty = true;
            Utc::now() - inner.last_flush >= FLUSH_EVERY
        };
        if due {
            self.flush();
        }
    }

    pub fn flush(&self) {
        let _file = self.file_lock.lock();
        let snapshot = {
            let mut inner = self.inner.lock();
            if !inner.dirty {
                return;
            }
            inner.dirty = false;
            inner.last_flush = Utc::now();
            inner.rereads = 0;
            inner.index.clone()
        };
        if let Err(e) = state_file::save_atomic(&self.index_path, &octo_core::json::to_string(&snapshot)) {
            warn!("Could not save {}: {e}", self.index_path.display());
            self.inner.lock().dirty = true;
        }
    }

    /// Whatever changed since the last write goes down on the way out.
    pub async fn run_flusher(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        stopping.cancelled().await;
        self.flush();
        Ok(())
    }

    // A song's file, named for its key so any id is a safe name, in one of 256 folders.
    fn file_of(&self, key: &str) -> PathBuf {
        let name = hex::encode(Sha256::digest(key.as_bytes()));
        self.dir.join(&name[..2]).join(format!("{}.json", &name[2..32]))
    }
}

/// How many entries have a tempo.
fn count_bpm(index: &TransitionIndex) -> usize {
    index.songs.values().filter(|entry| entry.bpm.is_some()).count()
}

/// The index as the store starts from it; a file that cannot be read starts over, with a
/// warning.
fn load(path: &Path) -> TransitionIndex {
    let read = || -> anyhow::Result<TransitionIndex> {
        let Some(text) = state_file::read_text(path)? else {
            return Ok(TransitionIndex::default());
        };
        Ok(serde_json::from_str::<Option<TransitionIndex>>(&text)?.unwrap_or_default())
    };
    read().unwrap_or_else(|e| {
        warn!("{} could not be read; starting over: {e}", path.display());
        TransitionIndex::default()
    })
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::disallowed_types,
        clippy::disallowed_methods,
        reason = "test harness hold points; the test body holds no gate guard at these waits"
    )]

    use serde_json::json;

    use super::*;

    fn profile(version: i32) -> Value {
        json!({ "version": version, "durationMs": 200_000, "head": {}, "tail": {} })
    }

    #[test]
    fn a_kept_profile_is_served_until_the_analysis_moves_on() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = TransitionStore::new(dir.path());
        assert_eq!(store.lookup("nd-1"), TransitionLookup::NotReady);
        store.set_current_version(1);
        assert!(store.put("nd-1", "10:20", None, &profile(1)));
        assert_eq!(store.lookup("nd-1"), TransitionLookup::Ready(profile(1)));
        assert_eq!(store.ready_count(), 1);
        // octo-sonic now writes version 2: the old profile is stale until read again.
        store.set_current_version(2);
        assert_eq!(store.lookup("nd-1"), TransitionLookup::NotReady);
        assert_eq!(store.ready_count(), 0);
        store.put("nd-1", "10:20", None, &profile(2));
        assert_eq!(store.lookup("nd-1"), TransitionLookup::Ready(profile(2)));
    }

    #[test]
    fn what_was_kept_is_there_after_a_restart_and_a_broken_index_starts_over() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let first = TransitionStore::new(dir.path());
        first.set_current_version(1);
        first.put("nd-1", "10:20", None, &profile(1));
        first.put("youtube:abc", "5:6", Some("/music/a.mp3"), &profile(1));
        first.flush();
        let again = TransitionStore::new(dir.path());
        assert_eq!(again.current_version(), Some(1));
        assert_eq!(again.entry("nd-1").map(|e| e.stamp), Some("10:20".to_string()));
        assert_eq!(
            again.entry("youtube:abc").and_then(|e| e.path),
            Some("/music/a.mp3".to_string())
        );
        assert_eq!(again.lookup("nd-1"), TransitionLookup::Ready(profile(1)));

        std::fs::write(again.index_path(), "{ not json").expect("writes");
        let broken = TransitionStore::new(dir.path());
        assert_eq!(broken.lookup("nd-1"), TransitionLookup::NotReady);
        assert_eq!(broken.current_version(), None);
    }

    #[test]
    fn a_missing_or_damaged_profile_file_is_not_ready() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = TransitionStore::new(dir.path());
        store.set_current_version(1);
        store.put("nd-1", "1:1", None, &profile(1));
        std::fs::write(store.file_of("nd-1"), "{ half").expect("writes");
        assert_eq!(store.lookup("nd-1"), TransitionLookup::NotReady);
        std::fs::remove_file(store.file_of("nd-1")).expect("removes");
        assert_eq!(store.lookup("nd-1"), TransitionLookup::NotReady);
    }

    #[test]
    fn gone_songs_are_forgotten_with_their_files() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = TransitionStore::new(dir.path());
        store.set_current_version(1);
        let landed = dir.path().join("landed.mp3");
        std::fs::write(&landed, b"x").expect("writes");
        let landed = landed.to_string_lossy().into_owned();
        store.put("nd-keep", "1:1", None, &profile(1));
        store.put("nd-gone", "1:1", None, &profile(1));
        store.put("youtube:here", "1:1", Some(&landed), &profile(1));
        store.put("youtube:gone", "1:1", Some("/nowhere/x.mp3"), &profile(1));
        let gone_file = store.file_of("nd-gone");
        store.keep_only(&HashSet::from(["nd-keep".to_string()]));
        assert!(store.entry("nd-keep").is_some() && store.entry("youtube:here").is_some());
        assert!(store.entry("nd-gone").is_none() && store.entry("youtube:gone").is_none());
        assert!(!gone_file.exists());
        store.clear();
        assert_eq!(store.lookup("nd-keep"), TransitionLookup::NotReady);
    }

    fn profile_at(version: i32, revision: i32) -> Value {
        json!({ "version": version, "revision": revision, "durationMs": 200_000, "head": {}, "tail": {} })
    }

    #[test]
    fn a_new_index_and_one_from_before_revisions_start_at_the_first() {
        assert_eq!(TransitionIndex::default().revision, FIRST_REVISION);
        assert_eq!(TransitionEntry::default().revision, FIRST_REVISION);
        let dir = tempfile::tempdir().expect("a temp dir");
        assert_eq!(TransitionStore::new(dir.path()).revision(), 1);
        let index = dir.path().join("transition-profiles.json");
        std::fs::write(
            &index,
            r#"{"Version":1,"Songs":{"nd-1":{"Stamp":"1:1","Version":1,"Path":null}}}"#,
        )
        .expect("writes");
        let old = TransitionStore::new(dir.path());
        assert_eq!(old.revision(), 1);
        assert_eq!(old.entry("nd-1").map(|e| e.revision), Some(1));
        std::fs::write(&index, "null").expect("writes");
        assert_eq!(TransitionStore::new(dir.path()).revision(), 1);
    }

    #[test]
    fn a_profiles_revision_is_kept_and_a_lower_one_is_served_until_read_again() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = TransitionStore::new(dir.path());
        store.set_current_version(1);
        store.put("nd-old", "1:1", None, &profile(1));
        store.put("nd-new", "1:1", None, &profile_at(1, 2));
        assert_eq!(store.entry("nd-old").map(|e| e.revision), Some(1));
        assert_eq!(store.entry("nd-new").map(|e| e.revision), Some(2));
        // The version is what decides serving: revision 1 is read the same way.
        assert_eq!(store.lookup("nd-old"), TransitionLookup::Ready(profile(1)));
        let all = |_: &str, _: &TransitionEntry| true;
        assert_eq!(store.progress(2, all), RevisionProgress { done: 1, total: 2 });
        assert_eq!(store.progress(1, all), RevisionProgress { done: 2, total: 2 });

        store.set_revision(2);
        store.flush();
        let again = TransitionStore::new(dir.path());
        assert_eq!(again.revision(), 2);
        assert_eq!(again.entry("nd-new").map(|e| e.revision), Some(2));
        // A new version has had no pass at any revision.
        again.set_current_version(2);
        assert_eq!(again.revision(), 1);
        assert_eq!(again.progress(2, all), RevisionProgress { done: 0, total: 0 });
    }

    #[test]
    fn the_progress_counts_a_lower_profile_only_while_it_will_be_read_again() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = TransitionStore::new(dir.path());
        store.set_current_version(1);
        store.put("nd-done", "1:1", None, &profile_at(1, 2));
        store.put("nd-left", "1:1", None, &profile(1));
        store.put("nd-gone", "1:1", None, &profile(1));
        store.put("youtube:gone", "1:1", Some("/nowhere/x.mp3"), &profile(1));
        let left = |key: &str, _: &TransitionEntry| key == "nd-left";
        assert_eq!(store.progress(2, left), RevisionProgress { done: 1, total: 2 });
        let asked = std::cell::RefCell::new(Vec::new());
        store.progress(2, |key, entry| {
            asked.borrow_mut().push((key.to_string(), entry.revision));
            true
        });
        // Asked only of the profiles below the revision.
        let mut asked = asked.into_inner();
        asked.sort();
        assert_eq!(
            asked,
            [
                ("nd-gone".to_string(), 1),
                ("nd-left".to_string(), 1),
                ("youtube:gone".to_string(), 1)
            ]
        );
    }

    #[test]
    fn songs_read_again_are_saved_every_few() {
        assert_eq!(rereads_per_save(0), 5);
        assert_eq!(rereads_per_save(20_000), 5);
        assert_eq!(rereads_per_save(40_000), 10);
        assert_eq!(rereads_per_save(200_000), 50);

        let dir = tempfile::tempdir().expect("a temp dir");
        let store = TransitionStore::new(dir.path());
        store.set_current_version(1);
        let ids: Vec<String> = (0..6).map(|i| format!("nd-{i}")).collect();
        for id in &ids {
            store.put(id, "1:1", None, &profile(1));
        }
        store.flush();
        let saved = |revision: i32| {
            let on_disk = TransitionStore::new(dir.path());
            ids.iter()
                .filter(|id| on_disk.entry(id).is_some_and(|e| e.revision == revision))
                .count()
        };
        for id in &ids[..4] {
            store.put(id, "1:1", None, &profile_at(1, 2));
            store.reread_kept();
        }
        // Within the minute, four wait in memory.
        assert_eq!(saved(2), 0);
        store.put(&ids[4], "1:1", None, &profile_at(1, 2));
        store.reread_kept();
        assert_eq!(saved(2), 5);
        // The count starts over at each save.
        store.put(&ids[5], "1:1", None, &profile_at(1, 2));
        store.reread_kept();
        assert_eq!(saved(2), 5);
    }

    #[test]
    fn outside_songs_below_a_revision_are_listed_with_their_files() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = TransitionStore::new(dir.path());
        store.set_current_version(1);
        store.put("nd-1", "1:1", None, &profile(1));
        store.put("youtube:old", "1:1", Some("/music/old.mp3"), &profile(1));
        store.put("youtube:new", "1:1", Some("/music/new.mp3"), &profile_at(1, 2));
        assert_eq!(
            store.outside_below(2),
            [("youtube:old".to_string(), "/music/old.mp3".to_string())]
        );
        assert!(store.outside_below(1).is_empty());
    }

    #[test]
    fn a_failed_outside_reading_is_kept_on_its_entry_until_it_is_read() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = TransitionStore::new(dir.path());
        store.set_current_version(1);
        let landed = dir.path().join("landed.mp3");
        std::fs::write(&landed, b"x").expect("writes");
        let landed = landed.to_string_lossy().into_owned();
        store.put("youtube:a", "1:1", Some(&landed), &profile(1));
        let at = Utc::now();
        store.record_failure("youtube:a", "1:1", 2, at);
        // Nothing to record it on.
        store.record_failure("youtube:none", "1:1", 2, at);
        assert!(store.entry("youtube:none").is_none());
        let failed = TransitionFailure {
            stamp: "1:1".into(),
            revision: 2,
            at_utc: at,
        };
        assert_eq!(
            store.entry("youtube:a").and_then(|e| e.failed),
            Some(failed.clone())
        );
        // The profile it has is still served, and a pass's end keeps the record.
        assert_eq!(store.lookup("youtube:a"), TransitionLookup::Ready(profile(1)));
        store.keep_only(&HashSet::new());
        store.flush();
        let again = TransitionStore::new(dir.path());
        let kept = again
            .entry("youtube:a")
            .and_then(|e| e.failed)
            .expect("still failed");
        assert_eq!((kept.stamp, kept.revision), (failed.stamp, failed.revision));
        assert!((kept.at_utc - at).abs() < TimeDelta::seconds(1));
        again.put("youtube:a", "1:1", Some(&landed), &profile_at(1, 2));
        assert_eq!(again.entry("youtube:a").and_then(|e| e.failed), None);
    }

    #[test]
    fn any_id_makes_a_safe_file_name() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = TransitionStore::new(dir.path());
        let file = store.file_of("../../etc/passwd");
        assert!(file.starts_with(dir.path().join("transition-profiles")));
        assert_eq!(file.file_name().map(|n| n.len()), Some(35));
    }

    fn tempo_profile(bpm: f64, trusted: bool) -> Value {
        json!({
            "version": 1, "revision": 2, "durationMs": 200_000, "head": {}, "tail": {},
            "tempo": { "bpm": bpm, "trusted": trusted, "beatMs": 500.0 }
        })
    }

    /// Every list of ids the store tells, in order.
    fn noting(store: &TransitionStore) -> Arc<Mutex<Vec<Vec<String>>>> {
        let told = Arc::new(Mutex::new(Vec::new()));
        let sink = told.clone();
        store.stamp_with(Arc::new(move |ids: &[String]| sink.lock().push(ids.to_vec())));
        told
    }

    /// A store whose index a build from before tempos saved: `nd-1`, whose profile file has a
    /// trusted tempo of 127.98.
    fn older_store(dir: &Path) -> TransitionStore {
        let first = TransitionStore::new(dir);
        first.set_current_version(1);
        assert!(first.put("nd-1", "1:1", None, &tempo_profile(127.98, true)));
        std::fs::write(
            first.index_path(),
            r#"{"Version":1,"Songs":{"nd-1":{"Stamp":"1:1","Version":1,"Revision":2,"Path":null}}}"#,
        )
        .expect("writes");
        TransitionStore::new(dir)
    }

    /// Lets a spawned runner go on until `on` was asked once (at most 1,000 yields, no clock).
    async fn looked_once(looks: &AtomicUsize) {
        for _ in 0..1_000 {
            if looks.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(looks.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_trusted_tempo_is_kept_rounded_and_an_untrusted_one_is_not() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = TransitionStore::new(dir.path());
        store.set_current_version(1);
        assert!(!store.has_bpm());
        store.put("nd-1", "1:1", None, &tempo_profile(127.98, true));
        store.put("nd-2", "1:1", None, &tempo_profile(127.98, false));
        store.put("nd-3", "1:1", None, &profile(1));
        store.put("nd-4", "1:1", None, &tempo_profile(0.2, true));
        store.put("nd-5", "1:1", None, &tempo_profile(70_000.0, true));
        assert_eq!(store.bpm("nd-1").map(|(bpm, _)| bpm), Some(128));
        assert_eq!(store.bpm("nd-2"), None);
        assert_eq!(store.bpm("nd-3"), None);
        assert_eq!(store.bpm("nd-4").map(|(bpm, _)| bpm), Some(1));
        assert_eq!(store.bpm("nd-5"), None);
        assert!(store.has_bpm());
        for key in ["nd-1", "nd-2", "nd-3", "nd-4", "nd-5"] {
            assert!(store.entry(key).is_some_and(|e| e.tempo_read), "{key}");
        }
        // Only the whole song's tempo counts, never a section's, and only as a number.
        let sections_only =
            json!({ "version": 1, "head": { "tempo": { "bpm": 90.0, "trusted": true } }, "tail": {} });
        assert_eq!(profile_bpm(&sections_only), None);
        assert_eq!(
            profile_bpm(&json!({ "tempo": { "bpm": "128", "trusted": true } })),
            None
        );
        assert_eq!(
            store.bpms(&["nd-1", "nd-2", "nd-9"]),
            HashMap::from([("nd-1".to_string(), 128)])
        );
    }

    #[test]
    fn the_profile_octo_sonic_writes_gives_its_whole_song_tempo() {
        let profile: Value = serde_json::from_str(include_str!(
            "../../../../../sonic/testdata/transition-profile.json"
        ))
        .expect("the fixture");
        assert_eq!(profile_bpm(&profile), Some(120));
    }

    #[test]
    fn the_tempo_keeps_its_time_until_it_changes_and_a_change_stamps_the_rows_that_read_it() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = TransitionStore::new(dir.path());
        store.set_current_version(1);
        let told = noting(&store);
        let file = NextPlay::File {
            path: "/music/a.mp3",
            size: None,
        };
        store.put(
            "youtube:abc",
            "5:6",
            Some("/music/a.mp3"),
            &tempo_profile(120.0, true),
        );
        // No row read it yet: nothing to stamp.
        assert!(told.lock().is_empty());
        let (bpm, first) = store
            .outside_bpm("ext-abc", "youtube", "abc", file)
            .expect("a tempo");
        assert_eq!(bpm, 120);
        // The same rounded tempo again: its time stays and nothing is stamped.
        store.put(
            "youtube:abc",
            "5:6",
            Some("/music/a.mp3"),
            &tempo_profile(120.2, true),
        );
        assert_eq!(store.bpm("youtube:abc"), Some((120, first)));
        assert!(told.lock().is_empty());
        store.put(
            "youtube:abc",
            "5:6",
            Some("/music/a.mp3"),
            &tempo_profile(124.0, true),
        );
        assert_eq!(store.bpm("youtube:abc").map(|(bpm, _)| bpm), Some(124));
        assert_eq!(*told.lock(), [vec!["ext-abc".to_string()]]);
        // A tempo that goes is a change too: the row is stamped and the time is still there.
        store.put(
            "youtube:abc",
            "5:6",
            Some("/music/a.mp3"),
            &tempo_profile(124.0, false),
        );
        assert_eq!(store.bpm("youtube:abc"), None);
        assert!(store.bpm_at("youtube:abc").is_some());
        assert_eq!(told.lock().len(), 2);
        assert!(!store.has_bpm());
        // A song whose file is gone loses its tempo, and its row hears of it.
        store.put(
            "youtube:abc",
            "5:6",
            Some("/nowhere/a.mp3"),
            &tempo_profile(124.0, true),
        );
        assert!(store.has_bpm());
        store.keep_only(&HashSet::new());
        assert!(store.entry("youtube:abc").is_none());
        assert_eq!(told.lock().len(), 4);
        assert!(!store.has_bpm());
    }

    #[test]
    fn the_tempo_survives_a_restart_and_an_older_build_still_reads_the_index() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let first = TransitionStore::new(dir.path());
        first.set_current_version(1);
        first.put("nd-1", "1:1", None, &tempo_profile(127.98, true));
        first.put("nd-2", "1:1", None, &tempo_profile(90.0, false));
        let kept = first.bpm("nd-1").expect("a tempo");
        first.flush();
        let again = TransitionStore::new(dir.path());
        let (bpm, at) = again.bpm("nd-1").expect("kept");
        assert_eq!(bpm, kept.0);
        assert!((at - kept.1).abs() < TimeDelta::seconds(1));
        assert!(again.has_bpm());
        assert!(
            again
                .entry("nd-2")
                .is_some_and(|e| e.tempo_read && e.bpm.is_none())
        );

        let text = std::fs::read_to_string(again.index_path()).expect("the index");
        let index: Value = serde_json::from_str(&text).expect("JSON");
        let songs = &index["Songs"];
        assert_eq!(songs["nd-1"]["Bpm"], 128);
        assert_eq!(songs["nd-1"]["TempoRead"], true);
        assert!(songs["nd-1"]["BpmAt"].is_string());
        assert!(songs["nd-2"].get("Bpm").is_none() && songs["nd-2"].get("BpmAt").is_none());
        let unread = serde_json::to_value(TransitionEntry::default()).expect("JSON");
        assert!(
            unread.get("Bpm").is_none() && unread.get("BpmAt").is_none() && unread.get("TempoRead").is_none()
        );

        // The entry as a build from before tempos reads it.
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "PascalCase", default)]
        struct Before {
            stamp: String,
            version: i32,
            revision: i32,
            path: Option<String>,
        }
        let before: IndexMap<String, Before> =
            serde_json::from_value(songs.clone()).expect("an older build reads it");
        let nd1 = &before["nd-1"];
        assert_eq!(
            (nd1.stamp.as_str(), nd1.version, nd1.revision, nd1.path.as_deref()),
            ("1:1", 1, 2, None)
        );
    }

    #[test]
    fn an_outside_tempo_is_given_only_for_the_copy_the_next_play_serves() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = TransitionStore::new(dir.path());
        store.set_current_version(1);
        store.put(
            "youtube:abc",
            "5:6",
            Some("/music/a.mp3"),
            &tempo_profile(127.98, true),
        );
        store.put(
            "youtube:def:flac",
            "9:9",
            Some("/music/d.flac"),
            &tempo_profile(90.0, true),
        );
        let bpm = |next: NextPlay<'_>| {
            store
                .outside_bpm("ext-abc", "YouTube", "abc", next)
                .map(|(bpm, _)| bpm)
        };
        let file = |path, size| NextPlay::File { path, size };
        assert_eq!(bpm(file("/music/a.mp3", Some(5))), Some(128));
        assert_eq!(bpm(file("/music/a.mp3", None)), Some(128));
        // Another file, or the same path holding another length, is another copy.
        assert_eq!(bpm(file("/music/a.mp3", Some(6))), None);
        assert_eq!(bpm(file("/music/other.mp3", Some(5))), None);
        // The video plays: only a copy judged to be that video counts.
        assert_eq!(
            bpm(NextPlay::Video {
                judged_copy: Some("/music/a.mp3")
            }),
            Some(128)
        );
        assert_eq!(bpm(NextPlay::Video { judged_copy: None }), None);
        assert_eq!(bpm(NextPlay::Other), None);
        // The FLAC-only key form.
        assert_eq!(
            store
                .outside_bpm("ext-def", "youtube", "def", file("/music/d.flac", Some(9)))
                .map(|(bpm, _)| bpm),
            Some(90)
        );
        assert_eq!(
            outside_keys("YouTube", "abc"),
            ["youtube:abc".to_string(), "youtube:abc:flac".to_string()]
        );
        assert_eq!(store.ids_for_key("youtube:abc"), ["ext-abc"]);
        assert_eq!(store.ids_for_key("youtube:abc:flac"), ["ext-abc"]);
    }

    #[test]
    fn the_reverse_index_keeps_the_newest_ids_of_a_key_and_forgets_the_oldest_keys() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = TransitionStore::new(dir.path());
        for i in 0..20 {
            store.note_id("youtube:abc", &format!("ext-{i}"));
        }
        store.note_id("youtube:abc", "ext-19");
        let ids = store.ids_for_key("youtube:abc");
        assert_eq!(ids.len(), IDS_PER_KEY);
        assert_eq!(ids.first().map(String::as_str), Some("ext-4"));
        assert_eq!(ids.last().map(String::as_str), Some("ext-19"));
        for i in 0..KEYS_NOTED {
            store.note_id(&format!("youtube:{i}"), "ext");
        }
        assert!(store.ids_for_key("youtube:abc").is_empty());
        assert_eq!(store.ids_for_key(&format!("youtube:{}", KEYS_NOTED - 1)), ["ext"]);
    }

    #[tokio::test]
    async fn the_backfill_reads_each_older_profile_once_and_a_second_pass_stamps_nothing() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let first = TransitionStore::new(dir.path());
        first.set_current_version(1);
        first.put("nd-1", "1:1", None, &tempo_profile(127.98, true));
        first.put(
            "youtube:abc",
            "5:6",
            Some("/music/a.mp3"),
            &tempo_profile(120.0, true),
        );
        first.put("nd-2", "1:1", None, &profile(1));
        first.put("nd-3", "1:1", None, &tempo_profile(100.0, true));
        std::fs::write(first.file_of("nd-3"), "{ half").expect("writes");
        // The index as a build from before tempos saved it.
        std::fs::write(
            first.index_path(),
            r#"{"Version":1,"Revision":1,"Songs":{
                "nd-1":{"Stamp":"1:1","Version":1,"Revision":2,"Path":null},
                "youtube:abc":{"Stamp":"5:6","Version":1,"Revision":2,"Path":"/music/a.mp3"},
                "nd-2":{"Stamp":"1:1","Version":1,"Revision":1,"Path":null},
                "nd-3":{"Stamp":"1:1","Version":1,"Revision":2,"Path":null}}}"#,
        )
        .expect("writes");
        let store = Arc::new(TransitionStore::new(dir.path()));
        assert!(!store.has_bpm());
        assert!(
            store
                .entry("nd-1")
                .is_some_and(|e| !e.tempo_read && e.bpm.is_none())
        );
        let told = noting(&store);
        assert_eq!(
            store.outside_bpm("ext-abc", "youtube", "abc", NextPlay::Other),
            None
        );

        let stopping = CancellationToken::new();
        let pass = store
            .backfill_tempos(BackfillPace::immediate(2), &|| true, &stopping)
            .await;
        assert_eq!(
            pass,
            BackfillOutcome {
                read: 4,
                changed: 2,
                end: BackfillEnd::Done
            }
        );
        assert_eq!(store.bpm("nd-1").map(|(bpm, _)| bpm), Some(128));
        assert_eq!(store.bpm("youtube:abc").map(|(bpm, _)| bpm), Some(120));
        assert_eq!(store.bpm("nd-2"), None);
        assert_eq!(store.bpm("nd-3"), None);
        for key in ["nd-1", "youtube:abc", "nd-2", "nd-3"] {
            assert!(store.entry(key).is_some_and(|e| e.tempo_read), "{key}");
        }
        assert!(store.has_bpm());
        assert_eq!(*told.lock(), [vec!["ext-abc".to_string()]]);

        // Read once: a second pass reads nothing and stamps nothing.
        let again = store
            .backfill_tempos(BackfillPace::immediate(2), &|| true, &stopping)
            .await;
        assert_eq!(
            again,
            BackfillOutcome {
                read: 0,
                changed: 0,
                end: BackfillEnd::Done
            }
        );
        assert_eq!(told.lock().len(), 1);
        // The marks were saved.
        let reloaded = TransitionStore::new(dir.path());
        assert!(reloaded.entry("nd-3").is_some_and(|e| e.tempo_read));
        assert_eq!(reloaded.bpm("nd-1").map(|(bpm, _)| bpm), Some(128));
    }

    #[tokio::test]
    async fn the_backfill_waits_while_profiles_are_not_read_and_ends_on_its_token() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let store = Arc::new(older_store(dir.path()));
        let stopping = CancellationToken::new();
        let off = store
            .backfill_tempos(BackfillPace::immediate(10), &|| false, &stopping)
            .await;
        assert_eq!(
            off,
            BackfillOutcome {
                read: 0,
                changed: 0,
                end: BackfillEnd::Off
            }
        );
        assert!(store.entry("nd-1").is_some_and(|e| !e.tempo_read));

        // Stopped before it starts, it reads nothing.
        let stopped = CancellationToken::new();
        stopped.cancel();
        store
            .clone()
            .run_bpm_backfill(
                Arc::new(|| true),
                Arc::new(Notify::new()),
                BackfillPace::immediate(10),
                stopped,
            )
            .await
            .expect("ends");
        assert!(store.entry("nd-1").is_some_and(|e| !e.tempo_read));

        // Off, it waits for the resume signal with no timer, and its token still ends it.
        let looks = Arc::new(AtomicUsize::new(0));
        let counter = looks.clone();
        let never: BackfillOn = Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            false
        });
        let token = CancellationToken::new();
        let waiting = tokio::spawn(store.clone().run_bpm_backfill(
            never,
            Arc::new(Notify::new()),
            BackfillPace::immediate(10),
            token.clone(),
        ));
        looked_once(&looks).await;
        assert!(!waiting.is_finished());
        assert!(store.entry("nd-1").is_some_and(|e| !e.tempo_read));
        token.cancel();
        waiting.await.expect("joins").expect("ends");
        assert_eq!(looks.load(Ordering::SeqCst), 1);

        // Off at the first look; the worker resumes, and the runner looks again and finishes.
        let looks = Arc::new(AtomicUsize::new(0));
        let counter = looks.clone();
        let on: BackfillOn = Arc::new(move || counter.fetch_add(1, Ordering::SeqCst) > 0);
        let resumed = Arc::new(Notify::new());
        let running = tokio::spawn(store.clone().run_bpm_backfill(
            on,
            resumed.clone(),
            BackfillPace::immediate(10),
            CancellationToken::new(),
        ));
        looked_once(&looks).await;
        assert!(store.entry("nd-1").is_some_and(|e| !e.tempo_read));
        resumed.notify_one();
        running.await.expect("joins").expect("ends");
        assert_eq!(looks.load(Ordering::SeqCst), 2);
        assert!(store.entry("nd-1").is_some_and(|e| e.tempo_read));
        assert_eq!(store.bpm("nd-1").map(|(bpm, _)| bpm), Some(128));

        // A profile saved after the pass listed its entry is kept as saved.
        let other = tempfile::tempdir().expect("a temp dir");
        let store = older_store(other.path());
        let listed = store.unread_tempos();
        store.put("nd-1", "2:2", None, &tempo_profile(90.0, true));
        let (key, seen) = listed.into_iter().next().expect("one entry");
        assert_eq!(store.mark_tempos(vec![(key, seen, Some(128))]), 0);
        assert_eq!(store.bpm("nd-1").map(|(bpm, _)| bpm), Some(90));
    }
}
