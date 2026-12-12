//! The order of what Last.fm's track.search answers, after [`LastFmSearchCleanup`] has put the
//! names right.
//!
//! [`LastFmSearchCleanup`]: super::LastFmSearchCleanup

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::last_fm_service::SimilarTrack;
use crate::common::song_versions::{has_variant_word, strip_versions};
use crate::common::{SearchMatch, SongIdentity};
use crate::fingerprint::name_check::fold_every_form;

/// One letter of any script.
static LETTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{L}").expect("a valid pattern"));

/// Share of an artist and title's letters that has to be in another script for the row to count
/// as that script: more than half.
const NON_LATIN_SHARE: f64 = 0.5;

/// How well a row matches the whole query, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchTier {
    /// The title is the query ("on the side"), with or without its version markers or guest
    /// credits, or the artist and title together are ("yit on the side", "on the side yit").
    Exact,
    /// The artist is the query ("adele").
    Artist,
    /// Anything else: the title or artist only contains the words ("Dawn On The Side").
    Other,
}

/// track.search ranks by fuzzy relevance, so "adele" answers with Skyfall (1.4 M listeners)
/// before Rolling in the Deep (2.7 M), and the first rows of a search are whatever matched the
/// text best rather than what people listen to. Every row carries its listener count, so the
/// answer is put in that order instead, after steps that would otherwise let noise reach the
/// top:
///
///   1. Versions of one song ("Hello", "Hello - Live", "Hello (2011 Remaster)") are one row, the
///      most listened. Remixes and features are other songs and stay. A query that names a take
///      ("love story taylor's version") folds nothing, and a version whose marker shares a word
///      with the query keeps its own row, so the take asked for is never folded away.
///   2. For a Latin query, rows whose letters are mostly in another script ("Adele" answered with
///      Cyrillic scrobbles of a cover) go after every Latin row. They stay listed, since a
///      romanized search ("yorushika") can have its real answers in the native script. A Latin
///      title with one Greek letter in it ("Θ. Macarena") is a Latin title.
///   3. Within each script, rows go by [`MatchTier`]: songs whose title (or artist and title)
///      is what was typed come first, then songs by the artist typed, then the rest. So a famous
///      song that only contains the words ("Dawn On The Side") never buries the song with that
///      exact title by a less played artist. A guest credit after the title does not count
///      against it.
///   4. Within a tier, rows go by [`SearchMatch`]: how many of the query's words the artist and
///      title hold between them, then whether the query names the whole title. So a title and
///      artist typed with a word wrong or left out ("after the storm kali uchis" as "storm kali
///      uchis") still puts that artist's song ahead of the songs that only share the title.
///   5. Rows that still tie go by listeners, the most listened first.
pub struct LastFmSearchRanking;

impl LastFmSearchRanking {
    /// The rows of `tracks` without repeated versions: for a Latin query the rows in another
    /// script last, then by [`MatchTier`], then by [`SearchMatch`], then most listened first.
    /// Rows without a count go after the counted ones, and rows that tie keep the order Last.fm
    /// gave them.
    pub fn rank(query: &str, tracks: Vec<SimilarTrack>) -> Vec<SimilarTrack> {
        let asked = Asked::new(query);

        // One row per song and version-less title, the most listened (the first on a tie).
        let fold = !has_variant_word(query);
        let query_words = words(query);
        let keys: Vec<String> = tracks
            .iter()
            .enumerate()
            .map(|(at, track)| match version_key(track, &query_words) {
                Some(key) if fold => key,
                _ => format!("row|{at}"),
            })
            .collect();
        let mut best: HashMap<&str, usize> = HashMap::new();
        for (at, key) in keys.iter().enumerate() {
            match best.get(key.as_str()) {
                Some(&kept) if listeners(&tracks[at]) <= listeners(&tracks[kept]) => {}
                _ => {
                    best.insert(key.as_str(), at);
                }
            }
        }
        let survives: Vec<bool> = keys
            .iter()
            .enumerate()
            .map(|(at, key)| best[key.as_str()] == at)
            .collect();

        let mut ranked: Vec<(Standing, SimilarTrack)> = tracks
            .into_iter()
            .zip(survives)
            .filter(|(_, survives)| *survives)
            .map(|(track, _)| (asked.standing(&track.artist, &track.title), track))
            .collect();
        // A stable sort, so equal rows keep Last.fm's order.
        ranked.sort_by(|(a_standing, a), (b_standing, b)| {
            a_standing
                .best_first(b_standing)
                .then_with(|| listeners(b).cmp(&listeners(a)))
        });
        ranked.into_iter().map(|(_, track)| track).collect()
    }

    /// How well a song by `artist` titled `title` matches `query`. Case, accents, spaces and
    /// punctuation do not count, so "On the Side" is "on the side" and "yit - on the side" names
    /// yit's song. A guest credit or a version marker after the title does not count either. A
    /// query without letters or digits matches nothing.
    pub fn match_of(query: &str, artist: &str, title: &str) -> MatchTier {
        match_of_key(&SongIdentity::key(&fold_every_form(query)), artist, title)
    }

    /// `rows` with the best match for `query` first, for a catalog's own answer (Deezer's, or
    /// Apple's standing in): for a Latin query the rows in another script last, then by
    /// [`MatchTier`], then by [`SearchMatch`]. A row by the artist typed stands level with a
    /// song titled what was typed: with no listeners to tell them apart, a band named with one
    /// word ("rush") would otherwise go behind every other artist's song of that title. A stable
    /// sort, so rows that stand alike keep the catalog's own order. `key` gives a row's artist
    /// and title.
    pub fn order_catalog_rows<T>(query: &str, rows: Vec<T>, key: impl Fn(&T) -> (&str, &str)) -> Vec<T> {
        let asked = Asked::new(query);
        let mut ranked: Vec<(Standing, T)> = rows
            .into_iter()
            .map(|row| {
                let (artist, title) = key(&row);
                (asked.catalog_standing(artist, title), row)
            })
            .collect();
        ranked.sort_by(|(a, _), (b, _)| a.best_first(b));
        ranked.into_iter().map(|(_, row)| row).collect()
    }

    /// Whether more than half of the letters of `text` are in a script other than Latin
    /// (Cyrillic, Arabic, Hebrew, Thai, CJK, Hangul, Greek...). Text without letters is not.
    pub fn is_mostly_non_latin(text: &str) -> bool {
        let (mut letters, mut foreign) = (0usize, 0usize);
        for letter in LETTER.find_iter(text) {
            letters += 1;
            if !letter.as_str().chars().all(is_latin_letter) {
                foreign += 1;
            }
        }
        letters > 0 && foreign as f64 > letters as f64 * NON_LATIN_SHARE
    }

    /// Whether `text` contains any letter in a script other than Latin. Mixed-script queries like
    /// "Mayday 派對動物" or "BTS 봄날" carry non-Latin words on purpose, so native-script results
    /// must not be demoted behind Latin noise.
    pub fn has_non_latin_letter(text: &str) -> bool {
        LETTER
            .find_iter(text)
            .any(|letter| !letter.as_str().chars().all(is_latin_letter))
    }
}

/// [`LastFmSearchRanking::match_of`] with the query already keyed.
fn match_of_key(query_key: &str, artist: &str, title: &str) -> MatchTier {
    if query_key.is_empty() {
        return MatchTier::Other;
    }
    let title = title.trim();
    let fold_key = |text: &str| SongIdentity::key(&fold_every_form(text));
    let titles = [
        fold_key(title),
        fold_key(&strip_versions(title)),
        fold_key(&strip_versions(&SongIdentity::strip_features(title))),
    ];
    let primary = SongIdentity::primary_artist(artist);
    let artists = [fold_key(artist), fold_key(&primary)];
    let is_query = |key: &str| !key.is_empty() && key == query_key;

    let exact = titles.iter().any(|title| is_query(title))
        || artists.iter().filter(|artist| !artist.is_empty()).any(|artist| {
            titles
                .iter()
                .filter(|title| !title.is_empty())
                .any(|title| is_query(&format!("{artist}{title}")) || is_query(&format!("{title}{artist}")))
        });
    if exact {
        MatchTier::Exact
    } else if artists.iter().any(|artist| is_query(artist)) {
        MatchTier::Artist
    } else {
        MatchTier::Other
    }
}

/// A query read once, for judging many rows.
struct Asked {
    /// Whether rows mostly in another script go last (a Latin query).
    demote_foreign: bool,
    /// The query as one key, for [`MatchTier`].
    key: String,
    /// The query's words, for [`SearchMatch`].
    words: HashSet<String>,
}

impl Asked {
    fn new(query: &str) -> Self {
        Self {
            demote_foreign: !LastFmSearchRanking::has_non_latin_letter(query),
            key: SongIdentity::key(&fold_every_form(query)),
            words: SearchMatch::words(query),
        }
    }

    /// Where a song by `artist` titled `title` stands for this query.
    fn standing(&self, artist: &str, title: &str) -> Standing {
        Standing {
            foreign: self.demote_foreign
                && LastFmSearchRanking::is_mostly_non_latin(&format!("{artist} {title}")),
            tier: match_of_key(&self.key, artist, title),
            words: SearchMatch::of(&self.words, artist, title),
        }
    }

    /// [`Asked::standing`] for a catalog's row: a row whose artist is the query stands as a
    /// song whose title is, in the tier and in naming the whole of what was typed.
    fn catalog_standing(&self, artist: &str, title: &str) -> Standing {
        let mut standing = self.standing(artist, title);
        if standing.tier == MatchTier::Artist {
            standing.tier = MatchTier::Exact;
            standing.words.title_named = true;
        }
        standing
    }
}

/// What a row's place rests on before its listeners: its script, its tier and its word match.
#[derive(Debug, Clone, Copy)]
struct Standing {
    foreign: bool,
    tier: MatchTier,
    words: SearchMatch,
}

impl Standing {
    /// The row that stands better first: Latin before another script, then the better tier, then
    /// the one that names more of the query's words.
    fn best_first(&self, other: &Self) -> Ordering {
        self.foreign
            .cmp(&other.foreign)
            .then_with(|| self.tier.cmp(&other.tier))
            .then_with(|| SearchMatch::best_first(&self.words, &other.words))
    }
}

/// A row's listener count, with no count below every real one.
fn listeners(track: &SimilarTrack) -> i64 {
    track.listeners.unwrap_or(-1)
}

/// Basic Latin, Latin-1 Supplement, Latin Extended-A and B, IPA and spacing modifiers, phonetic
/// extensions, Latin Extended Additional, Latin Extended-C, D and E, and fullwidth Latin. Letters
/// from anywhere else are another script.
fn is_latin_letter(letter: char) -> bool {
    let cp = u32::from(letter);
    cp < 0x0250
        || (0x1D00..=0x1DBF).contains(&cp)
        || (0x1E00..=0x1EFF).contains(&cp)
        || (0x2C60..=0x2C7F).contains(&cp)
        || (0xA720..=0xA7FF).contains(&cp)
        || (0xAB30..=0xAB6F).contains(&cp)
        || (0xFF21..=0xFF3A).contains(&cp)
        || (0xFF41..=0xFF5A).contains(&cp)
}

/// The primary artist and the title without its version markers, as one key. None when the
/// markers taken off share a word with the query: that version is what was asked for.
fn version_key(track: &SimilarTrack, query_words: &HashSet<String>) -> Option<String> {
    let title = track.title.trim();
    let stripped = strip_versions(title);
    let tail = title.get(stripped.len()..).unwrap_or_default();
    if words(tail).iter().any(|word| query_words.contains(word)) {
        return None;
    }
    Some(format!(
        "{}|{}",
        SongIdentity::key(&fold_every_form(&SongIdentity::primary_artist(&track.artist))),
        SongIdentity::key(&fold_every_form(&stripped))
    ))
}

/// The words of `text`, lower case, apostrophes dropped ("Taylor's" is "taylors").
fn words(text: &str) -> HashSet<String> {
    fold_every_form(text)
        .to_lowercase()
        .replace(['\'', '\u{2019}'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
#[path = "last_fm_search_ranking_tests.rs"]
mod tests;
