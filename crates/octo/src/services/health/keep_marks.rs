//! Fixing a set of copies so the best sound ends up in the copy people marked. Navidrome keeps a
//! song's id, and with it every favorite, rating, play and playlist place, for as long as a file
//! stays at the same path. So the copy whose id carries the most marks keeps its path, the
//! best-sounding audio moves onto that path under that copy's own identity tags, and the
//! best-sounding copy's old file goes to the trash. Playlist entries of the copy that went are
//! moved onto the one that stayed, each in its own place, once Navidrome shows the moved song as
//! the same song; when it does not, both copies go back as they were. Every copy a fix removes
//! has its stars, ratings and playlist places carried onto the copy that stays, and putting it
//! back takes them off again. With every rated copy kept, a copy anyone starred or rated is never
//! removed.
//!
//! Every undo a fix needs lives in the trash note beside the file it brings back, written before
//! the change it undoes, so it survives a restart and lives exactly as long as its trashed file.
//! Keep-marks keeps in memory only where those notes are and which steps are running.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Utc};
use futures::StreamExt;
use futures::future::{BoxFuture, join_all};
use indexmap::IndexMap;
use octo_core::common::dotnet::{eq_ignore_case, is_blank};
use octo_core::library::generated_playlist_service::dotnet_ticks;
use octo_core::settings::{LibraryAction, SettingsStore};
use octo_media::tags::kept_identity::{ARTISTS_KEYS, KeptIdentity, KeptIdentityTags, NavidromeView};
use octo_media::tags::tag_writer_extras::{self as extras, TagField, TagFields};
use octo_media::tags::{TagCommitter, TagError};
use parking_lot::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::health_fixes::{self as fixes, DuplicateFix, FixAnswer};
use super::library_health::{DuplicateSet, IHealthFields};
use super::library_health_service::Row;
use crate::services::family::store_file;
use crate::services::gate::library_read::{
    open_tags, open_tags_handle, read_kept_identity, read_kept_identity_handle, with_file_lock,
};
use crate::services::gate::tag_commit::GatedTagCommitter;
use crate::services::gate::{
    EntryKind, Exit, GateCancel, GateParts, GatedFsError, LocksRef, LoopOutcome, Made, PassSet,
    RootFileError, Target, TargetSet, gated_fs,
};
use crate::services::library::edit_written::EditWritten;
use crate::services::library::kept_notes::{
    FileStamp, KeptAside, KeptCarry, KeptMove, NoteMarks, NotePart, NotePlace, NoteRating, NoteReader,
    NoteReaderMarks,
};
use crate::services::library::library_action_journal::{JournalStamp, KEEP_MARKS_MARK};
use crate::services::library::library_action_policy::{LibraryActionPolicy, RunCaller};
use crate::services::library::library_api::LibraryApi;
use crate::services::library::library_edit_service::{KeptClaim, KeptUndo};
use crate::services::library::library_tag_edits::{self as tag_edits, song_tag_fields};
use crate::services::library::library_write_gate::LibraryWriteGate;
use crate::services::library::navidrome_playlist_api::{PlaylistKind, SongMarks};
use crate::services::library::navidrome_song_path_resolver::{get_full_path, is_inside};
use crate::services::library::stamp_written::{StampTarget, Stamper, time_of_with_pass};
use crate::services::library::{
    FileState, KeptWalk, LibraryActionEntry, LibraryActionExecutor, LibraryActionJournal,
    LibraryActionQuarantine, LibraryActionRequest, LibraryEditOutcome, PathSource, QuarantineManifest,
    QuarantineResult, ResolvedSongFile, StoredActionState,
};
use crate::services::local::{ILocalLibraryService, LocalSongMapping};
use crate::services::playlists::held_playlists::HeldPlaylists;

/// One copy of a set, as the pick reads it: its id and when Navidrome first saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyRef {
    pub id: String,
    pub created: Option<DateTime<Utc>>,
}

/// What one reader's marks on a copy are worth: a favorite 3, any rating 2, and each play 1 up
/// to 50, so one person's habit of replaying a song never outweighs everyone's favorites.
pub fn marks_score(marks: &SongMarks) -> i64 {
    let starred = if marks.starred { 3 } else { 0 };
    let rated = if marks.rating > 0 { 2 } else { 0 };
    starred + rated + marks.plays.clamp(0, 50)
}

/// Whether one reader starred or rated a song. Plays and playlist places are not counted here:
/// a fix moves playlist places to the copy that stays.
pub fn starred_or_rated(marks: &SongMarks) -> bool {
    marks.starred || marks.rating > 0
}

/// Who left marks on a song: the admin Octo signs in as, or a Family member by name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Reader {
    Admin,
    Member(String),
}

/// One reader's marks on one song, or None when they could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderMarks {
    pub reader: Reader,
    pub marks: Option<SongMarks>,
}

impl ReaderMarks {
    pub fn read(reader: Reader, marks: SongMarks) -> Self {
        ReaderMarks {
            reader,
            marks: Some(marks),
        }
    }
}

/// What every reader left on each copy of a set, by copy id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetMarks(pub HashMap<String, Vec<ReaderMarks>>);

impl SetMarks {
    /// Every reader's marks on one copy.
    pub fn of(&self, id: &str) -> &[ReaderMarks] {
        self.0.get(id).map_or(&[], Vec::as_slice)
    }

    /// Every reader's marks on one copy, summed; marks that could not be read count nothing.
    pub fn score(&self, id: &str) -> i64 {
        self.of(id)
            .iter()
            .filter_map(|read| read.marks.as_ref())
            .map(marks_score)
            .sum()
    }

    /// Whether someone starred or rated the copy.
    pub fn starred_or_rated(&self, id: &str) -> bool {
        self.of(id)
            .iter()
            .filter_map(|read| read.marks.as_ref())
            .any(starred_or_rated)
    }

    /// Whether some reader's marks on the copy could not be read.
    pub fn unread(&self, id: &str) -> bool {
        self.of(id).iter().any(|read| read.marks.is_none())
    }

    /// Whether the copy has to stay when every rated copy is kept: someone starred or rated it,
    /// or someone's marks on it could not be read, so it may be rated.
    pub fn keeps(&self, id: &str) -> bool {
        self.starred_or_rated(id) || self.unread(id)
    }

    /// Each copy's score, by id.
    pub fn scores(&self) -> HashMap<String, i64> {
        self.0.keys().map(|id| (id.clone(), self.score(id))).collect()
    }
}

/// The marks people other than the admin left on a song, each person's read and written with
/// their own sign-in.
pub trait MemberMarks: Send + Sync {
    /// Each member's marks on one song by name; None for a member whose marks could not be read.
    fn marks_of<'a>(&'a self, song_id: &'a str) -> BoxFuture<'a, Vec<(String, Option<SongMarks>)>>;
    /// Sets one member's rating on a song, 0 to clear it. True when Navidrome said ok.
    fn set_rating<'a>(&'a self, member: &'a str, song_id: &'a str, rating: i32) -> BoxFuture<'a, bool>;
    /// Stars or unstars a song as one member. True when Navidrome said ok.
    fn set_starred<'a>(&'a self, member: &'a str, song_id: &'a str, starred: bool) -> BoxFuture<'a, bool>;
}

/// What carrying one copy's marks onto another changes, per reader: the higher of the two
/// ratings, and a star when either copy had one. Each rating raised comes with the rating the
/// kept copy had and the one it gets. Marks that could not be read carry nothing, and plays are
/// never carried.
pub fn carry_plan(from: &[ReaderMarks], into: &[ReaderMarks]) -> (Vec<(Reader, i32, i32)>, Vec<Reader>) {
    let mut ratings = Vec::new();
    let mut stars = Vec::new();
    for read in from {
        let Some(gone) = &read.marks else {
            continue;
        };
        let kept = into.iter().find(|other| other.reader == read.reader);
        // The kept copy's marks for this reader must be known before anything is written over them.
        let Some(kept) = kept.map_or(Some(SongMarks::default()), |kept| kept.marks) else {
            continue;
        };
        if gone.rating > kept.rating {
            ratings.push((read.reader.clone(), kept.rating, gone.rating));
        }
        if gone.starred && !kept.starred {
            stars.push(read.reader.clone());
        }
    }
    (ratings, stars)
}

/// Marks carried from a removed copy onto the kept one, so Put back can take them off again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Carried {
    /// The kept copy.
    pub into: String,
    /// Each reader whose rating on the kept copy was raised: the rating it had, and the one set.
    pub ratings: Vec<(Reader, i32, i32)>,
    /// Each reader who has the kept copy starred because they starred the removed one.
    pub stars: Vec<Reader>,
    /// The playlist places moved from the removed copy onto the kept one: playlist and position.
    pub places: Vec<(String, usize)>,
    /// Smart and synced playlists holding the removed copy, by name: nobody can edit their
    /// tracks, so nothing in them changes and nothing needs undoing. Told in the run's notes and
    /// never kept in the trash note.
    pub skipped: Vec<String>,
}

impl Carried {
    fn is_empty(&self) -> bool {
        self.ratings.is_empty() && self.stars.is_empty() && self.places.is_empty()
    }
}

/// Why the copy that keeps its id was picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetReason {
    /// People starred, rated or played it more than the others.
    Marks,
    /// No marks anywhere, and more playlist entries than the others.
    Playlists,
    /// No marks or playlist entries anywhere: the oldest copy, the likeliest holder of marks
    /// nobody here can read.
    Oldest,
    /// Nothing tells the copies apart: the first in the set's own order.
    First,
}

/// The copy that keeps its id, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetPick {
    pub target: String,
    pub reason: TargetReason,
}

/// The copy whose id carries the most: the highest marks score, then the most playlist entries,
/// then the oldest, then the set's own order. None for no copies.
pub fn pick_target(
    copies: &[CopyRef],
    scores: &HashMap<String, i64>,
    entries: &HashMap<String, usize>,
) -> Option<TargetPick> {
    let score = |copy: &CopyRef| scores.get(&copy.id).copied().unwrap_or(0);
    let listed = |copy: &CopyRef| entries.get(&copy.id).copied().unwrap_or(0);
    let mut order: Vec<usize> = (0..copies.len()).collect();
    order.sort_by(|a, b| {
        let (a_copy, b_copy) = (&copies[*a], &copies[*b]);
        score(b_copy)
            .cmp(&score(a_copy))
            .then(listed(b_copy).cmp(&listed(a_copy)))
            .then(match (a_copy.created, b_copy.created) {
                (Some(a), Some(b)) => a.cmp(&b),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
            .then(a.cmp(b))
    });
    let top = &copies[*order.first()?];
    let reason = if score(top) > 0 {
        TargetReason::Marks
    } else if listed(top) > 0 {
        TargetReason::Playlists
    } else if copies.iter().any(|copy| copy.created.is_some())
        && copies.iter().any(|copy| copy.created != top.created)
    {
        TargetReason::Oldest
    } else {
        TargetReason::First
    };
    Some(TargetPick {
        target: top.id.clone(),
        reason,
    })
}

/// How many entries each song has across the playlists people made. Smart playlists are left
/// out: their tracks follow their rules, not anyone's choice.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaylistUses(pub HashMap<String, usize>);

/// Whether two files are the same format by extension. Navidrome's id follows the path, and a
/// changed extension is a changed path.
pub fn same_extension(a: &str, b: &str) -> bool {
    let ext = |path: &str| {
        Path::new(path)
            .extension()
            .map(|ext| ext.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let (a, b) = (ext(a), ext(b));
    !a.is_empty() && eq_ignore_case(&a, &b)
}

/// The plan for a set of copies that keeps people's marks: with `pick`, the best sound moves
/// into the picked copy when both are the same format, and the picked copy is kept as it is when
/// they are not. Without a pick, or when the best-sounding copy is the picked one, the usual
/// plan.
pub fn plan(
    set: &DuplicateSet<Row>,
    fields: &dyn IHealthFields<Row>,
    pick: Option<&TargetPick>,
) -> DuplicateFix<Row> {
    let target = pick.and_then(|pick| set.copies.iter().find(|copy| copy.id == pick.target));
    match (pick, target) {
        (Some(pick), Some(target)) => {
            let same_format = same_extension(&target.path, &set.best().path);
            fixes::duplicate_fix_keeping_marks(set, fields, target, pick.reason, same_format)
        }
        _ => fixes::duplicate_fix(set, fields, None),
    }
}

/// The copy of a set whose id keeps the most people's marks, from marks already read: among
/// every copy, or with `rated_only` among the copies someone starred or rated.
pub fn pick(
    set: &DuplicateSet<Row>,
    marks: &SetMarks,
    uses: &PlaylistUses,
    rated_only: bool,
) -> Option<TargetPick> {
    let copies: Vec<CopyRef> = set
        .copies
        .iter()
        .filter(|copy| !rated_only || marks.keeps(&copy.id))
        .map(|copy| CopyRef {
            id: copy.id.clone(),
            created: copy.added_utc,
        })
        .collect();
    pick_target(&copies, &marks.scores(), &uses.0)
}

/// The plan for a set of copies from every reader's marks, when they were read: with
/// `keep_rated`, the one that keeps every rated copy (None when every copy is rated); without,
/// the one that keeps people's marks, or the copy a person `picked`. With no marks read, the
/// best copy or the picked one.
pub fn plan_with_marks(
    set: &DuplicateSet<Row>,
    fields: &dyn IHealthFields<Row>,
    marks: Option<&SetMarks>,
    uses: &PlaylistUses,
    keep_rated: bool,
    picked: Option<&Row>,
) -> Option<DuplicateFix<Row>> {
    match (marks, keep_rated) {
        (Some(marks), true) => plan_keeping_rated(set, fields, marks, uses, picked),
        (Some(marks), false) => Some(match picked {
            Some(keep) => fixes::duplicate_fix(set, fields, Some(keep)),
            None => plan(set, fields, pick(set, marks, uses, false).as_ref()),
        }),
        (None, _) => Some(fixes::duplicate_fix(set, fields, picked)),
    }
}

/// The plan for a set of copies that keeps every copy someone starred or rated, or None when
/// nothing would go because every copy is starred or rated. Without a rated copy, the plan that
/// keeps people's marks. When the best-sounding copy is rated, it is the copy kept first; when it
/// is not, the best sound moves into the rated copy with the most marks, as the plan that keeps
/// people's marks does. `picked` is the copy a person picked to keep first. Every other rated
/// copy stays as it is, and a copy whose marks could not be read for everyone stays too; when
/// such copies are the only ones kept for that reason, the best sound stays in its own copy.
pub fn plan_keeping_rated(
    set: &DuplicateSet<Row>,
    fields: &dyn IHealthFields<Row>,
    marks: &SetMarks,
    uses: &PlaylistUses,
    picked: Option<&Row>,
) -> Option<DuplicateFix<Row>> {
    let rated = |copy: &Row| marks.keeps(&copy.id);
    let any_rated = set.copies.iter().any(&rated);
    let mut fix = match picked {
        Some(keep) => fixes::duplicate_fix(set, fields, Some(keep)),
        None if !any_rated => plan(set, fields, pick(set, marks, uses, false).as_ref()),
        None if rated(set.best()) => fixes::duplicate_fix(set, fields, None),
        None => plan(set, fields, pick(set, marks, uses, true).as_ref()),
    };
    fixes::keep_as_well(&mut fix, fields, rated);
    (!fix.remove.is_empty() || fix.audio.is_some()).then_some(fix)
}

/// The ARTISTS field Navidrome reads every track artist from.
const ARTISTS: TagField = TagField {
    id3_frame: None,
    id3_description: Some("ARTISTS"),
    vorbis: "ARTISTS",
    mp4: "ARTISTS",
};

const ARTIST_ID_KEYS: [&str; 2] = ["musicbrainz_artistid", "musicbrainz artist id"];

fn view_values(view: &NavidromeView, keys: &[&str]) -> Vec<String> {
    keys.iter()
        .find_map(|key| view.get(*key).filter(|values| !values.is_empty()))
        .cloned()
        .unwrap_or_default()
}

/// Writes `from`'s identity onto `onto`: title, track artists, album, album artists, the
/// MusicBrainz ids, and the track and disc numbers, everything Navidrome files the song by. The
/// audio and every other tag of `onto` stay. `album_artist` is the album artist Navidrome stored
/// for `from`, used only when its file names none.
pub fn carry_identity(
    tags: &dyn TagCommitter,
    from: &Path,
    onto: &Path,
    album_artist: Option<&str>,
) -> Result<(), String> {
    let identity =
        read_kept_identity(from, album_artist).ok_or("the marked copy's tags could not be read")?;
    let mut source = open_tags(from).map_err(|e| tag_edits::why(&e))?;
    let performers = source.performers();
    let view = KeptIdentityTags::navidrome_view(&source);
    let artists = view_values(&view, &ARTISTS_KEYS);
    let artist_ids = view_values(&view, &ARTIST_ID_KEYS);
    let recording = extras::read_recording_id(&mut source);
    stage_onto(
        tags,
        onto,
        &identity,
        &performers,
        &artists,
        &artist_ids,
        recording.as_deref(),
    )
    .map_err(|e| tag_edits::why(&e))
}

/// The kept identity and the source's artists, written onto `onto` in one commit.
fn stage_onto(
    tags: &dyn TagCommitter,
    onto: &Path,
    identity: &KeptIdentity,
    performers: &[String],
    artists: &[String],
    artist_ids: &[String],
    recording: Option<&str>,
) -> Result<(), TagError> {
    tags.commit(onto, &mut |file| {
        KeptIdentityTags::apply_to_file(file, identity);
        file.set_performers(performers);
        extras::set_exact(file, ARTISTS, artists);
        extras::set_exact(file, TagFields::ARTIST_ID, artist_ids);
        if let Some(recording) = recording {
            extras::set_recording_id(file, recording);
        }
        Ok(())
    })
}

enum StageError {
    Gate(GatedFsError),
    Message(String),
}

fn carry_identity_with_pass(
    passes: &PassSet,
    from: &Path,
    onto: &Path,
    album_artist: Option<&str>,
) -> Result<(), StageError> {
    use std::io::{Seek, SeekFrom};

    let mut from_reader = gated_fs::open_read(passes, from).map_err(StageError::Gate)?;
    let identity = read_kept_identity_handle(from, &mut from_reader, album_artist)
        .ok_or_else(|| StageError::Message("the marked copy's tags could not be read".to_string()))?;
    from_reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| StageError::Message(e.to_string()))?;
    let mut source =
        open_tags_handle(from, &mut from_reader).map_err(|e| StageError::Message(tag_edits::why(&e)))?;
    let performers = source.performers();
    let view = KeptIdentityTags::navidrome_view(&source);
    let artists = view_values(&view, &ARTISTS_KEYS);
    let artist_ids = view_values(&view, &ARTIST_ID_KEYS);
    let recording = extras::read_recording_id(&mut source);

    let tags = GatedTagCommitter::new(passes);
    stage_onto(
        &tags,
        onto,
        &identity,
        &performers,
        &artists,
        &artist_ids,
        recording.as_deref(),
    )
    .map_err(|e| StageError::Message(tag_edits::why(&e)))
}

fn file_stamp_with_pass(passes: &PassSet, path: &str) -> Result<FileStamp, GatedFsError> {
    let stat = gated_fs::stat(passes, path)?;
    let modified = stat
        .modified_system_time()
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    Ok(FileStamp::from_time(stat.len(), modified))
}

/// The best audio copied beside the marked copy under a hidden name Navidrome's scanner skips,
/// carrying the marked copy's identity and the tags a person picked. Nothing in the library has
/// changed when this fails, and nothing is left behind.
fn stage_with_pass(
    passes: &PassSet,
    audio: &Path,
    target: &Path,
    album_artist: Option<&str>,
    changes: &IndexMap<String, Option<String>>,
) -> Result<(PathBuf, Made), StageError> {
    let folder = target
        .parent()
        .ok_or_else(|| StageError::Message("the marked copy has no folder".to_string()))?;
    let extension = target
        .extension()
        .map(|ext| ext.to_string_lossy().into_owned())
        .unwrap_or_default();
    let staged = folder.join(format!(
        "{STAGING_PREFIX}{}.{extension}",
        uuid::Uuid::new_v4().simple()
    ));
    let (copied, receipt) =
        with_file_lock(audio, || gated_fs::copy(passes, audio, &staged)).map_err(StageError::Gate)?;
    let finished = (|| {
        let size = gated_fs::stat(passes, audio).map_err(StageError::Gate)?.size;
        if copied != size {
            return Err(StageError::Message(
                "the copy did not match the original's size".to_string(),
            ));
        }
        carry_identity_with_pass(passes, target, &staged, album_artist)?;
        if !changes.is_empty()
            && let Some(error) = tag_edits::write_with_pass(passes, &staged, changes)
                .map_err(StageError::Gate)?
                .error
        {
            return Err(StageError::Message(error));
        }
        Ok(())
    })();
    match finished {
        Ok(()) => Ok((staged, receipt)),
        Err(err) => {
            let _ = gated_fs::undo_create(&receipt);
            Err(err)
        }
    }
}

/// A reader as a trash note writes it.
fn note_reader(reader: &Reader) -> NoteReader {
    match reader {
        Reader::Admin => NoteReader::Admin,
        Reader::Member(name) => NoteReader::Member(name.clone()),
    }
}

/// The reader a trash note names.
fn reader_of(reader: &NoteReader) -> Reader {
    match reader {
        NoteReader::Admin => Reader::Admin,
        NoteReader::Member(name) => Reader::Member(name.clone()),
    }
}

/// Every reader's marks on a copy, as a trash note keeps them.
fn note_marks(marks: &[ReaderMarks]) -> Vec<NoteReaderMarks> {
    marks
        .iter()
        .map(|read| NoteReaderMarks {
            reader: note_reader(&read.reader),
            marks: read.marks.map(NoteMarks::from),
        })
        .collect()
}

/// Every reader's marks on a copy, from a trash note.
fn marks_of_note(marks: &[NoteReaderMarks]) -> Vec<ReaderMarks> {
    marks
        .iter()
        .map(|read| ReaderMarks {
            reader: reader_of(&read.reader),
            marks: read.marks.map(SongMarks::from),
        })
        .collect()
}

impl Carried {
    /// The carry as a trash note keeps it: `done` once it ran, `owner` the keep-marks that wrote it.
    fn to_note(&self, done: bool, owner: &str) -> KeptCarry {
        KeptCarry {
            into: self.into.clone(),
            ratings: self
                .ratings
                .iter()
                .map(|(reader, before, set)| NoteRating {
                    reader: note_reader(reader),
                    before: *before,
                    set: *set,
                })
                .collect(),
            stars: self.stars.iter().map(note_reader).collect(),
            places: self
                .places
                .iter()
                .map(|(playlist_id, position)| NotePlace {
                    playlist_id: playlist_id.clone(),
                    position: *position,
                })
                .collect(),
            done,
            owner: owner.to_string(),
        }
    }

    /// The carry a trash note keeps.
    fn from_note(note: &KeptCarry) -> Self {
        Carried {
            into: note.into.clone(),
            ratings: note
                .ratings
                .iter()
                .map(|rating| (reader_of(&rating.reader), rating.before, rating.set))
                .collect(),
            stars: note.stars.iter().map(reader_of).collect(),
            places: note
                .places
                .iter()
                .map(|place| (place.playlist_id.clone(), place.position))
                .collect(),
            skipped: Vec::new(),
        }
    }
}

/// The marked copy as its move's note names it, for the journal's Navidrome check.
fn resolved_of(record: &KeptMove) -> ResolvedSongFile {
    ResolvedSongFile {
        navidrome_id: record.target_id.clone(),
        absolute_path: record.target_path.clone(),
        size_bytes: i64::try_from(record.size).unwrap_or(i64::MAX),
        title: record.title.clone(),
        artist: record.artist.clone(),
        album: record.album.clone(),
        suffix: Path::new(&record.target_path)
            .extension()
            .map(|ext| ext.to_string_lossy().into_owned())
            .unwrap_or_default(),
        duration_seconds: None,
        source: PathSource::None,
        album_artist: None,
        raw_path: None,
        library_id: None,
    }
}

/// Where the notes of moves and of copies put back with work left are: a cache of the trash,
/// filled by a walk and kept current by the steps that write and delete notes. Every step reads
/// its note from the disk, so a stale entry costs a lookup, never a wrong undo.
#[derive(Default)]
struct NoteCache {
    /// Each move's key (the best-sounding copy's trash path) and the marked copy's trash path,
    /// newest first, by the marked copy's id.
    moves: HashMap<String, Vec<CachedMove>>,
    /// The old trash path of each copy put back whose restored note still has work.
    restored: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedMove {
    key: String,
    target_trash: String,
}

impl NoteCache {
    fn learn_move(&mut self, target_id: &str, key: &str, target_trash: &str) {
        let moves = self.moves.entry(target_id.to_string()).or_default();
        moves.retain(|known| known.key != key);
        moves.insert(
            0,
            CachedMove {
                key: key.to_string(),
                target_trash: target_trash.to_string(),
            },
        );
    }

    fn learn(&mut self, walk: &KeptWalk) {
        // Oldest first, so the newest move of a song ends up first.
        let mut found: Vec<(&str, &KeptMove, DateTime<Utc>)> = walk
            .notes
            .iter()
            .filter_map(|found| {
                found
                    .note
                    .kept_move
                    .as_ref()
                    .map(|record| (found.trash_path.as_str(), record, found.note.at_utc))
            })
            .collect();
        found.sort_by_key(|(_, _, at)| *at);
        for (key, record, _) in found {
            self.learn_move(&record.target_id, key, &record.target_trash);
        }
        for restored in &walk.restored {
            self.restored.insert(restored.trash_path.clone());
        }
    }

    fn forget(&mut self, key: &str) {
        for moves in self.moves.values_mut() {
            moves.retain(|known| known.key != key);
        }
        self.moves.retain(|_, moves| !moves.is_empty());
        self.restored.remove(key);
    }

    fn naming_trash(&self, target_trash: &str) -> Option<String> {
        self.moves
            .values()
            .flatten()
            .find(|known| known.target_trash == target_trash)
            .map(|known| known.key.clone())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.moves.values().map(Vec::len).sum::<usize>() + self.restored.len()
    }
}

/// Keep-marks' claim on one key while a step works on it, let go when dropped: one step at a
/// time per move, removal or restored copy.
struct WorkClaim {
    key: String,
    working: Arc<Mutex<HashSet<String>>>,
}

impl Drop for WorkClaim {
    fn drop(&mut self) {
        self.working.lock().remove(&self.key);
    }
}

/// Clears its flag when dropped, however the work it marks ends.
struct Running(Arc<AtomicBool>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// How a finish of one move ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Finished {
    /// Nothing to do: finished already, another's step holds it, or its note is gone.
    Skipped,
    /// Navidrome kept the move, and what goes with the kept copy moved over.
    Done,
    /// Navidrome did not keep it, so it was put back (or could not be), with why.
    PutBack(String),
    /// Navidrome did not answer: the move waits for the hourly retry.
    Unanswered,
    /// The undo of what moves over could not be saved: nothing moved, the next start tries again.
    Unplanned,
}

/// How an undo of a move that stopped before its commit point ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Undone {
    Done,
    Busy,
    Left(String),
}

/// What is at the marked copy's place now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Nothing,
    MovedIn,
    Other,
}

/// The notes a start or the hourly retry has work for.
#[derive(Debug, Default)]
struct Leftovers {
    finishes: Vec<String>,
    uncommitted: Vec<String>,
    carries: Vec<String>,
    restored: Vec<String>,
}

/// Where a test stops a step as a server stopped there would.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StopAt {
    /// The best sound is in place and stamped; its note's post-stamp is not written.
    BeforePostStamp,
    /// The marked copy's note holds the post-stamp; the best-sounding copy is still in place.
    AfterStamp,
    /// Both notes are written; the journal rows are still Pending.
    AfterCommit,
    /// A finish wrote its plan and moved nothing.
    AfterFinishPlan,
    /// A carry set its first planned rating.
    AfterFirstPlannedRating,
    /// The backfill wrote a move's record and not yet its marked copy's note.
    BetweenBackfillWrites,
}

/// Where a test holds a step until it lets it go on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HoldAt {
    /// The start pass took the time its walk began.
    StartWalk,
    /// The undo of a move that stopped part way, before its claims.
    Uncommitted,
    /// A hand back read its restored note, before it takes anything off.
    HandBack,
    /// A carry wrote its plan, before it moves anything.
    CarryPlanned,
}

/// At most this many moves are checked with Navidrome at once.
const MAX_CONFIRMS: usize = 8;
const NO_MOVE: &str = "There is no move of this song to put back.";
pub const PUT_BOTH_BACK: &str = "Put both copies back as they were.";
const OTHER_GONE: &str = "Its other copy is no longer in the trash, so it cannot be put back.";
const OLD_GONE: &str = "Its old copy is no longer in the trash, so it cannot be put back.";
const NOT_KEPT: &str =
    "Navidrome did not show the moved song as the same song, so both copies were put back.";
const NOT_KEPT_CHANGED: &str = "Navidrome did not show the moved song as the same song, but the file has changed since, so both copies were left as they are.";
pub const STOPPED_PART_WAY: &str =
    "Octo stopped part way through moving the sound, so both copies were put back as they were.";

fn could_not_read(path: &str, why: &str) -> String {
    format!("Could not read {path} ({why}), so nothing was put back.")
}

/// A move's two journal entries, as the backfill pairs them: the marked copy's and the
/// best-sounding copy's.
type RowPair<'a> = (Option<&'a LibraryActionEntry>, Option<&'a LibraryActionEntry>);

/// How the playlist entries of one song moved onto another.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Rewrite {
    /// Each place moved: the playlist and the entry's position, unchanged.
    pub moved: Vec<(String, usize)>,
    /// Smart and synced playlists holding the song, whose tracks Navidrome does not let anyone
    /// edit, by name.
    pub skipped: Vec<String>,
    /// Playlists where moving an entry failed part way, by name.
    pub failed: Vec<String>,
}

pub const FORMAT_DIFFERS: &str = "The best-sounding copy is a different format, so moving it would change the song's path and lose its marks. Nothing changed.";
pub const CHANGED_SINCE: &str = "The file has changed since, so it was left as it is.";
pub const CHECKING: &str = "Checking that Navidrome kept the moved songs";
/// A step that removes only an unrated copy found it starred or rated now.
pub const RATED_SINCE: &str = "Kept: someone starred or rated this copy since the preview.";
/// A step that removes only an unrated copy could not read everyone's marks on it.
pub const MARKS_UNREAD: &str = "Kept: Octo could not read everyone's stars and ratings on this copy.";

/// The step parameter that has a remove or a move go only while nobody starred or rated the copy
/// that goes.
pub const UNRATED_ONLY: &str = "unratedOnly";
/// The step parameter that names the copy a removed copy's marks move to.
pub const INTO: &str = "into";

/// Whether a step's parameter is set.
pub fn flag(value: Option<&str>) -> bool {
    matches!(value, Some("true" | "1" | "True"))
}

/// Why a step that removes only an unrated copy leaves this one, or None when it may go.
pub fn kept_because(marks: &[ReaderMarks]) -> Option<&'static str> {
    if marks
        .iter()
        .filter_map(|read| read.marks.as_ref())
        .any(starred_or_rated)
    {
        Some(RATED_SINCE)
    } else if marks.iter().any(|read| read.marks.is_none()) {
        Some(MARKS_UNREAD)
    } else {
        None
    }
}

/// Fixing duplicates by keeping the best sound in the copy people marked, and carrying the marks
/// of every copy that goes onto the one that stays.
pub struct KeepMarks {
    api: Arc<dyn LibraryApi>,
    resolver: Arc<dyn LibraryApi>,
    quarantine: Arc<LibraryActionQuarantine>,
    journal: Arc<LibraryActionJournal>,
    library: Arc<dyn ILocalLibraryService>,
    executor: Arc<LibraryActionExecutor>,
    settings: Arc<SettingsStore>,
    members: Mutex<Option<Arc<dyn MemberMarks>>>,
    write_gate: Option<LibraryWriteGate>,
    /// Who writes this keep-marks' notes: made new each time one is built, so after a restart
    /// every note is another's, and the start pass and the hourly retry act only on those.
    owner: String,
    /// Where the notes are.
    cache: Mutex<NoteCache>,
    /// The keys steps are working on now.
    working: Arc<Mutex<HashSet<String>>>,
    /// A run is going: its hand backs are waited for at its end, and its notes are kept.
    run_open: AtomicBool,
    /// The hand backs started since the run began.
    hand_backs: Mutex<Vec<JoinHandle<()>>>,
    /// The start pass is running, so the hourly retry starts none.
    starting: Arc<AtomicBool>,
    /// An hourly retry is running, so no second one starts.
    retrying: Arc<AtomicBool>,
    /// Every song's playlist entries, read once a run.
    uses: Mutex<Option<PlaylistUses>>,
    /// Things worth saying at the end of the run.
    notes: Mutex<Vec<String>>,
    /// The held playlists, once they are built: every playlist swap runs under the playlist's
    /// lock, and a held playlist is swapped through them.
    held: Mutex<Option<Arc<HeldPlaylists>>>,
    /// Told of each marked copy a better sound moved into.
    edit_written: OnceLock<Arc<EditWritten>>,
    /// Detaches pooled Family symlinks before staging/moving sound.
    pool: OnceLock<Arc<crate::services::family::FamilyPool>>,
    /// The time each moved-in file is given (the system clock unless a test names another).
    stamper: Mutex<Stamper>,
    #[cfg(test)]
    seams: KeepSeams,
}

/// Test stops and holds, and a count of the hourly retries started.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct KeepSeams {
    stops: Mutex<HashSet<StopAt>>,
    holds: Mutex<HashMap<HoldAt, HoldPair>>,
    retries: std::sync::atomic::AtomicUsize,
}

/// The held side of a [`Held`]: it says it got there, then waits to be let go.
#[cfg(test)]
#[allow(
    clippy::disallowed_types,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]
type HoldPair = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

/// A step a test holds: `reached` hears it get there, `release` lets it go on.
#[cfg(test)]
#[allow(
    clippy::disallowed_types,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]
pub(crate) struct Held {
    pub reached: tokio::sync::oneshot::Receiver<()>,
    pub release: tokio::sync::oneshot::Sender<()>,
}

/// What [`KeepMarks`] is built from.
pub struct KeepMarksParts {
    pub api: Arc<dyn LibraryApi>,
    pub resolver: Arc<dyn LibraryApi>,
    pub quarantine: Arc<LibraryActionQuarantine>,
    pub journal: Arc<LibraryActionJournal>,
    pub library: Arc<dyn ILocalLibraryService>,
    pub executor: Arc<LibraryActionExecutor>,
    pub settings: Arc<SettingsStore>,
    pub members: Option<Arc<dyn MemberMarks>>,
    /// The music folder's one-writer gate: each move takes a share, so it waits while a job
    /// rewrites the folder.
    pub write_gate: Option<LibraryWriteGate>,
}

impl KeepMarks {
    pub fn new(parts: KeepMarksParts) -> Self {
        KeepMarks {
            api: parts.api,
            resolver: parts.resolver,
            quarantine: parts.quarantine,
            journal: parts.journal,
            library: parts.library,
            executor: parts.executor,
            settings: parts.settings,
            members: Mutex::new(parts.members),
            write_gate: parts.write_gate,
            owner: uuid::Uuid::new_v4().to_string(),
            cache: Mutex::new(NoteCache::default()),
            working: Arc::default(),
            run_open: AtomicBool::new(false),
            hand_backs: Mutex::new(Vec::new()),
            starting: Arc::default(),
            retrying: Arc::default(),
            uses: Mutex::new(None),
            notes: Mutex::new(Vec::new()),
            held: Mutex::new(None),
            edit_written: OnceLock::new(),
            pool: OnceLock::new(),
            stamper: Mutex::new(Stamper::default()),
            #[cfg(test)]
            seams: KeepSeams::default(),
        }
    }

    /// Keep-marks as every way out of the trash reaches it: a restore of either copy of a move
    /// is a Put back, and a copy whose removal carried its marks hands them back.
    pub fn kept_undo(self: &Arc<Self>) -> Arc<dyn KeptUndo> {
        Arc::new(KeptUndoOf(Arc::clone(self)))
    }

    /// Stamps the files moved in with `stamper` from now on (tests).
    pub fn use_stamper(&self, stamper: Stamper) {
        *self.stamper.lock() = stamper;
    }

    fn stamper(&self) -> Stamper {
        self.stamper.lock().clone()
    }

    /// Notes every marked copy a better sound moved into in `written`. Once only.
    pub fn use_edit_written(&self, written: Arc<EditWritten>) {
        let _ = self.edit_written.set(written);
    }

    /// Connects the Family pool so pooled symlinks are detached before `move_sound` stages or
    /// replaces them. Once only.
    pub fn use_family_pool(&self, pool: Arc<crate::services::family::FamilyPool>) {
        let _ = self.pool.set(pool);
    }

    async fn detach_if_pooled_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        path: &str,
    ) -> Result<(), Exit> {
        let Some(pool) = self.pool.get() else {
            return Ok(());
        };
        let pooled = {
            let child = passes.for_child();
            let lookup = Arc::clone(pool);
            let at = path.to_string();
            gated_fs::run_blocking(move || lookup.pooled_owner_of_with_pass(&child, &at))
                .await
                .map_err(Exit::from)?
        };
        if let Some((owner, pool_path)) = pooled {
            pool.detach_for_edit_in_part(locks, passes, &pool_path, &owner)
                .await?;
        }
        Ok(())
    }

    fn gate_targets(&self) -> TargetSet {
        let gate = self.gate_parts().gate;
        let pooled_root = self
            .allowed_roots()
            .iter()
            .any(|root| gate.root_of(root) == Some(Target::Pool));
        if pooled_root || self.settings.current().family.enabled {
            TargetSet::both()
        } else {
            TargetSet::music_root()
        }
    }

    fn members_root_now(&self, music: &str) -> Option<String> {
        let members = match self.pool.get() {
            Some(pool) => pool.members_root(),
            None if self.settings.current().family.enabled => {
                crate::services::family::members_place::resolve_in(&self.settings.current(), music)
            }
            None => return None,
        };
        (!members.trim().is_empty()).then_some(members)
    }

    /// The allowed root (`music_root` or external `members_root`) that strictly contains `path`.
    fn root_for(&self, path: &str) -> Option<String> {
        let full = get_full_path(path);
        let music = self.resolver.music_root();
        if is_inside(&full, &music) {
            return Some(music);
        }
        self.members_root_now(&music)
            .filter(|members| is_inside(&full, members))
    }

    /// Every distinct root allowed to hold songs: the music root, plus the Family members root
    /// when personal libraries exist and live outside the music root.
    fn allowed_roots(&self) -> Vec<String> {
        let music = self.resolver.music_root();
        let mut roots = vec![music.clone()];
        if let Some(members) = self.members_root_now(&music)
            && !is_inside(&get_full_path(&members), &music)
            && get_full_path(&members) != get_full_path(&music)
        {
            roots.push(members);
        }
        roots
    }

    /// Swaps playlist entries under the held playlists' locks from now on.
    pub fn use_held(&self, held: Arc<HeldPlaylists>) {
        *self.held.lock() = Some(held);
    }

    fn held(&self) -> Option<Arc<HeldPlaylists>> {
        self.held.lock().clone()
    }

    /// Reads and writes Family members' marks through `members` from now on.
    pub fn use_members(&self, members: Arc<dyn MemberMarks>) {
        *self.members.lock() = Some(members);
    }

    fn members(&self) -> Option<Arc<dyn MemberMarks>> {
        self.members.lock().clone()
    }

    /// A new run: playlists are read again, and nothing from the last run is left to say.
    pub fn begin_run(&self) {
        *self.uses.lock() = None;
        self.notes.lock().clear();
        self.hand_backs.lock().clear();
        self.run_open.store(true, Ordering::SeqCst);
    }

    /// Something worth saying in the run's summary, while a run is going.
    fn note(&self, line: String) {
        if self.run_open.load(Ordering::SeqCst) {
            self.notes.lock().push(line);
        }
    }

    /// What is worth saying about the run, taken.
    pub fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut *self.notes.lock())
    }

    // ---- which copy keeps its id ----------------------------------------------------------

    /// Every song's entries across the playlists people made, or `None` when Navidrome could not
    /// list them.
    pub async fn playlist_uses(&self) -> Option<PlaylistUses> {
        let playlists = self.api.list_playlist_kinds().await?;
        let mut uses: HashMap<String, usize> = HashMap::new();
        for playlist in playlists.iter().filter(|playlist| !playlist.smart) {
            let Ok(Some(tracks)) = self.api.read_all_tracks(&playlist.id).await else {
                continue;
            };
            for track in tracks {
                *uses.entry(track.media_file_id).or_default() += 1;
            }
        }
        Some(PlaylistUses(uses))
    }

    /// Every reader's marks on one song: the admin's own, then each member's.
    pub async fn marks(&self, song_id: &str) -> Vec<ReaderMarks> {
        let members = self.members();
        let (admin, members) = futures::join!(self.api.song_marks(song_id), async {
            match &members {
                Some(members) => members.marks_of(song_id).await,
                None => Vec::new(),
            }
        });
        std::iter::once(ReaderMarks {
            reader: Reader::Admin,
            marks: admin,
        })
        .chain(members.into_iter().map(|(name, marks)| ReaderMarks {
            reader: Reader::Member(name),
            marks,
        }))
        .collect()
    }

    /// Every reader's marks on one copy, summed: the admin's own, then each member's.
    pub async fn score(&self, song_id: &str) -> i64 {
        self.marks(song_id)
            .await
            .iter()
            .filter_map(|read| read.marks.as_ref())
            .map(marks_score)
            .sum()
    }

    /// Every reader's marks on each copy of a set, read side by side.
    pub async fn read_set(&self, set: &DuplicateSet<Row>) -> SetMarks {
        let read = join_all(set.copies.iter().map(|copy| self.marks(&copy.id))).await;
        SetMarks(set.copies.iter().map(|copy| copy.id.clone()).zip(read).collect())
    }

    /// The copy of `copies` whose id keeps the most people's marks.
    pub async fn marked_target(&self, copies: &[CopyRef], uses: &PlaylistUses) -> Option<TargetPick> {
        let scores: Vec<i64> = join_all(copies.iter().map(|copy| self.score(&copy.id))).await;
        let scores: HashMap<String, i64> = copies
            .iter()
            .zip(scores)
            .map(|(copy, score)| (copy.id.clone(), score))
            .collect();
        pick_target(copies, &scores, &uses.0)
    }

    /// The copy of a set of duplicates whose id keeps the most people's marks.
    pub async fn pick_for(&self, set: &DuplicateSet<Row>, uses: &PlaylistUses) -> Option<TargetPick> {
        pick(set, &self.read_set(set).await, uses, false)
    }

    /// Takes off the rating whoever `credential` signs in as gave `song_id`.
    pub async fn clear_rating_as(
        &self,
        credential: &octo_subsonic::SubsonicCredential,
        song_id: &str,
    ) -> bool {
        self.api.set_rating_as(credential, song_id, 0).await
    }

    // ---- carrying marks over --------------------------------------------------------------

    async fn set_rating(&self, reader: &Reader, song_id: &str, rating: i32) -> bool {
        match reader {
            Reader::Admin => self.api.set_admin_rating(song_id, rating).await,
            Reader::Member(name) => match self.members() {
                Some(members) => members.set_rating(name, song_id, rating).await,
                None => false,
            },
        }
    }

    async fn set_starred(&self, reader: &Reader, song_id: &str, starred: bool) -> bool {
        match reader {
            Reader::Admin => self.api.set_admin_starred(song_id, starred).await,
            Reader::Member(name) => match self.members() {
                Some(members) => members.set_starred(name, song_id, starred).await,
                None => false,
            },
        }
    }

    /// Whether `song_id` has an entry in a playlist people made, from one read of the playlists
    /// a run. True when the playlists could not be read, so the rewrite looks for itself.
    async fn listed(&self, song_id: &str) -> bool {
        let known = self.uses.lock().clone();
        let uses = match known {
            Some(uses) => uses,
            None => match self.playlist_uses().await {
                Some(uses) => {
                    *self.uses.lock() = Some(uses.clone());
                    uses
                }
                None => return true,
            },
        };
        uses.0.get(song_id).copied().unwrap_or(0) > 0
    }

    /// The playlist places a rewrite of `song_id` moves: its entries in every playlist people
    /// can edit, read the way [`Self::rewrite`] reads them; and, by name, the smart and synced
    /// playlists that hold it, which nobody can edit. Both empty when the playlists could not be
    /// listed.
    async fn places_of(&self, song_id: &str) -> (Vec<(String, usize)>, Vec<String>) {
        let Some(playlists) = self.api.list_playlist_kinds().await else {
            return (Vec::new(), Vec::new());
        };
        let mut places = Vec::new();
        let mut skipped = Vec::new();
        for playlist in &playlists {
            let Ok(Some(tracks)) = self.api.read_all_tracks(&playlist.id).await else {
                continue;
            };
            let holding = tracks.iter().filter(|track| track.media_file_id == song_id);
            if !playlist.editable() {
                if holding.count() > 0 {
                    skipped.push(playlist.name.clone());
                }
                continue;
            }
            places.extend(
                holding
                    .filter_map(|track| track.position.trim().parse::<usize>().ok())
                    .map(|position| (playlist.id.clone(), position)),
            );
        }
        (places, skipped)
    }

    /// What carrying `from` onto `into` would change, before anything changes: for each reader
    /// the higher rating and a star when either copy had one, given every reader's marks on
    /// `from` read before it went, and each of `from`'s playlist places.
    async fn plan_carry(&self, from_marks: &[ReaderMarks], from: &str, into: &str) -> Carried {
        let mut plan = Carried {
            into: into.to_string(),
            ..Carried::default()
        };
        let worth = from_marks
            .iter()
            .filter_map(|read| read.marks.as_ref())
            .any(starred_or_rated);
        if worth {
            let into_marks = self.marks(into).await;
            let (ratings, stars) = carry_plan(from_marks, &into_marks);
            plan.ratings = ratings;
            plan.stars = stars;
        }
        if self.listed(from).await {
            (plan.places, plan.skipped) = self.places_of(from).await;
        }
        plan
    }

    /// Tells the run which smart and synced playlists keep `title` as it is.
    fn note_skipped(&self, title: &str, skipped: &[String]) {
        let left = Rewrite {
            skipped: skipped.to_vec(),
            ..Rewrite::default()
        };
        for line in rewrite_notes(title, &left) {
            self.note(line);
        }
    }

    /// Makes a carry its note already holds: the planned ratings and stars set on the kept copy
    /// and only the planned playlist places moved. `what` names the copy that went in the run's
    /// notes, `title` the song. Answers what Navidrome took, or None when a test stopped it.
    async fn apply_carry(&self, plan: &Carried, from: &str, what: &str, title: &str) -> Option<Carried> {
        let mut done = Carried {
            into: plan.into.clone(),
            ..Carried::default()
        };
        let mut failed = 0;
        for (reader, before, set) in &plan.ratings {
            if self.set_rating(reader, &plan.into, *set).await {
                done.ratings.push((reader.clone(), *before, *set));
            } else {
                failed += 1;
            }
            if self.stopped(StopAt::AfterFirstPlannedRating) {
                return None;
            }
        }
        for reader in &plan.stars {
            if self.set_starred(reader, &plan.into, true).await {
                done.stars.push(reader.clone());
            } else {
                failed += 1;
            }
        }
        if failed > 0 {
            self.note(format!(
                "Some stars or ratings of {what} could not be moved to the copy that stays."
            ));
        }
        if !plan.places.is_empty() {
            let rewrite = self.rewrite(from, &plan.into, Some(&plan.places)).await;
            for line in rewrite_notes(title, &rewrite) {
                self.note(line);
            }
            done.places = rewrite.moved;
        }
        self.note_skipped(title, &plan.skipped);
        if !done.is_empty() {
            info!(
                "Carried {} rating(s), {} star(s) and {} playlist place(s) from {from} onto {}",
                done.ratings.len(),
                done.stars.len(),
                done.places.len(),
                plan.into
            );
        }
        Some(done)
    }

    /// After `from` was removed as a copy of `into` and went to the trash at `trash_path`: every
    /// reader's star and rating on `from` goes onto `into` (the higher rating, a star when either
    /// had one) and each of `from`'s playlist places becomes `into`'s, in the same place. Plays
    /// stay with `from`: Navidrome adds plays only one at a time, as listens it also passes on to
    /// Last.fm or ListenBrainz, and never takes one away. The plan goes into the removed copy's
    /// trash note before anything moves, so any way of putting `from` back takes it all off
    /// again, after a restart too; with no note to write it in, nothing is carried.
    pub async fn carry(
        &self,
        from: &str,
        title: &str,
        into: &str,
        from_marks: &[ReaderMarks],
        trash_path: Option<&str>,
        policy: &LibraryActionPolicy,
    ) {
        if policy.rehearse() {
            return;
        }
        let plan = self.plan_carry(from_marks, from, into).await;
        if plan.is_empty() {
            self.note_skipped(title, &plan.skipped);
            return;
        }
        let unsaved = |why: &str| {
            self.note(format!(
                "Stars, ratings and playlist places of {title} were not moved: Octo could not save their undo ({why})."
            ));
        };
        let Some(trash) = trash_path else {
            unsaved("the removed copy has no place in the trash");
            return;
        };
        let Some(_claim) = self.try_claim(trash) else {
            unsaved("another step is putting the removed copy back");
            return;
        };
        let planned = plan.to_note(false, &self.owner);
        if let Err(why) = self.update(trash, |note| note.kept_carry = Some(planned)) {
            unsaved(&why);
            return;
        }
        self.hold(HoldAt::CarryPlanned).await;
        let Some(done) = self.apply_carry(&plan, from, title, title).await else {
            return;
        };
        let done = done.to_note(true, &self.owner);
        if let Err(why) = self.update(trash, |note| note.kept_carry = Some(done)) {
            warn!("What the removal of {title} carried could not be marked done in its note: {why}");
        }
    }

    /// Takes off the kept copy what a carry put on it: each rating raised goes back to what it
    /// was and each star added comes off, only while the kept copy still says what the carry
    /// set, so a mark someone gave since stays. Answers how many could not be taken off.
    async fn take_off(&self, carried: &Carried) -> usize {
        if carried.ratings.is_empty() && carried.stars.is_empty() {
            return 0;
        }
        let now = self.marks(&carried.into).await;
        let current = |reader: &Reader| {
            now.iter()
                .find(|read| &read.reader == reader)
                .and_then(|read| read.marks)
        };
        let mut failed = 0;
        for (reader, before, set) in &carried.ratings {
            match current(reader) {
                Some(marks) if marks.rating == *set => {
                    if !self.set_rating(reader, &carried.into, *before).await {
                        failed += 1;
                    }
                }
                Some(_) => {}
                None => failed += 1,
            }
        }
        for reader in &carried.stars {
            match current(reader) {
                Some(marks) if marks.starred => {
                    if !self.set_starred(reader, &carried.into, false).await {
                        failed += 1;
                    }
                }
                Some(_) => {}
                None => failed += 1,
            }
        }
        failed
    }

    // ---- the move -------------------------------------------------------------------------

    /// Gate parts shared with the write gate when configured, else the executor's gate parts.
    fn gate_parts(&self) -> GateParts {
        self.write_gate
            .as_ref()
            .and_then(LibraryWriteGate::gate_parts)
            .unwrap_or_else(|| self.executor.gate_parts())
    }

    fn entry(
        key: &str,
        action: LibraryAction,
        file: &ResolvedSongFile,
        user: &str,
        copy: bool,
        stamp: JournalStamp,
    ) -> LibraryActionEntry {
        LibraryActionEntry {
            key: key.to_string(),
            action,
            navidrome_id: file.navidrome_id.clone(),
            username: user.to_string(),
            title: file.title.clone(),
            artist: file.artist.clone(),
            album: file.album.clone(),
            source_path: Some(file.absolute_path.clone()),
            quarantine_path: None,
            resolution: Some(file.source),
            state: StoredActionState::Pending,
            detail: None,
            dry_run: stamp.rehearsed,
            via: stamp.via,
            at_utc: Utc::now(),
            history_kept: None,
            revealed_path: None,
            copy,
            download_allowed: false,
            denied_source: None,
            ..Default::default()
        }
    }

    /// Moves `audio_id`'s audio onto `target_id`'s path, under `target_id`'s identity tags and
    /// `tags` besides, and moves `audio_id`'s own file to the trash as a removed copy. The marked
    /// copy waits in the trash until Navidrome shows the moved song as the same one
    /// ([`Self::finish_run`]).
    pub async fn move_sound(
        &self,
        target_id: &str,
        audio_id: &str,
        user: &str,
        tags: &IndexMap<String, String>,
        policy: &LibraryActionPolicy,
    ) -> FixAnswer {
        if !policy.on() {
            return FixAnswer::new("skipped", Some("Library actions are off."));
        }
        if !policy.action_on(LibraryAction::Delete) {
            return FixAnswer::new(
                "skipped",
                Some("Removing songs is off: turn on the Delete action under Library actions."),
            );
        }
        if target_id == audio_id {
            return FixAnswer::new("skipped", Some("The best sound is already in that copy."));
        }
        let audio_marks = self.marks(audio_id).await;
        if flag(tags.get(UNRATED_ONLY).map(String::as_str))
            && let Some(why) = kept_because(&audio_marks)
        {
            return FixAnswer::new("skipped", Some(why));
        }
        let (target, audio) = (
            self.resolver.resolve(target_id).await,
            self.resolver.resolve(audio_id).await,
        );
        let (Some(target), Some(audio)) = (target, audio) else {
            return FixAnswer::new(
                "unresolved",
                Some("Could not work out which files these are, so nothing was touched."),
            );
        };
        if !same_extension(&target.absolute_path, &audio.absolute_path) {
            return FixAnswer::new("failed", Some(FORMAT_DIFFERS));
        }
        if policy.rehearse() {
            let Some(_claim) = self
                .executor
                .claim_songs(&[&target.absolute_path, &audio.absolute_path])
            else {
                return FixAnswer::new("skipped", Some(LibraryActionExecutor::BUSY_TEXT));
            };
            return FixAnswer::new(
                "rehearsed",
                Some(&format!(
                    "Rehearsal: would move the sound of {} into {}",
                    audio.absolute_path, target.absolute_path
                )),
            );
        }
        let Some(root) = self
            .root_for(&target.absolute_path)
            .filter(|r| self.root_for(&audio.absolute_path).as_deref() == Some(r.as_str()))
        else {
            return FixAnswer::new(
                "failed",
                Some("Both copies must be inside the same library folder."),
            );
        };
        let changes: IndexMap<String, Option<String>> = tags
            .iter()
            .filter_map(|(key, value)| {
                song_tag_fields::canonical(key).map(|tag| (tag.to_string(), Some(value.clone())))
            })
            .collect();

        let gate = self.gate_parts().gate;
        let gate_inner = Arc::clone(&gate);
        let targets = self.gate_targets();
        let mut state = (
            self,
            target_id,
            audio_id,
            user,
            target,
            audio,
            audio_marks,
            changes,
            root,
            JournalStamp::happened(policy),
        );
        let outcome = gate
            .run_root(|mut unlocked| async move {
                self.library.await_loaded(&mut unlocked).await;
                gate_inner.outer_loop(
                    &mut unlocked,
                    targets,
                    &GateCancel::none(),
                    &mut state,
                    |locks, passes, state| {
                        Box::pin(async move {
                            let (
                                this,
                                target_id,
                                audio_id,
                                user,
                                target,
                                audio,
                                audio_marks,
                                changes,
                                root,
                                run_stamp,
                            ) = state;
                            let Some(_claim) = this
                                .executor
                                .claim_songs(&[&target.absolute_path, &audio.absolute_path])
                            else {
                                return Ok(FixAnswer::new(
                                    "skipped",
                                    Some(LibraryActionExecutor::BUSY_TEXT),
                                ));
                            };
                            // Strict lock order: claim_songs -> pool.detach_for_edit -> write_share -> spawn_blocking.
                            this.detach_if_pooled_in_part(locks, passes, &target.absolute_path)
                                .await?;
                            this.detach_if_pooled_in_part(locks, passes, &audio.absolute_path)
                                .await?;
                            let _share = if this.write_gate.is_some() {
                                Some(locks.write_share_owned().await)
                            } else {
                                None
                            };
                            let staged = {
                                let child_passes = passes.for_child();
                                let (audio_path, target_path) = (
                                    PathBuf::from(&audio.absolute_path),
                                    PathBuf::from(&target.absolute_path),
                                );
                                let album_artist = target.album_artist.clone();
                                let changes = changes.clone();
                                gated_fs::run_blocking(move || {
                                    match stage_with_pass(
                                        &child_passes,
                                        &audio_path,
                                        &target_path,
                                        album_artist.as_deref(),
                                        &changes,
                                    ) {
                                        Ok(pair) => Ok(Ok(pair)),
                                        Err(StageError::Gate(err)) => Err(err),
                                        Err(StageError::Message(why)) => Ok(Err(why)),
                                    }
                                })
                                .await
                                .map_err(Exit::from)?
                            };
                            let (staged, staged_receipt) = match staged {
                                Ok(pair) => pair,
                                Err(why) => {
                                    return Ok(FixAnswer::new(
                                        "failed",
                                        Some(&format!("Nothing changed: {why}.")),
                                    ));
                                }
                            };

                            let root = root.clone();
                            let stamp = format!("{KEEP_MARKS_MARK}{}", dotnet_ticks(Utc::now()));
                            let target_key = LibraryActionJournal::make_key(
                                LibraryAction::BetterQuality,
                                target_id,
                                &stamp,
                            );
                            this.journal.record(Self::entry(
                                &target_key,
                                LibraryAction::BetterQuality,
                                target,
                                user,
                                false,
                                *run_stamp,
                            ));
                            let failed = |why: &str| {
                                let _ = gated_fs::undo_create(&staged_receipt);
                                this.journal.complete(
                                    &target_key,
                                    StoredActionState::Failed,
                                    Some(why),
                                    None,
                                    None,
                                    None,
                                );
                                this.journal.flush();
                                FixAnswer::new("failed", Some(why))
                            };
                            if !this.journal.flush() {
                                return Ok(failed(
                                    "Could not write the action journal, so the files were not touched.",
                                ));
                            }
                            let (replaced_time, staged_stamp) = {
                                let child = passes.for_child();
                                let target_path = PathBuf::from(&target.absolute_path);
                                let staged_str = staged.to_string_lossy().into_owned();
                                gated_fs::run_blocking(move || {
                                    let replaced_time = time_of_with_pass(&child, &target_path)?;
                                    let staged_stamp = file_stamp_with_pass(&child, &staged_str)?;
                                    Ok::<_, GatedFsError>((replaced_time, staged_stamp))
                                })
                                .await
                                .map_err(Exit::from)?
                            };
                            let mut aside = KeptAside {
                                audio_id: audio.navidrome_id.clone(),
                                audio_path: audio.absolute_path.clone(),
                                owner: this.owner.clone(),
                                ..KeptAside::default()
                            };
                            aside.set_staged(staged_stamp);
                            let out = {
                                let child = passes.for_child();
                                let quarantine = Arc::clone(&this.quarantine);
                                let target_owned = target.clone();
                                let root_owned = root.clone();
                                let user_owned = (*user).to_string();
                                gated_fs::run_blocking(move || {
                                    quarantine.move_file_with_part_with_pass(
                                        &child,
                                        &target_owned,
                                        &root_owned,
                                        LibraryAction::BetterQuality,
                                        &user_owned,
                                        false,
                                        Some(NotePart::Aside(aside)),
                                        None,
                                    )
                                })
                                .await
                                .map_err(Exit::from)?
                            };
                            let Some(target_trash) = out.quarantine_path.filter(|_| out.moved) else {
                                return Ok(failed(&format!(
                                    "Nothing changed: the marked copy could not be set aside ({}).",
                                    out.error.unwrap_or_default()
                                )));
                            };
                            this.journal.complete(
                                &target_key,
                                StoredActionState::Pending,
                                Some("Moved to quarantine; finishing."),
                                Some(&target_trash),
                                None,
                                None,
                            );
                            this.journal.flush();
                            let moved_in = {
                                let child = passes.for_child();
                                let staged_owned = staged.clone();
                                let target_path = PathBuf::from(&target.absolute_path);
                                gated_fs::run_blocking(move || {
                                    gated_fs::rename(&child, &staged_owned, &target_path)
                                })
                                .await
                            };
                            if let Err(e) = moved_in {
                                let child = passes.for_child();
                                let quarantine = Arc::clone(&this.quarantine);
                                let trash_owned = target_trash.clone();
                                let root_owned = root.clone();
                                let _ = gated_fs::run_blocking(move || {
                                    quarantine.restore_with_pass(&child, &trash_owned, Some(&root_owned))
                                })
                                .await;
                                return Ok(failed(&format!(
                                    "Nothing changed: the best sound could not be moved in ({e})."
                                )));
                            }
                            let stamped = {
                                let child = passes.for_child();
                                let stamper = this.stamper();
                                let target_path = PathBuf::from(&target.absolute_path);
                                gated_fs::run_blocking(move || {
                                    stamper.stamp_with_pass(
                                        &child,
                                        StampTarget::Path,
                                        &target_path,
                                        replaced_time,
                                    )
                                })
                                .await
                                .map_err(Exit::from)?
                            };
                            if this.stopped(StopAt::BeforePostStamp) {
                                return Ok(FixAnswer::new("stopped", None));
                            }
                            let placed = {
                                let child = passes.for_child();
                                let target_str = target.absolute_path.clone();
                                gated_fs::run_blocking(move || {
                                    file_stamp_with_pass(&child, &target_str)
                                })
                                .await
                                .map_err(Exit::from)?
                            };
                            let noted = {
                                let child = passes.for_child();
                                let quarantine = Arc::clone(&this.quarantine);
                                let trash_owned = target_trash.clone();
                                let placed_copy = placed;
                                gated_fs::run_blocking(move || {
                                    quarantine.update_note_with_pass(&child, &trash_owned, |note| {
                                        if let Some(aside) = note.kept_aside.as_mut() {
                                            aside.set_post_stamp(placed_copy);
                                        }
                                    })
                                })
                                .await
                                .map_err(Exit::from)?
                            };
                            if let Err(why) = noted {
                                let child = passes.for_child();
                                let quarantine = Arc::clone(&this.quarantine);
                                let target_path = PathBuf::from(&target.absolute_path);
                                let trash_owned = target_trash.clone();
                                let root_owned = root.clone();
                                let _ = gated_fs::run_blocking(move || {
                                    let _ = rollback_target_from_trash(
                                        &child,
                                        &quarantine,
                                        &target_path,
                                        &trash_owned,
                                        &root_owned,
                                    );
                                    Ok::<_, GatedFsError>(())
                                })
                                .await;
                                return Ok(failed(&format!(
                                    "Nothing changed: Octo could not write the move's note ({why})."
                                )));
                            }
                            this.journal.complete(
                                &target_key,
                                StoredActionState::Pending,
                                Some("Replacement placed; finishing."),
                                Some(&target_trash),
                                None,
                                Some(&target.absolute_path),
                            );
                            this.journal.flush();
                            if this.stopped(StopAt::AfterStamp) {
                                return Ok(FixAnswer::new("stopped", None));
                            }

                            let audio_key =
                                LibraryActionJournal::make_key(LibraryAction::Delete, audio_id, &stamp);
                            this.journal.record(Self::entry(
                                &audio_key,
                                LibraryAction::Delete,
                                audio,
                                user,
                                true,
                                *run_stamp,
                            ));
                            this.journal.flush();
                            let mut record = KeptMove {
                                target_id: target_id.to_string(),
                                target_path: target.absolute_path.clone(),
                                target_trash: target_trash.clone(),
                                target_key: target_key.clone(),
                                audio_key: audio_key.clone(),
                                user: user.to_string(),
                                title: target.title.clone(),
                                artist: target.artist.clone(),
                                album: target.album.clone(),
                                audio_marks: note_marks(audio_marks),
                                finished: false,
                                owner: this.owner.clone(),
                                ..KeptMove::default()
                            };
                            record.set_stamp(placed);
                            let gone = {
                                let child = passes.for_child();
                                let quarantine = Arc::clone(&this.quarantine);
                                let audio_owned = audio.clone();
                                let root_owned = root.clone();
                                let user_owned = (*user).to_string();
                                gated_fs::run_blocking(move || {
                                    quarantine.move_file_with_part_with_pass(
                                        &child,
                                        &audio_owned,
                                        &root_owned,
                                        LibraryAction::Delete,
                                        &user_owned,
                                        true,
                                        Some(NotePart::Move(record)),
                                        None,
                                    )
                                })
                                .await
                                .map_err(Exit::from)?
                            };
                            let Some(audio_trash) = gone.quarantine_path.filter(|_| gone.moved) else {
                                let why = format!(
                                    "Nothing changed: the best-sounding copy could not be moved to the trash ({}).",
                                    gone.error.unwrap_or_default()
                                );
                                this.journal.complete(
                                    &audio_key,
                                    StoredActionState::Failed,
                                    Some(&why),
                                    None,
                                    None,
                                    None,
                                );
                                let child = passes.for_child();
                                let quarantine = Arc::clone(&this.quarantine);
                                let target_path = PathBuf::from(&target.absolute_path);
                                let trash_owned = target_trash.clone();
                                let root_owned = root.clone();
                                let _ = gated_fs::run_blocking(move || {
                                    let _ = rollback_target_from_trash(
                                        &child,
                                        &quarantine,
                                        &target_path,
                                        &trash_owned,
                                        &root_owned,
                                    );
                                    Ok::<_, GatedFsError>(())
                                })
                                .await;
                                this.journal.complete(
                                    &target_key,
                                    StoredActionState::Failed,
                                    Some(&why),
                                    Some(&target_trash),
                                    None,
                                    None,
                                );
                                this.journal.flush();
                                return Ok(FixAnswer::new("failed", Some(&why)));
                            };
                            let named = {
                                let child = passes.for_child();
                                let quarantine = Arc::clone(&this.quarantine);
                                let trash_owned = target_trash.clone();
                                let audio_trash_owned = audio_trash.clone();
                                gated_fs::run_blocking(move || {
                                    quarantine.update_note_with_pass(&child, &trash_owned, |note| {
                                        if let Some(aside) = note.kept_aside.as_mut() {
                                            aside.audio_trash = Some(audio_trash_owned);
                                        }
                                    })
                                })
                                .await
                                .map_err(Exit::from)?
                            };
                            if let Err(why) = named {
                                warn!(
                                    "The note of the marked copy of {} could not name the other copy's place in the trash: {why}",
                                    target.absolute_path
                                );
                            }
                            if this.stopped(StopAt::AfterCommit) {
                                return Ok(FixAnswer::new("stopped", None));
                            }
                            this.journal.complete(
                                &audio_key,
                                StoredActionState::Applied,
                                Some("Removed this copy. Its sound moved into the copy people marked."),
                                Some(&audio_trash),
                                None,
                                None,
                            );
                            this.journal.flush();
                            match this
                                .library
                                .forget_mapping_with_pass(&audio.absolute_path, passes)
                                .await
                            {
                                Ok(forgotten) => {
                                    let child = passes.for_child();
                                    let quarantine = Arc::clone(&this.quarantine);
                                    let audio_trash_owned = audio_trash.clone();
                                    gated_fs::run_blocking(move || {
                                        quarantine.record_mappings_with_pass(
                                            &child,
                                            &audio_trash_owned,
                                            &forgotten,
                                        )
                                    })
                                    .await
                                    .map_err(Exit::from)?;
                                }
                                Err(e) => warn!(
                                    "The outside songs of {} could not be forgotten: {e}",
                                    audio.absolute_path
                                ),
                            }

                            if let (Some(written), Some(stamp)) =
                                (this.edit_written.get(), stamped.stamp())
                            {
                                written.note(target, stamp);
                            }
                            info!(
                                "{user} moved the sound of {} into {} to keep its marks",
                                audio.absolute_path, target.absolute_path
                            );
                            let words = format!(
                                "Moved the sound of {} into {}.",
                                file_name(&audio.absolute_path),
                                file_name(&target.absolute_path)
                            );
                            this.cache
                                .lock()
                                .learn_move(target_id, &audio_trash, &target_trash);
                            Ok(FixAnswer::new("applied", Some(&words)))
                        })
                    },
                )
                .await
            })
            .await;
        match outcome {
            LoopOutcome::Done(answer) => answer,
            LoopOutcome::GateClosed(wait) => FixAnswer::new("folderunavailable", Some(&wait.line)),
            LoopOutcome::JudgedError(err) => {
                FixAnswer::new("failed", Some(&format!("Nothing changed: {err}.")))
            }
            LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                FixAnswer::new("stopped", Some("Octo is stopping."))
            }
        }
    }

    // ---- notes on disk --------------------------------------------------------------------

    /// The note beside a trashed file, read where it lies.
    fn read(&self, trash_path: &str) -> Result<Option<QuarantineManifest>, String> {
        store_file::blocking(|| self.quarantine.read_note(trash_path))
    }

    /// Changes the note beside a trashed file, written whole or not at all.
    fn update(&self, trash_path: &str, change: impl FnOnce(&mut QuarantineManifest)) -> Result<(), String> {
        store_file::blocking(|| self.quarantine.update_note(trash_path, change))
    }

    /// Whether every place a note names may be touched.
    fn paths_ok(&self, trash_path: &str, note: &QuarantineManifest, root: &str) -> Result<(), String> {
        store_file::blocking(|| self.quarantine.note_paths_ok(trash_path, note, root))
    }

    fn state_of(&self, path: &str) -> FileState {
        store_file::blocking(|| self.quarantine.file_state(path))
    }

    /// One walk of every library root's trash for keep-marks notes and restored notes, off the
    /// async threads.
    async fn walk_notes(&self) -> KeptWalk {
        let quarantine = Arc::clone(&self.quarantine);
        let roots = self.allowed_roots();
        tokio::task::spawn_blocking(move || quarantine.walk_kept_roots(&roots))
            .await
            .unwrap_or_default()
    }

    /// Links the outside songs a trashed file's note held to `path` again.
    async fn relink(&self, mappings: Option<&[LocalSongMapping]>, path: &str, passes: &PassSet) {
        let Some(mappings) = mappings.filter(|mappings| !mappings.is_empty()) else {
            return;
        };
        if let Err(e) = self
            .library
            .restore_mappings_with_pass(mappings, path, passes)
            .await
        {
            warn!("The outside songs of {path} could not be linked to it again: {e}");
        }
    }

    // ---- work claims ----------------------------------------------------------------------

    /// The claim on `key`, or None while another step holds it.
    fn try_claim(&self, key: &str) -> Option<WorkClaim> {
        if !self.working.lock().insert(key.to_string()) {
            return None;
        }
        Some(WorkClaim {
            key: key.to_string(),
            working: Arc::clone(&self.working),
        })
    }

    /// The key a restore of the copy trashed at `trash_path` claims: a move's marked copy
    /// names its move's key in its own note; any other copy is its own key. Read from that one
    /// note, never from a walk.
    async fn key_of(&self, trash_path: &str) -> String {
        let quarantine = Arc::clone(&self.quarantine);
        let path = trash_path.to_string();
        let note = tokio::task::spawn_blocking(move || quarantine.read_note(&path))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
        note.and_then(|note| note.kept_aside)
            .and_then(|aside| aside.audio_trash)
            .unwrap_or_else(|| trash_path.to_string())
    }

    /// The claim a restore of the copy trashed at `trash_path` takes before it reads the note.
    /// The note is read again under the claim; when it names another key by then, that one is
    /// claimed instead, once.
    async fn claim_for(&self, trash_path: &str) -> Option<WorkClaim> {
        let first = self.key_of(trash_path).await;
        let claim = self.try_claim(&first)?;
        let again = self.key_of(trash_path).await;
        if again == first {
            return Some(claim);
        }
        drop(claim);
        let claim = self.try_claim(&again)?;
        (self.key_of(trash_path).await == again).then_some(claim)
    }

    // ---- finding a move -------------------------------------------------------------------

    /// The newest move of `target_id` whose note is still in the trash: from the cache, and on a
    /// miss from one walk of the trash.
    async fn record_for(&self, target_id: &str) -> Option<String> {
        if let Some(key) = self.cached_record(target_id) {
            return Some(key);
        }
        let walk = self.walk_notes().await;
        self.cache.lock().learn(&walk);
        self.cached_record(target_id)
    }

    fn cached_record(&self, target_id: &str) -> Option<String> {
        let known = self
            .cache
            .lock()
            .moves
            .get(target_id)
            .cloned()
            .unwrap_or_default();
        for entry in known {
            match self.read(&entry.key) {
                Ok(Some(note))
                    if note
                        .kept_move
                        .as_ref()
                        .is_some_and(|record| record.target_id == target_id) =>
                {
                    return Some(entry.key);
                }
                // Unreadable now: the step that acts on it says why.
                Err(_) => return Some(entry.key),
                Ok(_) => self.cache.lock().forget(&entry.key),
            }
        }
        None
    }

    /// The move whose marked copy is trashed at `target_trash`: from the cache, and on a miss
    /// from one walk of the trash.
    async fn record_naming(&self, target_trash: &str) -> Option<String> {
        let known = self.cache.lock().naming_trash(target_trash);
        if known.is_some() {
            return known;
        }
        let walk = self.walk_notes().await;
        self.cache.lock().learn(&walk);
        self.cache.lock().naming_trash(target_trash)
    }

    /// Whether a move of `target_id` is still in the trash to put back.
    pub async fn has_move(&self, target_id: &str) -> bool {
        self.record_for(target_id).await.is_some()
    }

    // ---- putting a move back --------------------------------------------------------------

    /// Puts both copies of one move back as they were: the marked copy's own file at its path,
    /// the best-sounding copy's out of the trash, and what the run's end carried over taken off
    /// again. Only while the moved-in file has not changed since. Works after a restart: the move
    /// is read from its notes in the trash.
    pub async fn move_back(
        self: &Arc<Self>,
        target_id: &str,
        user: &str,
        policy: &LibraryActionPolicy,
    ) -> FixAnswer {
        let Some(key) = self.record_for(target_id).await else {
            return FixAnswer::new("skipped", Some(NO_MOVE));
        };
        let Some(_claim) = self.try_claim(&key) else {
            return FixAnswer::new("skipped", Some(LibraryActionExecutor::BUSY_TEXT));
        };
        if policy.rehearse() {
            let paths = self.read(&key).ok().flatten().and_then(|note| {
                note.kept_move
                    .map(|record| (record.target_path, note.original_path))
            });
            let (target, audio) = paths.unwrap_or_default();
            return FixAnswer::new(
                "rehearsed",
                Some(&format!("Rehearsal: would put back {target} and {audio}")),
            );
        }
        match self.put_back_held(&key, &format!("Put back by {user}.")).await {
            Ok(()) => FixAnswer::new("applied", Some(PUT_BOTH_BACK)),
            Err(why) => FixAnswer::new("failed", Some(&why)),
        }
    }

    /// What is at the marked copy's place: nothing, the moved-in file as its move left it, or
    /// anything else.
    fn place_of(&self, record: &KeptMove) -> Result<Place, String> {
        match self.state_of(&record.target_path) {
            FileState::Gone => Ok(Place::Nothing),
            FileState::Unreadable(why) => Err(could_not_read(&record.target_path, &why)),
            FileState::There { .. } => match FileStamp::of(&record.target_path) {
                Ok(now) if now.same_as(&record.stamp()) => Ok(Place::MovedIn),
                Ok(_) => Ok(Place::Other),
                Err(e) => Err(could_not_read(&record.target_path, &e.to_string())),
            },
        }
    }

    /// Put back of the move keyed `key`, under its claim, which the caller holds: this body
    /// never takes one. Each half's state is read from the disk, so a Put back that stopped part
    /// way finishes by running it again. Both halves are checked before anything moves.
    async fn put_back_held(self: &Arc<Self>, key: &str, detail: &str) -> Result<(), String> {
        let gate = self.gate_parts().gate;
        let gate_inner = Arc::clone(&gate);
        let me = Arc::clone(self);
        let key_owned = key.to_string();
        let detail_owned = detail.to_string();
        let targets = self.gate_targets();
        let mut state = (me, key_owned, detail_owned);
        let outcome = gate
            .run_root(|mut unlocked| async move {
                self.library.await_loaded(&mut unlocked).await;
                gate_inner.outer_loop(
                    &mut unlocked,
                    targets,
                    &GateCancel::none(),
                    &mut state,
                    |locks, passes, state| {
                        Box::pin(async move {
                            let (this, key, detail) = state;
                            let note_read = {
                                let child = passes.for_child();
                                let quarantine = Arc::clone(&this.quarantine);
                                let key_owned = key.clone();
                                gated_fs::run_blocking(move || {
                                    quarantine.read_note_with_pass(&child, &key_owned)
                                })
                                .await
                                .map_err(Exit::from)?
                            };
                            let note = match note_read {
                                Ok(Some(note)) => note,
                                Ok(None) => return Ok(Err(NO_MOVE.to_string())),
                                Err(why) => return Ok(Err(why)),
                            };
                            let Some(record) = note.kept_move.clone() else {
                                return Ok(Err(NO_MOVE.to_string()));
                            };
                            let Some(_songs) = this
                                .executor
                                .claim_songs(&[&record.target_path, &note.original_path])
                            else {
                                return Ok(Err(LibraryActionExecutor::BUSY_TEXT.to_string()));
                            };
                            let _share = if this.write_gate.is_some() {
                                Some(locks.write_share_owned().await)
                            } else {
                                None
                            };
                            // Read again under the claims: a step that ran before them may have changed it.
                            let note_read = {
                                let child = passes.for_child();
                                let quarantine = Arc::clone(&this.quarantine);
                                let key_owned = key.clone();
                                gated_fs::run_blocking(move || {
                                    quarantine.read_note_with_pass(&child, &key_owned)
                                })
                                .await
                                .map_err(Exit::from)?
                            };
                            let note = match note_read {
                                Ok(Some(note)) => note,
                                Ok(None) => return Ok(Err(NO_MOVE.to_string())),
                                Err(why) => return Ok(Err(why)),
                            };
                            let Some(record) = note.kept_move.clone() else {
                                return Ok(Err(NO_MOVE.to_string()));
                            };
                            let Some(root) = this.root_for(&note.original_path) else {
                                return Ok(Err(
                                    "The file's original folder is outside the library.".to_string()
                                ));
                            };
                            if let Err(why) = this.paths_ok(key, &note, &root) {
                                return Ok(Err(why));
                            }
                            match this.state_of(key) {
                                FileState::There { .. } => {}
                                FileState::Gone => {
                                    let child = passes.for_child();
                                    let note_file = format!(
                                        "{key}{}",
                                        LibraryActionQuarantine::MANIFEST_SUFFIX
                                    );
                                    let del = gated_fs::run_blocking(move || {
                                        match gated_fs::remove_file(&child, &note_file) {
                                            Ok(()) => Ok(()),
                                            Err(err) if err.is_not_found() => Ok(()),
                                            Err(err) => Err(err),
                                        }
                                    })
                                    .await;
                                    if let Err(why) = del {
                                        warn!("The note of {key} could not be deleted: {why}");
                                    }
                                    this.cache.lock().forget(key);
                                    return Ok(Err(OTHER_GONE.to_string()));
                                }
                                FileState::Unreadable(why) => {
                                    return Ok(Err(could_not_read(key, &why)));
                                }
                            }
                            let place = match this.place_of(&record) {
                                Ok(place) => place,
                                Err(why) => return Ok(Err(why)),
                            };
                            let marked_back = match this.state_of(&record.target_trash) {
                                FileState::There { .. } if place == Place::Other => {
                                    return Ok(Err(CHANGED_SINCE.to_string()));
                                }
                                FileState::There { .. } => false,
                                FileState::Gone if place == Place::MovedIn => {
                                    return Ok(Err(OLD_GONE.to_string()));
                                }
                                FileState::Gone => true,
                                FileState::Unreadable(why) => {
                                    return Ok(Err(could_not_read(&record.target_trash, &why)));
                                }
                            };
                            if !marked_back {
                                match this
                                    .marked_copy_back(passes, &record, place, &root, detail)
                                    .await
                                {
                                    Ok(()) => {}
                                    Err(StageError::Gate(err)) => return Err(Exit::from(err)),
                                    Err(StageError::Message(why)) => return Ok(Err(why)),
                                }
                            }
                            let audio = {
                                let child = passes.for_child();
                                let quarantine = Arc::clone(&this.quarantine);
                                let key_owned = key.clone();
                                let root_owned = root.clone();
                                gated_fs::run_blocking(move || {
                                    quarantine.restore_with_pass(&child, &key_owned, Some(&root_owned))
                                })
                                .await
                                .map_err(Exit::from)?
                            };
                            if !audio.moved {
                                this.journal.flush();
                                return Ok(Err(format!(
                                    "Put back the marked copy, but the best-sounding copy is still in the trash: {}.",
                                    audio.error.unwrap_or_default()
                                )));
                            }
                            this.relink(audio.mappings.as_deref(), &note.original_path, passes)
                                .await;
                            this.journal.complete(
                                &record.audio_key,
                                StoredActionState::Restored,
                                Some(detail),
                                None,
                                None,
                                None,
                            );
                            this.journal.flush();
                            this.cache.lock().forget(key);
                            info!(
                                "Put back {} and {} as they were",
                                record.target_path, note.original_path
                            );
                            if note.kept_carry.as_ref().is_some_and(KeptCarry::has_work) {
                                this.spawn_hand_back(key.clone());
                            }
                            Ok(Ok(()))
                        })
                    },
                )
                .await
            })
            .await;
        match outcome {
            LoopOutcome::Done(result) => result,
            LoopOutcome::GateClosed(wait) => Err(wait.line),
            LoopOutcome::JudgedError(err) => Err(format!("Could not put it back: {err}.")),
            LoopOutcome::GateCancelled | LoopOutcome::TakenBack => Err("Octo is stopping.".to_string()),
        }
    }

    /// The marked copy's half of a Put back: the moved-in file set aside, the marked copy back
    /// at its path, the set-aside file removed, its outside songs linked again and its journal
    /// entry marked put back.
    async fn marked_copy_back(
        &self,
        passes: &PassSet,
        record: &KeptMove,
        place: Place,
        root: &str,
        detail: &str,
    ) -> Result<(), StageError> {
        let path = Path::new(&record.target_path);
        let aside = path.with_file_name(format!(
            "{STAGING_PREFIX}back-{}.{}",
            uuid::Uuid::new_v4().simple(),
            path.extension()
                .map(|e| e.to_string_lossy().into_owned())
                .unwrap_or_default()
        ));
        let set_aside = place == Place::MovedIn;
        let aside_receipt = if set_aside {
            let child = passes.for_child();
            let path_owned = path.to_path_buf();
            let aside_owned = aside.clone();
            Some(
                gated_fs::run_blocking(move || gated_fs::rename(&child, &path_owned, &aside_owned))
                    .await
                    .map_err(StageError::Gate)?,
            )
        } else {
            None
        };
        let restored = {
            let child = passes.for_child();
            let quarantine = Arc::clone(&self.quarantine);
            let trash_owned = record.target_trash.clone();
            let root_owned = root.to_string();
            gated_fs::run_blocking(move || {
                quarantine.restore_with_pass(&child, &trash_owned, Some(&root_owned))
            })
            .await
        };
        let restored = match restored {
            Ok(res) => res,
            Err(err) => {
                if let Some(receipt) = aside_receipt
                    && !err.as_root_file().is_some_and(RootFileError::is_lost_disk)
                {
                    let target_for_log = record.target_path.clone();
                    if let Err(undo_err) =
                        gated_fs::run_blocking(move || gated_fs::undo_move(&receipt)).await
                    {
                        warn!(
                            "Could not restore staged file back to {target_for_log} after restore error: {undo_err}"
                        );
                    }
                }
                return Err(StageError::Gate(err));
            }
        };
        if !restored.moved {
            if let Some(receipt) = aside_receipt {
                let target_for_log = record.target_path.clone();
                if let Err(undo_err) =
                    gated_fs::run_blocking(move || gated_fs::undo_move(&receipt)).await
                {
                    warn!(
                        "Could not restore staged file back to {target_for_log} after restore refusal: {undo_err}"
                    );
                }
            }
            return Err(StageError::Message(format!(
                "Could not put back the marked copy: {}.",
                restored.error.unwrap_or_default()
            )));
        }
        if set_aside {
            // A copy made here; the best-sounding copy's own file comes out of the trash next.
            let child = passes.for_child();
            let aside_owned = aside.clone();
            let _ = gated_fs::run_blocking(move || gated_fs::remove_file(&child, &aside_owned)).await;
        }
        self.relink(restored.mappings.as_deref(), &record.target_path, passes)
            .await;
        self.journal.complete(
            &record.target_key,
            StoredActionState::Restored,
            Some(detail),
            None,
            None,
            None,
        );
        self.journal.flush();
        Ok(())
    }

    /// A restore of either copy of a move from any way out of the trash: a Put back of the
    /// whole move, or, for a move that stopped before its commit point, both copies put back
    /// as they were. `trash_path` is the copy's place in the trash; the caller holds the claim
    /// [`Self::claim_for`] gave.
    async fn routed_put_back(self: &Arc<Self>, trash_path: &str, username: &str) -> LibraryEditOutcome {
        let detail = format!("Put back by {username}.");
        let note = match self.read(trash_path) {
            Ok(Some(note)) => note,
            Ok(None) => {
                return LibraryEditOutcome::new("failed", "The file is no longer in the server's trash.");
            }
            Err(why) => return LibraryEditOutcome::new("failed", could_not_read(trash_path, &why)),
        };
        let unnamed = note
            .kept_aside
            .as_ref()
            .is_some_and(|aside| aside.audio_trash.is_none());
        let key = if note.kept_move.is_some() {
            Some(trash_path.to_string())
        } else if let Some(key) = note
            .kept_aside
            .as_ref()
            .and_then(|aside| aside.audio_trash.clone())
        {
            Some(key)
        } else if unnamed {
            self.record_naming(trash_path).await
        } else {
            None
        };
        let Some(key) = key else {
            return match self.undo_uncommitted(trash_path, true).await {
                Undone::Done => LibraryEditOutcome::new("applied", STOPPED_PART_WAY),
                Undone::Busy => LibraryEditOutcome::new("skipped", LibraryActionExecutor::BUSY_TEXT),
                Undone::Left(why) => LibraryEditOutcome::new("failed", why),
            };
        };
        // A marked copy whose note does not name its move was claimed by its own path: its
        // move's key is claimed too.
        let _also = if unnamed && key != trash_path {
            match self.try_claim(&key) {
                Some(claim) => Some(claim),
                None => return LibraryEditOutcome::new("skipped", LibraryActionExecutor::BUSY_TEXT),
            }
        } else {
            None
        };
        match self.put_back_held(&key, &detail).await {
            Ok(()) => LibraryEditOutcome::new("applied", PUT_BOTH_BACK),
            Err(why) => LibraryEditOutcome::new("failed", why),
        }
    }

    // ---- a move that stopped before its commit point --------------------------------------

    /// The undo of a move a stop cut off between setting the marked copy aside and moving the
    /// best-sounding copy to the trash: the file Octo moved in is removed only when it is
    /// provably that file, and only while the best-sounding copy is still at its own path, so
    /// the only copy of that audio is never deleted. `routed` is a restore a person asked for,
    /// which may undo this keep-marks' own note; the start pass and the hourly retry undo only
    /// another's.
    async fn undo_uncommitted(&self, aside_trash: &str, routed: bool) -> Undone {
        self.hold(HoldAt::Uncommitted).await;
        let _claim = if routed {
            None
        } else {
            match self.try_claim(aside_trash) {
                Some(claim) => Some(claim),
                None => return Undone::Busy,
            }
        };
        let gate = self.gate_parts().gate;
        let gate_inner = Arc::clone(&gate);
        let targets = self.gate_targets();
        let mut state = (self, aside_trash, routed);
        let outcome = gate
            .run_root(|mut unlocked| async move {
                self.library.await_loaded(&mut unlocked).await;
                gate_inner.outer_loop(
                    &mut unlocked,
                    targets,
                    &GateCancel::none(),
                    &mut state,
                    |locks, passes, state| {
                        Box::pin(async move {
                            let (this, aside_trash, routed) = *state;
                            let read_note = |passes: &PassSet| {
                                let child = passes.for_child();
                                let quarantine = Arc::clone(&this.quarantine);
                                let trash_owned = aside_trash.to_string();
                                let owner = this.owner.clone();
                                async move {
                                    let note_res = gated_fs::run_blocking(move || {
                                        quarantine.read_note_with_pass(&child, &trash_owned)
                                    })
                                    .await
                                    .map_err(Exit::from)?;
                                    let note = match note_res {
                                        Ok(Some(note)) => note,
                                        Ok(None) => {
                                            return Ok::<_, Exit>(Err(Undone::Left(
                                                "The file is no longer in the server's trash.".to_string(),
                                            )));
                                        }
                                        Err(why) => {
                                            return Ok::<_, Exit>(Err(Undone::Left(could_not_read(
                                                aside_trash,
                                                &why,
                                            ))));
                                        }
                                    };
                                    match note.kept_aside.clone() {
                                        Some(aside)
                                            if aside.audio_trash.is_none()
                                                && (routed || aside.owner != owner) =>
                                        {
                                            Ok(Ok((note, aside)))
                                        }
                                        _ => Ok(Err(Undone::Left(NO_MOVE.to_string()))),
                                    }
                                }
                            };
                            let (note, aside) = match read_note(passes).await? {
                                Ok(found) => found,
                                Err(left) => return Ok(left),
                            };
                            let target_path = note.original_path.clone();
                            let Some(_songs) =
                                this.executor.claim_songs(&[&target_path, &aside.audio_path])
                            else {
                                return Ok(Undone::Busy);
                            };
                            let _share = if this.write_gate.is_some() {
                                Some(locks.write_share_owned().await)
                            } else {
                                None
                            };
                            let (note, aside) = match read_note(passes).await? {
                                Ok(found) => found,
                                Err(left) => return Ok(left),
                            };
                            let Some(root) = this.root_for(&note.original_path) else {
                                return Ok(Undone::Left(
                                    "The file's original folder is outside the library.".to_string(),
                                ));
                            };
                            if let Err(why) = this.paths_ok(aside_trash, &note, &root) {
                                return Ok(Undone::Left(why));
                            }
                            match this.state_of(&aside.audio_path) {
                                FileState::There { .. } => {}
                                FileState::Gone => {
                                    warn!(
                                        "A move into {target_path} stopped part way, but the best-sounding copy is not at {}, so nothing was touched; the marked copy stays in the trash.",
                                        aside.audio_path
                                    );
                                    return Ok(Undone::Left(OTHER_GONE.to_string()));
                                }
                                FileState::Unreadable(why) => {
                                    return Ok(Undone::Left(could_not_read(&aside.audio_path, &why)));
                                }
                            }
                            let aside_info = match this.state_of(&target_path) {
                                FileState::Gone => None,
                                FileState::Unreadable(why) => {
                                    return Ok(Undone::Left(could_not_read(&target_path, &why)));
                                }
                                FileState::There { .. } => {
                                    let (marked, target_stamp) = {
                                        let child = passes.for_child();
                                        let aside_str = aside_trash.to_string();
                                        let target_str = target_path.clone();
                                        gated_fs::run_blocking(move || {
                                            let marked = file_stamp_with_pass(&child, &aside_str).ok();
                                            let now = file_stamp_with_pass(&child, &target_str);
                                            Ok::<_, GatedFsError>((marked, now))
                                        })
                                        .await
                                        .map_err(Exit::from)?
                                    };
                                    let ours = target_stamp.is_ok_and(|now| {
                                        now.same_as(&aside.staged())
                                            || match aside.post_stamp() {
                                                Some(post) => now.same_as(&post),
                                                None => stamped_by_the_move(&now, &aside, marked.as_ref()),
                                            }
                                    });
                                    if !ours {
                                        warn!(
                                            "{target_path} is not the file Octo moved in, so it was left as it is; the marked copy stays in the trash."
                                        );
                                        return Ok(Undone::Left(CHANGED_SINCE.to_string()));
                                    }
                                    let target_owned = PathBuf::from(&target_path);
                                    let aside_path = aside_sibling_path(&target_owned);
                                    let child = passes.for_child();
                                    let aside_owned = aside_path.clone();
                                    let receipt = gated_fs::run_blocking(move || {
                                        gated_fs::rename(&child, &target_owned, &aside_owned)
                                    })
                                    .await
                                    .map_err(Exit::from)?;
                                    Some((aside_path, receipt))
                                }
                            };
                            let restored = {
                                let child = passes.for_child();
                                let quarantine = Arc::clone(&this.quarantine);
                                let trash_owned = aside_trash.to_string();
                                let root_owned = root.clone();
                                gated_fs::run_blocking(move || {
                                    quarantine.restore_with_pass(&child, &trash_owned, Some(&root_owned))
                                })
                                .await
                            };
                            let restored = match restored {
                                Ok(res) => res,
                                Err(err) => {
                                    if let Some((_, receipt)) = aside_info
                                        && !err.as_root_file().is_some_and(RootFileError::is_lost_disk)
                                    {
                                        let target_for_log = target_path.clone();
                                        if let Err(undo_err) =
                                            gated_fs::run_blocking(move || gated_fs::undo_move(&receipt)).await
                                        {
                                            warn!(
                                                "Could not restore staged file back to {target_for_log} after restore error: {undo_err}"
                                            );
                                        }
                                    }
                                    return Err(Exit::from(err));
                                }
                            };
                            if !restored.moved {
                                if let Some((_, receipt)) = aside_info {
                                    let target_for_log = target_path.clone();
                                    if let Err(undo_err) =
                                        gated_fs::run_blocking(move || gated_fs::undo_move(&receipt)).await
                                    {
                                        warn!(
                                            "Could not restore staged file back to {target_for_log} after restore refusal: {undo_err}"
                                        );
                                    }
                                }
                                let why = format!(
                                    "Could not put back the marked copy: {}.",
                                    restored.error.unwrap_or_default()
                                );
                                warn!("{why}");
                                return Ok(Undone::Left(why));
                            }
                            if let Some((aside_path, _receipt)) = aside_info {
                                let child = passes.for_child();
                                let _ = gated_fs::run_blocking(move || {
                                    gated_fs::remove_file(&child, &aside_path)
                                })
                                .await;
                            }
                            this.relink(restored.mappings.as_deref(), &target_path, passes)
                                .await;
                            this.fail_rows(aside_trash);
                            info!(
                                "Put back {target_path} and {} as they were after a stopped move",
                                aside.audio_path
                            );
                            Ok(Undone::Done)
                        })
                    },
                )
                .await
            })
            .await;
        match outcome {
            LoopOutcome::Done(undone) => undone,
            LoopOutcome::GateClosed(wait) => Undone::Left(wait.line),
            LoopOutcome::JudgedError(err) => Undone::Left(format!("Could not put it back: {err}.")),
            LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                Undone::Left("Octo is stopping.".to_string())
            }
        }
    }

    /// Both journal entries of the move whose marked copy waited at `aside_trash` end Failed.
    fn fail_rows(&self, aside_trash: &str) {
        let rows = self.journal.recent(usize::MAX);
        let Some(marked) = rows.iter().find(|row| {
            row.key.contains(KEEP_MARKS_MARK) && row.quarantine_path.as_deref() == Some(aside_trash)
        }) else {
            return;
        };
        let Some((_, stamp)) = marked.key.split_once(KEEP_MARKS_MARK) else {
            return;
        };
        let ending = format!("{KEEP_MARKS_MARK}{stamp}");
        for row in rows.iter().filter(|row| {
            row.key == marked.key || (row.action == LibraryAction::Delete && row.key.ends_with(&ending))
        }) {
            self.journal.complete(
                &row.key,
                StoredActionState::Failed,
                Some(STOPPED_PART_WAY),
                None,
                None,
                None,
            );
        }
        self.journal.flush();
    }

    /// Removes the hidden copies a move makes beside a song (`.octo-keep-*`), which a stop part
    /// way leaves behind. Run at startup, when no move is going. Answers how many went.
    pub async fn sweep_staging(&self) -> usize {
        let gate = self.gate_parts().gate;
        let gate_inner = Arc::clone(&gate);
        let roots: Vec<PathBuf> = self.allowed_roots().into_iter().map(PathBuf::from).collect();
        let targets = self.gate_targets();
        let mut state = roots;
        let outcome = gate
            .run_root(|mut unlocked| async move {
                gate_inner
                    .outer_loop(
                        &mut unlocked,
                        targets,
                        &GateCancel::none(),
                        &mut state,
                        |_locks, passes, roots| {
                            let roots = roots.clone();
                            let child_passes = passes.for_child();
                            Box::pin(async move {
                                let removed = tokio::task::spawn_blocking(move || {
                                    roots.iter().try_fold(0usize, |sum, root| {
                                        sweep_staging_with_pass(&child_passes, root).map(|n| sum + n)
                                    })
                                })
                                .await
                                .unwrap_or(Ok(0))
                                .map_err(Exit::from)?;
                                Ok(removed)
                            })
                        },
                    )
                    .await
            })
            .await;
        match outcome {
            LoopOutcome::Done(removed) => removed,
            LoopOutcome::GateClosed(_)
            | LoopOutcome::JudgedError(_)
            | LoopOutcome::GateCancelled
            | LoopOutcome::TakenBack => 0,
        }
    }

    // ---- the end of a run -----------------------------------------------------------------

    /// After a run: every song moved into is checked until Navidrome shows it as the same song,
    /// and its playlist places and the other copy's stars and ratings are moved over then; a move
    /// Navidrome does not keep is put back. Waits for the hand backs the run started, so the
    /// summary says how they went. Answers the moves that were put back, each with why, and
    /// notes for the run's summary.
    pub async fn finish_run(self: &Arc<Self>, moved: &[String]) -> (Vec<(String, String)>, Vec<String>) {
        let keys: Vec<String> = moved.iter().filter_map(|id| self.cached_record(id)).collect();
        let mut failed = Vec::new();
        for (target, finished) in self.finish_all(keys, false).await {
            if let Finished::PutBack(why) = finished {
                failed.push((target, why));
            }
        }
        let hand_backs = std::mem::take(&mut *self.hand_backs.lock());
        join_all(hand_backs).await;
        self.run_open.store(false, Ordering::SeqCst);
        (failed, self.take_notes())
    }

    /// Finishes moves side by side, at most eight at once: each check can wait minutes while
    /// Navidrome is down. `others_only` leaves this keep-marks' own moves to its run.
    async fn finish_all(self: &Arc<Self>, keys: Vec<String>, others_only: bool) -> Vec<(String, Finished)> {
        futures::stream::iter(keys)
            .map(|key| self.finish_one(key, others_only))
            .buffer_unordered(MAX_CONFIRMS)
            .collect()
            .await
    }

    /// The end of one move's run, under its claim: confirmed with Navidrome, then what goes with
    /// the kept copy moved over by a plan written first, or the move put back when Navidrome
    /// answered that it is not there. Answers the marked copy's id and how it went.
    async fn finish_one(self: &Arc<Self>, key: String, others_only: bool) -> (String, Finished) {
        let Some(_claim) = self.try_claim(&key) else {
            return (String::new(), Finished::Skipped);
        };
        let Ok(Some(note)) = self.read(&key) else {
            return (String::new(), Finished::Skipped);
        };
        let Some(record) = note.kept_move.clone() else {
            return (String::new(), Finished::Skipped);
        };
        let target = record.target_id.clone();
        if record.finished || (others_only && record.owner == self.owner) {
            return (target, Finished::Skipped);
        }
        let Some(root) = self.root_for(&note.original_path) else {
            return (target, Finished::Skipped);
        };
        if self.paths_ok(&key, &note, &root).is_err() {
            return (target, Finished::Skipped);
        }
        let policy = LibraryActionPolicy::for_run(
            &RunCaller::Unattended {
                as_user: Some(record.user.clone()),
            },
            &self.settings.current().library_actions,
        );
        let request = LibraryActionRequest::new(
            LibraryAction::BetterQuality,
            record.target_id.clone(),
            record.user.clone(),
            policy,
        );
        let answer = self
            .executor
            .confirm_history_answer(
                &request,
                &resolved_of(&record),
                &record.target_path,
                &record.target_key,
                false,
            )
            .await;
        let finished = match answer {
            None => {
                // Released, so this keep-marks' own hourly retry checks it again.
                let released = self.update(&key, |note| {
                    if let Some(record) = note.kept_move.as_mut() {
                        record.owner.clear();
                    }
                });
                if let Err(why) = released {
                    warn!(
                        "The move of {} could not be left for the next check: {why}",
                        record.title
                    );
                }
                self.note(format!(
                    "Navidrome did not answer, so {} was not checked yet. Octo checks again within the hour.",
                    record.title
                ));
                Finished::Unanswered
            }
            Some(false) if record.from_applied_row => {
                // A move an older build finished before this one started: left as it finished it.
                if let Err(why) = self.update(&key, |note| {
                    if let Some(record) = note.kept_move.as_mut() {
                        record.finished = true;
                    }
                }) {
                    warn!("The move of {} could not be marked finished: {why}", record.title);
                }
                Finished::Done
            }
            Some(false) => match self.put_back_held(&key, NOT_KEPT).await {
                Ok(()) => {
                    self.journal.complete(
                        &record.target_key,
                        StoredActionState::Failed,
                        Some(NOT_KEPT),
                        None,
                        Some(false),
                        None,
                    );
                    self.journal.flush();
                    Finished::PutBack(NOT_KEPT.to_string())
                }
                Err(problem) if problem == CHANGED_SINCE => {
                    // Someone's file is at the place now: the move stays as it is, and is not
                    // checked again.
                    let _ = self.update(&key, |note| {
                        if let Some(record) = note.kept_move.as_mut() {
                            record.finished = true;
                        }
                    });
                    Finished::PutBack(NOT_KEPT_CHANGED.to_string())
                }
                Err(problem) => Finished::PutBack(format!("{NOT_KEPT} {problem}")),
            },
            Some(true) => self.carry_kept(&key, &note, &record).await,
        };
        (target, finished)
    }

    /// A move Navidrome kept: the other copy's stars and ratings and its playlist places go to
    /// the kept copy. A plan already in the note (a finish a stop cut short) is made as it is;
    /// otherwise the plan is written first.
    async fn carry_kept(&self, key: &str, note: &QuarantineManifest, record: &KeptMove) -> Finished {
        let what = format!("the other copy of {}", record.title);
        let (plan, rerun) = match &note.kept_carry {
            Some(planned) => (Carried::from_note(planned), true),
            None => {
                let plan = self
                    .plan_carry(
                        &marks_of_note(&record.audio_marks),
                        &note.navidrome_id,
                        &record.target_id,
                    )
                    .await;
                let planned = plan.to_note(false, &self.owner);
                if let Err(why) = self.update(key, |note| note.kept_carry = Some(planned)) {
                    self.note(format!(
                        "Stars, ratings and playlist places of {} were not moved yet: Octo could not save their undo ({why}). Octo tries again when it next starts.",
                        record.title
                    ));
                    return Finished::Unplanned;
                }
                (plan, false)
            }
        };
        if self.stopped(StopAt::AfterFinishPlan) {
            return Finished::Unplanned;
        }
        let Some(done) = self
            .apply_carry(&plan, &note.navidrome_id, &what, &record.title)
            .await
        else {
            return Finished::Unplanned;
        };
        // A plan made again after a stop keeps every planned change: what landed before the stop
        // is not known, and every undo is conditional.
        let kept = if rerun {
            plan.to_note(true, &self.owner)
        } else {
            done.to_note(true, &self.owner)
        };
        let written = self.update(key, |note| {
            note.kept_carry = Some(kept);
            if let Some(record) = note.kept_move.as_mut() {
                record.finished = true;
            }
        });
        if let Err(why) = written {
            warn!("The move of {} could not be marked finished: {why}", record.title);
        }
        self.complete_pending(&record.target_key, "Moved the best sound in.");
        self.complete_pending(
            &record.audio_key,
            "Removed this copy. Its sound moved into the copy people marked.",
        );
        Finished::Done
    }

    /// A journal entry a stop left Pending ends Applied.
    fn complete_pending(&self, key: &str, detail: &str) {
        let pending = self
            .journal
            .recent(usize::MAX)
            .iter()
            .any(|row| row.key == key && row.state == StoredActionState::Pending);
        if pending {
            self.journal
                .complete(key, StoredActionState::Applied, Some(detail), None, None, None);
            self.journal.flush();
        }
    }

    // ---- handing back what a removal carried ----------------------------------------------

    /// Starts handing back what the removal of the copy once trashed at `trash_path` carried,
    /// from its restored note. A run going waits for it at its end.
    fn spawn_hand_back(self: &Arc<Self>, trash_path: String) {
        let me = Arc::clone(self);
        let task = tokio::spawn(async move {
            me.hand_back_now(&trash_path).await;
        });
        if self.run_open.load(Ordering::SeqCst) {
            let mut hand_backs = self.hand_backs.lock();
            hand_backs.retain(|running| !running.is_finished());
            hand_backs.push(task);
        }
    }

    /// Takes back what a removal carried, under the restored note's claim: the carried ratings
    /// and stars come off the kept copy (only while they are still what was set), and once
    /// Navidrome shows the copy again its playlist places go back. With no answer from Navidrome
    /// the note stays for the hourly retry. Every step is conditional, so running it twice
    /// changes nothing more.
    async fn hand_back_now(&self, trash_path: &str) {
        let restored = LibraryActionQuarantine::restored_note_path(trash_path);
        let Some(_claim) = self.try_claim(&restored) else {
            return;
        };
        let note = match store_file::blocking(|| self.quarantine.read_restored(trash_path)) {
            Ok(Some(note)) => note,
            Ok(None) => {
                self.cache.lock().forget(trash_path);
                return;
            }
            Err(why) => {
                warn!("The restored note {restored} could not be read: {why}");
                return;
            }
        };
        self.hold(HoldAt::HandBack).await;
        let title = if note.title.is_empty() {
            file_name(&note.original_path)
        } else {
            note.title.clone()
        };
        let done = |kept: &KeepMarks| {
            if let Err(why) = store_file::blocking(|| kept.quarantine.delete_restored(trash_path)) {
                warn!("The restored note {restored} could not be deleted: {why}");
            }
            kept.cache.lock().forget(trash_path);
        };
        let Some(carried) = note.kept_carry.as_ref().map(Carried::from_note) else {
            done(self);
            return;
        };
        if !carried.ratings.is_empty() || !carried.stars.is_empty() {
            if self.take_off(&carried).await > 0 {
                self.note(format!(
                    "Some stars or ratings moved over from {title} could not be taken off the copy that stayed."
                ));
            }
            let emptied = store_file::blocking(|| {
                self.quarantine.update_restored(trash_path, |note| {
                    if let Some(carry) = note.kept_carry.as_mut() {
                        carry.ratings.clear();
                        carry.stars.clear();
                    }
                })
            });
            if let Err(why) = emptied {
                warn!("The restored note {restored} could not be updated: {why}");
            }
        }
        if carried.places.is_empty() {
            done(self);
            return;
        }
        let from = note.navidrome_id.clone();
        match self.executor.wait_for_answer(&from, &note.original_path).await {
            Some(true) => {
                let rewrite = self.rewrite(&carried.into, &from, Some(&carried.places)).await;
                if !rewrite.failed.is_empty() {
                    self.note(format!(
                        "Some playlist places of {title} could not be put back, in {}.",
                        rewrite.failed.join(", ")
                    ));
                }
                done(self);
            }
            Some(false) => {
                self.note(format!(
                    "Navidrome has not shown {title} again yet, so its playlist places stay with the other copy."
                ));
                done(self);
            }
            None => self.note(format!(
                "Navidrome did not answer, so the playlist places of {title} are not back yet. Octo checks again within the hour."
            )),
        }
    }

    // ---- at start, and every hour after a sweep -------------------------------------------

    /// The start pass, after [`Self::sweep_staging`]: notes left by a stopped server are put
    /// right from the disk. Notes whose file never moved go, moves made before this build get
    /// their notes from the journal, and then side by side every move another keep-marks left
    /// unfinished is finished, every move it stopped before its commit point is undone, every
    /// carry it cut short is made as planned and every copy put back gets its marks handed back.
    /// Ends at once on `stop`; what is left stays on disk for the next start.
    pub async fn start_pass(self: &Arc<Self>, stop: CancellationToken) {
        self.starting.store(true, Ordering::SeqCst);
        let _starting = Running(Arc::clone(&self.starting));
        tokio::select! {
            _ = stop.cancelled() => {}
            () = self.start_work(&stop) => {}
        }
    }

    async fn start_work(self: &Arc<Self>, stop: &CancellationToken) {
        let gate = self.gate_parts().gate;
        let gate_inner = Arc::clone(&gate);
        let cancel = GateCancel::none().with_run(stop.clone());
        let targets = self.gate_targets();
        let walk = gate
            .run_root(|mut unlocked| async move {
                // Wait for startup adoption to finish claiming pending journal rows before walking.
                let reconciled = self.journal.reconciled();
                let ready = reconciled.wait_for(&mut unlocked, |done| *done);
                tokio::select! {
                    _ = stop.cancelled() => return None,
                    _ = ready => {}
                }
                self.library.await_loaded(&mut unlocked).await;

                loop {
                    let walk_began = Utc::now();
                    self.hold(HoldAt::StartWalk).await;
                    let mut state = (Arc::clone(self), walk_began);
                    let outcome = gate_inner
                        .outer_loop(
                            &mut unlocked,
                            targets,
                            &cancel,
                            &mut state,
                            |_locks, _passes, state| {
                                let me = Arc::clone(&state.0);
                                let began = state.1;
                                Box::pin(async move {
                                    let roots = me.allowed_roots();
                                    let walk =
                                        tokio::task::spawn_blocking(move || me.start_disk(&roots, began))
                                            .await
                                            .map_err(|e| {
                                                Exit::Judge(anyhow::anyhow!("start disk failed: {e}"))
                                            })?;
                                    Ok(walk)
                                })
                            },
                        )
                        .await;
                    match outcome {
                        LoopOutcome::Done(walk) => return Some(walk),
                        LoopOutcome::GateClosed(_) => {
                            if gate_inner
                                .await_free(&mut unlocked, targets, &cancel)
                                .await
                                .is_err()
                            {
                                return None;
                            }
                        }
                        LoopOutcome::JudgedError(_) | LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                            return None;
                        }
                    }
                }
            })
            .await;
        let Some(walk) = walk else {
            return;
        };
        self.cache.lock().learn(&walk);
        let work = self.leftovers(&walk);
        self.run_leftovers(work, true).await;
    }

    /// The start pass's disk work, on the blocking pool: notes whose file never moved deleted,
    /// one walk across all allowed roots, the trash's note index filled, every move's marked copy
    /// named its move, moves made before this build given notes, copies put back whose note could
    /// not be renamed found, and the journal's keep-marks entries no note names settled. Answers
    /// what the walk found.
    fn start_disk(&self, roots: &[String], walk_began: DateTime<Utc>) -> KeptWalk {
        let unmoved: usize = roots
            .iter()
            .map(|root| self.quarantine.forget_unmoved(root, walk_began))
            .sum();
        if unmoved > 0 {
            info!("Deleted {unmoved} trash note(s) whose files never moved");
        }
        let mut walk = self.quarantine.walk_kept_roots(roots);
        self.quarantine.fill_index_roots(roots, &self.journal);
        self.name_moves(&walk);
        if self.backfill(&walk) > 0 {
            walk = self.quarantine.walk_kept_roots(roots);
        }
        self.settle_restored(&mut walk);
        let leftover = self.leftover_rows(&walk, walk_began);
        if !leftover.is_empty() {
            let settled = self.journal.reconcile_named(&leftover);
            info!("Settled {settled} keep-marks journal entries no trash note names");
        }
        walk
    }

    /// Every marked copy's note names its move, so its restore claims the move: a stop between a
    /// move's commit and that write left it out.
    fn name_moves(&self, walk: &KeptWalk) {
        for found in &walk.notes {
            let Some(record) = &found.note.kept_move else {
                continue;
            };
            let unnamed = walk.notes.iter().any(|aside| {
                aside.trash_path == record.target_trash
                    && aside
                        .note
                        .kept_aside
                        .as_ref()
                        .is_some_and(|aside| aside.audio_trash.is_none())
            });
            if !unnamed {
                continue;
            }
            let key = found.trash_path.clone();
            let named = self.quarantine.update_note(&record.target_trash, |note| {
                if let Some(aside) = note.kept_aside.as_mut() {
                    aside.audio_trash = Some(key);
                }
            });
            if let Err(why) = named {
                warn!(
                    "The note of {} could not name its move: {why}",
                    record.target_trash
                );
            }
        }
    }

    /// Moves an older build made, which kept their undo in memory only, get their notes from the
    /// journal: a pair of entries sharing one keep-marks mark, the best-sounding copy's Applied
    /// and the marked copy's Applied (or Pending with the moved-in file placed), whose two trash
    /// files are there. The move's record goes first, so a stop between the two writes never
    /// leaves a marked copy that reads as a move that did not commit. Answers how many notes it
    /// wrote.
    fn backfill(&self, walk: &KeptWalk) -> usize {
        let parted: HashSet<&str> = walk.notes.iter().map(|found| found.trash_path.as_str()).collect();
        let rows = self.journal.recent(usize::MAX);
        let mut pairs: HashMap<&str, RowPair<'_>> = HashMap::new();
        for row in rows.iter().filter(|row| !row.dry_run) {
            let Some((_, mark)) = row.key.split_once(KEEP_MARKS_MARK) else {
                continue;
            };
            let pair = pairs.entry(mark).or_default();
            match row.action {
                LibraryAction::BetterQuality => pair.0 = Some(row),
                LibraryAction::Delete => pair.1 = Some(row),
                _ => {}
            }
        }
        let there = |path: &str| matches!(self.quarantine.file_state(path), FileState::There { .. });
        let mut written = 0;
        for (marked, best) in pairs.into_values() {
            let (Some(marked), Some(best)) = (marked, best) else {
                continue;
            };
            let placed = marked.state == StoredActionState::Applied
                || (marked.state == StoredActionState::Pending
                    && marked.revealed_path.as_deref().is_some_and(there));
            if best.state != StoredActionState::Applied || !placed {
                continue;
            }
            let (Some(audio_trash), Some(target_trash), Some(target_path), Some(audio_path)) = (
                best.quarantine_path.clone(),
                marked.quarantine_path.clone(),
                marked.source_path.clone(),
                best.source_path.clone(),
            ) else {
                continue;
            };
            if !there(&audio_trash) || !there(&target_trash) {
                continue;
            }
            let Ok(stamp) = FileStamp::of(&target_path) else {
                continue;
            };
            if !parted.contains(audio_trash.as_str()) {
                let mut record = KeptMove {
                    target_id: marked.navidrome_id.clone(),
                    target_path,
                    target_trash: target_trash.clone(),
                    target_key: marked.key.clone(),
                    audio_key: best.key.clone(),
                    user: marked.username.clone(),
                    title: marked.title.clone(),
                    artist: marked.artist.clone(),
                    album: marked.album.clone(),
                    finished: marked.state == StoredActionState::Applied && marked.history_kept == Some(true),
                    from_applied_row: marked.state == StoredActionState::Applied,
                    ..KeptMove::default()
                };
                record.set_stamp(stamp);
                let wrote = self.quarantine.update_note(&audio_trash, |note| {
                    if note.kept_move.is_none() && note.kept_aside.is_none() && note.kept_carry.is_none() {
                        note.kept_move = Some(record);
                    }
                });
                if let Err(why) = wrote {
                    debug!(
                        "The move into {} was not given a note: {why}",
                        marked.navidrome_id
                    );
                    continue;
                }
                written += 1;
                if self.stopped(StopAt::BetweenBackfillWrites) {
                    return written;
                }
            }
            if !parted.contains(target_trash.as_str()) {
                let mut aside = KeptAside {
                    audio_id: best.navidrome_id.clone(),
                    audio_path,
                    audio_trash: Some(audio_trash.clone()),
                    ..KeptAside::default()
                };
                aside.set_staged(stamp);
                aside.set_post_stamp(stamp);
                let wrote = self.quarantine.update_note(&target_trash, |note| {
                    if note.kept_move.is_none() && note.kept_aside.is_none() && note.kept_carry.is_none() {
                        note.kept_aside = Some(aside);
                    }
                });
                match wrote {
                    Ok(()) => written += 1,
                    Err(why) => debug!("The marked copy {target_trash} was not given a note: {why}"),
                }
            }
        }
        if written > 0 {
            info!("Gave {written} trash note(s) the moves an older Octo made");
        }
        written
    }

    /// A copy whose removal carried marks, put back while its note could not be renamed to its
    /// restored note: with a file at its old place it is handed back like a restored note, and
    /// with none (its trashed file was deleted by hand) its note goes and the removal stands.
    fn settle_restored(&self, walk: &mut KeptWalk) {
        let mut kept = Vec::new();
        for found in std::mem::take(&mut walk.notes) {
            let carry_only = found.note.kept_move.is_none()
                && found.note.kept_aside.is_none()
                && found.note.kept_carry.as_ref().is_some_and(KeptCarry::has_work);
            if !carry_only || self.quarantine.file_state(&found.trash_path) != FileState::Gone {
                kept.push(found);
                continue;
            }
            let back = matches!(
                self.quarantine.file_state(&found.note.original_path),
                FileState::There { .. }
            );
            if !back {
                if let Err(why) = self.quarantine.delete_note(&found.trash_path) {
                    warn!("The note of {} could not be deleted: {why}", found.trash_path);
                }
                continue;
            }
            match self.quarantine.mark_restored(&found.trash_path) {
                Ok(()) => walk.restored.push(found),
                Err(why) => {
                    warn!(
                        "The note of {} could not be kept as a restored note: {why}",
                        found.trash_path
                    );
                    walk.restored.push(found);
                }
            }
        }
        walk.notes = kept;
    }

    /// The journal's Pending keep-marks entries, older than the walk, that no note names: a move
    /// cut off before its first note, or a pair the backfill could not take. Nothing else would
    /// ever settle them.
    fn leftover_rows(&self, walk: &KeptWalk, walk_began: DateTime<Utc>) -> Vec<String> {
        let mut named: HashSet<String> = HashSet::new();
        for found in walk.notes.iter().chain(&walk.restored) {
            named.insert(found.trash_path.clone());
            if let Some(record) = &found.note.kept_move {
                named.insert(record.target_key.clone());
                named.insert(record.audio_key.clone());
                named.insert(record.target_trash.clone());
            }
        }
        self.journal
            .recent(usize::MAX)
            .into_iter()
            .filter(|row| {
                row.state == StoredActionState::Pending
                    && row.key.contains(KEEP_MARKS_MARK)
                    && row.at_utc < walk_began
                    && !named.contains(&row.key)
                    && !row
                        .quarantine_path
                        .as_ref()
                        .is_some_and(|path| named.contains(path))
            })
            .map(|row| row.key)
            .collect()
    }

    /// What a walk leaves for the start pass or the hourly retry: another keep-marks' unfinished
    /// moves, its moves stopped before their commit point, its carries cut short, and every
    /// restored note.
    fn leftovers(&self, walk: &KeptWalk) -> Leftovers {
        let named: HashSet<&str> = walk
            .notes
            .iter()
            .filter_map(|found| found.note.kept_move.as_ref())
            .map(|record| record.target_trash.as_str())
            .collect();
        let mut work = Leftovers::default();
        for found in &walk.notes {
            let note = &found.note;
            if let Some(record) = &note.kept_move {
                if !record.finished && record.owner != self.owner {
                    work.finishes.push(found.trash_path.clone());
                }
            } else if let Some(aside) = &note.kept_aside {
                if aside.owner != self.owner
                    && aside.audio_trash.is_none()
                    && !named.contains(found.trash_path.as_str())
                {
                    work.uncommitted.push(found.trash_path.clone());
                }
            } else if let Some(carry) = &note.kept_carry
                && !carry.done
                && carry.owner != self.owner
            {
                work.carries.push(found.trash_path.clone());
            }
        }
        work.restored = walk
            .restored
            .iter()
            .map(|found| found.trash_path.clone())
            .collect();
        work
    }

    /// Runs what a walk left, side by side; carries only at start.
    async fn run_leftovers(self: &Arc<Self>, work: Leftovers, carries: bool) {
        let finishes = self.finish_all(work.finishes, true);
        let undos = join_all(
            work.uncommitted
                .iter()
                .map(|aside| self.undo_uncommitted(aside, false)),
        );
        let carried = join_all(
            work.carries
                .iter()
                .filter(|_| carries)
                .map(|trash| self.carry_again(trash)),
        );
        let handed = join_all(work.restored.iter().map(|trash| self.hand_back_now(trash)));
        futures::join!(finishes, undos, carried, handed);
    }

    /// A removal's carry another keep-marks cut short after its plan was written: made as
    /// planned, never planned again, then marked done.
    async fn carry_again(&self, trash_path: &str) {
        let Some(_claim) = self.try_claim(trash_path) else {
            return;
        };
        let Ok(Some(note)) = self.read(trash_path) else {
            return;
        };
        let Some(carry) = note.kept_carry.clone() else {
            return;
        };
        let Some(root) = self.root_for(&note.original_path) else {
            return;
        };
        if carry.done || carry.owner == self.owner || self.paths_ok(trash_path, &note, &root).is_err() {
            return;
        }
        let title = if note.title.is_empty() {
            file_name(&note.original_path)
        } else {
            note.title.clone()
        };
        let plan = Carried::from_note(&carry);
        if self
            .apply_carry(&plan, &note.navidrome_id, &title, &title)
            .await
            .is_none()
        {
            return;
        }
        let done = plan.to_note(true, &self.owner);
        if let Err(why) = self.update(trash_path, |note| note.kept_carry = Some(done)) {
            warn!("What the removal of {title} carried could not be marked done in its note: {why}");
        }
    }

    /// After a trash sweep: the cache drops what was under the day folders it deleted and every
    /// path that is gone now (only "not found" counts as gone), then the hourly retry starts, as
    /// its own task, unless the start pass or an earlier retry is still running. Returns without
    /// waiting for it.
    pub async fn after_sweep(self: &Arc<Self>, folders: Vec<String>, stop: CancellationToken) {
        let (moves, restored): (Vec<String>, Vec<String>) = {
            let cache = self.cache.lock();
            (
                cache
                    .moves
                    .values()
                    .flatten()
                    .map(|known| known.key.clone())
                    .collect(),
                cache.restored.iter().cloned().collect(),
            )
        };
        let quarantine = Arc::clone(&self.quarantine);
        let gone = tokio::task::spawn_blocking(move || {
            let under = |path: &str| folders.iter().any(|folder| Path::new(path).starts_with(folder));
            let mut gone: Vec<String> = moves
                .into_iter()
                .filter(|key| under(key) || quarantine.file_state(key) == FileState::Gone)
                .collect();
            gone.extend(restored.into_iter().filter(|trash| {
                under(trash)
                    || quarantine.file_state(&LibraryActionQuarantine::restored_note_path(trash))
                        == FileState::Gone
            }));
            gone
        })
        .await
        .unwrap_or_default();
        {
            let mut cache = self.cache.lock();
            for key in &gone {
                cache.forget(key);
            }
        }
        if self.starting.load(Ordering::SeqCst)
            || self
                .retrying
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return;
        }
        #[cfg(test)]
        self.seams.retries.fetch_add(1, Ordering::SeqCst);
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let _retrying = Running(Arc::clone(&me.retrying));
            tokio::select! {
                _ = stop.cancelled() => {}
                () = me.retry() => {}
            }
        });
    }

    /// The hourly retry: one walk, then side by side another keep-marks' unfinished moves
    /// (one Navidrome could not confirm, too), its moves stopped before their commit point that
    /// a held claim made the start pass skip, and every restored note nobody is working on.
    async fn retry(self: &Arc<Self>) {
        let walk = self.walk_notes().await;
        self.cache.lock().learn(&walk);
        let work = self.leftovers(&walk);
        self.run_leftovers(work, false).await;
    }

    // ---- test stops and holds -------------------------------------------------------------

    #[cfg(test)]
    fn stopped(&self, at: StopAt) -> bool {
        self.seams.stops.lock().remove(&at)
    }

    #[cfg(not(test))]
    fn stopped(&self, _at: StopAt) -> bool {
        false
    }

    #[cfg(test)]
    async fn hold(&self, at: HoldAt) {
        let held = self.seams.holds.lock().remove(&at);
        if let Some((reached, release)) = held {
            let _ = reached.send(());
            let _ = release.await;
        }
    }

    #[cfg(not(test))]
    async fn hold(&self, _at: HoldAt) {}

    /// The next step at `at` ends there, as a server stopped there would.
    #[cfg(test)]
    pub(crate) fn stop_at(&self, at: StopAt) {
        self.seams.stops.lock().insert(at);
    }

    /// Holds the next step at `at` until the test lets it go.
    #[cfg(test)]
    #[allow(
        clippy::disallowed_methods,
        reason = "test harness hold points; the test body holds no gate guard at these waits"
    )]
    pub(crate) fn hold_at(&self, at: HoldAt) -> Held {
        let (reached_tx, reached) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        self.seams.holds.lock().insert(at, (reached_tx, release_rx));
        Held { reached, release }
    }

    /// This keep-marks' owner, as its notes carry it.
    #[cfg(test)]
    pub(crate) fn owner(&self) -> &str {
        &self.owner
    }

    /// Entries in the cache and claims held now.
    #[cfg(test)]
    pub(crate) fn memory(&self) -> (usize, usize) {
        (self.cache.lock().len(), self.working.lock().len())
    }

    /// Hourly retries started.
    #[cfg(test)]
    pub(crate) fn retries(&self) -> usize {
        self.seams.retries.load(Ordering::SeqCst)
    }

    /// Whether an hourly retry is running now.
    #[cfg(test)]
    pub(crate) fn retry_running(&self) -> bool {
        self.retrying.load(Ordering::SeqCst)
    }

    // ---- playlists ------------------------------------------------------------------------

    /// Moves every playlist entry of `from` onto `to`, each in its own place: or only the
    /// places in `only`. Smart and synced playlists are left as they are and named.
    pub async fn rewrite(&self, from: &str, to: &str, only: Option<&[(String, usize)]>) -> Rewrite {
        let mut done = Rewrite::default();
        let Some(playlists) = self.api.list_playlist_kinds().await else {
            if only.is_some_and(|only| !only.is_empty()) {
                done.failed.push("every playlist".to_string());
            }
            return done;
        };
        for playlist in &playlists {
            let wanted: Option<Vec<usize>> = only.map(|only| {
                only.iter()
                    .filter(|(id, _)| *id == playlist.id)
                    .map(|(_, position)| *position)
                    .collect()
            });
            if wanted.as_ref().is_some_and(Vec::is_empty) {
                continue;
            }
            // Every playlist is swapped under its lock; one that holds songs found online has its
            // entries swapped by the held service, each keeping its place and its fallback.
            let held = self.held();
            let guard = match &held {
                Some(held) => match held.lock(&playlist.id).await {
                    Ok(guard) => Some(guard),
                    Err(_) => {
                        done.failed.push(playlist.name.clone());
                        continue;
                    }
                },
                None => None,
            };
            if let (Some(held), Some(guard)) = (&held, &guard)
                && held.is_held(guard)
            {
                match held.swap_library(guard, from, to, wanted.as_deref()).await {
                    Ok(moved) => done
                        .moved
                        .extend(moved.into_iter().map(|position| (playlist.id.clone(), position))),
                    Err(_) => done.failed.push(playlist.name.clone()),
                }
                continue;
            }
            let Ok(Some(tracks)) = self.api.read_all_tracks(&playlist.id).await else {
                if wanted.is_some() {
                    done.failed.push(playlist.name.clone());
                }
                continue;
            };
            let mut positions: Vec<usize> = tracks
                .iter()
                .filter(|track| track.media_file_id == from)
                .filter_map(|track| track.position.trim().parse().ok())
                .collect();
            if let Some(wanted) = &wanted {
                positions.retain(|position| wanted.contains(position));
            }
            if positions.is_empty() {
                continue;
            }
            if !playlist.editable() {
                done.skipped.push(playlist.name.clone());
                continue;
            }
            positions.sort_unstable();
            for position in positions {
                if self.swap_entry(playlist, position, from, to).await {
                    done.moved.push((playlist.id.clone(), position));
                } else {
                    done.failed.push(playlist.name.clone());
                    break;
                }
            }
        }
        done
    }

    /// The entry of `from` at `position` becomes `to`, in the same place: `to` is added at the
    /// end, moved up to `position`, and `from`, one place down now, is removed.
    async fn swap_entry(&self, playlist: &PlaylistKind, position: usize, from: &str, to: &str) -> bool {
        let at = |tracks: &[crate::services::library::library_action_playlist_worker::PlaylistTrackRow],
                  place: usize| {
            tracks
                .iter()
                .find(|track| track.position.trim().parse::<usize>().ok() == Some(place))
                .map(|track| track.media_file_id.clone())
        };
        if !matches!(
            self.api.add_tracks(&playlist.id, &[to.to_string()]).await,
            Ok(true)
        ) {
            return false;
        }
        let Ok(Some(tracks)) = self.api.read_all_tracks(&playlist.id).await else {
            return false;
        };
        let last = tracks
            .iter()
            .filter_map(|track| track.position.trim().parse::<usize>().ok())
            .max()
            .unwrap_or(0);
        if at(&tracks, last).as_deref() != Some(to) {
            return false;
        }
        if last != position && !matches!(self.api.move_track(&playlist.id, last, position).await, Ok(true)) {
            return false;
        }
        let Ok(Some(tracks)) = self.api.read_all_tracks(&playlist.id).await else {
            return false;
        };
        if at(&tracks, position).as_deref() != Some(to) || at(&tracks, position + 1).as_deref() != Some(from)
        {
            return false;
        }
        matches!(
            self.api
                .remove_positions(&playlist.id, &[(position + 1).to_string()])
                .await,
            Ok(true)
        )
    }
}

/// Keep-marks as the library's restore reaches it, through a trait the library knows.
struct KeptUndoOf(Arc<KeepMarks>);

impl KeptUndo for KeptUndoOf {
    fn claim<'a>(&'a self, trash_path: &'a str) -> BoxFuture<'a, Option<KeptClaim>> {
        Box::pin(async move { self.0.claim_for(trash_path).await.map(KeptClaim::new) })
    }

    fn put_back<'a>(
        &'a self,
        trash_path: &'a str,
        claim: KeptClaim,
        username: &'a str,
    ) -> BoxFuture<'a, LibraryEditOutcome> {
        Box::pin(async move {
            let _claim = claim;
            self.0.routed_put_back(trash_path, username).await
        })
    }

    fn hand_back(&self, trash_path: &str) {
        self.0.spawn_hand_back(trash_path.to_string());
    }
}

/// How long after the staged file was made the move's stamp can run: the rename and the stamp
/// follow the staging within the same step.
const STAMP_WITHIN_SECONDS: i64 = 120;

/// Whether the file at a stopped move's place is the moved-in file after its stamp, when the
/// stop came before the stamp was written into the note: the staged file's size, at a whole
/// second the stamp could have given it, which is one second past the marked copy's own time
/// (its trashed file keeps it, since a rename keeps a file's time) or the clock's second, no
/// earlier than the staged file was made and soon after.
fn stamped_by_the_move(now: &FileStamp, aside: &KeptAside, marked: Option<&FileStamp>) -> bool {
    if now.size != aside.staged_size || now.modified_nanos != 0 {
        return false;
    }
    let past_marked = marked.is_some_and(|marked| now.modified_seconds == marked.modified_seconds + 1);
    let staged = aside.staged_modified_seconds;
    past_marked || (staged..=staged + STAMP_WITHIN_SECONDS).contains(&now.modified_seconds)
}

/// What a playlist rewrite leaves for the run's summary, in plain words.
fn rewrite_notes(title: &str, rewrite: &Rewrite) -> Vec<String> {
    let mut notes = Vec::new();
    if !rewrite.skipped.is_empty() {
        notes.push(format!(
            "{} stays as it is in {}: smart and synced playlists cannot be edited.",
            title,
            rewrite.skipped.join(", ")
        ));
    }
    if !rewrite.failed.is_empty() {
        notes.push(format!(
            "Some playlist places of {} could not be moved over, in {}.",
            title,
            rewrite.failed.join(", ")
        ));
    }
    notes
}

/// The hidden copies a move makes beside a song.
const STAGING_PREFIX: &str = ".octo-keep-";

/// Every `.octo-keep-*` file under `root`, removed through `passes`; links are never followed.
pub fn sweep_staging_with_pass(passes: &PassSet, root: &Path) -> Result<usize, GatedFsError> {
    let mut removed = 0;
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let entries = match gated_fs::read_dir(passes, &folder) {
            Ok(entries) => entries,
            Err(err) if err.is_stale() || err.is_needs_gate() => return Err(err),
            Err(err) if err.as_root_file().is_some_and(|e| e.is_lost_disk()) => return Err(err),
            Err(_) => continue,
        };
        for entry in entries {
            let path = folder.join(&entry.name);
            let kind = match entry.kind {
                Some(kind) => kind,
                None => match gated_fs::lstat(passes, &path) {
                    Ok(stat) => stat.kind,
                    Err(err) if err.is_stale() || err.is_needs_gate() => return Err(err),
                    Err(err) if err.as_root_file().is_some_and(|e| e.is_lost_disk()) => return Err(err),
                    Err(_) => continue,
                },
            };
            if kind == EntryKind::Dir {
                folders.push(path);
            } else if kind == EntryKind::File && entry.name.to_string_lossy().starts_with(STAGING_PREFIX) {
                match gated_fs::remove_file(passes, &path) {
                    Ok(()) => removed += 1,
                    Err(err) if err.is_stale() || err.is_needs_gate() => return Err(err),
                    Err(err) if err.as_root_file().is_some_and(|e| e.is_lost_disk()) => return Err(err),
                    Err(e) => warn!("Could not remove {}: {e}", path.display()),
                }
            }
        }
    }
    if removed > 0 {
        info!("Removed {removed} copy(ies) a stopped move left beside songs");
    }
    Ok(removed)
}

/// Test-only helper for sweeping an unrooted temporary directory without a live gate pass.
#[cfg(test)]
pub fn sweep_staging_under(root: &Path) -> usize {
    let _allow = crate::services::gate::UNROOTED.allow(root);
    let mut removed = 0;
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let entries = gated_fs::unrooted_sync(&folder, |path| {
            let mut found = Vec::new();
            for entry in std::fs::read_dir(path)?.flatten() {
                if let Ok(kind) = entry.file_type() {
                    found.push((entry.path(), entry.file_name(), kind.is_dir(), kind.is_file()));
                }
            }
            Ok(found)
        });
        let Ok(entries) = entries else {
            continue;
        };
        for (path, name, is_dir, is_file) in entries {
            if is_dir {
                folders.push(path);
            } else if is_file
                && name.to_string_lossy().starts_with(STAGING_PREFIX)
                && gated_fs::unrooted_remove_file(&path).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

fn aside_sibling_path(path: &Path) -> PathBuf {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    if ext.is_empty() {
        path.with_file_name(format!("{STAGING_PREFIX}back-{}", uuid::Uuid::new_v4().simple()))
    } else {
        path.with_file_name(format!(
            "{STAGING_PREFIX}back-{}.{ext}",
            uuid::Uuid::new_v4().simple()
        ))
    }
}

/// Moves `target_path` aside to a unique sibling before restoring `trash_path`; removes the aside
/// file only once `restore_with_pass` reports `moved == true`, and calls non-replacing
/// `gated_fs::undo_move` on failure or non-lost-disk error, leaving `target_path` untouched if
/// another file already occupies it.
pub fn rollback_target_from_trash(
    passes: &PassSet,
    quarantine: &LibraryActionQuarantine,
    target_path: &Path,
    trash_path: &str,
    music_root: &str,
) -> Result<QuarantineResult, GatedFsError> {
    let aside_path = aside_sibling_path(target_path);
    let aside_receipt = match gated_fs::rename(passes, target_path, &aside_path) {
        Ok(receipt) => Some(receipt),
        Err(err) if err.is_not_found() => None,
        Err(err) => return Err(err),
    };
    let restored = quarantine.restore_with_pass(passes, trash_path, Some(music_root));
    match restored {
        Ok(res) if res.moved => {
            if aside_receipt.is_some() {
                let _ = gated_fs::remove_file(passes, &aside_path);
            }
            Ok(res)
        }
        Ok(res) => {
            if let Some(receipt) = aside_receipt
                && let Err(undo_err) = gated_fs::undo_move(&receipt)
            {
                warn!(
                    "Could not restore staged file back to {} after restore refusal: {undo_err}",
                    target_path.display()
                );
            }
            Ok(res)
        }
        Err(err) => {
            if let Some(receipt) = aside_receipt
                && !err.as_root_file().is_some_and(RootFileError::is_lost_disk)
                && let Err(undo_err) = gated_fs::undo_move(&receipt)
            {
                warn!(
                    "Could not restore staged file back to {} after restore error: {undo_err}",
                    target_path.display()
                );
            }
            Err(err)
        }
    }
}

fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map_or_else(|| path.to_string(), |name| name.to_string_lossy().into_owned())
}

/// Whether a step's tag names are all ones a fix may write, apart from `from` and
/// `unratedOnly`.
pub fn unknown_tag(tags: &IndexMap<String, String>) -> Option<&str> {
    tags.keys()
        .map(String::as_str)
        .filter(|key| *key != "from" && *key != UNRATED_ONLY)
        .find(|key| song_tag_fields::canonical(key).is_none() || is_blank(key))
}

#[cfg(test)]
impl KeepMarks {
    /// The policy a music app's request has, over the settings as they are now.
    pub(crate) fn app_policy(&self, user: Option<&str>) -> LibraryActionPolicy {
        LibraryActionPolicy::for_run(
            &RunCaller::App {
                user: user.map(str::to_string),
            },
            &self.settings.current().library_actions,
        )
    }

    pub(crate) async fn app_carry(
        &self,
        from: &str,
        title: &str,
        into: &str,
        from_marks: &[ReaderMarks],
        trash_path: Option<&str>,
    ) {
        self.carry(from, title, into, from_marks, trash_path, &self.app_policy(None))
            .await
    }

    pub(crate) async fn app_move_sound(
        &self,
        target_id: &str,
        audio_id: &str,
        user: &str,
        tags: &IndexMap<String, String>,
    ) -> FixAnswer {
        self.move_sound(target_id, audio_id, user, tags, &self.app_policy(Some(user)))
            .await
    }

    pub(crate) async fn app_move_back(self: &Arc<Self>, target_id: &str, user: &str) -> FixAnswer {
        self.move_back(target_id, user, &self.app_policy(Some(user)))
            .await
    }
}

#[cfg(test)]
#[path = "keep_marks_tests.rs"]
mod tests;
