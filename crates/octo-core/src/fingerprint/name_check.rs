//! The one rule for whether a name says "the asked song": ids decide first, names decide only when
//! no id can, and a "no" between names written in different scripts is "can't tell". Agreement
//! between names is the comparers' own ([`TrackMatchComparer::title_matches`] for titles,
//! [`TrackMatchComparer::artist_matches`] or [`SongIdentity::same_artist_name`] for artists); the
//! only new agreement is by MusicBrainz artist id. Every agreement test reads both texts folded:
//! [`SongIdentity::fold`], then the Chinese character classes of `kanji_forms`. A version one title
//! has and the other lacks is read first and differs in any script.

use std::collections::HashSet;

use unicode_script::{Script, UnicodeScript};

use crate::common::kanji_forms;
use crate::common::song_identity::SongIdentity;
use crate::common::version_gap::{Against, version_gap};
use crate::fingerprint::heart_gate::HeardRecording;
use crate::fingerprint::heart_release::VARIOUS_ARTISTS_ID;
use crate::fingerprint::track_match_comparer::TrackMatchComparer;

/// MusicBrainz's `[unknown]` artist, which credits nobody in particular.
pub const UNKNOWN_ARTIST_ID: &str = "125ec42a-7229-4250-afc5-e057484327fe";

/// What one side of a song's name (its title, or its artists) says against the asked song.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NameDecision {
    /// The names, or a shared artist id, say it is the asked song's.
    Agree,
    /// Names that can be compared say it is not.
    Differ,
    /// Nothing can tell: the names are written in other scripts, differ only at characters written
    /// two ways, set digits beside letters of another script, or are missing.
    CantTell,
}

/// What a recording's names say about the song R names, for the heart's reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SongSays {
    Same,
    Other,
    CantTell,
}

/// Which agreement between artist names counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArtistTest {
    /// The shipped checks': [`TrackMatchComparer::artist_matches`] against the routing artist.
    Shipped,
    /// The heart's: [`SongIdentity::same_artist_name`] with one credited name, whole names only.
    Heart,
}

/// The song a download was asked for, as the ids and names of its own gates' R give it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AskedIdentity {
    /// R's recording ids: a recording among them is the asked song whatever its names say.
    pub recordings: Vec<String>,
    /// The MusicBrainz artist ids R's recordings carry.
    pub artist_ids: Vec<String>,
    /// Artist ids a search by the routing artist's name found: one a credit carries agrees, and
    /// none ever refuses.
    pub searched_artist_ids: Vec<String>,
    /// The MusicBrainz names and aliases of R's decisive artists.
    pub artist_names: Vec<String>,
    /// The titles of R's recordings.
    pub mb_titles: Vec<String>,
    /// R was built from names alone because MusicBrainz did not answer.
    pub names_only: bool,
    /// MusicBrainz answered R's ISRC with no recording filed under it.
    pub no_isrc_recording: bool,
}

impl AskedIdentity {
    /// The identity one R gives. R's ids are its recordings only when they did not come from an
    /// unclear reading.
    pub fn from_r(r: &HeardRecording) -> Self {
        AskedIdentity {
            recordings: if r.from_unclear { Vec::new() } else { r.ids.clone() },
            artist_ids: r.artist_ids.clone(),
            searched_artist_ids: Vec::new(),
            artist_names: r.artist_names.clone(),
            mb_titles: r.mb_titles.clone(),
            names_only: r.names_only,
            no_isrc_recording: r.isrc_unlisted,
        }
    }

    /// Takes in `other`'s ids and names, each once (ids ignoring case), and its `names_only`.
    pub fn merge(&mut self, other: &AskedIdentity) {
        add_ids(&mut self.recordings, &other.recordings);
        add_ids(&mut self.artist_ids, &other.artist_ids);
        add_ids(&mut self.searched_artist_ids, &other.searched_artist_ids);
        add_texts(&mut self.artist_names, &other.artist_names);
        add_texts(&mut self.mb_titles, &other.mb_titles);
        self.names_only |= other.names_only;
        self.no_isrc_recording |= other.no_isrc_recording;
    }

    /// Whether `id` is one of the asked recordings, ignoring case.
    pub fn holds_recording(&self, id: &str) -> bool {
        let id = id.trim();
        self.recordings.iter().any(|known| known.eq_ignore_ascii_case(id))
    }
}

fn add_ids(into: &mut Vec<String>, from: &[String]) {
    for id in from.iter().map(|id| id.trim()).filter(|id| !id.is_empty()) {
        if !into.iter().any(|known| known.eq_ignore_ascii_case(id)) {
            into.push(id.to_string());
        }
    }
}

fn add_texts(into: &mut Vec<String>, from: &[String]) {
    for text in from {
        if !text.trim().is_empty() && !into.contains(text) {
            into.push(text.clone());
        }
    }
}

/// How far the Chinese character classes fold a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fold {
    /// Only classes without a conflict, so two different characters never become one.
    Safe,
    /// Every class: what finds a difference made only of characters written two ways.
    All,
}

/// The text every agreement test reads: [`SongIdentity::fold`], then each character of a class
/// without a conflict written as its class's character ("踴" as "踊").
pub fn fold_forms(text: &str) -> String {
    fold_with(text, Fold::Safe)
}

/// The text with every Chinese character class folded, conflicted ones too: two texts this makes
/// equal, and [`fold_forms`] does not, differ only at characters written two ways ("說" and
/// "说").
pub fn fold_every_form(text: &str) -> String {
    fold_with(text, Fold::All)
}

fn fold_with(text: &str, fold: Fold) -> String {
    SongIdentity::fold(text)
        .chars()
        .map(|ch| match kanji_forms::form_of(ch) {
            Some((class, conflicted)) if fold == Fold::All || !conflicted => class,
            _ => ch,
        })
        .collect()
}

/// The scripts a text's letters are written in, after folding: kana and Chinese characters as one,
/// and letters of every script or of none left out.
pub fn scripts(text: &str) -> HashSet<Script> {
    SongIdentity::fold(text)
        .chars()
        .filter(|ch| ch.is_alphabetic())
        .map(|ch| match ch.script() {
            Script::Hiragana | Script::Katakana | Script::Bopomofo => Script::Han,
            other => other,
        })
        .filter(|script| !matches!(script, Script::Common | Script::Inherited | Script::Unknown))
        .collect()
}

/// Whether a "no" between two texts can be believed by their scripts: their letters are written
/// in the same scripts, or one of them has no letter at all ("1999" against "Gold").
pub fn comparable(a: &str, b: &str) -> bool {
    let (left, right) = (scripts(a), scripts(b));
    left.is_empty() || right.is_empty() || left == right
}

/// Digits alone on one side that are every digit of the other side, whose letters are of a script
/// other than Latin: "2002" against "2002年".
pub fn digits_beside_other_letters(a: &str, b: &str) -> bool {
    let one_way = |digits: &str, other: &str| {
        let key = SongIdentity::key(digits);
        let other_scripts = scripts(other);
        !key.is_empty()
            && key.chars().all(|ch| ch.is_ascii_digit())
            && !other_scripts.is_empty()
            && !other_scripts.contains(&Script::Latin)
            && SongIdentity::key(other)
                .chars()
                .filter(char::is_ascii_digit)
                .collect::<String>()
                == key
    };
    one_way(a, b) || one_way(b, a)
}

/// The ids that can decide: every one but Various Artists and `[unknown]`, trimmed, each once.
pub fn decisive_ids(ids: &[String]) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for id in ids.iter().map(|id| id.trim()).filter(|id| !id.is_empty()) {
        if id.eq_ignore_ascii_case(VARIOUS_ARTISTS_ID) || id.eq_ignore_ascii_case(UNKNOWN_ARTIST_ID) {
            continue;
        }
        if !kept.iter().any(|known| known.eq_ignore_ascii_case(id)) {
            kept.push(id.to_string());
        }
    }
    kept
}

/// Whether two titles agree by [`TrackMatchComparer::title_matches`], both folded as `fold` says.
fn titles_agree(asked: &str, got: &str, fold: Fold) -> bool {
    TrackMatchComparer::title_matches(&fold_with(asked, fold), &fold_with(got, fold))
}

/// The titles another title is held to: the routing title, then each of R's recording titles
/// except one that disagrees with the routing title in the same scripts and one whose version
/// markers differ from the routing title's, each once.
pub fn asked_titles(identity: &AskedIdentity, routing_title: &str) -> Vec<String> {
    let mut titles: Vec<String> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let mut take = |title: &str| {
        let key = SongIdentity::key(&fold_forms(title));
        if !key.is_empty() && !keys.contains(&key) {
            keys.push(key);
            titles.push(title.to_string());
        }
    };
    take(routing_title);
    let routing_known = !SongIdentity::key(routing_title).is_empty();
    for title in &identity.mb_titles {
        let disagrees = routing_known
            && comparable(routing_title, title)
            && !titles_agree(routing_title, title, Fold::Safe);
        if disagrees || version_gap(routing_title, title, Against::Title).is_some() {
            continue;
        }
        take(title.as_str());
    }
    titles
}

/// What a title `got` says against the routing title `asked` and R's recording titles. `against`
/// says what `got` is: a music database recording's own title ([`Against::Recording`], which may
/// leave out a "Live" the request names) or another title written for people ([`Against::Title`]).
///
/// 1. An empty `got` can't tell, unless nothing was asked either (then it agrees).
/// 2. Nothing asked agrees.
/// 3. A version one side has and the other lacks, against the routing title, differs.
/// 4. Any asked title that agrees agrees.
/// 5. A difference only at characters written two ways can't tell.
/// 6. Otherwise it differs when `got` is comparable with some asked title (and is not digits beside
///    letters of another script), else it can't tell.
pub fn title_decision(identity: &AskedIdentity, asked: &str, got: &str, against: Against) -> NameDecision {
    let titles = asked_titles(identity, asked);
    if SongIdentity::key(got).is_empty() {
        return if titles.is_empty() {
            NameDecision::Agree
        } else {
            NameDecision::CantTell
        };
    }
    if titles.is_empty() {
        return NameDecision::Agree;
    }
    if !SongIdentity::key(asked).is_empty() && version_gap(asked, got, against).is_some() {
        return NameDecision::Differ;
    }
    if titles.iter().any(|title| titles_agree(title, got, Fold::Safe)) {
        return NameDecision::Agree;
    }
    if titles.iter().any(|title| titles_agree(title, got, Fold::All)) {
        return NameDecision::CantTell;
    }
    if titles
        .iter()
        .any(|title| comparable(title, got) && !digits_beside_other_letters(title, got))
    {
        NameDecision::Differ
    } else {
        NameDecision::CantTell
    }
}

/// The credited names one by one: the credit list when it names anyone, else the joined credit
/// split as an artist credit is.
fn credited_names(joined: &str, credits: &[String]) -> Vec<String> {
    let listed: Vec<String> = credits
        .iter()
        .filter(|credit| !SongIdentity::key(credit).is_empty())
        .cloned()
        .collect();
    if !listed.is_empty() {
        return listed;
    }
    if SongIdentity::key(joined).is_empty() {
        return Vec::new();
    }
    SongIdentity::parse_artists(joined).names
}

/// Every asked artist text a credited name is paired with: the routing artist whole, its split
/// names, the routing title's featured names and R's artist names, each once.
fn asked_artists(identity: &AskedIdentity, asked_artist: &str, asked_title: &str) -> Vec<String> {
    let split = SongIdentity::parse_artists(asked_artist).names;
    let featured = SongIdentity::parse_title(asked_title, Some(asked_artist)).featured;
    let mut texts: Vec<String> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    for text in std::iter::once(asked_artist.to_string())
        .chain(split)
        .chain(featured)
        .chain(identity.artist_names.iter().cloned())
    {
        let key = SongIdentity::key(&fold_forms(&text));
        if !key.is_empty() && !keys.contains(&key) {
            keys.push(key);
            texts.push(text);
        }
    }
    texts
}

/// Whether an asked artist text and a credited name are one artist, whole, both folded as `fold`
/// says.
fn names_agree(asked: &str, credited: &str, fold: Fold) -> bool {
    SongIdentity::same_artist_name(&fold_with(asked, fold), &fold_with(credited, fold))
}

/// Whether the credits agree with the asked artist by `test`, or with one of R's artist names by
/// [`SongIdentity::same_artist_name`], every text folded as `fold` says.
fn credits_agree(
    identity: &AskedIdentity,
    asked_artist: &str,
    credited_joined: &str,
    credits: &[String],
    names: &[String],
    test: ArtistTest,
    fold: Fold,
) -> bool {
    let names: Vec<String> = names.iter().map(|name| fold_with(name, fold)).collect();
    let asked = fold_with(asked_artist, fold);
    let by_routing = match test {
        ArtistTest::Shipped => {
            let credits: Vec<String> = credits.iter().map(|credit| fold_with(credit, fold)).collect();
            TrackMatchComparer::artist_matches(&asked, &fold_with(credited_joined, fold), credits.as_slice())
        }
        ArtistTest::Heart => names
            .iter()
            .any(|name| SongIdentity::same_artist_name(&asked, name)),
    };
    by_routing
        || identity.artist_names.iter().any(|known| {
            let known = fold_with(known, fold);
            names
                .iter()
                .any(|name| SongIdentity::same_artist_name(&known, name))
        })
}

/// What a recording's or a file's artists say against the routing artist `asked_artist` (with the
/// routing title `asked_title`, whose featured names count) and R's artist ids and names.
/// `credited_joined` is the whole credit, `credits` its names one by one (empty when the source
/// lists none) and `credit_ids` their MusicBrainz ids.
///
/// 1. A decisive id both sides carry agrees; so does a searched id a credit carries.
/// 2. No credited name can't tell, unless nothing was asked either (then it agrees); nothing asked
///    agrees, or can't tell when the two sides carry decisive ids none of which is shared.
/// 3. Credits that agree by `test` (or with one of R's artist names) agree, or can't tell when the
///    two sides carry decisive ids none of which is shared; agreement only at characters written
///    two ways can't tell.
/// 4. Otherwise every name that agrees with one on the other side is taken out. When every credited
///    name is taken out, it agrees if no asked text is left and the ids allow it, else it can't
///    tell. It differs only when every credited name left is comparable with some asked text left
///    (and is not digits beside letters of another script, nor the same name once every character
///    class is folded); else it can't tell.
pub fn artist_decision(
    identity: &AskedIdentity,
    asked_artist: &str,
    asked_title: &str,
    credited_joined: &str,
    credits: &[String],
    credit_ids: &[String],
    test: ArtistTest,
) -> NameDecision {
    let asked_ids = decisive_ids(&identity.artist_ids);
    let searched_ids = decisive_ids(&identity.searched_artist_ids);
    let got_ids = decisive_ids(credit_ids);
    let carried = |known: &[String]| {
        got_ids
            .iter()
            .any(|id| known.iter().any(|other| other.eq_ignore_ascii_case(id)))
    };
    if carried(asked_ids.as_slice()) || carried(searched_ids.as_slice()) {
        return NameDecision::Agree;
    }
    let ids_differ = !asked_ids.is_empty() && !got_ids.is_empty();
    let soften = |agreed: bool| {
        if agreed && !ids_differ {
            NameDecision::Agree
        } else {
            NameDecision::CantTell
        }
    };

    let names = credited_names(credited_joined, credits);
    let asked_empty = SongIdentity::key(asked_artist).is_empty() && identity.artist_names.is_empty();
    if names.is_empty() {
        return if asked_empty {
            NameDecision::Agree
        } else {
            NameDecision::CantTell
        };
    }
    if asked_empty {
        return soften(true);
    }
    let agree = |fold: Fold| {
        credits_agree(
            identity,
            asked_artist,
            credited_joined,
            credits,
            &names,
            test,
            fold,
        )
    };
    if agree(Fold::Safe) {
        return soften(true);
    }
    if agree(Fold::All) {
        return NameDecision::CantTell;
    }

    let asked = asked_artists(identity, asked_artist, asked_title);
    let asked_left: Vec<&String> = asked
        .iter()
        .filter(|text| !names.iter().any(|name| names_agree(text, name, Fold::Safe)))
        .collect();
    let names_left: Vec<&String> = names
        .iter()
        .filter(|name| !asked.iter().any(|text| names_agree(text, name, Fold::Safe)))
        .collect();
    if names_left.is_empty() {
        return soften(asked_left.is_empty());
    }
    let differs = |text: &str, name: &str| {
        comparable(text, name)
            && !digits_beside_other_letters(text, name)
            && !names_agree(text, name, Fold::All)
    };
    if names_left.iter().all(|name| {
        asked_left
            .iter()
            .any(|text| differs(text.as_str(), name.as_str()))
    }) {
        NameDecision::Differ
    } else {
        NameDecision::CantTell
    }
}

#[cfg(test)]
#[path = "name_check_tests.rs"]
mod tests;
