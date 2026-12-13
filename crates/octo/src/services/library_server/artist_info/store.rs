//! What Octo learned about each library artist, kept in its config folder and never in the music
//! folder: `<config>/artist-info/<artist id>.json` and the picture it fetched,
//! `<config>/artist-info/<artist id>.jpg`. A picture the owner uploaded lives apart, in
//! `<config>/artist-images/`, so nothing here ever replaces it. Fetched pictures are kept within
//! a budget, the ones served longest ago removed first; records are small and stay until their
//! artist leaves the library.

use std::collections::HashSet;
use std::fs::FileTimes;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::sources::SimilarName;
use crate::services::manage::artist_images::{valid_id, write_synced};

/// The folder under the config folder.
pub const INFO_DIR: &str = "artist-info";

/// One artist's looked-up info.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ArtistRecord {
    /// The artist's name when it was looked up: a new name is looked up again.
    pub name: String,
    /// When the info counts from, in ms since the Unix epoch. A lookup a source was too busy to
    /// answer is dated earlier, so it is asked again sooner.
    pub looked_up_ms: i64,
    pub mbid: String,
    pub biography: String,
    /// The `lastFmUrl` clients link: the artist's Last.fm page.
    pub link: String,
    pub similar: Vec<SimilarName>,
    /// Where the fetched picture came from (`apple`, `deezer`), empty without one.
    pub picture_source: String,
    /// When a picture was last looked for, in ms since the Unix epoch.
    pub picture_ms: i64,
}

/// `<config>/artist-info`.
pub fn info_dir(config: &Path) -> PathBuf {
    crate::services::config_folder::at(config, INFO_DIR)
}

/// What a kept file holds, and the ending of its name.
const RECORD: &str = ".json";
const PICTURE: &str = ".jpg";

/// `<dir>/<id><kind>`, the only way this module names a file after an artist id. The id must be
/// one plain file name ([`valid_id`]: 1 to 64 ASCII letters, digits, `-` and `_`), so it holds no
/// separator, no drive, no `.` and never `..`, and the file is always directly inside `dir`; any
/// other id names no file at all. `dir` is always [`info_dir`] of Octo's config folder, never the
/// music folder. Ids come from the library's own rows or from this folder's own file names, and
/// whatever their source, one that is not a plain file name never reaches the filesystem.
pub fn kept_file(dir: &Path, id: &str, kind: &str) -> Option<PathBuf> {
    valid_id(id).then(|| dir.join(format!("{id}{kind}")))
}

/// The fetched picture of artist `id`, `<config>/artist-info/<id>.jpg`, read only; an id no file
/// may be named after gives a name that is never written ([`kept_file`] refuses it).
pub fn picture_path(dir: &Path, id: &str) -> PathBuf {
    kept_file(dir, id, PICTURE).unwrap_or_else(|| dir.join(PICTURE))
}

/// The record of artist `id`, None without one (or for an id no file may be named after).
pub async fn read(dir: &Path, id: &str) -> Option<ArtistRecord> {
    let bytes = tokio::fs::read(kept_file(dir, id, RECORD)?).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Whether artist `id` has a record.
pub async fn has_record(dir: &Path, id: &str) -> bool {
    match kept_file(dir, id, RECORD) {
        Some(path) => tokio::fs::try_exists(path).await.unwrap_or(false),
        None => false,
    }
}

/// Keeps the record of artist `id`; nothing for an id no file may be named after.
pub async fn write(dir: &Path, id: &str, record: &ArtistRecord) -> std::io::Result<()> {
    let Some(path) = kept_file(dir, id, RECORD) else {
        return Ok(());
    };
    let bytes = serde_json::to_vec(record).map_err(std::io::Error::other)?;
    tokio::task::spawn_blocking(move || write_or_leave_nothing(&path, &bytes))
        .await
        .map_err(std::io::Error::other)?
}

/// Keeps `jpeg` as artist `id`'s fetched picture; nothing for an id no file may be named after.
pub async fn write_picture(dir: &Path, id: &str, jpeg: Vec<u8>) -> std::io::Result<()> {
    let Some(path) = kept_file(dir, id, PICTURE) else {
        return Ok(());
    };
    tokio::task::spawn_blocking(move || write_or_leave_nothing(&path, &jpeg))
        .await
        .map_err(std::io::Error::other)?
}

/// [`write_synced`], with its temporary file removed first (a link left in its place would
/// otherwise be written through) and again when the write fails (a full disk), so a failing
/// folder never fills up with them. The rename replaces a link at `path` rather than following it.
fn write_or_leave_nothing(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let _ = std::fs::remove_file(temp_path(path));
    let written = write_synced(path, bytes);
    if written.is_err() {
        let _ = std::fs::remove_file(temp_path(path));
    }
    written
}

fn temp_path(path: &Path) -> PathBuf {
    let mut temp = path.as_os_str().to_os_string();
    temp.push(TEMP_SUFFIX);
    PathBuf::from(temp)
}

/// The suffix [`write_synced`] writes under before it renames.
const TEMP_SUFFIX: &str = ".tmp";

/// A temporary file older than this was left by a write that never finished.
const TEMP_LEFT_AFTER: Duration = Duration::from_secs(60 * 60);

/// The fetched picture a client was just given: its access time says so, which is what
/// [`trim_pictures`] removes by. The modified time is left alone, since it is the picture's
/// version in every link and ETag. Written at most once a minute per picture.
pub async fn mark_served(dir: &Path, id: &str) {
    let Some(path) = kept_file(dir, id, PICTURE) else {
        return;
    };
    let _ = tokio::task::spawn_blocking(move || mark_served_now(&path, SystemTime::now())).await;
}

/// Writes `now` as the access time of the picture at `path`, when it is a plain file (never
/// through a link) last marked over a minute before.
pub(super) fn mark_served_now(path: &Path, now: SystemTime) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Ok(());
    }
    let last = metadata.accessed().unwrap_or(UNIX_EPOCH);
    if now.duration_since(last).unwrap_or_default() < SERVED_MARK_EVERY {
        return Ok(());
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .set_times(FileTimes::new().set_accessed(now))
}

/// How often one picture's access time is written again while it keeps being served.
const SERVED_MARK_EVERY: Duration = Duration::from_secs(60);

/// One fetched picture as [`trim_pictures`] weighs it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KeptPicture {
    id: String,
    bytes: u64,
    served: SystemTime,
}

fn kept_pictures(dir: &Path) -> Vec<KeptPicture> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let id = name.strip_suffix(PICTURE)?;
            let metadata = entry.metadata().ok().filter(std::fs::Metadata::is_file)?;
            let served = metadata
                .accessed()
                .or_else(|_| metadata.modified())
                .unwrap_or(UNIX_EPOCH);
            valid_id(id).then(|| KeptPicture {
                id: id.to_string(),
                bytes: metadata.len(),
                served,
            })
        })
        .collect()
}

/// The bytes the fetched pictures in `dir` take.
pub async fn picture_bytes(dir: &Path) -> u64 {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || kept_pictures(&dir).iter().map(|p| p.bytes).sum())
        .await
        .unwrap_or(0)
}

/// Removes the fetched pictures served longest ago until those in `dir` take at most `budget`
/// bytes, never artist `keep`'s (the one just fetched). Records stay, so a removed picture is
/// fetched again when someone opens the artist. Returns how many were removed.
pub async fn trim_pictures(dir: &Path, budget: u64, keep: &str) -> usize {
    let dir = dir.to_path_buf();
    let keep = keep.to_string();
    tokio::task::spawn_blocking(move || trim_now(&dir, budget, &keep))
        .await
        .unwrap_or(0)
}

fn trim_now(dir: &Path, budget: u64, keep: &str) -> usize {
    let mut pictures = kept_pictures(dir);
    let mut total: u64 = pictures.iter().map(|p| p.bytes).sum();
    if total <= budget {
        return 0;
    }
    pictures.sort_by(|a, b| a.served.cmp(&b.served).then_with(|| a.id.cmp(&b.id)));
    let mut removed = 0;
    for picture in pictures.iter().filter(|p| p.id != keep) {
        if total <= budget {
            break;
        }
        if let Some(path) = kept_file(dir, &picture.id, PICTURE)
            && std::fs::remove_file(path).is_ok()
        {
            total = total.saturating_sub(picture.bytes);
            removed += 1;
        }
    }
    removed
}

/// The ids `dir` holds a record or a picture of.
pub async fn kept_ids(dir: &Path) -> HashSet<String> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return HashSet::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let id = name.strip_suffix(RECORD).or_else(|| name.strip_suffix(PICTURE))?;
                valid_id(id).then(|| id.to_string())
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Removes the record and picture of every id in `gone`, and temporary files a write left more
/// than an hour ago. Returns how many files were removed.
pub async fn remove_kept(dir: &Path, gone: Vec<String>) -> usize {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut removed = 0;
        for id in &gone {
            for path in [RECORD, PICTURE]
                .iter()
                .filter_map(|kind| kept_file(&dir, id, kind))
            {
                removed += usize::from(std::fs::remove_file(path).is_ok());
            }
        }
        removed + remove_left_temps(&dir, SystemTime::now())
    })
    .await
    .unwrap_or(0)
}

pub(super) fn remove_left_temps(dir: &Path, now: SystemTime) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with(TEMP_SUFFIX))
        })
        .filter(|entry| {
            entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|at| now.duration_since(at).unwrap_or_default() > TEMP_LEFT_AFTER)
        })
        .filter(|entry| std::fs::remove_file(entry.path()).is_ok())
        .count()
}
