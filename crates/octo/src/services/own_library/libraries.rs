//! The libraries Octo serves in Octo mode, as the dashboard's Libraries section manages them: the
//! main library (the music folder), Family members' own libraries, and folders an admin adds.
//! This file reads their rows with counts, checks a folder and a name typed for a library, and
//! renames one. Adding and removing go through the same library doors Family uses
//! (`OctoMemberAccounts`), which start and stop each library's scanner and watcher.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use octo_store::{Store, StoreError};
use rusqlite::params;
use serde::Serialize;

use crate::services::family::navidrome_admin::AdminError;
use crate::services::gate::gated_fs::normalize_lexical;

/// The longest library name the dashboard accepts, in characters.
pub const NAME_MAX: usize = 80;

/// The most libraries Octo serves, Family members' own counted: each one runs a scanner and a
/// watcher, so their number stays bounded. Every new library goes through
/// `OctoMemberAccounts::create_library`, which refuses past it.
pub const MAX_LIBRARIES: usize = 64;

/// The status [`limit_refusal`] answers with.
const LIMIT_STATUS: u16 = 409;

/// What the dashboard says when `count` libraries leave no room for another; `None` when one fits.
pub fn no_room(count: usize) -> Option<String> {
    (count >= MAX_LIBRARIES).then(|| {
        format!(
            "Octo serves at most {MAX_LIBRARIES} libraries. Remove one you no longer use, then add this one."
        )
    })
}

/// The refusal the library door answers when the store already holds [`MAX_LIBRARIES`].
pub fn limit_refusal() -> AdminError {
    AdminError::Status {
        status: LIMIT_STATUS,
        body: no_room(MAX_LIBRARIES).unwrap_or_default(),
    }
}

/// Whether `error` is the library door's [`limit_refusal`].
pub fn is_limit_refusal(error: &AdminError) -> bool {
    matches!(error, AdminError::Status { status, body } if *status == LIMIT_STATUS && no_room(MAX_LIBRARIES).as_deref() == Some(body.as_str()))
}

/// What the Family page says when a new member's own library would pass [`MAX_LIBRARIES`].
pub fn member_limit_words(name: &str) -> String {
    format!(
        "Octo is at its limit of {MAX_LIBRARIES} libraries, so it can't make {name}'s own library. Remove a library you no longer use on the Library folder page, then add {name} again."
    )
}

/// One library with what the dashboard shows of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryRecord {
    pub id: i64,
    pub name: String,
    pub path: String,
    pub songs: i64,
    pub albums: i64,
    /// Nobody but admins gets it unless an admin names it for them.
    pub admins_only: bool,
}

/// Every library in the store, oldest first, with its present song and album counts.
pub async fn records(store: &Store) -> Result<Vec<LibraryRecord>, StoreError> {
    store
        .read(|conn| {
            let mut statement = conn.prepare(
                "SELECT l.lib, l.name, l.root,
                        (SELECT COUNT(*) FROM song s WHERE s.lib = l.lib AND s.missing_since IS NULL),
                        (SELECT COUNT(*) FROM album a WHERE a.lib = l.lib AND a.missing_since IS NULL),
                        l.admins_only
                   FROM library l
                  ORDER BY l.lib ASC",
            )?;
            let rows = statement
                .query_map([], |row| {
                    let root: Vec<u8> = row.get(2)?;
                    Ok(LibraryRecord {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        path: String::from_utf8_lossy(&root).into_owned(),
                        songs: row.get(3)?,
                        albums: row.get(4)?,
                        admins_only: row.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
}

/// Every library id in the store, smallest first.
pub async fn ids(store: &Store) -> Result<Vec<i64>, StoreError> {
    store
        .read(|conn| {
            let mut statement = conn.prepare("SELECT lib FROM library ORDER BY lib ASC")?;
            let ids = statement
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            Ok(ids)
        })
        .await
}

/// How many present songs are in every library but `main`.
pub async fn songs_outside(store: &Store, main: i64) -> Result<u64, StoreError> {
    store
        .read(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM song WHERE lib <> ?1 AND missing_since IS NULL",
                params![main],
                |row| row.get(0),
            )
        })
        .await
}

/// Gives library `id` the name `name`. False when there is no such library.
pub async fn rename(store: &Store, id: i64, name: String) -> Result<bool, StoreError> {
    store
        .write(move |tx| {
            let changed = tx.execute("UPDATE library SET name = ?1 WHERE lib = ?2", params![name, id])?;
            Ok(changed > 0)
        })
        .await
}

/// Why a folder cannot become a library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderRefusal {
    Empty,
    NotAbsolute,
    Climbs,
    NotFound,
    NotFolder,
    Unreadable(String),
    Taken(String),
    Inside(String),
    Holds(String),
    HoldsOcto,
}

impl FolderRefusal {
    /// What the person adding the library is told, about the folder they typed.
    pub fn words(&self, typed: &str) -> String {
        let typed = typed.trim();
        match self {
            FolderRefusal::Empty => "Type the folder's full path, for example /audiobooks.".to_string(),
            FolderRefusal::NotAbsolute | FolderRefusal::Climbs => {
                "Type the folder's full path from the top, for example /audiobooks.".to_string()
            }
            FolderRefusal::NotFound => format!(
                "Octo can't find {typed}. If Octo runs in Docker, add the folder to its volumes first, then try again."
            ),
            FolderRefusal::NotFolder => format!("{typed} is a file, not a folder."),
            FolderRefusal::Unreadable(error) => {
                format!("Octo can't open {typed} ({error}). Check that Octo's user can read it.")
            }
            FolderRefusal::Taken(name) => format!("{name} already uses this folder."),
            FolderRefusal::Inside(name) => format!(
                "This folder is inside {name}, so its songs are already in {name}. Pick a folder outside it."
            ),
            FolderRefusal::Holds(name) => format!(
                "This folder holds {name}'s folder. Pick a folder that doesn't contain another library."
            ),
            FolderRefusal::HoldsOcto => {
                "This folder holds Octo's own settings folder. Pick a folder with music in it.".to_string()
            }
        }
    }
}

/// Why a name cannot be a library's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameRefusal {
    Empty,
    TooLong,
    Taken(String),
}

impl NameRefusal {
    pub fn words(&self) -> String {
        match self {
            NameRefusal::Empty => "Give the library a name.".to_string(),
            NameRefusal::TooLong => format!("Keep the name under {NAME_MAX} characters."),
            NameRefusal::Taken(name) => format!("Another library is already called {name}."),
        }
    }
}

/// The trimmed name `raw`, when no library but `except` has it (letter case aside).
pub fn check_name(
    raw: &str,
    libraries: &[LibraryRecord],
    except: Option<i64>,
) -> Result<String, NameRefusal> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(NameRefusal::Empty);
    }
    if name.chars().count() > NAME_MAX {
        return Err(NameRefusal::TooLong);
    }
    let lower = name.to_lowercase();
    if let Some(other) = libraries
        .iter()
        .find(|library| Some(library.id) != except && library.name.trim().to_lowercase() == lower)
    {
        return Err(NameRefusal::Taken(other.name.clone()));
    }
    Ok(name.to_string())
}

/// The folder `raw` as a library root: an absolute folder Octo can list, that no library already
/// covers, that covers no library, and that does not hold one of `reserved` (Octo's own folders).
pub fn check_folder(
    raw: &str,
    libraries: &[LibraryRecord],
    reserved: &[PathBuf],
) -> Result<PathBuf, FolderRefusal> {
    let typed = raw.trim();
    if typed.is_empty() {
        return Err(FolderRefusal::Empty);
    }
    let path = Path::new(typed);
    if !path.is_absolute() {
        return Err(FolderRefusal::NotAbsolute);
    }
    let lexical = normalize_lexical(path);
    if lexical.escaped {
        return Err(FolderRefusal::Climbs);
    }
    let folder = lexical.path;
    match std::fs::metadata(&folder) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(FolderRefusal::NotFolder),
        Err(error) if error.kind() == ErrorKind::NotFound => return Err(FolderRefusal::NotFound),
        Err(error) => return Err(FolderRefusal::Unreadable(error.kind().to_string())),
    }
    if let Err(error) = std::fs::read_dir(&folder) {
        return Err(FolderRefusal::Unreadable(error.kind().to_string()));
    }
    let new_keys = keys_of(&folder);
    for library in libraries {
        let library_keys = keys_of(Path::new(library.path.trim()));
        match relation(&new_keys, &library_keys) {
            Some(Relation::Same) => return Err(FolderRefusal::Taken(library.name.clone())),
            Some(Relation::Inside) => return Err(FolderRefusal::Inside(library.name.clone())),
            Some(Relation::Holds) => return Err(FolderRefusal::Holds(library.name.clone())),
            None => {}
        }
    }
    for own in reserved {
        if matches!(
            relation(&new_keys, &keys_of(own)),
            Some(Relation::Same | Relation::Holds)
        ) {
            return Err(FolderRefusal::HoldsOcto);
        }
    }
    Ok(folder)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Relation {
    Same,
    Inside,
    Holds,
}

/// The ways one folder is compared: as typed (cleaned) and, when it resolves, with its links
/// followed, letter case folded where the platform's file names ignore it.
fn keys_of(path: &Path) -> Vec<PathBuf> {
    let mut keys = vec![fold(&normalize_lexical(path).path)];
    if let Ok(real) = std::fs::canonicalize(path) {
        let real = fold(&real);
        if !keys.contains(&real) {
            keys.push(real);
        }
    }
    keys
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn fold(path: &Path) -> PathBuf {
    PathBuf::from(path.to_string_lossy().to_lowercase())
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn fold(path: &Path) -> PathBuf {
    path.to_path_buf()
}

fn relation(new: &[PathBuf], existing: &[PathBuf]) -> Option<Relation> {
    for a in new {
        for b in existing {
            if b.as_os_str().is_empty() {
                continue;
            }
            if a == b {
                return Some(Relation::Same);
            }
            if a.starts_with(b) {
                return Some(Relation::Inside);
            }
            if b.starts_with(a) {
                return Some(Relation::Holds);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: i64, name: &str, path: &Path) -> LibraryRecord {
        LibraryRecord {
            id,
            name: name.to_string(),
            path: path.to_string_lossy().into_owned(),
            songs: 0,
            albums: 0,
            admins_only: false,
        }
    }

    #[test]
    fn a_folder_is_taken_inside_or_holding_another_library_and_otherwise_fine() {
        let temp = tempfile::tempdir().expect("temp");
        let music = temp.path().join("music");
        let books = temp.path().join("books");
        let inner = music.join("Audiobooks");
        std::fs::create_dir_all(&inner).expect("inner");
        std::fs::create_dir_all(&books).expect("books");
        let libraries = vec![record(1, "Music Library", &music)];

        assert_eq!(
            check_folder(books.to_str().unwrap(), &libraries, &[]),
            Ok(books.clone())
        );
        assert_eq!(
            check_folder(music.to_str().unwrap(), &libraries, &[]),
            Err(FolderRefusal::Taken("Music Library".into()))
        );
        assert_eq!(
            check_folder(inner.to_str().unwrap(), &libraries, &[]),
            Err(FolderRefusal::Inside("Music Library".into()))
        );
        assert_eq!(
            check_folder(temp.path().to_str().unwrap(), &libraries, &[]),
            Err(FolderRefusal::Holds("Music Library".into()))
        );
        assert_eq!(
            check_folder(
                books.to_str().unwrap(),
                &[],
                std::slice::from_ref(&books.join("config"))
            ),
            Err(FolderRefusal::HoldsOcto)
        );
    }

    #[test]
    fn a_folder_that_is_missing_a_file_relative_or_blank_is_refused() {
        let temp = tempfile::tempdir().expect("temp");
        let file = temp.path().join("song.mp3");
        std::fs::write(&file, b"x").expect("file");
        assert_eq!(check_folder("  ", &[], &[]), Err(FolderRefusal::Empty));
        assert_eq!(
            check_folder("music/books", &[], &[]),
            Err(FolderRefusal::NotAbsolute)
        );
        assert_eq!(
            check_folder(temp.path().join("nope").to_str().unwrap(), &[], &[]),
            Err(FolderRefusal::NotFound)
        );
        assert_eq!(
            check_folder(file.to_str().unwrap(), &[], &[]),
            Err(FolderRefusal::NotFolder)
        );
    }

    #[test]
    fn the_library_count_is_bounded() {
        assert_eq!(no_room(MAX_LIBRARIES - 1), None);
        assert!(no_room(MAX_LIBRARIES).is_some_and(|words| words.contains("at most 64 libraries")));
        assert!(no_room(MAX_LIBRARIES + 3).is_some());
        assert!(is_limit_refusal(&limit_refusal()));
        assert!(!is_limit_refusal(&AdminError::Status {
            status: 409,
            body: "A file is being placed in this library right now.".into(),
        }));
        assert!(member_limit_words("Alex").contains("can't make Alex's own library"));
    }

    #[test]
    fn names_are_trimmed_required_short_and_unique_ignoring_case() {
        let libraries = vec![
            record(1, "Music Library", Path::new("/music")),
            record(2, "Books", Path::new("/books")),
        ];
        assert_eq!(check_name("  Kids ", &libraries, None), Ok("Kids".into()));
        assert_eq!(check_name("", &libraries, None), Err(NameRefusal::Empty));
        assert_eq!(
            check_name(&"x".repeat(NAME_MAX + 1), &libraries, None),
            Err(NameRefusal::TooLong)
        );
        assert_eq!(
            check_name("books", &libraries, None),
            Err(NameRefusal::Taken("Books".into()))
        );
        assert_eq!(check_name("BOOKS", &libraries, Some(2)), Ok("BOOKS".into()));
    }
}
