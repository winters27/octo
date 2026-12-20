//! The server-side player that feeds the Sendspin input: a queue of songs, decoded by ffmpeg
//! to 48 kHz 16-bit stereo PCM a few seconds ahead, and a pump that hands the link 20 ms of
//! sound at a time in real time (silence while paused, so the server keeps the input open).
//! The next song is decoded straight after the one playing, so songs follow without a gap.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{debug, warn};

use super::fetch::AudioSource;
use super::link::{BYTES_PER_FRAME, LinkHandle, SAMPLE_RATE, now_us};
use crate::services::connect::types::{RepeatMode, TrackKind};

/// Decoded sound kept ahead of what plays.
const AHEAD_BYTES: usize = 4 * SAMPLE_RATE as usize * BYTES_PER_FRAME;
/// The sound handed to the link at a time.
const CHUNK_FRAMES: usize = SAMPLE_RATE as usize / 50;
const PUMP_EVERY: Duration = Duration::from_millis(10);
/// How long a pause keeps the input's signal present, so a short pause keeps the speakers.
const PAUSE_HOLD: Duration = Duration::from_secs(300);
/// Songs in a row that fail before the player stops trying.
const FAILURES_MAX: u32 = 3;
/// `previous` within this much of a song's start goes to the song before.
const RESTART_WITHIN_MS: u64 = 3_000;

/// One song of the queue.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover_art_id: Option<String>,
    pub duration_ms: u64,
    pub kind: TrackKind,
    /// Its title and the rest are known.
    pub described: bool,
}

impl Track {
    pub fn bare(id: &str) -> Self {
        Track {
            id: id.to_string(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            cover_art_id: None,
            duration_ms: 0,
            kind: TrackKind::Library,
            described: false,
        }
    }
}

#[derive(Debug, Clone)]
struct Item {
    uid: u64,
    track: Track,
}

enum Piece {
    /// Sound of the item `uid` begins here, `at_ms` into the song.
    Start {
        uid: u64,
        at_ms: u64,
    },
    Sound(Vec<u8>),
    /// Nothing follows: the queue ended (or every song failed).
    Finished,
}

/// The player's state as a device reports it.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub owner: Option<String>,
    pub playing: bool,
    pub buffering: bool,
    pub position_ms: u64,
    pub volume: f32,
    pub muted: bool,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub queue: Vec<Track>,
    pub index: Option<usize>,
    pub revision: u64,
    /// Sound of what was loaded last has reached the link.
    pub sounded: bool,
    /// The last thing that went wrong, for the device to report once.
    pub problem: Option<String>,
}

struct State {
    owner: Option<String>,
    queue: Vec<Item>,
    /// The queue in its order before shuffle, for turning shuffle off.
    unshuffled: Option<Vec<Item>>,
    current: Option<u64>,
    position_frames: u64,
    start_ms: u64,
    playing: bool,
    buffering: bool,
    paused_at: Option<tokio::time::Instant>,
    volume: f32,
    muted: bool,
    shuffle: bool,
    repeat: RepeatMode,
    revision: u64,
    pieces: VecDeque<Piece>,
    buffered_bytes: usize,
    /// Pieces of the item playing and the ones after it: the uid whose `Start` is queued
    /// after the playing one's sound, if any.
    queued_next: Option<u64>,
    generation: u64,
    decoding: bool,
    sounded: bool,
    /// Paused because the server stopped the input: it plays again when the input restarts.
    held: bool,
    problem: Option<String>,
    next_uid: u64,
}

impl State {
    fn index_of(&self, uid: u64) -> Option<usize> {
        self.queue.iter().position(|item| item.uid == uid)
    }

    fn current_index(&self) -> Option<usize> {
        self.current.and_then(|uid| self.index_of(uid))
    }

    fn position_ms(&self) -> u64 {
        self.start_ms + self.position_frames * 1000 / u64::from(SAMPLE_RATE)
    }

    fn items(&mut self, tracks: Vec<Track>) -> Vec<Item> {
        tracks
            .into_iter()
            .map(|track| {
                self.next_uid += 1;
                Item {
                    uid: self.next_uid,
                    track,
                }
            })
            .collect()
    }

    /// The item after `uid` as the queue and repeat stand now.
    fn following(&self, uid: u64) -> Option<u64> {
        if self.repeat == RepeatMode::One && self.index_of(uid).is_some() {
            return Some(uid);
        }
        let index = self.index_of(uid)?;
        match self.queue.get(index + 1) {
            Some(item) => Some(item.uid),
            None if self.repeat == RepeatMode::All => self.queue.first().map(|item| item.uid),
            None => None,
        }
    }
}

/// The player. One per server: whoever plays to the input last owns it.
pub struct Player {
    state: Mutex<State>,
    changes: AtomicU64,
    link: LinkHandle,
    source: Arc<dyn AudioSource>,
    ffmpeg: String,
}

impl Player {
    pub fn new(link: LinkHandle, source: Arc<dyn AudioSource>, ffmpeg: String) -> Arc<Self> {
        Arc::new(Player {
            state: Mutex::new(State {
                owner: None,
                queue: Vec::new(),
                unshuffled: None,
                current: None,
                position_frames: 0,
                start_ms: 0,
                playing: false,
                buffering: false,
                paused_at: None,
                volume: 1.0,
                muted: false,
                shuffle: false,
                repeat: RepeatMode::Off,
                revision: 0,
                pieces: VecDeque::new(),
                buffered_bytes: 0,
                queued_next: None,
                generation: 0,
                decoding: false,
                sounded: false,
                held: false,
                problem: None,
                next_uid: 0,
            }),
            changes: AtomicU64::new(0),
            link,
            source,
            ffmpeg,
        })
    }

    /// Counts every change a device would report.
    pub fn changes(&self) -> u64 {
        self.changes.load(Ordering::Relaxed)
    }

    fn changed(&self) {
        self.changes.fetch_add(1, Ordering::Relaxed);
    }

    pub fn link(&self) -> &LinkHandle {
        &self.link
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.state.lock();
        Snapshot {
            owner: state.owner.clone(),
            playing: state.playing,
            buffering: state.buffering,
            position_ms: state.position_ms(),
            volume: state.volume,
            muted: state.muted,
            shuffle: state.shuffle,
            repeat: state.repeat,
            queue: state.queue.iter().map(|item| item.track.clone()).collect(),
            index: state.current_index(),
            revision: state.revision,
            sounded: state.sounded,
            problem: state.problem.clone(),
        }
    }

    pub fn owner(&self) -> Option<String> {
        self.state.lock().owner.clone()
    }

    /// Takes the problem the last snapshot showed, so it is reported once.
    pub fn take_problem(&self) -> Option<String> {
        self.state.lock().problem.take()
    }

    /// Starts the pump: call once.
    pub fn start(self: &Arc<Self>) {
        let player = Arc::clone(self);
        tokio::spawn(async move { player.pump().await });
    }

    /// Plays `tracks` for `owner`, from `start` at `position_ms`, replacing what was loaded.
    #[allow(clippy::too_many_arguments)]
    pub fn load(
        self: &Arc<Self>,
        owner: &str,
        tracks: Vec<Track>,
        start: usize,
        position_ms: u64,
        play: bool,
        shuffle: bool,
        repeat: RepeatMode,
    ) {
        {
            let mut state = self.state.lock();
            state.owner = Some(owner.to_string());
            let items = state.items(tracks);
            let start = start.min(items.len().saturating_sub(1));
            state.current = items.get(start).map(|item| item.uid);
            state.queue = items;
            state.unshuffled = None;
            state.shuffle = false;
            state.repeat = repeat;
            state.revision += 1;
            state.sounded = false;
            state.held = false;
            state.problem = None;
            if shuffle {
                shuffle_upcoming(&mut state);
            }
            set_playing(&mut state, play);
        }
        self.restart_at(position_ms);
    }

    /// Decodes from the playing item at `position_ms`, dropping what was decoded.
    fn restart_at(self: &Arc<Self>, position_ms: u64) {
        let generation = {
            let mut state = self.state.lock();
            state.generation += 1;
            state.pieces.clear();
            state.buffered_bytes = 0;
            state.queued_next = None;
            state.start_ms = position_ms;
            state.position_frames = 0;
            state.decoding = state.current.is_some();
            state.generation
        };
        self.changed();
        let first = self.state.lock().current;
        if let Some(uid) = first {
            let player = Arc::clone(self);
            tokio::spawn(async move { player.decode(generation, uid, position_ms).await });
        }
    }

    /// The songs after the one playing changed: what was decoded of them goes.
    fn upcoming_changed(self: &Arc<Self>) {
        let restart = {
            let mut state = self.state.lock();
            state.revision += 1;
            // The playing item's own Start may still lead the pieces; what follows its sound
            // (the next item's Start, or the end) was decided under the old queue.
            let lead = usize::from(matches!(state.pieces.front(), Some(Piece::Start { .. })));
            let cut = state
                .pieces
                .iter()
                .enumerate()
                .skip(lead)
                .find(|(_, piece)| matches!(piece, Piece::Start { .. } | Piece::Finished))
                .map(|(at, _)| at);
            match cut {
                Some(at) => {
                    state.pieces.truncate(at);
                    state.buffered_bytes = state
                        .pieces
                        .iter()
                        .map(|piece| match piece {
                            Piece::Sound(sound) => sound.len(),
                            _ => 0,
                        })
                        .sum();
                    state.queued_next = None;
                    state.generation += 1;
                    let after = state.current.and_then(|uid| state.following(uid));
                    state.decoding = after.is_some();
                    match after {
                        Some(uid) => Some((state.generation, uid)),
                        None => {
                            state.pieces.push_back(Piece::Finished);
                            None
                        }
                    }
                }
                // Still decoding the playing song: it asks what follows when it ends.
                None => None,
            }
        };
        self.changed();
        if let Some((generation, uid)) = restart {
            let player = Arc::clone(self);
            tokio::spawn(async move { player.decode(generation, uid, 0).await });
        }
    }

    pub fn play(&self) {
        let mut state = self.state.lock();
        if state.current.is_none() {
            return;
        }
        state.held = false;
        set_playing(&mut state, true);
        drop(state);
        self.changed();
    }

    pub fn pause(&self) {
        let mut state = self.state.lock();
        state.held = false;
        set_playing(&mut state, false);
        drop(state);
        self.changed();
    }

    /// Stops for good when someone else takes the input: nothing stays loaded.
    pub fn release(&self, owner: &str) {
        let mut state = self.state.lock();
        if state.owner.as_deref() != Some(owner) {
            return;
        }
        set_playing(&mut state, false);
        state.generation += 1;
        state.pieces.clear();
        state.buffered_bytes = 0;
        drop(state);
        self.changed();
    }

    pub fn is_playing(&self) -> bool {
        self.state.lock().playing
    }

    pub fn next(self: &Arc<Self>) -> bool {
        let moved = {
            let mut state = self.state.lock();
            let Some(index) = state.current_index() else {
                return false;
            };
            let next = match state.queue.get(index + 1) {
                Some(item) => Some(item.uid),
                None if state.repeat == RepeatMode::All => state.queue.first().map(|i| i.uid),
                None => None,
            };
            match next {
                Some(uid) => {
                    state.current = Some(uid);
                    set_playing(&mut state, true);
                    true
                }
                None => false,
            }
        };
        if moved {
            self.restart_at(0);
        }
        moved
    }

    pub fn previous(self: &Arc<Self>) {
        {
            let mut state = self.state.lock();
            let Some(index) = state.current_index() else {
                return;
            };
            if state.position_ms() <= RESTART_WITHIN_MS && index > 0 {
                state.current = state.queue.get(index - 1).map(|i| i.uid);
            }
        }
        self.restart_at(0);
    }

    pub fn seek(self: &Arc<Self>, position_ms: u64) {
        if self.state.lock().current.is_none() {
            return;
        }
        self.restart_at(position_ms);
    }

    /// Plays the queue's song at `index`; false when there is none.
    pub fn jump_to(self: &Arc<Self>, index: usize, track_id: Option<&str>) -> bool {
        {
            let mut state = self.state.lock();
            let Some(item) = state.queue.get(index) else {
                return false;
            };
            if track_id.is_some_and(|id| id != item.track.id) {
                return false;
            }
            state.current = Some(item.uid);
            set_playing(&mut state, true);
        }
        self.restart_at(0);
        true
    }

    pub fn set_volume(&self, volume: f32, muted: Option<bool>) {
        let mut state = self.state.lock();
        state.volume = volume.clamp(0.0, 1.0);
        if let Some(muted) = muted {
            state.muted = muted;
        }
        drop(state);
        self.changed();
    }

    pub fn step_volume(&self, delta: f32) {
        let mut state = self.state.lock();
        if state.muted {
            if delta > 0.0 {
                state.muted = false;
            }
        } else {
            state.volume = (state.volume + delta).clamp(0.0, 1.0);
        }
        drop(state);
        self.changed();
    }

    pub fn set_shuffle(self: &Arc<Self>, enabled: bool) {
        {
            let mut state = self.state.lock();
            if state.shuffle == enabled {
                return;
            }
            if enabled {
                shuffle_upcoming(&mut state);
            } else if let Some(original) = state.unshuffled.take() {
                // Back to the order it had, keeping what was added since at the end.
                let mut restored: Vec<Item> = original
                    .into_iter()
                    .filter(|item| state.queue.iter().any(|q| q.uid == item.uid))
                    .collect();
                for item in &state.queue {
                    if !restored.iter().any(|r| r.uid == item.uid) {
                        restored.push(item.clone());
                    }
                }
                state.queue = restored;
            }
            state.shuffle = enabled;
        }
        self.upcoming_changed();
    }

    /// Says shuffle is on for a queue that arrived already shuffled.
    pub fn set_shuffle_flag(&self) {
        let mut state = self.state.lock();
        state.shuffle = true;
        state.unshuffled = None;
        drop(state);
        self.changed();
    }

    pub fn set_repeat(self: &Arc<Self>, mode: RepeatMode) {
        self.state.lock().repeat = mode;
        self.upcoming_changed();
    }

    pub fn play_next(self: &Arc<Self>, tracks: Vec<Track>) {
        {
            let mut state = self.state.lock();
            let at = state.current_index().map_or(0, |i| i + 1);
            let items = state.items(tracks);
            for (offset, item) in items.into_iter().enumerate() {
                if let Some(original) = state.unshuffled.as_mut() {
                    original.push(item.clone());
                }
                state.queue.insert(at + offset, item);
            }
        }
        self.upcoming_changed();
    }

    pub fn add_to_queue(self: &Arc<Self>, tracks: Vec<Track>) {
        {
            let mut state = self.state.lock();
            let items = state.items(tracks);
            if let Some(original) = state.unshuffled.as_mut() {
                original.extend(items.iter().cloned());
            }
            state.queue.extend(items);
        }
        self.upcoming_changed();
    }

    pub fn revision(&self) -> u64 {
        self.state.lock().revision
    }

    pub fn move_item(self: &Arc<Self>, from: usize, to: usize) -> bool {
        {
            let mut state = self.state.lock();
            if from >= state.queue.len() || to >= state.queue.len() {
                return false;
            }
            let item = state.queue.remove(from);
            state.queue.insert(to, item);
        }
        self.upcoming_changed();
        true
    }

    pub fn remove_at(self: &Arc<Self>, index: usize, track_id: Option<&str>) -> bool {
        let removed_current = {
            let mut state = self.state.lock();
            let Some(item) = state.queue.get(index) else {
                return false;
            };
            if track_id.is_some_and(|id| id != item.track.id) {
                return false;
            }
            let uid = item.uid;
            let was_current = state.current == Some(uid);
            if was_current {
                let next = state.queue.get(index + 1).map(|i| i.uid);
                state.current = next;
                if next.is_none() {
                    set_playing(&mut state, false);
                }
            }
            state.queue.remove(index);
            if let Some(original) = state.unshuffled.as_mut() {
                original.retain(|i| i.uid != uid);
            }
            was_current
        };
        if removed_current {
            self.state.lock().revision += 1;
            self.restart_at(0);
        } else {
            self.upcoming_changed();
        }
        true
    }

    pub fn clear_upcoming(self: &Arc<Self>) {
        {
            let mut state = self.state.lock();
            if let Some(index) = state.current_index() {
                state.queue.truncate(index + 1);
            }
            state.unshuffled = None;
        }
        self.upcoming_changed();
    }

    /// Fills in songs' titles and the rest once they are looked up.
    pub fn describe(&self, tracks: &[Track]) {
        let mut state = self.state.lock();
        let mut any = false;
        for found in tracks {
            for item in state
                .queue
                .iter_mut()
                .filter(|i| i.track.id == found.id && !i.track.described)
            {
                item.track = found.clone();
                any = true;
            }
        }
        if any {
            state.revision += 1;
            drop(state);
            self.changed();
        }
    }

    /// Ids near the playing song that still need describing, at most `max`.
    pub fn undescribed(&self, max: usize) -> Vec<String> {
        let state = self.state.lock();
        let from = state.current_index().unwrap_or(0).saturating_sub(5);
        let mut ids: Vec<String> = state
            .queue
            .iter()
            .skip(from)
            .take(40)
            .filter(|item| !item.track.described)
            .map(|item| item.track.id.clone())
            .collect();
        ids.dedup();
        ids.truncate(max);
        ids
    }

    /// Decodes the item `uid` from `at_ms`, then each one after it, until the queue ends or a
    /// newer decode takes over.
    async fn decode(self: Arc<Self>, generation: u64, first: u64, at_ms: u64) {
        let mut uid = first;
        let mut at_ms = at_ms;
        let mut failures = 0u32;
        loop {
            let (track_id, owner) = {
                let mut state = self.state.lock();
                if state.generation != generation {
                    return;
                }
                let Some(index) = state.index_of(uid) else {
                    state.decoding = false;
                    return;
                };
                if state.current != Some(uid) {
                    state.queued_next = Some(uid);
                }
                state.pieces.push_back(Piece::Start { uid, at_ms });
                (
                    state.queue[index].track.id.clone(),
                    state.owner.clone().unwrap_or_default(),
                )
            };
            match self.decode_one(generation, &owner, &track_id, at_ms).await {
                Ok(true) => failures = 0,
                Ok(false) => return,
                Err(error) => {
                    warn!("Sendspin: could not play {track_id}: {error}");
                    failures += 1;
                    let mut state = self.state.lock();
                    if state.generation == generation {
                        state.problem = Some("not_playable".to_string());
                    }
                }
            }
            let next = {
                let mut state = self.state.lock();
                if state.generation != generation {
                    return;
                }
                let next = if failures >= FAILURES_MAX {
                    None
                } else {
                    state
                        .following(uid)
                        .filter(|next| !(failures > 0 && *next == uid))
                };
                if next.is_none() {
                    state.pieces.push_back(Piece::Finished);
                    state.decoding = false;
                }
                next
            };
            let Some(next) = next else { return };
            uid = next;
            at_ms = 0;
        }
    }

    /// Decodes one song into the pieces. `Ok(false)` when a newer decode took over.
    async fn decode_one(
        &self,
        generation: u64,
        owner: &str,
        track_id: &str,
        at_ms: u64,
    ) -> anyhow::Result<bool> {
        let mut body = self.source.open(owner, track_id).await?;
        let mut command = tokio::process::Command::new(&self.ffmpeg);
        command
            .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-i", "pipe:0"])
            .args(["-ss", &format!("{:.3}", at_ms as f64 / 1000.0)])
            .args(["-vn", "-f", "s16le", "-acodec", "pcm_s16le", "-ac", "2", "-ar"])
            .arg(SAMPLE_RATE.to_string())
            .arg("pipe:1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("ffmpeg has no input"))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("ffmpeg has no output"))?;
        let mut stderr = child.stderr.take();
        let feeder = tokio::spawn(async move {
            use futures::StreamExt;
            while let Some(piece) = body.next().await {
                let Ok(piece) = piece else { break };
                if stdin.write_all(&piece).await.is_err() {
                    break;
                }
            }
            let _ = stdin.shutdown().await;
        });
        let mut buffer = vec![0u8; 64 * 1024];
        let mut carry: Vec<u8> = Vec::new();
        let mut produced = 0usize;
        loop {
            // Wait while enough is decoded ahead.
            loop {
                let (current, full) = {
                    let state = self.state.lock();
                    (
                        state.generation == generation,
                        state.buffered_bytes >= AHEAD_BYTES,
                    )
                };
                if !current {
                    feeder.abort();
                    return Ok(false);
                }
                if !full {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let read = stdout.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            carry.extend_from_slice(&buffer[..read]);
            let whole = carry.len() / BYTES_PER_FRAME * BYTES_PER_FRAME;
            if whole == 0 {
                continue;
            }
            let sound: Vec<u8> = carry.drain(..whole).collect();
            produced += sound.len();
            let mut state = self.state.lock();
            if state.generation != generation {
                feeder.abort();
                return Ok(false);
            }
            state.buffered_bytes += sound.len();
            state.pieces.push_back(Piece::Sound(sound));
        }
        feeder.abort();
        let status = child.wait().await?;
        if produced == 0 {
            let mut words = String::new();
            if let Some(stderr) = stderr.as_mut() {
                let _ = stderr.read_to_string(&mut words).await;
            }
            anyhow::bail!(
                "ffmpeg made no sound ({status}): {}",
                words.lines().next().unwrap_or("no message")
            );
        }
        debug!(
            "Sendspin: decoded {track_id} ({} s)",
            produced / BYTES_PER_FRAME / SAMPLE_RATE as usize
        );
        Ok(true)
    }

    /// Takes `frames` of sound to send now: the queue's sound while playing, silence otherwise.
    fn take(&self, frames: usize, streaming: bool) -> (Vec<u8>, bool) {
        let want = frames * BYTES_PER_FRAME;
        let mut out = Vec::with_capacity(want);
        let mut state = self.state.lock();
        let mut changed = false;
        // A song just loaded waits for the input to stream, so nothing plays to no one.
        let waiting = !streaming && !state.sounded;
        if state.playing && !waiting {
            while out.len() < want {
                let Some(piece) = state.pieces.front_mut() else {
                    break;
                };
                match piece {
                    Piece::Start { uid, at_ms } => {
                        let (uid, at_ms) = (*uid, *at_ms);
                        state.pieces.pop_front();
                        if state.current != Some(uid) {
                            state.current = Some(uid);
                            state.revision += 1;
                        }
                        if state.queued_next == Some(uid) {
                            state.queued_next = None;
                        }
                        state.start_ms = at_ms;
                        state.position_frames = 0;
                        changed = true;
                    }
                    Piece::Sound(sound) => {
                        let need = want - out.len();
                        if sound.len() <= need {
                            out.extend_from_slice(sound);
                            let len = sound.len();
                            state.pieces.pop_front();
                            state.buffered_bytes -= len;
                            state.position_frames += (len / BYTES_PER_FRAME) as u64;
                        } else {
                            out.extend(sound.drain(..need));
                            state.buffered_bytes -= need;
                            state.position_frames += (need / BYTES_PER_FRAME) as u64;
                        }
                    }
                    Piece::Finished => {
                        state.pieces.pop_front();
                        set_playing(&mut state, false);
                        state.start_ms = 0;
                        state.position_frames = 0;
                        changed = true;
                        break;
                    }
                }
            }
            let sounding = !out.is_empty();
            if sounding {
                state.sounded = true;
            }
            let buffering = state.playing && out.len() < want && state.decoding;
            if buffering != state.buffering {
                state.buffering = buffering;
                changed = true;
            }
            let gain = if state.muted { 0.0 } else { state.volume.powf(1.5) };
            apply_gain(&mut out, gain);
        }
        out.resize(want, 0);
        (out, changed)
    }

    /// The server stopped or started the input: playing pauses with it, and goes on when the
    /// input starts again.
    fn input_changed(&self, streaming: bool) {
        let mut state = self.state.lock();
        if !streaming && state.playing && state.sounded {
            set_playing(&mut state, false);
            state.held = true;
        } else if streaming && state.held && state.current.is_some() {
            state.held = false;
            set_playing(&mut state, true);
        } else {
            return;
        }
        drop(state);
        self.changed();
    }

    fn signal(&self) -> bool {
        let state = self.state.lock();
        state.current.is_some()
            && (state.playing || state.paused_at.is_some_and(|at| at.elapsed() < PAUSE_HOLD))
    }

    /// Hands the link sound in real time for as long as the process runs.
    async fn pump(self: Arc<Self>) {
        let mut tick = tokio::time::interval(PUMP_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The local time the next frame belongs to, in frames since `base_us`.
        let mut base_us = now_us();
        let mut sent: u64 = 0;
        let mut was_streaming = false;
        loop {
            tick.tick().await;
            let streaming = self.link.streaming();
            if streaming != was_streaming {
                was_streaming = streaming;
                self.input_changed(streaming);
            }
            self.link.set_signal(self.signal());
            let now = now_us();
            let due = ((now - base_us).max(0) as u64) * u64::from(SAMPLE_RATE) / 1_000_000;
            if due > sent + u64::from(SAMPLE_RATE) {
                // Far behind (the process stalled): start again from now rather than burst.
                base_us = now;
                sent = 0;
                continue;
            }
            while sent + CHUNK_FRAMES as u64 <= due {
                let captured = base_us + (sent * 1_000_000 / u64::from(SAMPLE_RATE)) as i64;
                let (sound, changed) = self.take(CHUNK_FRAMES, streaming);
                sent += CHUNK_FRAMES as u64;
                if changed {
                    self.changed();
                }
                self.link.send_audio(sound, captured);
            }
            if sent > u64::from(SAMPLE_RATE) * 3600 {
                base_us += (sent * 1_000_000 / u64::from(SAMPLE_RATE)) as i64;
                sent = 0;
            }
        }
    }
}

fn set_playing(state: &mut State, playing: bool) {
    if state.playing && !playing {
        state.paused_at = Some(tokio::time::Instant::now());
    }
    if playing {
        state.paused_at = None;
    }
    state.playing = playing;
    if !playing {
        state.buffering = false;
    }
}

/// Shuffles the songs after the playing one, keeping the order they had.
fn shuffle_upcoming(state: &mut State) {
    use rand::seq::SliceRandom;
    if state.unshuffled.is_none() {
        state.unshuffled = Some(state.queue.clone());
    }
    let at = state.current_index().map_or(0, |i| i + 1);
    if at < state.queue.len() {
        state.queue[at..].shuffle(&mut rand::rng());
    }
    state.shuffle = true;
}

/// Scales 16-bit little-endian samples by `gain`.
fn apply_gain(sound: &mut [u8], gain: f32) {
    if (gain - 1.0).abs() < f32::EPSILON {
        return;
    }
    for sample in sound.as_chunks_mut::<2>().0 {
        let value = f32::from(i16::from_le_bytes([sample[0], sample[1]])) * gain;
        let scaled = value.round().clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        sample.copy_from_slice(&scaled.to_le_bytes());
    }
}

#[cfg(test)]
pub(super) mod test_hooks {
    use super::*;

    /// Takes sound the way the pump does, for tests.
    pub fn take(player: &Player, frames: usize) -> Vec<u8> {
        player.take(frames, true).0
    }

    pub fn take_unheard(player: &Player, frames: usize) -> Vec<u8> {
        player.take(frames, false).0
    }
}
