//! One Sendspin connection to a server, as a client with the `source@v1` role: the Noise
//! handshake, hello and activation, clock sync, pairing with the pairing PSK, re-handshakes,
//! and the input stream the server starts and stops. [`run`] keeps it connected; the player
//! sends it audio through a [`LinkHandle`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use super::clock::{TimeFilter, best_of, measure};
use super::identity::Identity;
use super::noise::{Candidates, Keyed, Responder, SUITE, open, seal};
use super::wire::{
    Reassembly, Received, TYPE_JSON, b64url, cut_to, envelope, fragments, key_from_b64url, read_envelope,
    source_chunk,
};

/// The format this source streams: 16-bit stereo PCM at 48 kHz, which every server accepts.
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const BYTES_PER_FRAME: usize = 4;

const STEP_TIMEOUT: Duration = Duration::from_secs(30);
const BURST_LENGTH: usize = 8;
const BURST_EVERY: Duration = Duration::from_secs(8);
const FIRST_BURSTS_EVERY: Duration = Duration::from_millis(1500);
const REPLY_TIMEOUT: Duration = Duration::from_secs(1);
const BACKOFF: [u64; 6] = [1, 2, 5, 10, 20, 30];
const OUTBOX: usize = 64;
const NAME_MAX: usize = 64;

/// How the link is configured.
#[derive(Debug, Clone)]
pub struct LinkConfig {
    /// The server's WebSocket address, such as `ws://192.168.1.10:8927/sendspin`.
    pub url: String,
    /// The client's name, as the server lists it.
    pub name: String,
    /// Whether a server with no pairing may use this source once its operator approves it.
    pub unpaired_access: bool,
    pub software_version: String,
}

/// What the link is doing, for the player and the logs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkStatus {
    pub connected: bool,
    pub server_name: String,
    pub paired: bool,
    /// The server declared `'playback'` and activated `source@v1`.
    pub source_ready: bool,
    /// The input stream is open: audio sent now reaches the server.
    pub streaming: bool,
}

enum Out {
    Audio { pcm: Vec<u8>, captured_local_us: i64 },
    Signal,
}

/// The player's side of the link.
#[derive(Clone)]
pub struct LinkHandle {
    inner: Arc<Shared>,
}

struct Shared {
    status: Mutex<LinkStatus>,
    outbox: Mutex<Option<mpsc::Sender<Out>>>,
    signal: AtomicBool,
}

impl LinkHandle {
    pub fn new() -> Self {
        LinkHandle {
            inner: Arc::new(Shared {
                status: Mutex::new(LinkStatus::default()),
                outbox: Mutex::new(None),
                signal: AtomicBool::new(false),
            }),
        }
    }

    pub fn status(&self) -> LinkStatus {
        self.inner.status.lock().clone()
    }

    pub fn streaming(&self) -> bool {
        self.inner.status.lock().streaming
    }

    /// Sends one chunk of PCM captured at local time `captured_local_us` ([`now_us`]). Dropped
    /// when the input stream is closed or the link is behind.
    pub fn send_audio(&self, pcm: Vec<u8>, captured_local_us: i64) {
        if !self.streaming() {
            return;
        }
        if let Some(tx) = self.inner.outbox.lock().as_ref() {
            let _ = tx.try_send(Out::Audio {
                pcm,
                captured_local_us,
            });
        }
    }

    /// Whether this source has audio to offer: the server may start or stop it on this.
    pub fn set_signal(&self, present: bool) {
        if self.inner.signal.swap(present, Ordering::Relaxed) == present {
            return;
        }
        if let Some(tx) = self.inner.outbox.lock().as_ref() {
            let _ = tx.try_send(Out::Signal);
        }
    }

    fn signal(&self) -> bool {
        self.inner.signal.load(Ordering::Relaxed)
    }

    fn update(&self, change: impl FnOnce(&mut LinkStatus)) {
        let mut status = self.inner.status.lock();
        let before = status.clone();
        change(&mut status);
        if *status != before {
            debug!("Sendspin: {status:?}");
        }
    }
}

impl Default for LinkHandle {
    fn default() -> Self {
        LinkHandle::new()
    }
}

/// This process's monotonic clock in microseconds: the client clock the time filter maps.
pub fn now_us() -> i64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(Instant::now);
    1_000_000 + i64::try_from(start.elapsed().as_micros()).unwrap_or(i64::MAX - 1_000_000)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Keeps the link connected for as long as the process runs, waiting longer after each
/// failure.
pub async fn run(config: LinkConfig, identity: Arc<Identity>, handle: LinkHandle) {
    let mut failures = 0usize;
    loop {
        let started = Instant::now();
        match session(&config, &identity, &handle).await {
            Ok(Ended::Goodbye(reason)) => info!("Sendspin: left {} ({reason})", config.url),
            Ok(Ended::Closed) => info!("Sendspin: {} closed the connection", config.url),
            Err(error) => warn!("Sendspin: {}: {error}", config.url),
        }
        *handle.inner.outbox.lock() = None;
        handle.update(|s| *s = LinkStatus::default());
        if started.elapsed() > Duration::from_secs(60) {
            failures = 0;
        }
        let wait = BACKOFF[failures.min(BACKOFF.len() - 1)];
        failures += 1;
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

enum Ended {
    Goodbye(&'static str),
    Closed,
}

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The next text message during the cleartext handshake.
async fn next_text(socket: &mut Socket) -> anyhow::Result<String> {
    loop {
        let message = tokio::time::timeout(STEP_TIMEOUT, socket.next())
            .await
            .map_err(|_| anyhow::anyhow!("the server did not answer the handshake in time"))?
            .ok_or_else(|| anyhow::anyhow!("the server closed the connection during the handshake"))??;
        match message {
            Message::Text(text) => return Ok(text.as_str().to_string()),
            Message::Binary(_) => anyhow::bail!("a binary message during the cleartext handshake"),
            Message::Close(_) => anyhow::bail!("the server closed the connection during the handshake"),
            _ => {}
        }
    }
}

/// The state of one connection after its handshake.
struct Session<'a> {
    config: &'a LinkConfig,
    identity: &'a Identity,
    handle: &'a LinkHandle,
    server_id: String,
    transport: snow::TransportState,
    keyed: Keyed,
    hash: Vec<u8>,
    reassembly: Reassembly,
    activated: bool,
    activities: Vec<String>,
    active_roles: Vec<String>,
    pairing_activations: u32,
    pending_psk: Option<[u8; 32]>,
    filter: TimeFilter,
    burst: Option<Burst>,
    next_burst: tokio::time::Instant,
    state_sent: bool,
    source_state_sent: bool,
    start_pending: bool,
    stream_open: bool,
    server_codecs: Vec<String>,
}

struct Burst {
    samples: Vec<(i64, i64, i64)>,
    waiting_for: i64,
    sent_at: tokio::time::Instant,
}

/// What to do after a message.
enum Next {
    Go,
    Leave(&'static str),
}

async fn session(config: &LinkConfig, identity: &Identity, handle: &LinkHandle) -> anyhow::Result<Ended> {
    let (mut socket, _) = tokio::time::timeout(
        STEP_TIMEOUT,
        tokio_tungstenite::connect_async(config.url.as_str()),
    )
    .await
    .map_err(|_| anyhow::anyhow!("could not connect in time"))??;

    let client_init = envelope(
        "client/init",
        json!({ "client_id": identity.client_id(), "version": 1, "suite": SUITE }),
    );
    socket.send(Message::text(client_init.clone())).await?;
    let server_init = next_text(&mut socket).await?;
    let (kind, payload) = read_envelope(server_init.as_bytes())
        .ok_or_else(|| anyhow::anyhow!("server/init is not a Sendspin message"))?;
    if kind == "server/error" {
        anyhow::bail!(
            "the server refused this client: {}",
            payload
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("no reason")
        );
    }
    if kind != "server/init" || payload.get("version").and_then(Value::as_i64) != Some(1) {
        anyhow::bail!("the server speaks another Sendspin version");
    }
    let server_id = payload
        .get("server_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let server_public =
        key_from_b64url(&server_id).ok_or_else(|| anyhow::anyhow!("the server's id is not a key"))?;
    let mut prologue = client_init.into_bytes();
    prologue.extend_from_slice(server_init.as_bytes());
    let responder = Responder::new(identity.private_key(), &server_public, &prologue)?;
    let first = next_text(&mut socket).await?;
    let data = match read_envelope(first.as_bytes()) {
        Some((kind, payload)) if kind == "noise/handshake" => payload
            .get("data")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        _ => anyhow::bail!("the server did not start the Noise handshake"),
    };
    let long_term = identity.long_term(&server_id);
    let (answer, finished) = responder.answer(
        &data,
        &Candidates {
            long_term: long_term.as_ref(),
            pairing: identity.pairing_psk(),
            fallback: true,
        },
    )?;
    socket
        .send(Message::text(envelope(
            "noise/handshake",
            json!({ "data": b64url(&answer) }),
        )))
        .await?;
    if finished.keyed == Keyed::Paired {
        identity.touch_record(&server_id, now_ms());
    }
    if finished.fell_back {
        info!("Sendspin: the server holds a pairing this client lost; pair it again in the server");
    }

    #[allow(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "the player's bounded outbox to this connection task, read only here; never under a gate root"
    )]
    let (tx, mut rx) = mpsc::channel::<Out>(OUTBOX);
    *handle.inner.outbox.lock() = Some(tx);
    handle.update(|s| {
        s.connected = true;
        s.paired = finished.keyed == Keyed::Paired;
    });

    let mut session = Session {
        config,
        identity,
        handle,
        server_id,
        transport: finished.transport,
        keyed: finished.keyed,
        hash: finished.hash,
        reassembly: Reassembly::default(),
        activated: false,
        activities: Vec::new(),
        active_roles: Vec::new(),
        pairing_activations: 0,
        pending_psk: None,
        filter: TimeFilter::default(),
        burst: None,
        next_burst: tokio::time::Instant::now(),
        state_sent: false,
        source_state_sent: false,
        start_pending: false,
        stream_open: false,
        server_codecs: Vec::new(),
    };
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            incoming = socket.next() => {
                let received_at = now_us();
                let Some(message) = incoming else { return Ok(Ended::Closed) };
                match message? {
                    Message::Binary(bytes) => {
                        let plain = open(&mut session.transport, &bytes)
                            .map_err(|_| anyhow::anyhow!("a message failed to decrypt"))?;
                        match session.reassembly.take(&plain).map_err(|e| anyhow::anyhow!("{e}"))? {
                            Received::Partial => {}
                            Received::Message(kind, body) => {
                                if let Next::Leave(reason) = session.on_message(&mut socket, kind, &body, received_at).await? {
                                    let _ = session.send_json(&mut socket, "client/goodbye", json!({ "reason": reason })).await;
                                    let _ = socket.close(None).await;
                                    return Ok(Ended::Goodbye(reason));
                                }
                            }
                        }
                    }
                    Message::Text(_) => anyhow::bail!("a cleartext message after the handshake"),
                    Message::Close(_) => return Ok(Ended::Closed),
                    _ => {}
                }
            }
            out = recv_out(&mut rx) => {
                match out {
                    Some(Out::Audio { pcm, captured_local_us }) => {
                        if session.stream_open && session.state_sent {
                            let at = session.filter.server_time(captured_local_us);
                            session.send_plain(&mut socket, &source_chunk(at, &pcm)).await?;
                        }
                    }
                    Some(Out::Signal) => {
                        if session.source_active() && session.state_sent {
                            session.send_state(&mut socket).await?;
                        }
                    }
                    None => return Ok(Ended::Closed),
                }
            }
            _ = tick.tick() => {
                session.on_tick(&mut socket).await?;
            }
        }
    }
}

#[allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the connection task's own outbox; never under a gate root"
)]
async fn recv_out(rx: &mut mpsc::Receiver<Out>) -> Option<Out> {
    rx.recv().await
}

impl Session<'_> {
    fn has_activity(&self, activity: &str) -> bool {
        self.activities.iter().any(|a| a == activity)
    }

    fn source_active(&self) -> bool {
        self.active_roles.iter().any(|r| r == "source@v1")
    }

    fn unpaired(&self) -> bool {
        self.keyed != Keyed::Paired
    }

    fn refresh_status(&self) {
        let ready = self.source_active() && self.has_activity("playback");
        let streaming = self.stream_open && self.state_sent;
        let paired = self.keyed == Keyed::Paired;
        self.handle.update(|s| {
            s.source_ready = ready;
            s.streaming = streaming;
            s.paired = paired;
        });
    }

    async fn send_plain(&mut self, socket: &mut Socket, plain: &[u8]) -> anyhow::Result<()> {
        let Some((&kind, body)) = plain.split_first() else {
            return Ok(());
        };
        for piece in fragments(kind, body) {
            let sealed = seal(&mut self.transport, &piece).map_err(|e| anyhow::anyhow!("sealing: {e}"))?;
            socket.send(Message::binary(sealed)).await?;
        }
        Ok(())
    }

    async fn send_json(&mut self, socket: &mut Socket, kind: &str, payload: Value) -> anyhow::Result<()> {
        let mut plain = vec![TYPE_JSON];
        plain.extend_from_slice(envelope(kind, payload).as_bytes());
        self.send_plain(socket, &plain).await
    }

    fn client_name(&self) -> String {
        cut_to(
            &self
                .identity
                .given_name()
                .unwrap_or_else(|| self.config.name.clone()),
            NAME_MAX,
        )
    }

    async fn send_hello(&mut self, socket: &mut Socket) -> anyhow::Result<()> {
        let hello = json!({
            "name": self.client_name(),
            "device_info": {
                "product_name": "Octo",
                "manufacturer": "Octo",
                "software_version": cut_to(&self.config.software_version, NAME_MAX),
            },
            "supported_roles": ["source@v1"],
            "supported_pair_methods": { "pairing_psk": { "locations": ["operator"] } },
            "unpaired_access": { "enabled": self.config.unpaired_access },
        });
        self.send_json(socket, "client/hello", hello).await
    }

    async fn send_state(&mut self, socket: &mut Socket) -> anyhow::Result<()> {
        let mut state = json!({ "available": true });
        if self.source_active() {
            let mut source = json!({
                "signal": if self.handle.signal() { "present" } else { "absent" },
            });
            let input = self.identity.input_name().unwrap_or_else(|| "Octo".to_string());
            if !input.is_empty() {
                source["name"] = Value::String(cut_to(&input, NAME_MAX));
            }
            state["source"] = source;
            self.source_state_sent = true;
        }
        self.send_json(socket, "client/state", state).await?;
        self.state_sent = true;
        self.refresh_status();
        Ok(())
    }

    async fn on_tick(&mut self, socket: &mut Socket) -> anyhow::Result<()> {
        if !self.activated {
            return Ok(());
        }
        let now = tokio::time::Instant::now();
        // A reply timed out: the burst is not valid.
        if let Some(burst) = &self.burst
            && now.duration_since(burst.sent_at) > REPLY_TIMEOUT
        {
            self.burst = None;
        }
        if self.burst.is_none() && now >= self.next_burst {
            let every = if self.filter.count() < 3 {
                FIRST_BURSTS_EVERY
            } else {
                BURST_EVERY
            };
            self.next_burst = now + every;
            let sent = now_us();
            self.burst = Some(Burst {
                samples: Vec::new(),
                waiting_for: sent,
                sent_at: now,
            });
            self.send_json(socket, "client/time", json!({ "client_transmitted": sent }))
                .await?;
        }
        Ok(())
    }

    async fn on_time(
        &mut self,
        socket: &mut Socket,
        payload: &Value,
        received_at: i64,
    ) -> anyhow::Result<()> {
        let field = |name: &str| payload.get(name).and_then(Value::as_i64);
        let (Some(t1), Some(t2), Some(t3)) = (
            field("client_transmitted"),
            field("server_received"),
            field("server_transmitted"),
        ) else {
            return Ok(());
        };
        let Some(burst) = self.burst.as_mut() else {
            return Ok(());
        };
        if burst.waiting_for != t1 {
            return Ok(());
        }
        let (measurement, max_error) = measure(t1, t2, t3, received_at);
        burst.samples.push((measurement, max_error, received_at));
        if burst.samples.len() < BURST_LENGTH {
            let sent = now_us();
            burst.waiting_for = sent;
            burst.sent_at = tokio::time::Instant::now();
            return self
                .send_json(socket, "client/time", json!({ "client_transmitted": sent }))
                .await;
        }
        if let Some(burst) = self.burst.take()
            && let Some((measurement, max_error, at)) = best_of(&burst.samples)
        {
            self.filter.update(measurement, max_error, at);
        }
        if self.filter.count() >= 1 && !self.state_sent && !self.active_roles.is_empty() {
            self.send_state(socket).await?;
            self.after_state(socket).await?;
        }
        Ok(())
    }

    /// A start that arrived before the first state goes ahead once the state is out.
    async fn after_state(&mut self, socket: &mut Socket) -> anyhow::Result<()> {
        if self.start_pending {
            self.open_stream(socket).await?;
        }
        Ok(())
    }

    async fn open_stream(&mut self, socket: &mut Socket) -> anyhow::Result<()> {
        self.start_pending = false;
        if !self.server_codecs.iter().any(|c| c == "pcm") {
            warn!("Sendspin: the server does not take PCM input; declining its start");
            self.send_json(socket, "client-stream/end", json!({ "roles": ["source"] }))
                .await?;
            return Ok(());
        }
        self.send_json(
            socket,
            "client-stream/start",
            json!({ "source": {
                "codec": "pcm",
                "channels": CHANNELS,
                "sample_rate": SAMPLE_RATE,
                "bit_depth": 16,
            }}),
        )
        .await?;
        self.stream_open = true;
        info!("Sendspin: the server started Octo's input");
        self.refresh_status();
        Ok(())
    }

    async fn close_stream(&mut self, socket: &mut Socket) -> anyhow::Result<()> {
        self.start_pending = false;
        if self.stream_open {
            self.stream_open = false;
            self.refresh_status();
            self.send_json(socket, "client-stream/end", json!({ "roles": ["source"] }))
                .await?;
            info!("Sendspin: the server stopped Octo's input");
        }
        Ok(())
    }

    async fn on_message(
        &mut self,
        socket: &mut Socket,
        kind: u8,
        body: &[u8],
        received_at: i64,
    ) -> anyhow::Result<Next> {
        if kind != TYPE_JSON {
            // Binary role data for roles this client does not have.
            return Ok(Next::Go);
        }
        let (message, payload) =
            read_envelope(body).ok_or_else(|| anyhow::anyhow!("a malformed JSON message"))?;
        match message.as_str() {
            "server/hello" => {
                self.server_codecs = payload
                    .get("source@v1_support")
                    .and_then(|s| s.get("supported_codecs"))
                    .and_then(Value::as_array)
                    .map(|codecs| {
                        codecs
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let name = payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                info!("Sendspin: connected to {name}");
                self.handle.update(|s| s.server_name = name);
                self.send_hello(socket).await?;
            }
            "server/activate" => return self.on_activate(socket, &payload).await,
            "server/time" => self.on_time(socket, &payload, received_at).await?,
            "server/command" => self.on_command(socket, &payload).await?,
            "noise/handshake" => self.on_rehandshake(socket, &payload).await?,
            "server/pair-finalize" => {
                if let Some(psk) = self.pending_psk.take() {
                    self.identity.keep_record(&self.server_id, &psk, now_ms());
                    info!("Sendspin: paired with the server");
                }
            }
            "pair/abort" => {
                self.pending_psk = None;
                let reason = payload.get("reason").and_then(Value::as_str).unwrap_or_default();
                info!("Sendspin: the server ended pairing ({reason})");
            }
            "server/unpair" => {
                if !self.unpaired() {
                    self.identity.drop_record(&self.server_id);
                    return Ok(Next::Leave("unpaired"));
                }
            }
            "group/update" => {
                let group = payload
                    .get("group_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if group.len() != 43 || crate::services::sendspin::wire::from_b64url(group).is_none() {
                    anyhow::bail!("a group id that is not 43 base64url characters");
                }
            }
            _ => {}
        }
        Ok(Next::Go)
    }

    async fn on_command(&mut self, socket: &mut Socket, payload: &Value) -> anyhow::Result<()> {
        let Some(source) = payload.get("source").filter(|_| self.source_active()) else {
            return Ok(());
        };
        match source.get("command").and_then(Value::as_str) {
            Some("start") => {
                if !self.has_activity("playback") || self.stream_open || self.start_pending {
                    return Ok(());
                }
                self.start_pending = true;
                if self.state_sent && self.source_state_sent {
                    self.open_stream(socket).await?;
                }
            }
            Some("stop") => self.close_stream(socket).await?,
            _ => {}
        }
        Ok(())
    }

    /// Whether `activities` is a set this session's PSK allows, with unpaired access as given.
    fn allowed(&self, activities: &[String], unpaired_access: bool) -> bool {
        let playback = activities.iter().any(|a| a == "playback");
        let pairing = activities.iter().any(|a| a == "pairing");
        let known = activities.iter().all(|a| a == "playback" || a == "pairing");
        if !known {
            return false;
        }
        match self.keyed {
            Keyed::Paired => !pairing,
            Keyed::Pairing | Keyed::Sentinel => !playback || unpaired_access,
        }
    }

    fn playback_capable(&self, activities: &[String], unpaired_access: bool) -> bool {
        let mut with = activities.to_vec();
        if !with.iter().any(|a| a == "playback") {
            with.push("playback".to_string());
        }
        self.allowed(&with, unpaired_access)
    }

    async fn on_activate(&mut self, socket: &mut Socket, payload: &Value) -> anyhow::Result<Next> {
        let mut activities: Vec<String> = payload
            .get("activities")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        activities.sort();
        activities.dedup();
        let roles: Option<Vec<String>> = payload
            .get("active_roles")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect());
        let mut roles = match roles {
            Some(roles) => roles,
            None if !self.activated => Vec::new(),
            None => self.active_roles.clone(),
        };
        let unpaired_access = self.config.unpaired_access;
        let capable = self.playback_capable(&activities, unpaired_access);
        if !capable && payload.get("active_roles").is_none() {
            roles.clear();
        }
        let admissible = self.allowed(&activities, unpaired_access) && (roles.is_empty() || capable);
        if !admissible {
            let with_access = self.allowed(&activities, true)
                && (roles.is_empty() || self.playback_capable(&activities, true));
            if self.unpaired() && !unpaired_access && with_access {
                return Ok(Next::Leave("pairing_required"));
            }
            return Ok(Next::Leave("unauthorized"));
        }
        let pairing = activities.iter().any(|a| a == "pairing");
        if pairing {
            self.pairing_activations += 1;
        }
        let was_playback = self.has_activity("playback");
        let had_source = self.source_active();
        self.activities = activities;
        self.active_roles = roles;
        self.activated = true;
        if self.has_activity("playback") {
            self.identity.set_last_playback_server(&self.server_id);
        }
        // The input stream ends when its role or playback goes.
        if (had_source && !self.source_active()) || (was_playback && !self.has_activity("playback")) {
            self.close_stream(socket).await?;
        }
        if !had_source && self.source_active() {
            self.source_state_sent = false;
        }
        self.refresh_status();
        if pairing {
            self.on_pairing(socket, payload).await?;
        }
        // A role that became active needs its state object.
        if self.filter.count() >= 1
            && !self.active_roles.is_empty()
            && (!self.state_sent || !self.source_state_sent)
        {
            self.send_state(socket).await?;
            self.after_state(socket).await?;
        }
        Ok(Next::Go)
    }

    async fn on_pairing(&mut self, socket: &mut Socket, payload: &Value) -> anyhow::Result<()> {
        let method = payload
            .get("pairing")
            .and_then(|p| p.get("method"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if method != "pairing_psk" || self.keyed != Keyed::Pairing {
            return self
                .send_json(socket, "pair/abort", json!({ "reason": "method_not_supported" }))
                .await;
        }
        let psk: [u8; 32] = rand::random();
        self.pending_psk = Some(psk);
        let index = self.pairing_activations;
        self.send_json(socket, "client/pair-init", json!({ "pairing_index": index }))
            .await?;
        self.send_json(
            socket,
            "client/pair-finalize",
            json!({ "long_term_psk": b64url(&psk) }),
        )
        .await
    }

    /// The server swaps session keys without closing: answer under the old keys, then switch.
    async fn on_rehandshake(&mut self, socket: &mut Socket, payload: &Value) -> anyhow::Result<()> {
        let data = payload.get("data").and_then(Value::as_str).unwrap_or_default();
        let server_public = key_from_b64url(&self.server_id)
            .ok_or_else(|| anyhow::anyhow!("the server's id is not a key"))?;
        let responder = Responder::new(self.identity.private_key(), &server_public, &self.hash)?;
        let long_term = self.identity.long_term(&self.server_id);
        let (answer, finished) = responder.answer(
            data,
            &Candidates {
                long_term: long_term.as_ref(),
                pairing: self.identity.pairing_psk(),
                fallback: false,
            },
        )?;
        self.send_json(socket, "noise/handshake", json!({ "data": b64url(&answer) }))
            .await?;
        self.transport = finished.transport;
        self.keyed = finished.keyed;
        self.hash = finished.hash;
        self.pairing_activations = 0;
        self.pending_psk = None;
        if self.keyed == Keyed::Paired {
            self.identity.touch_record(&self.server_id, now_ms());
        }
        self.refresh_status();
        Ok(())
    }
}
