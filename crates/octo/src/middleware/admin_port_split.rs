//! The admin port split: with `Admin:Port` set, the dashboard and the admin API answer
//! only on that port and everything else only on Octo's main port. A proxy or a port-forward can
//! then expose the main port for music apps while the admin port stays on this machine or the
//! home network. The few files both kinds of page draw with answer on both ports. Someone who
//! opens the dashboard's page on the main port is told it has a port of its own, never which.

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;

use super::admin_guard::is_admin_path;
use super::admin_headers::{insert_security_headers, is_dashboard_path};
use super::has_segment_prefix;

/// What the dashboard's page says on the main port, in the look every sign-in page has
/// (`/brand/signin.css`). It is the same for everyone and names neither the admin port nor an
/// address.
const DASHBOARD_ELSEWHERE_PAGE: &str = r#"<!doctype html>
<html lang="en" data-hz="system">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<meta name="color-scheme" content="light dark">
<title>Dashboard | Octo</title>
<link rel="preload" href="/fonts/InterVariable.woff2" as="font" type="font/woff2" crossorigin>
<link rel="preload" href="/brand/grain.png" as="image" crossorigin>
<link rel="preload" href="/brand/octopus-backlit.svg" as="image">
<link rel="stylesheet" href="/fonts/inter.css">
<link rel="stylesheet" href="/brand/signin.css">
<link rel="stylesheet" href="/brand/signin-light.css" media="(prefers-color-scheme: light)">
<link rel="icon" type="image/png" href="/Assets/octo_logo.png">
</head>
<body>
<div class="hz">
<div class="hz-scene" aria-hidden="true"><div class="hz-sky"></div><div class="hz-bloom"></div><div class="hz-planet"></div><div class="hz-rim"></div><div class="hz-sweep"></div><div class="hz-mark"></div></div>
<main class="hz-stack">
<h1 class="hz-title">The dashboard has its own port</h1>
<p class="hz-sub">It doesn't open from this address. Whoever runs this server knows where to find it.</p>
<a class="hz-go hz-solo" href="/player/">Back to the player</a>
</main>
</div>
</body>
</html>
"#;

/// The port a request came in on, put on each request by the listener that took it. A request
/// without one (a test calling the app directly) came in on the main port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalPort(pub u16);

/// Whether a path is a file both ports serve because the dashboard and the Family pages draw
/// with it: the logo under `/Assets`, the pages' font under `/fonts`, the sign-in look and the
/// store marks under `/brand`, the Get the apps table at `/apps.js`, and the words loader and
/// catalogs under `/i18n`.
fn is_shared_path(path: &str) -> bool {
    has_segment_prefix(path, &["assets"])
        || has_segment_prefix(path, &["fonts"])
        || has_segment_prefix(path, &["brand"])
        || is_exact_path(path, &["apps.js"])
        || has_segment_prefix(path, &["i18n"])
}

/// The dashboard's own files the Family pages, on the main port, load: its stylesheet, the
/// listening card's stylesheet and script, and its icon sprite.
const FAMILY_PAGE_DASHBOARD_FILES: [&[&str]; 4] = [
    &["admin", "admin.css"],
    &["admin", "listening.css"],
    &["admin", "listening.js"],
    &["admin", "icons.svg"],
];

/// Whether a path is one of [`FAMILY_PAGE_DASHBOARD_FILES`], which the main port serves too.
fn is_family_page_path(path: &str) -> bool {
    FAMILY_PAGE_DASHBOARD_FILES
        .iter()
        .any(|file| is_exact_path(path, file))
}

/// Whether `path`'s non-empty `/`-separated segments are exactly `segments`, ignoring ASCII case.
fn is_exact_path(path: &str, segments: &[&str]) -> bool {
    has_segment_prefix(path, segments)
        && path.split('/').filter(|segment| !segment.is_empty()).count() == segments.len()
}

/// The addresses that open the dashboard's page, the ones a person types or a link leads to.
const DASHBOARD_PAGES: [&[&str]; 4] = [
    &["admin"],
    &["admin", "index.html"],
    &["dashboard"],
    &["dashboard", "index.html"],
];

/// Whether a request opens the dashboard's page: a GET or HEAD of one of [`DASHBOARD_PAGES`].
fn opens_the_dashboard(method: &Method, path: &str) -> bool {
    (method == Method::GET || method == Method::HEAD)
        && DASHBOARD_PAGES.iter().any(|page| is_exact_path(path, page))
}

/// The page for someone who opens the dashboard on the main port: still a 404, never cached, so
/// it is gone as soon as the ports are shared again.
fn dashboard_elsewhere(method: &Method) -> Response {
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(DASHBOARD_ELSEWHERE_PAGE)
    };
    let mut res = Response::new(body);
    *res.status_mut() = StatusCode::NOT_FOUND;
    let headers = res.headers_mut();
    insert_security_headers(headers);
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from(DASHBOARD_ELSEWHERE_PAGE.len()),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// The answer when the request is on the wrong port for its path: a redirect to the dashboard,
/// the page that says the dashboard has its own port, or a bare 404. None when it may go on.
pub fn refuse(method: &Method, path: &str, local_port: Option<u16>, admin_port: u16) -> Option<Response> {
    let admin = is_dashboard_path(path) || is_admin_path(path);
    let on_admin_port = local_port == Some(admin_port);
    if on_admin_port && (path.is_empty() || path == "/") {
        let mut res = Response::new(Body::empty());
        *res.status_mut() = StatusCode::FOUND;
        res.headers_mut()
            .insert(header::LOCATION, HeaderValue::from_static("/admin/"));
        return Some(res);
    }
    let allowed = if on_admin_port {
        admin || is_shared_path(path)
    } else {
        !admin || is_family_page_path(path)
    };
    if allowed {
        return None;
    }
    if opens_the_dashboard(method, path) {
        return Some(dashboard_elsewhere(method));
    }
    let mut res = Response::new(Body::empty());
    *res.status_mut() = StatusCode::NOT_FOUND;
    Some(res)
}

/// The layer, over the admin port the process listens on (0: no split, every request goes on).
pub async fn admin_port_split(State(admin_port): State<u16>, req: Request, next: Next) -> Response {
    if admin_port == 0 {
        return next.run(req).await;
    }
    let local = req.extensions().get::<LocalPort>().map(|port| port.0);
    match refuse(req.method(), req.uri().path(), local, admin_port) {
        Some(res) => res,
        None => next.run(req).await,
    }
}

/// The addresses to listen on when the dashboard gets a port of its own: the ones Octo already
/// uses (ASPNETCORE_URLS as `urls`, else ASPNETCORE_HTTP_PORTS as `http_ports`, else
/// `http://localhost:5000`) plus the admin port. None when the admin port is off or is already a
/// main port.
pub fn listen_urls(urls: Option<&str>, http_ports: Option<&str>, admin_port: i32) -> Option<String> {
    if admin_port <= 0 {
        return None;
    }
    let mut urls = urls.unwrap_or("").to_string();
    if urls.trim().is_empty()
        && let Some(ports) = http_ports.filter(|p| !p.trim().is_empty())
    {
        urls = ports
            .split(';')
            .map(str::trim)
            .filter(|port| !port.is_empty())
            .map(|port| format!("http://+:{port}"))
            .collect::<Vec<_>>()
            .join(";");
    }
    if urls.trim().is_empty() {
        urls = "http://localhost:5000".to_string();
    }
    let suffix = format!(":{admin_port}");
    if urls
        .split(';')
        .any(|url| url.trim().trim_end_matches('/').ends_with(&suffix))
    {
        return None;
    }
    Some(format!("{urls};http://+:{admin_port}"))
}

/// The admin port this process splits on: `Admin:Port` when [`listen_urls`] adds it, otherwise
/// 0 (off, or already one of Octo's own ports, which then keeps sharing).
pub fn effective_admin_port(urls: Option<&str>, http_ports: Option<&str>, configured: i32) -> u16 {
    match listen_urls(urls, http_ports, configured) {
        Some(_) => u16::try_from(configured).unwrap_or(0),
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_admin_port_serves_only_the_dashboard() {
        let cases: [(u16, &str, u16); 55] = [
            (5275, "/brand/signin.css", 0),
            (8080, "/brand/signin.css", 0),
            (5275, "/brand/grain.png", 0),
            (8080, "/brand/octopus-backlit.svg", 0),
            (8080, "/admin/index.html", 404),
            (8080, "/dashboard", 404),
            (8080, "/api/admin/status", 404),
            (8080, "///admin", 404),
            (8080, "///dashboard", 404),
            (8080, "/api//admin/settings", 404),
            (8080, "/rest/ping", 0),
            (5275, "/rest/ping", 404),
            (5275, "/", 302),
            (5275, "///", 404),
            (5275, "/api/admin/status", 0),
            (5275, "/api//admin/settings", 0),
            (5275, "/admin/index.html", 0),
            (5275, "///admin", 0),
            (5275, "/dashboard", 0),
            (5275, "///dashboard", 0),
            (5275, "/Assets/octo_logo.png", 0),
            (5275, "/fonts/inter.css", 0),
            (8080, "/fonts/InterVariable.woff2", 0),
            (5275, "/fontsx/inter.css", 404),
            (5275, "//fontsx/inter.css", 404),
            (5275, "/family/index.html", 404),
            (5275, "/apps.js", 0),
            (8080, "/apps.js", 0),
            (5275, "//apps.js", 0),
            (5275, "/brand/testflight-40.png", 0),
            (8080, "/brand/testflight-60.png", 0),
            (5275, "//brand//testflight-60.png", 0),
            (5275, "/apps.json", 404),
            (5275, "/apps.js.map", 404),
            (5275, "/apps.js/index.html", 404),
            (5275, "/player/apps.js", 404),
            (5275, "/brandx/testflight-40.png", 404),
            (5275, "/brand.png", 404),
            (8080, "/admin/admin.css", 0),
            (8080, "/admin/listening.css", 0),
            (8080, "/admin/listening.js", 0),
            (8080, "/admin/icons.svg", 0),
            (8080, "//admin//admin.css", 0),
            (8080, "/admin/admin.js", 404),
            (8080, "/admin/admin.css/x", 404),
            (8080, "/admin/listening.json", 404),
            (8080, "/dashboard/admin.css", 404),
            (5275, "/family/family.css", 404),
            (5275, "/i18n/shared/en.json", 0),
            (8080, "/i18n/shared/en.json", 0),
            (5275, "/i18n/admin/ru.json", 0),
            (5275, "//I18N//i18n.js", 0),
            (5275, "/i18nx/shared/en.json", 404),
            (5275, "/i18n.js", 404),
            (8080, "/i18n/i18n.js", 0),
        ];
        for (local_port, path, answered) in cases {
            let refused = refuse(&Method::GET, path, Some(local_port), 5275);
            assert_eq!(refused.is_some(), answered != 0, "{local_port} {path}");
            if let Some(res) = refused {
                assert_eq!(res.status().as_u16(), answered, "{local_port} {path}");
                if answered == 302 {
                    assert_eq!(res.headers()[header::LOCATION], "/admin/");
                }
            }
        }
    }

    #[test]
    fn only_opening_the_dashboard_on_the_main_port_gets_the_page() {
        let cases: [(Method, u16, &str, bool); 22] = [
            (Method::GET, 8080, "/admin", true),
            (Method::GET, 8080, "/admin/", true),
            (Method::GET, 8080, "/Admin/Index.html", true),
            (Method::GET, 8080, "///admin//index.html", true),
            (Method::GET, 8080, "/dashboard", true),
            (Method::GET, 8080, "/dashboard/", true),
            (Method::GET, 8080, "/dashboard/index.html", true),
            (Method::HEAD, 8080, "/admin", true),
            (Method::HEAD, 8080, "/dashboard/", true),
            (Method::POST, 8080, "/admin", false),
            (Method::OPTIONS, 8080, "/admin/", false),
            (Method::GET, 8080, "/admin/admin.js", false),
            (Method::GET, 8080, "/admin/nope", false),
            (Method::GET, 8080, "/admin/index.html/x", false),
            (Method::GET, 8080, "/admin/index.htm", false),
            (Method::GET, 8080, "/dashboard/admin.css", false),
            (Method::GET, 8080, "/api/admin", false),
            (Method::GET, 8080, "/api/admin/index.html", false),
            (Method::HEAD, 8080, "/api//admin/status", false),
            (Method::GET, 5275, "/player/", false),
            (Method::GET, 5275, "/rest/ping", false),
            (Method::GET, 5275, "/family/index.html", false),
        ];
        for (method, local_port, path, page) in cases {
            let res = refuse(&method, path, Some(local_port), 5275).expect(path);
            assert_eq!(
                res.status(),
                StatusCode::NOT_FOUND,
                "{method} {local_port} {path}"
            );
            assert_eq!(
                res.headers().contains_key(header::CONTENT_TYPE),
                page,
                "{method} {local_port} {path}"
            );
            assert_eq!(res.headers().is_empty(), !page, "{method} {local_port} {path}");
        }
        assert!(
            refuse(&Method::GET, "/admin", None, 5275).is_some(),
            "a request with no port came in on the main one"
        );
    }

    #[test]
    fn the_page_says_nothing_about_this_server() {
        let words = DASHBOARD_ELSEWHERE_PAGE.to_ascii_lowercase();
        for hint in [
            "http:",
            "https:",
            "localhost",
            "admin:port",
            "version",
            "\u{2014}",
        ] {
            assert!(!words.contains(hint), "the page says {hint}");
        }
        let text: String = words
            .split("<body")
            .nth(1)
            .expect("a body")
            .split('<')
            .filter_map(|piece| piece.split_once('>'))
            .map(|(_, text)| text)
            .collect();
        assert!(text.contains("the dashboard has its own port"), "{text}");
        assert!(!text.contains(|c: char| c.is_ascii_digit()), "{text}");
        assert!(words.contains(r#"href="/player/""#));
        assert!(!words.contains("<script"), "{words}");
    }

    #[test]
    fn the_admin_port_is_added_to_octos_own_addresses() {
        let cases: [(Option<&str>, Option<&str>, i32, Option<&str>); 6] = [
            (
                Some("http://+:8080"),
                None,
                5275,
                Some("http://+:8080;http://+:5275"),
            ),
            (None, Some("8080"), 5275, Some("http://+:8080;http://+:5275")),
            (None, None, 5275, Some("http://localhost:5000;http://+:5275")),
            (
                Some("https://localhost:7248;http://localhost:5274"),
                None,
                5275,
                Some("https://localhost:7248;http://localhost:5274;http://+:5275"),
            ),
            (Some("http://+:8080"), None, 8080, None),
            (Some("http://+:8080"), None, 0, None),
        ];
        for (urls, ports, admin_port, expected) in cases {
            assert_eq!(
                listen_urls(urls, ports, admin_port).as_deref(),
                expected,
                "{urls:?} {ports:?}"
            );
        }
        assert_eq!(effective_admin_port(Some("http://+:8080"), None, 8081), 8081);
        assert_eq!(effective_admin_port(Some("http://+:8080"), None, 8080), 0);
        assert_eq!(effective_admin_port(None, None, 0), 0);
    }
}
