//! The ffmpeg and fpcalc tools: loudness for ReplayGain, Chromaprint fingerprints, and the
//! spectrum check that tells a fake lossless file from a real one.
//!
//! Each one shells out to a binary that may be missing from a misbuilt image, and each one
//! degrades to "no opinion" when it is, latching the fact after one warning.

pub mod audio_fingerprinter;
pub mod integrity;
pub mod loudness_meter;
pub mod spectrum_analyzer;
pub mod vocal_detector;

pub(crate) mod dsp;
pub(crate) mod net_format;
mod tool;

pub use audio_fingerprinter::{AudioFingerprinter, FingerprintOutcome, FingerprintResult, RawFingerprint};
pub use integrity::{AudioIntegrity, IntegrityVerdict};
pub use loudness_meter::{ILoudnessMeter, Loudness, LoudnessMeter, ReplayGainTags};
pub use spectrum_analyzer::{SpectrumAnalyzer, SpectrumReport, SpectrumVerdict};
pub use vocal_detector::{
    BASS_NORM_TOLERANCE_DB, VOCAL_ABSENT_MAX, VOCAL_DROP_MIN, VOCAL_GAIN_MIN, VOCAL_MOD_DROP_RATIO,
    VOCAL_PRESENT_MIN, VOCAL_STRONG_MIN, VocalDetector, VocalDropComparison, VocalProfile, VocalVerdict,
    VocalWindow, WindowSource, analyze_stereo_pcm_windows, detect_vocal_drop, select_windows, verify_vocals,
};

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::OnceLock;

    use parking_lot::Mutex;

    /// Whether each of `programs` ("ffmpeg", "fpcalc") runs here. Where one does not, the test is
    /// to leave out what needs it: the reason is printed, or fails the test when
    /// `OCTO_TESTS_NEED_FFMPEG=1` (set on the gate).
    pub(crate) fn tools_ready(programs: &[&str]) -> bool {
        let Some(missing) = programs.iter().find(|program| !runs(program)) else {
            return true;
        };
        let needed = std::env::var("OCTO_TESTS_NEED_FFMPEG").is_ok_and(|value| value.trim() == "1");
        assert!(
            !needed,
            "{missing} is not on the PATH, and OCTO_TESTS_NEED_FFMPEG=1 needs it"
        );
        eprintln!("skipped: {missing} is not on the PATH");
        false
    }

    /// Whether `program` starts and answers its version, asked once per test run.
    fn runs(program: &str) -> bool {
        static ASKED: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
        *ASKED
            .get_or_init(Mutex::default)
            .lock()
            .entry(program.to_string())
            .or_insert_with(|| {
                Command::new(program)
                    .arg("-version")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
            })
    }

    /// Returns early from a test when ffmpeg is missing (see [`tools_ready`]).
    macro_rules! require_ffmpeg {
        () => {
            if !$crate::audio::test_support::tools_ready(&["ffmpeg"]) {
                return;
            }
        };
    }
    pub(crate) use require_ffmpeg;

    /// Runs `ffmpeg -y -nostdin -hide_banner -v error <arguments>` in `dir`, panicking with
    /// ffmpeg's own error when it fails (the fixture's `Run`).
    pub(crate) fn run_ffmpeg(dir: &Path, arguments: &str) {
        let output = Command::new("ffmpeg")
            .args(["-y", "-nostdin", "-hide_banner", "-v", "error"])
            .args(arguments.split_whitespace())
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()
            .expect("ffmpeg starts");
        assert!(
            output.status.success(),
            "ffmpeg {arguments}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
