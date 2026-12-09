use axum::body::Body;
use axum::extract::{Request, State};
use axum::response::Response;
use octo_core::settings::AppSettings;
use serde_json::Value;

use super::common::{ManageCall, manage_err};
use super::stage::manage_stage;
use crate::app::AppState;
use crate::controllers::subsonic::action_helpers::SubsonicCall;
use crate::services::accounts::Principal;
use crate::services::manage::errors::{ManageError, octo_code};
use crate::services::manage::test_fixture::Fixture;

const RUN: &str = "wAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

fn request(uri: &str, principal: Option<&Principal>) -> Request {
    let mut req = Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("a request");
    if let Some(principal) = principal {
        req.extensions_mut().insert(principal.clone());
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

#[tokio::test]
async fn navidrome_mode_answers_that_octo_must_run_its_own_library() {
    let state = AppState::for_tests(AppSettings::default());
    let reply = manage_stage(
        State(AppState::clone(&state)),
        request(
            &format!("/rest/manageStage?f=json&runId={RUN}&part=1&parts=1&ids=s1"),
            None,
        ),
    )
    .await;
    let envelope = json_of(reply).await;
    assert_eq!(envelope["status"], "failed");
    assert_eq!(envelope["error"]["code"], 0);
    assert_eq!(
        envelope["error"]["message"],
        "This needs Octo to run its own library"
    );
    assert_eq!(envelope["error"]["octoCode"], "not_octo");
}

#[tokio::test]
async fn an_admin_disabled_mid_session_gets_code_50() {
    let fixture = Fixture::start().await;
    let ann = fixture.user("ann", true, &[1]).await;
    let state = fixture.app_state();
    let first = ManageCall::admin(&state, request("/rest/getManageRuns?f=json", Some(&ann))).await;
    assert!(first.is_ok(), "an active admin passes");
    fixture.disable("ann").await;
    let Err(refused) = ManageCall::admin(&state, request("/rest/getManageRuns?f=json", Some(&ann))).await
    else {
        panic!("a disabled admin with a live session passed");
    };
    let envelope = json_of(refused).await;
    assert_eq!(envelope["error"]["code"], 50);
    assert_eq!(
        envelope["error"]["message"],
        "Only an admin can change the library."
    );
    assert_eq!(envelope["error"]["octoCode"], "not_admin");
    let bob = fixture.user("bob", false, &[1]).await;
    let Err(refused) = ManageCall::admin(&state, request("/rest/getManageRuns?f=json", Some(&bob))).await
    else {
        panic!("a listener passed the admin check");
    };
    assert_eq!(json_of(refused).await["error"]["octoCode"], "not_admin");
}

#[tokio::test]
async fn errors_carry_octo_code_and_octo_part_in_json_and_xml() {
    let fixture = Fixture::start().await;
    let state = fixture.app_state();
    let json_call = SubsonicCall::read(&state, request("/rest/manageEdit?f=json", None))
        .await
        .expect("read");
    let envelope = json_of(manage_err(&json_call, &ManageError::part_missing(3, 4))).await;
    assert_eq!(envelope["error"]["code"], 10);
    assert_eq!(
        envelope["error"]["message"],
        "Part 3 of 4 didn't arrive. Send it again."
    );
    assert_eq!(envelope["error"]["octoCode"], "stage_part_missing");
    assert_eq!(envelope["error"]["octoPart"], 3);
    let plain = json_of(manage_err(&json_call, &ManageError::missing())).await;
    assert!(
        plain["error"].get("octoPart").is_none(),
        "octoPart only for a missing part"
    );
    let xml_call = SubsonicCall::read(&state, request("/rest/manageEdit", None))
        .await
        .expect("read");
    let xml = body_of(manage_err(&xml_call, &ManageError::part_missing(3, 4))).await;
    assert!(xml.contains(r#"status="failed""#), "{xml}");
    assert!(xml.contains(r#"octoCode="stage_part_missing""#), "{xml}");
    assert!(xml.contains(r#"octoPart="3""#), "{xml}");
    assert!(xml.contains(r#"code="10""#), "{xml}");
}

#[tokio::test]
async fn manage_stage_answers_run_id_have_and_parts_and_keeps_the_stage_its_owners() {
    let fixture = Fixture::start().await;
    let ann = fixture.user("ann", false, &[1]).await;
    let bob = fixture.user("bob", false, &[1]).await;
    let stamps = "%7B%22s1%22%3A%221-2-3%22%7D";
    let reply = manage_stage(
        State(fixture.app_state()),
        request(
            &format!("/rest/manageStage?f=json&runId={RUN}&part=1&parts=2&ids=s1&ids=s2&stamps={stamps}"),
            Some(&ann),
        ),
    )
    .await;
    let envelope = json_of(reply).await;
    assert_eq!(envelope["status"], "ok", "{envelope}");
    assert_eq!(envelope["manageStage"]["runId"], RUN);
    assert_eq!(envelope["manageStage"]["have"], 1);
    assert_eq!(envelope["manageStage"]["parts"], 2);
    let reply = manage_stage(
        State(fixture.app_state()),
        request(
            &format!("/rest/manageStage?f=json&runId={RUN}&part=2&parts=2&ids=s3"),
            Some(&bob),
        ),
    )
    .await;
    let envelope = json_of(reply).await;
    assert_eq!(envelope["error"]["code"], 50);
    assert_eq!(
        envelope["error"]["message"],
        "Only the person who selected these can start this change."
    );
    assert_eq!(envelope["error"]["octoCode"], "stage_owner");
    let xml = body_of(
        manage_stage(
            State(fixture.app_state()),
            request(
                &format!("/rest/manageStage?runId={RUN}&part=2&parts=2&ids=s3"),
                Some(&ann),
            ),
        )
        .await,
    )
    .await;
    assert!(
        xml.contains(r#"<manageStage"#) && xml.contains(r#"have="2""#),
        "{xml}"
    );
    let staged = fixture.service.take_stage("ann", RUN).expect("the whole stage");
    assert_eq!(staged.ids, ["s1", "s2", "s3"]);
    assert_eq!(staged.stamps.get("s1").map(String::as_str), Some("1-2-3"));
    assert_eq!(
        fixture
            .service
            .take_stage("ann", RUN)
            .expect_err("taken once")
            .octo_code,
        octo_code::STAGE_EXPIRED
    );
}
