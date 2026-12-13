//! On-the-fly ffmpeg audio transcoding, per-player bitrate cap resolution, and OpenSubsonic
//! `getTranscodeDecision` / `getTranscodeStream` handling for Octo's own library server.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use futures::Stream;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::io::ReaderStream;

/// Pipe read chunk size for ffmpeg transcode stdout.
const TRANSCODE_STREAM_BUFFER_BYTES: usize = 64 * 1024;

/// Bounds concurrent ffmpeg transcode workers to protect CPU/RAM under bursty client traffic.
static TRANSCODE_SEMAPHORE: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    let permits = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(4, 16);
    Arc::new(Semaphore::new(permits))
});

use crate::services::gate::file_lock::{FileKey, FileReadGuard, StreamGuard, file_locks, streams};
use crate::services::user_data::PlayerCapRecord;

use super::query::SongItem;

/// Supported audio output formats for library transcoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscodeFormat {
    Mp3,
    Opus,
    Aac,
    Ogg,
    Flac,
}

impl TranscodeFormat {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mp3" | "mpeg" => Some(Self::Mp3),
            "opus" => Some(Self::Opus),
            "aac" | "adts" | "m4a" => Some(Self::Aac),
            "ogg" | "oga" | "vorbis" => Some(Self::Ogg),
            "flac" => Some(Self::Flac),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Opus => "opus",
            Self::Aac => "aac",
            Self::Ogg => "ogg",
            Self::Flac => "flac",
        }
    }

    pub fn container(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Opus => "ogg",
            Self::Aac => "aac",
            Self::Ogg => "ogg",
            Self::Flac => "flac",
        }
    }

    pub fn codec(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Opus => "opus",
            Self::Aac => "aac",
            Self::Ogg => "vorbis",
            Self::Flac => "flac",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Mp3 => "audio/mpeg",
            Self::Opus => "audio/ogg",
            Self::Aac => "audio/aac",
            Self::Ogg => "audio/ogg",
            Self::Flac => "audio/flac",
        }
    }

    pub fn default_kbps(self) -> i32 {
        match self {
            Self::Mp3 => 192,
            Self::Opus => 128,
            Self::Aac => 256,
            Self::Ogg => 192,
            Self::Flac => 0,
        }
    }

    pub fn matches_suffix(self, suffix: &str) -> bool {
        let s = suffix.trim().to_ascii_lowercase();
        match self {
            Self::Mp3 => s == "mp3",
            Self::Opus => s == "opus",
            Self::Aac => matches!(s.as_str(), "aac" | "m4a"),
            Self::Ogg => matches!(s.as_str(), "ogg" | "oga"),
            Self::Flac => s == "flac",
        }
    }

    fn ffmpeg_output_args(self, kbps: i32) -> Vec<String> {
        let rate = kbps.clamp(32, 320);
        match self {
            Self::Mp3 => vec![
                "-c:a".into(),
                "libmp3lame".into(),
                "-b:a".into(),
                format!("{rate}k"),
                "-write_xing".into(),
                "0".into(),
                "-flush_packets".into(),
                "1".into(),
                "-f".into(),
                "mp3".into(),
            ],
            Self::Opus => vec![
                "-c:a".into(),
                "libopus".into(),
                "-b:a".into(),
                format!("{rate}k"),
                "-application".into(),
                "audio".into(),
                "-flush_packets".into(),
                "1".into(),
                "-f".into(),
                "ogg".into(),
            ],
            Self::Aac => vec![
                "-c:a".into(),
                "aac".into(),
                "-b:a".into(),
                format!("{rate}k"),
                "-flush_packets".into(),
                "1".into(),
                "-f".into(),
                "adts".into(),
            ],
            Self::Ogg => vec![
                "-c:a".into(),
                "libvorbis".into(),
                "-b:a".into(),
                format!("{rate}k"),
                "-flush_packets".into(),
                "1".into(),
                "-f".into(),
                "ogg".into(),
            ],
            Self::Flac => vec![
                "-c:a".into(),
                "flac".into(),
                "-compression_level".into(),
                "3".into(),
                "-flush_packets".into(),
                "1".into(),
                "-f".into(),
                "flac".into(),
            ],
        }
    }
}

/// Decision for serving a library song from `rest/stream`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamPlan {
    DirectPlay,
    Transcode {
        format: TranscodeFormat,
        bit_rate: i32,
        time_offset: u64,
    },
}

/// Computes the effective bitrate ceiling (kbps) as the minimum positive value across the
/// client request `maxBitRate`, the user's `roles.max_bit_rate`, and any per-player cap.
/// Returns `0` when no positive ceiling applies.
pub fn effective_bit_rate_cap(
    requested: Option<i32>,
    user_max_bit_rate: i32,
    player_cap: Option<&PlayerCapRecord>,
) -> i32 {
    let mut cap = 0i32;
    for candidate in [
        requested.unwrap_or(0),
        user_max_bit_rate,
        player_cap.map_or(0, |c| c.max_bit_rate),
    ] {
        if candidate > 0 && (cap == 0 || candidate < cap) {
            cap = candidate;
        }
    }
    cap
}

/// Decides whether `rest/stream` can direct-play the file from disk or must transcode via ffmpeg.
pub fn decide_stream_plan(
    source: &SongItem,
    req_format: Option<&str>,
    req_max_bit_rate: Option<i32>,
    time_offset: u64,
    user_max_bit_rate: i32,
    player_cap: Option<&PlayerCapRecord>,
) -> StreamPlan {
    let req_fmt_trimmed = req_format.map(str::trim).filter(|s| !s.is_empty());
    let req_raw = req_fmt_trimmed.is_some_and(|f| f.eq_ignore_ascii_case("raw"));

    let effective_cap = effective_bit_rate_cap(req_max_bit_rate, user_max_bit_rate, player_cap);
    let enforced_cap = effective_bit_rate_cap(None, user_max_bit_rate, player_cap);

    // Explicit `format=raw` bypasses transcoding unless a server-enforced user/player cap
    // requires downcoding or a timeOffset seek was requested.
    if req_raw && time_offset == 0 {
        let cap_forces_transcode =
            enforced_cap > 0 && (source.bit_rate == 0 || source.bit_rate > i64::from(enforced_cap));
        let player_fmt_forces = player_cap
            .and_then(|c| TranscodeFormat::parse(&c.format))
            .is_some_and(|fmt| !fmt.matches_suffix(&source.suffix));
        if !cap_forces_transcode && !player_fmt_forces {
            return StreamPlan::DirectPlay;
        }
    }

    let requested_target = req_fmt_trimmed
        .filter(|f| !f.eq_ignore_ascii_case("raw"))
        .and_then(TranscodeFormat::parse);
    let player_target = player_cap.and_then(|c| TranscodeFormat::parse(&c.format));
    // Server-configured player format caps take precedence over ad-hoc client format params.
    let target_format = player_target.or(requested_target);

    let format_differs = target_format.is_some_and(|fmt| !fmt.matches_suffix(&source.suffix));
    let bitrate_exceeds =
        effective_cap > 0 && (source.bit_rate == 0 || source.bit_rate > i64::from(effective_cap));
    let seek_offset = time_offset > 0;

    if !format_differs && !bitrate_exceeds && !seek_offset {
        return StreamPlan::DirectPlay;
    }

    let mut chosen_format = match target_format {
        Some(fmt) => fmt,
        None => {
            if bitrate_exceeds {
                // Keep lossy container if source is already MP3/Opus/AAC/Ogg, else transcode to MP3.
                match TranscodeFormat::parse(&source.suffix) {
                    Some(TranscodeFormat::Flac) | None => TranscodeFormat::Mp3,
                    Some(lossy) => lossy,
                }
            } else {
                TranscodeFormat::parse(&source.suffix).unwrap_or(TranscodeFormat::Mp3)
            }
        }
    };
    // Never allow `format=flac` (lossless) to bypass a server-enforced bitrate cap.
    if enforced_cap > 0 && chosen_format == TranscodeFormat::Flac {
        chosen_format = player_target
            .filter(|&fmt| fmt != TranscodeFormat::Flac)
            .unwrap_or(TranscodeFormat::Mp3);
    }

    let bit_rate = if chosen_format == TranscodeFormat::Flac {
        0
    } else if effective_cap > 0 {
        effective_cap.clamp(32, 320)
    } else {
        chosen_format.default_kbps()
    };

    StreamPlan::Transcode {
        format: chosen_format,
        bit_rate,
        time_offset,
    }
}

/// Spawns `ffmpeg` streaming stdout directly as a chunked HTTP response with `Accept-Ranges: none`.
/// Holding `Child` inside the response body stream ensures ffmpeg stays alive for the full stream
/// and is killed immediately via `kill_on_drop(true)` if the client disconnects.
pub async fn stream_transcoded(
    path: &Path,
    format: TranscodeFormat,
    bit_rate: i32,
    time_offset: u64,
    is_head: bool,
) -> std::io::Result<Response> {
    // Verify source file exists before spawning ffmpeg so missing files return a clean NotFound.
    let key = FileKey::of_path(path, &tokio::fs::metadata(path).await?);

    if is_head {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::OK;
        let out = response.headers_mut();
        out.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(format.content_type()),
        );
        out.insert(header::ACCEPT_RANGES, HeaderValue::from_static("none"));
        insert_transcode_telemetry_headers(out, format, bit_rate);
        return Ok(response);
    }

    let permit = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        Arc::clone(&*TRANSCODE_SEMAPHORE).acquire_owned(),
    )
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::WouldBlock, "transcode capacity saturated"))?
    .map_err(|_| std::io::Error::other("transcode concurrency semaphore closed"))?;

    // Absolutize or prefix relative paths so filenames starting with `-` or containing `scheme:`
    // can never be interpreted by ffmpeg as stdin or a protocol handler.
    let safe_input_path = safe_ffmpeg_input_path(path);

    let mut cmd = Command::new("ffmpeg");
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .args(conversion_args(
            format,
            bit_rate,
            time_offset,
            safe_input_path.as_os_str(),
        ));

    // ffmpeg opens the file by its path and reads it for as long as it runs: the shared side is
    // taken before it starts and held by the body until the stream ends.
    let counted = streams().begin(key);
    let header = file_locks().shared(key).await;
    let mut child = cmd.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("ffmpeg stdout pipe unavailable"))?;

    let stream = ChildStdoutStream {
        reader: ReaderStream::with_capacity(stdout, TRANSCODE_STREAM_BUFFER_BYTES),
        _child: child,
        _permit: permit,
        _header: header,
        _counted: counted,
    };

    Ok(live_response(Body::from_stream(stream), format, bit_rate))
}

/// A conversion sent as it is made: no length and no ranges.
pub(super) fn live_response(body: Body, format: TranscodeFormat, bit_rate: i32) -> Response {
    let mut response = Response::new(body);
    let out = response.headers_mut();
    out.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(format.content_type()),
    );
    out.insert(header::ACCEPT_RANGES, HeaderValue::from_static("none"));
    out.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-transform"),
    );
    insert_transcode_telemetry_headers(out, format, bit_rate);
    response
}

/// ffmpeg's arguments for `input` made into `format`, from `time_offset` seconds in. The same ask
/// always writes the same bytes (`bitexact`), so a copy kept on disk carries on from a stream that
/// was made live. Never add `-fflags nobuffer`: with it ffmpeg throws away the frames it read while
/// looking at the file, and every song loses its first 0.1 to 0.3 seconds.
pub(super) fn conversion_args(
    format: TranscodeFormat,
    bit_rate: i32,
    time_offset: u64,
    input: &OsStr,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "fatal",
        "-probesize",
        "131072",
        "-analyzeduration",
        "200000",
        "-threads",
        "2",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    if time_offset > 0 {
        args.extend(["-ss".into(), time_offset.to_string().into()]);
    }
    args.extend(["-i".into(), input.to_os_string()]);
    args.extend(
        [
            "-map",
            "0:a:0",
            "-vn",
            "-fflags",
            "+bitexact",
            "-flags:a",
            "+bitexact",
        ]
        .map(OsString::from),
    );
    args.extend(
        format
            .ffmpeg_output_args(bit_rate)
            .into_iter()
            .map(OsString::from),
    );
    args.push("pipe:1".into());
    args
}

pub(super) fn safe_ffmpeg_input_path(path: &Path) -> std::path::PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::path::Path::new(".").join(path)
}

pub(super) fn insert_transcode_telemetry_headers(
    out: &mut axum::http::HeaderMap,
    format: TranscodeFormat,
    bit_rate: i32,
) {
    out.insert(
        axum::http::header::HeaderName::from_static("x-octo-stream-mode"),
        HeaderValue::from_static("transcode"),
    );
    out.insert(
        axum::http::header::HeaderName::from_static("x-octo-transcode-format"),
        HeaderValue::from_static(format.codec()),
    );
    if bit_rate > 0
        && let Ok(v) = HeaderValue::from_str(&bit_rate.to_string())
    {
        out.insert(
            axum::http::header::HeaderName::from_static("x-octo-transcode-bitrate"),
            v,
        );
    }
}

struct ChildStdoutStream {
    reader: ReaderStream<ChildStdout>,
    _child: Child,
    _permit: OwnedSemaphorePermit,
    /// The file's shared lock for as long as the stream lives: ffmpeg reads the file by its path
    /// until it ends, and the child is killed when this drops. Declared after `_child`, so the
    /// kill is sent before the lock is let go.
    _header: FileReadGuard,
    _counted: StreamGuard,
}

impl Stream for ChildStdoutStream {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.reader).poll_next(cx)
    }
}

// -----------------------------------------------------------------------------
// OpenSubsonic `getTranscodeDecision` / `getTranscodeStream`
// -----------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TranscodeClientInfo {
    pub name: String,
    pub platform: String,
    pub max_audio_bitrate: u64,
    pub max_transcoding_audio_bitrate: u64,
    pub direct_play_profiles: Vec<DirectPlayProfile>,
    pub transcoding_profiles: Vec<TranscodingProfile>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DirectPlayProfile {
    pub containers: Vec<String>,
    pub audio_codecs: Vec<String>,
    pub protocols: Vec<String>,
    pub max_audio_channels: u32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TranscodingProfile {
    pub container: String,
    pub audio_codec: String,
    pub protocol: String,
    pub max_audio_channels: u32,
}

/// Decoded parameters from a `getTranscodeStream` `transcodeParams` token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTranscodeParams {
    pub format: TranscodeFormat,
    pub max_bit_rate: i32,
}

/// Encodes a compact, validated `transcodeParams` token (`format=mp3&maxBitRate=128`).
pub fn encode_transcode_params(format: TranscodeFormat, bit_rate: i32) -> String {
    if bit_rate > 0 {
        format!("format={}&maxBitRate={}", format.name(), bit_rate.clamp(32, 320))
    } else {
        format!("format={}", format.name())
    }
}

/// Parses and strictly validates a `transcodeParams` token produced by [`encode_transcode_params`]
/// (or compact `octo1-<codec>-<kbps>` form). Rejects unknown codecs or out-of-range bitrates.
pub fn parse_transcode_params(raw: &str) -> Option<ParsedTranscodeParams> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("octo1-") {
        let mut parts = rest.split('-');
        let fmt = TranscodeFormat::parse(parts.next()?)?;
        let kbps = parts
            .next()
            .and_then(|v| v.parse::<i32>().ok())
            .unwrap_or_else(|| fmt.default_kbps());
        if parts.next().is_some() {
            return None;
        }
        return Some(ParsedTranscodeParams {
            format: fmt,
            max_bit_rate: if fmt == TranscodeFormat::Flac {
                0
            } else {
                kbps.clamp(32, 320)
            },
        });
    }

    let mut format: Option<TranscodeFormat> = None;
    let mut max_bit_rate: i32 = 0;
    for pair in trimmed.split('&') {
        let (k, v) = pair.split_once('=')?;
        let k = k.trim();
        let v = v.trim();
        if k.eq_ignore_ascii_case("format") {
            format = Some(TranscodeFormat::parse(v)?);
        } else if k.eq_ignore_ascii_case("maxBitRate") {
            let parsed = v.parse::<i32>().ok()?;
            if !(0..=1024).contains(&parsed) {
                return None;
            }
            max_bit_rate = parsed;
        } else if k.eq_ignore_ascii_case("sig") {
            // Reserved optional signature slot.
        } else {
            return None;
        }
    }
    let fmt = format?;
    let clamped = if fmt == TranscodeFormat::Flac {
        0
    } else if max_bit_rate > 0 {
        max_bit_rate.clamp(32, 320)
    } else {
        fmt.default_kbps()
    };
    Some(ParsedTranscodeParams {
        format: fmt,
        max_bit_rate: clamped,
    })
}

/// Computes the OpenSubsonic `transcodeDecision` JSON object for a library song.
pub fn build_transcode_decision(
    source: &SongItem,
    client_info: Option<&TranscodeClientInfo>,
    req_format: Option<&str>,
    req_max_bit_rate: Option<i32>,
    user_max_bit_rate: i32,
    player_cap: Option<&PlayerCapRecord>,
) -> Value {
    let (src_container, src_codec) = source_container_and_codec(source);
    let src_bps = (source.bit_rate > 0).then_some((source.bit_rate as u64) * 1000);
    let source_stream = stream_details_json(
        src_container,
        src_codec,
        src_bps,
        source.channel_count,
        source.sampling_rate,
        source.bit_depth,
    );

    let server_cap_kbps = effective_bit_rate_cap(req_max_bit_rate, user_max_bit_rate, player_cap);
    let player_fmt = player_cap.and_then(|c| TranscodeFormat::parse(&c.format));
    let req_fmt = req_format
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("raw"))
        .and_then(TranscodeFormat::parse);

    // If no clientInfo JSON profiles were supplied, decide purely from query/user/player caps.
    let Some(info) =
        client_info.filter(|ci| !ci.direct_play_profiles.is_empty() || !ci.transcoding_profiles.is_empty())
    else {
        let plan = decide_stream_plan(
            source,
            req_format,
            req_max_bit_rate,
            0,
            user_max_bit_rate,
            player_cap,
        );
        return match plan {
            StreamPlan::DirectPlay => json!({
                "canDirectPlay": true,
                "canTranscode": false,
                "sourceStream": source_stream,
            }),
            StreamPlan::Transcode { format, bit_rate, .. } => {
                let params_token = encode_transcode_params(format, bit_rate);
                let out_bps = (bit_rate > 0).then_some((bit_rate as u64) * 1000);
                json!({
                    "canDirectPlay": false,
                    "canTranscode": true,
                    "transcodeReason": ["AudioBitrateNotSupported"],
                    "transcodeParams": params_token,
                    "sourceStream": source_stream,
                    "transcodeStream": stream_details_json(
                        format.container(),
                        format.codec(),
                        out_bps,
                        source.channel_count.clamp(1, 2),
                        source.sampling_rate,
                        None,
                    ),
                })
            }
        };
    };

    let channels_needed = u32::try_from(source.channel_count.max(1)).unwrap_or(2);
    let http_ok = |protocol: &str| {
        let p = protocol.trim();
        p.is_empty() || p.eq_ignore_ascii_case("http")
    };
    let channels_ok = |max: u32| max == 0 || max >= channels_needed;
    let fits_container = |p: &DirectPlayProfile| {
        p.containers.is_empty() || p.containers.iter().any(|c| same_container(c, src_container))
    };
    let fits_codec = |p: &DirectPlayProfile| {
        p.audio_codecs.is_empty()
            || p.audio_codecs
                .iter()
                .any(|c| c.trim().eq_ignore_ascii_case(src_codec))
    };

    let client_rate_ok =
        info.max_audio_bitrate == 0 || src_bps.is_some_and(|bps| bps <= info.max_audio_bitrate);
    let server_rate_ok =
        server_cap_kbps == 0 || (source.bit_rate > 0 && source.bit_rate <= i64::from(server_cap_kbps));
    let forced_fmt_ok = req_fmt
        .or(player_fmt)
        .is_none_or(|f| f.matches_suffix(&source.suffix));

    let direct_profile_ok = info.direct_play_profiles.iter().any(|p| {
        fits_container(p)
            && fits_codec(p)
            && (p.protocols.is_empty() || p.protocols.iter().any(|proto| http_ok(proto)))
            && channels_ok(p.max_audio_channels)
    });

    if direct_profile_ok && client_rate_ok && server_rate_ok && forced_fmt_ok {
        return json!({
            "canDirectPlay": true,
            "canTranscode": false,
            "sourceStream": source_stream,
        });
    }

    let mut reasons: Vec<&str> = Vec::new();
    if !info.direct_play_profiles.iter().any(fits_container) {
        reasons.push("ContainerNotSupported");
    } else if !info
        .direct_play_profiles
        .iter()
        .any(|p| fits_container(p) && fits_codec(p))
    {
        reasons.push("AudioCodecNotSupported");
    }
    if !client_rate_ok || !server_rate_ok {
        reasons.push("AudioBitrateNotSupported");
    }
    if reasons.is_empty() {
        reasons.push("ContainerNotSupported");
    }

    let chosen_format = req_fmt.or(player_fmt).or_else(|| {
        info.transcoding_profiles.iter().find_map(|p| {
            if !http_ok(&p.protocol) || !channels_ok(p.max_audio_channels) {
                return None;
            }
            TranscodeFormat::parse(&p.audio_codec).or_else(|| TranscodeFormat::parse(&p.container))
        })
    });

    let Some(format) = chosen_format else {
        return json!({
            "canDirectPlay": false,
            "canTranscode": false,
            "transcodeReason": reasons,
            "errorReason": "No compatible transcoding profile supported (mp3, opus, aac, ogg, flac)",
            "sourceStream": source_stream,
        });
    };

    let client_ceiling_bps = if info.max_transcoding_audio_bitrate > 0 {
        info.max_transcoding_audio_bitrate
    } else {
        info.max_audio_bitrate
    };
    let client_kbps = if client_ceiling_bps > 0 {
        i32::try_from(client_ceiling_bps / 1000).unwrap_or(320)
    } else {
        0
    };
    let final_cap = effective_bit_rate_cap((client_kbps > 0).then_some(client_kbps), server_cap_kbps, None);
    let bit_rate = if format == TranscodeFormat::Flac {
        0
    } else if final_cap > 0 {
        final_cap.clamp(32, 320)
    } else {
        format.default_kbps()
    };

    let params_token = encode_transcode_params(format, bit_rate);
    let out_bps = (bit_rate > 0).then_some((bit_rate as u64) * 1000);
    json!({
        "canDirectPlay": false,
        "canTranscode": true,
        "transcodeReason": reasons,
        "transcodeParams": params_token,
        "sourceStream": source_stream,
        "transcodeStream": stream_details_json(
            format.container(),
            format.codec(),
            out_bps,
            source.channel_count.clamp(1, 2),
            source.sampling_rate,
            None,
        ),
    })
}

fn source_container_and_codec(source: &SongItem) -> (&'static str, &'static str) {
    let ct_lower = source.content_type.to_ascii_lowercase();
    match source.suffix.trim().to_ascii_lowercase().as_str() {
        "mp3" => ("mp3", "mp3"),
        "flac" => ("flac", "flac"),
        "opus" => ("ogg", "opus"),
        "ogg" | "oga" => ("ogg", "vorbis"),
        "m4a" | "mp4" => {
            // Distinguish lossless ALAC inside an `.m4a` container from lossy AAC.
            let is_alac = ct_lower.contains("alac")
                || (source.bit_depth.is_some_and(|d| d >= 16) && source.bit_rate > 400);
            if is_alac { ("mp4", "alac") } else { ("mp4", "aac") }
        }
        "aac" => ("aac", "aac"),
        "wav" => ("wav", "pcm"),
        "webm" => ("webm", "opus"),
        "alac" => ("mp4", "alac"),
        "aiff" | "aif" => ("aiff", "pcm"),
        _ => ("mp3", "mp3"),
    }
}

fn same_container(candidate: &str, actual: &str) -> bool {
    let a = candidate.trim().to_ascii_lowercase();
    let b = actual.trim().to_ascii_lowercase();
    if a == b {
        return true;
    }
    matches!(
        (a.as_str(), b.as_str()),
        ("m4a", "mp4") | ("mp4", "m4a") | ("oga", "ogg") | ("ogg", "oga") | ("opus", "ogg")
    )
}

fn stream_details_json(
    container: &str,
    codec: &str,
    audio_bitrate: Option<u64>,
    channel_count: i64,
    sample_rate: i64,
    bit_depth: Option<i64>,
) -> Value {
    let mut obj = Map::new();
    obj.insert("protocol".into(), "http".into());
    obj.insert("container".into(), container.into());
    obj.insert("codec".into(), codec.into());
    if let Some(bps) = audio_bitrate {
        obj.insert("audioBitrate".into(), bps.into());
    }
    if channel_count > 0 {
        obj.insert("audioChannelCount".into(), channel_count.into());
    }
    if sample_rate > 0 {
        obj.insert("audioSamplerate".into(), sample_rate.into());
    }
    if let Some(depth) = bit_depth.filter(|&d| d > 0) {
        obj.insert("audioBitDepth".into(), depth.into());
    }
    Value::Object(obj)
}

#[cfg(test)]
mod pack1_tests {
    use super::*;
    use crate::services::library_server::query::ReplayGainItem;

    fn sample_song(
        suffix: &str,
        content_type: &str,
        bit_rate: i64,
        bit_depth: Option<i64>,
        channels: i64,
    ) -> SongItem {
        SongItem {
            id: "s1".into(),
            parent: "p1".into(),
            title: "Track".into(),
            album: "Album".into(),
            artist: "Artist".into(),
            album_artist: "Artist".into(),
            track: 1,
            disc_number: 1,
            year: 2025,
            genre: "Electronic".into(),
            genres: vec!["Electronic".into()],
            cover_art: "mf-s1".into(),
            size: 1_000_000,
            content_type: content_type.into(),
            suffix: suffix.into(),
            duration: 180,
            bit_rate,
            bit_depth,
            sampling_rate: 44100,
            channel_count: channels,
            path: "a/b.m4a".into(),
            created: "2026-01-01T00:00:00Z".into(),
            album_id: "al1".into(),
            artist_id: "ar1".into(),
            explicit_status: String::new(),
            mbz_recording_id: String::new(),
            replay_gain: ReplayGainItem::default(),
            bpm: None,
            comment: String::new(),
            sort_name: "track".into(),
            compilation: false,
            starred: None,
            user_rating: 0,
            play_count: 0,
            played: None,
            os: Default::default(),
        }
    }

    #[test]
    fn m4a_distinguishes_alac_from_aac_and_clamps_channels() {
        let alac = sample_song("m4a", "audio/mp4", 980, Some(24), 1);
        assert_eq!(source_container_and_codec(&alac), ("mp4", "alac"));
        let aac = sample_song("m4a", "audio/mp4", 256, None, 2);
        assert_eq!(source_container_and_codec(&aac), ("mp4", "aac"));

        let mono_decision = build_transcode_decision(&alac, None, Some("opus"), Some(128), 0, None);
        assert_eq!(mono_decision["transcodeStream"]["audioChannelCount"], 1);

        let surround = sample_song("flac", "audio/flac", 2400, Some(24), 6);
        let surround_decision = build_transcode_decision(&surround, None, Some("opus"), Some(192), 0, None);
        assert_eq!(surround_decision["transcodeStream"]["audioChannelCount"], 2);
    }
}
