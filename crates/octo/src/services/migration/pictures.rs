//! Pictures people uploaded for artists, playlists and internet radio stations. Navidrome keeps
//! them in `artwork/<kind>` beside its database; Octo keeps its own in `artist-images`,
//! `playlist-images` and `station-images` under the id the artist, playlist or station has here.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use super::merge::{note, noted};
use super::user_items::OctoIds;
use crate::services::manage::art::{COVER_MAX_PX, COVER_QUALITY};
use crate::services::manage::artist_images::{current_version, image_path, store, valid_id};
use crate::services::manage::image_in::to_jpeg;
use crate::services::manage::item_pictures::PictureOf;
use crate::services::own_library::card::grouped;

const ARTIST_PICTURE: &str = "artist_picture";

/// The uploaded pictures of one kind: whose each is, and its file.
pub(super) type Files = Vec<(String, PathBuf)>;

/// Every picture people uploaded.
#[derive(Debug, Clone, Default)]
pub(super) struct Uploaded {
    pub artists: Files,
    pub playlists: Files,
    /// With the address of the station's stream, which finds the station in Octo.
    pub stations: Vec<(String, String, PathBuf)>,
    /// Uploaded pictures whose file is not beside the database.
    pub not_there: usize,
}

impl Uploaded {
    /// The file of the picture named `file` in Navidrome's `folder`; None without one, counting a
    /// picture that is not there.
    pub(super) fn file(&mut self, db_path: &Path, folder: &str, file: &str) -> Option<PathBuf> {
        let file = file.trim();
        if file.is_empty() {
            return None;
        }
        let found = beside(db_path, folder, file);
        self.not_there += usize::from(found.is_none());
        found
    }

    /// What to say about the pictures whose file is not there.
    pub(super) fn not_there_sentence(&self) -> Option<String> {
        match self.not_there {
            0 => None,
            1 => Some("1 picture you uploaded isn't beside navidrome.db, so it stays in Navidrome. Give Octo Navidrome's whole data folder and run the move again to bring it.".to_string()),
            many => Some(format!(
                "{} pictures you uploaded aren't beside navidrome.db, so they stay in Navidrome. Give Octo Navidrome's whole data folder and run the move again to bring them.",
                grouped(many as u64)
            )),
        }
    }
}

fn beside(db_path: &Path, folder: &str, file: &str) -> Option<PathBuf> {
    let name = Path::new(file).file_name()?;
    if name != file {
        return None;
    }
    let path = db_path.parent()?.join("artwork").join(folder).join(name);
    path.is_file().then_some(path)
}

/// Brings every uploaded picture, and answers how many files could not be read as one. Blocking.
pub(super) fn carry(
    conn: &Connection,
    data: &Path,
    uploaded: &Uploaded,
    ids: &OctoIds,
) -> rusqlite::Result<usize> {
    let mut unreadable = carry_artists(conn, data, &uploaded.artists, ids)?;
    for (playlist, file) in &uploaded.playlists {
        let octo = conn
            .query_row("SELECT id FROM playlist WHERE id = ?1", [playlist], |row| {
                row.get(0)
            })
            .optional()?;
        unreadable += carry_item(conn, data, PictureOf::Playlist, playlist, octo, file)?;
    }
    for (station, stream, file) in &uploaded.stations {
        let octo = station_in_octo(conn, station, stream)?;
        unreadable += carry_item(conn, data, PictureOf::Station, station, octo, file)?;
    }
    Ok(unreadable)
}

fn noted_as(kind: PictureOf) -> &'static str {
    match kind {
        PictureOf::Playlist => "playlist_picture",
        PictureOf::Station => "station_picture",
    }
}

/// The station this one became in Octo: the one its picture went to, else the one with its stream.
fn station_in_octo(conn: &Connection, station: &str, stream: &str) -> rusqlite::Result<Option<String>> {
    let last = noted(conn, noted_as(PictureOf::Station), "", station)?;
    let last = last.and_then(|last| last.ours.split_once(' ').map(|(id, _)| id.to_string()));
    conn.query_row(
        "SELECT id FROM internet_radio WHERE id = ?1 OR LOWER(stream_url) = LOWER(?2)
         ORDER BY id = ?1 DESC, LOWER(name), id LIMIT 1",
        rusqlite::params![last.unwrap_or_default(), stream],
        |row| row.get(0),
    )
    .optional()
}

/// Gives the playlist or station `octo` the picture `source` had, and answers 1 for a file that
/// could not be read as one. A new picture in Navidrome replaces the one it brought before; a
/// picture from anywhere else stays, and one that is missing comes back.
fn carry_item(
    conn: &Connection,
    data: &Path,
    kind: PictureOf,
    source: &str,
    octo: Option<String>,
    file: &Path,
) -> rusqlite::Result<usize> {
    let Some(octo) = octo else {
        return Ok(0);
    };
    let Ok(bytes) = std::fs::read(file) else {
        return Ok(1);
    };
    let theirs = hex::encode(Sha256::digest(&bytes));
    let last = noted(conn, noted_as(kind), "", source)?;
    let held = std::fs::read(kind.path(data, &octo))
        .ok()
        .map(|held| format!("{octo} {}", hex::encode(Sha256::digest(held))));
    let keeps = match (&held, &last) {
        (Some(_), None) => true,
        (Some(held), Some(last)) => last.theirs == theirs || *held != last.ours,
        (None, _) => false,
    };
    if keeps {
        return Ok(0);
    }
    let saved = valid_id(&octo)
        .then(|| to_jpeg(&bytes, COVER_MAX_PX, COVER_QUALITY).ok())
        .flatten()
        .filter(|picture| kind.store(data, &octo, &picture.jpeg).is_ok());
    let Some(picture) = saved else {
        return Ok(1);
    };
    let ours = format!("{octo} {}", hex::encode(Sha256::digest(&picture.jpeg)));
    note(conn, noted_as(kind), "", source, &theirs, &ours)?;
    Ok(0)
}

/// Gives each artist the picture they had, and answers how many files could not be read as one. A
/// picture set in Octo stays, and one removed in Octo stays away until Navidrome has a new one.
/// Blocking.
fn carry_artists(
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
        1 => Some("1 picture you uploaded couldn't be read, so it stays in Navidrome.".to_string()),
        many => Some(format!(
            "{many} pictures you uploaded couldn't be read, so they stay in Navidrome."
        )),
    }
}
