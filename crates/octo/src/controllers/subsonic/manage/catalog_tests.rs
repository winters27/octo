use axum::body::Body;
use axum::extract::{Request, State};
use axum::response::Response;
use octo_core::family::abilities::{Abilities, Preset};
use serde_json::Value;

use super::catalog::{get_library_list, library_bulk};
use crate::services::accounts::Principal;
use crate::services::family::FamilyCaller;
use crate::services::manage::stage::StagePart;
use crate::services::manage::test_fixture::{Fixture, SongSpec};

const RUN: &str = "wAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

fn request(uri: &str, principal: &Principal, caller: Option<FamilyCaller>) -> Request {
    let mut req = Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("a request");
    req.extensions_mut().insert(principal.clone());
    if let Some(caller) = caller {
        req.extensions_mut().insert(caller);
    }
    req
}

async fn body_of(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body");
    String::from_utf8(bytes.to_vec()).expect("utf-8")
}

async fn json_of(response: Response) -> Value {
    let text = body_of(response).await;
    let parsed: Value = serde_json::from_str(&text).unwrap_or_else(|_| panic!("JSON: {text}"));
    parsed["subsonic-response"].clone()
}

fn titles(envelope: &Value) -> Vec<String> {
    envelope["libraryList"]["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["title"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test]
async fn a_kid_request_lists_only_clean_songs() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    for (id, title, mark) in [("s1", "Clean", "clean"), ("s2", "Rude", "explicit")] {
        fixture
            .add_song(SongSpec {
                explicit: mark.to_string(),
                ..SongSpec::new(lib, id, title)
            })
            .await;
    }
    let kid = fixture.user("kid", false, &[lib]).await;
    let caller = FamilyCaller::member("kid", Preset::Kid, Abilities::preset(Preset::Kid));
    let uri = "/rest/getLibraryList?f=json&kind=song";
    let plain = json_of(get_library_list(State(fixture.app_state()), request(uri, &kid, None)).await).await;
    assert_eq!(titles(&plain), ["Clean", "Rude"]);
    let clean =
        json_of(get_library_list(State(fixture.app_state()), request(uri, &kid, Some(caller))).await).await;
    assert_eq!(clean["status"], "ok", "{clean}");
    assert_eq!(titles(&clean), ["Clean"]);
    let xml = body_of(
        get_library_list(
            State(fixture.app_state()),
            request("/rest/getLibraryList?kind=song", &kid, None),
        )
        .await,
    )
    .await;
    assert!(
        xml.contains("<libraryList") && xml.contains(r#"total="2""#),
        "{xml}"
    );
}

#[tokio::test]
async fn library_bulk_with_another_persons_stage_answers_50() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    fixture.add_song(SongSpec::new(lib, "s1", "One")).await;
    let ann = fixture.user("ann", false, &[lib]).await;
    let bob = fixture.user("bob", false, &[lib]).await;
    fixture
        .service
        .stage_part(
            "ann",
            StagePart {
                run_id: RUN.to_string(),
                part: 1,
                parts: 1,
                ids: vec!["s1".to_string()],
                exclude: Vec::new(),
                stamps: Default::default(),
                rules: None,
            },
        )
        .await
        .expect("staged");
    let uri = format!("/rest/libraryBulk?f=json&action=star&kind=song&stage={RUN}");
    let refused = json_of(library_bulk(State(fixture.app_state()), request(&uri, &bob, None)).await).await;
    assert_eq!(refused["error"]["code"], 50);
    assert_eq!(refused["error"]["octoCode"], "stage_owner");
    let done = json_of(library_bulk(State(fixture.app_state()), request(&uri, &ann, None)).await).await;
    assert_eq!(done["status"], "ok", "{done}");
    assert_eq!(done["libraryBulk"]["done"], 1);
}
