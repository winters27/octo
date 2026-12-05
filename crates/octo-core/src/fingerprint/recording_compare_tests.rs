//! Tests for the whole-print comparison: prints that are the same recording, one window that is not,
//! a steady error between the lines, and prints too short or too flat to read.

use super::*;

/// `n` items that change at every step, every bit of them as likely set as not (xorshift).
fn varied(seed: u32, n: usize) -> Vec<u32> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        })
        .collect()
}

/// `print` with the lowest `bits` bits of every item flipped: a steady `bits / 32` error.
fn noisy(print: &[u32], bits: u32) -> Vec<u32> {
    let mask = (1u32 << bits) - 1;
    print.iter().map(|item| item ^ mask).collect()
}

/// The window and step in items, as the module reads them.
#[test]
fn a_window_is_30_seconds_and_a_step_10() {
    assert_eq!(window_items(), 242);
    assert_eq!(step_items(), 81);
}

#[test]
fn the_same_windows_both_ways_are_the_same_recording() {
    let a = varied(1, 1200);
    assert_eq!(compare_recordings(&a, &a), RecordingCompare::Same { worst: 0.0 });
    // Another master: every window 3 bits in 32 away.
    let b = noisy(&a, 3);
    assert_eq!(
        compare_recordings(&a, &b),
        RecordingCompare::Same { worst: 0.09375 }
    );
    assert!(compare_recordings(&a, &b).is_same());
    assert!(compare_recordings(&b, &a).is_same());
}

#[test]
fn one_window_of_another_sound_differs() {
    let a = varied(1, 1200);
    let mut b = a.clone();
    b[400..700].copy_from_slice(&varied(9, 300));
    match compare_recordings(&a, &b) {
        RecordingCompare::Differs { worst } => assert!(worst >= MISMATCH_FROM, "{worst}"),
        other => panic!("{other:?}"),
    }
    assert!(!compare_recordings(&a, &b).is_same());
    // Another song altogether differs in every window.
    assert!(matches!(
        compare_recordings(&a, &varied(3, 1200)),
        RecordingCompare::Differs { .. }
    ));
}

#[test]
fn a_steady_error_between_the_lines_is_unclear() {
    let a = varied(1, 1200);
    // 10 bits in 32 is 0.3125: over the match line, under the mismatch line.
    assert_eq!(
        compare_recordings(&a, &noisy(&a, 10)),
        RecordingCompare::Unclear { worst: Some(0.3125) }
    );
}

#[test]
fn too_few_usable_windows_never_make_a_same_recording() {
    // 400 items hold two windows of 242 items, a step of 81 apart.
    let short = varied(1, 400);
    assert_eq!(
        compare_recordings(&short, &short),
        RecordingCompare::Unclear { worst: Some(0.0) }
    );
    // Shorter than one window, or too flat to read.
    let tiny = varied(2, 200);
    assert_eq!(
        compare_recordings(&tiny, &tiny),
        RecordingCompare::Unclear { worst: None }
    );
    let flat = [5u32; 1200];
    assert_eq!(
        compare_recordings(&flat, &flat),
        RecordingCompare::Unclear { worst: None }
    );
    // A short copy against a long one is not a same recording: the long print's windows past the short
    // one's end find no place to match, so some window reads as another take.
    let long = varied(1, 1200);
    match compare_recordings(&long, &long[..400]) {
        RecordingCompare::Differs { worst } => assert!(worst >= MISMATCH_FROM, "{worst}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_print_sounds_like_another_when_any_window_matches_it() {
    let a = varied(1, 1200);
    assert!(sounds_like(&a, &noisy(&a, 3)));
    assert_eq!(best_window(&a, &a), Some(0.0));
    // A copy with a changed middle still holds windows of the original.
    let mut b = a.clone();
    b[400..700].copy_from_slice(&varied(9, 300));
    assert!(sounds_like(&a, &b));
    // Another song, a print too short and a flat one do not.
    assert!(!sounds_like(&a, &varied(3, 1200)));
    assert!(!sounds_like(&varied(2, 200), &varied(2, 200)));
    assert!(!sounds_like(&[5u32; 1200], &[5u32; 1200]));
    assert_eq!(best_window(&[5u32; 1200], &a), None);
}
