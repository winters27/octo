//! CORS with Octo's default policy: any origin, any method, any header, and the exposed
//! headers `X-Content-Duration`, `X-Total-Count`, `X-Nd-Authorization`. Subsonic web players on
//! any origin need it.
//!
//! The headers on the wire are exactly these, which tower-http's `CorsLayer` does not write
//! byte for byte:
//!
//! - A request without `Origin` is left alone.
//! - A preflight (`OPTIONS` with `Origin` and `Access-Control-Request-Method`) is answered here
//!   with `204`, no body and no `Content-Type`: `Access-Control-Allow-Headers` echoing the
//!   requested headers (trimmed, comma-joined without spaces; absent when none were asked for),
//!   `Access-Control-Allow-Methods` echoing the requested method, and
//!   `Access-Control-Allow-Origin: *`.
//! - Any other request with `Origin` gets `Access-Control-Allow-Origin: *` and
//!   `Access-Control-Expose-Headers: X-Content-Duration,X-Octo-Duration-Ms,X-Octo-Seconds,X-Total-Count,X-Nd-Authorization`,
//!   on every status, errors included. No `Vary`.
//!
//! On `/api/admin*` the admin guard, which runs outside this layer, answers the preflight first
//! and strips these headers again.

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;

use super::has_segment_prefix;

/// The exposed headers on standard Subsonic API routes, comma-joined without spaces.
pub const EXPOSED_HEADERS: &str =
    "X-Content-Duration,X-Octo-Duration-Ms,X-Octo-Seconds,X-Total-Count,X-Nd-Authorization";

/// Extended exposed headers on media, cover art, transcode, and share routes so browser web
/// players can read range, ETag, and stream telemetry headers cross-origin.
pub const MEDIA_EXPOSED_HEADERS: &str = "X-Content-Duration,X-Octo-Duration-Ms,X-Octo-Seconds,X-Total-Count,X-Nd-Authorization,Accept-Ranges,Content-Range,Content-Length,ETag,X-Octo-Stream-Mode,X-Octo-Transcode-Format,X-Octo-Transcode-Bitrate,X-Octo-Video";

/// Whether a path serves media, cover art, or public shares where shared caches must vary by
/// `Origin` to prevent CORS cache poisoning when `<audio crossorigin="anonymous">` reuses a URL.
pub fn is_media_or_cover_path(path: &str) -> bool {
    let p = path.trim_end_matches('/');
    let lower = p.to_ascii_lowercase();
    let base = lower.strip_suffix(".view").unwrap_or(&lower);
    matches!(
        base,
        "/rest/stream" | "/rest/download" | "/rest/getcoverart" | "/rest/gettranscodestream"
    ) || lower.starts_with("/share/")
}

/// Whether a path is `/api/family` or below it (ignoring case and repeated slashes, at a segment
/// boundary): the Family page's own API, which no other website may read or call.
pub fn is_family_api_path(path: &str) -> bool {
    has_segment_prefix(path, &["api", "family"])
}

pub async fn cors(req: Request, next: Next) -> Response {
    let media_route = is_media_or_cover_path(req.uri().path());
    if !req.headers().contains_key(header::ORIGIN) {
        let mut res = next.run(req).await;
        if media_route {
            res.headers_mut()
                .append(header::VARY, HeaderValue::from_static("Origin"));
        }
        return res;
    }
    if is_family_api_path(req.uri().path()) {
        // No CORS here at all: a preflight is answered without approval, which the browser
        // takes as a refusal, and an answer carries no header that lets another site read it.
        if req.method() == Method::OPTIONS
            && req.headers().contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
        {
            let mut res = Response::new(Body::empty());
            *res.status_mut() = StatusCode::NO_CONTENT;
            return res;
        }
        return next.run(req).await;
    }
    if req.method() == Method::OPTIONS
        && let Some(requested_method) = req.headers().get(header::ACCESS_CONTROL_REQUEST_METHOD)
    {
        return preflight(requested_method.clone(), &req);
    }
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(if media_route {
            MEDIA_EXPOSED_HEADERS
        } else {
            EXPOSED_HEADERS
        }),
    );
    if media_route {
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
    }
    res
}

fn preflight(requested_method: HeaderValue, req: &Request) -> Response {
    let mut res = Response::new(Body::empty());
    *res.status_mut() = StatusCode::NO_CONTENT;
    let requested_headers: Vec<String> = req
        .headers()
        .get_all(header::ACCESS_CONTROL_REQUEST_HEADERS)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_string)
        .collect();
    let headers = res.headers_mut();
    if !requested_headers.is_empty()
        && let Ok(v) = HeaderValue::from_str(&requested_headers.join(","))
    {
        headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, v);
    }
    headers.insert(header::ACCESS_CONTROL_ALLOW_METHODS, requested_method);
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_or_cover_path_detection_matches_stream_cover_download_and_share() {
        assert!(is_media_or_cover_path("/rest/stream"));
        assert!(is_media_or_cover_path("/rest/stream.view"));
        assert!(is_media_or_cover_path("/rest/getCoverArt.view"));
        assert!(is_media_or_cover_path("/rest/download"));
        assert!(is_media_or_cover_path("/rest/getTranscodeStream"));
        assert!(is_media_or_cover_path("/share/abc123/stream/s1"));
        assert!(!is_media_or_cover_path("/rest/testPing"));
        assert!(!is_media_or_cover_path("/rest/getAlbumList2"));
    }

    #[test]
    fn family_api_paths_match_ignoring_case_and_repeated_slashes() {
        assert!(is_family_api_path("/api/family"));
        assert!(is_family_api_path("/API/Family/settings"));
        assert!(is_family_api_path("/api//family/settings"));
        assert!(is_family_api_path("///api///family"));
        assert!(!is_family_api_path("/api/familyx"));
        assert!(!is_family_api_path("/api/admin"));
    }
}
