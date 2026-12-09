//! The file a YouTube download lands as. Every origin (an import, a request, a heart, a play)
//! takes it from here, in the server's `YouTubeDownloadFormat`: a whole copy of one of the
//! video's own streams, fetched fresh at its exact format, then remuxed into its own container
//! without re-encoding (Opus as `.opus`, AAC as `.m4a`), or encoded once to MP3.

use std::path::Path;
use std::time::Duration;

use futures::StreamExt;
use octo_core::settings::YouTubeDownloadFormat;
use tokio::io::AsyncWriteExt;

use super::soulseek_gate::remux_audio_with_pass;
use super::*;
use crate::services::gate::library_read::open_tags;
use crate::services::gate::{GatedFsError, OsErrno, PassSet, RootFileError, RootMatch, UNROOTED, gated_fs};
use crate::services::prefetch::preview_copies::{PreviewSource, WholePreview, write_whole};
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

/// Streams `whole` into `part` through `gated_fs::create` when `passes` is present (so rooted
/// staging paths never go through the unrooted-only `preview_copies::write_whole` helper),
/// undoing the created file via its receipt on stall or write error.
async fn write_whole_with_pass(
    whole: WholePreview,
    part: &Path,
    stall: Duration,
    passes: Option<&PassSet>,
) -> Result<Option<(u64, String)>, GatedFsError> {
    let Some(passes) = passes else {
        let _allow = UNROOTED.allow(part);
        return Ok(write_whole(whole, part, stall).await);
    };
    let (music_file, made) = gated_fs::create(passes, part)?;
    // The part file is a `.octo-` staging name, so its write report is dropped by the sink.
    let mut file = tokio::fs::File::from_std(music_file.into_std());
    let mut body = whole.body;
    let mut written = 0u64;
    let map_io = |op: &'static str, io_err: std::io::Error| -> GatedFsError {
        match passes.roots().match_path(part) {
            RootMatch::Under { target, .. } => GatedFsError::RootFile(RootFileError {
                target,
                errno: OsErrno::from_io_error(&io_err),
                op,
                path: part.to_path_buf(),
                source: io_err,
            }),
            _ => GatedFsError::UnrootedIo {
                op,
                path: part.to_path_buf(),
                source: io_err,
            },
        }
    };
    while written < whole.total {
        let chunk = match tokio::time::timeout(stall, body.next()).await {
            Ok(Some(Ok(chunk))) => chunk,
            Ok(None) => break,
            Ok(Some(Err(_))) | Err(_) => {
                drop(file);
                let _ = gated_fs::undo_create(&made);
                return Ok(None);
            }
        };
        let room = (whole.total - written).min(chunk.len() as u64) as usize;
        if let Err(io_err) = file.write_all(&chunk[..room]).await {
            drop(file);
            let _ = gated_fs::undo_create(&made);
            return Err(map_io("write_whole", io_err));
        }
        written += room as u64;
    }
    if let Err(io_err) = file.sync_data().await {
        drop(file);
        let _ = gated_fs::undo_create(&made);
        return Err(map_io("write_whole_sync", io_err));
    }
    if written == whole.total && written > 0 {
        Ok(Some((written, whole.content_type)))
    } else {
        drop(file);
        let _ = gated_fs::undo_create(&made);
        Ok(None)
    }
}

/// A video's audio in `format`, fetched into `folder`.
#[cfg(test)]
pub(crate) async fn fetch(
    source: &dyn PreviewSource,
    video_id: &str,
    format: YouTubeDownloadFormat,
    folder: &str,
    stall: Duration,
) -> YouTubeAudio {
    fetch_with_pass(source, video_id, format, folder, stall, None)
        .await
        .unwrap_or(YouTubeAudio::NotNow)
}

/// Gated counterpart of [`fetch`]: propagates `GatedFsError` on rooted staging failures.
pub(crate) async fn fetch_with_pass(
    source: &dyn PreviewSource,
    video_id: &str,
    format: YouTubeDownloadFormat,
    folder: &str,
    stall: Duration,
    passes: Option<&PassSet>,
) -> Result<YouTubeAudio, GatedFsError> {
    fetch_streams_with_pass(
        source,
        video_id,
        &streams_for(format),
        landing(format),
        folder,
        stall,
        passes,
    )
    .await
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) async fn fetch_streams(
    source: &dyn PreviewSource,
    video_id: &str,
    itags: &[u32],
    landing: Landing,
    folder: &str,
    stall: Duration,
) -> YouTubeAudio {
    fetch_streams_with_pass(source, video_id, itags, landing, folder, stall, None)
        .await
        .unwrap_or(YouTubeAudio::NotNow)
}

/// The first of `itags` YouTube serves for the video, fetched whole into `folder`, then kept or
/// encoded as `landing` says. A format YouTube no longer serves, or serves as another type, is
/// passed over for the next; a refused video ends it as gone; a gated filesystem error propagates
/// immediately to the caller.
pub(crate) async fn fetch_streams_with_pass(
    source: &dyn PreviewSource,
    video_id: &str,
    itags: &[u32],
    landing: Landing,
    folder: &str,
    stall: Duration,
    passes: Option<&PassSet>,
) -> Result<YouTubeAudio, GatedFsError> {
    create_dir_all_with_pass(passes, folder)?;
    for &itag in itags {
        let whole = match tokio::time::timeout(stall, source.open_heard(video_id, Some(itag))).await {
            Ok(Ok(whole)) => whole,
            Ok(Err(Failure::Gone)) => continue,
            Ok(Err(Failure::Refused)) => return Ok(YouTubeAudio::Gone),
            Ok(Err(_)) | Err(_) => return Ok(YouTubeAudio::NotNow),
        };
        if !is_itags_type(itag, &whole.content_type) {
            debug!(
                "YouTube sent {} for format {itag} of {video_id}; the next format is tried",
                whole.content_type
            );
            continue;
        }
        let part = combine(folder, &format!("{video_id}-{}.stream", new_guid()));
        let Some((_, content_type)) = write_whole_with_pass(whole, Path::new(&part), stall, passes).await?
        else {
            let _ = remove_file_with_pass(passes, &part);
            return Ok(YouTubeAudio::NotNow);
        };
        let landed = match landing {
            Landing::Keep => {
                remux_audio_with_pass(Path::new(&part), &content_type, folder, video_id, passes).await
            }
            Landing::EncodeMp3 => encode_mp3_with_pass(Path::new(&part), folder, video_id, passes).await,
        };
        let _ = remove_file_with_pass(passes, &part);
        return match landed? {
            Some(path) => Ok(YouTubeAudio::Saved(path)),
            None => Ok(YouTubeAudio::NotNow),
        };
    }
    Ok(YouTubeAudio::Gone)
}

#[cfg(test)]
pub(crate) async fn heard_in_format(
    source: &dyn PreviewSource,
    heard: &str,
    video_id: &str,
    format: YouTubeDownloadFormat,
    folder: &str,
    stall: Duration,
) -> String {
    heard_in_format_with_pass(source, heard, video_id, format, folder, stall, None)
        .await
        .unwrap_or_else(|_| heard.to_string())
}

/// A heard copy kept for a heart or a play, in `format`: as it is when it already is one; for
/// MP3, the heard copy itself encoded once; else the same video's own stream at the format, kept
/// as it comes. The heard copy stays as it is when that stream cannot be had now, or when its
/// length is not the heard copy's. The path that lands; any other file is removed.
pub(crate) async fn heard_in_format_with_pass(
    source: &dyn PreviewSource,
    heard: &str,
    video_id: &str,
    format: YouTubeDownloadFormat,
    folder: &str,
    stall: Duration,
    passes: Option<&PassSet>,
) -> Result<String, GatedFsError> {
    if fits(format, heard) {
        return Ok(heard.to_string());
    }
    let other = match landing(format) {
        Landing::EncodeMp3 => encode_mp3_with_pass(Path::new(heard), folder, video_id, passes).await?,
        Landing::Keep => match fetch_streams_with_pass(
            source,
            video_id,
            &streams_for(format)[..1],
            Landing::Keep,
            folder,
            stall,
            passes,
        )
        .await?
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
        return Ok(heard.to_string());
    };
    let seconds = |path: &str| {
        open_tags(path)
            .ok()
            .map(|tags| tags.duration_seconds())
            .filter(|seconds| *seconds > 0)
    };
    match (seconds(heard), seconds(&other)) {
        (Some(a), Some(b)) if (a - b).abs() <= SAME_LENGTH_SECONDS => {
            let _ = remove_file_with_pass(passes, heard);
            Ok(other)
        }
        (a, b) => {
            warn!(
                "The {} of video {video_id} runs {b:?} s, the heard stream {a:?} s; the heard stream is kept",
                format.label()
            );
            let _ = remove_file_with_pass(passes, &other);
            Ok(heard.to_string())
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
    /// in the format (an older shim writes an MP3 whatever is asked). Propagates gated
    /// filesystem errors instead of silently returning `None`.
    pub(super) async fn you_tube_file(
        &self,
        video_id: &str,
        format: YouTubeDownloadFormat,
        incoming: &str,
        routing: &SoulseekRouting,
        passes: Option<&PassSet>,
    ) -> Result<Option<String>, GatedFsError> {
        match fetch_with_pass(
            self.youtube.as_ref(),
            video_id,
            format,
            incoming,
            FETCH_STALL,
            passes,
        )
        .await?
        {
            YouTubeAudio::Saved(path) => Ok(Some(path)),
            YouTubeAudio::Gone => Ok(None),
            YouTubeAudio::NotNow => {
                create_dir_all_with_pass(passes, incoming)?;
                let dest_without_ext = combine(incoming, &format!("{video_id}-{}", new_guid()));
                Ok(self
                    .youtube
                    .download(
                        video_id,
                        &dest_without_ext,
                        format.shim_name(),
                        routing.artist.as_deref(),
                        routing.title.as_deref(),
                    )
                    .await)
            }
        }
    }
}

/// `source` encoded once to MP3 with LAME at its best variable bit rate (V0), the audio alone,
/// into `folder`. None when ffmpeg is missing or failed.
pub(crate) async fn encode_mp3_with_pass(
    source: &Path,
    folder: &str,
    video_id: &str,
    passes: Option<&PassSet>,
) -> Result<Option<String>, GatedFsError> {
    create_dir_all_with_pass(passes, folder)?;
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
        Ok(output) if output.status.success() && file_exists_with_pass(passes, &out)? => Ok(Some(out)),
        Ok(output) => {
            warn!(
                "ffmpeg could not encode {} to MP3: {}",
                source.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
            let _ = remove_file_with_pass(passes, &out);
            Ok(None)
        }
        Err(e) => {
            warn!("ffmpeg could not run to encode an MP3: {e}");
            Ok(None)
        }
    }
}

#[cfg(test)]
#[path = "you_tube_audio_tests.rs"]
mod tests;
