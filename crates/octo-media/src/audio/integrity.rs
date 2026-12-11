use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tracing::warn;

use super::tool;

const MAX_INTEGRITY_STDOUT_BYTES: usize = 1024 * 1024;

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
        let arguments = [
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-xerror",
            "-err_detect",
            "+crccheck+bitstream+buffer",
            "-i",
            &path_text,
            "-map",
            "0:a:0",
            "-vn",
            "-progress",
            "pipe:1",
            "-f",
            "null",
            "-",
        ];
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
        drop(permit);

        let stdout_text = String::from_utf8_lossy(&run.stdout);
        let decoded_seconds = parse_decoded_seconds(&stdout_text);
        let first_error = run
            .stderr
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_string);
        let decode_errors = run.stderr.lines().filter(|line| !line.trim().is_empty()).count();

        let duration_mismatch = expected_duration_s
            .filter(|&exp| exp > 10.0 && (decoded_seconds - exp).abs() > (exp * 0.05).clamp(2.5, 10.0));

        if run.exit_code != 0 || decode_errors > 0 || duration_mismatch.is_some() {
            let reason = if run.exit_code != 0 {
                first_error.unwrap_or_else(|| format!("ffmpeg exited with status {}", run.exit_code))
            } else if decode_errors > 0 {
                first_error.unwrap_or_else(|| format!("{decode_errors} decode errors reported"))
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
