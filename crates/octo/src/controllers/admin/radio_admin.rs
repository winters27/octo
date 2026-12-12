//! `api/admin/sonic` (Sounds alike on the dashboard's Radio page: where the analysis is, and
//! its controls) and `api/admin/radio-outcomes` (what radio has learned from listening).

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};

use super::plumbing::{error_json, ok};
use crate::app::AppState;
use crate::http::routes::RouteSet;

pub fn routes() -> RouteSet {
    RouteSet::new()
        .route("/api/admin/sonic", get(sonic_status))
        .route("/api/admin/sonic/start", post(sonic_start))
        .route("/api/admin/sonic/pause", post(sonic_pause))
        .route("/api/admin/sonic/reset", post(sonic_reset))
        .route("/api/admin/radio-outcomes", get(outcome_stats))
        .route("/api/admin/radio-outcomes/reset", post(outcome_reset))
        .route("/api/admin/music-graph/status", get(music_graph_status))
        .route("/api/admin/music-graph/update", post(music_graph_update))
}

async fn sonic_status(State(state): State<AppState>) -> Response {
    ok(&state.sonic_worker.status())
}

async fn sonic_start(State(state): State<AppState>) -> Response {
    state.sonic_worker.set_paused(false);
    ok(&state.sonic_worker.status())
}

async fn sonic_pause(State(state): State<AppState>) -> Response {
    state.sonic_worker.set_paused(true);
    ok(&state.sonic_worker.status())
}

async fn sonic_reset(State(state): State<AppState>) -> Response {
    state.sonic_worker.reset();
    ok(&state.sonic_worker.status())
}

async fn outcome_stats(State(state): State<AppState>) -> Response {
    ok(&state.radio_outcomes.stats(None))
}

async fn outcome_reset(State(state): State<AppState>) -> Response {
    state.radio_outcomes.forget();
    ok(&state.radio_outcomes.stats(None))
}

async fn music_graph_status(State(state): State<AppState>) -> Response {
    ok(&state.music_graph.status())
}

async fn music_graph_update(State(state): State<AppState>) -> Response {
    match state.music_graph.update_now().await {
        Ok(status) => ok(&status),
        Err(err) => error_json(StatusCode::BAD_REQUEST, &err),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use octo_core::settings::AppSettings;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::super::test_app::{admin_write, app, get};
    use crate::app::{AppState, TestServices};
    use crate::services::radio::open_music_graph_store::GRAPH_FILENAME;
    use crate::services::radio::open_music_graph_store::test_support::sample_graph_bytes;

    #[tokio::test]
    async fn music_graph_status_and_update_endpoints_work_end_to_end() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = AppState::for_tests_with(
            AppSettings::default(),
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        let router = app((*state).clone());

        let status_reply = get(&router, "/api/admin/music-graph/status").await;
        assert_eq!(status_reply.status, StatusCode::OK);
        let status = status_reply.json();
        assert_eq!(status["enabled"], true);
        assert_eq!(status["mounted"], false);
        assert!(status["source"].is_null());
        assert!(status["note"].is_null());
        assert_eq!(status["artists"], 0);
        assert_eq!(status["schedule"], "weekly");
        assert_eq!(status["quietStart"], 2);
        assert_eq!(status["quietEnd"], 6);
        assert_eq!(status["sourceUrlConfigured"], false);
        assert_eq!(status["updating"], false);

        let missing_reply = admin_write(&router, Method::POST, "/api/admin/music-graph/update", None).await;
        assert_eq!(missing_reply.status, StatusCode::BAD_REQUEST);
        assert!(missing_reply.json()["error"].is_string());

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1.octograph"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(sample_graph_bytes(1_765_000_030)))
            .mount(&server)
            .await;

        let mut next = (*state.settings.current()).clone();
        next.radio_sources.open_music_graph_url = format!("{}/v1.octograph", server.uri());
        state.settings.set(next);

        let update_reply = admin_write(&router, Method::POST, "/api/admin/music-graph/update", None).await;
        assert_eq!(update_reply.status, StatusCode::OK, "{}", update_reply.text());
        let updated = update_reply.json();
        assert_eq!(updated["mounted"], true);
        assert_eq!(updated["version"], 1);
        assert_eq!(updated["artists"], 3);
        assert_eq!(updated["recordings"], 5);
        assert_eq!(updated["tags"], 1);
        assert_eq!(updated["sourceUrlConfigured"], true);
        assert!(updated["sha256Prefix"].as_str().is_some_and(|s| s.len() == 16));
        assert!(updated["lastUpdatedUtc"].is_string());
        assert!(updated["lastError"].is_null());
        assert_eq!(updated["source"], "configFolder");
    }

    #[tokio::test]
    async fn music_graph_status_names_the_built_in_graph_and_update_now_keeps_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let image = tempfile::tempdir().expect("image dir");
        let bundled = image.path().join(GRAPH_FILENAME);
        std::fs::write(&bundled, sample_graph_bytes(1_765_000_040)).expect("write built-in graph");
        let state = AppState::for_tests_with(
            AppSettings::default(),
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                music_graph_bundled: Some(Some(bundled)),
                ..Default::default()
            },
        );
        let router = app((*state).clone());

        let status_reply = get(&router, "/api/admin/music-graph/status").await;
        assert_eq!(status_reply.status, StatusCode::OK);
        let status = status_reply.json();
        assert_eq!(status["mounted"], true);
        assert_eq!(status["source"], "builtIn");
        assert_eq!(status["builtUnixS"], 1_765_000_040_i64);
        assert_eq!(status["artists"], 3);
        assert_eq!(status["sourceUrlConfigured"], false);
        assert!(status["lastError"].is_null());
        assert!(status["note"].is_null());

        let update_reply = admin_write(&router, Method::POST, "/api/admin/music-graph/update", None).await;
        assert_eq!(update_reply.status, StatusCode::OK, "{}", update_reply.text());
        let updated = update_reply.json();
        assert_eq!(updated["source"], "builtIn");
        assert!(updated["lastError"].is_null());
        assert!(!dir.path().join(GRAPH_FILENAME).exists());
    }
}
