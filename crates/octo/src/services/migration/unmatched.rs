//! The songs, albums and artists a Navidrome move brought that found no match in Octo's library,
//! for the Move to Octo page. One counts only after Octo scanned the library it belongs to and
//! looked for it there.

use rusqlite::{Connection, params};
use serde::Serialize;

use super::binder::is_reconcile_ready;
use super::reader::MigrationError;
use crate::services::own_library::service::OwnLibraryService;
use crate::services::user_data::UserDataService;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnmatchedSong {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Where Navidrome had the file, inside its library.
    pub path: String,
    /// Someone starred, rated or played it, or has it in a playlist.
    pub wanted: bool,
    /// Navidrome had lost the file itself.
    pub missing_there: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Unmatched {
    /// Octo still has to look for some of them.
    pub looking: bool,
    /// The ones somebody starred, rated, played or has in a playlist come first.
    pub songs: Vec<UnmatchedSong>,
    pub albums: usize,
    pub artists: usize,
}

pub async fn unmatched(user_data: &UserDataService) -> Result<Unmatched, MigrationError> {
    let Some(store) = user_data.live_store() else {
        return Ok(Unmatched::default());
    };
    store
        .read(|conn| Ok(read(conn)?))
        .await
        .map_err(|error| failed(&error))
}

/// The `moved_state` kind that says, for each library, when Octo last looked for its music.
pub(super) const TRIED: &str = "tried";

fn failed(error: &dyn std::fmt::Display) -> MigrationError {
    MigrationError::Failed(format!("Could not read what found no match: {error}"))
}

/// The libraries music still waits for that a look now can settle: each one Octo has scanned, and
/// each one Octo does not have.
pub(super) async fn scanned_libraries(
    own_library: &OwnLibraryService,
    user_data: &UserDataService,
) -> Result<Vec<i64>, MigrationError> {
    let (Some(library), Some(kept)) = (own_library.live_store(), user_data.live_store()) else {
        return Ok(Vec::new());
    };
    if !is_reconcile_ready(&own_library.state().get()) {
        return Ok(Vec::new());
    }
    let waiting: Vec<i64> = kept
        .read(|conn| {
            Ok(conn
                .prepare(
                    "SELECT DISTINCT p.library_id FROM pending_source_alias p
                     LEFT JOIN moved_state t ON t.source_kind = p.source_kind AND t.kind = ?1
                         AND t.owner = '' AND t.source_id = CAST(p.library_id AS TEXT)
                     WHERE p.source_kind = 'navidrome' AND p.bound_id IS NULL
                       AND (t.ours IS NULL OR t.ours < p.created_utc)",
                )?
                .query_map([TRIED], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
        .await
        .map_err(|error| failed(&error))?;
    if waiting.is_empty() {
        return Ok(waiting);
    }
    library
        .read(move |conn| {
            let mut settled = conn.prepare(
                "SELECT NOT EXISTS (SELECT 1 FROM library WHERE lib = ?1)
                     OR (EXISTS (SELECT 1 FROM folder WHERE lib = ?1)
                         AND NOT EXISTS (SELECT 1 FROM pass_open WHERE lib = ?1))",
            )?;
            let mut libraries = Vec::new();
            for lib in waiting {
                if settled.query_row([lib], |row| row.get(0))? {
                    libraries.push(lib);
                }
            }
            Ok(libraries)
        })
        .await
        .map_err(|error| failed(&error))
}

/// Notes that Octo looked for the music of these libraries.
pub(super) async fn note_tried(
    user_data: &UserDataService,
    libraries: Vec<i64>,
) -> Result<(), MigrationError> {
    let Some(store) = user_data.live_store().filter(|_| !libraries.is_empty()) else {
        return Ok(());
    };
    let now = user_data.now_utc_str();
    store
        .write(move |tx| {
            let mut note = tx.prepare(
                "INSERT INTO moved_state (source_kind, kind, owner, source_id, theirs, ours)
                 VALUES ('navidrome', ?1, '', ?2, '', ?3)
                 ON CONFLICT(source_kind, kind, owner, source_id) DO UPDATE SET ours = excluded.ours",
            )?;
            for lib in libraries {
                note.execute(params![TRIED, lib.to_string(), now])?;
            }
            Ok(())
        })
        .await
        .map_err(|error| failed(&error))
}

/// What Octo looked for and did not find.
const NOT_FOUND: &str = "
    WITH not_found AS (
        SELECT p.* FROM pending_source_alias p
        JOIN moved_state t ON t.source_kind = p.source_kind AND t.kind = 'tried' AND t.owner = ''
            AND t.source_id = CAST(p.library_id AS TEXT) AND t.ours >= p.created_utc
        WHERE p.source_kind = 'navidrome' AND p.bound_id IS NULL)";

fn read(conn: &Connection) -> rusqlite::Result<Unmatched> {
    let songs: Vec<UnmatchedSong> = conn
        .prepare(&format!(
            "{NOT_FOUND}
             SELECT p.title, p.artist, p.album, p.rel_path, p.missing_there,
                    EXISTS (SELECT 1 FROM annotation a
                            WHERE a.item_type = 'song' AND a.item_id = p.source_id
                              AND (a.starred != 0 OR a.rating != 0 OR a.play_count != 0))
                    OR EXISTS (SELECT 1 FROM playlist_track t WHERE t.song_id = p.source_id) AS wanted
             FROM not_found p WHERE p.item_type = 'song'
             ORDER BY wanted DESC, p.artist, p.album, p.rel_path"
        ))?
        .query_map([], |row| {
            Ok(UnmatchedSong {
                title: row.get(0)?,
                artist: row.get(1)?,
                album: row.get(2)?,
                path: row.get(3)?,
                missing_there: row.get(4)?,
                wanted: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let count = |kind: &str| -> rusqlite::Result<usize> {
        conn.query_row(
            &format!("{NOT_FOUND} SELECT count(*) FROM not_found WHERE item_type = ?1"),
            [kind],
            |row| row.get(0),
        )
    };
    let waiting: usize = conn.query_row(
        "SELECT count(*) FROM pending_source_alias WHERE source_kind = 'navidrome' AND bound_id IS NULL",
        [],
        |row| row.get(0),
    )?;
    Ok(Unmatched {
        looking: waiting > songs.len() + count("album")? + count("artist")?,
        songs,
        albums: count("album")?,
        artists: count("artist")?,
    })
}

/// The songs as a spreadsheet.
pub fn unmatched_songs_csv(songs: &[UnmatchedSong]) -> String {
    let cell = |text: &str| {
        let text = text.replace('"', "\"\"");
        let safe = if text.starts_with(['=', '+', '-', '@']) {
            format!("'{text}")
        } else {
            text
        };
        format!("\"{safe}\"")
    };
    let mut csv = String::from("Title,Artist,Album,File,Starred rated or played,File missing in Navidrome\n");
    for song in songs {
        let yes_no = |yes: bool| if yes { "Yes" } else { "No" };
        csv.push_str(&format!(
            "{},{},{},{},{},{}\n",
            cell(&song.title),
            cell(&song.artist),
            cell(&song.album),
            cell(&song.path),
            yes_no(song.wanted),
            yes_no(song.missing_there)
        ));
    }
    csv
}
