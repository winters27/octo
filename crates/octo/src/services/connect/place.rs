//! Where each install of a person last had the music: the stored rows behind Octo Connect's
//! `places`, the operations that change them, and the stores that keep them (SQLite through one
//! ordered writer in the app, memory in tests).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use super::types::{NowPlayingTrack, PlaybackReport, QueueTrackSummary, RepeatMode};
use crate::services::user_data::UserDataService;

/// The most places kept for one person.
pub const PLACES_MAX: usize = 8;
/// A place not played for this long is left out and pruned.
pub const PLACE_MAX_AGE_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// One install's place as it is stored: every field the place needs to be resumed, and never
/// the sleep timer or the capabilities.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredPlace {
    pub base_device_id: String,
    pub name: String,
    pub platform: String,
    pub session: i64,
    pub played_ms: i64,
    pub saved_ms: i64,
    pub position_ms: u64,
    pub current: NowPlayingTrack,
    pub queue_track_ids: Vec<String>,
    pub queue_window_offset: usize,
    pub local_track_offsets: Vec<usize>,
    pub queue_count: usize,
    pub queue_tracks: Vec<QueueTrackSummary>,
    pub queue_index: Option<usize>,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub radio_seed_id: Option<String>,
    #[serde(default)]
    pub list_serial: Option<i64>,
}

impl StoredPlace {
    /// The place as a paused device's report, for planning a resume.
    pub fn report(&self) -> PlaybackReport {
        PlaybackReport {
            playing: false,
            position_ms: self.position_ms,
            shuffle: self.shuffle,
            repeat: self.repeat,
            current: Some(self.current.clone()),
            queue_index: self.queue_index,
            queue_count: self.queue_count,
            queue_window_offset: self.queue_window_offset,
            queue_track_ids: Some(self.queue_track_ids.clone()),
            local_track_offsets: Some(self.local_track_offsets.clone()),
            queue_tracks: Some(self.queue_tracks.clone()),
            radio_seed_id: self.radio_seed_id.clone(),
            ..PlaybackReport::default()
        }
    }
}

/// A change to a person's places, applied in the order the hub made it.
#[derive(Debug, Clone, PartialEq)]
pub enum PlaceOp {
    /// Writes the whole place unless a newer one is already stored, then prunes the person.
    Put {
        username: String,
        place: StoredPlace,
    },
    /// Moves a stored place's position and times unless a newer one is already stored.
    Position {
        username: String,
        base_device_id: String,
        track_id: Option<String>,
        position_ms: u64,
        saved_ms: i64,
        played_ms: i64,
    },
    Delete {
        username: String,
        base_device_id: String,
    },
    Purge {
        username: String,
    },
}

impl PlaceOp {
    pub fn username(&self) -> &str {
        match self {
            PlaceOp::Put { username, .. }
            | PlaceOp::Position { username, .. }
            | PlaceOp::Delete { username, .. }
            | PlaceOp::Purge { username } => username,
        }
    }
}

/// Why a person's places could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlaceError {
    #[error("the place store is closed")]
    Closed,
    #[error("the place store failed: {0}")]
    Store(String),
}

/// Where places are kept. `apply` never waits: the ops are queued in the caller's order.
#[async_trait]
pub trait PlaceStore: Send + Sync {
    /// Starts whatever applies the ops; the hub calls it once it holds the store.
    fn start(&self) {}
    fn apply(&self, op: PlaceOp);
    /// The person's places, after every op applied before this call.
    async fn read(&self, username: &str) -> Result<Vec<StoredPlace>, PlaceError>;
    /// Applies every op queued so far; ops after it are dropped.
    async fn close(&self);
}

fn user_key(username: &str) -> String {
    username.trim().to_ascii_lowercase()
}

/// Places in memory, applied at once in the caller's task, with the same rules as the SQLite
/// store. Hub tests use it on paused time.
#[derive(Default)]
pub struct MemoryPlaceStore {
    rows: Mutex<HashMap<String, Vec<StoredPlace>>>,
    ops: Mutex<Vec<PlaceOp>>,
    failing: AtomicBool,
    closed: AtomicBool,
}

impl MemoryPlaceStore {
    pub fn new() -> Arc<Self> {
        Arc::new(MemoryPlaceStore::default())
    }

    /// Every op applied so far, oldest first.
    pub fn ops(&self) -> Vec<PlaceOp> {
        self.ops.lock().clone()
    }

    /// Every op applied since the last call.
    pub fn take_ops(&self) -> Vec<PlaceOp> {
        std::mem::take(&mut *self.ops.lock())
    }

    /// Makes every read fail until called with `false`.
    pub fn fail_reads(&self, failing: bool) {
        self.failing.store(failing, Ordering::SeqCst);
    }

    /// The person's stored places now.
    pub fn rows(&self, username: &str) -> Vec<StoredPlace> {
        self.rows
            .lock()
            .get(&user_key(username))
            .cloned()
            .unwrap_or_default()
    }
}

#[async_trait]
impl PlaceStore for MemoryPlaceStore {
    fn apply(&self, op: PlaceOp) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        apply_in_memory(&mut self.rows.lock(), &op);
        self.ops.lock().push(op);
    }

    async fn read(&self, username: &str) -> Result<Vec<StoredPlace>, PlaceError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(PlaceError::Closed);
        }
        if self.failing.load(Ordering::SeqCst) {
            return Err(PlaceError::Store("reads are failing".into()));
        }
        Ok(self.rows(username))
    }

    async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

fn apply_in_memory(rows: &mut HashMap<String, Vec<StoredPlace>>, op: &PlaceOp) {
    let person = rows.entry(user_key(op.username())).or_default();
    match op {
        PlaceOp::Put { place, .. } => {
            match person
                .iter_mut()
                .find(|p| p.base_device_id == place.base_device_id)
            {
                Some(stored) if place.saved_ms >= stored.saved_ms => *stored = place.clone(),
                Some(_) => {}
                None => person.push(place.clone()),
            }
            person.retain(|p| p.played_ms >= place.saved_ms - PLACE_MAX_AGE_MS);
            person.sort_by_key(|p| std::cmp::Reverse(p.played_ms));
            person.truncate(PLACES_MAX);
        }
        PlaceOp::Position {
            base_device_id,
            position_ms,
            saved_ms,
            played_ms,
            ..
        } => {
            if let Some(stored) = person
                .iter_mut()
                .find(|p| p.base_device_id == *base_device_id && *saved_ms >= p.saved_ms)
            {
                stored.position_ms = *position_ms;
                stored.saved_ms = *saved_ms;
                stored.played_ms = *played_ms;
            }
        }
        PlaceOp::Delete { base_device_id, .. } => person.retain(|p| p.base_device_id != *base_device_id),
        PlaceOp::Purge { .. } => person.clear(),
    }
}

enum WriterMsg {
    Op(PlaceOp),
    Read(String, oneshot::Sender<Result<Vec<StoredPlace>, PlaceError>>),
    Close(oneshot::Sender<()>),
}

/// Places in `userdata.db`, written by one task that applies ops and answers reads in the
/// order they were sent. A failed op is logged and the writer goes on.
#[allow(
    clippy::disallowed_types,
    reason = "the place writer's own queue, read only by its one task; never under a gate root"
)]
pub struct SqlitePlaceStore {
    user_data: Arc<UserDataService>,
    follow_play_queue: bool,
    tx: mpsc::UnboundedSender<WriterMsg>,
    rx: Mutex<Option<mpsc::UnboundedReceiver<WriterMsg>>>,
    closed: AtomicBool,
}

impl SqlitePlaceStore {
    /// `follow_play_queue`: in own-library mode a place whose song is the person's saved play
    /// queue's song also moves that queue's position.
    #[allow(
        clippy::disallowed_methods,
        reason = "the place writer's own unbounded queue: ops are sent under the hub lock without waiting, read only by its one task"
    )]
    pub fn new(user_data: Arc<UserDataService>, follow_play_queue: bool) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        SqlitePlaceStore {
            user_data,
            follow_play_queue,
            tx,
            rx: Mutex::new(Some(rx)),
            closed: AtomicBool::new(false),
        }
    }

    fn spawn_writer(&self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Some(rx) = self.rx.lock().take() else {
            return;
        };
        runtime.spawn(write_places(
            Arc::clone(&self.user_data),
            self.follow_play_queue,
            rx,
        ));
    }
}

#[allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the place writer's own queue, read only here; each read answers on its own oneshot; never under a gate root"
)]
async fn write_places(
    user_data: Arc<UserDataService>,
    follow_play_queue: bool,
    mut rx: mpsc::UnboundedReceiver<WriterMsg>,
) {
    while let Some(msg) = rx.recv().await {
        match msg {
            WriterMsg::Op(op) => {
                if let Err(error) = user_data.apply_place(&op, follow_play_queue).await {
                    tracing::warn!("A Connect place was not saved: {error}");
                }
            }
            WriterMsg::Read(username, reply) => {
                let rows = user_data
                    .places(&username)
                    .await
                    .map_err(|error| PlaceError::Store(error.to_string()));
                let _ = reply.send(rows);
            }
            WriterMsg::Close(done) => {
                let _ = done.send(());
                break;
            }
        }
    }
}

#[async_trait]
impl PlaceStore for SqlitePlaceStore {
    fn start(&self) {
        self.spawn_writer();
    }

    fn apply(&self, op: PlaceOp) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        self.spawn_writer();
        let _ = self.tx.send(WriterMsg::Op(op));
    }

    #[allow(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "one read's answer from the place writer, bounded by the hub's read wait; never under a gate root"
    )]
    async fn read(&self, username: &str) -> Result<Vec<StoredPlace>, PlaceError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(PlaceError::Closed);
        }
        self.spawn_writer();
        let (reply, answer) = oneshot::channel();
        self.tx
            .send(WriterMsg::Read(username.to_string(), reply))
            .map_err(|_| PlaceError::Closed)?;
        answer.await.unwrap_or(Err(PlaceError::Closed))
    }

    #[allow(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "waits once for the place writer to drain, at shutdown after requests have drained; never under a gate root"
    )]
    async fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.spawn_writer();
        let (done, drained) = oneshot::channel();
        if self.tx.send(WriterMsg::Close(done)).is_ok() {
            let _ = drained.await;
        }
    }
}
