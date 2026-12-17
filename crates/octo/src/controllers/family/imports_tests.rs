//! A member keeping and playing their imported lists from the Family page: one call for every
//! list, one call per list, pausing, the page's totals and trickle, and who may call them.

use super::*;
use crate::services::imports::import_models::import_sources;
use crate::services::imports::import_service::ALL_LISTS;
use crate::services::imports::{ImportList, ImportTrack};

/// A list of `owner`'s that Octo has matched, every song of it not on this server.
fn matched(owner: &str, id: &str, keys: &[&str]) -> ImportList {
    ImportList {
        id: id.into(),
        owner: owner.into(),
        name: id.into(),
        source: import_sources::FILE.into(),
        tracks: keys
            .iter()
            .map(|key| ImportTrack {
                key: (*key).into(),
                title: format!("Song {key}"),
                artist: "Artist".into(),
                ..Default::default()
            })
            .collect(),
        matched_utc: Some(Utc::now()),
        ..Default::default()
    }
}

const KEEP_ROUTES: [&str; 5] = [
    "/api/family/me/imports/get-missing",
    "/api/family/me/imports/pause",
    "/api/family/me/imports/stream",
    "/api/family/me/imports/file-a/stream",
    "/api/family/me/imports/file-a/get-missing",
];

/// Fails without the change: none of these routes existed, so every call answered 404.
#[tokio::test]
async fn keeping_and_playing_from_the_family_page_needs_a_member_who_may_bring_music() {
    let f = fam().await;
    for uri in KEEP_ROUTES {
        assert_eq!(
            f.post(uri, None, json!({})).await.status,
            StatusCode::UNAUTHORIZED,
            "{uri}"
        );
        assert_eq!(
            f.post(uri, Some(&f.owner_cookie()), json!({})).await.status,
            StatusCode::FORBIDDEN,
            "{uri}"
        );
    }
    let mut alex = f.state.family_store.member("alex").expect("alex");
    alex.edits.insert("ImportPlaylists".into(), json!(false));
    f.state.family_store.upsert_member(alex);
    let cookie = f.alex();
    for uri in KEEP_ROUTES {
        let reply = f.post(uri, Some(&cookie), json!({})).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{uri}: {}", reply.body);
        assert_eq!(reply.error(), "Importing playlists is off for this account.");
    }
    assert!(
        f.state
            .imports
            .overview("alex", octo_core::i18n::Lang::En)
            .lists
            .is_empty()
    );
}

/// Fails without the change: the page had no totals or trickle, keeping every list asked once
/// per list, and nothing said when Alex asked.
#[tokio::test]
async fn a_member_who_asks_first_asks_once_for_every_list_and_the_page_says_when() {
    let f = fam().await;
    let alex = f.alex();
    f.state
        .imports
        .store()
        .save(matched("alex", "file-a", &["k1", "k2"]));
    f.state
        .imports
        .store()
        .save(matched("alex", "file-b", &["k2", "k3"]));

    let page = f.get("/api/family/me/imports", Some(&alex)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = page.json();
    assert_eq!(page["approval"], json!({"needed": true, "by": "winters"}));
    assert_eq!(page["trickle"]["perHour"], 20);
    assert_eq!(page["totals"]["waiting"], 3);
    assert_eq!(page["totals"]["keepable"], 3);
    assert_eq!(page["totals"]["destination"], "own");
    assert_eq!(page["totals"]["spaceLimitBytes"], 10_000_000_000u64);
    assert!(page["totals"]["etaHoursIfAll"].is_null(), "{page}");

    for _ in 0..2 {
        let asked = f
            .post(
                "/api/family/me/imports/get-missing",
                Some(&alex),
                json!({"on": true}),
            )
            .await;
        assert_eq!(asked.status, StatusCode::OK, "{}", asked.body);
        assert!(
            asked.json()["message"]
                .as_str()
                .unwrap_or_default()
                .starts_with("Asked for copies"),
            "{}",
            asked.body
        );
    }
    let asks: Vec<FamilyRequest> = f
        .state
        .family_requests
        .for_user("alex")
        .into_iter()
        .filter(|request| request.kind == RequestKind::Import && request.target == ALL_LISTS)
        .collect();
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0].title, "3 songs from 2 lists");
    let page = f.get("/api/family/me/imports", Some(&alex)).await.json();
    assert!(page["approval"]["askedUtc"].is_string(), "{page}");
    assert!(
        f.state
            .imports
            .store()
            .get("alex", "file-a")
            .is_some_and(|list| !list.get_missing),
        "nothing is kept before a yes"
    );
}

/// Fails without the change: a member could neither play a list from the web, keep it, nor
/// pause keeping from the Family page.
#[tokio::test]
async fn a_member_who_adds_at_once_streams_keeps_and_pauses_from_the_family_page() {
    let f = fam().await;
    let sam = f.sam();
    let trickle = f.state.imports.trickle();
    trickle.configure(|seams| seams.people_downloading = std::sync::Arc::new(|| true));
    assert!(
        !trickle.tick().await,
        "nothing starts while someone's own downloads run"
    );
    f.state
        .imports
        .store()
        .save(matched("sam", "file-a", &["k1", "k2"]));
    let streaming = |f: &Fam| {
        f.state
            .imports
            .store()
            .get("sam", "file-a")
            .expect("the list")
            .stream_without_downloading
    };

    let all = f
        .post("/api/family/me/imports/stream", Some(&sam), json!({}))
        .await;
    assert_eq!(all.status, StatusCode::OK, "{}", all.body);
    assert_eq!(all.json()["count"], 1);
    assert_eq!(all.json()["listIds"], json!(["file-a"]));
    assert!(streaming(&f));
    let one = f
        .post(
            "/api/family/me/imports/file-a/stream",
            Some(&sam),
            json!({"on": false}),
        )
        .await;
    assert_eq!(one.status, StatusCode::OK, "{}", one.body);
    assert!(!streaming(&f));
    let nothing = f
        .post(
            "/api/family/me/imports/nope/stream",
            Some(&sam),
            json!({"on": true}),
        )
        .await;
    assert_eq!(nothing.status, StatusCode::BAD_REQUEST, "{}", nothing.body);

    let kept = f
        .post(
            "/api/family/me/imports/file-a/get-missing",
            Some(&sam),
            json!({"on": true}),
        )
        .await;
    assert_eq!(kept.status, StatusCode::OK, "{}", kept.body);
    assert_eq!(kept.json()["count"], 2);

    let paused = f
        .post(
            "/api/family/me/imports/pause",
            Some(&sam),
            json!({"paused": true}),
        )
        .await;
    assert_eq!(paused.status, StatusCode::OK, "{}", paused.body);
    let page = f.get("/api/family/me/imports", Some(&sam)).await.json();
    assert_eq!(page["trickle"]["state"], "paused");
    assert_eq!(page["totals"]["saving"], 2);
    assert!(page["totals"]["etaHoursLeft"].is_null(), "{page}");
    assert!(page["approval"].is_null(), "{page}");

    let going = f
        .post(
            "/api/family/me/imports/pause",
            Some(&sam),
            json!({"paused": false}),
        )
        .await;
    assert_eq!(going.status, StatusCode::OK, "{}", going.body);
    let page = f.get("/api/family/me/imports", Some(&sam)).await.json();
    assert_eq!(page["trickle"]["state"], "yielding", "{page}");
    assert_eq!(page["totals"]["etaHoursLeft"], 1);
    assert_eq!(page["totals"]["destination"], "own");
    assert!(page["totals"]["roomFor"].is_null(), "Sam's space has no limit");

    let stopped = f
        .post(
            "/api/family/me/imports/get-missing",
            Some(&sam),
            json!({"on": false}),
        )
        .await;
    assert_eq!(stopped.status, StatusCode::OK, "{}", stopped.body);
    assert_eq!(
        stopped.json()["message"],
        "Stopped. 2 waiting songs were taken back."
    );
}
