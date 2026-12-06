//! A person's album hearts on disk, `album-hearts.json`: one record from the star until the chain
//! that fetches the album has run every source (or the person took the heart back), so a restart
//! finds each heart whose chain did not finish and starts it again. A record keeps what a chain
//! needs that nothing else keeps: whether its songs are starred where they land, since when a
//! Soulseek outage has been waited out, and what the id registry knew of the album.
//!
//! Numbers are unique per store and never reused, so a chain's end removes only its own record.
//! The file also keeps when it was first written, which tells a hold that was filed before album
//! hearts were saved (an old hold) from the hold of a heart that was taken back.
//!
//! Lock order: the store's one lock is taken last. Nothing else is locked while it is held, and
//! the store never takes another lock.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use octo_core::common::dotnet::eq_ignore_case;
use octo_core::json::datetime;
use octo_core::soulseek::SoulseekRouting;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::services::family::store_file;
use crate::services::soulseek::ExternalIdRegistry;
use crate::services::state_file;

/// The words the store's messages name it by.
const AREA: &str = "Album hearts";

/// One person's heart of one album.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AlbumHeart {
    /// The record's own number, never reused.
    pub number: u64,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub user: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub provider: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub album_id: String,
    /// Whether the songs the album brings are starred for the person where they land.
    pub star: bool,
    /// Since when a Soulseek outage has been waited out for this heart, while it is.
    #[serde(with = "datetime::utc_option", skip_serializing_if = "Option::is_none")]
    pub outage_since_utc: Option<DateTime<Utc>>,
    /// What the id registry knew of the album when it was hearted, so an empty registry after a
    /// restart still finds it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<SoulseekRouting>,
}

impl Default for AlbumHeart {
    fn default() -> Self {
        AlbumHeart {
            number: 0,
            user: String::new(),
            provider: String::new(),
            album_id: String::new(),
            star: true,
            outage_since_utc: None,
            catalog: None,
        }
    }
}

impl AlbumHeart {
    /// `user`'s heart of the album, its songs starred, with no number yet ([`AlbumHeartStore::add`]
    /// gives it one).
    pub fn new(user: &str, provider: &str, album_id: &str) -> Self {
        AlbumHeart {
            user: user.trim().to_string(),
            provider: provider.to_string(),
            album_id: album_id.to_string(),
            ..Default::default()
        }
    }

    /// Whether this is `user`'s heart of the album.
    pub fn is(&self, user: &str, provider: &str, album_id: &str) -> bool {
        eq_ignore_case(&self.user, user.trim()) && self.provider == provider && self.album_id == album_id
    }
}

/// `album-hearts.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct HeartsFile {
    /// The last number handed out.
    next: u64,
    /// When the first record was written.
    #[serde(with = "datetime::utc_option", skip_serializing_if = "Option::is_none")]
    first_written_utc: Option<DateTime<Utc>>,
    #[serde(deserialize_with = "state_file::null_as_default")]
    hearts: Vec<AlbumHeart>,
}

/// The saved album hearts.
pub struct AlbumHeartStore {
    path: Option<PathBuf>,
    state: Mutex<HeartsFile>,
    /// Held by a write of the file, so writes go out in order.
    saving: Mutex<()>,
}

impl AlbumHeartStore {
    /// The store kept at `path` (loaded now), or in memory only without one. A file that cannot
    /// be read is kept aside ([`store_file::load_in`]) and the store starts empty.
    pub fn new(path: Option<PathBuf>) -> Self {
        let path = path.filter(|path| !path.as_os_str().to_string_lossy().trim().is_empty());
        let (mut file, _) = store_file::load_in::<HeartsFile>(path.as_deref(), AREA);
        file.hearts
            .retain(|heart| !heart.user.trim().is_empty() && !heart.album_id.is_empty());
        file.next = file
            .hearts
            .iter()
            .map(|heart| heart.number)
            .fold(file.next, u64::max);
        AlbumHeartStore {
            path,
            state: Mutex::new(file),
            saving: Mutex::new(()),
        }
    }

    /// Every saved heart, oldest first.
    pub fn records(&self) -> Vec<AlbumHeart> {
        self.state.lock().hearts.clone()
    }

    /// Number of saved album hearts currently kept.
    pub fn len(&self) -> usize {
        self.state.lock().hearts.len()
    }

    /// Whether no album hearts are currently saved.
    pub fn is_empty(&self) -> bool {
        self.state.lock().hearts.is_empty()
    }

    /// On-disk path backing this store, if persisted.
    pub fn path(&self) -> Option<&std::path::Path> {
        self.path.as_deref()
    }

    /// The heart saved under `number`, while it is.
    pub fn get(&self, number: u64) -> Option<AlbumHeart> {
        self.state
            .lock()
            .hearts
            .iter()
            .find(|heart| heart.number == number)
            .cloned()
    }

    /// `user`'s hearts of the album, oldest first.
    pub fn of_person_album(&self, user: &str, provider: &str, album_id: &str) -> Vec<AlbumHeart> {
        self.state
            .lock()
            .hearts
            .iter()
            .filter(|heart| heart.is(user, provider, album_id))
            .cloned()
            .collect()
    }

    /// Every heart of `user`.
    pub fn of_person(&self, user: &str) -> Vec<AlbumHeart> {
        self.state
            .lock()
            .hearts
            .iter()
            .filter(|heart| eq_ignore_case(&heart.user, user.trim()))
            .cloned()
            .collect()
    }

    /// Whether anybody has a saved heart of the album.
    pub fn any_of_album(&self, provider: &str, album_id: &str) -> bool {
        self.state
            .lock()
            .hearts
            .iter()
            .any(|heart| heart.provider == provider && heart.album_id == album_id)
    }

    /// When the first record was written; None while nothing ever was.
    pub fn first_written_utc(&self) -> Option<DateTime<Utc>> {
        self.state.lock().first_written_utc
    }

    /// Saves `heart` under a number of its own and answers it. A seed file from before a restart
    /// is written the same way.
    pub fn add(&self, mut heart: AlbumHeart) -> u64 {
        let number = {
            let mut state = self.state.lock();
            state.next += 1;
            heart.number = state.next;
            state.first_written_utc.get_or_insert_with(Utc::now);
            state.hearts.push(heart);
            state.next
        };
        self.save();
        number
    }

    /// Ends the record `number`. Whether it was there.
    pub fn remove(&self, number: u64) -> bool {
        let removed = {
            let mut state = self.state.lock();
            let before = state.hearts.len();
            state.hearts.retain(|heart| heart.number != number);
            before != state.hearts.len()
        };
        if removed {
            self.save();
        }
        removed
    }

    /// Ends every record of `user`'s heart of the album. How many were there.
    pub fn remove_person_album(&self, user: &str, provider: &str, album_id: &str) -> usize {
        self.remove_where(|heart| heart.is(user, provider, album_id))
    }

    /// Ends every record of `user`. How many were there.
    pub fn remove_person(&self, user: &str) -> usize {
        self.remove_where(|heart| eq_ignore_case(&heart.user, user.trim()))
    }

    fn remove_where(&self, gone: impl Fn(&AlbumHeart) -> bool) -> usize {
        let removed = {
            let mut state = self.state.lock();
            let before = state.hearts.len();
            state.hearts.retain(|heart| !gone(heart));
            before - state.hearts.len()
        };
        if removed > 0 {
            self.save();
        }
        removed
    }

    /// Notes that the heart `number` waits out a Soulseek outage that began at `since`, or (None)
    /// that its wait ended. A wait already noted keeps its first start.
    pub fn set_outage(&self, number: u64, since: Option<DateTime<Utc>>) {
        let changed = {
            let mut state = self.state.lock();
            let Some(heart) = state.hearts.iter_mut().find(|heart| heart.number == number) else {
                return;
            };
            let next = match (heart.outage_since_utc, since) {
                (Some(known), Some(_)) => Some(known),
                (_, since) => since,
            };
            let changed = heart.outage_since_utc != next;
            heart.outage_since_utc = next;
            changed
        };
        if changed {
            self.save();
        }
    }

    /// Puts the album of every saved heart that kept what the registry knew of it back into
    /// `registry`, under its own id.
    pub fn restore_into(&self, registry: &ExternalIdRegistry) {
        for heart in self.records() {
            if let Some(catalog) = heart.catalog {
                registry.restore_as(&heart.album_id, catalog);
            }
        }
    }

    fn save(&self) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let _ = store_file::try_save_with(Some(path), &self.saving, AREA, || self.state.lock().clone());
    }
}

#[cfg(test)]
#[path = "album_heart_store_tests.rs"]
mod tests;
