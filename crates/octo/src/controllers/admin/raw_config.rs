//! The Raw config view and the config-sources table: `GET /api/admin/raw-config`, the old
//! `PUT /api/admin/raw-config`, and `GET /api/admin/config-sources`.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use octo_core::json::dom::Node;
use octo_core::settings::JsonObject;
use octo_core::settings::writer::{MISSING_VERSION, to_indented_json};
use serde_json::json;
use tracing::error;

use super::plumbing::{error_json, json_text};
use super::settings::{effective_document, render};
use super::settings_file::{is_secret_key, leaf, read_settings_file, same_value};
use crate::app::AppState;
use crate::http::error::json_ok;

/// `GET /api/admin/raw-config`: the *effective* configuration as a JSON document, with values
/// from the live settings (what the app actually sees). Anything persisted to settings.json
/// sits on top of env vars and appsettings.json defaults; that merged result is what goes out.
pub async fn get_raw_config(State(state): State<AppState>) -> Response {
    let document = effective_document(&state, true);
    // Content(json, "application/json"): no charset.
    json_text(StatusCode::OK, to_indented_json(&document), "application/json")
}

/// `PUT /api/admin/raw-config`: the old whole-file save, which wrote every value the
/// environment set into settings.json. It always answers 409, so a page loaded before this
/// version reloads and saves through `PUT /api/admin/settings-file`.
pub async fn put_raw_config() -> Response {
    error_json(
        StatusCode::CONFLICT,
        "Octo was updated since this page opened. Reload the page, then save again.",
    )
}

/// The keys `GET config-sources` lists, in the dashboard's order.
const CONFIG_SOURCE_KEYS: &[&str] = &[
    "Subsonic:Url",
    "Subsonic:StorageMode",
    "Subsonic:DownloadMode",
    "Subsonic:DownloadOnStar",
    "Subsonic:DownloadAlbumOnStar",
    "Subsonic:RecordRequestedBy",
    "Subsonic:StarDownloadsForRequester",
    "Subsonic:WaitForLosslessOnPlay",
    "Subsonic:LosslessWaitTimeoutSeconds",
    "Subsonic:DownloadOnPlay",
    "Subsonic:DownloadOnPlayAfterSeconds",
    "Subsonic:LidarrAlbumOnPlay",
    "Subsonic:DownloadSource",
    "Subsonic:YouTubeDownloadFormat",
    "Subsonic:AutoDetectDownloadPath",
    "Subsonic:LibraryPath",
    "Subsonic:FolderStructure",
    "Subsonic:FolderTemplate",
    "Subsonic:FolderTemplateSingles",
    "Subsonic:FolderTemplateCompilations",
    "Subsonic:UseLocalStaging",
    "Subsonic:ExplicitFilter",
    "Subsonic:OutsideMusic",
    "Subsonic:CacheDurationHours",
    "Subsonic:EnableExternalPlaylists",
    "Subsonic:WaitForSearchDurations",
    "Subsonic:SkipOwnedSongs",
    "Subsonic:PlaylistsDirectory",
    "Library:DownloadPath",
    "Server:PublicUrl",
    "Server:Mode",
    "Updates:Check",
    "Updates:Repo",
    "Soulseek:Enabled",
    "Soulseek:BaseUrl",
    "Soulseek:Username",
    "Soulseek:Password",
    "Soulseek:WebUrl",
    "Soulseek:CheckListenPort",
    "Soulseek:ShareLibrary",
    "Soulseek:SharedFolders",
    "Soulseek:SearchWaitSeconds",
    "Soulseek:UpgradeSearchWaitSeconds",
    "Soulseek:MinFileSizeBytes",
    "Soulseek:PreferredExtension",
    "Soulseek:DownloadTimeoutSeconds",
    "Soulseek:RejectedPeerTtlDays",
    "Soulseek:FingerprintSeconds",
    "Soulseek:FingerprintTimeoutSeconds",
    "Soulseek:AcoustIdTimeoutSeconds",
    "Soulseek:DetectTranscodes",
    "Soulseek:TranscodeCheckTimeoutSeconds",
    "Soulseek:OutageHoldHours",
    "Soulseek:ParallelDownloads",
    "Soulseek:AlbumFolders",
    "Genre:BackfillMaxConsecutiveFailures",
    "Genre:BackfillExtensions",
    "LibraryActions:Enabled",
    "LibraryActions:PlaylistsEnabled",
    "LibraryActions:RatingsEnabled",
    "LibraryActions:PlaylistPrefix",
    "LibraryActions:DryRun",
    "LibraryActions:QuarantineDirectory",
    "LibraryActions:QuarantineRetentionDays",
    "LibraryActions:PollIntervalSeconds",
    "LibraryActions:MaxActionsPerCycle",
    "LibraryActions:KeepReplacedOriginals",
    "LibraryActions:Actions",
    "LibraryActions:AllowedUsers",
    "LibraryActions:NoticePrefix",
    "LibraryActions:ReviewEnabled",
    "LibraryActions:ReviewPlaylistName",
    "LibraryActions:NoticeMaxTracks",
    "LibraryActions:RatingsScope",
    "LibraryActions:DuplicatesEnabled",
    "LibraryActions:DuplicatesPlaylistName",
    "LibraryActions:DuplicatesScanHours",
    "LibraryActions:UpgradePerWeek",
    "LibraryActions:UpgradeSource",
    "LibraryActions:ReviewSweepPerHour",
    "LibraryActions:ReviewSweepOctoDownloads",
    "LibraryActions:TagCheckPerHour",
    "Soulseek:SubmitConfirmedFingerprints",
    "Soulseek:AcoustIdUserApiKey",
    "Genre:Enabled",
    "Genre:MaxGenres",
    "Genre:OnEmpty",
    "Genre:Fallback",
    "Genre:UnknownLabel",
    "Genre:Mappings",
    "Genre:Blocklist",
    "Soulseek:VerifyDownloads",
    "Soulseek:SkipCoversAndInstrumentals",
    "Soulseek:AcoustIdApiKey",
    "Soulseek:MinMatchScore",
    "Soulseek:TagFromMusicBrainz",
    "Soulseek:NameFromMatch",
    "Lidarr:BaseUrl",
    "Lidarr:ApiKey",
    "Lidarr:RootFolderPath",
    "Lidarr:QualityProfileId",
    "Lidarr:MetadataProfileId",
    "Lidarr:CompletionMode",
    "Lidarr:ImportTimeoutSeconds",
    "Lidarr:KeepsAlbums",
    "Lidarr:WebhookSecret",
    "YouTube:ShimUrl",
    "LastFm:ApiKey",
    "LastFm:ApiSecret",
    "LastFm:ScrobbleExternalPlays",
    "LastFm:ScrobbleLibraryPlays",
    "LastFm:EnableRadio",
    "LastFm:RadioTrackCount",
    "LastFm:RadioCacheDurationHours",
    "LastFm:StarterPublishTimeoutSeconds",
    "LastFm:RadioLoudnessTargetLufs",
    "LastFm:EnablePersonalizedStations",
    "LastFm:EnableYourMix",
    "LastFm:EnableDiscoveryMix",
    "LastFm:ArtistStationCount",
    "LastFm:GenreStationCount",
    "LastFm:EnableDiscoveryStations",
    "LastFm:HistoryRetentionDays",
    "LastFm:DiscoveryPercent",
    "LastFm:RefreshIntervalHours",
    "LastFm:MinimumPlays",
    "LastFm:DiscoveryStations",
    "RadioSources:YouTubeMusic",
    "RadioSources:ListenBrainz",
    "RadioSources:SoundsAlike",
    "RadioSources:SonicUrl",
    "RadioSources:SonicPauseSeconds",
    "RadioSources:ListenBrainzAlgorithm",
    "RadioSources:ListenBrainzRadioMode",
    "RadioSources:LastFmWeight",
    "RadioSources:YouTubeMusicWeight",
    "RadioSources:ListenBrainzWeight",
    "RadioSources:SoundsAlikeWeight",
    "RadioSources:LearnFromListening",
    "Metadata:Language",
    "Metadata:AlbumFromTitle",
    "Metadata:UseCoverArtArchive",
    "Metadata:ReplaceVideoCovers",
    "Metadata:WriteCoverFile",
    "Metadata:EmbedFullSizeCovers",
    "Metadata:FetchLyrics",
    "Metadata:LyricsBesideDownloads",
    "Metadata:LyricsSources",
    "Metadata:PreferWordTimedLyrics",
    "Metadata:WriteLyricsBesideAllSongs",
    "Metadata:SaveLyricsTo",
    "Metadata:PreferOriginalAlbum",
    "Metadata:YearFromOriginalRelease",
    "Metadata:PreferredCountries",
    "Metadata:ReleaseDetailsLookup",
    "Metadata:ReplayGain",
    "Metadata:ReplayGainTimeoutSeconds",
    "Metadata:TagRehearsal",
    "GeneratedPlaylists:PopularNow",
    "GeneratedPlaylists:Charts",
    "GeneratedPlaylists:ChartCountry",
    "GeneratedPlaylists:Enabled",
    "GeneratedPlaylists:Genres",
    "GeneratedPlaylists:Decades",
    "GeneratedPlaylists:TrackCount",
    "GeneratedPlaylists:MaxPerArtist",
    "GeneratedPlaylists:CreateAt",
    "GeneratedPlaylists:RemoveBelow",
    "GeneratedPlaylists:MaxPlaylists",
    "GeneratedPlaylists:RefreshHours",
    "GeneratedPlaylists:NewShare",
    "GeneratedPlaylists:NewDays",
    "GeneratedPlaylists:NameFormat",
    "GeneratedPlaylists:CountryMixes",
    "GeneratedPlaylists:Countries",
    "GeneratedPlaylists:MaxCountryPlaylists",
    "GeneratedPlaylists:CountryLookupsPerRefresh",
    "GeneratedPlaylists:NewReleases",
    "GeneratedPlaylists:Rediscover",
    "GeneratedPlaylists:DeepCuts",
    "GeneratedPlaylists:NewReleaseWeeks",
    "GeneratedPlaylists:NewReleaseArtists",
    "GeneratedPlaylists:RediscoverMonths",
    "GeneratedPlaylists:LikedSongs",
    "GeneratedPlaylists:LikedSongsName",
    "GeneratedPlaylists:LikedSongsMax",
    "Notifications:NtfyUrl",
    "Notifications:NtfyToken",
    "Notifications:DiscordWebhookUrl",
    "Notifications:NotifyDownloadStarted",
    "Notifications:NotifyDownloadCompleted",
    "Notifications:NotifyLosslessFallback",
    "Notifications:NotifyDownloadFailed",
    "Notifications:NotifyAlbumCompleted",
    "ListenBrainz:Token",
    "ListenBrainz:Url",
    "ListenBrainz:SubmitExternalPlays",
    "ListenBrainz:SubmitLibraryPlays",
    "Imports:SongsPerHour",
    "Imports:RefreshHours",
    "Subsonic:StreamSizeWarmPerMinute",
    "Subsonic:CoverCacheMb",
    "Subsonic:SearchDurationWaitMs",
    "Subsonic:SearchLastFmWaitMs",
    "Subsonic:SearchLibraryOnlyUpTo",
    "Subsonic:SizeFlagClients",
    "GeneratedPlaylists:Years",
    "GeneratedPlaylists:MaxYearPlaylists",
    "GeneratedPlaylists:Artists",
    "GeneratedPlaylists:ArtistCount",
    "LibraryActions:ReviewSweepAutoReplace",
    "LibraryActions:ReviewSweepAutoReplacePerDay",
    "LibraryActions:KeepRatedCopies",
    "Subsonic:DownloadAlbumOnSongStar",
    "Metadata:AnimatedArt",
    "Subsonic:CoverBadge",
    "LibraryActions:YoutubeCheckPerHour",
    "LibraryActions:ReviewSweepAutoReplacePreview",
    "Notifications:NotifyMornyeCheck",
    "OwnLibrary:Enabled",
    "OwnLibrary:ScanThreads",
    "OwnLibrary:QuickScanMinutes",
    "OwnLibrary:Watch",
    "OwnLibrary:ProofRetrySeconds",
    "Gate:PlacementCheckMs",
    "Gate:GateProbeStartMs",
    "Gate:GateProbeCapMs",
    "Gate:PlayStreakMax",
    "Gate:ActionPatienceMs",
    "Gate:PromiseSaveMs",
    "Gate:JournalTickMs",
    "Gate:ConfigWatchdogMs",
    "Gate:PanicNoteWaitMs",
    "Backup:SnapshotEnabled",
    "Backup:SnapshotIntervalHours",
    "Backup:KeepSnapshots",
    "RadioSources:OpenMusicGraph",
    "RadioSources:OpenMusicGraphWeight",
    "RadioSources:OpenMusicGraphSchedule",
    "RadioSources:OpenMusicGraphQuietStart",
    "RadioSources:OpenMusicGraphQuietEnd",
    "RadioSources:OpenMusicGraphUrl",
    "Soulseek:PreferHigherResolution",
    "Metadata:OwnLanguageNames",
    "Subsonic:EnableDeepSearch",
];

/// What a set secret reads as on the config-sources page: always the same eight bullets, so the
/// page never tells how long a password or key is.
pub const CONFIG_SOURCES_MASK: &str = "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";

/// `GET /api/admin/config-sources`: every config key the app sees, with where its value comes
/// from. The rows are the listed keys, then every two-level key settings.json holds that the
/// list lacks. A value is read from the effective document (the raw value when the document
/// lacks the key); a list or an object reads as compact JSON, and a set credential as the mask,
/// so a screenshot of the page does not leak it. `Pinned` marks a file value equal to the
/// environment's, which keeps a later change to the environment from applying.
pub async fn get_config_sources(State(state): State<AppState>) -> Response {
    let (file, file_source, version) = match read_settings_file(&state) {
        Ok(read) => (read.object, read.source, read.version),
        Err(e) => {
            error!(
                "Failed to read {}: {e}",
                state.settings_writer.file_path().display()
            );
            (JsonObject::new(), "unreadable", MISSING_VERSION.to_string())
        }
    };
    let shown = render(
        &state.settings.current(),
        &file,
        &|key: &str| state.settings.raw(key),
        false,
    );
    let (defaults, defaults_tree) = state.settings.defaults();
    let default_document = render(
        defaults,
        &JsonObject::new(),
        &|key: &str| defaults_tree.get(key).map(str::to_string),
        false,
    );

    let mut keys: Vec<String> = CONFIG_SOURCE_KEYS.iter().map(|key| key.to_string()).collect();
    for (section, value) in &file {
        let Node::Object(values) = value else {
            continue;
        };
        for name in values.keys() {
            let key = format!("{section}:{name}");
            if !keys.iter().any(|listed| listed.eq_ignore_ascii_case(&key)) {
                keys.push(key);
            }
        }
    }

    let mut rows = Vec::with_capacity(keys.len());
    let mut pinned = Vec::new();
    for key in &keys {
        let secret = is_secret_key(key);
        let in_file = leaf(&file, key);
        let env = state.settings.env_value(key);
        let raw = state.settings.raw(key);
        let value = leaf(&shown, key)
            .cloned()
            .or_else(|| raw.clone().map(Node::String));
        let display = if secret {
            if is_set(value.as_ref()) || raw.as_deref().is_some_and(|raw| !raw.is_empty()) {
                CONFIG_SOURCES_MASK.to_string()
            } else {
                String::new()
            }
        } else {
            value.as_ref().map(display_value).unwrap_or_default()
        };
        let source = if in_file.is_some() {
            "file"
        } else if env.is_some() {
            "environment"
        } else {
            "default"
        };
        let same_as_env = match (in_file, &env) {
            (Some(file_value), Some(env_value)) => same_value(key, file_value, env_value),
            _ => false,
        };
        let default_value = leaf(&default_document, key).cloned().or_else(|| {
            defaults_tree
                .get(key)
                .map(|value| Node::String(value.to_string()))
        });
        let same_as_default = !secret
            && env.is_none()
            && match (in_file, &default_value) {
                (Some(file_value), Some(default_value)) => same_value(key, file_value, default_value),
                _ => false,
            };
        let is_pinned = in_file.is_some() && same_as_env;
        if is_pinned {
            pinned.push(key.clone());
        }
        rows.push(json!({
            "Key": key,
            "Value": display,
            "IsSecret": secret,
            "Source": source,
            "EnvSet": env.is_some(),
            "SameAsEnv": same_as_env,
            "SameAsDefault": same_as_default,
            "Pinned": is_pinned,
        }));
    }
    json_ok(&json!({
        "keys": rows,
        "configFile": state.settings_writer.file_path().display().to_string(),
        "fileSource": file_source,
        "pinned": pinned,
        "version": version,
    }))
}

/// A value as one line of text: a string as it is, a list or an object as compact JSON.
fn display_value(value: &Node) -> String {
    match value {
        Node::Null => String::new(),
        Node::Bool(on) => on.to_string(),
        Node::Number(text) | Node::String(text) => text.clone(),
        Node::Array(_) | Node::Object(_) => value.to_json_string(false),
    }
}

/// Whether a credential's shown value says it is set: the placeholder, or a map with entries.
fn is_set(value: Option<&Node>) -> bool {
    match value {
        Some(Node::String(text)) => !text.is_empty(),
        Some(Node::Object(values)) => !values.is_empty(),
        Some(Node::Array(items)) => !items.is_empty(),
        _ => false,
    }
}
