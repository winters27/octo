//! The trickle queue and its file, `imports-trickle.json`: the missing songs the trickle is
//! working through, one job per song per person however many lists hold it, with who has paused
//! theirs, on disk so a restart carries on where it was. A job running when Octo stopped is
//! queued again; the library check it starts with catches one that arrived meanwhile.
//!
//! A song that could not be found is tried again after two weeks, since what Soulseek has
//! changes; one someone skipped stays skipped until they ask for it again.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeDelta, Utc};
use octo_core::common::Clock;
use octo_core::common::dotnet::{eq_ignore_case, ordinal_ignore_case_key, to_lower_invariant};
use octo_core::common::song_identity::SongIdentity;
use octo_core::json::datetime;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::import_facts::{DetailFacts, DetailKind};
use super::import_models::import_track_states;
use super::{ImportTrack, TrickleJob};
use crate::services::framework::DotnetDictionary;
use crate::services::state_file::null_as_default;

/// A song that could not be found is tried again after two weeks, since what Soulseek has
/// changes.
pub const RETRY_NOT_FOUND_AFTER: TimeDelta = TimeDelta::days(14);

/// A fetched job is kept a week, then pruned.
pub const KEEP_DONE: TimeDelta = TimeDelta::days(7);

/// `TrickleQueue.FileShape`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct TrickleFile {
    #[serde(deserialize_with = "null_as_default")]
    pub jobs: Vec<TrickleJob>,
    /// The people who paused their trickle.
    #[serde(deserialize_with = "null_as_default")]
    pub paused: Vec<String>,
    #[serde(with = "datetime::utc_option")]
    pub last_start_utc: Option<DateTime<Utc>>,
}

/// The same shape over the queue's own jobs, for writing without a copy.
#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct FileRef<'a> {
    jobs: Vec<&'a TrickleJob>,
    paused: Vec<&'a String>,
    #[serde(with = "datetime::utc_option")]
    last_start_utc: Option<DateTime<Utc>>,
}

/// The file as the queue starts from it: a job running when Octo stopped is queued again (the
/// library check it starts with catches one that arrived meanwhile).
pub fn load(path: &Path) -> TrickleFile {
    let mut file: TrickleFile = super::load_or_default(path, "the trickle queue");
    for job in &mut file.jobs {
        if job.state == import_track_states::DOWNLOADING {
            job.state = import_track_states::QUEUED.to_string();
            job.detail = Some(DetailKind::Restarted.into());
        }
    }
    file
}

pub fn save(path: &Path, file: &TrickleFile) -> bool {
    super::save(path, file, "the trickle queue")
}

struct State {
    /// By `owner.ToLowerInvariant()` and key.
    jobs: DotnetDictionary<TrickleJob>,
    /// The people who paused theirs, by name ignoring case.
    paused: DotnetDictionary<String>,
    last_start: Option<DateTime<Utc>>,
    /// `last_start` before the latest `take_next`, so a song put back gives its turn back.
    start_before: Option<DateTime<Utc>>,
    /// Short backoff floor set when a pre-download music-database check puts a song back
    /// without consuming a full trickle pacing slot.
    next_after: Option<DateTime<Utc>>,
    /// Consecutive queue-wide MusicBrainz/Deezer put-backs without a normal start or check finish,
    /// so multi-song playlists reach fallback after 3 rounds instead of `3 * N` rounds.
    consecutive_music_db_waits: u32,
    /// The song `take_next` handed out that has not begun its attempt yet: it is still being
    /// checked, so taking back its list, or skipping it, takes it back too.
    checking: Option<String>,
    /// When each person's latest song started, by [`ordinal_ignore_case_key`] of their name: the
    /// latest `started_utc` among their jobs, kept as songs start, change and go, so a pick reads a
    /// person's turn without reading their jobs.
    turns: HashMap<String, DateTime<Utc>>,
}

/// The queue itself.
pub struct TrickleQueue {
    path: Option<PathBuf>,
    state: Mutex<State>,
    clock: Mutex<Clock>,
}

impl Default for TrickleQueue {
    fn default() -> Self {
        TrickleQueue::new(None)
    }
}

fn key_of(owner: &str, key: &str) -> String {
    format!("{}\n{key}", to_lower_invariant(owner))
}

impl TrickleQueue {
    /// Short backoff when a song is put back before its download starts because MusicBrainz or
    /// Deezer did not answer, avoiding burning a full trickle pacing slot.
    pub const MUSIC_DB_BACKOFF: TimeDelta = TimeDelta::seconds(20);

    /// No path keeps the queue in memory only, as the tests build it.
    pub fn new(path: Option<PathBuf>) -> Self {
        let mut state = State {
            jobs: DotnetDictionary::new(),
            paused: DotnetDictionary::new(),
            last_start: None,
            start_before: None,
            next_after: None,
            consecutive_music_db_waits: 0,
            checking: None,
            turns: HashMap::new(),
        };
        if let Some(path) = path.as_deref().filter(|p| p.exists()) {
            let file = load(path);
            for mut job in file.jobs {
                job.key = super::import_keys::ImportKeys::current(&job.key, &job.artist, &job.title);
                state.jobs.set(key_of(&job.owner, &job.key), job);
            }
            for name in file.paused {
                let key = ordinal_ignore_case_key(&name);
                if !state.paused.contains_key(&key) {
                    state.paused.set(key, name);
                }
            }
            state.last_start = file.last_start_utc;
            state.turns = all_turns(&state.jobs);
        }
        TrickleQueue {
            path,
            state: Mutex::new(state),
            clock: Mutex::new(Clock::system()),
        }
    }

    /// The `Clock` seam the tests set.
    pub fn set_clock(&self, clock: Clock) {
        *self.clock.lock() = clock;
    }

    fn now(&self) -> DateTime<Utc> {
        self.clock.lock().now()
    }

    /// Queues the songs not already queued, running, fetched or skipped. A song not found two
    /// weeks ago or more is queued again. Answers how many were queued.
    pub fn add<'a>(&self, owner: &str, tracks: impl IntoIterator<Item = &'a ImportTrack>) -> i32 {
        let now = self.now();
        let mut state = self.state.lock();
        let mut added = 0;
        let mut seen: HashSet<&str> = HashSet::new();
        let mut replaced: Vec<String> = Vec::new();
        for track in tracks {
            if !seen.insert(track.key.as_str()) {
                continue;
            }
            if track.key.trim().is_empty() {
                continue;
            }
            let key = key_of(owner, &track.key);
            if let Some(existing) = state.jobs.get(&key) {
                let stale = existing.state == import_track_states::NOT_FOUND
                    && now - existing.updated_utc >= RETRY_NOT_FOUND_AFTER;
                if !stale {
                    continue;
                }
                if existing.started_utc.is_some()
                    && !replaced
                        .iter()
                        .any(|named| eq_ignore_case(named, &existing.owner))
                {
                    replaced.push(existing.owner.clone());
                }
            }
            state.jobs.set(
                key,
                TrickleJob {
                    owner: owner.to_string(),
                    key: track.key.clone(),
                    title: track.title.clone(),
                    artist: track.artist.clone(),
                    album: track.album.clone(),
                    seconds: track.seconds,
                    isrc: track.isrc.clone(),
                    video_id: track.video_id.clone(),
                    video_length_only: track.video_length_only,
                    state: import_track_states::QUEUED.to_string(),
                    queued_utc: now,
                    updated_utc: now,
                    ..Default::default()
                },
            );
            added += 1;
        }
        for named in &replaced {
            recount_turn(&mut state, named);
        }
        if added > 0 {
            self.write(&state);
        }
        added
    }

    /// Every job, or one person's, oldest first, as copies.
    pub fn snapshot(&self, owner: Option<&str>) -> Vec<TrickleJob> {
        let now = self.now();
        let mut state = self.state.lock();
        prune(&mut state, now);
        let mut jobs: Vec<TrickleJob> = state
            .jobs
            .values()
            .filter(|job| owner.is_none_or(|o| eq_ignore_case(&job.owner, o)))
            .cloned()
            .collect();
        jobs.sort_by_key(|job| job.queued_utc);
        jobs
    }

    pub fn get(&self, owner: &str, key: &str) -> Option<TrickleJob> {
        self.state.lock().jobs.get(&key_of(owner, key)).cloned()
    }

    pub fn is_paused(&self, owner: &str) -> bool {
        self.state
            .lock()
            .paused
            .contains_key(&ordinal_ignore_case_key(owner))
    }

    pub fn set_paused(&self, owner: &str, paused: bool) {
        let mut state = self.state.lock();
        let key = ordinal_ignore_case_key(owner);
        let changed = if paused {
            !state.paused.contains_key(&key) && {
                state.paused.set(key, owner.to_string());
                true
            }
        } else {
            state.paused.remove(&key).is_some()
        };
        if changed {
            self.write(&state);
        }
    }

    /// When the trickle last started a song, for its pace.
    pub fn last_start_utc(&self) -> Option<DateTime<Utc>> {
        self.state.lock().last_start
    }

    /// How many songs each person who has not paused has queued, by their lowercased name,
    /// counted in one pass without copying their jobs.
    pub fn queued_by_owner(&self) -> HashMap<String, usize> {
        let state = self.state.lock();
        let mut counts: HashMap<String, usize> = HashMap::new();
        for job in state.jobs.values().filter(|job| {
            job.state == import_track_states::QUEUED
                && !state.paused.contains_key(&ordinal_ignore_case_key(&job.owner))
        }) {
            *counts.entry(to_lower_invariant(&job.owner)).or_default() += 1;
        }
        counts
    }

    /// Of one person's songs `keys`, each once: how many [`Self::add`] would queue now (no job
    /// holds the song, or it was not found two weeks ago or more) and how many were not found
    /// less than two weeks ago. Read in one pass under the lock, without copying their jobs.
    pub fn keepable_of<'a>(&self, owner: &str, keys: impl IntoIterator<Item = &'a str>) -> (usize, usize) {
        let now = self.now();
        let state = self.state.lock();
        let (mut keepable, mut no_copy) = (0, 0);
        for key in keys.into_iter().filter(|key| !key.trim().is_empty()) {
            match state.jobs.get(&key_of(owner, key)) {
                None => keepable += 1,
                Some(job) if job.state == import_track_states::NOT_FOUND => {
                    if now - job.updated_utc >= RETRY_NOT_FOUND_AFTER {
                        keepable += 1;
                    } else {
                        no_copy += 1;
                    }
                }
                Some(_) => {}
            }
        }
        (keepable, no_copy)
    }

    /// The next song, now running, or None. People take turns: the one whose last song started
    /// longest ago goes next, so one long list cannot keep everyone else waiting. Paused people
    /// are passed over.
    pub fn take_next(&self) -> Option<TrickleJob> {
        self.take_next_where(|_| true)
    }

    /// [`Self::take_next`] among the songs `may_go` lets through; the rest wait their turn. The
    /// song is not an attempt yet: [`Self::begin_attempt`] makes it one.
    pub fn take_next_where(&self, may_go: impl Fn(&TrickleJob) -> bool) -> Option<TrickleJob> {
        let now = self.now();
        let mut state = self.state.lock();
        let key = {
            let mut person: Option<(&str, DateTime<Utc>, bool)> = None;
            let mut best: Option<(DateTime<Utc>, DateTime<Utc>, &String)> = None;
            for (key, job) in state.jobs.iter() {
                if job.state != import_track_states::QUEUED {
                    continue;
                }
                let (last, paused) = match person {
                    Some((owner, last, paused)) if eq_ignore_case(owner, &job.owner) => (last, paused),
                    _ => {
                        let name = ordinal_ignore_case_key(&job.owner);
                        let last = state
                            .turns
                            .get(&name)
                            .copied()
                            .unwrap_or_else(datetime::min_value);
                        let paused = state.paused.contains_key(&name);
                        person = Some((job.owner.as_str(), last, paused));
                        (last, paused)
                    }
                };
                if paused || !may_go(job) {
                    continue;
                }
                if best.is_none_or(|(first, queued, _)| (last, job.queued_utc) < (first, queued)) {
                    best = Some((last, job.queued_utc, key));
                }
            }
            best?.2.clone()
        };
        let job = state.jobs.get_mut(&key)?;
        job.state = import_track_states::DOWNLOADING.to_string();
        job.detail = None;
        job.started_utc = Some(now);
        job.updated_utc = now;
        let next = job.clone();
        let name = ordinal_ignore_case_key(&next.owner);
        if state.turns.get(&name).is_some_and(|last| *last > now) {
            recount_turn(&mut state, &next.owner);
        } else {
            state.turns.insert(name, now);
        }
        state.start_before = state.last_start;
        state.last_start = Some(now);
        state.next_after = None;
        state.checking = Some(key);
        self.write(&state);
        Some(next)
    }

    /// The song just taken begins its attempt: counted, its words cleared, and no longer one a
    /// cancel takes back. False when it was taken back or skipped while it was checked, so
    /// nothing may start.
    pub fn begin_attempt(&self, owner: &str, key: &str) -> bool {
        let now = self.now();
        let mut state = self.state.lock();
        let id = key_of(owner, key);
        if state.checking.as_deref() == Some(id.as_str()) {
            state.checking = None;
        }
        let Some(job) = state
            .jobs
            .get_mut(&id)
            .filter(|job| job.state == import_track_states::DOWNLOADING)
        else {
            return false;
        };
        job.attempts += 1;
        job.detail = None;
        job.updated_utc = now;
        self.write(&state);
        true
    }

    /// The song just taken needs no attempt (the library has it): it is no longer being checked,
    /// and its turn stays used.
    pub fn end_check(&self, owner: &str, key: &str) {
        let mut state = self.state.lock();
        if state.checking.as_deref() == Some(key_of(owner, key).as_str()) {
            state.checking = None;
            state.start_before = None;
            state.consecutive_music_db_waits = 0;
        }
    }

    /// Puts these words on a song while it is still running, for while it is checked; a song
    /// skipped or taken back meanwhile keeps its own.
    pub fn say_while_running(&self, owner: &str, key: &str, detail: DetailKind) {
        let now = self.now();
        let mut state = self.state.lock();
        let Some(job) = state
            .jobs
            .get_mut(&key_of(owner, key))
            .filter(|job| job.state == import_track_states::DOWNLOADING)
        else {
            return;
        };
        job.detail = Some(detail.into());
        job.updated_utc = now;
        self.write(&state);
    }

    /// Gives back a running song that waits on something outside Octo: queued again behind the
    /// owner's other songs, with these words. While it is still being checked, `turn_back` sets
    /// the trickle's pacing as it was before, so the next song may start at once (only songs like
    /// this one wait); without it the turn stays used (every song would wait the same way). Once
    /// its attempt began, the attempt is not counted, the download it asked for no longer speaks
    /// for it, and its turn stays used whatever `turn_back` says, so it is not taken again on the
    /// next tick. A song no longer running (finished, skipped, taken back or already put back)
    /// is left as it is.
    pub fn put_back(&self, owner: &str, key: &str, detail: DetailKind, turn_back: bool) {
        let now = self.now();
        let mut state = self.state.lock();
        let id = key_of(owner, key);
        let checked = state.checking.as_deref() == Some(id.as_str());
        let Some(job) = state
            .jobs
            .get_mut(&id)
            .filter(|job| job.state == import_track_states::DOWNLOADING)
        else {
            return;
        };
        job.state = import_track_states::QUEUED.to_string();
        job.detail = Some(detail.into());
        job.queued_utc = now;
        job.updated_utc = now;
        if !checked {
            job.attempts = (job.attempts - 1).max(0);
            job.acquisition_key = None;
        }
        if checked {
            state.checking = None;
            let restored = state.start_before.take();
            if turn_back {
                state.last_start = restored;
            }
        }
        self.write(&state);
    }

    /// Gives back a running song that waited on MusicBrainz or Deezer before a download started:
    /// increments `music_db_waits`, and when `turn_back` is true after `begin_attempt` restores
    /// `last_start` with only a short backoff instead of consuming a full trickle pacing slot.
    pub fn put_back_music_db(
        &self,
        owner: &str,
        key: &str,
        detail: DetailKind,
        turn_back: bool,
        backoff: TimeDelta,
    ) {
        let now = self.now();
        let mut state = self.state.lock();
        let id = key_of(owner, key);
        let checked = state.checking.as_deref() == Some(id.as_str());
        let Some(job) = state
            .jobs
            .get_mut(&id)
            .filter(|job| job.state == import_track_states::DOWNLOADING)
        else {
            return;
        };
        job.state = import_track_states::QUEUED.to_string();
        job.detail = Some(detail.into());
        job.queued_utc = now;
        job.updated_utc = now;
        job.music_db_waits = job.music_db_waits.saturating_add(1);
        if !checked {
            job.attempts = (job.attempts - 1).max(0);
            job.acquisition_key = None;
            state.consecutive_music_db_waits = state.consecutive_music_db_waits.saturating_add(1);
            let restored = state.start_before.take();
            if turn_back {
                state.last_start = restored;
                state.next_after = Some(now + backoff);
            }
        } else {
            state.consecutive_music_db_waits = state.consecutive_music_db_waits.saturating_add(1);
            state.checking = None;
            let restored = state.start_before.take();
            if turn_back {
                state.last_start = restored;
            }
        }
        self.write(&state);
    }

    /// Earliest instant a short-backoff retry may start, if one is active.
    pub fn next_after_utc(&self) -> Option<DateTime<Utc>> {
        self.state.lock().next_after
    }

    /// Consecutive queue-wide MusicBrainz/Deezer put-backs since the last normal completion or
    /// empty queue.
    pub fn consecutive_music_db_waits(&self) -> u32 {
        self.state.lock().consecutive_music_db_waits
    }

    /// Resets the queue-wide consecutive MusicBrainz/Deezer wait counter.
    pub fn reset_consecutive_music_db_waits(&self) {
        self.state.lock().consecutive_music_db_waits = 0;
    }

    /// Sets the words on queued songs, each named by its owner and key, with one write: None
    /// clears them. A song no longer queued is left as it is.
    pub fn set_queued_details(&self, details: &[(String, String, Option<DetailKind>)]) {
        if details.is_empty() {
            return;
        }
        let now = self.now();
        let mut state = self.state.lock();
        let mut changed = false;
        for (owner, key, detail) in details {
            let Some(job) = state
                .jobs
                .get_mut(&key_of(owner, key))
                .filter(|job| job.state == import_track_states::QUEUED)
            else {
                continue;
            };
            job.detail = detail.clone().map(DetailFacts::from);
            job.updated_utc = now;
            changed = true;
        }
        if changed {
            self.write(&state);
        }
    }

    /// The keys of one person's songs still queued or running, without copying their jobs.
    pub fn open_keys_of(&self, owner: &str) -> HashSet<String> {
        self.state
            .lock()
            .jobs
            .values()
            .filter(|job| eq_ignore_case(&job.owner, owner) && import_track_states::open(&job.state))
            .map(|job| job.key.clone())
            .collect()
    }

    /// Marks every song of this person's that is being fetched as abandoned: it runs to its end,
    /// and then leaves the queue with no row ([`Self::drop_abandoned`]). Answers how many.
    pub fn abandon_running(&self, owner: &str) -> i32 {
        let mut state = self.state.lock();
        let mut marked = 0;
        for job in state.jobs.values_mut().filter(|job| {
            job.state == import_track_states::DOWNLOADING
                && !job.abandoned
                && eq_ignore_case(&job.owner, owner)
        }) {
            job.abandoned = true;
            marked += 1;
        }
        if marked > 0 {
            self.write(&state);
        }
        marked
    }

    /// Takes one song off the queue when it was abandoned, answering it; a song that was not is
    /// left as it is.
    pub fn drop_abandoned(&self, owner: &str, key: &str) -> Option<TrickleJob> {
        let mut state = self.state.lock();
        let id = key_of(owner, key);
        let job = state.jobs.get(&id).filter(|job| job.abandoned).cloned()?;
        state.jobs.remove(&id);
        recount_turn(&mut state, owner);
        self.write(&state);
        Some(job)
    }

    /// The ISRCs of the songs still queued or running.
    pub fn open_isrcs(&self) -> HashSet<String> {
        self.state
            .lock()
            .jobs
            .values()
            .filter(|job| import_track_states::open(&job.state))
            .flat_map(|job| SongIdentity::isrcs(job.isrc.iter()))
            .collect()
    }

    pub fn update(&self, owner: &str, key: &str, change: impl FnOnce(&mut TrickleJob)) {
        let now = self.now();
        let mut state = self.state.lock();
        let Some(job) = state.jobs.get_mut(&key_of(owner, key)) else {
            return;
        };
        let (named, started) = (job.owner.clone(), job.started_utc);
        change(job);
        job.updated_utc = now;
        let moved = (job.started_utc != started || job.owner != named).then(|| job.owner.clone());
        if let Some(owner_now) = moved {
            recount_turn(&mut state, &named);
            if !eq_ignore_case(&owner_now, &named) {
                recount_turn(&mut state, &owner_now);
            }
        }
        self.write(&state);
    }

    /// Every running job with this download: each person importing the song has their own.
    pub fn all_by_acquisition(&self, acquisition_key: &str) -> Vec<TrickleJob> {
        self.state
            .lock()
            .jobs
            .values()
            .filter(|job| {
                job.state == import_track_states::DOWNLOADING
                    && job
                        .acquisition_key
                        .as_deref()
                        .is_some_and(|k| eq_ignore_case(k, acquisition_key))
            })
            .cloned()
            .collect()
    }

    /// Songs not found or skipped, queued again. Answers how many.
    pub fn retry<S: AsRef<str>>(&self, owner: &str, keys: &[S]) -> i32 {
        let now = self.now();
        self.change(
            owner,
            keys,
            |job, _| job.state == import_track_states::NOT_FOUND || job.state == import_track_states::SKIPPED,
            |job| {
                job.state = import_track_states::QUEUED.to_string();
                job.detail = None;
                job.attempts = 0;
                job.music_db_waits = 0;
                job.queued_utc = now;
            },
        )
    }

    /// Queued songs set aside, and the one being checked before it starts. A song whose download
    /// began runs to its end. Answers how many.
    pub fn skip<S: AsRef<str>>(&self, owner: &str, keys: &[S]) -> i32 {
        self.change(
            owner,
            keys,
            |job, checking| job.state == import_track_states::QUEUED || checking,
            |job| {
                job.state = import_track_states::SKIPPED.to_string();
                job.detail = Some(DetailKind::Skipped.into());
            },
        )
    }

    /// Changes the named songs `when` allows, told whether each is the song being checked; the
    /// song being checked, once changed, gives its turn back.
    fn change<S: AsRef<str>>(
        &self,
        owner: &str,
        keys: &[S],
        when: impl Fn(&TrickleJob, bool) -> bool,
        change: impl Fn(&mut TrickleJob),
    ) -> i32 {
        let now = self.now();
        let mut state = self.state.lock();
        let checking = state.checking.clone();
        let mut changed = 0;
        let mut seen: Vec<&str> = Vec::new();
        for key in keys {
            let key = key.as_ref();
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            let id = key_of(owner, key);
            let Some(job) = state.jobs.get_mut(&id) else {
                continue;
            };
            let is_checking =
                checking.as_deref() == Some(id.as_str()) && job.state == import_track_states::DOWNLOADING;
            if !when(job, is_checking) {
                continue;
            }
            change(job);
            job.updated_utc = now;
            changed += 1;
            if is_checking {
                state.checking = None;
                let restored = state.start_before.take();
                state.last_start = restored;
            }
        }
        if changed > 0 {
            self.write(&state);
        }
        changed
    }

    /// Forgets one person's finished songs: fetched, not found and skipped. Answers how many.
    pub fn clear_finished(&self, owner: &str) -> i32 {
        let mut state = self.state.lock();
        let finished: Vec<String> = state
            .jobs
            .iter()
            .filter(|(_, job)| eq_ignore_case(&job.owner, owner) && !import_track_states::open(&job.state))
            .map(|(key, _)| key.clone())
            .collect();
        for key in &finished {
            state.jobs.remove(key);
        }
        if !finished.is_empty() {
            recount_turn(&mut state, owner);
            self.write(&state);
        }
        finished.len() as i32
    }

    /// Takes back one person's queued songs, and the one being checked before it starts (its
    /// turn given back), leaving what already began. Answers how many.
    pub fn cancel_queued(&self, owner: &str, keys: Option<&[String]>) -> i32 {
        let mut state = self.state.lock();
        let checking = state.checking.clone();
        let taken: Vec<String> = state
            .jobs
            .iter()
            .filter(|(id, job)| {
                eq_ignore_case(&job.owner, owner)
                    && (job.state == import_track_states::QUEUED
                        || (job.state == import_track_states::DOWNLOADING
                            && checking.as_deref() == Some(id.as_str())))
                    && keys.is_none_or(|only| only.contains(&job.key))
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &taken {
            state.jobs.remove(id);
        }
        if checking.as_ref().is_some_and(|id| taken.contains(id)) {
            state.checking = None;
            let restored = state.start_before.take();
            state.last_start = restored;
        }
        if !taken.is_empty() {
            recount_turn(&mut state, owner);
            self.write(&state);
        }
        taken.len() as i32
    }

    // Called with the lock held.
    fn write(&self, state: &State) {
        if let Some(path) = &self.path {
            let file = FileRef {
                jobs: state.jobs.values().collect(),
                paused: state.paused.values().collect(),
                last_start_utc: state.last_start,
            };
            super::save(path, &file, "the trickle queue");
        }
    }
}

// Called with the lock held. Fetched songs go after a week; the list itself says they are there.
fn prune(state: &mut State, now: DateTime<Utc>) {
    let cutoff = now - KEEP_DONE;
    let old: Vec<(String, String)> = state
        .jobs
        .iter()
        .filter(|(_, job)| job.state == import_track_states::DONE && job.updated_utc < cutoff)
        .map(|(key, job)| (key.clone(), job.owner.clone()))
        .collect();
    let mut owners: Vec<&str> = Vec::new();
    for (key, owner) in &old {
        state.jobs.remove(key);
        if !owners.iter().any(|known| eq_ignore_case(known, owner)) {
            owners.push(owner);
        }
    }
    for owner in owners {
        recount_turn(state, owner);
    }
}

fn all_turns(jobs: &DotnetDictionary<TrickleJob>) -> HashMap<String, DateTime<Utc>> {
    let mut turns: HashMap<String, DateTime<Utc>> = HashMap::new();
    for job in jobs.values() {
        if let Some(started) = job.started_utc {
            turns
                .entry(ordinal_ignore_case_key(&job.owner))
                .and_modify(|last| *last = (*last).max(started))
                .or_insert(started);
        }
    }
    turns
}

fn recount_turn(state: &mut State, owner: &str) {
    let latest = state
        .jobs
        .values()
        .filter(|job| eq_ignore_case(&job.owner, owner))
        .filter_map(|job| job.started_utc)
        .max();
    let name = ordinal_ignore_case_key(owner);
    match latest {
        Some(at) => {
            state.turns.insert(name, at);
        }
        None => {
            state.turns.remove(&name);
        }
    }
}

#[cfg(test)]
#[path = "trickle_queue_tests.rs"]
pub(crate) mod tests;
