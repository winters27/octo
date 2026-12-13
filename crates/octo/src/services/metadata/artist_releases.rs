//! Reading an artist's album list in Apple's catalog beside the one Deezer gives: whether the two
//! lists are one artist's, and which of Apple's albums Deezer's list is missing.
//!
//! Two artists can share a name, so a name proves nothing here: the lists must hold the same
//! releases. An album is called missing only when nothing listed could be it. One the two catalogs
//! date, bracket or translate differently is left out, since a page that shows a record twice is
//! worse than one that lacks an edition.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use octo_core::common::SongIdentity;
use octo_core::last_fm::LastFmSearchRanking;
use octo_core::metadata::apple_as_deezer::{apple_id, artwork_barcodes, without_release_tail};
use octo_core::metadata::deezer_metadata_service::{AlbumHit, normalized_record_type, release_rank};
use regex::Regex;
use serde_json::Value;

/// The score from which two lists are one artist's: one release out on the very same day, or
/// two of one name and year, or three of one name.
pub const PROVEN: u32 = 3;
/// The score past which no other artist of the name is compared.
pub const CERTAIN: u32 = 8;

/// An album of no more songs than this is a single, whatever Apple calls it ("Digital 45").
const SINGLE_TRACKS: i64 = 2;

const SAME_DAY: u32 = 3;
const SAME_YEAR: u32 = 2;
const SAME_NAME: u32 = 1;

/// An album Apple's catalog lists for an artist.
#[derive(Debug, Clone, PartialEq)]
pub struct AppleRelease {
    pub hit: AlbumHit,
    /// Whether Apple files it under the artist, not only credits them beside another.
    pub own: bool,
    /// The artist credit as Apple writes it.
    pub credit: String,
    /// The barcode its artwork names, in the forms Deezer may know it by.
    pub barcodes: Vec<String>,
}

static TRAILING_BRACKET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*[(\[]([^()\[\]]*)[)\]]\s*$").expect("a valid pattern"));

static ANY_BRACKET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[(\[][^()\[\]]*[)\]]").expect("a valid pattern"));

static SAME_RECORD_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)\b(?:deluxe|editions?|versions?|remaster(?:ed)?|expanded|anniversary|explicit|clean|bonus
        |special|collector'?s|reissue|super|platinum|complete|definitive|box\s+set|mono|stereo
        |feat|ft|featuring|with|soundtrack|score|motion\s+picture|music\s+from)\b",
    )
    .expect("a valid pattern")
});

static OTHER_TAKE_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:remix(?:es|ed)?|rmx|mix(?:es)?|instrumentals?|acoustic|karaoke|demos?)\b")
        .expect("a valid pattern")
});

static LIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\blive\b").expect("a valid pattern"));

static EP_TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\s+ep\s*$").expect("a valid pattern"));

static ROMAN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[ivx]+$").expect("a valid pattern"));

const PLAIN_WORDS: [&str; 12] = [
    "the", "a", "an", "of", "and", "in", "on", "from", "to", "with", "vol", "volume",
];

const COMMON_TITLES: [&str; 9] = [
    "greatesthits",
    "thegreatesthits",
    "bestof",
    "thebestof",
    "live",
    "demo",
    "untitled",
    "singles",
    "christmas",
];

/// Apple's album object, in Deezer's shape, as a release of the artist Apple knows as `artist`.
pub fn apple_release(album: &Value, artist: u64) -> Option<AppleRelease> {
    let text = |name: &str| album.get(name).and_then(Value::as_str);
    let title = text("title")?.trim().to_string();
    let tracks = album.get("nb_tracks").and_then(Value::as_i64).unwrap_or(0);
    let id = album.get("id").map(Value::to_string)?;
    if title.is_empty() || tracks <= 0 {
        return None;
    }
    let cover = text("cover_xl");
    let released = text("release_date").map(str::to_string);
    Some(AppleRelease {
        own: album
            .pointer("/artist/id")
            .map(Value::to_string)
            .and_then(|id| apple_id(&id))
            == Some(artist),
        credit: album
            .pointer("/artist/name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        barcodes: cover.map(artwork_barcodes).unwrap_or_default(),
        hit: AlbumHit {
            deezer_id: id,
            title,
            artist: String::new(),
            cover_url: cover.map(str::to_string),
            year: released.as_deref().and_then(year_of),
            track_count: i32::try_from(tracks).unwrap_or(0),
            record_type: match text("record_type") {
                Some("album") if tracks <= SINGLE_TRACKS => Some("single".to_string()),
                kind => kind.map(str::to_string),
            },
            release_date: released,
            explicit_lyrics: album.get("explicit_lyrics").and_then(Value::as_bool),
        },
    })
}

/// How strongly the releases both lists hold say that `theirs` is the artist of `listed`, from 0.
/// The artist's own name and titles every artist uses count for nothing without the very day.
pub fn shared_releases(name: &str, listed: &[AlbumHit], theirs: &[AppleRelease]) -> u32 {
    let artist_key = SongIdentity::key(name);
    let mut by_record: HashMap<String, Vec<&AlbumHit>> = HashMap::new();
    for hit in listed {
        by_record.entry(Record::of(&hit.title).key).or_default().push(hit);
    }
    let mut counted = HashSet::new();
    let mut score = 0;
    for release in theirs.iter().filter(|release| release.own) {
        let key = Record::of(&release.hit.title).key;
        if key.is_empty() || counted.contains(&key) {
            continue;
        }
        let best = by_record
            .get(&key)
            .into_iter()
            .flatten()
            .map(|hit| {
                if exact_day(hit).is_some_and(|day| exact_day(&release.hit) == Some(day)) {
                    SAME_DAY
                } else if key == artist_key || COMMON_TITLES.contains(&key.as_str()) {
                    0
                } else if years_apart(hit, &release.hit).is_some_and(|apart| apart.abs() <= 1) {
                    SAME_YEAR
                } else {
                    SAME_NAME
                }
            })
            .max()
            .unwrap_or(0);
        if best > 0 {
            counted.insert(key);
            score += best;
        }
    }
    score
}

/// The releases of `theirs` that `listed` is missing, for the page of the artist `name`, as of
/// `today` (yyyy-MM-dd): out already, theirs (or an album that credits them by name), and not
/// something listed under another title, edition, date or script.
pub fn missing_releases(
    name: &str,
    listed: &[AlbumHit],
    theirs: Vec<AppleRelease>,
    today: &str,
) -> Vec<AppleRelease> {
    let known: Vec<Listed> = listed.iter().map(|hit| Listed::of(hit, name)).collect();
    let mut matched = vec![false; known.len()];
    let mut missing: Vec<AppleRelease> = Vec::new();
    for release in theirs {
        let this = Listed::of(&release.hit, name);
        let mut found = false;
        for (at, other) in known.iter().enumerate() {
            if this.is_the_same_as(other) {
                matched[at] = true;
                found = true;
            }
        }
        let out = release.hit.release_date.as_deref().is_none_or(|day| day <= today);
        if !found && out && belongs(&release, name) {
            missing.push(release);
        }
    }
    let unmatched: Vec<&Listed> = known
        .iter()
        .zip(&matched)
        .filter(|(_, matched)| !**matched)
        .map(|(listed, _)| listed)
        .collect();
    missing.retain(|release| {
        let this = Listed::of(&release.hit, name);
        !unmatched
            .iter()
            .any(|other| other.short == this.short && this.is_written_unlike(other))
    });
    missing
}

/// One of each record in `releases`: the better kind (two of one title would open as one album),
/// then the one with the most songs.
pub fn one_of_each(name: &str, mut releases: Vec<AppleRelease>) -> Vec<AppleRelease> {
    releases.sort_by_key(|release| {
        (
            release_rank(release.hit.record_type.as_deref()),
            std::cmp::Reverse(release.hit.track_count),
        )
    });
    let mut kept: Vec<Listed> = Vec::new();
    releases.retain(|release| {
        let this = Listed::of(&release.hit, name);
        let new = !kept.iter().any(|other| this.is_the_same_as(other));
        if new {
            kept.push(this);
        }
        new
    });
    releases
}

/// Whether none of a search's albums carries every word searched, in its title or its artist's
/// name. The last word may still be being typed. A single word is never called lacking.
pub fn lacks_the_album(query: &str, albums: &[AlbumHit]) -> bool {
    let asked = words_of(query);
    asked.len() > 1 && !albums.iter().any(|album| carries(album, &asked))
}

/// `found` led by the albums of `lacking` that carry every word searched and are not in it.
pub fn with_lacking_albums(
    query: &str,
    lacking: Vec<AlbumHit>,
    found: Vec<AlbumHit>,
    limit: i32,
) -> Vec<AlbumHit> {
    let asked = words_of(query);
    let record = |album: &AlbumHit| (SongIdentity::key(&album.artist), Record::of(&album.title).key);
    let known: HashSet<(String, String)> = found.iter().map(record).collect();
    lacking
        .into_iter()
        .filter(|album| carries(album, &asked) && !known.contains(&record(album)))
        .chain(found)
        .take(usize::try_from(limit).unwrap_or(0))
        .collect()
}

fn carries(album: &AlbumHit, asked: &[String]) -> bool {
    let held = words_of(&format!("{} {}", album.title, album.artist));
    asked.iter().enumerate().all(|(at, word)| {
        held.contains(word) || (at + 1 == asked.len() && held.iter().any(|held| held.starts_with(word)))
    })
}

fn belongs(release: &AppleRelease, name: &str) -> bool {
    if release.own {
        return true;
    }
    let single = normalized_record_type(release.hit.record_type.as_deref()).as_deref() == Some("single");
    let credit = SongIdentity::parse_artists(&release.credit);
    !single
        && credit
            .names
            .iter()
            .chain(&credit.featured)
            .any(|credited| SongIdentity::same_artist_name(credited, name))
}

/// A release title read as the record it names: its key without the edition, guest, soundtrack and
/// live brackets that trail it.
struct Record {
    key: String,
    live: bool,
}

impl Record {
    fn of(title: &str) -> Self {
        let (title, _) = without_release_tail(title);
        let mut text = title;
        let mut live = false;
        while let Some(found) = TRAILING_BRACKET.captures(&text) {
            let start = found.get(0).expect("a match has its whole text").start();
            let inner = &found[1];
            let says_live = LIVE.is_match(inner);
            let same = says_live || (SAME_RECORD_WORDS.is_match(inner) && !OTHER_TAKE_WORDS.is_match(inner));
            if start == 0 || !same {
                break;
            }
            live |= says_live;
            text.truncate(start);
        }
        let without_ep = EP_TAIL.replace(&text, "");
        let key = SongIdentity::key(&without_ep);
        Self {
            key: if key.is_empty() {
                SongIdentity::key(&text)
            } else {
                key
            },
            live,
        }
    }
}

/// A release as the two lists are compared by.
struct Listed {
    title_key: String,
    record: Record,
    other_take: bool,
    live: bool,
    year: Option<i32>,
    day: Option<String>,
    short: bool,
    latin: Option<bool>,
    words: HashSet<String>,
    numbers: Vec<String>,
}

impl Listed {
    fn of(hit: &AlbumHit, artist: &str) -> Self {
        let artist_words: HashSet<String> = words_of(artist).into_iter().collect();
        let plain = ANY_BRACKET.replace_all(&hit.title, " ").into_owned();
        let (mut numbers, words): (Vec<String>, Vec<String>) = words_of(&plain)
            .into_iter()
            .partition(|word| word.bytes().any(|b| b.is_ascii_digit()) || ROMAN.is_match(word));
        numbers.sort();
        let mut record = Record::of(&hit.title);
        if let Some(rest) = record.key.strip_prefix(&SongIdentity::key(artist))
            && !rest.is_empty()
        {
            record.key = rest.to_string();
        }
        Self {
            title_key: SongIdentity::key(&hit.title),
            record,
            other_take: OTHER_TAKE_WORDS.is_match(&hit.title),
            live: LIVE.is_match(&hit.title),
            year: hit.year,
            day: exact_day(hit).map(str::to_string),
            short: matches!(
                normalized_record_type(hit.record_type.as_deref()).as_deref(),
                Some("single" | "ep")
            ),
            latin: hit
                .title
                .chars()
                .any(char::is_alphabetic)
                .then(|| !LastFmSearchRanking::has_non_latin_letter(&hit.title)),
            words: words
                .into_iter()
                .filter(|word| !artist_words.contains(word) && !PLAIN_WORDS.contains(&word.as_str()))
                .collect(),
            numbers,
        }
    }

    fn is_the_same_as(&self, listed: &Listed) -> bool {
        self.title_key == listed.title_key
            || self.names_the_record_of(listed)
            || self.came_out_with(listed)
            || self.is_worded_like(listed)
    }

    fn is_written_unlike(&self, listed: &Listed) -> bool {
        matches!((self.latin, listed.latin), (Some(this), Some(other)) if this != other)
    }

    fn words_shared_with(&self, listed: &Listed) -> usize {
        self.words.intersection(&listed.words).count()
    }

    /// Long titles of one record said a little differently, as classical ones are: most words the
    /// same, and the same numbers (or, of many shared words, no number against the other's).
    fn is_worded_like(&self, listed: &Listed) -> bool {
        if self.other_take != listed.other_take || self.live != listed.live {
            return false;
        }
        let shared = self.words_shared_with(listed);
        let (fewest, most) = {
            let (a, b) = (self.words.len(), listed.words.len());
            (a.min(b), a.max(b))
        };
        let numbers_agree = self.numbers == listed.numbers
            || (shared >= 4
                && (self.numbers.iter().all(|n| listed.numbers.contains(n))
                    || listed.numbers.iter().all(|n| self.numbers.contains(n))));
        shared >= 3 && shared * 4 >= fewest * 3 && shared * 2 >= most && numbers_agree
    }

    fn names_the_record_of(&self, listed: &Listed) -> bool {
        if self.record.key.is_empty() || self.record.key != listed.record.key {
            return false;
        }
        let a_later_concert = self.record.live
            && !listed.record.live
            && matches!((self.year, listed.year), (Some(this), Some(other)) if this > other + 1);
        !a_later_concert
    }

    fn came_out_with(&self, listed: &Listed) -> bool {
        if self.day.is_none() || self.day != listed.day || self.short != listed.short {
            return false;
        }
        if self.is_written_unlike(listed) {
            return true;
        }
        let fewest = self.words.len().min(listed.words.len());
        self.other_take == listed.other_take
            && self.numbers == listed.numbers
            && self.words_shared_with(listed) * 2 >= fewest
    }
}

fn words_of(text: &str) -> Vec<String> {
    SongIdentity::fold(text)
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(SongIdentity::key)
        .collect()
}

/// The day a release came out, when its date names one: catalogs write the first of January for a
/// year alone.
fn exact_day(hit: &AlbumHit) -> Option<&str> {
    hit.release_date.as_deref().filter(|day| !day.ends_with("-01-01"))
}

fn years_apart(a: &AlbumHit, b: &AlbumHit) -> Option<i32> {
    Some(a.year? - b.year?)
}

fn year_of(day: &str) -> Option<i32> {
    day.get(..4)?.parse().ok().filter(|year| *year > 0)
}

#[cfg(test)]
#[path = "artist_releases_tests.rs"]
mod tests;
