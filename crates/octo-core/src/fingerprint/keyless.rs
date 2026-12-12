//! What Octo can prove of a downloaded file when AcoustID cannot answer for it: the catalog's clip of
//! the song and of its other versions, how a file's print reads against them, and the rule that turns
//! that reading, the file's own ISRC and its names into a judgement.
//!
//! The rules were measured on a print of [`KEYLESS_PRINT_SECONDS`]. A clip match proves the song and
//! never the recording. Only a whole-file reading against a clip found by album place or ISRC may
//! refuse a file. A song's other versions, read the same way, can claim a file the song's own clip
//! alone would accept.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::common::SongIdentity;
use crate::fingerprint::acoust_id_client::AnswerRecording;
use crate::fingerprint::clip_check::{self, ClipReading as SoundReading, ITEM_SECONDS};
use crate::fingerprint::heart_gate::{
    FileFacts, GateVerdict, HeardRecording, HeartGate, Judgement, LabelCheck, MusicBrainzFact, Need,
    WaitingFor, advisory_opposes, label_findings, length_fits_song, names_another_version,
};

/// The length of the file print the keyless rules read, whatever the fingerprint setting is.
pub const KEYLESS_PRINT_SECONDS: u32 = 120;
/// The most version clips one gate carries. A version a file of the song's own length could be is
/// never dropped to fit.
pub const MOST_VERSION_CLIPS: usize = 6;
/// How much nearer a version's clip must read than the song's own clip for a file to be that
/// version.
pub const VERSION_MARGIN: f64 = 0.05;
/// A recording MusicBrainz files under a file's ISRC agrees with the file only when its length is
/// within this many seconds of the file's.
pub const ISRC_LENGTH_WITHIN_SECONDS: f64 = 1.0;

/// The words a title carries when it names a different sound than the plain song: a title with
/// one of them is another performance or another arrangement. Same-recording words (remaster,
/// radio, edit, version, clean, extended, single, album, a bare mix) are never on this list. "Take"
/// counts only when a number follows it ("Take 9"), as [`sound_words`] reads it.
pub const DIFFERENT_SOUND_WORDS: &[&str] = &[
    "instrumental",
    "remix",
    "live",
    "session",
    "show",
    "acoustic",
    "sped",
    "slowed",
    "demo",
    "karaoke",
    "tribute",
    "cover",
    "remake",
    "take",
    "vip",
    "dub",
    "chopped",
    "screwed",
    "nightcore",
    "bpm",
    "unplugged",
    "stripped",
    "orchestral",
    "a cappella",
    "acapella",
];

/// How a gate's catalog track was found, from the strictest finder to the loosest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipFound {
    /// By the album and the place on it the person listened from.
    AlbumPlace,
    /// By the track's ISRC.
    Isrc,
    /// By a title search, which takes the first hit that reads as the song.
    TitleSearch,
}

/// One of a song's other versions on the catalog: its Deezer title, its sound words, its length and
/// the print of its clip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct VersionClip {
    pub title: String,
    /// The version's different-sound words, sorted, as [`sound_words`] reads its title.
    pub words: Vec<String>,
    /// The version's length in whole seconds.
    pub seconds: u32,
    /// The raw print of the version's clip.
    pub print: Vec<u32>,
}

/// What the catalog's clip of a song is: its print, how its track was found, its full title, whether
/// its sound words are R's, and the song's other versions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct KeylessClipFacts {
    /// The raw print of the track's clip.
    pub print: Vec<u32>,
    pub found: ClipFound,
    /// The clip track's full title as the catalog writes it.
    pub title: String,
    /// The clip track's sound words are the sound words of R's title ([`version_words_match`]). Set
    /// for each gate from [`KeylessClipFacts::title`] and that gate's own R, by whoever builds the
    /// gate's clip; a clip shared by two gates is never reused with another gate's flag.
    pub version_words_match: bool,
    /// The song's other versions the catalog lists, for this gate's R.
    #[serde(default)]
    pub versions: Vec<VersionClip>,
}

impl KeylessClipFacts {
    /// The title of the song's version whose clip reads at least [`VERSION_MARGIN`] nearer `print`
    /// than the song's own clip does ([`nearest_version`]).
    pub fn nearest(&self, print: &[u32]) -> Option<String> {
        nearest_version(&self.print, &self.versions, print)
    }
}

/// The catalog's clip of the gate's song, as the gate carries it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeylessClip {
    /// Nobody has looked for it, or the catalog could not be read when someone did.
    #[default]
    NotAsked,
    /// Looked for: no track of the song with a clip exists.
    NoClip,
    Found(KeylessClipFacts),
}

impl KeylessClip {
    /// Whether nobody has looked yet. A gate in this state writes no clip.
    pub fn is_not_asked(&self) -> bool {
        matches!(self, KeylessClip::NotAsked)
    }

    /// The clip's facts when one was found.
    pub fn facts(&self) -> Option<&KeylessClipFacts> {
        match self {
            KeylessClip::Found(facts) => Some(facts),
            KeylessClip::NotAsked | KeylessClip::NoClip => None,
        }
    }
}

/// What a file's own print says of the song once the clip it was read against is trusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileClip {
    /// The file's first [`KEYLESS_PRINT_SECONDS`] read as the song, and no version's clip reads
    /// nearer.
    ThisSong,
    /// The whole file reads as another song or another take, against a clip found by album place or
    /// ISRC.
    OtherSongOrTake,
    /// A version of the song reads nearer than the song's own clip: the file is that version.
    AnotherVersion { title: String },
    /// Between the lines, or a reading the clip cannot be trusted for.
    Unclear,
    /// The catalog has no clip of the song.
    NoClip,
    /// `fpcalc` could not print the file.
    Unprinted,
    /// Deezer or its CDN was busy while the clip was fetched. The rules never read it: whoever holds
    /// the file waits.
    Busy,
}

impl FileClip {
    /// The version's title when the file reads as another version of the song.
    pub fn version_title(&self) -> Option<&str> {
        match self {
            FileClip::AnotherVersion { title } => Some(title.as_str()),
            _ => None,
        }
    }
}

/// What the keyless rules say of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeylessSays {
    /// The file reads as the song and every guard holds. Which recording it is stays unproven.
    Song,
    /// The catalog has no clip of the song and the file's ISRC names R's recording by title and
    /// length.
    Isrc { recording: String, code: String },
    /// The file sounds like another song or another version of this one. `version` is the version's
    /// title when a version's own clip read nearer than the song's.
    NotTheSong { version: Option<String> },
    /// Nothing proves it and nothing refuses it.
    Neither,
}

/// A recording MusicBrainz files under the file's ISRC that is R's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsrcProof {
    pub recording: String,
    pub code: String,
}

/// A clip reading before it is trusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawReading {
    pub reading: SoundReading,
    /// The print read is the whole file: a print of the file's first [`KEYLESS_PRINT_SECONDS`] is
    /// whole only when the file is no longer than that.
    pub whole: bool,
    /// The title of the version whose clip read nearer than the song's, for a reading of this song.
    pub version: Option<String>,
}

// ---- words -----------------------------------------------------------------------------------

fn words_of(text: &str) -> Vec<String> {
    SongIdentity::plain(text)
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

/// The version part of a title: the text inside its brackets, round or square, and the text after
/// a spaced dash (" - "). The song's own name, before them, is never part of it.
fn version_part(title: &str) -> String {
    // Folded first: full-width brackets become `[` `]` and every kind of dash becomes `-`.
    let title = SongIdentity::fold(title);
    let mut part = String::new();
    let mut depth = 0usize;
    for ch in title.chars() {
        match ch {
            '(' | '[' => {
                depth += 1;
                part.push(' ');
            }
            ')' | ']' => {
                depth = depth.saturating_sub(1);
                part.push(' ');
            }
            _ if depth > 0 => part.push(ch),
            _ => {}
        }
    }
    if let Some((_, tail)) = title.split_once(" - ") {
        part.push(' ');
        part.push_str(tail);
    }
    part
}

/// The different-sound words ([`DIFFERENT_SOUND_WORDS`]) of `title`'s version part
/// ("Take Me Home (Take 3)" is a take, "Live Forever" is not live). Words count by where they sit:
/// the part of the title before its brackets and dash is the song's own name and is never read.
/// "A cappella" and "acapella" are the one word "a cappella".
pub fn sound_words(title: &str) -> BTreeSet<String> {
    scan_sound_words(&words_of(&version_part(title)))
}

/// The different-sound words ([`DIFFERENT_SOUND_WORDS`]) anywhere in `text`, brackets or not, for a
/// text that is not a song title with a version part: an album's name ("Live at Wembley"). The
/// numbered-"take" rule applies as in [`sound_words`].
pub fn sound_words_anywhere(text: &str) -> BTreeSet<String> {
    scan_sound_words(&words_of(text))
}

/// The words of a title outside every bracket and before any spaced dash: its name as it is said.
fn outer_words(title: &str) -> Vec<String> {
    let title = SongIdentity::fold(title);
    let mut outside = String::new();
    let mut depth = 0usize;
    for ch in title.chars() {
        match ch {
            '(' | '[' => {
                depth += 1;
                outside.push(' ');
            }
            ')' | ']' => {
                depth = depth.saturating_sub(1);
                outside.push(' ');
            }
            _ if depth == 0 => outside.push(ch),
            _ => {}
        }
    }
    if let Some(at) = outside.find(" - ") {
        outside.truncate(at);
    }
    words_of(&outside)
}

/// The different-sound words of what `title` says after `other`'s name, when its own name starts with
/// `other`'s whole words (case and punctuation folded): "Song Live" after "Song" says "live".
/// Nothing when `title` does not start with `other`'s name or adds nothing to it.
fn sound_words_beyond(title: &str, other: &str) -> BTreeSet<String> {
    let own = outer_words(title);
    let prefix = outer_words(other);
    if prefix.is_empty() || !own.starts_with(&prefix) {
        return BTreeSet::new();
    }
    scan_sound_words(&own[prefix.len()..])
}

fn scan_sound_words(words: &[String]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut at = 0;
    while at < words.len() {
        let paired = words[at] == "a" && words.get(at + 1).is_some_and(|next| next == "cappella");
        let (name, last) = if paired {
            ("a cappella", at + 1)
        } else if words[at] == "acapella" {
            ("a cappella", at)
        } else {
            (words[at].as_str(), at)
        };
        // "Take" names another take only as a numbered one ("Take 9"), never bare ("Greatest Takes").
        let numbered = name != "take"
            || words
                .get(last + 1)
                .is_some_and(|next| next.chars().all(|ch| ch.is_ascii_digit()));
        if DIFFERENT_SOUND_WORDS.contains(&name) && numbered {
            found.insert(name.to_string());
        }
        at = last + 1;
    }
    found
}

/// A title as a person would say it: what is left once brackets, features and version tails are
/// taken off.
pub fn base_title(title: &str) -> String {
    SongIdentity::parse_title(title, None).core
}

/// Whether the clip track's title and R's title carry the same different-sound words: each title's
/// bracket and dash words ([`sound_words`]) and the words it says after the other's name when it
/// starts with it ("Song Live" against "Song" is live, against "Song (Live)" the same). A remaster's
/// clip is the same recording's sound, so same-recording words do not count; a studio clip never
/// speaks for a live heart, nor a live clip for a studio one.
pub fn version_words_match(clip_title: &str, r_title: &str) -> bool {
    let words_of_title = |title: &str, other: &str| {
        let mut words = sound_words(title);
        words.extend(sound_words_beyond(title, other));
        words
    };
    words_of_title(clip_title, r_title) == words_of_title(r_title, clip_title)
}

// ---- the file's print ------------------------------------------------------------------------

/// The item count of a print of [`KEYLESS_PRINT_SECONDS`].
pub fn keyless_print_items() -> usize {
    (f64::from(KEYLESS_PRINT_SECONDS) / ITEM_SECONDS).round() as usize
}

/// A file's raw print cut to its first [`KEYLESS_PRINT_SECONDS`]; a shorter print is returned whole.
pub fn keyless_print(file_raw: &[u32]) -> &[u32] {
    &file_raw[..file_raw.len().min(keyless_print_items())]
}

/// The title of the version whose clip is nearest `file_raw`, when it reads at least
/// [`VERSION_MARGIN`] nearer than the song's own clip `base`. Versions whose clip is too flat to
/// slide are skipped; ties go to the earlier version. None when the base clip itself cannot be read
/// against the print.
pub fn nearest_version(base: &[u32], versions: &[VersionClip], file_raw: &[u32]) -> Option<String> {
    let base_error = clip_check::slide(base, file_raw)?.bit_error;
    let mut nearest: Option<(f64, &VersionClip)> = None;
    for version in versions {
        let Some(score) = clip_check::slide(&version.print, file_raw) else {
            continue;
        };
        if nearest.is_none_or(|(lowest, _)| score.bit_error < lowest) {
            nearest = Some((score.bit_error, version));
        }
    }
    let (lowest, version) = nearest?;
    (base_error - lowest >= VERSION_MARGIN).then(|| version.title.clone())
}

/// The reading of a file's first [`KEYLESS_PRINT_SECONDS`] (`print_120`, from [`keyless_print`])
/// against the song's clip. `whole_file` says the print covers the whole file. A reading of this song
/// also names the nearest version, if any. Only this reading may accept a file.
pub fn first_reading(clip: &KeylessClipFacts, print_120: &[u32], whole_file: bool) -> RawReading {
    let reading = clip_check::check(&clip.print, print_120).reading;
    let version = if reading == SoundReading::ThisSong {
        clip.nearest(print_120)
    } else {
        None
    };
    RawReading {
        reading,
        whole: whole_file,
        version,
    }
}

/// The reading of a file's whole print against the song's clip, taken when the first
/// [`KEYLESS_PRINT_SECONDS`] read as another song or another take and the file is longer. A longer
/// print can only lower the distance, so it can keep the refusal or make it unclear, never prove the
/// song: a reading of this song on the whole print is [`SoundReading::Unclear`].
pub fn whole_reading(clip: &KeylessClipFacts, whole_print: &[u32]) -> RawReading {
    let reading = match clip_check::check(&clip.print, whole_print).reading {
        SoundReading::OtherSongOrTake => SoundReading::OtherSongOrTake,
        SoundReading::ThisSong | SoundReading::Unclear => SoundReading::Unclear,
    };
    RawReading {
        reading,
        whole: true,
        version: None,
    }
}

/// Turns a raw reading into what the rules may use:
///
/// - the clip track's sound words differ from R's: unclear, whatever the reading;
/// - another song or take read on a print shorter than the whole file, or against a clip found by a
///   title search: unclear (only a whole-print reading against a clip found by album place or ISRC
///   may refuse);
/// - another version read against a clip found by a title search: unclear (that clip may itself be a
///   version);
/// - otherwise the reading as it is.
pub fn trusted(raw: &RawReading, clip: &KeylessClipFacts) -> FileClip {
    if !clip.version_words_match {
        return FileClip::Unclear;
    }
    let by_title = clip.found == ClipFound::TitleSearch;
    match (raw.reading, &raw.version) {
        (SoundReading::OtherSongOrTake, _) if raw.whole && !by_title => FileClip::OtherSongOrTake,
        (SoundReading::ThisSong, Some(title)) if !by_title => {
            FileClip::AnotherVersion { title: title.clone() }
        }
        (SoundReading::ThisSong, None) => FileClip::ThisSong,
        _ => FileClip::Unclear,
    }
}

// ---- the gate --------------------------------------------------------------------------------

/// Whether a nothing-heard gate can accept any file while AcoustID cannot answer: its clip was found
/// and its sound words are R's (the clip route), or there is no clip (or none was read yet) and R
/// names recordings (the ISRC route). A gate nothing can accept never downloads.
pub fn can_accept(gate: &HeartGate) -> bool {
    let names_recordings = gate.r.as_ref().is_some_and(|r| !r.ids.is_empty());
    match &gate.keyless_clip {
        KeylessClip::Found(facts) => facts.version_words_match,
        KeylessClip::NoClip | KeylessClip::NotAsked => names_recordings,
    }
}

// ---- the ISRC --------------------------------------------------------------------------------

/// The file's first ISRC label.
pub fn file_isrc(facts: &FileFacts) -> Option<String> {
    facts
        .labels
        .isrcs
        .iter()
        .map(|code| code.trim())
        .find(|code| !code.is_empty())
        .map(str::to_string)
}

fn isrc_fact<'a>(facts: &'a FileFacts, code: &str) -> Option<&'a MusicBrainzFact<Vec<AnswerRecording>>> {
    facts
        .isrc_recordings
        .iter()
        .find(|(asked, _)| asked.eq_ignore_ascii_case(code))
        .map(|(_, fact)| fact)
}

/// The next thing the file's ISRC needs before it can be read: the question for its first code when
/// MusicBrainz was not asked, or a hold while MusicBrainz is busy. None when there is no code or the
/// question is answered.
pub fn isrc_wait(facts: &FileFacts) -> Option<Judgement> {
    let code = file_isrc(facts)?;
    match isrc_fact(facts, &code) {
        None => Some(Judgement::Needs(Need::IsrcRecordings(code))),
        Some(MusicBrainzFact::Busy) => Some(Judgement::Verdict(GateVerdict::Hold(WaitingFor::MusicBrainz))),
        Some(_) => None,
    }
}

/// A title as the ISRC rule compares it: its exact key and the version markers that make it another
/// recording.
fn title_shape(title: &str) -> (String, BTreeSet<String>) {
    let parsed = SongIdentity::parse_title(title, None);
    let versions = SongIdentity::distinct_versions(&parsed, None);
    (parsed.key, versions)
}

/// The recording MusicBrainz files under the file's first ISRC that is R's, when the file's ISRC
/// names it: one of R's recordings, with R's title (the same base title and the same version words),
/// within [`ISRC_LENGTH_WITHIN_SECONDS`] of the file's length, the file's advisory tag not opposing
/// R's, and its names adding no version R's title lacks. None while MusicBrainz was not asked or
/// answered nothing usable.
pub fn isrc_match(facts: &FileFacts, r: &HeardRecording) -> Option<IsrcProof> {
    let code = file_isrc(facts)?;
    let seconds = facts.seconds.filter(|seconds| *seconds > 0.0)?;
    if advisory_opposes(r.explicit, facts.advisory) || names_another_version(&facts.names, r) {
        return None;
    }
    let MusicBrainzFact::Known(listed) = isrc_fact(facts, &code)? else {
        return None;
    };
    let wanted = title_shape(&r.title);
    if wanted.0.is_empty() {
        return None;
    }
    let recording = listed.iter().find(|recording| {
        r.holds(&recording.id)
            && title_shape(&recording.title) == wanted
            && recording
                .duration_seconds
                .is_some_and(|length| (length - seconds).abs() <= ISRC_LENGTH_WITHIN_SECONDS)
    })?;
    Some(IsrcProof {
        recording: recording.id.clone(),
        code,
    })
}

/// Whether the file's ISRC agrees with R ([`isrc_match`]).
pub fn isrc_agrees(facts: &FileFacts, r: &HeardRecording) -> bool {
    isrc_match(facts, r).is_some()
}

// ---- the judgement ---------------------------------------------------------------------------

/// What the keyless rules say of a file, the first match winning:
///
/// 1. another song or take, or another version: [`KeylessSays::NotTheSong`], whatever follows;
/// 2. the song, and the guards hold (the file is as long as the song, its advisory tag does not
///    oppose R's, no label names another song, its names add no version R's title lacks):
///    [`KeylessSays::Song`];
/// 3. no clip, and the file's ISRC agrees with R: [`KeylessSays::Isrc`];
/// 4. anything else: [`KeylessSays::Neither`].
///
/// A clip of the song in hand, clear or not, is a sound reference, so an ISRC never accepts beside it.
/// `expected` is the song's length in seconds; with none known the length guard fails.
pub fn keyless_judgement(
    clip: &FileClip,
    facts: &FileFacts,
    r: &HeardRecording,
    expected: Option<u32>,
) -> KeylessSays {
    match clip {
        FileClip::OtherSongOrTake => KeylessSays::NotTheSong { version: None },
        FileClip::AnotherVersion { title } => KeylessSays::NotTheSong {
            version: Some(title.clone()),
        },
        FileClip::ThisSong if guards_hold(facts, r, expected) => KeylessSays::Song,
        FileClip::NoClip => match isrc_match(facts, r) {
            Some(IsrcProof { recording, code }) => KeylessSays::Isrc { recording, code },
            None => KeylessSays::Neither,
        },
        FileClip::ThisSong | FileClip::Unclear | FileClip::Unprinted | FileClip::Busy => KeylessSays::Neither,
    }
}

fn guards_hold(facts: &FileFacts, r: &HeardRecording, expected: Option<u32>) -> bool {
    length_fits_song(
        facts.seconds,
        expected.filter(|seconds| *seconds > 0).map(f64::from),
    ) && !advisory_opposes(r.explicit, facts.advisory)
        && !label_findings(None, facts, r).contains(&LabelCheck::NamesAnother { other_song: true })
        && !names_another_version(&facts.names, r)
}

#[cfg(test)]
#[path = "keyless_tests.rs"]
mod tests;
