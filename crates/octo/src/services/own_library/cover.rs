//! Which pictures an album can show, in Navidrome's default order: `cover.*`, `folder.*`,
//! `front.*`, the picture inside its songs, then any other image. The images come from the folders
//! its songs are in and, for an album split over disc folders, from the folder that holds them.

use std::collections::BTreeSet;

use octo_library::LibPath;
use rusqlite::{Connection, OptionalExtension, params};

use super::cover_v;

/// A folder whose images an album can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageFolder {
    pub fk: i64,
    pub rel: LibPath,
    pub images: Vec<String>,
    /// The version of the image the folder shows first.
    pub version: Option<String>,
    parent: Option<i64>,
}

impl ImageFolder {
    /// Whether the folder has an image that comes before the picture inside the songs.
    pub fn has_front(&self) -> bool {
        self.images.iter().any(|name| cover_v::is_front(name))
    }
}

/// An album's images: those that come before the picture inside its songs, and those after it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlbumImages {
    pub before: Vec<LibPath>,
    pub after: Vec<LibPath>,
}

pub fn read_folder(conn: &Connection, fk: i64) -> rusqlite::Result<Option<ImageFolder>> {
    conn.prepare_cached("SELECT rel_path, images, cover_v, parent_fk FROM folder WHERE fk = ?1")?
        .query_row([fk], |row| {
            Ok(ImageFolder {
                fk,
                rel: LibPath::from_bytes(row.get::<_, Vec<u8>>(0)?),
                images: serde_json::from_str(&row.get::<_, String>(1)?).unwrap_or_default(),
                version: row.get(2)?,
                parent: row.get(3)?,
            })
        })
        .optional()
}

/// The folders of album `ak`'s present songs, then the folder that holds them when its images are
/// the album's: every song folder lies right under it, the album has several or its one has no
/// image, and no song of another album is anywhere under it.
pub fn album_folders(conn: &Connection, ak: i64) -> rusqlite::Result<Vec<ImageFolder>> {
    let keys: BTreeSet<i64> = conn
        .prepare_cached(
            "SELECT DISTINCT folder_fk FROM song
             WHERE album_fk = ?1 AND rel_path IS NOT NULL AND folder_fk IS NOT NULL",
        )?
        .query_map([ak], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut folders = Vec::with_capacity(keys.len() + 1);
    for fk in &keys {
        folders.extend(read_folder(conn, *fk)?);
    }
    if let Some(holder) = holding_folder(conn, ak, &keys, &folders)? {
        folders.push(holder);
    }
    Ok(folders)
}

fn holding_folder(
    conn: &Connection,
    ak: i64,
    keys: &BTreeSet<i64>,
    folders: &[ImageFolder],
) -> rusqlite::Result<Option<ImageFolder>> {
    let Some(parent) = folders.first().and_then(|folder| folder.parent) else {
        return Ok(None);
    };
    let one_with_images = folders.len() == 1 && !folders[0].images.is_empty();
    if one_with_images || keys.contains(&parent) || folders.iter().any(|f| f.parent != Some(parent)) {
        return Ok(None);
    }
    let Some(holder) = read_folder(conn, parent)? else {
        return Ok(None);
    };
    if holder.rel.is_root() || holder.images.is_empty() {
        return Ok(None);
    }
    let (from, to) = under(&holder.rel);
    let shared: bool = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM song
                 WHERE lib = (SELECT lib FROM folder WHERE fk = ?1)
                   AND rel_path > ?2 AND rel_path < ?3 AND album_fk IS NOT ?4)",
        )?
        .query_row(params![parent, from, to, ak], |row| row.get(0))?;
    Ok((!shared).then_some(holder))
}

/// The range of the paths under `dir`: past the first, before the second.
pub fn under(dir: &LibPath) -> (Vec<u8>, Vec<u8>) {
    let mut from = dir.as_bytes().to_vec();
    let mut to = from.clone();
    from.push(b'/');
    to.push(b'/' + 1);
    (from, to)
}

/// The images of `folders` in the order they are tried: by kind of name, then name, then the
/// folder nearest the library's root.
pub fn images_of(folders: &[ImageFolder]) -> AlbumImages {
    let mut ranked: Vec<(usize, String, usize, LibPath)> = folders
        .iter()
        .flat_map(|folder| {
            folder.images.iter().map(|name| {
                let (kind, lower) = cover_v::sidecar_rank(name);
                let path = folder.rel.join(&LibPath::from_text(name));
                let depth = path.as_bytes().iter().filter(|byte| **byte == b'/').count();
                (kind, lower, depth, path)
            })
        })
        .collect();
    ranked.sort();
    let fronts = ranked.partition_point(|(kind, ..)| *kind < cover_v::FRONT_KINDS);
    let mut paths: Vec<LibPath> = ranked.into_iter().map(|(.., path)| path).collect();
    let after = paths.split_off(fronts);
    AlbumImages { before: paths, after }
}

/// The albums whose cover can change when what is in the folders `fks`, or right above them,
/// does: a holding folder's images are an album's only while no other album is under it.
pub fn albums_around(conn: &Connection, fks: &BTreeSet<i64>) -> rusqlite::Result<BTreeSet<i64>> {
    let mut holders = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for fk in fks {
        let mut at = read_folder(conn, *fk)?.and_then(|folder| folder.parent);
        while let Some(above) = at.filter(|above| seen.insert(*above)) {
            let Some(folder) = read_folder(conn, above)? else {
                break;
            };
            if !folder.rel.is_root() && !folder.images.is_empty() {
                holders.insert(above);
            }
            at = folder.parent;
        }
    }
    let mut albums = BTreeSet::new();
    for holder in holders {
        albums.extend(albums_in_children(conn, holder)?);
    }
    Ok(albums)
}

/// The albums with a present song in a folder right under `fk`.
pub fn albums_in_children(conn: &Connection, fk: i64) -> rusqlite::Result<Vec<i64>> {
    conn.prepare_cached(
        "SELECT DISTINCT s.album_fk FROM folder f JOIN song s ON s.folder_fk = f.fk
         WHERE f.parent_fk = ?1 AND s.rel_path IS NOT NULL AND s.album_fk IS NOT NULL",
    )?
    .query_map([fk], |row| row.get(0))?
    .collect()
}

/// The first album under `dir` in library `lib`, for a folder that holds folders only.
pub fn first_album_under(conn: &Connection, lib: i64, dir: &LibPath) -> rusqlite::Result<Option<i64>> {
    let (from, to) = if dir.is_root() {
        (Vec::new(), vec![0xff; 8])
    } else {
        under(dir)
    };
    conn.prepare_cached(
        "SELECT album_fk FROM song
         WHERE lib = ?1 AND rel_path > ?2 AND rel_path < ?3 AND outside_root = 0 AND album_fk IS NOT NULL
         ORDER BY rel_path LIMIT 1",
    )?
    .query_row(params![lib, from, to], |row| row.get(0))
    .optional()
}

#[cfg(test)]
#[path = "cover_tests.rs"]
mod tests;
