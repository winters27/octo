//! Navidrome mode. Between two reads of Navidrome's scan state this walks its song, missing and
//! album lists, compares every song with Octo's row (the parity report), tests the album rules,
//! and adopts Navidrome's ids, dates and aliases once a whole pass of Octo's has seen the files
//! Navidrome's last scan saw.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "Navidrome HTTP walk step channel; holds no gate lock"
)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use octo_library::ids::{self, PidInput, go_lower};
use octo_library::read::{DeriveInput, Deriver, RawRead};
use octo_library::rules::{
    LibraryRules, NavidromeSettings, NavidromeVersion, PurgeMissing, RULE_TABLES, RecentlyAddedBy, RuleTable,
    TableFit, newest_table, table_for,
};
use octo_library::{LibPath, SongFacts};
use octo_store::{Store, StoreError, WriteCtx, WriteOptions};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, Semaphore, mpsc};
use tracing::info;

use super::adoption::{self, AdoptError, AdoptInput, NdAlbum, NdSong, NewMissing};
use super::album_rule::{self, Challenger, Decision, RuleInputs};
use super::clock::Clock;
use super::error::LibraryError;
use super::facts_sql::{SONG_FACT_COLUMNS, song_facts_from_row};
use super::kinds::{CreatedSource, ReportKind};
use super::meta::{self, LastWholePass, LibraryRow};
use super::reports::{
    self, AdoptionReport, AliasSkippedReport, Credit, Found, OctoSong, ParityReport, ParityTally, WalkFacts,
    parse_time_ms,
};
use super::state::{Adoption, LibraryStateCell, ScanNotice, ScanNoticeCell};
use crate::services::family::navidrome_admin::{AdminError, NavidromeAdmin};
use crate::services::library::NavidromePlaylistApi;
use crate::services::library::navidrome_song_walk::{
    self, FailureKind, NativeList, PageFailure, RawPage, SongSort, WalkStep,
};
use crate::services::subsonic::WalkMemory;

/// Pages a walk queues at most: the one being compared and the one after it.
pub const QUEUED_PAGES: usize = 2;

const LIBRARY_REFUSED: &str = "the library refused the write";

const WALK_STOPPED: &str = "the walk stopped";

pub const NEWER_LINE: &str = "Navidrome is newer than Octo's library rules: update Octo before moving";
pub const OLDER_LINE: &str =
    "Navidrome is older than Octo's library rules: update Navidrome, let it finish a scan, then move";
pub const UNKNOWN_LINE: &str = "Navidrome did not say its version: Octo uses its newest library rules";

/// The `meta` key of one library's sync bookkeeping ([`SyncMeta`]).
pub fn sync_key(lib: i64) -> String {
    format!("navidrome_sync:{lib}")
}

/// What a library's readers follow, as the last sync stored it.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredReaders {
    pub settings: NavidromeSettings,
    pub rules: LibraryRules,
    pub version: Option<NavidromeVersion>,
}

/// The settings, rules and version the last sync stored; with nothing stored, the defaults of
/// the table Navidrome's stored version picks (the newest when none is stored).
pub fn stored_readers(conn: &Connection, lib: i64) -> Result<StoredReaders, LibraryError> {
    let report: Option<VersionReport> = meta::get_json(conn, meta::keys::NAVIDROME_VERSION)?;
    let text = report.as_ref().and_then(|report| report.navidrome.as_deref());
    let (_, table) = VersionReport::for_version(text);
    let settings =
        meta::get_json(conn, meta::keys::NAVIDROME_SETTINGS)?.unwrap_or_else(|| defaults_for(table));
    let rules =
        meta::get_json(conn, &meta::keys::rules(lib))?.unwrap_or_else(|| LibraryRules::defaults(table));
    Ok(StoredReaders {
        settings,
        rules,
        version: text.and_then(NavidromeVersion::parse),
    })
}

/// Why Navidrome gave no usable answer.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SourceError {
    #[error("there is no Navidrome admin sign-in")]
    NoIdentity,
    /// An error status under 500, or a Subsonic `failed` answer.
    #[error("Navidrome refused: {status} {line}")]
    Refused { status: u16, line: String },
    /// No answer, a server error, or an answer Navidrome never sends.
    #[error("Navidrome did not answer: {0}")]
    Down(String),
}

/// What Navidrome mode reads from Navidrome.
#[async_trait]
pub trait NavidromeSource: Send + Sync + 'static {
    /// The whole `getScanStatus` answer.
    async fn scan_status(&self) -> Result<Value, SourceError>;
    /// `/api/library`.
    async fn libraries(&self) -> Result<Value, SourceError>;
    /// `/api/config/config`.
    async fn config(&self) -> Result<Value, SourceError>;
    async fn page(
        &self,
        list: NativeList,
        start: usize,
        end: usize,
        sort: SongSort,
    ) -> Result<RawPage<Value>, PageFailure>;
    /// The memory the walk keeps its sort in, and this list's key in it.
    fn walk_memory(&self, list: NativeList) -> (WalkMemory, String);
}

/// Navidrome as Octo's admin sign-in reads it.
pub struct LiveNavidrome {
    admin: NavidromeAdmin,
    api: Arc<NavidromePlaylistApi>,
}

impl LiveNavidrome {
    pub fn new(admin: NavidromeAdmin, api: Arc<NavidromePlaylistApi>) -> LiveNavidrome {
        LiveNavidrome { admin, api }
    }
}

/// The first non-empty line of an answer, at most 200 characters.
fn first_line(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

fn from_admin(error: AdminError) -> SourceError {
    match error {
        AdminError::NoServer | AdminError::NoIdentity => SourceError::NoIdentity,
        AdminError::Status { status, body } if status >= 500 => SourceError::Down(format!(
            "Navidrome answered with an error ({status}): {}",
            first_line(&body)
        )),
        AdminError::Status { status, body } => SourceError::Refused {
            status,
            line: first_line(&body),
        },
        AdminError::Http(message) => SourceError::Down(message),
    }
}

#[async_trait]
impl NavidromeSource for LiveNavidrome {
    async fn scan_status(&self) -> Result<Value, SourceError> {
        self.admin.scan_status().await.map_err(from_admin)
    }

    async fn libraries(&self) -> Result<Value, SourceError> {
        self.admin.get("/api/library").await.map_err(from_admin)
    }

    async fn config(&self) -> Result<Value, SourceError> {
        self.admin.server_config().await.map_err(from_admin)
    }

    async fn page(
        &self,
        list: NativeList,
        start: usize,
        end: usize,
        sort: SongSort,
    ) -> Result<RawPage<Value>, PageFailure> {
        self.api.native_page(list, start, end, sort).await
    }

    fn walk_memory(&self, list: NativeList) -> (WalkMemory, String) {
        self.api.walk_memory_for(list)
    }
}

/// Navidrome's scan state as `getScanStatus` gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanMark {
    pub scanning: bool,
    /// `lastScan` as Navidrome wrote it; none before its first scan.
    pub last_scan: Option<String>,
    /// How long the last scan ran, in nanoseconds (0 when Navidrome does not say).
    pub elapsed_ns: i64,
    pub server_version: Option<String>,
}

impl ScanMark {
    /// When the last scan began, by Navidrome's clock.
    pub fn scan_start_ms(&self) -> Option<i64> {
        let end = parse_time_ms(self.last_scan.as_deref()?)?;
        Some(end - self.elapsed_ns / 1_000_000)
    }
}

/// Reads a `getScanStatus` answer. Anything that does not say whether Navidrome is scanning is
/// `Down`: the walk never concludes from an answer it could not read.
pub fn read_scan_mark(answer: &Value) -> Result<ScanMark, SourceError> {
    let response = &answer["subsonic-response"];
    match response["status"].as_str() {
        Some("ok") => {}
        Some(_) => {
            return Err(SourceError::Refused {
                status: 200,
                line: first_line(response["error"]["message"].as_str().unwrap_or("")),
            });
        }
        None => {
            return Err(SourceError::Down(
                "the scan status is not a Subsonic answer".to_owned(),
            ));
        }
    }
    let status = &response["scanStatus"];
    let Some(scanning) = status["scanning"].as_bool() else {
        return Err(SourceError::Down(
            "the scan status does not say whether Navidrome is scanning".to_owned(),
        ));
    };
    let last_scan = match &status["lastScan"] {
        Value::Null => None,
        Value::String(text) if text.is_empty() || text.starts_with("0001-01-01") => None,
        Value::String(text) if parse_time_ms(text).is_some() => Some(text.clone()),
        other => {
            return Err(SourceError::Down(format!(
                "the scan status has a lastScan of {other}"
            )));
        }
    };
    Ok(ScanMark {
        scanning,
        last_scan,
        elapsed_ns: status["elapsedTime"].as_i64().unwrap_or(0).max(0),
        server_version: response["serverVersion"].as_str().map(str::to_owned),
    })
}

/// Each setting `NavidromeSettings` holds, by field name, with its path in Navidrome's config;
/// a dotted path reads a nested key, every key matched without regard to case.
pub const SETTING_PATHS: [(&str, &str); 18] = [
    ("pid_album", "PID.Album"),
    ("pid_track", "PID.Track"),
    ("artist_joiner", "Scanner.ArtistJoiner"),
    ("artist_split_exceptions", "Scanner.ArtistSplitExceptions"),
    ("tags", "Tags"),
    ("genre_separators", "Scanner.GenreSeparators"),
    ("ignored_articles", "IgnoredArticles"),
    ("prefer_sort_tags", "PreferSortTags"),
    ("recently_added_by", "RecentlyAddedByModTime"),
    ("follow_symlinks", "Scanner.FollowSymlinks"),
    ("ignore_dot_folders", "Scanner.IgnoreDotFolders"),
    ("respect_no_media", "Scanner.RespectNoMedia"),
    ("append_album_version", "Subsonic.AppendAlbumVersion"),
    ("append_subtitle", "Subsonic.AppendSubtitle"),
    ("enable_media_file_cover_art", "EnableMediaFileCoverArt"),
    ("index_groups", "IndexGroups"),
    ("purge_missing", "Scanner.PurgeMissing"),
    ("group_album_releases", "Scanner.GroupAlbumReleases"),
];

/// Navidrome's defaults with the rule table's id rules.
fn defaults_for(table: &RuleTable) -> NavidromeSettings {
    NavidromeSettings {
        pid_album: table.album.to_owned(),
        pid_track: table.track.to_owned(),
        ..NavidromeSettings::default()
    }
}

fn find<'a>(config: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(config, |node, key| {
        node.as_object()?
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value)
    })
}

fn set_text(target: &mut String, value: &Value, empty_allowed: bool) -> bool {
    match value.as_str() {
        Some(text) if empty_allowed || !text.trim().is_empty() => {
            *target = text.to_owned();
            true
        }
        _ => false,
    }
}

fn set_flag(target: &mut bool, value: &Value) -> bool {
    match value.as_bool() {
        Some(flag) => {
            *target = flag;
            true
        }
        None => false,
    }
}

/// Takes one setting from its config value; false when the value has another shape.
fn take_setting(settings: &mut NavidromeSettings, field: &str, value: &Value) -> bool {
    match field {
        "pid_album" => set_text(&mut settings.pid_album, value, false),
        "pid_track" => set_text(&mut settings.pid_track, value, false),
        "artist_joiner" => set_text(&mut settings.artist_joiner, value, true),
        "artist_split_exceptions" => match value.as_array() {
            Some(list) if list.iter().all(Value::is_string) => {
                settings.artist_split_exceptions =
                    list.iter().filter_map(Value::as_str).map(str::to_owned).collect();
                true
            }
            _ => false,
        },
        "tags" if value.is_object() => {
            settings.tags = value.clone();
            true
        }
        "genre_separators" => set_text(&mut settings.genre_separators, value, true),
        "ignored_articles" => set_text(&mut settings.ignored_articles, value, true),
        "prefer_sort_tags" => set_flag(&mut settings.prefer_sort_tags, value),
        "recently_added_by" => match value.as_bool() {
            Some(by_mod_time) => {
                settings.recently_added_by = if by_mod_time {
                    RecentlyAddedBy::ModTime
                } else {
                    RecentlyAddedBy::Scan
                };
                true
            }
            None => false,
        },
        "follow_symlinks" => set_flag(&mut settings.follow_symlinks, value),
        "ignore_dot_folders" => set_flag(&mut settings.ignore_dot_folders, value),
        "respect_no_media" => set_flag(&mut settings.respect_no_media, value),
        "append_album_version" => set_flag(&mut settings.append_album_version, value),
        "append_subtitle" => set_flag(&mut settings.append_subtitle, value),
        "enable_media_file_cover_art" => set_flag(&mut settings.enable_media_file_cover_art, value),
        "index_groups" => set_text(&mut settings.index_groups, value, true),
        "purge_missing" => {
            let purge = match value.as_str().map(str::to_ascii_lowercase).as_deref() {
                Some("never") => PurgeMissing::Never,
                Some("always") => PurgeMissing::Always,
                Some("full") => PurgeMissing::Full,
                _ => return false,
            };
            settings.purge_missing = purge;
            true
        }
        "group_album_releases" => set_flag(&mut settings.group_album_releases, value),
        _ => false,
    }
}

/// The settings from a `/api/config/config` answer. A setting that is absent or has another
/// shape keeps its default (the rule table's for the id rules) and is listed `assumed_default`.
pub fn settings_from_config(answer: &Value, table: &RuleTable) -> NavidromeSettings {
    let config = answer
        .get("config")
        .filter(|config| config.is_object())
        .unwrap_or(answer);
    let mut settings = defaults_for(table);
    for (field, path) in SETTING_PATHS {
        let taken = find(config, path).is_some_and(|value| take_setting(&mut settings, field, value));
        if !taken {
            settings.assumed_default.insert(field.to_owned());
        }
    }
    settings
}

/// How this walk's settings were had.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SettingsRead {
    Read,
    /// Navidrome refused and nothing read before was stored: every setting is its default.
    Refused,
    /// Navidrome refused; the settings read before are kept, marked stale.
    Kept,
}

/// The settings when Navidrome refuses its config: the stored ones when a read stored them,
/// marked stale since the first refusal, else every default.
pub fn settings_when_refused(
    stored: Option<NavidromeSettings>,
    table: &RuleTable,
    now_ms: i64,
) -> (NavidromeSettings, SettingsRead) {
    if let Some(mut kept) = stored
        && kept.assumed_default.len() < SETTING_PATHS.len()
    {
        kept.stale_since_ms.get_or_insert(now_ms);
        return (kept, SettingsRead::Kept);
    }
    let mut settings = defaults_for(table);
    settings.assumed_default = SETTING_PATHS
        .iter()
        .map(|(field, _)| (*field).to_owned())
        .collect();
    (settings, SettingsRead::Refused)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingsReport {
    pub read: SettingsRead,
    pub settings: NavidromeSettings,
}

/// How Navidrome's version fits Octo's rule tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VersionFit {
    Ported,
    Newer,
    Older,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionReport {
    /// The version text Navidrome gave.
    pub navidrome: Option<String>,
    /// The version of the rule table the library follows.
    pub rules: String,
    /// The oldest version whose rules are ported.
    pub floor: String,
    pub fit: VersionFit,
    pub line: Option<String>,
    /// Track ids by path only, no album or artist work.
    pub path_only: bool,
    /// Whether Navidrome's database may be imported.
    pub import_allowed: bool,
}

impl VersionReport {
    /// The report and rule table for a version text: the nearest ported table at or below it,
    /// the newest for a newer or unknown version, the oldest (by path only) below the floor.
    pub fn for_version(text: Option<&str>) -> (VersionReport, &'static RuleTable) {
        let floor = &RULE_TABLES[0];
        let (fit, table, line) = match text.and_then(NavidromeVersion::parse) {
            None => (VersionFit::Unknown, newest_table(), Some(UNKNOWN_LINE)),
            Some(version) => match table_for(Some(version)) {
                TableFit::Ported(table) => (VersionFit::Ported, table, None),
                TableFit::NewerThanPort(table) => (VersionFit::Newer, table, Some(NEWER_LINE)),
                TableFit::OlderThanFloor => (VersionFit::Older, floor, Some(OLDER_LINE)),
            },
        };
        let report = VersionReport {
            navidrome: text.map(str::to_owned),
            rules: table.version.to_string(),
            floor: floor.version.to_string(),
            fit,
            line: line.map(str::to_owned),
            path_only: fit == VersionFit::Older,
            import_allowed: fit == VersionFit::Ported,
        };
        (report, table)
    }
}

/// When Navidrome last rescanned under the settings it has now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum RescanBar {
    /// The settings changed when `lastScan` was this; no scan since.
    Pending { since_scan: String },
    /// Rows Navidrome updated from this time on (its clock) were scanned under them.
    At { start_ms: i64 },
}

/// One library's sync bookkeeping, in `meta` under [`sync_key`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncMeta {
    /// Walks that adopted; the number of the last.
    pub walks: i64,
    pub adoptions: i64,
    /// The highest album key when adoption first ran.
    pub album_mark: Option<i64>,
    /// The `lastScan` the pass mark belongs to.
    pub scan_seen: Option<String>,
    /// The pass counter when `scan_seen` was first read: a pass numbered above it began after
    /// Navidrome's scan ended.
    pub pass_mark: i64,
    pub last_adopted_scan: Option<String>,
    /// Navidrome's settings and rule table as text, to see them change.
    pub navidrome_key: Option<String>,
    pub rescan: Option<RescanBar>,
    pub challenger: Option<Challenger>,
}

/// Navidrome's settings and rule table as one text, stale marks and assumed names left out.
fn navidrome_key(settings: &NavidromeSettings, rules_version: &str) -> String {
    let mut plain = settings.clone();
    plain.stale_since_ms = None;
    plain.assumed_default.clear();
    let value = serde_json::to_value(&plain).unwrap_or(Value::Null);
    format!("{rules_version}:{}", reports::canonical(&value))
}

/// Which of Navidrome's rows were scanned under its current settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rescanned {
    All,
    NotYet,
    Since(i64),
}

impl Rescanned {
    fn of(bar: Option<&RescanBar>) -> Rescanned {
        match bar {
            None => Rescanned::All,
            Some(RescanBar::Pending { .. }) => Rescanned::NotYet,
            Some(RescanBar::At { start_ms }) => Rescanned::Since(*start_ms),
        }
    }

    fn row(self, updated_ms: i64) -> bool {
        match self {
            Rescanned::All => true,
            Rescanned::NotYet => false,
            Rescanned::Since(start_ms) => updated_ms >= start_ms,
        }
    }
}

/// A path's bytes as Navidrome's JSON shows them: Go's encoder writes U+FFFD for each byte that
/// is not part of a valid UTF-8 sequence.
pub fn go_lossy(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                text.push_str(valid);
                return text;
            }
            Err(error) => {
                let (valid, after) = rest.split_at(error.valid_up_to());
                text.push_str(std::str::from_utf8(valid).unwrap_or_default());
                text.push(char::REPLACEMENT_CHARACTER);
                rest = &after[1..];
            }
        }
    }
}

/// A Navidrome path relative to its library: an absolute path (Navidrome before 0.55) loses the
/// library's folder; a path outside it, or one with no library folder known, stays absolute.
pub fn library_relative<'a>(path: &'a str, library_path: &str) -> &'a str {
    if !path.starts_with('/') {
        return path;
    }
    let root = library_path.trim_end_matches('/');
    if root.is_empty() {
        return path;
    }
    path.strip_prefix(root)
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(path)
}

/// The row of library `id` in an `/api/library` answer: a list, or one library alone.
fn find_library(answer: &Value, id: i64) -> Option<&Value> {
    let matches = |row: &&Value| match &row["id"] {
        Value::Number(number) => number.as_i64() == Some(id),
        Value::String(text) => text.trim().parse::<i64>().ok() == Some(id),
        _ => false,
    };
    match answer {
        Value::Array(rows) => rows.iter().find(matches),
        Value::Object(_) => Some(answer).filter(matches),
        _ => None,
    }
}

/// What Octo inserts for a song Navidrome lists that Octo has no row for: Navidrome's fields,
/// and a track id computed from them under the library's rules.
fn facts_from_row(
    row: &Value,
    navidrome_path: &LibPath,
    navidrome_library_id: i64,
    rules: &LibraryRules,
) -> NewMissing {
    let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("").to_owned();
    let number = |key: &str| row.get(key).and_then(Value::as_i64).unwrap_or(0);
    let real = |key: &str| row.get(key).and_then(Value::as_f64);
    let flag = |key: &str| row.get(key).and_then(Value::as_bool).unwrap_or(false);
    let tags: BTreeMap<String, Vec<String>> = row
        .get("tags")
        .and_then(Value::as_object)
        .map(|tags| {
            tags.iter()
                .map(|(name, values)| {
                    let values = values
                        .as_array()
                        .map(|list| list.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                        .unwrap_or_default();
                    (name.clone(), values)
                })
                .collect()
        })
        .unwrap_or_default();
    let genres = row
        .get("genres")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|genre| genre.get("name").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut facts = SongFacts {
        title: text("title"),
        album: text("album"),
        artist: text("artist"),
        artist_id: text("artistId"),
        album_artist: text("albumArtist"),
        album_artist_id: text("albumArtistId"),
        has_cover_art: flag("hasCoverArt"),
        track_number: number("trackNumber"),
        disc_number: number("discNumber"),
        disc_subtitle: text("discSubtitle"),
        year: number("year"),
        date: text("date"),
        original_year: number("originalYear"),
        original_date: text("originalDate"),
        release_year: number("releaseYear"),
        release_date: text("releaseDate"),
        suffix: text("suffix"),
        duration: real("duration").unwrap_or(0.0) as f32,
        bit_rate: number("bitRate"),
        sample_rate: number("sampleRate"),
        bit_depth: row.get("bitDepth").and_then(Value::as_i64),
        channels: number("channels"),
        codec: text("codec"),
        genre: text("genre"),
        sort_title: text("sortTitle"),
        sort_album_name: text("sortAlbumName"),
        sort_artist_name: text("sortArtistName"),
        sort_album_artist_name: text("sortAlbumArtistName"),
        order_title: text("orderTitle"),
        order_album_name: text("orderAlbumName"),
        order_artist_name: text("orderArtistName"),
        order_album_artist_name: text("orderAlbumArtistName"),
        compilation: flag("compilation"),
        comment: text("comment"),
        lyrics: text("lyrics"),
        bpm: row.get("bpm").and_then(Value::as_i64),
        explicit_status: text("explicitStatus"),
        catalog_num: text("catalogNum"),
        mbz_recording_id: text("mbzRecordingID"),
        mbz_release_track_id: text("mbzReleaseTrackId"),
        mbz_album_id: text("mbzAlbumId"),
        mbz_release_group_id: text("mbzReleaseGroupId"),
        mbz_artist_id: text("mbzArtistId"),
        mbz_album_artist_id: text("mbzAlbumArtistId"),
        mbz_album_type: text("mbzAlbumType"),
        mbz_album_comment: text("mbzAlbumComment"),
        rg_album_gain: real("rgAlbumGain"),
        rg_album_peak: real("rgAlbumPeak"),
        rg_track_gain: real("rgTrackGain"),
        rg_track_peak: real("rgTrackPeak"),
        tags,
        album_id: text("albumId"),
        genres,
        ..SongFacts::default()
    };
    // The file's tags first; Navidrome's display fields stand in for the ones it does not list.
    let mut lookup: BTreeMap<String, String> = facts
        .tags
        .iter()
        .filter_map(|(name, values)| Some((name.clone(), values.first()?.clone())))
        .collect();
    let numbers = [
        ("discnumber", facts.disc_number),
        ("tracknumber", facts.track_number),
    ];
    let shown = [
        ("album", facts.album.clone()),
        ("albumartist", facts.album_artist.clone()),
        ("artist", facts.artist.clone()),
        ("musicbrainz_albumid", facts.mbz_album_id.clone()),
        ("musicbrainz_trackid", facts.mbz_recording_id.clone()),
        ("releasedate", facts.release_date.clone()),
        (
            "compilation",
            if facts.compilation {
                "1".to_owned()
            } else {
                String::new()
            },
        ),
    ]
    .into_iter()
    .chain(numbers.into_iter().map(|(name, value)| {
        (
            name,
            if value > 0 {
                value.to_string()
            } else {
                String::new()
            },
        )
    }));
    for (name, value) in shown {
        if !value.is_empty() {
            lookup.entry(name.to_owned()).or_insert(value);
        }
    }
    facts.track_pid = ids::track_pid(
        &PidInput {
            library_id: navidrome_library_id,
            path: navidrome_path,
            title: &facts.title,
            album_artist: &facts.album_artist,
            release_date: &facts.release_date,
            tags: &lookup,
        },
        rules,
    );
    NewMissing {
        facts,
        size: number("size"),
    }
}

/// Room for the walk's pages: a fetch waits for room, a fetched page takes a slot, and the
/// consumer frees it once the page is compared.
#[derive(Clone)]
struct PageGate {
    room: Arc<Semaphore>,
}

impl PageGate {
    fn new() -> PageGate {
        PageGate {
            room: Arc::new(Semaphore::new(QUEUED_PAGES)),
        }
    }

    /// Waits until a page may be fetched; false once the walk stopped.
    async fn wait(&self) -> bool {
        self.room.acquire().await.is_ok()
    }

    /// Takes the slot of a fetched page; false when there is none (the walk stopped).
    fn take(&self) -> bool {
        match self.room.try_acquire() {
            Ok(permit) => {
                permit.forget();
                true
            }
            Err(_) => false,
        }
    }

    fn done(&self) {
        self.room.add_permits(1);
    }

    fn close(&self) {
        self.room.close();
    }
}

pub struct SyncParts {
    pub lib: i64,
    pub store: Store,
    pub source: Arc<dyn NavidromeSource>,
    pub deriver: Arc<dyn Deriver>,
    pub state: LibraryStateCell,
    pub scan: ScanNoticeCell,
    pub clock: Arc<dyn Clock>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncTrigger {
    /// The scan notice went from scanning to not.
    ScanEnded,
    /// The quick timer: skipped when Navidrome has not scanned since the last adoption.
    Timer,
    /// The walk that confirms an album rule another walk found.
    Confirm,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Skip {
    NoIdentity,
    Refused {
        what: &'static str,
        status: u16,
        line: String,
    },
    Down {
        what: &'static str,
        error: String,
    },
    Scanning,
    NeverScanned,
    /// Navidrome scanned while the walk ran.
    ScanMoved,
    /// The timer found nothing new since the last adoption.
    Unchanged,
    NoLibraryRow,
    /// Navidrome's library list does not hold the library's Navidrome id.
    LibraryNotListed {
        id: i64,
    },
    Walk {
        list: &'static str,
        error: String,
    },
}

impl Skip {
    /// The card's words for a skip a person should know of; none for the ordinary ones.
    pub fn line(&self) -> Option<String> {
        match self {
            Skip::NoIdentity => {
                Some("Octo is not signed in to Navidrome, so it keeps its own song ids".to_owned())
            }
            Skip::Refused { what, status, line } => {
                Some(format!("Navidrome refused Octo's {what} read ({status}): {line}"))
            }
            Skip::Down { what, error } => {
                Some(format!("Navidrome did not answer Octo's {what} read: {error}"))
            }
            Skip::NoLibraryRow => Some("Octo's library has no row for this folder yet".to_owned()),
            Skip::LibraryNotListed { id } => Some(format!(
                "Navidrome no longer lists its library {id}, so Octo keeps its own song ids"
            )),
            Skip::Walk { list, error } => Some(format!("Reading Navidrome's {list} list failed: {error}")),
            Skip::Scanning | Skip::NeverScanned | Skip::ScanMoved | Skip::Unchanged => None,
        }
    }
}

#[derive(Debug)]
pub struct Adopted {
    pub walk: i64,
    pub report: AdoptionReport,
    /// The album rule's decision; none when Navidrome is older than the rule tables.
    pub decision: Option<Decision>,
    pub confirm_now: bool,
}

#[derive(Debug)]
pub enum SyncOutcome {
    Skipped(Skip),
    /// No proven whole pass of Octo's began after Navidrome's last scan ended.
    NeedsPass,
    Adopted(Box<Adopted>),
}

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error(transparent)]
    Store(StoreError),
    #[error(transparent)]
    Library(LibraryError),
    #[error("a walk task failed: {0}")]
    Task(String),
}

fn skipped(skip: Skip) -> SyncOutcome {
    SyncOutcome::Skipped(skip)
}

fn skip_for(what: &'static str, error: SourceError) -> Skip {
    match error {
        SourceError::NoIdentity => Skip::NoIdentity,
        SourceError::Refused { status, line } => Skip::Refused { what, status, line },
        SourceError::Down(error) => Skip::Down { what, error },
    }
}

/// What the store holds for one sync.
struct Stored {
    library: Option<LibraryRow>,
    settings: Option<NavidromeSettings>,
    rules: Option<LibraryRules>,
    meta: SyncMeta,
    pass_counter: i64,
    last_whole_pass: Option<LastWholePass>,
    /// Octo's paths that are not UTF-8, by the text Navidrome shows for them.
    odd: HashMap<String, Vec<LibPath>>,
}

fn load_stored(conn: &Connection, lib: i64) -> Result<Stored, LibraryError> {
    let library = meta::library(conn, lib)?;
    let prefix = library
        .as_ref()
        .map_or_else(LibPath::root, |row| row.navidrome_prefix.clone());
    Ok(Stored {
        library,
        settings: meta::get_json(conn, meta::keys::NAVIDROME_SETTINGS)?,
        rules: meta::get_json(conn, &meta::keys::rules(lib))?,
        meta: meta::get_json(conn, &sync_key(lib))?.unwrap_or_default(),
        pass_counter: meta::get_i64(conn, meta::keys::PASS_COUNTER)?.unwrap_or(0),
        last_whole_pass: meta::get_json(conn, &meta::keys::last_whole_pass(lib))?,
        odd: odd_paths(conn, lib, &prefix)?,
    })
}

/// The library's paths that are not UTF-8, keyed by the text Navidrome's JSON shows for their
/// path in its library.
fn odd_paths(
    conn: &Connection,
    lib: i64,
    prefix: &LibPath,
) -> rusqlite::Result<HashMap<String, Vec<LibPath>>> {
    let mut statement =
        conn.prepare("SELECT DISTINCT coalesce(rel_path, last_rel_path) FROM song WHERE lib = ?1")?;
    let mut rows = statement.query([lib])?;
    let mut odd: HashMap<String, Vec<LibPath>> = HashMap::new();
    while let Some(row) = rows.next()? {
        let bytes: Vec<u8> = row.get(0)?;
        if std::str::from_utf8(&bytes).is_ok() {
            continue;
        }
        let rel = LibPath::from_bytes(bytes);
        let navidrome = if prefix.is_root() {
            rel.clone()
        } else {
            prefix.join(&rel)
        };
        odd.entry(go_lossy(navidrome.as_bytes())).or_default().push(rel);
    }
    Ok(odd)
}

/// What every page of one walk is read against.
struct WalkContext {
    lib: i64,
    deriver: Arc<dyn Deriver>,
    navidrome_library_id: i64,
    prefix: LibPath,
    /// The library's folder in Navidrome, when its library list gave it.
    library_path: Option<String>,
    odd: HashMap<String, Vec<LibPath>>,
    settings: NavidromeSettings,
    /// The album rules under test, in the candidates' order.
    candidates: Vec<LibraryRules>,
    rules_now: LibraryRules,
    derive_key: String,
    rescanned: Rescanned,
}

enum Place {
    At(LibPath),
    Outside,
    /// Two of Octo's paths show as this one text.
    OddTwice,
}

impl WalkContext {
    /// Octo's path for a Navidrome path relative to its library.
    fn place(&self, relative: &str) -> Place {
        if relative.is_empty() || relative.starts_with('/') {
            return Place::Outside;
        }
        if relative.contains(char::REPLACEMENT_CHARACTER)
            && let Some(paths) = self.odd.get(relative)
        {
            return match paths.as_slice() {
                [one] => Place::At(one.clone()),
                _ => Place::OddTwice,
            };
        }
        let navidrome = LibPath::from_text(relative);
        if self.prefix.is_root() {
            return Place::At(navidrome);
        }
        match navidrome.strip_prefix(&self.prefix) {
            Some(rel) if !rel.is_root() => Place::At(rel),
            _ => Place::Outside,
        }
    }

    fn navidrome_path(&self, rel: &LibPath) -> LibPath {
        if self.prefix.is_root() {
            rel.clone()
        } else {
            self.prefix.join(rel)
        }
    }
}

/// What one list's walk found; a restart begins a new one.
#[derive(Default)]
struct SongWalk {
    /// Every song id this list gave.
    ids: HashSet<String>,
    songs: Vec<NdSong>,
    /// Present Octo rows Navidrome listed.
    seen: HashSet<i64>,
    tally: ParityTally,
    rule_counts: Vec<u64>,
    rule_songs: u64,
    /// Navidrome album id, then Octo album key, then songs.
    album_votes: BTreeMap<String, BTreeMap<i64, u64>>,
    /// Navidrome artist id, then the Octo artist keys it paired with.
    artist_votes: BTreeMap<String, BTreeSet<i64>>,
    artists_unpaired: Found,
    rows: u64,
    missing_rows: u64,
    other_library: u64,
    outside_root: Found,
    odd_names: Found,
    not_rescanned: u64,
    not_rederived: u64,
    navidrome_only: Found,
    albums: Vec<NdAlbum>,
    album_rows: u64,
}

impl SongWalk {
    fn new(candidates: usize) -> SongWalk {
        SongWalk {
            rule_counts: vec![0; candidates],
            ..SongWalk::default()
        }
    }

    fn absorb(&mut self, other: SongWalk) {
        self.ids.extend(other.ids);
        self.songs.extend(other.songs);
        self.seen.extend(other.seen);
        self.tally.absorb(other.tally);
        for (total, count) in self.rule_counts.iter_mut().zip(other.rule_counts) {
            *total += count;
        }
        self.rule_songs += other.rule_songs;
        for (album, votes) in other.album_votes {
            let into = self.album_votes.entry(album).or_default();
            for (ak, songs) in votes {
                *into.entry(ak).or_default() += songs;
            }
        }
        for (artist, keys) in other.artist_votes {
            self.artist_votes.entry(artist).or_default().extend(keys);
        }
        self.artists_unpaired.absorb(other.artists_unpaired);
        self.rows += other.rows;
        self.missing_rows += other.missing_rows;
        self.other_library += other.other_library;
        self.outside_root.absorb(other.outside_root);
        self.odd_names.absorb(other.odd_names);
        self.not_rescanned += other.not_rescanned;
        self.not_rederived += other.not_rederived;
        self.navidrome_only.absorb(other.navidrome_only);
        self.albums.extend(other.albums);
        self.album_rows += other.album_rows;
    }

    fn albums_page(&mut self, rows: Vec<Value>, navidrome_library_id: i64) {
        for row in rows {
            if let Some(id) = row.get("libraryId").and_then(Value::as_i64)
                && id != navidrome_library_id
            {
                continue;
            }
            let Some(id) = row.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()) else {
                continue;
            };
            self.album_rows += 1;
            self.albums.push(NdAlbum {
                id: id.to_owned(),
                created_ms: row
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .and_then(parse_time_ms),
            });
        }
    }
}

/// A Navidrome row placed at an Octo path.
struct Placed {
    id: String,
    rel: LibPath,
    navidrome_path: LibPath,
    missing: bool,
    updated_ms: i64,
    birth_ms: Option<i64>,
    created_ms: Option<i64>,
    row: Value,
}

/// Octo's row at a path, as the parity report and the album test read it.
struct OctoSide {
    sk: i64,
    generation: i64,
    present: bool,
    created_source: CreatedSource,
    derive_key: String,
    raw_cut: bool,
    raw: Option<String>,
    size: i64,
    birth_utc: i64,
    folder_id: String,
    album_id: String,
    album_fk: Option<i64>,
    facts: SongFacts,
    credits: Vec<Credit>,
    genres: Vec<(String, String)>,
}

/// Where the song facts begin in [`SIDE_SQL`].
const FACTS_AT: usize = 12;

static SIDE_SQL: LazyLock<String> = LazyLock::new(|| {
    let facts: Vec<String> = SONG_FACT_COLUMNS
        .iter()
        .map(|column| format!("s.{column}"))
        .collect();
    format!(
        "SELECT s.sk, s.generation, s.rel_path IS NOT NULL, s.created_source, s.derive_key, s.raw_cut,
                CASE WHEN ?3 THEN s.raw END, s.size, s.birth_utc, coalesce(f.id, ''),
                coalesce(a.id, ''), s.album_fk, {}
         FROM song s
         LEFT JOIN folder f ON f.fk = s.folder_fk
         LEFT JOIN album a ON a.ak = s.album_fk",
        facts.join(", ")
    )
});

static PRESENT_SQL: LazyLock<String> =
    LazyLock::new(|| format!("{} WHERE s.lib = ?1 AND s.rel_path = ?2", *SIDE_SQL));

/// The missing row whose claim on a path stands, as adoption and a pass's revive pick it.
static CLAIM_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{} WHERE s.lib = ?1 AND s.rel_path IS NULL AND s.last_rel_path = ?2 AND s.claim_released = 0
         ORDER BY s.missing_since DESC, s.sk LIMIT 1",
        *SIDE_SQL
    )
});

fn octo_side(row: &Row<'_>) -> rusqlite::Result<OctoSide> {
    Ok(OctoSide {
        sk: row.get(0)?,
        generation: row.get(1)?,
        present: row.get(2)?,
        created_source: row.get(3)?,
        derive_key: row.get(4)?,
        raw_cut: row.get(5)?,
        raw: row.get(6)?,
        size: row.get(7)?,
        birth_utc: row.get(8)?,
        folder_id: row.get(9)?,
        album_id: row.get(10)?,
        album_fk: row.get(11)?,
        facts: song_facts_from_row(row, FACTS_AT)?,
        credits: Vec::new(),
        genres: Vec::new(),
    })
}

fn credits_of(conn: &Connection, sk: i64) -> rusqlite::Result<Vec<Credit>> {
    let mut statement = conn.prepare_cached(
        "SELECT sa.rk, sa.role, sa.sub_role, ar.id, ar.name
         FROM song_artist sa JOIN artist ar ON ar.rk = sa.rk
         WHERE sa.sk = ?1 ORDER BY sa.role, sa.position, sa.sub_role",
    )?;
    let credits = statement
        .query_map([sk], |row| {
            Ok(Credit {
                rk: row.get(0)?,
                role: row.get(1)?,
                sub_role: row.get(2)?,
                id: row.get(3)?,
                name: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(credits)
}

fn genres_of(conn: &Connection, sk: i64) -> rusqlite::Result<Vec<(String, String)>> {
    let mut statement = conn.prepare_cached(
        "SELECT g.id, g.name FROM song_genre sg JOIN genre g ON g.gk = sg.gk
         WHERE sg.sk = ?1 ORDER BY sg.position",
    )?;
    let genres = statement
        .query_map([sk], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(genres)
}

/// Octo's row at each path: the present one, else the missing row holding the path.
fn octo_sides(
    conn: &Connection,
    lib: i64,
    paths: &[LibPath],
    want_raw: bool,
) -> rusqlite::Result<Vec<Option<OctoSide>>> {
    let mut sides = Vec::with_capacity(paths.len());
    for path in paths {
        let values = params![lib, path.as_bytes(), want_raw];
        let mut side = conn
            .prepare_cached(&PRESENT_SQL)?
            .query_row(values, octo_side)
            .optional()?;
        if side.is_none() {
            side = conn
                .prepare_cached(&CLAIM_SQL)?
                .query_row(values, octo_side)
                .optional()?;
        }
        if let Some(found) = side.as_mut()
            && found.present
        {
            found.credits = credits_of(conn, found.sk)?;
            found.genres = genres_of(conn, found.sk)?;
        }
        sides.push(side);
    }
    Ok(sides)
}

/// Pairs Navidrome's participants of one song with Octo's credits: by lowercased name inside a
/// role, then by position when the rest of both sides count the same.
fn pair_artists(
    participants: &Value,
    credits: &[Credit],
    votes: &mut BTreeMap<String, BTreeSet<i64>>,
    unpaired: &mut Found,
    path: &str,
) {
    let Some(roles) = participants.as_object() else {
        return;
    };
    for (role, list) in roles {
        let Some(list) = list.as_array() else {
            continue;
        };
        let ours: Vec<&Credit> = credits.iter().filter(|credit| &credit.role == role).collect();
        let mut used = vec![false; ours.len()];
        let mut rest: Vec<&str> = Vec::new();
        for entry in list {
            let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
            if id.is_empty() {
                continue;
            }
            let name = go_lower(entry.get("name").and_then(Value::as_str).unwrap_or(""));
            match (0..ours.len()).find(|at| !used[*at] && go_lower(&ours[*at].name) == name) {
                Some(at) => {
                    used[at] = true;
                    votes.entry(id.to_owned()).or_default().insert(ours[at].rk);
                }
                None => rest.push(id),
            }
        }
        let left: Vec<&Credit> = ours
            .iter()
            .zip(&used)
            .filter(|(_, used)| !**used)
            .map(|(credit, _)| *credit)
            .collect();
        if rest.len() == left.len() {
            for (id, credit) in rest.iter().zip(left) {
                votes.entry((*id).to_owned()).or_default().insert(credit.rk);
            }
        } else {
            for id in rest {
                unpaired.add(|| format!("{path}: {role} {id}"));
            }
        }
    }
}

/// Each Navidrome album's alias goes to the one Octo album holding most of its songs.
fn album_aliases(votes: &BTreeMap<String, BTreeMap<i64, u64>>, ties: &mut Found) -> Vec<(String, i64)> {
    let mut aliases = Vec::new();
    for (id, by_album) in votes {
        let best = by_album.values().copied().max().unwrap_or(0);
        let leaders: Vec<i64> = by_album
            .iter()
            .filter(|(_, songs)| **songs == best)
            .map(|(ak, _)| *ak)
            .collect();
        match leaders.as_slice() {
            [ak] => aliases.push((id.clone(), *ak)),
            _ => ties.add(|| format!("album {id}: {} Octo albums hold {best} songs each", leaders.len())),
        }
    }
    aliases
}

/// Each Navidrome artist's alias goes to the one Octo artist it paired with.
fn artist_aliases(votes: &BTreeMap<String, BTreeSet<i64>>, conflicts: &mut Found) -> Vec<(String, i64)> {
    let mut aliases = Vec::new();
    for (id, keys) in votes {
        match keys.iter().collect::<Vec<_>>().as_slice() {
            [rk] => aliases.push((id.clone(), **rk)),
            _ => conflicts.add(|| format!("artist {id}: paired with {} Octo artists", keys.len())),
        }
    }
    aliases
}

/// The album ids the candidate rules give the songs under test, counted where they equal
/// Navidrome's: (songs each candidate matched, songs tested).
fn rule_counts(context: &WalkContext, tests: &[(String, LibPath, String)]) -> (Vec<u64>, u64) {
    let mut counts = vec![0u64; context.candidates.len()];
    let mut tested = 0u64;
    for (raw, navidrome_path, album) in tests {
        let Some(read) = RawRead::from_stored(raw, None) else {
            continue;
        };
        let input = DeriveInput {
            raw: &read,
            navidrome_path,
            navidrome_library_id: context.navidrome_library_id,
        };
        let Ok(ids) = context
            .deriver
            .album_ids(&input, &context.settings, &context.candidates)
        else {
            continue;
        };
        tested += 1;
        for (count, id) in counts.iter_mut().zip(&ids) {
            if id == album {
                *count += 1;
            }
        }
    }
    (counts, tested)
}

#[derive(Default)]
struct Finish {
    /// The generation of each row with a difference, now.
    generations: HashMap<i64, i64>,
    octo_only: Found,
    ffprobe: Found,
    /// Present rows a pass inserted after the walk began.
    during: u64,
}

fn finish_read(
    conn: &Connection,
    lib: i64,
    differing: &[i64],
    seen: &HashSet<i64>,
    pass_counter: i64,
) -> rusqlite::Result<Finish> {
    let mut finish = Finish::default();
    for sk in differing {
        let generation: Option<i64> = conn
            .prepare_cached("SELECT generation FROM song WHERE sk = ?1")?
            .query_row([sk], |row| row.get(0))
            .optional()?;
        if let Some(generation) = generation {
            finish.generations.insert(*sk, generation);
        }
    }
    let mut statement = conn.prepare(
        "SELECT sk, rel_path, coalesce(extract_source = 'ffprobe', 0), coalesce(created_pass, 0)
         FROM song WHERE lib = ?1 AND rel_path IS NOT NULL",
    )?;
    let mut rows = statement.query([lib])?;
    while let Some(row) = rows.next()? {
        let sk: i64 = row.get(0)?;
        if seen.contains(&sk) {
            continue;
        }
        if row.get::<_, i64>(3)? > pass_counter {
            finish.during += 1;
            continue;
        }
        let path = LibPath::from_bytes(row.get::<_, Vec<u8>>(1)?)
            .display()
            .into_owned();
        if row.get::<_, bool>(2)? {
            finish.ffprobe.add(|| path);
        } else {
            finish.octo_only.add(|| path);
        }
    }
    Ok(finish)
}

/// One list's walk: what it found, or none when Navidrome does not offer the list.
type Listed = Result<Option<SongWalk>, Skip>;

struct Inner {
    parts: SyncParts,
    /// One walk at a time.
    running: AsyncMutex<()>,
}

/// Navidrome mode's walks and adoptions for one library.
#[derive(Clone)]
pub struct NavidromeSync {
    inner: Arc<Inner>,
}

impl NavidromeSync {
    pub fn new(parts: SyncParts) -> NavidromeSync {
        NavidromeSync {
            inner: Arc::new(Inner {
                parts,
                running: AsyncMutex::new(()),
            }),
        }
    }

    /// Reads Navidrome's scan state and moves the scan notice when it changed.
    pub async fn poll_scan(&self) -> Result<ScanMark, SourceError> {
        let parts = &self.inner.parts;
        let mark = read_scan_mark(&parts.source.scan_status().await?)?;
        let notice = ScanNotice {
            scanning: mark.scanning,
            last_scan: mark.last_scan.clone(),
        };
        if parts.scan.get() != notice {
            parts.scan.set(notice);
        }
        Ok(mark)
    }

    /// One walk, and the confirming walk at once when this one found a new album rule.
    pub async fn sync(&self, trigger: SyncTrigger) -> Result<SyncOutcome, SyncError> {
        let _running = self.inner.running.lock().await;
        let outcome = self.sync_once(trigger).await?;
        if let SyncOutcome::Adopted(adopted) = &outcome
            && adopted.confirm_now
        {
            return self.sync_once(SyncTrigger::Confirm).await;
        }
        Ok(outcome)
    }

    async fn look<T, F>(&self, f: F) -> Result<T, SyncError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, LibraryError> + Send + 'static,
    {
        self.inner
            .parts
            .store
            .read(move |conn| Ok(f(conn)))
            .await
            .map_err(SyncError::Store)?
            .map_err(SyncError::Library)
    }

    /// One write on the store's writer; any error rolls all of it back. A library error that is
    /// not SQLite's comes back as itself.
    async fn write<T, F>(&self, durable: bool, f: F) -> Result<T, SyncError>
    where
        T: Send + 'static,
        F: FnOnce(&WriteCtx<'_>) -> Result<T, AdoptError> + Send + 'static,
    {
        let refused: Arc<Mutex<Option<LibraryError>>> = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&refused);
        let result = self
            .inner
            .parts
            .store
            .write_with(WriteOptions { durable }, move |ctx| match f(ctx) {
                Ok(value) => Ok(value),
                Err(AdoptError::Store(error)) => Err(error),
                Err(AdoptError::Library(LibraryError::Sql(error))) => Err(StoreError::Sql(error)),
                Err(AdoptError::Library(error)) => {
                    *slot.lock() = Some(error);
                    Err(StoreError::Refused(LIBRARY_REFUSED.to_owned()))
                }
            })
            .await;
        match result {
            Ok(value) => {
                self.inner.parts.state.update(|state| state.commits += 1);
                Ok(value)
            }
            Err(error) => match refused.lock().take() {
                Some(library) => Err(SyncError::Library(library)),
                None => Err(SyncError::Store(error)),
            },
        }
    }

    async fn sync_once(&self, trigger: SyncTrigger) -> Result<SyncOutcome, SyncError> {
        let parts = &self.inner.parts;
        let lib = parts.lib;
        let before = match self.poll_scan().await {
            Ok(mark) => mark,
            Err(error) => return Ok(skipped(skip_for("scan status", error))),
        };
        if before.scanning {
            return Ok(skipped(Skip::Scanning));
        }
        let Some(last_scan) = before.last_scan.clone() else {
            return Ok(skipped(Skip::NeverScanned));
        };
        let stored = self.look(move |conn| load_stored(conn, lib)).await?;
        let Some(library) = stored.library.clone() else {
            return Ok(skipped(Skip::NoLibraryRow));
        };
        let mut sync_meta = stored.meta.clone();
        if trigger == SyncTrigger::Timer
            && sync_meta.last_adopted_scan.as_deref() == Some(last_scan.as_str())
            && sync_meta.challenger.is_none()
        {
            return Ok(skipped(Skip::Unchanged));
        }

        let (version, table) = VersionReport::for_version(before.server_version.as_deref());
        let listed = match parts.source.libraries().await {
            Ok(answer) => match find_library(&answer, library.navidrome_library_id) {
                Some(row) => Some(row.clone()),
                None => {
                    return Ok(skipped(Skip::LibraryNotListed {
                        id: library.navidrome_library_id,
                    }));
                }
            },
            // A listener sign-in or a Navidrome before 0.55: no per-library rule.
            Err(SourceError::Refused { .. }) => None,
            Err(error) => return Ok(skipped(skip_for("library list", error))),
        };
        let listed_text = |key: &str| {
            listed
                .as_ref()
                .and_then(|row| row[key].as_str())
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned)
        };
        let library_path = listed_text("path");
        let library_album = listed_text("pidAlbum");
        let library_track = listed_text("pidTrack");

        let now_ms = parts.clock.now_ms();
        let (settings, settings_read) = match parts.source.config().await {
            Ok(answer) => (settings_from_config(&answer, table), SettingsRead::Read),
            Err(SourceError::Refused { .. }) => settings_when_refused(stored.settings.clone(), table, now_ms),
            Err(error) => return Ok(skipped(skip_for("config", error))),
        };
        let from_config =
            |field: &str, value: &str| (!settings.assumed_default.contains(field)).then(|| value.to_owned());
        let config_album = from_config("pid_album", &settings.pid_album);
        let config_track = from_config("pid_track", &settings.pid_track);
        let rules_now = stored.rules.clone().unwrap_or_else(|| LibraryRules {
            group_album_releases: settings.group_album_releases,
            ..LibraryRules::defaults(table)
        });
        let derive_key = parts.deriver.derive_key(&settings, &rules_now);

        // Rows Navidrome scanned before its settings or rule table changed are not compared.
        let key_now = navidrome_key(&settings, &version.rules);
        let changed = sync_meta
            .navidrome_key
            .as_ref()
            .is_some_and(|key| *key != key_now);
        sync_meta.navidrome_key = Some(key_now);
        if changed {
            sync_meta.rescan = Some(RescanBar::Pending {
                since_scan: last_scan.clone(),
            });
        } else if let Some(RescanBar::Pending { since_scan }) = &sync_meta.rescan
            && *since_scan != last_scan
        {
            sync_meta.rescan = before.scan_start_ms().map(|start_ms| RescanBar::At { start_ms });
        }
        if sync_meta.scan_seen.as_deref() != Some(last_scan.as_str()) {
            sync_meta.scan_seen = Some(last_scan.clone());
            sync_meta.pass_mark = stored.pass_counter;
        }
        {
            let settings = settings.clone();
            let version = version.clone();
            let sync_meta = sync_meta.clone();
            self.write(false, move |ctx| {
                let report = SettingsReport {
                    read: settings_read,
                    settings,
                };
                meta::set_json(ctx, meta::keys::NAVIDROME_SETTINGS, &report.settings)?;
                meta::set_json(ctx, meta::keys::NAVIDROME_VERSION, &version)?;
                meta::set_json(ctx, &sync_key(lib), &sync_meta)?;
                reports::write_if_changed(ctx, ReportKind::Settings, now_ms, &report)?;
                reports::write_if_changed(ctx, ReportKind::Version, now_ms, &version)?;
                Ok(())
            })
            .await?;
        }

        let pass_ready = stored
            .last_whole_pass
            .is_some_and(|last| last.proven && last.pass > sync_meta.pass_mark);
        if !pass_ready {
            if parts.state.get().adoption == Adoption::Off {
                parts.state.update(|state| state.adoption = Adoption::Waiting);
            }
            return Ok(SyncOutcome::NeedsPass);
        }

        let inputs = RuleInputs {
            stored: stored.rules.as_ref(),
            library_album: library_album.as_deref(),
            library_track: library_track.as_deref(),
            config_album: config_album.as_deref(),
            config_track: config_track.as_deref(),
            group_album_releases: settings.group_album_releases,
            table,
        };
        let candidates = if version.path_only {
            Vec::new()
        } else {
            album_rule::candidates(&inputs)
        };
        let (track, track_source) = album_rule::track_rule(&inputs);
        let context = Arc::new(WalkContext {
            lib,
            deriver: Arc::clone(&parts.deriver),
            navidrome_library_id: library.navidrome_library_id,
            prefix: library.navidrome_prefix.clone(),
            library_path,
            odd: stored.odd,
            settings: settings.clone(),
            candidates: candidates
                .iter()
                .map(|candidate| candidate.rules(&track, track_source))
                .collect(),
            rules_now: rules_now.clone(),
            derive_key: derive_key.clone(),
            rescanned: Rescanned::of(sync_meta.rescan.as_ref()),
        });

        let none_known = Arc::new(HashSet::new());
        let mut songs_part = match self.walk_list(NativeList::Songs, &context, &none_known).await? {
            Ok(part) => part.unwrap_or_else(|| SongWalk::new(context.candidates.len())),
            Err(skip) => return Ok(skipped(skip)),
        };
        let known = Arc::new(std::mem::take(&mut songs_part.ids));
        let missing_part = match self.walk_list(NativeList::Missing, &context, &known).await? {
            Ok(part) => part,
            Err(skip) => return Ok(skipped(skip)),
        };
        let album_part = if version.path_only {
            None
        } else {
            match self.walk_list(NativeList::Albums, &context, &known).await? {
                Ok(part) => part,
                Err(skip) => return Ok(skipped(skip)),
            }
        };
        let walk_facts = WalkFacts {
            song_rows: songs_part.rows,
            missing_rows: missing_part.as_ref().map_or(0, |part| part.rows),
            missing_list: missing_part.is_some(),
            album_rows: album_part.as_ref().map_or(0, |part| part.album_rows),
        };
        let mut total = songs_part;
        if let Some(part) = missing_part {
            total.absorb(part);
        }
        if let Some(part) = album_part {
            total.absorb(part);
        }

        let after = match self.poll_scan().await {
            Ok(mark) => mark,
            Err(error) => return Ok(skipped(skip_for("scan status", error))),
        };
        if after.scanning || after.last_scan.as_deref() != Some(last_scan.as_str()) {
            return Ok(skipped(Skip::ScanMoved));
        }

        let walk = sync_meta.walks + 1;
        let outcome = (!version.path_only).then(|| {
            album_rule::decide(
                &inputs,
                &candidates,
                &total.rule_counts,
                total.rule_songs,
                sync_meta.challenger.as_ref(),
            )
        });
        let rule_report = outcome.as_ref().map(|outcome| {
            album_rule::report(walk, &candidates, &total.rule_counts, total.rule_songs, outcome)
        });
        // A first walk that tested no song stores nothing: the next walk tests again.
        let new_rules = outcome.as_ref().and_then(|outcome| {
            let untested_first = outcome.decision == Decision::Untested && stored.rules.is_none();
            (!untested_first && stored.rules.as_ref() != Some(&outcome.rules)).then(|| outcome.rules.clone())
        });
        // Album keys move when the rule changes; their aliases wait for a walk under the new rule.
        let same_album_rule = outcome.as_ref().is_none_or(|outcome| {
            outcome.rules.album == rules_now.album
                && outcome.rules.group_album_releases == rules_now.group_album_releases
        });
        let mut ties = Found::default();
        let album_aliases = if same_album_rule && !version.path_only {
            album_aliases(&total.album_votes, &mut ties)
        } else {
            Vec::new()
        };
        let mut conflicts = Found::default();
        let artist_aliases = if version.path_only {
            Vec::new()
        } else {
            artist_aliases(&total.artist_votes, &mut conflicts)
        };

        let differing = total.tally.differing();
        let seen = std::mem::take(&mut total.seen);
        let pass_counter = stored.pass_counter;
        let finish = self
            .look(move |conn| Ok(finish_read(conn, lib, &differing, &seen, pass_counter)?))
            .await?;
        let parity = ParityReport {
            walk,
            navidrome_version: version.navidrome.clone(),
            rules_version: version.rules.clone(),
            derive_key,
            navidrome_rows: total.rows,
            navidrome_missing_rows: total.missing_rows,
            other_library_rows: total.other_library,
            outside_root: std::mem::take(&mut total.outside_root),
            changed_during_walk: finish.during,
            navidrome_only: std::mem::take(&mut total.navidrome_only),
            octo_only: finish.octo_only,
            octo_only_ffprobe: finish.ffprobe,
            navidrome_not_rescanned: total.not_rescanned,
            octo_not_rederived: total.not_rederived,
            odd_names: std::mem::take(&mut total.odd_names),
            assumed_default: settings.assumed_default.iter().cloned().collect(),
            settings_stale_since_ms: settings.stale_since_ms,
            walk_facts,
            ..ParityReport::default()
        };
        let mut parity = std::mem::take(&mut total.tally).finish(parity, &finish.generations);

        let input = AdoptInput {
            lib,
            walk,
            now_ms,
            first: sync_meta.adoptions == 0,
            path_only: version.path_only,
            songs: std::mem::take(&mut total.songs),
            albums: std::mem::take(&mut total.albums),
            album_aliases,
            artist_aliases,
            album_mark: sync_meta.album_mark,
        };
        let decision = outcome.as_ref().map(|outcome| outcome.decision);
        let confirm_now =
            trigger != SyncTrigger::Confirm && outcome.as_ref().is_some_and(|outcome| outcome.confirm_now);
        if let Some(outcome) = &outcome {
            sync_meta.challenger = outcome.challenger.clone();
        }
        sync_meta.walks = walk;
        sync_meta.adoptions += 1;
        sync_meta.last_adopted_scan = Some(last_scan);
        let unpaired = std::mem::take(&mut total.artists_unpaired);
        drop(total);

        let previous = parts.state.get().adoption;
        parts.state.update(|state| state.adoption = Adoption::Running);
        let written = self
            .write(true, move |ctx| {
                let conn: &Connection = ctx;
                let outcome = {
                    let mut checkpoint = || -> Result<(), StoreError> {
                        ctx.check_lease()?;
                        if ctx.cancelled() {
                            return Err(StoreError::Cancelled);
                        }
                        Ok(())
                    };
                    adoption::adopt(conn, &input, &mut checkpoint)?
                };
                let mut sync_meta = sync_meta;
                sync_meta.album_mark = Some(outcome.album_mark);
                meta::set_json(conn, &sync_key(lib), &sync_meta)?;
                if let Some(rules) = &new_rules {
                    meta::set_json(conn, &meta::keys::rules(lib), rules)?;
                }
                parity.album_created = outcome.album_created;
                reports::write(conn, ReportKind::Parity, now_ms, &parity)?;
                let continuity = reports::continuity(conn, lib, walk, outcome.checked, outcome.waiting)?;
                reports::write(conn, ReportKind::Continuity, now_ms, &continuity)?;
                reports::fold_checked(conn, lib, &continuity)?;
                let mut report = outcome.report;
                report.album_ties = ties;
                report.artists_unpaired = unpaired;
                report.artist_conflicts = conflicts;
                reports::write(conn, ReportKind::Adoption, now_ms, &report)?;
                if let Some(rule_report) = &rule_report {
                    reports::write(conn, ReportKind::AlbumRule, now_ms, rule_report)?;
                }
                if report.skipped_aliases.count > 0 {
                    let skipped = AliasSkippedReport {
                        walk,
                        skipped: report.skipped_aliases.clone(),
                    };
                    reports::write(conn, ReportKind::AliasSkipped, now_ms, &skipped)?;
                }
                ctx.check_lease().map_err(AdoptError::Store)?;
                Ok(report)
            })
            .await;
        match written {
            Ok(report) => {
                parts.state.update(|state| state.adoption = Adoption::Adopted);
                info!(lib, walk, ids_taken = report.ids_taken, "adopted Navidrome's ids");
                Ok(SyncOutcome::Adopted(Box::new(Adopted {
                    walk,
                    report,
                    decision,
                    confirm_now,
                })))
            }
            Err(error) => {
                parts.state.update(|state| state.adoption = previous);
                Err(error)
            }
        }
    }

    /// Walks one list through the base walk: the fetch waits for room in the page gate, the
    /// visitor queues each page, and this task compares the queued pages one by one.
    async fn walk_list(
        &self,
        list: NativeList,
        context: &Arc<WalkContext>,
        known: &Arc<HashSet<String>>,
    ) -> Result<Listed, SyncError> {
        let source = Arc::clone(&self.inner.parts.source);
        let (memory, key) = source.walk_memory(list);
        let gate = PageGate::new();
        let (sender, mut receiver) = mpsc::unbounded_channel::<WalkStep<Value>>();
        let producer = {
            let gate = gate.clone();
            async move {
                let walked = navidrome_song_walk::walk(
                    &memory,
                    &key,
                    |start, end, sort| {
                        let gate = gate.clone();
                        let source = Arc::clone(&source);
                        async move {
                            if !gate.wait().await {
                                return Err(PageFailure::Network(WALK_STOPPED.to_owned()));
                            }
                            source.page(list, start, end, sort).await
                        }
                    },
                    |step: WalkStep<Value>| {
                        if matches!(step, WalkStep::Page(_)) && !gate.take() {
                            return Err(WALK_STOPPED.to_owned());
                        }
                        sender.send(step).map_err(|_| WALK_STOPPED.to_owned())
                    },
                )
                .await;
                drop(sender);
                walked
            }
        };
        let consumer = async {
            let mut part = SongWalk::new(context.candidates.len());
            while let Some(step) = receiver.recv().await {
                match step {
                    WalkStep::Restart => part = SongWalk::new(context.candidates.len()),
                    WalkStep::Page(rows) => {
                        let done = match list {
                            NativeList::Albums => {
                                part.albums_page(rows, context.navidrome_library_id);
                                Ok(())
                            }
                            NativeList::Songs | NativeList::Missing => {
                                self.process_page(list, rows, context, known, &mut part).await
                            }
                        };
                        gate.done();
                        if let Err(error) = done {
                            gate.close();
                            return Err(error);
                        }
                    }
                }
            }
            Ok(part)
        };
        let (walked, consumed) = tokio::join!(producer, consumer);
        let part = consumed?;
        Ok(match walked {
            Ok(_) => Ok(Some(part)),
            Err((failure, _)) => match &failure.kind {
                FailureKind::Refused {
                    start: 0,
                    status: 404 | 405 | 501,
                    ..
                } if list == NativeList::Missing => Ok(None),
                FailureKind::NoSignIn => Err(Skip::NoIdentity),
                _ => Err(Skip::Walk {
                    list: list.path(),
                    error: failure.to_string(),
                }),
            },
        })
    }

    /// Compares one page of songs with Octo's rows, tests the album rules on it, and keeps what
    /// adoption needs.
    async fn process_page(
        &self,
        list: NativeList,
        rows: Vec<Value>,
        context: &Arc<WalkContext>,
        known: &HashSet<String>,
        part: &mut SongWalk,
    ) -> Result<(), SyncError> {
        let mut placed: Vec<Placed> = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some(library_id) = row.get("libraryId").and_then(Value::as_i64)
                && library_id != context.navidrome_library_id
            {
                part.other_library += 1;
                continue;
            }
            let Some(id) = row
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
            else {
                part.outside_root.add(|| "a row with no id".to_owned());
                continue;
            };
            if list == NativeList::Missing && known.contains(&id) {
                continue;
            }
            part.ids.insert(id.clone());
            part.rows += 1;
            let missing =
                list == NativeList::Missing || row.get("missing").and_then(Value::as_bool) == Some(true);
            if missing {
                part.missing_rows += 1;
            }
            let path = row.get("path").and_then(Value::as_str).unwrap_or("");
            let library_path = row
                .get("libraryPath")
                .and_then(Value::as_str)
                .filter(|folder| !folder.is_empty())
                .or(context.library_path.as_deref())
                .unwrap_or("");
            let relative = library_relative(path, library_path);
            let rel = match context.place(relative) {
                Place::At(rel) => rel,
                Place::Outside => {
                    part.outside_root.add(|| relative.to_owned());
                    continue;
                }
                Place::OddTwice => {
                    part.odd_names.add(|| relative.to_owned());
                    continue;
                }
            };
            let time = |key: &str| row.get(key).and_then(Value::as_str).and_then(parse_time_ms);
            let updated_ms = time("updatedAt").unwrap_or(0);
            let birth_ms = time("birthTime");
            let created_ms = time("createdAt");
            placed.push(Placed {
                id,
                navidrome_path: context.navidrome_path(&rel),
                rel,
                missing,
                updated_ms,
                birth_ms,
                created_ms,
                row,
            });
        }
        if placed.is_empty() {
            return Ok(());
        }
        let lib = context.lib;
        let paths: Vec<LibPath> = placed.iter().map(|placed| placed.rel.clone()).collect();
        let want_raw = !context.candidates.is_empty();
        let sides = self
            .look(move |conn| Ok(octo_sides(conn, lib, &paths, want_raw)?))
            .await?;
        let mut tests: Vec<(String, LibPath, String)> = Vec::new();
        for (placed, side) in placed.into_iter().zip(sides) {
            let Placed {
                id,
                rel,
                navidrome_path,
                missing,
                updated_ms,
                birth_ms,
                created_ms,
                row,
            } = placed;
            let Some(side) = side else {
                part.navidrome_only.add(|| rel.display().into_owned());
                let insert = facts_from_row(
                    &row,
                    &navidrome_path,
                    context.navidrome_library_id,
                    &context.rules_now,
                );
                part.songs.push(NdSong {
                    id,
                    rel_path: rel,
                    missing,
                    updated_ms,
                    birth_ms,
                    created_ms,
                    insert: Some(Box::new(insert)),
                });
                continue;
            };
            if side.present {
                part.seen.insert(side.sk);
            }
            if side.present && !missing {
                if !context.rescanned.row(updated_ms) {
                    part.not_rescanned += 1;
                } else {
                    let shown = rel.display();
                    if side.derive_key != context.derive_key {
                        part.not_rederived += 1;
                    } else {
                        let octo = reports::octo_json(&OctoSong {
                            facts: &side.facts,
                            album_id: &side.album_id,
                            folder_id: &side.folder_id,
                            size: side.size,
                            credits: &side.credits,
                            genres: &side.genres,
                        });
                        let birth = (side.created_source == CreatedSource::Birth)
                            .then(|| (side.birth_utc, row.get("birthTime").and_then(Value::as_str)));
                        part.tally
                            .compare(side.sk, side.generation, &shown, &octo, &row, birth);
                    }
                    let navidrome_album = row.get("albumId").and_then(Value::as_str).unwrap_or("");
                    if !navidrome_album.is_empty() {
                        if let Some(ak) = side.album_fk {
                            *part
                                .album_votes
                                .entry(navidrome_album.to_owned())
                                .or_default()
                                .entry(ak)
                                .or_default() += 1;
                        }
                        if !side.raw_cut
                            && let Some(raw) = &side.raw
                        {
                            tests.push((raw.clone(), navidrome_path.clone(), navidrome_album.to_owned()));
                        }
                    }
                    if let Some(participants) = row.get("participants") {
                        pair_artists(
                            participants,
                            &side.credits,
                            &mut part.artist_votes,
                            &mut part.artists_unpaired,
                            &shown,
                        );
                    }
                }
            }
            part.songs.push(NdSong {
                id,
                rel_path: rel,
                missing,
                updated_ms,
                birth_ms,
                created_ms,
                insert: None,
            });
        }
        if !tests.is_empty() {
            let context = Arc::clone(context);
            let (counts, tested) = tokio::task::spawn_blocking(move || rule_counts(&context, &tests))
                .await
                .map_err(|error| SyncError::Task(error.to_string()))?;
            for (total, count) in part.rule_counts.iter_mut().zip(counts) {
                *total += count;
            }
            part.rule_songs += tested;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "navidrome_walk_tests.rs"]
mod tests;
