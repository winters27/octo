//! How the library server groups songs into albums, and whether giving one song another song's
//! album tags makes the two one album there.
//!
//! Navidrome names an album by an id built from a list of tag fields (`PID.Album`): the first
//! field that has a value wins, and a field's attributes are joined and hashed. [`classify`]
//! reads that setting, [`predict`] runs the same rule over two songs as they would be after a
//! join, and [`AlbumRuleReader`] holds the setting as the server reports it. Where the setting
//! cannot be read, it holds what the library itself has shown: rows of a still read, and joins
//! Octo made that Navidrome has read since. Yes or No is only ever claimed from one of those.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use octo_core::common::Clock;
use octo_core::json::datetime;
use octo_core::library::generated_playlist_service::dotnet_ticks;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::album_ownership::LibraryAlbumIndex;
use super::quality_upgrade_worker::LibrarySongRow;
use crate::services::state_file;
use crate::services::subsonic::navidrome_version::ServerInfo;

/// Navidrome's default `PID.Album`.
pub const DEFAULT_ALBUM_PID: &str = "musicbrainz_albumid|albumartistid,album,albumversion,releasedate";

/// The first Navidrome with a `PID.Album` setting. An older one reads as
/// [`SettingRead::Unknown`]: no claim is made for it, from a setting or from what it shows.
const PID_NAVIDROME: (u32, u32, u32) = (0, 55, 0);

/// The tags that belong to one track and never to the album it is on. Whatever else two songs'
/// tag maps hold must agree for evidence to say two songs would be one album.
pub const PER_TRACK_TAGS: &[&str] = &[
    "title",
    "titlesort",
    "artist",
    "artists",
    "artistsort",
    "artistssort",
    "tracknumber",
    "tracktotal",
    "discnumber",
    "disctotal",
    "discsubtitle",
    "musicbrainz_trackid",
    "musicbrainz_recordingid",
    "musicbrainz_artistid",
    "isrc",
    "lyrics",
    "comment",
    "bpm",
    "encodedby",
    "encodersettings",
    "key",
    "work",
    "musicbrainz_workid",
    "movement",
    "movementname",
    "movementtotal",
    "subtitle",
    "language",
    "musicbrainz_discid",
];

/// The tags a join copies from the lead onto the song it moves, besides the columns.
const JOIN_COPIED_TAGS: &[&str] = &[
    "album",
    "albumartist",
    "albumartists",
    "albumversion",
    "releasedate",
    "compilation",
    "date",
    "year",
];

/// Times are compared at this many 100 ns ticks (one second): what the library's mount keeps, and
/// the time Octo stamps its own writes at.
const STAMP_TICKS: i64 = 10_000_000;

/// How many joins are remembered as already counted.
const MEMO_LIMIT: usize = 20_000;

/// How often the boot read looks for an admin sign-in.
const BOOT_LOOK_EVERY: Duration = Duration::from_secs(5);
// ---- the setting ---------------------------------------------------------------------------

/// What one album key is made of by the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Grouping {
    /// The album's tags decide; songs in other folders join the album.
    Tags,
    /// The folder decides too; songs in other folders stay apart.
    Folder,
}

/// One attribute of a `PID.Album` field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecAttr {
    Folder,
    AlbumArtistId,
    Album,
    AlbumVersion,
    ReleaseDate,
    MbzAlbumId,
    Compilation,
    /// Any other tag. A field holding one cannot be worked out without the file's own tags.
    Other(String),
}

/// A `PID.Album` setting: fields in order (separated by `|`), each a list of attributes
/// (separated by `,`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumSpec {
    pub fields: Vec<Vec<SpecAttr>>,
}

/// Reads a `PID.Album` setting.
pub fn classify(spec: &str) -> AlbumSpec {
    AlbumSpec {
        fields: spec
            .split('|')
            .map(|field| field.split(',').map(attribute).collect())
            .collect(),
    }
}

fn attribute(name: &str) -> SpecAttr {
    let name = name.trim().to_lowercase();
    match name.as_str() {
        "folder" => SpecAttr::Folder,
        "albumartistid" => SpecAttr::AlbumArtistId,
        "album" => SpecAttr::Album,
        "albumversion" => SpecAttr::AlbumVersion,
        "releasedate" => SpecAttr::ReleaseDate,
        "musicbrainz_albumid" => SpecAttr::MbzAlbumId,
        "compilation" => SpecAttr::Compilation,
        _ => SpecAttr::Other(name),
    }
}

impl AlbumSpec {
    /// Whether any field holds the MusicBrainz release id, so that writing one can matter.
    fn holds_release_id(&self) -> bool {
        self.fields
            .iter()
            .any(|field| field.contains(&SpecAttr::MbzAlbumId))
    }
}

/// What Octo knows of how one library groups albums.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryRule {
    /// The server's own setting.
    Spec(AlbumSpec),
    /// What the library itself has shown, for songs with and without a release id.
    Seen {
        with_release: Option<Grouping>,
        without_release: Option<Grouping>,
    },
    Unknown,
}

/// Where a rule came from. Only a setting or proven evidence may be claimed in words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleSource {
    Setting,
    Evidence,
    None,
}

/// Whether a join makes two songs one album.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Merge {
    Yes,
    No,
    Unknown,
}

impl Merge {
    pub fn name(self) -> &'static str {
        match self {
            Merge::Yes => "yes",
            Merge::No => "no",
            Merge::Unknown => "unknown",
        }
    }

    /// The wire word read back; anything else is unknown.
    pub fn from_name(name: &str) -> Merge {
        match name {
            "yes" => Merge::Yes,
            "no" => Merge::No,
            _ => Merge::Unknown,
        }
    }
}

/// Why two songs still show apart after a join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeReason {
    /// The server groups albums by folder, and the songs are in different folders.
    Folder,
    /// The same, and no release id could change that.
    FolderOnly,
    /// The songs carry different MusicBrainz release ids, or one carries one.
    ReleaseIds,
    /// The songs are in different libraries.
    Libraries,
}

impl MergeReason {
    pub fn name(self) -> &'static str {
        match self {
            MergeReason::Folder => "folder",
            MergeReason::FolderOnly => "folderOnly",
            MergeReason::ReleaseIds => "releaseIds",
            MergeReason::Libraries => "libraries",
        }
    }

    /// The wire word read back, or None for a word this version does not know.
    pub fn from_name(name: &str) -> Option<MergeReason> {
        match name {
            "folder" => Some(MergeReason::Folder),
            "folderOnly" => Some(MergeReason::FolderOnly),
            "releaseIds" => Some(MergeReason::ReleaseIds),
            "libraries" => Some(MergeReason::Libraries),
            _ => None,
        }
    }
}

// ---- one song as a join sees it ------------------------------------------------------------

/// The columns of Navidrome's song row that hold album-level facts besides the tag map. The
/// album artist's MusicBrainz id is not one: Navidrome's song row does not carry it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct AlbumColumns {
    pub album: String,
    pub album_artist: String,
    pub catalog_num: String,
    pub original_date: String,
    pub release_date: String,
    pub date: String,
    pub mbz_release_group_id: String,
    pub sort_album_name: String,
    pub sort_album_artist_name: String,
    pub compilation: bool,
}

/// One tag of an album level: its name and its values.
type LevelTag = (Box<str>, Box<[Box<str>]>);

/// What a song says about its album: the album-level columns of its row, and the tags of its tag
/// map that are not per track, sorted by name. Two songs agree on everything album-level when
/// their album levels are equal; the rows of one album share one copy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct AlbumLevel {
    pub columns: AlbumColumns,
    tags: Box<[LevelTag]>,
}

impl AlbumLevel {
    /// The album level of `columns` and a tag map; the per-track tags are left out.
    pub fn new(columns: AlbumColumns, tags: impl IntoIterator<Item = (String, Vec<String>)>) -> AlbumLevel {
        let mut kept: Vec<LevelTag> = tags
            .into_iter()
            .filter(|(key, _)| !PER_TRACK_TAGS.contains(&key.as_str()))
            .map(|(key, values)| {
                (
                    key.into_boxed_str(),
                    values.into_iter().map(String::into_boxed_str).collect(),
                )
            })
            .collect();
        kept.sort_by(|a, b| a.0.cmp(&b.0));
        kept.dedup_by(|later, earlier| later.0 == earlier.0);
        AlbumLevel {
            columns,
            tags: kept.into_boxed_slice(),
        }
    }

    /// The values of one album-level tag.
    pub fn tag(&self, key: &str) -> Option<&[Box<str>]> {
        self.tags
            .binary_search_by(|(known, _)| (**known).cmp(key))
            .ok()
            .map(|at| &*self.tags[at].1)
    }

    /// Every album-level tag, by name.
    pub fn tags(&self) -> impl Iterator<Item = (&str, &[Box<str>])> {
        self.tags.iter().map(|(key, values)| (&**key, &**values))
    }

    /// Sets one tag's values, or takes the tag away with None. A per-track tag is never kept.
    pub fn set_tag(&mut self, key: &str, values: Option<Vec<String>>) {
        let mut tags: Vec<LevelTag> = std::mem::take(&mut self.tags).into_vec();
        tags.retain(|(known, _)| &**known != key);
        if let Some(values) = values
            && !PER_TRACK_TAGS.contains(&key)
        {
            tags.push((
                key.into(),
                values.into_iter().map(String::into_boxed_str).collect(),
            ));
            tags.sort_by(|a, b| a.0.cmp(&b.0));
        }
        self.tags = tags.into_boxed_slice();
    }

    /// Whether two shared album levels are the same, by address first.
    pub fn same(a: &Arc<AlbumLevel>, b: &Arc<AlbumLevel>) -> bool {
        Arc::ptr_eq(a, b) || a == b
    }
}

/// One song's values for the question "would these two be one album?". `library_id`, `dir` and
/// `album_id` come from the song's file or its row; the rest are the values the song has (or
/// would have, for the song a join changes: see [`JoinSide::after_join`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JoinSide {
    pub library_id: Option<i64>,
    /// Navidrome's own folder of the file.
    pub dir: Option<String>,
    /// The MusicBrainz release id the song carries (its `musicbrainz_albumid` tag), if any.
    pub album_id: Option<String>,
    pub album_version: Option<String>,
    pub release_date: Option<String>,
    pub compilation: bool,
    pub album_level: AlbumLevel,
    /// The song's own disc, and the `disctotal` tag: they belong to each track.
    pub disc_number: Option<i32>,
    pub disc_total: Option<i32>,
}

impl JoinSide {
    /// A song as its row in Navidrome's song list shows it.
    pub fn from_row(row: &LibrarySongRow) -> JoinSide {
        JoinSide {
            library_id: row.library_id,
            dir: dir_of(&row.path),
            album_id: row.release_id.clone().filter(|id| !id.trim().is_empty()),
            album_version: row.album_version.clone(),
            release_date: row.release_date.clone(),
            compilation: row.album_level.columns.compilation,
            album_level: (*row.album_level).clone(),
            disc_number: row.disc,
            disc_total: row.disc_total,
        }
    }

    /// This song after a join onto `lead`: the album, album artists, version, release date,
    /// compilation flag and year of the lead, and its own folder, release id and track tags.
    pub fn after_join(&self, lead: &JoinSide) -> JoinSide {
        let mut next = self.clone();
        next.album_version = lead.album_version.clone();
        next.release_date = lead.release_date.clone();
        next.compilation = lead.compilation;
        let mut level = AlbumLevel {
            columns: AlbumColumns {
                album: lead.album_level.columns.album.clone(),
                album_artist: lead.album_level.columns.album_artist.clone(),
                release_date: lead.album_level.columns.release_date.clone(),
                date: lead.album_level.columns.date.clone(),
                compilation: lead.album_level.columns.compilation,
                ..self.album_level.columns.clone()
            },
            tags: self.album_level.tags.clone(),
        };
        for key in JOIN_COPIED_TAGS {
            let values = lead
                .album_level
                .tag(key)
                .map(|values| values.iter().map(|value| value.to_string()).collect());
            level.set_tag(key, values);
        }
        next.album_level = level;
        next
    }
}

/// The folder of a Navidrome path, as Go's `filepath.Dir` names it ("." for a bare file name),
/// or None for an empty path.
pub fn dir_of(path: &str) -> Option<String> {
    dir_str(path).map(str::to_string)
}

fn dir_str(path: &str) -> Option<&str> {
    if path.is_empty() {
        return None;
    }
    Some(match path.rfind(['/', '\\']) {
        Some(0) => &path[..1],
        Some(at) => &path[..at],
        None => ".",
    })
}

// ---- the prediction ------------------------------------------------------------------------

/// Whether `lead` and `target`, the target as it is after the join, would be one album, and why
/// not when they would not.
///
/// Different libraries are a fact of the rows and answered at once. Otherwise Yes or No is
/// claimed only from `source` Setting (the server's own `PID.Album`, run over both songs) or
/// Evidence (what the library has shown); with none the answer is Unknown, and so it is
/// wherever the answer depends on something Octo cannot see.
pub fn predict(
    rule: &LibraryRule,
    source: RuleSource,
    lead: &JoinSide,
    target: &JoinSide,
) -> (Merge, Option<MergeReason>) {
    match (lead.library_id, target.library_id) {
        (Some(a), Some(b)) if a != b => return (Merge::No, Some(MergeReason::Libraries)),
        (Some(_), None) | (None, Some(_)) => return (Merge::Unknown, None),
        _ => {}
    }
    match (rule, source) {
        (_, RuleSource::None) => (Merge::Unknown, None),
        (LibraryRule::Spec(spec), _) => predict_spec(spec, lead, target),
        (
            LibraryRule::Seen {
                with_release,
                without_release,
            },
            RuleSource::Evidence,
        ) => predict_seen(*with_release, *without_release, lead, target),
        _ => (Merge::Unknown, None),
    }
}

/// What a value of one attribute is for one song.
enum AttrValue {
    Known(String),
    Empty,
    /// A value the song has but Octo cannot read (a folder it does not know).
    Unresolved,
}

/// The field of the spec a song's id is made of, and the values it joins.
struct Chosen {
    field: usize,
    values: Vec<Option<String>>,
}

/// Navidrome's text folding for the album and the album artist.
fn fold(text: &str) -> String {
    text.trim().to_lowercase()
}

fn value_of(attr: &SpecAttr, side: &JoinSide) -> AttrValue {
    let plain = |text: Option<&str>| match text.filter(|text| !text.is_empty()) {
        Some(text) => AttrValue::Known(text.to_string()),
        None => AttrValue::Empty,
    };
    match attr {
        SpecAttr::Folder => match &side.dir {
            Some(dir) => AttrValue::Known(dir.clone()),
            None => AttrValue::Unresolved,
        },
        // The id of the album artist is a hash, which is never empty.
        SpecAttr::AlbumArtistId => {
            AttrValue::Known(format!("artist:{}", fold(&side.album_level.columns.album_artist)))
        }
        SpecAttr::Album => plain(Some(fold(&side.album_level.columns.album).as_str())),
        SpecAttr::AlbumVersion => plain(side.album_version.as_deref()),
        SpecAttr::ReleaseDate => plain(side.release_date.as_deref()),
        SpecAttr::MbzAlbumId => plain(side.album_id.as_deref()),
        SpecAttr::Compilation => plain(side.compilation.then_some("1")),
        SpecAttr::Other(_) => AttrValue::Unresolved,
    }
}

/// The first field with a value, as Navidrome walks them; None when it cannot be told.
fn chosen(spec: &AlbumSpec, side: &JoinSide) -> Option<Chosen> {
    for (field, attrs) in spec.fields.iter().enumerate() {
        if attrs.iter().any(|attr| matches!(attr, SpecAttr::Other(_))) {
            return None;
        }
        let values: Vec<AttrValue> = attrs.iter().map(|attr| value_of(attr, side)).collect();
        if values.iter().any(|value| matches!(value, AttrValue::Unresolved)) {
            return None;
        }
        if values.iter().any(|value| matches!(value, AttrValue::Known(_))) {
            return Some(Chosen {
                field,
                values: values
                    .into_iter()
                    .map(|value| match value {
                        AttrValue::Known(text) => Some(text),
                        _ => None,
                    })
                    .collect(),
            });
        }
    }
    None
}

fn predict_spec(spec: &AlbumSpec, lead: &JoinSide, target: &JoinSide) -> (Merge, Option<MergeReason>) {
    let (Some(a), Some(b)) = (chosen(spec, lead), chosen(spec, target)) else {
        return (Merge::Unknown, None);
    };
    if a.field == b.field && a.values == b.values {
        return (Merge::Yes, None);
    }
    let attrs = &spec.fields[a.field.min(b.field)];
    let reason = if a.field == b.field {
        let differing: Vec<&SpecAttr> = attrs
            .iter()
            .zip(a.values.iter().zip(&b.values))
            .filter(|(_, (x, y))| x != y)
            .map(|(attr, _)| attr)
            .collect();
        if differing.contains(&&SpecAttr::Folder) {
            Some(MergeReason::Folder)
        } else if differing.contains(&&SpecAttr::MbzAlbumId) {
            Some(MergeReason::ReleaseIds)
        } else {
            None
        }
    } else if attrs.contains(&SpecAttr::MbzAlbumId) && lead.album_id.is_some() != target.album_id.is_some() {
        Some(MergeReason::ReleaseIds)
    } else {
        None
    };
    match reason {
        Some(MergeReason::Folder) if !spec.holds_release_id() => (Merge::No, Some(MergeReason::FolderOnly)),
        Some(reason) => (Merge::No, Some(reason)),
        None => (Merge::Unknown, None),
    }
}

fn predict_seen(
    with_release: Option<Grouping>,
    without_release: Option<Grouping>,
    lead: &JoinSide,
    target: &JoinSide,
) -> (Merge, Option<MergeReason>) {
    let grouping = match (lead.album_id.as_deref(), target.album_id.as_deref()) {
        (Some(a), Some(b)) if a == b => with_release,
        (None, None) => without_release,
        // One carries an id and the other not, or the ids differ: whether that keeps them apart
        // depends on a setting that has not been seen.
        _ => None,
    };
    let Some(grouping) = grouping else {
        return (Merge::Unknown, None);
    };
    let same_inputs = lead.album_level == target.album_level;
    match grouping {
        Grouping::Tags if same_inputs => (Merge::Yes, None),
        Grouping::Tags => (Merge::Unknown, None),
        Grouping::Folder => match (&lead.dir, &target.dir) {
            (Some(a), Some(b)) if a != b => (Merge::No, Some(MergeReason::Folder)),
            (Some(_), Some(_)) if same_inputs => (Merge::Yes, None),
            _ => (Merge::Unknown, None),
        },
    }
}

/// What the wire says the library's rule is for a tags-only join of songs with no album version
/// and no release id: `"tags"`, `"folder"`, `"folderOnly"` or `"unknown"`. None when no rule is
/// read; a rule seen from the library only is `"unknown"`.
pub fn album_rule_wire(rule: &LibraryRule, source: RuleSource) -> Option<&'static str> {
    match (rule, source) {
        (_, RuleSource::None) => None,
        (LibraryRule::Spec(spec), RuleSource::Setting) => Some(spec_class(spec)),
        _ => Some("unknown"),
    }
}

fn spec_class(spec: &AlbumSpec) -> &'static str {
    for attrs in &spec.fields {
        if attrs.iter().any(|attr| matches!(attr, SpecAttr::Other(_))) {
            return "unknown";
        }
        let valued = attrs
            .iter()
            .any(|attr| matches!(attr, SpecAttr::Folder | SpecAttr::AlbumArtistId | SpecAttr::Album));
        if !valued {
            continue;
        }
        return match (attrs.contains(&SpecAttr::Folder), spec.holds_release_id()) {
            (false, _) => "tags",
            (true, true) => "folder",
            (true, false) => "folderOnly",
        };
    }
    "unknown"
}

/// Whether a row's `updatedAt` is the time a file was last written, given as .NET ticks: the
/// proof that Navidrome has read that write.
pub fn updated_at_is(updated_at: Option<&str>, write_ticks: i64) -> bool {
    updated_at
        .and_then(datetime::parse_utc)
        .is_some_and(|time| dotnet_ticks(time) / STAMP_TICKS == write_ticks / STAMP_TICKS)
}

/// .NET ticks in one second.
const SECOND_TICKS: i64 = 10_000_000;

/// Whether a row's `updatedAt` falls in a later second than a file's write, given as .NET ticks.
pub fn updated_after(updated_at: Option<&str>, write_ticks: i64) -> bool {
    updated_at
        .and_then(datetime::parse_utc)
        .is_some_and(|time| dotnet_ticks(time) / SECOND_TICKS > write_ticks / SECOND_TICKS)
}

// ---- what a read of the settings found -----------------------------------------------------

/// The setting as Navidrome reports it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Setting {
    /// Each library's own `pidAlbum`, where Navidrome lists one. Navidrome 0.64.2 lists none, so
    /// there every library takes `global`.
    pub libraries: Vec<(i64, Option<String>)>,
    /// The server-wide `PID.Album`, or the old default.
    pub global: Option<String>,
}

impl Setting {
    /// The spec text that rules a library; with no library named, the one every library shares.
    fn spec_for(&self, library: Option<i64>) -> Option<String> {
        let own = |id: i64| {
            self.libraries
                .iter()
                .find(|(known, _)| *known == id)
                .and_then(|(_, spec)| spec.clone())
                .filter(|spec| !spec.trim().is_empty())
                .or_else(|| self.global.clone().filter(|spec| !spec.trim().is_empty()))
        };
        match library {
            Some(id) => own(id),
            None => {
                let mut all: BTreeSet<Option<String>> =
                    self.libraries.iter().map(|(id, _)| own(*id)).collect();
                if self.libraries.is_empty() {
                    all.insert(self.global.clone().filter(|spec| !spec.trim().is_empty()));
                }
                match all.len() {
                    1 => all.into_iter().next().flatten(),
                    _ => None,
                }
            }
        }
    }

    /// Whether the setting rules the library of every one of these rows, so they can show
    /// nothing new: a server-wide setting rules them all.
    fn rules_every_library(&self, rows: &[Arc<LibrarySongRow>]) -> bool {
        if self.global.as_ref().is_some_and(|spec| !spec.trim().is_empty()) {
            return true;
        }
        let libraries: BTreeSet<i64> = rows
            .iter()
            .map(|row| row.library_id.unwrap_or(NO_LIBRARY))
            .collect();
        libraries
            .into_iter()
            .all(|library| self.spec_for(Some(library)).is_some())
    }
}

/// How one read of the settings ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingRead {
    /// No Navidrome address or admin sign-in yet. Not remembered: asked again once there is.
    NoIdentity,
    /// Navidrome refused (401, 403, 404): nothing to read until a fresh Library health read.
    Refused,
    /// Too slow, an error or a connection that failed: the last good setting is kept.
    Down,
    /// A Navidrome older than 0.55, which has no `PID.Album`: no claim is made for it, from a
    /// setting or from what its library shows, until a later read finds a newer server.
    Unknown,
    Read(Setting),
}

/// Where the reader gets the setting from. The server's own is [`NavidromeRuleSettings`]; tests
/// answer from a script.
pub trait RuleSettings: Send + Sync {
    /// Whether a read can be tried at all (an address and an admin sign-in exist).
    fn ready(&self) -> bool;
    fn read(&self) -> BoxFuture<'static, SettingRead>;
}

/// `config.PID.Album` in Navidrome's settings answer (`/api/config/config`), found by name in
/// any case; None when there is none.
pub fn config_pid_album(answer: &Value) -> Option<String> {
    fn field<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
        value
            .as_object()?
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }
    let config = field(answer, "config").unwrap_or(answer);
    let spec = field(field(config, "PID")?, "Album")?.as_str()?.trim();
    (!spec.is_empty()).then(|| spec.to_string())
}

/// Why one of Navidrome's answers could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadFailure {
    NoIdentity,
    Refused,
    Down,
}

/// Puts the two answers (the libraries and the settings page) and the server's version together.
/// A Navidrome older than 0.55 is Unknown whatever it answered, never the default. From 0.55 on,
/// two refusals are Refused, and one answer is enough for a read.
pub fn combine(
    libraries: Result<Vec<(i64, Option<String>)>, ReadFailure>,
    config: Result<Option<String>, ReadFailure>,
    version: Option<(u32, u32, u32)>,
) -> SettingRead {
    if let (Err(a), Err(b)) = (&libraries, &config) {
        match (a, b) {
            (ReadFailure::Down, _) | (_, ReadFailure::Down) => return SettingRead::Down,
            (ReadFailure::NoIdentity, _) | (_, ReadFailure::NoIdentity) => return SettingRead::NoIdentity,
            _ => {}
        }
    }
    if version.is_some_and(|version| version < PID_NAVIDROME) {
        return SettingRead::Unknown;
    }
    if libraries.is_err() && config.is_err() {
        return SettingRead::Refused;
    }
    SettingRead::Read(Setting {
        libraries: libraries.unwrap_or_default(),
        global: config.ok().flatten(),
    })
}

/// A way to ask who answers a ping, for the version.
pub type ServerInfoFn = Arc<dyn Fn() -> BoxFuture<'static, Option<ServerInfo>> + Send + Sync>;

/// The setting read from Navidrome: each library's `pidAlbum` through the identity service, the
/// server-wide `PID.Album` through the admin settings page, and the version from a ping.
pub struct NavidromeRuleSettings {
    identity: crate::services::subsonic::NavidromeIdentityService,
    admin: Arc<crate::services::family::NavidromeAdmin>,
    server: ServerInfoFn,
}

impl NavidromeRuleSettings {
    pub fn new(
        identity: crate::services::subsonic::NavidromeIdentityService,
        admin: Arc<crate::services::family::NavidromeAdmin>,
        server: ServerInfoFn,
    ) -> Self {
        NavidromeRuleSettings {
            identity,
            admin,
            server,
        }
    }
}

impl RuleSettings for NavidromeRuleSettings {
    fn ready(&self) -> bool {
        self.identity.has_admin_identity()
    }

    fn read(&self) -> BoxFuture<'static, SettingRead> {
        let identity = self.identity.clone();
        let admin = Arc::clone(&self.admin);
        let server = Arc::clone(&self.server);
        async move {
            let libraries = identity
                .read_library_pids()
                .await
                .map(|libraries| {
                    libraries
                        .into_iter()
                        .map(|library| (library.id, library.pid_album))
                        .collect()
                })
                .map_err(ReadFailure::from);
            let config = admin
                .server_config()
                .await
                .map(|answer| config_pid_album(&answer))
                .map_err(ReadFailure::from);
            let version = match &config {
                Ok(Some(_)) => None,
                _ => server().await.and_then(|info| info.version()),
            };
            combine(libraries, config, version)
        }
        .boxed()
    }
}

impl From<crate::services::subsonic::LibraryReadFailure> for ReadFailure {
    fn from(failure: crate::services::subsonic::LibraryReadFailure) -> Self {
        use crate::services::subsonic::LibraryReadFailure as Failure;
        match failure {
            Failure::NoIdentity => ReadFailure::NoIdentity,
            Failure::Refused => ReadFailure::Refused,
            Failure::Down => ReadFailure::Down,
        }
    }
}

impl From<crate::services::family::navidrome_admin::AdminError> for ReadFailure {
    fn from(error: crate::services::family::navidrome_admin::AdminError) -> Self {
        use crate::services::family::navidrome_admin::AdminError;
        match error {
            AdminError::NoServer | AdminError::NoIdentity => ReadFailure::NoIdentity,
            AdminError::Status {
                status: 401 | 403 | 404,
                ..
            } => ReadFailure::Refused,
            AdminError::Status { .. } | AdminError::Http(_) => ReadFailure::Down,
        }
    }
}

// ---- Octo's own joins ----------------------------------------------------------------------

/// A file's size and last write time, as the edit journal stamps a file it wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileStamp {
    pub size: i64,
    pub write_ticks: i64,
}

/// One join Octo made, as far as the journal can say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinRecord {
    pub entry_id: String,
    pub lead_id: String,
    pub lead_stamp: FileStamp,
    pub target_id: String,
    pub target_stamp: FileStamp,
    /// The entry is not undone, both files still carry the stamps the journal holds, and the
    /// album-level tags written in them are equal.
    pub holds: bool,
}

/// Octo's joins that can still be told apart from later edits. An implementation answers from
/// what it has already worked out: the reader asks on every still read.
pub trait JoinSource: Send + Sync {
    fn joins(&self) -> Vec<JoinRecord>;
}

// ---- the reader ----------------------------------------------------------------------------

type Reading = Shared<BoxFuture<'static, ()>>;

/// What was seen of one library: the grouping for songs with and without a release id.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Seen {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    with_release: Option<Grouping>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    without_release: Option<Grouping>,
}

/// `<config>/album-rules.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    #[serde(default)]
    libraries: BTreeMap<String, Seen>,
}

/// What the library showed, kept in memory and in its file. One writer: [`AlbumRuleReader::observe`].
struct Store {
    path: Option<PathBuf>,
    libraries: BTreeMap<i64, Seen>,
    /// The file could not be read at boot (an IO error, not a damaged file): it is read again
    /// before the next save, and never written over while it cannot be.
    boot_failed: bool,
}

impl Store {
    fn load(path: Option<PathBuf>) -> Store {
        let mut store = Store {
            path,
            libraries: BTreeMap::new(),
            boot_failed: false,
        };
        store.read_file();
        store
    }

    fn read_file(&mut self) {
        let Some(path) = self.path.clone() else {
            return;
        };
        match state_file::read_text(&path) {
            Ok(None) => self.boot_failed = false,
            Ok(Some(text)) => {
                self.boot_failed = false;
                match serde_json::from_str::<Option<Saved>>(&text) {
                    Ok(saved) => {
                        for (key, seen) in saved.unwrap_or_default().libraries {
                            if let Ok(id) = key.parse::<i64>() {
                                self.libraries.entry(id).or_insert(seen);
                            }
                        }
                    }
                    Err(e) => warn!("album rules could not be read, starting empty: {e}"),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                self.boot_failed = false;
                warn!("album rules could not be read, starting empty: {e}");
            }
            Err(e) => {
                self.boot_failed = true;
                warn!("album rules could not be read, keeping what is seen in memory only: {e}");
            }
        }
    }

    fn save(&mut self) {
        let Some(path) = self.path.clone() else {
            return;
        };
        if self.boot_failed {
            self.read_file();
            if self.boot_failed {
                return;
            }
        }
        let saved = Saved {
            libraries: self
                .libraries
                .iter()
                .map(|(id, seen)| (id.to_string(), seen.clone()))
                .collect(),
        };
        let text = serde_json::to_string_pretty(&saved).unwrap_or_default();
        if let Err(e) = state_file::save_atomic(&path, &text) {
            warn!("album rules could not be saved: {e}");
        }
    }
}

/// How long things wait and back off. Settable for tests.
struct Timing {
    config_wait: Duration,
    backoff: TimeDelta,
    reuse: TimeDelta,
}

#[derive(Default)]
struct Cache {
    good: Option<Setting>,
    read_at: Option<DateTime<Utc>>,
    /// Navidrome refused the read: nothing more is asked until a fresh Library health read.
    refused: bool,
    retry_at: Option<DateTime<Utc>>,
    reading: Option<Reading>,
    /// A fresh Library health read asked for the setting again.
    stale: bool,
    /// The last read found a Navidrome older than 0.55: no rule is claimed and nothing is learned.
    predates: bool,
}

type Memo = (String, FileStamp, FileStamp);

#[derive(Default)]
struct BoundedMemo {
    set: HashSet<Memo>,
    order: VecDeque<Memo>,
}

impl BoundedMemo {
    fn contains(&self, key: &Memo) -> bool {
        self.set.contains(key)
    }

    fn insert(&mut self, key: Memo) {
        if self.set.insert(key.clone()) {
            self.order.push_back(key);
            while self.order.len() > MEMO_LIMIT {
                if let Some(oldest) = self.order.pop_front() {
                    self.set.remove(&oldest);
                }
            }
        }
    }
}

struct Inner {
    fixed: Mutex<Option<(LibraryRule, RuleSource)>>,
    settings: Option<Arc<dyn RuleSettings>>,
    clock: Clock,
    timing: Mutex<Timing>,
    cache: Mutex<Cache>,
    store: Mutex<Store>,
    joins: Mutex<Option<Arc<dyn JoinSource>>>,
    memo: Mutex<BoundedMemo>,
    /// How many times evidence was worked out from a read (tests).
    #[cfg(test)]
    evidence_built: std::sync::atomic::AtomicUsize,
}

/// How each library of the server groups albums, as far as Octo can tell. Cheap to share.
pub struct AlbumRuleReader {
    inner: Arc<Inner>,
}

impl AlbumRuleReader {
    /// The reader of a running server: the setting from `settings`, what was seen kept in `path`.
    pub fn new(settings: Arc<dyn RuleSettings>, clock: Clock, path: Option<PathBuf>) -> Self {
        AlbumRuleReader {
            inner: Arc::new(Inner {
                fixed: Mutex::new(None),
                settings: Some(settings),
                clock,
                timing: Mutex::new(Timing {
                    config_wait: Duration::from_secs(5),
                    backoff: TimeDelta::minutes(1),
                    reuse: TimeDelta::minutes(30),
                }),
                cache: Mutex::new(Cache::default()),
                store: Mutex::new(Store::load(path)),
                joins: Mutex::new(None),
                memo: Mutex::new(BoundedMemo::default()),
                #[cfg(test)]
                evidence_built: std::sync::atomic::AtomicUsize::new(0),
            }),
        }
    }

    /// A reader that answers one rule for every library and asks nothing (tests).
    pub fn fixed(rule: LibraryRule, source: RuleSource) -> Self {
        AlbumRuleReader {
            inner: Arc::new(Inner {
                fixed: Mutex::new(Some((rule, source))),
                settings: None,
                clock: Clock::system(),
                timing: Mutex::new(Timing {
                    config_wait: Duration::from_secs(5),
                    backoff: TimeDelta::minutes(1),
                    reuse: TimeDelta::minutes(30),
                }),
                cache: Mutex::new(Cache::default()),
                store: Mutex::new(Store::load(None)),
                joins: Mutex::new(None),
                memo: Mutex::new(BoundedMemo::default()),
                #[cfg(test)]
                evidence_built: std::sync::atomic::AtomicUsize::new(0),
            }),
        }
    }

    /// A fixed reader's answer, changed (tests).
    pub fn set_fixed(&self, rule: LibraryRule, source: RuleSource) {
        *self.inner.fixed.lock() = Some((rule, source));
    }

    /// How long [`rules_waiting`](Self::rules_waiting) waits for a read that is going.
    pub fn set_config_wait(&self, wait: Duration) {
        self.inner.timing.lock().config_wait = wait;
    }

    /// How long a read that failed is left alone before the next try.
    pub fn set_backoff(&self, backoff: Duration) {
        self.inner.timing.lock().backoff = TimeDelta::from_std(backoff).unwrap_or(TimeDelta::minutes(1));
    }

    /// Octo's own joins, for the evidence they give.
    pub fn use_joins(&self, joins: Arc<dyn JoinSource>) {
        *self.inner.joins.lock() = Some(joins);
    }

    /// The rule for a library as far as it is known now. Never waits: a read of the setting that
    /// is due starts on its own, and the answer is what is known until it ends.
    pub fn rules(&self, library_id: Option<i64>) -> (LibraryRule, RuleSource) {
        if let Some(fixed) = self.inner.fixed.lock().clone() {
            return fixed;
        }
        self.start_read();
        self.resolve(library_id)
    }

    /// [`rules`](Self::rules) after the setting read that is going (or due) has ended, at most
    /// `config_wait`.
    pub async fn rules_waiting(&self, library_id: Option<i64>) -> (LibraryRule, RuleSource) {
        if let Some(fixed) = self.inner.fixed.lock().clone() {
            return fixed;
        }
        if let Some(reading) = self.start_read() {
            let wait = self.inner.timing.lock().config_wait;
            let _ = tokio::time::timeout(wait, reading).await;
        }
        self.resolve(library_id)
    }

    /// The read of the setting at boot: started as soon as an admin sign-in exists (looked for
    /// every few seconds until then), so an app's first question is answered from a warm cache.
    /// Ends once that read has, or when `stopping` fires.
    pub async fn read_at_boot(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        let Some(settings) = self.inner.settings.clone() else {
            return Ok(());
        };
        loop {
            if settings.ready() {
                if let Some(reading) = self.start_read() {
                    tokio::select! {
                        _ = reading => {}
                        _ = stopping.cancelled() => {}
                    }
                }
                return Ok(());
            }
            tokio::select! {
                _ = tokio::time::sleep(BOOT_LOOK_EVERY) => {}
                _ = stopping.cancelled() => return Ok(()),
            }
        }
    }

    /// A fresh Library health read asks the setting again, past a refusal and past its reuse time.
    pub fn refresh_on_fresh_read(&self) {
        if self.inner.settings.is_none() {
            return;
        }
        {
            let mut cache = self.inner.cache.lock();
            cache.stale = true;
            cache.refused = false;
            cache.retry_at = None;
        }
        self.start_read();
    }

    fn due(&self, cache: &Cache) -> bool {
        if cache.reading.is_some() || (cache.refused && !cache.stale) {
            return false;
        }
        let now = self.inner.clock.now();
        if cache.retry_at.is_some_and(|retry| now < retry) {
            return false;
        }
        match cache.read_at {
            None => true,
            Some(at) => cache.stale || now - at >= self.inner.timing.lock().reuse,
        }
    }

    /// The read going now, or a new one when one is due, or None when none is needed or none can
    /// be made (no admin sign-in: that is asked again as soon as there is one).
    fn start_read(&self) -> Option<Reading> {
        let settings = Arc::clone(self.inner.settings.as_ref()?);
        if !settings.ready() {
            return None;
        }
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let mut cache = self.inner.cache.lock();
        if let Some(reading) = &cache.reading {
            return Some(reading.clone());
        }
        if !self.due(&cache) {
            return None;
        }
        let inner = Arc::clone(&self.inner);
        let task = handle.spawn(async move {
            let found = settings.read().await;
            AlbumRuleReader { inner }.finish_read(found);
        });
        let reading: Reading = task.map(|_| ()).boxed().shared();
        cache.reading = Some(reading.clone());
        Some(reading)
    }

    fn finish_read(&self, found: SettingRead) {
        let now = self.inner.clock.now();
        let backoff = self.inner.timing.lock().backoff;
        let setting = {
            let mut cache = self.inner.cache.lock();
            cache.reading = None;
            match found {
                SettingRead::NoIdentity => return,
                SettingRead::Unknown => {
                    cache.good = None;
                    cache.predates = true;
                    cache.read_at = Some(now);
                    cache.refused = false;
                    cache.stale = false;
                    cache.retry_at = None;
                    return;
                }
                SettingRead::Refused => {
                    cache.good = None;
                    cache.predates = false;
                    cache.refused = true;
                    cache.stale = false;
                    cache.read_at = Some(now);
                    return;
                }
                SettingRead::Down => {
                    cache.retry_at = Some(now + backoff);
                    return;
                }
                SettingRead::Read(setting) => {
                    cache.good = Some(setting.clone());
                    cache.predates = false;
                    cache.read_at = Some(now);
                    cache.refused = false;
                    cache.stale = false;
                    cache.retry_at = None;
                    setting
                }
            }
        };
        // What was seen under no setting is dropped for every library the setting now rules.
        let mut store = self.inner.store.lock();
        let before = store.libraries.len();
        store
            .libraries
            .retain(|id, _| setting.spec_for(Some(*id)).is_none());
        if store.libraries.len() != before {
            store.save();
        }
        debug!("Read how the library server groups albums: {setting:?}");
    }

    fn resolve(&self, library_id: Option<i64>) -> (LibraryRule, RuleSource) {
        let (setting, predates) = {
            let cache = self.inner.cache.lock();
            (cache.good.clone(), cache.predates)
        };
        if predates {
            return (LibraryRule::Unknown, RuleSource::None);
        }
        let library = library_id.or_else(|| self.only_library(setting.as_ref()));
        if let Some(spec) = setting.as_ref().and_then(|setting| setting.spec_for(library)) {
            return (LibraryRule::Spec(classify(&spec)), RuleSource::Setting);
        }
        let seen = library.and_then(|id| self.inner.store.lock().libraries.get(&id).cloned());
        match seen {
            Some(seen) if seen.with_release.is_some() || seen.without_release.is_some() => (
                LibraryRule::Seen {
                    with_release: seen.with_release,
                    without_release: seen.without_release,
                },
                RuleSource::Evidence,
            ),
            _ => (LibraryRule::Unknown, RuleSource::None),
        }
    }

    /// The one library the server has, when it has only one.
    fn only_library(&self, setting: Option<&Setting>) -> Option<i64> {
        let mut known: BTreeSet<i64> = setting
            .map(|setting| setting.libraries.iter().map(|(id, _)| *id).collect())
            .unwrap_or_default();
        known.extend(self.inner.store.lock().libraries.keys().copied());
        match known.len() {
            1 => known.into_iter().next(),
            _ => None,
        }
    }

    /// Takes what a read of the whole library shows. Only a still read counts, only for a
    /// library whose setting is not known, and never from a Navidrome older than 0.55. The one
    /// writer of the saved evidence.
    pub fn observe(&self, index: &LibraryAlbumIndex) {
        if self.inner.fixed.lock().is_some() || !index.still || self.inner.cache.lock().predates {
            return;
        }
        let setting = self.inner.cache.lock().good.clone();
        if setting
            .as_ref()
            .is_some_and(|setting| setting.rules_every_library(index.rows()))
        {
            return;
        }
        #[cfg(test)]
        self.inner
            .evidence_built
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut found = evidence_from_rows(index.rows());
        self.add_joins(index, &mut found);
        let mut store = self.inner.store.lock();
        let mut changed = false;
        for (library, found) in found {
            if setting
                .as_ref()
                .is_some_and(|setting| setting.spec_for(Some(library)).is_some())
            {
                continue;
            }
            let seen = store.libraries.entry(library).or_default();
            let before = seen.clone();
            seen.with_release = settle(seen.with_release, &found.with);
            seen.without_release = settle(seen.without_release, &found.without);
            changed |= *seen != before;
        }
        store
            .libraries
            .retain(|_, seen| seen.with_release.is_some() || seen.without_release.is_some());
        if changed {
            store.save();
            info!("Learned how the library server groups albums from what it holds");
        }
    }

    /// The groupings Octo's own joins show, added to `found`.
    fn add_joins(&self, index: &LibraryAlbumIndex, found: &mut BTreeMap<i64, Found>) {
        let Some(source) = self.inner.joins.lock().clone() else {
            return;
        };
        let records: Vec<JoinRecord> = {
            let memo = self.inner.memo.lock();
            source
                .joins()
                .into_iter()
                .filter(|record| {
                    record.holds
                        && !memo.contains(&(record.entry_id.clone(), record.lead_stamp, record.target_stamp))
                })
                .collect()
        };
        if records.is_empty() {
            return;
        }
        let rows: HashMap<&str, &LibrarySongRow> =
            index.rows().iter().map(|row| (row.id.as_str(), &**row)).collect();
        let mut memo = self.inner.memo.lock();
        for record in records {
            let (Some(lead), Some(target)) = (
                rows.get(record.lead_id.as_str()).copied(),
                rows.get(record.target_id.as_str()).copied(),
            ) else {
                continue;
            };
            // Navidrome has not read both writes yet: looked at again with a later read.
            if !updated_at_is(lead.updated_at.as_deref(), record.lead_stamp.write_ticks)
                || !updated_at_is(target.updated_at.as_deref(), record.target_stamp.write_ticks)
            {
                continue;
            }
            memo.insert((record.entry_id.clone(), record.lead_stamp, record.target_stamp));
            let (lead_dir, target_dir) = (dir_str(&lead.path), dir_str(&target.path));
            let apart = lead.library_id == target.library_id
                && lead.album_id.is_some()
                && target.album_id.is_some()
                && lead.album_id != target.album_id
                && lead_dir.is_some()
                && lead_dir != target_dir
                && rows_agree(lead, target);
            if !apart {
                continue;
            }
            let entry = found.entry(lead.library_id.unwrap_or(NO_LIBRARY)).or_default();
            match (nonempty(&lead.release_id), nonempty(&target.release_id)) {
                (Some(a), Some(b)) if a == b => entry.with.insert(Grouping::Folder),
                (None, None) => entry.without.insert(Grouping::Folder),
                _ => false,
            };
        }
    }
}

/// The library a row is counted under when Navidrome says none (before it had several).
const NO_LIBRARY: i64 = 0;

fn nonempty(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.trim().is_empty())
}

/// What one read showed of one library, by whether the songs carry release ids.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Found {
    with: BTreeSet<Grouping>,
    without: BTreeSet<Grouping>,
}

/// One case's new value: the grouping a read showed, nothing when it showed none, and no claim
/// at all when it showed two, or one that contradicts what was seen before.
fn settle(before: Option<Grouping>, found: &BTreeSet<Grouping>) -> Option<Grouping> {
    let mut found = found.iter().copied();
    match (found.next(), found.next()) {
        (None, _) => before,
        (Some(now), None) if before.is_none_or(|before| before == now) => Some(now),
        _ => None,
    }
}

/// Whether two rows say the same of the album besides what is per track.
fn rows_agree(a: &LibrarySongRow, b: &LibrarySongRow) -> bool {
    AlbumLevel::same(&a.album_level, &b.album_level)
}

/// What the rows of one still read show of how each library groups albums.
fn evidence_from_rows(rows: &[Arc<LibrarySongRow>]) -> BTreeMap<i64, Found> {
    let mut by_library: BTreeMap<i64, Vec<&LibrarySongRow>> = BTreeMap::new();
    for row in rows {
        by_library
            .entry(row.library_id.unwrap_or(NO_LIBRARY))
            .or_default()
            .push(row);
    }
    let mut found: BTreeMap<i64, Found> = BTreeMap::new();
    for (library, rows) in by_library {
        let mut albums: HashMap<&str, Group> = HashMap::new();
        for row in rows.iter().copied() {
            let (Some(album), Some(dir)) = (nonempty(&row.album_id), dir_str(&row.path)) else {
                continue;
            };
            let group = albums.entry(album).or_default();
            group.dirs.insert(dir);
            match nonempty(&row.release_id) {
                Some(release) => {
                    group.releases.insert(release);
                }
                None => group.without_release = true,
            }
        }
        let entry = found.entry(library).or_default();
        for group in albums.values() {
            if group.dirs.len() < 2 {
                continue;
            }
            if group.releases.is_empty() {
                entry.without.insert(Grouping::Tags);
            } else if !group.without_release && group.releases.len() == 1 {
                entry.with.insert(Grouping::Tags);
            }
        }
        // Two albums whose songs agree on everything about the album and sit in separate
        // folders: only the folder can have kept them apart.
        let mut alike: HashMap<&AlbumLevel, HashMap<&str, HashSet<&str>>> = HashMap::new();
        for row in rows.iter().copied() {
            let (Some(album), Some(dir)) = (nonempty(&row.album_id), dir_str(&row.path)) else {
                continue;
            };
            if row.album_level.columns.album.trim().is_empty()
                || albums.get(album).is_none_or(|group| !group.releases.is_empty())
            {
                continue;
            }
            alike
                .entry(&*row.album_level)
                .or_default()
                .entry(album)
                .or_default()
                .insert(dir);
        }
        let folder_apart = alike.values().any(|ids| {
            if ids.len() < 2 {
                return false;
            }
            let total: usize = ids.values().map(HashSet::len).sum();
            let distinct: HashSet<&str> = ids.values().flatten().copied().collect();
            total == distinct.len()
        });
        if folder_apart {
            entry.without.insert(Grouping::Folder);
        }
    }
    found.retain(|_, found| !found.with.is_empty() || !found.without.is_empty());
    found
}

#[derive(Default)]
struct Group<'a> {
    dirs: HashSet<&'a str>,
    releases: HashSet<&'a str>,
    /// Some song of the album carries no release id.
    without_release: bool,
}

#[cfg(test)]
#[path = "album_rule_tests.rs"]
mod tests;
