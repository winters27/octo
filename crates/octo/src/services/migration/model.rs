//! Canonical types for the Universal "Move to Octo" Migration Hub across all 10 source families.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::preflight::MusicFilesPreflight;
use crate::services::user_data::SmartPlaylistRules;

/// Supported migration source platforms across Servers, Streaming, and History/Files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceKind {
    Navidrome,
    Plex,
    Jellyfin,
    Emby,
    OpenSubsonic,
    YoutubeMusic,
    AppleMusic,
    Spotify,
    Tidal,
    Qobuz,
    LastFm,
    ListenBrainz,
    PlaylistFiles,
}

impl SourceKind {
    pub const ALL: &'static [SourceKind] = &[
        SourceKind::Navidrome,
        SourceKind::Plex,
        SourceKind::Jellyfin,
        SourceKind::Emby,
        SourceKind::OpenSubsonic,
        SourceKind::YoutubeMusic,
        SourceKind::AppleMusic,
        SourceKind::Spotify,
        SourceKind::Tidal,
        SourceKind::Qobuz,
        SourceKind::LastFm,
        SourceKind::ListenBrainz,
        SourceKind::PlaylistFiles,
    ];

    pub fn id(self) -> &'static str {
        match self {
            SourceKind::Navidrome => "navidrome",
            SourceKind::Plex => "plex",
            SourceKind::Jellyfin => "jellyfin",
            SourceKind::Emby => "emby",
            SourceKind::OpenSubsonic => "open-subsonic",
            SourceKind::YoutubeMusic => "youtube-music",
            SourceKind::AppleMusic => "apple-music",
            SourceKind::Spotify => "spotify",
            SourceKind::Tidal => "tidal",
            SourceKind::Qobuz => "qobuz",
            SourceKind::LastFm => "last-fm",
            SourceKind::ListenBrainz => "listen-brainz",
            SourceKind::PlaylistFiles => "playlist-files",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "navidrome" => Some(SourceKind::Navidrome),
            "plex" => Some(SourceKind::Plex),
            "jellyfin" => Some(SourceKind::Jellyfin),
            "emby" => Some(SourceKind::Emby),
            "open-subsonic" => Some(SourceKind::OpenSubsonic),
            "youtube-music" => Some(SourceKind::YoutubeMusic),
            "apple-music" => Some(SourceKind::AppleMusic),
            "spotify" => Some(SourceKind::Spotify),
            "tidal" => Some(SourceKind::Tidal),
            "qobuz" => Some(SourceKind::Qobuz),
            "last-fm" => Some(SourceKind::LastFm),
            "listen-brainz" => Some(SourceKind::ListenBrainz),
            "playlist-files" => Some(SourceKind::PlaylistFiles),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            SourceKind::Navidrome => "Navidrome",
            SourceKind::Plex => "Plex / Plexamp",
            SourceKind::Jellyfin => "Jellyfin",
            SourceKind::Emby => "Emby",
            SourceKind::OpenSubsonic => "OpenSubsonic",
            SourceKind::YoutubeMusic => "YouTube Music",
            SourceKind::AppleMusic => "Apple Music / iTunes",
            SourceKind::Spotify => "Spotify",
            SourceKind::Tidal => "TIDAL",
            SourceKind::Qobuz => "Qobuz",
            SourceKind::LastFm => "Last.fm",
            SourceKind::ListenBrainz => "ListenBrainz",
            SourceKind::PlaylistFiles => "Playlist Files",
        }
    }

    pub fn tunemymusic_id(self) -> Option<&'static str> {
        match self {
            SourceKind::Spotify => Some("spotify"),
            SourceKind::AppleMusic => Some("apple-music"),
            SourceKind::YoutubeMusic => Some("youtube-music"),
            SourceKind::Tidal => Some("tidal"),
            SourceKind::Qobuz => Some("qobuz"),
            _ => None,
        }
    }

    pub fn descriptor(self) -> SourceDescriptor {
        let (group, icon_id, brand_color, brand_accent, pills, input_modes) = match self {
            SourceKind::Navidrome => (
                "servers",
                "b-navidrome",
                "#0084FF",
                "#3B9EFF",
                vec!["Users", "Playlists", "Ratings & plays"],
                vec!["db"],
            ),
            SourceKind::Plex => (
                "servers",
                "b-mig-plex",
                "#E5A00D",
                "#F5B72F",
                vec!["Each person", "Playlists", "Ratings & plays"],
                vec!["api", "db"],
            ),
            SourceKind::Jellyfin => (
                "servers",
                "b-mig-jellyfin",
                "#00A4DC",
                "#38BDF8",
                vec!["Each person", "Playlists", "Favorites & plays"],
                vec!["api", "db"],
            ),
            SourceKind::Emby => (
                "servers",
                "b-mig-emby",
                "#52B54B",
                "#6AD063",
                vec!["Each person", "Playlists", "Favorites & plays"],
                vec!["api", "db"],
            ),
            SourceKind::OpenSubsonic => (
                "servers",
                "b-mig-opensubsonic",
                "#FFBA00",
                "#FFD147",
                vec!["Playlists", "Favorites", "Radios"],
                vec!["api"],
            ),
            SourceKind::YoutubeMusic => (
                "streaming",
                "b-svc-youtube-music",
                "#FF0000",
                "#FF4444",
                vec!["Playlist URL", "Takeout", "Zero-Wait Stream"],
                vec!["url", "file"],
            ),
            SourceKind::AppleMusic => (
                "streaming",
                "b-svc-apple-music",
                "#FA243C",
                "#FF4D63",
                vec!["Library.xml", "Ratings & plays", "TuneMyMusic"],
                vec!["file"],
            ),
            SourceKind::Spotify => (
                "streaming",
                "b-svc-spotify",
                "#1ED760",
                "#2EE66E",
                vec!["Privacy ZIP", "CSV / URL", "Zero-Wait Stream"],
                vec!["url", "file"],
            ),
            SourceKind::Tidal => (
                "streaming",
                "b-svc-tidal",
                "#111111",
                "#E2E8F0",
                vec!["TuneMyMusic CSV", "ISRC match", "Zero-Wait Stream"],
                vec!["file"],
            ),
            SourceKind::Qobuz => (
                "streaming",
                "b-svc-qobuz",
                "#111111",
                "#E2E8F0",
                vec!["TuneMyMusic CSV", "ISRC match", "Zero-Wait Stream"],
                vec!["file"],
            ),
            SourceKind::LastFm => (
                "history",
                "b-lastfm",
                "#D51007",
                "#F03A31",
                vec!["Play history", "Loved tracks", "Offline CSV / JSON"],
                vec!["file"],
            ),
            SourceKind::ListenBrainz => (
                "history",
                "b-listenbrainz",
                "#EB743B",
                "#F58F5B",
                vec!["Play history", "Loved tracks", "Keyless API"],
                vec!["api", "file"],
            ),
            SourceKind::PlaylistFiles => (
                "history",
                "b-mig-playlist-files",
                "#34D6CB",
                "#5DE4DB",
                vec!["M3U / M3U8", "PLS / XSPF", "CSV / TXT"],
                vec!["file"],
            ),
        };
        SourceDescriptor {
            kind: self,
            id: self.id().to_string(),
            name: self.display_name().to_string(),
            group: group.to_string(),
            icon_id: icon_id.to_string(),
            brand_color: brand_color.to_string(),
            brand_accent: brand_accent.to_string(),
            pills: pills.into_iter().map(str::to_string).collect(),
            input_modes: input_modes.into_iter().map(str::to_string).collect(),
            tunemymusic_url: self
                .tunemymusic_id()
                .map(|id| format!("https://www.tunemymusic.com/transfer/{id}-to-file")),
            is_server: group == "servers",
            supports_hybrid_streaming: group == "streaming" || self == SourceKind::PlaylistFiles,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceDescriptor {
    pub kind: SourceKind,
    pub id: String,
    pub name: String,
    pub group: String,
    pub icon_id: String,
    pub brand_color: String,
    pub brand_accent: String,
    pub pills: Vec<String>,
    pub input_modes: Vec<String>,
    pub tunemymusic_url: Option<String>,
    pub is_server: bool,
    pub supports_hybrid_streaming: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedSourcePath {
    pub kind: SourceKind,
    pub path: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcesCatalogResponse {
    pub sources: Vec<SourceDescriptor>,
    pub detected_paths: Vec<DetectedSourcePath>,
    pub own_server_mode: bool,
    pub library_song_count: usize,
    pub trickle_per_hour: i32,
    pub users: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceFilePayload {
    pub name: String,
    pub content_base64: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UniversalInspectRequest {
    pub source_kind: Option<SourceKind>,
    pub target_username: Option<String>,
    pub db_path: Option<String>,
    pub server_url: Option<String>,
    pub api_token: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub playlist_url: Option<String>,
    pub path_prefix_from: Option<String>,
    pub path_prefix_to: Option<String>,
    #[serde(default)]
    pub treat_high_ratings_as_loved: bool,
    #[serde(default)]
    pub files: Vec<SourceFilePayload>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionProbeRequest {
    pub source_kind: SourceKind,
    pub db_path: Option<String>,
    pub server_url: Option<String>,
    pub api_token: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionProbeResponse {
    pub ok: bool,
    pub summary: String,
    pub server_name: Option<String>,
    pub version: Option<String>,
    pub detected_users: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SourceTrack {
    pub local_idx: usize,
    pub source_id: Option<String>,
    pub file_path: Option<String>,
    pub isrc: Option<String>,
    pub mbz_recording_id: Option<String>,
    pub youtube_video_id: Option<String>,
    pub spotify_uri: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub duration_secs: Option<i32>,
    pub track_number: Option<i32>,
    pub year: Option<i32>,
    /// When the source added the song, in Unix milliseconds.
    pub added_ms: Option<i64>,
    /// The source's ids of the album and album artist the song sits under.
    pub album_source_id: Option<String>,
    pub artist_source_id: Option<String>,
}

/// An album or artist of the source, by its id there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceItem {
    pub source_id: String,
    pub kind: AnnotationKind,
    pub added_ms: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct SourcePlaylist {
    pub source_playlist_id: String,
    pub owner_username: Option<String>,
    pub name: String,
    pub comment: String,
    pub public: bool,
    pub smart_rules: Option<SmartPlaylistRules>,
    pub track_indices: Vec<usize>,
    /// The people who see a playlist whose owner the source doesn't tell.
    pub visible_to: Vec<String>,
    pub created_utc: Option<String>,
    pub changed_utc: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SourceAnnotation {
    pub username: Option<String>,
    /// The song's index in the bundle's tracks; 0 and unused for album and artist stars.
    pub track_idx: usize,
    pub starred: bool,
    pub starred_utc: Option<String>,
    pub rating: i32,
    pub play_count: i64,
    pub last_played_utc: Option<String>,
    pub kind: AnnotationKind,
    /// The source's id of what is marked; for a song, only when several songs share the mark.
    pub source_item_id: Option<String>,
}

/// What a source annotation marks: a song of the bundle, or an album or artist matched by name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AnnotationKind {
    #[default]
    Song,
    Album {
        title: String,
        album_artist: String,
        year: Option<i32>,
    },
    Artist {
        name: String,
    },
}

#[derive(Debug, Clone)]
pub struct SourcePlayEvent {
    pub username: Option<String>,
    pub track_idx: usize,
    pub played_utc: String,
}

#[derive(Debug, Clone)]
pub struct SourceBookmark {
    pub username: Option<String>,
    pub track_idx: usize,
    pub position_ms: i64,
    pub comment: String,
}

#[derive(Debug, Clone)]
pub struct SourceQueue {
    pub username: Option<String>,
    pub track_indices: Vec<usize>,
    pub current: Option<usize>,
    pub position_ms: i64,
}

#[derive(Debug, Clone)]
pub struct SourceRadio {
    pub name: String,
    pub stream_url: String,
    pub homepage_url: String,
}

#[derive(Debug, Clone)]
pub struct MigrationBundle {
    pub source_kind: SourceKind,
    pub source_label: String,
    pub source_roots: Vec<String>,
    pub source_users: Vec<String>,
    pub tracks: Vec<SourceTrack>,
    pub playlists: Vec<SourcePlaylist>,
    pub annotations: Vec<SourceAnnotation>,
    pub play_events: Vec<SourcePlayEvent>,
    pub items: Vec<SourceItem>,
    pub bookmarks: Vec<SourceBookmark>,
    pub queues: Vec<SourceQueue>,
    pub radios: Vec<SourceRadio>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MatchTier {
    ExactFile,
    ExactId,
    ExactMeta,
    FuzzyHigh,
    Ambiguous,
    Unmatched,
}

impl MatchTier {
    pub fn is_auto_matched(self) -> bool {
        matches!(
            self,
            MatchTier::ExactFile | MatchTier::ExactId | MatchTier::ExactMeta | MatchTier::FuzzyHigh
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchCandidate {
    pub song_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub suffix: String,
    pub duration_secs: i32,
    pub score: f32,
}

#[derive(Debug, Clone)]
pub struct TrackMatch {
    pub track_idx: usize,
    pub tier: MatchTier,
    pub matched_song_id: Option<String>,
    pub score: f32,
    pub candidates: Vec<MatchCandidate>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchSummary {
    pub total: usize,
    pub exact_file: usize,
    pub exact_id: usize,
    pub exact_meta: usize,
    pub fuzzy_high: usize,
    pub ambiguous: usize,
    pub unmatched: usize,
    pub matched_total: usize,
    pub match_pct: f32,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistPreviewRow {
    pub id: String,
    pub name: String,
    pub owner: Option<String>,
    pub track_count: usize,
    pub matched_count: usize,
    pub is_smart: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AmbiguousPreviewRow {
    pub track_idx: usize,
    pub imported_title: String,
    pub imported_artist: String,
    pub imported_duration: Option<i32>,
    pub candidates: Vec<MatchCandidate>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcePersonView {
    pub name: String,
    pub playlists: usize,
    pub favorites: usize,
    pub played: usize,
    /// The Octo account of the same name, when there is one.
    pub target_username: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UniversalInspectResponse {
    pub session_id: String,
    pub source_kind: SourceKind,
    pub source_label: String,
    pub onboarding_mode: String, // "server" | "streaming_zero_local" | "collector_diff"
    pub library_song_count: usize,
    pub match_summary: MatchSummary,
    pub playlists: Vec<PlaylistPreviewRow>,
    pub annotations_count: usize,
    pub play_events_count: usize,
    pub radios_count: usize,
    pub source_users: Vec<String>,
    /// What each person of the source holds, for choosing whose Octo account it goes to.
    pub people: Vec<SourcePersonView>,
    pub ambiguous_samples: Vec<AmbiguousPreviewRow>,
    pub warnings: Vec<String>,
    pub rollback_notes: Vec<String>,
    pub trickle_per_hour: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub music_files: Option<MusicFilesPreflight>,
}

/// One person of the source and the Octo account their things go to.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonMove {
    pub source_username: String,
    pub target_username: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UniversalRunRequest {
    pub session_id: String,
    pub target_username: Option<String>,
    /// Optional source server user filter when migrating from multi-user Plex/Jellyfin/Emby.
    #[serde(default)]
    pub source_username: Option<String>,
    /// Everyone to bring over in this run. When empty, only `source_username` is brought.
    #[serde(default)]
    pub people: Vec<PersonMove>,
    #[serde(default)]
    pub selected_playlist_ids: Option<Vec<String>>,
    #[serde(default = "default_true")]
    pub merge_playlists: bool,
    #[serde(default = "default_true")]
    pub keep_highest_play_count: bool,
    #[serde(default = "default_true")]
    pub keep_existing_ratings: bool,
    /// When true (default), unmatched tracks are saved as durable `external_track` rows and
    /// `pending_favorite` rows so playlists and favorites play immediately via YouTube!
    #[serde(default = "default_true")]
    pub hybrid_stream_unmatched: bool,
    /// When true, enqueues missing tracks into Octo's TrickleQueue for gradual background
    /// Soulseek / Mornye / Lidarr acquisition + in-place upgrade to local FLAC!
    #[serde(default)]
    pub acquire_missing: bool,
    /// Optional per-track manual match overrides from the Match Review UI (`trackIdx -> songId`).
    #[serde(default)]
    pub track_overrides: HashMap<usize, String>,
    #[serde(default)]
    pub switch_to_octo_mode: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationItemErrorView {
    pub phase: String,
    pub item_label: String,
    pub error_message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UniversalRunReport {
    pub job_id: String,
    pub source_kind: SourceKind,
    pub source_label: String,
    pub status: String, // "completed" | "completed_with_errors"
    pub pre_snapshot_taken: bool,
    pub target_username: String,
    pub owned_matched: usize,
    pub streaming_hybrid_tracks: usize,
    pub queued_to_acquire: usize,
    pub playlists_imported: usize,
    pub playlists_merged: usize,
    pub smart_playlists_imported: usize,
    pub annotations_imported: usize,
    pub pending_favorites_saved: usize,
    pub play_events_imported: usize,
    pub radios_imported: usize,
    pub bookmarks_imported: usize,
    pub play_queues_imported: usize,
    /// Songs and albums given the date the source added them.
    pub songs_dated: usize,
    pub albums_dated: usize,
    pub unmatched_count: usize,
    pub switched_to_octo_mode: bool,
    pub item_errors: Vec<MigrationItemErrorView>,
    pub notes: Vec<String>,
}
