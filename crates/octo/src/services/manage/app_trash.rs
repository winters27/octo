//! The Family members' trash that the app actions' history does not list: files the Family pool
//! sent to the trash because no member had them any more, and files an app action sent there
//! whose history row is gone, each with an `.octo-action.json` note beside it.
//! `library_edits.trash()` lists the notes a listed history row names; [`list`] lists every other
//! note, so each note shows in exactly one list. Restore puts a file back where it was; Empty
//! deletes it, its sidecars and its note for good. Every file step runs through the gate's
//! passes on a blocking thread.

use std::collections::HashSet;
use std::path::{Component, Path};
use std::sync::Arc;

use octo_core::settings::LibraryAction;

use super::errors::{self, ManageError, octo_code};
use super::io::{Tried, Waits, retry, try_on_passes};
use super::runs::words;
use super::service::{ManageService, manage_admin};
use crate::services::accounts::Principal;
use crate::services::gate::TargetSet;
use crate::services::gate::gated_fs::{self, EntryKind, GatedFsError, PassSet};
use crate::services::library::{
    LibraryActionEntry, LibraryActionJournal, LibraryActionQuarantine, LibraryEditService,
    QuarantineManifest, StoredActionState,
};

/// A history row `library_edits.trash()` lists, by the trash file it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub trash_path: String,
    /// A replacement's file in the library now; the row is listed only while it is there.
    pub revealed: Option<String>,
}

/// The history keys of the rows `library_edits.trash()` shows now. That list stops at 500 songs,
/// so a row past its end is not shown even though it passes the filter below.
pub type ShownTrash = Arc<dyn Fn() -> HashSet<String> + Send + Sync>;

/// [`ShownTrash`] over the apps' own Trash list.
pub fn shown_trash(edits: &Arc<LibraryEditService>) -> ShownTrash {
    let edits = Arc::clone(edits);
    Arc::new(move || edits.trash().into_iter().filter_map(|song| song.key).collect())
}

/// The rows `library_edits.trash()` lists from the history, by the same test it makes: applied,
/// not a dry run, naming a trash file, and a delete, or a replacement whose new file names a
/// place; with `shown`, only the rows whose key it holds, so a row past the end of that capped
/// list leaves its note to [`list`]. Whether each file is there is read under the gate in [`list`].
pub fn listed_rows(rows: &[LibraryActionEntry], shown: Option<&HashSet<String>>) -> Vec<Listed> {
    rows.iter()
        .filter(|row| !row.dry_run && row.state == StoredActionState::Applied)
        .filter(|row| shown.is_none_or(|keys| keys.contains(&row.key)))
        .filter_map(|row| {
            let trash_path = row.quarantine_path.clone()?;
            match row.action {
                LibraryAction::Delete => Some(Listed {
                    trash_path,
                    revealed: None,
                }),
                LibraryAction::BetterQuality | LibraryAction::WrongSong | LibraryAction::WrongVersion => {
                    Some(Listed {
                        trash_path,
                        revealed: Some(row.revealed_path.clone()?),
                    })
                }
                _ => None,
            }
        })
        .collect()
}

/// Whether a file is at `path`. A refusal the gate clears by retrying is passed up; any other
/// refusal (a place outside the gate's roots) reads as no file, as `library_edits` reads it.
fn there(passes: &PassSet, path: &str) -> Result<bool, GatedFsError> {
    match gated_fs::is_file(passes, path) {
        Ok(found) => Ok(found),
        Err(error) if retry(&error) => Err(error),
        Err(_) => Ok(false),
    }
}

/// The trash files `history` lists in `library_edits.trash()` now.
fn named_by(passes: &PassSet, history: &[Listed]) -> Result<HashSet<String>, GatedFsError> {
    let mut named = HashSet::new();
    for row in history {
        let revealed = match &row.revealed {
            Some(revealed) => there(passes, revealed)?,
            None => true,
        };
        if revealed && there(passes, &row.trash_path)? {
            named.insert(row.trash_path.clone());
        }
    }
    Ok(named)
}

/// One trashed file of the Family members' trash.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppTrashed {
    /// Where the file waits; Restore and Empty name it.
    pub trash_path: String,
    /// Where Restore puts it back.
    pub original_path: String,
    /// The note's title, else the file's name without its extension.
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Who sent it there ("family" for a pool file no member had any more).
    pub removed_by: String,
    /// Unix ms.
    pub removed_at: i64,
}

/// The note file beside trashed file `trash_path`.
pub fn note_of(trash_path: &str) -> String {
    format!("{trash_path}{}", LibraryActionQuarantine::MANIFEST_SUFFIX)
}

/// Whether `path` is a place inside one of `root`'s trash folders, with no `..` step.
pub fn in_trash(quarantine: &LibraryActionQuarantine, root: &str, path: &str) -> bool {
    let place = Path::new(path);
    if place
        .components()
        .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return false;
    }
    quarantine
        .trash_roots(root)
        .iter()
        .any(|folder| place.starts_with(folder) && place != Path::new(folder))
}

/// Every note file under `folder`, depth first. Links are never followed; a folder that is gone
/// holds nothing.
fn walk(passes: &PassSet, folder: &Path, notes: &mut Vec<String>) -> Result<(), GatedFsError> {
    let entries = match gated_fs::read_dir(passes, folder) {
        Ok(entries) => entries,
        Err(error) if error.is_not_found() => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let path = folder.join(&entry.name);
        let kind = match entry.kind {
            Some(kind) => kind,
            None => match gated_fs::lstat(passes, &path) {
                Ok(stat) if stat.is_dir() => EntryKind::Dir,
                Ok(stat) if stat.is_file() => EntryKind::File,
                Ok(_) => EntryKind::Other,
                Err(error) if error.is_not_found() => continue,
                Err(error) => return Err(error),
            },
        };
        match kind {
            EntryKind::Dir => walk(passes, &path, notes)?,
            EntryKind::File => {
                if let Some(text) = path.to_str()
                    && text.ends_with(LibraryActionQuarantine::MANIFEST_SUFFIX)
                {
                    notes.push(text.to_string());
                }
            }
            EntryKind::Symlink | EntryKind::Other => {}
        }
    }
    Ok(())
}

fn entry_of(trash_path: &str, note: &QuarantineManifest) -> AppTrashed {
    let title = if note.title.is_empty() {
        Path::new(&note.original_path)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        note.title.clone()
    };
    AppTrashed {
        trash_path: trash_path.to_string(),
        original_path: note.original_path.clone(),
        title,
        artist: note.artist.clone(),
        album: note.album.clone(),
        removed_by: note.username.clone(),
        removed_at: note.at_utc.timestamp_millis(),
    }
}

/// The notes under `root`'s trash folders whose file is still there, less the ones a row of
/// `history` (`listed_rows`) lists in `library_edits.trash()`, newest first. A note an app
/// action wrote is listed here once its history row is gone.
pub fn list(
    passes: &PassSet,
    quarantine: &LibraryActionQuarantine,
    root: &str,
    history: &[Listed],
) -> Result<Vec<AppTrashed>, GatedFsError> {
    let mut notes = Vec::new();
    for folder in quarantine.trash_roots(root) {
        walk(passes, Path::new(&folder), &mut notes)?;
    }
    let named = named_by(passes, history)?;
    let mut listed = Vec::new();
    for note_path in notes {
        let Some(trash_path) = note_path.strip_suffix(LibraryActionQuarantine::MANIFEST_SUFFIX) else {
            continue;
        };
        let Ok(Some(note)) = quarantine.read_note_with_pass(passes, trash_path)? else {
            continue;
        };
        if named.contains(trash_path) || !gated_fs::is_file(passes, trash_path)? {
            continue;
        }
        listed.push(entry_of(trash_path, &note));
    }
    listed.sort_by(|a, b| {
        b.removed_at
            .cmp(&a.removed_at)
            .then_with(|| a.trash_path.cmp(&b.trash_path))
    });
    Ok(listed)
}

/// Puts trashed file `trash_path` back where its note says it was, with its sidecars. The inner
/// `Err` holds the words a person reads when it stays in the trash.
pub fn restore(
    passes: &PassSet,
    quarantine: &LibraryActionQuarantine,
    root: &str,
    trash_path: &str,
) -> Result<Result<(), String>, GatedFsError> {
    if !in_trash(quarantine, root, trash_path) {
        return Ok(Err(words::NOT_IN_APP_TRASH.to_string()));
    }
    if !gated_fs::is_file(passes, trash_path)? {
        return Ok(Err(words::SAVED_GONE.to_string()));
    }
    let result = quarantine.restore_with_pass(passes, trash_path, Some(root))?;
    if result.moved {
        return Ok(Ok(()));
    }
    let why = result.error.unwrap_or_default();
    Ok(Err(format!("Octo couldn't put this file back: {why}.")))
}

fn remove_if_there(passes: &PassSet, path: &str) -> Result<(), GatedFsError> {
    match gated_fs::remove_file(passes, path) {
        Err(error) if !error.is_not_found() => Err(error),
        _ => Ok(()),
    }
}

/// Deletes trashed file `trash_path`, its sidecars in the trash and its note for good. False when
/// it is not a trash entry (outside the trash folders, or no note beside it).
pub fn purge(
    passes: &PassSet,
    quarantine: &LibraryActionQuarantine,
    root: &str,
    trash_path: &str,
) -> Result<bool, GatedFsError> {
    if !in_trash(quarantine, root, trash_path) {
        return Ok(false);
    }
    let note = match quarantine.read_note_with_pass(passes, trash_path)? {
        Ok(Some(note)) => note,
        _ => return Ok(false),
    };
    for sidecar in note.sidecars.iter().flatten() {
        if in_trash(quarantine, root, &sidecar.quarantine_path) {
            remove_if_there(passes, &sidecar.quarantine_path)?;
        }
    }
    remove_if_there(passes, trash_path)?;
    remove_if_there(passes, &note_of(trash_path))?;
    Ok(true)
}

fn absent(passes: &PassSet, path: &str) -> Result<bool, GatedFsError> {
    match gated_fs::lstat(passes, Path::new(path)) {
        Ok(_) => Ok(false),
        Err(error) if error.is_not_found() => Ok(true),
        Err(error) => Err(error),
    }
}

/// How many of `trash_paths` (each once) are trash places with neither the file nor its note
/// there now. Empty answers this after its work, so the count is the state the work left.
pub fn emptied(
    passes: &PassSet,
    quarantine: &LibraryActionQuarantine,
    root: &str,
    trash_paths: &[String],
) -> Result<u64, GatedFsError> {
    let mut seen = HashSet::new();
    let mut gone = 0;
    for path in trash_paths {
        if !seen.insert(path.as_str()) || !in_trash(quarantine, root, path) {
            continue;
        }
        if absent(passes, path)? && absent(passes, &note_of(path))? {
            gone += 1;
        }
    }
    Ok(gone)
}

/// Empty: deletes each of `trash_paths` ([`purge`]), then answers [`emptied`]'s count of what
/// the work left. A try the gate runs again, or the same request again, answers the same.
pub fn empty(
    passes: &PassSet,
    quarantine: &LibraryActionQuarantine,
    root: &str,
    trash_paths: &[String],
) -> Result<u64, GatedFsError> {
    for path in trash_paths {
        purge(passes, quarantine, root, path)?;
    }
    emptied(passes, quarantine, root, trash_paths)
}

impl ManageService {
    /// Runs `work` once over the Family members' folder and its trash under fresh passes
    /// (`io::try_on_passes`): a closed folder refuses at once with why, never holding the request.
    /// None while Family is off.
    async fn on_members_trash<T, F>(&self, work: F) -> Result<Option<T>, ManageError>
    where
        T: Send + 'static,
        F: Fn(&PassSet, &LibraryActionQuarantine, &str) -> Result<T, GatedFsError> + Send + Sync + 'static,
    {
        let Some(family) = self.parts.family.as_ref().filter(|family| family.active()) else {
            return Ok(None);
        };
        let root = family.members_root();
        let quarantine = Arc::new(LibraryActionQuarantine::new(Arc::clone(&self.parts.settings)));
        let done = try_on_passes(
            self.parts.own_library.gate_parts(),
            TargetSet::both(),
            &self.engine.lifetime,
            move |passes| work(passes, &quarantine, &root),
        )
        .await;
        match done {
            Tried::Done(value) => Ok(Some(value)),
            // Family is on here, so a closed root is a disk not reachable now.
            Tried::Closed(..) => Err(ManageError::new(
                0,
                octo_code::NOT_OPEN,
                words::waiting(Waits::Folder),
            )),
            Tried::Stopped => Err(ManageError::new(0, octo_code::NOT_OPEN, words::NOT_READY)),
            Tried::Failed(error) => {
                tracing::warn!("manage: the Family trash could not be read or changed: {error}");
                Err(ManageError::new(
                    0,
                    octo_code::STORE_ERROR,
                    errors::words::STORE_ERROR,
                ))
            }
        }
    }

    /// The app actions' history and the keys the apps' Trash list shows, which together say which
    /// Family trash notes `library_edits.trash()` lists. Only the first call counts; until it is
    /// made every note lists here.
    pub fn set_action_history(&self, history: Arc<LibraryActionJournal>, shown: ShownTrash) {
        let _ = self.action_history.set((history, shown));
    }

    /// The Family members' trash that `library_edits.trash()` does not list, newest first. Empty
    /// while Family is off; a gate or disk error is logged and lists nothing. The caller checks
    /// that the viewer is an admin.
    pub async fn app_trashed(&self) -> Vec<AppTrashed> {
        let handed = self.action_history.get().cloned();
        let read = tokio::task::spawn_blocking(move || {
            handed.map(|(history, shown)| (history.recent(usize::MAX), shown()))
        })
        .await;
        let history = match read {
            Ok(Some((rows, shown))) => listed_rows(&rows, Some(&shown)),
            Ok(None) => Vec::new(),
            Err(error) => {
                tracing::warn!("manage: the apps' trash list could not be read: {error}");
                return Vec::new();
            }
        };
        self.on_members_trash(move |passes, quarantine, root| list(passes, quarantine, root, &history))
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Restore of one Family trash entry, by an admin: the file and its sidecars go back where
    /// they were.
    pub async fn restore_app_trashed(
        &self,
        principal: &Principal,
        trash_path: &str,
    ) -> Result<(), ManageError> {
        manage_admin(&self.parts.accounts, principal).await?;
        let wanted = trash_path.to_string();
        let restored = self
            .on_members_trash(move |passes, quarantine, root| restore(passes, quarantine, root, &wanted))
            .await?;
        match restored {
            None => Err(ManageError::new(70, octo_code::NOT_FOUND, words::NO_FAMILY_TRASH)),
            Some(Ok(())) => Ok(()),
            Some(Err(why)) if why == words::SAVED_GONE => {
                Err(ManageError::new(70, octo_code::SAVED_GONE, why))
            }
            Some(Err(why)) => Err(ManageError::new(70, octo_code::NOT_FOUND, why)),
        }
    }

    /// Empty of Family trash entries, app or pool, by an admin: each file, its sidecars and its
    /// note are deleted for good; a path no longer in the trash is passed. Answers how many of
    /// the requested trash places are empty once the work is over ([`emptied`]), so a repeat of
    /// the work after the gate parks, or of the same request, answers the same count.
    pub async fn purge_app_trashed(
        &self,
        principal: &Principal,
        trash_paths: &[String],
    ) -> Result<u64, ManageError> {
        manage_admin(&self.parts.accounts, principal).await?;
        let wanted = trash_paths.to_vec();
        let purged = self
            .on_members_trash(move |passes, quarantine, root| empty(passes, quarantine, root, &wanted))
            .await?;
        Ok(purged.unwrap_or(0))
    }
}
