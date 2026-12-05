//! Where the root sits inside Navidrome's libraries, and the check that Navidrome's songs
//! are where Octo thinks they are: adoption runs only on a verified placement.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use octo_library::LibPath;
use serde_json::Value;

use super::navidrome_walk::library_relative;
use super::seam::RootSeam;
use super::seam_types::{SeamError, SlotClass};
use crate::services::family::NavidromeAdmin;

/// Songs one check compares.
pub const SAMPLE: usize = 20;
/// Pages of Navidrome's song list one check reads at most to find them.
pub const SAMPLE_PAGES: usize = 5;
pub const PAGE: usize = 50;

/// One of Navidrome's libraries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavLibrary {
    pub id: i64,
    pub name: String,
    /// The folder as Octo sees it: `remotePath`, else `path`.
    pub folder: PathBuf,
    /// The folder as Navidrome sees it; its song paths are relative to it.
    pub path: String,
}

/// One of Navidrome's songs, by its path inside the library.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SampleSong {
    pub path: LibPath,
    pub size: i64,
}

#[async_trait]
pub trait LibraryList: Send + Sync {
    async fn libraries(&self) -> Result<Vec<NavLibrary>, String>;
    async fn sample(&self, library: &NavLibrary) -> Result<Vec<SampleSong>, String>;
}

/// Navidrome's native API, as Octo's admin.
pub struct AdminList {
    admin: Arc<NavidromeAdmin>,
}

impl AdminList {
    pub fn new(admin: Arc<NavidromeAdmin>) -> AdminList {
        AdminList { admin }
    }
}

#[async_trait]
impl LibraryList for AdminList {
    async fn libraries(&self) -> Result<Vec<NavLibrary>, String> {
        let answer = self
            .admin
            .get("/api/library")
            .await
            .map_err(|error| error.to_string())?;
        Ok(parse_libraries(&answer))
    }

    async fn sample(&self, library: &NavLibrary) -> Result<Vec<SampleSong>, String> {
        let mut found = Vec::new();
        for page in 0..SAMPLE_PAGES {
            let start = page * PAGE;
            let path = format!(
                "/api/song?_start={start}&_end={}&_sort=id&_order=ASC",
                start + PAGE
            );
            let answer = self.admin.get(&path).await.map_err(|error| error.to_string())?;
            let Value::Array(rows) = answer else {
                return Err("Navidrome's song list was not a list".to_owned());
            };
            found.extend(parse_samples(&rows, library));
            if found.len() >= SAMPLE || rows.len() < PAGE {
                break;
            }
        }
        found.truncate(SAMPLE);
        Ok(found)
    }
}

fn text(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// `/api/library`'s entries with an id and a folder.
pub fn parse_libraries(answer: &Value) -> Vec<NavLibrary> {
    let Value::Array(entries) = answer else {
        return Vec::new();
    };
    let mut libraries: Vec<NavLibrary> = entries
        .iter()
        .filter_map(|entry| {
            let id = entry.get("id").and_then(Value::as_i64)?;
            let path = text(entry.get("path")).unwrap_or_default().to_owned();
            let folder = text(entry.get("remotePath"))
                .map(str::to_owned)
                .or_else(|| (!path.is_empty()).then(|| path.clone()))?;
            Some(NavLibrary {
                id,
                name: text(entry.get("name")).unwrap_or_default().to_owned(),
                folder: PathBuf::from(folder),
                path,
            })
        })
        .collect();
    libraries.sort_by_key(|library| library.id);
    libraries
}

/// The present songs of `library` among `rows`, by their path inside it. A row without
/// `libraryId` (Navidrome before 0.55) belongs to the one library.
pub fn parse_samples(rows: &[Value], library: &NavLibrary) -> Vec<SampleSong> {
    rows.iter()
        .filter(|row| {
            row.get("libraryId")
                .and_then(Value::as_i64)
                .is_none_or(|id| id == library.id)
        })
        .filter(|row| !row.get("missing").and_then(Value::as_bool).unwrap_or(false))
        .filter_map(|row| {
            let path = text(row.get("path"))?;
            let library_path = text(row.get("libraryPath")).unwrap_or(library.path.as_str());
            let size = row.get("size").and_then(Value::as_i64)?;
            Some(SampleSong {
                path: LibPath::from_text(library_relative(path, library_path)),
                size,
            })
        })
        .collect()
}

/// Where the root is and what Navidrome calls it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub root: PathBuf,
    /// Navidrome's library the root lies in, when Navidrome listed one.
    pub library: Option<NavLibrary>,
    /// The root's path inside that library.
    pub prefix: LibPath,
    /// Whether the folders' names place the root (else only a sample can).
    pub by_name: bool,
}

fn pick<'a>(libraries: &[&'a NavLibrary], pinned: &str) -> Option<&'a NavLibrary> {
    let pinned = pinned.trim();
    libraries
        .iter()
        .find(|library| !pinned.is_empty() && (library.folder == Path::new(pinned) || library.path == pinned))
        .or_else(|| libraries.iter().min_by_key(|library| library.id))
        .copied()
}

/// The music folder is the library itself; or lies inside one, whose folder becomes the
/// root when Octo can see it (else the root keeps its path inside it as the prefix); or holds
/// libraries, of which the pinned one (else the lowest id) is the root. With no relation the
/// root stays the music folder, placed in the pinned or first library, and only a sample of
/// Navidrome's songs can verify it.
pub fn target(
    music_root: &Path,
    pinned: &str,
    libraries: &[NavLibrary],
    exists: &dyn Fn(&Path) -> bool,
) -> Target {
    if let Some(library) = libraries.iter().find(|library| library.folder == music_root) {
        return Target {
            root: music_root.to_path_buf(),
            library: Some(library.clone()),
            prefix: LibPath::root(),
            by_name: true,
        };
    }
    let deepest = libraries
        .iter()
        .filter_map(|library| {
            let inside = music_root.strip_prefix(&library.folder).ok()?;
            (!inside.as_os_str().is_empty()).then_some((library, inside))
        })
        .max_by_key(|(library, _)| library.folder.components().count());
    if let Some((library, inside)) = deepest {
        return if exists(&library.folder) {
            Target {
                root: library.folder.clone(),
                library: Some(library.clone()),
                prefix: LibPath::root(),
                by_name: true,
            }
        } else {
            Target {
                root: music_root.to_path_buf(),
                library: Some(library.clone()),
                prefix: LibPath::from_os(inside.as_os_str()),
                by_name: true,
            }
        };
    }
    let held: Vec<&NavLibrary> = libraries
        .iter()
        .filter(|library| library.folder.starts_with(music_root) && exists(&library.folder))
        .collect();
    if let Some(library) = pick(&held, pinned) {
        return Target {
            root: library.folder.clone(),
            library: Some(library.clone()),
            prefix: LibPath::root(),
            by_name: true,
        };
    }
    let all: Vec<&NavLibrary> = libraries.iter().collect();
    Target {
        root: music_root.to_path_buf(),
        library: pick(&all, pinned).cloned(),
        prefix: LibPath::root(),
        by_name: libraries.is_empty(),
    }
}

/// What a sample of Navidrome's songs said about a placement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verified {
    Yes { matched: usize, sampled: usize },
    No { matched: usize, sampled: usize },
    CannotTell(String),
}

impl Verified {
    pub fn is_yes(&self) -> bool {
        matches!(self, Verified::Yes { .. })
    }

    /// The card's line; none when verified.
    pub fn line(&self) -> Option<String> {
        match self {
            Verified::Yes { .. } => None,
            Verified::No { matched, sampled } => Some(format!(
                "Navidrome's songs are not where Octo expects them in this folder ({matched} of {sampled} found), so Octo keeps its own song ids."
            )),
            Verified::CannotTell(why) => Some(format!(
                "Octo has not yet confirmed where this folder sits in Navidrome's library: {why}. Song ids stay Octo's own until it has."
            )),
        }
    }
}

/// Stats each sampled song inside the root at its path less the prefix: more than half at
/// Navidrome's size verifies. With none of them inside the prefix, a placement by name stands.
pub async fn verify(seam: &RootSeam, target: &Target, samples: &[SampleSong]) -> Verified {
    let (mut sampled, mut matched) = (0, 0);
    for song in samples {
        let Some(path) = song.path.strip_prefix(&target.prefix) else {
            continue;
        };
        if path.is_root() {
            continue;
        }
        sampled += 1;
        match seam.stat(SlotClass::Probe, &path).await {
            Ok(stat) if i64::try_from(stat.size).is_ok_and(|size| size == song.size) => matched += 1,
            Ok(_) => {}
            Err(SeamError::Wait | SeamError::TimedOut { .. }) => {
                return Verified::CannotTell("the music folder is not answering".to_owned());
            }
            Err(_) => {}
        }
    }
    if sampled == 0 {
        return if target.by_name {
            Verified::Yes { matched, sampled }
        } else {
            Verified::CannotTell("Navidrome lists no songs in this folder yet".to_owned())
        };
    }
    if matched * 2 > sampled {
        Verified::Yes { matched, sampled }
    } else {
        Verified::No { matched, sampled }
    }
}

#[cfg(test)]
#[path = "placement_tests.rs"]
mod tests;
