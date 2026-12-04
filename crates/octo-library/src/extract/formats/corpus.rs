//! The seeded mutation corpus: from each test file, truncated copies and copies with damaged
//! headers, sizes set to their largest or to 0, and damaged tails, the same on every run.

/// SplitMix64: a small generator whose sequence is fixed by its seed.
struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
}

/// FNV-1a of the file name, so each file's mutants differ.
fn seed_of(name: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// The mutants of one file: a label and the bytes.
pub(crate) fn mutants(name: &str, bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    let n = bytes.len();
    let mut out: Vec<(String, Vec<u8>)> = Vec::new();
    if n < 2 {
        return out;
    }
    let mut cuts = vec![n / 2, n * 3 / 4, n - 1, 64, 1024];
    if n > 256 {
        cuts.push(n - 128);
    }
    cuts.sort_unstable();
    cuts.dedup();
    for cut in cuts.into_iter().filter(|cut| *cut > 0 && *cut < n) {
        out.push((format!("cut{cut}"), bytes[..cut].to_vec()));
    }
    let mut rng = SplitMix(seed_of(name));
    let head = n.min(4096);
    for i in 0..8 {
        let mut copy = bytes.to_vec();
        for _ in 0..=rng.below(4) {
            let at = rng.below(head);
            copy[at] ^= (rng.below(255) + 1) as u8;
        }
        out.push((format!("flip{i}"), copy));
    }
    for i in 0..2 {
        let mut copy = bytes.to_vec();
        let at = n - 1 - rng.below(n.min(256));
        copy[at] ^= (rng.below(255) + 1) as u8;
        out.push((format!("tail{i}"), copy));
    }
    for i in 0..4 {
        let mut copy = bytes.to_vec();
        let at = rng.below(head.saturating_sub(4).max(1));
        let fill: &[u8] = if i % 2 == 0 {
            &[0xff, 0xff, 0xff, 0x7f]
        } else {
            &[0xff, 0xff, 0xff, 0xff]
        };
        for (k, byte) in fill.iter().enumerate() {
            if at + k < n {
                copy[at + k] = *byte;
            }
        }
        out.push((format!("big{i}"), copy));
    }
    for i in 0..2 {
        let mut copy = bytes.to_vec();
        let at = rng.below(head.saturating_sub(4).max(1));
        for k in 0..4 {
            if at + k < n {
                copy[at + k] = 0;
            }
        }
        out.push((format!("zero{i}"), copy));
    }
    out
}
