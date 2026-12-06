//! The words for library health, the same as the Octo app's (HealthWords.kt and FixWords.kt), so
//! a finding reads the same on the phone, the desktop and the dashboard: what each check is
//! called, what it means, and what to do about it.

use octo_core::common::dotnet::{is_blank, to_upper_invariant};

use super::keep_marks::TargetReason;
use super::library_health::{
    AlbumDifference, AlbumDifferenceValues, BestReason, DuplicateBasis, DuplicateSet, HealthCheck,
    HealthReport, IHealthFields, SplitAlbum, SplitBasis, SplitReason,
};
use crate::services::library::album_rule::{Merge, MergeReason};

/// A count with its thousands split by commas.
pub fn n0(count: i64) -> String {
    let digits = count.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if count < 0 {
        out.push('-');
    }
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// A count with its noun, "1 song" or "2,256 songs".
pub fn count_text(count: usize, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{} {many}", n0(count as i64))
    }
}

pub fn title(check: HealthCheck) -> &'static str {
    match check {
        HealthCheck::Duplicates => "Songs you have twice",
        HealthCheck::SplitAlbums => "Albums split apart",
        HealthCheck::NoLength => "Songs with no length",
        HealthCheck::NoTrackNumber => "No track number",
        HealthCheck::NoAlbumArtist => "No album artist",
        HealthCheck::NoCover => "No cover art",
        HealthCheck::NoYear => "No year",
        HealthCheck::NoGenre => "No genre",
    }
}

/// How much a check found, in its own terms.
pub fn count_label(check: HealthCheck, count: usize) -> String {
    match check {
        HealthCheck::Duplicates => count_text(
            count,
            "song with more than one copy",
            "songs with more than one copy",
        ),
        HealthCheck::SplitAlbums => count_text(count, "album", "albums"),
        _ => count_text(count, "song", "songs"),
    }
}

/// What a finding means for the listener.
pub fn meaning(check: HealthCheck) -> &'static str {
    match check {
        HealthCheck::Duplicates => {
            "The same recording is in your library more than once, so it shows up twice in your lists and takes up space."
        }
        HealthCheck::SplitAlbums => {
            "Each of these albums shows up as more than one album, because its songs' tags do not agree."
        }
        HealthCheck::NoLength => {
            "The server could not tell how long these songs are, which usually means the file is damaged or cut short."
        }
        HealthCheck::NoTrackNumber => {
            "These songs are on albums but have no track number, so their albums play out of order."
        }
        HealthCheck::NoAlbumArtist => {
            "Without an album artist, an album can be filed under each song's own artist and fall apart."
        }
        HealthCheck::NoCover => "These songs have no picture, so they show a blank square.",
        HealthCheck::NoYear => {
            "These songs have no year, so year filters leave them out and they sort last by year."
        }
        HealthCheck::NoGenre => "These songs have no genre, so genre pages and genre filters leave them out.",
    }
}

/// [`meaning`] for `count` findings: one album or song is "this", not "these". `all_cross_library`
/// says every split album is kept apart by libraries, not by its tags.
pub fn meaning_for(check: HealthCheck, count: usize, all_cross_library: bool) -> &'static str {
    if check == HealthCheck::SplitAlbums && all_cross_library {
        return if count == 1 {
            "This album shows up as more than one album, because its songs are in different libraries on your server."
        } else {
            "Each of these albums shows up as more than one album, because its songs are in different libraries on your server."
        };
    }
    if count != 1 {
        return meaning(check);
    }
    match check {
        HealthCheck::SplitAlbums => {
            "This album shows up as more than one album, because its songs' tags do not agree."
        }
        HealthCheck::NoLength => {
            "The server could not tell how long this song is, which usually means the file is damaged or cut short."
        }
        HealthCheck::NoTrackNumber => {
            "This song is on an album but has no track number, so its album plays out of order."
        }
        HealthCheck::NoCover => "This song has no picture, so it shows a blank square.",
        HealthCheck::NoYear => {
            "This song has no year, so year filters leave it out and it sorts last by year."
        }
        HealthCheck::NoGenre => "This song has no genre, so genre pages and genre filters leave it out.",
        HealthCheck::Duplicates | HealthCheck::NoAlbumArtist => meaning(check),
    }
}

/// What to do about it by hand.
pub fn advice(check: HealthCheck) -> &'static str {
    match check {
        HealthCheck::Duplicates => {
            "The first copy of each is the one to keep: it sounds best, or has the fullest tags. Remove the others, unless a copy belongs to an album you want to keep whole."
        }
        HealthCheck::SplitAlbums => {
            "Give every song of the album the same album title, album artist and year with a tag editor, then let the server rescan."
        }
        HealthCheck::NoLength => "Play one to check. If it will not play, replace the file.",
        HealthCheck::NoCover => {
            "Add a picture to the files, or put a cover image in the album's folder, then let the server rescan."
        }
        _ => "Add the missing tag with a tag editor, then let the server rescan.",
    }
}

/// Why a set's copies were taken for one recording.
pub fn basis_words(basis: DuplicateBasis) -> &'static str {
    match basis {
        DuplicateBasis::Tags => "Tagged as the same recording",
        DuplicateBasis::TitleAndLength => "Same title, artist and length",
    }
}

/// Which copy to keep and why, for a set whose best copy sounds like `best`.
pub fn best_words(reason: BestReason, best: &str) -> String {
    match reason {
        BestReason::Sound => format!("Keep the first, {best}"),
        BestReason::Tags => "They sound alike; the first has fuller tags".to_string(),
        BestReason::None => "They sound alike".to_string(),
    }
}

/// One line for a set of copies: "3 copies. Same title, artist and length. Keep the first, FLAC,
/// 24-bit, 96 kHz."
pub fn set_summary<T>(set: &DuplicateSet<T>, fields: &dyn IHealthFields<T>) -> String {
    format!(
        "{} copies. {}. {}.",
        set.copies.len(),
        basis_words(set.basis),
        best_words(set.best_reason, &quality_text(set.best(), fields))
    )
}

/// A heading for a set of copies: the song and its artist.
pub fn set_heading<T>(set: &DuplicateSet<T>, fields: &dyn IHealthFields<T>) -> String {
    let title = fields.title(set.best());
    match fields.artist(set.best()) {
        Some(artist) if !is_blank(artist) => format!("{title} by {artist}"),
        _ => title.to_string(),
    }
}

/// A heading for a split album.
pub fn album_heading<T>(album: &SplitAlbum<T>) -> String {
    let by = if is_blank(&album.artist) {
        album.title.trim().to_string()
    } else {
        format!("{} by {}", album.title.trim(), album.artist.trim())
    };
    format!("{by}, shown as {} albums", album.parts.len())
}

/// Why the parts are one album, when their album artists differ, then what they disagree on.
pub fn album_summary<T>(album: &SplitAlbum<T>) -> String {
    album
        .reasons
        .iter()
        .map(reason_words)
        .chain(album.differences.iter().map(difference_words))
        .collect::<Vec<_>>()
        .join(" ")
}

/// [`album_summary`] for an album whose songs are in different libraries. Its parts are different
/// albums to the server because of the libraries; the "something else differs" catch-all names
/// that same split, so it is left out, and only real differences stay.
pub fn album_summary_cross_library<T>(album: &SplitAlbum<T>) -> String {
    album
        .reasons
        .iter()
        .map(reason_words)
        .chain(
            album
                .differences
                .iter()
                .filter(|difference| difference.kind != AlbumDifference::Other)
                .map(difference_words),
        )
        .collect::<Vec<_>>()
        .join(" ")
}

/// Why parts by different album artists were taken for one album.
pub fn reason_words(reason: &SplitReason) -> String {
    match reason.basis {
        SplitBasis::SharedArtist if !is_blank(&reason.song) => format!(
            "One album filed under two artists: the part by {} has {} by {}.",
            reason.other.trim(),
            reason.song.trim(),
            reason.artist.trim()
        ),
        SplitBasis::SharedArtist => format!(
            "One album filed under two artists: the part by {} names {} too.",
            reason.other.trim(),
            reason.artist.trim()
        ),
        SplitBasis::SameRelease => "The parts are tagged as the same MusicBrainz release.".to_string(),
        SplitBasis::SameReleaseGroup => {
            "The parts are tagged as the same MusicBrainz release group.".to_string()
        }
        SplitBasis::SameBarcode => format!("The parts carry the same barcode, {}.", reason.value),
        SplitBasis::SameLabelAndYear => format!(
            "The parts came out on the same label in the same year: {}.",
            reason.value
        ),
    }
}

pub fn difference_words(difference: &AlbumDifferenceValues) -> String {
    let listed = difference
        .values
        .iter()
        .map(|value| {
            let text = value.trim();
            if text.is_empty() { "none" } else { text }
        })
        .collect::<Vec<_>>()
        .join(", ");
    // A space before or after the words is there but cannot be seen.
    let mut trimmed: Vec<&str> = difference.values.iter().map(|value| value.trim()).collect();
    trimmed.sort_unstable();
    trimmed.dedup();
    let space_only = trimmed.len() == 1;
    if space_only && difference.kind == AlbumDifference::Title {
        return "The album title has a stray space on some songs.".to_string();
    }
    if space_only && difference.kind == AlbumDifference::AlbumArtist {
        return "The album artist has a stray space on some songs.".to_string();
    }
    match difference.kind {
        AlbumDifference::Title => format!("The album title is written differently: {listed}."),
        AlbumDifference::AlbumArtist => format!("The album artist differs: {listed}."),
        AlbumDifference::Year => format!("The year differs: {listed}."),
        AlbumDifference::Other => {
            "Something else in the tags differs, often a release date or an album id on only some songs."
                .to_string()
        }
    }
}

/// How a copy sounds, in a few words: "FLAC, 24-bit, 96 kHz" or "MP3, 320 kbps". Only what the
/// server says.
pub fn quality_text<T>(song: &T, fields: &dyn IHealthFields<T>) -> String {
    quality_text_of(
        fields.format(song).as_deref(),
        fields.lossless(song),
        fields.bit_depth(song),
        fields.sample_rate(song),
        fields.bit_rate(song),
    )
}

pub fn quality_text_of(
    format: Option<&str>,
    lossless: bool,
    bit_depth: Option<i32>,
    sample_rate: Option<i32>,
    bit_rate: Option<i32>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(format) = format.filter(|format| !is_blank(format)) {
        parts.push(to_upper_invariant(format));
    }
    if lossless {
        if let Some(depth) = bit_depth.filter(|depth| *depth > 0) {
            parts.push(format!("{depth}-bit"));
        }
        if let Some(rate) = sample_rate.filter(|rate| *rate > 0) {
            parts.push(rate_text(rate));
        }
    } else if let Some(rate) = bit_rate.filter(|rate| *rate > 0) {
        parts.push(format!("{rate} kbps"));
    }
    if parts.is_empty() {
        "unknown quality".to_string()
    } else {
        parts.join(", ")
    }
}

/// 44100 as "44.1 kHz", 96000 as "96 kHz".
fn rate_text(hz: i32) -> String {
    let tenths = (hz + 50) / 100;
    if tenths % 10 == 0 {
        format!("{} kHz", tenths / 10)
    } else {
        format!("{}.{} kHz", tenths / 10, tenths % 10)
    }
}

/// The line under the page's title.
pub fn overview<T: Clone>(report: &HealthReport<T>) -> String {
    overview_and(report, 0)
}

/// [`overview`] with `more` findings of the server's own besides the app's checks.
pub fn overview_and<T: Clone>(report: &HealthReport<T>, more: usize) -> String {
    let checked = format!("Checked {}.", count_text(report.checked, "song", "songs"));
    let found = report.findings().len() + more;
    if found == 0 {
        return checked;
    }
    let kinds = if found == 1 {
        "One thing".to_string()
    } else {
        format!("{found} things")
    };
    format!("{checked} {kinds} could be better.")
}

// ---- tags against the audio (the server's own check) ------------------------------------------

pub const TAGS_TITLE: &str = "Tags that disagree with the audio";
pub const TAGS_MEANING: &str = "Octo listened to these songs, and their tags say something the audio is not: an album that names another take, a live or instrumental take titled plainly, or ids of another recording.";
pub const TAGS_ADVICE: &str = "Each song says what its audio is. Change the tags in your tagger, or turn on library actions to fix them here.";
pub const TAGS_FIX_MEANING: &str = "Use the audio's tags writes only what the audio shows: the plain album, the take in the title, and the ids of the one recording it is. Every change can be undone.";
pub const TAGS_NONE_SURE: &str = "None of these was decided by the exact length or a single match, so each one waits for you. Listen, then use the audio's tags on the ones that are right.";
pub const USE_THE_AUDIOS_TAGS: &str = "Use the audio's tags";

/// The button that fixes every sure finding at once.
pub fn tags_fix_all_label(sure: usize) -> String {
    if sure == 1 {
        "Fix the sure one".to_string()
    } else {
        format!("Fix all {} sure ones", n0(sure as i64))
    }
}

/// How far the tag check has got, in a line.
pub fn tag_check_line(state: &str, checked: usize, total: i32, per_hour: i32) -> String {
    let of = if total > 0 {
        format!(
            "{} of {} checked",
            n0(checked.min(total as usize) as i64),
            count_text(total as usize, "song", "songs")
        )
    } else {
        format!("{} checked", count_text(checked, "song", "songs"))
    };
    match state {
        "Off" => "The tag check is off.".to_string(),
        "Running" => format!("Checking tags against the audio, about {per_hour} an hour: {of}."),
        "Done" => format!("Tags checked against the audio: {of}."),
        _ => format!("Tag check {}: {of}.", to_lower_first(state)),
    }
}

fn to_lower_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// What the page says when there is nothing to fix.
pub const ALL_CLEAR: &str = "No second copies, no split albums and no missing tags. There is nothing to fix.";

// ---- fixes (FixWords.kt) ---------------------------------------------------------------------

pub const RECENTLY_REMOVED: &str = "Recently removed";
pub const PUT_BACK: &str = "Put back";
pub const LOOK_UP_TAGS: &str = "Look up tags";

/// What a fix button says for a check, for `count` items.
pub fn fix_all_label(check: HealthCheck, count: usize) -> String {
    match check {
        HealthCheck::Duplicates => format!("Fix {}", count_text(count, "song", "songs")),
        HealthCheck::SplitAlbums => format!("Join {}", count_text(count, "album", "albums")),
        HealthCheck::NoCover => format!("Find {}", count_text(count, "cover", "covers")),
        HealthCheck::NoLength => format!("Find higher quality for {}", count_text(count, "song", "songs")),
        HealthCheck::NoTrackNumber => format!("Look up {}", count_text(count, "song", "songs")),
        _ if count == 1 => "Fill in 1 song from its album".to_string(),
        _ => format!("Fill in {} from their albums", count_text(count, "song", "songs")),
    }
}

/// How a fix for a check works, in a sentence, for the preview.
pub fn fix_meaning(check: HealthCheck) -> &'static str {
    match check {
        HealthCheck::Duplicates => {
            "Keeps the best sound of each song in the copy people starred, rated, played or put in playlists, fills in the tags it lacks from the others, and moves the others to the server's trash, where they can be put back. Their stars, ratings and playlist places move to the copy that stays."
        }
        HealthCheck::SplitAlbums => {
            "Gives the songs of the other parts the album tags of the largest part, album artist and all, so each album shows as one. When one part's album artist already names every part's artist, that part leads instead."
        }
        HealthCheck::NoCover => {
            "Looks for each album's cover and puts it inside songs that have no picture. A picture already there is never replaced."
        }
        HealthCheck::NoLength => {
            "Asks the server for a higher quality copy of each song, which takes the damaged file's place once it passes the server's checks."
        }
        HealthCheck::NoTrackNumber => {
            "Looks each song up the way a download is tagged, and shows what it found before anything is written."
        }
        _ => {
            "Fills in the tag where the rest of the album agrees on it. The others can be looked up the way a download is tagged, and every change is shown before it is written."
        }
    }
}

/// [`fix_meaning`] for `count` songs: with one song to fill in there are no others to look up.
pub fn fix_meaning_for(check: HealthCheck, count: usize) -> &'static str {
    match check {
        HealthCheck::NoAlbumArtist | HealthCheck::NoYear | HealthCheck::NoGenre if count == 1 => {
            "Fills in the tag where the rest of the album agrees on it. If it does not, the song can be looked up the way a download is tagged, and every change is shown before it is written."
        }
        _ => fix_meaning(check),
    }
}

/// Who keeps the marks, in words, for the copy the fix keeps the id of.
fn marked_copy(reason: TargetReason) -> &'static str {
    match reason {
        TargetReason::Marks => "the copy people starred, rated or played",
        TargetReason::Playlists => "the copy your playlists list",
        TargetReason::Oldest => "the oldest copy, the likeliest to hold plays and favorites",
        TargetReason::First => "the first copy",
    }
}

/// Why the fix moves the best sound into another copy.
pub fn kept_marks_moved(audio_quality: &str, reason: TargetReason) -> String {
    format!(
        "Keeps the best-sounding copy ({audio_quality}), moved into {}, so its marks and playlist places stay.",
        marked_copy(reason)
    )
}

/// Why the fix keeps a copy that does not sound best.
pub fn kept_marks_as_is(quality: &str, reason: TargetReason) -> String {
    format!(
        "Keeps {} ({quality}) as it is. The best-sounding copy is a different format, and moving it in would lose those marks.",
        marked_copy(reason)
    )
}

/// Said on a set in the list, where the plan shown is the best-sound one.
pub const MARKS_PICKED_IN_PREVIEW: &str = "Fix these copies first checks which copy people starred, rated, played or put in playlists, and keeps the best sound in that one.";

/// Said on a set in the list while every rated copy is kept.
pub const RATED_KEPT_IN_PREVIEW: &str = "Fix these copies first checks who starred or rated each copy: every copy someone starred or rated stays, and only the others go.";

/// The switch beside Fix on the duplicates page.
pub const KEEP_RATED_LABEL: &str = "Keep every rated copy";

/// What the switch does, in one sentence.
pub const KEEP_RATED_MEANING: &str = "When on, a copy anyone starred or rated is never removed: only copies nobody starred or rated go to the trash.";

/// The rest of what the switch does, for those who open it.
pub const KEEP_RATED_MORE: &str = "Everyone's stars and ratings count, Family members' too. A song where every copy is starred or rated is left as it is. Plays and playlist places do not keep a copy by themselves: playlist places move to the copy that stays, and plays stay with the copy that goes, since Navidrome cannot give plays to another copy. From any other app: give the copies to keep a heart, then add any copy of a song to the Fix duplicates action playlist (switch the action on under Library actions); the switch applies there too.";

/// Why a set is left alone while every rated copy is kept.
pub const ALL_RATED: &str = "Every copy is starred or rated, so all of them stay and nothing changes.";

/// The rated copies a plan keeps besides the one it keeps first.
pub fn also_keeps_rated(count: usize) -> String {
    format!(
        "Also keeps {} someone starred or rated, as {}.",
        count_text(count, "other copy", "other copies"),
        if count == 1 { "it is" } else { "they are" }
    )
}

/// The sets a preview leaves alone because every copy is starred or rated.
pub fn skipped_rated(count: usize) -> String {
    format!(
        "Leaves {} as {}: every copy is starred or rated.",
        count_text(count, "song", "songs"),
        if count == 1 { "it is" } else { "they are" }
    )
}

/// The marks on one copy for the preview: "Starred, rated 4 stars", "Rated 5 stars by 2
/// people", or None when nobody starred or rated it. `unread` says some marks could not be read.
pub fn marks_words(
    starred: usize,
    best_rating: i32,
    rated: usize,
    people: usize,
    unread: bool,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if starred > 0 {
        parts.push("starred".to_string());
    }
    if rated > 0 {
        parts.push(format!(
            "rated {}",
            count_text(best_rating.max(0) as usize, "star", "stars")
        ));
    }
    let said = if parts.is_empty() {
        None
    } else {
        let mut text = parts.join(", ");
        if people > 1 {
            text.push_str(&format!(" by {}", count_text(people, "person", "people")));
        }
        Some(upper_first(&text))
    };
    match (said, unread) {
        (said, false) => said,
        (Some(said), true) => Some(format!("{said}; some marks could not be read")),
        (None, true) => Some("Some marks could not be read, so it stays".to_string()),
    }
}

fn upper_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

// ---- who can fix a check, and what to do by hand (docs/library-health-words.json) -------------

/// How the library server groups albums, as far as the page needs to word a hand edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleClass {
    Tags,
    Folder,
    FolderOnly,
    Unknown,
}

impl RuleClass {
    /// The `albumRule` word of the wire. None when there is none; a word this version does not
    /// know reads as unknown.
    pub fn from_wire(word: Option<&str>) -> Option<RuleClass> {
        Some(match word? {
            "tags" => RuleClass::Tags,
            "folder" => RuleClass::Folder,
            "folderOnly" => RuleClass::FolderOnly,
            _ => RuleClass::Unknown,
        })
    }

    fn groups_by_folder(self) -> bool {
        matches!(self, RuleClass::Folder | RuleClass::FolderOnly)
    }
}

/// The action besides Library actions itself that a check's fix needs turned on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionOff {
    Delete,
    BetterQuality,
}

impl ActionOff {
    /// The action in a sentence.
    fn phrase(self) -> &'static str {
        match self {
            ActionOff::Delete => "the Delete action",
            ActionOff::BetterQuality => "the Better quality action",
        }
    }
}

/// What an admin has to change under Library actions before a check can be fixed from here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Blockers {
    /// Library actions are off.
    pub off: bool,
    /// The check's own action is off.
    pub action: Option<ActionOff>,
    /// The admin is not on the allowed list.
    pub not_listed: bool,
    /// Library actions only rehearse.
    pub rehearsal: bool,
}

impl Blockers {
    pub fn is_empty(&self) -> bool {
        !self.off && self.action.is_none() && !self.not_listed && !self.rehearsal
    }

    /// The things to do, in the order a person does them.
    fn items(&self) -> Vec<String> {
        let mut items = Vec::new();
        let action = self.action.map(ActionOff::phrase);
        match (self.off, action) {
            (true, Some(action)) => items.push(format!("turn library actions and {action} on")),
            (true, None) => items.push("turn library actions on".to_string()),
            (false, Some(action)) => items.push(format!("turn on {action}")),
            (false, None) => {}
        }
        if self.not_listed {
            items.push("add yourself to the allowed list".to_string());
        }
        if self.rehearsal {
            items.push("turn rehearsal off".to_string());
        }
        items
    }
}

/// Why a person cannot fix a check's findings from here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Not an admin: the server's owner can.
    OwnerOnly,
    /// Octo could not tell who the caller is.
    Unknown,
    /// An API key names nobody.
    NoUsername,
    /// Library actions are off, for someone who is not an admin.
    OffListener,
    /// An admin who has things to turn on first.
    AdminBlockers(Blockers),
    CannotCovers,
    CannotTags,
    CannotRemove,
    /// No download source is set up (an admin), with the sources in words.
    NoSource(String),
    /// The same, said to someone who is not an admin.
    NoSourceListener(String),
    NotListedListener,
    RehearsalListener,
    ActionOffListener(ActionOff),
}

impl Refusal {
    /// [`Refusal::NoSource`] for the sources the server looks in ("Soulseek or Lidarr"); a blank
    /// list reads as "a download source".
    pub fn no_source(sources: &str) -> Refusal {
        Refusal::NoSource(sources_text(sources))
    }

    pub fn no_source_listener(sources: &str) -> Refusal {
        Refusal::NoSourceListener(sources_text(sources))
    }
}

fn sources_text(sources: &str) -> String {
    if is_blank(sources) {
        "a download source".to_string()
    } else {
        sources.trim().to_string()
    }
}

/// What a check's fix is called in a sentence about who can do it; None is the page as a whole.
pub fn fix_verb(check: Option<HealthCheck>) -> &'static str {
    match check {
        Some(HealthCheck::Duplicates) => "fix these copies",
        Some(HealthCheck::SplitAlbums) => "join these albums",
        Some(HealthCheck::NoTrackNumber) => "look these songs up",
        Some(HealthCheck::NoAlbumArtist | HealthCheck::NoYear | HealthCheck::NoGenre) => "fill these tags in",
        Some(HealthCheck::NoCover) => "find these covers",
        Some(HealthCheck::NoLength) => "find better copies of these songs",
        None => "fix things",
    }
}

/// [`fix_verb`] for `count` findings: one album, song or cover is "this", not "these".
pub fn fix_verb_for(check: HealthCheck, count: usize) -> &'static str {
    if count != 1 {
        return fix_verb(Some(check));
    }
    match check {
        HealthCheck::Duplicates => "fix these copies",
        HealthCheck::SplitAlbums => "join this album",
        HealthCheck::NoTrackNumber => "look this song up",
        HealthCheck::NoAlbumArtist | HealthCheck::NoYear | HealthCheck::NoGenre => "fill this tag in",
        HealthCheck::NoCover => "find this cover",
        HealthCheck::NoLength => "find a better copy of this song",
    }
}

/// "a", "a and b", "a, b and c".
fn listed(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// The sentence for a refusal, `verb` being what the person would do ([`fix_verb`]).
pub fn refusal_text(refusal: &Refusal, verb: &str) -> String {
    match refusal {
        Refusal::OwnerOnly => format!(
            "Only your server's owner can {verb}, from Library health in the Octo app or on Octo's dashboard."
        ),
        Refusal::Unknown => format!("Your server's owner can {verb} from Library health on Octo's dashboard."),
        Refusal::NoUsername => "Sign in with your username to fix these here.".to_string(),
        Refusal::OffListener => "Library actions are off on this server, so nothing can be fixed from here. Your server's owner can turn them on under Library actions on Octo's dashboard.".to_string(),
        Refusal::AdminBlockers(blockers) => {
            let items = blockers.items();
            format!(
                "To {verb} here, open Library actions on Octo's dashboard and {}.",
                listed(&items)
            )
        }
        Refusal::CannotCovers => "This server cannot look covers up.".to_string(),
        Refusal::CannotTags => "This server cannot change these tags.".to_string(),
        Refusal::CannotRemove => "This server cannot remove songs.".to_string(),
        Refusal::NoSource(sources) => {
            format!("Finding a higher quality copy needs {sources} set up on this server.")
        }
        Refusal::NoSourceListener(sources) => format!("Your server's owner has not set up {sources} here."),
        Refusal::NotListedListener => {
            format!("Your server's owner can add you to the library actions allowed list to {verb} here.")
        }
        Refusal::RehearsalListener => "Library actions are in rehearsal mode on this server, so your server's owner has paused fixes for now.".to_string(),
        Refusal::ActionOffListener(action) => {
            let name = match action {
                ActionOff::Delete => "Delete",
                ActionOff::BetterQuality => "Better quality",
            };
            format!("Your server's owner has not turned on {name} here.")
        }
    }
}

/// The sentence for a refusal where `banner` says the dashboard's banner over the findings already
/// names what an admin has to turn on page-wide: then only the check's own action, which the
/// banner lacks, is said. None when the banner says it all.
fn who_text(refusal: &Refusal, verb: &str, banner: bool) -> Option<String> {
    match refusal {
        Refusal::AdminBlockers(blockers) if banner => blockers.action.map(|action| {
            format!(
                "To {verb} here, also turn on {} under Library actions.",
                action.phrase()
            )
        }),
        _ => Some(refusal_text(refusal, verb)),
    }
}

/// What to do about a check by hand. A split album's advice follows how the server groups albums;
/// with no rule known it is the advice of [`advice`].
pub fn hand_advice(check: HealthCheck, rule: Option<RuleClass>) -> &'static str {
    hand_advice_for(check, rule, 2)
}

/// [`hand_advice`] for `count` findings: one song is "it", not "one".
pub fn hand_advice_for(check: HealthCheck, rule: Option<RuleClass>, count: usize) -> &'static str {
    match (check, rule) {
        (HealthCheck::SplitAlbums, Some(RuleClass::Tags)) => {
            "Give every song of the album the same album title, album artist, year and MusicBrainz release id with a tag editor, then let the server rescan."
        }
        (HealthCheck::SplitAlbums, Some(RuleClass::Folder | RuleClass::Unknown)) => {
            "Put the album's songs in one folder, or give them one MusicBrainz release id with a tag editor, then let the server rescan."
        }
        (HealthCheck::SplitAlbums, Some(RuleClass::FolderOnly)) => {
            "Put the album's songs in one folder, then let the server rescan."
        }
        (HealthCheck::NoLength, _) if count == 1 => {
            "Play it to check. If it will not play, replace the file."
        }
        _ => advice(check),
    }
}

/// "By hand: " and the advice, the line under who can fix a check.
pub fn hand_line(check: HealthCheck, rule: Option<RuleClass>) -> String {
    hand_line_for(check, rule, 2)
}

/// [`hand_line`] for `count` findings.
pub fn hand_line_for(check: HealthCheck, rule: Option<RuleClass>, count: usize) -> String {
    format!("By hand: {}", hand_advice_for(check, rule, count))
}

/// What to do by hand about split albums that are all kept apart by libraries, which no folder or
/// release id can help.
pub fn cross_library_advice(count: usize) -> String {
    let which = if count == 1 { "the" } else { "each" };
    format!("Move {which} album's songs into one library, then let the server rescan.")
}

/// [`cross_library_advice`] as the line under who can fix a check.
pub fn cross_library_hand_line(count: usize) -> String {
    format!("By hand: {}", cross_library_advice(count))
}

/// Whether nobody can fix a check from any page, its owner included: a split albums check whose
/// every album is kept apart by libraries, which no join can make one.
pub fn nobody_can_fix(check: HealthCheck, all_cross_library: bool) -> bool {
    check == HealthCheck::SplitAlbums && all_cross_library
}

/// The words of one check's page: what says who can fix it (None when the person can, or when
/// the page has no refusal to give), and the line to do it by hand (None where the advice is the
/// only line). `mixed` says some of the findings are songs on other servers, so the sentence
/// names the Octo server. `banner` says the dashboard shows its admin-blockers banner, so the
/// sentence names only what the banner lacks (the apps never show one). `count` is how many
/// findings the check has, so one reads as "this song". `all_cross_library` says every split
/// album is kept apart by libraries: nobody can join them, so no refusal is said, and the hand
/// edit is to move the songs into one library.
#[allow(clippy::too_many_arguments)]
pub fn check_words(
    check: HealthCheck,
    refusal: Option<&Refusal>,
    rule: Option<RuleClass>,
    fixable: bool,
    mixed: bool,
    banner: bool,
    count: usize,
    all_cross_library: bool,
) -> (Option<String>, Option<String>) {
    if nobody_can_fix(check, all_cross_library) {
        return match refusal {
            None if !fixable => (Some(cross_library_advice(count)), None),
            _ => (None, Some(cross_library_hand_line(count))),
        };
    }
    match refusal {
        Some(refusal) => {
            let said = who_text(refusal, fix_verb_for(check, count), banner).map(|said| {
                if mixed {
                    format!("Songs on your Octo server: {}", to_lower_first(&said))
                } else {
                    said
                }
            });
            (said, Some(hand_line_for(check, rule, count)))
        }
        None if fixable => (None, Some(hand_line_for(check, rule, count))),
        None => (Some(hand_advice_for(check, rule, count).to_string()), None),
    }
}

/// What the dashboard says of a check: who can fix it (None when anyone on this page can, or when
/// the banner above the findings already says it) and the line to do it by hand. `banner` says
/// the banner is showing. `count` is how many findings the check has, and `all_cross_library`
/// says every split album is kept apart by libraries, which nobody can join, so nobody is said.
pub fn dashboard_words(
    check: HealthCheck,
    refusal: Option<&Refusal>,
    rule: Option<RuleClass>,
    banner: bool,
    count: usize,
    all_cross_library: bool,
) -> (Option<String>, String) {
    let nobody = nobody_can_fix(check, all_cross_library);
    let said = refusal
        .filter(|_| !nobody)
        .filter(|refusal| !matches!(refusal, Refusal::AdminBlockers(blockers) if blockers.action.is_none()))
        .and_then(|refusal| who_text(refusal, fix_verb_for(check, count), banner));
    let hand = if nobody {
        cross_library_hand_line(count)
    } else {
        hand_line_for(check, rule, count)
    };
    (said, hand)
}

/// The dashboard's banner over the findings: the things an admin has to turn on to fix anything.
pub fn banner_text(blockers: &Blockers) -> String {
    refusal_text(&Refusal::AdminBlockers(*blockers), fix_verb(None))
}

/// A split album's summary: the reasons and differences of [`album_summary`], except that where
/// the server groups albums by folder and the tags are all the same bar something this page
/// cannot name, the answer is the folder.
pub fn album_summary_for<T>(album: &SplitAlbum<T>, rule: Option<RuleClass>) -> String {
    let only_other = !album.differences.is_empty()
        && album
            .differences
            .iter()
            .all(|difference| difference.kind == AlbumDifference::Other);
    if rule.is_some_and(RuleClass::groups_by_folder) && only_other {
        return album
            .reasons
            .iter()
            .map(reason_words)
            .chain(std::iter::once(SPLIT_FOLDER_LINE.to_string()))
            .collect::<Vec<_>>()
            .join(" ");
    }
    album_summary(album)
}

/// A split album whose tags agree and whose parts are in different folders.
pub const SPLIT_FOLDER_LINE: &str = "The songs' tags agree, but your library server groups albums by folder, and these parts are in different folders.";

// ---- what a join says --------------------------------------------------------------------------

/// What a 1.13.0 app that cannot say it understands "merges" is told for a join that would still
/// show apart. It holds none of the words an old app reads as "nothing needed changing", and is
/// short enough that the old phone app's two-line notice shows it whole after a usual title.
pub const OLD_APP_LINE: &str = "Join it on Octo's dashboard.";

/// Two songs in different libraries are never one album.
pub const CROSS_LIBRARY_LINE: &str = "Not joined: these songs are in different libraries on your server.";

const NO_CHANGE: &str = "Nothing to change: its album tags match the album's.";

/// Why a join that changed the tags still shows apart (None: it does not, or there is no reason).
fn still_apart(reason: MergeReason) -> Option<&'static str> {
    match reason {
        MergeReason::Folder => Some("Your library server groups albums by folder, so it still shows apart."),
        MergeReason::FolderOnly => {
            Some("Your library server groups albums only by folder, so it still shows apart.")
        }
        MergeReason::ReleaseIds => {
            Some("It and the album do not have the same MusicBrainz release id, so it still shows apart.")
        }
        MergeReason::Libraries => None,
    }
}

/// What one join step says. `unchanged` is a join that wrote nothing because the song already
/// had the album's tags.
pub fn join_detail(merges: Merge, reason: Option<MergeReason>, album: &str, unchanged: bool) -> String {
    if merges == Merge::No && reason == Some(MergeReason::Libraries) {
        return CROSS_LIBRARY_LINE.to_string();
    }
    let apart = if merges == Merge::No {
        reason.and_then(still_apart)
    } else {
        None
    };
    if unchanged {
        return match apart {
            Some(why) => format!("{NO_CHANGE} {why}"),
            None => NO_CHANGE.to_string(),
        };
    }
    match (merges, apart) {
        (Merge::Yes, _) => format!("Moved onto {album}."),
        (_, Some(why)) => format!("Gave it the album tags of {album}. {why}"),
        _ => format!("Gave it the album tags of {album}."),
    }
}

/// What a run of joins is called in its first sentence: the songs that took the album's tags.
/// "Moved" only when every one of them merged, or the server did not say.
pub fn join_head(count: usize, all_merged: bool) -> String {
    let songs = count_text(count, "song", "songs");
    if all_merged {
        format!("moved {songs} onto their album")
    } else {
        format!("gave {songs} their album's tags")
    }
}

/// A run of joins in which every step had the album's tags already, and some still show apart.
pub const ALBUM_TAGS_MATCHED: &str = "The album tags already matched.";

/// Why an album still shows apart after its join.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApartKind {
    Folder,
    FolderOnly,
    ReleaseIds,
    Libraries,
    /// The server may group them or not; known after its next scan.
    Unknown,
}

impl ApartKind {
    /// The reason a join step names, or None for one that gives no reason.
    pub fn of(merges: Merge, reason: Option<MergeReason>) -> Option<ApartKind> {
        match (merges, reason) {
            (Merge::No, Some(MergeReason::Folder)) => Some(ApartKind::Folder),
            (Merge::No, Some(MergeReason::FolderOnly)) => Some(ApartKind::FolderOnly),
            (Merge::No, Some(MergeReason::ReleaseIds)) => Some(ApartKind::ReleaseIds),
            (Merge::No, Some(MergeReason::Libraries)) => Some(ApartKind::Libraries),
            (Merge::Unknown, _) => Some(ApartKind::Unknown),
            (Merge::No, None) | (Merge::Yes, _) => None,
        }
    }
}

/// The line about the `n` albums (distinct leads) a run left apart for one reason.
pub fn after_line(kind: ApartKind, n: usize) -> String {
    let shows = if n == 1 {
        "1 album still shows".to_string()
    } else {
        format!("{} albums still show", n0(n as i64))
    };
    match kind {
        ApartKind::Folder => format!("{shows} apart: your library server groups albums by folder. Put each album's songs in one folder, or give them one MusicBrainz release id with a tag editor, then let the server rescan."),
        ApartKind::FolderOnly => format!("{shows} apart: your library server groups albums only by folder. Put each album's songs in one folder, then let the server rescan."),
        ApartKind::ReleaseIds => format!("{shows} apart: their songs do not all have the same MusicBrainz release id. Give every song of each album the same release id with a tag editor, then let the server rescan."),
        ApartKind::Libraries => format!("{shows} apart: their songs are in different libraries on your server, so they cannot become one album there."),
        ApartKind::Unknown => "If an album still shows apart after the server's next scan, put its songs in one folder, or give them one MusicBrainz release id with a tag editor.".to_string(),
    }
}

/// The lines after a run of joins, one for each reason some album still shows apart, in the order
/// of [`ApartKind`]. `counts` is how many albums (distinct leads) there are for each.
pub fn after_lines(counts: &[(ApartKind, usize)]) -> Vec<String> {
    [
        ApartKind::Folder,
        ApartKind::FolderOnly,
        ApartKind::ReleaseIds,
        ApartKind::Libraries,
        ApartKind::Unknown,
    ]
    .into_iter()
    .filter_map(|kind| {
        let n = counts
            .iter()
            .find(|(known, _)| *known == kind)
            .map_or(0, |(_, n)| *n);
        (n > 0).then(|| after_line(kind, n))
    })
    .collect()
}

/// The line on the Join sheet about a server that groups albums by folder.
pub fn sheet_line(rule: RuleClass) -> Option<&'static str> {
    match rule {
        RuleClass::Folder => Some(
            "Your library server groups albums by folder. Songs in other folders keep showing apart after this join; to join them, put the album's songs in one folder or give them one MusicBrainz release id with a tag editor.",
        ),
        RuleClass::FolderOnly => Some(
            "Your library server groups albums only by folder. Songs in other folders keep showing apart after this join; put the album's songs in one folder.",
        ),
        RuleClass::Tags | RuleClass::Unknown => None,
    }
}
