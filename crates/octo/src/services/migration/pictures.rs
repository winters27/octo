//! Pictures people uploaded for artists. Navidrome keeps them in `artwork/artist` beside its
//! database; Octo keeps its own in `artist-images` under the artist's id.

use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sha2::{Digest, Sha256};

use super::merge::{note, noted};
use super::user_items::OctoIds;
use crate::services::manage::art::{COVER_MAX_PX, COVER_QUALITY};
use crate::services::manage::artist_images::{current_version, image_path, store, valid_id};
use crate::services::manage::image_in::to_jpeg;

const ARTIST_PICTURE: &str = "artist_picture";

/// The uploaded picture `file` beside the database, when it is there.
pub(super) fn artist_picture(db_path: &Path, file: &str) -> Option<PathBuf> {
    let name = Path::new(file).file_name()?;
    if name != file {
        return None;
    }
    let path = db_path.parent()?.join("artwork").join("artist").join(name);
    path.is_file().then_some(path)
}

/// Gives each artist the picture they had, and answers how many files could not be read as one. A
/// picture set in Octo stays, and one removed in Octo stays away until Navidrome has a new one.
/// Blocking.
pub(super) fn carry(
    conn: &Connection,
    data: &Path,
    pictures: &[(String, PathBuf)],
    ids: &OctoIds,
) -> rusqlite::Result<usize> {
    let mut unreadable = 0;
    for (artist, file) in pictures {
        let Ok(bytes) = std::fs::read(file) else {
            unreadable += 1;
            continue;
        };
        let theirs = hex::encode(Sha256::digest(&bytes));
        let last = noted(conn, ARTIST_PICTURE, "", artist)?;
        if last.as_ref().is_some_and(|last| last.theirs == theirs) {
            continue;
        }
        let octo = ids.of("artist", artist);
        if !valid_id(&octo) {
            unreadable += 1;
            continue;
        }
        let held = current_version(data, &octo);
        let octos_own = held.is_some() && held != last.map(|last| last.ours);
        let ours = if octos_own {
            String::new()
        } else {
            let saved = to_jpeg(&bytes, COVER_MAX_PX, COVER_QUALITY)
                .ok()
                .and_then(|picture| store(data, &octo, &picture.jpeg).ok());
            if saved.is_none() {
                unreadable += 1;
                continue;
            }
            current_version(data, &octo).unwrap_or_default()
        };
        note(conn, ARTIST_PICTURE, "", artist, &theirs, &ours)?;
    }
    Ok(unreadable)
}

/// Moves a picture kept under the old server's id to the artist's id in Octo, once it is known.
/// Blocking.
pub(super) fn settle(data: &Path, artists: &[(String, String)]) -> std::io::Result<()> {
    for (old, octo) in artists {
        if old == octo || !valid_id(old) || !valid_id(octo) {
            continue;
        }
        let (from, to) = (image_path(data, old), image_path(data, octo));
        if from.is_file() && !to.exists() {
            std::fs::rename(from, to)?;
        }
    }
    Ok(())
}

/// What to say about pictures that could not be read.
pub(super) fn unreadable_sentence(unreadable: usize) -> Option<String> {
    match unreadable {
        0 => None,
        1 => Some("1 artist picture you uploaded couldn't be read, so it stays in Navidrome.".to_string()),
        many => Some(format!(
            "{many} artist pictures you uploaded couldn't be read, so they stay in Navidrome."
        )),
    }
}
