//! Real audio made with ffmpeg for the tests, and what a test does where ffmpeg, ffprobe or fpcalc
//! is missing: it skips with the reason printed, or fails with it when `OCTO_TESTS_NEED_FFMPEG=1`
//! (set on the gate), so a test that needs real audio never passes there by skipping.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use parking_lot::Mutex;

/// Whether a missing tool fails the test instead of skipping it, by the setting's value.
fn missing_tool_fails(setting: Option<&str>) -> bool {
    setting.is_some_and(|value| value.trim() == "1")
}

/// Says why a test skips, or fails it with `why` when `OCTO_TESTS_NEED_FFMPEG=1`.
pub(crate) fn skip(why: &str) {
    skip_by(std::env::var("OCTO_TESTS_NEED_FFMPEG").ok().as_deref(), why);
}

fn skip_by(setting: Option<&str>, why: &str) {
    assert!(
        !missing_tool_fails(setting),
        "{why}, and OCTO_TESTS_NEED_FFMPEG=1 needs it"
    );
    eprintln!("skipped: {why}");
}

/// Whether each of `programs` ("ffmpeg", "ffprobe", "fpcalc") runs here. Where one does not, the
/// test is to return early: the reason is printed, or fails the test (see [`skip`]).
pub(crate) fn tools_ready(programs: &[&str]) -> bool {
    match programs.iter().find(|program| !runs(program)) {
        Some(missing) => {
            skip(&format!("{missing} is not on the PATH"));
            false
        }
        None => true,
    }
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

/// Makes `out` from ffmpeg's lavfi `source`, encoded as `format` says. False where ffmpeg is
/// missing or could not make it, for the test to return early (see [`skip`]).
pub(crate) fn make_audio(source: &str, format: &[&str], out: &Path) -> bool {
    if !tools_ready(&["ffmpeg"]) {
        return false;
    }
    match run_lavfi(source, format, out) {
        Ok(()) => true,
        Err(why) => {
            skip(&why);
            false
        }
    }
}

fn run_lavfi(source: &str, format: &[&str], out: &Path) -> Result<(), String> {
    let made = Command::new("ffmpeg")
        .args(["-y", "-nostdin", "-hide_banner", "-v", "error"])
        .args(["-f", "lavfi", "-i", source])
        .args(format)
        .arg(out)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("ffmpeg did not start: {error}"))?;
    if made.status.success() {
        return Ok(());
    }
    Err(format!(
        "ffmpeg could not make {}: {}",
        out.display(),
        String::from_utf8_lossy(&made.stderr).trim()
    ))
}

/// A fifth of a second of silence in the container `extension` names ("mp3", "flac", "m4a",
/// "ogg"), made once per test run and copied from there. None where ffmpeg is missing or could not
/// make it, for the test to return early (see [`skip`]).
pub(crate) fn audio(extension: &str) -> Option<Vec<u8>> {
    static MADE: OnceLock<Mutex<HashMap<String, Vec<u8>>>> = OnceLock::new();
    let made = MADE.get_or_init(Mutex::default);
    if let Some(bytes) = made.lock().get(extension) {
        return Some(bytes.clone());
    }
    let codec: &[&str] = match extension {
        "mp3" => &["-c:a", "libmp3lame", "-b:a", "64k"],
        "m4a" => &["-c:a", "aac", "-b:a", "64k"],
        "ogg" => &["-c:a", "libvorbis"],
        "webm" | "opus" => &["-c:a", "libopus", "-b:a", "64k"],
        _ => &[],
    };
    let dir = tempfile::tempdir().expect("a temp dir");
    let out = dir.path().join(format!("silence.{extension}"));
    let format = [&["-t", "0.2"], codec].concat();
    if !make_audio("anullsrc=r=44100:cl=mono", &format, &out) {
        return None;
    }
    let bytes = std::fs::read(&out).expect("the audio ffmpeg made");
    made.lock().insert(extension.to_string(), bytes.clone());
    Some(bytes)
}

/// [`audio`], returning early from the test where there is none.
macro_rules! audio_or_skip {
    ($extension:expr) => {
        match $crate::services::test_audio::audio($extension) {
            Some(bytes) => bytes,
            None => return,
        }
    };
}
pub(crate) use audio_or_skip;

#[cfg(test)]
mod tests {
    use super::{missing_tool_fails, skip_by};

    #[test]
    fn only_the_gates_setting_turns_a_skip_into_a_failure() {
        assert!(missing_tool_fails(Some("1")));
        assert!(missing_tool_fails(Some(" 1 ")));
        assert!(!missing_tool_fails(Some("0")));
        assert!(!missing_tool_fails(Some("")));
        assert!(!missing_tool_fails(None));
    }

    #[test]
    #[should_panic(expected = "fpcalc is not on the PATH, and OCTO_TESTS_NEED_FFMPEG=1 needs it")]
    fn on_the_gate_a_missing_tool_fails_the_test_and_names_the_tool() {
        skip_by(Some("1"), "fpcalc is not on the PATH");
    }
}
