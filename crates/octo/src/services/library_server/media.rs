//! Direct disk media streaming (`rest/stream`, `HEAD`, `rest/download`) and in-process audio
//! stream opening (`open_audio_stream`) for Octo's own library.
//!
//! Every byte streams directly from `tokio::fs::File` through `ReaderStream` with `AsyncReadExt::take`
//! for bounded ranges, never loading a whole audio file into RAM.

use std::io::SeekFrom;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use crate::controllers::subsonic::media::content_type_for_file;
use crate::http::static_files::{RangeOutcome, parse_range};
use crate::services::i_download_service::DirectStreamInfo;

use super::query::ResolvedSongFile;

/// Streaming chunk buffer for direct disk audio playback (reduces per-chunk blocking pool hops
/// by 32x versus `ReaderStream`'s default 4 KB buffer).
const DIRECT_STREAM_BUFFER_BYTES: usize = 128 * 1024;

/// Serves an audio file directly from disk with HTTP Range (`206` / `416`), `If-Range`,
/// `ETag`, `Last-Modified`, `Accept-Ranges: bytes`, `HEAD` empty-body headers, and optional
/// `Content-Disposition: attachment` for `rest/download`.
pub async fn serve_library_file(
    path: &Path,
    headers: &HeaderMap,
    is_head: bool,
    download_filename: Option<&str>,
) -> std::io::Result<Response> {
    let mut file = tokio::fs::File::open(path).await?;
    let meta = file.metadata().await?;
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

    let body = if is_head {
        Body::empty()
    } else {
        if from > 0 {
            file.seek(SeekFrom::Start(from)).await?;
        }
        Body::from_stream(ReaderStream::with_capacity(
            file.take(count),
            DIRECT_STREAM_BUFFER_BYTES,
        ))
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

/// Opens a direct local disk audio stream for in-process consumers such as Continuous Radio.
pub async fn open_library_audio_stream(resolved: &ResolvedSongFile) -> std::io::Result<DirectStreamInfo> {
    let file = tokio::fs::File::open(&resolved.path).await?;
    let length = file.metadata().await?.len();
    let content_type = content_type_for_file(&resolved.path.to_string_lossy()).to_string();
    Ok(DirectStreamInfo {
        audio_stream: Box::pin(ReaderStream::with_capacity(file, DIRECT_STREAM_BUFFER_BYTES)),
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
