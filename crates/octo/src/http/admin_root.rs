//! `GET /admin` (and `/admin/`, plus `HEAD`) serves Octo's dashboard directly from the
//! preloaded `/admin/index.html` asset, falling back to a redirect to `/admin/index.html` when
//! static assets are not loaded (such as minimal unit test pipelines). `GET` and `HEAD` on
//! `/dashboard` (and `/dashboard/`) redirect to `/admin/`.

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::get;

use super::routes::RouteSet;
use super::static_files::{self, StaticAssets};

pub fn routes(assets: &StaticAssets) -> RouteSet {
    let admin = if let Some(asset) = assets.get_arc("/admin/index.html") {
        let handler = get(move |req: Request| {
            let asset = asset.clone();
            async move { static_files::serve(&asset, req.method(), req.headers()) }
        });
        RouteSet::new().route_with_head("/admin", handler)
    } else {
        RouteSet::new().route_with_head("/admin", get(admin_root))
    };
    admin.route_with_head("/dashboard", get(redirect_to_admin_root))
}

/// The fallback redirect to `/admin/index.html`: a 302 with an empty body.
pub async fn admin_root() -> Response {
    let mut res = Response::new(Body::empty());
    *res.status_mut() = StatusCode::FOUND;
    res.headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static("/admin/index.html"));
    res
}

async fn redirect_to_admin_root() -> Response {
    let mut res = Response::new(Body::empty());
    *res.status_mut() = StatusCode::FOUND;
    res.headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static("/admin/"));
    res
}
