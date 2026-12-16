//! Octo Connect's wire models: what a device reports about its playback, the actions one of a
//! person's devices sends another, and the answers the endpoints give.

use serde::{Deserialize, Serialize};

/// The most queue ids a device reports, and a command carries.
pub const QUEUE_IDS_MAX: usize = 400;
/// The most queue rows with their titles a device reports around its current song.
pub const QUEUE_TRACKS_MAX: usize = 40;

fn yes() -> bool {
    true
}

fn normal_rate() -> f32 {
    1.0
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DeviceCapabilities {
    pub can_receive_playback: bool,
    pub can_control_volume: bool,
    pub can_play_outside: bool,
    pub can_play_radio: bool,
    pub autoplay_restricted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SleepTimerKind {
    Time,
    EndOfTrack,
    AfterSongs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SleepTimerState {
    pub kind: SleepTimerKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_at_server_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_songs: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackKind {
    #[default]
    Library,
    Outside,
    Radio,
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NowPlayingTrack {
    #[serde(default)]
    pub track_id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub cover_art_id: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub kind: TrackKind,
    #[serde(default = "yes")]
    pub playable_remotely: bool,
    #[serde(default)]
    pub station_id: Option<String>,
    #[serde(default)]
    pub station_uuid: Option<String>,
    #[serde(default)]
    pub station_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueTrackSummary {
    pub index: usize,
    #[serde(default)]
    pub track_id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub cover_art_id: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub kind: TrackKind,
    #[serde(default = "yes")]
    pub playable_remotely: bool,
}

/// What the server keeps of a device's playback, as [`ReportRequest`] brought it. The queue
/// revision, place, length and the capabilities are read only through [`ReportRequest`], where
/// leaving one out keeps the last one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackReport {
    #[serde(default, skip_serializing)]
    pub name: Option<String>,
    #[serde(default, skip_serializing)]
    pub platform: Option<String>,
    #[serde(default, skip_serializing)]
    pub app_version: Option<String>,
    #[serde(default)]
    pub playing: bool,
    #[serde(default)]
    pub buffering: bool,
    #[serde(default)]
    pub position_ms: u64,
    #[serde(default = "normal_rate")]
    pub playback_rate: f32,
    #[serde(default)]
    pub volume: Option<f32>,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub shuffle: bool,
    #[serde(default)]
    pub repeat: RepeatMode,
    #[serde(default)]
    pub sleep_timer: Option<SleepTimerState>,
    #[serde(default)]
    pub current: Option<NowPlayingTrack>,
    #[serde(default)]
    pub queue_index: Option<usize>,
    #[serde(default, skip_deserializing)]
    pub queue_count: usize,
    #[serde(default, skip_deserializing)]
    pub queue_revision: u64,
    #[serde(default, skip_deserializing)]
    pub queue_window_offset: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_track_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_track_offsets: Option<Vec<usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_tracks: Option<Vec<QueueTrackSummary>>,
    #[serde(default)]
    pub radio_seed_id: Option<String>,
    #[serde(default, skip_deserializing)]
    pub capabilities: DeviceCapabilities,
    /// The person pressed play on this device: it becomes the one that plays. Never kept.
    #[serde(default, skip_serializing)]
    pub explicit_play: bool,
}

/// `octoConnectState`'s body: the playback as the device has it now. The queue (ids, offsets,
/// rows) comes only when it changed; the queue's revision, place and length and the device's
/// capabilities may be left out too. Whatever is left out keeps its last value.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportRequest {
    #[serde(flatten)]
    pub report: PlaybackReport,
    #[serde(default)]
    pub queue_revision: Option<u64>,
    #[serde(default)]
    pub queue_window_offset: Option<usize>,
    #[serde(default)]
    pub queue_count: Option<usize>,
    #[serde(default)]
    pub capabilities: Option<DeviceCapabilities>,
    /// How often the device reports while it stays as it is: 10 s or 20 s while playing,
    /// 60 s while paused. Clamped to 5 to 60 s.
    #[serde(default)]
    pub heartbeat_ms: Option<u32>,
    /// The device's wall-clock ms when the person started the list it plays now.
    #[serde(default)]
    pub list_serial: Option<i64>,
    /// The device played while it was not connected.
    #[serde(default)]
    pub played_offline: bool,
    /// When it last played while not connected, in server time.
    #[serde(default)]
    pub played_offline_at_server_ms: Option<i64>,
}

impl From<PlaybackReport> for ReportRequest {
    /// A report that states every field.
    fn from(report: PlaybackReport) -> Self {
        ReportRequest {
            queue_revision: Some(report.queue_revision),
            queue_window_offset: Some(report.queue_window_offset),
            queue_count: Some(report.queue_count),
            capabilities: Some(report.capabilities.clone()),
            report,
            ..Default::default()
        }
    }
}

/// `octoConnectResume`'s body: take the music of the install `from_base_device_id` here.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeRequest {
    pub from_base_device_id: String,
    #[serde(default)]
    pub expect_track_id: Option<String>,
    #[serde(default)]
    pub capabilities: DeviceCapabilities,
}

impl Default for PlaybackReport {
    fn default() -> Self {
        PlaybackReport {
            name: None,
            platform: None,
            app_version: None,
            playing: false,
            buffering: false,
            position_ms: 0,
            playback_rate: 1.0,
            volume: None,
            muted: false,
            shuffle: false,
            repeat: RepeatMode::Off,
            sleep_timer: None,
            current: None,
            queue_index: None,
            queue_count: 0,
            queue_revision: 0,
            queue_window_offset: 0,
            queue_track_ids: None,
            local_track_offsets: None,
            queue_tracks: None,
            radio_seed_id: None,
            capabilities: DeviceCapabilities::default(),
            explicit_play: false,
        }
    }
}

impl PlaybackReport {
    /// The report cut to the sizes the server keeps: at most [`QUEUE_IDS_MAX`] ids, offsets that
    /// point into them, and at most [`QUEUE_TRACKS_MAX`] rows.
    pub fn bounded(mut self) -> Self {
        if let Some(ids) = self.queue_track_ids.as_mut() {
            ids.truncate(QUEUE_IDS_MAX);
        }
        let ids_len = self.queue_track_ids.as_ref().map_or(0, Vec::len);
        if let Some(offsets) = self.local_track_offsets.as_mut() {
            offsets.retain(|offset| *offset < ids_len);
            offsets.sort_unstable();
            offsets.dedup();
        }
        if let Some(rows) = self.queue_tracks.as_mut() {
            rows.truncate(QUEUE_TRACKS_MAX);
        }
        if !self.playback_rate.is_finite() || self.playback_rate <= 0.0 {
            self.playback_rate = 1.0;
        }
        self.volume = self.volume.filter(|v| v.is_finite()).map(|v| v.clamp(0.0, 1.0));
        self
    }

    /// Whether this report carries the queue itself.
    pub fn carries_queue(&self) -> bool {
        self.queue_track_ids.is_some()
    }

    /// The same report without its queue ids, offsets and rows.
    pub fn without_queue(&self) -> Self {
        PlaybackReport {
            queue_track_ids: None,
            local_track_offsets: None,
            queue_tracks: None,
            ..self.clone()
        }
    }
}

/// One device as the other devices of the same person see it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DevicePlaybackState {
    pub device_id: String,
    pub base_device_id: String,
    pub name: String,
    pub platform: String,
    pub app_version: String,
    pub online: bool,
    pub is_active: bool,
    pub revision: u64,
    pub updated_at_server_ms: i64,
    #[serde(flatten)]
    pub report: PlaybackReport,
}

/// The actions a device may send another with `octoConnectCommand`. The server's own actions
/// (`pauseSystem`, `loadTransfer`) are not among them, so a client cannot send one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ClientConnectAction {
    Play,
    Pause,
    TogglePlay,
    Stop,
    Next,
    Previous,
    #[serde(rename_all = "camelCase")]
    Seek {
        position_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    SetVolume {
        volume: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        muted: Option<bool>,
    },
    #[serde(rename_all = "camelCase")]
    StepVolume {
        delta: f32,
    },
    #[serde(rename_all = "camelCase")]
    SetShuffle {
        enabled: bool,
    },
    #[serde(rename_all = "camelCase")]
    SetRepeat {
        mode: RepeatMode,
    },
    #[serde(rename_all = "camelCase")]
    JumpTo {
        index: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        track_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    PlayTracks {
        track_ids: Vec<String>,
        #[serde(default)]
        start_index: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        position_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shuffle: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        radio_seed_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    PlayNext {
        track_ids: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    AddToQueue {
        track_ids: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    MoveQueueItem {
        from_index: usize,
        to_index: usize,
        expected_queue_revision: u64,
    },
    #[serde(rename_all = "camelCase")]
    RemoveQueueItem {
        index: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        track_id: Option<String>,
        expected_queue_revision: u64,
    },
    ClearUpcoming,
    #[serde(rename_all = "camelCase")]
    PlayRadio {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        station_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        station_uuid: Option<String>,
    },
    CancelSleepTimer,
}

/// Why a client action is refused before it reaches anyone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionProblem {
    TooManyTracks,
    BadNumber,
    BadStation,
}

impl ActionProblem {
    pub fn words(self) -> &'static str {
        match self {
            ActionProblem::TooManyTracks => "A command carries at most 400 songs.",
            ActionProblem::BadNumber => "A volume or step is not a number between -1 and 1.",
            ActionProblem::BadStation => {
                "A station is named by its id on this server or its Radio Browser id."
            }
        }
    }
}

impl ClientConnectAction {
    /// Refuses actions no device could carry out safely: too many songs, a volume that is not a
    /// number, or a station that is a web address instead of an id.
    pub fn check(&self) -> Result<(), ActionProblem> {
        match self {
            ClientConnectAction::PlayTracks { track_ids, .. }
            | ClientConnectAction::PlayNext { track_ids }
            | ClientConnectAction::AddToQueue { track_ids } => {
                if track_ids.len() > QUEUE_IDS_MAX {
                    return Err(ActionProblem::TooManyTracks);
                }
            }
            ClientConnectAction::SetVolume { volume, .. } => {
                if !volume.is_finite() || !(0.0..=1.0).contains(volume) {
                    return Err(ActionProblem::BadNumber);
                }
            }
            ClientConnectAction::StepVolume { delta } => {
                if !delta.is_finite() || !(-1.0..=1.0).contains(delta) {
                    return Err(ActionProblem::BadNumber);
                }
            }
            ClientConnectAction::PlayRadio {
                station_id,
                station_uuid,
            } => {
                let any = station_id.is_some() || station_uuid.is_some();
                let bad_id = station_id.as_deref().is_some_and(|id| !is_station_id(id));
                let bad_uuid = station_uuid.as_deref().is_some_and(|u| !is_station_uuid(u));
                if !any || bad_id || bad_uuid {
                    return Err(ActionProblem::BadStation);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// A station id on this server: short, printable, and never a web address.
pub fn is_station_id(id: &str) -> bool {
    let id = id.trim();
    !id.is_empty() && id.len() <= 128 && !id.contains("://") && id.chars().all(|c| c.is_ascii_graphic())
}

/// A Radio Browser station id: a UUID.
pub fn is_station_uuid(text: &str) -> bool {
    uuid::Uuid::parse_str(text.trim()).is_ok()
}

/// `octoConnectCommand`'s body.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandRequest {
    pub target_device_id: String,
    pub command_id: String,
    pub action: ClientConnectAction,
}

/// `octoConnectAck`'s body.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AckRequest {
    pub command_id: String,
    /// The `fromDeviceId` the command came with, so two controllers that picked the same id
    /// never get each other's answers.
    #[serde(default)]
    pub from_device_id: Option<String>,
    /// How the command went; left out only on a progress answer.
    #[serde(default)]
    pub ok: Option<bool>,
    /// The move this answers is still starting on the device: it is not done yet, and nothing
    /// is relayed. It wins over `ok`.
    #[serde(default)]
    pub progress: bool,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

/// `octoConnectTransfer`'s body.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferRequest {
    #[serde(default)]
    pub from_device_id: Option<String>,
    pub to_device_id: String,
    #[serde(default = "yes")]
    pub play: bool,
}

/// What a transfer came to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub skipped_local_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_current_title: Option<String>,
    pub sleep_timer_dropped: bool,
    pub from_device_paused: bool,
}

impl TransferResult {
    pub fn refused(code: &str) -> Self {
        TransferResult {
            ok: false,
            error_code: Some(code.to_string()),
            message: None,
            skipped_local_count: 0,
            skipped_current_title: None,
            sleep_timer_dropped: false,
            from_device_paused: false,
        }
    }
}

/// What `octoConnectCommand` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandReply {
    pub accepted: bool,
    pub command_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}
