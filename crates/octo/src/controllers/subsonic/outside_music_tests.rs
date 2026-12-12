//! Hearts, plays and asks from the apps while this server does not save songs found online: a
//! heart saves a link (for everyone, every heart step on or off), a song whose copy already
//! landed is favorited as that copy, a member saves through the family path, Off answers 70,
//! `download` and `libraryAction upgrade` answer with the words, and nothing is admitted into the
//! saving path; the same doors admit as before under Stream and save.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use http_body_util::BodyExt;
use octo_core::family::abilities::{Abilities, Preset};
use octo_core::models::domain::{Album, Song};
use octo_core::settings::{
    AppSettings, HeartDownloadSource, HeartDownloadStep, LibraryAction, LibraryActionDefinition,
    LibraryActionSettings, OutsideMusic,
};
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use serde_json::Value;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer};

use super::media::{download, get_transcode_stream, stream};
use super::stars::star;
use super::test_app::*;
use crate::app::{AppState, TestServices};
use crate::http::error::AppResult;
use crate::services::common::test_fakes::{FakeMetadata, until};
use crate::services::family::FamilyCaller;
use crate::services::family::test_support::member;
use crate::services::gate::test_kit::TestGate;
use crate::services::outside_music::{OUTSIDE_OFF, STREAM_ONLY_SAVES, counted, set_outside_music};

struct Hearts {
    state: octo_gate_ticket::Guarded<AppState>,
    navidrome: MockServer,
    _members: tempfile::TempDir,
    song: String,
    album: String,
}

impl Hearts {
    async fn new(mode: OutsideMusic, change: impl FnOnce(&mut AppSettings)) -> Hearts {
        let navidrome = MockServer::start().await;
        Mock::given(any())
            .respond_with(navidrome_json(NAVIDROME_OK))
            .mount(&navidrome)
            .await;
        let members = tempfile::tempdir().expect("a temp dir");
        let mut app = settings(&navidrome.uri());
        app.family.members_path = members.path().to_string_lossy().into_owned();
        app.subsonic.heart_download_sources = vec![HeartDownloadStep {
            source: HeartDownloadSource::YouTube,
            song_enabled: Some(true),
            album_enabled: Some(true),
            ..Default::default()
        }];
        app.subsonic.download_album_on_song_star = true;
        app.subsonic.outside_music = mode;
        change(&mut app);
        let metadata = Arc::new(FakeMetadata::default());
        let state = AppState::for_tests_with(
            app,
            TestServices {
                metadata: Some(metadata.clone()),
                ..Default::default()
            },
        );
        let song = state.external_id_registry.register(SoulseekRouting {
            kind: RoutingKind::Song,
            artist: Some("Massive Attack".into()),
            title: Some("Teardrop".into()),
            album: Some("Mezzanine".into()),
            duration: Some(330),
            ..Default::default()
        });
        let album = state.external_id_registry.register(SoulseekRouting {
            kind: RoutingKind::Album,
            artist: Some("Massive Attack".into()),
            album: Some("Mezzanine".into()),
            ..Default::default()
        });
        metadata.songs.lock().insert(
            ("soulseek".into(), song.clone()),
            Song {
                title: "Teardrop".into(),
                artist: "Massive Attack".into(),
                album: "Mezzanine".into(),
                duration: Some(330),
                ..Default::default()
            },
        );
        metadata.albums.lock().insert(
            ("soulseek".into(), album.clone()),
            Album {
                title: "Mezzanine".into(),
                artist: "Massive Attack".into(),
                year: Some(1998),
                ..Default::default()
            },
        );
        Hearts {
            state,
            navidrome,
            _members: members,
            song,
            album,
        }
    }

    fn uri(&self, endpoint: &str, query: &str) -> String {
        format!("/rest/{endpoint}.view?{query}&u=winters&t=tok&s=salt&v=1.16.1&c=test&f=json")
    }

    async fn star(&self, query: &str, caller: Option<FamilyCaller>) -> Value {
        let user = caller.as_ref().map_or("winters", |c| c.user.as_str()).to_string();
        let mut request = Request::builder()
            .uri(format!(
                "/rest/star.view?{query}&u={user}&t=tok&s=salt&v=1.16.1&c=test&f=json"
            ))
            .body(Body::empty())
            .expect("a request");
        if let Some(caller) = caller {
            request.extensions_mut().insert(caller);
        }
        let response = star(State(self.state.clone()), request).await.expect("answered");
        let body = response.into_body().collect().await.expect("read").to_bytes();
        serde_json::from_slice(&body).expect("JSON")
    }

    async fn stars_relayed(&self) -> Vec<String> {
        self.navidrome
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|request| request.url.path() == "/rest/star.view" || request.url.path() == "/rest/star")
            .filter_map(|request| query_of(request).get("id").cloned())
            .collect()
    }
}

async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

fn ok(answer: &Value) {
    assert_eq!(answer["subsonic-response"]["status"], "ok", "{answer}");
}

#[tokio::test]
async fn under_stream_only_a_heart_saves_links_for_a_song_and_an_album_and_admits_nothing() {
    let hearts = Hearts::new(OutsideMusic::StreamOnly, |_| {}).await;
    settle().await;
    let background_waits = counted::waited();

    ok(&hearts.star(&format!("id={}", hearts.song), None).await);
    ok(&hearts.star(&format!("albumId={}", hearts.album), None).await);
    settle().await;

    let saved = hearts.state.family_saved.list("winters");
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].id, hearts.song);
    assert_eq!(hearts.state.family_saved.albums("winters").len(), 1);
    assert!(hearts.state.track_acquisition_queue.is_idle());
    assert_eq!(counted::admitted(), 0, "nothing entered the saving path");
    assert_eq!(
        counted::waited(),
        background_waits,
        "and no heart had to wait at a gate, beside the start-up tasks that wait for saves"
    );
}

#[tokio::test]
async fn with_stream_and_save_the_same_heart_still_downloads() {
    let hearts = Hearts::new(OutsideMusic::StreamAndSave, |_| {}).await;

    ok(&hearts.star(&format!("id={}", hearts.song), None).await);

    until(|| counted::admitted() > 0).await;
    assert!(hearts.state.family_saved.list("winters").is_empty());
}

#[tokio::test]
async fn with_every_heart_step_off_a_stream_only_heart_still_saves_a_link() {
    let steps_off = |s: &mut AppSettings| {
        s.subsonic.heart_download_sources = vec![HeartDownloadStep {
            source: HeartDownloadSource::YouTube,
            song_enabled: Some(false),
            album_enabled: Some(false),
            ..Default::default()
        }];
    };
    let hearts = Hearts::new(OutsideMusic::StreamOnly, steps_off).await;

    ok(&hearts.star(&format!("id={}", hearts.song), None).await);
    ok(&hearts.star(&format!("albumId={}", hearts.album), None).await);

    assert_eq!(hearts.state.family_saved.list("winters").len(), 1);
    assert_eq!(hearts.state.family_saved.albums("winters").len(), 1);

    let downloads = Hearts::new(OutsideMusic::StreamAndSave, steps_off).await;
    let refused = downloads.star(&format!("id={}", downloads.song), None).await;
    assert_eq!(refused["subsonic-response"]["error"]["code"], 0, "{refused}");
}

#[tokio::test]
async fn a_stream_only_heart_on_a_song_whose_copy_landed_favorites_that_copy() {
    let hearts = Hearts::new(OutsideMusic::StreamOnly, |_| {}).await;
    hearts
        .state
        .star_on_arrival
        .remember_landed(&hearts.song, "nd-copy", "winters");

    ok(&hearts.star(&format!("id={}", hearts.song), None).await);

    assert_eq!(hearts.stars_relayed().await, ["nd-copy"]);
    assert!(
        hearts.state.family_saved.list("winters").is_empty(),
        "no second, dangling link"
    );
}

#[tokio::test]
async fn under_stream_only_a_members_heart_saves_through_the_family_path() {
    let hearts = Hearts::new(OutsideMusic::StreamOnly, |s| s.family.enabled = true).await;
    hearts.state.family_store.set_owner("winters");
    hearts
        .state
        .family_store
        .upsert_member(member("alex", Preset::Member, 3));
    let alex = FamilyCaller::member("alex", Preset::Member, Abilities::preset(Preset::Member));

    ok(&hearts.star(&format!("id={}", hearts.song), Some(alex)).await);
    settle().await;

    assert_eq!(hearts.state.family_saved.list("alex").len(), 1);
    assert!(hearts.state.track_acquisition_queue.is_idle());
    assert_eq!(counted::admitted(), 0);
}

#[tokio::test]
async fn under_off_a_heart_on_a_song_or_album_found_online_answers_70() {
    let hearts = Hearts::new(OutsideMusic::Off, |_| {}).await;

    for query in [format!("id={}", hearts.song), format!("albumId={}", hearts.album)] {
        let answer = hearts.star(&query, None).await;
        assert_eq!(answer["subsonic-response"]["error"]["code"], 70, "{answer}");
        assert_eq!(answer["subsonic-response"]["error"]["message"], OUTSIDE_OFF);
    }
    assert!(hearts.state.family_saved.list("winters").is_empty());
    assert!(hearts.state.family_saved.albums("winters").is_empty());
}

#[tokio::test]
async fn download_of_a_song_found_online_answers_with_the_words_unless_this_server_saves() {
    for (mode, code, words) in [
        (OutsideMusic::StreamOnly, 50, STREAM_ONLY_SAVES),
        (OutsideMusic::Off, 70, OUTSIDE_OFF),
    ] {
        let hearts = Hearts::new(mode, |_| {}).await;
        let reply = get(
            &app(&hearts.state),
            &hearts.uri("download", &format!("id={}", hearts.song)),
        )
        .await;
        let envelope = reply.envelope();
        assert_eq!(envelope["error"]["code"], code, "{mode:?}: {envelope}");
        assert_eq!(envelope["error"]["message"], words, "{mode:?}");
        assert_eq!(counted::admitted(), 0);
    }
}

/// The handler's answer, read as JSON, once it answers within ten seconds.
async fn handled(handler: impl Future<Output = AppResult>) -> Value {
    let response = tokio::time::timeout(Duration::from_secs(10), handler)
        .await
        .expect("answered at once")
        .expect("answered");
    let body = response.into_body().collect().await.expect("read").to_bytes();
    serde_json::from_slice(&body).unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(&body)))
}

#[tokio::test]
async fn under_off_the_stream_handlers_alone_answer_70_for_a_song_found_online() {
    let hearts = Hearts::new(OutsideMusic::Off, |_| {}).await;
    let request = |endpoint: &str, query: &str| {
        Request::builder()
            .uri(hearts.uri(endpoint, query))
            .body(Body::empty())
            .expect("a request")
    };
    let id = format!("id={}", hearts.song);
    let media_id = format!("mediaId={}&transcodeParams=octo1-mp3-128", hearts.song);
    let state = || State(hearts.state.clone());
    let unlocked = || TestGate::mint_unlocked_with(hearts.state.gate_locks.clone());

    let answers = [
        (
            "stream",
            handled(stream(state(), unlocked(), request("stream", &id))).await,
        ),
        (
            "download",
            handled(download(state(), unlocked(), request("download", &id))).await,
        ),
        (
            "getTranscodeStream",
            handled(get_transcode_stream(
                state(),
                unlocked(),
                request("getTranscodeStream", &media_id),
            ))
            .await,
        ),
    ];

    for (endpoint, answer) in answers {
        assert_eq!(
            answer["subsonic-response"]["error"]["code"], 70,
            "{endpoint}: {answer}"
        );
        assert_eq!(
            answer["subsonic-response"]["error"]["message"], OUTSIDE_OFF,
            "{endpoint}"
        );
    }
    assert!(hearts.state.track_acquisition_queue.is_idle());
}

#[tokio::test]
async fn an_app_asking_for_a_better_copy_hears_why_not_and_nothing_is_queued() {
    let upgrades = |s: &mut AppSettings| {
        s.library_actions = LibraryActionSettings {
            enabled: true,
            dry_run: false,
            allowed_users: vec!["winters".into()],
            actions: vec![LibraryActionDefinition {
                action: LibraryAction::BetterQuality,
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        s.soulseek.base_url = Some("http://127.0.0.1:1".into());
        s.soulseek.username = Some("slskd-user".into());
        s.soulseek.password = Some("slskd-pass".into());
    };
    let hearts = Hearts::new(OutsideMusic::StreamOnly, upgrades).await;
    let app = app(&hearts.state);
    let uri = hearts.uri("libraryAction", "id=nd-1&action=upgrade");

    let action = get(&app, &uri).await.envelope()["libraryAction"].clone();
    assert_eq!(action["state"], "skipped", "{action}");
    assert_eq!(action["detail"], STREAM_ONLY_SAVES);
    assert!(hearts.state.upgrade_queue.snapshot().is_empty());
    assert_eq!(counted::admitted(), 0);

    set_outside_music(&hearts.state.settings, OutsideMusic::StreamAndSave);
    let action = get(&app, &uri).await.envelope()["libraryAction"].clone();
    assert_eq!(action["state"], "queued", "{action}");
    assert_eq!(counted::admitted(), 1);
}
