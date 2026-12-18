//! The live side of Octo Connect: each person's devices that have Octo open, what each plays,
//! which one is the one playing, the event stream each device listens on, and where each of
//! the person's installs last had the music (its place). Devices live in memory; places are
//! kept by a [`PlaceStore`]. A device that drops its stream stays listed for [`GRACE`], so a
//! phone moving from Wi-Fi to mobile data does not vanish from the other devices.
//!
//! Nothing here crosses people: every lookup is inside the caller's own bucket, keyed by the
//! signed-in username.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::place::{PLACE_MAX_AGE_MS, PLACES_MAX, PlaceOp, PlaceStore, StoredPlace};
use super::types::{
    AckRequest, ActionProblem, CommandReply, CommandRequest, DeviceCapabilities, DevicePlaybackState,
    NowPlayingTrack, PlaybackReport, ReportRequest, ResumeRequest, SleepTimerKind, TrackKind,
    TransferRequest, TransferResult, is_station_id, is_station_uuid,
};

/// How long a device whose stream dropped stays listed.
pub const GRACE: Duration = Duration::from_secs(18);
/// How often an idle stream gets a comment line before its device's first playing report.
pub const KEEPALIVE: Duration = Duration::from_secs(20);
/// The shortest keepalive a device's heartbeat can ask for.
pub const KEEPALIVE_MIN: Duration = Duration::from_secs(5);
/// Changes within this long go out as one `devices` event.
pub const COALESCE: Duration = Duration::from_millis(100);
/// A stream that takes nothing for this long is closed.
pub const STALL_EVICT: Duration = Duration::from_secs(15);
/// How long a transfer waits for the receiving device to say it started sounding, or that it
/// is still starting.
pub const TRANSFER_WAIT: Duration = Duration::from_millis(7500);
/// How long the receiving device may keep starting a move before it gives up itself
/// (`giveUpAtServerMs`).
pub const TRANSFER_CAP: Duration = Duration::from_secs(30);
/// The longest a transfer waits, past [`TRANSFER_CAP`], so the receiving device's own give-up
/// lands first.
pub const TRANSFER_HUB_CAP: Duration = TRANSFER_CAP.saturating_add(Duration::from_secs(2));
const _: () = assert!(TRANSFER_HUB_CAP.as_millis() > TRANSFER_CAP.as_millis());
/// How long a transfer waits after the receiving device last said it is still starting.
pub const PROGRESS_WINDOW: Duration = Duration::from_secs(6);
/// How long a command is remembered, for retries and for its acknowledgement.
pub const COMMAND_TTL: Duration = Duration::from_secs(60);
/// How long a sent command's first try waits for its answer before a retry of it is sent
/// again: the apps' own wait for an answer.
pub const ANSWER_WAIT: Duration = Duration::from_secs(4);
/// A device whose last report is older than three heartbeats, and never less than this, is
/// stale.
pub const STALE_FLOOR: Duration = Duration::from_secs(30);
/// A device that lost its stream less than this long ago still counts as live.
pub const BLIP: Duration = Duration::from_secs(5);
/// How often a person's devices are checked for staleness while one of them reports.
pub const PRUNE_EVERY: Duration = Duration::from_secs(10);
/// How long a deleted place keeps a read that raced the delete from bringing it back.
pub const TOMBSTONE_FOR: Duration = Duration::from_secs(600);
/// How long reading a person's places may take before the event says they are unavailable.
pub const PLACES_READ_WAIT: Duration = Duration::from_secs(2);
/// How long after a resume here the caller's first playing report takes the source's place.
pub const RESUME_DELETE_WINDOW: Duration = Duration::from_secs(60);
/// A playing device writes its place at least this often.
pub const PLACE_CADENCE_MS: i64 = 15_000;
/// A play after this long without playing starts a new listening session.
pub const SESSION_GAP_MS: i64 = 10 * 60 * 1000;
pub const STREAMS_PER_USER: usize = 12;
pub const DEVICES_PER_USER: usize = 16;
pub const RECENT_COMMANDS: usize = 64;
pub const PENDING_ACKS: usize = 128;
pub const STREAM_BUFFER: usize = 64;
/// Slots of a stream's queue a `devices` update never takes, kept for commands, their answers
/// and the revoked notice.
pub const HEADROOM: usize = 8;
pub const DEFAULT_MAX_STREAMS: usize = 512;
const NAME_MAX: usize = 64;
const COMMAND_ID_MAX: usize = 64;
const BURST: f64 = 30.0;
const SUSTAINED_PER_SECOND: f64 = 10.0;
const HEARTBEAT_MIN_MS: u32 = 5_000;
const HEARTBEAT_MAX_MS: u32 = 60_000;
const HEARTBEAT_MISSING_MS: u32 = 30_000;
const CAP_EXTRA_MS: i64 = 2_000;
const THRIFT_BAND_MS: f64 = 1_500.0;
const SEEK_WHILE_PAUSED_MS: u64 = 2_000;
const LIST_SERIAL_AHEAD_MS: i64 = 60_000;

/// The hub's clock: server time in ms.
pub type HubClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// The wall clock.
pub fn wall_clock() -> HubClock {
    Arc::new(|| chrono::Utc::now().timestamp_millis())
}

/// One signed-in device on one stream or request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectSession {
    pub username: String,
    /// The id the other devices know it by: its install's id, or a browser tab's.
    pub device_id: String,
    /// The install's id as the Family device list knows it.
    pub base_device_id: String,
    pub api_key_id: Option<String>,
}

/// Why a stream was not opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenRefusal {
    TooManyStreams,
    TooManyDevices,
    ServerBusy,
}

impl OpenRefusal {
    pub fn words(self) -> &'static str {
        match self {
            OpenRefusal::TooManyStreams => "Too many of your devices are connected at once.",
            OpenRefusal::TooManyDevices => "Too many of your devices are listed at once.",
            OpenRefusal::ServerBusy => "Too many devices are connected to this server right now.",
        }
    }
}

/// Why a request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectError {
    NotConnected,
    RateLimited,
    BadCommandId,
    BadAction(ActionProblem),
}

impl ConnectError {
    pub fn code(self) -> &'static str {
        match self {
            ConnectError::NotConnected => "not_connected",
            ConnectError::RateLimited => "rate_limited",
            ConnectError::BadCommandId => "bad_command_id",
            ConnectError::BadAction(_) => "bad_action",
        }
    }

    pub fn words(self) -> &'static str {
        match self {
            ConnectError::NotConnected => "This device is not connected. Open its event stream first.",
            ConnectError::RateLimited => "Too many commands at once. Try again in a moment.",
            ConnectError::BadCommandId => "A command needs an id of 1 to 64 characters.",
            ConnectError::BadAction(problem) => problem.words(),
        }
    }
}

/// What became of a command's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckOutcome {
    /// It went to the device that sent the command.
    Relayed,
    /// It answered a move of playback that had already given up on it: the answering device
    /// is told to stop, and the music stays where it was.
    Expired,
    /// Nothing waited for it from this device.
    Unknown,
    /// The move it said is still starting waits longer.
    Progressed,
    /// It said a move is still starting, but that move went to another device.
    NotTarget,
}

impl AckOutcome {
    pub fn code(self) -> Option<&'static str> {
        match self {
            AckOutcome::Relayed | AckOutcome::Progressed => None,
            AckOutcome::Expired => Some("transfer_expired"),
            AckOutcome::Unknown => Some("unknown_command"),
            AckOutcome::NotTarget => Some("not_target"),
        }
    }
}

/// A person's stored places as read before a change.
#[derive(Debug, Clone)]
pub enum Rows {
    /// Not read: the hub uses the places it holds.
    NotRead,
    Read(Vec<StoredPlace>),
    /// The read failed or took longer than [`PLACES_READ_WAIT`].
    Failed,
}

/// What taking the music here came to.
#[derive(Debug, Clone, PartialEq)]
pub enum ResumeOutcome {
    /// The music moved from the live device that had it.
    Moved(TransferResult),
    /// Nothing live had it: the caller loads this `loadTransfer` action itself.
    Local(Value),
    /// Nothing moved, for this reason.
    Refused(String),
}

/// What a stream carries: an event, or the last event before it closes.
pub enum Frame {
    Event(Bytes),
    Last(Bytes),
}

fn sse(event: &str, data: &Value) -> Bytes {
    Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

/// One moment on both clocks: the runtime's, for timers, and the server's, for the wire.
#[derive(Debug, Clone, Copy)]
struct Moment {
    at: Instant,
    ms: i64,
}

fn user_key(username: &str) -> String {
    username.trim().to_ascii_lowercase()
}

fn keepalive_ms(heartbeat_ms: Option<u32>) -> u64 {
    let wanted = u64::from(heartbeat_ms.unwrap_or(HEARTBEAT_MISSING_MS));
    wanted.clamp(KEEPALIVE_MIN.as_millis() as u64, KEEPALIVE.as_millis() as u64)
}

struct Live {
    id: u64,
    tx: mpsc::Sender<Frame>,
    full_since: Option<Instant>,
}

/// A device's report as the last `devices` event carried it, for telling whether a new
/// report changes more than the position.
struct Sent {
    report: PlaybackReport,
    updated_at_ms: i64,
}

fn comparable(report: &PlaybackReport) -> PlaybackReport {
    PlaybackReport {
        name: None,
        platform: None,
        app_version: None,
        explicit_play: false,
        ..report.without_queue()
    }
}

impl Sent {
    /// Whether `report` moved only its position, and to within 1.5 s of where the sent report
    /// would be by now.
    fn still_shows(&self, report: &PlaybackReport, ms: i64) -> bool {
        let mut candidate = comparable(report);
        let moved = candidate.position_ms as f64;
        candidate.position_ms = self.report.position_ms;
        if candidate != self.report {
            return false;
        }
        let elapsed = if self.report.playing && !self.report.buffering {
            (ms - self.updated_at_ms).max(0) as f64 * f64::from(self.report.playback_rate)
        } else {
            0.0
        };
        (moved - (self.report.position_ms as f64 + elapsed)).abs() <= THRIFT_BAND_MS
    }
}

struct Device {
    base_id: String,
    name: String,
    platform: String,
    app_version: String,
    api_key_id: Option<String>,
    report: PlaybackReport,
    /// Counts the reports that carried any part of the queue, so new rows under an unchanged
    /// `queueRevision` still go out.
    queue_seq: u64,
    reported: bool,
    revision: u64,
    updated_at_ms: i64,
    reported_at: Instant,
    heartbeat_ms: Option<u32>,
    keepalive_ms: Arc<AtomicU64>,
    live: Option<Live>,
    /// When the last stream ended, and which one.
    lost: Option<(Instant, u64)>,
    grace_until: Option<Instant>,
    /// A `devices` update did not fit: the next one this device gets is the full view.
    resync: bool,
    tokens: f64,
    tokens_at: Instant,
    /// The last server time a report from it said playing.
    played_ms: Option<i64>,
    wrote_at: Option<i64>,
    wrote_session: Option<i64>,
    put_key: Option<(u64, Option<String>)>,
    sent: Option<Sent>,
    /// A resume here planned from a stored place: that place goes once this device plays the
    /// planned song before the deadline.
    pending_source_delete: Option<(String, Option<String>, Instant)>,
    /// The last `listSerial` its reports carried.
    list_serial: Option<i64>,
}

impl Device {
    fn new(base_id: &str, t: Moment) -> Self {
        Device {
            base_id: base_id.to_string(),
            name: String::new(),
            platform: String::new(),
            app_version: String::new(),
            api_key_id: None,
            report: PlaybackReport::default(),
            queue_seq: 0,
            reported: false,
            revision: 0,
            updated_at_ms: t.ms,
            reported_at: t.at,
            heartbeat_ms: None,
            keepalive_ms: Arc::new(AtomicU64::new(KEEPALIVE.as_millis() as u64)),
            live: None,
            lost: None,
            grace_until: None,
            resync: false,
            tokens: BURST,
            tokens_at: t.at,
            played_ms: None,
            wrote_at: None,
            wrote_session: None,
            put_key: None,
            sent: None,
            pending_source_delete: None,
            list_serial: None,
        }
    }

    fn take_token(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.tokens_at).as_secs_f64();
        self.tokens = (self.tokens + elapsed * SUSTAINED_PER_SECOND).min(BURST);
        self.tokens_at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    fn stalled(&self, now: Instant) -> bool {
        self.live
            .as_ref()
            .and_then(|live| live.full_since)
            .is_some_and(|since| now.saturating_duration_since(since) >= STALL_EVICT)
    }

    /// Its heartbeat in ms, 30 s when its reports never said.
    fn heartbeat(&self) -> i64 {
        i64::from(self.heartbeat_ms.unwrap_or(HEARTBEAT_MISSING_MS))
    }

    /// How long without a report makes it stale: three heartbeats and at least 30 s while
    /// playing; while paused only when its reports carry a heartbeat.
    fn stale_after(&self) -> Option<Duration> {
        if !self.reported {
            return None;
        }
        let heartbeat = if self.report.playing {
            Some(self.heartbeat())
        } else {
            self.heartbeat_ms.map(i64::from)
        }?;
        let after = Duration::from_millis(u64::try_from(heartbeat * 3).unwrap_or(0));
        Some(after.max(STALE_FLOOR))
    }

    fn is_stale(&self, now: Instant) -> bool {
        self.stale_after()
            .is_some_and(|after| now.saturating_duration_since(self.reported_at) >= after)
    }

    fn is_live(&self, now: Instant) -> bool {
        self.live.is_some()
            || self
                .lost
                .is_some_and(|(at, _)| now.saturating_duration_since(at) < BLIP)
    }

    /// The server time the device's place can be worked out for from its last report: now,
    /// but never more than its heartbeat and 2 s past that report.
    fn capped(&self, ms: i64) -> i64 {
        ms.min(self.updated_at_ms + self.heartbeat() + CAP_EXTRA_MS)
            .max(self.updated_at_ms)
    }
}

/// The position `report` reached at server time `at`.
fn position_at(report: &PlaybackReport, updated_at_ms: i64, at: i64) -> u64 {
    let elapsed = if report.playing && !report.buffering {
        ((at - updated_at_ms).max(0) as f64 * f64::from(report.playback_rate)) as u64
    } else {
        0
    };
    let position = report.position_ms.saturating_add(elapsed);
    match report.current.as_ref().map(|c| c.duration_ms).filter(|d| *d > 0) {
        Some(duration) => position.min(duration),
        None => position,
    }
}

fn place_key(report: &PlaybackReport) -> (u64, Option<String>) {
    (
        report.queue_revision,
        report.current.as_ref().and_then(|c| c.track_id.clone()),
    )
}

fn every_capability() -> DeviceCapabilities {
    DeviceCapabilities {
        can_receive_playback: true,
        can_control_volume: true,
        can_play_outside: true,
        can_play_radio: true,
        autoplay_restricted: false,
    }
}

/// Whether the report is a place: something is loaded and some device could resume it.
fn placeable(report: &PlaybackReport) -> bool {
    report.current.is_some() && plan_transfer(report, &every_capability(), 0, 0, false, "").is_ok()
}

enum Delivery {
    Sent,
    Full,
    Gone,
}

/// Queues a command, an answer, a snapshot or a notice: anything that must get through.
fn deliver(device: &mut Device, frame: Frame, now: Instant) -> Delivery {
    let Some(live) = device.live.as_mut() else {
        return Delivery::Gone;
    };
    match live.tx.try_send(frame) {
        Ok(()) => {
            live.full_since = None;
            Delivery::Sent
        }
        Err(TrySendError::Full(_)) => {
            live.full_since.get_or_insert(now);
            Delivery::Full
        }
        Err(TrySendError::Closed(_)) => Delivery::Gone,
    }
}

/// Queues a `devices` update, leaving [`HEADROOM`] free for what must get through.
fn deliver_update(device: &mut Device, frame: Frame, now: Instant) -> Delivery {
    let Some(live) = device.live.as_mut() else {
        return Delivery::Gone;
    };
    if live.tx.capacity() <= HEADROOM {
        live.full_since.get_or_insert(now);
        return Delivery::Full;
    }
    deliver(device, frame, now)
}

struct Recent {
    from: String,
    command_id: String,
    at: Instant,
    reply: CommandReply,
    answer: Option<Answer>,
}

/// How the device a command went to said it went.
#[derive(Debug, Clone)]
struct Answer {
    target: String,
    ok: bool,
    code: Option<String>,
    message: Option<String>,
}

fn answer_event(command_id: &str, answer: &Answer, ms: i64) -> Bytes {
    sse(
        "commandAck",
        &json!({
            "commandId": command_id,
            "targetDeviceId": answer.target,
            "ok": answer.ok,
            "errorCode": answer.code,
            "message": answer.message,
            "serverNowMs": ms,
        }),
    )
}

/// What a move of playback did, for its answer.
#[derive(Debug, Clone)]
struct Moved {
    skipped_local_count: usize,
    skipped_current_title: Option<String>,
    sleep_timer_dropped: bool,
}

/// A move of playback waiting for the receiving device. It is carried out where the answer
/// lands, so a controller that went away mid-move still leaves the music in one place.
struct TransferCommit {
    from_id: String,
    to_id: String,
    started: Instant,
    /// When the wait gives up: [`TRANSFER_WAIT`] at first, moved by each progress answer.
    deadline: Instant,
    /// The receiving device said at least once that it is still starting.
    progressed: bool,
    expired: bool,
    moved: Moved,
    planned: Planned,
    waiter: Option<oneshot::Sender<TransferResult>>,
}

/// What the source played when a move was planned, for telling whether the person chose other
/// music there while the move waits.
struct Planned {
    list_serial: Option<i64>,
    music: PlannedMusic,
}

enum PlannedMusic {
    /// The songs the move carries, with the source's own songs it left out and its current one.
    Queue(HashSet<String>),
    /// The station the move carries, by its id and its Radio Browser id.
    Station(Option<String>, Option<String>),
}

fn station_of(track: &NowPlayingTrack) -> (Option<String>, Option<String>) {
    (
        track.station_id.clone().filter(|s| is_station_id(s)),
        track.station_uuid.clone().filter(|s| is_station_uuid(s)),
    )
}

impl Planned {
    fn of(source: &Device, action: &Value) -> Self {
        let text = |value: &Value| value.as_str().map(str::to_string);
        let radio = source
            .report
            .current
            .as_ref()
            .is_some_and(|c| c.kind == TrackKind::Radio);
        let music = if radio {
            PlannedMusic::Station(text(&action["radioStationId"]), text(&action["radioStationUuid"]))
        } else {
            let carried = action["queueTrackIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(text);
            let own = source.report.queue_track_ids.iter().flatten().cloned();
            let current = source.report.current.as_ref().and_then(|c| c.track_id.clone());
            PlannedMusic::Queue(carried.chain(own).chain(current).collect())
        };
        Planned {
            list_serial: source.list_serial,
            music,
        }
    }

    /// Whether a report from the source shows other music chosen there: a newer list, a song
    /// outside the planned queue while the source names no list or another one, or another
    /// station.
    fn changed_by(&self, list_serial: Option<i64>, current: Option<&NowPlayingTrack>) -> bool {
        let newer_list = matches!((self.list_serial, list_serial), (Some(old), Some(new)) if new > old);
        let same_list = self.list_serial.is_some() && list_serial == self.list_serial;
        let other_music = current.is_some_and(|track| match &self.music {
            PlannedMusic::Queue(ids) => {
                !same_list && track.track_id.as_ref().is_some_and(|id| !ids.contains(id))
            }
            PlannedMusic::Station(id, uuid) => station_of(track) != (id.clone(), uuid.clone()),
        });
        newer_list || other_music
    }
}

enum PendingKind {
    Command { answer_by: Instant },
    Transfer(TransferCommit),
}

struct Pending {
    target: String,
    expires: Instant,
    kind: PendingKind,
}

/// A pending answer, by the device that sent the command and the command's id.
type PendingKey = (String, String);

/// A move waiting for its target, as the request that asked for it awaits it.
#[allow(
    clippy::disallowed_types,
    reason = "one request's own answer from its target, registered under the hub lock and awaited after it is let go; never under a gate root"
)]
type Started = (oneshot::Receiver<TransferResult>, PendingKey, Instant);

/// What a move's waiter finds once its deadline passed.
enum Waited {
    /// The receiving device said it is still starting: wait until then.
    Until(Instant),
    /// The move gave up, with this answer.
    GaveUp(&'static str),
    /// The move no longer waits here.
    Gone,
}

/// An install's listening session: when it began, and the newest list the person started.
#[derive(Debug, Clone, Copy)]
struct Memo {
    session: i64,
    list_serial: Option<i64>,
}

#[derive(Default)]
struct Bucket {
    user: String,
    devices: BTreeMap<String, Device>,
    active: Option<String>,
    active_from: Option<String>,
    active_revision: u64,
    recent: VecDeque<Recent>,
    pending: HashMap<PendingKey, Pending>,
    sent_queue: HashMap<String, u64>,
    changed: bool,
    flush_scheduled_at: Option<Instant>,
    /// The person's places by install, as stored and as this hub changed them since.
    stored: HashMap<String, StoredPlace>,
    /// Whether `stored` holds the person's places; false while reading them failed.
    places_ok: bool,
    memo: HashMap<String, Memo>,
    last_session: i64,
    prune_gen: Option<u64>,
}

impl Bucket {
    /// A new bucket's active revision starts at the server time, so it never repeats one an
    /// earlier bucket of the same person sent.
    fn new(user: &str, t: Moment, places_ok: bool) -> Self {
        Bucket {
            user: user.to_string(),
            active_revision: u64::try_from(t.ms).unwrap_or(0),
            places_ok,
            ..Bucket::default()
        }
    }

    /// Something the devices show changed: a `devices` event goes out soon.
    fn mark_dirty(&mut self, effects: &mut Effects) {
        self.changed = true;
        self.schedule(effects);
    }

    /// Asks for a flush soon. A flush asked for long ago and never run (its request was refused
    /// part way) is asked for again.
    fn schedule(&mut self, effects: &mut Effects) {
        let now = Instant::now();
        let waiting = self
            .flush_scheduled_at
            .is_some_and(|at| now.saturating_duration_since(at) < COALESCE * 10);
        if !waiting {
            self.flush_scheduled_at = Some(now);
            effects.flush = true;
        }
    }

    /// Adds the stored rows read for this person. A row is skipped when a delete made after it
    /// was written, or a newer row, is already known.
    fn merge(&mut self, rows: Rows, tombstones: &Tombstones) {
        let Rows::Read(rows) = rows else {
            return;
        };
        let user = user_key(&self.user);
        let purged = tombstones.purged.get(&user).map(|(ms, _)| *ms);
        for row in rows {
            let deleted = tombstones
                .deleted
                .get(&(user.clone(), row.base_device_id.clone()))
                .map(|(ms, _)| *ms);
            if purged.is_some_and(|ms| row.saved_ms <= ms) || deleted.is_some_and(|ms| row.saved_ms <= ms) {
                continue;
            }
            if self
                .stored
                .get(&row.base_device_id)
                .is_some_and(|held| held.saved_ms >= row.saved_ms)
            {
                continue;
            }
            self.stored.insert(row.base_device_id.clone(), row);
        }
        self.places_ok = true;
    }

    /// Takes the device's stream away; it stays listed for [`GRACE`] and live for [`BLIP`]. A
    /// device playing at the close writes its place.
    fn end_stream(&mut self, id: &str, streams: &mut usize, t: Moment, effects: &mut Effects) {
        let Some(device) = self.devices.get_mut(id) else {
            return;
        };
        let Some(live) = device.live.take() else {
            return;
        };
        *streams = streams.saturating_sub(1);
        device.grace_until = Some(t.at + GRACE);
        device.lost = Some((t.at, live.id));
        let playing = device.report.playing;
        effects.expire.push(id.to_string());
        effects.blips.push((id.to_string(), live.id));
        if playing {
            self.write_interpolated(id, t, effects);
        }
        self.mark_dirty(effects);
    }

    /// Takes the device off the list at once.
    fn forget(&mut self, id: &str, streams: &mut usize, effects: &mut Effects) {
        let Some(device) = self.devices.remove(id) else {
            return;
        };
        if device.live.is_some() {
            *streams = streams.saturating_sub(1);
        }
        if self.active.as_deref() == Some(id) {
            self.active = None;
            self.active_from = None;
            self.active_revision += 1;
        }
        self.sent_queue.remove(id);
        self.pending.retain(|(from, _), p| {
            p.target != id && (from != id || matches!(p.kind, PendingKind::Transfer(_)))
        });
        self.mark_dirty(effects);
    }

    /// A device that went silent: its place is written from its last report if it was playing,
    /// it is told with a `stale` frame, and it leaves at once.
    fn go_stale(&mut self, id: &str, streams: &mut usize, t: Moment, effects: &mut Effects) {
        let Some(device) = self.devices.get(id) else {
            return;
        };
        if device.report.playing && device.live.is_some() {
            let position = device.report.position_ms;
            let played = device.played_ms.unwrap_or(device.updated_at_ms);
            self.put_place(id, position, played, t, effects);
        }
        if let Some(device) = self.devices.get_mut(id) {
            device.report.playing = false;
            if let Some(live) = device.live.take() {
                *streams = streams.saturating_sub(1);
                let _ = live
                    .tx
                    .try_send(Frame::Last(sse("stale", &json!({ "reason": "stale" }))));
            }
        }
        self.forget(id, streams, effects);
    }

    fn prune(&mut self, t: Moment, streams: &mut usize, effects: &mut Effects) {
        let stale: Vec<String> = self
            .devices
            .iter()
            .filter(|(_, d)| d.is_stale(t.at))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.go_stale(&id, streams, t, effects);
        }
        let gone: Vec<String> = self
            .devices
            .iter()
            .filter(|(_, d)| d.live.is_none() && d.grace_until.is_some_and(|until| until <= t.at))
            .map(|(id, _)| id.clone())
            .collect();
        for id in gone {
            self.forget(&id, streams, effects);
        }
        self.pending.retain(|_, p| p.expires > t.at);
        while self
            .recent
            .front()
            .is_some_and(|r| t.at.saturating_duration_since(r.at) >= COMMAND_TTL)
        {
            self.recent.pop_front();
        }
    }

    /// Whether any device reports on a heartbeat that staleness needs checked.
    fn needs_timer(&self) -> bool {
        self.devices
            .values()
            .any(|d| d.reported && (d.report.playing || d.heartbeat_ms.is_some()))
    }

    fn ensure_prune_timer(&mut self, next_id: &mut u64, effects: &mut Effects) {
        if self.prune_gen.is_none() && self.needs_timer() {
            *next_id += 1;
            self.prune_gen = Some(*next_id);
            effects.prune = Some(*next_id);
        }
    }

    /// Every device as the others see it, and the person's places. A full view carries every
    /// queue; otherwise a queue goes out only when its device reported it since the last
    /// `devices` event, which is then recorded.
    fn payload(&mut self, full: bool, self_id: Option<&str>, t: Moment) -> Value {
        let mut devices = Vec::with_capacity(self.devices.len());
        for (id, d) in &self.devices {
            let queue_changed = self.sent_queue.get(id) != Some(&d.queue_seq);
            let report = if full || queue_changed {
                d.report.clone()
            } else {
                d.report.without_queue()
            };
            devices.push(DevicePlaybackState {
                device_id: id.clone(),
                base_device_id: d.base_id.clone(),
                name: d.name.clone(),
                platform: d.platform.clone(),
                app_version: d.app_version.clone(),
                online: d.live.is_some(),
                is_active: self.active.as_deref() == Some(id.as_str()),
                revision: d.revision,
                updated_at_server_ms: d.updated_at_ms,
                report,
            });
        }
        if !full {
            for (id, d) in self.devices.iter_mut() {
                self.sent_queue.insert(id.clone(), d.queue_seq);
                d.sent = Some(Sent {
                    report: comparable(&d.report),
                    updated_at_ms: d.updated_at_ms,
                });
            }
        }
        let mut value = json!({
            "serverNowMs": t.ms,
            "activeDeviceId": self.active,
            "activeRevision": self.active_revision,
            "devices": devices,
        });
        let places = self.places_ok.then(|| self.places(t));
        if let Some(map) = value.as_object_mut() {
            match places {
                Some(places) => {
                    map.insert("places".into(), Value::Array(places));
                }
                None => {
                    map.insert("placesUnavailable".into(), Value::Bool(true));
                }
            }
            if let Some(self_id) = self_id {
                map.insert("selfDeviceId".into(), Value::String(self_id.to_string()));
                if let Some(device) = self.devices.get(self_id) {
                    map.insert("selfBaseDeviceId".into(), Value::String(device.base_id.clone()));
                }
            }
        }
        value
    }

    /// The person's places, latest listening session first: the active device if it plays,
    /// the other playing devices by when their session began, then every other place by when
    /// it last played.
    fn places(&self, t: Moment) -> Vec<Value> {
        let rank = |id: &str, d: &Device| {
            (
                d.report.playing,
                self.active.as_deref() == Some(id),
                d.played_ms.unwrap_or(i64::MIN),
            )
        };
        let mut best: HashMap<&str, (&str, &Device)> = HashMap::new();
        for (id, d) in &self.devices {
            if d.report.current.is_none() || !d.is_live(t.at) {
                continue;
            }
            let active = self.active.as_deref() == Some(id.as_str());
            if !(d.report.playing || active || self.stored.contains_key(&d.base_id)) {
                continue;
            }
            let better = best
                .get(d.base_id.as_str())
                .is_none_or(|&(other_id, other)| rank(id.as_str(), d) > rank(other_id, other));
            if better {
                best.insert(d.base_id.as_str(), (id.as_str(), d));
            }
        }
        let mut rows: Vec<(u8, i64, String, Value)> = Vec::new();
        for (base, (id, d)) in &best {
            let stored = self.stored.get(*base);
            let session = self
                .memo
                .get(*base)
                .map(|m| m.session)
                .or(stored.map(|p| p.session))
                .unwrap_or(0);
            let played_at = if d.report.playing {
                t.ms
            } else {
                stored.map(|p| p.played_ms).max(d.played_ms).unwrap_or(0)
            };
            let active = self.active.as_deref() == Some(*id);
            let (tier, order) = match (d.report.playing, active) {
                (true, true) => (0, played_at),
                (true, false) => (1, session),
                _ => (2, played_at),
            };
            rows.push((
                tier,
                order,
                (*base).to_string(),
                json!({
                    "baseDeviceId": base,
                    "deviceId": id,
                    "name": d.name,
                    "platform": d.platform,
                    "live": true,
                    "playing": d.report.playing,
                    "session": session,
                    "playedAtServerMs": played_at,
                    "positionMs": d.report.position_ms,
                    "positionAtServerMs": d.updated_at_ms,
                    "current": d.report.current,
                    "queueCount": d.report.queue_count,
                }),
            ));
        }
        for (base, p) in &self.stored {
            if best.contains_key(base.as_str()) || p.played_ms < t.ms - PLACE_MAX_AGE_MS {
                continue;
            }
            rows.push((
                2,
                p.played_ms,
                base.clone(),
                json!({
                    "baseDeviceId": base,
                    "deviceId": Value::Null,
                    "name": p.name,
                    "platform": p.platform,
                    "live": false,
                    "playing": false,
                    "session": p.session,
                    "playedAtServerMs": p.played_ms,
                    "positionMs": p.position_ms,
                    "positionAtServerMs": p.saved_ms,
                    "current": p.current,
                    "queueCount": p.queue_count,
                }),
            ));
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
        rows.truncate(PLACES_MAX);
        rows.into_iter().map(|(_, _, _, row)| row).collect()
    }

    fn issue_session(&mut self, at_least: i64) -> i64 {
        let session = at_least.max(self.last_session + 1);
        self.last_session = session;
        session
    }

    /// The install's listening session, begun now when it has none.
    fn memo_of(&mut self, base: &str, ms: i64) -> Memo {
        if let Some(memo) = self.memo.get(base) {
            return *memo;
        }
        let memo = match self.stored.get(base) {
            Some(place) => Memo {
                session: place.session,
                list_serial: place.list_serial,
            },
            None => Memo {
                session: self.issue_session(ms),
                list_serial: None,
            },
        };
        self.memo.insert(base.to_string(), memo);
        memo
    }

    fn last_played(&self, base: &str) -> Option<i64> {
        self.devices
            .values()
            .filter(|d| d.base_id == base)
            .filter_map(|d| d.played_ms)
            .chain(self.stored.get(base).map(|p| p.played_ms))
            .max()
    }

    /// A report that plays at `play_at`: a new listening session begins on the install's first
    /// play, after ten minutes without playing, or when the person started a newer list.
    /// Returns whether one began.
    fn touch_session(&mut self, base: &str, play_at: i64, list_serial: Option<i64>, now: i64) -> bool {
        let last = self.last_played(base);
        let prior = self.memo.get(base).copied().or_else(|| {
            self.stored.get(base).map(|p| Memo {
                session: p.session,
                list_serial: p.list_serial,
            })
        });
        let old_serial = prior.and_then(|m| m.list_serial);
        let raised = matches!(
            (old_serial, list_serial),
            (Some(old), Some(new)) if new != old && (new > old || old > now + LIST_SERIAL_AHEAD_MS)
        );
        let gap = last.is_none_or(|last| play_at - last >= SESSION_GAP_MS);
        let kept_serial = if raised {
            list_serial
        } else {
            old_serial.or(list_serial)
        };
        let fresh = prior.is_none() || gap || raised;
        let memo = match prior {
            Some(prior) if !fresh => Memo {
                session: prior.session,
                list_serial: kept_serial,
            },
            _ => Memo {
                session: self.issue_session(now.max(prior.map_or(0, |p| p.session + 1))),
                list_serial: kept_serial,
            },
        };
        self.memo.insert(base.to_string(), memo);
        fresh
    }

    /// Writes the device's whole place at `position_ms`, last played at `played_ms`.
    fn put_place(&mut self, id: &str, position_ms: u64, played_ms: i64, t: Moment, effects: &mut Effects) {
        let Some(base) = self
            .devices
            .get(id)
            .filter(|d| placeable(&d.report))
            .map(|d| d.base_id.clone())
        else {
            return;
        };
        let memo = self.memo_of(&base, t.ms);
        let Some(device) = self.devices.get(id) else {
            return;
        };
        let Some(current) = device.report.current.clone() else {
            return;
        };
        let report = &device.report;
        let place = StoredPlace {
            base_device_id: base.clone(),
            name: device.name.clone(),
            platform: device.platform.clone(),
            session: memo.session,
            played_ms,
            saved_ms: t.ms,
            position_ms,
            current,
            queue_track_ids: report.queue_track_ids.clone().unwrap_or_default(),
            queue_window_offset: report.queue_window_offset,
            local_track_offsets: report.local_track_offsets.clone().unwrap_or_default(),
            queue_count: report.queue_count,
            queue_tracks: report.queue_tracks.clone().unwrap_or_default(),
            queue_index: report.queue_index,
            shuffle: report.shuffle,
            repeat: report.repeat,
            radio_seed_id: report.radio_seed_id.clone(),
            list_serial: memo.list_serial,
        };
        let key = place_key(report);
        self.stored.insert(base, place.clone());
        if let Some(device) = self.devices.get_mut(id) {
            device.wrote_at = Some(t.ms);
            device.wrote_session = Some(memo.session);
            device.put_key = Some(key);
        }
        effects.ops.push(PlaceOp::Put {
            username: self.user.clone(),
            place,
        });
    }

    /// Moves the device's stored place to `position_ms`; `played_ms` when it played.
    fn position_place(
        &mut self,
        id: &str,
        position_ms: u64,
        played_ms: Option<i64>,
        t: Moment,
        effects: &mut Effects,
    ) {
        let Some(base) = self.devices.get(id).map(|d| d.base_id.clone()) else {
            return;
        };
        let Some(place) = self.stored.get_mut(&base) else {
            return;
        };
        place.position_ms = position_ms;
        place.saved_ms = t.ms;
        if let Some(played_ms) = played_ms {
            place.played_ms = played_ms;
        }
        let op = PlaceOp::Position {
            username: self.user.clone(),
            base_device_id: base,
            track_id: place.current.track_id.clone(),
            position_ms,
            saved_ms: t.ms,
            played_ms: place.played_ms,
        };
        if let Some(device) = self.devices.get_mut(id) {
            device.wrote_at = Some(t.ms);
        }
        effects.ops.push(op);
    }

    /// A playing device's regular write: the whole place when it is the first of the session,
    /// the first after a delete, or the queue changed since the last; else the position.
    fn write_playing(&mut self, id: &str, position_ms: u64, t: Moment, effects: &mut Effects) {
        let Some(device) = self.devices.get(id) else {
            return;
        };
        let session = self.memo.get(&device.base_id).map(|m| m.session);
        let whole = device.wrote_at.is_none()
            || device.wrote_session != session
            || device.put_key != Some(place_key(&device.report))
            || !self.stored.contains_key(&device.base_id);
        if whole {
            self.put_place(id, position_ms, t.ms, t, effects);
        } else {
            self.position_place(id, position_ms, Some(t.ms), t, effects);
        }
    }

    /// Writes a playing device's place at where it reached now, capped past its last report.
    fn write_interpolated(&mut self, id: &str, t: Moment, effects: &mut Effects) {
        let Some(device) = self.devices.get(id) else {
            return;
        };
        let at = device.capped(t.ms);
        let position = position_at(&device.report, device.updated_at_ms, at);
        self.put_place(id, position, at, t, effects);
        if let Some(device) = self.devices.get_mut(id) {
            device.played_ms = Some(device.played_ms.map_or(at, |p| p.max(at)));
        }
    }

    /// Deletes the install's place; its next write is a whole place in a new session.
    fn delete_place(&mut self, base: &str, t: Moment, effects: &mut Effects) {
        self.stored.remove(base);
        self.memo.remove(base);
        for device in self.devices.values_mut().filter(|d| d.base_id == base) {
            device.wrote_at = None;
            device.wrote_session = None;
            device.put_key = None;
        }
        effects.ops.push(PlaceOp::Delete {
            username: self.user.clone(),
            base_device_id: base.to_string(),
        });
        effects
            .deleted
            .push((user_key(&self.user), base.to_string(), t.ms));
    }

    /// `id` reports its playback.
    fn report(
        &mut self,
        id: &str,
        request: ReportRequest,
        t: Moment,
        next_id: &mut u64,
        effects: &mut Effects,
    ) -> Result<u64, ConnectError> {
        let device = self.devices.get_mut(id).ok_or(ConnectError::NotConnected)?;
        let explicit = request.report.explicit_play;
        let heartbeat = request
            .heartbeat_ms
            .map(|hb| hb.clamp(HEARTBEAT_MIN_MS, HEARTBEAT_MAX_MS));
        let offline_at = request
            .played_offline
            .then_some(request.played_offline_at_server_ms.unwrap_or(t.ms));
        let mut next = request.report.bounded();
        next.explicit_play = false;
        let carries = next.carries_queue();
        let carries_rows = carries || next.queue_tracks.is_some() || next.local_track_offsets.is_some();
        let touches_queue = carries_rows
            || request.queue_revision.is_some()
            || request.queue_window_offset.is_some()
            || request.queue_count.is_some();
        let before = &device.report;
        let was_playing = before.playing;
        let was_reported = device.reported;
        let before_position = before.position_ms;
        let before_key = place_key(before);
        next.queue_revision = request.queue_revision.unwrap_or(before.queue_revision);
        next.queue_count = request.queue_count.unwrap_or(before.queue_count);
        next.queue_window_offset = request.queue_window_offset.unwrap_or(before.queue_window_offset);
        next.capabilities = request
            .capabilities
            .unwrap_or_else(|| before.capabilities.clone());
        if !carries && next.queue_revision == device.report.queue_revision {
            next.queue_track_ids = device.report.queue_track_ids.take();
            next.local_track_offsets = device.report.local_track_offsets.take();
            next.queue_tracks = device.report.queue_tracks.take();
        }
        let shown_before = (
            device.name.clone(),
            device.platform.clone(),
            device.app_version.clone(),
        );
        if let Some(name) = next.name.as_deref().map(clean_name).filter(|n| !n.is_empty()) {
            device.name = name;
        }
        if let Some(platform) = next.platform.as_deref().map(clean_name).filter(|n| !n.is_empty()) {
            device.platform = platform;
        }
        if let Some(version) = next
            .app_version
            .as_deref()
            .map(clean_name)
            .filter(|n| !n.is_empty())
        {
            device.app_version = version;
        }
        device.report = next;
        if touches_queue {
            device.queue_seq += 1;
        }
        device.reported = true;
        device.revision += 1;
        device.updated_at_ms = t.ms;
        device.reported_at = t.at;
        device.heartbeat_ms = heartbeat;
        if request.list_serial.is_some() {
            device.list_serial = request.list_serial;
        }
        let playing = device.report.playing;
        if playing {
            device
                .keepalive_ms
                .store(keepalive_ms(heartbeat), Ordering::Relaxed);
        }
        let shown_now = (
            device.name.clone(),
            device.platform.clone(),
            device.app_version.clone(),
        );
        let thrifty = !carries_rows
            && shown_before == shown_now
            && device
                .sent
                .as_ref()
                .is_some_and(|sent| sent.still_shows(&device.report, t.ms));
        let revision = device.revision;
        let name = device.name.clone();
        let base = device.base_id.clone();
        let now_key = place_key(&device.report);
        let position = device.report.position_ms;
        let mut changed = !thrifty;

        let played_at = offline_at.map(|at| {
            let floor = self.stored.get(&base).map_or(i64::MIN, |p| p.played_ms);
            at.max(floor).min(t.ms)
        });
        if playing || played_at.is_some() {
            let play_at = played_at.unwrap_or(t.ms);
            if self.touch_session(&base, play_at, request.list_serial, t.ms) {
                changed = true;
            }
            if let Some(device) = self.devices.get_mut(id) {
                device.played_ms = Some(device.played_ms.map_or(play_at, |p| p.max(play_at)));
            }
        }

        if playing
            && let Some((source, track, deadline)) = self
                .devices
                .get_mut(id)
                .and_then(|d| d.pending_source_delete.take())
            && t.at <= deadline
            && track == now_key.1
        {
            self.delete_place(&source, t, effects);
            changed = true;
        }

        let active_idle = self
            .active
            .as_ref()
            .and_then(|active| self.devices.get(active))
            .is_none_or(|d| !d.report.playing || d.live.is_none());
        let takes_over = playing && self.active.as_deref() != Some(id) && (explicit || active_idle);
        let mut previous_active: Option<String> = None;
        if takes_over {
            changed = true;
            let previous = self.active.replace(id.to_string());
            self.active_from = None;
            self.active_revision += 1;
            if let Some(previous) = previous {
                let sounding = self
                    .devices
                    .get(&previous)
                    .is_some_and(|d| d.report.playing && d.live.is_some());
                if sounding {
                    self.write_interpolated(&previous, t, effects);
                }
                previous_active = Some(previous);
            }
        }
        if playing && explicit {
            let mut pause_targets: Vec<String> = Vec::new();
            if let Some(ref prev) = previous_active {
                pause_targets.push(prev.clone());
            }
            for (other_id, other) in &self.devices {
                if other_id != id
                    && other.report.playing
                    && other.live.is_some()
                    && !pause_targets.iter().any(|known| known == other_id)
                {
                    pause_targets.push(other_id.clone());
                }
            }
            for target_id in pause_targets {
                let already_saved = previous_active.as_deref() == Some(target_id.as_str());
                let sounding = !already_saved
                    && self
                        .devices
                        .get(&target_id)
                        .is_some_and(|d| d.report.playing && d.live.is_some());
                if sounding {
                    self.write_interpolated(&target_id, t, effects);
                }
                if let Some(other) = self.devices.get_mut(&target_id) {
                    *next_id += 1;
                    let event = system_command(
                        format!("s{:x}-{:x}", t.ms, *next_id),
                        id,
                        &name,
                        json!({
                            "type": "pauseSystem",
                            "reason": "playing_elsewhere",
                            "byDeviceName": name,
                            "commandId": Value::Null,
                        }),
                        t.ms,
                    );
                    deliver(other, Frame::Event(event), t.at);
                }
            }
        }

        if let Some(at) = played_at {
            self.put_place(id, position, at, t, effects);
        } else if was_playing && !playing {
            let played = self.devices.get(id).and_then(|d| d.played_ms).unwrap_or(t.ms);
            self.put_place(id, position, played, t, effects);
        } else if playing {
            let due = self
                .devices
                .get(id)
                .and_then(|d| d.wrote_at)
                .is_none_or(|at| t.ms - at >= PLACE_CADENCE_MS);
            if before_key != now_key {
                self.put_place(id, position, t.ms, t, effects);
            } else if due {
                self.write_playing(id, position, t, effects);
            }
        } else if was_reported
            && !was_playing
            && before_key == now_key
            && position.abs_diff(before_position) >= SEEK_WHILE_PAUSED_MS
            && self
                .stored
                .get(&base)
                .is_some_and(|p| now_key.1.is_some() && p.current.track_id == now_key.1)
        {
            self.position_place(id, position, None, t, effects);
        }

        self.end_moves_changed_by(id, request.list_serial, next_id, t);
        self.ensure_prune_timer(next_id, effects);
        if changed {
            self.mark_dirty(effects);
        }
        Ok(revision)
    }

    /// Ends every move from `id` still waiting as `changed` when its report shows the person
    /// chose other music there; the receiving device is told to stop that move's start.
    fn end_moves_changed_by(&mut self, id: &str, list_serial: Option<i64>, next_id: &mut u64, t: Moment) {
        let current = self.devices.get(id).and_then(|d| d.report.current.clone());
        let ended: Vec<(String, String)> = self
            .pending
            .iter_mut()
            .filter_map(|((_, command_id), pending)| match &mut pending.kind {
                PendingKind::Transfer(commit)
                    if commit.from_id == id
                        && !commit.expired
                        && t.at <= commit.deadline
                        && commit.planned.changed_by(list_serial, current.as_ref()) =>
                {
                    commit.expired = true;
                    if let Some(waiter) = commit.waiter.take() {
                        let _ = waiter.send(TransferResult::refused("changed"));
                    }
                    Some((commit.to_id.clone(), command_id.clone()))
                }
                _ => None,
            })
            .collect();
        for (to_id, command_id) in ended {
            stop_move(self, &to_id, id, &command_id, next_id, t);
        }
    }

    /// The receiving device of a move says its start is still under way: the move waits up to
    /// [`PROGRESS_WINDOW`] more, never less than it already would and never past
    /// [`TRANSFER_HUB_CAP`]. Nothing is carried out,
    /// relayed or sent.
    fn progress(&mut self, caller: &str, ack: &AckRequest, t: Moment) -> AckOutcome {
        let Some(pending) = self
            .pending
            .iter_mut()
            .filter(|((from, id), _)| {
                *id == ack.command_id && ack.from_device_id.as_ref().is_none_or(|sender| sender == from)
            })
            .map(|(_, pending)| pending)
            .max_by_key(|pending| pending.target == caller)
        else {
            return AckOutcome::Unknown;
        };
        if pending.target != caller {
            return AckOutcome::NotTarget;
        }
        let PendingKind::Transfer(commit) = &mut pending.kind else {
            return AckOutcome::Unknown;
        };
        if commit.expired || t.at > commit.deadline {
            return AckOutcome::Expired;
        }
        commit.progressed = true;
        commit.deadline = commit
            .deadline
            .max((t.at + PROGRESS_WINDOW).min(commit.started + TRANSFER_HUB_CAP));
        AckOutcome::Progressed
    }

    fn remember_pending(&mut self, key: PendingKey, pending: Pending) {
        if self.pending.len() >= PENDING_ACKS
            && let Some(oldest) = self
                .pending
                .iter()
                .min_by_key(|(_, p)| p.expires)
                .map(|(key, _)| key.clone())
        {
            self.pending.remove(&oldest);
        }
        self.pending.insert(key, pending);
    }

    fn name_of(&self, id: &str) -> String {
        self.devices.get(id).map(|d| d.name.clone()).unwrap_or_default()
    }

    /// Tells the device that sent a command how it went, and returns what it was told.
    fn relay_ack(
        &mut self,
        key: &PendingKey,
        target: &str,
        ok: bool,
        code: Option<&str>,
        message: Option<&str>,
        t: Moment,
    ) -> Answer {
        let (from, command_id) = key;
        let answer = Answer {
            target: target.to_string(),
            ok,
            code: code.map(str::to_string),
            message: message.map(str::to_string),
        };
        if let Some(sender) = self.devices.get_mut(from) {
            deliver(
                sender,
                Frame::Event(answer_event(command_id, &answer, t.ms)),
                t.at,
            );
        }
        answer
    }

    /// The receiving device started: it becomes the one playing and ranks first among places,
    /// the one before stops playing and its place goes, and it pauses.
    fn commit_transfer(
        &mut self,
        commit: &TransferCommit,
        next_id: &mut u64,
        t: Moment,
        effects: &mut Effects,
    ) -> TransferResult {
        let playing_now = self
            .active
            .replace(commit.to_id.clone())
            .filter(|id| *id != commit.to_id && *id != commit.from_id);
        let carried_from = self.active_from.replace(commit.from_id.clone());
        let same_music = carried_from.as_deref() == Some(commit.from_id.as_str());
        self.active_revision += 1;
        let source_base = self.devices.get_mut(&commit.from_id).map(|source| {
            source.report.playing = false;
            source.base_id.clone()
        });
        if let Some(base) = source_base {
            self.delete_place(&base, t, effects);
        }
        if !same_music
            && let Some(other) = playing_now.as_deref()
            && self
                .devices
                .get(other)
                .is_some_and(|d| d.report.playing && d.live.is_some())
        {
            self.write_interpolated(other, t, effects);
        }
        let target_base = self.devices.get_mut(&commit.to_id).map(|target| {
            target.played_ms = Some(target.played_ms.map_or(t.ms, |p| p.max(t.ms)));
            target.base_id.clone()
        });
        if let Some(base) = target_base {
            self.memo_of(&base, t.ms);
        }
        let to_name = self.name_of(&commit.to_id);
        let mut paused = false;
        for id in std::iter::once(&commit.from_id).chain(playing_now.as_ref()) {
            if let Some(device) = self.devices.get_mut(id) {
                *next_id += 1;
                let reason = if *id == commit.from_id || same_music {
                    "transferred"
                } else {
                    "playing_elsewhere"
                };
                let event = system_command(
                    format!("s{:x}-{:x}", t.ms, *next_id),
                    &commit.to_id,
                    &to_name,
                    json!({
                        "type": "pauseSystem",
                        "reason": reason,
                        "byDeviceName": to_name,
                        "commandId": Value::Null,
                    }),
                    t.ms,
                );
                let sent = matches!(deliver(device, Frame::Event(event), t.at), Delivery::Sent);
                if *id == commit.from_id {
                    paused = sent;
                }
            }
        }
        self.mark_dirty(effects);
        TransferResult {
            ok: true,
            error_code: None,
            message: None,
            skipped_local_count: commit.moved.skipped_local_count,
            skipped_current_title: commit.moved.skipped_current_title.clone(),
            sleep_timer_dropped: commit.moved.sleep_timer_dropped,
            from_device_paused: paused,
        }
    }

    /// The sync half of a move: plans it, sends the target its `loadTransfer`, and registers the
    /// wait for its answer.
    fn begin_transfer(
        &mut self,
        session: &ConnectSession,
        request: &TransferRequest,
        next_id: &mut u64,
        t: Moment,
    ) -> Result<Result<Started, TransferResult>, ConnectError> {
        let refused = |code: &str| Ok(Err(TransferResult::refused(code)));
        let caller = self
            .devices
            .get_mut(&session.device_id)
            .ok_or(ConnectError::NotConnected)?;
        if !caller.take_token(t.at) {
            return Err(ConnectError::RateLimited);
        }
        let Some(from_id) = request.from_device_id.clone().or_else(|| self.active.clone()) else {
            return refused("nothing_playing");
        };
        if from_id == request.to_device_id {
            return refused("already_there");
        }
        let Some(from) = self.devices.get(&from_id) else {
            return refused("source_offline");
        };
        if !from.reported {
            return refused("nothing_playing");
        }
        let Some(to) = self.devices.get(&request.to_device_id) else {
            return refused("target_offline");
        };
        if to.live.is_none() {
            return refused("target_offline");
        }
        if !to.report.capabilities.can_receive_playback {
            return refused("target_cannot_play");
        }
        let at = if from.report.playing {
            from.capped(t.ms)
        } else {
            t.ms
        };
        let mut plan = match plan_transfer(
            &from.report,
            &to.report.capabilities,
            from.updated_at_ms,
            at,
            request.play,
            &from.name,
        ) {
            Ok(plan) => plan,
            Err(code) => return refused(code),
        };
        let planned = Planned::of(from, &plan.action);
        if let Some(action) = plan.action.as_object_mut() {
            let expires_ms = t.ms + TRANSFER_WAIT.as_millis() as i64;
            action.insert("expiresAtServerMs".into(), json!(expires_ms));
            action.insert(
                "giveUpAtServerMs".into(),
                json!(t.ms + TRANSFER_CAP.as_millis() as i64),
            );
            action.insert(
                "positionAtServerMs".into(),
                if plan.position_running {
                    json!(at)
                } else {
                    Value::Null
                },
            );
        }
        *next_id += 1;
        let command_id = format!("t{:x}-{:x}", t.ms, *next_id);
        let caller_name = self.name_of(&session.device_id);
        let event = system_command(
            command_id.clone(),
            &session.device_id,
            &caller_name,
            plan.action.clone(),
            t.ms,
        );
        let Some(target) = self.devices.get_mut(&request.to_device_id) else {
            return refused("target_offline");
        };
        if !matches!(deliver(target, Frame::Event(event), t.at), Delivery::Sent) {
            return refused("target_unresponsive");
        }
        #[allow(
            clippy::disallowed_methods,
            reason = "one request's own answer from its target, registered under the hub lock and awaited after it is let go; never under a gate root"
        )]
        let (tx, rx) = oneshot::channel::<TransferResult>();
        let key = (session.device_id.clone(), command_id);
        let deadline = t.at + TRANSFER_WAIT;
        self.remember_pending(
            key.clone(),
            Pending {
                target: request.to_device_id.clone(),
                expires: t.at + COMMAND_TTL,
                kind: PendingKind::Transfer(TransferCommit {
                    from_id,
                    to_id: request.to_device_id.clone(),
                    started: t.at,
                    deadline,
                    progressed: false,
                    expired: false,
                    moved: Moved {
                        skipped_local_count: plan.skipped_local_count,
                        skipped_current_title: plan.skipped_current_title,
                        sleep_timer_dropped: plan.sleep_timer_dropped,
                    },
                    planned,
                    waiter: Some(tx),
                }),
            },
        );
        Ok(Ok((rx, key, deadline)))
    }
}

/// What a change leaves to do once the lock is let go, and the place ops it sends before.
#[derive(Default)]
struct Effects {
    flush: bool,
    expire: Vec<String>,
    blips: Vec<(String, u64)>,
    prune: Option<u64>,
    ops: Vec<PlaceOp>,
    deleted: Vec<(String, String, i64)>,
    purged: Vec<(String, i64)>,
}

/// Deletes made recently, by person and install and by person, each with the server time it
/// was made at and how long it is kept.
#[derive(Default)]
struct Tombstones {
    deleted: HashMap<(String, String), (i64, Instant)>,
    purged: HashMap<String, (i64, Instant)>,
}

#[derive(Default)]
struct HubState {
    buckets: HashMap<String, Bucket>,
    streams: usize,
    next_id: u64,
    tombstones: Tombstones,
}

struct Inner {
    state: Mutex<HubState>,
    max_streams: usize,
    places: Option<Arc<dyn PlaceStore>>,
    clock: HubClock,
}

/// Octo Connect's devices, per person.
#[derive(Clone)]
pub struct ConnectHub {
    inner: Arc<Inner>,
}

impl Default for ConnectHub {
    fn default() -> Self {
        ConnectHub::new(ConnectHub::max_streams_from_env())
    }
}

enum Job {
    Flush,
    Expire(String),
    BlipLapsed(String, u64),
    Prune(u64),
}

/// A device's event stream. Dropping it (the connection closed) starts the device's grace.
#[allow(
    clippy::disallowed_types,
    reason = "one device's bounded event queue, read only by its own HTTP response body; it never crosses a gate root"
)]
pub struct Subscription {
    rx: mpsc::Receiver<Frame>,
    keepalive_ms: Arc<AtomicU64>,
    guard: StreamGuard,
}

struct StreamGuard {
    hub: ConnectHub,
    username: String,
    device_id: String,
    stream_id: u64,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.hub.closed(&self.username, &self.device_id, self.stream_id);
    }
}

impl Subscription {
    /// The device id this stream belongs to.
    pub fn device_id(&self) -> &str {
        &self.guard.device_id
    }

    /// How many frames wait in this stream's queue.
    pub fn queued(&self) -> usize {
        self.rx.len()
    }

    /// The next frame, or a keepalive comment after the device's keepalive without one; `None`
    /// once the stream is closed.
    #[allow(
        clippy::disallowed_methods,
        reason = "waits on this device's own bounded queue inside its response body; never under a gate root"
    )]
    pub async fn next_bytes(&mut self) -> Option<(Bytes, bool)> {
        let keepalive = Duration::from_millis(self.keepalive_ms.load(Ordering::Relaxed));
        match tokio::time::timeout(keepalive, self.rx.recv()).await {
            Err(_) => Some((Bytes::from_static(b": keepalive\n\n"), false)),
            Ok(Some(Frame::Event(bytes))) => Some((bytes, false)),
            Ok(Some(Frame::Last(bytes))) => Some((bytes, true)),
            Ok(None) => None,
        }
    }

    /// The stream as an HTTP body: events, keepalives, and the end.
    pub fn into_body_stream(self) -> impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Send {
        futures::stream::unfold(Some(self), |subscription| async move {
            let mut subscription = subscription?;
            match subscription.next_bytes().await {
                Some((bytes, false)) => Some((Ok(bytes), Some(subscription))),
                Some((bytes, true)) => Some((Ok(bytes), None)),
                None => None,
            }
        })
    }
}

impl ConnectHub {
    /// A hub that keeps no places, on the wall clock.
    pub fn new(max_streams: usize) -> Self {
        ConnectHub::build(max_streams, None, wall_clock())
    }

    /// A hub that keeps places in `places`, on `clock`. The store's writer starts here.
    pub fn with_places(max_streams: usize, places: Arc<dyn PlaceStore>, clock: HubClock) -> Self {
        places.start();
        ConnectHub::build(max_streams, Some(places), clock)
    }

    fn build(max_streams: usize, places: Option<Arc<dyn PlaceStore>>, clock: HubClock) -> Self {
        ConnectHub {
            inner: Arc::new(Inner {
                state: Mutex::new(HubState::default()),
                max_streams: max_streams.max(1),
                places,
                clock,
            }),
        }
    }

    /// `OCTO_CONNECT_MAX_STREAMS`, or [`DEFAULT_MAX_STREAMS`].
    pub fn max_streams_from_env() -> usize {
        std::env::var("OCTO_CONNECT_MAX_STREAMS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_MAX_STREAMS)
    }

    /// Applies every place op sent so far and stops the store; ops after it are dropped.
    pub async fn close_places(&self) {
        if let Some(places) = &self.inner.places {
            places.close().await;
        }
    }

    fn moment(&self) -> Moment {
        Moment {
            at: Instant::now(),
            ms: (self.inner.clock)(),
        }
    }

    fn fresh_bucket(&self, username: &str, t: Moment) -> Bucket {
        Bucket::new(username, t, self.inner.places.is_none())
    }

    /// `username`'s stored places, or why they could not be read within [`PLACES_READ_WAIT`].
    pub async fn read_places(&self, username: &str) -> Rows {
        let Some(places) = &self.inner.places else {
            return Rows::NotRead;
        };
        match tokio::time::timeout(PLACES_READ_WAIT, places.read(username)).await {
            Ok(Ok(rows)) => Rows::Read(rows),
            _ => Rows::Failed,
        }
    }

    /// Reads the caller's places, then opens its event stream.
    pub async fn open_read(&self, session: &ConnectSession, name: &str) -> Result<Subscription, OpenRefusal> {
        let rows = self.read_places(&session.username).await;
        self.open_with(session, name, rows)
    }

    /// Opens `session`'s event stream with the places the hub holds.
    pub fn open(&self, session: &ConnectSession, name: &str) -> Result<Subscription, OpenRefusal> {
        self.open_with(session, name, Rows::NotRead)
    }

    /// Opens `session`'s event stream, replacing an earlier stream of the same device, after
    /// adding `rows` to the person's places. Its first event is a `snapshot` of every device and
    /// place.
    pub fn open_with(
        &self,
        session: &ConnectSession,
        name: &str,
        rows: Rows,
    ) -> Result<Subscription, OpenRefusal> {
        let t = self.moment();
        self.locked(&session.username, |state, effects| {
            let HubState {
                buckets,
                streams,
                next_id,
                tombstones,
            } = state;
            let bucket = buckets
                .entry(session.username.clone())
                .or_insert_with(|| self.fresh_bucket(&session.username, t));
            bucket.merge(rows, tombstones);
            bucket.prune(t, streams, effects);
            let replacing = bucket
                .devices
                .get(&session.device_id)
                .is_some_and(|d| d.live.is_some());
            if !replacing {
                let live = bucket.devices.values().filter(|d| d.live.is_some()).count();
                if live >= STREAMS_PER_USER {
                    return Err(OpenRefusal::TooManyStreams);
                }
                if *streams >= self.inner.max_streams {
                    return Err(OpenRefusal::ServerBusy);
                }
                if !bucket.devices.contains_key(&session.device_id)
                    && bucket.devices.len() >= DEVICES_PER_USER
                {
                    return Err(OpenRefusal::TooManyDevices);
                }
                *streams += 1;
            }
            *next_id += 1;
            let stream_id = *next_id;
            #[allow(
                clippy::disallowed_methods,
                reason = "one device's bounded event queue (64), read only by its own HTTP response body; never under a gate root"
            )]
            let (tx, rx) = mpsc::channel(STREAM_BUFFER);
            let played_before = bucket
                .stored
                .get(&session.base_device_id)
                .map(|p| p.played_ms);
            let device = bucket
                .devices
                .entry(session.device_id.clone())
                .or_insert_with(|| {
                    let mut device = Device::new(&session.base_device_id, t);
                    device.played_ms = played_before;
                    device
                });
            let name = clean_name(name);
            if !name.is_empty() {
                device.name = name;
            }
            device.base_id.clone_from(&session.base_device_id);
            device.api_key_id.clone_from(&session.api_key_id);
            device.live = Some(Live {
                id: stream_id,
                tx,
                full_since: None,
            });
            device.lost = None;
            device.grace_until = None;
            device.resync = false;
            let keepalive_ms = Arc::clone(&device.keepalive_ms);
            let snapshot = bucket.payload(true, Some(&session.device_id), t);
            if let Some(device) = bucket.devices.get_mut(&session.device_id) {
                deliver(device, Frame::Event(sse("snapshot", &snapshot)), t.at);
            }
            bucket.mark_dirty(effects);
            Ok(Subscription {
                rx,
                keepalive_ms,
                guard: StreamGuard {
                    hub: self.clone(),
                    username: session.username.clone(),
                    device_id: session.device_id.clone(),
                    stream_id,
                },
            })
        })
    }

    /// Reads `username`'s places, then answers every device and place.
    pub async fn devices_read(&self, username: &str) -> Value {
        let rows = self.read_places(username).await;
        self.devices_with(username, rows)
    }

    /// Every device of `username`, with every queue, and the places the hub holds.
    pub fn devices(&self, username: &str) -> Value {
        self.devices_with(username, Rows::NotRead)
    }

    /// Every device of `username`, with every queue, and the person's places with `rows` added.
    pub fn devices_with(&self, username: &str, rows: Rows) -> Value {
        let t = self.moment();
        self.locked(username, |state, effects| {
            let HubState {
                buckets,
                streams,
                tombstones,
                ..
            } = state;
            match buckets.get_mut(username) {
                Some(bucket) => {
                    bucket.merge(rows, tombstones);
                    bucket.prune(t, streams, effects);
                    bucket.payload(true, None, t)
                }
                None => {
                    let mut bucket = self.fresh_bucket(username, t);
                    bucket.merge(rows, tombstones);
                    bucket.payload(true, None, t)
                }
            }
        })
    }

    /// `session`'s device reports its playback. A report that leaves out its queue, the queue's
    /// revision, place or length, or the device's capabilities keeps the last ones. Pressing
    /// play (`explicitPlay`) makes it the device that plays and pauses the one before; any
    /// playing report takes over when the device that was playing is paused or gone.
    pub fn publish(&self, session: &ConnectSession, request: ReportRequest) -> Result<u64, ConnectError> {
        let t = self.moment();
        self.locked(&session.username, |state, effects| {
            let HubState {
                buckets,
                streams,
                next_id,
                ..
            } = state;
            let bucket = buckets
                .get_mut(&session.username)
                .ok_or(ConnectError::NotConnected)?;
            bucket.prune(t, streams, effects);
            bucket.report(&session.device_id, request, t, next_id, effects)
        })
    }

    /// Sends `request.action` from `session`'s device to another of the same person's devices.
    /// A retry of a command already delivered gets the first try's whole outcome: the same
    /// reply, and the target's answer sent again once it came. A retry while the first try
    /// still waits for its answer is not sent again. One that could not be delivered, or whose
    /// first try had no answer within [`ANSWER_WAIT`], is sent again.
    pub fn command(
        &self,
        session: &ConnectSession,
        request: &CommandRequest,
    ) -> Result<CommandReply, ConnectError> {
        request.action.check().map_err(ConnectError::BadAction)?;
        let command_id = request.command_id.trim();
        if command_id.is_empty()
            || command_id.len() > COMMAND_ID_MAX
            || !command_id.chars().all(|c| c.is_ascii_graphic())
        {
            return Err(ConnectError::BadCommandId);
        }
        let t = self.moment();
        self.locked(&session.username, |state, effects| {
            let HubState { buckets, streams, .. } = state;
            let bucket = buckets
                .get_mut(&session.username)
                .ok_or(ConnectError::NotConnected)?;
            bucket.prune(t, streams, effects);
            let key = (session.device_id.clone(), command_id.to_string());
            if let Some(earlier) = bucket
                .recent
                .iter()
                .find(|r| r.from == session.device_id && r.command_id == command_id)
            {
                let reply = earlier.reply.clone();
                if let Some(answer) = earlier.answer.clone() {
                    if let Some(sender) = bucket.devices.get_mut(&session.device_id) {
                        deliver(
                            sender,
                            Frame::Event(answer_event(command_id, &answer, t.ms)),
                            t.at,
                        );
                    }
                    return Ok(reply);
                }
                let waiting = bucket.pending.get(&key).is_some_and(
                    |p| matches!(p.kind, PendingKind::Command { answer_by } if t.at < answer_by),
                );
                if waiting {
                    return Ok(reply);
                }
            }
            let sender = bucket
                .devices
                .get_mut(&session.device_id)
                .ok_or(ConnectError::NotConnected)?;
            if !sender.take_token(t.at) {
                return Err(ConnectError::RateLimited);
            }
            let from_name = sender.name.clone();
            let event = sse(
                "command",
                &json!({
                    "commandId": command_id,
                    "fromDeviceId": session.device_id,
                    "fromDeviceName": from_name,
                    "serverNowMs": t.ms,
                    "action": request.action,
                }),
            );
            let delivery = match bucket.devices.get_mut(&request.target_device_id) {
                Some(target) => deliver(target, Frame::Event(event), t.at),
                None => Delivery::Gone,
            };
            let (accepted, error_code) = match delivery {
                Delivery::Sent => (true, None),
                Delivery::Full => (false, Some("target_busy".to_string())),
                Delivery::Gone => (false, Some("target_offline".to_string())),
            };
            if bucket
                .devices
                .get(&request.target_device_id)
                .is_some_and(|d| d.stalled(t.at))
            {
                bucket.end_stream(&request.target_device_id, streams, t, effects);
            }
            let reply = CommandReply {
                accepted,
                command_id: command_id.to_string(),
                error_code,
            };
            if accepted {
                bucket.remember_pending(
                    key,
                    Pending {
                        target: request.target_device_id.clone(),
                        expires: t.at + COMMAND_TTL,
                        kind: PendingKind::Command {
                            answer_by: t.at + ANSWER_WAIT,
                        },
                    },
                );
                bucket
                    .recent
                    .retain(|r| r.from != session.device_id || r.command_id != command_id);
                if bucket.recent.len() >= RECENT_COMMANDS {
                    bucket.recent.pop_front();
                }
                bucket.recent.push_back(Recent {
                    from: session.device_id.clone(),
                    command_id: command_id.to_string(),
                    at: t.at,
                    reply: reply.clone(),
                    answer: None,
                });
            }
            Ok(reply)
        })
    }

    /// The device a command went to says how it went. Only that device may answer it; the
    /// answer goes to the device that sent the command. An answer to a move of playback carries
    /// the move out here, whether or not the request that asked for it is still waiting. A move
    /// whose target says it gave up waiting for sound (`target_slow`) also tells the target to
    /// stop what that move started. A progress answer only lets a move wait longer.
    pub fn ack(&self, session: &ConnectSession, ack: &AckRequest) -> AckOutcome {
        let t = self.moment();
        self.locked(&session.username, |state, effects| {
            let HubState {
                buckets,
                streams,
                next_id,
                ..
            } = state;
            let Some(bucket) = buckets.get_mut(&session.username) else {
                return AckOutcome::Unknown;
            };
            bucket.prune(t, streams, effects);
            if ack.progress {
                return bucket.progress(&session.device_id, ack, t);
            }
            let Some(ok) = ack.ok else {
                return AckOutcome::Unknown;
            };
            let Some(key) = bucket
                .pending
                .iter()
                .find(|((from, id), p)| {
                    *id == ack.command_id
                        && p.target == session.device_id
                        && ack.from_device_id.as_ref().is_none_or(|sender| sender == from)
                })
                .map(|(key, _)| key.clone())
            else {
                return AckOutcome::Unknown;
            };
            let Some(pending) = bucket.pending.remove(&key) else {
                return AckOutcome::Unknown;
            };
            match pending.kind {
                PendingKind::Command { .. } => {
                    let answer = bucket.relay_ack(
                        &key,
                        &session.device_id,
                        ok,
                        ack.error_code.as_deref(),
                        ack.message.as_deref(),
                        t,
                    );
                    let (from, command_id) = &key;
                    if let Some(recent) = bucket
                        .recent
                        .iter_mut()
                        .find(|r| r.from == *from && r.command_id == *command_id)
                    {
                        recent.answer = Some(answer);
                    }
                    AckOutcome::Relayed
                }
                PendingKind::Transfer(commit) if commit.expired || t.at > commit.deadline => {
                    bucket.relay_ack(
                        &key,
                        &session.device_id,
                        false,
                        Some("transfer_expired"),
                        None,
                        t,
                    );
                    let wanted_there = bucket.active.as_deref() == Some(session.device_id.as_str())
                        || bucket.pending.values().any(|p| {
                            p.target == session.device_id
                                && matches!(&p.kind, PendingKind::Transfer(c) if !c.expired && t.at <= c.deadline)
                        });
                    if ok && !wanted_there {
                        stop_move(bucket, &session.device_id, &commit.from_id, &key.1, next_id, t);
                    }
                    AckOutcome::Expired
                }
                PendingKind::Transfer(mut commit) => {
                    let result = if ok {
                        bucket.commit_transfer(&commit, next_id, t, effects)
                    } else {
                        TransferResult {
                            ok: false,
                            error_code: Some(
                                ack.error_code
                                    .clone()
                                    .unwrap_or_else(|| "target_failed".to_string()),
                            ),
                            message: ack.message.clone(),
                            skipped_local_count: commit.moved.skipped_local_count,
                            skipped_current_title: commit.moved.skipped_current_title.clone(),
                            sleep_timer_dropped: commit.moved.sleep_timer_dropped,
                            from_device_paused: false,
                        }
                    };
                    bucket.relay_ack(
                        &key,
                        &session.device_id,
                        ok,
                        ack.error_code.as_deref(),
                        ack.message.as_deref(),
                        t,
                    );
                    if !ok && ack.error_code.as_deref() == Some("target_slow") {
                        stop_move(bucket, &session.device_id, &commit.from_id, &key.1, next_id, t);
                    }
                    if let Some(waiter) = commit.waiter.take() {
                        let _ = waiter.send(result);
                    }
                    AckOutcome::Relayed
                }
            }
        })
    }

    /// Moves playback from one device to another of the same person's. Nothing is paused until
    /// the receiving device says it started, and that answer carries the move out on its own,
    /// so music never stops for a device that is asleep, cannot play the songs, or is not there,
    /// and never plays in two places because the asking device went away.
    pub async fn transfer(
        &self,
        session: &ConnectSession,
        request: &TransferRequest,
    ) -> Result<TransferResult, ConnectError> {
        let t = self.moment();
        let started = self.locked(&session.username, |state, effects| {
            let HubState {
                buckets,
                streams,
                next_id,
                ..
            } = state;
            let bucket = buckets
                .get_mut(&session.username)
                .ok_or(ConnectError::NotConnected)?;
            bucket.prune(t, streams, effects);
            bucket.begin_transfer(session, request, next_id, t)
        })?;
        match started {
            Ok(waiting) => Ok(self.await_transfer(&session.username, waiting).await),
            Err(refusal) => Ok(refusal),
        }
    }

    /// Waits for a move's answer: [`TRANSFER_WAIT`] at first, then for as long as the receiving
    /// device keeps saying it is still starting, never past [`TRANSFER_HUB_CAP`]. A move still
    /// waiting then gives up; one whose waiter was dropped gives up at once.
    #[allow(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "one request's bounded wait (at most 32 s) for its own target's answer; registered under the hub lock and awaited after it is let go, never under a gate root"
    )]
    async fn await_transfer(&self, username: &str, started: Started) -> TransferResult {
        let (mut rx, key, mut deadline) = started;
        loop {
            match tokio::time::timeout_at(deadline, &mut rx).await {
                Ok(Ok(result)) => return result,
                Ok(Err(_)) => return TransferResult::refused("target_unresponsive"),
                Err(_) => {}
            }
            match self.waited(username, &key) {
                Waited::Until(next) => deadline = next,
                Waited::GaveUp(code) => return TransferResult::refused(code),
                Waited::Gone => {
                    return rx
                        .try_recv()
                        .unwrap_or_else(|_| TransferResult::refused("target_unresponsive"));
                }
            }
        }
    }

    /// A move's waiter reached its deadline: it waits on when progress moved the deadline, and
    /// otherwise gives up. A move that made progress tells its target to stop that start, and
    /// answers `target_slow` when it reached the cap.
    fn waited(&self, username: &str, key: &PendingKey) -> Waited {
        let t = self.moment();
        self.locked(username, |state, _| {
            let HubState { buckets, next_id, .. } = state;
            let Some(bucket) = buckets.get_mut(username) else {
                return Waited::Gone;
            };
            let Some(Pending {
                target,
                kind: PendingKind::Transfer(commit),
                ..
            }) = bucket.pending.get_mut(key)
            else {
                return Waited::Gone;
            };
            if commit.expired {
                return Waited::Gone;
            }
            if t.at < commit.deadline {
                return Waited::Until(commit.deadline);
            }
            commit.expired = true;
            commit.waiter = None;
            if !commit.progressed {
                return Waited::GaveUp("target_unresponsive");
            }
            let capped = commit.deadline >= commit.started + TRANSFER_HUB_CAP;
            let (target, from_id) = (target.clone(), commit.from_id.clone());
            stop_move(bucket, &target, &from_id, &key.1, next_id, t);
            Waited::GaveUp(if capped {
                "target_slow"
            } else {
                "target_unresponsive"
            })
        })
    }

    /// Takes the music of the install `request.from_base_device_id` to `session`'s device: from
    /// that install's live device as a move, else from its stored place as an action the caller
    /// loads itself. Refused as `changed` when that install now plays another song than the one
    /// the caller expects.
    pub async fn resume(
        &self,
        session: &ConnectSession,
        request: &ResumeRequest,
    ) -> Result<ResumeOutcome, ConnectError> {
        let rows = self.read_places(&session.username).await;
        let t = self.moment();
        let started = self.locked(&session.username, |state, effects| {
            let HubState {
                buckets,
                streams,
                next_id,
                tombstones,
            } = state;
            let bucket = buckets
                .get_mut(&session.username)
                .ok_or(ConnectError::NotConnected)?;
            bucket.merge(rows, tombstones);
            bucket.prune(t, streams, effects);
            let caller = bucket
                .devices
                .get_mut(&session.device_id)
                .ok_or(ConnectError::NotConnected)?;
            caller.report.capabilities = request.capabilities.clone();
            let base = request.from_base_device_id.as_str();
            let source = bucket
                .devices
                .iter()
                .filter(|(id, d)| {
                    d.base_id == base
                        && d.live.is_some()
                        && d.report.current.is_some()
                        && id.as_str() != session.device_id
                })
                .max_by_key(|(_, d)| (d.report.playing, d.played_ms))
                .map(|(id, d)| {
                    let track = d.report.current.as_ref().and_then(|c| c.track_id.clone());
                    (id.clone(), track)
                });
            if let Some((source_id, track)) = source {
                if track != request.expect_track_id {
                    return Ok(Err(ResumeOutcome::Refused("changed".into())));
                }
                let moving = TransferRequest {
                    from_device_id: Some(source_id),
                    to_device_id: session.device_id.clone(),
                    play: true,
                };
                return match bucket.begin_transfer(session, &moving, next_id, t)? {
                    Ok(waiting) => Ok(Ok(waiting)),
                    Err(refusal) => Ok(Err(ResumeOutcome::Moved(refusal))),
                };
            }
            let Some(place) = bucket.stored.get(base) else {
                return Ok(Err(ResumeOutcome::Refused("no_place".into())));
            };
            if place.current.track_id != request.expect_track_id {
                return Ok(Err(ResumeOutcome::Refused("changed".into())));
            }
            let mut plan = match plan_transfer(
                &place.report(),
                &request.capabilities,
                place.saved_ms,
                place.saved_ms,
                true,
                &place.name,
            ) {
                Ok(plan) => plan,
                Err(code) => return Ok(Err(ResumeOutcome::Refused(code.to_string()))),
            };
            if let Some(action) = plan.action.as_object_mut() {
                action.insert("positionAtServerMs".into(), Value::Null);
                action.insert("sleepTimer".into(), Value::Null);
            }
            let planned = plan.action["current"]["trackId"]
                .as_str()
                .or_else(|| {
                    plan.action["startIndex"]
                        .as_u64()
                        .and_then(|i| plan.action["queueTrackIds"][i as usize].as_str())
                })
                .map(str::to_string);
            if let Some(caller) = bucket.devices.get_mut(&session.device_id) {
                caller.pending_source_delete = Some((base.to_string(), planned, t.at + RESUME_DELETE_WINDOW));
            }
            bucket.mark_dirty(effects);
            Ok(Err(ResumeOutcome::Local(plan.action)))
        })?;
        match started {
            Ok(waiting) => Ok(ResumeOutcome::Moved(
                self.await_transfer(&session.username, waiting).await,
            )),
            Err(outcome) => Ok(outcome),
        }
    }

    /// `session`'s device signs off: its place is written if it was playing, and it leaves the
    /// list at once.
    pub fn leave(&self, session: &ConnectSession) {
        let t = self.moment();
        self.locked(&session.username, |state, effects| {
            let HubState { buckets, streams, .. } = state;
            if let Some(bucket) = buckets.get_mut(&session.username) {
                if bucket
                    .devices
                    .get(&session.device_id)
                    .is_some_and(|d| d.report.playing)
                {
                    bucket.write_interpolated(&session.device_id, t, effects);
                }
                bucket.forget(&session.device_id, streams, effects);
                if bucket.devices.is_empty() {
                    buckets.remove(&session.username);
                    effects.flush = false;
                }
            }
        });
    }

    /// Every device of `username` is told its sign-in ended, and leaves.
    pub fn revoke_user(&self, username: &str) {
        let key = user_key(username);
        self.locked(username, |state, _| {
            let HubState { buckets, streams, .. } = state;
            let found: Vec<String> = buckets
                .keys()
                .filter(|k| k.eq_ignore_ascii_case(&key))
                .cloned()
                .collect();
            for user in found {
                if let Some(bucket) = buckets.remove(&user) {
                    for (_, mut device) in bucket.devices {
                        revoke_stream(&mut device, streams);
                    }
                }
            }
        });
    }

    /// The install `base_device_id` of `username` was taken off the Family list: each of its
    /// streams (every browser tab of it too) is told so and leaves, and its place is deleted
    /// whether or not it is connected.
    pub fn revoke_device(&self, username: &str, base_device_id: &str) {
        let t = self.moment();
        let mut effects = Effects::default();
        let mut owner = String::new();
        {
            let mut guard = self.inner.state.lock();
            let HubState { buckets, streams, .. } = &mut *guard;
            for (user, bucket) in buckets.iter_mut() {
                if !user.eq_ignore_ascii_case(username.trim()) {
                    continue;
                }
                owner.clone_from(user);
                let ids: Vec<String> = bucket
                    .devices
                    .iter()
                    .filter(|(id, d)| d.base_id == base_device_id || id.as_str() == base_device_id)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in ids {
                    if let Some(device) = bucket.devices.get_mut(&id) {
                        revoke_stream(device, streams);
                    }
                    bucket.forget(&id, streams, &mut effects);
                }
                bucket.delete_place(base_device_id, t, &mut effects);
            }
            if owner.is_empty() {
                effects.ops.push(PlaceOp::Delete {
                    username: user_key(username),
                    base_device_id: base_device_id.to_string(),
                });
                effects
                    .deleted
                    .push((user_key(username), base_device_id.to_string(), t.ms));
            }
            self.settle(&mut guard, &mut effects);
        }
        if !owner.is_empty() {
            self.apply(&owner, effects);
        }
    }

    /// `username`'s account was deleted: every place of theirs goes, and a read that raced the
    /// delete never brings one back.
    pub fn purge_user(&self, username: &str) {
        let t = self.moment();
        let key = user_key(username);
        let mut effects = Effects::default();
        {
            let mut guard = self.inner.state.lock();
            for (user, bucket) in guard.buckets.iter_mut() {
                if !user.eq_ignore_ascii_case(&key) {
                    continue;
                }
                bucket.stored.clear();
                bucket.memo.clear();
                for device in bucket.devices.values_mut() {
                    device.wrote_at = None;
                    device.wrote_session = None;
                    device.put_key = None;
                }
            }
            effects.ops.push(PlaceOp::Purge {
                username: key.clone(),
            });
            effects.purged.push((key, t.ms));
            self.settle(&mut guard, &mut effects);
        }
    }

    /// Every stream signed in with the API key `key_id` is told the key was revoked, and leaves.
    pub fn revoke_api_key(&self, key_id: &str) {
        let mut touched: Vec<(String, Effects)> = Vec::new();
        {
            let mut guard = self.inner.state.lock();
            let HubState { buckets, streams, .. } = &mut *guard;
            for (user, bucket) in buckets.iter_mut() {
                let ids: Vec<String> = bucket
                    .devices
                    .iter()
                    .filter(|(_, d)| d.api_key_id.as_deref() == Some(key_id))
                    .map(|(id, _)| id.clone())
                    .collect();
                if ids.is_empty() {
                    continue;
                }
                let mut effects = Effects::default();
                for id in ids {
                    if let Some(device) = bucket.devices.get_mut(&id) {
                        revoke_stream(device, streams);
                    }
                    bucket.forget(&id, streams, &mut effects);
                }
                touched.push((user.clone(), effects));
            }
        }
        for (user, effects) in touched {
            self.apply(&user, effects);
        }
    }

    /// How many streams are open now.
    pub fn open_streams(&self) -> usize {
        self.inner.state.lock().streams
    }

    fn closed(&self, username: &str, device_id: &str, stream_id: u64) {
        let t = self.moment();
        self.locked(username, |state, effects| {
            let HubState { buckets, streams, .. } = state;
            let Some(bucket) = buckets.get_mut(username) else {
                return;
            };
            let same = bucket
                .devices
                .get(device_id)
                .and_then(|d| d.live.as_ref())
                .is_some_and(|live| live.id == stream_id);
            if same {
                bucket.end_stream(device_id, streams, t, effects);
            }
        });
    }

    fn expire(&self, username: &str, device_id: &str) {
        let t = self.moment();
        self.locked(username, |state, effects| {
            let HubState { buckets, streams, .. } = state;
            let Some(bucket) = buckets.get_mut(username) else {
                return;
            };
            let due = bucket
                .devices
                .get(device_id)
                .is_some_and(|d| d.live.is_none() && d.grace_until.is_some_and(|until| until <= t.at));
            if due {
                bucket.forget(device_id, streams, effects);
            }
            if bucket.devices.is_empty() && bucket.pending.is_empty() {
                buckets.remove(username);
                effects.flush = false;
            }
        });
    }

    /// The blip window of a stream that ended has passed: when the device has not come back,
    /// the others hear that it is no longer live.
    fn blip_lapsed(&self, username: &str, device_id: &str, stream_id: u64) {
        self.locked(username, |state, effects| {
            let Some(bucket) = state.buckets.get_mut(username) else {
                return;
            };
            let still_gone = bucket
                .devices
                .get(device_id)
                .is_some_and(|d| d.live.is_none() && d.lost.is_some_and(|(_, id)| id == stream_id));
            if still_gone {
                bucket.mark_dirty(effects);
            }
        });
    }

    /// The person's regular check: devices gone silent are made stale. It runs again while a
    /// device still reports on a heartbeat.
    fn prune_due(&self, username: &str, generation: u64) {
        let t = self.moment();
        self.locked(username, |state, effects| {
            let HubState {
                buckets,
                streams,
                next_id,
                ..
            } = state;
            let Some(bucket) = buckets.get_mut(username) else {
                return;
            };
            if bucket.prune_gen != Some(generation) {
                return;
            }
            bucket.prune_gen = None;
            bucket.prune(t, streams, effects);
            bucket.ensure_prune_timer(next_id, effects);
            if bucket.devices.is_empty() && bucket.pending.is_empty() {
                buckets.remove(username);
                effects.flush = false;
            }
        });
    }

    /// Sends a `devices` event to every stream of `username` when something changed, and the
    /// full view to any device whose last update did not fit. A device with a full queue gets
    /// its resync alone; the others are not sent everything again.
    fn flush(&self, username: &str) {
        let t = self.moment();
        self.locked(username, |state, effects| {
            let HubState { buckets, streams, .. } = state;
            let Some(bucket) = buckets.get_mut(username) else {
                return;
            };
            bucket.flush_scheduled_at = None;
            bucket.prune(t, streams, effects);
            let changed = std::mem::take(&mut bucket.changed);
            let update = changed.then(|| sse("devices", &bucket.payload(false, None, t)));
            let full = bucket
                .devices
                .values()
                .any(|d| d.resync)
                .then(|| sse("devices", &bucket.payload(true, None, t)));
            let mut retry = false;
            let mut stalled = Vec::new();
            for (id, device) in bucket.devices.iter_mut() {
                let frame = match (&full, &update) {
                    (Some(full), _) if device.resync => full.clone(),
                    (_, Some(update)) => update.clone(),
                    _ => continue,
                };
                match deliver_update(device, Frame::Event(frame), t.at) {
                    Delivery::Sent => device.resync = false,
                    Delivery::Full => {
                        device.resync = true;
                        retry = true;
                        if device.stalled(t.at) {
                            stalled.push(id.clone());
                        }
                    }
                    Delivery::Gone => {}
                }
            }
            for id in stalled {
                bucket.end_stream(&id, streams, t, effects);
            }
            if retry {
                bucket.schedule(effects);
            }
        });
    }

    /// Runs `change` under the hub lock and sends the place ops it made before letting go, then
    /// does what it left to do (a flush, a timer), however `change` ended: a refusal after a
    /// pruned device still tells the others.
    fn locked<R>(&self, username: &str, change: impl FnOnce(&mut HubState, &mut Effects) -> R) -> R {
        let mut effects = Effects::default();
        let result = {
            let mut guard = self.inner.state.lock();
            let result = change(&mut guard, &mut effects);
            self.settle(&mut guard, &mut effects);
            result
        };
        self.apply(username, effects);
        result
    }

    /// Under the hub lock: records the deletes made, forgets old ones, and sends the place ops
    /// in the order they were made.
    fn settle(&self, state: &mut HubState, effects: &mut Effects) {
        let now = Instant::now();
        let tombstones = &mut state.tombstones;
        for (user, base, ms) in effects.deleted.drain(..) {
            tombstones.deleted.insert((user, base), (ms, now + TOMBSTONE_FOR));
        }
        for (user, ms) in effects.purged.drain(..) {
            tombstones.purged.insert(user, (ms, now + TOMBSTONE_FOR));
        }
        tombstones.deleted.retain(|_, (_, until)| *until > now);
        tombstones.purged.retain(|_, (_, until)| *until > now);
        let ops = std::mem::take(&mut effects.ops);
        if let Some(places) = &self.inner.places {
            for op in ops {
                places.apply(op);
            }
        }
    }

    fn apply(&self, username: &str, effects: Effects) {
        if effects.flush {
            self.later(COALESCE, username, Job::Flush);
        }
        for id in effects.expire {
            self.later(GRACE, username, Job::Expire(id));
        }
        for (id, stream_id) in effects.blips {
            self.later(BLIP, username, Job::BlipLapsed(id, stream_id));
        }
        if let Some(generation) = effects.prune {
            self.later(PRUNE_EVERY, username, Job::Prune(generation));
        }
    }

    fn later(&self, delay: Duration, username: &str, job: Job) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let hub = self.clone();
        let username = username.to_string();
        runtime.spawn(async move {
            tokio::time::sleep(delay).await;
            match job {
                Job::Flush => hub.flush(&username),
                Job::Expire(id) => hub.expire(&username, &id),
                Job::BlipLapsed(id, stream_id) => hub.blip_lapsed(&username, &id, stream_id),
                Job::Prune(generation) => hub.prune_due(&username, generation),
            }
        });
    }
}

/// Tells `target` to stop what the move `command_id` from `from_id` started there.
fn stop_move(
    bucket: &mut Bucket,
    target: &str,
    from_id: &str,
    command_id: &str,
    next_id: &mut u64,
    t: Moment,
) {
    let from_name = bucket.name_of(from_id);
    if let Some(device) = bucket.devices.get_mut(target) {
        *next_id += 1;
        let event = system_command(
            format!("s{:x}-{:x}", t.ms, *next_id),
            from_id,
            &from_name,
            json!({
                "type": "pauseSystem",
                "reason": "transfer_expired",
                "byDeviceName": from_name,
                "commandId": command_id,
            }),
            t.ms,
        );
        deliver(device, Frame::Event(event), t.at);
    }
}

fn revoke_stream(device: &mut Device, streams: &mut usize) {
    if let Some(live) = device.live.take() {
        *streams = streams.saturating_sub(1);
        let _ = live.tx.try_send(Frame::Last(sse(
            "revoked",
            &json!({ "reason": "session_revoked" }),
        )));
    }
}

fn system_command(command_id: String, from_id: &str, from_name: &str, action: Value, ms: i64) -> Bytes {
    sse(
        "command",
        &json!({
            "commandId": command_id,
            "fromDeviceId": from_id,
            "fromDeviceName": from_name,
            "serverNowMs": ms,
            "action": action,
        }),
    )
}

/// A device name or label as shown: printable, trimmed, at most 64 characters.
pub fn clean_name(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(NAME_MAX)
        .collect()
}

/// What a transfer sends the receiving device, and what it left behind.
#[derive(Debug, Clone, PartialEq)]
pub struct TransferPlan {
    pub action: Value,
    pub skipped_local_count: usize,
    pub skipped_current_title: Option<String>,
    pub sleep_timer_dropped: bool,
    pub position_running: bool,
}

/// Works out the queue the receiving device gets: the sending device's queue in the order it
/// plays, without the songs only that device holds, starting where it was. Refuses before
/// anything is paused when nothing could play there.
pub fn plan_transfer(
    from: &PlaybackReport,
    to: &DeviceCapabilities,
    updated_at_ms: i64,
    now_ms: i64,
    play: bool,
    from_name: &str,
) -> Result<TransferPlan, &'static str> {
    let (sleep_timer, sleep_timer_dropped) = match &from.sleep_timer {
        Some(timer) if matches!(timer.kind, SleepTimerKind::Time | SleepTimerKind::EndOfTrack) => {
            (Some(timer.clone()), false)
        }
        Some(_) => (None, true),
        None => (None, false),
    };
    if let Some(station) = from.current.as_ref().filter(|c| c.kind == TrackKind::Radio) {
        if !to.can_play_radio {
            return Err("radio_not_transferable");
        }
        let station_id = station.station_id.clone().filter(|s| is_station_id(s));
        let station_uuid = station.station_uuid.clone().filter(|s| is_station_uuid(s));
        if station_id.is_none() && station_uuid.is_none() {
            return Err("radio_not_transferable");
        }
        return Ok(TransferPlan {
            action: json!({
                "type": "loadTransfer",
                "queueTrackIds": [],
                "queueTracks": [],
                "current": station,
                "startIndex": 0,
                "positionMs": 0,
                "play": play,
                "shuffle": false,
                "repeat": "off",
                "sleepTimer": sleep_timer,
                "radioStationId": station_id,
                "radioStationUuid": station_uuid,
                "radioSeedId": from.radio_seed_id,
                "fromDeviceName": from_name,
                "skippedLocalCount": 0,
            }),
            skipped_local_count: 0,
            skipped_current_title: None,
            sleep_timer_dropped,
            position_running: false,
        });
    }

    let mut ids = from.queue_track_ids.clone().unwrap_or_default();
    let mut window_index = from
        .queue_index
        .unwrap_or(from.queue_window_offset)
        .saturating_sub(from.queue_window_offset);
    let mut local: HashSet<usize> = from
        .local_track_offsets
        .clone()
        .unwrap_or_default()
        .into_iter()
        .collect();
    if ids.is_empty() {
        let Some(current) = from.current.as_ref() else {
            return Err("nothing_playing");
        };
        let Some(track_id) = current.track_id.clone().filter(|id| !id.is_empty()) else {
            return Err("nothing_playing");
        };
        ids = vec![track_id];
        window_index = 0;
        local.clear();
    }
    window_index = window_index.min(ids.len().saturating_sub(1));
    if from
        .current
        .as_ref()
        .is_some_and(|c| !c.playable_remotely || c.kind == TrackKind::Local)
    {
        local.insert(window_index);
    }
    let current_skipped = local.contains(&window_index);

    let kept: Vec<(usize, String)> = ids
        .into_iter()
        .enumerate()
        .filter(|(offset, _)| !local.contains(offset))
        .collect();
    let skipped_local_count = local.len();
    if kept.is_empty() {
        return Err("all_tracks_local");
    }
    if !to.can_play_outside {
        if !current_skipped
            && from
                .current
                .as_ref()
                .is_some_and(|c| c.kind == TrackKind::Outside)
        {
            return Err("outside_music_disabled");
        }
        let rows: Vec<_> = from
            .queue_tracks
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|row| {
                row.index
                    .checked_sub(from.queue_window_offset)
                    .is_some_and(|offset| !local.contains(&offset))
            })
            .collect();
        if rows.len() == kept.len() && rows.iter().all(|row| row.kind == TrackKind::Outside) {
            return Err("outside_music_disabled");
        }
    }

    let start = kept
        .iter()
        .position(|(offset, _)| *offset >= window_index)
        .unwrap_or(kept.len() - 1);
    let new_index: HashMap<usize, usize> = kept
        .iter()
        .enumerate()
        .map(|(new, (old, _))| (*old, new))
        .collect();
    let rows: Vec<Value> = from
        .queue_tracks
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter_map(|row| {
            let offset = row.index.checked_sub(from.queue_window_offset)?;
            let index = *new_index.get(&offset)?;
            let mut row = row.clone();
            row.index = index;
            serde_json::to_value(row).ok()
        })
        .collect();

    let position_ms = if current_skipped {
        0
    } else {
        position_at(from, updated_at_ms, now_ms)
    };
    let position_running = !current_skipped
        && from.playing
        && !from.buffering
        && from
            .current
            .as_ref()
            .map(|c| c.duration_ms)
            .filter(|d| *d > 0)
            .is_none_or(|d| position_ms < d);
    let skipped_current_title = if current_skipped {
        from.current
            .as_ref()
            .map(|c| c.title.clone())
            .filter(|t| !t.is_empty())
    } else {
        None
    };
    let current = if current_skipped {
        None
    } else {
        from.current.clone()
    };
    let queue_ids: Vec<String> = kept.into_iter().map(|(_, id)| id).collect();
    Ok(TransferPlan {
        action: json!({
            "type": "loadTransfer",
            "queueTrackIds": queue_ids,
            "queueTracks": rows,
            "current": current,
            "startIndex": start,
            "positionMs": position_ms,
            "play": play,
            "shuffle": from.shuffle,
            "repeat": from.repeat,
            "sleepTimer": sleep_timer,
            "radioSeedId": from.radio_seed_id,
            "fromDeviceName": from_name,
            "skippedLocalCount": skipped_local_count,
            "skippedCurrentTitle": skipped_current_title,
        }),
        skipped_local_count,
        skipped_current_title,
        sleep_timer_dropped,
        position_running,
    })
}
