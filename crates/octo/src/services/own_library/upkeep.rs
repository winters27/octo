//! What an opened library brings up to date in the background, a batch at a time, while it is
//! already served: the spelling of genres, the search tables a schema version added, then the
//! cover versions of albums scanned under an earlier order of pictures. A start after a stop goes
//! on where it stopped.

use std::cmp::Reverse;
use std::collections::HashMap;

use octo_library::ids;
use octo_store::Store;
use rusqlite::{Connection, OptionalExtension, params};

use super::error::LibraryError;
use super::scanner::{PassError, write_lib};
use super::schema::{SEARCH_FILLED, SEARCH_TABLES};
use super::{cover_v, meta, rows};

/// Rows one write takes: short enough that a scan's writes go in between.
const BATCH: i64 = 2_000;

const COVERS_AT: &str = "cover_order_at";

/// Set while a genre may be spelled another way than most of its songs.
pub(super) const GENRES_UNNAMED: &str = "genres_unnamed";

fn search_at(table: &str) -> String {
    format!("search_fill:{table}")
}

/// The last key of the next batch of `table` past `from`, or none when none is left.
fn batch_end(conn: &Connection, table: &str, key: &str, from: i64) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        &format!(
            "SELECT MAX(k) FROM (SELECT {key} AS k FROM {table} WHERE {key} > ?1 ORDER BY {key} LIMIT ?2)"
        ),
        params![from, BATCH],
        |row| row.get(0),
    )
}

/// Fills the next batch of the search tables; answers whether they are whole.
pub(crate) fn fill_search_step(conn: &Connection) -> Result<bool, LibraryError> {
    if meta::get(conn, SEARCH_FILLED)?.is_some() {
        return Ok(true);
    }
    for table in SEARCH_TABLES {
        let at = search_at(table.content);
        let from = meta::get_i64(conn, &at)?.unwrap_or(0);
        if let Some(to) = batch_end(conn, table.content, table.key, from)? {
            conn.prepare_cached(&table.fill_sql())?
                .execute(params![from, to])?;
            meta::set(conn, &at, &to.to_string())?;
            return Ok(false);
        }
    }
    for table in SEARCH_TABLES {
        conn.execute("DELETE FROM meta WHERE key = ?1", [search_at(table.content)])?;
    }
    meta::set(conn, SEARCH_FILLED, "1")?;
    Ok(true)
}

/// Versions the next batch of albums again when the stored versions follow an earlier order of
/// pictures; answers whether all follow today's.
pub(crate) fn cover_order_step(conn: &Connection) -> Result<bool, LibraryError> {
    if meta::get(conn, cover_v::ORDER_KEY)?.as_deref() == Some(cover_v::ORDER) {
        return Ok(true);
    }
    let from = meta::get_i64(conn, COVERS_AT)?.unwrap_or(0);
    let Some(to) = batch_end(conn, "album", "ak", from)? else {
        conn.execute("DELETE FROM meta WHERE key = ?1", [COVERS_AT])?;
        meta::set(conn, cover_v::ORDER_KEY, cover_v::ORDER)?;
        return Ok(true);
    };
    let albums: Vec<i64> = conn
        .prepare_cached("SELECT ak FROM album WHERE ak > ?1 AND ak <= ?2 AND missing_since IS NULL")?
        .query_map([from, to], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for ak in albums {
        rows::set_album_cover(conn, ak)?;
    }
    meta::set(conn, COVERS_AT, &to.to_string())?;
    Ok(false)
}

/// Genres whose row is spelled another way than most of their songs spell it, with that spelling.
fn misnamed_genres(conn: &Connection) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut spellings: HashMap<String, Vec<(i64, String)>> = HashMap::new();
    let mut counted = conn.prepare(
        "SELECT j.value, COUNT(*) FROM song s, json_each(s.tags, '$.genre') j
         WHERE s.missing_since IS NULL AND s.outside_root = 0 AND j.type = 'text'
         GROUP BY j.value",
    )?;
    let mut rows = counted.query([])?;
    while let Some(row) = rows.next()? {
        let spelling: String = row.get(0)?;
        spellings
            .entry(ids::tag_id("genre", &spelling))
            .or_default()
            .push((row.get(1)?, spelling));
    }
    let mut named = conn.prepare("SELECT gk, id, name FROM genre")?;
    let genres = named
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(genres
        .into_iter()
        .filter_map(|(gk, id, name)| {
            let (_, most) = spellings
                .remove(&id)?
                .into_iter()
                .max_by_key(|(songs, spelling)| (*songs, *spelling == name, Reverse(spelling.clone())))?;
            (most != name).then_some((gk, most))
        })
        .collect())
}

/// Names each genre the way most of its songs spell it. A song keeps the spelling of its file.
pub(crate) async fn name_genres(store: &Store) -> Result<bool, PassError> {
    let misnamed = store.read(misnamed_genres).await.map_err(PassError::Store)?;
    let changed = !misnamed.is_empty();
    write_lib(store, false, move |conn| {
        for (gk, name) in &misnamed {
            conn.execute("UPDATE genre SET name = ?2 WHERE gk = ?1", params![gk, name])?;
        }
        conn.execute("DELETE FROM meta WHERE key = ?1", [GENRES_UNNAMED])?;
        Ok(())
    })
    .await?;
    Ok(changed)
}

/// [`name_genres`] when a song came in with a spelling its genre is not shown with.
pub(crate) async fn name_genres_if_asked(store: &Store) -> Result<bool, PassError> {
    let asked = store
        .read(|conn| meta::get(conn, GENRES_UNNAMED))
        .await
        .map_err(PassError::Store)?;
    match asked {
        Some(_) => name_genres(store).await,
        None => Ok(false),
    }
}

/// Runs them all to their end; `committed` is told after each write.
pub async fn run(store: &Store, committed: &(dyn Fn() + Send + Sync)) -> Result<(), PassError> {
    if name_genres(store).await? {
        committed();
    }
    let steps: [fn(&Connection) -> Result<bool, LibraryError>; 2] = [fill_search_step, cover_order_step];
    for step in steps {
        while !write_lib(store, false, step).await? {
            committed();
            tokio::task::yield_now().await;
        }
    }
    Ok(())
}

/// Whether the search tables hold every row.
pub(crate) fn search_is_filled(conn: &Connection) -> rusqlite::Result<bool> {
    Ok(conn
        .prepare_cached("SELECT 1 FROM meta WHERE key = ?1")?
        .query_row([SEARCH_FILLED], |_| Ok(()))
        .optional()?
        .is_some())
}

#[cfg(test)]
#[path = "upkeep_tests.rs"]
mod tests;
