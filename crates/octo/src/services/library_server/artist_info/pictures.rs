//! Which picture a library artist shows, in Navidrome's default order (`artist.*, album/artist.*,
//! external`) behind the picture the owner uploaded: the upload, an `artist.*` image in the
//! artist's folder, an `artist.*` image beside one of their albums, then the picture Octo fetched.
//! Files in the music folder are only read, never written.

use std::path::{Path, PathBuf};

use octo_library::LibPath;
use octo_store::Store;
use rusqlite::{Connection, OptionalExtension, params};

use super::store::{self, info_dir, picture_path};
use crate::services::library_server::query::{CoverTarget, join_lib_path};
use crate::services::manage::artist_images::{images_dir, valid_id, version_of};

/// The image kinds an `artist.*` file may be.
const IMAGE_KINDS: [&str; 6] = ["jpg", "jpeg", "png", "webp", "gif", "bmp"];

/// Where a picture came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureSource {
    Upload,
    ArtistFolder,
    AlbumFolder,
    Fetched,
}

/// The picture an artist shows: a file and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtistPicture {
    pub dir: PathBuf,
    pub file: String,
    pub source: PictureSource,
}

impl ArtistPicture {
    /// The file as a cover to serve.
    pub fn target(&self) -> CoverTarget {
        CoverTarget {
            audio_path: None,
            folder_dir: Some(self.dir.clone()),
            folder_images: vec![self.file.clone()],
            folder_indexed: true,
            prefer_embedded: false,
        }
    }

    /// The picture's version, which changes whenever the file does.
    pub async fn version(&self) -> Option<String> {
        let metadata = tokio::fs::metadata(self.dir.join(&self.file)).await.ok()?;
        metadata.is_file().then(|| version_of(&metadata))
    }

    /// Notes that a client was given this picture: when fetched pictures outgrow their budget,
    /// the ones served longest ago go first. Other pictures are never removed, so nothing is noted.
    pub async fn mark_served(&self) {
        if self.source == PictureSource::Fetched
            && let Some(id) = self.file.strip_suffix(".jpg")
        {
            store::mark_served(&self.dir, id).await;
        }
    }
}

async fn is_file(path: PathBuf) -> bool {
    tokio::fs::metadata(path).await.is_ok_and(|m| m.is_file())
}

/// The picture artist `id` (a live id) shows, None without one. `config` is Octo's config folder;
/// `library` the library store, None outside Octo's own library.
pub async fn find(config: &Path, library: Option<Store>, id: &str) -> Option<ArtistPicture> {
    if !valid_id(id) {
        return None;
    }
    let uploads = images_dir(config);
    let upload = format!("{id}.jpg");
    if is_file(uploads.join(&upload)).await {
        return Some(ArtistPicture {
            dir: uploads,
            file: upload,
            source: PictureSource::Upload,
        });
    }
    if let Some(found) = in_music_folder(library, id).await {
        return Some(found);
    }
    let fetched = info_dir(config);
    if is_file(picture_path(&fetched, id)).await {
        return Some(ArtistPicture {
            dir: fetched,
            file: format!("{id}.jpg"),
            source: PictureSource::Fetched,
        });
    }
    None
}

/// Whether artist `id` has a picture of its own (uploaded, or beside its music), so nothing needs
/// fetching.
pub async fn has_own(config: &Path, library: Option<Store>, id: &str) -> bool {
    find(config, library, id)
        .await
        .is_some_and(|picture| picture.source != PictureSource::Fetched)
}

/// An `artist.*` picture in the artist's folder or beside one of their albums.
pub async fn in_music_folder(library: Option<Store>, id: &str) -> Option<ArtistPicture> {
    let store = library?;
    let artist = id.to_string();
    let found = store
        .read(move |conn| local_picture(conn, &artist))
        .await
        .ok()
        .flatten()?;
    is_file(found.dir.join(&found.file)).await.then_some(found)
}

/// The library-relative folders of a path, as its components.
fn parts(rel: &[u8]) -> Vec<&[u8]> {
    rel.split(|b| *b == b'/').filter(|p| !p.is_empty()).collect()
}

/// The deepest folder holding every one of `paths`.
pub fn common_dir(paths: &[Vec<u8>]) -> Vec<u8> {
    let Some(first) = paths.first() else {
        return Vec::new();
    };
    let mut common = parts(first);
    for path in &paths[1..] {
        let other = parts(path);
        let same = common
            .iter()
            .zip(other.iter())
            .take_while(|(a, b)| a == b)
            .count();
        common.truncate(same);
    }
    common.join(&b'/')
}

/// The folder above `rel`; empty for a folder at the library's top.
pub fn parent_dir(rel: &[u8]) -> Vec<u8> {
    let mut all = parts(rel);
    all.pop();
    all.join(&b'/')
}

/// The artist folder, Navidrome's way: the folder holding all of an artist's album folders, or,
/// for a single album, the folder above it. `album_roots` holds one folder per album.
pub fn artist_folder(album_roots: &[Vec<u8>]) -> Vec<u8> {
    let mut roots = album_roots.to_vec();
    roots.sort();
    roots.dedup();
    match roots.as_slice() {
        [] => Vec::new(),
        [only] => parent_dir(only),
        several => common_dir(several),
    }
}

/// The `artist.*` image among a folder's image names: `artist.jpg` before `Artist.PNG`, never
/// `artist.1.jpg`.
pub fn artist_image_in(images: &[String]) -> Option<String> {
    let mut found: Vec<&String> = images
        .iter()
        .filter(|name| {
            name.rsplit_once('.').is_some_and(|(base, kind)| {
                base.eq_ignore_ascii_case("artist")
                    && IMAGE_KINDS.iter().any(|k| kind.eq_ignore_ascii_case(k))
            })
        })
        .collect();
    found.sort();
    found.first().map(|name| (*name).clone())
}

/// The `artist.*` picture of artist `artist` in its artist folder, else beside one of its albums.
/// An artist folder at the library's top is never read: it would give every artist there the
/// same picture.
fn local_picture(conn: &Connection, artist: &str) -> rusqlite::Result<Option<ArtistPicture>> {
    let mut albums = conn.prepare(
        "SELECT lib, folder_ids FROM album
         WHERE album_artist_id = ?1 AND missing_since IS NULL
         ORDER BY ak",
    )?;
    let rows: Vec<(i64, String)> = albums
        .query_map([artist], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let Some(lib) = rows.first().map(|(lib, _)| *lib) else {
        return Ok(None);
    };
    let root: Option<Vec<u8>> = conn
        .query_row("SELECT root FROM library WHERE lib = ?1", [lib], |r| r.get(0))
        .optional()?;
    let Some(root) = root else {
        return Ok(None);
    };
    let root = PathBuf::from(LibPath::from_bytes(root).to_os_string());
    let mut folder = conn.prepare(
        "SELECT rel_path, images FROM folder WHERE id = ?1 AND lib = ?2 AND missing_since IS NULL",
    )?;
    let mut album_roots: Vec<Vec<u8>> = Vec::new();
    let mut album_folders: Vec<(Vec<u8>, Vec<String>)> = Vec::new();
    for (_, folder_ids) in rows.iter().filter(|(album_lib, _)| *album_lib == lib) {
        let ids: Vec<String> = serde_json::from_str(folder_ids).unwrap_or_default();
        let mut paths = Vec::new();
        for id in ids {
            let row: Option<(Vec<u8>, String)> = folder
                .query_row(params![id, lib], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            if let Some((rel, images)) = row {
                album_folders.push((rel.clone(), serde_json::from_str(&images).unwrap_or_default()));
                paths.push(rel);
            }
        }
        if !paths.is_empty() {
            album_roots.push(common_dir(&paths));
        }
    }
    let to_path = |rel: &[u8]| join_lib_path(&root, &LibPath::from_bytes(rel.to_vec()));
    let artist_rel = artist_folder(&album_roots);
    if !artist_rel.is_empty() {
        let images: Option<String> = conn
            .query_row(
                "SELECT images FROM folder WHERE lib = ?1 AND rel_path = ?2 AND missing_since IS NULL",
                params![lib, artist_rel],
                |r| r.get(0),
            )
            .optional()?;
        let images: Vec<String> = images
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();
        if let Some(file) = artist_image_in(&images) {
            return Ok(Some(ArtistPicture {
                dir: to_path(&artist_rel),
                file,
                source: PictureSource::ArtistFolder,
            }));
        }
    }
    Ok(album_folders.iter().find_map(|(rel, images)| {
        artist_image_in(images).map(|file| ArtistPicture {
            dir: to_path(rel),
            file,
            source: PictureSource::AlbumFolder,
        })
    }))
}
