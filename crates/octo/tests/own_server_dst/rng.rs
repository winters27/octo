//! Deterministic SplitMix64 PRNG, trace recorder, and temp-dir helper for Own-Server DST.

use std::path::PathBuf;

use tempfile::TempDir;

/// Fast, portable SplitMix64 PRNG so every seed replays identically across platforms and CPUs.
#[derive(Debug, Clone)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn gen_range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        (self.next_u64() as usize) % upper
    }

    pub fn gen_bool(&mut self, numerator: u64, denominator: u64) -> bool {
        if denominator == 0 {
            return false;
        }
        (self.next_u64() % denominator) < numerator
    }

    pub fn choose<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        if items.is_empty() {
            return None;
        }
        Some(&items[self.gen_range(items.len())])
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        if items.len() <= 1 {
            return;
        }
        for i in (1..items.len()).rev() {
            let j = self.gen_range(i + 1);
            items.swap(i, j);
        }
    }

    pub fn gen_slug(&mut self, prefix: &str) -> String {
        format!("{prefix}-{:08x}", (self.next_u64() & 0xffff_ffff) as u32)
    }

    pub fn gen_password(&mut self) -> String {
        format!("Pw!{:012x}", self.next_u64() & 0xffff_ffff_ffff)
    }

    pub fn gen_unicode_label(&mut self, prefix: &str) -> String {
        const EXTRAS: &[&str] = &[
            "Cafe",
            "Bjork",
            "Sigur Ros",
            "Ryuichi",
            "Motley",
            "Kestrel",
            "Nachtmusik",
            "Nocturne #9",
            "50% Pure",
            "Q&A Mix",
        ];
        let pick = self.choose(EXTRAS).copied().unwrap_or("Track");
        format!("{prefix} {pick} {:04x}", (self.next_u64() & 0xffff) as u16)
    }
}

/// Bounded trace recorder that prints an instant repro command when any DST invariant fails.
#[derive(Debug, Clone)]
pub struct TraceLog {
    scenario: &'static str,
    seed: u64,
    steps_hint: Option<usize>,
    steps: Vec<String>,
}

impl TraceLog {
    pub fn new(scenario: &'static str, seed: u64) -> Self {
        Self {
            scenario,
            seed,
            steps_hint: None,
            steps: Vec::with_capacity(64),
        }
    }

    pub fn with_steps(mut self, steps: usize) -> Self {
        self.steps_hint = Some(steps);
        self
    }

    pub fn record(&mut self, msg: impl Into<String>) {
        if self.steps.len() >= 120 {
            self.steps.remove(0);
        }
        self.steps.push(msg.into());
    }

    pub fn fail(&self, reason: impl AsRef<str>) -> ! {
        let mut history = String::new();
        for (i, line) in self.steps.iter().enumerate() {
            history.push_str(&format!("  [{i:03}] {line}\n"));
        }
        let steps_env = self
            .steps_hint
            .map(|n| format!("OCTO_DST_STEPS={n} "))
            .unwrap_or_default();
        panic!(
            "\n=== OWN-SERVER DST INVARIANT VIOLATION ===\n\
             Scenario : {}\n\
             Seed     : {}\n\
             Reason   : {}\n\
             Repro    : {}OCTO_DST_SEED={} OCTO_DST_SCENARIO={} cargo nextest run --test own_server_dst own_server_dst_marathon -- --ignored --nocapture\n\
             Trace:\n{}\
             ==========================================\n",
            self.scenario,
            self.seed,
            reason.as_ref(),
            steps_env,
            self.seed,
            self.scenario,
            history
        );
    }
}

/// Creates an isolated temp directory, honoring `OCTO_DST_TMPDIR` (e.g. `/dev/shm/octo-dst` on EPYC)
/// so marathon runs can choose tmpfs speed or real-ext4 fsync testing cleanly.
pub fn make_temp_dir(prefix: &str, seed: u64) -> TempDir {
    let base: PathBuf = std::env::var_os("OCTO_DST_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&base);
    tempfile::Builder::new()
        .prefix(&format!("octo-dst-{prefix}-{seed}-"))
        .tempdir_in(&base)
        .expect("create DST tempdir")
}
