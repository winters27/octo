//! The dashboard's doors into the saving path while this server does not save songs found
//! online: Find songs answers a failed look and a skipped pick with the words, Keep anyway, Put
//! Lidarr back and Better quality answer 409 with them, and each door works as before under
//! Stream and save.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use futures::FutureExt;
use octo_core::settings::{
    AppSettings, LibraryAction, LibraryActionDefinition, LibraryActionSettings, OutsideMusic,
    SoulseekSettings,
};
use serde_json::{Value, json};

use super::test_app::{Reply, app, send};
use crate::app::AppState;
use crate::controllers::subsonic::downloads::NOTHING_WAITING;
use crate::services::common::song_finder::FindTarget;
use crate::services::outside_music::{STREAM_ONLY_SAVES, set_outside_music};

struct Dashboard {
    state: octo_gate_ticket::Guarded<AppState>,
    token: String,
}

impl Dashboard {
    fn new(settings: AppSettings) -> Dashboard {
        let state = AppState::for_tests(settings);
        let token = state.browse_sessions.create("admin");
        Dashboard { state, token }
    }

    async fn post(&self, uri: &str, body: Value) -> Reply {
        send(
            &app(self.state.clone()),
            Method::POST,
            uri,
            &[
                ("X-Octo-Admin", "1"),
                ("X-Octo-Browse-Token", self.token.as_str()),
            ],
            Some(&body.to_string()),
        )
        .await
    }

    fn saves(&self, mode: OutsideMusic) {
        set_outside_music(&self.state.settings, mode);
    }
}

fn stream_only() -> AppSettings {
    let mut settings = AppSettings::default();
    settings.subsonic.outside_music = OutsideMusic::StreamOnly;
    settings
}

#[tokio::test]
async fn find_songs_from_the_dashboard_answers_a_failed_look_and_a_skipped_pick() {
    let dashboard = Dashboard::new(stream_only());
    dashboard.state.song_finder.seams(|seams| {
        seams.resolve = Arc::new(|_, _| {
            async {
                Some(FindTarget::new(
                    "Air",
                    "Sexy Boy",
                    Some("Moon Safari"),
                    None,
                    "outside-1",
                ))
            }
            .boxed()
        });
    });

    let reply = dashboard
        .post("/api/admin/find", json!({ "id": "outside-1" }))
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let found = reply.json();
    assert_eq!(found["state"], "failed", "{found}");
    assert_eq!(found["error"], STREAM_ONLY_SAVES);

    for body in [
        json!({ "copy": "copy-1" }),
        json!({ "copy": "copy-1", "anyway": true }),
    ] {
        let pick = dashboard
            .post("/api/admin/find/any-search/pick", body)
            .await
            .json();
        assert_eq!(pick["state"], "skipped", "{pick}");
        assert_eq!(pick["detail"], STREAM_ONLY_SAVES);
    }

    dashboard.saves(OutsideMusic::StreamAndSave);
    let found = dashboard
        .post("/api/admin/find", json!({ "id": "outside-1" }))
        .await
        .json();
    assert_ne!(found["error"], STREAM_ONLY_SAVES, "{found}");
    let pick = dashboard
        .post("/api/admin/find/any-search/pick", json!({ "copy": "copy-1" }))
        .await
        .json();
    assert_ne!(pick["detail"], STREAM_ONLY_SAVES, "{pick}");
}

#[tokio::test]
async fn keep_anyway_and_put_lidarr_back_answer_409_with_the_words() {
    let dashboard = Dashboard::new(stream_only());
    let keep = || json!({ "key": "soulseek:help", "user": "alice" });
    let put_back = || json!({ "follow": "rg-mezzanine" });

    for (uri, body) in [
        ("/api/admin/acquisitions/keep", keep()),
        ("/api/admin/lidarr/put-back", put_back()),
    ] {
        let reply = dashboard.post(uri, body).await;
        assert_eq!(reply.status, StatusCode::CONFLICT, "{uri}: {}", reply.text());
        assert_eq!(reply.json()["error"], STREAM_ONLY_SAVES, "{uri}");
    }

    dashboard.saves(OutsideMusic::StreamAndSave);
    let kept = dashboard.post("/api/admin/acquisitions/keep", keep()).await;
    assert_eq!(kept.json()["error"], NOTHING_WAITING);
    let put = dashboard.post("/api/admin/lidarr/put-back", put_back()).await;
    assert_ne!(put.json()["error"], STREAM_ONLY_SAVES);
}

#[tokio::test]
async fn better_quality_from_the_dashboard_answers_409_and_queues_nothing() {
    let mut settings = stream_only();
    settings.library_actions = LibraryActionSettings {
        enabled: true,
        dry_run: false,
        allowed_users: vec!["admin".into()],
        actions: vec![LibraryActionDefinition {
            action: LibraryAction::BetterQuality,
            enabled: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    settings.soulseek = SoulseekSettings {
        base_url: Some("http://127.0.0.1:1".into()),
        username: Some("slskd-user".into()),
        password: Some("slskd-pass".into()),
        ..Default::default()
    };
    let dashboard = Dashboard::new(settings);
    let body = || json!({ "songs": [{ "navidromeId": "nd-1", "title": "Teardrop" }] });

    let reply = dashboard.post("/api/admin/upgrades", body()).await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.text());
    assert_eq!(reply.json()["error"], STREAM_ONLY_SAVES);
    assert!(dashboard.state.upgrade_queue.snapshot().is_empty());

    dashboard.saves(OutsideMusic::StreamAndSave);
    let reply = dashboard.post("/api/admin/upgrades", body()).await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.text());
    assert_eq!(dashboard.state.upgrade_queue.snapshot().len(), 1);
}
