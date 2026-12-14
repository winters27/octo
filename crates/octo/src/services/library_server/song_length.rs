//! How long a song really plays, read from its audio frames. A header or a tag can be wrong (a
//! VBR MP3 with no frame count, a FLAC that was cut, an edited file), and an app that is told a
//! wrong length seeks to the wrong place and ends the song early or late. ffprobe walks the
//! frames without decoding them, which takes about 50 ms for a song on a local disk.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use parking_lot::Mutex;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use crate::services::gate::library_read::while_child_reads;
use crate::services::prefetch::converted_copies::source_key_file;

use super::transcode::safe_ffmpeg_input_path;

/// Lengths kept at most; past it the list starts over, since a length is cheap to read again.
const MOST_KNOWN: usize = 10_000;
/// Files read at the same time.
const READS_AT_ONCE: usize = 4;
/// A file whose frames take longer than this to read has no known length.
const READ_LIMIT: Duration = Duration::from_secs(60);
/// Frames that carry a cut, past which a file is too odd to trust the sum.
const MOST_TRIMMED: usize = 1_000;
/// Bytes after the last audio frame that tags alone explain.
const TAGS_AT_END: u64 = 128 * 1024;
/// How far short of the file's own claim the frames may fall before the read is doubted.
const CLAIM_SLACK_MS: f64 = 1_000.0;

/// The lengths read so far, by file, size and change time.
pub struct SongLengths {
    known: Mutex<HashMap<String, u64>>,
    reads: Semaphore,
}

impl Default for SongLengths {
    fn default() -> Self {
        SongLengths {
            known: Mutex::new(HashMap::new()),
            reads: Semaphore::new(READS_AT_ONCE),
        }
    }
}

impl SongLengths {
    /// The length of the file `key` names, in milliseconds. The read goes on in the background
    /// past `until`, so the next request has it.
    pub async fn by(self: &Arc<Self>, key: &str, path: &Path, until: Instant) -> Option<u64> {
        if let Some(known) = self.known(key) {
            return Some(known);
        }
        let (lengths, key, path) = (Arc::clone(self), key.to_string(), path.to_path_buf());
        let read = tokio::spawn(async move { lengths.read(key, path).await });
        tokio::time::timeout_at(until, read).await.ok()?.ok()?
    }

    /// The length of the file `key` names, however long the read takes.
    pub async fn read(self: Arc<Self>, key: String, path: PathBuf) -> Option<u64> {
        let _slot = self.reads.acquire().await.ok()?;
        if let Some(known) = self.known(&key) {
            return Some(known);
        }
        let length = frames_length(&path).await?;
        let mut known = self.known.lock();
        if known.len() >= MOST_KNOWN {
            known.clear();
        }
        known.insert(key, length);
        Some(length)
    }

    fn known(&self, key: &str) -> Option<u64> {
        self.known.lock().get(key).copied()
    }
}

/// A library file as a source: a file put in its place, or changed where it is, is another one.
pub async fn source_of(path: &Path) -> std::io::Result<String> {
    let meta = tokio::fs::metadata(path).await?;
    let changed = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .and_then(|since| i64::try_from(since.as_nanos()).ok())
        .unwrap_or(0);
    Ok(source_key_file(path, meta.len(), changed))
}

/// How long the first audio stream of `path` plays, in milliseconds, from its frames; None when
/// ffprobe cannot read it whole.
pub async fn frames_length(path: &Path) -> Option<u64> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    let frames = while_child_reads(path, async {
        let mut child = tokio::process::Command::new("ffprobe")
            .args(["-v", "fatal", "-select_streams", "a:0", "-show_entries"])
            .arg(
                "packet=duration,size,pos:packet_side_data=skip_samples,discard_padding:\
                 stream=time_base,sample_rate:format=duration",
            )
            .args(["-of", "compact"])
            .arg(safe_ffmpeg_input_path(path))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let mut lines = BufReader::new(child.stdout.take()?).lines();
        tokio::time::timeout(READ_LIMIT, async {
            let mut frames = Frames::default();
            while let Some(line) = lines.next_line().await.ok()? {
                frames.note(&line);
            }
            child.wait().await.ok().filter(|status| status.success())?;
            Some(frames)
        })
        .await
        .ok()?
    })
    .await?;
    frames.length_ms(meta.len())
}

/// What ffprobe said of a file's frames, one line at a time.
#[derive(Default)]
struct Frames {
    /// The time of the frames played whole, in the stream's own ticks.
    ticks: i64,
    /// The frames with samples left out: their ticks and how many samples.
    trimmed: Vec<(i64, i64)>,
    last_ticks: i64,
    audio_end: u64,
    /// A frame with no time of its own, or too many cut ones: the sum means nothing.
    unclear: bool,
    time_base: Option<(f64, f64)>,
    sample_rate: Option<f64>,
    claimed_ms: Option<f64>,
}

impl Frames {
    fn note(&mut self, line: &str) {
        let mut sections = line.split('|');
        let kind = sections.next().unwrap_or("");
        let value = |name: &str| {
            line.split('|').find_map(|part| {
                let (key, value) = part.split_once('=')?;
                (key.rsplit(':').next() == Some(name)).then_some(value)
            })
        };
        let number = |name: &str| value(name).and_then(|text| text.parse::<i64>().ok());
        match kind {
            "packet" => self.packet(
                number("duration"),
                number("skip_samples").unwrap_or(0),
                number("discard_padding").unwrap_or(0),
                number("pos"),
                number("size"),
            ),
            "stream" => {
                self.sample_rate = value("sample_rate").and_then(|text| text.parse().ok());
                self.time_base = value("time_base").and_then(|text| {
                    let (over, under) = text.split_once('/')?;
                    Some((over.parse().ok()?, under.parse().ok()?))
                });
            }
            "format" => {
                self.claimed_ms = value("duration")
                    .and_then(|text| text.parse::<f64>().ok())
                    .map(|seconds| seconds * 1_000.0);
            }
            _ => {}
        }
    }

    /// One frame. Ogg's last frame already comes with its end cut off, an MP3's does not: padding
    /// counts only when the frame is longer with it than the one before.
    fn packet(&mut self, ticks: Option<i64>, skip: i64, padding: i64, pos: Option<i64>, size: Option<i64>) {
        let Some(ticks) = ticks.filter(|ticks| *ticks >= 0) else {
            self.unclear = true;
            return;
        };
        if let (Some(pos), Some(size)) = (pos, size) {
            self.audio_end = u64::try_from(pos.saturating_add(size)).unwrap_or(0);
        }
        if skip > 0 || padding > 0 {
            if self.trimmed.len() >= MOST_TRIMMED {
                self.unclear = true;
                return;
            }
            let full = ticks >= self.last_ticks;
            let samples = skip.saturating_add(if full { padding } else { 0 });
            self.trimmed.push((ticks, samples));
        } else {
            self.ticks = self.ticks.saturating_add(ticks);
        }
        self.last_ticks = ticks;
    }

    /// The whole in milliseconds. A read that stopped early (a share that went away) looks like a
    /// short song, so frames that end well before the file does and short of its claim say
    /// nothing.
    fn length_ms(&self, file_size: u64) -> Option<u64> {
        let (over, under) = self
            .time_base
            .filter(|(over, under)| *over > 0.0 && *under > 0.0)?;
        if self.unclear {
            return None;
        }
        let tick_ms = over * 1_000.0 / under;
        let mut total = self.ticks as f64 * tick_ms;
        for (ticks, samples) in &self.trimmed {
            let rate = self.sample_rate.filter(|rate| *rate > 0.0)?;
            let cut = *samples as f64 * 1_000.0 / rate;
            total += (*ticks as f64 * tick_ms - cut).max(0.0);
        }
        let short = self
            .claimed_ms
            .is_some_and(|claimed| claimed - total > CLAIM_SLACK_MS);
        if short && file_size.saturating_sub(self.audio_end) > TAGS_AT_END {
            return None;
        }
        let total = total.round();
        (total >= 1.0).then_some(total as u64)
    }
}

/// Tells a client how long the song plays, to the millisecond: `X-Octo-Duration-Ms`, with
/// `X-Content-Duration` and `X-Octo-Seconds` beside it.
pub fn set_length_headers(headers: &mut HeaderMap, ms: u64) {
    headers.insert(
        HeaderName::from_static("x-octo-duration-ms"),
        HeaderValue::from(ms),
    );
    if let Ok(seconds) = HeaderValue::from_str(&format!("{}.{:03}", ms / 1_000, ms % 1_000)) {
        headers.insert(HeaderName::from_static("x-content-duration"), seconds);
    }
    headers.insert(
        HeaderName::from_static("x-octo-seconds"),
        HeaderValue::from(ms.saturating_add(500) / 1_000),
    );
}

/// Whether a conversion that plays `made` ms holds all of a song that plays `song` ms. An encoder
/// adds up to about 50 ms of silence, and a damaged frame may drop out.
pub fn same_length(song: u64, made: u64) -> bool {
    song.abs_diff(made) <= (song / 500).max(1_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(lines: &[&str], size: u64) -> Option<u64> {
        let mut frames = Frames::default();
        for line in lines {
            frames.note(line);
        }
        frames.length_ms(size)
    }

    #[test]
    fn an_mp3s_encoder_silence_is_left_out() {
        let mut lines = vec![
            "packet|duration=368640|size=417|pos=45|side_data|skip_samples=1105|discard_padding=0",
            "",
        ];
        lines.extend(["packet|duration=368640|size=417|pos=462"; 98]);
        lines.push("packet|duration=368640|size=417|pos=41328|side_data|skip_samples=0|discard_padding=576");
        lines.push("stream|sample_rate=44100|time_base=1/14112000");
        lines.push("format|duration=2.612");
        let samples = 100.0 * 1152.0 - 1105.0 - 576.0;
        let want = (samples * 1_000.0 / 44_100.0_f64).round() as u64;
        assert_eq!(read(&lines, 41_745), Some(want));
    }

    #[test]
    fn an_ogg_end_is_not_cut_twice() {
        let lines = [
            "packet|duration=960|size=100|pos=0|side_data|skip_samples=312|discard_padding=0",
            "packet|duration=960|size=100|pos=0",
            "packet|duration=312|size=100|pos=0|side_data|skip_samples=0|discard_padding=648",
            "stream|sample_rate=48000|time_base=1/48000",
        ];
        assert_eq!(read(&lines, 300), Some(40));
    }

    #[test]
    fn a_read_that_stopped_early_says_nothing_and_a_wrong_claim_is_put_right() {
        let mut lines = vec!["packet|duration=44100|size=1000|pos=0"; 5];
        lines.push("stream|sample_rate=44100|time_base=1/44100");
        lines.push("format|duration=300.000000");
        assert_eq!(read(&lines, 1_000), Some(5_000));
        assert_eq!(read(&lines, 60_000_000), None);
    }

    #[test]
    fn a_frame_with_no_time_leaves_the_length_unknown() {
        let lines = [
            "packet|duration=N/A|size=10|pos=0",
            "packet|duration=44100|size=10|pos=10",
            "stream|sample_rate=44100|time_base=1/44100",
        ];
        assert_eq!(read(&lines, 20), None);
        assert_eq!(read(&[], 20), None);
    }

    #[test]
    fn the_headers_agree_to_the_millisecond() {
        let mut headers = HeaderMap::new();
        set_length_headers(&mut headers, 215_032);
        assert_eq!(headers["x-octo-duration-ms"], "215032");
        assert_eq!(headers["x-content-duration"], "215.032");
        assert_eq!(headers["x-octo-seconds"], "215");
    }

    #[test]
    fn a_conversion_with_a_piece_missing_is_not_the_whole_song() {
        assert!(same_length(215_432, 215_484));
        assert!(!same_length(215_432, 213_000));
        assert!(same_length(7_200_000, 7_190_000));
    }
}
