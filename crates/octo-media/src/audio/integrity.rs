use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tracing::warn;

use super::tool;

const MAX_INTEGRITY_STDOUT_BYTES: usize = 1024 * 1024;

/// How far before its stated end [`AudioIntegrity::check_to_stated_end`] stops. The length is
/// rounded to a second and ffmpeg reads ahead of what it plays, so a stop closer to the end
/// could still meet what follows it.
const UNCHECKED_END_SECONDS: f64 = 3.0;

/// What ffmpeg says when the disk or the machine failed it, not the file.
const NOT_THE_FILE: [&str; 4] = [
    "Input/output error",
    "Stale file handle",
    "Permission denied",
    "Cannot allocate memory",
];

#[derive(Debug, Clone, PartialEq)]
pub enum IntegrityVerdict {
    Clean {
        decoded_seconds: f64,
        elapsed_ms: u64,
    },
    Corrupt {
        reason: String,
        decode_errors: usize,
        decoded_seconds: f64,
    },
    Inconclusive(String),
}

#[derive(Debug)]
pub struct AudioIntegrity {
    program: String,
    timeout: Duration,
    binary_missing: AtomicBool,
}

impl Default for AudioIntegrity {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioIntegrity {
    pub fn new() -> Self {
        Self::with_config("ffmpeg", Duration::from_secs(15))
    }

    pub fn with_config(program: impl Into<String>, timeout: Duration) -> Self {
        Self {
            program: program.into(),
            timeout,
            binary_missing: AtomicBool::new(false),
        }
    }

    pub async fn check(&self, path: &Path, expected_duration_s: Option<f64>) -> IntegrityVerdict {
        self.decode(path, expected_duration_s, false).await
    }

    /// [`Self::check`] by the length the file itself states, stopping just before that end. Some
    /// files have old bytes left after their last frame; they are decode errors to ffmpeg, though
    /// the whole song is there and plays.
    pub async fn check_to_stated_end(&self, path: &Path, stated_seconds: Option<f64>) -> IntegrityVerdict {
        let stop_at = stated_seconds
            .map(|stated| stated - UNCHECKED_END_SECONDS)
            .filter(|&stop| stop > 0.0);
        self.decode(path, stop_at, true).await
    }

    async fn decode(
        &self,
        path: &Path,
        expected_duration_s: Option<f64>,
        stop_there: bool,
    ) -> IntegrityVerdict {
        if self.binary_missing.load(Ordering::Relaxed) {
            return IntegrityVerdict::Inconclusive(format!("{} is not available", self.program));
        }

        let started = Instant::now();
        let deadline = tokio::time::Instant::now() + self.timeout;
        let permit = match tokio::time::timeout_at(deadline, tool::dsp_decode_semaphore().acquire()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => return IntegrityVerdict::Inconclusive("integrity decoder semaphore closed".into()),
            Err(_) => return IntegrityVerdict::Inconclusive("audio integrity check timed out".into()),
        };

        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            return IntegrityVerdict::Inconclusive("audio integrity check timed out".into());
        };
        if remaining.is_zero() {
            return IntegrityVerdict::Inconclusive("audio integrity check timed out".into());
        }

        let path_text = path.to_string_lossy();
        let stop_text = expected_duration_s
            .filter(|_| stop_there)
            .map(|stop| stop.to_string());
        let mut arguments = vec!["-nostdin", "-hide_banner", "-v", "error", "-xerror"];
        if stop_there {
            // ffmpeg 6.1 can say nothing of a damaged FLAC frame when it decodes on several threads.
            arguments.extend(["-threads", "1"]);
        }
        arguments.extend([
            "-err_detect",
            "+crccheck+bitstream+buffer",
            "-i",
            &path_text,
            "-map",
            "0:a:0",
            "-vn",
        ]);
        if let Some(stop) = &stop_text {
            arguments.extend(["-t", stop]);
        }
        arguments.extend(["-progress", "pipe:1", "-f", "null", "-"]);
        let mut child = match tool::spawn(&self.program, &arguments) {
            Ok(child) => child,
            Err(error) => {
                self.binary_missing.store(true, Ordering::Relaxed);
                warn!(
                    "{} is not available for audio integrity checks: {error}",
                    self.program
                );
                return IntegrityVerdict::Inconclusive(format!("{} is not available: {error}", self.program));
            }
        };

        let run = match tokio::time::timeout(
            remaining,
            tool::collect_capped(&mut child, MAX_INTEGRITY_STDOUT_BYTES, tool::MAX_STDERR_BYTES),
        )
        .await
        {
            Ok(Ok(run)) => run,
            Ok(Err(error)) => {
                tool::kill(&mut child).await;
                warn!("audio integrity check of {} failed: {error}", path.display());
                return IntegrityVerdict::Inconclusive(format!("audio integrity check failed: {error}"));
            }
            Err(_) => {
                tool::kill(&mut child).await;
                warn!("audio integrity check of {} timed out", path.display());
                return IntegrityVerdict::Inconclusive("audio integrity check timed out".into());
            }
        };

        let stdout_text = String::from_utf8_lossy(&run.stdout);
        let decoded_seconds = parse_decoded_seconds(&stdout_text);
        let errors = error_lines(&run.stderr);
        if let Some(line) = not_the_file(&errors) {
            return IntegrityVerdict::Inconclusive(line.to_string());
        }
        // ffmpeg names what it could not read. One that failed without a word was likely
        // killed (out of memory, a shutdown), which says nothing of the file.
        if run.exit_code != 0 && errors.is_empty() {
            return IntegrityVerdict::Inconclusive(format!("ffmpeg ended with status {}", run.exit_code));
        }
        // A cover or a tag it cannot read is an error to ffmpeg too, said as the file is opened.
        let of_opening = if run.exit_code == 0 && !errors.is_empty() {
            match tokio::time::timeout_at(deadline, self.errors_of_opening(&path_text)).await {
                Ok(Ok(count)) => count,
                Ok(Err(error)) => {
                    return IntegrityVerdict::Inconclusive(format!("audio integrity check failed: {error}"));
                }
                Err(_) => return IntegrityVerdict::Inconclusive("audio integrity check timed out".into()),
            }
        } else {
            0
        };
        drop(permit);
        let decode_errors = errors.len().saturating_sub(of_opening);
        let first_error = errors.get(of_opening).map(|line| (*line).to_string());

        let duration_mismatch = expected_duration_s
            .filter(|&exp| exp > 10.0 && (decoded_seconds - exp).abs() > (exp * 0.05).clamp(2.5, 10.0));

        if run.exit_code != 0 || decode_errors > 0 || duration_mismatch.is_some() {
            let reason = if let Some(error) = first_error {
                error
            } else if let Some(expected) = duration_mismatch {
                format!(
                    "decoded duration {:.2}s did not match expected {:.2}s",
                    decoded_seconds, expected
                )
            } else {
                "audio stream failed integrity verification".into()
            };
            return IntegrityVerdict::Corrupt {
                reason,
                decode_errors,
                decoded_seconds,
            };
        }

        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        IntegrityVerdict::Clean {
            decoded_seconds,
            elapsed_ms,
        }
    }

    /// How many errors ffmpeg reports of the file with none of its audio decoded.
    async fn errors_of_opening(&self, path: &str) -> std::io::Result<usize> {
        let arguments = [
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-i",
            path,
            "-map",
            "0:a:0",
            "-c",
            "copy",
            "-t",
            "0",
            "-f",
            "null",
            "-",
        ];
        let mut child = tool::spawn(&self.program, &arguments)?;
        let run = tool::collect_capped(&mut child, 0, tool::MAX_STDERR_BYTES).await?;
        let errors = error_lines(&run.stderr);
        // A run that failed counted nothing, and its zero would blame the file.
        if let Some(line) = not_the_file(&errors) {
            return Err(std::io::Error::other(line.to_string()));
        }
        if run.exit_code != 0 {
            return Err(std::io::Error::other(format!(
                "ffmpeg ended with status {} opening the file",
                run.exit_code
            )));
        }
        Ok(errors.len())
    }
}

fn not_the_file<'a>(errors: &[&'a str]) -> Option<&'a str> {
    errors
        .iter()
        .copied()
        .find(|line| NOT_THE_FILE.iter().any(|words| line.contains(words)))
}

fn error_lines(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect()
}

fn parse_decoded_seconds(stdout: &str) -> f64 {
    let mut max_us: Option<i64> = None;
    for line in stdout.lines() {
        if let Some(raw) = line.trim().strip_prefix("out_time_us=")
            && let Ok(us) = raw.trim().parse::<i64>()
            && us >= 0
        {
            max_us = Some(max_us.map_or(us, |prev| prev.max(us)));
        }
    }
    max_us.map_or(0.0, |us| us as f64 / 1_000_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::test_support::{require_ffmpeg, run_ffmpeg};

    #[test]
    fn parse_progress_reads_max_out_time_us() {
        let sample = "\
out_time_us=N/A
out_time_us=4500000
out_time_us=12050000
out_time_us=11900000
progress=end
";
        let decoded = parse_decoded_seconds(sample);
        assert!((decoded - 12.05).abs() < 1e-6, "decoded {decoded}");
        assert_eq!(parse_decoded_seconds("progress=end\n"), 0.0);
    }

    #[tokio::test]
    async fn rejects_truncated_and_corrupt_ignores_cover_art() {
        require_ffmpeg!();
        let dir = tempfile::tempdir().expect("temp dir");
        run_ffmpeg(
            dir.path(),
            "-f lavfi -i anoisesrc=color=pink:duration=12:sample_rate=44100:amplitude=0.3 -c:a flac -sample_fmt s16 clean.flac",
        );
        run_ffmpeg(
            dir.path(),
            "-f lavfi -i color=c=blue:s=64x64:d=1 -frames:v 1 cover.jpg",
        );
        run_ffmpeg(
            dir.path(),
            "-i clean.flac -i cover.jpg -map 0:a -map 1:v -c:a copy -c:v copy -disposition:v:0 attached_pic with_cover.flac",
        );
        run_ffmpeg(
            dir.path(),
            "-f lavfi -i anoisesrc=color=pink:duration=5:sample_rate=44100:amplitude=0.3 -c:a flac -sample_fmt s16 short.flac",
        );

        let checker = AudioIntegrity::new();
        let cover_verdict = checker
            .check(&dir.path().join("with_cover.flac"), Some(12.0))
            .await;
        match cover_verdict {
            IntegrityVerdict::Clean { decoded_seconds, .. } => {
                assert!(
                    (decoded_seconds - 12.0).abs() < 0.5,
                    "unexpected decoded seconds: {decoded_seconds}"
                );
            }
            other => panic!("expected Clean for valid audio with cover art, got {other:?}"),
        }

        let clean_bytes = std::fs::read(dir.path().join("clean.flac")).expect("read clean flac");
        let truncated_path = dir.path().join("truncated.flac");
        std::fs::write(&truncated_path, &clean_bytes[..clean_bytes.len() / 2]).expect("write truncated");
        let truncated_verdict = checker.check(&truncated_path, Some(12.0)).await;
        assert!(
            matches!(truncated_verdict, IntegrityVerdict::Corrupt { .. }),
            "expected Corrupt for truncated flac, got {truncated_verdict:?}"
        );

        let mut corrupt_bytes = clean_bytes;
        let start = (corrupt_bytes.len() * 7) / 10;
        let end = corrupt_bytes.len().saturating_sub(64).max(start);
        for byte in &mut corrupt_bytes[start..end] {
            *byte ^= 0xFF;
        }
        let corrupt_path = dir.path().join("corrupt.flac");
        std::fs::write(&corrupt_path, &corrupt_bytes).expect("write corrupt");
        let corrupt_verdict = checker.check(&corrupt_path, None).await;
        match corrupt_verdict {
            IntegrityVerdict::Corrupt { decode_errors, .. } => {
                assert!(decode_errors > 0, "expected decode errors for corrupt frames");
            }
            other => panic!("expected Corrupt for corrupt flac, got {other:?}"),
        }

        let mismatch_verdict = checker.check(&dir.path().join("short.flac"), Some(15.0)).await;
        match mismatch_verdict {
            IntegrityVerdict::Corrupt {
                decode_errors,
                decoded_seconds,
                ..
            } => {
                assert_eq!(decode_errors, 0);
                assert!((decoded_seconds - 5.0).abs() < 0.5);
            }
            other => panic!("expected Corrupt for duration mismatch, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn bytes_left_after_the_stated_end_are_not_damage_but_damage_before_it_is() {
        require_ffmpeg!();
        let dir = tempfile::tempdir().expect("temp dir");
        run_ffmpeg(
            dir.path(),
            "-f lavfi -i anoisesrc=color=pink:duration=30:sample_rate=44100:amplitude=0.3 -c:a flac -sample_fmt s16 clean.flac",
        );
        let clean = std::fs::read(dir.path().join("clean.flac")).expect("read clean flac");
        let checker = AudioIntegrity::new();
        let check = async |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).expect("write");
            checker.check_to_stated_end(&path, Some(30.0)).await
        };

        // As seen on real files: the file's own last bytes again.
        let mut leftover = clean.clone();
        leftover.extend_from_slice(&clean[clean.len() - 6144..]);
        for (name, bytes) in [("whole.flac", &clean), ("leftover.flac", &leftover)] {
            let verdict = check(name, bytes).await;
            assert!(
                matches!(verdict, IntegrityVerdict::Clean { .. }),
                "{name}: {verdict:?}"
            );
        }

        let mut broken = clean.clone();
        let start = clean.len() / 2;
        for byte in &mut broken[start..start + 65536] {
            *byte ^= 0xFF;
        }
        for (name, bytes) in [("cut.flac", &clean[..start]), ("broken.flac", &broken)] {
            let verdict = check(name, bytes).await;
            assert!(
                matches!(verdict, IntegrityVerdict::Corrupt { .. }),
                "{name}: {verdict:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_cover_ffmpeg_cannot_read_is_not_damage_and_does_not_hide_it() {
        require_ffmpeg!();
        let dir = tempfile::tempdir().expect("temp dir");
        run_ffmpeg(
            dir.path(),
            "-f lavfi -i anoisesrc=color=pink:duration=30:sample_rate=44100:amplitude=0.3 -c:a flac -sample_fmt s16 clean.flac",
        );
        let clean = std::fs::read(dir.path().join("clean.flac")).expect("read clean flac");
        // A picture block with no mime type, which every ffmpeg calls an error, put right after
        // the stream info (the marker, a block header and its 34 bytes).
        let mut picture = vec![0u8; 36];
        picture[3] = 3;
        picture[31] = 4;
        let mut covered = clean[..42].to_vec();
        covered.extend_from_slice(&[6, 0, 0, picture.len() as u8]);
        covered.extend_from_slice(&picture);
        covered.extend_from_slice(&clean[42..]);

        let checker = AudioIntegrity::new();
        let path = dir.path().join("covered.flac");
        std::fs::write(&path, &covered).expect("write");
        let opening = checker.errors_of_opening(&path.to_string_lossy()).await;
        assert!(
            opening.expect("ffmpeg runs") > 0,
            "the cover is an error to ffmpeg"
        );
        let verdict = checker.check_to_stated_end(&path, Some(30.0)).await;
        assert!(matches!(verdict, IntegrityVerdict::Clean { .. }), "{verdict:?}");

        let start = covered.len() / 2;
        for byte in &mut covered[start..start + 65536] {
            *byte ^= 0xFF;
        }
        std::fs::write(&path, &covered).expect("write");
        let verdict = checker.check_to_stated_end(&path, Some(30.0)).await;
        assert!(matches!(verdict, IntegrityVerdict::Corrupt { .. }), "{verdict:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_disk_that_failed_the_read_says_nothing_of_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let script = dir.path().join("failed-read.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'song.flac: Input/output error' >&2\nexit 1\n",
        )
        .expect("write stub");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let failing = AudioIntegrity::with_config(script.to_string_lossy(), Duration::from_secs(5));
        let verdict = failing.check(&dir.path().join("song.flac"), Some(180.0)).await;
        assert!(
            matches!(verdict, IntegrityVerdict::Inconclusive(_)),
            "{verdict:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_second_look_that_failed_does_not_blame_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let script = dir.path().join("second-look.sh");
        // Decodes with one complaint, then is killed when asked to only open the file.
        std::fs::write(
            &script,
            "#!/bin/sh\ncase \"$*\" in *copy*) kill -9 $$;; esac\necho 'Unknown attached picture mimetype' >&2\n",
        )
        .expect("write stub");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let checker = AudioIntegrity::with_config(script.to_string_lossy(), Duration::from_secs(5));
        let verdict = checker.check(&dir.path().join("song.flac"), None).await;
        assert!(
            matches!(verdict, IntegrityVerdict::Inconclusive(_)),
            "{verdict:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_ffmpeg_killed_without_a_word_says_nothing_of_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let script = dir.path().join("killed-ffmpeg.sh");
        std::fs::write(&script, "#!/bin/sh\nkill -9 $$\n").expect("write stub");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let killed = AudioIntegrity::with_config(script.to_string_lossy(), Duration::from_secs(5));
        let verdict = killed.check(&dir.path().join("sample.flac"), Some(180.0)).await;
        assert!(
            matches!(verdict, IntegrityVerdict::Inconclusive(_)),
            "{verdict:?}"
        );
    }

    #[tokio::test]
    async fn missing_or_hanging_ffmpeg_bounded_cleanup() {
        let dir = tempfile::tempdir().expect("temp dir");
        let dummy = dir.path().join("sample.flac");

        let missing =
            AudioIntegrity::with_config("octo-nonexistent-ffmpeg-binary-test", Duration::from_millis(200));
        let missing_verdict = missing.check(&dummy, None).await;
        assert!(
            matches!(missing_verdict, IntegrityVerdict::Inconclusive(_)),
            "{missing_verdict:?}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = dir.path().join("hang-ffmpeg.sh");
            std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").expect("write stub");
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");

            let hanging = AudioIntegrity::with_config(script.to_string_lossy(), Duration::from_millis(200));
            let started = Instant::now();
            let verdict = hanging.check(&dummy, None).await;
            let elapsed = started.elapsed();
            assert!(
                matches!(verdict, IntegrityVerdict::Inconclusive(_)),
                "expected inconclusive on timeout: {verdict:?}"
            );
            assert!(
                elapsed < Duration::from_secs(1),
                "timeout cleanup took too long: {elapsed:?}"
            );
        }
    }
}
