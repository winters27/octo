//! The live side of Octo Connect: each person's devices that have Octo open, what each plays,
//! which one is the one playing, and the event stream each device listens on. It all lives in
//! memory. A device that drops its stream stays listed for [`GRACE`], so a phone moving from
//! Wi-Fi to mobile data does not vanish from the other devices.
//!
//! Nothing here crosses people: every lookup is inside the caller's own bucket, keyed by the
//! signed-in username.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::types::{
    AckRequest, ActionProblem, CommandReply, CommandRequest, DeviceCapabilities, DevicePlaybackState,
    PlaybackReport, ReportRequest, SleepTimerKind, TrackKind, TransferRequest, TransferResult, is_station_id,
    is_station_uuid,
};

/// How long a device whose stream dropped stays listed.
pub const GRACE: Duration = Duration::from_secs(18);
/// How often an idle stream gets a comment line, well under proxies' idle timeouts.
pub const KEEPALIVE: Duration = Duration::from_secs(20);
/// Changes within this long go out as one `devices` event.
pub const COALESCE: Duration = Duration::from_millis(100);
/// A stream that takes nothing for this long is closed.
pub const STALL_EVICT: Duration = Duration::from_secs(15);
/// How long a transfer waits for the receiving device to say it started.
pub const TRANSFER_WAIT: Duration = Duration::from_millis(2500);
/// How long a command is remembered, for retries and for its acknowledgement.
pub const COMMAND_TTL: Duration = Duration::from_secs(60);
/// How long a sent command's first try waits for its answer before a retry of it is sent
/// again: the apps' own wait for an answer.
pub const ANSWER_WAIT: Duration = Duration::from_secs(4);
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
}

impl AckOutcome {
    pub fn code(self) -> Option<&'static str> {
        match self {
            AckOutcome::Relayed => None,
            AckOutcome::Expired => Some("transfer_expired"),
            AckOutcome::Unknown => Some("unknown_command"),
        }
    }
}

/// What a stream carries: an event, or the last event before it closes.
pub enum Frame {
    Event(Bytes),
    Last(Bytes),
}

fn sse(event: &str, data: &Value) -> Bytes {
    Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

struct Live {
    id: u64,
    tx: mpsc::Sender<Frame>,
    full_since: Option<Instant>,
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
    live: Option<Live>,
    grace_until: Option<Instant>,
    /// A `devices` update did not fit: the next one this device gets is the full view.
    resync: bool,
    tokens: f64,
    tokens_at: Instant,
}

impl Device {
    fn new(base_id: &str, now: Instant) -> Self {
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
            updated_at_ms: now_ms(),
            live: None,
            grace_until: None,
            resync: false,
            tokens: BURST,
            tokens_at: now,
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

fn answer_event(command_id: &str, answer: &Answer) -> Bytes {
    sse(
        "commandAck",
        &json!({
            "commandId": command_id,
            "targetDeviceId": answer.target,
            "ok": answer.ok,
            "errorCode": answer.code,
            "message": answer.message,
            "serverNowMs": now_ms(),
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
    deadline: Instant,
    expired: bool,
    moved: Moved,
    waiter: Option<oneshot::Sender<TransferResult>>,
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

#[derive(Default)]
struct Bucket {
    devices: BTreeMap<String, Device>,
    active: Option<String>,
    active_from: Option<String>,
    active_revision: u64,
    recent: VecDeque<Recent>,
    pending: HashMap<PendingKey, Pending>,
    sent_queue: HashMap<String, u64>,
    changed: bool,
    flush_scheduled_at: Option<Instant>,
}

impl Bucket {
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

    /// Takes the device's stream away; it stays listed for [`GRACE`].
    fn end_stream(&mut self, id: &str, streams: &mut usize, now: Instant, effects: &mut Effects) {
        let Some(device) = self.devices.get_mut(id) else {
            return;
        };
        if device.live.take().is_some() {
            *streams = streams.saturating_sub(1);
            device.grace_until = Some(now + GRACE);
            effects.expire.push(id.to_string());
            self.mark_dirty(effects);
        }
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

    fn prune(&mut self, now: Instant, streams: &mut usize, effects: &mut Effects) {
        let gone: Vec<String> = self
            .devices
            .iter()
            .filter(|(_, d)| d.live.is_none() && d.grace_until.is_some_and(|until| until <= now))
            .map(|(id, _)| id.clone())
            .collect();
        for id in gone {
            self.forget(&id, streams, effects);
        }
        self.pending.retain(|_, p| p.expires > now);
        while self
            .recent
            .front()
            .is_some_and(|r| now.saturating_duration_since(r.at) >= COMMAND_TTL)
        {
            self.recent.pop_front();
        }
    }

    /// Every device as the others see it. A full view carries every queue; otherwise a queue
    /// goes out only when its device reported it since the last `devices` event, which is then
    /// recorded.
    fn payload(&mut self, full: bool, self_id: Option<&str>) -> Value {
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
            for (id, d) in &self.devices {
                self.sent_queue.insert(id.clone(), d.queue_seq);
            }
        }
        let mut value = json!({
            "serverNowMs": now_ms(),
            "activeDeviceId": self.active,
            "activeRevision": self.active_revision,
            "devices": devices,
        });
        if let (Some(self_id), Some(map)) = (self_id, value.as_object_mut()) {
            map.insert("selfDeviceId".into(), Value::String(self_id.to_string()));
        }
        value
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
        now: Instant,
    ) -> Answer {
        let (from, command_id) = key;
        let answer = Answer {
            target: target.to_string(),
            ok,
            code: code.map(str::to_string),
            message: message.map(str::to_string),
        };
        if let Some(sender) = self.devices.get_mut(from) {
            deliver(sender, Frame::Event(answer_event(command_id, &answer)), now);
        }
        answer
    }

    /// The receiving device started: it becomes the one playing, and the one before pauses.
    fn commit_transfer(
        &mut self,
        commit: &TransferCommit,
        next_id: &mut u64,
        now: Instant,
        effects: &mut Effects,
    ) -> TransferResult {
        let playing_now = self
            .active
            .replace(commit.to_id.clone())
            .filter(|id| *id != commit.to_id && *id != commit.from_id);
        let carried_from = self.active_from.replace(commit.from_id.clone());
        let same_music = carried_from.as_deref() == Some(commit.from_id.as_str());
        self.active_revision += 1;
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
                    format!("s{:x}-{:x}", now_ms(), *next_id),
                    &commit.to_id,
                    &to_name,
                    json!({ "type": "pauseSystem", "reason": reason, "byDeviceName": to_name }),
                );
                let sent = matches!(deliver(device, Frame::Event(event), now), Delivery::Sent);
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
}

/// What a change leaves to do once the lock is let go.
#[derive(Default)]
struct Effects {
    flush: bool,
    expire: Vec<String>,
}

#[derive(Default)]
struct HubState {
    buckets: HashMap<String, Bucket>,
    streams: usize,
    next_id: u64,
}

struct Inner {
    state: Mutex<HubState>,
    max_streams: usize,
}

/// Octo Connect's devices, per person.
#[derive(Clone)]
pub struct ConnectHub {
    inner: Arc<Inner>,
}

impl Default for ConnectHub {
    fn default() -> Self {
        let max = std::env::var("OCTO_CONNECT_MAX_STREAMS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_MAX_STREAMS);
        ConnectHub::new(max)
    }
}

enum Job {
    Flush,
    Expire(String),
}

/// A device's event stream. Dropping it (the connection closed) starts the device's grace.
#[allow(
    clippy::disallowed_types,
    reason = "one device's bounded event queue, read only by its own HTTP response body; it never crosses a gate root"
)]
pub struct Subscription {
    rx: mpsc::Receiver<Frame>,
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

    /// The next frame, or a keepalive comment after [`KEEPALIVE`] without one; `None` once the
    /// stream is closed.
    #[allow(
        clippy::disallowed_methods,
        reason = "waits on this device's own bounded queue inside its response body; never under a gate root"
    )]
    pub async fn next_bytes(&mut self) -> Option<(Bytes, bool)> {
        match tokio::time::timeout(KEEPALIVE, self.rx.recv()).await {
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
    pub fn new(max_streams: usize) -> Self {
        ConnectHub {
            inner: Arc::new(Inner {
                state: Mutex::new(HubState::default()),
                max_streams: max_streams.max(1),
            }),
        }
    }

    /// Opens `session`'s event stream, replacing an earlier stream of the same device. Its first
    /// event is a `snapshot` of every device.
    pub fn open(&self, session: &ConnectSession, name: &str) -> Result<Subscription, OpenRefusal> {
        let now = Instant::now();
        self.locked(&session.username, |state, effects| {
            let HubState {
                buckets,
                streams,
                next_id,
            } = state;
            let bucket = buckets.entry(session.username.clone()).or_default();
            bucket.prune(now, streams, effects);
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
            let device = bucket
                .devices
                .entry(session.device_id.clone())
                .or_insert_with(|| Device::new(&session.base_device_id, now));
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
            device.grace_until = None;
            device.resync = false;
            let snapshot = bucket.payload(true, Some(&session.device_id));
            if let Some(device) = bucket.devices.get_mut(&session.device_id) {
                deliver(device, Frame::Event(sse("snapshot", &snapshot)), now);
            }
            bucket.mark_dirty(effects);
            Ok(Subscription {
                rx,
                guard: StreamGuard {
                    hub: self.clone(),
                    username: session.username.clone(),
                    device_id: session.device_id.clone(),
                    stream_id,
                },
            })
        })
    }

    /// Every device of `username`, with every queue.
    pub fn devices(&self, username: &str) -> Value {
        let now = Instant::now();
        let mut effects = Effects::default();
        let value = {
            let mut guard = self.inner.state.lock();
            let HubState { buckets, streams, .. } = &mut *guard;
            match buckets.get_mut(username) {
                Some(bucket) => {
                    bucket.prune(now, streams, &mut effects);
                    bucket.payload(true, None)
                }
                None => Bucket::default().payload(true, None),
            }
        };
        self.apply(username, effects);
        value
    }

    /// `session`'s device reports its playback. A report that leaves out its queue, the queue's
    /// revision, place or length, or the device's capabilities keeps the last ones. Pressing
    /// play (`explicitPlay`) makes it the device that plays and pauses the one before.
    pub fn publish(&self, session: &ConnectSession, request: ReportRequest) -> Result<u64, ConnectError> {
        let now = Instant::now();
        self.locked(&session.username, |state, effects| {
            let HubState {
                buckets,
                streams,
                next_id,
            } = state;
            let bucket = buckets
                .get_mut(&session.username)
                .ok_or(ConnectError::NotConnected)?;
            bucket.prune(now, streams, effects);
            let device = bucket
                .devices
                .get_mut(&session.device_id)
                .ok_or(ConnectError::NotConnected)?;
            let explicit = request.report.explicit_play;
            let mut next = request.report.bounded();
            next.explicit_play = false;
            let carries = next.carries_queue();
            let touches_queue = carries
                || next.queue_tracks.is_some()
                || next.local_track_offsets.is_some()
                || request.queue_revision.is_some()
                || request.queue_window_offset.is_some()
                || request.queue_count.is_some();
            let before = &device.report;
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
            device.updated_at_ms = now_ms();
            let revision = device.revision;
            let playing = device.report.playing;
            let name = device.name.clone();
            let takes_over = playing
                && (explicit || bucket.active.is_none())
                && bucket.active.as_deref() != Some(session.device_id.as_str());
            if takes_over {
                let previous = bucket.active.replace(session.device_id.clone());
                bucket.active_from = None;
                bucket.active_revision += 1;
                if explicit
                    && let Some(previous) = previous
                    && let Some(other) = bucket.devices.get_mut(&previous)
                {
                    *next_id += 1;
                    let event = system_command(
                        format!("s{:x}-{:x}", now_ms(), *next_id),
                        &session.device_id,
                        &name,
                        json!({ "type": "pauseSystem", "reason": "playing_elsewhere", "byDeviceName": name }),
                    );
                    deliver(other, Frame::Event(event), now);
                }
            }
            bucket.mark_dirty(effects);
            Ok(revision)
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
        let now = Instant::now();
        self.locked(&session.username, |state, effects| {
            let HubState { buckets, streams, .. } = state;
            let bucket = buckets
                .get_mut(&session.username)
                .ok_or(ConnectError::NotConnected)?;
            bucket.prune(now, streams, effects);
            let key = (session.device_id.clone(), command_id.to_string());
            if let Some(earlier) = bucket
                .recent
                .iter()
                .find(|r| r.from == session.device_id && r.command_id == command_id)
            {
                let reply = earlier.reply.clone();
                if let Some(answer) = earlier.answer.clone() {
                    if let Some(sender) = bucket.devices.get_mut(&session.device_id) {
                        deliver(sender, Frame::Event(answer_event(command_id, &answer)), now);
                    }
                    return Ok(reply);
                }
                let waiting = bucket
                    .pending
                    .get(&key)
                    .is_some_and(|p| matches!(p.kind, PendingKind::Command { answer_by } if now < answer_by));
                if waiting {
                    return Ok(reply);
                }
            }
            let sender = bucket
                .devices
                .get_mut(&session.device_id)
                .ok_or(ConnectError::NotConnected)?;
            if !sender.take_token(now) {
                return Err(ConnectError::RateLimited);
            }
            let from_name = sender.name.clone();
            let event = sse(
                "command",
                &json!({
                    "commandId": command_id,
                    "fromDeviceId": session.device_id,
                    "fromDeviceName": from_name,
                    "serverNowMs": now_ms(),
                    "action": request.action,
                }),
            );
            let delivery = match bucket.devices.get_mut(&request.target_device_id) {
                Some(target) => deliver(target, Frame::Event(event), now),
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
                .is_some_and(|d| d.stalled(now))
            {
                bucket.end_stream(&request.target_device_id, streams, now, effects);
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
                        expires: now + COMMAND_TTL,
                        kind: PendingKind::Command {
                            answer_by: now + ANSWER_WAIT,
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
                    at: now,
                    reply: reply.clone(),
                    answer: None,
                });
            }
            Ok(reply)
        })
    }

    /// The device a command went to says how it went. Only that device may answer it; the
    /// answer goes to the device that sent the command. An answer to a move of playback carries
    /// the move out here, whether or not the request that asked for it is still waiting.
    pub fn ack(&self, session: &ConnectSession, ack: &AckRequest) -> AckOutcome {
        let now = Instant::now();
        self.locked(&session.username, |state, effects| {
            let HubState {
                buckets,
                streams,
                next_id,
            } = state;
            let Some(bucket) = buckets.get_mut(&session.username) else {
                return AckOutcome::Unknown;
            };
            bucket.prune(now, streams, effects);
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
                        ack.ok,
                        ack.error_code.as_deref(),
                        ack.message.as_deref(),
                        now,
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
                PendingKind::Transfer(commit) if commit.expired || now > commit.deadline => {
                    bucket.relay_ack(
                        &key,
                        &session.device_id,
                        false,
                        Some("transfer_expired"),
                        None,
                        now,
                    );
                    let wanted_there = bucket.active.as_deref() == Some(session.device_id.as_str())
                        || bucket.pending.values().any(|p| {
                            p.target == session.device_id
                                && matches!(&p.kind, PendingKind::Transfer(c) if !c.expired && now <= c.deadline)
                        });
                    if ack.ok && !wanted_there {
                        let from_name = bucket.name_of(&commit.from_id);
                        if let Some(late) = bucket.devices.get_mut(&session.device_id) {
                            *next_id += 1;
                            let event = system_command(
                                format!("s{:x}-{:x}", now_ms(), *next_id),
                                &commit.from_id,
                                &from_name,
                                json!({ "type": "pauseSystem", "reason": "transfer_expired", "byDeviceName": from_name }),
                            );
                            deliver(late, Frame::Event(event), now);
                        }
                    }
                    AckOutcome::Expired
                }
                PendingKind::Transfer(mut commit) => {
                    let result = if ack.ok {
                        bucket.commit_transfer(&commit, next_id, now, effects)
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
                        ack.ok,
                        ack.error_code.as_deref(),
                        ack.message.as_deref(),
                        now,
                    );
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
    #[allow(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "one request's bounded wait (2.5 s) for its own target's answer; registered under the hub lock and awaited after it is let go, never under a gate root"
    )]
    pub async fn transfer(
        &self,
        session: &ConnectSession,
        request: &TransferRequest,
    ) -> Result<TransferResult, ConnectError> {
        let now = Instant::now();
        let refused = |code: &str| Ok(Err(TransferResult::refused(code)));
        let started = self.locked(&session.username, |state, effects| {
            let HubState {
                buckets,
                streams,
                next_id,
            } = state;
            let bucket = buckets
                .get_mut(&session.username)
                .ok_or(ConnectError::NotConnected)?;
            bucket.prune(now, streams, effects);
            let caller = bucket
                .devices
                .get_mut(&session.device_id)
                .ok_or(ConnectError::NotConnected)?;
            if !caller.take_token(now) {
                return Err(ConnectError::RateLimited);
            }
            let Some(from_id) = request.from_device_id.clone().or_else(|| bucket.active.clone()) else {
                return refused("nothing_playing");
            };
            if from_id == request.to_device_id {
                return refused("already_there");
            }
            let Some(from) = bucket.devices.get(&from_id) else {
                return refused("source_offline");
            };
            if !from.reported {
                return refused("nothing_playing");
            }
            let Some(to) = bucket.devices.get(&request.to_device_id) else {
                return refused("target_offline");
            };
            if to.live.is_none() {
                return refused("target_offline");
            }
            if !to.report.capabilities.can_receive_playback {
                return refused("target_cannot_play");
            }
            let mut plan = match plan_transfer(
                &from.report,
                &to.report.capabilities,
                from.updated_at_ms,
                now_ms(),
                request.play,
                &from.name,
            ) {
                Ok(plan) => plan,
                Err(code) => return refused(code),
            };
            if let Some(action) = plan.action.as_object_mut() {
                let expires_ms = now_ms() + TRANSFER_WAIT.as_millis() as i64;
                action.insert("expiresAtServerMs".into(), json!(expires_ms));
            }
            *next_id += 1;
            let command_id = format!("t{:x}-{:x}", now_ms(), *next_id);
            let caller_name = bucket.name_of(&session.device_id);
            let event = system_command(
                command_id.clone(),
                &session.device_id,
                &caller_name,
                plan.action.clone(),
            );
            let Some(target) = bucket.devices.get_mut(&request.to_device_id) else {
                return refused("target_offline");
            };
            if !matches!(deliver(target, Frame::Event(event), now), Delivery::Sent) {
                return refused("target_unresponsive");
            }
            let (tx, rx) = oneshot::channel::<TransferResult>();
            let key = (session.device_id.clone(), command_id);
            bucket.remember_pending(
                key.clone(),
                Pending {
                    target: request.to_device_id.clone(),
                    expires: now + COMMAND_TTL,
                    kind: PendingKind::Transfer(TransferCommit {
                        from_id,
                        to_id: request.to_device_id.clone(),
                        deadline: now + TRANSFER_WAIT,
                        expired: false,
                        moved: Moved {
                            skipped_local_count: plan.skipped_local_count,
                            skipped_current_title: plan.skipped_current_title,
                            sleep_timer_dropped: plan.sleep_timer_dropped,
                        },
                        waiter: Some(tx),
                    }),
                },
            );
            Ok(Ok((rx, key)))
        })?;
        let (mut rx, key) = match started {
            Ok(waiting) => waiting,
            Err(refusal) => return Ok(refusal),
        };

        if let Ok(Ok(result)) = tokio::time::timeout(TRANSFER_WAIT, &mut rx).await {
            return Ok(result);
        }
        let still_waiting = {
            let mut guard = self.inner.state.lock();
            match guard
                .buckets
                .get_mut(&session.username)
                .and_then(|bucket| bucket.pending.get_mut(&key))
            {
                Some(Pending {
                    kind: PendingKind::Transfer(commit),
                    ..
                }) => {
                    commit.expired = true;
                    commit.waiter = None;
                    true
                }
                _ => false,
            }
        };
        if !still_waiting && let Ok(result) = rx.try_recv() {
            return Ok(result);
        }
        Ok(TransferResult::refused("target_unresponsive"))
    }

    /// `session`'s device signs off: it leaves the list at once.
    pub fn leave(&self, session: &ConnectSession) {
        let mut effects = Effects::default();
        {
            let mut guard = self.inner.state.lock();
            let HubState { buckets, streams, .. } = &mut *guard;
            if let Some(bucket) = buckets.get_mut(&session.username) {
                bucket.forget(&session.device_id, streams, &mut effects);
                if bucket.devices.is_empty() {
                    buckets.remove(&session.username);
                    effects.flush = false;
                }
            }
        }
        self.apply(&session.username, effects);
    }

    /// Every device of `username` is told its sign-in ended, and leaves.
    pub fn revoke_user(&self, username: &str) {
        let key = username.trim().to_ascii_lowercase();
        let mut guard = self.inner.state.lock();
        let HubState { buckets, streams, .. } = &mut *guard;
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
    }

    /// The install `base_device_id` of `username` was taken off the Family list: each of its
    /// streams (every browser tab of it too) is told so and leaves.
    pub fn revoke_device(&self, username: &str, base_device_id: &str) {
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
            }
        }
        if !owner.is_empty() {
            self.apply(&owner, effects);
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
        let now = Instant::now();
        let mut effects = Effects::default();
        {
            let mut guard = self.inner.state.lock();
            let HubState { buckets, streams, .. } = &mut *guard;
            let Some(bucket) = buckets.get_mut(username) else {
                return;
            };
            let same = bucket
                .devices
                .get(device_id)
                .and_then(|d| d.live.as_ref())
                .is_some_and(|live| live.id == stream_id);
            if same {
                bucket.end_stream(device_id, streams, now, &mut effects);
            }
        }
        self.apply(username, effects);
    }

    fn expire(&self, username: &str, device_id: &str) {
        let now = Instant::now();
        let mut effects = Effects::default();
        {
            let mut guard = self.inner.state.lock();
            let HubState { buckets, streams, .. } = &mut *guard;
            let Some(bucket) = buckets.get_mut(username) else {
                return;
            };
            let due = bucket
                .devices
                .get(device_id)
                .is_some_and(|d| d.live.is_none() && d.grace_until.is_some_and(|until| until <= now));
            if due {
                bucket.forget(device_id, streams, &mut effects);
            }
            if bucket.devices.is_empty() && bucket.pending.is_empty() {
                buckets.remove(username);
                effects.flush = false;
            }
        }
        self.apply(username, effects);
    }

    /// Sends a `devices` event to every stream of `username` when something changed, and the
    /// full view to any device whose last update did not fit. A device with a full queue gets
    /// its resync alone; the others are not sent everything again.
    fn flush(&self, username: &str) {
        let now = Instant::now();
        let mut effects = Effects::default();
        {
            let mut guard = self.inner.state.lock();
            let HubState { buckets, streams, .. } = &mut *guard;
            let Some(bucket) = buckets.get_mut(username) else {
                return;
            };
            bucket.flush_scheduled_at = None;
            bucket.prune(now, streams, &mut effects);
            let changed = std::mem::take(&mut bucket.changed);
            let update = changed.then(|| sse("devices", &bucket.payload(false, None)));
            let full = bucket
                .devices
                .values()
                .any(|d| d.resync)
                .then(|| sse("devices", &bucket.payload(true, None)));
            let mut retry = false;
            let mut stalled = Vec::new();
            for (id, device) in bucket.devices.iter_mut() {
                let frame = match (&full, &update) {
                    (Some(full), _) if device.resync => full.clone(),
                    (_, Some(update)) => update.clone(),
                    _ => continue,
                };
                match deliver_update(device, Frame::Event(frame), now) {
                    Delivery::Sent => device.resync = false,
                    Delivery::Full => {
                        device.resync = true;
                        retry = true;
                        if device.stalled(now) {
                            stalled.push(id.clone());
                        }
                    }
                    Delivery::Gone => {}
                }
            }
            for id in stalled {
                bucket.end_stream(&id, streams, now, &mut effects);
            }
            if retry {
                bucket.schedule(&mut effects);
            }
        }
        self.apply(username, effects);
    }

    /// Runs `change` under the hub lock, then does what it left to do (a flush, a grace timer),
    /// however `change` ended: a refusal after a pruned device still tells the others.
    fn locked<R>(&self, username: &str, change: impl FnOnce(&mut HubState, &mut Effects) -> R) -> R {
        let mut effects = Effects::default();
        let result = change(&mut self.inner.state.lock(), &mut effects);
        self.apply(username, effects);
        result
    }

    fn apply(&self, username: &str, effects: Effects) {
        if effects.flush {
            self.later(COALESCE, username, Job::Flush);
        }
        for id in effects.expire {
            self.later(GRACE, username, Job::Expire(id));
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
            }
        });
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

fn system_command(command_id: String, from_id: &str, from_name: &str, action: Value) -> Bytes {
    sse(
        "command",
        &json!({
            "commandId": command_id,
            "fromDeviceId": from_id,
            "fromDeviceName": from_name,
            "serverNowMs": now_ms(),
            "action": action,
        }),
    )
}

/// A device name or label as shown: printable, trimmed, at most 64 characters.
fn clean_name(text: &str) -> String {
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
        let elapsed = if from.playing && !from.buffering {
            ((now_ms - updated_at_ms).max(0) as f64 * f64::from(from.playback_rate)) as u64
        } else {
            0
        };
        let position = from.position_ms.saturating_add(elapsed);
        match from.current.as_ref().map(|c| c.duration_ms).filter(|d| *d > 0) {
            Some(duration) => position.min(duration),
            None => position,
        }
    };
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
    })
}
