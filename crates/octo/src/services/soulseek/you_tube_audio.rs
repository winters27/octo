//! The file a YouTube download lands as. Every origin (an import, a request, a heart, a play)
//! takes it from here, in the server's `YouTubeDownloadFormat`: a whole copy of one of the
//! video's own streams, fetched fresh at its exact format, then remuxed into its own container
//! without re-encoding (Opus as `.opus`, AAC as `.m4a`), or encoded once to MP3.

use std::path::Path;
use std::time::Duration;

use octo_core::settings::YouTubeDownloadFormat;

use super::soulseek_gate::remux_audio;
use super::*;
use crate::services::prefetch::preview_copies::{PreviewSource, write_whole};
use crate::services::you_tube::you_tube_resolver::Failure;

/// YouTube's Opus stream, about 160 kbps in WebM: its best audio for nearly every video.
pub(crate) const OPUS_ITAG: u32 = 251;

/// YouTube's AAC stream, about 128 kbps in MP4.
pub(crate) const AAC_ITAG: u32 = 140;

/// How long a fetch may receive nothing before it gives up.
pub(crate) const FETCH_STALL: Duration = Duration::from_secs(30);

/// The most a stream kept in another format may differ in length from the heard copy it stands
/// for: the same video's two streams differ by their encoders' padding alone.
const SAME_LENGTH_SECONDS: i32 = 2;

/// What a download does with the stream it fetched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Landing {
    /// Remuxed into its own container, every audio packet as YouTube sent it.
    Keep,
    /// Encoded once to MP3.
    EncodeMp3,
}

/// What `format` does with the stream it fetches.
pub(crate) fn landing(format: YouTubeDownloadFormat) -> Landing {
    match format {
        YouTubeDownloadFormat::Opus | YouTubeDownloadFormat::M4a => Landing::Keep,
        YouTubeDownloadFormat::Mp3 => Landing::EncodeMp3,
    }
}

/// The video's streams a download in `format` asks for, best first: the format's own stream,
/// then YouTube's other one, which is still kept as it comes (or encoded, for MP3). MP3 is
/// encoded from YouTube's best audio, its Opus.
pub(crate) fn streams_for(format: YouTubeDownloadFormat) -> [u32; 2] {
    match format {
        YouTubeDownloadFormat::Opus | YouTubeDownloadFormat::Mp3 => [OPUS_ITAG, AAC_ITAG],
        YouTubeDownloadFormat::M4a => [AAC_ITAG, OPUS_ITAG],
    }
}

/// Whether a stream's content type is the container its format comes in: Opus in WebM, AAC in
/// MP4. A stream of another type is not the format asked for.
pub(crate) fn is_itags_type(itag: u32, content_type: &str) -> bool {
    let content_type = content_type.to_ascii_lowercase();
    match itag {
        OPUS_ITAG => content_type.contains("webm"),
        _ => content_type.contains("mp4"),
    }
}

/// Whether a landed file already is what `format` lands, by its extension: `.opus` for Opus,
/// `.m4a` for M4A, `.mp3` for MP3.
pub(crate) fn fits(format: YouTubeDownloadFormat, path: &str) -> bool {
    let extension = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    extension == format.shim_name()
}

/// The name people read for a landed file's format, by its extension.
pub(crate) fn label_of(path: &str) -> &'static str {
    let extension = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match extension.as_str() {
        "opus" => "Opus",
        "m4a" => "M4A",
        "mp3" => "MP3",
        _ => "YouTube's audio",
    }
}

/// What one fetch of a video's audio came to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum YouTubeAudio {
    /// The file, in the staging folder.
    Saved(String),
    /// YouTube serves the video at none of the formats asked, or refuses it for good: the next
    /// video is tried.
    Gone,
    /// It could not be fetched now: the shim is busy, unreachable or older than fresh fetches,
    /// the fetch stalled, or ffmpeg failed. The shim's own `/download` is the way left.
    NotNow,
}

/// A video's audio in `format`, fetched into `folder`.
pub(crate) async fn fetch(
    source: &dyn PreviewSource,
    video_id: &str,
    format: YouTubeDownloadFormat,
    folder: &str,
    stall: Duration,
) -> YouTubeAudio {
    fetch_streams(
        source,
        video_id,
        &streams_for(format),
        landing(format),
        folder,
        stall,
    )
    .await
}

/// The first of `itags` YouTube serves for the video, fetched whole into `folder`, then kept or
/// encoded as `landing` says. A format YouTube no longer serves, or serves as another type, is
/// passed over for the next; a refused video ends it as gone; anything else ends it as not now.
pub(crate) async fn fetch_streams(
    source: &dyn PreviewSource,
    video_id: &str,
    itags: &[u32],
    landing: Landing,
    folder: &str,
    stall: Duration,
) -> YouTubeAudio {
    if std::fs::create_dir_all(folder).is_err() {
        return YouTubeAudio::NotNow;
    }
    for &itag in itags {
        let whole = match tokio::time::timeout(stall, source.open_heard(video_id, Some(itag))).await {
            Ok(Ok(whole)) => whole,
            Ok(Err(Failure::Gone)) => continue,
            Ok(Err(Failure::Refused)) => return YouTubeAudio::Gone,
            Ok(Err(_)) | Err(_) => return YouTubeAudio::NotNow,
        };
        if !is_itags_type(itag, &whole.content_type) {
            debug!(
                "YouTube sent {} for format {itag} of {video_id}; the next format is tried",
                whole.content_type
            );
            continue;
        }
        let part = combine(folder, &format!("{video_id}-{}.stream", new_guid()));
        let Some((_, content_type)) = write_whole(whole, Path::new(&part), stall).await else {
            let _ = std::fs::remove_file(&part);
            return YouTubeAudio::NotNow;
        };
        let landed = match landing {
            Landing::Keep => remux_audio(Path::new(&part), &content_type, folder, video_id).await,
            Landing::EncodeMp3 => encode_mp3(Path::new(&part), folder, video_id).await,
        };
        let _ = std::fs::remove_file(&part);
        return match landed {
            Some(path) => YouTubeAudio::Saved(path),
            None => YouTubeAudio::NotNow,
        };
    }
    YouTubeAudio::Gone
}

/// A heard copy kept for a heart or a play, in `format`: as it is when it already is one; for
/// MP3, the heard copy itself encoded once; else the same video's own stream at the format, kept
/// as it comes. The heard copy stays as it is when that stream cannot be had now, or when its
/// length is not the heard copy's. The path that lands; any other file is removed.
pub(crate) async fn heard_in_format(
    source: &dyn PreviewSource,
    heard: &str,
    video_id: &str,
    format: YouTubeDownloadFormat,
    folder: &str,
    stall: Duration,
) -> String {
    if fits(format, heard) {
        return heard.to_string();
    }
    let other = match landing(format) {
        Landing::EncodeMp3 => encode_mp3(Path::new(heard), folder, video_id).await,
        Landing::Keep => match fetch_streams(
            source,
            video_id,
            &streams_for(format)[..1],
            Landing::Keep,
            folder,
            stall,
        )
        .await
        {
            YouTubeAudio::Saved(path) => Some(path),
            YouTubeAudio::Gone | YouTubeAudio::NotNow => None,
        },
    };
    let Some(other) = other else {
        info!(
            "Kept the heard stream of {video_id} as {}: no {} could be had now",
            label_of(heard),
            format.label()
        );
        return heard.to_string();
    };
    let seconds = |path: &str| {
        TagFile::open(path)
            .ok()
            .map(|tags| tags.duration_seconds())
            .filter(|seconds| *seconds > 0)
    };
    match (seconds(heard), seconds(&other)) {
        (Some(a), Some(b)) if (a - b).abs() <= SAME_LENGTH_SECONDS => {
            let _ = std::fs::remove_file(heard);
            other
        }
        (a, b) => {
            warn!(
                "The {} of video {video_id} runs {b:?} s, the heard stream {a:?} s; the heard stream is kept",
                format.label()
            );
            let _ = std::fs::remove_file(&other);
            heard.to_string()
        }
    }
}

/// The second line of a download's "Saved as" step: how the landed file came from YouTube.
pub(crate) fn saved_how(path: &str) -> &'static str {
    if label_of(path) == "MP3" {
        "Encoded from YouTube's audio"
    } else {
        "Kept as YouTube sends it, never re-encoded"
    }
}

impl SoulseekDownloadService {
    /// A video's audio in `format` in the staging folder: fetched fresh from the shim and kept
    /// or encoded here, or, when the shim cannot fetch it fresh now, the shim's own `/download`
    /// in the format (an older shim writes an MP3 whatever is asked). None when the video is gone
    /// at every format, or nothing saved it.
    pub(super) async fn you_tube_file(
        &self,
        video_id: &str,
        format: YouTubeDownloadFormat,
        incoming: &str,
        routing: &SoulseekRouting,
    ) -> Option<String> {
        match fetch(self.youtube.as_ref(), video_id, format, incoming, FETCH_STALL).await {
            YouTubeAudio::Saved(path) => Some(path),
            YouTubeAudio::Gone => None,
            YouTubeAudio::NotNow => {
                let dest_without_ext = combine(incoming, &format!("{video_id}-{}", new_guid()));
                self.youtube
                    .download(
                        video_id,
                        &dest_without_ext,
                        format.shim_name(),
                        routing.artist.as_deref(),
                        routing.title.as_deref(),
                    )
                    .await
            }
        }
    }
}

/// `source` encoded once to MP3 with LAME at its best variable bit rate (V0), the audio alone,
/// into `folder`. None when ffmpeg is missing or failed.
pub(crate) async fn encode_mp3(source: &Path, folder: &str, video_id: &str) -> Option<String> {
    std::fs::create_dir_all(folder).ok()?;
    let out = combine(folder, &format!("{video_id}-{}.mp3", new_guid()));
    let run = tokio::process::Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-y", "-i"])
        .arg(source)
        .args(["-vn", "-map", "0:a:0", "-c:a", "libmp3lame", "-q:a", "0"])
        .arg(&out)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await;
    match run {
        Ok(output) if output.status.success() && file_exists(&out) => Some(out),
        Ok(output) => {
            warn!(
                "ffmpeg could not encode {} to MP3: {}",
                source.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
            let _ = std::fs::remove_file(&out);
            None
        }
        Err(e) => {
            warn!("ffmpeg could not run to encode an MP3: {e}");
            None
        }
    }
}

#[cfg(test)]
#[path = "you_tube_audio_tests.rs"]
mod tests;
