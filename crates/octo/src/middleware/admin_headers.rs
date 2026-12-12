//! The admin security headers: the dashboard may be framed only by Octo itself, nothing sniffs
//! its answers into another type, no address leaks into a referrer, and admin answers (settings
//! among them) are never kept by a browser or proxy cache unless the endpoint says otherwise
//! (cover thumbnails do).

use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;

use super::admin_guard::is_admin_path;
use super::has_segment_prefix;

/// Whether a path is `/admin` or `/dashboard` (or below either): case-insensitive, at a segment
/// boundary, ignoring repeated slashes.
pub fn is_dashboard_path(path: &str) -> bool {
    has_segment_prefix(path, &["admin"]) || has_segment_prefix(path, &["dashboard"])
}

pub async fn admin_security_headers(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let api = is_admin_path(path);
    if !api && !is_dashboard_path(path) {
        return next.run(req).await;
    }
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    insert_security_headers(headers);
    if api && !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    res
}

/// Puts the headers every dashboard page and admin answer carries on `headers`.
pub(super) fn insert_security_headers(headers: &mut HeaderMap) {
    headers.insert("x-frame-options", HeaderValue::from_static("SAMEORIGIN"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'self'"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("same-origin"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashboard_paths_match_at_segment_boundaries_ignoring_case() {
        assert!(is_dashboard_path("/admin"));
        assert!(is_dashboard_path("/Admin/index.html"));
        assert!(is_dashboard_path("///admin"));
        assert!(is_dashboard_path("///Admin//index.html"));
        assert!(is_dashboard_path("/dashboard"));
        assert!(is_dashboard_path("/Dashboard/"));
        assert!(is_dashboard_path("///dashboard"));
        assert!(is_dashboard_path("///dashboard//"));
        assert!(!is_dashboard_path("/administrator"));
        assert!(!is_dashboard_path("///administrator"));
        assert!(!is_dashboard_path("/dashboardx"));
        assert!(!is_dashboard_path("///dashboardx"));
        assert!(!is_dashboard_path("/api/admin"));
        assert!(!is_dashboard_path("/api//admin/settings"));
    }
}
