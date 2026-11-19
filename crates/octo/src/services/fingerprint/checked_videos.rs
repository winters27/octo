//! What the last final clip check of a person's song heart read of a video: a replay of that very
//! video while the note is fresh gives the same reading, so it is not checked again, and the
//! downloads row can say a replay will not change it. Written only where a song heart's gate is
//! built ([`crate::services::common::HeartGates::build_imitating`] with origin `Heart`), read by
//! the coordinator. In memory only: a restart forgets every note, and the next run checks once.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use octo_core::fingerprint::acoust_id_client::AcoustIdOutcome;
use octo_core::fingerprint::heart_gate::ClipReading;
use parking_lot::Mutex;

/// How long a note stays fresh.
pub const NOTE_DAYS: i64 = 7;
/// The most notes kept; past it the oldest go first (a note lost only loses a skip).
pub const MOST_NOTES: usize = 10_000;

/// What AcoustID answered for the print a final check read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckedAnswer {
    /// AcoustID was on and answered.
    Answered,
    /// AcoustID was off.
    Off,
    /// AcoustID could not read the print.
    Unreadable,
}

impl CheckedAnswer {
    /// The kind of `outcome`; None for a busy one, which no final check reads.
    pub fn of(outcome: &AcoustIdOutcome) -> Option<Self> {
        match outcome {
            AcoustIdOutcome::Answered(_) => Some(CheckedAnswer::Answered),
            AcoustIdOutcome::Off => Some(CheckedAnswer::Off),
            AcoustIdOutcome::Unreadable { .. } => Some(CheckedAnswer::Unreadable),
            AcoustIdOutcome::Busy => None,
        }
    }
}

/// Whose check a note is: the song as its gate names it, the person (trimmed, lower case), and
/// whether the record read was Octo's own imitation of a play (`made`) or their own play.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NoteKey {
    external_id: String,
    user: String,
    made: bool,
}

impl NoteKey {
    pub fn new(external_id: &str, user: &str, made: bool) -> Self {
        NoteKey {
            external_id: external_id.trim().to_string(),
            user: user.trim().to_lowercase(),
            made,
        }
    }
}

/// One final check: the video it read, what it read, AcoustID's answer, whether the shim named
/// the channel's links then, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedVideo {
    pub video: String,
    pub reading: ClipReading,
    pub answer: CheckedAnswer,
    pub shim_channels: bool,
    pub at: DateTime<Utc>,
}

/// What a note's freshness reads of how things stand now.
#[derive(Clone)]
pub struct CheckedFacts {
    /// Whether AcoustID is off now.
    pub acoust_id_off: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Whether the shim answers the channel's links now.
    pub shim_channels: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Whether the video (second) is still refused for the song's (first) hearts.
    pub refused: Arc<dyn Fn(&str, &str) -> bool + Send + Sync>,
}

/// The time the notes go by.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The notes of final clip checks, by whose check they are.
pub struct CheckedVideos {
    notes: Mutex<HashMap<NoteKey, CheckedVideo>>,
    facts: CheckedFacts,
    clock: Mutex<Clock>,
}

impl CheckedVideos {
    pub fn new(facts: CheckedFacts) -> Self {
        CheckedVideos {
            notes: Mutex::new(HashMap::new()),
            facts,
            clock: Mutex::new(Arc::new(Utc::now)),
        }
    }

    /// Notes going by AcoustID on, a shim that names the channel's links, and nothing refused.
    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self::new(CheckedFacts {
            acoust_id_off: Arc::new(|| false),
            shim_channels: Arc::new(|| true),
            refused: Arc::new(|_, _| false),
        })
    }

    /// The notes go by `clock` from now on.
    #[cfg(test)]
    pub fn set_clock(&self, clock: Clock) {
        *self.clock.lock() = clock;
    }

    /// The time the notes go by now: what a check noted now is stamped with.
    pub fn now(&self) -> DateTime<Utc> {
        (self.clock.lock().clone())()
    }

    /// Keeps `checked` as the note of `key`, in place of any before it. Once [`MOST_NOTES`] are
    /// kept, notes past [`NOTE_DAYS`] go first, then the oldest until there is room.
    pub fn note(&self, key: NoteKey, checked: CheckedVideo) {
        let now = self.now();
        let mut notes = self.notes.lock();
        notes.remove(&key);
        if notes.len() >= MOST_NOTES {
            notes.retain(|_, kept| !aged_out(kept, now));
        }
        while notes.len() >= MOST_NOTES {
            let Some(oldest) = notes
                .iter()
                .min_by_key(|(_, kept)| kept.at)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            notes.remove(&oldest);
        }
        notes.insert(key, checked);
    }

    /// The note of `key` goes: a later check of the video could not tell for good.
    pub fn forget(&self, key: &NoteKey) {
        self.notes.lock().remove(key);
    }

    /// The note of `key` while it still holds, the one freshness both the replay skip and the
    /// downloads line read: under [`NOTE_DAYS`] old and not from the future; one read with
    /// AcoustID off only while it still is; one read while the shim named no channel links only
    /// while it still names none; and another song or take only while its video is still refused
    /// for the song's hearts. A note past its days goes.
    pub fn fresh(&self, key: &NoteKey) -> Option<CheckedVideo> {
        let now = self.now();
        let checked = {
            let mut notes = self.notes.lock();
            let kept = notes.get(key)?;
            if aged_out(kept, now) {
                notes.remove(key);
                return None;
            }
            kept.clone()
        };
        if checked.at > now {
            return None;
        }
        if checked.answer == CheckedAnswer::Off && !(self.facts.acoust_id_off)() {
            return None;
        }
        if !checked.shim_channels && (self.facts.shim_channels)() {
            return None;
        }
        if checked.reading == ClipReading::AnotherSongOrTake
            && !(self.facts.refused)(&key.external_id, &checked.video)
        {
            return None;
        }
        Some(checked)
    }

    /// How many notes are kept.
    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.notes.lock().len()
    }
}

/// Whether a note is [`NOTE_DAYS`] old or more.
fn aged_out(checked: &CheckedVideo, now: DateTime<Utc>) -> bool {
    now.signed_duration_since(checked.at) >= TimeDelta::days(NOTE_DAYS)
}

#[cfg(test)]
#[path = "checked_videos_tests.rs"]
mod tests;
