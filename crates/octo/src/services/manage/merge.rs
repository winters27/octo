//! Artist merge and split, and the per-file plan of the `merge`, `split` and `match` runs.
//!
//! A run keeps one plan as JSON. Right before the worker writes a file, [`file_set`] turns the
//! plan and the file's own read-back values into the `set` for that file, so a value the file
//! no longer holds is never written back, and a file that already matches is left as it is.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::errors::{ManageError, octo_code};
use super::inspect::{
    READ_ONLY, SongFacts, lib_clause, links_outside, read_failed, root_is_read_only, visible_libs,
};
use super::run_store::RunKind;
use super::runs::StartRun;
use super::service::ManageService;
use super::tag_write::TagValues;
use crate::services::accounts::Principal;
use crate::services::user_data::ItemType;

/// The role tags a merge renames, in the order the inspector lists them.
pub const ROLE_KEYS: &[&str] = &[
    "artist",
    "albumartist",
    "composer",
    "lyricist",
    "producer",
    "conductor",
    "arranger",
    "remixer",
    "performer",
    "djmixer",
    "mixer",
];

pub const MERGE_TOO_FEW: &str = "Choose at least two artists to merge.";
pub const MERGE_TOO_MANY: &str = "Merge at most 50 artists at once.";
pub const SPLIT_NO_NAME: &str = "Type the name to move these songs to.";
pub const SPLIT_NO_SONGS: &str = "Choose the songs to move.";
pub const ARTIST_NOT_FOUND: &str = "Artist not found";
pub const MOST_MERGED: usize = 50;
pub const MOST_SPLIT: usize = 5_000;

/// One run's plan, kept in `edit_run.set_json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum Plan {
    /// Every role value equal to one of `from` becomes `into`.
    Merge { from: Vec<String>, into: String },
    /// The artist becomes `name`; the album artist too for the songs keys in `album_artist_sks`.
    Split {
        name: String,
        #[serde(rename = "albumArtistSks")]
        album_artist_sks: Vec<i64>,
    },
    /// The release's names, by disc and track number.
    Match(MatchPlan),
}

/// A release as a `match` run writes it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchPlan {
    pub release_id: String,
    pub album: String,
    pub album_artist: String,
    pub year: Option<i64>,
    pub original_date: String,
    pub label: String,
    pub tracks: Vec<MatchTrack>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchTrack {
    pub disc: i64,
    pub track: i64,
    pub title: String,
}

/// Names compare the way rules compare text: trimmed, Unicode lower case.
pub fn fold(name: &str) -> String {
    name.trim().to_lowercase()
}

fn as_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect(),
        Some(Value::String(text)) if !text.is_empty() => vec![text.clone()],
        _ => Vec::new(),
    }
}

fn as_number(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => text.split('/').next()?.trim().parse().ok(),
        _ => None,
    }
}

/// The `set` for one file of a `merge`, `split` or `match` run, from the run's plan, the song key
/// and the file's read-back values. `None` when the file already holds what the plan asks.
pub fn file_set(kind: RunKind, plan: &Value, sk: Option<i64>, current: &TagValues) -> Option<Value> {
    let plan: Plan = serde_json::from_value(plan.clone()).ok()?;
    let set = match (kind, plan) {
        (RunKind::Merge, Plan::Merge { from, into }) => merge_set(&from, &into, current),
        (
            RunKind::Split,
            Plan::Split {
                name,
                album_artist_sks,
            },
        ) => split_set(
            &name,
            sk.is_some_and(|sk| album_artist_sks.contains(&sk)),
            current,
        ),
        (RunKind::Match, Plan::Match(release)) => match_set(&release, current),
        _ => return None,
    };
    (!set.is_empty()).then(|| Value::Object(set.into_iter().collect()))
}

fn merge_set(from: &[String], into: &str, current: &TagValues) -> BTreeMap<String, Value> {
    let from: BTreeSet<String> = from.iter().map(|name| fold(name)).collect();
    let mut set = BTreeMap::new();
    for key in ROLE_KEYS {
        let values = as_list(current.get(*key));
        if !values.iter().any(|value| from.contains(&fold(value))) {
            continue;
        }
        let mut renamed: Vec<String> = Vec::with_capacity(values.len());
        for value in values {
            let next = if from.contains(&fold(&value)) {
                into.to_string()
            } else {
                value
            };
            if !renamed.iter().any(|kept| fold(kept) == fold(&next)) {
                renamed.push(next);
            }
        }
        set.insert((*key).to_string(), json!(renamed));
    }
    set
}

fn split_set(name: &str, album_artist: bool, current: &TagValues) -> BTreeMap<String, Value> {
    let mut set = BTreeMap::new();
    if as_list(current.get("artist")) != [name.to_string()] {
        set.insert("artist".to_string(), json!([name]));
    }
    if album_artist && as_list(current.get("albumartist")) != [name.to_string()] {
        set.insert("albumartist".to_string(), json!([name]));
    }
    set
}

fn match_set(release: &MatchPlan, current: &TagValues) -> BTreeMap<String, Value> {
    let disc = as_number(current.get("disc")).unwrap_or(1).max(1);
    let track = as_number(current.get("track"));
    let mut wanted: Vec<(&str, Value)> = vec![
        ("album", json!(release.album)),
        ("albumartist", json!([release.album_artist])),
        ("originaldate", json!(release.original_date)),
        ("label", json!(release.label)),
    ];
    if let Some(year) = release.year {
        wanted.push(("year", json!(year)));
    }
    if let Some(track) = track
        && let Some(found) = release.tracks.iter().find(|t| t.disc == disc && t.track == track)
    {
        wanted.push(("title", json!(found.title)));
    }
    let mut set = BTreeMap::new();
    for (key, value) in wanted {
        let empty = matches!(&value, Value::String(text) if text.is_empty())
            || matches!(&value, Value::Array(items) if items.iter().all(|item| item.as_str() == Some("")));
        if empty {
            continue;
        }
        let same = match (&value, current.get(key)) {
            (Value::Array(_), held) => as_list(held) == as_list(Some(&value)),
            (Value::Number(_), held) => as_number(held) == value.as_i64(),
            (_, Some(held)) => held == &value,
            (_, None) => false,
        };
        if !same {
            set.insert(key.to_string(), value);
        }
    }
    set
}

/// One artist row.
#[derive(Debug, Clone)]
pub struct ArtistRow {
    pub rk: i64,
    pub id: String,
    pub name: String,
}

/// The artist with live id or alias `id`.
pub fn artist_by_id(conn: &Connection, id: &str) -> rusqlite::Result<Option<ArtistRow>> {
    conn.query_row(
        "SELECT rk, id, name FROM artist \
         WHERE id = ?1 OR rk = (SELECT rk FROM artist_alias WHERE id = ?1) LIMIT 1",
        [id],
        |row| {
            Ok(ArtistRow {
                rk: row.get(0)?,
                id: row.get(1)?,
                name: row.get(2)?,
            })
        },
    )
    .optional()
}

/// One name's counts for the merge preview.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NameCounts {
    pub name: String,
    pub visible: i64,
    pub hidden: i64,
    pub roles: BTreeMap<String, i64>,
}

/// Present songs crediting artist `rk`: in `libs` and outside them, and per role in `libs`.
pub fn name_counts(
    conn: &Connection,
    artist: &ArtistRow,
    libs: &Option<Vec<i64>>,
) -> rusqlite::Result<NameCounts> {
    let visible_clause = lib_clause("s", libs);
    let totals = format!(
        "SELECT ({visible_clause}) AS seen, COUNT(DISTINCT s.sk) FROM song_artist sa \
         JOIN song s ON s.sk = sa.sk WHERE sa.rk = ?1 AND s.missing_since IS NULL GROUP BY seen"
    );
    let mut counts = NameCounts {
        name: artist.name.clone(),
        ..NameCounts::default()
    };
    let mut statement = conn.prepare(&totals)?;
    for row in statement.query_map([artist.rk], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
    })? {
        let (seen, count) = row?;
        if seen != 0 {
            counts.visible = count;
        } else {
            counts.hidden = count;
        }
    }
    let roles = format!(
        "SELECT sa.role, COUNT(DISTINCT s.sk) FROM song_artist sa JOIN song s ON s.sk = sa.sk \
         WHERE sa.rk = ?1 AND s.missing_since IS NULL AND {visible_clause} GROUP BY sa.role ORDER BY sa.role"
    );
    let mut statement = conn.prepare(&roles)?;
    for row in statement.query_map([artist.rk], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })? {
        let (role, count) = row?;
        counts.roles.insert(role, count);
    }
    Ok(counts)
}

/// The present songs in `libs` that credit any of `rks`, by key.
pub fn crediting_songs(
    conn: &Connection,
    rks: &[i64],
    libs: &Option<Vec<i64>>,
) -> rusqlite::Result<Vec<SongFacts>> {
    let mut out: BTreeMap<i64, SongFacts> = BTreeMap::new();
    for chunk in rks.chunks(500) {
        let marks = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT DISTINCT {} FROM song_artist sa JOIN song s ON s.sk = sa.sk \
             JOIN library l ON l.lib = s.lib LEFT JOIN folder f ON f.fk = s.folder_fk \
             WHERE sa.rk IN ({marks}) AND s.missing_since IS NULL AND {}",
            super::inspect::song_columns(),
            lib_clause("s", libs)
        );
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(chunk.iter()), super::inspect::song_row)?;
        for row in rows {
            let song = row?;
            out.insert(song.sk, song);
        }
    }
    Ok(out.into_values().collect())
}

/// Songs among `songs` in read-only libraries, and songs that are links to files outside every
/// root. Stats files: call from a blocking thread.
pub fn file_counts(songs: &[SongFacts], roots: &[std::path::PathBuf]) -> (usize, usize) {
    let mut read_only_roots: HashMap<std::path::PathBuf, bool> = HashMap::new();
    let mut unwritable = 0;
    let mut linked = 0;
    for song in songs {
        let read_only = *read_only_roots
            .entry(song.root.clone())
            .or_insert_with(|| root_is_read_only(&song.root));
        if read_only {
            unwritable += 1;
            continue;
        }
        if let Some(abs) = song.abs_path()
            && links_outside(&abs, roots)
        {
            linked += 1;
        }
    }
    (unwritable, linked)
}

struct MergeRead {
    names: Vec<NameCounts>,
    into: ArtistRow,
    from: Vec<ArtistRow>,
    songs: Vec<SongFacts>,
    roots: Vec<std::path::PathBuf>,
}

impl ManageService {
    async fn read_merge(
        &self,
        principal: &Principal,
        from: &[String],
        into: &str,
    ) -> Result<MergeRead, ManageError> {
        let mut from: Vec<String> = from
            .iter()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty() && id != into.trim())
            .collect();
        from.sort();
        from.dedup();
        if from.is_empty() {
            return Err(ManageError::new(10, octo_code::BAD_PARAM, MERGE_TOO_FEW));
        }
        if from.len() + 1 > MOST_MERGED {
            return Err(ManageError::new(10, octo_code::BAD_PARAM, MERGE_TOO_MANY));
        }
        let store = self.library()?;
        let libs = visible_libs(principal);
        let into = into.trim().to_string();
        let pool = self.pool_dir();
        let read = store
            .read(move |conn| {
                let Some(into) = artist_by_id(conn, &into)? else {
                    return Ok(None);
                };
                let mut rows = Vec::new();
                for id in &from {
                    match artist_by_id(conn, id)? {
                        Some(row) if row.rk != into.rk => rows.push(row),
                        Some(_) => {}
                        None => return Ok(None),
                    }
                }
                let names = rows
                    .iter()
                    .map(|row| name_counts(conn, row, &libs))
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let rks: Vec<i64> = rows.iter().map(|row| row.rk).collect();
                let songs = crediting_songs(conn, &rks, &libs)?;
                let roots = super::inspect::roots_of(conn, pool.as_deref())?;
                Ok(Some(MergeRead {
                    names,
                    into,
                    from: rows,
                    songs,
                    roots,
                }))
            })
            .await
            .map_err(read_failed)?;
        read.ok_or_else(|| ManageError::new(70, octo_code::NOT_FOUND, ARTIST_NOT_FOUND))
    }

    /// `previewMerge`.
    pub async fn preview_merge(
        &self,
        principal: &Principal,
        from: &[String],
        into: &str,
    ) -> Result<Value, ManageError> {
        let read = self.read_merge(principal, from, into).await?;
        let starred = match principal {
            Principal::User(user) => self
                .parts
                .user_data
                .get_annotation(&user.username, ItemType::Artist, &read.into.id)
                .await
                .ok()
                .flatten()
                .is_some_and(|annotation| annotation.starred),
            Principal::System => false,
        };
        let has_image = self
            .parts
            .data_dir
            .join("artist-images")
            .join(format!("{}.jpg", read.into.id))
            .is_file();
        let (songs, roots) = (read.songs, read.roots);
        let (unwritable, linked) = tokio::task::spawn_blocking(move || file_counts(&songs, &roots))
            .await
            .map_err(read_failed)?;
        Ok(json!({
            "names": read.names.iter().map(|name| json!({
                "name": name.name,
                "visibleSongs": name.visible,
                "hiddenSongs": name.hidden,
                "roles": name.roles,
            })).collect::<Vec<_>>(),
            "into": { "name": read.into.name, "starred": starred, "hasImage": has_image },
            "unwritable": unwritable,
            "linked": linked,
        }))
    }

    /// `mergeArtists`: a `merge` run over the songs the admin can see. Refused with the read-only
    /// words when any of them is in a read-only library.
    pub async fn merge_artists(
        &self,
        principal: &Principal,
        by: &str,
        from: &[String],
        into: &str,
    ) -> Result<String, ManageError> {
        let read = self.read_merge(principal, from, into).await?;
        let (songs, roots) = (read.songs.clone(), read.roots.clone());
        let (unwritable, _) = tokio::task::spawn_blocking(move || file_counts(&songs, &roots))
            .await
            .map_err(read_failed)?;
        if unwritable > 0 {
            return Err(ManageError::new(10, octo_code::READ_ONLY, READ_ONLY));
        }
        let plan = Plan::Merge {
            from: read.from.iter().map(|row| row.name.clone()).collect(),
            into: read.into.name.clone(),
        };
        let label = format!("Merge into {}", read.into.name);
        let picture_run = crate::services::gate::tag_commit::new_run_id();
        let (data, from_ids, into_id, recorded_run) = (
            self.parts.data_dir.clone(),
            read.from.iter().map(|row| row.id.clone()).collect::<Vec<_>>(),
            read.into.id.clone(),
            picture_run.clone(),
        );
        tokio::task::spawn_blocking(move || {
            super::artist_images::merge_pictures(&data, &recorded_run, &from_ids, &into_id)
        })
        .await
        .map_err(read_failed)?
        .map_err(|error| {
            ManageError::new(0, "", format!("Octo couldn't move the artist picture: {error}"))
        })?;
        let started = self
            .start_run(StartRun {
                kind: RunKind::Merge,
                label,
                by: by.to_string(),
                run_id: Some(picture_run.clone()),
                set: serde_json::to_value(&plan).unwrap_or(Value::Null),
                songs: read.songs.iter().map(|song| song.id.clone()).collect(),
                stamps: HashMap::new(),
            })
            .await;
        if started.is_err() {
            // No run took the picture move, so it is undone at once.
            let data = self.parts.data_dir.clone();
            let undone = tokio::task::spawn_blocking(move || {
                super::artist_images::put_back_merge(&data, &picture_run)
            })
            .await;
            if !matches!(undone, Ok(Ok(_))) {
                tracing::warn!("manage: a merge that did not start could not put its artist pictures back");
            }
        }
        started
    }

    /// `splitArtist`: a `split` run over `song_ids` that sets their artist to `name`, and their
    /// album artist when every present song of their album is in the split.
    pub async fn split_artist(
        &self,
        principal: &Principal,
        by: &str,
        song_ids: &[String],
        name: &str,
    ) -> Result<String, ManageError> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(ManageError::new(10, octo_code::BAD_PARAM, SPLIT_NO_NAME));
        }
        let mut ids: Vec<String> = song_ids
            .iter()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .collect();
        ids.sort();
        ids.dedup();
        if ids.is_empty() {
            return Err(ManageError::new(10, octo_code::BAD_PARAM, SPLIT_NO_SONGS));
        }
        if ids.len() > MOST_SPLIT {
            return Err(ManageError::new(
                10,
                octo_code::TOO_LARGE,
                "Select fewer than 5,000 at once, or send the selection in parts.",
            ));
        }
        let store = self.library()?;
        let libs = visible_libs(principal);
        let found = store
            .read(move |conn| {
                let mut songs = Vec::with_capacity(ids.len());
                for id in &ids {
                    match super::inspect::song_by_id(conn, id, &libs)? {
                        Some(song) if !song.missing => songs.push(song),
                        _ => return Ok(None),
                    }
                }
                let picked: BTreeSet<i64> = songs.iter().map(|song| song.sk).collect();
                let mut whole: Vec<i64> = Vec::new();
                let albums: BTreeSet<i64> = songs.iter().filter_map(|song| song.album_fk).collect();
                for ak in albums {
                    let mut statement =
                        conn.prepare("SELECT sk FROM song WHERE album_fk = ?1 AND missing_since IS NULL")?;
                    let present = statement
                        .query_map([ak], |row| row.get::<_, i64>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    if present.iter().all(|sk| picked.contains(sk)) {
                        whole.extend(present);
                    }
                }
                Ok(Some((songs, whole)))
            })
            .await
            .map_err(read_failed)?;
        let Some((songs, album_artist_sks)) = found else {
            return Err(ManageError::new(
                70,
                octo_code::NOT_FOUND,
                super::inspect::SONG_NOT_FOUND,
            ));
        };
        let plan = Plan::Split {
            name: name.clone(),
            album_artist_sks,
        };
        self.start_run(StartRun {
            kind: RunKind::Split,
            label: format!("Move to {name}"),
            by: by.to_string(),
            run_id: None,
            set: serde_json::to_value(&plan).unwrap_or(Value::Null),
            songs: songs.iter().map(|song| song.id.clone()).collect(),
            stamps: HashMap::new(),
        })
        .await
    }
}

/// Text for a run plan that could not be turned into JSON never happens: every field is plain.
#[cfg(test)]
pub(crate) fn plan_value(plan: &Plan) -> Value {
    serde_json::to_value(plan).expect("a plan is plain JSON")
}
