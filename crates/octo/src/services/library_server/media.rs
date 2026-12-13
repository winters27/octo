//! Direct disk media streaming (`rest/stream`, `HEAD`, `rest/download`) and in-process audio
//! stream opening (`open_audio_stream`) for Octo's own library.
//!
//! The tag bytes at the head of a range (and an MP3's ID3v1 tail) are read at once under the
//! file's shared lock; the audio between streams from `tokio::fs::File` through `ReaderStream`
//! with no lock held, never loading a whole audio file into RAM. Every body counts as a stream
//! of its file until it is dropped.

use std::io::SeekFrom;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use std::io::{Read, Seek};

use bytes::Bytes;
use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use crate::controllers::subsonic::media::content_type_for_file;
use crate::http::static_files::{RangeOutcome, parse_range};
use crate::services::gate::file_lock::{
    FileKey, FileLocks, GuardedStream, StreamGuard, file_locks, header_span, streams,
};
use crate::services::i_download_service::{AudioStream, DirectStreamInfo};

use super::query::ResolvedSongFile;

/// Streaming chunk buffer for direct disk audio playback (reduces per-chunk blocking pool hops
/// by 32x versus `ReaderStream`'s default 4 KB buffer).
const DIRECT_STREAM_BUFFER_BYTES: usize = 128 * 1024;
/// Upper bound for any single in-memory header or tail buffer read under the shared file lock.
const MAX_LOCKED_SPAN_BYTES: u64 = 16 * 1024 * 1024;

/// Serves an audio file directly from disk with HTTP Range (`206` / `416`), `If-Range`,
/// `ETag`, `Last-Modified`, `Accept-Ranges: bytes`, `HEAD` empty-body headers, and optional
/// `Content-Disposition: attachment` for `rest/download`.
pub async fn serve_library_file(
    path: &Path,
    headers: &HeaderMap,
    is_head: bool,
    download_filename: Option<&str>,
) -> std::io::Result<Response> {
    let file = tokio::fs::File::open(path).await?;
    let key = FileKey::of_path(path, &file.metadata().await?);
    // Counted before the length is read and before the tag bytes are locked, so a writer that
    // rewrites the whole file in place either sees this stream or has finished.
    let stream = (!is_head).then(|| streams().begin(key));
    // The length is read under the shared side: a write that resizes the file in place and took
    // the lock before this stream was counted finishes first.
    let meta = {
        let _held = file_locks().shared(key).await;
        file.metadata().await?
    };
    let length = meta.len();
    let modified = meta.modified().ok();
    let content_type = content_type_for_file(&path.to_string_lossy());
    let etag = file_etag(length, modified);
    let last_modified = modified.map(httpdate::fmt_http_date);

    let range_allowed = if_range_allows(headers, &etag, modified);
    let range = if range_allowed {
        headers
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .map(|v| parse_range(v, length))
            .unwrap_or(RangeOutcome::Whole)
    } else {
        RangeOutcome::Whole
    };

    let (status, from, count, content_range) = match range {
        RangeOutcome::Whole => (StatusCode::OK, 0, length, None),
        RangeOutcome::Partial(from, to) => (
            StatusCode::PARTIAL_CONTENT,
            from,
            to - from + 1,
            Some(format!("bytes {from}-{to}/{length}")),
        ),
        RangeOutcome::Unsatisfiable => {
            return Ok(range_not_satisfiable(
                length,
                content_type,
                &etag,
                last_modified.as_deref(),
            ));
        }
    };

    let body = match stream {
        Some(stream) => Body::from_stream(
            guarded_range(file, key, stream, from, from + count, length, suffix_of(path)).await?,
        ),
        None => Body::empty(),
    };

    let mut response = Response::new(body);
    *response.status_mut() = status;
    let out = response.headers_mut();
    out.insert(header::CONTENT_LENGTH, HeaderValue::from(count));
    out.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type).unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    out.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    out.insert(
        header::HeaderName::from_static("x-octo-stream-mode"),
        HeaderValue::from_static("direct"),
    );
    out.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    if let Ok(val) = HeaderValue::from_str(&etag) {
        out.insert(header::ETAG, val);
    }
    if let Some(lm) = last_modified.and_then(|s| HeaderValue::from_str(&s).ok()) {
        out.insert(header::LAST_MODIFIED, lm);
    }
    if let Some(cr) = content_range.and_then(|s| HeaderValue::from_str(&s).ok()) {
        out.insert(header::CONTENT_RANGE, cr);
    }
    if let Some(raw_name) = download_filename {
        let safe = sanitize_download_filename(raw_name);
        let disposition = format!("attachment; filename=\"{safe}\"");
        if let Ok(val) = HeaderValue::from_str(&disposition) {
            out.insert(header::CONTENT_DISPOSITION, val);
        }
    }
    Ok(response)
}

/// A finished conversion from its open file, with its exact length and one byte range. `etag`
/// names the source it was made from, so a client holding part of it never carries on with
/// another file's bytes.
pub(super) async fn serve_finished_copy(
    mut file: tokio::fs::File,
    length: u64,
    etag: &str,
    content_type: &'static str,
    headers: &HeaderMap,
    is_head: bool,
) -> std::io::Result<Response> {
    let range = headers
        .get(header::RANGE)
        .filter(|_| if_range_allows(headers, etag, None))
        .and_then(|value| value.to_str().ok())
        .map_or(RangeOutcome::Whole, |value| parse_range(value, length));
    let (from, count, content_range) = match range {
        RangeOutcome::Whole => (0, length, None),
        RangeOutcome::Partial(from, to) => (from, to - from + 1, Some(format!("bytes {from}-{to}/{length}"))),
        RangeOutcome::Unsatisfiable => return Ok(range_not_satisfiable(length, content_type, etag, None)),
    };
    let body = if is_head {
        Body::empty()
    } else {
        file.seek(SeekFrom::Start(from)).await?;
        Body::from_stream(ReaderStream::with_capacity(
            file.take(count),
            DIRECT_STREAM_BUFFER_BYTES,
        ))
    };
    let mut response = Response::new(body);
    let out = response.headers_mut();
    out.insert(header::CONTENT_LENGTH, HeaderValue::from(count));
    out.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    out.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    out.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    if let Ok(etag) = HeaderValue::from_str(etag) {
        out.insert(header::ETAG, etag);
    }
    if let Some(range) = content_range.and_then(|range| HeaderValue::from_str(&range).ok()) {
        out.insert(header::CONTENT_RANGE, range);
        *response.status_mut() = StatusCode::PARTIAL_CONTENT;
    }
    Ok(response)
}

/// Opens a direct local disk audio stream for in-process consumers such as Continuous Radio.
pub async fn open_library_audio_stream(resolved: &ResolvedSongFile) -> std::io::Result<DirectStreamInfo> {
    let (audio_stream, length) = open_guarded_stream(&resolved.path).await?;
    let content_type = content_type_for_file(&resolved.path.to_string_lossy()).to_string();
    Ok(DirectStreamInfo {
        audio_stream,
        content_type,
        content_length: Some(length),
        quality: Some("octo-library-raw".to_string()),
        status_code: 200,
        content_range: None,
        video_id: None,
        itag: None,
        seconds: (resolved.song.duration > 0).then_some(resolved.song.duration as i32),
    })
}

/// A whole library file as one stream, counted as a stream of the file; and its length.
pub(crate) async fn open_guarded_stream(path: &Path) -> std::io::Result<(AudioStream, u64)> {
    let file = tokio::fs::File::open(path).await?;
    let key = FileKey::of_path(path, &file.metadata().await?);
    let stream = streams().begin(key);
    // Read under the shared side, after the stream is counted, as `serve_library_file` does.
    let length = {
        let _held = file_locks().shared(key).await;
        file.metadata().await?.len()
    };
    let body = guarded_range(file, key, stream, 0, length, length, suffix_of(path)).await?;
    Ok((body, length))
}

pub(crate) fn suffix_of(path: &Path) -> String {
    path.extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Bytes `[from, end)` of an open file: the tag bytes read at once under the shared lock, the
/// audio between streamed from disk with no lock held.
pub(crate) async fn guarded_range(
    file: tokio::fs::File,
    key: FileKey,
    stream: StreamGuard,
    from: u64,
    end: u64,
    total: u64,
    suffix: String,
) -> std::io::Result<AudioStream> {
    let std_file = file.into_std().await;
    let (std_file, parts) = tokio::task::spawn_blocking(move || {
        let mut file = std_file;
        let parts = locked_parts(&file_locks(), &mut file, key, from, end, total, &suffix)?;
        Ok::<_, std::io::Error>((file, parts))
    })
    .await
    .map_err(std::io::Error::other)??;
    let mut file = tokio::fs::File::from_std(std_file);
    file.seek(SeekFrom::Start(parts.middle_from)).await?;
    let middle = ReaderStream::with_capacity(
        file.take(parts.middle_to - parts.middle_from),
        DIRECT_STREAM_BUFFER_BYTES,
    );
    let head =
        futures::stream::iter((!parts.head.is_empty()).then_some(Ok::<Bytes, std::io::Error>(parts.head)));
    let tail =
        futures::stream::iter((!parts.tail.is_empty()).then_some(Ok::<Bytes, std::io::Error>(parts.tail)));
    Ok(Box::pin(GuardedStream::new(
        head.chain(middle).chain(tail),
        stream,
    )))
}

/// The head and tail bytes of a range, read under the file's shared lock, and the part between.
struct Parts {
    head: Bytes,
    middle_from: u64,
    middle_to: u64,
    tail: Bytes,
}

fn locked_parts(
    locks: &FileLocks,
    file: &mut std::fs::File,
    key: FileKey,
    from: u64,
    end: u64,
    total: u64,
    suffix: &str,
) -> std::io::Result<Parts> {
    let _held = locks.shared_blocking(key);
    let span = header_span(file, total, suffix)?;
    let middle_from = span
        .head_end
        .clamp(from, end)
        .min(from.saturating_add(MAX_LOCKED_SPAN_BYTES));
    let middle_to = span
        .tail_from
        .unwrap_or(end)
        .clamp(middle_from, end)
        .max(end.saturating_sub(MAX_LOCKED_SPAN_BYTES));
    let head = read_span(file, from, middle_from)?;
    let tail = read_span(file, middle_to, end)?;
    Ok(Parts {
        head,
        middle_from,
        middle_to,
        tail,
    })
}

fn read_span(file: &mut std::fs::File, from: u64, to: u64) -> std::io::Result<Bytes> {
    if to <= from {
        return Ok(Bytes::new());
    }
    let span_len = to - from;
    if span_len > MAX_LOCKED_SPAN_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("locked media span ({span_len} bytes) exceeds 16 MiB cap"),
        ));
    }
    file.seek(SeekFrom::Start(from))?;
    let len = usize::try_from(span_len).map_err(std::io::Error::other)?;
    let mut bytes = vec![0u8; len];
    file.read_exact(&mut bytes)?;
    Ok(Bytes::from(bytes))
}

fn range_not_satisfiable(
    length: u64,
    content_type: &str,
    etag: &str,
    last_modified: Option<&str>,
) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
    let out = response.headers_mut();
    if let Ok(range) = HeaderValue::from_str(&format!("bytes */{length}")) {
        out.insert(header::CONTENT_RANGE, range);
    }
    out.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    out.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    out.insert(
        header::HeaderName::from_static("x-octo-stream-mode"),
        HeaderValue::from_static("direct"),
    );
    out.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type).unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    out.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    if let Ok(val) = HeaderValue::from_str(etag) {
        out.insert(header::ETAG, val);
    }
    if let Some(lm) = last_modified.and_then(|s| HeaderValue::from_str(s).ok()) {
        out.insert(header::LAST_MODIFIED, lm);
    }
    response
}

fn file_etag(length: u64, modified: Option<SystemTime>) -> String {
    let nanos = modified
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("\"{length:x}-{nanos:x}\"")
}

/// Evaluates `If-Range` against the file's strong ETag or HTTP last-modified date.
fn if_range_allows(headers: &HeaderMap, etag: &str, modified: Option<SystemTime>) -> bool {
    let Some(value) = headers.get(header::IF_RANGE).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let value = value.trim();
    if value.starts_with('"') {
        return value == etag;
    }
    if value.starts_with("W/") {
        return false;
    }
    match (httpdate::parse_http_date(value).ok(), modified) {
        (Some(if_date), Some(file_mod)) => {
            // HTTP dates have 1-second resolution; compare truncated to whole seconds.
            let file_secs = file_mod
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let req_secs = if_date
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            file_secs <= req_secs
        }
        _ => false,
    }
}

/// Sanitizes a filename for use in a quoted `Content-Disposition: attachment; filename="..."`
/// header value.
pub fn sanitize_download_filename(raw: &str) -> String {
    let base = Path::new(raw).file_name().and_then(|n| n.to_str()).unwrap_or(raw);
    let cleaned: String = base
        .chars()
        .filter(|&c| !c.is_control() && c != '"' && c != '\\' && c != '/' && c != ';')
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "track".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn read_span_rejects_oversized_allocation_and_locked_parts_caps_head_to_16_mib() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("huge-header.mp3");
        let total = 17 * 1024 * 1024 + 512;
        {
            let mut f = std::fs::File::create(&path).expect("create mp3");
            let id3_header: [u8; 10] = [b'I', b'D', b'3', 3, 0, 0, 0x08, 0x40, 0x00, 0x00];
            f.write_all(&id3_header).expect("write id3 header");
            f.set_len(total).expect("extend sparse file");
        }

        let mut file = std::fs::File::open(&path).expect("open mp3");
        let err = read_span(&mut file, 0, MAX_LOCKED_SPAN_BYTES + 1)
            .expect_err("oversized read_span must fail cleanly");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let locks = FileLocks::default();
        let meta = file.metadata().expect("metadata");
        let key = FileKey::of_path(&path, &meta);
        let parts = locked_parts(&locks, &mut file, key, 0, total, total, "mp3")
            .expect("locked_parts caps head buffer cleanly");
        assert_eq!(parts.head.len() as u64, MAX_LOCKED_SPAN_BYTES);
        assert_eq!(parts.middle_from, MAX_LOCKED_SPAN_BYTES);
        assert!(parts.middle_to > parts.middle_from);
        assert!(parts.tail.len() <= 128);
    }

    #[tokio::test]
    async fn serve_library_file_emits_private_no_cache_with_etag_and_last_modified() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("track.mp3");
        std::fs::write(&path, b"ID3\x03\x00\x00\x00\x00\x00\x00audio-bytes-here").expect("write mp3");

        let resp = serve_library_file(&path, &HeaderMap::new(), false, None)
            .await
            .expect("serve ok");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-cache")
        );
        assert!(resp.headers().get(header::ETAG).is_some());
        assert!(resp.headers().get(header::LAST_MODIFIED).is_some());

        let head = serve_library_file(&path, &HeaderMap::new(), true, None)
            .await
            .expect("head ok");
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(
            head.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-cache")
        );

        let mut range_headers = HeaderMap::new();
        range_headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-3"));
        let partial = serve_library_file(&path, &range_headers, false, None)
            .await
            .expect("range ok");
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            partial
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-cache")
        );
    }
}
