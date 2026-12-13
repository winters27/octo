//! Library songs made into MP3, Opus or AAC. The first play reads the conversion while it is
//! made; once it is done it is a file with its exact length and byte ranges, for the next play, a
//! cast or a seek. A time seek, an offline copy, and anything the store has no room or no free
//! turn for is made live, with the same bytes. Every answer says how long the song really plays,
//! or nothing when that is not known yet.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::http::{HeaderMap, header};
use axum::response::Response;
use tokio::time::Instant;

use crate::controllers::subsonic::media_convert::{completed, first_output, later_byte};
use crate::services::prefetch::convert_rules::{Codec, Plan, Target};
use crate::services::prefetch::converted_copies::{BuildInput, ConvertedCopies, build_key};

use super::media::serve_finished_copy;
use super::song_length::{SongLengths, frames_length, same_length, set_length_headers, source_of};
use super::transcode::{
    TranscodeFormat, conversion_args, insert_transcode_telemetry_headers, live_response,
    safe_ffmpeg_input_path, stream_transcoded,
};

/// How long an answer waits for the song's length. Past it the answer goes out without one.
const LENGTH_WAIT: Duration = Duration::from_secs(1);

/// What one request asks of a library song.
pub(super) struct ConversionAsk<'a> {
    pub path: &'a Path,
    pub format: TranscodeFormat,
    pub bit_rate: i32,
    pub time_offset: u64,
    pub headers: &'a HeaderMap,
    pub is_head: bool,
}

/// The conversions of library songs and the songs' real lengths.
pub(super) struct Conversions {
    copies: OnceLock<Arc<ConvertedCopies>>,
    lengths: Arc<SongLengths>,
    length_wait: Duration,
}

impl Default for Conversions {
    fn default() -> Self {
        Conversions::waiting(LENGTH_WAIT)
    }
}

impl Conversions {
    pub fn waiting(length_wait: Duration) -> Self {
        Conversions {
            copies: OnceLock::new(),
            lengths: Arc::default(),
            length_wait,
        }
    }

    pub fn keep_in(&self, copies: Arc<ConvertedCopies>) {
        let _ = self.copies.set(copies);
    }

    /// The song as asked. `X-Octo-Duration-Ms` is the whole song's length, for a time seek too.
    pub async fn serve(&self, ask: ConversionAsk<'_>) -> std::io::Result<Response> {
        let arrived = Instant::now();
        let source = source_of(ask.path).await?;
        let (response, length) = tokio::join!(
            self.audio(&ask, &source, arrived),
            self.lengths.by(&source, ask.path, arrived + self.length_wait)
        );
        let mut response = response?;
        if let Some(ms) = length
            && response.status().is_success()
        {
            set_length_headers(response.headers_mut(), ms);
        }
        Ok(response)
    }

    async fn audio(
        &self,
        ask: &ConversionAsk<'_>,
        source: &str,
        arrived: Instant,
    ) -> std::io::Result<Response> {
        if let Some(response) = self.kept(ask, source, arrived).await {
            return Ok(response);
        }
        stream_transcoded(ask.path, ask.format, ask.bit_rate, ask.time_offset, ask.is_head).await
    }

    /// The answer from the store: the finished conversion, or the one being made read as it
    /// grows. None when this request is made live.
    async fn kept(&self, ask: &ConversionAsk<'_>, source: &str, arrived: Instant) -> Option<Response> {
        let copies = self.copies.get()?;
        let plan = Plan::Convert(target_of(ask.format, ask.bit_rate)?);
        if ask.time_offset > 0 {
            return None;
        }
        let key = build_key(source, &plan);
        if let Some(finished) = finished(copies, &key, ask).await {
            return Some(finished);
        }
        if ask.is_head || copies.failed(&key) {
            return None;
        }
        if copies.building(&key).is_none() && (copies.busy() || for_offline(ask.headers)) {
            return None;
        }
        let input = self.input(ask, source)?;
        let mut build = copies.join_or_start(&key, input, plan, true);
        let range = ask
            .headers
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok());
        if later_byte(range) {
            let until = arrived + copies.timings().others;
            if completed(&mut build, until).await == Some(true) {
                return finished(copies, &key, ask).await;
            }
        }
        let until = Instant::now() + copies.timings().first_output;
        if first_output(&mut build, until).await != Some(true) {
            return None;
        }
        let body = copies.growing_opened(&key, build)?;
        Some(live_response(body, ask.format, ask.bit_rate))
    }

    /// The song as a build reads it. The result is kept only when it plays as long as the song
    /// does, so a read cut short by a share that went away is never served again.
    fn input(&self, ask: &ConversionAsk<'_>, source: &str) -> Option<BuildInput> {
        let read_from = safe_ffmpeg_input_path(ask.path);
        let args = conversion_args(ask.format, ask.bit_rate, 0, read_from.as_os_str())
            .into_iter()
            .map(|arg| arg.into_string().ok())
            .collect::<Option<Vec<String>>>()?;
        let (lengths, source, path) = (
            Arc::clone(&self.lengths),
            source.to_string(),
            ask.path.to_path_buf(),
        );
        Some(BuildInput::Library {
            path: path.clone(),
            args,
            keep: Box::new(move |made| {
                Box::pin(async move {
                    let (song, made) =
                        tokio::join!(Arc::clone(&lengths).read(source, path), frames_length(&made));
                    matches!((song, made), (Some(song), Some(made)) if same_length(song, made))
                })
            }),
        })
    }
}

async fn finished(copies: &ConvertedCopies, key: &str, ask: &ConversionAsk<'_>) -> Option<Response> {
    let (file, length) = copies.complete(key)?;
    let etag = format!("\"{key}-{length:x}\"");
    let mut response = serve_finished_copy(
        file,
        length,
        &etag,
        ask.format.content_type(),
        ask.headers,
        ask.is_head,
    )
    .await
    .ok()?;
    insert_transcode_telemetry_headers(response.headers_mut(), ask.format, ask.bit_rate);
    Some(response)
}

/// The formats the store keeps. Vorbis and FLAC are asked for rarely and stay live.
fn target_of(format: TranscodeFormat, bit_rate: i32) -> Option<Target> {
    let codec = match format {
        TranscodeFormat::Mp3 => Codec::Mp3,
        TranscodeFormat::Opus => Codec::Opus,
        TranscodeFormat::Aac => Codec::Aac,
        TranscodeFormat::Ogg | TranscodeFormat::Flac => return None,
    };
    let kbps = u32::try_from(bit_rate.clamp(32, 320)).ok()?;
    Some(Target { codec, kbps })
}

/// Whether an Octo app is saving the song on the device: it reads it once and keeps its own copy.
fn for_offline(headers: &HeaderMap) -> bool {
    headers
        .get("X-Octo-Purpose")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|purpose| purpose.trim().eq_ignore_ascii_case("offline"))
}
