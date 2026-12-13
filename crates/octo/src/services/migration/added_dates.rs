//! Carries the dates a move's old server added each song and album on, so "Recently added" keeps
//! its order. The dates wait on the aliases in `userdata.db` until an alias finds its Octo item.

use std::collections::HashSet;

use rusqlite::{Connection, params};

use super::reader::{MigrationError, NavidromeSnapshot};
use crate::services::own_library::id_authority::{self, IdKind};
use crate::services::own_library::service::OwnLibraryService;
use crate::services::own_library::state::Mounted;
use crate::services::user_data::{ItemType, StagedSourceDates, UserDataService};

const BATCH: usize = 2_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct DatedItems {
    pub songs: usize,
    pub albums: usize,
}

/// Every date Navidrome holds, by the Navidrome id it belongs to. An item Navidrome marks missing
/// brings none, since a newer copy of it may be the one in the library; when all are missing its
/// music folder was away, and all of them bring theirs.
pub(super) fn navidrome_dates(snap: &NavidromeSnapshot) -> Vec<StagedSourceDates> {
    let any_song_present = snap.songs.iter().any(|song| !song.missing);
    let any_album_present = snap.albums.iter().any(|album| !album.missing);
    let songs = snap
        .songs
        .iter()
        .filter(|song| !(song.missing && any_song_present))
        .map(|song| (ItemType::Song, &song.id, song.added_ms, song.birth_ms));
    let albums = snap
        .albums
        .iter()
        .filter(|album| !(album.missing && any_album_present))
        .map(|album| (ItemType::Album, &album.id, album.added_ms, None));
    songs
        .chain(albums)
        .filter(|(_, id, added, birth)| !id.is_empty() && (added.is_some() || birth.is_some()))
        .map(|(item_type, id, added_ms, birth_ms)| StagedSourceDates {
            source_kind: "navidrome".to_string(),
            item_type,
            source_id: id.clone(),
            added_ms,
            birth_ms,
        })
        .collect()
}

/// Puts every staged date whose alias is bound on its Octo item, the library first and the
/// staged date cleared after, so a stop between the two only repeats. A date whose item is gone
/// stays staged.
pub(super) async fn apply_source_dates(
    own_library: &OwnLibraryService,
    user_data: &UserDataService,
) -> Result<DatedItems, MigrationError> {
    let Some(store) = own_library.live_store() else {
        return Ok(DatedItems::default());
    };
    if own_library.state().get().mounted == Mounted::Unproven {
        return Ok(DatedItems::default());
    }
    let mut waiting = user_data
        .list_bound_source_dates()
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not read the dates music was added: {e}")))?;
    waiting.sort_by_key(|(dates, _)| dates.item_type != ItemType::Album);

    let mut songs: HashSet<i64> = HashSet::new();
    let mut albums: HashSet<i64> = HashSet::new();
    for batch in waiting.chunks(BATCH) {
        let items = batch.to_vec();
        let (placed, changed) = store
            .write(move |tx| {
                let mut placed: Vec<(StagedSourceDates, i64)> = Vec::with_capacity(items.len());
                let mut changed = false;
                for (dates, bound_id) in items {
                    let key = match dates.item_type {
                        ItemType::Song => date_song(tx, &bound_id, &dates, &mut changed)?,
                        ItemType::Album => date_album(tx, &bound_id, &dates, &mut changed)?,
                        ItemType::Artist => None,
                    };
                    if let Some(key) = key {
                        placed.push((dates, key));
                    }
                }
                Ok((placed, changed))
            })
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not keep the dates music was added: {e}")))?;
        if changed {
            own_library.committed();
        }
        let mut done = Vec::with_capacity(placed.len());
        for (dates, key) in placed {
            match dates.item_type {
                ItemType::Album => albums.insert(key),
                ItemType::Song | ItemType::Artist => songs.insert(key),
            };
            done.push(dates);
        }
        user_data
            .clear_source_dates(&done)
            .await
            .map_err(|e| MigrationError::Failed(format!("Could not clear the dates kept: {e}")))?;
    }
    Ok(DatedItems {
        songs: songs.len(),
        albums: albums.len(),
    })
}

/// The oldest date known wins, so two old copies of one song, or a later run, never make it look
/// newer. Dates taken from a Navidrome that is still running are kept. The song's album and
/// artists count as added no later than the song, unless the album brought a date of its own.
fn date_song(
    conn: &Connection,
    id: &str,
    dates: &StagedSourceDates,
    changed: &mut bool,
) -> rusqlite::Result<Option<i64>> {
    let Some(song) = id_authority::resolve(conn, IdKind::Song, id)? else {
        return Ok(None);
    };
    let added = dates.added_ms.or(dates.birth_ms);
    let birth = dates.birth_ms.or(dates.added_ms);
    let written = conn
        .prepare_cached(
            "UPDATE song SET created_utc = min(created_utc, ?2), birth_utc = min(birth_utc, ?3),
                 created_source = 'imported'
             WHERE sk = ?1 AND created_source != 'adopted' AND (created_utc > ?2 OR birth_utc > ?3)",
        )?
        .execute(params![song.key, added, birth])?;
    let on_album = conn
        .prepare_cached(
            "UPDATE album SET created_utc = min(album.created_utc, s.created_utc),
                 birth_utc = min(album.birth_utc, s.birth_utc)
             FROM (SELECT album_fk, created_utc, birth_utc FROM song WHERE sk = ?1) AS s
             WHERE album.ak = s.album_fk AND album.created_source NOT IN ('imported', 'adopted')
               AND (album.created_utc > s.created_utc OR album.birth_utc > s.birth_utc)",
        )?
        .execute([song.key])?;
    let on_artists = conn
        .prepare_cached(
            "UPDATE artist SET created_utc = s.created_utc
             FROM (SELECT created_utc FROM song WHERE sk = ?1) AS s
             WHERE artist.rk IN (SELECT rk FROM song_artist WHERE sk = ?1)
               AND artist.created_utc > s.created_utc",
        )?
        .execute([song.key])?;
    *changed |= written + on_album + on_artists > 0;
    Ok(Some(song.key))
}

fn date_album(
    conn: &Connection,
    id: &str,
    dates: &StagedSourceDates,
    changed: &mut bool,
) -> rusqlite::Result<Option<i64>> {
    let Some(album) = id_authority::resolve(conn, IdKind::Album, id)? else {
        return Ok(None);
    };
    let added = dates.added_ms.or(dates.birth_ms);
    let written = conn
        .prepare_cached(
            "UPDATE album SET created_utc = min(created_utc, ?2), created_source = 'imported'
             WHERE ak = ?1 AND created_source != 'adopted'
               AND (created_utc > ?2 OR created_source != 'imported')",
        )?
        .execute(params![album.key, added])?;
    *changed |= written > 0;
    Ok(Some(album.key))
}

#[cfg(test)]
#[path = "added_dates_tests.rs"]
mod tests;
