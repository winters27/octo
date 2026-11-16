//! The state shapes of the 2026.11.15 release, as an older build reads and writes what this build
//! writes: the holds, the saved Lidarr gates and the library mappings, with every type they reach.

#![allow(dead_code)]

use chrono::{DateTime, Utc};
use octo_core::json::datetime;
use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};

use crate::services::local::local_library_service::full_path_or_self;
use crate::services::state_file;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AcquisitionOrigin {
    Heart,
    AlbumHeart,
    Play,
    Import,
    Request,
    Replacement,
    SongFinderPick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WaitingFor {
    MusicBrainz,
    LidarrIndexers,
    AcoustId,
    AcoustIdOff,
    Deezer,
    Shim,
    NotYetProven,
    SoundUnread,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all_fields = "PascalCase")]
pub enum HeardSource {
    Copy {
        key: String,
        #[serde(
            default,
            with = "octo_core::json::datetime::utc_option",
            skip_serializing_if = "Option::is_none"
        )]
        ready_at: Option<DateTime<Utc>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_file: Option<String>,
    },
    Video {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        content_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        itag: Option<u32>,
    },
    Library {
        path: String,
    },
    Acquired {
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct HeardRecord {
    #[serde(with = "octo_core::json::datetime::utc")]
    pub heard_at: DateTime<Utc>,
    pub source: HeardSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AlbumContext {
    pub user: String,
    pub client: Option<String>,
    pub catalog_album_id: String,
    pub album: Option<String>,
    pub disc: Option<i32>,
    pub track: Option<i32>,
    pub total: Option<i32>,
    pub isrc: Option<String>,
    pub explicit: Option<i32>,
    #[serde(with = "octo_core::json::datetime::utc")]
    pub listed_at: DateTime<Utc>,
    #[serde(
        with = "octo_core::json::datetime::utc_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub played_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct HeardRecording {
    pub ids: Vec<String>,
    pub duplicates: Vec<String>,
    pub isrcs: Vec<String>,
    pub title: String,
    pub artist: String,
    pub artist_ids: Vec<String>,
    pub from_unclear: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tag_isrcs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct StandIn {
    pub video_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_id: Option<String>,
    pub is_reference: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipReading {
    ThisSong,
    AnotherSongOrTake,
    Unclear,
    NoClip,
    Busy(WaitingFor),
    Unprinted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all_fields = "PascalCase")]
pub enum HeardReading {
    NotHeard,
    Busy,
    AnotherSong,
    RStays {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
    },
    RBecame {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
    },
    OnlyHeardOrMaster,
    Clip(ClipReading),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct HeartGate {
    pub user: String,
    pub origin: AcquisitionOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r: Option<HeardRecording>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heard: Option<HeardRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heard_seconds: Option<i32>,
    pub reading: HeardReading,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stand_in: Option<StandIn>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize_repr, Deserialize_repr)]
#[repr(i32)]
pub enum HeldKind {
    #[default]
    Track = 0,
    Album = 1,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Holder {
    pub user: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heard: Option<HeardRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<AlbumContext>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub whole_heard_print: Option<Vec<u32>>,
    #[serde(skip_serializing_if = "ShimTries::is_clear")]
    pub shim_tries: ShimTries,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<HoldRoute>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HoldRoute {
    Song,
    Album,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ShimTries {
    pub busy_rounds: u32,
    pub gone_once: bool,
}

impl ShimTries {
    pub fn is_clear(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct HeldAlbumTrack {
    pub album_key: String,
    pub song_ids: Vec<String>,
    pub artist: String,
    pub title: String,
    pub duration_seconds: Option<i32>,
    pub r: HeardRecording,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct HeldLidarrFile {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivered: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct HeldAcquisition {
    pub kind: HeldKind,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub provider: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub external_id: String,
    pub requested_by: Option<String>,
    #[serde(with = "datetime::utc")]
    pub held_since_utc: DateTime<Utc>,
    pub origin: Option<AcquisitionOrigin>,
    pub waiting_for: Option<WaitingFor>,
    pub holders: Vec<Holder>,
    pub keep_requested: Vec<String>,
    pub clip_print: Option<Vec<u32>>,
    pub held_files: Vec<String>,
    pub lidarr_files: Vec<HeldLidarrFile>,
    pub album_track: Option<HeldAlbumTrack>,
    pub line: Option<String>,
}

impl Default for HeldAcquisition {
    fn default() -> Self {
        HeldAcquisition {
            kind: HeldKind::Track,
            provider: String::new(),
            external_id: String::new(),
            requested_by: None,
            held_since_utc: datetime::min_value(),
            origin: None,
            waiting_for: None,
            holders: Vec::new(),
            keep_requested: Vec::new(),
            clip_print: None,
            held_files: Vec::new(),
            lidarr_files: Vec::new(),
            album_track: None,
            line: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SongGate {
    pub song: String,
    pub title: String,
    pub artist: String,
    pub gate: HeartGate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum LayoutKind {
    #[default]
    Album,
    Single,
    Compilation,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TagSnapshot {
    pub title: String,
    pub album: String,
    pub artist: String,
    pub album_artist: String,
    pub track: Option<i32>,
    pub disc: Option<i32>,
    pub disc_count: Option<i32>,
    pub year: Option<i32>,
    pub release_type: String,
    pub compilation: bool,
    pub release_group: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LayoutValues {
    pub artist: String,
    pub track_artist: String,
    pub album_artist: Option<String>,
    pub album: String,
    pub title: String,
    pub track: Option<i32>,
    pub disc: Option<i32>,
    pub disc_count: Option<i32>,
    pub multi_disc: bool,
    pub year: Option<i32>,
    pub album_type: Option<String>,
    pub kind: LayoutKind,
    pub release_group: Option<String>,
    pub tags: Option<TagSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct LocalSongMapping {
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub external_provider: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub external_id: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub local_path: String,
    pub local_subsonic_id: Option<String>,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub title: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub artist: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub album: String,
    #[serde(with = "datetime::utc")]
    pub downloaded_at: DateTime<Utc>,
    pub source_peer: Option<String>,
    pub source_file: Option<String>,
    pub music_brainz_recording_id: Option<String>,
    pub transcoded_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof_mark: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heart: Option<KeptHeart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<LayoutValues>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct KeptHeart {
    pub users: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording: Option<HeardRecording>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heard: Option<HeardRecord>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub as_heard: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub print: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seconds: Option<i32>,
}

impl LocalSongMapping {
    pub fn version(&self) -> Option<String> {
        if let Some(heard) = self
            .heart
            .as_ref()
            .filter(|heart| heart.as_heard)
            .and_then(|heart| heart.heard.as_ref())
        {
            return Some(heard_identity(&heard.source));
        }
        self.music_brainz_recording_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| format!("recording:{}", id.to_ascii_lowercase()))
    }

    pub fn key(&self) -> String {
        let plain = format!("{}:{}", self.external_provider, self.external_id);
        match self.version() {
            Some(version) => format!("{plain}#{version}"),
            None => plain,
        }
    }
}

pub fn heard_identity(source: &HeardSource) -> String {
    match source {
        HeardSource::Video { id, .. } => format!("video:{id}"),
        HeardSource::Copy { key, ready_at, .. } => {
            format!("copy:{key}@{}", ready_at.map_or(0, |at| at.timestamp_millis()))
        }
        HeardSource::Library { path } | HeardSource::Acquired { path } => {
            format!("file:{}", full_path_or_self(path))
        }
    }
}

impl Default for LocalSongMapping {
    fn default() -> Self {
        LocalSongMapping {
            external_provider: String::new(),
            external_id: String::new(),
            local_path: String::new(),
            local_subsonic_id: None,
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            downloaded_at: datetime::min_value(),
            source_peer: None,
            source_file: None,
            music_brainz_recording_id: None,
            transcoded_from: None,
            proof_mark: None,
            heart: None,
            layout: None,
        }
    }
}
