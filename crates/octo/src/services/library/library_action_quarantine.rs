//! The library action trash, and the `<file>.octo-action.json` manifest beside each quarantined
//! file.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use lofty::config::ParseOptions;
use octo_core::common::PathHelper;
use octo_core::common::layout::is_audio_extension;
use octo_core::json::datetime;
use octo_core::settings::{LibraryAction, SettingsStore};
use parking_lot::{Condvar, Mutex, MutexGuard};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use super::ResolvedSongFile;
use super::kept_notes::{KeptAside, KeptCarry, KeptMove, NotePart};
use super::library_action_journal::{LibraryActionJournal, action_name};
use super::navidrome_song_path_resolver::{get_full_path, is_inside};
use crate::services::gate::library_read::with_file_lock;
use crate::services::gate::{
    GatedFsError, OsErrno, PassSet, RootFileError, UNROOTED, UnrootedGuard, gated_fs, kept_words,
};
use crate::services::local::LocalSongMapping;
use crate::services::state_file;

/// A move into or out of the trash. A restore answers the outside-song mappings the removal
/// dropped, for the library to have again.
#[derive(Debug, Clone, PartialEq)]
pub struct QuarantineResult {
    pub moved: bool,
    pub quarantine_path: Option<String>,
    pub error: Option<String>,
    pub mappings: Option<Vec<LocalSongMapping>>,
}

impl QuarantineResult {
    fn moved(path: String) -> Self {
        QuarantineResult {
            moved: true,
            quarantine_path: Some(path),
            error: None,
            mappings: None,
        }
    }

    fn refused(error: impl Into<String>) -> Self {
        QuarantineResult {
            moved: false,
            quarantine_path: None,
            error: Some(error.into()),
            mappings: None,
        }
    }
}

/// What one sweep deleted for good: how many files, the Navidrome ids their notes named, each day
/// folder it removed, and what it could not read or remove.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Swept {
    pub files: i32,
    pub navidrome_ids: Vec<String>,
    /// The full path of each day folder deleted.
    pub folders: Vec<String>,
    /// Why a trash folder could not be read or swept, one line each.
    pub failed: Vec<String>,
}

/// What is written next to a quarantined file so a restore works without the journal. Its
/// `Action` is the enum's name. Sidecars are the song's own files that went with it (its
/// lyrics), put back with it; Mappings the outside songs Octo knew the file as, which a removal
/// forgets and a restore puts back.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct QuarantineManifest {
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub original_path: String,
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub navidrome_id: String,
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub action: String,
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub username: String,
    #[serde(default = "datetime::min_value", with = "datetime::utc")]
    pub at_utc: DateTime<Utc>,
    /// The song's own files that went to the trash with it (its lyrics), put back with it.
    #[serde(default)]
    pub sidecars: Option<Vec<QuarantinedSidecar>>,
    /// The outside songs Octo knew the file as, which a removal forgets and a restore puts back.
    #[serde(default)]
    pub mappings: Option<Vec<LocalSongMapping>>,
    /// The song's title, artist and album when it went, so the trash can list it without the
    /// journal. Empty on notes written before they were kept.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub artist: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub album: String,
    /// For a replacement: the file that took the trashed one's place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revealed_path: Option<String>,
    /// What this copy's removal carried onto the copy that stays, so a restore takes it off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_carry: Option<KeptCarry>,
    /// On the best-sounding copy of a move: the move, so Put back can undo it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_move: Option<KeptMove>,
    /// On the marked copy of a move: the move set it aside.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_aside: Option<KeptAside>,
    /// The library action identifier (`act-<uuid>`) that moved this file, so startup recovery
    /// can match a quarantined file to its action even if the journal save was lost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    /// Target path a replacement is about to rename into place, written before the rename so a
    /// restart before the journal records `RevealedPath` still recognizes the completed swap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revealing_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_id: Option<String>,
    /// Every field this build does not know, written back as it was read.
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

/// A file of the song's own that went to the trash with it: where it was, and where it waits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct QuarantinedSidecar {
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub original_path: String,
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub quarantine_path: String,
}

/// Moves a verified file out of the library instead of deleting it.
///
/// Nothing in library actions deletes a file except the retention sweep. These actions delete
/// files Octo did NOT create, on one tap in a music client with no confirmation dialog, and the
/// whole point of the feature is that the user is correcting a mistake, which means they can make
/// one.
///
/// This is where DiscardRejectedDownload's philosophy is reconciled rather than contradicted.
/// That guard refuses to delete anything created before the attempt started, because its input
/// is a GUESS: ResolveLocalPath matches on leaf name and approximate size. Here the user has
/// pointed at a specific track, so a creation-time guard would break the feature's purpose. The
/// invariant underneath still holds: never act on a path you inferred rather than proved. That
/// is discharged by the resolver's byte-size check, which is strictly stronger than
/// DiscardRejectedDownload's own approximate-size matching, plus quarantine instead of delete,
/// which makes getting it wrong recoverable rather than terminal.
pub struct LibraryActionQuarantine {
    /// The library action settings: the folder and the retention are read at use.
    settings: Arc<SettingsStore>,
    /// Held from one note's read to its write, so two changes to one note never lose one.
    notes_lock: Mutex<()>,
    /// The trash paths whose notes are written while their files have not moved yet.
    moving: Mutex<HashSet<String>>,
    /// Every trash folder name used, and the file the list is kept in.
    folders: Mutex<TrashFolders>,
    /// One entry per note in the music folder's trash, once a fill has begun.
    index: Mutex<NoteIndex>,
    /// Whether a fill is walking, and how many have ended.
    fill: Mutex<FillState>,
    fill_ended: Condvar,
    /// What has been warned about once: notes whose paths failed their check, unreadable notes,
    /// day folders left by the sweep.
    warned: Mutex<HashSet<String>>,
    #[cfg(test)]
    seams: tests::Seams,
}

/// The trash folder names used, today's included, and where they are kept.
#[derive(Default)]
struct TrashFolders {
    file: Option<PathBuf>,
    _unrooted: Option<UnrootedGuard<'static>>,
    names: Vec<String>,
    loaded: bool,
    /// The kept list could not be read, so it is never written over.
    broken: bool,
}

/// The note index: its entries by trash path, and what changed while a fill walked.
#[derive(Default)]
struct NoteIndex {
    filled: bool,
    filling: bool,
    entries: HashMap<String, TrashedNote>,
    changes: Vec<IndexChange>,
}

enum IndexChange {
    Put(Box<TrashedNote>),
    Gone(String),
    GoneUnder(String),
}

#[derive(Default)]
struct FillState {
    running: bool,
    ended: u64,
}

/// One note in the music folder's trash, as the trash list reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct TrashedNote {
    pub trash_path: String,
    pub original_path: String,
    pub navidrome_id: String,
    pub action: String,
    pub username: String,
    pub at_utc: DateTime<Utc>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub revealed_path: Option<String>,
    pub has_carry: bool,
    pub has_move: bool,
    pub has_aside: bool,
    pub fix_id: Option<String>,
    /// The note file's size and modified time when this entry was read from it.
    note_stamp: Option<(u64, SystemTime)>,
}

impl TrashedNote {
    fn of(trash_path: &str, note: &QuarantineManifest) -> Self {
        TrashedNote {
            trash_path: trash_path.to_string(),
            original_path: note.original_path.clone(),
            navidrome_id: note.navidrome_id.clone(),
            action: note.action.clone(),
            username: note.username.clone(),
            at_utc: note.at_utc,
            title: note.title.clone(),
            artist: note.artist.clone(),
            album: note.album.clone(),
            revealed_path: note.revealed_path.clone(),
            has_carry: note.kept_carry.is_some(),
            has_move: note.kept_move.is_some(),
            has_aside: note.kept_aside.is_some(),
            fix_id: note.fix_id.clone(),
            note_stamp: None,
        }
    }
}

/// What `symlink_metadata` says of a path. Only NotFound counts as gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileState {
    There { is_dir: bool, is_link: bool },
    Gone,
    Unreadable(String),
}

/// A note the start walk found: the trashed file's path (for a restored note, its old one), and
/// the note.
#[derive(Debug, Clone, PartialEq)]
pub struct FoundNote {
    pub trash_path: String,
    pub note: QuarantineManifest,
}

/// What one walk of the music folder's trash found for keep-marks.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct KeptWalk {
    /// Every note carrying a keep-marks part: a carry, a move or a copy a move set aside.
    pub notes: Vec<FoundNote>,
    /// Every restored note.
    pub restored: Vec<FoundNote>,
}

/// Holds a trash path in `moving` from before its note is written until its file has moved.
struct Moving<'a> {
    set: &'a Mutex<HashSet<String>>,
    path: String,
}

impl<'a> Moving<'a> {
    fn hold(set: &'a Mutex<HashSet<String>>, path: &str) -> Self {
        set.lock().insert(path.to_string());
        Moving {
            set,
            path: path.to_string(),
        }
    }
}

impl Drop for Moving<'_> {
    fn drop(&mut self) {
        self.set.lock().remove(&self.path);
    }
}

/// Ends a fill on any way out, waking every caller that waits for it.
struct FillEnded<'a>(&'a LibraryActionQuarantine);

impl Drop for FillEnded<'_> {
    fn drop(&mut self) {
        {
            let mut index = self.0.index.lock();
            index.filling = false;
            index.changes.clear();
        }
        let mut fill = self.0.fill.lock();
        fill.running = false;
        fill.ended += 1;
        self.0.fill_ended.notify_all();
    }
}

impl LibraryActionQuarantine {
    pub const MANIFEST_SUFFIX: &'static str = ".octo-action.json";
    /// The note of a copy that came back with undo work left, beside its old trash path.
    pub const RESTORED_SUFFIX: &'static str = ".octo-restored.json";

    pub fn new(settings: Arc<SettingsStore>) -> Self {
        LibraryActionQuarantine {
            settings,
            notes_lock: Mutex::new(()),
            moving: Mutex::new(HashSet::new()),
            folders: Mutex::new(TrashFolders::default()),
            index: Mutex::new(NoteIndex::default()),
            fill: Mutex::new(FillState::default()),
            fill_ended: Condvar::new(),
            warned: Mutex::new(HashSet::new()),
            #[cfg(test)]
            seams: tests::Seams::default(),
        }
    }

    /// Keeps the list of every trash folder name used in `path`, so trash left in a folder an
    /// earlier setting named is still listed, restored and swept. Without it the list lives in
    /// memory only.
    pub fn with_trash_folders_file(self, path: PathBuf) -> Self {
        let dir = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(&path);
        let guard = UNROOTED.allow(dir);
        let mut folders = self.folders.lock();
        folders.file = Some(path);
        folders._unrooted = Some(guard);
        drop(folders);
        self
    }

    /// Every trash folder name in use or used before, today's first. Reading records nothing: a
    /// name is recorded only once a removal makes its day folder under it.
    pub fn trash_folder_names(&self) -> Vec<String> {
        let today = self.trash_folder_name();
        let folders = self.loaded_folders();
        let mut names = vec![today.clone()];
        names.extend(folders.names.iter().filter(|name| **name != today).cloned());
        names
    }

    /// The trash folder name the setting names now.
    fn trash_folder_name(&self) -> String {
        self.settings
            .current()
            .library_actions
            .effective_quarantine_directory()
    }

    /// The trash folder names that hold trash under `music_root`: today's, and each earlier name
    /// whose folder holds a day folder with an Octo note in it. An earlier name whose folder holds
    /// none is an ordinary library folder.
    fn trash_folders_in_use(&self, music_root: &str) -> Vec<String> {
        let mut names = self.trash_folder_names().into_iter();
        let today = names.next();
        today
            .into_iter()
            .chain(names.filter(|name| holds_octo_trash(Path::new(&combine(music_root, name)))))
            .collect()
    }

    /// The kept list of trash folder names, read the first time. A kept list that cannot be read
    /// is warned about once and never written over.
    fn loaded_folders(&self) -> MutexGuard<'_, TrashFolders> {
        let mut folders = self.folders.lock();
        if !folders.loaded {
            folders.loaded = true;
            if let Some(path) = folders.file.clone() {
                match read_folder_names(&path) {
                    Ok(names) => folders.names = names,
                    Err(e) => {
                        folders.broken = true;
                        warn!(
                            "Trash: could not read {} ({e}), so only today's trash folder is read.",
                            path.display()
                        );
                    }
                }
            }
        }
        folders
    }

    /// Records `name` in the kept list, once.
    fn record_trash_folder(&self, name: &str) {
        let mut folders = self.loaded_folders();
        if folders.names.iter().any(|kept| kept == name) {
            return;
        }
        folders.names.push(name.to_string());
        if let (Some(path), false) = (folders.file.clone(), folders.broken) {
            let text = octo_core::json::to_string(&folders.names);
            if let Err(e) = gated_fs::unrooted_sync(&path, |p| state_file::write_atomic(p, text.as_bytes())) {
                warn!(
                    "Trash: could not save the trash folder list to {} ({e}).",
                    path.display()
                );
            }
        }
    }

    /// Each trash folder under `music_root` that is a folder or a link to one, today's first.
    pub fn trash_roots(&self, music_root: &str) -> Vec<String> {
        self.trash_folder_names()
            .into_iter()
            .map(|name| combine(music_root, &name))
            .filter(|folder| std::fs::metadata(folder).is_ok_and(|meta| meta.is_dir()))
            .collect()
    }

    pub fn root_for(&self, music_root: &str) -> String {
        combine(
            music_root,
            &self
                .settings
                .current()
                .library_actions
                .effective_quarantine_directory(),
        )
    }

    /// Files beside a song that belong to it alone, by its name: the lyrics Octo writes (.lrc,
    /// .txt) and the other lyrics files players read. Never a folder's cover, which the album
    /// shares.
    pub const SIDECAR_EXTENSIONS: [&'static str; 7] =
        [".lrc", ".txt", ".ttml", ".elrc", ".srt", ".yaml", ".yml"];

    /// The song's own sidecars: files with its name and a lyrics extension. None while another
    /// audio file of the same name stays beside it (a second copy in another format), since the
    /// lyrics are that copy's too.
    pub fn sidecars_of(audio_path: &str) -> Vec<String> {
        let folder = directory_name(audio_path);
        if folder.is_empty() || !Path::new(&folder).is_dir() {
            return Vec::new();
        }
        let stem = file_name_without_extension(audio_path);
        let Ok(entries) = std::fs::read_dir(&folder) else {
            return Vec::new();
        };
        let named: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| !kind.is_dir()))
            .map(|entry| combine(&folder, &entry.file_name().to_string_lossy()))
            .filter(|path| file_name_without_extension(path) == stem)
            .collect();
        if named
            .iter()
            .any(|path| path != audio_path && is_audio_extension(&extension_of(path)))
        {
            return Vec::new();
        }
        named
            .into_iter()
            .filter(|path| {
                Self::SIDECAR_EXTENSIONS
                    .iter()
                    .any(|lyrics| octo_core::common::dotnet::eq_ignore_case(lyrics, &extension_of(path)))
            })
            .collect()
    }

    /// Move a verified file into quarantine, preserving its layout underneath so a restore is a
    /// straight copy back. The song's sidecars stay where they are.
    #[cfg(test)]
    pub fn move_file(
        &self,
        file: &ResolvedSongFile,
        music_root: &str,
        action: LibraryAction,
        username: &str,
    ) -> QuarantineResult {
        self.move_file_with_part(file, music_root, action, username, false, None)
    }

    /// [`Self::move_file`]; with `with_sidecars`, the song's own lyrics files go with it, named
    /// after its place in the trash; one that cannot move stays, and is logged.
    #[cfg(test)]
    pub fn move_file_with_sidecars(
        &self,
        file: &ResolvedSongFile,
        music_root: &str,
        action: LibraryAction,
        username: &str,
        with_sidecars: bool,
    ) -> QuarantineResult {
        self.move_file_with_part(file, music_root, action, username, with_sidecars, None)
    }

    /// [`Self::move_file_with_sidecars`], with a keep-marks part in the note. The note is written
    /// before the file moves. With a part, a note that cannot be written refuses the move and
    /// nothing has moved; without one, the move goes on as before, its note missing.
    #[cfg(test)]
    pub fn move_file_with_part(
        &self,
        file: &ResolvedSongFile,
        music_root: &str,
        action: LibraryAction,
        username: &str,
        with_sidecars: bool,
        part: Option<NotePart>,
    ) -> QuarantineResult {
        match self.try_move(file, music_root, action, username, with_sidecars, part) {
            Ok(result) => result,
            Err(e) => {
                warn!("Library action could not quarantine {}: {e}", file.absolute_path);
                QuarantineResult::refused(e.to_string())
            }
        }
    }

    /// Pass-gated [`Self::move_file`], optionally stamping `action_id` on the quarantine note.
    pub fn move_file_with_pass(
        &self,
        passes: &PassSet,
        file: &ResolvedSongFile,
        music_root: &str,
        action: LibraryAction,
        username: &str,
        action_id: Option<&str>,
    ) -> Result<QuarantineResult, GatedFsError> {
        self.move_file_with_part_with_pass(passes, file, music_root, action, username, false, None, action_id)
    }

    /// Pass-gated [`Self::move_file_with_sidecars`], optionally stamping `action_id` on the
    /// quarantine note.
    #[allow(clippy::too_many_arguments)]
    pub fn move_file_with_sidecars_with_pass(
        &self,
        passes: &PassSet,
        file: &ResolvedSongFile,
        music_root: &str,
        action: LibraryAction,
        username: &str,
        with_sidecars: bool,
        action_id: Option<&str>,
    ) -> Result<QuarantineResult, GatedFsError> {
        self.move_file_with_part_with_pass(
            passes,
            file,
            music_root,
            action,
            username,
            with_sidecars,
            None,
            action_id,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn move_file_with_fix_id_with_pass(
        &self,
        passes: &PassSet,
        file: &ResolvedSongFile,
        music_root: &str,
        action: LibraryAction,
        username: &str,
        with_sidecars: bool,
        action_id: Option<&str>,
        fix_id: Option<&str>,
    ) -> Result<QuarantineResult, GatedFsError> {
        match self.try_move_with_pass(
            passes,
            file,
            music_root,
            action,
            username,
            with_sidecars,
            None,
            action_id,
            fix_id,
        ) {
            Ok(result) => Ok(result),
            Err(err) if is_gate_or_lost_disk(&err) => Err(err),
            Err(err) => {
                warn!(
                    "Library action could not quarantine {}: {err}",
                    file.absolute_path
                );
                Ok(QuarantineResult::refused(err.to_string()))
            }
        }
    }

    /// Pass-gated [`Self::move_file_with_part`]. Stale passes, missing target passes, and
    /// lost-disk errors propagate as `Err(GatedFsError)`; disk-answered errors return
    /// `Ok(QuarantineResult::refused(...))`.
    #[allow(clippy::too_many_arguments)]
    pub fn move_file_with_part_with_pass(
        &self,
        passes: &PassSet,
        file: &ResolvedSongFile,
        music_root: &str,
        action: LibraryAction,
        username: &str,
        with_sidecars: bool,
        part: Option<NotePart>,
        action_id: Option<&str>,
    ) -> Result<QuarantineResult, GatedFsError> {
        match self.try_move_with_pass(
            passes,
            file,
            music_root,
            action,
            username,
            with_sidecars,
            part,
            action_id,
            None,
        ) {
            Ok(result) => Ok(result),
            Err(err) if is_gate_or_lost_disk(&err) => Err(err),
            Err(err) => {
                warn!(
                    "Library action could not quarantine {}: {err}",
                    file.absolute_path
                );
                Ok(QuarantineResult::refused(err.to_string()))
            }
        }
    }

    /// Pass-gated [`Self::sidecars_of`].
    pub fn sidecars_of_with_pass(passes: &PassSet, audio_path: &str) -> Result<Vec<String>, GatedFsError> {
        let folder = directory_name(audio_path);
        if folder.is_empty() || !gated_fs::is_dir(passes, &folder)? {
            return Ok(Vec::new());
        }
        let stem = file_name_without_extension(audio_path);
        let entries = match gated_fs::read_dir(passes, &folder) {
            Ok(entries) => entries,
            Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
            Err(_) => return Ok(Vec::new()),
        };
        let mut named: Vec<String> = Vec::new();
        for entry in entries {
            let path = combine(&folder, &entry.name.to_string_lossy());
            if file_name_without_extension(&path) != stem {
                continue;
            }
            if entry_kind_with_pass(passes, entry.kind, &path)? == Some(crate::services::gate::EntryKind::Dir)
            {
                continue;
            }
            named.push(path);
        }
        if named
            .iter()
            .any(|path| path != audio_path && is_audio_extension(&extension_of(path)))
        {
            return Ok(Vec::new());
        }
        Ok(named
            .into_iter()
            .filter(|path| {
                Self::SIDECAR_EXTENSIONS
                    .iter()
                    .any(|lyrics| octo_core::common::dotnet::eq_ignore_case(lyrics, &extension_of(path)))
            })
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    fn try_move_with_pass(
        &self,
        passes: &PassSet,
        file: &ResolvedSongFile,
        music_root: &str,
        action: LibraryAction,
        username: &str,
        with_sidecars: bool,
        part: Option<NotePart>,
        action_id: Option<&str>,
        fix_id: Option<&str>,
    ) -> Result<QuarantineResult, GatedFsError> {
        if let Some(refused) = self.outside_with_pass(passes, &file.absolute_path, music_root)? {
            return Ok(QuarantineResult::refused(refused));
        }
        let relative = get_relative_path(&get_full_path(music_root), &get_full_path(&file.absolute_path));
        let sidecars = if with_sidecars {
            Self::sidecars_of_with_pass(passes, &file.absolute_path)?
        } else {
            Vec::new()
        };

        let trash_name = self.trash_folder_name();
        let destination = combine(
            &combine(
                &combine(music_root, &trash_name),
                &Utc::now().format("%Y-%m-%d").to_string(),
            ),
            &relative,
        );
        if let Some(parent) = Path::new(&destination)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            let _ = gated_fs::create_dir_all(passes, parent)?;
        }
        self.record_trash_folder(&trash_name);
        let destination = unique_with_pass(passes, &destination)?;

        let mut planned = Vec::new();
        for sidecar in sidecars {
            let candidate = QuarantinedSidecar {
                quarantine_path: combine(
                    &directory_name(&destination),
                    &format!(
                        "{}{}",
                        file_name_without_extension(&destination),
                        extension_of(&sidecar)
                    ),
                ),
                original_path: sidecar,
            };
            if self
                .outside_with_pass(passes, &candidate.original_path, music_root)?
                .is_none()
                && !gated_fs::is_file(passes, &candidate.quarantine_path)?
            {
                planned.push(candidate);
            }
        }

        let with_part = part.is_some();
        let mut note = QuarantineManifest {
            original_path: file.absolute_path.clone(),
            navidrome_id: file.navidrome_id.clone(),
            action: action_name(action).to_string(),
            username: username.to_string(),
            at_utc: Utc::now(),
            sidecars: (!planned.is_empty()).then(|| planned.clone()),
            mappings: None,
            title: file.title.clone(),
            artist: file.artist.clone(),
            album: file.album.clone(),
            action_id: action_id.map(str::to_string),
            fix_id: fix_id.map(str::to_string),
            ..Default::default()
        };
        match part {
            Some(NotePart::Aside(aside)) => note.kept_aside = Some(aside),
            Some(NotePart::Move(kept)) => note.kept_move = Some(kept),
            None => {}
        }

        let _moving = Moving::hold(&self.moving, &destination);
        let written = {
            let _held = self.notes_lock.lock();
            self.write_note_with_pass(passes, &destination, &note)
        };
        if let Err(err) = written {
            if is_gate_or_lost_disk(&err) {
                return Err(err);
            }
            if with_part {
                return Ok(QuarantineResult::refused(format!(
                    "Octo could not write its note ({err})"
                )));
            }
            warn!("Library action could not write a quarantine manifest: {err}");
        }
        if self.hook_after_note_write() {
            return Ok(QuarantineResult::refused("stopped after the note was written"));
        }

        if let Err(err) = self.hook_file_move() {
            self.drop_note_with_pass(passes, &destination);
            return Ok(QuarantineResult::refused(err.to_string()));
        }
        match self.move_new_with_pass(passes, &file.absolute_path, &destination, file.size_bytes) {
            Ok(None) => {}
            Ok(Some(refused)) => {
                self.drop_note_with_pass(passes, &destination);
                return Ok(QuarantineResult::refused(refused));
            }
            Err(err) => {
                if !is_gate_or_lost_disk(&err) {
                    self.drop_note_with_pass(passes, &destination);
                }
                return Err(err);
            }
        }
        for sidecar in &planned {
            self.move_sidecar_with_pass(
                passes,
                &sidecar.original_path,
                &sidecar.quarantine_path,
                music_root,
            )?;
        }

        info!(
            "Library action {} by {username}: quarantined {} -> {destination}",
            action_name(action),
            file.absolute_path
        );
        Ok(QuarantineResult::moved(destination))
    }

    fn outside_with_pass(
        &self,
        passes: &PassSet,
        path: &str,
        music_root: &str,
    ) -> Result<Option<&'static str>, GatedFsError> {
        if path.is_empty() {
            return Ok(Some("the file's path cannot be read"));
        }
        let full = get_full_path(path);
        if !is_inside(&full, music_root) {
            return Ok(Some("the file is not under the music root"));
        }
        if self
            .trash_folders_in_use_with_pass(passes, music_root)?
            .iter()
            .any(|name| is_inside(&full, &combine(music_root, name)))
        {
            return Ok(Some("the file is in the trash already"));
        }
        match gated_fs::lstat(passes, &full) {
            Ok(stat) if stat.is_symlink() => Ok(Some("the file is a link, not a song file")),
            Ok(_) => Ok(None),
            Err(err) if err.is_not_found() => Ok(None),
            Err(err) if is_gate_or_lost_disk(&err) => Err(err),
            Err(_) => Ok(None),
        }
    }

    fn trash_folders_in_use_with_pass(
        &self,
        passes: &PassSet,
        music_root: &str,
    ) -> Result<Vec<String>, GatedFsError> {
        let mut names = self.trash_folder_names().into_iter();
        let mut in_use = Vec::new();
        if let Some(today) = names.next() {
            in_use.push(today);
        }
        for name in names {
            let folder = PathBuf::from(combine(music_root, &name));
            if holds_octo_trash_with_pass(passes, &folder)? {
                in_use.push(name);
            }
        }
        Ok(in_use)
    }

    fn move_new_with_pass(
        &self,
        passes: &PassSet,
        from: &str,
        to: &str,
        length: i64,
    ) -> Result<Option<&'static str>, GatedFsError> {
        if gated_fs::exists(passes, to)? {
            return Err(GatedFsError::UnrootedIo {
                op: "move_new_with_pass",
                path: PathBuf::from(to),
                source: io::Error::new(io::ErrorKind::AlreadyExists, format!("{to} already exists")),
            });
        }
        let rename_res = match self.hook_rename(from) {
            Some(refused) => Err(GatedFsError::UnrootedIo {
                op: "hook_rename",
                path: PathBuf::from(from),
                source: refused,
            }),
            None => gated_fs::rename(passes, from, to).map(|_| ()),
        };
        let Err(moving) = rename_res else {
            return Ok(None);
        };
        if is_gate_or_lost_disk(&moving) {
            return Err(moving);
        }
        let is_perm = moving
            .as_root_file()
            .is_some_and(|e| matches!(e.errno, OsErrno::Perm | OsErrno::Acces))
            || matches!(
                &moving,
                GatedFsError::UnrootedIo { source, .. }
                    if source.kind() == io::ErrorKind::PermissionDenied
            );
        if is_perm {
            return Err(moving);
        }
        // Across devices: copy through passes, confirm exact length, then remove source. Roll
        // back the copy by receipt so a moved lease_epoch still removes the incomplete copy.
        let (_, copied_made) = with_file_lock(from, || gated_fs::copy(passes, from, to))?;
        let copied_len = match gated_fs::stat(passes, to) {
            Ok(stat) => stat.len() as i64,
            Err(err) => {
                if !is_gate_or_lost_disk(&err) {
                    let _ = gated_fs::undo_create(&copied_made);
                }
                return Err(err);
            }
        };
        if copied_len != length {
            let _ = gated_fs::undo_create(&copied_made);
            return Ok(Some("the copy did not match the original's size"));
        }
        if let Err(removing) = gated_fs::remove_file(passes, from) {
            if !is_gate_or_lost_disk(&removing) {
                let _ = gated_fs::undo_create(&copied_made);
            }
            return Err(removing);
        }
        Ok(None)
    }

    fn move_new_as_is_with_pass(
        &self,
        passes: &PassSet,
        from: &str,
        to: &str,
    ) -> Result<Option<&'static str>, GatedFsError> {
        let length = gated_fs::stat(passes, from)?.len() as i64;
        self.move_new_with_pass(passes, from, to, length)
    }

    fn move_sidecar_with_pass(
        &self,
        passes: &PassSet,
        from: &str,
        to: &str,
        music_root: &str,
    ) -> Result<bool, GatedFsError> {
        if let Some(refused) = self.outside_with_pass(passes, from, music_root)? {
            info!("Library action left {from} where it is: {refused}");
            return Ok(false);
        }
        if gated_fs::is_file(passes, to)? || !self.hook_sidecar_move(from) {
            return Ok(false);
        }
        match self.move_new_as_is_with_pass(passes, from, to) {
            Ok(None) => Ok(true),
            Ok(Some(_)) => Ok(false),
            Err(err) if is_gate_or_lost_disk(&err) => Err(err),
            Err(err) => {
                warn!("Library action could not move {from} with its song: {err}");
                Ok(false)
            }
        }
    }

    fn write_note_with_pass(
        &self,
        passes: &PassSet,
        trash_path: &str,
        note: &QuarantineManifest,
    ) -> Result<(), GatedFsError> {
        let path = note_path(trash_path);
        let text = octo_core::json::to_string(note);
        match self.hook_note_write(trash_path, note) {
            Ok(true) => {
                let _ = gated_fs::write(passes, state_file::temp_path(Path::new(&path)), text.as_bytes())?;
                return Err(GatedFsError::UnrootedIo {
                    op: "write_note_with_pass",
                    path: PathBuf::from(&path),
                    source: io::Error::other("the note's temporary file was not renamed"),
                });
            }
            Ok(false) => {}
            Err(err) => {
                return Err(GatedFsError::UnrootedIo {
                    op: "write_note_with_pass",
                    path: PathBuf::from(&path),
                    source: err,
                });
            }
        }
        let _ = gated_fs::write_atomic(passes, &path, text.as_bytes())?;
        self.index_put(trash_path, note);
        Ok(())
    }

    fn drop_note_with_pass(&self, passes: &PassSet, trash_path: &str) {
        let _held = self.notes_lock.lock();
        let _ = gated_fs::remove_file(passes, note_path(trash_path));
        self.index_gone(trash_path);
    }

    /// Pass-gated [`Self::read_note`].
    pub fn read_note_with_pass(
        &self,
        passes: &PassSet,
        trash_path: &str,
    ) -> Result<Result<Option<QuarantineManifest>, String>, GatedFsError> {
        read_note_file_with_pass(passes, &note_path(trash_path))
    }

    /// Pass-gated [`Self::record_mappings`].
    pub fn record_mappings_with_pass(
        &self,
        passes: &PassSet,
        quarantine_path: &str,
        mappings: &[LocalSongMapping],
    ) -> Result<(), GatedFsError> {
        if mappings.is_empty() {
            return Ok(());
        }
        let _held = self.notes_lock.lock();
        let Ok(Some(mut manifest)) = self.read_note_with_pass(passes, quarantine_path)? else {
            return Ok(());
        };
        manifest.mappings = Some(mappings.to_vec());
        match self.write_note_with_pass(passes, quarantine_path, &manifest) {
            Ok(()) => Ok(()),
            Err(err) if is_gate_or_lost_disk(&err) => Err(err),
            Err(err) => {
                warn!("Library action could not write a quarantine manifest: {err}");
                Ok(())
            }
        }
    }

    /// Records the replacement's planned reveal destination in the quarantined original's note
    /// through `passes` before the replacement renames into place.
    pub fn write_revealing_to_with_pass(
        &self,
        passes: &PassSet,
        trash_path: &str,
        target: &str,
    ) -> Result<(), GatedFsError> {
        let _held = self.notes_lock.lock();
        let Ok(Some(mut manifest)) = self.read_note_with_pass(passes, trash_path)? else {
            return Ok(());
        };
        manifest.revealing_to = Some(target.to_string());
        self.write_note_with_pass(passes, trash_path, &manifest)
    }

    /// Pass-gated [`Self::update_note`].
    pub fn update_note_with_pass(
        &self,
        passes: &PassSet,
        trash_path: &str,
        change: impl FnOnce(&mut QuarantineManifest),
    ) -> Result<Result<(), String>, GatedFsError> {
        let _held = self.notes_lock.lock();
        match gated_fs::lstat(passes, trash_path) {
            Ok(_) => {}
            Err(err) if err.is_not_found() => {
                return Ok(Err("the file is no longer in the trash".to_string()));
            }
            Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
            Err(err) => return Ok(Err(format!("could not read {trash_path} ({err})"))),
        }
        let mut note = match self.read_note_with_pass(passes, trash_path)? {
            Ok(Some(note)) => note,
            Ok(None) => return Ok(Err("it has no note".to_string())),
            Err(why) => return Ok(Err(why)),
        };
        self.hook_update_read();
        change(&mut note);
        match self.write_note_with_pass(passes, trash_path, &note) {
            Ok(()) => Ok(Ok(())),
            Err(err) if is_gate_or_lost_disk(&err) => Err(err),
            Err(err) => Ok(Err(err.to_string())),
        }
    }

    /// Pass-gated [`Self::restore`].
    pub fn restore_with_pass(
        &self,
        passes: &PassSet,
        quarantine_path: &str,
        music_root: Option<&str>,
    ) -> Result<QuarantineResult, GatedFsError> {
        if !gated_fs::is_file(passes, quarantine_path)? {
            return Ok(QuarantineResult::refused("the quarantined file is gone"));
        }
        let manifest = match self.read_note_with_pass(passes, quarantine_path)? {
            Ok(Some(manifest)) => manifest,
            Ok(None) | Err(_) => {
                return Ok(QuarantineResult::refused(
                    "no manifest, so the original path is unknown",
                ));
            }
        };
        if let Some(root) = music_root
            && !is_inside(&get_full_path(&manifest.original_path), root)
        {
            return Ok(QuarantineResult::refused(
                "its old place is not under the music root",
            ));
        }
        if let Some(root) = music_root
            && let Err(refused) = self
                .trash_path_ok(quarantine_path, root)
                .and_then(|()| self.library_path_ok(&manifest.original_path, root))
        {
            self.warn_once(quarantine_path, &refused);
            return Ok(QuarantineResult::refused(refused));
        }
        if gated_fs::is_file(passes, &manifest.original_path)? {
            return Ok(QuarantineResult::refused(
                "something already exists at the original path",
            ));
        }
        if twin_on_the_way_with_pass(passes, &manifest.original_path)? {
            return Ok(QuarantineResult::refused(
                "something of the same name in other capitals is already at the original path",
            ));
        }
        if let Some(parent) = Path::new(&manifest.original_path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            let _ = gated_fs::create_dir_all(passes, parent)?;
        }
        match self.move_new_as_is_with_pass(passes, quarantine_path, &manifest.original_path) {
            Ok(None) => {}
            Ok(Some(short)) => return Ok(QuarantineResult::refused(short)),
            Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
            Err(err) => {
                if let Some(why) = match &err {
                    GatedFsError::RootFile(root) => kept_words(&root.source),
                    GatedFsError::UnrootedIo { source, .. } => kept_words(source),
                    _ => None,
                } {
                    return Ok(QuarantineResult::refused(why));
                }
                warn!("Library action could not restore {quarantine_path}: {err}");
                return Ok(QuarantineResult::refused(err.to_string()));
            }
        }
        for sidecar in manifest.sidecars.iter().flatten() {
            if let Some(root) = music_root
                && (!is_inside(&get_full_path(&sidecar.original_path), root)
                    || self.library_path_ok(&sidecar.original_path, root).is_err()
                    || self.trash_path_ok(&sidecar.quarantine_path, root).is_err())
            {
                continue;
            }
            if !gated_fs::is_file(passes, &sidecar.quarantine_path)?
                || gated_fs::is_file(passes, &sidecar.original_path)?
            {
                continue;
            }
            match self.move_new_as_is_with_pass(passes, &sidecar.quarantine_path, &sidecar.original_path) {
                Ok(None) => continue,
                Ok(Some(short)) => warn!(
                    "Library action could not put back {}: {short}",
                    sidecar.original_path
                ),
                Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
                Err(err) => warn!(
                    "Library action could not put back {}: {err}",
                    sidecar.original_path
                ),
            }
        }
        self.settle_note_with_pass(passes, quarantine_path, &manifest)?;

        info!("Library action restored {}", manifest.original_path);
        Ok(QuarantineResult {
            mappings: manifest.mappings,
            ..QuarantineResult::moved(manifest.original_path)
        })
    }

    fn settle_note_with_pass(
        &self,
        passes: &PassSet,
        trash_path: &str,
        read: &QuarantineManifest,
    ) -> Result<(), GatedFsError> {
        let _held = self.notes_lock.lock();
        let note = match self.read_note_with_pass(passes, trash_path)? {
            Ok(Some(note)) => note,
            _ => read.clone(),
        };
        if note.kept_carry.as_ref().is_some_and(KeptCarry::has_work) {
            if let Err(err) = self.hook_restored_rename() {
                warn!(
                    "Library action could not keep the undo of {} beside it ({err}), so its note stays in the trash.",
                    note.original_path
                );
                return Ok(());
            }
            match gated_fs::rename(
                passes,
                note_path(trash_path),
                Self::restored_note_path(trash_path),
            ) {
                Ok(_) => self.index_gone(trash_path),
                Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
                Err(err) => warn!(
                    "Library action could not keep the undo of {} beside it ({err}), so its note stays in the trash.",
                    note.original_path
                ),
            }
            return Ok(());
        }
        match gated_fs::remove_file(passes, note_path(trash_path)) {
            Ok(()) => {}
            Err(err) if err.is_not_found() => {}
            Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
            Err(_) => {}
        }
        self.index_gone(trash_path);
        Ok(())
    }

    /// Pass-gated retention sweep of every trash folder under `music_root` at `now`.
    pub fn sweep_gone_at_with_pass(
        &self,
        passes: &PassSet,
        music_root: &str,
        now: DateTime<Utc>,
    ) -> Result<Swept, GatedFsError> {
        let days = self
            .settings
            .current()
            .library_actions
            .effective_quarantine_retention_days();
        if days <= 0 {
            return Ok(Swept::default());
        }
        let cutoff = now - TimeDelta::days(i64::from(days));
        self.sweep_before_with_pass(passes, music_root, cutoff)
    }

    /// Pass-gated Empty trash: every day folder of every trash folder under `music_root`,
    /// whatever its age and whatever the retention setting, under the retention sweep's own rules.
    pub fn sweep_all_with_pass(&self, passes: &PassSet, music_root: &str) -> Result<Swept, GatedFsError> {
        self.sweep_before_with_pass(passes, music_root, DateTime::<Utc>::MAX_UTC)
    }

    fn sweep_before_with_pass(
        &self,
        passes: &PassSet,
        music_root: &str,
        cutoff: DateTime<Utc>,
    ) -> Result<Swept, GatedFsError> {
        let mut swept = Swept::default();
        for name in self.trash_folder_names() {
            let root = combine(music_root, &name);
            match gated_fs::stat(passes, &root) {
                Ok(stat) if stat.is_dir() => {}
                Ok(_) => continue,
                Err(err) if err.is_not_found() => continue,
                Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
                Err(err) => {
                    swept.failed.push(format!("could not read {root} ({err})"));
                    continue;
                }
            }
            self.hook_walked(false);
            if let Err(err) = self.sweep_folder_with_pass(passes, &root, cutoff, &mut swept) {
                if is_gate_or_lost_disk(&err) {
                    return Err(err);
                }
                swept.failed.push(format!("could not sweep {root} ({err})"));
            }
        }
        Ok(swept)
    }

    fn sweep_folder_with_pass(
        &self,
        passes: &PassSet,
        root: &str,
        cutoff: DateTime<Utc>,
        swept: &mut Swept,
    ) -> Result<(), GatedFsError> {
        for dated in gated_fs::read_dir(passes, root)? {
            let name = dated.name.to_string_lossy().into_owned();
            let Some(day) = parse_day(&name) else {
                continue;
            };
            if day >= cutoff {
                continue;
            }
            let folder = combine(root, &name);
            let path = PathBuf::from(&folder);
            if entry_kind_with_pass(passes, dated.kind, &path)? != Some(crate::services::gate::EntryKind::Dir)
            {
                continue;
            }
            if !holds_octo_note_with_pass(passes, &path)? {
                if self.warned.lock().insert(format!("sweep {folder}")) {
                    debug!("Library action quarantine left {folder}: it holds no Octo note.");
                }
                continue;
            }
            let count = count_files_with_pass(passes, &path)?;
            let mut ids = Vec::new();
            noted_ids_with_pass(passes, &path, &mut ids)?;
            gated_fs::remove_dir_all(passes, &path)?;
            self.index_gone_under(&folder);
            swept.files += count;
            for id in ids {
                if !swept.navidrome_ids.contains(&id) {
                    swept.navidrome_ids.push(id);
                }
            }
            swept.folders.push(folder);
            info!("Library action quarantine swept {name} ({count} file(s))");
        }
        Ok(())
    }

    #[cfg(test)]
    fn try_move(
        &self,
        file: &ResolvedSongFile,
        music_root: &str,
        action: LibraryAction,
        username: &str,
        with_sidecars: bool,
        part: Option<NotePart>,
    ) -> io::Result<QuarantineResult> {
        if let Some(refused) = self.outside(&file.absolute_path, music_root) {
            return Ok(QuarantineResult::refused(refused));
        }
        let relative = get_relative_path(&get_full_path(music_root), &get_full_path(&file.absolute_path));
        // Read before the song moves: with it gone, nothing would tell its lyrics from another
        // copy's.
        let sidecars = if with_sidecars {
            Self::sidecars_of(&file.absolute_path)
        } else {
            Vec::new()
        };

        let trash_name = self.trash_folder_name();
        let destination = combine(
            &combine(
                &combine(music_root, &trash_name),
                &Utc::now().format("%Y-%m-%d").to_string(),
            ),
            &relative,
        );
        if let Some(parent) = Path::new(&destination).parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Its day folder is there now, so the walks, sweeps and restores keep reading this trash
        // folder after the setting names another.
        self.record_trash_folder(&trash_name);
        let destination = unique(&destination);
        // Each sidecar that can go, listed with the place it will take before anything moves. One
        // that then fails to move stays listed; a restore skips a listed sidecar that is not there.
        let planned: Vec<QuarantinedSidecar> = sidecars
            .into_iter()
            .map(|sidecar| QuarantinedSidecar {
                quarantine_path: combine(
                    &directory_name(&destination),
                    &format!(
                        "{}{}",
                        file_name_without_extension(&destination),
                        extension_of(&sidecar)
                    ),
                ),
                original_path: sidecar,
            })
            .filter(|sidecar| {
                self.outside(&sidecar.original_path, music_root).is_none()
                    && !file_exists(&sidecar.quarantine_path)
            })
            .collect();

        let with_part = part.is_some();
        let mut note = QuarantineManifest {
            original_path: file.absolute_path.clone(),
            navidrome_id: file.navidrome_id.clone(),
            action: action_name(action).to_string(),
            username: username.to_string(),
            at_utc: Utc::now(),
            sidecars: (!planned.is_empty()).then(|| planned.clone()),
            // Filled in by `record_mappings` once the library has forgotten them.
            mappings: None,
            title: file.title.clone(),
            artist: file.artist.clone(),
            album: file.album.clone(),
            ..Default::default()
        };
        match part {
            Some(NotePart::Aside(aside)) => note.kept_aside = Some(aside),
            Some(NotePart::Move(kept)) => note.kept_move = Some(kept),
            None => {}
        }

        // In `moving` from before the note is written until the file has moved, so a start pass
        // never takes a live move's note for one a stopped server left.
        let _moving = Moving::hold(&self.moving, &destination);
        let written = {
            let _held = self.notes_lock.lock();
            self.write_note(&destination, &note)
        };
        if let Err(e) = written {
            if with_part {
                return Ok(QuarantineResult::refused(format!(
                    "Octo could not write its note ({e})"
                )));
            }
            // The journal still records this, so a missing manifest costs the standalone
            // restore rather than the recovery entirely.
            warn!("Library action could not write a quarantine manifest: {e}");
        }
        if self.hook_after_note_write() {
            return Ok(QuarantineResult::refused("stopped after the note was written"));
        }

        match self.move_audio(file, &destination) {
            Ok(None) => {}
            Ok(Some(refused)) => {
                self.drop_note(&destination);
                return Ok(QuarantineResult::refused(refused));
            }
            Err(failure) => {
                self.drop_note(&destination);
                return Err(failure);
            }
        }
        for sidecar in &planned {
            self.move_sidecar(&sidecar.original_path, &sidecar.quarantine_path, music_root);
        }

        info!(
            "Library action {} by {username}: quarantined {} -> {destination}",
            action_name(action),
            file.absolute_path
        );
        Ok(QuarantineResult::moved(destination))
    }

    /// The file itself into the trash, by [`Self::move_new`] at the size the library gave.
    #[cfg(test)]
    fn move_audio(&self, file: &ResolvedSongFile, destination: &str) -> io::Result<Option<&'static str>> {
        self.hook_file_move()?;
        self.move_new(&file.absolute_path, destination, file.size_bytes)
    }

    /// Moves `from` to `to`, never over anything: a rename, or across devices a copy whose length
    /// must be `length` before `from` goes. Some words, and `to` removed, when the copy came out
    /// another length.
    #[cfg(test)]
    fn move_new(&self, from: &str, to: &str, length: i64) -> io::Result<Option<&'static str>> {
        let Err(moving) = self.rename(from, to) else {
            return Ok(None);
        };
        // A refused permission never falls back to the copy.
        if moving.kind() == io::ErrorKind::PermissionDenied {
            return Err(moving);
        }
        // Across devices the rename fails, so copy, confirm the length, then remove. The length
        // check is what stops a truncated copy from turning into a delete.
        copy_new(from, to)?;
        if std::fs::metadata(to)?.len() as i64 != length {
            try_delete(to);
            return Ok(Some("the copy did not match the original's size"));
        }
        if let Err(removing) = std::fs::remove_file(from) {
            // `from` stays, so the copy goes: a file is never left in two places.
            try_delete(to);
            return Err(removing);
        }
        Ok(None)
    }

    /// A rename that never overwrites, between the library and the trash.
    #[cfg(test)]
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        match self.hook_rename(from) {
            Some(refused) => Err(refused),
            None => rename_new(from, to),
        }
    }

    /// [`Self::move_new`] at the length `from` has now.
    #[cfg(test)]
    fn move_new_as_is(&self, from: &str, to: &str) -> io::Result<Option<&'static str>> {
        let length = std::fs::metadata(from)?.len() as i64;
        self.move_new(from, to, length)
    }

    /// Removes the note of a file that did not move.
    #[cfg(test)]
    fn drop_note(&self, trash_path: &str) {
        let _held = self.notes_lock.lock();
        try_delete(&note_path(trash_path));
        self.index_gone(trash_path);
    }

    /// Why a file may not be moved out of the library, or None when it may. The resolver proved
    /// it already; this is the last word before a move, so it does not trust that: the full path
    /// must sit inside the music root (a "..", another drive or a lookalike folder name such as
    /// "/music-old" all fail), must not already be in a trash folder in use, and must be a real
    /// file rather than a link that could point anywhere.
    pub fn outside(&self, path: &str, music_root: &str) -> Option<&'static str> {
        if path.is_empty() {
            return Some("the file's path cannot be read");
        }
        let full = get_full_path(path);
        if !is_inside(&full, music_root) {
            return Some("the file is not under the music root");
        }
        if self
            .trash_folders_in_use(music_root)
            .iter()
            .any(|name| is_inside(&full, &combine(music_root, name)))
        {
            return Some("the file is in the trash already");
        }
        if std::fs::symlink_metadata(&full).is_ok_and(|info| info.file_type().is_symlink()) {
            return Some("the file is a link, not a song file");
        }
        None
    }

    /// Put a quarantined file back where it came from. With `music_root`, only into it, whatever
    /// the manifest beside the file says, and only from a trash path the note check accepts.
    /// A note that still has undo work in it becomes the restored note; any other is deleted.
    #[cfg(test)]
    pub fn restore(&self, quarantine_path: &str, music_root: Option<&str>) -> QuarantineResult {
        let attempt = || -> io::Result<QuarantineResult> {
            if !file_exists(quarantine_path) {
                return Ok(QuarantineResult::refused("the quarantined file is gone"));
            }

            let Some(manifest) = self.read_manifest(quarantine_path) else {
                return Ok(QuarantineResult::refused(
                    "no manifest, so the original path is unknown",
                ));
            };
            if let Some(root) = music_root
                && !is_inside(&get_full_path(&manifest.original_path), root)
            {
                return Ok(QuarantineResult::refused(
                    "its old place is not under the music root",
                ));
            }
            if let Some(root) = music_root
                && let Err(refused) = self
                    .trash_path_ok(quarantine_path, root)
                    .and_then(|()| self.library_path_ok(&manifest.original_path, root))
            {
                self.warn_once(quarantine_path, &refused);
                return Ok(QuarantineResult::refused(refused));
            }

            if file_exists(&manifest.original_path) {
                return Ok(QuarantineResult::refused(
                    "something already exists at the original path",
                ));
            }
            // On Windows and over SMB a name in other capitals (or with a character Windows
            // refuses written another way) is the same name: putting the song back beside it
            // would make two of one name.
            if twin_on_the_way(&manifest.original_path) {
                return Ok(QuarantineResult::refused(
                    "something of the same name in other capitals is already at the original path",
                ));
            }
            if let Some(parent) = Path::new(&manifest.original_path)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
            {
                std::fs::create_dir_all(parent)?;
            }

            // A trash folder on another disk is put back from by a copy, as it was filled.
            if let Some(short) = self.move_new_as_is(quarantine_path, &manifest.original_path)? {
                return Ok(QuarantineResult::refused(short));
            }
            for sidecar in manifest.sidecars.iter().flatten() {
                // Each one meets the same rule as the song: back only into the music folder.
                if let Some(root) = music_root
                    && (!is_inside(&get_full_path(&sidecar.original_path), root)
                        || self.library_path_ok(&sidecar.original_path, root).is_err()
                        || self.trash_path_ok(&sidecar.quarantine_path, root).is_err())
                {
                    continue;
                }
                if !file_exists(&sidecar.quarantine_path) || file_exists(&sidecar.original_path) {
                    continue;
                }
                let why = match self.move_new_as_is(&sidecar.quarantine_path, &sidecar.original_path) {
                    Ok(None) => continue,
                    Ok(Some(short)) => short.to_string(),
                    Err(e) => e.to_string(),
                };
                warn!(
                    "Library action could not put back {}: {why}",
                    sidecar.original_path
                );
            }
            self.settle_note(quarantine_path, &manifest);

            info!("Library action restored {}", manifest.original_path);
            Ok(QuarantineResult {
                mappings: manifest.mappings,
                ..QuarantineResult::moved(manifest.original_path)
            })
        };
        attempt().unwrap_or_else(|e| {
            warn!("Library action could not restore {quarantine_path}: {e}");
            QuarantineResult::refused(e.to_string())
        })
    }

    /// The only code in this feature that really deletes, and it goes on age rather than on
    /// which action produced the file. Retention 0 means never sweep. Answers how many files went.
    #[cfg(test)]
    pub fn sweep(&self, music_root: &str) -> i32 {
        self.sweep_gone(music_root).files
    }

    /// [`Self::sweep`], also answering the Navidrome ids the deleted files' notes named: songs
    /// that can no longer be put back, which Navidrome still keeps as missing.
    #[cfg(test)]
    pub fn sweep_gone(&self, music_root: &str) -> Swept {
        let swept = self.sweep_gone_at(music_root, Utc::now());
        for failed in &swept.failed {
            warn!("Library action quarantine sweep failed: {failed}");
        }
        swept
    }

    /// The retention sweep of every trash folder under `music_root`, today's and each one an
    /// earlier setting named, at `now`. A day folder older than the retention goes only when it
    /// holds at least one Octo note; another is left, logged once. Retention 0 sweeps nothing. A
    /// trash folder that cannot be read is named in `failed`, and the others still run.
    #[cfg(test)]
    pub fn sweep_gone_at(&self, music_root: &str, now: DateTime<Utc>) -> Swept {
        let days = self
            .settings
            .current()
            .library_actions
            .effective_quarantine_retention_days();
        if days <= 0 {
            return Swept::default();
        }

        let cutoff = now - TimeDelta::days(i64::from(days));
        self.sweep_before(music_root, cutoff)
    }

    /// Every trash folder under `music_root` swept of its day folders older than `cutoff`. A
    /// trash folder that cannot be read is named in `failed`, and the others still run.
    #[cfg(test)]
    fn sweep_before(&self, music_root: &str, cutoff: DateTime<Utc>) -> Swept {
        let mut swept = Swept::default();
        for name in self.trash_folder_names() {
            let root = combine(music_root, &name);
            match std::fs::metadata(&root) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    swept.failed.push(format!("could not read {root} ({e})"));
                    continue;
                }
            }
            self.hook_walked(false);
            if let Err(e) = self.sweep_folder(&root, cutoff, &mut swept) {
                swept.failed.push(format!("could not sweep {root} ({e})"));
            }
        }
        swept
    }

    /// Removes the day folders of one trash folder that are older than `cutoff` and hold an Octo
    /// note, counting into `swept`. Stops at the first error, keeping what it removed before.
    #[cfg(test)]
    fn sweep_folder(&self, root: &str, cutoff: DateTime<Utc>, swept: &mut Swept) -> io::Result<()> {
        for dated in std::fs::read_dir(root)? {
            let dated = dated?;
            if !dated.file_type()?.is_dir() {
                continue;
            }
            let name = dated.file_name().to_string_lossy().into_owned();
            let Some(day) = parse_day(&name) else {
                continue;
            };
            if day >= cutoff {
                continue;
            }
            let path = dated.path();
            let folder = path.to_string_lossy().into_owned();
            if !holds_octo_note(&path) {
                if self.warned.lock().insert(format!("sweep {folder}")) {
                    debug!("Library action quarantine left {folder}: it holds no Octo note.");
                }
                continue;
            }

            let count = count_files(&path)?;
            let mut ids = Vec::new();
            noted_ids(&path, &mut ids);
            std::fs::remove_dir_all(&path)?;
            self.index_gone_under(&folder);
            swept.files += count;
            for id in ids {
                if !swept.navidrome_ids.contains(&id) {
                    swept.navidrome_ids.push(id);
                }
            }
            swept.folders.push(folder);
            info!("Library action quarantine swept {name} ({count} file(s))");
        }
        Ok(())
    }

    /// One sidecar into the trash beside its song. False, and left where it is, when it is
    /// outside the music folder, a link, or anything is in the way.
    #[cfg(test)]
    fn move_sidecar(&self, from: &str, to: &str, music_root: &str) -> bool {
        if let Some(refused) = self.outside(from, music_root) {
            info!("Library action left {from} where it is: {refused}");
            return false;
        }
        if file_exists(to) || !self.hook_sidecar_move(from) {
            return false;
        }
        match self.move_new_as_is(from, to) {
            Ok(None) => true,
            Ok(Some(_)) => false,
            Err(e) => {
                warn!("Library action could not move {from} with its song: {e}");
                false
            }
        }
    }

    /// Writes into a trashed song's note which outside songs Octo knew it as, so Put back can
    /// tell the library again.
    pub fn record_mappings(&self, quarantine_path: &str, mappings: &[LocalSongMapping]) {
        if mappings.is_empty() {
            return;
        }
        let _held = self.notes_lock.lock();
        let Some(mut manifest) = self.read_manifest(quarantine_path) else {
            return;
        };
        manifest.mappings = Some(mappings.to_vec());
        if let Err(e) = self.write_note(quarantine_path, &manifest) {
            warn!("Library action could not write a quarantine manifest: {e}");
        }
    }

    /// The names of the song's own files (its lyrics) waiting in the trash with it, which a
    /// restore puts back too. Empty when there are none, or the manifest cannot be read.
    pub fn sidecar_names(&self, quarantine_path: &str) -> Vec<String> {
        self.read_manifest(quarantine_path)
            .and_then(|manifest| manifest.sidecars)
            .unwrap_or_default()
            .into_iter()
            .filter(|sidecar| file_exists(&sidecar.quarantine_path))
            .map(|sidecar| file_name(&sidecar.original_path))
            .collect()
    }

    /// Follow a folder the library tidy moved: each note in the trash whose song (or one of its
    /// own files) came from under `from` names its place under `to`, so Put back returns it
    /// there. Answers how many notes followed.
    pub fn move_paths(&self, music_root: &str, from: &str, to: &str) -> usize {
        self.move_paths_batch(music_root, &[(from.to_string(), to.to_string())])
    }

    /// [`Self::move_paths`] for each `(from, to)` in order, so `a` to `b` then `b` to `c` ends at
    /// `c`, with the trash walked once and each note written once. Answers how many notes
    /// followed, each move counted on its own.
    pub fn move_paths_batch(&self, music_root: &str, moves: &[(String, String)]) -> usize {
        if moves.is_empty() {
            return 0;
        }
        let mut notes = Vec::new();
        self.walk_trash(music_root, false, |path| {
            if path.ends_with(Self::MANIFEST_SUFFIX) || path.ends_with(Self::RESTORED_SUFFIX) {
                notes.push(path);
            }
        });
        let mut moved = 0;
        for path in notes {
            let restored = path.ends_with(Self::RESTORED_SUFFIX);
            let suffix = if restored {
                Self::RESTORED_SUFFIX
            } else {
                Self::MANIFEST_SUFFIX
            };
            let Some(trash_path) = path.strip_suffix(suffix) else {
                continue;
            };
            let _held = self.notes_lock.lock();
            let Ok(Some(mut note)) = read_note_file(&path) else {
                continue;
            };
            let mut written = false;
            for (from, to) in moves {
                let mut changed = follow(&mut note.original_path, from, to);
                for sidecar in note.sidecars.iter_mut().flatten() {
                    changed |= follow(&mut sidecar.original_path, from, to);
                }
                if let Some(kept) = note.kept_move.as_mut() {
                    changed |= follow(&mut kept.target_path, from, to);
                }
                if let Some(aside) = note.kept_aside.as_mut() {
                    changed |= follow(&mut aside.audio_path, from, to);
                }
                if let Some(revealed) = note.revealed_path.as_mut() {
                    changed |= follow(revealed, from, to);
                }
                if changed {
                    moved += 1;
                    written = true;
                }
            }
            if !written {
                continue;
            }
            let wrote = if restored {
                self.write_note_at(&path, trash_path, &note)
            } else {
                self.write_note(trash_path, &note)
            };
            if let Err(e) = wrote {
                warn!("Library action could not write a quarantine manifest: {e}");
            }
        }
        moved
    }

    /// Writes a trashed file's note atomically (a temporary file, synced, renamed over the note,
    /// the folder synced) and keeps the index in step. Callers hold `notes_lock`.
    fn write_note(&self, trash_path: &str, note: &QuarantineManifest) -> io::Result<()> {
        self.write_note_at(&note_path(trash_path), trash_path, note)?;
        self.index_put(trash_path, note);
        Ok(())
    }

    /// Writes a note or a restored note at `path` atomically.
    fn write_note_at(&self, path: &str, trash_path: &str, note: &QuarantineManifest) -> io::Result<()> {
        let text = octo_core::json::to_string(note);
        if self.hook_note_write(trash_path, note)? {
            std::fs::write(state_file::temp_path(Path::new(path)), text.as_bytes())?;
            return Err(io::Error::other("the note's temporary file was not renamed"));
        }
        state_file::write_atomic(Path::new(path), text.as_bytes())
    }

    pub fn read_manifest(&self, quarantine_path: &str) -> Option<QuarantineManifest> {
        let path = format!("{quarantine_path}{}", Self::MANIFEST_SUFFIX);
        let text = state_file::read_text(Path::new(&path)).ok()??;
        serde_json::from_str(&text).ok()
    }

    /// The note beside a trashed file: None when there is no note, the words when it cannot be
    /// read.
    pub fn read_note(&self, trash_path: &str) -> Result<Option<QuarantineManifest>, String> {
        read_note_file(&note_path(trash_path))
    }

    /// Changes a trashed file's note, read and written under `notes_lock`, atomically. Refused,
    /// changing nothing, when the trashed file is gone or cannot be read, or its note cannot be.
    pub fn update_note(
        &self,
        trash_path: &str,
        change: impl FnOnce(&mut QuarantineManifest),
    ) -> Result<(), String> {
        let _held = self.notes_lock.lock();
        match self.file_state(trash_path) {
            FileState::There { .. } => {}
            FileState::Gone => return Err("the file is no longer in the trash".to_string()),
            FileState::Unreadable(why) => return Err(format!("could not read {trash_path} ({why})")),
        }
        let Some(mut note) = self.read_note(trash_path)? else {
            return Err("it has no note".to_string());
        };
        self.hook_update_read();
        change(&mut note);
        self.write_note(trash_path, &note).map_err(|e| e.to_string())
    }

    /// Deletes a trashed file's note, for an undo that can never run. A note already gone is
    /// fine.
    pub fn delete_note(&self, trash_path: &str) -> Result<(), String> {
        let _held = self.notes_lock.lock();
        remove_if_there(&note_path(trash_path))?;
        self.index_gone(trash_path);
        Ok(())
    }

    /// Renames a trashed file's note to its restored note, for a copy that came back with undo
    /// work left. On a refusal the note stays where it was.
    pub fn mark_restored(&self, trash_path: &str) -> Result<(), String> {
        let _held = self.notes_lock.lock();
        self.rename_to_restored(trash_path)
    }

    fn rename_to_restored(&self, trash_path: &str) -> Result<(), String> {
        self.hook_restored_rename().map_err(|e| e.to_string())?;
        std::fs::rename(note_path(trash_path), Self::restored_note_path(trash_path))
            .map_err(|e| e.to_string())?;
        self.index_gone(trash_path);
        Ok(())
    }

    /// Where the restored note of a trashed file's old path is.
    pub fn restored_note_path(trash_path: &str) -> String {
        format!("{trash_path}{}", Self::RESTORED_SUFFIX)
    }

    /// The restored note of a trashed file's old path: None when there is none.
    pub fn read_restored(&self, trash_path: &str) -> Result<Option<QuarantineManifest>, String> {
        read_note_file(&Self::restored_note_path(trash_path))
    }

    /// Changes a restored note under `notes_lock`, atomically. Refused when it is gone or cannot be
    /// read.
    pub fn update_restored(
        &self,
        trash_path: &str,
        change: impl FnOnce(&mut QuarantineManifest),
    ) -> Result<(), String> {
        let _held = self.notes_lock.lock();
        let Some(mut note) = self.read_restored(trash_path)? else {
            return Err("its restored note is gone".to_string());
        };
        change(&mut note);
        self.write_note_at(&Self::restored_note_path(trash_path), trash_path, &note)
            .map_err(|e| e.to_string())
    }

    /// Deletes a restored note. One already gone is fine.
    pub fn delete_restored(&self, trash_path: &str) -> Result<(), String> {
        let _held = self.notes_lock.lock();
        remove_if_there(&Self::restored_note_path(trash_path))
    }

    /// After a restore: a note whose carry still has something to undo, as it is on disk now,
    /// becomes the restored note; any other note is deleted. A failed rename keeps the note in
    /// the trash, where the start pass finds it.
    #[cfg(test)]
    fn settle_note(&self, trash_path: &str, read: &QuarantineManifest) {
        let _held = self.notes_lock.lock();
        let note = self.read_manifest(trash_path).unwrap_or_else(|| read.clone());
        if note.kept_carry.as_ref().is_some_and(KeptCarry::has_work) {
            if let Err(e) = self.rename_to_restored(trash_path) {
                warn!(
                    "Library action could not keep the undo of {} beside it ({e}), so its note stays in the trash.",
                    note.original_path
                );
            }
            return;
        }
        try_delete(&note_path(trash_path));
        self.index_gone(trash_path);
    }

    /// What `symlink_metadata` says of a path. Only NotFound counts as gone.
    pub fn file_state(&self, path: &str) -> FileState {
        if let Some(kind) = self.hook_stat(path) {
            return match kind {
                io::ErrorKind::NotFound => FileState::Gone,
                kind => FileState::Unreadable(io::Error::from(kind).to_string()),
            };
        }
        match std::fs::symlink_metadata(path) {
            Ok(meta) => FileState::There {
                is_dir: meta.is_dir(),
                is_link: meta.file_type().is_symlink(),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => FileState::Gone,
            Err(e) => FileState::Unreadable(e.to_string()),
        }
    }

    /// Checks every path a note names before anything acts on them. Library paths must sit inside
    /// the music folder, outside every trash folder in use, and not be a link; trash paths must
    /// sit in a day folder of a folder directly under the music folder, with no link on the way
    /// down from the music folder (which may itself be a link, as may a trash folder). A refusal
    /// is warned about once per note.
    pub fn note_paths_ok(
        &self,
        trash_path: &str,
        note: &QuarantineManifest,
        music_root: &str,
    ) -> Result<(), String> {
        let checked = self.check_note_paths(trash_path, note, music_root);
        if let Err(refused) = &checked {
            self.warn_once(trash_path, refused);
        }
        checked
    }

    fn check_note_paths(
        &self,
        trash_path: &str,
        note: &QuarantineManifest,
        music_root: &str,
    ) -> Result<(), String> {
        self.trash_path_ok(trash_path, music_root)?;
        self.library_path_ok(&note.original_path, music_root)?;
        for sidecar in note.sidecars.iter().flatten() {
            self.library_path_ok(&sidecar.original_path, music_root)?;
            self.trash_path_ok(&sidecar.quarantine_path, music_root)?;
        }
        if let Some(kept) = &note.kept_move {
            self.library_path_ok(&kept.target_path, music_root)?;
            self.trash_path_ok(&kept.target_trash, music_root)?;
        }
        if let Some(aside) = &note.kept_aside {
            self.library_path_ok(&aside.audio_path, music_root)?;
            if let Some(audio_trash) = &aside.audio_trash {
                self.trash_path_ok(audio_trash, music_root)?;
            }
        }
        if let Some(revealed) = &note.revealed_path {
            self.library_path_ok(revealed, music_root)?;
        }
        Ok(())
    }

    /// A library path a note names: inside the music folder, outside every trash folder in use
    /// (today's, and an earlier one that still holds Octo's trash), not a link.
    pub fn library_path_ok(&self, path: &str, music_root: &str) -> Result<(), String> {
        let refused = || -> Result<(), String> {
            Err(format!(
                "Octo will not touch {path}: its note names a place outside the music folder."
            ))
        };
        if path.is_empty() {
            return refused();
        }
        let full = get_full_path(path);
        if !is_inside(&full, music_root)
            || self
                .trash_folders_in_use(music_root)
                .iter()
                .any(|name| is_inside(&full, &combine(music_root, name)))
            || std::fs::symlink_metadata(&full).is_ok_and(|meta| meta.file_type().is_symlink())
        {
            return refused();
        }
        Ok(())
    }

    /// A trash path a note names: `<music root>/<a folder>/<YYYY-MM-DD>/...`, with no link from the
    /// folder below the music root down to the file. That folder may itself be a link when it is
    /// a trash folder name, today's or an earlier one.
    fn trash_path_ok(&self, path: &str, music_root: &str) -> Result<(), String> {
        let refused = || -> Result<(), String> {
            Err(format!(
                "Octo will not touch {path}: its note names a place outside the server's trash."
            ))
        };
        let full = get_full_path(path);
        let root = get_full_path(music_root);
        let root = root.trim_end_matches('/');
        let Some(rest) = full.strip_prefix(root).and_then(|rest| rest.strip_prefix('/')) else {
            return refused();
        };
        let parts: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
        if parts.len() < 3 || parse_day(parts[1]).is_none() {
            return refused();
        }
        let linked_trash_ok = self.trash_folder_names().iter().any(|name| name == parts[0]);
        let mut on_the_way = root.to_string();
        for (at, part) in parts.into_iter().enumerate() {
            on_the_way = format!("{on_the_way}/{part}");
            if at == 0 && linked_trash_ok {
                continue;
            }
            if std::fs::symlink_metadata(&on_the_way).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return refused();
            }
        }
        Ok(())
    }

    fn warn_once(&self, key: &str, words: &str) {
        if self.warned.lock().insert(key.to_string()) {
            warn!("{words}");
        }
    }

    /// Deletes the notes a stopped server left before their files moved, in one walk: a note
    /// stamped before `walk_began`, held by no live move, carrying no carry (a carry is only ever
    /// written after its file moved), whose trashed file is not there while a file is at its
    /// original place. Any other error reading the trashed file keeps the note. Answers how many
    /// went.
    pub fn forget_unmoved(&self, music_root: &str, walk_began: DateTime<Utc>) -> usize {
        let began = whole_ticks(walk_began);
        let mut trashed = Vec::new();
        self.walk_trash(music_root, false, |path| {
            if let Some(trash_path) = path.strip_suffix(Self::MANIFEST_SUFFIX) {
                trashed.push(trash_path.to_string());
            }
        });
        let mut forgotten = 0;
        for trash_path in trashed {
            let Ok(Some(note)) = self.read_note(&trash_path) else {
                continue;
            };
            if self.moving.lock().contains(&trash_path) || note.at_utc >= began || note.kept_carry.is_some() {
                continue;
            }
            match self.file_state(&trash_path) {
                FileState::Gone => {}
                FileState::There { .. } => continue,
                FileState::Unreadable(why) => {
                    self.warn_once(
                        &trash_path,
                        &format!("Library action could not read {trash_path} ({why}), so its note stays."),
                    );
                    continue;
                }
            }
            if !file_exists(&note.original_path) {
                continue;
            }
            let _held = self.notes_lock.lock();
            if self.moving.lock().contains(&trash_path) || self.file_state(&trash_path) != FileState::Gone {
                continue;
            }
            try_delete(&note_path(&trash_path));
            self.index_gone(&trash_path);
            info!(
                "Library action forgot the note of {}: its file never went to the trash.",
                note.original_path
            );
            forgotten += 1;
        }
        forgotten
    }

    /// Every note that carries a keep-marks part, and every restored note, across all `roots`
    /// (`music_root` plus any external Family `members_root`). A note that cannot be read is
    /// skipped, warned about once.
    pub fn walk_kept_roots(&self, roots: &[String]) -> KeptWalk {
        let mut paths = Vec::new();
        for root in roots {
            self.walk_trash(root, false, |path| {
                if path.ends_with(Self::MANIFEST_SUFFIX) || path.ends_with(Self::RESTORED_SUFFIX) {
                    paths.push(path);
                }
            });
        }
        let mut walk = KeptWalk::default();
        for path in paths {
            let (trash_path, restored) = match path.strip_suffix(Self::RESTORED_SUFFIX) {
                Some(trash_path) => (trash_path.to_string(), true),
                None => (
                    path.strip_suffix(Self::MANIFEST_SUFFIX)
                        .unwrap_or(&path)
                        .to_string(),
                    false,
                ),
            };
            let note = match read_note_file(&path) {
                Ok(Some(note)) => note,
                Ok(None) => continue,
                Err(why) => {
                    self.warn_once(
                        &path,
                        &format!(
                            "Library action could not read the note {path} ({why}), so it is left as it is."
                        ),
                    );
                    continue;
                }
            };
            let keeps = note.kept_carry.is_some() || note.kept_move.is_some() || note.kept_aside.is_some();
            let found = FoundNote { trash_path, note };
            if restored {
                walk.restored.push(found);
            } else if keeps {
                walk.notes.push(found);
            }
        }
        walk
    }

    /// Every note that carries a keep-marks part, and every restored note, in one walk of the
    /// music folder's trash folders. A note that cannot be read is skipped, warned about once.
    pub fn walk_kept(&self, music_root: &str) -> KeptWalk {
        self.walk_kept_roots(&[music_root.to_string()])
    }

    /// Walks every trash folder under `music_root`, depth first, handing `visit` each file's full
    /// path. A trash folder may be a link; links inside it are never followed. Counted as one walk.
    fn walk_trash(&self, music_root: &str, fill: bool, mut visit: impl FnMut(String)) {
        self.hook_walked(fill);
        let mut folders: Vec<PathBuf> = self
            .trash_roots(music_root)
            .into_iter()
            .map(PathBuf::from)
            .collect();
        while let Some(folder) = folders.pop() {
            let Ok(entries) = std::fs::read_dir(&folder) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    folders.push(entry.path());
                } else if kind.is_file() {
                    visit(entry.path().to_string_lossy().into_owned());
                }
            }
            if fill {
                self.hook_fill_folder(&folder);
            }
        }
    }

    /// The note index as it is: one entry per note under the music folder's trash, in no order.
    /// Empty until the first fill. Never walks.
    pub fn trashed_notes(&self) -> Vec<TrashedNote> {
        self.index.lock().entries.values().cloned().collect()
    }

    /// Whether a fill has begun on this instance.
    pub fn index_filled(&self) -> bool {
        self.index.lock().filled
    }

    /// Walks every root's trash and swaps in a single combined note index; on the blocking pool
    /// only. Calling this once across `music_root` and any external `members_root` preserves both
    /// roots' notes in the index.
    pub fn fill_index_roots(&self, roots: &[String], journal: &LibraryActionJournal) {
        {
            let mut fill = self.fill.lock();
            if fill.running {
                let ended = fill.ended;
                while fill.running && fill.ended == ended {
                    self.fill_ended.wait(&mut fill);
                }
                return;
            }
            fill.running = true;
        }
        let _ended = FillEnded(self);
        let old = {
            let mut index = self.index.lock();
            index.filled = true;
            index.filling = true;
            index.changes.clear();
            index.entries.clone()
        };
        let rows: HashMap<String, (String, String, String)> = journal
            .recent(usize::MAX)
            .into_iter()
            .filter_map(|row| Some((row.quarantine_path?, (row.title, row.artist, row.album))))
            .collect();
        let mut trashed = Vec::new();
        for root in roots {
            self.walk_trash(root, true, |path| {
                if let Some(trash_path) = path.strip_suffix(Self::MANIFEST_SUFFIX) {
                    trashed.push(trash_path.to_string());
                }
            });
        }

        let mut fresh = HashMap::with_capacity(trashed.len());
        for trash_path in trashed {
            let stamp = note_file_stamp(&note_path(&trash_path));
            if let (Some(stamp), Some(kept)) = (stamp, old.get(&trash_path))
                && kept.note_stamp == Some(stamp)
            {
                fresh.insert(trash_path, kept.clone());
                continue;
            }
            let Ok(Some(note)) = self.read_note(&trash_path) else {
                continue;
            };
            let mut entry = TrashedNote::of(&trash_path, &note);
            entry.note_stamp = stamp;
            if entry.title.is_empty() {
                (entry.title, entry.artist, entry.album) = match rows.get(&trash_path) {
                    Some(words) => words.clone(),
                    None => self.words_from_tags(&trash_path, &note.original_path),
                };
            }
            fresh.insert(trash_path, entry);
        }

        let mut index = self.index.lock();
        for change in std::mem::take(&mut index.changes) {
            match change {
                IndexChange::Put(entry) => {
                    fresh.insert(entry.trash_path.clone(), *entry);
                }
                IndexChange::Gone(trash_path) => {
                    fresh.remove(&trash_path);
                }
                IndexChange::GoneUnder(folder) => {
                    let under = format!("{folder}/");
                    fresh.retain(|trash_path, _| !trash_path.starts_with(&under));
                }
            }
        }
        index.entries = fresh;
        index.filling = false;
    }

    /// Walks the music folder's trash and swaps in a new note index; on the blocking pool only.
    pub fn fill_index(&self, music_root: &str, journal: &LibraryActionJournal) {
        self.fill_index_roots(&[music_root.to_string()], journal);
    }

    /// A trashed file's title, artist and album from its tags, read once without cover art; with
    /// no title there, the file name of its old place.
    fn words_from_tags(&self, trash_path: &str, original_path: &str) -> (String, String, String) {
        use lofty::file::TaggedFileExt;
        use lofty::tag::Accessor;

        let options = ParseOptions::new().read_cover_art(false);
        self.hook_tag_read(&options);
        let read = lofty::probe::Probe::open(trash_path).and_then(|probe| probe.options(options).read());
        let words = read.ok().and_then(|tagged| {
            let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
            let title = tag
                .title()
                .map(|title| title.trim().to_string())
                .filter(|title| !title.is_empty())?;
            let artist = tag.artist().map(|artist| artist.to_string()).unwrap_or_default();
            let album = tag.album().map(|album| album.to_string()).unwrap_or_default();
            Some((title, artist, album))
        });
        words.unwrap_or_else(|| (file_name(original_path), String::new(), String::new()))
    }

    /// Puts a note's entry into the index, keeping the words an entry had when the note has none.
    /// Nothing on an instance never filled.
    fn index_put(&self, trash_path: &str, note: &QuarantineManifest) {
        let mut index = self.index.lock();
        if !index.filled {
            return;
        }
        let mut entry = TrashedNote::of(trash_path, note);
        if entry.title.is_empty()
            && let Some(known) = index.entries.get(trash_path)
        {
            entry.title = known.title.clone();
            entry.artist = known.artist.clone();
            entry.album = known.album.clone();
        }
        if index.filling {
            index.changes.push(IndexChange::Put(Box::new(entry.clone())));
        }
        index.entries.insert(trash_path.to_string(), entry);
    }

    fn index_gone(&self, trash_path: &str) {
        let mut index = self.index.lock();
        if !index.filled {
            return;
        }
        if index.filling {
            index.changes.push(IndexChange::Gone(trash_path.to_string()));
        }
        index.entries.remove(trash_path);
    }

    fn index_gone_under(&self, folder: &str) {
        let mut index = self.index.lock();
        if !index.filled {
            return;
        }
        if index.filling {
            index.changes.push(IndexChange::GoneUnder(folder.to_string()));
        }
        let under = format!("{folder}/");
        index
            .entries
            .retain(|trash_path, _| !trash_path.starts_with(&under));
    }
}

/// Production runs every step; the test seams are in the tests file.
#[cfg(not(test))]
impl LibraryActionQuarantine {
    fn hook_walked(&self, _fill: bool) {}

    fn hook_fill_folder(&self, _folder: &Path) {}

    fn hook_tag_read(&self, _options: &ParseOptions) {}

    fn hook_note_write(&self, _trash_path: &str, _note: &QuarantineManifest) -> io::Result<bool> {
        Ok(false)
    }

    fn hook_stat(&self, _path: &str) -> Option<io::ErrorKind> {
        None
    }

    fn hook_restored_rename(&self) -> io::Result<()> {
        Ok(())
    }

    fn hook_file_move(&self) -> io::Result<()> {
        Ok(())
    }

    fn hook_rename(&self, _from: &str) -> Option<io::Error> {
        None
    }

    fn hook_after_note_write(&self) -> bool {
        false
    }

    fn hook_sidecar_move(&self, _from: &str) -> bool {
        true
    }

    fn hook_update_read(&self) {}
}

/// `<trash path>.octo-action.json`.
fn note_path(trash_path: &str) -> String {
    format!("{trash_path}{}", LibraryActionQuarantine::MANIFEST_SUFFIX)
}

fn is_gate_or_lost_disk(err: &GatedFsError) -> bool {
    err.is_stale() || err.is_needs_gate() || err.as_root_file().is_some_and(RootFileError::is_lost_disk)
}

fn entry_kind_with_pass(
    passes: &PassSet,
    kind: Option<crate::services::gate::EntryKind>,
    path: impl AsRef<Path>,
) -> Result<Option<crate::services::gate::EntryKind>, GatedFsError> {
    if let Some(kind) = kind {
        return Ok(Some(kind));
    }
    match gated_fs::lstat(passes, path) {
        Ok(stat) => Ok(Some(stat.kind)),
        Err(err) if err.is_not_found() => Ok(None),
        Err(err) if is_gate_or_lost_disk(&err) => Err(err),
        Err(_) => Ok(None),
    }
}

/// Stamps `revealing_to` into the quarantine manifest beside `trash_path` through `passes` when
/// no [`LibraryActionQuarantine`] handle is in scope.
pub fn stamp_revealing_to_with_pass(
    passes: &PassSet,
    trash_path: &str,
    target: &str,
) -> Result<(), GatedFsError> {
    let path = note_path(trash_path);
    let Ok(Some(mut manifest)) = read_note_file_with_pass(passes, &path)? else {
        return Ok(());
    };
    manifest.revealing_to = Some(target.to_string());
    let text = octo_core::json::to_string(&manifest);
    let _ = gated_fs::write_atomic(passes, &path, text.as_bytes())?;
    Ok(())
}

fn read_note_file_with_pass(
    passes: &PassSet,
    path: &str,
) -> Result<Result<Option<QuarantineManifest>, String>, GatedFsError> {
    let text = match gated_fs::read_to_string(passes, path) {
        Ok(text) => text,
        Err(err) if err.is_not_found() => return Ok(Ok(None)),
        Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
        Err(err) => return Ok(Err(err.to_string())),
    };
    let trimmed = text.trim_start_matches('\u{feff}');
    match serde_json::from_str::<QuarantineManifest>(trimmed) {
        Ok(note) => Ok(Ok(Some(note))),
        Err(err) => Ok(Err(err.to_string())),
    }
}

fn unique_with_pass(passes: &PassSet, path: &str) -> Result<String, GatedFsError> {
    if !gated_fs::exists(passes, path)? {
        return Ok(path.to_string());
    }
    let directory = directory_name(path);
    let stem = file_name_without_extension(path);
    let extension = extension_of(path);
    for n in 1..10_000 {
        let candidate = combine(&directory, &format!("{stem}.{n}{extension}"));
        if !gated_fs::exists(passes, &candidate)? {
            return Ok(candidate);
        }
    }
    Ok(combine(
        &directory,
        &format!("{stem}.{}{extension}", uuid::Uuid::new_v4().simple()),
    ))
}

fn twin_on_the_way_with_pass(passes: &PassSet, path: &str) -> Result<bool, GatedFsError> {
    let target = Path::new(path);
    let Some(name) = target.file_name().and_then(|name| name.to_str()) else {
        return Ok(false);
    };
    let mut first_missing = name;
    let mut is_file = true;
    let mut dir = target.parent();
    while let Some(folder) = dir.filter(|folder| !folder.as_os_str().is_empty()) {
        if gated_fs::is_dir(passes, folder)? {
            break;
        }
        let Some(folder_name) = folder.file_name().and_then(|name| name.to_str()) else {
            return Ok(false);
        };
        first_missing = folder_name;
        is_file = false;
        dir = folder.parent();
    }
    let Some(there) = dir.filter(|dir| !dir.as_os_str().is_empty()) else {
        return Ok(false);
    };
    let entries = match gated_fs::read_dir(passes, there) {
        Ok(entries) => entries,
        Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
        Err(_) => return Ok(false),
    };
    Ok(entries.into_iter().any(|entry| {
        entry.name.to_str().is_some_and(|entry_name| {
            entry_name != first_missing && PathHelper::same_name(entry_name, first_missing, is_file)
        })
    }))
}

fn holds_octo_trash_with_pass(passes: &PassSet, folder: &Path) -> Result<bool, GatedFsError> {
    let entries = match gated_fs::read_dir(passes, folder) {
        Ok(entries) => entries,
        Err(err) if err.is_not_found() => return Ok(false),
        Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
        Err(_) => return Ok(false),
    };
    for entry in entries {
        let name = entry.name.to_string_lossy();
        if parse_day(&name).is_none() {
            continue;
        }
        let child = folder.join(&entry.name);
        if entry_kind_with_pass(passes, entry.kind, &child)? != Some(crate::services::gate::EntryKind::Dir) {
            continue;
        }
        if holds_octo_note_with_pass(passes, &child)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn holds_octo_note_with_pass(passes: &PassSet, dir: &Path) -> Result<bool, GatedFsError> {
    let entries = match gated_fs::read_dir(passes, dir) {
        Ok(entries) => entries,
        Err(err) if err.is_not_found() => return Ok(false),
        Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
        Err(_) => return Ok(false),
    };
    for entry in entries {
        let name = entry.name.to_string_lossy();
        let child = dir.join(&entry.name);
        if entry_kind_with_pass(passes, entry.kind, &child)? == Some(crate::services::gate::EntryKind::Dir) {
            if holds_octo_note_with_pass(passes, &child)? {
                return Ok(true);
            }
        } else if name.ends_with(LibraryActionQuarantine::MANIFEST_SUFFIX)
            || name.ends_with(LibraryActionQuarantine::RESTORED_SUFFIX)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn count_files_with_pass(passes: &PassSet, dir: &Path) -> Result<i32, GatedFsError> {
    let mut count = 0;
    for entry in gated_fs::read_dir(passes, dir)? {
        let child = dir.join(&entry.name);
        match entry_kind_with_pass(passes, entry.kind, &child)? {
            Some(crate::services::gate::EntryKind::Dir) => {
                count += count_files_with_pass(passes, &child)?;
            }
            Some(crate::services::gate::EntryKind::File) => {
                let name = entry.name.to_string_lossy();
                if !name.ends_with(LibraryActionQuarantine::MANIFEST_SUFFIX)
                    && !name.ends_with(LibraryActionQuarantine::RESTORED_SUFFIX)
                {
                    count += 1;
                }
            }
            _ => {}
        }
    }
    Ok(count)
}

fn noted_ids_with_pass(passes: &PassSet, dir: &Path, ids: &mut Vec<String>) -> Result<(), GatedFsError> {
    for entry in gated_fs::read_dir(passes, dir)? {
        let child = dir.join(&entry.name);
        match entry_kind_with_pass(passes, entry.kind, &child)? {
            Some(crate::services::gate::EntryKind::Dir) => {
                noted_ids_with_pass(passes, &child, ids)?;
            }
            Some(crate::services::gate::EntryKind::File) => {
                let name = entry.name.to_string_lossy();
                if name.ends_with(LibraryActionQuarantine::MANIFEST_SUFFIX)
                    && let Ok(Some(note)) = read_note_file_with_pass(passes, &child.to_string_lossy())?
                    && !note.navidrome_id.is_empty()
                    && !ids.contains(&note.navidrome_id)
                {
                    ids.push(note.navidrome_id);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// A note file read: None when it is not there, the words when it cannot be read.
fn read_note_file(path: &str) -> Result<Option<QuarantineManifest>, String> {
    match state_file::read_text(Path::new(path)) {
        Ok(None) => Ok(None),
        Ok(Some(text)) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| format!("its note could not be read ({e})")),
        Err(e) => Err(format!("its note could not be read ({e})")),
    }
}

/// A note file's size and modified time, or None when it cannot be read.
fn note_file_stamp(path: &str) -> Option<(u64, SystemTime)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// Removes a file; one already gone is fine.
fn remove_if_there(path: &str) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Moves `place` from under `from` to under `to`; true when it moved.
fn follow(place: &mut String, from: &str, to: &str) -> bool {
    match PathHelper::moved_path(place, from, to) {
        Some(now) => {
            *place = now;
            true
        }
        None => false,
    }
}

/// `at` cut to the 100 ns a note's time is written at, so a note written after it never reads as
/// before it.
fn whole_ticks(at: DateTime<Utc>) -> DateTime<Utc> {
    at - TimeDelta::nanoseconds(i64::from(at.timestamp_subsec_nanos() % 100))
}

/// The kept trash folder names, each one folder name; anything else in the file is dropped.
fn read_folder_names(path: &Path) -> io::Result<Vec<String>> {
    let Some(text) = state_file::read_text(path)? else {
        return Ok(Vec::new());
    };
    let names: Vec<String> =
        serde_json::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(names
        .into_iter()
        .filter(|name| !name.is_empty() && name != "." && !name.contains("..") && !name.contains(['/', '\\']))
        .collect())
}

/// Whether a day folder holds at least one Octo note (a trash note or a restored note) anywhere
/// below it.
fn holds_octo_note(dir: &Path) -> bool {
    let Ok(items) = std::fs::read_dir(dir) else {
        return false;
    };
    items.flatten().any(|item| match item.file_type() {
        Ok(kind) if kind.is_dir() => holds_octo_note(&item.path()),
        Ok(kind) if kind.is_file() => {
            let name = item.file_name().to_string_lossy().into_owned();
            name.ends_with(LibraryActionQuarantine::MANIFEST_SUFFIX)
                || name.ends_with(LibraryActionQuarantine::RESTORED_SUFFIX)
        }
        _ => false,
    })
}

/// Whether a trash folder holds a day folder (a real folder, not a link) with an Octo note in it.
fn holds_octo_trash(folder: &Path) -> bool {
    let Ok(items) = std::fs::read_dir(folder) else {
        return false;
    };
    items.flatten().any(|item| {
        item.file_type().is_ok_and(|kind| kind.is_dir())
            && parse_day(&item.file_name().to_string_lossy()).is_some()
            && holds_octo_note(&item.path())
    })
}

/// Whether a file name is an Octo note, or a note's temporary file a crash left.
#[cfg(test)]
fn is_note_file(name: &str) -> bool {
    let name = name.strip_suffix(".tmp").unwrap_or(name);
    name.ends_with(LibraryActionQuarantine::MANIFEST_SUFFIX)
        || name.ends_with(LibraryActionQuarantine::RESTORED_SUFFIX)
}

/// The directory: everything before the last separator, or empty.
fn directory_name(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(at) => path[..at].to_string(),
        None => String::new(),
    }
}

/// Everything after the last separator.
fn file_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// The file name up to its last dot.
fn file_name_without_extension(path: &str) -> String {
    let name = file_name(path);
    match name.rfind('.') {
        Some(dot) => name[..dot].to_string(),
        None => name,
    }
}

/// The extension: the name's last dot and what follows, or empty when there is no dot or
/// nothing follows it.
fn extension_of(path: &str) -> String {
    let name = file_name(path);
    match name.rfind('.') {
        Some(dot) if dot + 1 < name.len() => name[dot..].to_string(),
        _ => String::new(),
    }
}

/// A rename that never overwrites: refused when something is already at `to`.
#[cfg(test)]
fn rename_new(from: &str, to: &str) -> io::Result<()> {
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("Cannot create a file when that file already exists: '{to}'"),
        ));
    }
    std::fs::rename(from, to)
}

/// A copy that never overwrites: refused when something is already at `to`.
#[cfg(test)]
fn copy_new(from: &str, to: &str) -> io::Result<()> {
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("The file '{to}' already exists."),
        ));
    }
    std::fs::copy(from, to).map(|_| ())
}

/// A free name for `path`: itself, then ` (2)` to ` (999)` before the extension, then a GUID. A
/// name whose note or restored note is still there is taken too.
#[cfg(test)]
fn unique(path: &str) -> String {
    if !taken(path) {
        return path.to_string();
    }
    let path_ref = Path::new(path);
    let directory = path_ref
        .parent()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = path_ref
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // Stem and extension: split at the name's last dot.
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot + 1 < name.len() => (name[..dot].to_string(), name[dot..].to_string()),
        Some(dot) => (name[..dot].to_string(), String::new()),
        None => (name.clone(), String::new()),
    };
    for suffix in 2..1000 {
        let candidate = combine(&directory, &format!("{stem} ({suffix}){extension}"));
        if !taken(&candidate) {
            return candidate;
        }
    }
    combine(
        &directory,
        &format!("{stem} ({}){extension}", uuid::Uuid::new_v4().simple()),
    )
}

/// A dated trash folder's name, exactly `yyyy-MM-dd`, as midnight UTC.
fn parse_day(name: &str) -> Option<DateTime<Utc>> {
    let bytes = name.as_bytes();
    let shaped = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit());
    if !shaped {
        return None;
    }
    NaiveDate::parse_from_str(name, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|d| d.and_utc())
}

/// The files under a dated folder, not counting the notes (trash notes, restored notes, or the
/// temporary file of either).
#[cfg(test)]
fn count_files(dir: &Path) -> io::Result<i32> {
    let mut count = 0;
    for item in std::fs::read_dir(dir)? {
        let item = item?;
        let kind = item.file_type()?;
        if kind.is_dir() {
            count += count_files(&item.path())?;
        } else if !is_note_file(&item.file_name().to_string_lossy()) {
            count += 1;
        }
    }
    Ok(count)
}

/// The Navidrome ids named by the notes under `dir`, each once. A note that cannot be read names
/// nothing.
#[cfg(test)]
fn noted_ids(dir: &Path, ids: &mut Vec<String>) {
    let Ok(items) = std::fs::read_dir(dir) else {
        return;
    };
    for item in items.flatten() {
        let path = item.path();
        if item.file_type().is_ok_and(|kind| kind.is_dir()) {
            noted_ids(&path, ids);
            continue;
        }
        if !item
            .file_name()
            .to_string_lossy()
            .ends_with(LibraryActionQuarantine::MANIFEST_SUFFIX)
        {
            continue;
        }
        let Some(manifest) = state_file::read_text(&path)
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str::<QuarantineManifest>(&text).ok())
        else {
            continue;
        };
        let id = manifest.navidrome_id.trim();
        if !id.is_empty() && !ids.iter().any(|known| known == id) {
            ids.push(id.to_string());
        }
    }
}

/// Joins two paths: `b` when it is rooted, otherwise joined with one separator.
pub(crate) fn combine(a: &str, b: &str) -> String {
    if b.starts_with('/') || a.is_empty() {
        b.to_string()
    } else if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// The relative path between two full paths (case-sensitive): "." for the same path, the rest of
/// `path` under `relative_to`, otherwise a climb out with `..`.
pub(crate) fn get_relative_path(relative_to: &str, path: &str) -> String {
    let from: Vec<&str> = relative_to.split('/').filter(|s| !s.is_empty()).collect();
    let to: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    if common == from.len() && common == to.len() {
        return ".".to_string();
    }
    let mut parts: Vec<&str> = vec![".."; from.len() - common];
    parts.extend(&to[common..]);
    let mut relative = parts.join("/");
    if path.ends_with('/') && !relative.is_empty() {
        relative.push('/');
    }
    relative
}

/// Whether putting a file back at `path` would sit beside another spelling of a name on its way,
/// as Windows and SMB compare names: the file's own name in its folder, or the first folder
/// still to be made for it in the deepest folder that is there.
#[cfg(test)]
fn twin_on_the_way(path: &str) -> bool {
    let target = Path::new(path);
    let Some(name) = target.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let mut first_missing = name;
    let mut is_file = true;
    let mut dir = target.parent();
    while let Some(folder) = dir.filter(|folder| !folder.as_os_str().is_empty() && !folder.is_dir()) {
        let Some(folder_name) = folder.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        first_missing = folder_name;
        is_file = false;
        dir = folder.parent();
    }
    let Some(there) = dir.filter(|dir| !dir.as_os_str().is_empty()) else {
        return false;
    };
    std::fs::read_dir(there).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry.file_name().to_str().is_some_and(|entry| {
                entry != first_missing && PathHelper::same_name(entry, first_missing, is_file)
            })
        })
    })
}

fn file_exists(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

fn try_delete(path: &str) {
    if file_exists(path) {
        // Best effort.
        let _ = std::fs::remove_file(path);
    }
}

/// Whether a trash name is in use: a file there, or the note or restored note of one.
#[cfg(test)]
fn taken(path: &str) -> bool {
    file_exists(path)
        || file_exists(&note_path(path))
        || file_exists(&LibraryActionQuarantine::restored_note_path(path))
}

#[cfg(test)]
#[path = "library_action_quarantine_tests.rs"]
mod tests;
