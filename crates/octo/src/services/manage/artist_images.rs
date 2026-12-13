//! Artist pictures Octo keeps itself, `<data>/artist-images/<artist id>.jpg`, and the signed
//! links clients load them by. A link carries no sign-in and does not expire: its signature is
//! an HMAC-SHA256 over `artist|id|v|size` under a key derived from `accounts.key`, and `v`
//! changes whenever the picture does.

use std::collections::HashSet;
use std::fs::Metadata;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use octo_core::family::codes::constant_time_eq;
use sha2::{Digest, Sha256};

use crate::services::family::web_session::hmac_sha256;

/// The label the link key is derived under.
pub const IMAGE_URL_LABEL: &str = "octo-image-url-v1";
/// The folder under the data folder.
pub const IMAGES_DIR: &str = "artist-images";
/// The largest side `getArtistImage` serves.
pub const MAX_SIZE: u32 = 3000;
/// The links `getArtistInfo` answers, by key, with their size.
pub const LINK_SIZES: [(&str, u32); 3] = [
    ("smallImageUrl", 150),
    ("mediumImageUrl", 300),
    ("largeImageUrl", 600),
];

/// An artist id Octo stores a picture under: 1 to 64 of `[A-Za-z0-9_-]`.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// `<data>/artist-images`.
pub fn images_dir(data: &Path) -> PathBuf {
    crate::services::config_folder::at(data, IMAGES_DIR)
}

/// `<data>/artist-images/<id>.jpg`.
pub fn image_path(data: &Path, id: &str) -> PathBuf {
    images_dir(data).join(format!("{id}.jpg"))
}

/// The picture's version from its size and time: 16 lower-case hex digits.
pub fn version_of(metadata: &Metadata) -> String {
    let nanos = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_nanos());
    let mut hasher = Sha256::new();
    hasher.update(metadata.len().to_be_bytes());
    hasher.update(nanos.to_be_bytes());
    hex::encode(&hasher.finalize()[..8])
}

/// The version of artist `id`'s picture; None without one. Blocking.
pub fn current_version(data: &Path, id: &str) -> Option<String> {
    std::fs::metadata(image_path(data, id))
        .ok()
        .filter(Metadata::is_file)
        .map(|metadata| version_of(&metadata))
}

fn signed_text(id: &str, v: &str, size: u32) -> String {
    format!("artist|{id}|{v}|{size}")
}

/// The link signature: lower-case hex.
pub fn signature(key: &[u8; 32], id: &str, v: &str, size: u32) -> String {
    hex::encode(hmac_sha256(key, signed_text(id, v, size).as_bytes()))
}

/// Whether `sig` signs `artist|id|v|size` under `key`, compared in constant time.
pub fn check(key: &[u8; 32], id: &str, v: &str, size: u32, sig: &str) -> bool {
    let Ok(given) = hex::decode(sig.trim()) else {
        return false;
    };
    constant_time_eq(&given, &hmac_sha256(key, signed_text(id, v, size).as_bytes()))
}

/// The `getArtistImage` link for artist `id` (a [`valid_id`]) at version `v`, `size` px.
pub fn signed_url(key: &[u8; 32], id: &str, v: &str, size: u32) -> String {
    format!(
        "/rest/getArtistImage?id={id}&v={v}&size={size}&sig={}",
        signature(key, id, v, size)
    )
}

/// A requested size: 0 (the whole picture) stays 0, anything else at most [`MAX_SIZE`].
pub fn clamp_size(size: u32) -> u32 {
    size.min(MAX_SIZE)
}

/// Writes `bytes` to `path` through a synced temp file and a rename. Blocking.
pub fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut temp = path.as_os_str().to_os_string();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    let mut file = std::fs::File::create(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temp, path)?;
    if let Some(parent) = path.parent()
        && let Ok(dir) = std::fs::File::open(parent)
    {
        // A directory sync is not possible everywhere; the rename above is the commit.
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Stores `jpeg` as artist `id`'s picture. Blocking.
pub fn store(data: &Path, id: &str, jpeg: &[u8]) -> io::Result<()> {
    write_synced(&image_path(data, id), jpeg)
}

/// Moves the picture kept under artist id `from` to `to`, unless `to` has one. Blocking.
pub fn move_to(data: &Path, from: &str, to: &str) -> io::Result<()> {
    if from == to || !valid_id(from) || !valid_id(to) {
        return Ok(());
    }
    let (source, target) = (image_path(data, from), image_path(data, to));
    if !source.is_file() || target.exists() {
        return Ok(());
    }
    std::fs::rename(source, target)
}

/// What a merge run did with its artists' pictures, kept beside a copy of each source picture in
/// `<data>/edit-runs/<run>/merge-picture/` so Undo can put every picture back.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MergePicture {
    pub into: String,
    /// The source whose picture moved to `into`, and that picture's version.
    pub moved: Option<(String, String)>,
    /// Sources whose picture stayed under their own id (`into` had one, or another source moved).
    pub kept: Vec<String>,
}

/// The file the record is kept in.
const MERGE_RECORD: &str = "record.json";

/// `<data>/edit-runs/<run>/merge-picture`. The saved-cover prune reads only `covers` folders, so
/// this folder stays as long as the run does.
pub fn merge_dir(data: &Path, run: &str) -> PathBuf {
    crate::services::config_folder::at(data, "edit-runs")
        .join(run)
        .join("merge-picture")
}

/// Gives `into` the picture of the first of `from` that has one, when `into` has none. Before
/// anything moves, every source picture is copied to [`merge_dir`] and the record is written
/// there, so a stop between the two leaves enough to put back. Answers the record. Blocking.
pub fn merge_pictures(data: &Path, run: &str, from: &[String], into: &str) -> io::Result<MergePicture> {
    let mut record = MergePicture {
        into: into.to_string(),
        ..MergePicture::default()
    };
    if !valid_id(into) {
        return Ok(record);
    }
    let dir = merge_dir(data, run);
    let mut into_free = !image_path(data, into).is_file();
    for id in from.iter().filter(|id| valid_id(id)) {
        let source = image_path(data, id);
        let Ok(metadata) = std::fs::metadata(&source) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        write_synced(&dir.join(format!("{id}.jpg")), &std::fs::read(&source)?)?;
        if into_free {
            record.moved = Some((id.clone(), version_of(&metadata)));
            into_free = false;
        } else {
            record.kept.push(id.clone());
        }
    }
    if record.moved.is_none() && record.kept.is_empty() {
        return Ok(record);
    }
    let text = serde_json::to_vec(&record).map_err(io::Error::other)?;
    write_synced(&dir.join(MERGE_RECORD), &text)?;
    if let Some((id, _)) = &record.moved {
        std::fs::rename(image_path(data, id), image_path(data, into))?;
    }
    Ok(record)
}

/// Undo of merge run `run`: the moved picture goes back to its source while `into` still holds
/// that same picture (an upload since stays on `into`, and the source gets its saved copy), and
/// every source missing its picture gets its saved copy. Answers whether the run had a record.
/// Blocking.
pub fn put_back_merge(data: &Path, run: &str) -> io::Result<bool> {
    let dir = merge_dir(data, run);
    let bytes = match std::fs::read(dir.join(MERGE_RECORD)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let record: MergePicture = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    let saved = |id: &str| -> io::Result<()> {
        let source = image_path(data, id);
        if source.is_file() {
            return Ok(());
        }
        write_synced(&source, &std::fs::read(dir.join(format!("{id}.jpg")))?)
    };
    if let Some((id, version)) = &record.moved {
        let still_moved = current_version(data, &record.into).as_deref() == Some(version.as_str());
        if still_moved && !image_path(data, id).is_file() {
            std::fs::rename(image_path(data, &record.into), image_path(data, id))?;
        } else {
            saved(id)?;
        }
    }
    for id in &record.kept {
        saved(id)?;
    }
    Ok(true)
}

/// Minimum age before an empty unpurged `<data>/edit-runs/<run>/` directory is removed, avoiding
/// a race with a newly created run's first backup write.
const EMPTY_RUN_DIR_GRACE: Duration = Duration::from_secs(3_600);

/// Removes `merge-picture/` and `covers/` backups for purged runs, prunes any remaining
/// `merge-picture/` folders older than `keep_days`, and removes now-empty `<data>/edit-runs/<run>/`
/// directories for runs not in `open_runs`. Blocking.
pub fn prune_merge_pictures(
    data: &Path,
    purged_runs: &[String],
    open_runs: &HashSet<String>,
    now: SystemTime,
    keep_days: u64,
) {
    let edit_runs_root = crate::services::config_folder::at(data, "edit-runs");
    for run in purged_runs {
        if open_runs.contains(run) {
            continue;
        }
        let run_dir = edit_runs_root.join(run);
        let _ = std::fs::remove_dir_all(run_dir.join("merge-picture"));
        let _ = std::fs::remove_dir_all(run_dir.join("covers"));
        let _ = std::fs::remove_dir(&run_dir);
    }

    let Ok(entries) = std::fs::read_dir(&edit_runs_root) else {
        return;
    };
    let keep = Duration::from_secs(keep_days.saturating_mul(86_400));
    for entry in entries.flatten() {
        let run_dir = entry.path();
        if !run_dir.is_dir() {
            continue;
        }
        let run_name = entry.file_name().to_string_lossy().into_owned();
        if open_runs.contains(&run_name) {
            continue;
        }
        let merge_path = run_dir.join("merge-picture");
        let expired = std::fs::metadata(&merge_path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > keep);
        let dir_old = std::fs::metadata(&run_dir)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > EMPTY_RUN_DIR_GRACE);
        if expired {
            let _ = std::fs::remove_dir_all(&merge_path);
        }
        if expired || dir_old {
            let _ = std::fs::remove_dir(&run_dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_merge_pictures_keeps_fresh_empty_run_dirs_and_removes_aged_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fresh_dir = dir.path().join("edit-runs/fresh-run");
        std::fs::create_dir_all(&fresh_dir).expect("fresh dir");

        let now = SystemTime::now();
        prune_merge_pictures(dir.path(), &[], &HashSet::new(), now, 90);
        assert!(
            fresh_dir.is_dir(),
            "fresh empty run dir inside grace window must remain untouched"
        );

        let after_grace = now + EMPTY_RUN_DIR_GRACE + Duration::from_secs(60);
        prune_merge_pictures(dir.path(), &[], &HashSet::new(), after_grace, 90);
        assert!(
            !fresh_dir.exists(),
            "empty run dir older than grace window must be removed"
        );
    }
}
