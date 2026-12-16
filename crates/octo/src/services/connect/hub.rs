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
    PlaybackReport, SleepTimerKind, TrackKind, TransferRequest, TransferResult, is_station_id,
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
pub const STREAMS_PER_USER: usize = 12;
pub const DEVICES_PER_USER: usize = 16;
pub const RECENT_COMMANDS: usize = 64;
pub const PENDING_ACKS: usize = 128;
pub const STREAM_BUFFER: usize = 64;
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
    reported: bool,
    revision: u64,
    updated_at_ms: i64,
    live: Option<Live>,
    grace_until: Option<Instant>,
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
            reported: false,
            revision: 0,
            updated_at_ms: now_ms(),
            live: None,
            grace_until: None,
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

struct Recent {
    from: String,
    command_id: String,
    at: Instant,
    reply: CommandReply,
}

struct Pending {
    from: String,
    target: String,
    expires: Instant,
    waiter: Option<oneshot::Sender<AckRequest>>,
}

#[derive(Default)]
struct Bucket {
    devices: BTreeMap<String, Device>,
    active: Option<String>,
    active_revision: u64,
    recent: VecDeque<Recent>,
    pending: HashMap<String, Pending>,
    sent_queue: HashMap<String, u64>,
    flush_scheduled_at: Option<Instant>,
}

impl Bucket {
    /// Asks for a `devices` event soon. A flush asked for long ago and never run (its request
    /// was refused part way) is asked for again.
    fn mark_dirty(&mut self, effects: &mut Effects) {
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
            self.active_revision += 1;
        }
        self.sent_queue.remove(id);
        self.pending.retain(|_, p| p.target != id && p.from != id);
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
    /// goes out only when it changed since the last `devices` event, which is then recorded.
    fn payload(&mut self, full: bool, self_id: Option<&str>) -> Value {
        let mut devices = Vec::with_capacity(self.devices.len());
        for (id, d) in &self.devices {
            let queue_changed = self.sent_queue.get(id) != Some(&d.report.queue_revision);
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
                online: true,
                is_active: self.active.as_deref() == Some(id.as_str()),
                revision: d.revision,
                updated_at_server_ms: d.updated_at_ms,
                report,
            });
        }
        if !full {
            for (id, d) in &self.devices {
                self.sent_queue.insert(id.clone(), d.report.queue_revision);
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

    fn remember_pending(&mut self, command_id: String, pending: Pending) {
        if self.pending.len() >= PENDING_ACKS
            && let Some(oldest) = self
                .pending
                .iter()
                .min_by_key(|(_, p)| p.expires)
                .map(|(id, _)| id.clone())
        {
            self.pending.remove(&oldest);
        }
        self.pending.insert(command_id, pending);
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
        let mut effects = Effects::default();
        let subscription = {
            let mut guard = self.inner.state.lock();
            let HubState {
                buckets,
                streams,
                next_id,
            } = &mut *guard;
            let bucket = buckets.entry(session.username.clone()).or_default();
            bucket.prune(now, streams, &mut effects);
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
            let snapshot = bucket.payload(true, Some(&session.device_id));
            if let Some(device) = bucket.devices.get_mut(&session.device_id) {
                deliver(device, Frame::Event(sse("snapshot", &snapshot)), now);
            }
            bucket.mark_dirty(&mut effects);
            Subscription {
                rx,
                guard: StreamGuard {
                    hub: self.clone(),
                    username: session.username.clone(),
                    device_id: session.device_id.clone(),
                    stream_id,
                },
            }
        };
        self.apply(&session.username, effects);
        Ok(subscription)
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

    /// `session`'s device reports its playback. Pressing play (`explicitPlay`) makes it the
    /// device that plays and pauses the one that played before.
    pub fn publish(&self, session: &ConnectSession, report: PlaybackReport) -> Result<u64, ConnectError> {
        let now = Instant::now();
        let mut effects = Effects::default();
        let revision = {
            let mut guard = self.inner.state.lock();
            let HubState {
                buckets,
                streams,
                next_id,
            } = &mut *guard;
            let bucket = buckets
                .get_mut(&session.username)
                .ok_or(ConnectError::NotConnected)?;
            bucket.prune(now, streams, &mut effects);
            let device = bucket
                .devices
                .get_mut(&session.device_id)
                .ok_or(ConnectError::NotConnected)?;
            let explicit = report.explicit_play;
            let mut next = report.bounded();
            next.explicit_play = false;
            if !next.carries_queue() && next.queue_revision == device.report.queue_revision {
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
            bucket.mark_dirty(&mut effects);
            revision
        };
        self.apply(&session.username, effects);
        Ok(revision)
    }

    /// Sends `request.action` from `session`'s device to another of the same person's devices.
    /// A retry of a command already sent gets the same answer and is not sent again.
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
        let mut effects = Effects::default();
        let reply = {
            let mut guard = self.inner.state.lock();
            let HubState { buckets, streams, .. } = &mut *guard;
            let bucket = buckets
                .get_mut(&session.username)
                .ok_or(ConnectError::NotConnected)?;
            bucket.prune(now, streams, &mut effects);
            if let Some(earlier) = bucket
                .recent
                .iter()
                .find(|r| r.from == session.device_id && r.command_id == command_id)
            {
                return Ok(earlier.reply.clone());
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
                bucket.end_stream(&request.target_device_id, streams, now, &mut effects);
            }
            if accepted {
                bucket.remember_pending(
                    command_id.to_string(),
                    Pending {
                        from: session.device_id.clone(),
                        target: request.target_device_id.clone(),
                        expires: now + COMMAND_TTL,
                        waiter: None,
                    },
                );
            }
            let reply = CommandReply {
                accepted,
                command_id: command_id.to_string(),
                error_code,
            };
            if bucket.recent.len() >= RECENT_COMMANDS {
                bucket.recent.pop_front();
            }
            bucket.recent.push_back(Recent {
                from: session.device_id.clone(),
                command_id: command_id.to_string(),
                at: now,
                reply: reply.clone(),
            });
            reply
        };
        self.apply(&session.username, effects);
        Ok(reply)
    }

    /// The device a command went to says how it went. Only that device may answer it; the
    /// answer goes to the device that sent the command. False when nothing waited for it.
    pub fn ack(&self, session: &ConnectSession, ack: &AckRequest) -> bool {
        let now = Instant::now();
        let mut effects = Effects::default();
        let relayed = {
            let mut guard = self.inner.state.lock();
            let HubState { buckets, streams, .. } = &mut *guard;
            let Some(bucket) = buckets.get_mut(&session.username) else {
                return false;
            };
            bucket.prune(now, streams, &mut effects);
            let matches = bucket
                .pending
                .get(&ack.command_id)
                .is_some_and(|p| p.target == session.device_id);
            if !matches {
                return false;
            }
            let Some(pending) = bucket.pending.remove(&ack.command_id) else {
                return false;
            };
            let event = sse(
                "commandAck",
                &json!({
                    "commandId": ack.command_id,
                    "targetDeviceId": session.device_id,
                    "ok": ack.ok,
                    "errorCode": ack.error_code,
                    "message": ack.message,
                    "serverNowMs": now_ms(),
                }),
            );
            if let Some(sender) = bucket.devices.get_mut(&pending.from) {
                deliver(sender, Frame::Event(event), now);
            }
            if let Some(waiter) = pending.waiter {
                let _ = waiter.send(ack.clone());
            }
            true
        };
        self.apply(&session.username, effects);
        relayed
    }

    /// Moves playback from one device to another of the same person's. Nothing is paused until
    /// the receiving device says it took the queue, so music never stops for a device that is
    /// asleep, cannot play the songs, or is not there.
    #[allow(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "one request's bounded wait (2.5 s) for its own target's acknowledgement; registered under the hub lock and awaited after it is let go, never under a gate root"
    )]
    pub async fn transfer(
        &self,
        session: &ConnectSession,
        request: &TransferRequest,
    ) -> Result<TransferResult, ConnectError> {
        let now = Instant::now();
        let mut effects = Effects::default();
        let (rx, command_id, from_id, plan) = {
            let mut guard = self.inner.state.lock();
            let HubState {
                buckets,
                streams,
                next_id,
            } = &mut *guard;
            let bucket = buckets
                .get_mut(&session.username)
                .ok_or(ConnectError::NotConnected)?;
            bucket.prune(now, streams, &mut effects);
            let caller = bucket
                .devices
                .get_mut(&session.device_id)
                .ok_or(ConnectError::NotConnected)?;
            if !caller.take_token(now) {
                return Err(ConnectError::RateLimited);
            }
            let Some(from_id) = request.from_device_id.clone().or_else(|| bucket.active.clone()) else {
                return Ok(TransferResult::refused("nothing_playing"));
            };
            if from_id == request.to_device_id {
                return Ok(TransferResult::refused("already_there"));
            }
            let Some(from) = bucket.devices.get(&from_id) else {
                return Ok(TransferResult::refused("source_offline"));
            };
            if !from.reported {
                return Ok(TransferResult::refused("nothing_playing"));
            }
            let Some(to) = bucket.devices.get(&request.to_device_id) else {
                return Ok(TransferResult::refused("target_offline"));
            };
            if to.live.is_none() {
                return Ok(TransferResult::refused("target_offline"));
            }
            if !to.report.capabilities.can_receive_playback {
                return Ok(TransferResult::refused("target_cannot_play"));
            }
            let plan = match plan_transfer(
                &from.report,
                &to.report.capabilities,
                from.updated_at_ms,
                now_ms(),
                request.play,
                &from.name,
            ) {
                Ok(plan) => plan,
                Err(code) => return Ok(TransferResult::refused(code)),
            };
            *next_id += 1;
            let command_id = format!("t{:x}-{:x}", now_ms(), *next_id);
            let caller_name = bucket
                .devices
                .get(&session.device_id)
                .map(|d| d.name.clone())
                .unwrap_or_default();
            let event = system_command(
                command_id.clone(),
                &session.device_id,
                &caller_name,
                plan.action.clone(),
            );
            let Some(target) = bucket.devices.get_mut(&request.to_device_id) else {
                return Ok(TransferResult::refused("target_offline"));
            };
            if !matches!(deliver(target, Frame::Event(event), now), Delivery::Sent) {
                return Ok(TransferResult::refused("target_unresponsive"));
            }
            let (tx, rx) = oneshot::channel::<AckRequest>();
            bucket.remember_pending(
                command_id.clone(),
                Pending {
                    from: session.device_id.clone(),
                    target: request.to_device_id.clone(),
                    expires: now + COMMAND_TTL,
                    waiter: Some(tx),
                },
            );
            (rx, command_id, from_id, plan)
        };
        self.apply(&session.username, effects);

        let answered = tokio::time::timeout(TRANSFER_WAIT, rx).await;
        let mut effects = Effects::default();
        let result = {
            let mut guard = self.inner.state.lock();
            let HubState { buckets, next_id, .. } = &mut *guard;
            let bucket = buckets.get_mut(&session.username);
            match (answered, bucket) {
                (Ok(Ok(ack)), Some(bucket)) if ack.ok => {
                    bucket.active = Some(request.to_device_id.clone());
                    bucket.active_revision += 1;
                    let to_name = bucket
                        .devices
                        .get(&request.to_device_id)
                        .map(|d| d.name.clone())
                        .unwrap_or_default();
                    let mut paused = false;
                    if let Some(from) = bucket.devices.get_mut(&from_id) {
                        *next_id += 1;
                        let event = system_command(
                            format!("s{:x}-{:x}", now_ms(), *next_id),
                            &request.to_device_id,
                            &to_name,
                            json!({ "type": "pauseSystem", "reason": "transferred", "byDeviceName": to_name }),
                        );
                        paused = matches!(deliver(from, Frame::Event(event), Instant::now()), Delivery::Sent);
                    }
                    bucket.mark_dirty(&mut effects);
                    TransferResult {
                        ok: true,
                        error_code: None,
                        message: None,
                        skipped_local_count: plan.skipped_local_count,
                        skipped_current_title: plan.skipped_current_title,
                        sleep_timer_dropped: plan.sleep_timer_dropped,
                        from_device_paused: paused,
                    }
                }
                (Ok(Ok(ack)), _) => TransferResult {
                    ok: false,
                    error_code: Some(ack.error_code.unwrap_or_else(|| "target_failed".to_string())),
                    message: ack.message,
                    skipped_local_count: plan.skipped_local_count,
                    skipped_current_title: plan.skipped_current_title,
                    sleep_timer_dropped: plan.sleep_timer_dropped,
                    from_device_paused: false,
                },
                (_, bucket) => {
                    if let Some(bucket) = bucket {
                        bucket.pending.remove(&command_id);
                    }
                    TransferResult::refused("target_unresponsive")
                }
            }
        };
        self.apply(&session.username, effects);
        Ok(result)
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

    /// Sends one `devices` event to every stream of `username`.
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
            let payload = bucket.payload(false, None);
            let event = sse("devices", &payload);
            let mut dropped = false;
            let mut stalled = Vec::new();
            for (id, device) in bucket.devices.iter_mut() {
                if matches!(deliver(device, Frame::Event(event.clone()), now), Delivery::Full) {
                    dropped = true;
                    if device.stalled(now) {
                        stalled.push(id.clone());
                    }
                }
            }
            for id in stalled {
                bucket.end_stream(&id, streams, now, &mut effects);
            }
            if dropped {
                bucket.sent_queue.clear();
                bucket.mark_dirty(&mut effects);
            }
        }
        self.apply(username, effects);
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
