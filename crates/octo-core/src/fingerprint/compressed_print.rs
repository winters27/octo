//! A compressed Chromaprint fingerprint (what `fpcalc` prints and an AcoustID lookup sends) read
//! back into its raw items, the form two prints are compared in.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use crate::fingerprint::clip_check::{EDGE_ITEMS, MIN_CHANGING_SHARE, MIN_ITEMS};

/// The largest step between two set bits kept in the 3-bit stream; a step this size or larger
/// carries the rest in the 5-bit stream.
const MAX_NORMAL: u8 = 7;

/// The raw items of a compressed fingerprint (URL-safe base64, no padding, as `fpcalc` prints it).
/// None when the text is not one: bad base64, a header naming more items than its bits hold, or
/// bits past an item's 32.
pub fn decompress(print: &str) -> Option<Vec<u32>> {
    let bytes = URL_SAFE_NO_PAD.decode(print.trim()).ok()?;
    if bytes.len() < 4 {
        return None;
    }
    let count = (usize::from(bytes[1]) << 16) | (usize::from(bytes[2]) << 8) | usize::from(bytes[3]);
    let body = &bytes[4..];

    // The 3-bit stream holds each item's set bits as steps from the last one, and a 0 after each
    // item; it ends at the item count's last 0.
    let mut steps: Vec<u8> = Vec::new();
    let mut ends = 0;
    let mut exceptions = 0;
    if count > 0 {
        for at in 0..(body.len() * 8 / 3) {
            let step = bits_at(body, at * 3, 3);
            steps.push(step);
            if step == 0 {
                ends += 1;
                if ends == count {
                    break;
                }
            } else if step == MAX_NORMAL {
                exceptions += 1;
            }
        }
        if ends < count {
            return None;
        }
    }
    let rest = &body[(steps.len() * 3).div_ceil(8)..];
    if rest.len() * 8 < exceptions * 5 {
        return None;
    }
    for (exception, step) in steps.iter_mut().filter(|step| **step == MAX_NORMAL).enumerate() {
        *step += bits_at(rest, exception * 5, 5);
    }

    let mut items: Vec<u32> = Vec::with_capacity(count);
    let (mut value, mut bit) = (0u32, 0u32);
    for step in steps {
        if step == 0 {
            let item = items.last().map_or(value, |last| value ^ last);
            items.push(item);
            value = 0;
            bit = 0;
            continue;
        }
        bit += u32::from(step);
        if bit > 32 {
            return None;
        }
        value |= 1 << (bit - 1);
    }
    Some(items)
}

/// `width` bits starting at bit `from` of a little-endian bit stream.
fn bits_at(bytes: &[u8], from: usize, width: usize) -> u8 {
    let mut value = 0u8;
    for offset in 0..width {
        let at = from + offset;
        if (bytes[at / 8] >> (at % 8)) & 1 == 1 {
            value |= 1 << offset;
        }
    }
    value
}

const MAX_SHIFT_ITEMS: isize = 80;

pub fn bit_distance(a: &[u32], b: &[u32]) -> Option<f64> {
    let a_mid = trimmed_usable(a)?;
    let b_mid = trimmed_usable(b)?;
    let mut best: Option<f64> = None;
    for delta in -MAX_SHIFT_ITEMS..=MAX_SHIFT_ITEMS {
        let (a_start, b_start) = if delta >= 0 {
            (0usize, delta as usize)
        } else {
            ((-delta) as usize, 0usize)
        };
        if a_start >= a_mid.len() || b_start >= b_mid.len() {
            continue;
        }
        let overlap = (a_mid.len() - a_start).min(b_mid.len() - b_start);
        if overlap < MIN_ITEMS {
            continue;
        }
        let bits = differing_bits(
            &a_mid[a_start..a_start + overlap],
            &b_mid[b_start..b_start + overlap],
        );
        let dist = bits as f64 / (32 * overlap) as f64;
        if best.is_none_or(|prev| dist < prev) {
            best = Some(dist);
        }
    }
    best
}

fn trimmed_usable(items: &[u32]) -> Option<&[u32]> {
    let mid = items.get(EDGE_ITEMS..items.len().saturating_sub(EDGE_ITEMS))?;
    if mid.len() < MIN_ITEMS {
        return None;
    }
    let changed = mid.windows(2).filter(|pair| pair[0] != pair[1]).count();
    if (changed as f64) < MIN_CHANGING_SHARE * (mid.len() - 1) as f64 {
        return None;
    }
    Some(mid)
}

fn differing_bits(a: &[u32], b: &[u32]) -> u64 {
    let len = a.len().min(b.len());
    let mut bits = 0u64;
    let mut i = 0usize;
    while i < len {
        bits += u64::from((a[i] ^ b[i]).count_ones());
        i += 1;
    }
    bits
}

#[cfg(test)]
#[path = "compressed_print_tests.rs"]
mod tests;

#[cfg(test)]
mod bit_distance_tests {
    use super::*;

    fn synthetic_print(seed_init: u32, len: usize) -> Vec<u32> {
        let mut seed = seed_init;
        (0..len)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed
            })
            .collect()
    }

    #[test]
    fn identical_and_near_identical_prints_score_near_zero() {
        let a = synthetic_print(0x2545_f491, 200);
        assert_eq!(bit_distance(&a, &a), Some(0.0));

        let noisy: Vec<u32> = a.iter().map(|&item| item ^ 1).collect();
        let dist = bit_distance(&a, &noisy).expect("noisy distance");
        assert!((dist - 1.0 / 32.0).abs() < 1e-12, "dist {dist}");
    }

    #[test]
    fn shifted_print_within_window_matches_exactly() {
        let base = synthetic_print(0x9e37_79b9, 240);
        let prefix = synthetic_print(0x1357_9bdf, 35);
        let mut shifted_plus = prefix.clone();
        shifted_plus.extend_from_slice(&base[..205]);
        assert_eq!(bit_distance(&base, &shifted_plus), Some(0.0));
        assert_eq!(bit_distance(&shifted_plus, &base), Some(0.0));

        let mut shifted_far = synthetic_print(0x2468_ace1, 100);
        shifted_far.extend_from_slice(&base[..140]);
        let far_dist = bit_distance(&base, &shifted_far).expect("far shift distance");
        assert!(far_dist > 0.35, "far shift unexpectedly matched: {far_dist}");
    }

    #[test]
    fn inverted_and_unrelated_prints_score_high() {
        let a = synthetic_print(0x2545_f491, 200);
        let inverted: Vec<u32> = a.iter().map(|&item| !item).collect();
        let unrelated = synthetic_print(0x85eb_ca6b, 200);

        let inv_dist = bit_distance(&a, &inverted).expect("inverted distance");
        let unr_dist = bit_distance(&a, &unrelated).expect("unrelated distance");
        assert!(inv_dist > 0.35, "inverted distance too low: {inv_dist}");
        assert!(unr_dist > 0.35, "unrelated distance too low: {unr_dist}");
    }

    #[test]
    fn too_short_or_flat_prints_return_none() {
        let valid = synthetic_print(0x2545_f491, 200);
        let short = synthetic_print(0x2545_f491, MIN_ITEMS + 2 * EDGE_ITEMS - 1);
        let flat = vec![0x1234_5678u32; 200];

        assert_eq!(bit_distance(&short, &valid), None);
        assert_eq!(bit_distance(&valid, &short), None);
        assert_eq!(bit_distance(&flat, &valid), None);
        assert_eq!(bit_distance(&valid, &flat), None);
    }
}
