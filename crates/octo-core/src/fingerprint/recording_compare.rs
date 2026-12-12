//! Whether two whole prints are the same recording, window by window, and whether one sounds like
//! the other anywhere: for a file compared with the copy a library already holds.
//!
//! Each 30 s window of one print, taken every 10 s, is slid over the whole of the other with
//! [`clip_check::slide`], both ways. A same recording reads at most [`MATCH_AT_MOST`] in every window;
//! another song or another take reads [`MISMATCH_FROM`] or more in some window; a changed verse or a
//! different master sits between.

use crate::fingerprint::clip_check::{self, ITEM_SECONDS, MATCH_AT_MOST, MISMATCH_FROM};

/// The length of one window, in seconds.
pub const WINDOW_SECONDS: f64 = 30.0;
/// The distance between the starts of two windows, in seconds.
pub const STEP_SECONDS: f64 = 10.0;
/// The fewest usable windows each way a same recording needs. A window is usable when the clip check
/// can read it.
pub const MIN_USABLE_WINDOWS: usize = 3;

/// What comparing two whole prints found. `worst` is the highest share of differing bits over every
/// usable window both ways.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RecordingCompare {
    /// Every usable window reads as the other print, at least [`MIN_USABLE_WINDOWS`] each way.
    Same { worst: f64 },
    /// Some window reads as another song or another take.
    Differs { worst: f64 },
    /// Between the lines, or too few usable windows to say. `worst` is None when no window was
    /// usable.
    Unclear { worst: Option<f64> },
}

impl RecordingCompare {
    /// Whether the prints are the same recording.
    pub fn is_same(&self) -> bool {
        matches!(self, RecordingCompare::Same { .. })
    }
}

fn window_items() -> usize {
    (WINDOW_SECONDS / ITEM_SECONDS).round() as usize
}

fn step_items() -> usize {
    (STEP_SECONDS / ITEM_SECONDS).round() as usize
}

/// The best-place error of every usable window of `from` over the whole of `to`.
fn window_errors(from: &[u32], to: &[u32]) -> Vec<f64> {
    let len = window_items();
    let step = step_items();
    let mut errors = Vec::new();
    let mut start = 0;
    while start + len <= from.len() {
        if let Some(score) = clip_check::slide(&from[start..start + len], to) {
            errors.push(score.bit_error);
        }
        start += step;
    }
    errors
}

/// Compares two whole raw prints window by window, both ways. Another song or take in any window
/// wins over everything: a copy with a changed verse is not the same recording.
pub fn compare_recordings(a: &[u32], b: &[u32]) -> RecordingCompare {
    let forward = window_errors(a, b);
    let backward = window_errors(b, a);
    let worst = forward.iter().chain(&backward).copied().reduce(f64::max);
    match worst {
        Some(worst) if worst >= MISMATCH_FROM => RecordingCompare::Differs { worst },
        Some(worst)
            if worst <= MATCH_AT_MOST
                && forward.len() >= MIN_USABLE_WINDOWS
                && backward.len() >= MIN_USABLE_WINDOWS =>
        {
            RecordingCompare::Same { worst }
        }
        worst => RecordingCompare::Unclear { worst },
    }
}

/// The lowest share of differing bits any window of either print reaches against the other print:
/// how close the two come anywhere. None when either print has no usable window.
pub fn best_window(a: &[u32], b: &[u32]) -> Option<f64> {
    let forward = window_errors(a, b);
    let backward = window_errors(b, a);
    if forward.is_empty() || backward.is_empty() {
        return None;
    }
    forward.into_iter().chain(backward).reduce(f64::min)
}

/// Whether some window of either print sounds like the other print: its best window is at most
/// [`MATCH_AT_MOST`]. The copy a person said was the wrong song is such a sound.
pub fn sounds_like(a: &[u32], b: &[u32]) -> bool {
    best_window(a, b).is_some_and(|best| best <= MATCH_AT_MOST)
}

#[cfg(test)]
#[path = "recording_compare_tests.rs"]
mod tests;
