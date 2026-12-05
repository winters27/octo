//! The library's reports, stored as JSON by kind (the schema keeps the last 50 of each), and
//! the bodies and comparisons of Navidrome mode: parity, continuity, adoption and skipped aliases.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, SecondsFormat};
use octo_library::ids::go_lower;
use octo_library::{LibPath, SongFacts};
use rusqlite::{Connection, OptionalExtension, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::error::LibraryError;
use super::kinds::{PairingOutcome, ReportKind};
use super::meta;

/// Examples a finding shows.
pub const EXAMPLES: usize = 20;

/// Examples a parity field keeps while the walk runs, so rows that change can be left out after.
const KEPT_EXAMPLES: usize = EXAMPLES * 4;

/// What separates the two parts of a pair tag's value (a role and a name, a language and a text).
pub const PAIR_SEPARATOR: char = '\u{200b}';

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredReport {
    pub pk: i64,
    pub kind: ReportKind,
    pub created_utc: i64,
    pub body: Value,
}

fn body_text<T: Serialize + ?Sized>(kind: ReportKind, body: &T) -> Result<String, LibraryError> {
    serde_json::to_string(body).map_err(|error| LibraryError::Stored {
        key: format!("report:{}", kind.name()),
        reason: error.to_string(),
    })
}

/// Stores a report and answers its key.
pub fn write<T: Serialize + ?Sized>(
    conn: &Connection,
    kind: ReportKind,
    now_ms: i64,
    body: &T,
) -> Result<i64, LibraryError> {
    let text = body_text(kind, body)?;
    conn.execute(
        "INSERT INTO report (kind, created_utc, body) VALUES (?1, ?2, ?3)",
        params![kind, now_ms, text],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Stores a report unless the newest of its kind has the same body; answers the new key.
pub fn write_if_changed<T: Serialize + ?Sized>(
    conn: &Connection,
    kind: ReportKind,
    now_ms: i64,
    body: &T,
) -> Result<Option<i64>, LibraryError> {
    let text = body_text(kind, body)?;
    let newest: Option<String> = conn
        .query_row(
            "SELECT body FROM report WHERE kind = ?1 ORDER BY pk DESC LIMIT 1",
            [kind],
            |row| row.get(0),
        )
        .optional()?;
    if newest.as_deref() == Some(text.as_str()) {
        return Ok(None);
    }
    conn.execute(
        "INSERT INTO report (kind, created_utc, body) VALUES (?1, ?2, ?3)",
        params![kind, now_ms, text],
    )?;
    Ok(Some(conn.last_insert_rowid()))
}

/// The newest reports of a kind, newest first.
pub fn list(conn: &Connection, kind: ReportKind, limit: usize) -> Result<Vec<StoredReport>, LibraryError> {
    let mut statement =
        conn.prepare("SELECT pk, created_utc, body FROM report WHERE kind = ?1 ORDER BY pk DESC LIMIT ?2")?;
    let rows = statement
        .query_map(params![kind, i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(pk, created_utc, text)| {
            let body = serde_json::from_str(&text).map_err(|error| LibraryError::Stored {
                key: format!("report:{pk}"),
                reason: error.to_string(),
            })?;
            Ok(StoredReport {
                pk,
                kind,
                created_utc,
                body,
            })
        })
        .collect()
}

pub fn latest(conn: &Connection, kind: ReportKind) -> Result<Option<StoredReport>, LibraryError> {
    Ok(list(conn, kind, 1)?.pop())
}

pub fn latest_body<T: DeserializeOwned>(
    conn: &Connection,
    kind: ReportKind,
) -> Result<Option<T>, LibraryError> {
    let Some(report) = latest(conn, kind)? else {
        return Ok(None);
    };
    serde_json::from_value(report.body)
        .map(Some)
        .map_err(|error| LibraryError::Stored {
            key: format!("report:{}", report.pk),
            reason: error.to_string(),
        })
}

/// What the newest album-rule, version and settings reports say on the dashboard card now;
/// empty when there is nothing to say.
pub fn card_lines(conn: &Connection) -> Result<Vec<String>, LibraryError> {
    use super::album_rule::AlbumRuleReport;
    use super::navidrome_walk::{SettingsRead, SettingsReport, VersionReport};
    let mut lines = Vec::new();
    if let Some(line) =
        latest_body::<AlbumRuleReport>(conn, ReportKind::AlbumRule)?.and_then(|report| report.line)
    {
        lines.push(line);
    }
    if let Some(line) =
        latest_body::<VersionReport>(conn, ReportKind::Version)?.and_then(|report| report.line)
    {
        lines.push(line);
    }
    if let Some(report) = latest_body::<SettingsReport>(conn, ReportKind::Settings)? {
        let assumed = report.settings.assumed_default.len();
        match report.read {
            SettingsRead::Refused => {
                lines.push(
                    "Navidrome did not share its settings, so Octo assumes Navidrome's defaults".to_owned(),
                );
            }
            SettingsRead::Kept => lines.push(
                "Navidrome stopped sharing its settings; Octo keeps the ones it read before".to_owned(),
            ),
            SettingsRead::Read if assumed > 0 => lines.push(format!(
                "Navidrome did not say {assumed} of its settings; Octo assumes their defaults"
            )),
            SettingsRead::Read => {}
        }
    }
    Ok(lines)
}

/// A count with its first examples.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    pub count: u64,
    pub examples: Vec<String>,
}

impl Found {
    pub fn add(&mut self, example: impl FnOnce() -> String) {
        self.count += 1;
        if self.examples.len() < EXAMPLES {
            self.examples.push(example());
        }
    }

    pub fn absorb(&mut self, other: Found) {
        self.count += other.count;
        for example in other.examples {
            if self.examples.len() >= EXAMPLES {
                break;
            }
            self.examples.push(example);
        }
    }
}

/// One field of one song that differs, as each side shows it after normalizing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FieldExample {
    pub path: String,
    pub octo: Value,
    pub navidrome: Value,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FieldFound {
    pub count: u64,
    pub examples: Vec<FieldExample>,
}

/// Album `createdAt` of albums Octo inserted after adoption began, before Navidrome's is taken.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumCreated {
    pub compared: u64,
    pub differ: Found,
}

/// What the walk read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalkFacts {
    pub song_rows: u64,
    pub missing_rows: u64,
    /// Whether Navidrome offered its missing list.
    pub missing_list: bool,
    pub album_rows: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ParityReport {
    pub walk: i64,
    pub navidrome_version: Option<String>,
    /// The rule table the library's ids follow.
    pub rules_version: String,
    pub derive_key: String,
    /// Rows of Navidrome's in this library, missing ones included.
    pub navidrome_rows: u64,
    pub navidrome_missing_rows: u64,
    /// Rows of Navidrome's other libraries, left out.
    pub other_library_rows: u64,
    /// Rows of this Navidrome library outside the folder Octo's library covers.
    pub outside_root: Found,
    /// Rows both sides hold present whose fields were compared.
    pub matched: u64,
    /// Every compared field by Navidrome's name, with how many rows differ.
    pub fields: BTreeMap<String, FieldFound>,
    pub rows_differing: u64,
    /// Rows a pass changed while the walk ran, left out of the counts.
    pub changed_during_walk: u64,
    /// Paths Navidrome lists that Octo has no row for.
    pub navidrome_only: Found,
    /// Present Octo rows Navidrome lists nothing for.
    pub octo_only: Found,
    /// The same for rows Octo read with ffprobe, which Navidrome cannot open.
    pub octo_only_ffprobe: Found,
    /// Rows Navidrome has not scanned since the settings changed.
    pub navidrome_not_rescanned: u64,
    /// Rows Octo has not derived again since the settings changed.
    pub octo_not_rederived: u64,
    pub birth_compared: u64,
    pub album_created: AlbumCreated,
    /// Paths that are not UTF-8 and match more than one of Octo's rows.
    pub odd_names: Found,
    pub assumed_default: Vec<String>,
    pub settings_stale_since_ms: Option<i64>,
    pub walk_facts: WalkFacts,
}

/// A recorded change where Octo and Navidrome decided differently.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Divergence {
    pub path: String,
    pub octo_id: String,
    pub navidrome_id: Option<String>,
    pub outcome: PairingOutcome,
    pub walk: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinuityReport {
    pub walk: i64,
    /// Outcomes this walk recorded, by name.
    pub checked: BTreeMap<String, u64>,
    /// Every recorded outcome of the library, by name.
    pub totals: BTreeMap<String, u64>,
    /// Changes Navidrome has not scanned yet.
    pub waiting: u64,
    /// The newest divergences.
    pub divergences: Vec<Divergence>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptionReport {
    pub walk: i64,
    pub first: bool,
    /// Track ids only, by path: Navidrome is older than Octo's rule tables.
    pub path_only: bool,
    /// Navidrome rows with an Octo row at their path.
    pub matched: u64,
    pub ids_taken: u64,
    /// Missing Octo rows merged into the row at a path that took their id.
    pub merged: Found,
    /// Ids Navidrome gives a path while a present Octo row elsewhere holds them: Navidrome has
    /// not scanned Octo's move yet. The row at the path keeps its id until it has.
    pub navidrome_behind: Found,
    /// Navidrome lists the song as missing while Octo finds its file.
    pub missing_file_present: Found,
    pub adopted_missing: u64,
    /// Paths Octo had no row for, inserted as missing with Navidrome's id.
    pub inserted_missing: Found,
    /// Navidrome's rows whose id Octo keeps as an alias of another song, so none was inserted.
    pub missing_as_alias: Found,
    /// Paths Navidrome lists twice; the other row's id became the kept row's alias.
    pub duplicate_paths: Found,
    pub dates_adopted: u64,
    pub albums_dated: u64,
    /// Navidrome albums whose id names no album of Octo's.
    pub albums_unmatched: Found,
    pub album_aliases: u64,
    pub artist_aliases: u64,
    /// Navidrome albums whose songs are spread evenly over Octo albums.
    pub album_ties: Found,
    pub artists_unpaired: Found,
    /// Navidrome artists paired with more than one Octo artist.
    pub artist_conflicts: Found,
    /// Aliases not written because the id is live on another row.
    pub skipped_aliases: Found,
    /// Rows found by the walk that a pass changed before adoption.
    pub changed_during_walk: Found,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AliasSkippedReport {
    pub walk: i64,
    pub skipped: Found,
}

/// What a library keeps of the pairing rows it folded: every outcome counted so far, and the
/// newest divergences.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingKept {
    pub totals: BTreeMap<String, u64>,
    pub divergences: Vec<Divergence>,
}

/// The meta key of a library's folded pairing outcomes.
pub fn pairing_kept_key(lib: i64) -> String {
    format!("pairing_kept:{lib}")
}

/// The newest outcomes of the library's recorded changes, with this walk's counts. The totals
/// and divergences count what earlier adoptions folded as well as the checked rows still held.
pub fn continuity(
    conn: &Connection,
    lib: i64,
    walk: i64,
    checked: BTreeMap<String, u64>,
    waiting: u64,
) -> Result<ContinuityReport, LibraryError> {
    let kept: PairingKept = meta::get_json(conn, &pairing_kept_key(lib))?.unwrap_or_default();
    let mut totals = kept.totals;
    {
        let mut statement = conn.prepare(
            "SELECT outcome, count(*) FROM pairing
             WHERE lib = ?1 AND outcome IS NOT NULL GROUP BY outcome",
        )?;
        let rows = statement.query_map([lib], |row| {
            Ok((row.get::<_, PairingOutcome>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (outcome, count) = row?;
            *totals.entry(outcome.name().to_owned()).or_default() += u64::try_from(count).unwrap_or(0);
        }
    }
    let mut statement = conn.prepare(
        "SELECT coalesce(to_path, from_path), octo_id, navidrome_id, outcome, checked_walk
         FROM pairing
         WHERE lib = ?1
           AND outcome IN ('octo-kept-navidrome-lost', 'octo-lost-navidrome-kept', 'order-differs')
         ORDER BY checked_utc DESC, pk DESC LIMIT ?2",
    )?;
    let mut divergences = statement
        .query_map(params![lib, EXAMPLES as i64], |row| {
            Ok(Divergence {
                path: row
                    .get::<_, Option<Vec<u8>>>(0)?
                    .map(|bytes| LibPath::from_bytes(bytes).display().into_owned())
                    .unwrap_or_default(),
                octo_id: row.get(1)?,
                navidrome_id: row.get(2)?,
                outcome: row.get(3)?,
                walk: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Rows still held were checked after every folded one, so they come first.
    divergences.extend(kept.divergences);
    divergences.truncate(EXAMPLES);
    Ok(ContinuityReport {
        walk,
        checked,
        totals,
        waiting,
        divergences,
    })
}

/// Folds a library's checked pairing rows into its kept totals and examples once `report`, the
/// continuity report built from them, is written, then deletes them: no later adoption reads a
/// checked row again. Unchecked rows stay for the adoption that checks them.
pub fn fold_checked(conn: &Connection, lib: i64, report: &ContinuityReport) -> Result<(), LibraryError> {
    let kept = PairingKept {
        totals: report.totals.clone(),
        divergences: report.divergences.clone(),
    };
    meta::set_json(conn, &pairing_kept_key(lib), &kept)?;
    conn.execute(
        "DELETE FROM pairing WHERE lib = ?1 AND outcome IS NOT NULL",
        [lib],
    )?;
    Ok(())
}

/// How a field's two sides are made comparable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Text,
    Number,
    Flag,
    /// A duration in seconds, compared as the `f32` Navidrome keeps.
    Seconds,
    /// A float that may be null.
    Real,
    Lyrics,
    Tags,
    Participants,
    Genres,
}

/// Every field of Navidrome's `media_file` that Octo's row holds, by Navidrome's JSON name.
pub const SONG_FIELDS: [(&str, Shape); 56] = [
    ("title", Shape::Text),
    ("album", Shape::Text),
    ("artist", Shape::Text),
    ("artistId", Shape::Text),
    ("albumArtist", Shape::Text),
    ("albumArtistId", Shape::Text),
    ("hasCoverArt", Shape::Flag),
    ("trackNumber", Shape::Number),
    ("discNumber", Shape::Number),
    ("discSubtitle", Shape::Text),
    ("year", Shape::Number),
    ("date", Shape::Text),
    ("originalYear", Shape::Number),
    ("originalDate", Shape::Text),
    ("releaseYear", Shape::Number),
    ("releaseDate", Shape::Text),
    ("suffix", Shape::Text),
    ("duration", Shape::Seconds),
    ("bitRate", Shape::Number),
    ("sampleRate", Shape::Number),
    ("bitDepth", Shape::Number),
    ("channels", Shape::Number),
    ("codec", Shape::Text),
    ("genre", Shape::Text),
    ("sortTitle", Shape::Text),
    ("sortAlbumName", Shape::Text),
    ("sortArtistName", Shape::Text),
    ("sortAlbumArtistName", Shape::Text),
    ("orderTitle", Shape::Text),
    ("orderAlbumName", Shape::Text),
    ("orderArtistName", Shape::Text),
    ("orderAlbumArtistName", Shape::Text),
    ("compilation", Shape::Flag),
    ("comment", Shape::Text),
    ("lyrics", Shape::Lyrics),
    ("bpm", Shape::Number),
    ("explicitStatus", Shape::Text),
    ("catalogNum", Shape::Text),
    ("mbzRecordingID", Shape::Text),
    ("mbzReleaseTrackId", Shape::Text),
    ("mbzAlbumId", Shape::Text),
    ("mbzReleaseGroupId", Shape::Text),
    ("mbzArtistId", Shape::Text),
    ("mbzAlbumArtistId", Shape::Text),
    ("mbzAlbumType", Shape::Text),
    ("mbzAlbumComment", Shape::Text),
    ("rgAlbumGain", Shape::Real),
    ("rgAlbumPeak", Shape::Real),
    ("rgTrackGain", Shape::Real),
    ("rgTrackPeak", Shape::Real),
    ("tags", Shape::Tags),
    ("participants", Shape::Participants),
    ("genres", Shape::Genres),
    ("albumId", Shape::Text),
    ("folderId", Shape::Text),
    ("size", Shape::Number),
];

/// The field compared only for rows whose creation time is the file's own.
pub const BIRTH_TIME: &str = "birthTime";

/// The name of a compared field by its place: the song fields, then the birth time.
fn field_name(at: usize) -> &'static str {
    SONG_FIELDS.get(at).map_or(BIRTH_TIME, |(name, _)| name)
}

/// One artist credit of an Octo song, with the artist row's key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credit {
    pub rk: i64,
    pub role: String,
    pub sub_role: String,
    pub id: String,
    pub name: String,
}

/// An Octo song row as the parity report compares it.
pub struct OctoSong<'a> {
    pub facts: &'a SongFacts,
    pub album_id: &'a str,
    pub folder_id: &'a str,
    pub size: i64,
    pub credits: &'a [Credit],
    /// Genre ids and names in the song's order.
    pub genres: &'a [(String, String)],
}

/// An Octo song as Navidrome's JSON names its fields.
pub fn octo_json(song: &OctoSong<'_>) -> Map<String, Value> {
    let f = song.facts;
    let mut participants = Map::new();
    for credit in song.credits {
        if let Value::Array(list) = participants
            .entry(credit.role.clone())
            .or_insert_with(|| Value::Array(Vec::new()))
        {
            list.push(json!({ "id": credit.id, "name": credit.name, "subRole": credit.sub_role }));
        }
    }
    let genres: Vec<Value> = song
        .genres
        .iter()
        .map(|(id, name)| json!({ "id": id, "name": name }))
        .collect();
    let mut out = Map::new();
    let mut put = |name: &str, value: Value| {
        out.insert(name.to_owned(), value);
    };
    put("title", json!(f.title));
    put("album", json!(f.album));
    put("artist", json!(f.artist));
    put("artistId", json!(f.artist_id));
    put("albumArtist", json!(f.album_artist));
    put("albumArtistId", json!(f.album_artist_id));
    put("hasCoverArt", json!(f.has_cover_art));
    put("trackNumber", json!(f.track_number));
    put("discNumber", json!(f.disc_number));
    put("discSubtitle", json!(f.disc_subtitle));
    put("year", json!(f.year));
    put("date", json!(f.date));
    put("originalYear", json!(f.original_year));
    put("originalDate", json!(f.original_date));
    put("releaseYear", json!(f.release_year));
    put("releaseDate", json!(f.release_date));
    put("suffix", json!(f.suffix));
    put("duration", json!(f.duration));
    put("bitRate", json!(f.bit_rate));
    put("sampleRate", json!(f.sample_rate));
    put("bitDepth", json!(f.bit_depth));
    put("channels", json!(f.channels));
    put("codec", json!(f.codec));
    put("genre", json!(f.genre));
    put("sortTitle", json!(f.sort_title));
    put("sortAlbumName", json!(f.sort_album_name));
    put("sortArtistName", json!(f.sort_artist_name));
    put("sortAlbumArtistName", json!(f.sort_album_artist_name));
    put("orderTitle", json!(f.order_title));
    put("orderAlbumName", json!(f.order_album_name));
    put("orderArtistName", json!(f.order_artist_name));
    put("orderAlbumArtistName", json!(f.order_album_artist_name));
    put("compilation", json!(f.compilation));
    put("comment", json!(f.comment));
    put("lyrics", json!(f.lyrics));
    put("bpm", json!(f.bpm));
    put("explicitStatus", json!(f.explicit_status));
    put("catalogNum", json!(f.catalog_num));
    put("mbzRecordingID", json!(f.mbz_recording_id));
    put("mbzReleaseTrackId", json!(f.mbz_release_track_id));
    put("mbzAlbumId", json!(f.mbz_album_id));
    put("mbzReleaseGroupId", json!(f.mbz_release_group_id));
    put("mbzArtistId", json!(f.mbz_artist_id));
    put("mbzAlbumArtistId", json!(f.mbz_album_artist_id));
    put("mbzAlbumType", json!(f.mbz_album_type));
    put("mbzAlbumComment", json!(f.mbz_album_comment));
    put("rgAlbumGain", json!(f.rg_album_gain));
    put("rgAlbumPeak", json!(f.rg_album_peak));
    put("rgTrackGain", json!(f.rg_track_gain));
    put("rgTrackPeak", json!(f.rg_track_peak));
    put("tags", json!(f.tags));
    put("participants", Value::Object(participants));
    put("genres", Value::Array(genres));
    put("albumId", json!(song.album_id));
    put("folderId", json!(song.folder_id));
    put("size", json!(song.size));
    out
}

/// A field's value made comparable: absent and null read as the empty value of the shape, and
/// lists whose order Navidrome takes from Go map iteration are sorted.
pub fn normal(shape: Shape, value: Option<&Value>) -> Value {
    let value = value.unwrap_or(&Value::Null);
    match shape {
        Shape::Text => Value::String(match value {
            Value::Null => String::new(),
            Value::String(text) => text.clone(),
            other => other.to_string(),
        }),
        Shape::Number => json!(
            value
                .as_i64()
                .or_else(|| value.as_f64().map(|number| number as i64))
                .unwrap_or(0)
        ),
        Shape::Flag => Value::Bool(value.as_bool().unwrap_or(false)),
        Shape::Seconds => Value::String((value.as_f64().unwrap_or(0.0) as f32).to_string()),
        Shape::Real => value.as_f64().map_or(Value::Null, |real| json!(real)),
        Shape::Lyrics => lyrics_set(value),
        Shape::Tags => tag_map(value),
        Shape::Participants => participant_map(value),
        Shape::Genres => genre_list(value),
    }
}

/// JSON text with every object's keys in byte order.
pub fn canonical(value: &Value) -> String {
    serde_json::to_string(&sorted(value)).expect("a JSON value serializes")
}

fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for key in keys {
                out.insert(key.clone(), sorted(&map[key]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// Lyrics are stored as JSON text of a list; the entries are compared as a set.
fn lyrics_set(value: &Value) -> Value {
    let entries = match value {
        Value::Null => Vec::new(),
        Value::String(text) if text.is_empty() => Vec::new(),
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Array(entries)) => entries,
            Ok(Value::Null) => Vec::new(),
            _ => return Value::String(text.clone()),
        },
        Value::Array(entries) => entries.clone(),
        other => return other.clone(),
    };
    let mut entries: Vec<Value> = entries.iter().map(sorted).collect();
    entries.sort_by_key(canonical);
    Value::Array(entries)
}

fn is_pair_tag(name: &str, values: &[Value]) -> bool {
    name == "performer"
        || name == "lyrics"
        || name.starts_with("lyrics:")
        || values
            .iter()
            .any(|value| value.as_str().is_some_and(|text| text.contains(PAIR_SEPARATOR)))
}

/// Tags by name with no empty list; the values of pair tags are compared as a set, every other
/// tag's values in their order.
fn tag_map(value: &Value) -> Value {
    let mut out = Map::new();
    if let Some(map) = value.as_object() {
        let mut names: Vec<&String> = map.keys().collect();
        names.sort();
        for name in names {
            let mut values: Vec<Value> = match &map[name] {
                Value::Array(items) => items.clone(),
                Value::Null => Vec::new(),
                other => vec![other.clone()],
            };
            if values.is_empty() {
                continue;
            }
            if is_pair_tag(name, &values) {
                values.sort_by_key(canonical);
            }
            out.insert(name.clone(), Value::Array(values));
        }
    }
    Value::Object(out)
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Credits by role: id, lowercased name and sub-role; performers compared as a set.
fn participant_map(value: &Value) -> Value {
    let mut out = Map::new();
    if let Some(map) = value.as_object() {
        let mut roles: Vec<&String> = map.keys().collect();
        roles.sort();
        for role in roles {
            let mut credits: Vec<Value> = map[role]
                .as_array()
                .map(|list| {
                    list.iter()
                        .map(|credit| {
                            json!({
                                "id": text_of(credit, "id"),
                                "name": go_lower(text_of(credit, "name")),
                                "subRole": text_of(credit, "subRole"),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if credits.is_empty() {
                continue;
            }
            if role == "performer" {
                credits.sort_by_key(canonical);
            }
            out.insert(role.clone(), Value::Array(credits));
        }
    }
    Value::Object(out)
}

fn genre_list(value: &Value) -> Value {
    Value::Array(
        value
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|genre| json!({ "id": text_of(genre, "id"), "name": text_of(genre, "name") }))
                    .collect()
            })
            .unwrap_or_default(),
    )
}

/// A time as RFC 3339 text in milliseconds, UTC.
pub fn time_text(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_default()
}

/// A Navidrome time (RFC 3339, nanoseconds) in milliseconds; Go's zero time reads as none.
pub fn parse_time_ms(text: &str) -> Option<i64> {
    if text.is_empty() || text.starts_with("0001-01-01") {
        return None;
    }
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// The parity findings of one walk, before rows that changed during it are left out.
#[derive(Clone, Debug, Default)]
pub struct ParityTally {
    matched: u64,
    birth_compared: u64,
    /// Each row with a difference: its key, the generation read, and the fields that differ.
    rows: Vec<(i64, i64, Vec<usize>)>,
    examples: BTreeMap<usize, Vec<(i64, FieldExample)>>,
}

impl ParityTally {
    /// Compares one song both sides hold present; answers whether a field differs. `birth` is
    /// Octo's birth time with Navidrome's `birthTime`, given only for rows whose time is the
    /// file's own.
    pub fn compare(
        &mut self,
        sk: i64,
        generation: i64,
        path: &str,
        octo: &Map<String, Value>,
        navidrome: &Value,
        birth: Option<(i64, Option<&str>)>,
    ) -> bool {
        self.matched += 1;
        let mut differing = Vec::new();
        for (at, (name, shape)) in SONG_FIELDS.iter().enumerate() {
            let ours = normal(*shape, octo.get(*name));
            let theirs = normal(*shape, navidrome.get(*name));
            if ours != theirs {
                self.note(at, sk, path, ours, theirs);
                differing.push(at);
            }
        }
        if let Some((octo_ms, theirs)) = birth {
            self.birth_compared += 1;
            let ours = Value::String(time_text(octo_ms));
            let theirs = theirs
                .and_then(parse_time_ms)
                .map_or(Value::Null, |ms| Value::String(time_text(ms)));
            if ours != theirs {
                let at = SONG_FIELDS.len();
                self.note(at, sk, path, ours, theirs);
                differing.push(at);
            }
        }
        if differing.is_empty() {
            return false;
        }
        self.rows.push((sk, generation, differing));
        true
    }

    fn note(&mut self, at: usize, sk: i64, path: &str, octo: Value, navidrome: Value) {
        let kept = self.examples.entry(at).or_default();
        if kept.len() < KEPT_EXAMPLES {
            kept.push((
                sk,
                FieldExample {
                    path: path.to_owned(),
                    octo,
                    navidrome,
                },
            ));
        }
    }

    /// The keys of rows with a difference.
    pub fn differing(&self) -> Vec<i64> {
        self.rows.iter().map(|(sk, _, _)| *sk).collect()
    }

    pub fn absorb(&mut self, other: ParityTally) {
        self.matched += other.matched;
        self.birth_compared += other.birth_compared;
        self.rows.extend(other.rows);
        for (at, examples) in other.examples {
            let kept = self.examples.entry(at).or_default();
            for example in examples {
                if kept.len() >= KEPT_EXAMPLES {
                    break;
                }
                kept.push(example);
            }
        }
    }

    /// The findings into `report`, leaving out rows whose generation is not the one read
    /// (`now` holds the generation of each differing row now; a row gone is absent).
    pub fn finish(self, mut report: ParityReport, now: &HashMap<i64, i64>) -> ParityReport {
        let mut changed: HashSet<i64> = HashSet::new();
        let mut counts = vec![0u64; SONG_FIELDS.len() + 1];
        for (sk, generation, fields) in &self.rows {
            if now.get(sk) != Some(generation) {
                changed.insert(*sk);
                continue;
            }
            report.rows_differing += 1;
            for at in fields {
                counts[*at] += 1;
            }
        }
        report.changed_during_walk += changed.len() as u64;
        report.matched = self.matched;
        report.birth_compared = self.birth_compared;
        for (at, count) in counts.into_iter().enumerate() {
            let examples = self
                .examples
                .get(&at)
                .map(|kept| {
                    kept.iter()
                        .filter(|(sk, _)| !changed.contains(sk))
                        .take(EXAMPLES)
                        .map(|(_, example)| example.clone())
                        .collect()
                })
                .unwrap_or_default();
            report
                .fields
                .insert(field_name(at).to_owned(), FieldFound { count, examples });
        }
        report
    }
}

#[cfg(test)]
#[path = "reports_tests.rs"]
mod tests;
