//! What a move writes over what Octo already has. Each item's old-server side and Octo side are
//! noted after every run, so a later run can tell who changed what since: a change made on the old
//! server comes across where Octo's side was left alone, and a change made in Octo stays.
//!
//! An older Octo noted nothing. For the first run after it, [`Moved::older_move`] is when that
//! move happened, and an item's own dates tell which side is newer.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::reader::{NdMigAnnotation, NdMigBookmark, NdMigPlayQueue, NdMigPlaylist, NdMigShare};
use crate::services::user_data::store::AnnotationCells;
use crate::services::user_data::utc::{earlier_utc, later_utc, utc_moment};

const SOURCE: &str = "navidrome";

/// What the run before this one left, and when this one runs.
#[derive(Debug, Clone)]
pub(super) struct Moved {
    /// When an Octo that kept no notes last moved this server's data, if one did.
    pub older_move: Option<String>,
    pub now: String,
}

/// Both sides of one item after a run.
pub(super) struct Noted {
    pub theirs: String,
    pub ours: String,
}

impl Moved {
    /// Read before this run stages anything.
    pub(super) fn read(conn: &Connection, now: &str) -> rusqlite::Result<Moved> {
        let noted: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM moved_state WHERE source_kind = ?1 AND kind NOT IN (?2, ?3))",
            [SOURCE, super::unmatched::TRIED, super::editions::LOOK_AGAIN],
            |row| row.get(0),
        )?;
        let older_move = if noted {
            None
        } else {
            conn.query_row(
                "SELECT max(created_utc) FROM pending_source_alias WHERE source_kind = ?1",
                [SOURCE],
                |row| row.get(0),
            )?
        };
        Ok(Moved {
            older_move,
            now: now.to_string(),
        })
    }

    /// Whether the older move already saw something dated `at`.
    fn older_move_saw(&self, at: Option<&str>) -> bool {
        match (&self.older_move, at) {
            (Some(moved), Some(at)) => utc_moment(at) <= utc_moment(moved),
            (Some(_), None) => true,
            (None, _) => false,
        }
    }
}

pub(super) fn noted(conn: &Connection, kind: &str, owner: &str, id: &str) -> rusqlite::Result<Option<Noted>> {
    conn.prepare_cached(
        "SELECT theirs, ours FROM moved_state
         WHERE source_kind = ?1 AND kind = ?2 AND owner = ?3 AND source_id = ?4",
    )?
    .query_row(params![SOURCE, kind, owner, id], |row| {
        Ok(Noted {
            theirs: row.get(0)?,
            ours: row.get(1)?,
        })
    })
    .optional()
}

pub(super) fn note(
    conn: &Connection,
    kind: &str,
    owner: &str,
    id: &str,
    theirs: &str,
    ours: &str,
) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO moved_state (source_kind, kind, owner, source_id, theirs, ours)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(source_kind, kind, owner, source_id) DO UPDATE SET
             theirs = excluded.theirs, ours = excluded.ours",
    )?
    .execute(params![SOURCE, kind, owner, id, theirs, ours])?;
    Ok(())
}

/// Whether the old server's side of a plain setting is new or changed since the last run, noting
/// it. An unchanged one is left as Octo has it now.
pub(super) fn changed_there(
    conn: &Connection,
    kind: &str,
    owner: &str,
    id: &str,
    theirs: &serde_json::Value,
) -> rusqlite::Result<bool> {
    let theirs = theirs.to_string();
    let last = noted(conn, kind, owner, id)?;
    if last.is_some_and(|last| last.theirs == theirs) {
        return Ok(false);
    }
    note(conn, kind, owner, id, &theirs, "")?;
    Ok(true)
}

/// Whether the old server's side of a plain setting is as it was at the last run.
pub(super) fn same_there(
    conn: &Connection,
    kind: &str,
    owner: &str,
    id: &str,
    theirs: &serde_json::Value,
) -> rusqlite::Result<bool> {
    let theirs = theirs.to_string();
    Ok(noted(conn, kind, owner, id)?.is_some_and(|last| last.theirs == theirs))
}

/// What is noted of a secret: enough to tell whether it changed, never the secret.
pub(super) fn secret_mark(secret: &str) -> serde_json::Value {
    json!(fingerprint(&json!(secret)))
}

fn fingerprint(value: &serde_json::Value) -> String {
    hex::encode(Sha256::digest(value.to_string().as_bytes()))
}

fn cells(ann: &NdMigAnnotation) -> AnnotationCells {
    AnnotationCells {
        starred: ann.starred,
        starred_utc: ann.starred_at.clone().filter(|_| ann.starred),
        rating: ann.rating,
        rated_utc: ann.rated_at.clone(),
        play_count: ann.play_count,
        last_played_utc: ann.play_date.clone(),
    }
}

/// Octo's row after the move: `ours` as it is now, `theirs` as the old server has it, and `last`
/// as both were after the run before (theirs, ours).
fn merged(
    ours: Option<AnnotationCells>,
    theirs: &AnnotationCells,
    last: Option<(AnnotationCells, AnnotationCells)>,
    moved: &Moved,
) -> AnnotationCells {
    let star = |row: &AnnotationCells| (row.starred, row.starred_utc.clone());
    let rating = |row: &AnnotationCells| (row.rating, row.rated_utc.clone());
    let had_row = ours.is_some();
    let ours = ours.unwrap_or_default();
    let ((starred, starred_utc), (rating, rated_utc), play_count) = match &last {
        Some((last_theirs, last_ours)) => {
            let takes_star = star(theirs) != star(last_theirs) && star(&ours) == star(last_ours);
            let takes_rating = rating(theirs) != rating(last_theirs) && rating(&ours) == rating(last_ours);
            (
                star(if takes_star { theirs } else { &ours }),
                rating(if takes_rating { theirs } else { &ours }),
                ours.play_count
                    .saturating_add((theirs.play_count - last_theirs.play_count).max(0)),
            )
        }
        None => {
            let removed_here = had_row && moved.older_move_saw(theirs.starred_utc.as_deref());
            let star = match (ours.starred, theirs.starred) {
                (true, true) => (
                    true,
                    earlier_utc(ours.starred_utc.clone(), theirs.starred_utc.clone()),
                ),
                (false, true) if removed_here => star(&ours),
                (false, true) => star(theirs),
                (_, false) => star(&ours),
            };
            let rating = if theirs.rating == 0 {
                rating(&ours)
            } else if ours.rating == 0 {
                let cleared = moved.older_move.is_some() && ours.rated_utc.is_some();
                rating(if cleared { &ours } else { theirs })
            } else if ours.rating == theirs.rating {
                (
                    ours.rating,
                    ours.rated_utc.clone().or_else(|| theirs.rated_utc.clone()),
                )
            } else if moved.older_move.is_some()
                && ours.rated_utc.is_none()
                && !moved.older_move_saw(theirs.rated_utc.as_deref())
            {
                rating(theirs)
            } else {
                rating(&ours)
            };
            (star, rating, ours.play_count.max(theirs.play_count))
        }
    };
    AnnotationCells {
        starred,
        starred_utc,
        rating,
        rated_utc,
        play_count,
        last_played_utc: later_utc(ours.last_played_utc, theirs.last_played_utc.clone()),
    }
}

/// Writes the stars, ratings and plays. Each annotation's `item_id` is the old server's id and
/// `item_of` gives the Octo item it belongs to; several of them may be one Octo item.
pub(super) fn annotations(
    conn: &Connection,
    anns: &[NdMigAnnotation],
    item_of: impl Fn(&str, &str) -> String,
    moved: &Moved,
) -> rusqlite::Result<usize> {
    let mut order: Vec<(String, &str, String)> = Vec::new();
    let mut groups: HashMap<(String, &str, String), Vec<&NdMigAnnotation>> = HashMap::new();
    for ann in anns {
        let key = (
            ann.username.clone(),
            ann.item_type.as_str(),
            item_of(&ann.item_type, &ann.item_id),
        );
        let group = groups.entry(key.clone()).or_default();
        if group.is_empty() {
            order.push(key);
        }
        group.push(ann);
    }
    for key in &order {
        let (user, kind, item) = key;
        let group = &groups[key];
        let theirs = group
            .iter()
            .map(|ann| cells(ann))
            .reduce(AnnotationCells::joined)
            .unwrap_or_default();
        let mut last: Option<(AnnotationCells, AnnotationCells)> = None;
        for ann in group {
            let Some(noted) = noted(conn, kind, user, &ann.item_id)? else {
                continue;
            };
            let (Ok(their), Ok(our)) = (
                serde_json::from_str::<AnnotationCells>(&noted.theirs),
                serde_json::from_str::<AnnotationCells>(&noted.ours),
            ) else {
                continue;
            };
            last = Some(match last {
                Some((theirs, ours)) => (theirs.joined(their), ours.joined(our)),
                None => (their, our),
            });
        }
        let ours = AnnotationCells::of(conn, user, kind, item)?;
        let after = merged(ours.clone(), &theirs, last, moved);
        if ours.as_ref() != Some(&after) {
            after.put(conn, user, kind, item)?;
        }
        let ours_text = json!(after).to_string();
        for ann in group {
            note(
                conn,
                kind,
                user,
                &ann.item_id,
                &json!(cells(ann)).to_string(),
                &ours_text,
            )?;
        }
    }
    Ok(anns.len())
}

/// A playlist as the move writes it: Octo's song ids, and Octo's rules for a smart one.
pub(super) struct MovedPlaylist<'a> {
    pub playlist: &'a NdMigPlaylist,
    pub rules: Option<String>,
    pub songs: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Landed {
    Added,
    Updated,
    /// Nothing new on the old server's side.
    Same,
    /// Changed on both sides, or removed in Octo: Octo's side stays.
    KeptOctos,
}

struct OctoPlaylist {
    name: String,
    comment: String,
    rules: bool,
    songs: Vec<String>,
    created: String,
    updated: String,
}

fn octo_playlist(conn: &Connection, id: &str) -> rusqlite::Result<Option<OctoPlaylist>> {
    let Some(mut found) = conn
        .prepare_cached(
            "SELECT name, comment, rules_json, created_utc, updated_utc FROM playlist WHERE id = ?1",
        )?
        .query_row([id], |row| {
            Ok(OctoPlaylist {
                name: row.get(0)?,
                comment: row.get(1)?,
                rules: row.get::<_, Option<String>>(2)?.is_some(),
                songs: Vec::new(),
                created: row.get(3)?,
                updated: row.get(4)?,
            })
        })
        .optional()?
    else {
        return Ok(None);
    };
    found.songs = conn
        .prepare_cached("SELECT song_id FROM playlist_track WHERE playlist_id = ?1 ORDER BY position")?
        .query_map([id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(found))
}

/// Whether an item an older Octo moved was left alone since: its only later write was the one that
/// matched its songs.
fn untouched_since_older_move(conn: &Connection, created: &str, updated: &str) -> rusqlite::Result<bool> {
    if created == updated {
        return Ok(true);
    }
    conn.prepare_cached("SELECT EXISTS (SELECT 1 FROM pending_source_alias WHERE bound_utc = ?1)")?
        .query_row([updated], |row| row.get(0))
}

/// Writes one playlist with the dates the old server had for it.
pub(super) fn playlist(
    conn: &Connection,
    moving: &MovedPlaylist<'_>,
    moved: &Moved,
) -> rusqlite::Result<Landed> {
    let theirs = moving.playlist;
    let smart = moving.rules.is_some();
    let print = fingerprint(&json!([
        theirs.owner_username,
        theirs.name,
        theirs.comment,
        theirs.public,
        theirs.rules_json,
        (!smart).then_some(&theirs.song_ids),
    ]));
    let created = theirs
        .created_at
        .clone()
        .or_else(|| theirs.updated_at.clone())
        .unwrap_or_else(|| moved.now.clone());
    let updated = theirs.updated_at.clone().unwrap_or_else(|| created.clone());
    let last = noted(conn, "playlist", &theirs.owner_username, &theirs.id)?;
    let ours = octo_playlist(conn, &theirs.id)?;

    let landed = match (&last, &ours) {
        (Some(last), _) if last.theirs == print => return Ok(Landed::Same),
        (Some(_), None) => Landed::KeptOctos,
        (Some(last), Some(ours)) if last.ours != ours.updated => Landed::KeptOctos,
        (Some(_), Some(_)) => Landed::Updated,
        (None, None) if theirs.rules_json.is_none() && moved.older_move_saw(theirs.created_at.as_deref()) => {
            Landed::KeptOctos
        }
        (None, None) => Landed::Added,
        (None, Some(ours)) => {
            let same = ours.name == theirs.name
                && ours.comment == theirs.comment
                && ours.rules == smart
                && (smart || ours.songs == moving.songs);
            if untouched_since_older_move(conn, &ours.created, &ours.updated)? {
                if same { Landed::Same } else { Landed::Updated }
            } else {
                Landed::KeptOctos
            }
        }
    };
    match landed {
        Landed::Added | Landed::Updated => {
            conn.execute(
                "INSERT INTO playlist (id, owner, name, comment, public, rules_json, created_utc, updated_utc)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(id) DO UPDATE SET
                     owner = excluded.owner, name = excluded.name, comment = excluded.comment,
                     public = excluded.public, rules_json = excluded.rules_json,
                     created_utc = excluded.created_utc, updated_utc = excluded.updated_utc",
                params![
                    theirs.id,
                    theirs.owner_username,
                    theirs.name,
                    theirs.comment,
                    i64::from(theirs.public),
                    moving.rules,
                    created,
                    updated,
                ],
            )?;
            conn.execute("DELETE FROM playlist_track WHERE playlist_id = ?1", [&theirs.id])?;
            if !smart {
                let mut add = conn.prepare_cached(
                    "INSERT INTO playlist_track (playlist_id, position, song_id, added_utc)
                     VALUES (?1, ?2, ?3, ?4)",
                )?;
                for (position, song) in moving.songs.iter().enumerate() {
                    add.execute(params![theirs.id, position as i64, song, updated])?;
                }
            }
        }
        Landed::Same => {
            conn.execute(
                "UPDATE playlist SET created_utc = ?2, updated_utc = ?3 WHERE id = ?1",
                params![theirs.id, created, updated],
            )?;
        }
        Landed::KeptOctos => {
            conn.execute(
                "UPDATE playlist SET created_utc = min(created_utc, ?2) WHERE id = ?1",
                params![theirs.id, created],
            )?;
        }
    }
    let ours_now: Option<String> = conn
        .query_row(
            "SELECT updated_utc FROM playlist WHERE id = ?1",
            [&theirs.id],
            |row| row.get(0),
        )
        .optional()?;
    let ours_noted = match landed {
        Landed::KeptOctos => String::new(),
        _ => ours_now.unwrap_or_default(),
    };
    note(
        conn,
        "playlist",
        &theirs.owner_username,
        &theirs.id,
        &print,
        &ours_noted,
    )?;
    Ok(landed)
}

/// Writes a person's play queue when it is newer than the one Octo holds for them.
pub(super) fn play_queue(
    conn: &Connection,
    queue: &NdMigPlayQueue,
    songs: &[String],
    moved: &Moved,
) -> rusqlite::Result<bool> {
    let theirs = json!([
        queue.song_ids,
        queue.current_index,
        queue.position_ms,
        queue.updated_at
    ]);
    if !changed_there(
        conn,
        "play_queue",
        &queue.username,
        "",
        &json!(fingerprint(&theirs)),
    )? {
        return Ok(false);
    }
    let held: Option<String> = conn
        .query_row(
            "SELECT changed_utc FROM play_queue WHERE username = ?1",
            [&queue.username],
            |row| row.get(0),
        )
        .optional()?;
    let changed = queue.updated_at.clone().unwrap_or_else(|| moved.now.clone());
    if held.is_some_and(|held| utc_moment(&held) >= utc_moment(&changed)) {
        return Ok(false);
    }
    let by = if queue.changed_by.trim().is_empty() {
        "Navidrome"
    } else {
        queue.changed_by.as_str()
    };
    conn.execute(
        "INSERT INTO play_queue (
             username, current_id, current_index, position_ms, changed_by, changed_utc, song_ids_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(username) DO UPDATE SET
             current_id = excluded.current_id, current_index = excluded.current_index,
             position_ms = excluded.position_ms, changed_by = excluded.changed_by,
             changed_utc = excluded.changed_utc, song_ids_json = excluded.song_ids_json",
        params![
            queue.username,
            queue.current_index.and_then(|index| songs.get(index)),
            queue.current_index.map(|index| index as i64),
            queue.position_ms,
            by,
            changed,
            json!(songs).to_string(),
        ],
    )?;
    Ok(true)
}

/// Writes one bookmark, on Octo's song `song`, when it is newer than Octo's own.
pub(super) fn bookmark(
    conn: &Connection,
    bookmark: &NdMigBookmark,
    song: &str,
    moved: &Moved,
) -> rusqlite::Result<bool> {
    let owner = &bookmark.username;
    let updated = bookmark
        .updated_at
        .clone()
        .or_else(|| bookmark.created_at.clone())
        .unwrap_or_else(|| moved.now.clone());
    let created = bookmark.created_at.clone().unwrap_or_else(|| updated.clone());
    let first_time = noted(conn, "bookmark", owner, &bookmark.song_id)?.is_none();
    let theirs = json!([bookmark.position_ms, bookmark.comment, updated]);
    if !changed_there(conn, "bookmark", owner, &bookmark.song_id, &theirs)? {
        return Ok(false);
    }
    let held: Option<(i64, String, String)> = conn
        .query_row(
            "SELECT position_ms, comment, updated_utc FROM bookmark WHERE username = ?1 AND song_id = ?2",
            params![owner, song],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let takes = match &held {
        None => first_time && !moved.older_move_saw(Some(&updated)),
        Some((position, comment, at)) => {
            (*position == bookmark.position_ms && *comment == bookmark.comment)
                || utc_moment(&updated) > utc_moment(at)
        }
    };
    if takes {
        conn.execute(
            "INSERT INTO bookmark (username, song_id, position_ms, comment, created_utc, updated_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(username, song_id) DO UPDATE SET
                 position_ms = excluded.position_ms, comment = excluded.comment,
                 created_utc = min(bookmark.created_utc, excluded.created_utc),
                 updated_utc = excluded.updated_utc",
            params![
                owner,
                song,
                bookmark.position_ms,
                bookmark.comment,
                created,
                updated
            ],
        )?;
    }
    Ok(takes)
}

#[derive(Serialize, Deserialize)]
struct ShareNote {
    print: String,
    visits: i64,
}

/// Writes one share link; `songs` are its songs' Octo ids.
pub(super) fn share(
    conn: &Connection,
    share: &NdMigShare,
    songs: &[String],
    moved: &Moved,
) -> rusqlite::Result<bool> {
    let print = fingerprint(&json!([
        share.username,
        share.description,
        share.resource_ids,
        share.expires_at,
        share.downloadable,
    ]));
    let created = share
        .created_at
        .clone()
        .or_else(|| share.updated_at.clone())
        .unwrap_or_else(|| moved.now.clone());
    let updated = share.updated_at.clone().unwrap_or_else(|| created.clone());
    let last = noted(conn, "share", &share.username, &share.id)?;
    let last_theirs: Option<ShareNote> = last
        .as_ref()
        .and_then(|last| serde_json::from_str(&last.theirs).ok());
    let held: Option<(i64, String, String)> = conn
        .query_row(
            "SELECT visit_count, created_utc, updated_utc FROM share WHERE id = ?1",
            [&share.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let visits = match (&held, &last_theirs) {
        (Some((held, _, _)), Some(last)) => held + (share.visit_count - last.visits).max(0),
        (Some((held, _, _)), None) => share.visit_count.max(*held),
        (None, _) => share.visit_count,
    };
    let takes = match (&held, &last) {
        (None, Some(_)) => false,
        (None, None) => !moved.older_move_saw(share.created_at.as_deref()),
        (Some((_, _, at)), Some(last)) => {
            last.ours == *at && last_theirs.is_none_or(|last| last.print != print)
        }
        (Some((_, made, at)), None) => untouched_since_older_move(conn, made, at)?,
    };
    if takes {
        conn.execute(
            "INSERT INTO share (
                 id, owner, description, entry_ids_json, expires_utc, visit_count,
                 created_utc, updated_utc, downloadable
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
                 owner = excluded.owner, description = excluded.description,
                 entry_ids_json = excluded.entry_ids_json, expires_utc = excluded.expires_utc,
                 created_utc = excluded.created_utc, updated_utc = excluded.updated_utc,
                 downloadable = excluded.downloadable",
            params![
                share.id,
                share.username,
                share.description,
                json!(songs).to_string(),
                share.expires_at,
                visits,
                created,
                updated,
                i64::from(share.downloadable),
            ],
        )?;
    }
    let visited: Option<String> = conn
        .query_row(
            "SELECT last_visited_utc FROM share WHERE id = ?1",
            [&share.id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    conn.execute(
        "UPDATE share SET visit_count = ?2, last_visited_utc = ?3 WHERE id = ?1",
        params![
            share.id,
            visits,
            later_utc(visited, share.last_visited_at.clone())
        ],
    )?;
    let ours = match (&held, takes) {
        (_, true) => updated,
        (Some((_, _, at)), false) if last.as_ref().is_none_or(|last| last.ours == *at) => at.clone(),
        _ => String::new(),
    };
    let theirs = json!(ShareNote {
        print,
        visits: share.visit_count
    });
    note(
        conn,
        "share",
        &share.username,
        &share.id,
        &theirs.to_string(),
        &ours,
    )?;
    Ok(takes && held.is_none())
}
