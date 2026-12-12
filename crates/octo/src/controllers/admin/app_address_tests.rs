//! Where the music apps reach Octo (`appAddress`), the install kind and the build on the status
//! answer, and the install kind on the settings and session answers.

use axum::http::{Method, StatusCode};
use octo_core::settings::{AppSettings, SubsonicSettings};
use serde_json::Value;

use super::system::{AppAddress, app_address};
use super::test_app::{app, get, send};
use crate::app::{AppState, TestServices};
use crate::services::admin::deploy_facts::DeployFacts;
use crate::services::test_support::refused_address;
use crate::services::updates::native_install::InstallKind;

fn facts(
    install: InstallKind,
    app_port_env: Option<u16>,
    listener_port: u16,
    admin_port: u16,
) -> DeployFacts {
    DeployFacts {
        install,
        app_port_env,
        listener_port,
        admin_port,
    }
}

/// Octo with every service at a closed port, so the status answer comes at once, and `deploy`
/// set as startup would.
fn state_with(deploy: Option<DeployFacts>) -> octo_gate_ticket::Guarded<AppState> {
    let closed = format!("http://{}", refused_address());
    let state = AppState::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(closed.clone()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    });
    state.settings.set_raw("Soulseek:BaseUrl", Some(&closed));
    state.settings.set_raw("YouTube:ShimUrl", Some(&closed));
    if let Some(deploy) = deploy {
        state.deploy.set(deploy).expect("facts are set once");
    }
    state
}

async fn status(state: &AppState) -> Value {
    let reply = get(&app(state.clone()), "/api/admin/status").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    reply.json()
}

/// T-R1b. Fails without the change because the answer has no `appAddress`.
#[tokio::test]
async fn without_a_port_of_its_own_the_dashboard_is_not_split() {
    let body = status(&state_with(Some(facts(InstallKind::Docker, Some(5274), 8080, 0)))).await;
    assert_eq!(body["appAddress"]["split"], false);
    assert!(body["appAddress"]["adminPort"].is_null());
    assert!(
        body["appAddress"].get("adminPort").is_some(),
        "adminPort is sent, as null"
    );
    // A state no startup set facts on reads as an other install on one port.
    let unset = status(&state_with(None)).await;
    assert_eq!(unset["appAddress"]["split"], false);
    assert_eq!(unset["appAddress"]["appPort"], 8080);
    assert_eq!(unset["install"], "other");
}

/// T-R1d. Fails without the change because `appPort` is missing (then the guard part holds).
#[tokio::test]
async fn no_request_host_reaches_the_app_address() {
    let state = state_with(Some(facts(InstallKind::Docker, Some(5274), 8080, 5275)));
    let router = app((*state).clone());
    let plain = get(&router, "/api/admin/status").await.json();
    assert_eq!(plain["appAddress"]["appPort"], 5274);
    let headers = [
        ("Host", "evil.example:9999"),
        ("X-Forwarded-Host", "proxy.example"),
    ];
    send(
        &router,
        Method::GET,
        "/rest/ping?u=a&p=b&v=1.16.1&c=test&f=json",
        &headers,
        None,
    )
    .await;
    let hosted = send(&router, Method::GET, "/api/admin/status", &headers, None).await;
    assert_eq!(hosted.json()["appAddress"], plain["appAddress"]);
    assert!(!hosted.text().contains("evil.example"), "{}", hosted.text());
    assert!(!hosted.text().contains("proxy.example"), "{}", hosted.text());
}

/// T-R1g (guard). The signed-out answer stays the four fields and each service's two.
#[tokio::test]
async fn the_signed_out_status_carries_none_of_the_admin_fields() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let closed = format!("http://{}", refused_address());
    let state = AppState::for_tests_with(
        AppSettings::default(),
        TestServices {
            sign_in: Some("required".to_string()),
            config_dir: Some(dir.path().to_path_buf()),
            raw_settings: vec![
                ("Soulseek:BaseUrl".into(), closed.clone()),
                ("YouTube:ShimUrl".into(), closed),
            ],
            ..Default::default()
        },
    );
    state
        .deploy
        .set(facts(InstallKind::Docker, Some(5274), 8080, 5275))
        .expect("facts are set once");
    let body = get(&app((*state).clone()), "/api/admin/status").await.json();
    let mut keys: Vec<&String> = body.as_object().expect("an object").keys().collect();
    keys.sort();
    assert_eq!(keys, ["octo", "serverMode", "services", "signedIn", "time"]);
    for (name, service) in body["services"].as_object().expect("services") {
        let mut fields: Vec<&String> = service.as_object().expect("a service").keys().collect();
        fields.sort();
        assert_eq!(fields, ["configured", "ok"], "{name}");
    }
}

/// T-R1i. Fails without the change because there is no `appAddress` object.
#[tokio::test]
async fn the_app_address_is_five_fields_and_names_no_host_but_the_outside_address() {
    let state = state_with(Some(facts(InstallKind::Native, None, 5274, 5275)));
    let mut changed = (*state.settings.current()).clone();
    changed.server.public_url = "https://music.example.com".to_string();
    state.settings.set(changed);
    let body = status(&state).await;
    let address = body["appAddress"].as_object().expect("appAddress");
    let mut keys: Vec<&String> = address.keys().collect();
    keys.sort();
    assert_eq!(
        keys,
        ["adminPort", "appPort", "appPortGuessed", "publicUrl", "split"]
    );
    for (key, value) in address {
        if key != "publicUrl" {
            assert!(
                value.is_number() || value.is_boolean() || value.is_null(),
                "{key}: {value}"
            );
        }
    }
    assert_eq!(address["publicUrl"], "https://music.example.com");
}

/// T-R1k, the rule. Fails without the change because `app_address` does not exist.
#[test]
fn the_app_port_comes_from_octo_app_port_then_the_listener() {
    let set = DeployFacts::from_lookup(
        |name| (name == "OCTO_APP_PORT").then(|| "5274".to_string()),
        InstallKind::Docker,
        8080,
        5275,
    );
    assert_eq!(
        app_address(&set, ""),
        AppAddress {
            split: true,
            admin_port: Some(5275),
            app_port: 5274,
            app_port_guessed: false,
            public_url: None,
        }
    );
    let docker = app_address(&facts(InstallKind::Docker, None, 8080, 0), "");
    assert_eq!((docker.app_port, docker.app_port_guessed), (8080, true));
    let native = app_address(&facts(InstallKind::Native, None, 5274, 0), "");
    assert_eq!((native.app_port, native.app_port_guessed), (5274, false));
    let other = app_address(&facts(InstallKind::Other, None, 9000, 0), "");
    assert_eq!((other.app_port, other.app_port_guessed), (9000, false));
    let trimmed = app_address(&facts(InstallKind::Native, None, 5274, 0), "  https://x  ");
    assert_eq!(trimmed.public_url.as_deref(), Some("https://x"));
    let blank = app_address(&facts(InstallKind::Native, None, 5274, 0), "   ");
    assert_eq!(blank.public_url, None);
}

/// T-R1k, the bound port. Fails without the change because `appAddress` is missing.
#[tokio::test]
async fn a_changed_admin_port_setting_shows_nothing_until_a_restart() {
    let split = state_with(Some(facts(InstallKind::Docker, Some(5274), 8080, 5275)));
    let mut changed = (*split.settings.current()).clone();
    changed.admin.port = 6000;
    split.settings.set(changed);
    let body = status(&split).await;
    assert_eq!(body["appAddress"]["adminPort"], 5275);
    assert_eq!(body["appAddress"]["split"], true);

    let shared = state_with(Some(facts(InstallKind::Docker, Some(5274), 8080, 0)));
    let mut changed = (*shared.settings.current()).clone();
    changed.admin.port = 5275;
    shared.settings.set(changed);
    let body = status(&shared).await;
    assert_eq!(body["appAddress"]["split"], false);
    assert!(body["appAddress"]["adminPort"].is_null());
    assert_eq!(body["appAddress"]["appPortGuessed"], false);
}

/// T-R1l, the three senders of this card (R-3 adds the settings-file one). Fails without the
/// change because none of them carries the kind.
#[tokio::test]
async fn every_sender_names_the_install_kind() {
    for kind in [InstallKind::Native, InstallKind::Docker, InstallKind::Other] {
        let state = state_with(Some(facts(kind, None, 8080, 0)));
        let router = app((*state).clone());
        let word = kind.as_str();
        assert_eq!(get(&router, "/api/admin/status").await.json()["install"], word);
        assert_eq!(
            get(&router, "/api/admin/settings").await.json()["_meta"]["Install"],
            word
        );
        assert_eq!(
            get(&router, "/api/admin/browse/session").await.json()["install"],
            word
        );
    }
}

/// T-R1o. Fails without the change because the status answer has no `version`.
#[tokio::test]
async fn the_status_version_is_the_build_version() {
    let state = state_with(None);
    let router = app((*state).clone());
    let body = get(&router, "/api/admin/status").await.json();
    assert_eq!(body["version"], octo_core::VERSION);
    assert_eq!(
        get(&router, "/api/admin/settings").await.json()["_meta"]["Version"],
        body["version"]
    );
}
