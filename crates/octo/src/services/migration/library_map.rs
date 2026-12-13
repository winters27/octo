//! Where each of Navidrome's libraries lands in Octo when Move to Octo imports them, so the songs,
//! albums and `user_library` grants that name a Navidrome library land on the Octo library with
//! the same folder.
//!
//! - Navidrome's library 1 is its music folder, as Octo's library 1 is: they are the same library
//!   even when the two containers mount it at different paths. It takes the name it had in
//!   Navidrome until someone names it in Octo.
//! - Any other Navidrome library lands on the Octo library whose folder is its folder (letter case
//!   and slashes aside).
//! - A library Octo does not have yet is added with Navidrome's id when that id is free in Octo,
//!   else with the next free one, keeping Navidrome's id as its `navidrome_library_id`, and a name
//!   no other library has.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::Utc;
use rusqlite::{Connection, params};
use serde_json::json;

use super::reader::{MigrationError, NdMigLibrary};
use crate::services::accounts::{AccountService, UpdateUserInput};
use crate::services::own_library::service::{IMPORT_OPEN_WAIT, OwnLibraryService};
use crate::services::user_data::UserDataService;

/// Navidrome library ids and the Octo libraries they landed on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Landings {
    map: HashMap<i64, i64>,
    known: bool,
}

impl Landings {
    /// No libraries were landed (Octo's library is not open): every id stands for itself.
    pub fn same_ids() -> Landings {
        Landings::default()
    }

    /// The Octo library Navidrome's library `navidrome_id` landed on (itself when unknown).
    pub fn lib(&self, navidrome_id: i64) -> i64 {
        let navidrome_id = navidrome_id.max(1);
        self.map.get(&navidrome_id).copied().unwrap_or(navidrome_id)
    }

    /// The Octo library a grant of Navidrome's library `navidrome_id` gives; `None` when Navidrome
    /// has no such library.
    pub fn grant(&self, navidrome_id: i64) -> Option<i64> {
        if self.known {
            self.map.get(&navidrome_id.max(1)).copied()
        } else {
            Some(navidrome_id.max(1))
        }
    }

    /// Navidrome libraries that landed on an Octo library with another id, as `(navidrome, octo)`.
    pub fn moved(&self) -> Vec<(i64, i64)> {
        let mut moved: Vec<(i64, i64)> = self
            .map
            .iter()
            .filter(|(nd, lib)| nd != lib)
            .map(|(a, b)| (*a, *b))
            .collect();
        moved.sort_unstable();
        moved
    }
}

struct OctoRow {
    lib: i64,
    name: String,
    key: Vec<String>,
}

/// A folder as compared here: its segments, lowercased, without empty or `.` ones.
fn folder_key(raw: &str) -> Vec<String> {
    raw.trim()
        .split(['/', '\\'])
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .map(str::to_lowercase)
        .collect()
}

fn free_name(wanted: &str, taken: &HashSet<String>) -> String {
    let wanted = if wanted.trim().is_empty() {
        "Library"
    } else {
        wanted.trim()
    };
    if !taken.contains(&wanted.to_lowercase()) {
        return wanted.to_string();
    }
    (2..)
        .map(|n| format!("{wanted} ({n})"))
        .find(|name| !taken.contains(&name.to_lowercase()))
        .unwrap_or_else(|| wanted.to_string())
}

/// What Octo calls the music folder until someone names it.
const UNNAMED: &str = "Music";

/// Gives Octo library `lib` the name it had in Navidrome, unless someone named it in Octo or
/// another library has that name.
fn keep_name(conn: &Connection, rows: &mut [OctoRow], lib: i64, wanted: &str) -> rusqlite::Result<()> {
    let wanted = wanted.trim();
    let taken = rows
        .iter()
        .any(|row| row.lib != lib && row.name.trim().to_lowercase() == wanted.to_lowercase());
    let Some(row) = rows.iter_mut().find(|row| row.lib == lib) else {
        return Ok(());
    };
    if row.name == UNNAMED && !taken && !wanted.is_empty() && row.name != wanted {
        conn.execute(
            "UPDATE library SET name = ?1 WHERE lib = ?2",
            params![wanted, lib],
        )?;
        row.name = wanted.to_string();
    }
    Ok(())
}

/// Lands `navidrome` libraries in the store `conn` writes, adding the ones Octo lacks (created
/// at `now_ms`). Answers how many were added and where each landed.
pub fn land(
    conn: &Connection,
    navidrome: &[NdMigLibrary],
    now_ms: i64,
) -> rusqlite::Result<(usize, Landings)> {
    let mut statement = conn.prepare("SELECT lib, name, root FROM library ORDER BY lib ASC")?;
    let mut rows: Vec<OctoRow> = statement
        .query_map([], |row| {
            let root: Vec<u8> = row.get(2)?;
            Ok(OctoRow {
                lib: row.get(0)?,
                name: row.get(1)?,
                key: folder_key(&String::from_utf8_lossy(&root)),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);

    let mut landings = Landings {
        map: HashMap::new(),
        known: true,
    };
    let mut added = 0;
    for library in navidrome {
        let navidrome_id = library.id.max(1);
        if landings.map.contains_key(&navidrome_id) {
            continue;
        }
        let key = folder_key(&library.path);
        let same_folder = rows
            .iter()
            .find(|row| !key.is_empty() && row.key == key)
            .map(|row| row.lib);
        let music_folder = (navidrome_id == 1)
            .then(|| rows.iter().find(|row| row.lib == 1).map(|row| row.lib))
            .flatten();
        if let Some(lib) = same_folder.or(music_folder) {
            landings.map.insert(navidrome_id, lib);
            keep_name(conn, &mut rows, lib, &library.name)?;
            continue;
        }
        let used: HashSet<i64> = rows.iter().map(|row| row.lib).collect();
        let lib = if used.contains(&navidrome_id) {
            used.iter().max().copied().unwrap_or(0) + 1
        } else {
            navidrome_id
        };
        let taken: HashSet<String> = rows.iter().map(|row| row.name.trim().to_lowercase()).collect();
        let name = free_name(&library.name, &taken);
        conn.execute(
            "INSERT INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
             VALUES (?1, ?2, x'', ?3, ?4, ?5)",
            params![lib, navidrome_id, name, library.path.as_bytes(), now_ms],
        )?;
        added += 1;
        rows.push(OctoRow { lib, name, key });
        landings.map.insert(navidrome_id, lib);
    }
    Ok((added, landings))
}

const WAITING_LIBRARY: &str = "waiting_library";
const WAITING_ACCESS: &str = "waiting_access";

/// Keeps the libraries of a move made while Octo's own library was off, and who may use them, in
/// `userdata.db` for [`land_waiting`]. With none waiting, whatever an earlier move left goes.
pub(super) fn leave_for_first_start(
    conn: &Connection,
    libraries: &[NdMigLibrary],
    access: &HashMap<String, Vec<i64>>,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM moved_state WHERE source_kind = 'navidrome' AND kind IN (?1, ?2)",
        [WAITING_LIBRARY, WAITING_ACCESS],
    )?;
    if libraries.is_empty() {
        return Ok(());
    }
    let mut keep = conn.prepare(
        "INSERT INTO moved_state (source_kind, kind, owner, source_id, theirs, ours)
         VALUES ('navidrome', ?1, ?2, ?3, ?4, '')",
    )?;
    for library in libraries {
        keep.execute(params![
            WAITING_LIBRARY,
            "",
            library.id.to_string(),
            json!([library.name, library.path]).to_string()
        ])?;
    }
    for (username, ids) in access {
        keep.execute(params![WAITING_ACCESS, username, "", json!(ids).to_string()])?;
    }
    Ok(())
}

type Waiting = (Vec<NdMigLibrary>, Vec<(String, Vec<i64>)>);

fn waiting(conn: &Connection) -> rusqlite::Result<Waiting> {
    let rows: Vec<(String, String, String, String)> = conn
        .prepare(
            "SELECT kind, owner, source_id, theirs FROM moved_state
             WHERE source_kind = 'navidrome' AND kind IN (?1, ?2)
             ORDER BY CAST(source_id AS INTEGER), owner",
        )?
        .query_map([WAITING_LIBRARY, WAITING_ACCESS], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let (mut libraries, mut access) = (Vec::new(), Vec::new());
    for (kind, owner, id, theirs) in rows {
        if kind == WAITING_ACCESS {
            access.push((owner, serde_json::from_str(&theirs).unwrap_or_default()));
        } else if let (Ok(id), Ok((name, path))) = (
            id.parse::<i64>(),
            serde_json::from_str::<(String, String)>(&theirs),
        ) {
            libraries.push(NdMigLibrary {
                id,
                name,
                path,
                pid_album: String::new(),
                pid_track: String::new(),
            });
        }
    }
    Ok((libraries, access))
}

/// The libraries a move left waiting for [`land_waiting`], by Navidrome's number.
pub(super) async fn libraries_still_to_come(user_data: &UserDataService) -> Result<Vec<i64>, MigrationError> {
    let Some(kept) = user_data.live_store() else {
        return Ok(Vec::new());
    };
    let (libraries, _) = kept.read(waiting).await.map_err(|error| {
        MigrationError::Failed(format!("Could not read the libraries still to add: {error}"))
    })?;
    Ok(libraries.into_iter().map(|library| library.id).collect())
}

/// Once Octo's own library runs, adds the libraries a move left waiting, gives each person the
/// ones they had, and starts their scans. Answers how many libraries were added. Where Octo already
/// had libraries of its own, nobody has more than the music folder until then, so one of those is
/// never opened to the wrong person. A stop partway only repeats.
pub(super) async fn land_waiting(
    own_library: &Arc<OwnLibraryService>,
    accounts: &AccountService,
    user_data: &UserDataService,
) -> Result<usize, MigrationError> {
    let failed = |error: &dyn std::fmt::Display| {
        MigrationError::Failed(format!("Could not add the libraries that were moved: {error}"))
    };
    let Some(kept) = user_data.live_store() else {
        return Ok(0);
    };
    let (libraries, access) = kept.read(waiting).await.map_err(|error| failed(&error))?;
    if libraries.is_empty() {
        return Ok(0);
    }
    let Some(store) = own_library
        .opened_store_if_on(IMPORT_OPEN_WAIT)
        .await
        .map_err(|refusal| failed(&refusal.reason()))?
    else {
        return Ok(0);
    };
    let now_ms = Utc::now().timestamp_millis();
    let (added, landings) = store
        .write(move |tx| Ok(land(tx, &libraries, now_ms)?))
        .await
        .map_err(|error| failed(&error))?;
    for (username, ids) in access {
        let Some(account) = accounts
            .get_user_by_username(&username)
            .await
            .map_err(|error| failed(&error))?
        else {
            continue;
        };
        let mut library_ids = account.library_ids.clone();
        library_ids.extend(ids.iter().filter_map(|id| landings.grant(*id)));
        library_ids.sort_unstable();
        library_ids.dedup();
        if library_ids != account.library_ids {
            accounts
                .update_user_by_id(
                    &account.id,
                    UpdateUserInput {
                        library_ids: Some(library_ids),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|error| failed(&error))?;
        }
    }
    let moved = landings.moved();
    kept.write(move |tx| {
        let unbound: Vec<(String, String, i64)> = tx
            .prepare(
                "SELECT item_type, source_id, library_id FROM pending_source_alias
                 WHERE source_kind = 'navidrome' AND bound_id IS NULL",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut place = tx.prepare(
            "UPDATE pending_source_alias SET library_id = ?3
             WHERE source_kind = 'navidrome' AND item_type = ?1 AND source_id = ?2",
        )?;
        for (kind, id, library) in unbound {
            if let Some((_, octo)) = moved.iter().find(|(navidrome, _)| *navidrome == library) {
                place.execute(params![kind, id, octo])?;
            }
        }
        drop(place);
        Ok(leave_for_first_start(tx, &[], &HashMap::new())?)
    })
    .await
    .map_err(|error| failed(&error))?;
    own_library.committed();
    own_library.sync_secondary_libraries().await;
    Ok(added)
}

/// Marks the songs Navidrome itself had lost the files of, so a song that finds no match can say
/// why.
pub(super) fn note_missing(conn: &Connection, songs: &[String]) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE pending_source_alias SET missing_there = 0
         WHERE source_kind = 'navidrome' AND missing_there != 0",
        [],
    )?;
    let mut mark = conn.prepare(
        "UPDATE pending_source_alias SET missing_there = 1
         WHERE source_kind = 'navidrome' AND item_type = 'song' AND source_id = ?1",
    )?;
    for id in songs {
        mark.execute([id])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with(rows: &[(i64, &str, &str)]) -> Connection {
        let conn = Connection::open_in_memory().expect("memory");
        conn.execute_batch(
            "CREATE TABLE library (
                lib INTEGER PRIMARY KEY,
                navidrome_library_id INTEGER NOT NULL DEFAULT 1,
                navidrome_prefix BLOB NOT NULL DEFAULT x'',
                name TEXT NOT NULL,
                root BLOB NOT NULL,
                created_utc INTEGER NOT NULL
            ) STRICT;",
        )
        .expect("schema");
        for (lib, name, root) in rows {
            conn.execute(
                "INSERT INTO library (lib, navidrome_library_id, name, root, created_utc) VALUES (?1, ?1, ?2, ?3, 0)",
                params![lib, name, root.as_bytes()],
            )
            .expect("row");
        }
        conn
    }

    fn nd(id: i64, name: &str, path: &str) -> NdMigLibrary {
        NdMigLibrary {
            id,
            name: name.to_string(),
            path: path.to_string(),
            pid_album: String::new(),
            pid_track: String::new(),
        }
    }

    #[test]
    fn navidrome_libraries_land_on_the_octo_library_with_their_folder_not_their_number() {
        let conn = store_with(&[
            (1, "Music Library", "/data/music"),
            (2, "Alex's library", "/music/.octo-family/alex"),
        ]);
        let navidrome = [
            nd(1, "Music Library", "/music"),
            nd(2, "Audiobooks", "/audiobooks"),
            nd(3, "Alex's library", "/Music/.octo-family/alex/"),
        ];
        let (added, landings) = land(&conn, &navidrome, 7).expect("land");

        assert_eq!(added, 1);
        assert_eq!(landings.lib(1), 1, "the music folder is library 1 on both sides");
        assert_eq!(
            landings.lib(3),
            2,
            "Alex's library is the Octo library with its folder"
        );
        assert_eq!(
            landings.lib(2),
            3,
            "Audiobooks takes the next free id, as 2 is Alex's"
        );
        assert_eq!(landings.grant(2), Some(3));
        assert_eq!(
            landings.grant(9),
            None,
            "a grant of a library Navidrome lacks lands nowhere"
        );
        assert_eq!(landings.moved(), vec![(2, 3), (3, 2)]);

        let row: (i64, String, Vec<u8>) = conn
            .query_row(
                "SELECT navidrome_library_id, name, root FROM library WHERE lib = 3",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("added row");
        assert_eq!(row, (2, "Audiobooks".to_string(), b"/audiobooks".to_vec()));

        let (again, same) = land(&conn, &navidrome, 8).expect("land again");
        assert_eq!(again, 0, "a second move adds nothing");
        assert_eq!(same, landings);
    }

    #[test]
    fn a_free_navidrome_id_is_kept_and_a_taken_name_gets_a_number() {
        let conn = store_with(&[(1, "Music Library", "/music")]);
        let (added, landings) = land(&conn, &[nd(4, "music library", "/other")], 0).expect("land");
        assert_eq!(added, 1);
        assert_eq!(landings.lib(4), 4);
        let name: String = conn
            .query_row("SELECT name FROM library WHERE lib = 4", [], |r| r.get(0))
            .expect("name");
        assert_eq!(name, "music library (2)");
        assert_eq!(Landings::same_ids().grant(5), Some(5));
    }
}
