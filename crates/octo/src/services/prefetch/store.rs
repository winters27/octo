//! The songs fetched ahead: real FLAC copies in a folder of their own, outside the music folder,
//! each beside a `<file>.json` with what its download learned. The folder is the truth: the
//! index is read from it on first use (and again when the folder setting changes), and when a
//! song was last played is the time on its `.json`, so nothing else needs to be saved.
//!
//! Octo deletes only in a folder it made: one that holds its `.octo-prefetch` marker, written when
//! the folder was created or found empty. A folder with other files in it and no marker is never
//! downloaded into, and nothing in it is ever deleted.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use chrono::{DateTime, Duration, Utc};
use octo_core::common::Clock;
use octo_core::fingerprint::recording_identity::RecordingKind;
use octo_core::fingerprint::{
    AcoustIdRecording, InconclusiveReason, VerificationResult, VerificationVerdict,
};
use octo_core::models::domain::Song;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::services::gate::{
    Exit, GateCancel, GateParts, GatedFsError, LoopOutcome, PassSet, RootMatch, TargetSet, UNROOTED,
    UnrootedGuard, gated_fs,
};

/// The folder the songs are kept in, read at every use so a changed setting is followed.
pub type FolderFn = Arc<dyn Fn() -> PathBuf + Send + Sync>;

/// A file played this recently is never deleted: it may be playing right now.
const IN_USE_FOR: Duration = Duration::minutes(15);

/// The extension of a song's facts beside it.
const SIDECAR_EXTENSION: &str = "json";

/// The file that marks a folder as Octo's own, where it may delete.
pub const FOLDER_MARKER: &str = ".octo-prefetch";

/// What a download that fetched a song ahead learned, which the heart that keeps it later needs:
/// the checks it passed, where it came from and what it was made from.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AheadSidecar {
    pub provider: String,
    pub external_id: String,
    pub artist: String,
    pub title: String,
    pub album: String,
    /// The file's format, upper case ("FLAC").
    pub format: String,
    pub ready_at: Option<DateTime<Utc>>,
    pub transcoded_from: Option<String>,
    /// The source that brought it ("Soulseek", "SpotiFLAC"), when the backend named one.
    pub fetched_from: Option<String>,
    pub source_peer: Option<String>,
    pub source_file: Option<String>,
    pub verification: Option<VerificationMirror>,
    /// A heart kept a copy while the song was playing: this file stays only for that play.
    pub promoted: bool,
    /// The YouTube video it was made from, when it came from YouTube.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_id: Option<String>,
    /// The video the song played when the copy landed, which its identity was checked against: a
    /// person's choice of the song's version is served only from a copy judged against that very
    /// video.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judged_video: Option<String>,
}

/// What [`PrefetchStore::drop_misjudged`] did with a song's copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Misjudged {
    /// No copy, or one judged against the video asked for.
    Fits,
    /// Judged against another video: deleted.
    Deleted,
    /// Judged against another video, and kept: a heart or a play holds it, or the folder is not
    /// Octo's own.
    Kept,
}

impl AheadSidecar {
    /// The facts of a song that just landed at `path`.
    pub fn of(
        provider: &str,
        external_id: &str,
        path: &Path,
        song: &Song,
        fetched_from: Option<&str>,
        ready_at: DateTime<Utc>,
    ) -> Self {
        AheadSidecar {
            provider: provider.to_string(),
            external_id: external_id.to_string(),
            artist: song.artist.clone(),
            title: song.title.clone(),
            album: song.album.clone(),
            format: path
                .extension()
                .map(|e| e.to_string_lossy().to_ascii_uppercase())
                .unwrap_or_default(),
            ready_at: Some(ready_at),
            transcoded_from: song.transcoded_from.clone(),
            fetched_from: fetched_from.map(str::to_string),
            source_peer: song.source_peer.clone(),
            source_file: song.source_file.clone(),
            verification: song.verification.as_deref().map(VerificationMirror::of),
            promoted: false,
            video_id: None,
            judged_video: None,
        }
    }
}

/// The parts of AcoustID's verdict that outlive the download: what decides whether a person is
/// asked to review the song, what they are told, what their answer is sent back with, and the
/// recording it matched, which names and tags the song (NameFromMatch) and says how long the
/// recording runs (LengthOff).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VerificationMirror {
    pub verdict: String,
    pub reason: String,
    pub score: f64,
    pub threshold: f64,
    pub matched_title: Option<String>,
    pub matched_artist: Option<String>,
    pub matched_album: Option<String>,
    pub matched_year: Option<i32>,
    pub recording_id: Option<String>,
    pub deny_reason: String,
    pub tags_authoritative: bool,
    pub r#match: Option<AcoustIdRecording>,
    pub fingerprint: Option<String>,
    pub duration_seconds: i32,
    pub acoust_id: Option<String>,
    pub candidate_recording_id: Option<String>,
    pub evidence: Option<String>,
    pub kind: Option<RecordingKind>,
    pub by_length: bool,
    pub kind_certain: bool,
    pub sole: bool,
}

impl VerificationMirror {
    pub fn of(result: &VerificationResult) -> Self {
        VerificationMirror {
            verdict: result.verdict.name().to_string(),
            // A link one person's submissions make is kept as a match AcoustID was unsure of, and
            // a match named in another script or checked by names alone as a source that
            // disagreed, which every earlier release reads.
            reason: match result.reason {
                InconclusiveReason::LoneLink => InconclusiveReason::BelowThreshold,
                InconclusiveReason::OtherScript | InconclusiveReason::NamesOnly => {
                    InconclusiveReason::SourceDisagreed
                }
                other => other,
            }
            .name()
            .to_string(),
            score: result.score,
            threshold: result.threshold,
            matched_title: result.matched_title.clone(),
            matched_artist: result.matched_artist.clone(),
            matched_album: result.matched_album.clone(),
            matched_year: result.matched_year,
            recording_id: result.recording_id.clone(),
            deny_reason: result.deny_reason.clone(),
            tags_authoritative: result.tags_authoritative,
            r#match: result.r#match.clone(),
            fingerprint: result.fingerprint.clone(),
            duration_seconds: result.duration_seconds,
            acoust_id: result.acoust_id.clone(),
            candidate_recording_id: result.candidate_recording_id.clone(),
            evidence: result.evidence.clone(),
            kind: result.kind,
            by_length: result.by_length,
            kind_certain: result.kind_certain,
            sole: result.sole,
        }
    }

    /// The verdict again, without the whole AcoustID answer it was weighed from.
    pub fn to_result(&self) -> VerificationResult {
        let verdict = [
            VerificationVerdict::Confirmed,
            VerificationVerdict::Inconclusive,
            VerificationVerdict::Mismatch,
        ]
        .into_iter()
        .find(|v| v.name() == self.verdict)
        .unwrap_or_default();
        let reason = InconclusiveReason::ALL
            .into_iter()
            .find(|r| r.name() == self.reason)
            .unwrap_or_default();
        VerificationResult {
            verdict,
            reason,
            score: self.score,
            threshold: self.threshold,
            matched_title: self.matched_title.clone(),
            matched_artist: self.matched_artist.clone(),
            matched_album: self.matched_album.clone(),
            matched_year: self.matched_year,
            recording_id: self.recording_id.clone(),
            deny_reason: self.deny_reason.clone(),
            tags_authoritative: self.tags_authoritative,
            r#match: self.r#match.clone(),
            fingerprint: self.fingerprint.clone(),
            duration_seconds: self.duration_seconds,
            acoust_id: self.acoust_id.clone(),
            candidate_recording_id: self.candidate_recording_id.clone(),
            evidence: self.evidence.clone(),
            kind: self.kind,
            by_length: self.by_length,
            kind_certain: self.kind_certain,
            sole: self.sole,
            ..Default::default()
        }
    }
}

/// A song taken out of the folder by the heart that keeps it.
#[derive(Debug)]
pub struct Taken {
    /// Where the heart's copy is now.
    pub path: PathBuf,
    pub sidecar: AheadSidecar,
    /// The whole verdict, while Octo has not restarted since the song was fetched.
    pub verification: Option<Box<VerificationResult>>,
}

impl Taken {
    /// The verdict the song was fetched with: the whole one when still known, else the one its
    /// facts kept.
    pub fn verification(&self) -> Option<Box<VerificationResult>> {
        self.verification.clone().or_else(|| {
            self.sidecar
                .verification
                .as_ref()
                .map(|mirror| Box::new(mirror.to_result()))
        })
    }
}

/// What the download base and the heart chain ask of the songs fetched ahead.
pub trait PrefetchedFiles: Send + Sync {
    /// Whether the song is ready to be taken.
    fn has(&self, provider: &str, external_id: &str) -> bool;

    /// Puts the song's file at `into` for a heart to keep, with its facts, or None when there is
    /// none. A song a play got in the last 15 minutes is copied, and its file stays for that play
    /// until the sweep removes it; any other is moved out of the folder for good. Either way it
    /// is never taken again.
    fn take(&self, provider: &str, external_id: &str, into: &Path) -> Option<Taken>;

    /// Like [`Self::take`], routing filesystem reads and writes through `passes` so callers inside
    /// a gate outer loop never perform unchecked I/O into a gated root.
    fn take_with_pass(
        &self,
        provider: &str,
        external_id: &str,
        into: &Path,
        _passes: &PassSet,
    ) -> Result<Option<Taken>, GatedFsError> {
        Ok(self.take(provider, external_id, into))
    }

    /// A download put the song at `path`, its facts beside it.
    fn kept(
        &self,
        provider: &str,
        external_id: &str,
        path: &Path,
        verification: Option<Box<VerificationResult>>,
    );
}

/// The file name a song is kept under: `<provider>_<id>.<ext>`, with anything but letters,
/// digits, `-` and `_` in the id replaced.
pub fn file_name(provider: &str, external_id: &str, extension: &str) -> String {
    let safe = |text: &str| -> String {
        text.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect()
    };
    let extension = extension.trim_start_matches('.');
    format!("{}_{}.{}", safe(provider), safe(external_id), safe(extension))
}

/// Where a song's facts are kept: `<file>.json`.
pub fn sidecar_path(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_os_string();
    name.push(".");
    name.push(SIDECAR_EXTENSION);
    PathBuf::from(name)
}

/// Writes a song's facts beside it when the folder lies outside every gated root.
pub fn write_sidecar(file: &Path, sidecar: &AheadSidecar) -> std::io::Result<()> {
    let side = sidecar_path(file);
    let json = serde_json::to_vec_pretty(sidecar).map_err(std::io::Error::other)?;
    let _guard = match gated_fs::live_roots_snapshot().match_path(&side) {
        RootMatch::Outside { .. } => file.parent().map(|parent| UNROOTED.allow(parent)),
        RootMatch::Under { .. } | RootMatch::Escaped { .. } => None,
    };
    gated_fs::unrooted_write(&side, json).map_err(GatedFsError::into_io_error)
}

/// Writes a song's facts beside it through `passes` (supports both rooted and unrooted folders).
pub fn write_sidecar_with_pass(
    file: &Path,
    sidecar: &AheadSidecar,
    passes: &PassSet,
) -> Result<(), GatedFsError> {
    let side = sidecar_path(file);
    let json = serde_json::to_vec_pretty(sidecar).map_err(|source| GatedFsError::UnrootedIo {
        op: "write_sidecar_serialize",
        path: side.clone(),
        source: std::io::Error::other(source),
    })?;
    let _guard = match gated_fs::live_roots_snapshot().match_path(&side) {
        RootMatch::Outside { .. } => file.parent().map(|parent| UNROOTED.allow(parent)),
        RootMatch::Under { .. } | RootMatch::Escaped { .. } => None,
    };
    gated_fs::write(passes, &side, &json)?;
    Ok(())
}

/// Whether the folder is Octo's own: it holds the marker.
pub fn owns_folder(folder: &Path) -> bool {
    folder.join(FOLDER_MARKER).is_file()
}

/// Makes the folder Octo's own when it can: creates it with its marker when it is missing, and
/// marks it when it is there and empty. True when it is Octo's; false for a folder with other
/// files in it and no marker, which Octo never downloads into or deletes from.
/// Refuses paths under a gated root; rooted folders use [`prepare_folder_with_pass`].
pub fn prepare_folder(folder: &Path) -> std::io::Result<bool> {
    if !matches!(
        gated_fs::live_roots_snapshot().match_path(folder),
        RootMatch::Outside { .. }
    ) {
        return Err(GatedFsError::UnrootedRefused {
            path: folder.to_path_buf(),
            reason: "prefetch folder lies under a gated root; use prepare_folder_with_pass",
        }
        .into_io_error());
    }
    if owns_folder(folder) {
        return Ok(true);
    }
    if folder.is_dir() && std::fs::read_dir(folder)?.next().is_some() {
        return Ok(false);
    }
    let _guard = UNROOTED.allow(folder);
    gated_fs::unrooted_create_dir_all(folder).map_err(GatedFsError::into_io_error)?;
    gated_fs::unrooted_write(folder.join(FOLDER_MARKER), b"").map_err(GatedFsError::into_io_error)?;
    Ok(true)
}

/// Makes `folder` Octo's own through `passes`, supporting folders inside a gated root without
/// writing to an unverified mount point.
pub fn prepare_folder_with_pass(folder: &Path, passes: &PassSet) -> Result<bool, GatedFsError> {
    let _guard = match gated_fs::live_roots_snapshot().match_path(folder) {
        RootMatch::Outside { .. } => Some(UNROOTED.allow(folder)),
        RootMatch::Under { .. } | RootMatch::Escaped { .. } => None,
    };
    if gated_fs::is_file(passes, folder.join(FOLDER_MARKER))? {
        return Ok(true);
    }
    if gated_fs::is_dir(passes, folder)? && !gated_fs::read_dir(passes, folder)?.is_empty() {
        return Ok(false);
    }
    gated_fs::create_dir_all(passes, folder)?;
    gated_fs::write(passes, folder.join(FOLDER_MARKER), b"")?;
    Ok(true)
}

fn key(provider: &str, external_id: &str) -> String {
    format!("{provider}:{external_id}")
}

#[derive(Debug, Clone)]
struct Entry {
    path: PathBuf,
    size: u64,
    last_used: DateTime<Utc>,
    ready_at: DateTime<Utc>,
    artist: String,
    title: String,
    /// A heart kept a copy: offered to no new play, and deleted once nobody played it lately.
    promoted: bool,
    /// When a play last got this file, since Octo started.
    served: Option<DateTime<Utc>>,
    verification: Option<Box<VerificationResult>>,
    /// The file the source delivered, as its facts name it.
    source_file: Option<String>,
    /// The YouTube video it was made from, when it came from YouTube.
    video_id: Option<String>,
    /// The video its identity was checked against when it landed.
    judged_video: Option<String>,
    /// Hearts and plays holding it as what they heard: no sweep removes it meanwhile. Kept in
    /// memory; a hold takes its copies again at start.
    holders: HashSet<String>,
}

#[derive(Default)]
struct State {
    /// The folder the index was read from, once it has been.
    read_from: Option<PathBuf>,
    /// Keeps an unrooted prefetch folder on `UNROOTED` while the store points at it.
    unrooted_guard: Option<UnrootedGuard<'static>>,
    entries: HashMap<String, Entry>,
    /// Songs whose copy changed under this lock, stamped once it is let go.
    pending_stamps: Vec<String>,
}

/// One song ready in the folder, for the dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadySong {
    pub key: String,
    pub artist: String,
    pub title: String,
    pub size: u64,
}

/// What the index knows of one ready song, read without looking at the disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyRecord {
    pub path: PathBuf,
    pub size: u64,
    /// The file's length as its check measured it, when it did.
    pub seconds: Option<i32>,
    pub promoted: bool,
    pub judged_video: Option<String>,
    pub ready_at: DateTime<Utc>,
}

/// Told, after the index's lock is let go, the external ids whose ready copy appeared or went.
pub type ChangedHook = Arc<dyn Fn(&[String]) + Send + Sync>;

/// The index of songs fetched ahead.
pub struct PrefetchStore {
    folder: FolderFn,
    clock: Clock,
    state: Mutex<State>,
    changed: std::sync::OnceLock<ChangedHook>,
    gate_parts: std::sync::OnceLock<GateParts>,
}

impl PrefetchStore {
    pub fn new(folder: FolderFn, clock: Clock) -> Self {
        PrefetchStore {
            folder,
            clock,
            state: Mutex::new(State::default()),
            changed: std::sync::OnceLock::new(),
            gate_parts: std::sync::OnceLock::new(),
        }
    }

    /// Wires the placement gate parts so sweeps and cleanup of a rooted prefetch folder check the
    /// root before deleting. Once only.
    pub fn set_gate_parts(&self, parts: GateParts) {
        let _ = self.gate_parts.set(parts);
    }

    /// Tells `hook` the songs whose ready copy appeared or went. Once only.
    pub fn on_changed(&self, hook: ChangedHook) {
        let _ = self.changed.set(hook);
    }

    /// Whether the stamp hook was given.
    #[cfg(test)]
    pub(crate) fn has_on_changed(&self) -> bool {
        self.changed.get().is_some()
    }

    /// Tells the hook the songs under `keys` (`provider:id`) changed. Called with no lock held.
    fn stamp(&self, keys: Vec<String>) {
        if keys.is_empty() {
            return;
        }
        let Some(hook) = self.changed.get() else {
            return;
        };
        let ids: Vec<String> = keys
            .iter()
            .filter_map(|key| key.split_once(':').map(|(_, id)| id.to_string()))
            .collect();
        hook(&ids);
    }

    /// The index's record of a song, read without looking at the disk (rows read this; plays
    /// check the file).
    pub fn record(&self, provider: &str, external_id: &str) -> Option<ReadyRecord> {
        let state = self.current();
        let entry = state.entries.get(&key(provider, external_id))?;
        Some(ReadyRecord {
            path: entry.path.clone(),
            size: entry.size,
            seconds: entry
                .verification
                .as_ref()
                .map(|verification| verification.duration_seconds)
                .filter(|seconds| *seconds > 0),
            promoted: entry.promoted,
            judged_video: entry.judged_video.clone(),
            ready_at: entry.ready_at,
        })
    }

    /// Takes the keys stamped under the lock; call with the guard dropped.
    fn flush_stamps(&self) {
        let keys = std::mem::take(&mut self.state.lock().pending_stamps);
        self.stamp(keys);
    }

    /// The folder the songs are kept in now.
    pub fn folder(&self) -> PathBuf {
        (self.folder)()
    }

    /// The state, read from the folder first when it has not been yet, or the folder changed.
    fn current(&self) -> parking_lot::MutexGuard<'_, State> {
        let folder = self.folder();
        let mut state = self.state.lock();
        if state.read_from.as_deref() != Some(folder.as_path()) {
            let before: Vec<String> = state.entries.keys().cloned().collect();
            let rooted = self
                .gate_parts
                .get()
                .and_then(|parts| parts.gate.root_of(&folder))
                .is_some()
                || !matches!(
                    gated_fs::live_roots_snapshot().match_path(&folder),
                    RootMatch::Outside { .. }
                );
            state.unrooted_guard = if rooted {
                None
            } else {
                Some(UNROOTED.allow(&folder))
            };
            state.entries = read_folder(&folder, !rooted);
            let first_read = state.read_from.is_none();
            state.read_from = Some(folder);
            if !first_read {
                // Another folder: every song of either one changed. Stamped off this lock by
                // the next caller that lets it go.
                let mut keys = before;
                keys.extend(state.entries.keys().cloned());
                state.pending_stamps.extend(keys);
            }
            if !state.entries.is_empty() {
                info!(
                    "Songs downloaded ahead ready in {}: {}",
                    state.read_from.as_deref().unwrap_or(Path::new("")).display(),
                    state.entries.len()
                );
            }
        }
        state
    }

    /// The ready file of a song, or None when there is none (or a heart has taken it).
    pub fn ready(&self, provider: &str, external_id: &str) -> Option<PathBuf> {
        let mut state = self.current();
        let key = key(provider, external_id);
        let entry = state.entries.get(&key)?;
        if entry.promoted {
            return None;
        }
        let path = entry.path.clone();
        if path.is_file() {
            return Some(path);
        }
        // Removed from outside Octo: forgotten, and its song stamped once the lock goes.
        state.entries.remove(&key);
        state.pending_stamps.push(key);
        drop(state);
        self.flush_stamps();
        None
    }

    /// Whether the song is ready.
    pub fn is_ready(&self, provider: &str, external_id: &str) -> bool {
        self.ready(provider, external_id).is_some()
    }

    /// The song was played: it is kept as long as the newest songs.
    pub fn touch(&self, provider: &str, external_id: &str) {
        let now = self.clock.now();
        let path = {
            let mut state = self.current();
            let Some(entry) = state.entries.get_mut(&key(provider, external_id)) else {
                return;
            };
            entry.last_used = now;
            entry.served = Some(now);
            entry.path.clone()
        };
        set_modified(&sidecar_path(&path), now);
    }

    /// Adds a song whose file and facts are already in the folder, unless it is known.
    pub fn adopt(&self, path: &Path) {
        let mut state = self.current();
        if let Some((key, entry)) = read_entry(path)
            && !state.entries.contains_key(&key)
        {
            state.entries.insert(key.clone(), entry);
            state.pending_stamps.push(key);
        }
        drop(state);
        self.flush_stamps();
    }

    /// How many songs are ready, and their size in bytes (kept copies included, which still take
    /// their space).
    pub fn sizes(&self) -> (usize, u64) {
        let state = self.current();
        (
            state.entries.values().filter(|e| !e.promoted).count(),
            state.entries.values().map(|e| e.size).sum(),
        )
    }

    /// Every song ready, newest first.
    pub fn songs(&self) -> Vec<ReadySong> {
        let state = self.current();
        let mut songs: Vec<(&String, &Entry)> = state.entries.iter().filter(|(_, e)| !e.promoted).collect();
        songs.sort_by(|a, b| b.1.ready_at.cmp(&a.1.ready_at).then_with(|| a.0.cmp(b.0)));
        songs
            .into_iter()
            .map(|(key, entry)| ReadySong {
                key: key.clone(),
                artist: entry.artist.clone(),
                title: entry.title.clone(),
                size: entry.size,
            })
            .collect()
    }

    /// Deletes every song in the folder but those played in the last 15 minutes. Answers how
    /// many went. Nothing goes from a folder that is not Octo's own.
    pub fn clear(&self) -> usize {
        let now = self.clock.now();
        let mut state = self.current();
        if !state.read_from.as_deref().is_some_and(owns_folder) {
            return 0;
        }
        let gone: Vec<String> = state
            .entries
            .iter()
            .filter(|(_, entry)| now - entry.last_used >= IN_USE_FOR && entry.holders.is_empty())
            .map(|(key, _)| key.clone())
            .collect();
        for key in &gone {
            if let Some(entry) = state.entries.remove(key) {
                delete(&entry.path);
            }
        }
        state.pending_stamps.extend(gone.iter().cloned());
        drop(state);
        self.flush_stamps();
        gone.len()
    }

    /// Deletes the songs nobody played for `keep_days` (and a copy a heart kept, once nobody
    /// played it lately), then the least lately played until the folder holds at most
    /// `cap_bytes`. A song played in the last 15 minutes always stays, and nothing goes from a
    /// folder that is not Octo's own. Answers how many went.
    pub fn sweep(&self, keep_days: i64, cap_bytes: u64) -> usize {
        let now = self.clock.now();
        let mut state = self.current();
        if !state.read_from.as_deref().is_some_and(owns_folder) {
            return 0;
        }
        let mut by_use: Vec<(String, DateTime<Utc>, u64, bool, bool)> = state
            .entries
            .iter()
            .map(|(key, entry)| {
                (
                    key.clone(),
                    entry.last_used,
                    entry.size,
                    entry.promoted,
                    !entry.holders.is_empty(),
                )
            })
            .collect();
        by_use.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let mut total: u64 = by_use.iter().map(|(_, _, size, _, _)| size).sum();
        let mut gone = 0;
        for (key, last_used, size, promoted, held) in by_use {
            // A copy held as what someone heard stays until they let it go.
            if now - last_used < IN_USE_FOR || held {
                continue;
            }
            let stale = promoted || now - last_used >= Duration::days(keep_days);
            if !stale && total <= cap_bytes {
                continue;
            }
            if let Some(entry) = state.entries.remove(&key) {
                delete(&entry.path);
                total = total.saturating_sub(size);
                gone += 1;
                state.pending_stamps.push(key);
            }
        }
        drop(state);
        self.flush_stamps();
        if gone > 0 {
            info!("Deleted {gone} songs downloaded ahead that were not played");
        }
        gone
    }

    /// Like [`Self::sweep`], checking the gate and deleting through `gated_fs` whenever the
    /// prefetch folder lives under a gated root. Returns 0 without touching the disk when the
    /// root is unavailable.
    pub async fn sweep_gated(&self, keep_days: i64, cap_bytes: u64) -> usize {
        let folder = (self.folder)();
        let target = self
            .gate_parts
            .get()
            .and_then(|parts| parts.gate.root_of(&folder));
        let (Some(target), Some(gate_parts)) = (target, self.gate_parts.get().cloned()) else {
            return self.sweep(keep_days, cap_bytes);
        };

        let now = self.clock.now();
        let (sweep_folder, candidates): (PathBuf, Vec<(String, PathBuf)>) = {
            let state = self.current();
            let Some(sweep_folder) = state.read_from.clone() else {
                return 0;
            };
            let mut by_use: Vec<(String, PathBuf, DateTime<Utc>, u64, bool, bool)> = state
                .entries
                .iter()
                .map(|(key, entry)| {
                    (
                        key.clone(),
                        entry.path.clone(),
                        entry.last_used,
                        entry.size,
                        entry.promoted,
                        !entry.holders.is_empty(),
                    )
                })
                .collect();
            by_use.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
            let mut total: u64 = by_use.iter().map(|(_, _, _, size, _, _)| size).sum();
            let mut due = Vec::new();
            for (key, path, last_used, size, promoted, held) in by_use {
                if now - last_used < IN_USE_FOR || held {
                    continue;
                }
                let stale = promoted || now - last_used >= Duration::days(keep_days);
                if !stale && total <= cap_bytes {
                    continue;
                }
                total = total.saturating_sub(size);
                due.push((key, path));
            }
            (sweep_folder, due)
        };

        if candidates.is_empty() {
            return 0;
        }

        let gate = Arc::clone(&gate_parts.gate);
        let cancel = GateCancel::none();
        let deleted: Vec<String> = gate_parts
            .spawner
            .run_top(move |mut unlocked| async move {
                let mut state = ();
                match gate
                    .outer_loop(
                        &mut unlocked,
                        TargetSet::single(target),
                        &cancel,
                        &mut state,
                        move |_locks, passes, _state| {
                            let sweep_folder = sweep_folder.clone();
                            let candidates = candidates.clone();
                            Box::pin(async move {
                                if !gated_fs::is_file(passes, sweep_folder.join(FOLDER_MARKER))? {
                                    return Ok(Vec::new());
                                }
                                let mut removed = Vec::new();
                                for (key, path) in candidates {
                                    match gated_fs::remove_file(passes, &path) {
                                        Ok(()) => {}
                                        Err(err) if err.is_not_found() => {}
                                        Err(err) => return Err(Exit::from(err)),
                                    }
                                    let side = sidecar_path(&path);
                                    match gated_fs::remove_file(passes, &side) {
                                        Ok(()) => {}
                                        Err(err) if err.is_not_found() => {}
                                        Err(err) => return Err(Exit::from(err)),
                                    }
                                    removed.push(key);
                                }
                                Ok(removed)
                            })
                        },
                    )
                    .await
                {
                    LoopOutcome::Done(removed) => removed,
                    LoopOutcome::GateClosed(_)
                    | LoopOutcome::GateCancelled
                    | LoopOutcome::TakenBack
                    | LoopOutcome::JudgedError(_) => Vec::new(),
                }
            })
            .await;

        if deleted.is_empty() {
            return 0;
        }
        let mut state = self.state.lock();
        let mut gone = 0;
        for key in deleted {
            if state.entries.remove(&key).is_some() {
                state.pending_stamps.push(key);
                gone += 1;
            }
        }
        drop(state);
        self.flush_stamps();
        if gone > 0 {
            info!("Deleted {gone} songs downloaded ahead that were not played");
        }
        gone
    }

    /// Whether the folder holds more than `cap_bytes`.
    pub fn over(&self, cap_bytes: u64) -> bool {
        self.sizes().1 > cap_bytes
    }

    /// When the song under `key` (`provider:id`) was made ready and the file its source
    /// delivered: what a play of it heard.
    pub fn copy_identity(
        &self,
        provider: &str,
        external_id: &str,
    ) -> Option<(DateTime<Utc>, Option<String>)> {
        let state = self.current();
        let entry = state.entries.get(&key(provider, external_id))?;
        Some((entry.ready_at, entry.source_file.clone()))
    }

    /// The file under `key` (`provider:id`) when it is still the copy that was heard: made ready
    /// at `ready_at` from `source_file`. A later fetch under the same key is another copy.
    pub fn copy_of(
        &self,
        key: &str,
        ready_at: Option<DateTime<Utc>>,
        source_file: Option<&str>,
    ) -> Option<PathBuf> {
        let state = self.current();
        let entry = state.entries.get(key)?;
        if Some(entry.ready_at) != ready_at || entry.source_file.as_deref() != source_file {
            return None;
        }
        entry.path.is_file().then(|| entry.path.clone())
    }

    /// The YouTube video the copy under `key` was made from, while it is still the copy made
    /// ready at `ready_at` from `source_file`; None for a copy from any other source.
    pub fn copy_video(
        &self,
        key: &str,
        ready_at: Option<DateTime<Utc>>,
        source_file: Option<&str>,
    ) -> Option<String> {
        let state = self.current();
        let entry = state.entries.get(key)?;
        if Some(entry.ready_at) != ready_at || entry.source_file.as_deref() != source_file {
            return None;
        }
        entry.video_id.clone()
    }

    /// Holds the copy under `key` as what `holder` heard; false when there is none.
    pub fn hold(&self, key: &str, holder: &str) -> bool {
        let mut state = self.current();
        match state.entries.get_mut(key) {
            Some(entry) => {
                entry.holders.insert(holder.to_string());
                true
            }
            None => false,
        }
    }

    /// Lets go of `holder`'s hold on the copy under `key`.
    pub fn release(&self, key: &str, holder: &str) {
        if let Some(entry) = self.current().entries.get_mut(key) {
            entry.holders.remove(holder);
        }
    }

    /// The video the song's copy was judged against when it landed.
    pub fn judged_video(&self, provider: &str, external_id: &str) -> Option<String> {
        self.current()
            .entries
            .get(&key(provider, external_id))
            .and_then(|entry| entry.judged_video.clone())
    }

    /// Deletes the song's copy when it was judged against another video than `video` (a play on
    /// it then gets `Gone` and starts again, so no play mixes two files), unless a heart or a play
    /// holds it, which keeps it, unserved, until it is let go. Nothing goes from a folder that is
    /// not Octo's own.
    pub fn drop_misjudged(&self, provider: &str, external_id: &str, video: &str) -> Misjudged {
        let mut state = self.current();
        let key = key(provider, external_id);
        let Some(entry) = state.entries.get(&key) else {
            return Misjudged::Fits;
        };
        if entry.judged_video.as_deref() == Some(video) {
            return Misjudged::Fits;
        }
        if !entry.holders.is_empty() || !state.read_from.as_deref().is_some_and(owns_folder) {
            return Misjudged::Kept;
        }
        if let Some(entry) = state.entries.remove(&key) {
            delete(&entry.path);
            info!(
                "Deleted the copy of {key} downloaded ahead: it was checked against another version than the one chosen"
            );
            state.pending_stamps.push(key);
        }
        drop(state);
        self.flush_stamps();
        Misjudged::Deleted
    }
}

impl PrefetchedFiles for PrefetchStore {
    fn has(&self, provider: &str, external_id: &str) -> bool {
        self.is_ready(provider, external_id)
    }

    fn take(&self, provider: &str, external_id: &str, into: &Path) -> Option<Taken> {
        let now = self.clock.now();
        let mut state = self.current();
        let key = key(provider, external_id);
        let entry = state.entries.get(&key).filter(|e| !e.promoted)?.clone();
        if !entry.path.is_file() {
            state.entries.remove(&key);
            state.pending_stamps.push(key);
            drop(state);
            self.flush_stamps();
            return None;
        }
        let _into_guard = match gated_fs::live_roots_snapshot().match_path(into) {
            RootMatch::Outside { .. } => into.parent().map(|parent| UNROOTED.allow(parent)),
            RootMatch::Under { .. } | RootMatch::Escaped { .. } => None,
        };
        let side = sidecar_path(&entry.path);
        let mut sidecar = std::fs::read(&side)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<AheadSidecar>(&bytes).ok())
            .unwrap_or_default();
        if entry.served.is_some_and(|served| now - served < IN_USE_FOR) || !entry.holders.is_empty() {
            // Playing now: the heart gets a copy of its own, since its tags are written in place,
            // and this file stays as it is for the play.
            if let Err(e) = gated_fs::transition_copy_to_prefetch_staging(&entry.path, into) {
                warn!("Could not copy {} for a heart: {e}", entry.path.display());
                return None;
            }
            sidecar.promoted = true;
            let _ = write_sidecar(&entry.path, &sidecar);
            set_modified(&side, entry.last_used);
            if let Some(kept) = state.entries.get_mut(&key) {
                kept.promoted = true;
            }
            sidecar.promoted = false;
        } else {
            if let Err(e) = gated_fs::transition_move_to_prefetch_staging(&entry.path, into) {
                warn!("Could not move {} for a heart: {e}", entry.path.display());
                return None;
            }
            let _ = gated_fs::unrooted_remove_file(&side);
            state.entries.remove(&key);
        }
        // Offered to no new play now (promoted or moved out): what rows serve changed.
        state.pending_stamps.push(key);
        drop(state);
        self.flush_stamps();
        Some(Taken {
            path: into.to_path_buf(),
            sidecar,
            verification: entry.verification,
        })
    }

    fn take_with_pass(
        &self,
        provider: &str,
        external_id: &str,
        into: &Path,
        passes: &PassSet,
    ) -> Result<Option<Taken>, GatedFsError> {
        let now = self.clock.now();
        let mut state = self.current();
        let key = key(provider, external_id);
        let Some(entry) = state.entries.get(&key).filter(|e| !e.promoted).cloned() else {
            return Ok(None);
        };
        if !gated_fs::is_file(passes, &entry.path)? {
            state.entries.remove(&key);
            state.pending_stamps.push(key);
            drop(state);
            self.flush_stamps();
            return Ok(None);
        }
        let _into_guard = match gated_fs::live_roots_snapshot().match_path(into) {
            RootMatch::Outside { .. } => into.parent().map(|parent| UNROOTED.allow(parent)),
            RootMatch::Under { .. } | RootMatch::Escaped { .. } => None,
        };
        let side = sidecar_path(&entry.path);
        let mut sidecar = match gated_fs::read(passes, &side) {
            Ok(bytes) => serde_json::from_slice::<AheadSidecar>(&bytes).unwrap_or_default(),
            Err(err) if err.is_not_found() => AheadSidecar::default(),
            Err(err) => return Err(err),
        };
        if entry.served.is_some_and(|served| now - served < IN_USE_FOR) || !entry.holders.is_empty() {
            gated_fs::copy(passes, &entry.path, into)?;
            sidecar.promoted = true;
            let _ = write_sidecar_with_pass(&entry.path, &sidecar, passes);
            let _ = gated_fs::set_modified(passes, &side, SystemTime::from(entry.last_used));
            if let Some(kept) = state.entries.get_mut(&key) {
                kept.promoted = true;
            }
            sidecar.promoted = false;
        } else {
            move_file_with_pass(&entry.path, into, passes)?;
            match gated_fs::remove_file(passes, &side) {
                Ok(()) => {}
                Err(err) if err.is_not_found() => {}
                Err(err) => {
                    warn!("Could not remove sidecar {}: {err}", side.display());
                }
            }
            state.entries.remove(&key);
        }
        state.pending_stamps.push(key);
        drop(state);
        self.flush_stamps();
        Ok(Some(Taken {
            path: into.to_path_buf(),
            sidecar,
            verification: entry.verification,
        }))
    }

    fn kept(
        &self,
        provider: &str,
        external_id: &str,
        path: &Path,
        verification: Option<Box<VerificationResult>>,
    ) {
        let mut state = self.current();
        // Read back from the folder, so what is indexed is what a restart would find.
        let Some((_, mut entry)) = read_entry(path) else {
            warn!(
                "A song downloaded ahead is not where it was put: {}",
                path.display()
            );
            return;
        };
        entry.verification = verification;
        // Ready now counts as played now: a new song is kept as long as the newest.
        let now = self.clock.now();
        entry.last_used = now;
        set_modified(&sidecar_path(path), now);
        let key = key(provider, external_id);
        state.entries.insert(key.clone(), entry);
        state.pending_stamps.push(key);
        drop(state);
        self.flush_stamps();
    }
}

/// A gated rename, or a gated copy and delete across file systems. Never overwrites an existing file.
fn move_file_with_pass(from: &Path, to: &Path, passes: &PassSet) -> Result<(), GatedFsError> {
    if gated_fs::exists(passes, to)? {
        return Err(GatedFsError::UnrootedIo {
            op: "move_file_with_pass",
            path: to.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} already exists", to.display()),
            ),
        });
    }
    match gated_fs::rename(passes, from, to) {
        Ok(_) => Ok(()),
        Err(err) if err.is_cross_device() => {
            gated_fs::copy(passes, from, to)?;
            gated_fs::remove_file(passes, from)
        }
        Err(err) => Err(err),
    }
}

/// The index of a folder: every song with its facts beside it. In an unrooted folder that is
/// Octo's own, a song file without facts is one whose download never finished, and facts without a
/// file belong to a song already gone; both are deleted. Rooted folders defer cleanup to gated
/// sweeps so reading the index never mutates a gated root without a pass.
fn read_folder(folder: &Path, allow_unrooted_cleanup: bool) -> HashMap<String, Entry> {
    let mut entries = HashMap::new();
    let Ok(listing) = std::fs::read_dir(folder) else {
        return entries;
    };
    let ours = allow_unrooted_cleanup && owns_folder(folder);
    let files: Vec<PathBuf> = listing
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    for path in &files {
        let is_sidecar = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(SIDECAR_EXTENSION));
        if is_sidecar {
            let audio = path.with_extension("");
            if ours && is_kept_name(&audio) && !audio.is_file() {
                debug!(
                    "Removing facts of a song no longer downloaded ahead: {}",
                    path.display()
                );
                let _ = gated_fs::unrooted_remove_file(path);
            }
            continue;
        }
        if !is_kept_name(path) {
            continue;
        }
        match read_entry(path) {
            Some((key, entry)) => {
                entries.insert(key, entry);
            }
            None if ours => {
                info!(
                    "Removing a song whose download ahead never finished: {}",
                    path.display()
                );
                let _ = gated_fs::unrooted_remove_file(path);
            }
            None => {}
        }
    }
    entries
}

/// Whether a file is named the way songs are kept here: `<provider>_<id>.<audio extension>`.
fn is_kept_name(path: &Path) -> bool {
    let named = path
        .file_name()
        .is_some_and(|name| name.to_string_lossy().contains('_'));
    let audio = path.extension().is_some_and(|e| {
        ["flac", "mp3", "m4a", "ogg", "opus", "wav"]
            .iter()
            .any(|known| e.eq_ignore_ascii_case(known))
    });
    named && audio
}

/// One song from its file and its facts, or None when its facts are missing or unreadable.
fn read_entry(path: &Path) -> Option<(String, Entry)> {
    let side = sidecar_path(path);
    let sidecar: AheadSidecar = serde_json::from_slice(&std::fs::read(&side).ok()?).ok()?;
    if sidecar.provider.is_empty() || sidecar.external_id.is_empty() {
        return None;
    }
    let size = std::fs::metadata(path).ok()?.len();
    let last_used = std::fs::metadata(&side)
        .and_then(|m| m.modified())
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(|_| Utc::now());
    let ready_at = sidecar.ready_at.unwrap_or(last_used);
    Some((
        key(&sidecar.provider, &sidecar.external_id),
        Entry {
            path: path.to_path_buf(),
            size,
            last_used,
            ready_at,
            artist: sidecar.artist,
            title: sidecar.title,
            promoted: sidecar.promoted,
            served: None,
            verification: None,
            source_file: sidecar.source_file,
            video_id: sidecar.video_id,
            judged_video: sidecar.judged_video,
            holders: HashSet::new(),
        },
    ))
}

fn delete(path: &Path) {
    match gated_fs::unrooted_remove_file(path) {
        Ok(()) => {}
        Err(err) if err.is_not_found() => {}
        Err(err) => warn!("Could not delete {}: {err}", path.display()),
    }
    let _ = gated_fs::unrooted_remove_file(sidecar_path(path));
}

fn set_modified(path: &Path, at: DateTime<Utc>) {
    if matches!(
        gated_fs::live_roots_snapshot().match_path(path),
        RootMatch::Outside { .. }
    ) {
        let _ = gated_fs::unrooted_set_modified(path, SystemTime::from(at));
    }
}

/// Free bytes on the disk that holds `folder` (or its nearest folder that exists), or None when
/// it cannot be read.
pub fn free_bytes(folder: &Path) -> Option<u64> {
    let existing = folder.ancestors().find(|dir| dir.is_dir())?;
    disk_free(existing)
}

#[cfg(unix)]
fn disk_free(dir: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(dir).ok()?;
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

#[cfg(not(unix))]
fn disk_free(_: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct World {
        dir: tempfile::TempDir,
        now: Arc<Mutex<DateTime<Utc>>>,
        store: PrefetchStore,
    }

    fn world() -> World {
        let dir = tempfile::tempdir().expect("a temp dir");
        let now = Arc::new(Mutex::new(Utc::now()));
        let folder = dir.path().join("prefetch");
        assert!(prepare_folder(&folder).expect("the folder"));
        let clock_now = Arc::clone(&now);
        let store = PrefetchStore::new(
            Arc::new(move || folder.clone()),
            Clock::new(move || *clock_now.lock()),
        );
        World { dir, now, store }
    }

    impl World {
        fn folder(&self) -> PathBuf {
            self.dir.path().join("prefetch")
        }

        /// A song as a download leaves it: the file, then its facts.
        fn put(&self, id: &str, bytes: usize) -> PathBuf {
            let path = self.folder().join(file_name("soulseek", id, "flac"));
            std::fs::write(&path, vec![0u8; bytes]).expect("the file");
            let song = Song {
                artist: "Artist".into(),
                title: format!("Song {id}"),
                transcoded_from: None,
                verification: Some(Box::new(VerificationResult {
                    verdict: VerificationVerdict::Inconclusive,
                    reason: InconclusiveReason::LengthOff,
                    duration_seconds: 201,
                    r#match: Some(AcoustIdRecording::new(
                        "rec-1",
                        "Song",
                        ["Artist"],
                        Some("Album"),
                        Some(1999),
                    )),
                    ..Default::default()
                })),
                ..Default::default()
            };
            let sidecar = AheadSidecar::of("soulseek", id, &path, &song, Some("SpotiFLAC"), *self.now.lock());
            write_sidecar(&path, &sidecar).expect("the facts");
            self.store.kept("soulseek", id, &path, None);
            path
        }

        fn later(&self, by: Duration) {
            *self.now.lock() += by;
        }

        fn staging(&self, name: &str) -> PathBuf {
            let dir = self.dir.path().join("staging");
            std::fs::create_dir_all(&dir).expect("staging");
            dir.join(name)
        }
    }

    #[test]
    fn a_lone_link_is_kept_as_a_match_acoust_id_was_unsure_of() {
        let lone = VerificationResult {
            reason: InconclusiveReason::LoneLink,
            recording_id: Some("rec-1".into()),
            candidate_recording_id: Some("rec-1".into()),
            ..Default::default()
        };
        let mirror = VerificationMirror::of(&lone);
        assert_eq!(mirror.reason, "BelowThreshold");
        let back = mirror.to_result();
        assert_eq!(back.reason, InconclusiveReason::BelowThreshold);
        assert_eq!(back.candidate_recording_id.as_deref(), Some("rec-1"));
    }

    #[test]
    fn the_index_is_read_from_the_folder_and_half_written_songs_are_removed() {
        let w = world();
        let kept = w.put("a", 10);
        let partial = w.folder().join(file_name("soulseek", "b", "flac"));
        std::fs::write(&partial, [1, 2, 3]).expect("a partial file");
        let orphan = sidecar_path(&w.folder().join(file_name("soulseek", "c", "flac")));
        std::fs::write(&orphan, b"{}").expect("orphan facts");

        // A store started over the same folder, as after a restart.
        let folder = w.folder();
        let fresh = PrefetchStore::new(Arc::new(move || folder.clone()), Clock::system());
        assert_eq!(fresh.ready("soulseek", "a"), Some(kept.clone()));
        assert_eq!(fresh.sizes(), (1, 10));
        assert!(!partial.exists(), "a file with no facts never finished");
        assert!(!orphan.exists(), "facts with no file belong to nothing");
        assert!(fresh.ready("soulseek", "b").is_none());
    }

    #[test]
    fn a_file_not_named_as_songs_are_kept_is_left_alone() {
        let w = world();
        let theirs = w.folder().join("Notes.txt");
        let song = w.folder().join("01 Song.flac");
        let settings = w.folder().join("settings.json");
        std::fs::write(&theirs, b"mine").expect("a file");
        std::fs::write(&song, b"mine").expect("a file");
        std::fs::write(&settings, b"{}").expect("a file");
        let folder = w.folder();
        let fresh = PrefetchStore::new(Arc::new(move || folder.clone()), Clock::system());
        assert_eq!(fresh.sizes(), (0, 0));
        assert!(theirs.exists() && song.exists() && settings.exists());
    }

    #[test]
    fn a_non_empty_folder_without_the_marker_keeps_every_file() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let folder = dir.path().to_path_buf();
        // As the config folder looks: settings, state files, and files named like ours.
        let files = [
            "settings.json",
            "external-ids.json",
            "downloads-history.json",
            "soulseek_abc.flac",
            "soulseek_gone.flac.json",
        ];
        for name in files {
            std::fs::write(folder.join(name), b"{}").expect("a file");
        }
        assert!(!prepare_folder(&folder).expect("read"), "not Octo's to fill");
        let within = folder.clone();
        let store = PrefetchStore::new(Arc::new(move || within.clone()), Clock::system());
        assert_eq!(store.sizes(), (0, 0));
        assert_eq!(store.sweep(1, 0), 0);
        assert_eq!(store.clear(), 0);
        for name in files {
            assert!(folder.join(name).exists(), "{name}");
        }
        assert!(!folder.join(FOLDER_MARKER).exists());
    }

    #[test]
    fn a_missing_or_empty_folder_becomes_octos_own() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let missing = dir.path().join("new/prefetch");
        assert!(prepare_folder(&missing).expect("made"));
        assert!(owns_folder(&missing));
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty).expect("a folder");
        assert!(prepare_folder(&empty).expect("marked"));
        assert!(owns_folder(&empty));
    }

    #[test]
    fn a_taken_song_moves_out_with_its_facts() {
        let w = world();
        let path = w.put("a", 10);
        w.later(Duration::minutes(20));
        let into = w.staging("a.flac");
        let taken = w.store.take("soulseek", "a", &into).expect("taken");
        assert_eq!(taken.path, into);
        assert!(into.is_file() && !path.exists());
        assert_eq!(taken.sidecar.fetched_from.as_deref(), Some("SpotiFLAC"));
        assert_eq!(taken.sidecar.format, "FLAC");
        let verdict = taken.verification().expect("the verdict");
        assert!(verdict.needs_review());
        assert_eq!(verdict.duration_seconds, 201);
        // The recording it matched survives the restart that drops the whole verdict.
        assert_eq!(verdict.r#match.as_ref().map(|m| m.title.as_str()), Some("Song"));
        assert!(!sidecar_path(&path).exists());
        assert!(w.store.ready("soulseek", "a").is_none());
        assert!(
            w.store.take("soulseek", "a", &w.staging("again.flac")).is_none(),
            "taken once"
        );
    }

    #[test]
    fn a_song_playing_now_is_copied_for_the_heart_and_stays_for_the_play() {
        let w = world();
        let path = w.put("a", 10);
        w.store.touch("soulseek", "a");
        let into = w.staging("a.flac");
        let taken = w.store.take("soulseek", "a", &into).expect("taken");
        assert!(into.is_file(), "the heart's own copy");
        assert!(path.is_file(), "the playing file stays");
        assert!(!taken.sidecar.promoted);
        assert!(w.store.ready("soulseek", "a").is_none(), "offered to no new play");
        assert!(
            w.store.take("soulseek", "a", &w.staging("b.flac")).is_none(),
            "taken once"
        );
        // Kept as kept after a restart, and gone once nobody played it lately.
        let folder = w.folder();
        let now = Arc::clone(&w.now);
        let fresh = PrefetchStore::new(Arc::new(move || folder.clone()), Clock::new(move || *now.lock()));
        assert!(fresh.ready("soulseek", "a").is_none());
        assert_eq!(w.store.sweep(30, u64::MAX), 0, "still in use");
        w.later(Duration::minutes(16));
        assert_eq!(w.store.sweep(30, u64::MAX), 1);
        assert!(!path.exists());
    }

    #[test]
    fn the_sweep_deletes_unplayed_songs_after_keep_days() {
        let w = world();
        let old = w.put("old", 10);
        w.later(Duration::days(20));
        let young = w.put("young", 10);
        w.later(Duration::days(11));
        assert_eq!(w.store.sweep(30, u64::MAX), 1);
        assert!(!old.exists() && !sidecar_path(&old).exists());
        assert!(young.exists());
    }

    #[test]
    fn the_sweep_deletes_the_least_lately_played_until_under_the_cap() {
        let w = world();
        let first = w.put("first", 100);
        w.later(Duration::hours(1));
        let second = w.put("second", 100);
        w.later(Duration::hours(1));
        let third = w.put("third", 100);
        w.later(Duration::hours(1));
        // Played again, so it is the newest.
        w.store.touch("soulseek", "first");
        w.later(Duration::hours(1));
        assert_eq!(w.store.sweep(30, 200), 1);
        assert!(first.exists() && third.exists());
        assert!(!second.exists());
        assert_eq!(w.store.sizes(), (2, 200));
    }

    #[test]
    fn a_song_played_in_the_last_fifteen_minutes_is_never_deleted() {
        let w = world();
        let playing = w.put("playing", 100);
        w.later(Duration::days(40));
        w.store.touch("soulseek", "playing");
        w.later(Duration::minutes(5));
        assert_eq!(w.store.sweep(30, 0), 0);
        assert_eq!(w.store.clear(), 0);
        assert!(playing.exists());
        w.later(Duration::minutes(15));
        assert_eq!(w.store.sweep(30, 0), 1);
        assert!(!playing.exists());
    }

    #[test]
    fn when_a_song_was_played_survives_a_restart() {
        let w = world();
        w.put("a", 10);
        w.later(Duration::days(29));
        w.store.touch("soulseek", "a");
        let folder = w.folder();
        let now = Arc::clone(&w.now);
        let fresh = PrefetchStore::new(Arc::new(move || folder.clone()), Clock::new(move || *now.lock()));
        w.later(Duration::days(2));
        assert_eq!(fresh.sweep(30, u64::MAX), 0, "played two days ago");
    }

    #[test]
    fn clear_deletes_every_song() {
        let w = world();
        let a = w.put("a", 10);
        let b = w.put("b", 10);
        w.later(Duration::hours(1));
        assert_eq!(w.store.clear(), 2);
        assert!(!a.exists() && !b.exists());
        assert_eq!(w.store.sizes(), (0, 0));
    }

    #[test]
    fn a_changed_folder_is_read_anew() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let which = Arc::new(Mutex::new(dir.path().join("one")));
        for name in ["one", "two"] {
            assert!(prepare_folder(&dir.path().join(name)).expect("a folder"));
        }
        let path = dir.path().join("two").join(file_name("soulseek", "x", "flac"));
        std::fs::write(&path, [0; 4]).expect("the file");
        write_sidecar(
            &path,
            &AheadSidecar {
                provider: "soulseek".into(),
                external_id: "x".into(),
                ..Default::default()
            },
        )
        .expect("the facts");
        let folder = Arc::clone(&which);
        let store = PrefetchStore::new(Arc::new(move || folder.lock().clone()), Clock::system());
        assert!(store.ready("soulseek", "x").is_none());
        *which.lock() = dir.path().join("two");
        assert_eq!(store.ready("soulseek", "x"), Some(path));
    }

    #[test]
    fn a_copy_judged_against_another_video_is_deleted_unless_it_is_held() {
        let w = world();
        let path = w.put("x", 10);
        let mut sidecar: AheadSidecar =
            serde_json::from_slice(&std::fs::read(sidecar_path(&path)).expect("the facts")).expect("reads");
        sidecar.judged_video = Some("old".into());
        write_sidecar(&path, &sidecar).expect("written");
        // A store that reads the folder anew, as a restart would.
        let folder = w.folder();
        let store = PrefetchStore::new(Arc::new(move || folder.clone()), Clock::system());
        assert_eq!(store.judged_video("soulseek", "x").as_deref(), Some("old"));
        assert_eq!(store.drop_misjudged("soulseek", "x", "old"), Misjudged::Fits);

        assert!(store.hold("soulseek:x", "ede"));
        assert_eq!(store.drop_misjudged("soulseek", "x", "new"), Misjudged::Kept);
        assert!(path.is_file(), "a held copy stays");
        store.release("soulseek:x", "ede");
        assert_eq!(store.drop_misjudged("soulseek", "x", "new"), Misjudged::Deleted);
        assert!(!path.is_file());
        assert_eq!(store.ready("soulseek", "x"), None);
        assert_eq!(
            store.drop_misjudged("soulseek", "x", "new"),
            Misjudged::Fits,
            "nothing left"
        );
    }

    #[test]
    fn names_are_safe_for_any_id() {
        assert_eq!(file_name("soulseek", "a/b c", ".flac"), "soulseek_a-b-c.flac");
        assert_eq!(
            sidecar_path(Path::new("/p/soulseek_x.flac")),
            PathBuf::from("/p/soulseek_x.flac.json")
        );
    }

    #[test]
    fn the_free_space_of_a_folder_not_made_yet_is_its_disk_s() {
        let dir = tempfile::tempdir().expect("a temp dir");
        if cfg!(unix) {
            assert!(free_bytes(&dir.path().join("not/yet")).is_some_and(|free| free > 0));
        }
    }

    #[test]
    fn a_ready_copy_appearing_or_going_is_told_after_the_lock_goes() {
        let w = world();
        let told: Arc<parking_lot::Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&told);
        w.store.on_changed(Arc::new(move |ids: &[String]| {
            seen.lock().extend(ids.iter().cloned())
        }));
        let path = w.put("song-1", 10);
        w.store.adopt(&path);
        assert!(
            w.store.record("soulseek", "song-1").is_some(),
            "read without the disk"
        );
        std::fs::remove_file(&path).expect("removed");
        assert!(w.store.ready("soulseek", "song-1").is_none());
        let told = told.lock().clone();
        assert!(told.iter().filter(|id| *id == "song-1").count() >= 1, "{told:?}");
    }

    #[test]
    fn the_stamp_hook_is_told_after_the_stores_lock_is_let_go() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let folder = dir.path().join("prefetch");
        assert!(prepare_folder(&folder).expect("the folder"));
        let in_folder = folder.clone();
        let store = Arc::new(PrefetchStore::new(
            Arc::new(move || in_folder.clone()),
            Clock::system(),
        ));
        let told = Arc::new(Mutex::new(0usize));
        let (count, weak) = (Arc::clone(&told), Arc::downgrade(&store));
        store.on_changed(Arc::new(move |_: &[String]| {
            if let Some(store) = weak.upgrade() {
                assert!(store.state.try_lock().is_some(), "told after the store's lock");
            }
            *count.lock() += 1;
        }));
        let path = folder.join(file_name("soulseek", "song-2", "flac"));
        std::fs::write(&path, vec![0u8; 10]).expect("the file");
        let song = Song {
            artist: "Artist".into(),
            title: "Song 2".into(),
            ..Default::default()
        };
        let sidecar = AheadSidecar::of("soulseek", "song-2", &path, &song, None, Utc::now());
        write_sidecar(&path, &sidecar).expect("the facts");
        store.kept("soulseek", "song-2", &path, None);
        std::fs::remove_file(&path).expect("removed");
        assert!(store.ready("soulseek", "song-2").is_none());
        assert!(*told.lock() >= 1, "the hook was told");
    }

    #[tokio::test]
    async fn rooted_prefetch_folder_prepare_sidecar_take_and_sweep_require_open_pass() {
        use crate::services::gate::test_kit::TestGate;
        use crate::services::gate::{GateCancel, PointOneOutcome, Target, TargetSet};

        let music = tempfile::tempdir().expect("music root");
        let pool = tempfile::tempdir().expect("pool root");
        let guarded = TestGate::new(music.path(), pool.path());
        let test_gate = &*guarded;

        let folder = music.path().join("prefetch");
        let staging_dir = music.path().join(".octo-incoming").join("prefetch");
        std::fs::create_dir_all(&staging_dir).expect("staging");

        let mut unlocked = test_gate.mint_unlocked();
        let passes = match test_gate
            .gate
            .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
            .await
        {
            PointOneOutcome::Pass(pass) => pass.into_passes(),
            other => panic!("expected point_one Pass, got {other:?}"),
        };

        assert!(prepare_folder_with_pass(&folder, &passes).expect("prepared with pass"));
        assert!(folder.join(FOLDER_MARKER).is_file());

        let song_path = folder.join(file_name("soulseek", "rooted-1", "flac"));
        gated_fs::write(&passes, &song_path, b"flac-bytes").expect("audio written");
        let song = Song {
            artist: "Artist".into(),
            title: "Rooted".into(),
            ..Default::default()
        };
        let old_time = Utc::now() - Duration::days(30);
        let sidecar = AheadSidecar::of("soulseek", "rooted-1", &song_path, &song, None, old_time);
        write_sidecar_with_pass(&song_path, &sidecar, &passes).expect("sidecar written");
        gated_fs::set_modified(&passes, sidecar_path(&song_path), SystemTime::from(old_time))
            .expect("old mtime");

        let folder_fn_path = folder.clone();
        let store = PrefetchStore::new(Arc::new(move || folder_fn_path.clone()), Clock::system());
        store.set_gate_parts(test_gate.parts());

        // When MusicRoot is closed, sweep_gated touches nothing on disk.
        test_gate
            .checker
            .set_wait(Target::MusicRoot, "Music folder offline", false);
        assert_eq!(store.sweep_gated(7, 0).await, 0);
        assert!(song_path.is_file(), "closed root leaves audio intact");
        assert!(
            sidecar_path(&song_path).is_file(),
            "closed root leaves sidecar intact"
        );

        // When MusicRoot opens, sweep_gated removes the expired song through gated_fs.
        test_gate.checker.set_pass(Target::MusicRoot);
        let _ = test_gate
            .gate
            .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
            .await;
        assert_eq!(store.sweep_gated(7, 0).await, 1);
        assert!(!song_path.is_file(), "open root sweeps audio");
        assert!(!sidecar_path(&song_path).is_file(), "open root sweeps sidecar");

        // Re-acquire a fresh pass after the wait-to-pass epoch bump before writing and taking song 2.
        let passes = match test_gate
            .gate
            .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
            .await
        {
            PointOneOutcome::Pass(pass) => pass.into_passes(),
            other => panic!("expected fresh point_one Pass, got {other:?}"),
        };

        // take_with_pass moves a fresh song into .octo-incoming/prefetch using the active pass.
        let song2 = folder.join(file_name("soulseek", "rooted-2", "flac"));
        gated_fs::write(&passes, &song2, b"flac-two").expect("audio 2");
        let sidecar2 = AheadSidecar::of("soulseek", "rooted-2", &song2, &song, None, Utc::now());
        write_sidecar_with_pass(&song2, &sidecar2, &passes).expect("sidecar 2");
        store.kept("soulseek", "rooted-2", &song2, None);

        let dest = staging_dir.join("rooted-2.flac");
        let taken = store
            .take_with_pass("soulseek", "rooted-2", &dest, &passes)
            .expect("take_with_pass ok")
            .expect("taken with pass");
        assert_eq!(taken.path, dest);
        assert!(dest.is_file());
        assert!(!song2.is_file());
    }
}
