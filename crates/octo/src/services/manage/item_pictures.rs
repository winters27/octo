//! Pictures of playlists and internet radio stations, `<data>/playlist-images/<id>.jpg` and
//! `<data>/station-images/<id>.jpg`. They go with the playlist or station when it is deleted, and
//! apps find them by the cover ids Navidrome uses: `pl-<id>_<version>` and `ra-<id>_<version>`.

use std::io;
use std::path::{Path, PathBuf};

use super::artist_images::{valid_id, version_of, write_synced};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PictureOf {
    Playlist,
    Station,
}

/// A kept picture: its version changes whenever the picture does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub version: String,
    pub width: u32,
    pub height: u32,
}

impl PictureOf {
    pub const ALL: [PictureOf; 2] = [PictureOf::Playlist, PictureOf::Station];

    /// The folder under the data folder.
    pub fn dir(self) -> &'static str {
        match self {
            PictureOf::Playlist => "playlist-images",
            PictureOf::Station => "station-images",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            PictureOf::Playlist => "pl-",
            PictureOf::Station => "ra-",
        }
    }

    pub fn path(self, data: &Path, id: &str) -> PathBuf {
        crate::services::config_folder::at(data, self.dir()).join(format!("{id}.jpg"))
    }

    /// The cover id apps load the picture by.
    pub fn cover_id(self, id: &str, version: &str) -> String {
        format!("{}{id}_{version}", self.prefix())
    }

    /// The version of `id`'s picture; None without one. Blocking.
    pub fn version(self, data: &Path, id: &str) -> Option<String> {
        if !valid_id(id) {
            return None;
        }
        std::fs::metadata(self.path(data, id))
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map(|metadata| version_of(&metadata))
    }

    /// `id`'s picture with its size; None without one. Blocking.
    pub fn shown(self, data: &Path, id: &str) -> Option<Shown> {
        let version = self.version(data, id)?;
        let (width, height) = image::image_dimensions(self.path(data, id)).ok()?;
        Some(Shown {
            version,
            width,
            height,
        })
    }

    /// Blocking.
    pub fn store(self, data: &Path, id: &str, jpeg: &[u8]) -> io::Result<()> {
        write_synced(&self.path(data, id), jpeg)
    }

    /// Blocking.
    pub fn remove(self, data: &Path, id: &str) -> io::Result<()> {
        if !valid_id(id) {
            return Ok(());
        }
        match std::fs::remove_file(self.path(data, id)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// The ids a cover id can stand for: with or without the kind, with or without a version.
    fn named_by(self, cover_id: &str) -> Vec<&str> {
        let mut ids = Vec::new();
        for text in [Some(cover_id), cover_id.strip_prefix(self.prefix())]
            .into_iter()
            .flatten()
        {
            ids.push(text);
            ids.extend(text.rsplit_once('_').map(|(id, _)| id));
        }
        ids
    }
}

/// The playlist or station whose picture cover id `cover_id` names. Blocking.
pub fn find(data: &Path, cover_id: &str) -> Option<(PictureOf, String)> {
    PictureOf::ALL.into_iter().find_map(|kind| {
        kind.named_by(cover_id)
            .into_iter()
            .find(|id| kind.version(data, id).is_some())
            .map(|id| (kind, id.to_string()))
    })
}

/// Whether cover id `cover_id` is a playlist's or station's, or names one with a picture. Such a
/// picture is only for whoever may see the playlist, so it never comes from a shared cache.
pub async fn is_for_some_only(data: PathBuf, cover_id: String) -> bool {
    if PictureOf::ALL
        .iter()
        .any(|kind| cover_id.starts_with(kind.prefix()))
    {
        return true;
    }
    if ["mf-", "al-", "ar-", "dc-"]
        .iter()
        .any(|kind| cover_id.starts_with(kind))
    {
        return false;
    }
    tokio::task::spawn_blocking(move || find(&data, &cover_id).is_some())
        .await
        .unwrap_or(true)
}
