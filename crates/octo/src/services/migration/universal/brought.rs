//! The likes earlier runs of a move brought, so one a person took back in Octo since then stays
//! taken back when they move the same music again.

use std::collections::{HashMap, HashSet};

use rusqlite::params;

use crate::services::user_data::utc::utc_moment;
use crate::services::user_data::{ItemType, UserAnnotation, UserDataError, UserDataService};

const JOBS_LOOKED_AT: usize = 50;
const ON_A_SONG_HERE: &str = "here";
const ON_AN_OUTSIDE_SONG: &str = "outside";

/// Where a like was put.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Put {
    Here,
    Outside,
}

pub(super) struct Brought {
    source: &'static str,
    owner: String,
    noted: HashMap<(ItemType, String), Put>,
    /// When an Octo that kept no notes last moved this source for this person.
    older_move: Option<String>,
    fresh: HashMap<(ItemType, String), Put>,
}

fn kind_of(item_type: ItemType) -> &'static str {
    match item_type {
        ItemType::Song => "liked-song",
        ItemType::Album => "liked-album",
        ItemType::Artist => "liked-artist",
    }
}

impl Brought {
    pub async fn read(
        user_data: &UserDataService,
        source: &'static str,
        owner: &str,
    ) -> Result<Self, UserDataError> {
        let store = user_data.store().ensure_open().await?;
        let name = owner.to_string();
        let rows: Vec<(String, String, String)> = store
            .read(move |conn| {
                conn.prepare(
                    "SELECT kind, source_id, ours FROM moved_state
                     WHERE source_kind = ?1 AND owner = ?2
                       AND kind IN ('liked-song', 'liked-album', 'liked-artist')",
                )?
                .query_map(params![source, name], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect()
            })
            .await?;
        let mut noted = HashMap::new();
        for (kind, source_id, ours) in rows {
            let item_type = match kind.as_str() {
                "liked-album" => ItemType::Album,
                "liked-artist" => ItemType::Artist,
                _ => ItemType::Song,
            };
            let put = if ours == ON_AN_OUTSIDE_SONG {
                Put::Outside
            } else {
                Put::Here
            };
            noted.insert((item_type, source_id), put);
        }
        let older_move = if noted.is_empty() {
            user_data
                .list_migration_jobs(JOBS_LOOKED_AT)
                .await?
                .into_iter()
                .filter(|job| job.source_kind == source && was_for(job.report_json.as_deref(), owner))
                .map(|job| job.started_utc)
                .max()
        } else {
            None
        };
        Ok(Self {
            source,
            owner: owner.to_string(),
            noted,
            older_move,
            fresh: HashMap::new(),
        })
    }

    /// Whether an earlier run brought this like and the person took it back since. `held` is what
    /// Octo has on the item now, `liked` when the source says it was liked.
    pub fn taken_back(
        &self,
        item_type: ItemType,
        key: &str,
        held: Option<&UserAnnotation>,
        liked: Option<&str>,
    ) -> bool {
        match (self.noted.get(&(item_type, key.to_string())), held) {
            (Some(_), Some(held)) => !held.starred,
            (Some(put), None) => *put == Put::Outside,
            (None, Some(held)) => !held.starred && self.older_move_saw(liked),
            (None, None) => false,
        }
    }

    /// [`Self::taken_back`] for a song Octo only knows of, whose like is gone once taken back.
    pub fn taken_back_outside(&self, key: &str, still_liked: bool) -> bool {
        !still_liked && self.noted.get(&(ItemType::Song, key.to_string())) == Some(&Put::Outside)
    }

    fn older_move_saw(&self, liked: Option<&str>) -> bool {
        let Some(moved) = &self.older_move else {
            return false;
        };
        liked.is_none_or(|liked| utc_moment(liked) <= utc_moment(moved))
    }

    pub fn note(&mut self, item_type: ItemType, key: &str, put: Put) {
        self.fresh.insert((item_type, key.to_string()), put);
    }

    pub async fn save(self, user_data: &UserDataService) -> Result<(), UserDataError> {
        let Self {
            source,
            owner,
            noted,
            fresh,
            ..
        } = self;
        let changed: Vec<((ItemType, String), Put)> = fresh
            .into_iter()
            .filter(|(key, put)| noted.get(key) != Some(put))
            .collect();
        if changed.is_empty() {
            return Ok(());
        }
        let store = user_data.store().ensure_open().await?;
        store
            .write(move |tx| {
                let mut note = tx.prepare(
                    "INSERT INTO moved_state (source_kind, kind, owner, source_id, theirs, ours)
                     VALUES (?1, ?2, ?3, ?4, 'liked', ?5)
                     ON CONFLICT(source_kind, kind, owner, source_id) DO UPDATE SET ours = excluded.ours",
                )?;
                for ((item_type, key), put) in &changed {
                    let put = match put {
                        Put::Here => ON_A_SONG_HERE,
                        Put::Outside => ON_AN_OUTSIDE_SONG,
                    };
                    note.execute(params![source, kind_of(*item_type), owner, key, put])?;
                }
                Ok(())
            })
            .await?;
        Ok(())
    }
}

/// Whether a finished move's report names `owner` among the accounts it brought things to.
fn was_for(report: Option<&str>, owner: &str) -> bool {
    let Some(report) = report.and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok()) else {
        return false;
    };
    let names: HashSet<String> = report
        .get("targetUsername")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .split(", ")
        .map(str::to_lowercase)
        .collect();
    names.contains(&owner.to_lowercase())
}
