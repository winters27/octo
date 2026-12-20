//! The Sendspin input as an Octo Connect device: each person sees it beside their own devices
//! while the server takes Octo's input, moves playback to it, and controls it like any other.
//! One player sits behind every person's device; whoever plays to it last owns it, and the
//! others see it idle.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tracing::{debug, info};

use super::fetch::AudioSource;
use super::player::{Player, Snapshot, Track};
use crate::services::connect::types::{
    AckRequest, DeviceCapabilities, NowPlayingTrack, PlaybackReport, QUEUE_IDS_MAX, QUEUE_TRACKS_MAX,
    QueueTrackSummary, RepeatMode, ReportRequest, TrackKind,
};
use crate::services::connect::{ConnectHub, ConnectSession};

const REPORT_CHECK: Duration = Duration::from_millis(250);
const HEARTBEAT_PLAYING_MS: u32 = 10_000;
const HEARTBEAT_PAUSED_MS: u32 = 60_000;
const PROGRESS_EVERY: Duration = Duration::from_secs(3);
/// The longest a move waits for sound when the move gives no deadline.
const START_CAP: Duration = Duration::from_secs(25);
const RESOLVE_AT_ONCE: usize = 4;

/// The device id the person's devices know the input by: the same for one server's input.
pub fn device_id(client_id: &str) -> String {
    let digest = Sha256::digest(client_id.as_bytes());
    format!("sendspin-{}", hex::encode(&digest[..8]))
}

/// One person's view of the input.
pub struct Device {
    pub hub: Arc<ConnectHub>,
    pub player: Arc<Player>,
    pub source: Arc<dyn AudioSource>,
    pub session: ConnectSession,
    pub name: String,
    pub app_version: String,
}

/// One `command` event's data.
struct Command {
    id: String,
    from: Option<String>,
    from_name: String,
    server_now_ms: i64,
    action: Value,
}

fn parse_event(bytes: &[u8]) -> Option<(String, Value)> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut event = None;
    let mut data = String::new();
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("event: ") {
            event = Some(name.trim().to_string());
        } else if let Some(more) = line.strip_prefix("data: ") {
            data.push_str(more);
        }
    }
    Some((event?, serde_json::from_str(&data).ok()?))
}

/// How one command went.
struct Outcome {
    ok: bool,
    code: Option<&'static str>,
    message: Option<String>,
}

impl Outcome {
    fn ok() -> Self {
        Outcome {
            ok: true,
            code: None,
            message: None,
        }
    }

    fn fail(code: &'static str) -> Self {
        Outcome {
            ok: false,
            code: Some(code),
            message: None,
        }
    }

    fn fail_with(code: &'static str, message: &str) -> Self {
        Outcome {
            ok: false,
            code: Some(code),
            message: Some(message.to_string()),
        }
    }
}

const INPUT_OFF: &str = "Music Assistant hasn't started Octo's input. Play the Octo input on a speaker in Music Assistant, then try again.";

impl Device {
    /// Lists the device for as long as `listed()` says so, and carries out what the person's
    /// other devices ask of it. Returns when it should no longer be listed.
    pub async fn run(self: Arc<Self>, listed: impl Fn() -> bool) {
        let mut subscription = match self.hub.open(&self.session, &self.name) {
            Ok(subscription) => subscription,
            Err(refusal) => {
                debug!(
                    "Sendspin: not listed for {}: {}",
                    self.session.username,
                    refusal.words()
                );
                return;
            }
        };
        let mut last_change = u64::MAX;
        let mut last_report = tokio::time::Instant::now();
        let mut check = tokio::time::interval(REPORT_CHECK);
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                next = subscription.next_bytes() => {
                    let Some((bytes, last)) = next else { return };
                    if let Some((event, data)) = parse_event(&bytes)
                        && event == "command"
                        && let Some(command) = command_of(&data)
                    {
                        let device = Arc::clone(&self);
                        tokio::spawn(async move { device.carry_out(command).await });
                    }
                    if last {
                        return;
                    }
                }
                _ = check.tick() => {
                    if !listed() {
                        return;
                    }
                    let change = self.player.changes();
                    let snapshot = self.player.snapshot();
                    let heartbeat = if snapshot.playing { HEARTBEAT_PLAYING_MS } else { HEARTBEAT_PAUSED_MS };
                    let due = last_report.elapsed() >= Duration::from_millis(u64::from(heartbeat));
                    if change != last_change || due {
                        last_change = change;
                        last_report = tokio::time::Instant::now();
                        if let Err(error) = self.hub.publish(&self.session, self.report(&snapshot, heartbeat)) {
                            debug!("Sendspin: report for {} refused: {}", self.session.username, error.words());
                        }
                        self.describe_some().await;
                    }
                }
            }
        }
    }

    fn owns(&self, snapshot: &Snapshot) -> bool {
        snapshot.owner.as_deref() == Some(self.session.username.as_str())
    }

    fn report(&self, snapshot: &Snapshot, heartbeat_ms: u32) -> ReportRequest {
        let capabilities = DeviceCapabilities {
            can_receive_playback: true,
            can_control_volume: true,
            can_play_outside: true,
            can_play_radio: false,
            autoplay_restricted: false,
        };
        let mut report = PlaybackReport {
            name: Some(self.name.clone()),
            platform: Some("speaker".to_string()),
            app_version: Some(self.app_version.clone()),
            volume: Some(snapshot.volume),
            muted: snapshot.muted,
            capabilities: capabilities.clone(),
            ..PlaybackReport::default()
        };
        let owned = self.owns(snapshot);
        if owned {
            report.playing = snapshot.playing;
            report.buffering = snapshot.buffering;
            report.position_ms = snapshot.position_ms;
            report.shuffle = snapshot.shuffle;
            report.repeat = snapshot.repeat;
            report.queue_index = snapshot.index;
            report.current = snapshot
                .index
                .and_then(|i| snapshot.queue.get(i))
                .map(now_playing);
            let ids: Vec<String> = snapshot
                .queue
                .iter()
                .take(QUEUE_IDS_MAX)
                .map(|t| t.id.clone())
                .collect();
            let around = snapshot.index.unwrap_or(0).saturating_sub(5);
            report.queue_tracks = Some(
                snapshot
                    .queue
                    .iter()
                    .enumerate()
                    .skip(around)
                    .take(QUEUE_TRACKS_MAX)
                    .map(|(index, track)| summary(index, track))
                    .collect(),
            );
            report.queue_track_ids = Some(ids);
        } else {
            report.queue_track_ids = Some(Vec::new());
            report.queue_tracks = Some(Vec::new());
        }
        let count = if owned {
            snapshot.queue.len().min(QUEUE_IDS_MAX)
        } else {
            0
        };
        ReportRequest {
            report,
            queue_revision: Some(if owned { snapshot.revision } else { 0 }),
            queue_window_offset: Some(0),
            queue_count: Some(count),
            capabilities: Some(capabilities),
            heartbeat_ms: Some(heartbeat_ms),
            ..ReportRequest::default()
        }
    }

    /// Looks up a few of the queue's songs that still have no title.
    async fn describe_some(&self) {
        if !self.owns(&self.player.snapshot()) {
            return;
        }
        let ids = self.player.undescribed(RESOLVE_AT_ONCE);
        if ids.is_empty() {
            return;
        }
        let lookups = ids
            .iter()
            .map(|id| self.source.describe(&self.session.username, id));
        let found: Vec<Track> = futures::future::join_all(lookups)
            .await
            .into_iter()
            .flatten()
            .collect();
        // Songs that cannot be found keep their id, so they are not asked again and again.
        let missing: Vec<Track> = ids
            .iter()
            .filter(|id| !found.iter().any(|t| &t.id == *id))
            .map(|id| Track {
                described: true,
                ..Track::bare(id)
            })
            .collect();
        self.player.describe(&found);
        self.player.describe(&missing);
    }

    fn ack(&self, command: &Command, outcome: &Outcome, progress: bool) {
        let ack = AckRequest {
            command_id: command.id.clone(),
            from_device_id: command.from.clone(),
            ok: (!progress).then_some(outcome.ok),
            progress,
            error_code: outcome.code.map(str::to_string),
            message: outcome.message.clone(),
        };
        let answer = self.hub.ack(&self.session, &ack);
        if let Some(code) = answer.code().filter(|_| !progress) {
            debug!("Sendspin: answer to {} came back {code}", command.id);
            if code == "transfer_expired" {
                self.player.release(&self.session.username);
            }
        }
    }

    async fn carry_out(self: Arc<Self>, command: Command) {
        let kind = command
            .action
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let outcome = match kind.as_str() {
            "loadTransfer" => self.take_over(&command).await,
            "pauseSystem" => {
                if self.owns(&self.player.snapshot()) {
                    self.player.pause();
                }
                Outcome::ok()
            }
            _ => self.control(&kind, &command).await,
        };
        if !outcome.ok {
            debug!(
                "Sendspin: {kind} from {} failed: {:?}",
                command.from_name, outcome.code
            );
        }
        self.ack(&command, &outcome, false);
    }

    /// Waits until the input sounds, saying it is still starting meanwhile.
    async fn wait_for_sound(&self, command: &Command, give_up: Duration) -> Outcome {
        let started = tokio::time::Instant::now();
        let mut said = tokio::time::Instant::now();
        loop {
            let snapshot = self.player.snapshot();
            let streaming = self.player.link().streaming();
            if snapshot.sounded && streaming {
                return Outcome::ok();
            }
            if let Some(problem) = self.player.take_problem()
                && problem == "not_playable"
                && !snapshot.playing
            {
                return Outcome::fail_with("not_playable", "Music Assistant couldn't play that.");
            }
            if !snapshot.playing && snapshot.sounded {
                // It played and stopped already (a very short song): it started.
                return Outcome::ok();
            }
            if started.elapsed() >= give_up {
                return if streaming {
                    Outcome::fail("target_slow")
                } else {
                    Outcome::fail_with("input_off", INPUT_OFF)
                };
            }
            if said.elapsed() >= PROGRESS_EVERY {
                said = tokio::time::Instant::now();
                self.ack(command, &Outcome::ok(), true);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn give_up_after(&self, command: &Command) -> Duration {
        let give_up_at = command.action.get("giveUpAtServerMs").and_then(Value::as_i64);
        match give_up_at {
            Some(at) if command.server_now_ms > 0 => {
                let left = at - command.server_now_ms - 500;
                Duration::from_millis(u64::try_from(left).unwrap_or(0)).min(START_CAP)
            }
            _ => START_CAP,
        }
    }

    /// `loadTransfer`: the music moves here from another device.
    async fn take_over(&self, command: &Command) -> Outcome {
        let action = &command.action;
        let received = tokio::time::Instant::now();
        let expires = action.get("expiresAtServerMs").and_then(Value::as_i64);
        if expires.is_some_and(|at| command.server_now_ms > at) {
            return Outcome::fail("transfer_expired");
        }
        if action.get("radioStationId").is_some_and(|v| !v.is_null())
            || action.get("radioStationUuid").is_some_and(|v| !v.is_null())
        {
            return Outcome::fail("radio_not_transferable");
        }
        let ids: Vec<String> = action
            .get("queueTrackIds")
            .and_then(Value::as_array)
            .map(|ids| ids.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        if ids.is_empty() {
            return Outcome::fail("nothing_playing");
        }
        let mut tracks: Vec<Track> = ids.iter().map(|id| Track::bare(id)).collect();
        if let Some(rows) = action.get("queueTracks").and_then(Value::as_array) {
            for row in rows {
                if let Ok(row) = serde_json::from_value::<QueueTrackSummary>(row.clone())
                    && let Some(track) = tracks.get_mut(row.index)
                    && row.track_id.as_deref().is_none_or(|id| id == track.id)
                {
                    *track = track_of_row(&track.id, &row);
                }
            }
        }
        let start = action.get("startIndex").and_then(Value::as_u64).unwrap_or(0) as usize;
        if let Some(current) = action
            .get("current")
            .and_then(|c| serde_json::from_value::<NowPlayingTrack>(c.clone()).ok())
            && let Some(track) = tracks.get_mut(start)
            && current.track_id.as_deref().is_none_or(|id| id == track.id)
        {
            *track = track_of_current(&track.id, &current);
        }
        let mut position = action.get("positionMs").and_then(Value::as_u64).unwrap_or(0);
        if let Some(at) = action.get("positionAtServerMs").and_then(Value::as_i64) {
            let since = command.server_now_ms - at + received.elapsed().as_millis() as i64;
            position += u64::try_from(since).unwrap_or(0);
        }
        let play = action.get("play").and_then(Value::as_bool).unwrap_or(true);
        let shuffle = action.get("shuffle").and_then(Value::as_bool).unwrap_or(false);
        let repeat = action
            .get("repeat")
            .and_then(|r| serde_json::from_value::<RepeatMode>(r.clone()).ok())
            .unwrap_or_default();
        self.claim();
        // The order arrived already shuffled: keep it, and only say shuffle is on.
        self.player.load(
            &self.session.username,
            tracks,
            start,
            position,
            play,
            false,
            repeat,
        );
        if shuffle {
            self.player.set_shuffle_flag();
        }
        if !play {
            return Outcome::ok();
        }
        let give_up = self.give_up_after(command);
        let outcome = self.wait_for_sound(command, give_up).await;
        if !outcome.ok {
            self.player.release(&self.session.username);
        } else {
            info!("Sendspin: {} moved playback to {}", command.from_name, self.name);
        }
        outcome
    }

    /// The person now plays here: whoever played here before stops.
    fn claim(&self) {
        if let Some(owner) = self.player.owner().filter(|o| o != &self.session.username) {
            self.player.release(&owner);
        }
    }

    fn tracks(&self, action: &Value) -> Vec<Track> {
        let ids: Vec<String> = action
            .get("trackIds")
            .and_then(Value::as_array)
            .map(|ids| ids.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        ids.iter().map(|id| Track::bare(id)).collect()
    }

    async fn control(&self, kind: &str, command: &Command) -> Outcome {
        let action = &command.action;
        let owned = self.owns(&self.player.snapshot());
        let starts = matches!(kind, "playTracks");
        if !owned && !starts && !matches!(kind, "setVolume" | "stepVolume") {
            return Outcome::fail("nothing_playing");
        }
        let give_up = START_CAP.min(Duration::from_secs(8));
        match kind {
            "play" => {
                if !self.player.is_playing() {
                    self.player.play();
                }
                Outcome::ok()
            }
            "togglePlay" => {
                if self.player.is_playing() {
                    self.player.pause();
                } else {
                    self.player.play();
                }
                Outcome::ok()
            }
            "pause" | "stop" => {
                self.player.pause();
                Outcome::ok()
            }
            "next" => {
                self.player.next();
                Outcome::ok()
            }
            "previous" => {
                self.player.previous();
                Outcome::ok()
            }
            "seek" => {
                let at = action.get("positionMs").and_then(Value::as_u64).unwrap_or(0);
                self.player.seek(at);
                Outcome::ok()
            }
            "setVolume" => {
                let volume = action.get("volume").and_then(Value::as_f64).unwrap_or(1.0) as f32;
                let muted = action.get("muted").and_then(Value::as_bool);
                self.player.set_volume(volume, muted);
                Outcome::ok()
            }
            "stepVolume" => {
                let delta = action.get("delta").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                self.player.step_volume(delta);
                Outcome::ok()
            }
            "setShuffle" => {
                self.player
                    .set_shuffle(action.get("enabled").and_then(Value::as_bool).unwrap_or(false));
                Outcome::ok()
            }
            "setRepeat" => {
                let mode = action
                    .get("mode")
                    .and_then(|m| serde_json::from_value::<RepeatMode>(m.clone()).ok())
                    .unwrap_or_default();
                self.player.set_repeat(mode);
                Outcome::ok()
            }
            "jumpTo" => {
                let index = action.get("index").and_then(Value::as_u64).unwrap_or(u64::MAX) as usize;
                let track_id = action.get("trackId").and_then(Value::as_str);
                if self.player.jump_to(index, track_id) {
                    Outcome::ok()
                } else {
                    Outcome::fail("stale_revision")
                }
            }
            "playTracks" => {
                let tracks = self.tracks(action);
                if tracks.is_empty() {
                    return Outcome::fail("not_found");
                }
                let start = action.get("startIndex").and_then(Value::as_u64).unwrap_or(0) as usize;
                let position = action.get("positionMs").and_then(Value::as_u64).unwrap_or(0);
                let shuffle = action.get("shuffle").and_then(Value::as_bool).unwrap_or(false);
                let repeat = self.player.snapshot().repeat;
                self.claim();
                self.player.load(
                    &self.session.username,
                    tracks,
                    start,
                    position,
                    true,
                    shuffle,
                    repeat,
                );
                self.wait_for_sound(command, give_up).await
            }
            "playNext" => {
                let tracks = self.tracks(action);
                if tracks.is_empty() {
                    return Outcome::fail("not_found");
                }
                self.player.play_next(tracks);
                Outcome::ok()
            }
            "addToQueue" => {
                let tracks = self.tracks(action);
                if tracks.is_empty() {
                    return Outcome::fail("not_found");
                }
                self.player.add_to_queue(tracks);
                Outcome::ok()
            }
            "moveQueueItem" | "removeQueueItem" => {
                let expected = action.get("expectedQueueRevision").and_then(Value::as_u64);
                if expected != Some(self.player.revision()) {
                    return Outcome::fail("stale_revision");
                }
                let done = if kind == "moveQueueItem" {
                    let from = action
                        .get("fromIndex")
                        .and_then(Value::as_u64)
                        .unwrap_or(u64::MAX) as usize;
                    let to = action.get("toIndex").and_then(Value::as_u64).unwrap_or(u64::MAX) as usize;
                    self.player.move_item(from, to)
                } else {
                    let index = action.get("index").and_then(Value::as_u64).unwrap_or(u64::MAX) as usize;
                    self.player
                        .remove_at(index, action.get("trackId").and_then(Value::as_str))
                };
                if done {
                    Outcome::ok()
                } else {
                    Outcome::fail("stale_revision")
                }
            }
            "clearUpcoming" => {
                self.player.clear_upcoming();
                Outcome::ok()
            }
            "cancelSleepTimer" => Outcome::ok(),
            "playRadio" => Outcome::fail("station_not_found"),
            _ => Outcome::fail_with("unsupported", "The Music Assistant input cannot do that."),
        }
    }
}

fn command_of(data: &Value) -> Option<Command> {
    Some(Command {
        id: data.get("commandId")?.as_str()?.to_string(),
        from: data
            .get("fromDeviceId")
            .and_then(Value::as_str)
            .map(str::to_string),
        from_name: data
            .get("fromDeviceName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        server_now_ms: data.get("serverNowMs").and_then(Value::as_i64).unwrap_or(0),
        action: data.get("action")?.clone(),
    })
}

fn now_playing(track: &Track) -> NowPlayingTrack {
    NowPlayingTrack {
        track_id: Some(track.id.clone()),
        title: track.title.clone(),
        artist: track.artist.clone(),
        album: track.album.clone(),
        cover_art_id: track.cover_art_id.clone(),
        duration_ms: track.duration_ms,
        kind: track.kind,
        playable_remotely: true,
        station_id: None,
        station_uuid: None,
        station_name: None,
    }
}

fn summary(index: usize, track: &Track) -> QueueTrackSummary {
    QueueTrackSummary {
        index,
        track_id: Some(track.id.clone()),
        title: track.title.clone(),
        artist: track.artist.clone(),
        album: track.album.clone(),
        cover_art_id: track.cover_art_id.clone(),
        duration_ms: track.duration_ms,
        kind: track.kind,
        playable_remotely: true,
    }
}

fn track_of_row(id: &str, row: &QueueTrackSummary) -> Track {
    Track {
        id: id.to_string(),
        title: row.title.clone(),
        artist: row.artist.clone(),
        album: row.album.clone(),
        cover_art_id: row.cover_art_id.clone(),
        duration_ms: row.duration_ms,
        kind: if row.kind == TrackKind::Radio {
            TrackKind::Library
        } else {
            row.kind
        },
        described: !row.title.is_empty(),
    }
}

fn track_of_current(id: &str, current: &NowPlayingTrack) -> Track {
    Track {
        id: id.to_string(),
        title: current.title.clone(),
        artist: current.artist.clone(),
        album: current.album.clone(),
        cover_art_id: current.cover_art_id.clone(),
        duration_ms: current.duration_ms,
        kind: if current.kind == TrackKind::Radio {
            TrackKind::Library
        } else {
            current.kind
        },
        described: !current.title.is_empty(),
    }
}
