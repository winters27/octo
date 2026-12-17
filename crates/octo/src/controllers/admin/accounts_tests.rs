//! End-to-end HTTP tests for Octo-mode accounts:
//! - First-run owner bootstrap, browse/session, Octo browse/auth, and live AdminRoleCheck
//! - Recovery-code password reset and session revocation
//! - Admin Accounts & API Keys REST API (`/api/admin/accounts/*`)
//! - Octo-mode Subsonic `ping`, `getOpenSubsonicExtensions`, `tokenInfo`, `getUser`, `getUsers`,
//!   `createUser`, `updateUser`, `deleteUser`, `changePassword` (JSON, XML, JSONP, roles, forged header)
//! - Navidrome-mode passthrough preservation and zero stray files in config_dir

use axum::http::{Method, StatusCode};
use octo_core::family::codes::subsonic_token;
use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
use octo_subsonic::xml::XElement;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::test_app::{Reply, app, get, send};
use crate::app::{AppState, TestServices};
use crate::http::pipeline::App;
use crate::services::accounts::{ACCOUNTS_DB, ACCOUNTS_KEY_FILE};

struct OctoFactory {
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    _dir: tempfile::TempDir,
}

impl OctoFactory {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings = AppSettings {
            server: ServerSettings {
                mode: ServerMode::Octo,
                ..Default::default()
            },
            subsonic: SubsonicSettings {
                url: None,
                auto_detect_download_path: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                sign_in: Some("required".to_string()),
                config_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        let app = app((*state).clone());
        Self {
            state,
            app,
            _dir: dir,
        }
    }
}

fn cookie_of(reply: &Reply) -> String {
    let raw = reply.header("set-cookie").expect("set-cookie");
    raw.split(';').next().expect("cookie pair").to_string()
}

async fn post_admin(app: &App, uri: &str, body: &Value, cookie: Option<&str>) -> Reply {
    let mut headers = vec![("X-Octo-Admin", "1")];
    if let Some(c) = cookie {
        headers.push(("Cookie", c));
    }
    send(app, Method::POST, uri, &headers, Some(&body.to_string())).await
}

async fn put_admin(app: &App, uri: &str, body: &Value, cookie: Option<&str>) -> Reply {
    let mut headers = vec![("X-Octo-Admin", "1")];
    if let Some(c) = cookie {
        headers.push(("Cookie", c));
    }
    send(app, Method::PUT, uri, &headers, Some(&body.to_string())).await
}

async fn delete_admin(app: &App, uri: &str, cookie: Option<&str>) -> Reply {
    let mut headers = vec![("X-Octo-Admin", "1")];
    if let Some(c) = cookie {
        headers.push(("Cookie", c));
    }
    send(app, Method::DELETE, uri, &headers, None).await
}

async fn get_cookie(app: &App, uri: &str, cookie: &str) -> Reply {
    send(app, Method::GET, uri, &[("Cookie", cookie)], None).await
}

/// A server whose accounts can't be read is not a new one: nobody is asked to create its first admin.
#[tokio::test]
async fn accounts_that_cannot_be_read_never_look_like_a_new_server() {
    let f = OctoFactory::new();
    std::fs::write(f._dir.path().join("accounts.db"), "not a database ".repeat(400)).expect("a broken file");

    let session = get(&f.app, "/api/admin/browse/session").await.json();

    assert_eq!(session["serverMode"], "octo");
    assert_eq!(session["needsBootstrap"], false);
}

#[tokio::test]
async fn octo_bootstrap_dashboard_auth_role_revocation_and_recovery_reset() {
    let f = OctoFactory::new();

    // Before bootstrap: browse/session reports octo mode + needsBootstrap = true.
    let before = get(&f.app, "/api/admin/browse/session").await;
    assert_eq!(before.status, StatusCode::OK);
    let before_json = before.json();
    assert_eq!(before_json["serverMode"], "octo");
    assert_eq!(before_json["needsBootstrap"], true);
    assert_eq!(before_json["signedIn"], false);

    // Unauthenticated access to GET /api/admin/accounts is denied (401).
    assert_eq!(
        get(&f.app, "/api/admin/accounts").await.status,
        StatusCode::UNAUTHORIZED
    );

    // Bootstrap without X-Octo-Admin is refused by admin_guard (403).
    assert_eq!(
        send(
            &f.app,
            Method::POST,
            "/api/admin/accounts/bootstrap",
            &[],
            Some(r#"{"username":"owner","password":"OwnerPassword1"}"#)
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );

    // First-run bootstrap creates owner and opens dashboard session cookie.
    let boot = post_admin(
        &f.app,
        "/api/admin/accounts/bootstrap",
        &json!({
            "username": "owner",
            "password": "OwnerPassword1",
            "displayName": "Main Owner",
            "email": "owner@example.com"
        }),
        None,
    )
    .await;
    assert_eq!(boot.status, StatusCode::OK, "{}", boot.text());
    let boot_json = boot.json();
    assert_eq!(boot_json["ok"], true);
    assert_eq!(boot_json["user"]["username"], "owner");
    assert_eq!(boot_json["user"]["isAdmin"], true);
    assert!(boot_json["user"].get("sealedPassword").is_none());
    let owner_id = boot_json["user"]["id"].as_str().expect("id").to_string();
    let owner_cookie = cookie_of(&boot);

    // Second bootstrap attempt is strictly refused with 409 Conflict!
    let boot_again = post_admin(
        &f.app,
        "/api/admin/accounts/bootstrap",
        &json!({ "username": "hijack", "password": "HijackPassword1" }),
        None,
    )
    .await;
    assert_eq!(boot_again.status, StatusCode::CONFLICT);

    // browse/session now reports needsBootstrap = false and signedIn = true.
    let after = get_cookie(&f.app, "/api/admin/browse/session", &owner_cookie)
        .await
        .json();
    assert_eq!(after["serverMode"], "octo");
    assert_eq!(after["needsBootstrap"], false);
    assert_eq!(after["signedIn"], true);
    assert_eq!(after["user"], "owner");

    // Admin creates a second admin and a regular listener.
    let admin2 = post_admin(
        &f.app,
        "/api/admin/accounts",
        &json!({
            "username": "admin2",
            "password": "Admin2Password!",
            "isAdmin": true,
            "email": "admin2@example.com"
        }),
        Some(&owner_cookie),
    )
    .await;
    assert_eq!(admin2.status, StatusCode::OK, "{}", admin2.text());
    let admin2_id = admin2.json()["user"]["id"].as_str().expect("id").to_string();

    let listener = post_admin(
        &f.app,
        "/api/admin/accounts",
        &json!({
            "username": "alice",
            "password": "AlicePassword!",
            "isAdmin": false
        }),
        Some(&owner_cookie),
    )
    .await;
    assert_eq!(listener.status, StatusCode::OK, "{}", listener.text());

    // Octo-mode browse/auth works for admin2 (no Navidrome URL needed!) and rejects listener + wrong password.
    let bad_pw = post_admin(
        &f.app,
        "/api/admin/browse/auth",
        &json!({ "username": "admin2", "password": "wrong" }),
        None,
    )
    .await;
    assert_eq!(bad_pw.status, StatusCode::UNAUTHORIZED);

    let non_admin = post_admin(
        &f.app,
        "/api/admin/browse/auth",
        &json!({ "username": "alice", "password": "AlicePassword!" }),
        None,
    )
    .await;
    assert_eq!(non_admin.status, StatusCode::UNAUTHORIZED);

    let admin2_login = post_admin(
        &f.app,
        "/api/admin/browse/auth",
        &json!({ "username": "admin2", "password": "Admin2Password!" }),
        None,
    )
    .await;
    assert_eq!(admin2_login.status, StatusCode::OK, "{}", admin2_login.text());
    let admin2_cookie = cookie_of(&admin2_login);

    // admin2 can read /api/admin/accounts right now.
    let list = get_cookie(&f.app, "/api/admin/accounts", &admin2_cookie).await;
    assert_eq!(list.status, StatusCode::OK);
    assert_eq!(list.json()["users"].as_array().expect("arr").len(), 3);
    assert!(!list.text().contains("sealedPassword"));

    // Owner demotes admin2 -> admin2's dashboard session is invalidated IMMEDIATELY!
    let demote = put_admin(
        &f.app,
        &format!("/api/admin/accounts/{admin2_id}"),
        &json!({ "isAdmin": false }),
        Some(&owner_cookie),
    )
    .await;
    assert_eq!(demote.status, StatusCode::OK, "{}", demote.text());
    assert_eq!(
        get_cookie(&f.app, "/api/admin/accounts", &admin2_cookie)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    // Even if a fresh browse session token existed for admin2, AdminRoleCheck rejects immediately in Octo mode!
    let forged_session = f.state.browse_sessions.create("admin2");
    assert_eq!(
        get_cookie(
            &f.app,
            "/api/admin/accounts",
            &format!("octo_browse={forged_session}")
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED
    );

    // Owner cannot be deleted or demoted because owner is now the last active admin (409).
    assert_eq!(
        delete_admin(
            &f.app,
            &format!("/api/admin/accounts/{owner_id}"),
            Some(&owner_cookie)
        )
        .await
        .status,
        StatusCode::CONFLICT
    );
    assert_eq!(
        put_admin(
            &f.app,
            &format!("/api/admin/accounts/{owner_id}"),
            &json!({ "disabled": true }),
            Some(&owner_cookie)
        )
        .await
        .status,
        StatusCode::CONFLICT
    );

    // Recovery code session can reset owner's password and revokes owner's previous cookie.
    let code = f.state.admin_recovery_code.current().expect("recovery code");
    let rec_login = post_admin(&f.app, "/api/admin/auth/recovery", &json!({ "code": code }), None).await;
    assert_eq!(rec_login.status, StatusCode::OK, "{}", rec_login.text());
    let rec_cookie = cookie_of(&rec_login);

    let reset = post_admin(
        &f.app,
        &format!("/api/admin/accounts/{owner_id}/password"),
        &json!({ "password": "RecoveredPass99!" }),
        Some(&rec_cookie),
    )
    .await;
    assert_eq!(reset.status, StatusCode::OK, "{}", reset.text());

    // Old owner cookie was revoked by password reset; new password signs in cleanly.
    assert_eq!(
        get_cookie(&f.app, "/api/admin/accounts", &owner_cookie)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let new_login = post_admin(
        &f.app,
        "/api/admin/browse/auth",
        &json!({ "username": "owner", "password": "RecoveredPass99!" }),
        None,
    )
    .await;
    assert_eq!(new_login.status, StatusCode::OK);

    f.state.accounts.close().await;
}

#[tokio::test]
async fn octo_subsonic_auth_forms_user_endpoints_roles_and_forged_header() {
    let f = OctoFactory::new();

    // Bootstrap owner + create listener + create API key via Admin API.
    let boot = post_admin(
        &f.app,
        "/api/admin/accounts/bootstrap",
        &json!({
            "username": "owner",
            "password": "OwnerSecret1",
            "email": "owner@example.com"
        }),
        None,
    )
    .await;
    assert_eq!(boot.status, StatusCode::OK);
    let owner_cookie = cookie_of(&boot);
    let owner_id = boot.json()["user"]["id"].as_str().expect("id").to_string();

    let key_reply = post_admin(
        &f.app,
        &format!("/api/admin/accounts/{owner_id}/api-keys"),
        &json!({ "label": "Desktop" }),
        Some(&owner_cookie),
    )
    .await;
    assert_eq!(key_reply.status, StatusCode::OK);
    let key_json = key_reply.json()["apiKey"].clone();
    let raw_key = key_json["rawKey"].as_str().expect("rawKey").to_string();
    let key_id = key_json["id"].as_str().expect("keyId").to_string();

    // List keys does NOT expose rawKey or keyHash.
    let listed_keys = get_cookie(
        &f.app,
        &format!("/api/admin/accounts/{owner_id}/api-keys"),
        &owner_cookie,
    )
    .await;
    assert_eq!(listed_keys.status, StatusCode::OK);
    assert!(!listed_keys.text().contains(&raw_key));
    assert_eq!(listed_keys.json()["apiKeys"].as_array().expect("arr").len(), 1);

    let salt = "abcdef123456";
    let tok = subsonic_token("OwnerSecret1", salt);
    let enc_pw = format!("enc:{}", hex::encode("OwnerSecret1"));

    // 1. ping: u+p, u+enc:, u+t+s, apiKey, jwt, Bearer header, XML, JSONP
    for uri in [
        "/rest/ping.view?u=owner&p=OwnerSecret1&f=json",
        &format!("/rest/ping?u=owner&p={enc_pw}&f=json"),
        &format!("/rest/ping.view?u=owner&t={tok}&s={salt}&f=json"),
        &format!("/rest/ping?apiKey={raw_key}&f=json"),
    ] {
        let r = get(&f.app, uri).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}");
        let env = &r.json()["subsonic-response"];
        assert_eq!(env["status"], "ok", "{uri}: {env}");
        assert_eq!(env["type"], "navidrome");
        assert_eq!(env["serverVersion"], "0.65.0");
        assert_eq!(env["openSubsonic"], true);
    }

    // XML ping
    let xml_ping = get(&f.app, &format!("/rest/ping?u=owner&t={tok}&s={salt}")).await;
    assert_eq!(xml_ping.status, StatusCode::OK);
    let xml_root = XElement::parse(&xml_ping.text()).expect("xml");
    assert_eq!(xml_root.attribute("status"), Some("ok"));
    assert_eq!(xml_root.attribute("openSubsonic"), Some("true"));

    // JSONP ping
    let jsonp_ping = get(
        &f.app,
        &format!("/rest/ping?u=owner&t={tok}&s={salt}&f=jsonp&callback=myCb"),
    )
    .await;
    assert_eq!(jsonp_ping.status, StatusCode::OK);
    assert!(jsonp_ping.text().starts_with("myCb("));
    assert!(jsonp_ping.text().contains(r#""status":"ok""#));

    // JWT via query param & Authorization: Bearer header
    let auth_owner = match f
        .state
        .accounts
        .verify_password(
            "owner",
            "OwnerSecret1",
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        )
        .await
    {
        crate::services::accounts::AccountAuthOutcome::Accepted(u) => u,
        other => panic!("unexpected {other:?}"),
    };
    let jwt = f
        .state
        .accounts
        .issue_jwt(&auth_owner, std::time::Duration::from_secs(3600))
        .await
        .expect("jwt");
    let jwt_ping = get(&f.app, &format!("/rest/ping?jwt={jwt}&f=json")).await;
    assert_eq!(jwt_ping.json()["subsonic-response"]["status"], "ok");
    let bearer_ping = send(
        &f.app,
        Method::GET,
        "/rest/ping?f=json",
        &[("Authorization", &format!("Bearer {jwt}"))],
        None,
    )
    .await;
    assert_eq!(bearer_ping.json()["subsonic-response"]["status"], "ok");

    // Error cases on ping: apiKey + u -> error 43; wrong password -> HTTP 200 error 40; forged header ignored -> error 10!
    let multi = get(&f.app, &format!("/rest/ping?apiKey={raw_key}&u=owner&f=json")).await;
    assert_eq!(multi.status, StatusCode::OK);
    assert_eq!(multi.json()["subsonic-response"]["error"]["code"], 43);

    let wrong = get(&f.app, "/rest/ping?u=owner&p=WrongPass99&f=json").await;
    assert_eq!(wrong.status, StatusCode::OK);
    assert_eq!(wrong.json()["subsonic-response"]["status"], "failed");
    assert_eq!(wrong.json()["subsonic-response"]["error"]["code"], 40);

    let forged = send(
        &f.app,
        Method::GET,
        "/rest/ping?f=json",
        &[("X-Octo-Principal", "owner")],
        None,
    )
    .await;
    assert_eq!(forged.status, StatusCode::OK);
    assert_eq!(forged.json()["subsonic-response"]["status"], "failed");
    assert_eq!(forged.json()["subsonic-response"]["error"]["code"], 10);

    // 2. getOpenSubsonicExtensions in Octo mode includes apiKeyAuthentication v1 (JSON & XML) without Navidrome!
    let ext_json = get(&f.app, "/rest/getOpenSubsonicExtensions?f=json").await;
    assert_eq!(ext_json.status, StatusCode::OK);
    let ext_list = ext_json.json()["subsonic-response"]["openSubsonicExtensions"]
        .as_array()
        .expect("extensions")
        .clone();
    assert!(
        ext_list
            .iter()
            .any(|e| e["name"] == "apiKeyAuthentication" && e["versions"] == json!([1])),
        "{ext_list:?}"
    );
    let ext_xml = get(&f.app, "/rest/getOpenSubsonicExtensions").await;
    assert_eq!(ext_xml.status, StatusCode::OK);
    assert!(ext_xml.text().contains(r#"name="apiKeyAuthentication""#));

    // 3. tokenInfo (JSON & XML)
    let ti = get(&f.app, &format!("/rest/tokenInfo?apiKey={raw_key}&f=json")).await;
    assert_eq!(ti.json()["subsonic-response"]["tokenInfo"]["username"], "owner");
    let ti_xml = get(&f.app, &format!("/rest/tokenInfo.view?apiKey={raw_key}")).await;
    assert!(ti_xml.text().contains(r#"username="owner""#));

    // 4. Admin creates listener via Subsonic createUser (with enc: password, role flags, musicFolderId)
    let listener_enc = format!("enc:{}", hex::encode("ListenerPw1"));
    let created = get(
        &f.app,
        &format!(
            "/rest/createUser?u=owner&t={tok}&s={salt}&username=bob&password={listener_enc}&email=bob@example.com&downloadRole=false&musicFolderId=1&musicFolderId=2&f=json"
        ),
    )
    .await;
    assert_eq!(
        created.json()["subsonic-response"]["status"],
        "ok",
        "{}",
        created.text()
    );

    // 5. Role enforcement for listener (bob):
    // - getUsers / createUser / updateUser / deleteUser -> error 50
    for uri in [
        "/rest/getUsers?u=bob&p=ListenerPw1&f=json",
        "/rest/createUser?u=bob&p=ListenerPw1&username=eve&password=EvePassword1&f=json",
        "/rest/updateUser?u=bob&p=ListenerPw1&username=owner&adminRole=false&f=json",
        "/rest/deleteUser?u=bob&p=ListenerPw1&username=owner&f=json",
    ] {
        let r = get(&f.app, uri).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}");
        assert_eq!(
            r.json()["subsonic-response"]["error"]["code"],
            50,
            "{uri}: {}",
            r.text()
        );
    }

    // - getUser self -> ok (JSON & XML); getUser other -> error 50
    let bob_self = get(&f.app, "/rest/getUser?u=bob&p=ListenerPw1&f=json").await;
    let bob_user = &bob_self.json()["subsonic-response"]["user"];
    assert_eq!(bob_user["username"], "bob");
    assert_eq!(bob_user["email"], "bob@example.com");
    assert_eq!(bob_user["adminRole"], false);
    assert_eq!(bob_user["downloadRole"], false);
    assert_eq!(bob_user["folder"], json!([1, 2]));

    let bob_xml = get(&f.app, "/rest/getUser?u=bob&p=ListenerPw1").await;
    let bob_xml_root = XElement::parse(&bob_xml.text()).expect("xml");
    let bob_xml_user = bob_xml_root
        .elements()
        .find(|e| e.name == "user")
        .expect("user el");
    assert_eq!(bob_xml_user.attribute("username"), Some("bob"));
    assert_eq!(bob_xml_user.attribute("downloadRole"), Some("false"));

    let bob_other = get(&f.app, "/rest/getUser?u=bob&p=ListenerPw1&username=owner&f=json").await;
    assert_eq!(bob_other.json()["subsonic-response"]["error"]["code"], 50);

    // - changePassword other -> error 50; changePassword self -> ok & old password stops working!
    let cp_other = get(
        &f.app,
        "/rest/changePassword?u=bob&p=ListenerPw1&username=owner&password=HackedPass1&f=json",
    )
    .await;
    assert_eq!(cp_other.json()["subsonic-response"]["error"]["code"], 50);

    let cp_self = get(
        &f.app,
        "/rest/changePassword?u=bob&p=ListenerPw1&username=bob&password=BobNewPass22&f=json",
    )
    .await;
    assert_eq!(cp_self.json()["subsonic-response"]["status"], "ok");
    assert_eq!(
        get(&f.app, "/rest/ping?u=bob&p=ListenerPw1&f=json").await.json()["subsonic-response"]["error"]["code"],
        40
    );
    assert_eq!(
        get(&f.app, "/rest/ping?u=bob&p=BobNewPass22&f=json").await.json()["subsonic-response"]["status"],
        "ok"
    );

    // 6. Admin getUsers (JSON & XML), updateUser (including last-admin guard), deleteUser
    let users_json = get(&f.app, &format!("/rest/getUsers?u=owner&t={tok}&s={salt}&f=json")).await;
    assert_eq!(
        users_json.json()["subsonic-response"]["users"]["user"]
            .as_array()
            .expect("users")
            .len(),
        2
    );
    let users_xml = get(&f.app, &format!("/rest/getUsers?u=owner&t={tok}&s={salt}")).await;
    assert!(users_xml.text().contains(r#"username="owner""#));
    assert!(users_xml.text().contains(r#"username="bob""#));

    // Demoting or deleting last admin via Subsonic endpoints -> error 50
    let demote_last = get(
        &f.app,
        &format!("/rest/updateUser?u=owner&t={tok}&s={salt}&username=owner&adminRole=false&f=json"),
    )
    .await;
    assert_eq!(demote_last.json()["subsonic-response"]["error"]["code"], 50);

    let delete_last = get(
        &f.app,
        &format!("/rest/deleteUser?u=owner&t={tok}&s={salt}&username=owner&f=json"),
    )
    .await;
    assert_eq!(delete_last.json()["subsonic-response"]["error"]["code"], 50);

    // Deleting bob works and bob can no longer ping.
    let del_bob = get(
        &f.app,
        &format!("/rest/deleteUser?u=owner&t={tok}&s={salt}&username=bob&f=json"),
    )
    .await;
    assert_eq!(del_bob.json()["subsonic-response"]["status"], "ok");
    assert_eq!(
        get(&f.app, "/rest/ping?u=bob&p=BobNewPass22&f=json").await.json()["subsonic-response"]["error"]["code"],
        40
    );

    // Revoke API key via Admin API -> tokenInfo immediately rejects with error 40.
    let revoke = delete_admin(
        &f.app,
        &format!("/api/admin/accounts/{owner_id}/api-keys/{key_id}"),
        Some(&owner_cookie),
    )
    .await;
    assert_eq!(revoke.status, StatusCode::OK);
    let ti_revoked = get(&f.app, &format!("/rest/tokenInfo?apiKey={raw_key}&f=json")).await;
    assert_eq!(ti_revoked.json()["subsonic-response"]["error"]["code"], 40);

    f.state.accounts.close().await;
}

/// Fails without the change: both delete paths only forgot the account's likes, so its lists,
/// queued songs, pause and the import caches stayed for the next account of that name.
#[tokio::test]
async fn deleting_an_account_forgets_everything_it_imported() {
    let f = OctoFactory::new();
    let boot = post_admin(
        &f.app,
        "/api/admin/accounts/bootstrap",
        &json!({ "username": "owner", "password": "OwnerPassword1" }),
        None,
    )
    .await;
    assert_eq!(boot.status, StatusCode::OK, "{}", boot.text());
    let owner_cookie = cookie_of(&boot);
    let made = post_admin(
        &f.app,
        "/api/admin/accounts",
        &json!({ "username": "alice", "password": "AlicePassword!", "isAdmin": false }),
        Some(&owner_cookie),
    )
    .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.text());
    let alice_id = made.json()["user"]["id"].as_str().expect("id").to_string();
    let made = post_admin(
        &f.app,
        "/api/admin/accounts",
        &json!({ "username": "bob", "password": "BobbyPassword!", "isAdmin": false }),
        Some(&owner_cookie),
    )
    .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.text());
    f.state.imports.hold_everything_of("alice");
    f.state.imports.hold_everything_of("bob");

    let deleted = delete_admin(
        &f.app,
        &format!("/api/admin/accounts/{alice_id}"),
        Some(&owner_cookie),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
    assert_eq!(f.state.imports.held_of("alice"), Vec::<&str>::new());
    assert!(!f.state.imports.held_of("bob").is_empty(), "Bob keeps his");

    let salt = "abcdef123456";
    let tok = subsonic_token("OwnerPassword1", salt);
    let deleted = get(
        &f.app,
        &format!("/rest/deleteUser?u=owner&t={tok}&s={salt}&username=bob&f=json"),
    )
    .await;
    assert_eq!(
        deleted.json()["subsonic-response"]["status"],
        "ok",
        "{}",
        deleted.text()
    );
    assert_eq!(f.state.imports.held_of("bob"), Vec::<&str>::new());

    f.state.accounts.close().await;
}

/// Fails without the change: the words a stopped family removal left outlived the account, so a
/// new account of that name was shown them.
#[tokio::test]
async fn deleting_an_account_forgets_a_family_removal_that_stopped() {
    let f = OctoFactory::new();
    let boot = post_admin(
        &f.app,
        "/api/admin/accounts/bootstrap",
        &json!({ "username": "owner", "password": "OwnerPassword1" }),
        None,
    )
    .await;
    assert_eq!(boot.status, StatusCode::OK, "{}", boot.text());
    let owner_cookie = cookie_of(&boot);
    let made = post_admin(
        &f.app,
        "/api/admin/accounts",
        &json!({ "username": "alice", "password": "AlicePassword!", "isAdmin": false }),
        Some(&owner_cookie),
    )
    .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.text());
    let alice_id = made.json()["user"]["id"].as_str().expect("id").to_string();
    let made = post_admin(
        &f.app,
        "/api/admin/accounts",
        &json!({ "username": "bob", "password": "BobbyPassword!", "isAdmin": false }),
        Some(&owner_cookie),
    )
    .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.text());
    let stopped = "Octo could not move their files.";
    let words = octo_core::i18n::words::Words::new(octo_core::key!("family.members.files_not_moved"));
    f.state.family.set_removal_stopped("alice", words.clone());
    f.state.family.set_removal_stopped("bob", words);

    let deleted = delete_admin(
        &f.app,
        &format!("/api/admin/accounts/{alice_id}"),
        Some(&owner_cookie),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
    assert_eq!(f.state.family.removal_problem("alice"), None);
    assert_eq!(
        f.state.family.removal_problem("bob").as_deref(),
        Some(stopped),
        "Bob's account is still there"
    );

    let salt = "abcdef123456";
    let tok = subsonic_token("OwnerPassword1", salt);
    let deleted = get(
        &f.app,
        &format!("/rest/deleteUser?u=owner&t={tok}&s={salt}&username=bob&f=json"),
    )
    .await;
    assert_eq!(
        deleted.json()["subsonic-response"]["status"],
        "ok",
        "{}",
        deleted.text()
    );
    assert_eq!(f.state.family.removal_problem("bob"), None);

    f.state.accounts.close().await;
}

#[tokio::test]
async fn navidrome_mode_relays_user_endpoints_and_creates_no_account_files() {
    let nav = MockServer::builder().start().await;
    Mock::given(method("GET"))
        .and(path("/rest/getUser"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "subsonic-response": {
                "status": "ok",
                "version": "1.16.1",
                "user": { "username": "navuser", "adminRole": true }
            }
        })))
        .mount(&nav)
        .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let settings = AppSettings {
        subsonic: SubsonicSettings {
            url: Some(nav.uri()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let state = AppState::for_tests_with(
        settings,
        TestServices {
            config_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    );
    let router = app((*state).clone());

    let reply = get(&router, "/rest/getUser?u=navuser&p=pw&username=navuser&f=json").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["subsonic-response"]["user"]["username"], "navuser");

    // Navidrome mode leaves config_dir untouched by accounts.db / accounts.key.
    assert!(!dir.path().join(ACCOUNTS_DB).exists());
    assert!(!dir.path().join(ACCOUNTS_KEY_FILE).exists());
}
