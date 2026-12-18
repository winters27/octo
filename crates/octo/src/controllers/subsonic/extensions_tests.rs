//! getAcquisitions, getOpenSubsonicExtensions, getLibraryActions, getUpgrades and libraryAction
//! as the Octo app sees them through the Subsonic API, plus the stars that feed getAcquisitions.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::path::{Path, PathBuf};

use octo_core::settings::{
    AppSettings, LibraryAction, LibraryActionDefinition, LibraryActionSettings, SoulseekSettings,
    SubsonicSettings,
};
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use octo_subsonic::xml::XElement;
use regex::Regex;
use serde_json::{Value, json};
use wiremock::matchers::{any, path_regex};
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

use super::test_app::*;
use crate::app::AppState;
use crate::http::pipeline::App;
use crate::services::library::StoredActionState;

// ---------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------

const SONG_ID: &str = "nd-teardrop";
const SONG_PATH: &str = "Massive Attack/Mezzanine/03 - Teardrop.flac";
const SONG_BYTES: &[u8] = b"fLaC not really, but the right size";

fn ok_json() -> ResponseTemplate {
    navidrome_json(r#"{"subsonic-response":{"status":"ok","version":"1.16.1","type":"navidrome"}}"#)
}

fn wrong_password() -> ResponseTemplate {
    navidrome_json(
        r#"{"subsonic-response":{"status":"failed","version":"1.16.1","type":"navidrome","error":{"code":40,"message":"Wrong username or password"}}}"#,
    )
}

/// The extension list Navidrome answers, in the format asked for.
fn extensions_answer(request: &MockRequest, json_list: &str) -> ResponseTemplate {
    if query_of(request).get("f").map(String::as_str) == Some("json") {
        navidrome_json(&format!(
            r#"{{"subsonic-response":{{"status":"ok","version":"1.16.1","type":"navidrome","serverVersion":"0.58.0","openSubsonic":true,"openSubsonicExtensions":{json_list}}}}}"#
        ))
    } else {
        ResponseTemplate::new(200).set_body_raw(
            r#"<subsonic-response xmlns="http://subsonic.org/restapi" status="ok" version="1.16.1" type="navidrome"><openSubsonicExtensions name="formPost"><versions>1</versions></openSubsonicExtensions></subsonic-response>"#
                .as_bytes()
                .to_vec(),
            "application/xml",
        )
    }
}

/// How many requests reached one of these paths.
async fn count(server: &MockServer, matches: impl Fn(&str) -> bool) -> usize {
    received_paths(server)
        .await
        .iter()
        .filter(|path| matches(path))
        .count()
}

async fn pings(server: &MockServer) -> usize {
    count(server, |p| p == "/rest/ping").await
}

/// `openSubsonicExtensions` of a JSON answer as name → versions.
fn extensions_of(envelope: &Value) -> Vec<(String, Vec<i64>)> {
    envelope["openSubsonicExtensions"]
        .as_array()
        .expect("an extension list")
        .iter()
        .map(|e| {
            (
                e["name"].as_str().expect("a name").to_string(),
                e["versions"]
                    .as_array()
                    .expect("versions")
                    .iter()
                    .map(|v| v.as_i64().expect("a version"))
                    .collect(),
            )
        })
        .collect()
}

fn extension<'a>(extensions: &'a [(String, Vec<i64>)], name: &str) -> Option<&'a Vec<i64>> {
    extensions.iter().find(|(n, _)| n == name).map(|(_, v)| v)
}

/// The `openSubsonicExtensions` children of an XML answer.
fn xml_extensions(text: &str) -> Vec<XElement> {
    let root = XElement::parse(text).expect("XML");
    root.elements()
        .filter(|e| e.name == "openSubsonicExtensions")
        .cloned()
        .collect()
}

fn first_version(element: &XElement) -> Option<String> {
    element
        .elements()
        .find(|e| e.name == "versions")
        .map(XElement::value)
}

fn sorted_keys(object: &Value) -> Vec<String> {
    let mut keys: Vec<String> = object.as_object().expect("an object").keys().cloned().collect();
    keys.sort();
    keys
}

// ---------------------------------------------------------------------------------------
// Acquisitions
// ---------------------------------------------------------------------------------------

/// Navidrome as far as these calls need it: a ping that accepts the token "good" for anyone,
/// a star that it records, and a short extension list in either format.
struct AcquisitionNavidrome;

impl Respond for AcquisitionNavidrome {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let path = request.url.path();
        let query = query_of(request);
        if path.ends_with("/rest/star") || path.ends_with("/rest/star.view") {
            return ok_json();
        }
        if path.ends_with("/rest/ping") {
            return if query.get("t").map(String::as_str) == Some("good") {
                ok_json()
            } else {
                wrong_password()
            };
        }
        if path.ends_with("/rest/getOpenSubsonicExtensions") {
            return extensions_answer(
                request,
                r#"[{"name":"formPost","versions":[1]},{"name":"songLyrics","versions":[1]}]"#,
            );
        }
        ResponseTemplate::new(404)
    }
}

struct AcquisitionApp {
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    navidrome: MockServer,
    _directory: tempfile::TempDir,
}

impl AcquisitionApp {
    async fn new(change: impl FnOnce(&mut AppSettings)) -> AcquisitionApp {
        let navidrome = MockServer::builder().start().await;
        Mock::given(any())
            .respond_with(AcquisitionNavidrome)
            .mount(&navidrome)
            .await;
        let directory = tempfile::tempdir().expect("a temp dir");
        let mut settings = AppSettings {
            soulseek: SoulseekSettings {
                base_url: Some("http://127.0.0.1:1".into()),
                ..Default::default()
            },
            ..settings(&navidrome.uri())
        };
        change(&mut settings);
        let state = state_with(settings, |_| {});
        state
            .settings
            .set_raw("Library:DownloadPath", Some(&directory.path().to_string_lossy()));
        state.music_folder.set_for_tests(directory.path());
        AcquisitionApp {
            app: app(&state),
            state,
            navidrome,
            _directory: directory,
        }
    }

    /// The stars Navidrome received, as `user:id`.
    async fn stars(&self) -> Vec<String> {
        self.navidrome
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path().ends_with("/rest/star") || r.url.path().ends_with("/rest/star.view"))
            .map(|r| {
                let q = query_of(r);
                format!(
                    "{}:{}",
                    q.get("u").cloned().unwrap_or_default(),
                    q.get("id").cloned().unwrap_or_default()
                )
            })
            .collect()
    }

    fn seed(&self) {
        let tracker = &self.state.acquisition_tracker;
        tracker.begin(
            "soulseek",
            "3kX9Qm",
            Some("3kX9Qm"),
            Some("alice"),
            Some("Daft Punk"),
            Some("Da Funk"),
            Some("Homework"),
        );
        tracker.transfer(
            "soulseek",
            "3kX9Qm",
            Some(12_180_000),
            Some(29_000_000),
            Some(42.0),
            Some("Soulseek"),
        );
        tracker.begin(
            "soulseek",
            "7bYz2p",
            Some("7bYz2p"),
            Some("bob"),
            Some("Air"),
            Some("Sexy Boy"),
            Some("Moon Safari"),
        );
    }

    fn register_teardrop(&self) -> String {
        self.state.external_id_registry.register(SoulseekRouting {
            kind: RoutingKind::Song,
            artist: Some("Massive Attack".into()),
            title: Some("Teardrop".into()),
            album: Some("Mezzanine".into()),
            duration: Some(330),
            ..Default::default()
        })
    }
}

fn acq_auth(user: &str) -> String {
    auth(user, "good", "octo-android")
}

fn acquisitions_of(envelope: &Value) -> Vec<Value> {
    envelope["acquisitions"]["acquisition"]
        .as_array()
        .expect("a list of acquisitions")
        .clone()
}

#[tokio::test]
async fn get_acquisitions_returns_only_the_callers_rows_in_the_apps_shape() {
    let t = AcquisitionApp::new(|_| {}).await;
    t.seed();

    // No f=json: JSON regardless.
    let reply = get(
        &t.app,
        &format!("/rest/getAcquisitions.view?{}", acq_auth("alice")),
    )
    .await;
    assert_eq!(reply.media_type().as_deref(), Some("application/json"));
    let envelope = reply.envelope();

    assert_eq!(envelope["status"], "ok");
    assert_eq!(envelope["version"], "1.16.1");
    assert_eq!(envelope["type"], "octo");

    let rows = acquisitions_of(&envelope);
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];

    assert_eq!(
        sorted_keys(row),
        [
            "ahead",
            "album",
            "artist",
            "bytesDone",
            "bytesTotal",
            "coverArt",
            "error",
            "id",
            "key",
            "kind",
            "libraryId",
            "logLines",
            "note",
            "peer",
            "progress",
            "quality",
            "source",
            "startedAt",
            "state",
            "title",
            "updatedAt"
        ]
    );
    assert_eq!(row["key"], "soulseek:3kX9Qm");
    assert_eq!(row["kind"], "download");
    assert_eq!(row["coverArt"], "3kX9Qm");
    assert_eq!(row["logLines"], 2);
    assert_eq!(row["id"], "3kX9Qm");
    assert_eq!(row["artist"], "Daft Punk");
    assert_eq!(row["title"], "Da Funk");
    assert_eq!(row["album"], "Homework");
    assert_eq!(row["state"], "downloading");
    assert_eq!(row["progress"].as_f64(), Some(0.42));
    assert_eq!(row["bytesDone"].as_i64(), Some(12_180_000));
    assert_eq!(row["bytesTotal"].as_i64(), Some(29_000_000));
    assert_eq!(row["source"], "Soulseek");
    let stamp = Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$").expect("regex");
    assert!(
        stamp.is_match(row["startedAt"].as_str().expect("startedAt")),
        "{row}"
    );
    assert!(
        stamp.is_match(row["updatedAt"].as_str().expect("updatedAt")),
        "{row}"
    );
    assert!(row["error"].is_null());
    assert!(row["libraryId"].is_null());
}

#[tokio::test]
async fn get_acquisitions_another_user_sees_only_their_own() {
    let t = AcquisitionApp::new(|_| {}).await;
    t.seed();

    let bob = get(
        &t.app,
        &format!("/rest/getAcquisitions?{}&f=json", acq_auth("bob")),
    )
    .await;
    let rows = acquisitions_of(&bob.envelope());
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["id"], "7bYz2p");
    assert_eq!(rows[0]["state"], "queued");
    assert!(rows[0]["progress"].is_null());

    let carol = get(
        &t.app,
        &format!("/rest/getAcquisitions?{}&f=json", acq_auth("carol")),
    )
    .await;
    assert!(acquisitions_of(&carol.envelope()).is_empty());
}

#[tokio::test]
async fn starring_a_found_song_lists_it_for_the_starrer_under_the_starred_id() {
    let t = AcquisitionApp::new(|_| {}).await;
    let id = t.register_teardrop();

    let star = get(
        &t.app,
        &format!("/rest/star.view?{}&f=json&id={id}", acq_auth("alice")),
    )
    .await;
    assert!(star.status.is_success());

    // No worker runs in this app, so the heart waits in the queue, which is the point.
    let reply = get(
        &t.app,
        &format!("/rest/getAcquisitions.view?{}", acq_auth("alice")),
    )
    .await;
    let rows = acquisitions_of(&reply.envelope());
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["id"], id.as_str());
    assert_eq!(rows[0]["state"], "queued");
    assert_eq!(rows[0]["artist"], "Massive Attack");
    assert_eq!(rows[0]["title"], "Teardrop");
    assert!(t.state.acquisition_tracker.for_user("bob").is_empty());
}

/// Stars Teardrop from `client` and answers how many sign-ins StarOnArrival then holds.
async fn held_after_star(t: &AcquisitionApp, client: &str) -> usize {
    let id = t.register_teardrop();

    let reply = get(
        &t.app,
        &format!("/rest/star.view?{}&f=json&id={id}", auth("alice", "good", client)),
    )
    .await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    // The download is asked for either way; only the favorite depends on who starred it.
    assert_eq!(t.state.acquisition_tracker.for_user("alice").len(), 1);
    t.state.star_on_arrival.held()
}

/// A song already in Navidrome carries Navidrome's own id, so its heart is Navidrome's
/// favorite, sent on as the person who hearted it, and nothing downloads.
#[tokio::test]
async fn starring_a_library_song_is_a_navidrome_favorite_and_downloads_nothing() {
    let t = AcquisitionApp::new(|_| {}).await;

    let reply = get(
        &t.app,
        &format!(
            "/rest/star.view?{}&f=json&id=nd-42",
            auth("alice", "good", "Symfonium")
        ),
    )
    .await;

    assert!(reply.status.is_success());
    assert_eq!(t.stars().await, ["alice:nd-42"]);
    assert!(t.state.track_acquisition_queue.is_idle());
    assert!(t.state.acquisition_tracker.all().is_empty());
    assert_eq!(t.state.star_on_arrival.held(), 0);
}

/// Octo's own apps sync their favorites as stars on library songs. Those reach Navidrome
/// exactly as before: the heart rules for outside songs never touch them.
#[tokio::test]
async fn starring_a_library_song_from_the_octo_app_is_relayed_as_before() {
    let t = AcquisitionApp::new(|_| {}).await;

    let reply = get(
        &t.app,
        &format!(
            "/rest/star.view?{}&f=json&id=nd-42",
            auth("alice", "good", "Octo")
        ),
    )
    .await;

    assert!(reply.status.is_success());
    assert_eq!(t.stars().await, ["alice:nd-42"]);
    assert!(t.state.track_acquisition_queue.is_idle());
    assert_eq!(t.state.star_on_arrival.held(), 0);
}

#[tokio::test]
async fn star_from_the_octo_app_holds_no_sign_in() {
    let t = AcquisitionApp::new(|_| {}).await;
    assert_eq!(held_after_star(&t, "Octo").await, 0);
}

#[tokio::test]
async fn star_from_the_octo_app_holds_the_sign_in_when_download_favorites_is_on() {
    for client in ["Octo", "OctoWeb"] {
        let t = AcquisitionApp::new(|s| s.subsonic.star_downloads_for_requester = true).await;
        assert_eq!(held_after_star(&t, client).await, 1, "{client}");
    }
}

#[tokio::test]
async fn star_from_another_client_holds_the_sign_in() {
    let t = AcquisitionApp::new(|_| {}).await;
    assert_eq!(held_after_star(&t, "Symfonium").await, 1);
}

#[tokio::test]
async fn star_with_download_favorites_off_still_holds_the_sign_in() {
    // The song may turn out to be in the library already, and that heart is always a favorite.
    let t = AcquisitionApp::new(|s| s.subsonic.star_downloads_for_requester = false).await;
    assert_eq!(held_after_star(&t, "Symfonium").await, 1);
}

#[tokio::test]
async fn get_acquisitions_wrong_credentials_reveal_nothing() {
    let t = AcquisitionApp::new(|_| {}).await;
    t.seed();

    let reply = get(
        &t.app,
        &format!(
            "/rest/getAcquisitions.view?{}",
            auth("alice", "bad", "octo-android")
        ),
    )
    .await;

    let envelope = reply.envelope();
    assert_eq!(envelope["status"], "failed");
    assert_eq!(envelope["error"]["code"], 40);
    assert!(envelope.get("acquisitions").is_none());
    assert_eq!(pings(&t.navidrome).await, 1);
}

#[tokio::test]
async fn get_open_subsonic_extensions_adds_octo_acquisitions_to_navidromes_list() {
    let t = AcquisitionApp::new(|_| {}).await;

    let reply = get(
        &t.app,
        "/rest/getOpenSubsonicExtensions.view?f=json&v=1.16.1&c=octo-android",
    )
    .await;

    let envelope = reply.envelope();
    assert_eq!(envelope["status"], "ok");
    assert_eq!(envelope["openSubsonic"], true);
    let extensions = extensions_of(&envelope);
    assert_eq!(
        extension(&extensions, "octoAcquisitions"),
        Some(&vec![1, 2, 3, 4, 5, 6])
    );
    assert!(extension(&extensions, "formPost").is_some());
    assert!(extension(&extensions, "songLyrics").is_some());
    assert!(
        extension(&extensions, "transcodeOffset").is_none(),
        "whether a seek by time works in front of Navidrome is Navidrome's to say"
    );
}

#[tokio::test]
async fn get_open_subsonic_extensions_adds_it_in_xml_too() {
    let t = AcquisitionApp::new(|_| {}).await;

    let reply = get(&t.app, "/rest/getOpenSubsonicExtensions?v=1.16.1&c=test").await;

    let extensions = xml_extensions(&reply.text());
    assert!(extensions.iter().any(|e| e.attribute("name") == Some("formPost")));
    let ours: Vec<_> = extensions
        .iter()
        .filter(|e| e.attribute("name") == Some("octoAcquisitions"))
        .collect();
    assert_eq!(ours.len(), 1);
    assert_eq!(first_version(ours[0]).as_deref(), Some("1"));
    let versions: Vec<String> = ours[0]
        .elements()
        .filter(|e| e.name == "versions")
        .map(XElement::value)
        .collect();
    assert_eq!(versions, ["1", "2", "3", "4", "5", "6"]);
}

// ---- Version 2: the downloads drawer --------------------------------------------------------

#[tokio::test]
async fn get_acquisition_returns_the_row_with_its_log_in_order() {
    let t = AcquisitionApp::new(|_| {}).await;
    t.seed();
    t.state.acquisition_tracker.found(
        "soulseek",
        "3kX9Qm",
        "2 copies fit, best first",
        vec![octo_core::models::download::AcquisitionCandidate {
            source: "Soulseek".into(),
            peer: Some("peer1".into()),
            file: Some("01 - Da Funk.flac".into()),
            folder: Some("Homework".into()),
            format: Some("flac".into()),
            bit_depth: Some(16),
            sample_rate: Some(44100),
            size: Some(31_000_000),
            rank: Some(1),
            ..Default::default()
        }],
        None,
    );

    let envelope = get(
        &t.app,
        &format!(
            "/rest/getAcquisition.view?{}&key=soulseek:3kX9Qm",
            acq_auth("alice")
        ),
    )
    .await
    .envelope();

    let row = &envelope["acquisition"];
    assert_eq!(row["key"], "soulseek:3kX9Qm");
    let lines = row["event"].as_array().expect("the log").clone();
    assert_eq!(
        lines
            .iter()
            .map(|l| l["kind"].as_str().unwrap_or(""))
            .collect::<Vec<_>>(),
        ["queued", "transfer", "found"]
    );
    assert_eq!(lines[1]["text"], "Downloading from Soulseek");
    assert_eq!(lines[1]["detail"], "27.7 MB");
    let copies = lines[2]["candidate"].as_array().expect("copies");
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0]["quality"], "FLAC 16-bit 44.1 kHz");
    assert_eq!(copies[0]["peer"], "peer1");
    assert_eq!(copies[0]["rank"], 1);
}

#[tokio::test]
async fn get_acquisition_someone_elses_row_is_not_found() {
    let t = AcquisitionApp::new(|_| {}).await;
    t.seed();

    let envelope = get(
        &t.app,
        &format!(
            "/rest/getAcquisition.view?{}&key=soulseek:3kX9Qm",
            acq_auth("bob")
        ),
    )
    .await
    .envelope();

    assert_eq!(envelope["status"], "failed");
    assert_eq!(envelope["error"]["code"], 70);
}

#[tokio::test]
async fn clear_acquisitions_takes_only_the_callers_finished_rows() {
    let t = AcquisitionApp::new(|_| {}).await;
    t.seed();
    let tracker = &t.state.acquisition_tracker;
    tracker.begin(
        "soulseek",
        "9zz",
        Some("9zz"),
        Some("alice"),
        Some("Air"),
        Some("La Femme d'Argent"),
        Some("Moon Safari"),
    );
    tracker.fail("soulseek", "9zz", Some("No Soulseek FLAC found"));

    let envelope = get(
        &t.app,
        &format!("/rest/clearAcquisitions.view?{}", acq_auth("alice")),
    )
    .await
    .envelope();

    assert_eq!(envelope["cleared"]["count"], 1);
    // The one still downloading stays, and bob's is not hers to clear.
    assert_eq!(
        tracker
            .for_user("alice")
            .into_iter()
            .map(|r| r.id)
            .collect::<Vec<_>>(),
        ["3kX9Qm"]
    );
    assert_eq!(tracker.for_user("bob").len(), 1);
}

#[tokio::test]
async fn find_songs_starts_a_look_that_get_found_songs_follows_and_pick_found_song_fetches() {
    use futures::FutureExt;

    use crate::services::common::PickedCopy;
    use crate::services::common::song_finder::FoundCopy;

    let t = AcquisitionApp::new(|_| {}).await;
    let id = t.register_teardrop();
    let finder = t.state.song_finder.clone();
    finder.seams(|seams| {
        seams.sources_for = std::sync::Arc::new(|_| {
            vec![
                ("Soulseek".to_string(), None),
                (
                    "Lidarr".to_string(),
                    Some("Lidarr is not set up on this server".to_string()),
                ),
            ]
        });
        seams.search_soulseek = std::sync::Arc::new(|_, _| {
            async {
                Ok((
                    vec![FoundCopy::new(
                        octo_core::models::download::AcquisitionCandidate {
                            source: "Soulseek".into(),
                            peer: Some("peer1".into()),
                            file: Some("03 Teardrop.flac".into()),
                            folder: Some("Mezzanine".into()),
                            format: Some("flac".into()),
                            bit_depth: Some(16),
                            sample_rate: Some(44100),
                            size: Some(40_000_000),
                            length: Some(331),
                            rank: Some(1),
                            title: Some("Teardrop".into()),
                            album: Some("Mezzanine".into()),
                            ..Default::default()
                        },
                        PickedCopy {
                            source: "Soulseek".into(),
                            peer: Some("peer1".into()),
                            file: Some(r"Music\Mezzanine\03 Teardrop.flac".into()),
                            size: 40_000_000,
                            format: Some("flac".into()),
                            ..Default::default()
                        },
                    )],
                    vec!["Massive Attack Teardrop".to_string()],
                    Some("1 file from 1 peer; 1 fits the song".to_string()),
                ))
            }
            .boxed()
        });
    });

    let started = get(
        &t.app,
        &format!("/rest/findSongs.view?{}&id={id}", acq_auth("alice")),
    )
    .await
    .envelope();
    let look = &started["foundSongs"];
    let search = look["id"].as_str().expect("an id").to_string();
    assert_eq!(look["song"]["title"], "Teardrop");
    assert_eq!(look["song"]["coverArt"], id.as_str());
    finder.wait(&search, std::time::Duration::from_secs(10)).await;

    let done = get(
        &t.app,
        &format!("/rest/getFoundSongs.view?{}&search={search}", acq_auth("alice")),
    )
    .await
    .envelope();
    let found = &done["foundSongs"];
    assert_eq!(found["state"], "done");
    let sources: std::collections::HashMap<String, String> = found["source"]
        .as_array()
        .expect("sources")
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap_or("").to_string(),
                s["state"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    assert_eq!(sources["Soulseek"], "done");
    assert_eq!(sources["Lidarr"], "off");
    let copies = found["candidate"].as_array().expect("copies");
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0]["index"], 0);
    let copy_id = copies[0]["id"].as_str().expect("a copy id").to_string();
    assert!(!copy_id.is_empty());
    assert_eq!(copies[0]["album"], "Mezzanine");

    // Bob cannot read or pick alice's look.
    let bobs = get(
        &t.app,
        &format!("/rest/getFoundSongs.view?{}&search={search}", acq_auth("bob")),
    )
    .await
    .envelope();
    assert_eq!(bobs["status"], "failed");

    let picked = get(
        &t.app,
        &format!(
            "/rest/pickFoundSong.view?{}&search={search}&copy={copy_id}",
            acq_auth("alice")
        ),
    )
    .await
    .envelope();
    let pick = &picked["pick"];
    assert_eq!(pick["state"], "queued");
    assert_eq!(pick["key"], format!("soulseek:{id}"));

    // The download waits in the queue (no worker runs here) with the pick pinned to it.
    assert!(t.state.download_picks.has(&id));
    let rows = t.state.acquisition_tracker.for_user("alice");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, "pick");
    assert_eq!(rows[0].note.as_deref(), Some("Getting FLAC from peer1"));
}

/// A look for a library song held as FLAC, whose one copy is FLAC too, run as alice, who may
/// replace songs.
async fn a_look_at_a_flac_library_song(t: &AcquisitionApp) -> (String, String) {
    use futures::FutureExt;

    use crate::services::common::PickedCopy;
    use crate::services::common::song_finder::{FindTarget, FoundCopy};

    let finder = t.state.song_finder.clone();
    finder.seams(|seams| {
        seams.resolve = std::sync::Arc::new(|_, _| {
            async {
                Some(FindTarget {
                    library_id: Some("nd-1".into()),
                    owned_format: Some("flac".into()),
                    owned_quality: Some("FLAC 16-bit 44.1 kHz".into()),
                    owned_path: Some("/music/Massive Attack/Mezzanine/03 Teardrop.flac".into()),
                    ..FindTarget::new("Massive Attack", "Teardrop", Some("Mezzanine"), Some(331), "nd-1")
                })
            }
            .boxed()
        });
        seams.sources_for = std::sync::Arc::new(|_| vec![("Soulseek".to_string(), None)]);
        seams.search_soulseek = std::sync::Arc::new(|_, _| {
            async {
                Ok((
                    vec![FoundCopy::new(
                        octo_core::models::download::AcquisitionCandidate {
                            source: "Soulseek".into(),
                            peer: Some("peer1".into()),
                            file: Some("03 Teardrop.flac".into()),
                            format: Some("flac".into()),
                            size: Some(40_000_000),
                            length: Some(331),
                            rank: Some(1),
                            ..Default::default()
                        },
                        PickedCopy {
                            source: "Soulseek".into(),
                            peer: Some("peer1".into()),
                            file: Some(r"Music\Mezzanine\03 Teardrop.flac".into()),
                            size: 40_000_000,
                            format: Some("flac".into()),
                            length: Some(331),
                            ..Default::default()
                        },
                    )],
                    Vec::new(),
                    None,
                ))
            }
            .boxed()
        });
    });
    let started = get(
        &t.app,
        &format!("/rest/findSongs.view?{}&id=nd-1", acq_auth("alice")),
    )
    .await
    .envelope();
    let search = started["foundSongs"]["id"].as_str().expect("an id").to_string();
    let found = finder
        .wait(&search, std::time::Duration::from_secs(10))
        .await
        .expect("the look");
    assert_eq!(found.state, "done", "{:?}", found.error);
    (search, found.copies[0].id.clone())
}

/// On default settings (Library actions off) an app's look at a library song keeps every gate:
/// the look fails with the reason and a pick queues nothing. The dashboard's twin is in
/// `admin_downloads_tests.rs`.
#[tokio::test]
async fn on_default_settings_an_apps_look_at_a_library_song_is_still_refused() {
    use futures::FutureExt;

    use crate::services::common::PickedCopy;
    use crate::services::common::song_finder::{FindTarget, FoundCopy};

    let t = AcquisitionApp::new(|settings| {
        settings.soulseek.username = Some("u".into());
        settings.soulseek.password = Some("p".into());
    })
    .await;
    let finder = t.state.song_finder.clone();
    finder.seams(|seams| {
        seams.resolve = std::sync::Arc::new(|_, _| {
            async {
                Some(FindTarget {
                    library_id: Some("nd-1".into()),
                    owned_format: Some("flac".into()),
                    owned_quality: Some("FLAC 16-bit 44.1 kHz".into()),
                    owned_path: Some("/music/Massive Attack/Mezzanine/03 Teardrop.flac".into()),
                    ..FindTarget::new("Massive Attack", "Teardrop", Some("Mezzanine"), Some(331), "nd-1")
                })
            }
            .boxed()
        });
        seams.sources_for = std::sync::Arc::new(|_| vec![("Soulseek".to_string(), None)]);
        seams.search_soulseek = std::sync::Arc::new(|_, _| {
            async {
                Ok((
                    vec![FoundCopy::new(
                        octo_core::models::download::AcquisitionCandidate {
                            source: "Soulseek".into(),
                            peer: Some("peer1".into()),
                            file: Some("03 Teardrop.flac".into()),
                            format: Some("flac".into()),
                            ..Default::default()
                        },
                        PickedCopy {
                            source: "Soulseek".into(),
                            peer: Some("peer1".into()),
                            file: Some(r"Music\Mezzanine\03 Teardrop.flac".into()),
                            format: Some("flac".into()),
                            ..Default::default()
                        },
                    )],
                    Vec::new(),
                    None,
                ))
            }
            .boxed()
        });
    });
    let started = get(
        &t.app,
        &format!("/rest/findSongs.view?{}&id=nd-1", acq_auth("alice")),
    )
    .await
    .envelope();
    let search = started["foundSongs"]["id"].as_str().expect("an id").to_string();
    let found = finder
        .wait(&search, std::time::Duration::from_secs(10))
        .await
        .expect("the look");
    assert_eq!(found.state, "failed");
    assert_eq!(found.error.as_deref(), Some("Library actions are off."));

    let picked = pick_as_alice(&t, &search, "c1", "&anyway=true").await;
    assert_ne!(picked["state"], "queued", "{picked}");
    assert!(t.state.upgrade_queue.snapshot().is_empty());
}

fn may_replace(settings: &mut AppSettings) {
    settings.library_actions = LibraryActionSettings {
        enabled: true,
        dry_run: false,
        allowed_users: vec!["alice".into()],
        actions: vec![LibraryActionDefinition {
            action: LibraryAction::BetterQuality,
            enabled: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    settings.soulseek.username = Some("u".into());
    settings.soulseek.password = Some("p".into());
}

async fn pick_as_alice(t: &AcquisitionApp, search: &str, copy: &str, extra: &str) -> Value {
    get(
        &t.app,
        &format!(
            "/rest/pickFoundSong.view?{}&search={search}&copy={copy}{extra}",
            acq_auth("alice")
        ),
    )
    .await
    .envelope()["pick"]
        .clone()
}

#[tokio::test]
async fn pick_found_song_asks_before_replacing_with_a_copy_no_better_and_replaces_on_anyway() {
    let t = AcquisitionApp::new(may_replace).await;
    let (search, copy) = a_look_at_a_flac_library_song(&t).await;
    // An app that cannot ask hears the refusal it always did.
    let old = pick_as_alice(&t, &search, &copy, "").await;
    assert_eq!(old["state"], "skipped");
    assert_eq!(
        old["detail"],
        "Your copy is already lossless, so nothing would be better."
    );

    let asked = pick_as_alice(&t, &search, &copy, "&anyway=false").await;
    assert_eq!(asked["state"], "confirm");
    assert_eq!(
        asked["detail"],
        "This copy is FLAC like yours, so it is not better. Replace yours anyway?"
    );
    assert_eq!(asked["compare"]["yours"]["quality"], "FLAC");
    assert_eq!(asked["compare"]["yours"]["length"], 331);
    assert_eq!(asked["compare"]["copy"]["quality"], "FLAC");
    assert!(asked["compare"]["copy"]["take"].is_null());
    // The list said so before anything was picked.
    let listed = get(
        &t.app,
        &format!("/rest/getFoundSongs.view?{}&search={search}", acq_auth("alice")),
    )
    .await
    .envelope();
    let copy_json = &listed["foundSongs"]["candidate"][0];
    assert_eq!(copy_json["vsYours"], "same");
    assert_eq!(copy_json["vsYoursText"], "Same as yours");
    assert!(listed["foundSongs"]["song"]["take"].is_null());
    assert!(t.state.upgrade_queue.snapshot().is_empty());

    let replaced = pick_as_alice(&t, &search, &copy, "&anyway=true").await;
    assert_eq!(replaced["state"], "queued", "{replaced}");
    let jobs = t.state.upgrade_queue.snapshot();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].requested_by, "alice");
    let anyway = jobs[0]
        .pick
        .as_ref()
        .and_then(|p| p.anyway.clone())
        .expect("replaced anyway");
    assert_eq!(anyway.title, "Teardrop");
    assert_eq!(anyway.length, Some(331));
}

#[tokio::test]
async fn find_songs_an_unknown_id_is_not_found() {
    use futures::FutureExt;

    let t = AcquisitionApp::new(|_| {}).await;
    t.state
        .song_finder
        .seams(|seams| seams.resolve = std::sync::Arc::new(|_, _| async { None }.boxed()));

    let envelope = get(
        &t.app,
        &format!("/rest/findSongs.view?{}&id=nope", acq_auth("alice")),
    )
    .await
    .envelope();

    assert_eq!(envelope["error"]["code"], 70);
}

// ---------------------------------------------------------------------------------------
// Library actions
// ---------------------------------------------------------------------------------------

/// Navidrome as far as these calls need it: a ping that accepts the token "good" or the API
/// key "goodkey", getUser saying whether the caller is an admin (removing needs it), an admin
/// login for Octo's own identity, one song the native API knows, and a short extension list in
/// either format.
struct LibraryNavidrome {
    library_path: String,
    admin: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Respond for LibraryNavidrome {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let path = request.url.path();
        let query = query_of(request);
        if path.ends_with("/rest/ping") {
            let ok = query.get("t").map(String::as_str) == Some("good")
                || matches!(
                    query.get("apiKey").map(String::as_str),
                    Some("goodkey" | "bobkey")
                );
            return if ok { ok_json() } else { wrong_password() };
        }
        if path.ends_with("/rest/tokenInfo") {
            let owner = match query.get("apiKey").map(String::as_str) {
                Some("goodkey") => "alice",
                Some("bobkey") => "bob",
                _ => return wrong_password(),
            };
            return navidrome_json(
                &json!({"subsonic-response": {"status": "ok", "version": "1.16.1",
                    "tokenInfo": {"username": owner}}})
                .to_string(),
            );
        }
        if path.ends_with("/rest/getUser") {
            return navidrome_json(
                &json!({"subsonic-response": {"status": "ok", "version": "1.16.1", "type": "navidrome", "user": {
                    "username": query.get("username"),
                    "adminRole": self.admin.load(std::sync::atomic::Ordering::SeqCst),
                }}})
                .to_string(),
            );
        }
        if path == "/auth/login" {
            return navidrome_json(
                r#"{"token":"admin-jwt","isAdmin":true,"username":"admin","subsonicToken":"st","subsonicSalt":"ss"}"#,
            );
        }
        if path.starts_with("/api/song/") || path.ends_with("/rest/getSong") {
            if path == format!("/api/song/{SONG_ID}") {
                return navidrome_json(
                    &json!({
                        "id": SONG_ID, "path": SONG_PATH, "libraryPath": self.library_path,
                        "size": SONG_BYTES.len(), "suffix": "flac", "title": "Teardrop",
                        "artist": "Massive Attack", "album": "Mezzanine", "duration": 330,
                    })
                    .to_string(),
                );
            }
            return ResponseTemplate::new(404);
        }
        if path.ends_with("/rest/getOpenSubsonicExtensions") {
            return extensions_answer(request, r#"[{"name":"formPost","versions":[1]}]"#);
        }
        ResponseTemplate::new(404)
    }
}

/// A real executor, resolver and quarantine over a temporary music folder. Library actions
/// are on, real (no dry run), Delete is on and alice is allowed, unless a test says otherwise.
struct LibraryApp {
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    navidrome: MockServer,
    directory: tempfile::TempDir,
    /// Whether getUser says the caller is an admin. Removing needs it.
    admin: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Version 3's edits, listed after remove and upgrade whenever library actions are on.
const EDITS: [&str; 6] = ["retag", "joinAlbum", "lookup", "undo", "restore", "cover"];

/// `["remove", .. Edits]` and the like.
fn actions_then_edits(first: &[&str]) -> Value {
    json!(first.iter().chain(EDITS.iter()).collect::<Vec<_>>())
}

impl LibraryApp {
    async fn new(change: impl FnOnce(&mut AppSettings)) -> LibraryApp {
        Self::new_with(change, |_| {}).await
    }

    /// [`Self::new`] with the app's own parts changed too.
    async fn new_with(
        change: impl FnOnce(&mut AppSettings),
        parts: impl FnOnce(&mut crate::app::AppInner),
    ) -> LibraryApp {
        let directory = tempfile::tempdir().expect("a temp dir");
        let song = directory.path().join(SONG_PATH);
        std::fs::create_dir_all(song.parent().expect("a folder")).expect("folders");
        std::fs::write(&song, SONG_BYTES).expect("written");

        let navidrome = MockServer::builder().start().await;
        let admin = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        Mock::given(any())
            .respond_with(LibraryNavidrome {
                library_path: directory.path().to_string_lossy().into_owned(),
                admin: admin.clone(),
            })
            .mount(&navidrome)
            .await;

        let mut settings = AppSettings {
            subsonic: SubsonicSettings {
                url: Some(navidrome.uri()),
                auto_detect_download_path: false,
                admin_username: Some("admin".into()),
                admin_password: Some("admin-password".into()),
                ..Default::default()
            },
            soulseek: SoulseekSettings {
                base_url: Some("http://127.0.0.1:1".into()),
                ..Default::default()
            },
            library_actions: LibraryActionSettings {
                enabled: true,
                dry_run: false,
                allowed_users: vec!["alice".into()],
                actions: vec![LibraryActionDefinition {
                    action: LibraryAction::Delete,
                    enabled: true,
                    ..Default::default()
                }],
                quarantine_retention_days: 14,
                ..Default::default()
            },
            ..Default::default()
        };
        change(&mut settings);
        let state = state_with(settings, parts);
        state
            .settings
            .set_raw("Library:DownloadPath", Some(&directory.path().to_string_lossy()));
        state.music_folder.set_for_tests(directory.path());
        LibraryApp {
            app: app(&state),
            state,
            navidrome,
            directory,
            admin,
        }
    }

    fn song_file(&self) -> PathBuf {
        self.directory.path().join(SONG_PATH)
    }

    fn quarantine(&self) -> PathBuf {
        self.directory.path().join(".octo-trash")
    }

    async fn song_lookups(&self) -> usize {
        count(&self.navidrome, |p| {
            p.starts_with("/api/song/") || p.ends_with("/rest/getSong")
        })
        .await
    }

    /// Nothing moved, nothing looked up, nothing written to the journal.
    async fn assert_untouched(&self) {
        assert!(self.song_file().exists());
        assert!(!self.quarantine().exists());
        assert_eq!(self.song_lookups().await, 0);
        assert!(self.state.library_action_journal.recent(200).is_empty());
    }

    /// GETs `url`, which must answer JSON, and reads it.
    async fn get_json(&self, url: &str) -> Value {
        let reply = get(&self.app, url).await;
        assert_eq!(reply.media_type().as_deref(), Some("application/json"), "{url}");
        reply.json()
    }
}

fn lib_auth(user: &str) -> String {
    auth(user, "good", "octo-android")
}

fn envelope(doc: &Value) -> &Value {
    &doc["subsonic-response"]
}

/// The `libraryAction` of an ok answer, checking the envelope and its exact keys.
fn action(doc: &Value) -> Value {
    let envelope = envelope(doc);
    assert_eq!(envelope["status"], "ok", "{doc}");
    assert_eq!(envelope["type"], "octo");
    assert_eq!(envelope["openSubsonic"], true);
    let action = envelope["libraryAction"].clone();
    assert_eq!(sorted_keys(&action), ["action", "detail", "id", "state"]);
    action
}

fn assert_failed(doc: &Value, code: i64) {
    let envelope = envelope(doc);
    assert_eq!(envelope["status"], "failed", "{doc}");
    assert_eq!(envelope["error"]["code"].as_i64(), Some(code), "{doc}");
    assert!(envelope.get("libraryAction").is_none());
    assert!(envelope.get("libraryActions").is_none());
}

fn files_under(root: &Path, extension: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_under(&path, extension));
        } else if path.extension().is_some_and(|e| e == extension) {
            found.push(path);
        }
    }
    found
}

// getOpenSubsonicExtensions

#[tokio::test]
async fn extensions_list_octo_library_actions_only_while_they_are_on() {
    for (enabled, listed) in [(true, true), (false, false)] {
        let t = LibraryApp::new(|s| s.library_actions.enabled = enabled).await;

        let reply = get(
            &t.app,
            "/rest/getOpenSubsonicExtensions.view?f=json&v=1.16.1&c=octo-android",
        )
        .await;

        let extensions = extensions_of(&reply.envelope());
        assert!(extension(&extensions, "formPost").is_some(), "enabled={enabled}");
        assert!(
            extension(&extensions, "octoAcquisitions").is_some(),
            "enabled={enabled}"
        );
        if listed {
            assert_eq!(
                extension(&extensions, "octoLibraryActions"),
                Some(&vec![1, 2, 3]),
                "enabled={enabled}"
            );
        } else {
            assert!(
                extension(&extensions, "octoLibraryActions").is_none(),
                "enabled={enabled}"
            );
        }
    }
}

#[tokio::test]
async fn extensions_list_octo_library_actions_only_while_they_are_on_in_xml_too() {
    for (enabled, listed) in [(true, true), (false, false)] {
        let t = LibraryApp::new(|s| s.library_actions.enabled = enabled).await;

        let reply = get(&t.app, "/rest/getOpenSubsonicExtensions?v=1.16.1&c=test").await;

        let extensions = xml_extensions(&reply.text());
        let ours: Vec<_> = extensions
            .iter()
            .filter(|e| e.attribute("name") == Some("octoLibraryActions"))
            .collect();
        assert!(
            extensions.iter().any(|e| e.attribute("name") == Some("formPost")),
            "enabled={enabled}"
        );
        if listed {
            assert_eq!(ours.len(), 1, "enabled={enabled}");
            assert_eq!(first_version(ours[0]).as_deref(), Some("1"), "enabled={enabled}");
        } else {
            assert!(ours.is_empty(), "enabled={enabled}");
        }
    }
}

#[tokio::test]
async fn extensions_list_octo_radio_discovery_only_while_radio_is_enabled() {
    for (enabled, listed) in [(true, true), (false, false)] {
        let t = AcquisitionApp::new(|s| {
            s.last_fm.enable_radio = enabled;
            s.last_fm.api_key = if enabled { "test-key".into() } else { String::new() };
        })
        .await;

        let json_reply = get(
            &t.app,
            "/rest/getOpenSubsonicExtensions.view?f=json&v=1.16.1&c=octo-web",
        )
        .await;
        let json_exts = extensions_of(&json_reply.envelope());
        if listed {
            assert_eq!(
                extension(&json_exts, "octoRadioDiscovery"),
                Some(&vec![1]),
                "JSON should advertise octoRadioDiscovery v1 when enabled"
            );
            assert_eq!(
                extension(&json_exts, "octoRadioFollowUp"),
                Some(&vec![1]),
                "JSON should advertise octoRadioFollowUp v1 when enabled"
            );
            let sources_pos = json_exts
                .iter()
                .position(|(n, _)| n == "octoRadioSources")
                .expect("octoRadioSources listed");
            let discovery_pos = json_exts
                .iter()
                .position(|(n, _)| n == "octoRadioDiscovery")
                .expect("octoRadioDiscovery listed");
            assert_eq!(discovery_pos, sources_pos + 1);
            if let Some(stations_pos) = json_exts.iter().position(|(n, _)| n == "octoStations") {
                assert!(discovery_pos < stations_pos);
            }
        } else {
            assert!(
                extension(&json_exts, "octoRadioDiscovery").is_none(),
                "JSON must omit octoRadioDiscovery when radio is off"
            );
            assert!(
                extension(&json_exts, "octoRadioFollowUp").is_none(),
                "JSON must omit octoRadioFollowUp when radio is off"
            );
        }

        let xml_reply = get(&t.app, "/rest/getOpenSubsonicExtensions?v=1.16.1&c=test").await;
        let xml_exts = xml_extensions(&xml_reply.text());
        let ours: Vec<_> = xml_exts
            .iter()
            .filter(|e| e.attribute("name") == Some("octoRadioDiscovery"))
            .collect();
        if listed {
            assert_eq!(ours.len(), 1);
            assert_eq!(first_version(ours[0]).as_deref(), Some("1"));
        } else {
            assert!(ours.is_empty());
        }
    }
}

#[tokio::test]
async fn extensions_report_the_outside_music_mode_and_off_drops_the_outside_only_ones() {
    use octo_core::settings::OutsideMusic;
    for family in [false, true] {
        for (mode, version) in [
            (OutsideMusic::Off, 1),
            (OutsideMusic::StreamOnly, 2),
            (OutsideMusic::StreamAndSave, 3),
        ] {
            let t = AcquisitionApp::new(|s| {
                s.subsonic.outside_music = mode;
                s.family.enabled = family;
                s.last_fm.enable_radio = true;
                s.last_fm.api_key = "test-key".into();
            })
            .await;
            let at = format!("{mode:?} family={family}");

            let reply = get(
                &t.app,
                "/rest/getOpenSubsonicExtensions.view?f=json&v=1.16.1&c=octo-android",
            )
            .await;
            let extensions = extensions_of(&reply.envelope());
            let listed = extensions
                .iter()
                .filter(|(name, _)| name == "octoOutsideMusic")
                .count();
            assert_eq!(listed, 1, "{at}");
            assert_eq!(
                extension(&extensions, "octoOutsideMusic"),
                Some(&vec![version]),
                "{at}"
            );
            let shown = mode != OutsideMusic::Off;
            for name in ["octoRadioDiscovery", "octoStreamVersionChanges"] {
                assert_eq!(extension(&extensions, name).is_some(), shown, "{name} {at}");
            }
            assert_eq!(
                extension(&extensions, "octoRadioFollowUp"),
                Some(&vec![1]),
                "a two-part radio is offered whatever the outside music setting: {at}"
            );
            assert_eq!(
                extension(&extensions, "octoWanted").is_some(),
                mode == OutsideMusic::StreamAndSave,
                "octoWanted {at}"
            );
            assert!(extension(&extensions, "octoPlaylistSongs").is_some(), "{at}");

            let xml = get(&t.app, "/rest/getOpenSubsonicExtensions?v=1.16.1&c=test").await;
            let elements = xml_extensions(&xml.text());
            let ours: Vec<_> = elements
                .iter()
                .filter(|e| e.attribute("name") == Some("octoOutsideMusic"))
                .collect();
            assert_eq!(ours.len(), 1, "{at}");
            assert_eq!(first_version(ours[0]), Some(version.to_string()), "{at}");
            assert_eq!(
                elements.iter().any(|e| e.attribute("name") == Some("octoWanted")),
                mode == OutsideMusic::StreamAndSave,
                "octoWanted in XML {at}"
            );
        }
    }
}

// getLibraryActions

#[tokio::test]
async fn get_library_actions_describes_what_the_caller_may_do_in_the_apps_shape() {
    let t = LibraryApp::new(|_| {}).await;

    // No f=json: JSON regardless.
    let doc = t
        .get_json(&format!("/rest/getLibraryActions.view?{}", lib_auth("alice")))
        .await;

    let envelope = envelope(&doc);
    assert_eq!(envelope["status"], "ok");
    assert_eq!(envelope["version"], "1.16.1");
    assert_eq!(envelope["type"], "octo");
    assert_eq!(envelope["openSubsonic"], true);
    let actions = &envelope["libraryActions"];
    assert_eq!(
        sorted_keys(actions),
        [
            "actions",
            "admin",
            "adminKnown",
            "albumRule",
            "allowed",
            "caller",
            "dryRun",
            "enabled",
            "keepDays",
            "parallel",
            "upgrade",
            "upgradeSource",
            "upgradeSources"
        ]
    );
    assert_eq!(actions["enabled"], true);
    assert_eq!(actions["allowed"], true);
    assert_eq!(actions["dryRun"], false);
    assert_eq!(actions["actions"], actions_then_edits(&["remove"]));
    assert_eq!(actions["admin"], true);
    assert_eq!(actions["keepDays"], 14);
}

#[tokio::test]
async fn get_library_actions_someone_not_on_the_allowlist_is_not_allowed() {
    let t = LibraryApp::new(|_| {}).await;

    let doc = t
        .get_json(&format!("/rest/getLibraryActions?{}&f=json", lib_auth("bob")))
        .await;

    let actions = &envelope(&doc)["libraryActions"];
    assert_eq!(actions["enabled"], true);
    assert_eq!(actions["allowed"], false);
}

#[tokio::test]
async fn get_library_actions_remove_is_offered_only_to_a_navidrome_admin() {
    let t = LibraryApp::new(|_| {}).await;
    t.admin.store(false, std::sync::atomic::Ordering::SeqCst);

    let doc = t
        .get_json(&format!("/rest/getLibraryActions.view?{}", lib_auth("alice")))
        .await;

    let actions = &envelope(&doc)["libraryActions"];
    assert_eq!(actions["admin"], false);
    assert!(
        !actions["actions"]
            .as_array()
            .expect("actions")
            .contains(&json!("remove"))
    );
}

#[tokio::test]
async fn get_library_actions_dry_run_on_delete_off_kept_forever() {
    let t = LibraryApp::new(|s| {
        s.library_actions.dry_run = true;
        s.library_actions.actions[0].enabled = false;
        s.library_actions.quarantine_retention_days = 0;
    })
    .await;

    let doc = t
        .get_json(&format!("/rest/getLibraryActions?{}", lib_auth("alice")))
        .await;

    let actions = &envelope(&doc)["libraryActions"];
    assert_eq!(actions["dryRun"], true);
    // Remove is off; the edits are listed, and the app reads dryRun before offering them.
    assert_eq!(actions["actions"], json!(EDITS));
    assert_eq!(actions["keepDays"], 0);
}

#[tokio::test]
async fn get_library_actions_off_says_so() {
    let t = LibraryApp::new(|s| s.library_actions.enabled = false).await;

    let doc = t
        .get_json(&format!("/rest/getLibraryActions?{}", lib_auth("alice")))
        .await;

    assert_eq!(envelope(&doc)["libraryActions"]["enabled"], false);
}

#[tokio::test]
async fn get_library_actions_wrong_password_is_error40() {
    let t = LibraryApp::new(|_| {}).await;

    let doc = t
        .get_json(&format!(
            "/rest/getLibraryActions.view?{}",
            auth("alice", "bad", "octo-android")
        ))
        .await;

    assert_failed(&doc, 40);
    assert_eq!(pings(&t.navidrome).await, 1);
}

#[tokio::test]
async fn get_library_actions_says_what_it_knows_of_the_caller_and_the_server() {
    use crate::services::library::album_rule::{LibraryRule, RuleSource, classify};

    let t = LibraryApp::new(|_| {}).await;
    let url = format!("/rest/getLibraryActions.view?{}", lib_auth("alice"));

    let doc = t.get_json(&url).await;
    let actions = &envelope(&doc)["libraryActions"];
    assert_eq!(actions["adminKnown"], true);
    assert_eq!(actions["caller"], "named");
    // Better quality is not one of the actions this test server turned on, and where it would
    // look is said anyway.
    assert_eq!(actions["upgrade"], "off");
    assert_eq!(actions["upgradeSources"], t.state.upgrade_sources.name());
    assert!(!actions["upgradeSources"].as_str().expect("words").is_empty());
    // The test server groups albums as Navidrome does by default, and no report says otherwise.
    assert_eq!(actions["albumRule"], "tags");
    assert!(actions.get("splitNotes").is_none());

    // A non-admin is told apart from someone Navidrome was not asked about.
    t.admin.store(false, std::sync::atomic::Ordering::SeqCst);
    let doc = t.get_json(&url).await;
    let actions = &envelope(&doc)["libraryActions"];
    assert_eq!(
        (&actions["admin"], &actions["adminKnown"]),
        (&json!(false), &json!(true))
    );

    // A server that groups albums by folder says so; one whose rule is not known leaves it out.
    t.state.album_rule.set_fixed(
        LibraryRule::Spec(classify("musicbrainz_albumid|folder")),
        RuleSource::Setting,
    );
    let doc = t.get_json(&url).await;
    assert_eq!(envelope(&doc)["libraryActions"]["albumRule"], "folder");
    t.state
        .album_rule
        .set_fixed(LibraryRule::Unknown, RuleSource::None);
    let doc = t.get_json(&url).await;
    assert!(envelope(&doc)["libraryActions"].get("albumRule").is_none());
}

/// A setting read that never ends while the test runs.
struct HeldSettings(std::sync::Arc<tokio::sync::Notify>);

impl crate::services::library::album_rule::RuleSettings for HeldSettings {
    fn ready(&self) -> bool {
        true
    }

    fn read(&self) -> futures::future::BoxFuture<'static, crate::services::library::album_rule::SettingRead> {
        let gate = std::sync::Arc::clone(&self.0);
        Box::pin(async move {
            gate.notified().await;
            crate::services::library::album_rule::SettingRead::NoIdentity
        })
    }
}

#[tokio::test]
async fn get_library_actions_never_waits_for_the_setting_read_and_leaves_the_rule_out_meanwhile() {
    use crate::services::library::album_rule::AlbumRuleReader;
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let reader = std::sync::Arc::new(AlbumRuleReader::new(
        std::sync::Arc::new(HeldSettings(std::sync::Arc::clone(&gate))),
        octo_core::common::Clock::system(),
        None,
    ));
    reader.set_config_wait(std::time::Duration::from_secs(3_600));
    let t = LibraryApp::new_with(|_| {}, |parts| parts.album_rule = std::sync::Arc::clone(&reader)).await;
    let url = format!("/rest/getLibraryActions.view?{}", lib_auth("alice"));

    let doc = tokio::time::timeout(std::time::Duration::from_secs(10), t.get_json(&url))
        .await
        .expect("answered while the setting is still being read");

    let actions = &envelope(&doc)["libraryActions"];
    assert_eq!(actions["enabled"], true);
    assert!(actions.get("albumRule").is_none(), "{actions}");
    gate.notify_waiters();
}

#[test]
fn an_admin_is_known_only_when_navidrome_says_so() {
    use crate::services::subsonic::navidrome_admin_role::CallerAdmin;

    let role = |admin: Value| json!({"subsonic-response": {"status": "ok", "user": {"adminRole": admin}}});
    assert_eq!(
        CallerAdmin::of(Some(&role(json!(true)))),
        CallerAdmin {
            admin: true,
            known: true
        }
    );
    assert_eq!(
        CallerAdmin::of(Some(&role(json!(false)))),
        CallerAdmin {
            admin: false,
            known: true
        }
    );
    // No answer, an answer with no user, and a role that is not a yes or no: not known.
    let unknown = CallerAdmin {
        admin: false,
        known: false,
    };
    assert_eq!(CallerAdmin::of(None), unknown);
    assert_eq!(
        CallerAdmin::of(Some(&json!({"subsonic-response": {"status": "failed"}}))),
        unknown
    );
    assert_eq!(CallerAdmin::of(Some(&role(json!("yes")))), unknown);
    assert_eq!(CallerAdmin::of(Some(&role(Value::Null))), unknown);
}

// libraryAction

#[tokio::test]
async fn remove_moves_the_file_to_quarantine_as_delete_for_the_caller() {
    let t = LibraryApp::new(|_| {}).await;

    // A form post, as formPost clients send it.
    let form = format!("u=alice&t=good&s=salt&v=1.16.1&c=octo-android&id={SONG_ID}&action=remove");
    let reply = send(
        &t.app,
        axum::http::Method::POST,
        "/rest/libraryAction.view",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        form,
    )
    .await;
    assert_eq!(reply.media_type().as_deref(), Some("application/json"));
    let doc = reply.json();

    let action = action(&doc);
    assert_eq!(action["id"], SONG_ID);
    assert_eq!(action["action"], "remove");
    assert_eq!(action["state"], "applied", "{doc}");
    assert_eq!(action["detail"], "Removed. It will not be downloaded again.");

    assert!(!t.song_file().exists());
    let moved = files_under(&t.quarantine(), "flac");
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(std::fs::read(&moved[0]).expect("readable"), SONG_BYTES);

    let journal = t.state.library_action_journal.recent(200);
    assert_eq!(journal.len(), 1, "{journal:?}");
    let entry = &journal[0];
    assert_eq!(entry.action, LibraryAction::Delete);
    assert_eq!(entry.navidrome_id, SONG_ID);
    assert_eq!(entry.username, "alice");
    assert_eq!(entry.state, StoredActionState::Applied);
    assert!(!entry.dry_run);
}

#[tokio::test]
async fn remove_in_a_dry_run_is_rehearsed_and_moves_nothing() {
    let t = LibraryApp::new(|s| s.library_actions.dry_run = true).await;

    let doc = t
        .get_json(&format!(
            "/rest/libraryAction?{}&id={SONG_ID}&action=remove",
            lib_auth("alice")
        ))
        .await;

    let action = action(&doc);
    assert_eq!(action["state"], "rehearsed", "{doc}");
    assert!(
        action["detail"]
            .as_str()
            .expect("a detail")
            .starts_with("Rehearsal: would remove "),
        "{doc}"
    );
    assert!(t.song_file().exists());
    assert!(!t.quarantine().exists());
    let journal = t.state.library_action_journal.recent(200);
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0].state, StoredActionState::Rehearsed);
}

#[tokio::test]
async fn remove_by_someone_not_on_the_allowlist_is_skipped_and_moves_nothing() {
    let t = LibraryApp::new(|_| {}).await;

    let doc = t
        .get_json(&format!(
            "/rest/libraryAction?{}&id={SONG_ID}&action=remove",
            lib_auth("bob")
        ))
        .await;

    let action = action(&doc);
    assert_eq!(action["state"], "skipped");
    assert_eq!(action["detail"], "bob is not on the allowlist.");
    t.assert_untouched().await;
}

#[tokio::test]
async fn remove_with_library_actions_off_is_skipped_and_moves_nothing() {
    let t = LibraryApp::new(|s| s.library_actions.enabled = false).await;

    let doc = t
        .get_json(&format!(
            "/rest/libraryAction?{}&id={SONG_ID}&action=remove",
            lib_auth("alice")
        ))
        .await;

    assert_eq!(action(&doc)["state"], "skipped");
    t.assert_untouched().await;
}

#[tokio::test]
async fn remove_with_delete_off_is_skipped_and_moves_nothing() {
    let t = LibraryApp::new(|s| s.library_actions.actions[0].enabled = false).await;

    let doc = t
        .get_json(&format!(
            "/rest/libraryAction?{}&id={SONG_ID}&action=remove",
            lib_auth("alice")
        ))
        .await;

    assert_eq!(action(&doc)["state"], "skipped");
    t.assert_untouched().await;
}

#[tokio::test]
async fn wrong_lyrics_from_the_app_while_it_is_off_is_skipped_and_touches_nothing() {
    let t = LibraryApp::new(|_| {}).await;

    let doc = t
        .get_json(&format!(
            "/rest/libraryAction?{}&id={SONG_ID}&action=lyrics",
            lib_auth("alice")
        ))
        .await;

    let action = action(&doc);
    assert_eq!(action["action"], "lyrics");
    assert_eq!(action["state"], "skipped", "{doc}");
    assert_eq!(action["detail"], "WrongLyrics is not enabled.");
    t.assert_untouched().await;
}

#[tokio::test]
async fn wrong_cover_from_the_app_in_a_dry_run_is_rehearsed_and_writes_nothing() {
    let t = LibraryApp::new(|s| {
        s.library_actions.dry_run = true;
        s.library_actions.actions.push(LibraryActionDefinition {
            action: LibraryAction::WrongCover,
            enabled: true,
            ..Default::default()
        });
    })
    .await;
    let before = std::fs::read(t.song_file()).expect("readable");

    let doc = t
        .get_json(&format!(
            "/rest/libraryAction?{}&id={SONG_ID}&action=COVER-SWAP",
            lib_auth("alice")
        ))
        .await;

    let action = action(&doc);
    assert_eq!(action["action"], "cover-swap");
    assert_eq!(action["state"], "rehearsed", "{doc}");
    assert!(
        action["detail"]
            .as_str()
            .expect("a detail")
            .starts_with("Rehearsal: would look for another cover for "),
        "{doc}"
    );
    assert_eq!(std::fs::read(t.song_file()).expect("readable"), before);
}

#[tokio::test]
async fn remove_of_a_song_with_no_file_it_can_prove_is_unresolved() {
    let t = LibraryApp::new(|_| {}).await;

    let doc = t
        .get_json(&format!(
            "/rest/libraryAction?{}&id=nd-unknown&action=remove",
            lib_auth("alice")
        ))
        .await;

    let action = action(&doc);
    assert_eq!(action["id"], "nd-unknown");
    assert_eq!(action["state"], "unresolved", "{doc}");
    assert!(t.song_file().exists());
    assert!(!t.quarantine().exists());
}

#[tokio::test]
async fn remove_without_id_or_action_is_error10() {
    for query in [
        "action=remove".to_string(),
        format!("id={SONG_ID}"),
        "id=&action=remove".to_string(),
    ] {
        let t = LibraryApp::new(|_| {}).await;

        let doc = t
            .get_json(&format!("/rest/libraryAction.view?{}&{query}", lib_auth("alice")))
            .await;

        assert_failed(&doc, 10);
        t.assert_untouched().await;
    }
}

#[tokio::test]
async fn remove_any_other_action_is_an_error_and_moves_nothing() {
    for verb in ["delete", "rate", "wrongSong"] {
        let t = LibraryApp::new(|_| {}).await;

        let doc = t
            .get_json(&format!(
                "/rest/libraryAction?{}&id={SONG_ID}&action={verb}",
                lib_auth("alice")
            ))
            .await;

        assert_failed(&doc, 0);
        assert!(
            envelope(&doc)["error"]["message"]
                .as_str()
                .expect("a message")
                .contains(verb),
            "{verb}: {doc}"
        );
        t.assert_untouched().await;
    }
}

#[tokio::test]
async fn remove_with_a_wrong_password_is_error40_and_never_reaches_the_executor() {
    let t = LibraryApp::new(|_| {}).await;

    let doc = t
        .get_json(&format!(
            "/rest/libraryAction?{}&id={SONG_ID}&action=remove",
            auth("alice", "bad", "octo-android")
        ))
        .await;

    assert_failed(&doc, 40);
    assert_eq!(pings(&t.navidrome).await, 1);
    t.assert_untouched().await;
}

#[tokio::test]
async fn remove_with_only_an_api_key_acts_for_its_listener() {
    let t = LibraryApp::new(|_| {}).await;

    let doc = t
        .get_json(&format!(
            "/rest/libraryAction?apiKey=goodkey&v=1.16.1&c=octo-android&id={SONG_ID}&action=remove"
        ))
        .await;

    let action = action(&doc);
    assert_eq!(action["state"], "applied", "{doc}");
    assert!(!t.song_file().exists());
    let journal = t.state.library_action_journal.recent(200);
    assert_eq!(journal.len(), 1, "{journal:?}");
    assert_eq!(journal[0].username, "alice");
    assert_eq!(journal[0].state, StoredActionState::Applied);
}

#[tokio::test]
async fn an_api_key_of_a_listener_off_the_allowlist_is_refused_like_their_sign_in() {
    let t = LibraryApp::new(|_| {}).await;

    let by_password = t
        .get_json(&format!(
            "/rest/libraryAction?{}&id={SONG_ID}&action=remove",
            lib_auth("bob")
        ))
        .await;
    let by_key = t
        .get_json(&format!(
            "/rest/libraryAction?apiKey=bobkey&v=1.16.1&c=octo-android&id={SONG_ID}&action=remove"
        ))
        .await;

    assert_eq!(action(&by_key), action(&by_password), "{by_key} vs {by_password}");
    assert_eq!(action(&by_key)["state"], "skipped");
    assert_eq!(action(&by_key)["detail"], "bob is not on the allowlist.");
    t.assert_untouched().await;
}

#[tokio::test]
async fn a_bad_api_key_is_refused_and_asks_token_info_once() {
    let t = LibraryApp::new(|_| {}).await;

    let doc = t
        .get_json(&format!(
            "/rest/libraryAction?apiKey=nokey&v=1.16.1&c=octo-android&id={SONG_ID}&action=remove"
        ))
        .await;

    assert_failed(&doc, 40);
    // The serve context names an API key's owner before the handler runs: one tokenInfo, whose
    // refusal is kept, so the sign-in check asks nothing more.
    assert_eq!(count(&t.navidrome, |p| p.ends_with("/rest/tokenInfo")).await, 1);
    t.assert_untouched().await;
}

// octoLibraryActions v2: upgrade and getUpgrades

/// Better quality searches Soulseek, so it is offered only where slskd is in use: switched on
/// with an address, as the heart chain uses it.
fn better_quality_on(settings: &mut AppSettings, dry_run: bool, slskd: bool) {
    let login = |value: &str| Some(if slskd { value.to_string() } else { String::new() });
    settings.soulseek.username = login("slskd-user");
    settings.soulseek.password = login("slskd-pass");
    if !slskd {
        settings.soulseek.base_url = None;
    }
    settings.library_actions.actions.push(LibraryActionDefinition {
        action: LibraryAction::BetterQuality,
        enabled: true,
        ..Default::default()
    });
    settings.library_actions.dry_run = dry_run;
}

fn upgrade_url(user: &str) -> String {
    format!(
        "/rest/libraryAction.view?id=nd-1&action=upgrade&{}",
        lib_auth(user)
    )
}

#[tokio::test]
async fn get_library_actions_lists_upgrade_only_while_better_quality_is_on() {
    {
        let off = LibraryApp::new(|_| {}).await;
        let doc = off
            .get_json(&format!("/rest/getLibraryActions.view?{}", lib_auth("alice")))
            .await;
        let actions = &envelope(&doc)["libraryActions"];
        assert_eq!(actions["actions"], actions_then_edits(&["remove"]));
        assert_eq!(actions["parallel"], 1);
    }
    {
        let on = LibraryApp::new(|s| better_quality_on(s, false, true)).await;
        let doc = on
            .get_json(&format!("/rest/getLibraryActions.view?{}", lib_auth("alice")))
            .await;
        assert_eq!(
            envelope(&doc)["libraryActions"]["actions"],
            actions_then_edits(&["remove", "upgrade"])
        );
    }
}

#[tokio::test]
async fn upgrade_is_queued_at_once_and_listed_for_the_caller_first() {
    let t = LibraryApp::new(|s| better_quality_on(s, false, true)).await;
    // An upgrade's work starts by looking the song up, and here a lookup answers only after a
    // minute: an answer that waits on the work runs into the bound below, while one that only
    // queues the job comes back at once.
    Mock::given(path_regex("^/api/song/|/rest/getSong$"))
        .respond_with(ResponseTemplate::new(404).set_delay(std::time::Duration::from_secs(60)))
        .with_priority(1)
        .mount(&t.navidrome)
        .await;

    let doc = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        t.get_json(&upgrade_url("alice")),
    )
    .await
    .expect("the answer waited on the upgrade's work");

    let action = action(&doc);
    assert_eq!(action["id"], "nd-1");
    assert_eq!(action["action"], "upgrade");
    assert_eq!(action["state"], "queued", "{doc}");
    let jobs = t.state.upgrade_queue.snapshot();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].requested_by, "alice");
    assert_eq!(jobs[0].origin, "app");
    t.assert_untouched().await;

    let listed = t
        .get_json(&format!("/rest/getUpgrades.view?{}", lib_auth("alice")))
        .await;
    let rows = envelope(&listed)["upgrades"]
        .as_array()
        .expect("upgrades")
        .clone();
    assert_eq!(rows.len(), 1, "{listed}");
    assert_eq!(rows[0]["id"], "nd-1");
    assert_eq!(rows[0]["state"], "queued");
    assert_eq!(
        sorted_keys(&rows[0]),
        [
            "acquisition",
            "album",
            "artist",
            "detail",
            "id",
            "picked",
            "progress",
            "state",
            "title",
            "updatedAt"
        ]
    );

    let someone_else = t
        .get_json(&format!("/rest/getUpgrades.view?{}", lib_auth("bob")))
        .await;
    assert_eq!(envelope(&someone_else)["upgrades"], json!([]));
}

#[tokio::test]
async fn upgrade_that_could_not_change_anything_is_skipped_with_the_reason() {
    for (user, dry_run, reason) in [("bob", false, "allowed list"), ("alice", true, "Rehearsal is on")] {
        let t = LibraryApp::new(|s| better_quality_on(s, dry_run, true)).await;
        let doc = t.get_json(&upgrade_url(user)).await;
        let action = action(&doc);
        assert_eq!(action["state"], "skipped", "{user}");
        assert!(
            action["detail"].as_str().expect("a detail").contains(reason),
            "{user}: {doc}"
        );
        assert!(t.state.upgrade_queue.snapshot().is_empty(), "{user}");
    }
}

#[tokio::test]
async fn upgrade_with_better_quality_off_is_skipped() {
    let t = LibraryApp::new(|_| {}).await;
    let doc = t.get_json(&upgrade_url("alice")).await;
    assert!(
        action(&doc)["detail"]
            .as_str()
            .expect("a detail")
            .contains("Better quality")
    );
    assert!(t.state.upgrade_queue.snapshot().is_empty());
}

#[tokio::test]
async fn without_slskd_set_up_upgrade_is_not_offered_and_asking_is_skipped() {
    let t = LibraryApp::new(|s| better_quality_on(s, false, false)).await;
    let actions = t
        .get_json(&format!("/rest/getLibraryActions.view?{}", lib_auth("alice")))
        .await;
    let described = &envelope(&actions)["libraryActions"];
    assert!(
        !described["actions"]
            .as_array()
            .expect("actions")
            .iter()
            .any(|a| a == "upgrade")
    );
    assert!(described["upgradeSource"].is_null());

    let doc = t.get_json(&upgrade_url("alice")).await;
    let action = action(&doc);
    assert_eq!(action["state"], "skipped");
    assert!(
        action["detail"]
            .as_str()
            .expect("a detail")
            .contains("not set up")
    );
    assert!(t.state.upgrade_queue.snapshot().is_empty());
}

#[tokio::test]
async fn get_library_actions_names_where_an_upgrade_looks() {
    let t = LibraryApp::new(|s| better_quality_on(s, false, true)).await;
    let doc = t
        .get_json(&format!("/rest/getLibraryActions.view?{}", lib_auth("alice")))
        .await;
    assert_eq!(envelope(&doc)["libraryActions"]["upgradeSource"], "Soulseek");
}

#[tokio::test]
async fn get_upgrades_wrong_password_is_error40() {
    let t = LibraryApp::new(|s| better_quality_on(s, false, true)).await;
    let doc = t
        .get_json(&format!(
            "/rest/getUpgrades.view?{}",
            auth("alice", "wrong", "octo-android")
        ))
        .await;
    let envelope = envelope(&doc);
    assert_eq!(envelope["status"], "failed");
    assert_eq!(envelope["error"]["code"], 40);
}

/// A job whose asker is hidden was skipped with the dashboard's words; the apps show each person
/// only their own jobs, so getUpgrades says it to them.
#[tokio::test]
async fn get_upgrades_tells_the_person_a_hidden_askers_allowlist_skip_as_their_own() {
    use crate::services::library::UpgradeAsk;

    let t = LibraryApp::new(|s| better_quality_on(s, false, true)).await;
    t.state.upgrade_queue.add(
        vec![UpgradeAsk {
            navidrome_id: "nd-1".into(),
            ..Default::default()
        }],
        "alice",
        "heart",
        None,
    );
    // The texts are written out (they are `LibraryActionExecutor::ASKER_NOT_ALLOWED` and
    // `YOU_NOT_ALLOWED`), so the test reads what the apps are served.
    t.state.upgrade_queue.update("nd-1", |job| {
        job.detail = Some("The person who asked is not on the allowlist.".to_string());
    });

    let listed = t
        .get_json(&format!("/rest/getUpgrades.view?{}", lib_auth("alice")))
        .await;
    assert_eq!(
        envelope(&listed)["upgrades"][0]["detail"],
        "You are not on the allowlist."
    );
}

#[tokio::test]
async fn stations_stays_last_with_song_fix() {
    use octo_subsonic::subsonic_response_builder::{SONG_FIX_EXTENSION, STATIONS_EXTENSION};

    let t = AcquisitionApp::new(|_| {}).await;

    let base_json = t
        .state
        .subsonic_response_builder
        .merge_open_subsonic_extensions_with(
            "json", None, None, true, true, true, true, true, true, false, false,
        );
    let with_fix_json = super::extensions::with_song_fix_extension(base_json, "json");
    let parsed_json: Value = serde_json::from_str(&with_fix_json.text()).expect("valid json");
    let json_exts = extensions_of(&parsed_json["subsonic-response"]);
    assert_eq!(extension(&json_exts, SONG_FIX_EXTENSION), Some(&vec![1]));
    assert_eq!(
        json_exts.last().map(|(name, _)| name.as_str()),
        Some(STATIONS_EXTENSION)
    );

    let base_xml = t
        .state
        .subsonic_response_builder
        .merge_open_subsonic_extensions_with(
            "xml", None, None, true, true, true, true, true, true, false, false,
        );
    let with_fix_xml = super::extensions::with_song_fix_extension(base_xml, "xml");
    let xml_exts = xml_extensions(&with_fix_xml.text());
    let xml_names: Vec<&str> = xml_exts.iter().filter_map(|e| e.attribute("name")).collect();
    assert!(xml_names.contains(&SONG_FIX_EXTENSION));
    assert_eq!(xml_names.last().copied(), Some(STATIONS_EXTENSION));

    let http_json = get(
        &t.app,
        "/rest/getOpenSubsonicExtensions.view?f=json&v=1.16.1&c=octo-android",
    )
    .await;
    let live_exts = extensions_of(&http_json.envelope());
    assert_eq!(extension(&live_exts, SONG_FIX_EXTENSION), Some(&vec![1]));

    let http_xml = get(&t.app, "/rest/getOpenSubsonicExtensions?v=1.16.1&c=test").await;
    let live_xml = xml_extensions(&http_xml.text());
    let song_fix_xml: Vec<_> = live_xml
        .iter()
        .filter(|e| e.attribute("name") == Some(SONG_FIX_EXTENSION))
        .collect();
    assert_eq!(song_fix_xml.len(), 1);
    assert_eq!(first_version(song_fix_xml[0]).as_deref(), Some("1"));
}

#[tokio::test]
async fn managed_family_member_gets_personal_edits_and_cannot_touch_shared_songs() {
    use crate::services::family::{FamilyCaller, Member, SharedLibraries};
    use crate::services::library::OWNER_ONLY_SHARED;
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use octo_core::family::abilities::{Abilities, Preset};

    let t = LibraryApp::new(|s| {
        s.family.enabled = true;
        s.library_actions.allowed_users = vec!["member1".into()];
        s.library_actions.actions.push(LibraryActionDefinition {
            action: LibraryAction::WrongLyrics,
            enabled: true,
            ..Default::default()
        });
        s.library_actions.actions.push(LibraryActionDefinition {
            action: LibraryAction::WrongCover,
            enabled: true,
            ..Default::default()
        });
    })
    .await;
    t.admin.store(false, std::sync::atomic::Ordering::SeqCst);
    let members = crate::services::family::members_place::resolve(&t.state.settings, &t.state.music_folder);
    std::fs::create_dir_all(&members).expect("the members folder Family keeps");
    t.state.family_store.upsert_member(Member {
        username: "member1".into(),
        display_name: "Member 1".into(),
        preset: Preset::Member,
        edits: serde_json::Map::new(),
        navidrome_user_id: "nd-member1".into(),
        navidrome_password: String::new(),
        personal_library_id: Some(7),
        shared_libraries: SharedLibraries::All,
        account_password: String::new(),
        created: chrono::Utc::now(),
        suspended: false,
        ntfy_topic: String::new(),
    });
    let caller = FamilyCaller::member("member1", Preset::Member, Abilities::preset(Preset::Member));

    // getLibraryActions reports personalEdits: true and offers "remove" for listed managed members.
    let mut actions_req = Request::builder()
        .uri(format!("/rest/getLibraryActions.view?{}", lib_auth("member1")))
        .body(Body::empty())
        .expect("req");
    actions_req.extensions_mut().insert(caller.clone());
    let actions_resp = super::extensions::get_library_actions(State((*t.state).clone()), actions_req).await;
    let actions_body = actions_resp.into_body().collect().await.expect("body").to_bytes();
    let actions_doc: Value = serde_json::from_slice(&actions_body).expect("json");
    let actions = &envelope(&actions_doc)["libraryActions"];
    assert_eq!(actions["personalEdits"], true, "{actions}");
    assert_eq!(actions["admin"], false, "{actions}");
    let offered: Vec<&str> = actions["actions"]
        .as_array()
        .expect("actions array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        offered.contains(&"remove"),
        "remove offered for personalEdits: {offered:?}"
    );
    assert!(
        offered.contains(&"retag"),
        "retag offered for personalEdits: {offered:?}"
    );

    // Targeting the shared song via copy=true remove is skipped with OWNER_ONLY_SHARED and zero path echo.
    let mut remove_req = Request::builder()
        .uri(format!(
            "/rest/libraryAction.view?{}&id={SONG_ID}&action=remove&copy=true",
            lib_auth("member1")
        ))
        .body(Body::empty())
        .expect("req");
    remove_req.extensions_mut().insert(caller.clone());
    let remove_resp = t
        .state
        .placement_gate
        .run_root(|unlocked| {
            super::extensions::apply_library_action(State((*t.state).clone()), unlocked, remove_req)
        })
        .await
        .expect("ok");
    let remove_body = remove_resp.into_body().collect().await.expect("body").to_bytes();
    let remove_doc: Value = serde_json::from_slice(&remove_body).expect("json");
    let remove_outcome = action(&remove_doc);
    assert_eq!(remove_outcome["state"], "skipped", "{remove_doc}");
    assert_eq!(remove_outcome["detail"], OWNER_ONLY_SHARED);
    assert!(t.song_file().exists(), "shared file was never touched");

    // Targeting the shared song via retag is also skipped with OWNER_ONLY_SHARED.
    let mut retag_req = Request::builder()
        .uri(format!(
            "/rest/libraryAction.view?{}&id={SONG_ID}&action=retag&year=2025",
            lib_auth("member1")
        ))
        .body(Body::empty())
        .expect("req");
    retag_req.extensions_mut().insert(caller.clone());
    let retag_resp = t
        .state
        .placement_gate
        .run_root(|unlocked| {
            super::extensions::apply_library_action(State((*t.state).clone()), unlocked, retag_req)
        })
        .await
        .expect("ok");
    let retag_body = retag_resp.into_body().collect().await.expect("body").to_bytes();
    let retag_doc: Value = serde_json::from_slice(&retag_body).expect("json");
    let retag_outcome = &envelope(&retag_doc)["libraryAction"];
    assert_eq!(retag_outcome["state"], "skipped", "{retag_doc}");
    assert_eq!(retag_outcome["detail"], OWNER_ONLY_SHARED);

    // Targeting the shared song via lyrics or cover-swap is also skipped with
    // OWNER_ONLY_SHARED (routed through the scoped executor rather than refused as owner-only error).
    for action_name in ["lyrics", "cover-swap"] {
        let mut req = Request::builder()
            .uri(format!(
                "/rest/libraryAction.view?{}&id={SONG_ID}&action={action_name}",
                lib_auth("member1")
            ))
            .body(Body::empty())
            .expect("req");
        req.extensions_mut().insert(caller.clone());
        let resp = t
            .state
            .placement_gate
            .run_root(|unlocked| {
                super::extensions::apply_library_action(State((*t.state).clone()), unlocked, req)
            })
            .await
            .expect("ok");
        let body = resp.into_body().collect().await.expect("body").to_bytes();
        let doc: Value = serde_json::from_slice(&body).expect("json");
        let outcome = action(&doc);
        assert_eq!(outcome["state"], "skipped", "{action_name}: {doc}");
        assert_eq!(outcome["detail"], OWNER_ONLY_SHARED, "{action_name}: {doc}");
    }

    // Asking for a better copy of a shared song returns a clean sentence without internal IDs.
    let mut upgrade_req = Request::builder()
        .uri(format!(
            "/rest/libraryAction.view?{}&id={SONG_ID}&action=upgrade",
            lib_auth("member1")
        ))
        .body(Body::empty())
        .expect("req");
    upgrade_req.extensions_mut().insert(caller);
    let upgrade_resp = t
        .state
        .placement_gate
        .run_root(|unlocked| {
            super::extensions::apply_library_action(State((*t.state).clone()), unlocked, upgrade_req)
        })
        .await
        .expect("ok");
    let upgrade_body = upgrade_resp.into_body().collect().await.expect("body").to_bytes();
    let upgrade_doc: Value = serde_json::from_slice(&upgrade_body).expect("json");
    let upgrade_outcome = action(&upgrade_doc);
    assert_eq!(upgrade_outcome["state"], "pending", "{upgrade_doc}");
    assert_eq!(upgrade_outcome["detail"], "Asked for a better copy.");
}
