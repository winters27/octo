//! Navidrome's id rules by Navidrome version, the rules a library uses, and the Navidrome
//! settings the derivation and the answers follow.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

pub const TRACK_LEGACY: &str = "track_legacy";
pub const ALBUM_LEGACY: &str = "album_legacy";

/// A Navidrome release number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NavidromeVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl NavidromeVersion {
    pub const fn new(major: u32, minor: u32, patch: u32) -> NavidromeVersion {
        NavidromeVersion { major, minor, patch }
    }

    /// Reads a version as Navidrome reports it: `0.65.0`, `v0.65.0`, `0.65.0 (b2debbb3)` or
    /// `0.65.0-SNAPSHOT`.
    pub fn parse(text: &str) -> Option<NavidromeVersion> {
        let word = text.split_whitespace().next()?;
        let word = word.strip_prefix('v').unwrap_or(word);
        let number = word.split(['-', '+']).next()?;
        let mut parts = number.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(NavidromeVersion::new(major, minor, patch))
    }
}

impl fmt::Display for NavidromeVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// The default id rules of one Navidrome version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuleTable {
    pub version: NavidromeVersion,
    pub album: &'static str,
    pub track: &'static str,
}

/// Every Navidrome version whose rules are ported, oldest first.
pub static RULE_TABLES: [RuleTable; 2] = [
    RuleTable {
        version: NavidromeVersion::new(0, 64, 2),
        album: "musicbrainz_albumid|albumartistid,album,albumversion,releasedate",
        track: "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
    },
    RuleTable {
        version: NavidromeVersion::new(0, 65, 0),
        album: "musicbrainz_albumid|albumartistid,album,albumversion",
        track: "musicbrainz_trackid|albumid,discnumber,tracknumber,title",
    },
];

/// The newest ported table.
pub fn newest_table() -> &'static RuleTable {
    RULE_TABLES.last().expect("at least one rule table")
}

/// How a Navidrome version fits the ported tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableFit {
    /// From the oldest table to the newest: the nearest table at or below the version.
    Ported(&'static RuleTable),
    /// Newer than the newest table (a patch release included), which is the one given.
    NewerThanPort(&'static RuleTable),
    /// Older than the oldest table.
    OlderThanFloor,
}

impl TableFit {
    pub fn table(self) -> Option<&'static RuleTable> {
        match self {
            TableFit::Ported(table) | TableFit::NewerThanPort(table) => Some(table),
            TableFit::OlderThanFloor => None,
        }
    }
}

/// The table for a Navidrome version; with no Navidrome (Octo mode), the newest.
pub fn table_for(version: Option<NavidromeVersion>) -> TableFit {
    let newest = newest_table();
    let Some(version) = version else {
        return TableFit::Ported(newest);
    };
    if version > newest.version {
        return TableFit::NewerThanPort(newest);
    }
    match RULE_TABLES.iter().rev().find(|table| table.version <= version) {
        Some(table) => TableFit::Ported(table),
        None => TableFit::OlderThanFloor,
    }
}

/// Where a library's rule came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleSource {
    /// Navidrome's config file.
    Config,
    /// The library's own setting in Navidrome's `property` table.
    Property,
    /// Found by testing the candidates against Navidrome's own album links.
    Tested,
    /// The version's default.
    Default,
}

/// The id rules one library uses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryRules {
    pub album: String,
    pub album_source: RuleSource,
    pub track: String,
    pub track_source: RuleSource,
    pub group_album_releases: bool,
}

impl LibraryRules {
    /// A table's defaults, releases not grouped.
    pub fn defaults(table: &RuleTable) -> LibraryRules {
        LibraryRules {
            album: table.album.to_owned(),
            album_source: RuleSource::Default,
            track: table.track.to_owned(),
            track_source: RuleSource::Default,
            group_album_releases: false,
        }
    }
}

/// Which time Navidrome's "Recently added" sorts by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecentlyAddedBy {
    /// When the song was first scanned.
    #[default]
    Scan,
    /// The file's birth time.
    Birth,
    /// The file's modification time.
    ModTime,
}

/// What Navidrome does with rows whose files are gone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PurgeMissing {
    #[default]
    Never,
    Always,
    Full,
}

/// The Navidrome settings that shape rows and answers, with Navidrome's defaults.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NavidromeSettings {
    pub pid_album: String,
    pub pid_track: String,
    pub artist_joiner: String,
    pub artist_split_exceptions: Vec<String>,
    /// Navidrome's `Tags` setting as its config endpoint gives it: changed or added tag mappings.
    pub tags: serde_json::Value,
    pub genre_separators: String,
    pub ignored_articles: String,
    pub prefer_sort_tags: bool,
    pub recently_added_by: RecentlyAddedBy,
    pub follow_symlinks: bool,
    pub ignore_dot_folders: bool,
    pub respect_no_media: bool,
    pub append_album_version: bool,
    pub append_subtitle: bool,
    pub enable_media_file_cover_art: bool,
    pub index_groups: String,
    pub purge_missing: PurgeMissing,
    pub group_album_releases: bool,
    /// The settings Navidrome did not give, held at its default, by field name.
    pub assumed_default: BTreeSet<String>,
    /// Set when a read after a good one failed; the stored values are kept.
    pub stale_since_ms: Option<i64>,
}

impl Default for NavidromeSettings {
    fn default() -> Self {
        let table = newest_table();
        NavidromeSettings {
            pid_album: table.album.to_owned(),
            pid_track: table.track.to_owned(),
            artist_joiner: " \u{2022} ".to_owned(),
            artist_split_exceptions: Vec::new(),
            tags: serde_json::Value::Object(serde_json::Map::new()),
            genre_separators: String::new(),
            ignored_articles: "The El La Los Las Le Les Os As O A".to_owned(),
            prefer_sort_tags: false,
            recently_added_by: RecentlyAddedBy::Scan,
            follow_symlinks: true,
            ignore_dot_folders: true,
            respect_no_media: false,
            append_album_version: true,
            append_subtitle: true,
            enable_media_file_cover_art: true,
            index_groups: "A B C D E F G H I J K L M N O P Q R S T U V W X-Z(XYZ) [Unknown]([)".to_owned(),
            purge_missing: PurgeMissing::Never,
            group_album_releases: false,
            assumed_default: BTreeSet::new(),
            stale_since_ms: None,
        }
    }
}

#[cfg(test)]
#[path = "rules_tests.rs"]
mod tests;
