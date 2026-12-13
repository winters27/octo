//! The web player's account, shares and radio pages through the real Subsonic routes in Octo
//! mode: a share edit turns downloads off and on and the list says which (Navidrome's share
//! record keeps `downloadable`), only the owner or an admin edits or deletes a share, the
//! password change the player sends (form post, `enc:` password, signed with the current
//! password) takes effect at once, and only an admin adds, edits or deletes a radio station.

use axum::body::Body;
use axum::http::Method;
use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
use serde_json::Value;

use super::test_app::{Reply, get, send};
use crate::app::{AppState, TestServices};
use crate::http::pipeline::{App, app_routes, build_with};
use crate::http::static_files::StaticAssets;
use crate::services::accounts::{AccountThrottle, CreateUserInput, UserRoles};

const OWNER: &str = "u=owner&p=OwnerPass123!&v=1.16.1&c=octo-web";
const LISTENER: &str = "u=listener&p=ListenerPass123!&v=1.16.1&c=octo-web";

struct OctoServer {
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    _dir: tempfile::TempDir,
}

impl OctoServer {
    async fn start() -> OctoServer {
        let dir = tempfile::tempdir().expect("a temp dir");
        let settings = AppSettings {
            server: ServerSettings {
                mode: ServerMode::Octo,
                ..Default::default()
            },
            subsonic: SubsonicSettings {
                url: Some(String::new()),
                auto_detect_download_path: false,
                enable_search_discovery: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                deezer_base_url: Some("http://127.0.0.1:1".to_string()),
                last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
                ..Default::default()
            },
        );
        state
            .accounts
            .bootstrap_owner("owner", "OwnerPass123!", Some("Owner"), Some("owner@octo.local"))
            .await
            .expect("the owner is made");
        state
            .accounts
            .create_user(CreateUserInput {
                username: "listener".to_string(),
                password: "ListenerPass123!".to_string(),
                display_name: "Listener".to_string(),
                email: "listener@octo.local".to_string(),
                is_admin: false,
                roles: UserRoles {
                    stream_role: true,
                    share_role: true,
                    ..UserRoles::default()
                },
                library_ids: vec![1],
            })
            .await
            .expect("the listener is made");
        let app = build_with((*state).clone(), app_routes(&StaticAssets::default()));
        OctoServer {
            state,
            app,
            _dir: dir,
        }
    }

    async fn share_of(&self, owner: &str, description: &str) -> String {
        self.state
            .user_data
            .create_share(owner, description, vec!["song-1".to_string()], None, true)
            .await
            .expect("the share is made")
            .id
    }

    async fn shares(&self, auth: &str) -> Vec<Value> {
        let reply = get(&self.app, &format!("/rest/getShares?{auth}&f=json")).await;
        assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
        reply.envelope()["shares"]["share"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    async fn share(&self, auth: &str, id: &str) -> Value {
        self.shares(auth)
            .await
            .into_iter()
            .find(|share| share["id"] == id)
            .unwrap_or_else(|| panic!("share {id} is listed"))
    }

    async fn stop(self) {
        self.state.accounts.close().await;
        self.state.user_data.close().await;
    }
}

fn failed_with(reply: &Reply, code: i64) {
    let envelope = reply.envelope();
    assert_eq!(envelope["status"], "failed", "{}", reply.text());
    assert_eq!(envelope["error"]["code"], code, "{}", reply.text());
}

fn enc(password: &str) -> String {
    format!("enc:{}", hex::encode(password.as_bytes()))
}

async fn form_post(app: &App, endpoint: &str, body: String) -> Reply {
    send(
        app,
        Method::POST,
        &format!("/rest/{endpoint}"),
        &[("content-type", "application/x-www-form-urlencoded")],
        Body::from(body),
    )
    .await
}

#[tokio::test]
async fn a_share_edit_turns_downloads_off_and_on_and_the_list_says_which() {
    let server = OctoServer::start().await;
    let id = server.share_of("listener", "Road trip").await;
    assert_eq!(server.share(LISTENER, &id).await["downloadable"], true);

    let off = get(
        &server.app,
        &format!("/rest/updateShare?{LISTENER}&f=json&id={id}&downloadable=false"),
    )
    .await;
    assert_eq!(off.envelope()["status"], "ok", "{}", off.text());
    let listed = server.share(LISTENER, &id).await;
    assert_eq!(listed["downloadable"], false);
    assert_eq!(listed["description"], "Road trip");

    let renamed = get(
        &server.app,
        &format!("/rest/updateShare?{LISTENER}&f=json&id={id}&description=Beach%20day"),
    )
    .await;
    assert_eq!(renamed.envelope()["status"], "ok", "{}", renamed.text());
    let listed = server.share(LISTENER, &id).await;
    assert_eq!(listed["description"], "Beach day");
    assert_eq!(
        listed["downloadable"], false,
        "an edit that leaves downloads out keeps them as they were"
    );

    let xml = get(&server.app, &format!("/rest/getShares?{LISTENER}"))
        .await
        .text();
    assert!(xml.contains(r#"downloadable="false""#), "{xml}");

    let on = get(
        &server.app,
        &format!("/rest/updateShare?{LISTENER}&f=json&id={id}&downloadable=true&expires=0"),
    )
    .await;
    assert_eq!(on.envelope()["status"], "ok", "{}", on.text());
    let listed = server.share(LISTENER, &id).await;
    assert_eq!(listed["downloadable"], true);
    assert!(
        listed.get("expires").is_none(),
        "expires=0 means the link never runs out"
    );
    server.stop().await;
}

#[tokio::test]
async fn only_the_owner_or_an_admin_edits_or_deletes_a_share() {
    let server = OctoServer::start().await;
    let owners = server.share_of("owner", "Owner mix").await;
    let mine = server.share_of("listener", "Mine").await;

    let listed: Vec<String> = server
        .shares(LISTENER)
        .await
        .iter()
        .filter_map(|share| share["id"].as_str().map(str::to_string))
        .collect();
    assert_eq!(listed, vec![mine.clone()], "a listener sees only their own links");
    let everyone = server.shares(OWNER).await;
    assert_eq!(everyone.len(), 2, "an admin sees every link, as in Navidrome");
    assert!(everyone.iter().any(|share| share["username"] == "listener"));

    let refused = get(
        &server.app,
        &format!("/rest/updateShare?{LISTENER}&f=json&id={owners}&downloadable=false"),
    )
    .await;
    failed_with(&refused, 50);
    assert_eq!(server.share(OWNER, &owners).await["downloadable"], true);
    let refused = get(
        &server.app,
        &format!("/rest/deleteShare?{LISTENER}&f=json&id={owners}"),
    )
    .await;
    failed_with(&refused, 50);

    let by_admin = get(
        &server.app,
        &format!("/rest/updateShare?{OWNER}&f=json&id={mine}&downloadable=false"),
    )
    .await;
    assert_eq!(by_admin.envelope()["status"], "ok", "{}", by_admin.text());
    assert_eq!(server.share(LISTENER, &mine).await["downloadable"], false);
    let deleted = get(
        &server.app,
        &format!("/rest/deleteShare?{OWNER}&f=json&id={mine}"),
    )
    .await;
    assert_eq!(deleted.envelope()["status"], "ok", "{}", deleted.text());
    assert!(server.shares(LISTENER).await.is_empty());
    server.stop().await;
}

#[tokio::test]
async fn the_players_password_change_takes_effect_at_once() {
    let server = OctoServer::start().await;
    let app = &server.app;
    let wrong = form_post(
        app,
        "changePassword",
        format!(
            "u=listener&p={}&v=1.16.1&c=octo-web&f=json&username=listener&password={}",
            enc("NotMyPassword1"),
            enc("BrandNewPass456")
        ),
    )
    .await;
    failed_with(&wrong, 40);
    let still = get(app, &format!("/rest/ping?{LISTENER}&f=json")).await;
    assert_eq!(
        still.envelope()["status"],
        "ok",
        "a refused change leaves the password as it was"
    );

    let other = form_post(
        app,
        "changePassword",
        format!(
            "u=listener&p={}&v=1.16.1&c=octo-web&f=json&username=owner&password={}",
            enc("ListenerPass123!"),
            enc("BrandNewPass456")
        ),
    )
    .await;
    failed_with(&other, 50);

    let short = form_post(
        app,
        "changePassword",
        format!(
            "u=listener&p={}&v=1.16.1&c=octo-web&f=json&username=listener&password={}",
            enc("ListenerPass123!"),
            enc("short")
        ),
    )
    .await;
    assert_eq!(short.envelope()["status"], "failed", "{}", short.text());
    assert!(
        short.envelope()["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("at least 8 characters"),
        "{}",
        short.text()
    );

    let changed = form_post(
        app,
        "changePassword",
        format!(
            "u=listener&p={}&v=1.16.1&c=octo-web&f=json&username=listener&password={}",
            enc("ListenerPass123!"),
            enc("Brand new pass ü 456")
        ),
    )
    .await;
    assert_eq!(changed.envelope()["status"], "ok", "{}", changed.text());
    failed_with(&get(app, &format!("/rest/ping?{LISTENER}&f=json")).await, 40);
    let new_sign_in = get(
        app,
        &format!(
            "/rest/ping?u=listener&p={}&v=1.16.1&c=octo-web&f=json",
            enc("Brand new pass ü 456")
        ),
    )
    .await;
    assert_eq!(new_sign_in.envelope()["status"], "ok", "{}", new_sign_in.text());
    server.stop().await;
}

/// Someone changing their password is already signed in, so the wait names the password and its
/// length, never "sign-in attempts" and "later".
#[tokio::test]
async fn too_many_wrong_passwords_say_how_long_to_wait() {
    let server = OctoServer::start().await;
    let mut last = None;
    for attempt in 0..=AccountThrottle::MAX_PER_ACCOUNT {
        let form = format!(
            "u=listener&p={}&v=1.16.1&c=octo-web&f=json&username=listener&password={}",
            enc(&format!("NotMyPassword{attempt}")),
            enc("BrandNewPass456")
        );
        last = Some(form_post(&server.app, "changePassword", form).await);
    }
    let last = last.expect("an answer");
    failed_with(&last, 0);
    assert_eq!(
        last.envelope()["error"]["message"],
        "Too many password attempts. Try again in 15 minutes."
    );
    server.stop().await;
}

#[tokio::test]
async fn only_an_admin_adds_edits_or_deletes_a_radio_station() {
    let server = OctoServer::start().await;
    let app = &server.app;
    let stations = |auth: &'static str| async move {
        let reply = get(app, &format!("/rest/getInternetRadioStations?{auth}&f=json")).await;
        reply.envelope()["internetRadioStations"]["internetRadioStation"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    };

    failed_with(
        &get(
            app,
            &format!("/rest/createInternetRadioStation?{LISTENER}&f=json&name=Mine&streamUrl=http%3A%2F%2Fradio.test%2Fa"),
        )
        .await,
        50,
    );
    assert!(stations(LISTENER).await.is_empty());

    let made = get(
        app,
        &format!(
            "/rest/createInternetRadioStation?{OWNER}&f=json&name=Night%20jazz&streamUrl=http%3A%2F%2Fradio.test%2Fjazz&homepageUrl=http%3A%2F%2Fradio.test"
        ),
    )
    .await;
    assert_eq!(made.envelope()["status"], "ok", "{}", made.text());
    let listed = stations(LISTENER).await;
    assert_eq!(listed.len(), 1, "everyone hears the station an admin adds");
    let id = listed[0]["id"].as_str().expect("a station id").to_string();
    assert_eq!(listed[0]["homePageUrl"], "http://radio.test");

    failed_with(
        &get(
            app,
            &format!("/rest/updateInternetRadioStation?{LISTENER}&f=json&id={id}&name=Taken&streamUrl=http%3A%2F%2Fradio.test%2Fx"),
        )
        .await,
        50,
    );
    let edited = get(
        app,
        &format!(
            "/rest/updateInternetRadioStation?{OWNER}&f=json&id={id}&name=Late%20jazz&streamUrl=http%3A%2F%2Fradio.test%2Flate"
        ),
    )
    .await;
    assert_eq!(edited.envelope()["status"], "ok", "{}", edited.text());
    let listed = stations(LISTENER).await;
    assert_eq!(listed[0]["name"], "Late jazz");
    assert_eq!(listed[0]["streamUrl"], "http://radio.test/late");

    failed_with(
        &get(
            app,
            &format!("/rest/deleteInternetRadioStation?{LISTENER}&f=json&id={id}"),
        )
        .await,
        50,
    );
    let gone = get(
        app,
        &format!("/rest/deleteInternetRadioStation?{OWNER}&f=json&id={id}"),
    )
    .await;
    assert_eq!(gone.envelope()["status"], "ok", "{}", gone.text());
    assert!(stations(LISTENER).await.is_empty());
    server.stop().await;
}
