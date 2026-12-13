//! Which of Octo's albums or artists a moved one is when several share its name: the one most of
//! its songs landed on. A move made before this looked at names alone, so one that landed on the
//! wrong edition is put right, with the hearts, ratings and plays that went along with it.

use std::collections::HashMap;

use rusqlite::{Connection, params};
use serde_json::json;

use super::merge::{note, noted};
use super::reader::NdMigSong;
use crate::services::user_data::ItemType;
use crate::services::user_data::store::AnnotationCells;
use crate::services::user_data::utc::{earlier_utc, later_utc};

/// The `moved_state` kind that asks the next look to check the items already placed.
pub(super) const LOOK_AGAIN: &str = "look_again";

/// A moved song: the album and artist it was in there, and the Octo song it is.
pub(super) struct Link {
    pub song: String,
    pub album: String,
    pub artist: String,
    pub octo_song: Option<String>,
}

/// A moved album or artist and the Octo one it was given.
pub(super) struct Placed {
    pub item_type: ItemType,
    pub source_id: String,
    pub octo_id: String,
}

#[derive(Default)]
pub(super) struct Links {
    pub songs: Vec<Link>,
    pub placed: Vec<Placed>,
    /// A move ran since the placed items were last checked.
    pub look_again: bool,
}

/// An album or artist that goes from one Octo item to another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Correction {
    pub item_type: ItemType,
    pub source_id: String,
    pub from: String,
    pub from_key: Option<i64>,
    pub to: String,
    pub to_key: i64,
}

/// Keeps which album and artist each song was in, for aliases already stored.
pub(super) fn stage(conn: &Connection, songs: &[NdMigSong]) -> rusqlite::Result<()> {
    let mut keep = conn.prepare(
        "UPDATE pending_source_alias SET in_album = ?2, by_artist = ?3
         WHERE source_kind = 'navidrome' AND item_type = 'song' AND source_id = ?1",
    )?;
    for song in songs {
        keep.execute(params![song.id, song.album_id, song.artist_id])?;
    }
    note(conn, LOOK_AGAIN, "", "", "", "")
}

pub(super) fn read(conn: &Connection) -> rusqlite::Result<Links> {
    let songs = conn
        .prepare(
            "SELECT source_id, in_album, coalesce(by_artist, ''), bound_id FROM pending_source_alias
             WHERE source_kind = 'navidrome' AND item_type = 'song' AND in_album IS NOT NULL",
        )?
        .query_map([], |row| {
            Ok(Link {
                song: row.get(0)?,
                album: row.get(1)?,
                artist: row.get(2)?,
                octo_song: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let placed = conn
        .prepare(
            "SELECT item_type, source_id, bound_id FROM pending_source_alias
             WHERE source_kind = 'navidrome' AND item_type != 'song' AND bound_id IS NOT NULL
             ORDER BY item_type, source_id",
        )?
        .query_map([], |row| {
            let item_type: String = row.get(0)?;
            Ok(Placed {
                item_type: ItemType::parse(&item_type).unwrap_or(ItemType::Album),
                source_id: row.get(1)?,
                octo_id: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Links {
        songs,
        placed,
        look_again: noted(conn, LOOK_AGAIN, "", "")?.is_some(),
    })
}

/// How many songs of each moved item landed on each Octo item.
pub(super) struct Votes<K>(HashMap<String, HashMap<K, usize>>);

impl<K: Copy + Ord + std::hash::Hash> Votes<K> {
    pub(super) fn count(landed: impl Iterator<Item = (String, K)>) -> Votes<K> {
        let mut votes: HashMap<String, HashMap<K, usize>> = HashMap::new();
        for (source, octo) in landed {
            *votes.entry(source).or_default().entry(octo).or_default() += 1;
        }
        Votes(votes)
    }

    /// The Octo item most of the songs landed on, among those `allowed`. `now` stays when no
    /// other has more.
    pub(super) fn winner(&self, source: &str, now: Option<K>, allowed: impl Fn(K) -> bool) -> Option<K> {
        self.0
            .get(source)?
            .iter()
            .filter(|(octo, _)| allowed(**octo))
            .max_by_key(|(octo, songs)| (**songs, now == Some(**octo), std::cmp::Reverse(**octo)))
            .map(|(octo, _)| *octo)
    }

    /// Whether any moved item's songs landed there.
    pub(super) fn taken(&self, octo: K) -> bool {
        self.0.values().any(|landed| landed.contains_key(&octo))
    }
}

/// Points the old ids at the right items and gives the wrong ones back their own added date.
pub(super) fn correct_library(conn: &Connection, corrections: &[Correction]) -> rusqlite::Result<()> {
    for correction in corrections {
        let (table, key) = match correction.item_type {
            ItemType::Artist => ("artist", "rk"),
            _ => ("album", "ak"),
        };
        conn.execute(
            &format!(
                "INSERT INTO {table}_alias (id, {key})
                 SELECT ?1, ?2 WHERE NOT EXISTS (SELECT 1 FROM {table} WHERE id = ?1)
                 ON CONFLICT(id) DO UPDATE SET {key} = excluded.{key}"
            ),
            params![correction.source_id, correction.to_key],
        )?;
        if let (ItemType::Album, Some(wrong)) = (correction.item_type, correction.from_key) {
            conn.execute(
                "UPDATE album SET created_source = 'first-sight', created_utc = coalesce(
                     (SELECT min(created_utc) FROM song WHERE album_fk = ?1), created_utc)
                 WHERE ak = ?1 AND created_source = 'imported'",
                [wrong],
            )?;
        }
    }
    Ok(())
}

/// Moves what came along with each corrected item to the right one, and closes the check.
pub(super) fn correct_user_data(conn: &Connection, corrections: &[Correction]) -> rusqlite::Result<()> {
    for correction in corrections {
        correct_one(conn, correction)?;
    }
    conn.execute(
        "DELETE FROM moved_state WHERE source_kind = 'navidrome' AND kind = ?1",
        [LOOK_AGAIN],
    )?;
    Ok(())
}

fn correct_one(conn: &Connection, correction: &Correction) -> rusqlite::Result<()> {
    let Correction {
        item_type,
        source_id,
        from,
        to,
        ..
    } = correction;
    let kind = item_type.as_str();
    let others_on = |octo: &str| -> rusqlite::Result<Vec<String>> {
        conn.prepare_cached(
            "SELECT source_id FROM pending_source_alias
             WHERE source_kind = 'navidrome' AND item_type = ?1 AND bound_id = ?2 AND source_id != ?3",
        )?
        .query_map(params![kind, octo, source_id], |row| row.get(0))?
        .collect()
    };
    let (stay, already_there) = (others_on(from)?, others_on(to)?);
    let people: Vec<String> = conn
        .prepare_cached(
            "SELECT owner FROM moved_state WHERE source_kind = 'navidrome' AND kind = ?1 AND source_id = ?2",
        )?
        .query_map([kind, source_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for person in people {
        let Some((moved, _)) = noted_cells(conn, kind, &person, source_id)? else {
            continue;
        };
        let mut rest = AnnotationCells::default();
        for other in &stay {
            if let Some((theirs, _)) = noted_cells(conn, kind, &person, other)? {
                rest = rest.joined(theirs);
            }
        }
        if let Some(wrong) = AnnotationCells::of(conn, &person, kind, from)? {
            let left = without(wrong, &moved, &rest);
            if left == AnnotationCells::default() {
                conn.execute(
                    "DELETE FROM annotation WHERE username = ?1 AND item_type = ?2 AND item_id = ?3",
                    params![person, kind, from],
                )?;
            } else {
                left.put(conn, &person, kind, from)?;
            }
        }
        let right = with(
            AnnotationCells::of(conn, &person, kind, to)?.unwrap_or_default(),
            &moved,
        );
        right.put(conn, &person, kind, to)?;
        for other in &stay {
            if let Some((theirs, ours)) = noted_cells(conn, kind, &person, other)? {
                let ours = without(ours, &moved, &rest);
                note(
                    conn,
                    kind,
                    &person,
                    other,
                    &json!(theirs).to_string(),
                    &json!(ours).to_string(),
                )?;
            }
        }
        for other in &already_there {
            if let Some((theirs, ours)) = noted_cells(conn, kind, &person, other)? {
                let ours = with(ours, &moved);
                note(
                    conn,
                    kind,
                    &person,
                    other,
                    &json!(theirs).to_string(),
                    &json!(ours).to_string(),
                )?;
            }
        }
        note(
            conn,
            kind,
            &person,
            source_id,
            &json!(moved).to_string(),
            &json!(right).to_string(),
        )?;
    }
    conn.execute(
        "UPDATE pending_source_alias SET bound_id = ?3
         WHERE source_kind = 'navidrome' AND item_type = ?1 AND source_id = ?2",
        params![kind, source_id, to],
    )?;
    Ok(())
}

/// What a person had on the item there, and on the Octo item after the last move.
fn noted_cells(
    conn: &Connection,
    kind: &str,
    person: &str,
    id: &str,
) -> rusqlite::Result<Option<(AnnotationCells, AnnotationCells)>> {
    Ok(noted(conn, kind, person, id)?.and_then(|last| {
        Some((
            serde_json::from_str(&last.theirs).ok()?,
            serde_json::from_str(&last.ours).ok()?,
        ))
    }))
}

/// `item` without what `moved` brought to it, `rest` being what belongs to it. A heart, rating or
/// play made in Octo since stays.
fn without(item: AnnotationCells, moved: &AnnotationCells, rest: &AnnotationCells) -> AnnotationCells {
    let heart_came_along = item.starred && moved.starred && item.starred_utc == moved.starred_utc;
    let rating_came_along = moved.rating != 0
        && item.rating == moved.rating
        && item.rating != rest.rating
        && (item.rated_utc.is_none() || item.rated_utc == moved.rated_utc);
    let played_since = (item.play_count - moved.play_count.max(rest.play_count)).max(0);
    let (starred, starred_utc) = if heart_came_along {
        (rest.starred, rest.starred_utc.clone())
    } else {
        (item.starred, item.starred_utc)
    };
    let (rating, rated_utc) = if rating_came_along {
        (rest.rating, rest.rated_utc.clone())
    } else {
        (item.rating, item.rated_utc)
    };
    AnnotationCells {
        starred,
        starred_utc,
        rating,
        rated_utc,
        play_count: rest.play_count + played_since,
        last_played_utc: if item.last_played_utc == moved.last_played_utc {
            rest.last_played_utc.clone()
        } else {
            item.last_played_utc
        },
    }
}

/// `item` with what `moved` brings. A rating given in Octo stays.
fn with(item: AnnotationCells, moved: &AnnotationCells) -> AnnotationCells {
    let starred = item.starred || moved.starred;
    let (rating, rated_utc) = if item.rating == 0 {
        (moved.rating, moved.rated_utc.clone())
    } else {
        (item.rating, item.rated_utc)
    };
    AnnotationCells {
        starred,
        starred_utc: starred
            .then(|| {
                earlier_utc(
                    item.starred_utc.filter(|_| item.starred),
                    moved.starred_utc.clone().filter(|_| moved.starred),
                )
            })
            .flatten(),
        rating,
        rated_utc,
        play_count: item.play_count + moved.play_count,
        last_played_utc: later_utc(item.last_played_utc, moved.last_played_utc.clone()),
    }
}

/// The Octo item an id stands for now, by its key.
pub(super) fn keys_by_id(conn: &Connection, item_type: ItemType) -> rusqlite::Result<HashMap<String, i64>> {
    let sql = match item_type {
        ItemType::Artist => "SELECT id, rk FROM artist_alias UNION ALL SELECT id, rk FROM artist",
        _ => "SELECT id, ak FROM album_alias UNION ALL SELECT id, ak FROM album",
    };
    conn.prepare(sql)?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect()
}
