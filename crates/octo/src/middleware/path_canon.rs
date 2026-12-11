//! One spelling of the request path before any gate reads it. Repeated slashes collapse to
//! one, so the admin port split, the admin guard and the sign-in gate judge the same path the
//! router later matches (the router drops empty segments, so `//api/admin` would otherwise
//! reach the admin handlers past gates that only know `/api/admin`). A path whose
//! percent-decoded segments include `.` or `..` is refused, so a relayed request never walks
//! out of the folder it names.

use axum::extract::Request;
use axum::http::{StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use octo_core::common::dotnet::unescape_data_string;

pub async fn path_canon(mut req: Request, next: Next) -> Response {
    if has_dot_segment(req.uri().path()) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if req.uri().path().contains("//") {
        let Some(uri) = with_path(req.uri(), &collapse_slashes(req.uri().path())) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        *req.uri_mut() = uri;
    }
    next.run(req).await
}

pub(crate) fn collapse_slashes(path: &str) -> String {
    let mut collapsed = String::with_capacity(path.len());
    let mut after_slash = false;
    for c in path.chars() {
        if c == '/' && after_slash {
            continue;
        }
        after_slash = c == '/';
        collapsed.push(c);
    }
    collapsed
}

pub(crate) fn has_dot_segment(path: &str) -> bool {
    let mut decoded = path.to_string();
    for _ in 0..4 {
        let next = unescape_data_string(&decoded);
        if next == decoded {
            break;
        }
        decoded = next;
    }
    decoded
        .split(['/', '\\'])
        .any(|segment| segment == "." || segment == "..")
}

fn with_path(uri: &Uri, path: &str) -> Option<Uri> {
    let path_and_query = match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    };
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = Some(path_and_query.parse().ok()?);
    Uri::from_parts(parts).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_slashes_collapse_and_single_ones_stay() {
        assert_eq!(collapse_slashes("//api/admin/settings"), "/api/admin/settings");
        assert_eq!(collapse_slashes("/api//admin///settings"), "/api/admin/settings");
        assert_eq!(collapse_slashes("/rest/ping.view"), "/rest/ping.view");
        assert_eq!(collapse_slashes("/"), "/");
    }

    #[test]
    fn dot_segments_are_found_however_they_are_spelled() {
        for path in [
            "/rest/../api/admin/settings",
            "/rest/%2e%2e/app/",
            "/rest/%2E%2E/app/",
            "/rest/%252e%252e/app/",
            "/rest/..%2Fapp/",
            "/rest/.%5C..%5Capp",
            "/./admin/",
        ] {
            assert!(has_dot_segment(path), "{path}");
        }
        for path in [
            "/rest/ping.view",
            "/Assets/octo.logo.png",
            "/rest/getCoverArt.view",
            "/a..b/c",
        ] {
            assert!(!has_dot_segment(path), "{path}");
        }
    }

    #[test]
    fn the_query_is_kept_when_the_path_is_rewritten() {
        let uri: Uri = "http://octo.test//rest//ping.view?u=a&p=b%2F%2F"
            .parse()
            .expect("a uri");
        let rewritten = with_path(&uri, &collapse_slashes(uri.path())).expect("a uri");
        assert_eq!(rewritten.path(), "/rest/ping.view");
        assert_eq!(rewritten.query(), Some("u=a&p=b%2F%2F"));
    }
}
