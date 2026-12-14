//! The names a song, its album and its artists go by in their own language, for a catalog that
//! lists them translated or spelled in Latin letters ("Party Animal" by Mayday is 派對動物 by
//! 五月天).
//!
//! Nothing here translates. A name is only ever one a catalog or the music database writes for
//! the very same song, album or artist, and it is taken only when it is written in the script of
//! the place its artist is from: a store that spells Taylor Swift in katakana never renames her.
//! A name that is not known stays the catalog's.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use unicode_script::{Script, UnicodeScript};

use super::dotnet::{eq_ignore_case, is_blank};
use super::song_identity::SongIdentity;
use super::version_gap::{Against, version_gap};

/// What the catalog calls a song Octo filed under its names in their own language, so the song is
/// still found, counted and joined by the catalog's. A blank name is one Octo did not change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct CatalogNames {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub artist: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub album: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub album_artist: String,
    /// The names the artist and the album artist are sorted by: as the music database writes them
    /// in Latin letters ("Chou, Jay").
    #[serde(skip_serializing_if = "String::is_empty")]
    pub artist_sort: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub album_artist_sort: String,
}

impl CatalogNames {
    /// Whether the song is filed under any name that is not the catalog's.
    pub fn changed_any(&self) -> bool {
        [&self.title, &self.artist, &self.album, &self.album_artist]
            .iter()
            .any(|name| !name.is_empty())
    }
}

const KANA_AND_HAN: &[Script] = &[Script::Han, Script::Hiragana, Script::Katakana];
const HAN: &[Script] = &[Script::Han, Script::Bopomofo];
const HANGUL: &[Script] = &[Script::Hangul, Script::Han];
const CYRILLIC: &[Script] = &[Script::Cyrillic];
const ARABIC: &[Script] = &[Script::Arabic];
const INDIC: &[Script] = &[
    Script::Devanagari,
    Script::Bengali,
    Script::Gurmukhi,
    Script::Gujarati,
    Script::Oriya,
    Script::Tamil,
    Script::Telugu,
    Script::Kannada,
    Script::Malayalam,
    Script::Arabic,
];

/// The places whose music is written in another script than Latin: the country, the language a
/// catalog is asked in for it, and the scripts its names are written in.
const PLACES: &[(&str, &str, &[Script])] = &[
    ("JP", "ja", KANA_AND_HAN),
    ("KR", "ko", HANGUL),
    ("KP", "ko", HANGUL),
    ("TW", "zh-TW", HAN),
    ("HK", "zh-HK", HAN),
    ("MO", "zh-HK", HAN),
    ("CN", "zh-CN", HAN),
    ("SG", "zh-CN", HAN),
    ("RU", "ru", CYRILLIC),
    ("SU", "ru", CYRILLIC),
    ("BY", "ru", CYRILLIC),
    ("KZ", "ru", CYRILLIC),
    ("KG", "ru", CYRILLIC),
    ("UA", "uk", CYRILLIC),
    ("BG", "bg", CYRILLIC),
    ("MK", "mk", CYRILLIC),
    ("RS", "sr", CYRILLIC),
    ("MN", "mn", CYRILLIC),
    ("GR", "el", &[Script::Greek]),
    ("CY", "el", &[Script::Greek]),
    ("IL", "he", &[Script::Hebrew, Script::Arabic]),
    ("TH", "th", &[Script::Thai]),
    ("GE", "ka", &[Script::Georgian]),
    ("AM", "hy", &[Script::Armenian]),
    ("ET", "am", &[Script::Ethiopic]),
    ("KH", "km", &[Script::Khmer]),
    ("LA", "lo", &[Script::Lao]),
    ("MM", "my", &[Script::Myanmar]),
    ("LK", "si", &[Script::Sinhala, Script::Tamil]),
    ("IN", "hi", INDIC),
    ("PK", "ur", INDIC),
    ("BD", "bn", INDIC),
    ("NP", "ne", INDIC),
    ("IR", "fa", ARABIC),
    ("AF", "fa", ARABIC),
    ("EG", "ar", ARABIC),
    ("SA", "ar", ARABIC),
    ("AE", "ar", ARABIC),
    ("LB", "ar", ARABIC),
    ("SY", "ar", ARABIC),
    ("IQ", "ar", ARABIC),
    ("JO", "ar", ARABIC),
    ("KW", "ar", ARABIC),
    ("BH", "ar", ARABIC),
    ("QA", "ar", ARABIC),
    ("OM", "ar", ARABIC),
    ("YE", "ar", ARABIC),
    ("PS", "ar", ARABIC),
    ("SD", "ar", ARABIC),
    ("LY", "ar", ARABIC),
    ("TN", "ar", ARABIC),
    ("DZ", "ar", ARABIC),
    ("MA", "ar", ARABIC),
];

/// Every script but Latin the letters of `text` are written in.
fn other_scripts(text: &str) -> HashSet<Script> {
    text.chars()
        .filter(|ch| ch.is_alphabetic())
        .map(|ch| ch.script())
        .filter(|script| {
            !matches!(
                script,
                Script::Latin | Script::Common | Script::Inherited | Script::Unknown
            )
        })
        .collect()
}

/// Whether a name is written in another script than Latin, in part at least.
pub fn in_another_script(text: &str) -> bool {
    !other_scripts(text).is_empty()
}

/// Where an artist's music is from, as far as its names go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    /// The language to ask a catalog in; none when only the artist's own script is known.
    pub language: Option<&'static str>,
    /// The country's code, upper case; none likewise.
    pub country: Option<&'static str>,
    scripts: HashSet<Script>,
}

impl Home {
    fn of(name: &str, country: &str) -> Option<Home> {
        let mut scripts = other_scripts(name);
        let place = PLACES.iter().find(|(code, _, _)| eq_ignore_case(code, country));
        if place.is_none() && scripts.iter().any(|script| KANA_AND_HAN.contains(script)) {
            scripts.extend(KANA_AND_HAN.iter().copied());
        }
        if let Some((_, _, theirs)) = place {
            scripts.extend(theirs.iter().copied());
        }
        (!scripts.is_empty()).then_some(Home {
            language: place.map(|(_, language, _)| *language),
            country: place.map(|(code, _, _)| *code),
            scripts,
        })
    }

    /// Whether `text` is written in this place's script: it has a letter of it, and none of
    /// another place's.
    pub fn writes(&self, text: &str) -> bool {
        let theirs = other_scripts(text);
        !theirs.is_empty() && theirs.is_subset(&self.scripts)
    }
}

/// An artist as the music database knows it: the name in its own language, and every other name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KnownArtist {
    pub id: String,
    pub name: String,
    pub sort_name: String,
    pub country: String,
    /// The name it was credited by and its aliases.
    pub other_names: Vec<String>,
}

impl KnownArtist {
    /// Reads the artist of a credit or a lookup.
    pub fn read(artist: &Value, credited_as: Option<&str>) -> Option<KnownArtist> {
        let id = text_of(artist, "id")?;
        let name = text_of(artist, "name")?;
        let mut other_names: Vec<String> = credited_as.into_iter().map(str::to_string).collect();
        for alias in list_of(artist, "aliases") {
            other_names.extend(text_of(alias, "name"));
            other_names.extend(text_of(alias, "sort-name"));
        }
        Some(KnownArtist {
            id: id.to_lowercase(),
            name,
            sort_name: text_of(artist, "sort-name").unwrap_or_default(),
            country: text_of(artist, "country").unwrap_or_default(),
            other_names,
        })
    }

    /// Where this artist's music is from; none for an artist whose names are written in Latin
    /// letters at home.
    pub fn home(&self) -> Option<Home> {
        Home::of(&self.name, &self.country)
    }

    /// The artist's name in its own language, when that is another script than Latin.
    pub fn own_name(&self) -> Option<&str> {
        in_another_script(&self.name).then_some(self.name.as_str())
    }

    /// Whether `name` is one of this artist's names, a sort name read either way round.
    pub fn goes_by(&self, name: &str) -> bool {
        let key = SongIdentity::key(name);
        !key.is_empty()
            && [&self.name, &self.sort_name]
                .into_iter()
                .chain(&self.other_names)
                .any(|known| {
                    SongIdentity::key(known) == key
                        || known.split_once(',').is_some_and(|(last, first)| {
                            SongIdentity::key(&format!("{} {}", first.trim(), last.trim())) == key
                        })
                })
    }

    /// The artist's other names that are written in its own script ("周杰伦" for 周杰倫), never
    /// another place's spelling of it.
    pub fn own_spellings(&self) -> impl Iterator<Item = &str> {
        let home = self.home();
        self.other_names
            .iter()
            .map(String::as_str)
            .filter(move |name| home.as_ref().is_some_and(|home| home.writes(name)))
    }
}

/// `credit` with each of its artists named as `name_of` names them, its separators kept; none
/// when it names none of them. A part already written in another script stays as it is.
pub fn renamed_credit(credit: &str, name_of: impl Fn(&str) -> Option<String>) -> Option<String> {
    if is_blank(credit) {
        return None;
    }
    if !in_another_script(credit)
        && let Some(whole) = name_of(credit.trim())
    {
        return (whole != credit).then_some(whole);
    }
    let mut names = SongIdentity::parse_artists(credit).names;
    if names.len() < 2 {
        return None;
    }
    names.sort_by_key(|name| std::cmp::Reverse(name.len()));
    let mut renamed = credit.to_string();
    for name in names {
        if !in_another_script(&name)
            && let Some(own) = name_of(&name)
        {
            renamed = renamed.replace(&name, &own);
        }
    }
    (renamed != credit).then_some(renamed)
}

/// The song's title in its own language, from the title a catalog or the music database writes
/// for the very same recording; none when that title is no other, or names another take. Guests
/// and the take the catalog's title names stay on it: "Blue and White Porcelain (Live)" is
/// "青花瓷 (Live)", never the studio song's title.
pub fn own_title(catalog: &str, offered: &str, home: &Home) -> Option<String> {
    let offered = offered.trim();
    if in_another_script(catalog) || !home.writes(offered) {
        return None;
    }
    let gap = version_gap(catalog, offered, Against::Title);
    if gap
        .as_ref()
        .is_some_and(|gap| gap.other_remixer || !gap.added.is_empty())
    {
        return None;
    }
    let names_guests = !SongIdentity::parse_title(offered, None).featured.is_empty();
    let mut title = offered.to_string();
    for part in parts_of(catalog) {
        let read = SongIdentity::parse_title(&format!("x {part}"), None);
        let is_guest = !read.featured.is_empty();
        let is_take = !read.versions.is_empty();
        if (is_guest && !names_guests) || (is_take && gap.is_some()) {
            title.push(' ');
            title.push_str(&part);
        }
    }
    version_gap(catalog, &title, Against::Title)
        .is_none()
        .then_some(title)
}

/// What a title says beside its name: its brackets, and what follows its last dash.
fn parts_of(title: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut outside = String::new();
    let mut open: Option<String> = None;
    for ch in title.chars() {
        match (&mut open, ch) {
            (None, '(' | '[' | '（' | '［') => open = Some(ch.to_string()),
            (Some(part), ')' | ']' | '）' | '］') => {
                part.push(ch);
                parts.extend(open.take());
            }
            (Some(part), _) => part.push(ch),
            (None, _) => outside.push(ch),
        }
    }
    if let Some((_, tail)) = outside.rsplit_once(" - ")
        && !is_blank(tail)
    {
        parts.push(format!("({})", tail.trim()));
    } else if let Some(at) = outside.find(" feat. ").or_else(|| outside.find(" ft. ")) {
        parts.push(format!("({})", outside[at..].trim()));
    }
    parts
}

/// One album a recording is on: its title, and every name one of its releases goes by.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AlbumNames {
    id: String,
    title: String,
    others: Vec<String>,
    official: Vec<String>,
}

/// What the music database writes for one recording.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecordingNames {
    pub title: String,
    pub seconds: Option<i32>,
    pub artists: Vec<KnownArtist>,
    albums: Vec<AlbumNames>,
}

impl RecordingNames {
    /// The question a recording's names are asked with.
    pub fn question(recording_id: &str) -> Option<String> {
        let id = recording_id.trim().to_lowercase();
        crate::fingerprint::music_brainz_client::is_mbid(&id)
            .then(|| format!("recording/{id}?inc=artist-credits+releases+release-groups+aliases&fmt=json"))
    }

    /// Reads the answer; none for a document that is no recording.
    pub fn read(doc: &Value) -> Option<RecordingNames> {
        let mut albums: Vec<AlbumNames> = Vec::new();
        for release in list_of(doc, "releases") {
            let Some(group) = release.get("release-group") else {
                continue;
            };
            let (Some(id), Some(title)) = (text_of(group, "id"), text_of(group, "title")) else {
                continue;
            };
            let at = albums.iter().position(|album| album.id == id).unwrap_or_else(|| {
                albums.push(AlbumNames {
                    id,
                    title,
                    ..Default::default()
                });
                albums.len() - 1
            });
            let album = &mut albums[at];
            album.others.extend(aliases_of(group));
            album.others.extend(aliases_of(release));
            if let Some(name) = text_of(release, "title") {
                if text_of(release, "status").is_some_and(|status| eq_ignore_case(&status, "Official")) {
                    album.official.push(name.clone());
                }
                album.others.push(name);
            }
        }
        Some(RecordingNames {
            title: text_of(doc, "title")?,
            seconds: doc
                .get("length")
                .and_then(Value::as_i64)
                .and_then(|ms| i32::try_from((ms + 500) / 1000).ok())
                .filter(|seconds| *seconds > 0),
            artists: list_of(doc, "artist-credit")
                .filter_map(|credit| {
                    KnownArtist::read(credit.get("artist")?, text_of(credit, "name").as_deref())
                })
                .collect(),
            albums,
        })
    }

    /// The album `catalog` names in its own language: the title of the one album of this
    /// recording that one of its releases gives that name. None when no album is called that, or
    /// two are.
    pub fn own_album(&self, catalog: &str, home: &Home) -> Option<String> {
        let key = SongIdentity::key(&without_single(catalog));
        if key.is_empty() || in_another_script(catalog) {
            return None;
        }
        let mut found: Option<String> = None;
        for album in &self.albums {
            if !album.others.iter().any(|name| SongIdentity::key(name) == key) {
                continue;
            }
            let own = std::iter::once(&album.title)
                .chain(&album.official)
                .find(|name| home.writes(name));
            match (&found, own) {
                (_, None) => {}
                (None, Some(own)) => found = Some(own.clone()),
                (Some(one), Some(own)) if SongIdentity::key(one) == SongIdentity::key(own) => {}
                (Some(_), Some(_)) => return None,
            }
        }
        found
    }

    /// The single a song came out as, when the catalog's album is named after the song itself:
    /// this recording has an album of its own title, and none the catalog's name.
    pub fn own_single(&self, catalog_album: &str, catalog_title: &str, own_title: &str) -> Option<String> {
        let album = SongIdentity::key(&without_single(catalog_album));
        if album.is_empty()
            || album != SongIdentity::key(&SongIdentity::strip_features(catalog_title))
            || self
                .albums
                .iter()
                .any(|known| SongIdentity::key(&known.title) == album)
        {
            return None;
        }
        let own = SongIdentity::key(&SongIdentity::strip_features(own_title));
        self.albums
            .iter()
            .map(|known| &known.title)
            .find(|title| SongIdentity::key(title) == own)
            .cloned()
    }
}

/// An album's name without the " - Single" a store writes after it.
fn without_single(album: &str) -> String {
    let album = album.trim();
    [" - Single", " - EP"]
        .iter()
        .find_map(|tail| album.strip_suffix(tail))
        .unwrap_or(album)
        .to_string()
}

/// An album's name as a catalog writes it in another language, for the very same album; none when
/// it is no other, or not written in the script of `home`.
pub fn own_album(catalog: &str, offered: &str, home: &Home) -> Option<String> {
    let offered = offered.trim();
    (!in_another_script(catalog) && home.writes(offered)).then(|| offered.to_string())
}

fn text_of(value: &Value, name: &str) -> Option<String> {
    value
        .get(name)
        .and_then(Value::as_str)
        .filter(|text| !is_blank(text))
        .map(str::to_string)
}

fn list_of<'a>(value: &'a Value, name: &str) -> impl Iterator<Item = &'a Value> {
    value.get(name).and_then(Value::as_array).into_iter().flatten()
}

fn aliases_of(value: &Value) -> Vec<String> {
    list_of(value, "aliases")
        .filter_map(|alias| text_of(alias, "name"))
        .collect()
}

#[cfg(test)]
#[path = "own_names_tests.rs"]
mod tests;
