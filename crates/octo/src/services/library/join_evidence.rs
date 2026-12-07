//! Octo's own album joins as the album rule reads them: what the edit journal knows of each join
//! (the song it was joined onto, and both files as the join left them), and whether the two files
//! still carry the album tags the join wrote.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use octo_core::library::generated_playlist_service::dotnet_ticks;
use octo_media::tags::kept_identity::KeptIdentityTags;
use parking_lot::Mutex;

use super::album_rule::{FileStamp, JoinRecord, JoinSource};
use super::library_tag_edits::TagEditJournal;
use super::stamp_written::{SECOND_TICKS, same_second};

/// How many of the newest joins are looked at.
const NEWEST: usize = 300;

/// Joins older than this are left alone: the evidence they gave has been taken.
const NEWER_THAN: TimeDelta = TimeDelta::days(30);

/// How many answers about the tags of two files are kept.
const MEMO_LIMIT: usize = 5_000;

type EqualKey = (String, FileStamp, FileStamp);

#[derive(Default)]
struct EqualMemo {
    map: HashMap<EqualKey, bool>,
    order: VecDeque<EqualKey>,
}

impl EqualMemo {
    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    fn get(&self, key: &EqualKey) -> Option<bool> {
        self.map.get(key).copied()
    }

    fn insert(&mut self, key: EqualKey, value: bool) {
        if self.map.insert(key.clone(), value).is_none() {
            self.order.push_back(key);
            while self.order.len() > MEMO_LIMIT {
                if let Some(oldest) = self.order.pop_front() {
                    self.map.remove(&oldest);
                }
            }
        }
    }
}

/// The edit journal's album joins, as the album rule's evidence reads them.
pub struct JournalJoins {
    journal: Arc<TagEditJournal>,
    /// Whether the album tags of the two files of one join were equal, by the join and the stamps
    /// the files carried: the tags are read once for a pair of files that does not change.
    equal: Mutex<EqualMemo>,
}

impl JournalJoins {
    pub fn new(journal: Arc<TagEditJournal>) -> Self {
        JournalJoins {
            journal,
            equal: Mutex::new(EqualMemo::default()),
        }
    }

    fn tags_equal(&self, key: EqualKey, lead: &str, target: &str) -> bool {
        if let Some(known) = self.equal.lock().get(&key) {
            return known;
        }
        let (Some(lead), Some(target)) = (
            KeptIdentityTags::read(Path::new(lead), None),
            KeptIdentityTags::read(Path::new(target), None),
        ) else {
            // A file that cannot be read now is asked again at the next read.
            return false;
        };
        // A tags-only join leaves each song its own release id, so the id is not compared.
        let equal = lead.album == target.album
            && lead.album_artist == target.album_artist
            && lead.album_artists == target.album_artists
            && lead.album_version == target.album_version
            && lead.release_date == target.release_date
            && lead.compilation == target.compilation;
        // Only cache once at least one full second has elapsed since both files' modification
        // times. An in-place padded tag rewrite within the same coarse filesystem mtime tick
        // (or right across a wall-clock second boundary) can leave both size and write_ticks
        // unchanged, which would otherwise serve a stale memo entry.
        let now_ticks = dotnet_ticks(Utc::now());
        if now_ticks >= key.1.write_ticks.saturating_add(SECOND_TICKS)
            && now_ticks >= key.2.write_ticks.saturating_add(SECOND_TICKS)
        {
            self.equal.lock().insert(key, equal);
        }
        equal
    }
}

/// A file's size and last write as the journal stamps it, or None when it cannot be looked at.
fn stamp_of(path: &str) -> Option<FileStamp> {
    let metadata = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    let write_ticks = metadata
        .modified()
        .map(|modified| dotnet_ticks(DateTime::<Utc>::from(modified)))
        .ok()?;
    Some(FileStamp {
        size: metadata.len() as i64,
        write_ticks,
    })
}

impl JoinSource for JournalJoins {
    fn joins(&self) -> Vec<JoinRecord> {
        let since = Utc::now() - NEWER_THAN;
        self.journal
            .recent_joins(NEWEST)
            .into_iter()
            .filter(|entry| entry.at_utc >= since)
            .filter_map(|entry| {
                let (lead_id, lead_path) = (entry.lead_id.clone()?, entry.lead_path.clone()?);
                let lead_stamp = FileStamp {
                    size: entry.lead_size,
                    write_ticks: entry.lead_write_ticks,
                };
                let target_stamp = FileStamp {
                    size: entry.size_after,
                    write_ticks: entry.write_ticks_after,
                };
                // The recorded stamps are compared at whole seconds; the tags are read again
                // whenever a file's exact time or size moved, even within that second.
                let carries = |now: Option<FileStamp>, stamp: FileStamp| {
                    now.is_some_and(|now| {
                        now.size == stamp.size && same_second(now.write_ticks, stamp.write_ticks)
                    })
                };
                let (lead_now, target_now) = (stamp_of(&lead_path), stamp_of(&entry.path));
                let holds = match (lead_now, target_now) {
                    (Some(lead_now), Some(target_now))
                        if carries(Some(lead_now), lead_stamp) && carries(Some(target_now), target_stamp) =>
                    {
                        self.tags_equal((entry.id.clone(), lead_now, target_now), &lead_path, &entry.path)
                    }
                    _ => false,
                };
                Some(JoinRecord {
                    entry_id: entry.id,
                    lead_id,
                    lead_stamp,
                    target_id: entry.navidrome_id,
                    target_stamp,
                    holds,
                })
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "join_evidence_tests.rs"]
mod tests;
