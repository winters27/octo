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
                let songs: Vec<i64> = placed
                    .iter()
                    .filter(|(dates, _)| dates.item_type == ItemType::Song)
                    .map(|(_, key)| *key)
                    .collect();
                date_around(tx, &songs, &mut changed)?;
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

/// A moved date replaces the one Octo gave the song when it first saw it or took from its file,
/// older or not. Between two moved dates the older wins, so two old copies of one song, or a
/// later run, never make it look newer. Dates taken from a Navidrome that is still running stay.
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
    let written = conn
        .prepare_cached(
            "UPDATE song SET
                 created_utc = CASE created_source WHEN 'imported' THEN min(created_utc, ?2) ELSE ?2 END,
                 birth_utc = CASE created_source WHEN 'imported' THEN min(birth_utc, coalesce(?3, birth_utc))
                                                 ELSE coalesce(?3, birth_utc) END,
                 created_source = 'imported'
             WHERE sk = ?1 AND created_source != 'adopted'
               AND (created_source != 'imported' OR created_utc > ?2 OR birth_utc > ?3)",
        )?
        .execute(params![song.key, added, dates.birth_ms])?;
    *changed |= written > 0;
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
            "UPDATE album SET
                 created_utc = CASE created_source WHEN 'imported' THEN min(created_utc, ?2) ELSE ?2 END,
                 created_source = 'imported'
             WHERE ak = ?1 AND created_source != 'adopted'
               AND (created_source != 'imported' OR created_utc > ?2)",
        )?
        .execute(params![album.key, added])?;
    *changed |= written > 0;
    Ok(Some(album.key))
}

/// An album that brought no date of its own counts as added with its oldest moved song, and an
/// artist with their oldest song.
fn date_around(conn: &Connection, songs: &[i64], changed: &mut bool) -> rusqlite::Result<()> {
    let (mut albums, mut artists) = (HashSet::new(), HashSet::new());
    let mut album_of =
        conn.prepare_cached("SELECT album_fk FROM song WHERE sk = ?1 AND album_fk IS NOT NULL")?;
    let mut artists_of = conn.prepare_cached("SELECT rk FROM song_artist WHERE sk = ?1")?;
    for song in songs {
        for album in album_of.query_map([song], |row| row.get::<_, i64>(0))? {
            albums.insert(album?);
        }
        for artist in artists_of.query_map([song], |row| row.get::<_, i64>(0))? {
            artists.insert(artist?);
        }
    }
    let mut date_album = conn.prepare_cached(
        "UPDATE album SET created_utc = oldest.added,
             birth_utc = CASE WHEN album.birth_utc IS NULL THEN NULL ELSE oldest.birth END
         FROM (SELECT min(created_utc) AS added, min(birth_utc) AS birth FROM song
               WHERE album_fk = ?1 AND created_source IN ('imported', 'adopted')) AS oldest
         WHERE album.ak = ?1 AND album.created_source NOT IN ('imported', 'adopted')
           AND oldest.added IS NOT NULL
           AND (album.created_utc != oldest.added OR album.birth_utc != oldest.birth)",
    )?;
    for album in albums {
        *changed |= date_album.execute([album])? > 0;
    }
    let mut date_artist = conn.prepare_cached(
        "UPDATE artist SET created_utc = oldest.added
         FROM (SELECT min(song.created_utc) AS added FROM song_artist JOIN song USING (sk)
               WHERE song_artist.rk = ?1) AS oldest
         WHERE artist.rk = ?1 AND artist.created_utc != oldest.added",
    )?;
    for artist in artists {
        *changed |= date_artist.execute([artist])? > 0;
    }
    Ok(())
}

#[cfg(test)]
#[path = "added_dates_tests.rs"]
mod tests;
