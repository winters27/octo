//! The rules language smart playlists and Manage lists share. It reads the first form (one
//! list of rules, one sort field and an order) and the widened form (nested groups, several
//! sort keys, a percentage limit), checks a rule set with one checker, and says where a rule
//! set may be used.

use chrono::NaiveDate;
use serde_json::{Map, Value, json};
use thiserror::Error;

use crate::services::user_data::UserDataError;
pub use crate::services::user_data::{DEFAULT_SMART_LIMIT, MAX_SMART_LIMIT};

/// Longest rules JSON Octo keeps, in bytes.
pub const RULES_MAX_BYTES: usize = 16 * 1024;
/// Most rules and values one rule set holds: one per rule, one per value, two for `between`.
pub const RULES_MAX_ITEMS: usize = 200;
/// Deepest group nesting. The top group is depth 0; a group inside it is depth 1.
pub const RULES_MAX_DEPTH: usize = 4;
/// Most days an "in the last" rule reaches back.
pub const MAX_DAYS: i64 = 36_500;
/// Longest tag name a `tag:` field uses.
pub const TAG_NAME_MAX: usize = 64;
/// Most songs an offset skips.
pub const MAX_OFFSET: i64 = 1_000_000;

/// The words a rule set is refused with.
pub mod words {
    pub const TOO_LONG: &str = "These rules are too long. Use fewer rules or shorter values.";
    pub const TOO_MANY: &str = "These rules have more than 200 rules and values.";
    pub const TOO_DEEP: &str = "Groups can nest only 4 levels deep.";
    pub const NOT_VALID: &str = "These rules aren't valid.";
    pub const COMPARE: &str = "That field can't be compared that way.";
    pub const NEEDS_NUMBER: &str = "That rule needs a number.";
    pub const NEEDS_YES_NO: &str = "That rule needs yes or no.";
    pub const NEEDS_DATE: &str = "That rule needs a date like 2024-05-31.";
    pub const NEEDS_DAYS: &str = "That rule needs a number of days.";
    pub const NEEDS_TWO: &str = "That rule needs two values.";
    pub const NEEDS_VALUE: &str = "That rule needs a value.";
    pub const NEEDS_PLAYLIST: &str = "That rule needs a playlist.";
    pub const EXPLICIT_VALUES: &str = "Explicit can be explicit, clean or not set.";
    pub const MATCH_MODE: &str = "Match all or any rules.";
    pub const LIMIT: &str = "Choose a limit from 1 to 2,000 songs.";
    pub const PERCENT: &str = "Choose a percentage from 1 to 100.";
    pub const OFFSET: &str = "Skip from 0 to 1,000,000 songs.";
    pub const PATH_ADMIN: &str = "Only an admin can filter by file path.";
    pub const NEVER_SAVED: &str = "Missing, trashed and unreadable songs can't be part of a saved playlist.";
    pub const MISSING_ADMIN: &str = "Only an admin can list missing or unreadable songs.";
    pub const SORT_SONGS: &str = "Songs can't be sorted by that.";
    pub const SORT_ALBUMS: &str = "Albums can't be sorted by that.";
    pub const SORT_ARTISTS: &str = "Artists can't be sorted by that.";
    pub const PLAYLIST_LOOP: &str = "A smart playlist can't use another smart playlist that uses one.";
    pub const PLAYLIST_REFUSED: &str = "That playlist can't be used in these rules.";
}

/// Why a rule set was refused, in words for the person who wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct RuleError {
    pub message: String,
}

impl RuleError {
    pub fn new(message: impl Into<String>) -> RuleError {
        RuleError {
            message: message.into(),
        }
    }

    /// A field name Octo does not know, shown back trimmed and at most 64 characters long.
    pub fn unknown_field(raw: &str) -> RuleError {
        let shown: String = raw.trim().chars().take(TAG_NAME_MAX).collect();
        RuleError::new(format!("Octo doesn't know the field \"{shown}\"."))
    }
}

impl From<RuleError> for UserDataError {
    fn from(error: RuleError) -> UserDataError {
        UserDataError::InvalidInput(error.message)
    }
}

/// Whether every rule of a group must hold, or any one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MatchMode {
    #[default]
    All,
    Any,
}

impl MatchMode {
    pub fn parse(raw: &str) -> Option<MatchMode> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(MatchMode::All),
            "any" => Some(MatchMode::Any),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            MatchMode::All => "all",
            MatchMode::Any => "any",
        }
    }
}

/// How a rule compares its field with its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Is,
    IsNot,
    Contains,
    NotContains,
    StartsWith,
    EndsWith,
    Gt,
    Gte,
    Lt,
    Lte,
    Between,
    Before,
    After,
    InTheLast,
    NotInTheLast,
    IsPresent,
    IsMissing,
    InPlaylist,
    NotInPlaylist,
}

const OP_NAMES: [(Op, &str); 19] = [
    (Op::Is, "is"),
    (Op::IsNot, "isnot"),
    (Op::Contains, "contains"),
    (Op::NotContains, "notcontains"),
    (Op::StartsWith, "startswith"),
    (Op::EndsWith, "endswith"),
    (Op::Gt, "gt"),
    (Op::Gte, "gte"),
    (Op::Lt, "lt"),
    (Op::Lte, "lte"),
    (Op::Between, "between"),
    (Op::Before, "before"),
    (Op::After, "after"),
    (Op::InTheLast, "inthelast"),
    (Op::NotInTheLast, "notinthelast"),
    (Op::IsPresent, "ispresent"),
    (Op::IsMissing, "ismissing"),
    (Op::InPlaylist, "inplaylist"),
    (Op::NotInPlaylist, "notinplaylist"),
];

impl Op {
    pub fn parse(raw: &str) -> Option<Op> {
        let lower = raw.trim().to_ascii_lowercase();
        OP_NAMES
            .iter()
            .find(|(_, name)| *name == lower)
            .map(|(op, _)| *op)
    }

    pub fn name(self) -> &'static str {
        OP_NAMES
            .iter()
            .find(|(op, _)| *op == self)
            .map_or("is", |(_, name)| *name)
    }

    /// A negative comparison holds for a field with several values only when every value
    /// passes it.
    pub fn is_negative(self) -> bool {
        matches!(self, Op::IsNot | Op::NotContains)
    }
}

/// What kind of value a field holds, which decides its comparisons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldClass {
    Text,
    MultiText,
    Number,
    Bool,
    Time,
    Date,
    Enum,
    Playlist,
    SortOnly,
}

impl FieldClass {
    pub fn ops(self) -> &'static [Op] {
        match self {
            FieldClass::Text | FieldClass::MultiText => &[
                Op::Is,
                Op::IsNot,
                Op::Contains,
                Op::NotContains,
                Op::StartsWith,
                Op::EndsWith,
                Op::IsPresent,
                Op::IsMissing,
            ],
            FieldClass::Number => &[
                Op::Is,
                Op::IsNot,
                Op::Gt,
                Op::Gte,
                Op::Lt,
                Op::Lte,
                Op::Between,
                Op::IsPresent,
                Op::IsMissing,
            ],
            FieldClass::Bool => &[Op::Is, Op::IsNot],
            FieldClass::Time => &[
                Op::Before,
                Op::After,
                Op::Between,
                Op::InTheLast,
                Op::NotInTheLast,
                Op::IsPresent,
                Op::IsMissing,
            ],
            FieldClass::Date => &[
                Op::Is,
                Op::IsNot,
                Op::Before,
                Op::After,
                Op::Between,
                Op::StartsWith,
                Op::Contains,
                Op::IsPresent,
                Op::IsMissing,
            ],
            FieldClass::Enum => &[Op::Is, Op::IsNot, Op::IsPresent, Op::IsMissing],
            FieldClass::Playlist => &[Op::InPlaylist, Op::NotInPlaylist],
            FieldClass::SortOnly => &[],
        }
    }
}

/// A field a rule compares or a list sorts by.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Field {
    Title,
    Artist,
    AlbumArtist,
    Album,
    Genre,
    Year,
    Date,
    Loved,
    Rating,
    PlayCount,
    LastPlayed,
    Added,
    AlbumAdded,
    Duration,
    BitRate,
    SampleRate,
    BitDepth,
    Channels,
    Suffix,
    Compilation,
    HasCover,
    HasLyrics,
    Mbid,
    Bpm,
    Comment,
    Track,
    Disc,
    ExplicitStatus,
    AlbumLoved,
    AlbumRating,
    ArtistLoved,
    ArtistRating,
    Playlist,
    Path,
    Missing,
    Trashed,
    ReadError,
    Random,
    Tag(String),
    OriginalYear,
    ReleaseYear,
    OriginalDate,
    ReleaseDate,
    Size,
    LibraryId,
    DateModified,
    DateLoved,
    AlbumDateLoved,
    ArtistDateLoved,
    AlbumPlayCount,
    AlbumLastPlayed,
    AlbumDateModified,
    AlbumDuration,
    AlbumSongCount,
    AlbumSize,
    ArtistPlayCount,
    ArtistLastPlayed,
    SortTitle,
    SortAlbum,
    SortArtist,
    SortAlbumArtist,
    AlbumComment,
    CatalogNumber,
    DiscSubtitle,
    Lyrics,
    Codec,
    MbzAlbumId,
    MbzAlbumArtistId,
    MbzArtistId,
    MbzReleaseTrackId,
    MbzReleaseGroupId,
    RgAlbumGain,
    RgAlbumPeak,
    RgTrackGain,
    RgTrackPeak,
    DateRated,
    AlbumDateRated,
    ArtistDateRated,
    /// The song's average rating over everyone who rated it, to two decimals; 0 when unrated.
    AverageRating,
    /// The song's credited artists in one of Navidrome's roles (`role:composer`).
    Role(String),
}

/// Navidrome's participant roles (`model.AllRoles`), the names a `role:` field takes.
pub const ROLES: [&str; 14] = [
    "artist",
    "albumartist",
    "composer",
    "conductor",
    "lyricist",
    "arranger",
    "producer",
    "director",
    "engineer",
    "mixer",
    "remixer",
    "djmixer",
    "performer",
    "maincredit",
];

const PLAIN_NAMES: [(Field, &str); 78] = [
    (Field::Title, "title"),
    (Field::Artist, "artist"),
    (Field::AlbumArtist, "albumartist"),
    (Field::Album, "album"),
    (Field::Genre, "genre"),
    (Field::Year, "year"),
    (Field::Date, "date"),
    (Field::Loved, "loved"),
    (Field::Rating, "rating"),
    (Field::PlayCount, "playcount"),
    (Field::LastPlayed, "lastplayed"),
    (Field::Added, "added"),
    (Field::AlbumAdded, "albumadded"),
    (Field::Duration, "duration"),
    (Field::BitRate, "bitrate"),
    (Field::SampleRate, "samplerate"),
    (Field::BitDepth, "bitdepth"),
    (Field::Channels, "channels"),
    (Field::Suffix, "suffix"),
    (Field::Compilation, "compilation"),
    (Field::HasCover, "hascover"),
    (Field::HasLyrics, "haslyrics"),
    (Field::Mbid, "mbid"),
    (Field::Bpm, "bpm"),
    (Field::Comment, "comment"),
    (Field::Track, "track"),
    (Field::Disc, "disc"),
    (Field::ExplicitStatus, "explicitstatus"),
    (Field::AlbumLoved, "albumloved"),
    (Field::AlbumRating, "albumrating"),
    (Field::ArtistLoved, "artistloved"),
    (Field::ArtistRating, "artistrating"),
    (Field::Playlist, "playlist"),
    (Field::Path, "path"),
    (Field::Missing, "missing"),
    (Field::Trashed, "trashed"),
    (Field::ReadError, "readerror"),
    (Field::Random, "random"),
    (Field::OriginalYear, "originalyear"),
    (Field::ReleaseYear, "releaseyear"),
    (Field::OriginalDate, "originaldate"),
    (Field::ReleaseDate, "releasedate"),
    (Field::Size, "size"),
    (Field::LibraryId, "library_id"),
    (Field::DateModified, "datemodified"),
    (Field::DateLoved, "dateloved"),
    (Field::AlbumDateLoved, "albumdateloved"),
    (Field::ArtistDateLoved, "artistdateloved"),
    (Field::AlbumPlayCount, "albumplaycount"),
    (Field::AlbumLastPlayed, "albumlastplayed"),
    (Field::AlbumDateModified, "albumdatemodified"),
    (Field::AlbumDuration, "albumduration"),
    (Field::AlbumSongCount, "albumsongcount"),
    (Field::AlbumSize, "albumsize"),
    (Field::ArtistPlayCount, "artistplaycount"),
    (Field::ArtistLastPlayed, "artistlastplayed"),
    (Field::SortTitle, "sorttitle"),
    (Field::SortAlbum, "sortalbum"),
    (Field::SortArtist, "sortartist"),
    (Field::SortAlbumArtist, "sortalbumartist"),
    (Field::AlbumComment, "albumcomment"),
    (Field::CatalogNumber, "catalognumber"),
    (Field::DiscSubtitle, "discsubtitle"),
    (Field::Lyrics, "lyrics"),
    (Field::Codec, "codec"),
    (Field::MbzAlbumId, "mbz_album_id"),
    (Field::MbzAlbumArtistId, "mbz_album_artist_id"),
    (Field::MbzArtistId, "mbz_artist_id"),
    (Field::MbzReleaseTrackId, "mbz_release_track_id"),
    (Field::MbzReleaseGroupId, "mbz_release_group_id"),
    (Field::RgAlbumGain, "rgalbumgain"),
    (Field::RgAlbumPeak, "rgalbumpeak"),
    (Field::RgTrackGain, "rgtrackgain"),
    (Field::RgTrackPeak, "rgtrackpeak"),
    (Field::DateRated, "daterated"),
    (Field::AlbumDateRated, "albumdaterated"),
    (Field::ArtistDateRated, "artistdaterated"),
    (Field::AverageRating, "averagerating"),
];

impl Field {
    /// Reads a field name: lower case after trimming; `created` is the first form's name for
    /// `added`; `tag:<name>` takes 1 to 64 of `a-z`, `0-9` and `_`; `role:<name>` takes one of
    /// [`ROLES`].
    pub fn parse(raw: &str) -> Option<Field> {
        let lower = raw.trim().to_ascii_lowercase();
        if let Some(name) = lower.strip_prefix("tag:") {
            let fits = !name.is_empty()
                && name.len() <= TAG_NAME_MAX
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
            return fits.then(|| Field::Tag(name.to_string()));
        }
        if let Some(name) = lower.strip_prefix("role:") {
            return ROLES.contains(&name).then(|| Field::Role(name.to_string()));
        }
        if lower == "created" {
            return Some(Field::Added);
        }
        PLAIN_NAMES
            .iter()
            .find(|(_, name)| *name == lower)
            .map(|(field, _)| field.clone())
    }

    /// The name the widened form writes.
    pub fn name(&self) -> String {
        match self {
            Field::Tag(name) => format!("tag:{name}"),
            Field::Role(name) => format!("role:{name}"),
            other => other.plain_name().to_string(),
        }
    }

    fn plain_name(&self) -> &'static str {
        PLAIN_NAMES
            .iter()
            .find(|(field, _)| field == self)
            .map_or("tag", |(_, name)| *name)
    }

    pub fn class(&self) -> FieldClass {
        match self {
            Field::Title
            | Field::AlbumArtist
            | Field::Album
            | Field::Suffix
            | Field::Comment
            | Field::Mbid
            | Field::Path
            | Field::SortTitle
            | Field::SortAlbum
            | Field::SortArtist
            | Field::SortAlbumArtist
            | Field::AlbumComment
            | Field::CatalogNumber
            | Field::DiscSubtitle
            | Field::Lyrics
            | Field::Codec
            | Field::MbzAlbumId
            | Field::MbzAlbumArtistId
            | Field::MbzArtistId
            | Field::MbzReleaseTrackId
            | Field::MbzReleaseGroupId => FieldClass::Text,
            Field::Artist | Field::Genre | Field::Tag(_) | Field::Role(_) => FieldClass::MultiText,
            Field::Year
            | Field::Rating
            | Field::PlayCount
            | Field::BitRate
            | Field::SampleRate
            | Field::BitDepth
            | Field::Channels
            | Field::Bpm
            | Field::Track
            | Field::Disc
            | Field::Duration
            | Field::AlbumRating
            | Field::ArtistRating
            | Field::OriginalYear
            | Field::ReleaseYear
            | Field::Size
            | Field::LibraryId
            | Field::AlbumPlayCount
            | Field::AlbumDuration
            | Field::AlbumSongCount
            | Field::AlbumSize
            | Field::ArtistPlayCount
            | Field::RgAlbumGain
            | Field::RgAlbumPeak
            | Field::RgTrackGain
            | Field::RgTrackPeak
            | Field::AverageRating => FieldClass::Number,
            Field::Loved
            | Field::Compilation
            | Field::HasCover
            | Field::HasLyrics
            | Field::AlbumLoved
            | Field::ArtistLoved
            | Field::Missing
            | Field::Trashed
            | Field::ReadError => FieldClass::Bool,
            Field::Added
            | Field::AlbumAdded
            | Field::LastPlayed
            | Field::DateModified
            | Field::DateLoved
            | Field::AlbumDateLoved
            | Field::ArtistDateLoved
            | Field::AlbumLastPlayed
            | Field::AlbumDateModified
            | Field::ArtistLastPlayed
            | Field::DateRated
            | Field::AlbumDateRated
            | Field::ArtistDateRated => FieldClass::Time,
            Field::Date | Field::OriginalDate | Field::ReleaseDate => FieldClass::Date,
            Field::ExplicitStatus => FieldClass::Enum,
            Field::Playlist => FieldClass::Playlist,
            Field::Random => FieldClass::SortOnly,
        }
    }

    pub fn allows(&self, op: Op) -> bool {
        self.class().ops().contains(&op)
    }

    /// Whether the field reads someone's stars, ratings or plays.
    pub fn uses_annotations(&self) -> bool {
        matches!(
            self,
            Field::Loved
                | Field::Rating
                | Field::PlayCount
                | Field::LastPlayed
                | Field::AlbumLoved
                | Field::AlbumRating
                | Field::ArtistLoved
                | Field::ArtistRating
                | Field::DateLoved
                | Field::AlbumDateLoved
                | Field::ArtistDateLoved
                | Field::AlbumPlayCount
                | Field::AlbumLastPlayed
                | Field::ArtistPlayCount
                | Field::ArtistLastPlayed
                | Field::DateRated
                | Field::AlbumDateRated
                | Field::ArtistDateRated
        )
    }
}

/// Whether a song list (and so a smart playlist) can sort by `field`: the song keys the rules
/// compiler has SQL for.
pub fn sorts_songs(field: &Field) -> bool {
    super::rules_sql::sorts(super::rules_sql::ListKind::Song, field)
}

/// One comparison.
#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub field: Field,
    pub op: Op,
    pub value: Value,
}

/// A rule or a group of rules.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Rule(Rule),
    Group(Group),
}

/// Rules joined by all or any. An empty group matches everything.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Group {
    pub match_mode: MatchMode,
    pub rules: Vec<Node>,
}

/// One sort key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SortKey {
    pub field: Field,
    pub desc: bool,
}

/// A whole rule set: the top group, the sort keys, the limit and the percentage limit.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Rules {
    pub top: Group,
    pub sort: Vec<SortKey>,
    pub limit: Option<usize>,
    pub limit_percent: Option<u8>,
    /// Songs skipped from the front before the limit counts, as Navidrome's `offset`; only a
    /// rule set with a limit or a percentage uses it.
    pub offset: Option<usize>,
    /// Length of the JSON the rules were read from; 0 for rules built in code.
    pub json_len: usize,
}

/// Where a rule set is about to be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleUse {
    /// Saved as a smart playlist.
    Saved,
    /// A Manage list; `admin` is the caller's role.
    ManageList { admin: bool },
    /// A listener's view of a smart playlist.
    Listener,
}

impl Rules {
    /// Reads rules JSON in either form. Text over 16 KB is refused before it is parsed.
    pub fn parse(text: &str) -> Result<Rules, RuleError> {
        if text.len() > RULES_MAX_BYTES {
            return Err(RuleError::new(words::TOO_LONG));
        }
        let value: Value = serde_json::from_str(text).map_err(|_| RuleError::new(words::NOT_VALID))?;
        let mut rules = read_rules(&value)?;
        rules.json_len = text.len();
        Ok(rules)
    }

    /// Reads rules from JSON already parsed; the length is that of its compact text.
    pub fn from_value(value: &Value) -> Result<Rules, RuleError> {
        let len = value.to_string().len();
        if len > RULES_MAX_BYTES {
            return Err(RuleError::new(words::TOO_LONG));
        }
        let mut rules = read_rules(value)?;
        rules.json_len = len;
        Ok(rules)
    }

    /// The widened form: `{matchMode, rules, sort: [{field, order}], limit, limitPercent}`.
    pub fn to_value(&self) -> Value {
        let mut out = group_map(&self.top);
        if !self.sort.is_empty() {
            let keys = self
                .sort
                .iter()
                .map(|key| json!({ "field": key.field.name(), "order": if key.desc { "desc" } else { "asc" } }))
                .collect();
            out.insert("sort".to_string(), Value::Array(keys));
        }
        if let Some(limit) = self.limit {
            out.insert("limit".to_string(), json!(limit));
        }
        if let Some(percent) = self.limit_percent {
            out.insert("limitPercent".to_string(), json!(percent));
        }
        if let Some(offset) = self.offset {
            out.insert("offset".to_string(), json!(offset));
        }
        Value::Object(out)
    }

    /// How many songs the front of the list skips: the offset when a limit or a percentage
    /// cuts the list, else none (Navidrome applies its offset only together with a limit).
    pub fn skipped(&self) -> usize {
        if self.limit.is_some() || self.limit_percent.is_some() {
            self.offset.unwrap_or(0)
        } else {
            0
        }
    }

    /// Whether any rule (not sort key) compares a field `pick` accepts.
    pub fn uses_field(&self, pick: &dyn Fn(&Field) -> bool) -> bool {
        any_rule(&self.top, &|rule| pick(&rule.field))
    }

    /// The playlist ids the rules name, first use first, each once.
    pub fn uses_playlists(&self) -> Vec<String> {
        let mut ids = Vec::new();
        each_rule(&self.top, &mut |rule| {
            if rule.field == Field::Playlist {
                let id = value_text(&rule.value).trim().to_string();
                if !id.is_empty() && !ids.contains(&id) {
                    ids.push(id);
                }
            }
        });
        ids
    }

    /// Whether a rule or a sort key reads annotations.
    pub fn uses_annotations(&self) -> bool {
        self.uses_field(&Field::uses_annotations) || self.sort.iter().any(|key| key.field.uses_annotations())
    }

    /// How many songs a smart playlist holds: its percentage of `total` when it has one and
    /// the total is known, else its limit (2,000 when unset), never more than 2,000.
    pub fn smart_cap(&self, total: Option<usize>) -> usize {
        if let (Some(percent), Some(total)) = (self.limit_percent, total) {
            return total
                .saturating_mul(usize::from(percent))
                .div_ceil(100)
                .clamp(1, MAX_SMART_LIMIT);
        }
        self.limit.unwrap_or(MAX_SMART_LIMIT).clamp(1, MAX_SMART_LIMIT)
    }
}

/// Reads a sort string: keys split by commas, `-` for descending, `+` (or nothing) for
/// ascending.
pub fn parse_sort(text: &str) -> Result<Vec<SortKey>, RuleError> {
    parse_sort_flipped(text, false)
}

fn parse_sort_flipped(text: &str, flip: bool) -> Result<Vec<SortKey>, RuleError> {
    let mut keys = Vec::new();
    for part in text.split(',').map(str::trim).filter(|part| !part.is_empty()) {
        let (desc, name) = match part.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, part.strip_prefix('+').unwrap_or(part)),
        };
        let field = Field::parse(name).ok_or_else(|| RuleError::unknown_field(name))?;
        keys.push(SortKey {
            field,
            desc: desc != flip,
        });
    }
    if keys.is_empty() && flip {
        keys.push(SortKey {
            field: Field::Title,
            desc: true,
        });
    }
    Ok(keys)
}

fn read_rules(value: &Value) -> Result<Rules, RuleError> {
    let Value::Object(top) = value else {
        return Err(RuleError::new(words::NOT_VALID));
    };
    let group = read_group(top, 0)?;
    let flip = top
        .get("order")
        .and_then(Value::as_str)
        .is_some_and(|order| order.trim().eq_ignore_ascii_case("desc"));
    let sort = match top.get("sort") {
        None | Some(Value::Null) => parse_sort_flipped("", flip)?,
        Some(Value::String(text)) => parse_sort_flipped(text, flip)?,
        Some(Value::Array(keys)) => keys.iter().map(read_sort_key).collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err(RuleError::new(words::NOT_VALID)),
    };
    let limit = match top.get("limit") {
        None | Some(Value::Null) => None,
        Some(raw) => Some(
            value_as_i64(raw)
                .and_then(|limit| usize::try_from(limit).ok())
                .ok_or_else(|| RuleError::new(words::LIMIT))?,
        ),
    };
    let limit_percent = match top.get("limitPercent") {
        None | Some(Value::Null) => None,
        Some(raw) => Some(
            value_as_i64(raw)
                .filter(|percent| (1..=100).contains(percent))
                .and_then(|percent| u8::try_from(percent).ok())
                .ok_or_else(|| RuleError::new(words::PERCENT))?,
        ),
    };
    let offset = match top.get("offset") {
        None | Some(Value::Null) => None,
        Some(raw) => Some(
            value_as_i64(raw)
                .filter(|offset| (0..=MAX_OFFSET).contains(offset))
                .and_then(|offset| usize::try_from(offset).ok())
                .ok_or_else(|| RuleError::new(words::OFFSET))?,
        ),
    };
    Ok(Rules {
        top: group,
        sort,
        limit,
        limit_percent,
        offset,
        json_len: 0,
    })
}

fn read_group(group: &Map<String, Value>, depth: usize) -> Result<Group, RuleError> {
    if depth > RULES_MAX_DEPTH {
        return Err(RuleError::new(words::TOO_DEEP));
    }
    let match_mode = match group.get("matchMode") {
        None | Some(Value::Null) => MatchMode::All,
        Some(Value::String(mode)) => {
            MatchMode::parse(mode).ok_or_else(|| RuleError::new(words::MATCH_MODE))?
        }
        Some(_) => return Err(RuleError::new(words::MATCH_MODE)),
    };
    let rules = match group.get("rules") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| read_node(item, depth))
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err(RuleError::new(words::NOT_VALID)),
    };
    Ok(Group { match_mode, rules })
}

fn read_node(item: &Value, depth: usize) -> Result<Node, RuleError> {
    let Value::Object(node) = item else {
        return Err(RuleError::new(words::NOT_VALID));
    };
    if node.contains_key("rules") {
        return Ok(Node::Group(read_group(node, depth + 1)?));
    }
    let field_name = node
        .get("field")
        .and_then(Value::as_str)
        .ok_or_else(|| RuleError::new(words::NOT_VALID))?;
    let field = Field::parse(field_name).ok_or_else(|| RuleError::unknown_field(field_name))?;
    let op = node
        .get("op")
        .and_then(Value::as_str)
        .and_then(Op::parse)
        .ok_or_else(|| RuleError::new(words::COMPARE))?;
    let value = node.get("value").cloned().unwrap_or(Value::Null);
    Ok(Node::Rule(Rule { field, op, value }))
}

fn read_sort_key(item: &Value) -> Result<SortKey, RuleError> {
    let Value::Object(key) = item else {
        return Err(RuleError::new(words::NOT_VALID));
    };
    let name = key
        .get("field")
        .and_then(Value::as_str)
        .ok_or_else(|| RuleError::new(words::NOT_VALID))?;
    let field = Field::parse(name).ok_or_else(|| RuleError::unknown_field(name))?;
    let desc = match key.get("order") {
        None | Some(Value::Null) => false,
        Some(Value::String(order)) => match order.trim().to_ascii_lowercase().as_str() {
            "asc" => false,
            "desc" => true,
            _ => return Err(RuleError::new(words::NOT_VALID)),
        },
        Some(_) => return Err(RuleError::new(words::NOT_VALID)),
    };
    Ok(SortKey { field, desc })
}

/// A group in the widened form, `{matchMode, rules}`.
pub fn group_value(group: &Group) -> Value {
    Value::Object(group_map(group))
}

fn group_map(group: &Group) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("matchMode".to_string(), json!(group.match_mode.name()));
    out.insert(
        "rules".to_string(),
        Value::Array(group.rules.iter().map(node_value).collect()),
    );
    out
}

fn node_value(node: &Node) -> Value {
    match node {
        Node::Rule(rule) => json!({
            "field": rule.field.name(),
            "op": rule.op.name(),
            "value": rule.value.clone(),
        }),
        Node::Group(group) => group_value(group),
    }
}

fn any_rule(group: &Group, pick: &dyn Fn(&Rule) -> bool) -> bool {
    group.rules.iter().any(|node| match node {
        Node::Rule(rule) => pick(rule),
        Node::Group(inner) => any_rule(inner, pick),
    })
}

fn each_rule(group: &Group, visit: &mut dyn FnMut(&Rule)) {
    for node in &group.rules {
        match node {
            Node::Rule(rule) => visit(rule),
            Node::Group(inner) => each_rule(inner, visit),
        }
    }
}

fn group_depth(group: &Group) -> usize {
    group
        .rules
        .iter()
        .map(|node| match node {
            Node::Rule(_) => 0,
            Node::Group(inner) => 1 + group_depth(inner),
        })
        .max()
        .unwrap_or(0)
}

/// One per rule, one per value, two values for `between`.
fn count_items(group: &Group) -> usize {
    group
        .rules
        .iter()
        .map(|node| match node {
            Node::Rule(rule) => {
                if rule.op == Op::Between {
                    3
                } else {
                    2
                }
            }
            Node::Group(inner) => count_items(inner),
        })
        .sum()
}

/// The one checker: size, rule and value count, depth, each rule's comparison and value,
/// the sort keys, the limit and the percentage.
pub fn validate(rules: &Rules) -> Result<(), RuleError> {
    let bytes = if rules.json_len == 0 {
        rules.to_value().to_string().len()
    } else {
        rules.json_len
    };
    if bytes > RULES_MAX_BYTES {
        return Err(RuleError::new(words::TOO_LONG));
    }
    if group_depth(&rules.top) > RULES_MAX_DEPTH {
        return Err(RuleError::new(words::TOO_DEEP));
    }
    if count_items(&rules.top) > RULES_MAX_ITEMS {
        return Err(RuleError::new(words::TOO_MANY));
    }
    check_group(&rules.top)?;
    if rules.sort.iter().any(|key| !sorts_songs(&key.field)) {
        return Err(RuleError::new(words::SORT_SONGS));
    }
    if let Some(limit) = rules.limit
        && !(1..=MAX_SMART_LIMIT).contains(&limit)
    {
        return Err(RuleError::new(words::LIMIT));
    }
    if let Some(percent) = rules.limit_percent
        && !(1..=100).contains(&percent)
    {
        return Err(RuleError::new(words::PERCENT));
    }
    Ok(())
}

fn check_group(group: &Group) -> Result<(), RuleError> {
    for node in &group.rules {
        match node {
            Node::Rule(rule) => check_rule(rule)?,
            Node::Group(inner) => check_group(inner)?,
        }
    }
    Ok(())
}

fn check_rule(rule: &Rule) -> Result<(), RuleError> {
    if !rule.field.allows(rule.op) {
        return Err(RuleError::new(words::COMPARE));
    }
    if matches!(rule.op, Op::IsPresent | Op::IsMissing) {
        return Ok(());
    }
    let value = &rule.value;
    let fail = |message: &str| Err(RuleError::new(message));
    match rule.field.class() {
        FieldClass::Text | FieldClass::MultiText => {
            if is_scalar(value) {
                Ok(())
            } else {
                fail(words::NEEDS_VALUE)
            }
        }
        FieldClass::Number => match rule.op {
            Op::Between => match between_of(value) {
                Some((low, high)) if value_as_f64(low).is_some() && value_as_f64(high).is_some() => Ok(()),
                Some(_) => fail(words::NEEDS_NUMBER),
                None => fail(words::NEEDS_TWO),
            },
            _ if value_as_f64(value).is_some() => Ok(()),
            _ => fail(words::NEEDS_NUMBER),
        },
        FieldClass::Bool => {
            if value_as_bool(value).is_some() {
                Ok(())
            } else {
                fail(words::NEEDS_YES_NO)
            }
        }
        FieldClass::Time | FieldClass::Date => match rule.op {
            Op::Before | Op::After => {
                if date_of(value).is_some() {
                    Ok(())
                } else {
                    fail(words::NEEDS_DATE)
                }
            }
            Op::Between => match between_of(value) {
                Some((low, high)) if date_of(low).is_some() && date_of(high).is_some() => Ok(()),
                Some(_) => fail(words::NEEDS_DATE),
                None => fail(words::NEEDS_TWO),
            },
            Op::InTheLast | Op::NotInTheLast => {
                if days_of(value).is_some() {
                    Ok(())
                } else {
                    fail(words::NEEDS_DAYS)
                }
            }
            _ if is_scalar(value) => Ok(()),
            _ => fail(words::NEEDS_VALUE),
        },
        FieldClass::Enum => {
            if explicit_value(value).is_some() {
                Ok(())
            } else {
                fail(words::EXPLICIT_VALUES)
            }
        }
        FieldClass::Playlist => {
            if value_text(value).trim().is_empty() {
                fail(words::NEEDS_PLAYLIST)
            } else {
                Ok(())
            }
        }
        FieldClass::SortOnly => fail(words::COMPARE),
    }
}

/// Where a rule set may be used: `path` only in an admin's Manage list; missing, trashed and
/// unreadable songs never in a saved playlist or a listener's view, and only in an admin's
/// Manage list.
pub fn check_use(rules: &Rules, used: RuleUse) -> Result<(), RuleError> {
    let path = rules.uses_field(&|field| *field == Field::Path);
    let hidden =
        rules.uses_field(&|field| matches!(field, Field::Missing | Field::Trashed | Field::ReadError));
    match used {
        RuleUse::ManageList { admin: true } => Ok(()),
        RuleUse::ManageList { admin: false } => {
            if path {
                return Err(RuleError::new(words::PATH_ADMIN));
            }
            if hidden {
                return Err(RuleError::new(words::MISSING_ADMIN));
            }
            Ok(())
        }
        RuleUse::Saved | RuleUse::Listener => {
            if hidden {
                return Err(RuleError::new(words::NEVER_SAVED));
            }
            if path {
                return Err(RuleError::new(words::PATH_ADMIN));
            }
            Ok(())
        }
    }
}

fn is_scalar(value: &Value) -> bool {
    matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_))
}

/// A value as text, the way the first evaluator reads it.
pub fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => String::new(),
    }
}

/// A value as a whole number, the way the first evaluator reads it (floats round).
pub fn value_as_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|float| float.round() as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// A value as a number with a fraction.
pub fn value_as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok().filter(|float| float.is_finite()),
        _ => None,
    }
}

/// A value as yes or no, the way the first evaluator reads it.
pub fn value_as_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => number.as_i64().map(|whole| whole != 0),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.eq_ignore_ascii_case("true") || trimmed == "1" {
                Some(true)
            } else if trimmed.eq_ignore_ascii_case("false") || trimmed == "0" {
                Some(false)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// A `YYYY-MM-DD` date.
pub fn date_of(value: &Value) -> Option<NaiveDate> {
    value
        .as_str()
        .and_then(|text| NaiveDate::parse_from_str(text.trim(), "%Y-%m-%d").ok())
}

/// A number of days from 1 to 36,500.
pub fn days_of(value: &Value) -> Option<i64> {
    value_as_i64(value).filter(|days| (1..=MAX_DAYS).contains(days))
}

/// The two values of a `between` rule.
pub fn between_of(value: &Value) -> Option<(&Value, &Value)> {
    match value.as_array()?.as_slice() {
        [low, high] => Some((low, high)),
        _ => None,
    }
}

/// An explicit value as stored marks compare it: `explicit`, `clean` or `""` for not set. A
/// null, list or object is no value at all, never "not set".
pub fn explicit_value(value: &Value) -> Option<&'static str> {
    if !is_scalar(value) {
        return None;
    }
    match value_text(value).trim().to_ascii_lowercase().as_str() {
        "" => Some(""),
        "e" | "explicit" => Some("explicit"),
        "c" | "clean" => Some("clean"),
        _ => None,
    }
}
