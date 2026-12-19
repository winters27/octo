//! What one outside song's row says of the song's next play for one caller, worked out in one
//! pass, and the shape a client's rows take.

use chrono::{DateTime, Utc};

use crate::soulseek::soulseek_metadata_service::ProvenIds;
use crate::soulseek::stream_facts::DeclaredStream;

/// What an outside song's row carries, for the play it would start now.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RowFacts {
    /// Separate names from the song's source or the video its next play starts.
    pub credited_artists: Vec<String>,
    /// The length the next play serves, in whole seconds: a held file's, the video's, or the
    /// catalog's while the lossless file a wait serves is not held yet.
    pub seconds: Option<i32>,
    /// The suffix, content type and bit rate the next play is declared with.
    pub declared: Option<DeclaredStream>,
    /// The byte count of what the next play serves, only when it is exactly known.
    pub size: Option<u64>,
    /// ReplayGain track gain in dB and its peak, of the audio the next play serves.
    pub gain: Option<(f64, Option<f64>)>,
    /// The catalog's length for this very track, for display and pick hints.
    pub catalog: Option<i32>,
    /// The measured tempo, rounded, of the version that plays.
    pub bpm: Option<u16>,
    /// The proven ids of the video that plays, while it is that video.
    pub proven: Option<ProvenIds>,
    /// When a value the row serves last changed.
    pub changed_at: Option<DateTime<Utc>>,
    /// What the row still lacks that a lookup could learn.
    pub wanted: FactsWanted,
    /// The row is declared as the lossless file a wait serves: flac, with no size.
    pub lossless_declared: bool,
}

/// The facts a row lacks that a lookup could learn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FactsWanted {
    pub size: bool,
    pub seconds: bool,
    pub loudness: bool,
}

impl FactsWanted {
    /// Whether anything is wanted.
    pub fn any(self) -> bool {
        self.size || self.seconds || self.loudness
    }
}

/// The shape a client's rows take: every field, the fields an app that reads no OpenSubsonic
/// extensions knows, or the few an app that reads nearly nothing needs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ServeShape {
    #[default]
    Full,
    Legacy,
    Minimal,
    /// Every field, and a `duration` on every song row Octo makes, 0 when no length is known:
    /// for an app that cannot start a song without a number there (Psysonic).
    NumericLength,
    /// Every field, and Octo's own rows carry the keys a library row does even when they have
    /// nothing to say: an outside song a `path` and a `created`, a song or album a `genre` (`""`
    /// when none is known). For an app that files rows under those keys and stops when one is
    /// missing (play:Sub, issue #219).
    FileFacts,
}

impl ServeShape {
    /// Whether rows keep every field (the full shape, with a numeric length or file facts or not).
    pub fn is_full(self) -> bool {
        matches!(
            self,
            ServeShape::Full | ServeShape::NumericLength | ServeShape::FileFacts
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_wanted_until_a_fact_is() {
        assert!(!FactsWanted::default().any());
        assert!(
            FactsWanted {
                seconds: true,
                ..Default::default()
            }
            .any()
        );
        assert_eq!(ServeShape::default(), ServeShape::Full);
        assert!(ServeShape::NumericLength.is_full() && ServeShape::Full.is_full());
        assert!(ServeShape::FileFacts.is_full());
        assert!(!ServeShape::Legacy.is_full() && !ServeShape::Minimal.is_full());
        assert_eq!(RowFacts::default().wanted, FactsWanted::default());
    }
}
