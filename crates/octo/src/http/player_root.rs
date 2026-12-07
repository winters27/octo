//! `GET /player` (and `/player/`, plus `HEAD`) serves Octo's built-in web player directly from
//! the preloaded `/player/index.html` asset, falling back to a redirect to `/player/index.html`
//! when static assets are not loaded (such as minimal unit test pipelines).

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::get;

use super::routes::RouteSet;
use super::static_files::{self, StaticAssets};

pub fn routes(assets: &StaticAssets) -> RouteSet {
    if let Some(asset) = assets.get_arc("/player/index.html") {
        let handler = get(move |req: Request| {
            let asset = asset.clone();
            async move { static_files::serve(&asset, req.method(), req.headers()) }
        });
        RouteSet::new().route_with_head("/player", handler)
    } else {
        RouteSet::new().route_with_head("/player", get(redirect_to_player_index))
    }
}

async fn redirect_to_player_index() -> Response {
    let mut res = Response::new(Body::empty());
    *res.status_mut() = StatusCode::FOUND;
    res.headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static("/player/index.html"));
    res
}
