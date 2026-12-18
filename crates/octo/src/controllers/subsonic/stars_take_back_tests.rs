//! Hearts taken back while their download runs, through the Subsonic routes: one sign-in verdict
//! per request, the name the take-back acts as, what it leaves to the blocks that ran before it,
//! and stars that race an unstar.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::Method;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use bytes::Bytes;
use octo_core::family::abilities::{Abilities, Preset};
use octo_core::fingerprint::heart_gate::{AcquisitionOrigin, WaitingFor};
use octo_core::settings::{AppSettings, HeartDownloadSource, HeartDownloadStep, SoulseekSettings};
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use octo_subsonic::SubsonicCredential;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

use super::super::{star as star_handler, unstar as unstar_handler};
use super::{FollowedLidarr, STARRED2_JSON};
use crate::app::AppState;
use crate::controllers::subsonic::caller_checks::{SignIn, SubsonicCall, refuse_unless_signed_in};
use crate::controllers::subsonic::test_app::{
    NAVIDROME_OK, NAVIDROME_WRONG_PASSWORD, Reply, app, get, navidrome_json, query_of, send, settings,
    state_with,
};
use crate::http::error::AppError;
use crate::http::pipeline::App;
use crate::services::common::acquisition_tracker::key_of;
use crate::services::common::heart_acquisition_coordinator::track_base_key;
use crate::services::common::heart_take_back::{HeartBook, HeartRun, Pause, TEST_WAIT};
use crate::services::common::soulseek_hold_store::HeldAlbumTrack;
use crate::services::common::test_fakes::until;
use crate::services::common::{AcquisitionHeld, AcquisitionRequest, HeldAcquisition, Holder, StarOnArrival};
use crate::services::family::FamilyCaller;
use crate::services::family::test_support::member;
use crate::services::subsonic::CredentialVerdict;

/// A client that is not one of Octo's own apps: its hearts wait as favorites.
const OTHER: &str = "Symfonium";

/// Octo's own apps: their hearts hold a favorite only while StarDownloadsForRequester is on.
const OCTO: &str = StarOnArrival::OCTO_APP_CLIENT;

/// The API keys the stand-in knows, with the owner its tokenInfo names (None: nobody).
const KEYS: [(&str, Option<&str>); 3] = [
    ("bob-key", Some("bob")),
    ("alice-key", Some("alice")),
    ("nameless-key", None),
];

/// Navidrome's answer to `u` sent beside an API key.
const CONFLICTING_SIGN_IN: &str = r#"{"subsonic-response":{"status":"failed","version":"1.16.1","error":{"code":43,"message":"Multiple conflicting authentication mechanisms provided"}}}"#;

/// tokenInfo for a key whose owner Navidrome will not name.
const TOKEN_INFO_NOBODY: &str = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","tokenInfo":{}}}"#;

/// A token sign-in Navidrome takes: `user`, the token "good" over `salt`, the version and `client`.
fn sign_in(user: &str, client: &str, salt: &str) -> String {
    format!("u={user}&t=good&s={salt}&v=1.16.1&c={client}")
}

/// A JWT whose payload names `user`, unsigned, as a forged header carries one.
fn forged_jwt(user: &str) -> String {
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!(r#"{{"sub":"{user}"}}"#));
    format!("eyJhbGciOiJub25lIn0.{payload}.forged")
}

/// Whether `path` is the Subsonic endpoint `endpoint`, with or without `.view`.
fn at(path: &str, endpoint: &str) -> bool {
    path.ends_with(&format!("/rest/{endpoint}")) || path.ends_with(&format!("/rest/{endpoint}.view"))
}

/// Navidrome for these tests. It takes the token "good" (with any salt, and only with `v`), the
/// password "secret", the [`KEYS`], and a `jwt` of "jwt-for-" and `u`; it refuses `u` or any other
/// sign-in beside an API key with error 43. Switched to unreachable, it answers every call with a
/// page that is not a Subsonic answer.
#[derive(Clone, Default)]
struct Stand {
    unreachable: Arc<AtomicBool>,
}

impl Respond for Stand {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        if self.unreachable.load(Ordering::SeqCst) {
            return ResponseTemplate::new(200)
                .set_body_raw(b"<html><body>Router sign-in</body></html>".to_vec(), "text/html");
        }
        let query = query_of(request);
        let value = |key: &str| {
            query
                .get(key)
                .map(String::as_str)
                .filter(|value| !value.is_empty())
        };
        let owner = match value("apiKey") {
            Some(key) => {
                if ["u", "t", "s", "p", "jwt"]
                    .into_iter()
                    .any(|other| value(other).is_some())
                {
                    return navidrome_json(CONFLICTING_SIGN_IN);
                }
                match KEYS.iter().find(|(known, _)| *known == key) {
                    Some((_, owner)) => *owner,
                    None => return navidrome_json(NAVIDROME_WRONG_PASSWORD),
                }
            }
            None => {
                let user = value("u");
                let signed_in = match value("jwt") {
                    Some(jwt) => user.is_some_and(|user| jwt == format!("jwt-for-{user}")),
                    None => {
                        user.is_some()
                            && value("v").is_some()
                            && (value("t") == Some("good") || value("p") == Some("secret"))
                    }
                };
                if !signed_in {
                    return navidrome_json(NAVIDROME_WRONG_PASSWORD);
                }
                user
            }
        };
        let path = request.url.path();
        if at(path, "tokenInfo") {
            return match owner.filter(|_| value("apiKey").is_some()) {
                Some(owner) => navidrome_json(&format!(
                    r#"{{"subsonic-response":{{"status":"ok","version":"1.16.1","tokenInfo":{{"username":"{owner}"}}}}}}"#
                )),
                None => navidrome_json(TOKEN_INFO_NOBODY),
            };
        }
        if at(path, "getStarred2") {
            return navidrome_json(STARRED2_JSON);
        }
        navidrome_json(NAVIDROME_OK)
    }
}

/// An outside song as a client sends it and as the pipeline keys it.
#[derive(Clone)]
struct Tune {
    id: String,
    provider: String,
    external_id: String,
}

impl Tune {
    /// The song as one `id` parameter.
    fn param(&self) -> String {
        format!("id={}", self.id)
    }
}

/// One hold record, as the twins compare it: its holders and who requested it.
type Record = (Vec<String>, Option<String>);

/// What a twin compares: the answer, every Navidrome call (sorted), the songs' hold records, the
/// waiting favorites, alice's and bob's rows, and the Lidarr un-hearts.
#[derive(Debug, PartialEq)]
struct Seen {
    answer: String,
    calls: Vec<String>,
    records: Vec<Vec<Record>>,
    favorites: usize,
    rows: [Vec<String>; 2],
    unhearted: Vec<(String, String)>,
}

/// The app over the stand-in, with hearts going down a YouTube-only song chain (so a chain queues
/// its request at once and waits on it) and the handler's Lidarr follows read from `lidarr`.
struct Rig {
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    navidrome: MockServer,
    stand: Stand,
    lidarr: Arc<FollowedLidarr>,
    directory: tempfile::TempDir,
}

impl Rig {
    async fn new() -> Rig {
        Rig::build(false, false).await
    }

    /// The same with the take-back switched off: today's unstar.
    async fn today() -> Rig {
        Rig::build(true, false).await
    }

    /// Switches off StarDownloadsForRequester so Octo app `+` requests hold no waiting favorite.
    fn without_download_favorites(&self) {
        let mut settings = (*self.state.settings.current()).clone();
        settings.subsonic.star_downloads_for_requester = false;
        self.state.settings.set(settings);
    }

    /// With Family on: the owner winters, alex a member who downloads into their own library, sam a
    /// listener who saves links.
    async fn family() -> Rig {
        Rig::build(false, true).await
    }

    async fn build(take_back_off: bool, family: bool) -> Rig {
        let navidrome = MockServer::builder().start().await;
        let stand = Stand::default();
        Mock::given(any())
            .respond_with(stand.clone())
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
        // A waiting heart is listed only when it becomes a favorite on landing.
        settings.subsonic.star_downloads_for_requester = true;
        settings.subsonic.heart_download_sources = vec![HeartDownloadStep {
            source: HeartDownloadSource::YouTube,
            song_enabled: Some(true),
            album_enabled: Some(true),
            ..Default::default()
        }];
        if family {
            let members = directory.path().join("members");
            std::fs::create_dir_all(&members).expect("the members folder");
            settings.family.enabled = true;
            settings.family.members_path = members.to_string_lossy().into_owned();
        }
        let lidarr = Arc::new(FollowedLidarr::default());
        let follows = lidarr.clone();
        let state = state_with(settings, move |inner| inner.lidarr_hearts = follows);
        state
            .settings
            .set_raw("Library:DownloadPath", Some(&directory.path().to_string_lossy()));
        state.music_folder.set_for_tests(directory.path());
        state
            .heart_acquisition_coordinator
            .heart_book()
            .seams
            .take_back_off
            .store(take_back_off, Ordering::SeqCst);
        if family {
            state.family_store.set_owner("winters");
            state
                .family_store
                .upsert_member(member("alex", Preset::Member, 3));
            state
                .family_store
                .upsert_member(member("sam", Preset::Listener, 4));
        }
        Rig {
            app: app(&state),
            state,
            navidrome,
            stand,
            lidarr,
            directory,
        }
    }

    fn book(&self) -> &Arc<HeartBook> {
        self.state.heart_acquisition_coordinator.heart_book()
    }

    /// An outside song of Mezzanine, registered as the search that found it would.
    fn tune(&self, title: &str) -> Tune {
        let id = self.state.external_id_registry.register(SoulseekRouting {
            kind: RoutingKind::Song,
            artist: Some("Massive Attack".into()),
            title: Some(title.into()),
            album: Some("Mezzanine".into()),
            duration: Some(330),
            ..Default::default()
        });
        let (_, provider, external_id) = self.state.local_library.parse_song_id(&id);
        Tune {
            provider: provider.expect("an outside id"),
            external_id: external_id.expect("an outside id"),
            id,
        }
    }

    /// An outside album: its id and the provider its holds are keyed under.
    fn album(&self, title: &str) -> (String, String) {
        let id = self.state.external_id_registry.register(SoulseekRouting {
            kind: RoutingKind::Album,
            artist: Some("Massive Attack".into()),
            album: Some(title.into()),
            ..Default::default()
        });
        let provider = self
            .state
            .local_library
            .parse_song_id(&id)
            .1
            .unwrap_or_else(|| "soulseek".into());
        (id, provider)
    }

    fn star_uri(&self, sign_in: &str, ids: &str) -> String {
        format!("/rest/star.view?{sign_in}&f=json&{ids}")
    }

    fn unstar_uri(&self, sign_in: &str, ids: &str) -> String {
        format!("/rest/unstar.view?{sign_in}&f=json&{ids}")
    }

    async fn star(&self, sign_in: &str, ids: &str) -> Reply {
        get(&self.app, &self.star_uri(sign_in, ids)).await
    }

    async fn unstar(&self, sign_in: &str, ids: &str) -> Reply {
        get(&self.app, &self.unstar_uri(sign_in, ids)).await
    }

    /// Sends `uri` on its own task, so the test can act while it waits at a pause.
    fn spawn_get(&self, uri: String) -> JoinHandle<Reply> {
        let app = self.app.clone();
        tokio::spawn(async move { get(&app, &uri).await })
    }

    /// A form POST to `endpoint`: with its length stated, or streamed with none.
    async fn post_form(&self, endpoint: &str, form: &str, stated: bool, headers: &[(&str, &str)]) -> Reply {
        let length = form.len().to_string();
        let mut all = vec![("content-type", "application/x-www-form-urlencoded")];
        if stated {
            all.push(("content-length", length.as_str()));
        }
        all.extend_from_slice(headers);
        let body = if stated {
            Body::from(form.to_string())
        } else {
            Body::from_stream(futures::stream::iter([Ok::<Bytes, std::io::Error>(Bytes::from(
                form.to_string(),
            ))]))
        };
        send(
            &self.app,
            Method::POST,
            &format!("/rest/{endpoint}.view"),
            &all,
            body,
        )
        .await
    }

    /// Calls a handler directly as `caller`, as the family gate hands a request on.
    async fn as_member(&self, unstarring: bool, query: &str, caller: FamilyCaller) -> Reply {
        let endpoint = if unstarring { "unstar" } else { "star" };
        let mut request = Request::builder()
            .uri(format!("/rest/{endpoint}.view?{query}"))
            .body(Body::empty())
            .expect("a request");
        request.extensions_mut().insert(caller);
        let response = if unstarring {
            unstar_handler(State((*self.state).clone()), request).await
        } else {
            star_handler(State((*self.state).clone()), request)
                .await
                .expect("answered")
        };
        let (parts, body) = response.into_parts();
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: axum::body::to_bytes(body, usize::MAX)
                .await
                .expect("the body reads"),
        }
    }

    fn call_of(&self, uri: &str) -> SubsonicCall {
        call_on(&self.state, uri)
    }

    async fn requests(&self) -> Vec<MockRequest> {
        self.navidrome.received_requests().await.unwrap_or_default()
    }

    /// Pings Navidrome received with the salt `salt`.
    async fn pings(&self, salt: &str) -> usize {
        self.requests()
            .await
            .iter()
            .filter(|request| at(request.url.path(), "ping"))
            .filter(|request| query_of(request).get("s").map(String::as_str) == Some(salt))
            .count()
    }

    async fn token_infos(&self) -> usize {
        self.requests()
            .await
            .iter()
            .filter(|request| at(request.url.path(), "tokenInfo"))
            .count()
    }

    /// Every call Navidrome received, sorted: method, path, query and body.
    async fn calls(&self) -> Vec<String> {
        let mut calls: Vec<String> = self
            .requests()
            .await
            .iter()
            .map(|request| {
                format!(
                    "{} {}?{} {}",
                    request.method,
                    request.url.path(),
                    request.url.query().unwrap_or(""),
                    String::from_utf8_lossy(&request.body)
                )
            })
            .collect();
        calls.sort();
        calls
    }

    /// Every id value of every request Navidrome received at `endpoint`, one list per request.
    async fn ids_sent_to(&self, endpoint: &str) -> Vec<Vec<String>> {
        self.requests()
            .await
            .iter()
            .filter(|request| at(request.url.path(), endpoint))
            .map(|request| {
                request
                    .url
                    .query_pairs()
                    .filter(|(key, _)| matches!(key.as_ref(), "id" | "albumId" | "artistId"))
                    .map(|(_, value)| value.into_owned())
                    .collect()
            })
            .collect()
    }

    /// The song ids alice's getStarred2 lists, Navidrome's and the waiting ones.
    async fn starred_ids(&self) -> Vec<String> {
        let reply = get(
            &self.app,
            &format!(
                "/rest/getStarred2.view?{}&f=json",
                sign_in("alice", OTHER, "lists")
            ),
        )
        .await;
        reply.envelope()["starred2"]["song"]
            .as_array()
            .expect("a song list")
            .iter()
            .map(|song| song["id"].as_str().expect("an id").to_string())
            .collect()
    }

    /// Waits until the song's request is on the queue.
    async fn queued(&self, tune: &Tune) {
        until(|| {
            self.state
                .track_acquisition_queue
                .is_in_flight(&tune.provider, &tune.external_id)
        })
        .await;
    }

    /// The next request on the queue, taken as a worker takes it.
    async fn next_request(&self) -> Arc<AcquisitionRequest> {
        tokio::time::timeout(
            TEST_WAIT,
            self.state
                .track_acquisition_queue
                .dequeue(&CancellationToken::new()),
        )
        .await
        .expect("a request was queued in time")
        .expect("the queue is open")
    }

    /// Ends `request` as a download whose file is held for `user` until MusicBrainz answers.
    fn hold_request(&self, request: &Arc<AcquisitionRequest>, user: &str) {
        let file = self
            .directory
            .path()
            .join(format!("{}.flac", request.external_id));
        std::fs::write(&file, b"held audio").expect("written");
        self.state.track_acquisition_queue.release(request);
        assert!(
            request
                .completion
                .try_set_error(anyhow::Error::new(AcquisitionHeld {
                    waiting_for: WaitingFor::MusicBrainz,
                    line: "Waiting for MusicBrainz".into(),
                    files: vec![file.to_string_lossy().into_owned()],
                    lidarr: Vec::new(),
                    users: vec![user.into()],
                    origins: Vec::new(),
                    hold_refusals: 0,
                    mornye_refused: false,
                })),
            "the request was still open"
        );
    }

    /// A heart's hold record of the song, waiting for MusicBrainz.
    fn file_record(&self, tune: &Tune, holders: &[&str], requested_by: Option<&str>) {
        let _ = self.state.soulseek_holds.hold(HeldAcquisition {
            provider: tune.provider.clone(),
            external_id: tune.external_id.clone(),
            requested_by: requested_by.map(str::to_string),
            origin: Some(AcquisitionOrigin::Heart),
            waiting_for: Some(WaitingFor::MusicBrainz),
            holders: holders
                .iter()
                .map(|user| Holder {
                    user: (*user).into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        });
    }

    /// `user`'s held track of `album`, as an album heart files it: the song `track`, not yet proven.
    fn file_album_track(&self, track: &Tune, album: &(String, String), user: &str) {
        let _ = self.state.soulseek_holds.hold(HeldAcquisition {
            provider: track.provider.clone(),
            external_id: track.external_id.clone(),
            requested_by: Some(user.into()),
            origin: Some(AcquisitionOrigin::AlbumHeart),
            waiting_for: Some(WaitingFor::NotYetProven),
            holders: vec![Holder {
                user: user.into(),
                ..Default::default()
            }],
            album_track: Some(HeldAlbumTrack {
                album_key: key_of(&album.1, &album.0),
                ..Default::default()
            }),
            ..Default::default()
        });
    }

    /// `user`'s waiting favorite of the song, filed as a heart from another app files it.
    fn hold_favorite(&self, tune: &Tune, user: &str) {
        let pairs: Vec<(String, String)> = [
            ("u", user),
            ("t", "good"),
            ("s", "favorite"),
            ("v", "1.16.1"),
            ("c", OTHER),
        ]
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
        let credential =
            SubsonicCredential::from(pairs.iter().map(|(key, value)| (key, value))).expect("a sign-in");
        self.state.star_on_arrival.hold_starred_song(
            &tune.provider,
            &tune.external_id,
            &tune.id,
            &credential,
            Some(user),
        );
    }

    /// A Lidarr follow on the song.
    fn follow(&self, tune: &Tune) {
        self.lidarr
            .on
            .lock()
            .push(format!("{}:{}", tune.provider, tune.external_id));
    }

    fn records(&self, tune: &Tune) -> Vec<Record> {
        self.state
            .soulseek_holds
            .records_for(&track_base_key(&tune.provider, &tune.external_id))
            .iter()
            .map(|record| {
                (
                    record.holders.iter().map(|holder| holder.user.clone()).collect(),
                    record.requested_by.clone(),
                )
            })
            .collect()
    }

    /// Whether a hold record of the song lists `user`.
    fn holds_for(&self, tune: &Tune, user: &str) -> bool {
        self.records(tune)
            .iter()
            .any(|(holders, _)| holders.iter().any(|holder| holder == user))
    }

    fn rows(&self, user: &str) -> Vec<String> {
        let mut rows: Vec<String> = self
            .state
            .acquisition_tracker
            .for_user(user)
            .into_iter()
            .map(|row| row.id)
            .collect();
        rows.sort();
        rows
    }

    fn run(&self, tune: &Tune, user: &str) -> HeartRun {
        self.book()
            .register_run(&tune.provider, &tune.external_id, &[user])
    }

    fn marked(&self, tune: &Tune, user: &str) -> Option<u64> {
        self.book().marked(&tune.provider, &tune.external_id, user)
    }

    fn hidden(&self, tune: &Tune, user: &str) -> bool {
        self.state
            .acquisition_tracker
            .hidden(&tune.provider, &tune.external_id, user)
    }

    fn cleaned(&self) -> u64 {
        *self.book().seams.cleaned.borrow()
    }

    async fn quiet(&self, tune: &Tune, user: &str) {
        self.book().quiet(&tune.provider, &tune.external_id, user).await;
    }

    /// Waits until `user`'s runs of `tune` end and no held pass of it is claimed or owed, ending as
    /// held each pass that turns up on the queue meanwhile: a star that joins a held record wakes a
    /// pass, and that pass holds a run of its own until it ends. Both are read at one moment under
    /// the book's lock.
    async fn quiet_through_passes(&self, tune: &Tune, user: &str) {
        let open = CancellationToken::new();
        let coordinator = &self.state.heart_acquisition_coordinator;
        let ended = || !coordinator.run_or_pass_due(&tune.provider, &tune.external_id, user);
        let drained = async {
            loop {
                tokio::select! {
                    () = until(&ended) => break,
                    pass = self.state.track_acquisition_queue.dequeue(&open) => {
                        let pass = pass.expect("the queue is open");
                        let asker = pass
                            .requested_by()
                            .first()
                            .cloned()
                            .unwrap_or_else(|| user.to_string());
                        self.hold_request(&pass, &asker);
                    }
                }
            }
            self.book().settle().await;
        };
        tokio::time::timeout(TEST_WAIT, drained)
            .await
            .expect("the passes ended in time");
    }

    async fn seen(&self, answer: &Reply, tunes: &[&Tune]) -> Seen {
        let calls = self.calls().await;
        let records = tunes.iter().map(|tune| self.records(tune)).collect();
        let unhearted = self.lidarr.unhearted.lock().clone();
        Seen {
            answer: answer.text(),
            calls,
            records,
            favorites: self.state.star_on_arrival.held(),
            rows: [self.rows("alice"), self.rows("bob")],
            unhearted,
        }
    }
}

/// A call over `uri` with no body, as a handler reads one.
fn call_on(state: &AppState, uri: &str) -> SubsonicCall {
    let (parts, ()) = Request::builder()
        .uri(uri)
        .body(())
        .expect("a request")
        .into_parts();
    SubsonicCall::from_parts(state, &parts, Bytes::new())
}

/// Arms `seam` with a fresh pause.
fn arm(seam: &parking_lot::Mutex<Option<Arc<Pause>>>) -> Arc<Pause> {
    let pause = Arc::new(Pause::default());
    *seam.lock() = Some(pause.clone());
    pause
}

/// Waits until a request meets `pause`, then disarms `seam` so no later request stops there.
async fn reached(seam: &parking_lot::Mutex<Option<Arc<Pause>>>, pause: &Pause) {
    tokio::time::timeout(TEST_WAIT, pause.reached.notified())
        .await
        .expect("the request reached its pause in time");
    *seam.lock() = None;
}

async fn answer(handle: JoinHandle<Reply>) -> Reply {
    tokio::time::timeout(TEST_WAIT, handle)
        .await
        .expect("answered in time")
        .expect("the request's task ran")
}

/// A sign-in check's answer as a client receives it: status, media type and body; None for none.
async fn answer_bytes(answer: Result<Option<Response>, AppError>) -> Option<(u16, Option<String>, Bytes)> {
    let response = match answer {
        Ok(None) => return None,
        Ok(Some(response)) => response,
        Err(error) => error.into_response(),
    };
    let (parts, body) = response.into_parts();
    let media = parts
        .headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("the body reads");
    Some((parts.status.as_u16(), media, body))
}

/// One request asks Navidrome about its sign-in once however many blocks read the verdict, and
/// each reader gets the answer the plain check gives for that verdict, in JSON and in XML: a
/// sign-in Navidrome takes, one it refuses, a Navidrome that answers with something else, and an
/// address Octo cannot use. Only the outage and the unusable address are never kept by the check
/// itself, so only there would a second reader ask again.
#[tokio::test]
async fn one_request_asks_about_its_sign_in_once_and_answers_as_the_plain_check() {
    let taken = Rig::new().await;
    let away = Rig::new().await;
    away.stand.unreachable.store(true, Ordering::SeqCst);
    let unusable = state_with(settings("ftp://127.0.0.1:1"), |_| {});
    let cases = [
        (&taken.state, Some(&taken), "good", "taken", true, true),
        (&taken.state, Some(&taken), "bad", "refused", false, true),
        (&away.state, Some(&away), "good", "away", false, false),
        (&unusable, None, "good", "unusable", false, false),
    ];
    for format in ["json", "xml"] {
        for (state, rig, token, salt, accepted, kept) in cases {
            let salt = format!("{salt}-{format}");
            let call = call_on(
                state,
                &format!(
                    "/rest/unstar.view?u=alice&t={token}&s={salt}&v=1.16.1&c={OTHER}&f={format}&id=nd-1"
                ),
            );
            let format = call.format();
            let sign_in = SignIn::new();
            let mut answers = Vec::new();
            for _ in 0..3 {
                answers.push(answer_bytes(sign_in.refusal(state, &call, &format).await).await);
            }
            assert_eq!(sign_in.checks(), 1, "{salt}");
            assert!(answers.iter().all(|each| *each == answers[0]), "{salt}");
            assert_eq!(answers[0].is_none(), accepted, "{salt}");
            if let Some(rig) = rig {
                assert_eq!(rig.pings(&salt).await, 1, "{salt}");
            }
            let plain = answer_bytes(refuse_unless_signed_in(state, &call, &format).await).await;
            assert_eq!(plain, answers[0], "{salt}");
            if let Some(rig) = rig {
                assert_eq!(rig.pings(&salt).await, if kept { 1 } else { 2 }, "{salt}");
            }
        }
    }
}

/// An Octo app takes back a heart whose download runs: Octo answers ok without relaying the outside
/// id, asks Navidrome once about the new sign-in, the row leaves the person's list, and the hold
/// the download files after that goes once its chain ends. Today's unstar leaves that hold.
#[tokio::test]
async fn an_octo_app_unstar_takes_back_a_running_heart_and_its_hold_goes_when_the_chain_ends() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    let star = rig.star(&sign_in("alice", OCTO, "star"), &tune.param()).await;
    assert_eq!(star.envelope()["status"], "ok", "{}", star.text());
    let request = rig.next_request().await;
    assert_eq!(rig.rows("alice"), std::slice::from_ref(&tune.id));

    let reply = rig.unstar(&sign_in("alice", OCTO, "unstar"), &tune.param()).await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(
        rig.ids_sent_to("unstar").await.is_empty(),
        "the outside id is not relayed"
    );
    assert_eq!(rig.pings("unstar").await, 1);
    assert!(rig.rows("alice").is_empty(), "her row is gone");
    rig.hold_request(&request, "alice");
    rig.book().wait_cleaned(1).await;
    assert!(rig.records(&tune).is_empty(), "the cleanup removed her hold");

    let today = Rig::today().await;
    let tune = today.tune("Teardrop");
    today.star(&sign_in("alice", OCTO, "star"), &tune.param()).await;
    let request = today.next_request().await;
    today
        .unstar(&sign_in("alice", OCTO, "unstar"), &tune.param())
        .await;
    today.hold_request(&request, "alice");
    today.quiet(&tune, "alice").await;
    assert!(today.holds_for(&tune, "alice"), "the chain files her hold");
}

/// A heart from another app waits as a favorite; taking it back takes it off the starred lists at
/// once.
#[tokio::test]
async fn an_unstar_drops_a_waiting_favorite_from_the_starred_lists_at_once() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    rig.star(&sign_in("alice", OTHER, "star"), &tune.param()).await;
    assert_eq!(rig.starred_ids().await, ["nd-7", tune.id.as_str()]);

    let reply = rig
        .unstar(&sign_in("alice", OTHER, "unstar"), &tune.param())
        .await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert_eq!(rig.starred_ids().await, ["nd-7"]);
}

/// alice's heart from another app, waiting, and an unstar sent with `unstar` and `headers`, with the
/// stand-in unreachable for the unstar when `away` is set.
async fn refused_unstar(rig: &Rig, unstar: &str, headers: &[(&str, &str)], away: bool) -> (Seen, Tune) {
    let tune = rig.tune("Teardrop");
    rig.star(&sign_in("alice", OTHER, "star"), &tune.param()).await;
    rig.queued(&tune).await;
    rig.stand.unreachable.store(away, Ordering::SeqCst);
    let reply = send(
        &rig.app,
        Method::GET,
        &rig.unstar_uri(unstar, &tune.param()),
        headers,
        Body::empty(),
    )
    .await;
    rig.stand.unreachable.store(false, Ordering::SeqCst);
    let seen = rig.seen(&reply, &[&tune]).await;
    (seen, tune)
}

/// An unstar of a waiting heart whose sign-in Navidrome refuses, or cannot be asked about, answers
/// and calls Navidrome exactly as today, and takes nothing back.
#[tokio::test]
async fn a_refused_unstar_with_a_waiting_favorite_answers_and_calls_as_today() {
    let header = format!("Bearer {}", forged_jwt("alice"));
    let cases = [
        (
            format!("u=alice&t=bad&s=wrong&v=1.16.1&c={OTHER}"),
            Vec::new(),
            false,
        ),
        (
            format!("u=alice&apiKey=bob-key&v=1.16.1&c={OTHER}"),
            Vec::new(),
            false,
        ),
        (
            format!("u=alice&jwt=jwt-for-bob&v=1.16.1&c={OTHER}"),
            Vec::new(),
            false,
        ),
        (
            format!("u=alice&v=1.16.1&c={OTHER}"),
            vec![("x-nd-authorization", header.as_str())],
            false,
        ),
        (sign_in("alice", OTHER, "away"), Vec::new(), true),
    ];
    for (unstar, headers, away) in cases {
        let subject = Rig::new().await;
        let (seen, tune) = refused_unstar(&subject, &unstar, &headers, away).await;
        let (today, _) = refused_unstar(&Rig::today().await, &unstar, &headers, away).await;
        assert_eq!(seen, today, "{unstar}");
        assert_eq!(subject.marked(&tune, "alice"), None, "{unstar}");
        assert!(!subject.hidden(&tune, "alice"), "{unstar}");
        assert_eq!(subject.state.star_on_arrival.held(), 1, "{unstar}");
    }
}

/// A token sign-in sent with no version is taken, as today: Octo's own ping names one.
#[tokio::test]
async fn a_good_token_without_a_version_is_accepted_as_today() {
    let unstar = format!("u=alice&t=good&s=unversioned&c={OTHER}");
    let subject = Rig::new().await;
    let (seen, tune) = refused_unstar(&subject, &unstar, &[], false).await;
    let (today, _) = refused_unstar(&Rig::today().await, &unstar, &[], false).await;
    assert!(seen.answer.contains(r#""status":"ok""#), "{}", seen.answer);
    assert_eq!(seen.answer, today.answer);
    assert_eq!((seen.favorites, today.favorites), (0, 0));
    subject.book().wait_cleaned(1).await;
    assert!(
        !subject
            .state
            .track_acquisition_queue
            .is_in_flight(&tune.provider, &tune.external_id),
        "the take-back acted"
    );
}

/// An Octo app's heart whose download runs (with no waiting favorite), and an unstar `unstar` of it.
async fn chain_only_unstar(rig: &Rig, unstar: &str) -> (Seen, Tune) {
    rig.without_download_favorites();
    let tune = rig.tune("Teardrop");
    rig.star(&sign_in("alice", OCTO, "star"), &tune.param()).await;
    rig.queued(&tune).await;
    let reply = rig.unstar(unstar, &tune.param()).await;
    let seen = rig.seen(&reply, &[&tune]).await;
    (seen, tune)
}

/// A forged unstar of a heart whose download runs costs one sign-in check and decides nothing: the
/// answer is today's, the row stays.
#[tokio::test]
async fn a_forged_unstar_of_a_running_heart_adds_one_ping_and_decides_nothing() {
    let forged = format!("u=alice&t=bad&s=forged&v=1.16.1&c={OCTO}");
    let subject = Rig::new().await;
    let (seen, tune) = chain_only_unstar(&subject, &forged).await;
    let twin = Rig::today().await;
    let (today, _) = chain_only_unstar(&twin, &forged).await;
    assert_eq!(seen.answer, today.answer);
    assert_eq!(seen.records, today.records);
    assert_eq!(seen.rows, today.rows);
    assert_eq!(twin.pings("forged").await, 0);
    assert_eq!(subject.pings("forged").await, 1);
    assert_eq!(subject.marked(&tune, "alice"), None);
    assert!(!subject.hidden(&tune, "alice"));
    assert_eq!(subject.rows("alice"), std::slice::from_ref(&tune.id));
}

/// The unstars with nothing of the caller's to take back: a song nobody runs; a song only bob runs;
/// alice's request bob joined; and alice's API key in a stated form body on a song only bob runs.
async fn nothing_to_take_back(rig: &Rig, case: usize) -> Seen {
    rig.without_download_favorites();
    let tune = rig.tune("Teardrop");
    let fresh = sign_in("alice", OCTO, "fresh");
    let reply = match case {
        0 => rig.unstar(&sign_in("alice", OTHER, "fresh"), &tune.param()).await,
        1 => {
            rig.star(&sign_in("bob", OCTO, "bob"), &tune.param()).await;
            rig.queued(&tune).await;
            rig.unstar(&fresh, &tune.param()).await
        }
        2 => {
            rig.star(&sign_in("alice", OCTO, "star"), &tune.param()).await;
            let request = rig.next_request().await;
            rig.star(&sign_in("bob", OCTO, "bob"), &tune.param()).await;
            until(|| {
                request.requested_by().iter().any(|user| user == "bob")
                    || request.gates().iter().any(|gate| gate.user == "bob")
            })
            .await;
            rig.unstar(&fresh, &tune.param()).await
        }
        _ => {
            rig.star(&sign_in("bob", OCTO, "bob"), &tune.param()).await;
            rig.queued(&tune).await;
            rig.post_form(
                "unstar",
                &format!("apiKey=alice-key&v=1.16.1&c={OCTO}&f=json&{}", tune.param()),
                true,
                &[],
            )
            .await
        }
    };
    rig.seen(&reply, &[&tune]).await
}

/// An unstar with nothing of the caller's to take back asks Navidrome nothing today would not.
#[tokio::test]
async fn an_unstar_with_nothing_to_take_back_adds_no_navidrome_calls() {
    for case in 0..4 {
        let seen = nothing_to_take_back(&Rig::new().await, case).await;
        let today = nothing_to_take_back(&Rig::today().await, case).await;
        assert_eq!(seen, today, "case {case}");
    }
}

/// An API key, in the query or in a form body of stated length, takes back its owner's heart; the
/// owner is the one the serve context's tokenInfo named, and nothing asks again.
#[tokio::test]
async fn an_api_key_in_the_query_or_a_stated_form_body_takes_back_its_owners_heart() {
    for in_body in [false, true] {
        let rig = Rig::new().await;
        let tune = rig.tune("Teardrop");
        rig.star(&sign_in("bob", OCTO, "star"), &tune.param()).await;
        rig.queued(&tune).await;
        let form = format!("apiKey=bob-key&v=1.16.1&c={OCTO}&f=json&{}", tune.param());

        let reply = if in_body {
            rig.post_form("unstar", &form, true, &[]).await
        } else {
            get(&rig.app, &format!("/rest/unstar.view?{form}")).await
        };

        assert_eq!(reply.envelope()["status"], "ok", "{in_body}: {}", reply.text());
        assert!(rig.marked(&tune, "bob").is_some(), "{in_body}");
        assert!(rig.hidden(&tune, "bob"), "{in_body}");
        assert_eq!(rig.token_infos().await, 1, "{in_body}");
    }
}

/// bob's held record, and an unstar with his key in a body the serve context cannot read.
async fn unread_key_unstar(rig: &Rig) -> (Seen, Tune) {
    let tune = rig.tune("Teardrop");
    rig.file_record(&tune, &["bob"], Some("bob"));
    let reply = rig
        .post_form(
            "unstar",
            &format!("apiKey=bob-key&v=1.16.1&c={OTHER}&f=json&{}", tune.param()),
            false,
            &[],
        )
        .await;
    let seen = rig.seen(&reply, &[&tune]).await;
    (seen, tune)
}

/// An API key in a body the serve context cannot read is named by the unstar's own lookup, as
/// today, and its owner's held record goes, as today.
#[tokio::test]
async fn an_api_key_in_an_unread_body_leaves_its_owners_hold_as_today() {
    let subject = Rig::new().await;
    let (seen, tune) = unread_key_unstar(&subject).await;
    let (today, _) = unread_key_unstar(&Rig::today().await).await;
    assert_eq!(seen, today);
    assert!(subject.records(&tune).is_empty(), "his record goes");
    assert_eq!(subject.token_infos().await, 1);
}

/// Held records and nothing running: alice's own; one she shares with bob; her own with her
/// waiting favorite filed beside it.
async fn held_record_only(rig: &Rig, case: usize) -> Seen {
    let tune = rig.tune("Teardrop");
    match case {
        0 => rig.file_record(&tune, &["alice"], Some("alice")),
        1 => rig.file_record(&tune, &["alice", "bob"], Some("alice")),
        _ => {
            rig.file_record(&tune, &["alice"], Some("alice"));
            rig.hold_favorite(&tune, "alice");
        }
    }
    let reply = rig
        .unstar(&sign_in("alice", OTHER, "unstar"), &tune.param())
        .await;
    rig.seen(&reply, &[&tune]).await
}

/// A held record with no run of the caller's is answered as today: the same answer, the same ids
/// relayed, the same holds, favorites and rows.
#[tokio::test]
async fn a_held_record_with_no_run_is_answered_as_today() {
    for case in 0..3 {
        let seen = held_record_only(&Rig::new().await, case).await;
        let today = held_record_only(&Rig::today().await, case).await;
        assert_eq!(seen, today, "case {case}");
    }
    let seen = held_record_only(&Rig::new().await, 0).await;
    assert_eq!(seen.records, [Vec::<Record>::new()], "her own record goes");
}

/// An unstar of `tune` by alice from `client` and a star of it that arrives while the unstar waits
/// before its take-back; the star's chain has ended before the take-back runs. Without the
/// take-back the star runs first.
async fn re_heart_before_the_take_back(rig: &Rig, tune: &Tune, client: &str, paused: bool) -> Reply {
    let unstar = rig.unstar_uri(&sign_in("alice", client, "unstar"), &tune.param());
    let star = rig.star_uri(&sign_in("alice", client, "re-heart"), &tune.param());
    if !paused {
        let reply = get(&rig.app, &star).await;
        assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
        rig.quiet_through_passes(tune, "alice").await;
        return get(&rig.app, &unstar).await;
    }
    let seam = &rig.book().seams.before_take_back;
    let pause = arm(seam);
    let unstarring = rig.spawn_get(unstar);
    reached(seam, &pause).await;
    let reply = get(&rig.app, &star).await;
    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    rig.quiet_through_passes(tune, "alice").await;
    pause.go.notify_one();
    answer(unstarring).await
}

/// A heart that comes back while its unstar waits keeps what it is waiting on: the favorite, the
/// held record and the Lidarr follow stay, and the outside id is not relayed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_re_heart_before_the_take_back_keeps_the_favorite_hold_and_follow() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    rig.hold_favorite(&tune, "alice");
    rig.file_record(&tune, &["alice"], Some("alice"));
    rig.follow(&tune);

    let reply = re_heart_before_the_take_back(&rig, &tune, OTHER, true).await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(rig.holds_for(&tune, "alice"), "her record stays");
    assert!(
        rig.state
            .star_on_arrival
            .holds_song(&tune.provider, &tune.external_id),
        "her favorite stays"
    );
    assert!(rig.lidarr.unhearted.lock().is_empty(), "her follow stays");
    assert!(
        rig.ids_sent_to("unstar").await.is_empty(),
        "the outside id is not relayed"
    );
}

/// From an Octo app with download favorites off there is no waiting favorite, so only the re-heart
/// keeps the outside id from being relayed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_re_heart_from_the_octo_app_before_the_take_back_is_not_relayed() {
    let rig = Rig::new().await;
    rig.without_download_favorites();
    let tune = rig.tune("Teardrop");
    rig.file_record(&tune, &["alice"], Some("alice"));

    let reply = re_heart_before_the_take_back(&rig, &tune, OCTO, true).await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(
        rig.ids_sent_to("unstar").await.is_empty(),
        "the outside id is not relayed"
    );
    assert!(rig.holds_for(&tune, "alice"));
}

/// A shared held record re-hearted by alice while her unstar waits preserves her favorite,
/// her Lidarr follow, and her place on the shared hold alongside bob's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shared_hold_re_hearted_before_the_take_back_preserves_her_favorite_hold_and_follow() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    rig.hold_favorite(&tune, "alice");
    rig.file_record(&tune, &["alice", "bob"], Some("alice"));
    rig.follow(&tune);

    let reply = re_heart_before_the_take_back(&rig, &tune, OTHER, true).await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(rig.holds_for(&tune, "alice"), "her shared hold stays");
    assert!(rig.holds_for(&tune, "bob"), "bob's shared hold stays");
    assert!(
        rig.state
            .star_on_arrival
            .holds_song(&tune.provider, &tune.external_id),
        "her waiting favorite stays"
    );
    assert!(rig.lidarr.unhearted.lock().is_empty(), "her follow stays");
    assert!(
        rig.ids_sent_to("unstar").await.is_empty(),
        "the outside id is not relayed"
    );
}

/// A heart that comes back after the unstar while the take-back acts ends the take-back's wait: the
/// old record goes as today, and the new chain's hold and favorite stay after the old run ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_re_heart_waiting_for_its_section_keeps_its_new_hold_after_the_old_chain_ends() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    let old_run = rig.run(&tune, "alice");
    rig.file_record(&tune, &["alice"], Some("alice"));
    let seams = &rig.book().seams;
    let unstarring = arm(&seams.before_take_back);
    let starring = arm(&seams.before_star_section);
    let unstar = rig.spawn_get(rig.unstar_uri(&sign_in("alice", OTHER, "unstar"), &tune.param()));
    reached(&seams.before_take_back, &unstarring).await;
    let star = rig.spawn_get(rig.star_uri(&sign_in("alice", OTHER, "re-heart"), &tune.param()));
    reached(&seams.before_star_section, &starring).await;

    unstarring.go.notify_one();
    let reply = answer(unstar).await;
    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(rig.records(&tune).is_empty(), "the old record goes, as today");
    assert!(rig.marked(&tune, "alice").is_some());

    starring.go.notify_one();
    let star = answer(star).await;
    assert_eq!(star.envelope()["status"], "ok", "{}", star.text());
    assert_eq!(rig.marked(&tune, "alice"), None, "the section ended the wait");
    let request = rig.next_request().await;
    rig.hold_request(&request, "alice");
    drop(old_run);
    rig.quiet(&tune, "alice").await;

    assert!(rig.holds_for(&tune, "alice"), "the new chain's hold stays");
    assert!(
        rig.state
            .star_on_arrival
            .holds_song(&tune.provider, &tune.external_id),
        "the new favorite stays"
    );
    assert_eq!(rig.cleaned(), 0);
}

/// A star that arrived before an unstar that took the heart back reaches its section too late: it
/// queues nothing, files no favorite and no row, and its library ids still reach Navidrome.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_star_older_than_the_take_back_queues_nothing_but_relays_its_library_ids() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    let run = rig.run(&tune, "alice");
    let seam = &rig.book().seams.before_star_section;
    let starring = arm(seam);
    let star = rig.spawn_get(rig.star_uri(
        &sign_in("alice", OTHER, "star"),
        &format!("id=nd-1&{}", tune.param()),
    ));
    reached(seam, &starring).await;

    let reply = rig
        .unstar(&sign_in("alice", OTHER, "unstar"), &tune.param())
        .await;
    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(rig.marked(&tune, "alice").is_some());
    starring.go.notify_one();
    let star = answer(star).await;

    assert_eq!(star.envelope()["status"], "ok", "{}", star.text());
    assert!(rig.state.track_acquisition_queue.is_idle());
    assert_eq!(rig.state.star_on_arrival.held(), 0, "no waiting favorite");
    assert!(rig.rows("alice").is_empty(), "no row");
    assert_eq!(rig.ids_sent_to("star").await, [vec!["nd-1".to_string()]]);
    drop(run);
    rig.book().wait_cleaned(1).await;
}

/// What a star adds goes with its run, inside its section: an unstar that takes the heart back
/// while the star is still on its way leaves no favorite and no row of it behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_star_adds_inside_its_section_goes_with_the_take_back() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    let seam = &rig.book().seams.after_star_section;
    let paused = arm(seam);
    let star = rig.spawn_get(rig.star_uri(&sign_in("alice", OTHER, "star"), &tune.param()));
    reached(seam, &paused).await;

    let reply = rig
        .unstar(&sign_in("alice", OTHER, "unstar"), &tune.param())
        .await;
    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(
        rig.marked(&tune, "alice").is_some(),
        "it acted on the section's run"
    );
    let extra = rig.run(&tune, "alice");
    paused.go.notify_one();
    let star = answer(star).await;
    assert_eq!(star.envelope()["status"], "ok", "{}", star.text());

    assert_eq!(rig.state.star_on_arrival.held(), 0, "no waiting favorite");
    assert!(rig.rows("alice").is_empty(), "no row owner");
    drop(extra);
    rig.book().wait_cleaned(1).await;
}

/// A family member's unstar of their running heart is taken back without a sign-in check (the
/// family gate signed it); a listener's saved link goes as today.
#[tokio::test]
async fn a_family_members_unstar_takes_back_their_running_heart_without_a_ping() {
    let rig = Rig::family().await;
    let tune = rig.tune("Teardrop");
    let alex = || FamilyCaller::member("alex", Preset::Member, Abilities::preset(Preset::Member));
    let star = rig
        .as_member(
            false,
            &format!("{}&f=json&{}", sign_in("alex", OTHER, "star"), tune.param()),
            alex(),
        )
        .await;
    assert_eq!(star.envelope()["status"], "ok", "{}", star.text());
    rig.queued(&tune).await;

    let reply = rig
        .as_member(
            true,
            &format!("{}&f=json&{}", sign_in("alex", OTHER, "unstar"), tune.param()),
            alex(),
        )
        .await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert_eq!(rig.pings("unstar").await, 0);
    assert!(rig.marked(&tune, "alex").is_some());
    assert!(rig.hidden(&tune, "alex"));

    let angel = rig.tune("Angel");
    let sam = || FamilyCaller::member("sam", Preset::Listener, Abilities::preset(Preset::Listener));
    rig.as_member(
        false,
        &format!("{}&f=json&{}", sign_in("sam", OTHER, "save"), angel.param()),
        sam(),
    )
    .await;
    assert_eq!(rig.state.family_saved.list("sam").len(), 1);
    let reply = rig
        .as_member(
            true,
            &format!("{}&f=json&{}", sign_in("sam", OTHER, "unsave"), angel.param()),
            sam(),
        )
        .await;
    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(rig.state.family_saved.list("sam").is_empty());
}

/// A heart of a song whose library copy is already the person's favorite ends an open take-back as
/// a section would: the mark is gone, the row shows again, and nothing is cleaned when the run ends.
#[tokio::test]
async fn an_owned_copy_re_heart_ends_an_open_take_back_and_nothing_is_cleaned() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    let run = rig.run(&tune, "alice");
    rig.unstar(&sign_in("alice", OTHER, "unstar"), &tune.param())
        .await;
    assert!(rig.marked(&tune, "alice").is_some());
    rig.state
        .star_on_arrival
        .remember_landed(&tune.id, "nd-copy", "alice");

    let star = rig
        .star(&sign_in("alice", OTHER, "re-heart"), &tune.param())
        .await;

    assert_eq!(star.envelope()["status"], "ok", "{}", star.text());
    assert_eq!(rig.ids_sent_to("star").await, [vec!["nd-copy".to_string()]]);
    assert_eq!(rig.marked(&tune, "alice"), None);
    assert!(!rig.hidden(&tune, "alice"));
    drop(run);
    rig.book().settle().await;
    assert_eq!(rig.cleaned(), 0);
}

/// What alice has of a song before an unstar a star lands in the middle of.
#[derive(Clone, Copy, Debug)]
struct Before {
    favorite: bool,
    record: bool,
    follow: bool,
    run: bool,
}

/// A star of the song that arrives after the unstar and lands once its take-back has run keeps
/// its favorite and the follow, whatever the unstar found: today's later blocks leave a re-heart
/// alone. Every case reaches the pause after the take-back, so nothing returns early.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_star_after_the_unstar_keeps_its_favorite_and_follow() {
    for before in [
        Before {
            favorite: true,
            record: true,
            follow: true,
            run: false,
        },
        Before {
            favorite: true,
            record: false,
            follow: false,
            run: false,
        },
        Before {
            favorite: false,
            record: false,
            follow: true,
            run: false,
        },
        Before {
            favorite: true,
            record: false,
            follow: true,
            run: true,
        },
    ] {
        let rig = Rig::new().await;
        let tune = rig.tune("Teardrop");
        if before.favorite {
            rig.hold_favorite(&tune, "alice");
        }
        if before.record {
            rig.file_record(&tune, &["alice"], Some("alice"));
        }
        if before.follow {
            rig.follow(&tune);
        }
        let run = before.run.then(|| rig.run(&tune, "alice"));
        let seam = &rig.book().seams.after_take_back;
        let paused = arm(seam);
        let unstar = rig.spawn_get(rig.unstar_uri(&sign_in("alice", OTHER, "unstar"), &tune.param()));
        reached(seam, &paused).await;

        let star = rig
            .star(&sign_in("alice", OTHER, "re-heart"), &tune.param())
            .await;
        assert_eq!(star.envelope()["status"], "ok", "{before:?}: {}", star.text());
        paused.go.notify_one();
        let reply = answer(unstar).await;

        assert_eq!(reply.envelope()["status"], "ok", "{before:?}: {}", reply.text());
        assert!(rig.starred_ids().await.contains(&tune.id), "{before:?}");
        assert!(rig.lidarr.unhearted.lock().is_empty(), "{before:?}");
        assert_eq!(rig.marked(&tune, "alice"), None, "{before:?}");
        drop(run);
    }
}

/// A star that arrived before the unstar and lands after its take-back is older than the unstar:
/// the unstar's later blocks remove its favorite and its follow, as today, and its download still
/// queues.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_star_older_than_the_unstar_loses_its_favorite_and_follow_as_today() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    rig.hold_favorite(&tune, "alice");
    rig.file_record(&tune, &["alice"], Some("alice"));
    rig.follow(&tune);
    let seams = &rig.book().seams;
    let starring = arm(&seams.before_star_section);
    let unstarring = arm(&seams.after_take_back);
    let star = rig.spawn_get(rig.star_uri(&sign_in("alice", OTHER, "star"), &tune.param()));
    reached(&seams.before_star_section, &starring).await;
    let unstar = rig.spawn_get(rig.unstar_uri(&sign_in("alice", OTHER, "unstar"), &tune.param()));
    reached(&seams.after_take_back, &unstarring).await;

    starring.go.notify_one();
    let star = answer(star).await;
    assert_eq!(star.envelope()["status"], "ok", "{}", star.text());
    unstarring.go.notify_one();
    let reply = answer(unstar).await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(
        !rig.state
            .star_on_arrival
            .holds_song(&tune.provider, &tune.external_id),
        "its favorite is gone"
    );
    assert_eq!(rig.lidarr.unhearted.lock().len(), 1);
    let request = rig.next_request().await;
    assert_eq!(request.external_id, tune.external_id);
}

/// An API key Navidrome names nobody for, unstarring a song whose hold that key's own heart filed
/// (a blank holder, nobody requested): today's removal runs with the blank name and ends the hold.
async fn nameless_key_unstar(rig: &Rig) -> (Seen, Tune) {
    let tune = rig.tune("Teardrop");
    rig.file_record(&tune, &[""], None);
    assert_eq!(rig.records(&tune).len(), 1);
    let reply = get(
        &rig.app,
        &format!(
            "/rest/unstar.view?apiKey=nameless-key&v=1.16.1&c={OTHER}&f=json&{}",
            tune.param()
        ),
    )
    .await;
    let seen = rig.seen(&reply, &[&tune]).await;
    (seen, tune)
}

/// A blank name still runs today's removal where today does.
#[tokio::test]
async fn an_api_key_navidrome_names_nobody_for_leaves_a_blank_holder_as_today() {
    let subject = Rig::new().await;
    let (seen, tune) = nameless_key_unstar(&subject).await;
    let twin = Rig::today().await;
    let (today, twin_tune) = nameless_key_unstar(&twin).await;
    assert_eq!(seen, today);
    assert!(subject.records(&tune).is_empty());
    assert!(twin.records(&twin_tune).is_empty());
}

/// A star that arrived before an unstar that found nothing running reaches its section after the
/// take-back and runs as today: it queues its heart. With a favorite already waiting when the
/// unstar read it, the unstar's later block releases the star's new favorite too, as today; with
/// none waiting, the new favorite stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_star_that_arrived_before_an_unstar_that_found_no_run_runs_as_today() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    rig.hold_favorite(&tune, "alice");
    let seams = &rig.book().seams;
    let starring = arm(&seams.before_star_section);
    let unstarring = arm(&seams.after_take_back);
    let star = rig.spawn_get(rig.star_uri(&sign_in("alice", OTHER, "star"), &tune.param()));
    reached(&seams.before_star_section, &starring).await;
    let unstar = rig.spawn_get(rig.unstar_uri(&sign_in("alice", OTHER, "unstar"), &tune.param()));
    reached(&seams.after_take_back, &unstarring).await;
    starring.go.notify_one();
    answer(star).await;
    unstarring.go.notify_one();
    answer(unstar).await;
    assert!(
        !rig.state
            .star_on_arrival
            .holds_song(&tune.provider, &tune.external_id),
        "released after the section, as today"
    );
    assert_eq!(rig.next_request().await.external_id, tune.external_id);

    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    let seam = &rig.book().seams.before_star_section;
    let starring = arm(seam);
    let star = rig.spawn_get(rig.star_uri(&sign_in("alice", OTHER, "star"), &tune.param()));
    reached(seam, &starring).await;
    rig.unstar(&sign_in("alice", OTHER, "unstar"), &tune.param())
        .await;
    starring.go.notify_one();
    answer(star).await;
    assert!(
        rig.state
            .star_on_arrival
            .holds_song(&tune.provider, &tune.external_id),
        "kept, as today"
    );
    assert_eq!(rig.next_request().await.external_id, tune.external_id);
}

/// One unstar of two songs: alice's own held record of A, and B's record she shares with bob beside
/// her waiting favorite of B.
async fn two_songs(rig: &Rig) -> (Seen, Tune, Tune) {
    let a = rig.tune("Teardrop");
    let b = rig.tune("Angel");
    rig.file_record(&a, &["alice"], Some("alice"));
    rig.file_record(&b, &["alice", "bob"], Some("alice"));
    rig.hold_favorite(&b, "alice");
    let reply = rig
        .unstar(
            &sign_in("alice", OTHER, "unstar"),
            &format!("{}&{}", a.param(), b.param()),
        )
        .await;
    let seen = rig.seen(&reply, &[&a, &b]).await;
    (seen, a, b)
}

/// Each song of one unstar is handled by its own case: A's own record goes under the take-back,
/// B's shared record and favorite go through today's blocks.
#[tokio::test]
async fn two_songs_in_one_unstar_are_each_handled_by_their_own_case() {
    let subject = Rig::new().await;
    let (seen, a, b) = two_songs(&subject).await;
    let (today, _, _) = two_songs(&Rig::today().await).await;
    assert_eq!(seen, today);
    assert!(subject.records(&a).is_empty());
    let kept: Vec<Vec<String>> = subject
        .records(&b)
        .into_iter()
        .map(|(holders, _)| holders)
        .collect();
    assert_eq!(kept, [vec!["bob".to_string()]]);
    assert!(
        !subject
            .state
            .star_on_arrival
            .holds_song(&b.provider, &b.external_id)
    );
}

/// alice's heart from an Octo app runs; an unstar with a valid API key and a forged header JWT
/// naming alice: bob's key in a body the serve context cannot read, or a key Navidrome names
/// nobody for, sent in the query beside a held record of alice's.
async fn header_named_unstar(rig: &Rig, nameless: bool) -> (Seen, Tune) {
    rig.without_download_favorites();
    let tune = rig.tune("Teardrop");
    rig.star(&sign_in("alice", OCTO, "star"), &tune.param()).await;
    rig.queued(&tune).await;
    let header = format!("Bearer {}", forged_jwt("alice"));
    let headers = [("x-nd-authorization", header.as_str())];
    let reply = if nameless {
        rig.file_record(&tune, &["alice"], Some("alice"));
        send(
            &rig.app,
            Method::GET,
            &format!(
                "/rest/unstar.view?apiKey=nameless-key&v=1.16.1&c={OCTO}&f=json&{}",
                tune.param()
            ),
            &headers,
            Body::empty(),
        )
        .await
    } else {
        rig.post_form(
            "unstar",
            &format!("apiKey=bob-key&v=1.16.1&c={OCTO}&f=json&{}", tune.param()),
            false,
            &headers,
        )
        .await
    };
    let seen = rig.seen(&reply, &[&tune]).await;
    (seen, tune)
}

/// The take-back acts only as the name the checked sign-in carries: alice's own sign-in takes her
/// running heart back, and a header token naming her beside someone else's valid key never does.
#[tokio::test]
async fn a_header_token_never_names_whose_heart_is_taken_back() {
    let own = Rig::new().await;
    let tune = own.tune("Teardrop");
    own.star(&sign_in("alice", OCTO, "star"), &tune.param()).await;
    own.queued(&tune).await;
    own.unstar(&sign_in("alice", OCTO, "unstar"), &tune.param()).await;
    assert!(own.marked(&tune, "alice").is_some());
    assert!(own.hidden(&tune, "alice"));

    for nameless in [false, true] {
        let subject = Rig::new().await;
        let (seen, tune) = header_named_unstar(&subject, nameless).await;
        let (today, _) = header_named_unstar(&Rig::today().await, nameless).await;
        assert_eq!(seen, today, "{nameless}");
        assert_eq!(subject.marked(&tune, "alice"), None, "{nameless}");
        assert!(!subject.hidden(&tune, "alice"), "{nameless}");
    }
}

/// Teardrop, the album Mezzanine, and bob's held track of that album, Angel.
fn bob_with_an_album_hold(rig: &Rig) -> (Tune, (String, String), Tune) {
    let song = rig.tune("Teardrop");
    let album = rig.album("Mezzanine");
    let track = rig.tune("Angel");
    rig.file_album_track(&track, &album, "bob");
    (song, album, track)
}

/// An unstar of an album with a held track asks Navidrome who is asking as today, so an API key in
/// a body the serve context cannot read still takes back its owner's running song in the same
/// request.
#[tokio::test]
async fn an_unread_api_key_unstar_of_an_album_hold_takes_back_its_owners_running_song() {
    let rig = Rig::new().await;
    let (song, album, track) = bob_with_an_album_hold(&rig);
    rig.star(&sign_in("bob", OCTO, "star"), &song.param()).await;
    rig.queued(&song).await;

    let reply = rig
        .post_form(
            "unstar",
            &format!(
                "apiKey=bob-key&v=1.16.1&c={OCTO}&f=json&albumId={}&{}",
                album.0,
                song.param()
            ),
            false,
            &[],
        )
        .await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(rig.marked(&song, "bob").is_some());
    assert!(rig.hidden(&song, "bob"));
    assert!(
        rig.records(&track).is_empty(),
        "today's album block removed his track"
    );
}

/// The same unstar once the key's sign-in is known good and Navidrome's address then turns
/// unusable, so only the lookup of the key's owner fails.
async fn lookup_fails(rig: &Rig) -> Seen {
    let (song, album, track) = bob_with_an_album_hold(rig);
    rig.star(&sign_in("bob", OCTO, "star"), &song.param()).await;
    rig.queued(&song).await;
    let call = rig.call_of(&format!(
        "/rest/unstar.view?apiKey=bob-key&v=1.16.1&c={OCTO}&f=json"
    ));
    let credential = SubsonicCredential::from(&call.parameters);
    let verdict = rig
        .state
        .credential_check
        .check(credential.as_ref(), &call.proxy)
        .await
        .expect("a usable address");
    assert_eq!(verdict, CredentialVerdict::Accepted);
    // The relay reads the bound snapshot, so the address is changed there: a raw key alone
    // leaves Navidrome reachable and the lookup answering.
    let mut unusable = (*rig.state.settings.current()).clone();
    unusable.subsonic.url = Some("ftp://127.0.0.1:1".into());
    rig.state.settings.set(unusable);
    let reply = rig
        .post_form(
            "unstar",
            &format!(
                "apiKey=bob-key&v=1.16.1&c={OCTO}&f=json&albumId={}&{}",
                album.0,
                song.param()
            ),
            false,
            &[],
        )
        .await;
    assert_eq!(rig.token_infos().await, 0, "the key's owner was never looked up");
    rig.seen(&reply, &[&song, &track]).await
}

/// When the unstar cannot learn who is asking, it answers, keeps and calls exactly as today.
#[tokio::test]
async fn an_unstar_whose_name_lookup_fails_answers_and_calls_as_today() {
    let seen = lookup_fails(&Rig::new().await).await;
    let today = lookup_fails(&Rig::today().await).await;
    assert_eq!(seen, today);
}

/// removeAcquisition for the row `key`, signed in as `sign_in` says.
async fn remove(rig: &Rig, sign_in: &str, key: &str) -> Reply {
    get(
        &rig.app,
        &format!("/rest/removeAcquisition.view?{sign_in}&f=json&key={key}"),
    )
    .await
}

/// The song's held record as a restart leaves it, with its row open and owned by its holders.
fn open_row_of(rig: &Rig, tune: &Tune) {
    let record = rig
        .state
        .soulseek_holds
        .records_for(&track_base_key(&tune.provider, &tune.external_id))
        .remove(0);
    rig.state.heart_acquisition_coordinator.hold_row_for(&record);
}

/// alice's waiting favorite of the album, as a heart from another app files it.
fn album_favorite(rig: &Rig, album: &(String, String), user: &str) {
    let pairs: Vec<(String, String)> = [
        ("u", user),
        ("t", "good"),
        ("s", "favorite"),
        ("v", "1.16.1"),
        ("c", OTHER),
    ]
    .iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect();
    let credential =
        SubsonicCredential::from(pairs.iter().map(|(key, value)| (key, value))).expect("a sign-in");
    rig.state
        .star_on_arrival
        .hold_album(&album.1, &album.0, &credential, Some(user));
}

#[tokio::test]
async fn removing_a_running_heart_takes_it_back_as_an_unstar_does() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    let key = key_of(&tune.provider, &tune.external_id);
    rig.star(&sign_in("alice", OCTO, "star"), &tune.param()).await;
    let request = rig.next_request().await;
    let listed = get(
        &rig.app,
        &format!(
            "/rest/getAcquisitions.view?{}&f=json",
            sign_in("alice", OCTO, "rows")
        ),
    )
    .await
    .envelope();
    let row = listed["acquisitions"]["acquisition"]
        .as_array()
        .expect("rows")
        .iter()
        .find(|row| row["key"] == key.as_str())
        .cloned()
        .expect("her row");
    assert_eq!(row["removable"], true);

    let reply = remove(&rig, &sign_in("alice", OCTO, "remove"), &key).await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(
        rig.ids_sent_to("unstar").await.is_empty(),
        "nothing reaches Navidrome"
    );
    assert!(rig.rows("alice").is_empty(), "her row is gone");
    assert!(rig.marked(&tune, "alice").is_some(), "marked as an unstar marks");
    rig.hold_request(&request, "alice");
    rig.book().wait_cleaned(1).await;
    assert!(rig.records(&tune).is_empty(), "the cleanup removed her hold");
    let again = remove(&rig, &sign_in("alice", OCTO, "again"), &key).await;
    assert_eq!(again.envelope()["error"]["code"], 70, "{}", again.text());
}

#[tokio::test]
async fn remove_acquisition_answers_10_50_and_70_in_the_plain_words() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    let key = key_of(&tune.provider, &tune.external_id);
    rig.star(&sign_in("bob", OCTO, "star"), &tune.param()).await;
    rig.queued(&tune).await;
    let error = |reply: &Reply| {
        let envelope = reply.envelope();
        assert_eq!(envelope["status"], "failed", "{envelope}");
        (
            envelope["error"]["code"].as_i64().expect("a code"),
            envelope["error"]["message"]
                .as_str()
                .expect("a message")
                .to_string(),
        )
    };

    let missing = get(
        &rig.app,
        &format!(
            "/rest/removeAcquisition.view?{}&f=json",
            sign_in("alice", OCTO, "a")
        ),
    )
    .await;
    assert_eq!(
        error(&missing),
        (10, "Required parameter is missing: key".to_string())
    );

    let nameless = get(
        &rig.app,
        &format!("/rest/removeAcquisition.view?apiKey=nameless-key&v=1.16.1&c={OCTO}&f=json&key={key}"),
    )
    .await;
    assert_eq!(
        error(&nameless),
        (50, "Sign in with a username to remove a download".to_string())
    );

    let theirs = remove(&rig, &sign_in("alice", OCTO, "b"), &key).await;
    assert_eq!(
        error(&theirs),
        (70, "Nothing to remove".to_string()),
        "bob's row, not hers"
    );
    let none = remove(&rig, &sign_in("alice", OCTO, "c"), "soulseek:nothing").await;
    assert_eq!(error(&none), (70, "Nothing to remove".to_string()));
    let wrong = remove(&rig, &format!("u=alice&t=bad&s=d&v=1.16.1&c={OCTO}"), &key).await;
    assert_eq!(error(&wrong), (40, "Wrong username or password".to_string()));

    assert_eq!(rig.marked(&tune, "bob"), None, "bob's heart is untouched");
    assert_eq!(rig.rows("bob"), std::slice::from_ref(&tune.id));
}

#[tokio::test]
async fn removing_a_shared_song_or_album_leaves_it_for_the_other_holder() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    let key = key_of(&tune.provider, &tune.external_id);
    rig.file_record(&tune, &["alice", "bob"], Some("alice"));
    open_row_of(&rig, &tune);
    assert_eq!(rig.rows("alice"), std::slice::from_ref(&tune.external_id));
    assert_eq!(rig.rows("bob"), std::slice::from_ref(&tune.external_id));

    let reply = remove(&rig, &sign_in("alice", OCTO, "song"), &key).await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(rig.rows("alice").is_empty(), "off the row");
    assert_eq!(
        rig.rows("bob"),
        std::slice::from_ref(&tune.external_id),
        "still on it"
    );
    assert!(rig.holds_for(&tune, "bob") && !rig.holds_for(&tune, "alice"));

    // A hearted album's held track both hold.
    let album = rig.album("Mezzanine");
    let track = rig.tune("Angel");
    let record = rig.state.soulseek_holds.hold(HeldAcquisition {
        provider: track.provider.clone(),
        external_id: track.external_id.clone(),
        requested_by: Some("alice".into()),
        origin: Some(AcquisitionOrigin::AlbumHeart),
        waiting_for: Some(WaitingFor::NotYetProven),
        holders: ["alice", "bob"]
            .iter()
            .map(|user| Holder {
                user: (*user).into(),
                ..Default::default()
            })
            .collect(),
        album_track: Some(HeldAlbumTrack {
            album_key: key_of(&album.1, &album.0),
            ..Default::default()
        }),
        ..Default::default()
    });
    rig.state.heart_acquisition_coordinator.hold_row_for(&record);
    let album_key = key_of(&album.1, &album.0);
    assert!(rig.rows("alice").contains(&album.0) && rig.rows("alice").contains(&track.external_id));

    let reply = remove(&rig, &sign_in("alice", OCTO, "album"), &album_key).await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(
        rig.rows("alice").is_empty(),
        "her list loses the album and its track"
    );
    let bob = rig.rows("bob");
    assert!(
        bob.contains(&album.0) && bob.contains(&track.external_id),
        "{bob:?}"
    );
    assert!(rig.holds_for(&track, "bob") && !rig.holds_for(&track, "alice"));
}

/// Removing a hearted album takes the person off everything of it: its row, which another person's
/// hold keeps, and the songs their heart had queued; the other person's album stays as it was.
#[tokio::test]
async fn removing_a_hearted_album_leaves_its_row_and_its_queued_songs_to_the_other_person() {
    let rig = Rig::new().await;
    let album = rig.album("Mezzanine");
    let (shared, hers) = (rig.tune("Angel"), rig.tune("Risingson"));
    let key = key_of(&album.1, &album.0);
    let tracker = &rig.state.acquisition_tracker;
    let record = rig.state.soulseek_holds.hold(HeldAcquisition {
        kind: crate::services::common::HeldKind::Album,
        provider: album.1.clone(),
        external_id: album.0.clone(),
        requested_by: Some("bob".into()),
        origin: Some(AcquisitionOrigin::AlbumHeart),
        waiting_for: Some(WaitingFor::MusicBrainz),
        holders: vec![Holder {
            user: "bob".into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    rig.state.heart_acquisition_coordinator.hold_row_for(&record);
    tracker.hold_album_row(
        &album.1,
        &album.0,
        &["alice".to_string()],
        "Waiting for MusicBrainz",
        false,
    );
    album_favorite(&rig, &album, "alice");
    // Her walk listed both songs, bob's the first one too.
    tracker.begin_album(&album.1, &album.0, Some("alice"));
    let listed = |tune: &Tune| (tune.external_id.clone(), None, None, None);
    tracker.announce(&hers.provider, Some(&album.0), None, &[listed(&hers)]);
    tracker.begin_album(&album.1, &album.0, Some("bob"));
    tracker.announce(&shared.provider, Some(&album.0), None, &[listed(&shared)]);
    assert_eq!(rig.rows("alice").len(), 3);
    assert_eq!(rig.rows("bob").len(), 2);

    let reply = remove(&rig, &sign_in("alice", OTHER, "remove"), &key).await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(
        rig.rows("alice").is_empty(),
        "nothing of it is left on her list: {:?}",
        rig.rows("alice")
    );
    assert!(!rig.state.star_on_arrival.names_album(&album.1, &album.0, "alice"));
    let bob = rig.rows("bob");
    assert!(
        bob.contains(&album.0) && bob.contains(&shared.external_id),
        "{bob:?}"
    );
    assert!(
        tracker
            .detail(&key_of(&hers.provider, &hers.external_id), None)
            .is_none(),
        "a song only she waited for goes"
    );
    assert!(tracker.claims_album(&album.1, &album.0, "bob"));
    assert!(rig.state.soulseek_holds.get(&record.key()).is_some());
    let again = remove(&rig, &sign_in("alice", OTHER, "again"), &key).await;
    assert_eq!(again.envelope()["error"]["code"], 70, "{}", again.text());
}

#[tokio::test]
async fn removing_a_waiting_favorite_drops_it_and_the_button_goes() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    let key = key_of(&tune.provider, &tune.external_id);
    rig.hold_favorite(&tune, "alice");
    rig.state.acquisition_tracker.begin(
        &tune.provider,
        &tune.external_id,
        Some(&tune.id),
        Some("alice"),
        None,
        None,
        None,
    );
    assert!(rig.starred_ids().await.contains(&tune.id));

    let reply = remove(&rig, &sign_in("alice", OTHER, "remove"), &key).await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(
        !rig.starred_ids().await.contains(&tune.id),
        "off the starred lists"
    );
    assert!(
        !rig.state
            .star_on_arrival
            .holds_song(&tune.provider, &tune.external_id)
    );
    let again = remove(&rig, &sign_in("alice", OTHER, "again"), &key).await;
    assert_eq!(
        again.envelope()["error"]["code"],
        70,
        "nothing of hers is left to take back"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_re_heart_while_a_remove_waits_keeps_the_new_heart() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    let key = key_of(&tune.provider, &tune.external_id);
    rig.file_record(&tune, &["alice"], Some("alice"));
    open_row_of(&rig, &tune);
    let seam = &rig.book().seams.before_take_back;
    let pause = arm(seam);
    let removing = rig.spawn_get(format!(
        "/rest/removeAcquisition.view?{}&f=json&key={key}",
        sign_in("alice", OCTO, "remove")
    ));
    reached(seam, &pause).await;

    let star = rig.star(&sign_in("alice", OCTO, "re-heart"), &tune.param()).await;
    assert_eq!(star.envelope()["status"], "ok", "{}", star.text());
    rig.quiet_through_passes(&tune, "alice").await;
    pause.go.notify_one();
    let reply = answer(removing).await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(rig.holds_for(&tune, "alice"), "the new heart's hold stays");
    assert_eq!(rig.marked(&tune, "alice"), None);
}

/// An unstar by one of two people who hold a song takes them off the row too, as Remove does.
#[tokio::test]
async fn an_unstar_leaves_the_rows_owner_when_another_holds_the_song() {
    let rig = Rig::new().await;
    let tune = rig.tune("Teardrop");
    rig.file_record(&tune, &["alice", "bob"], Some("alice"));
    open_row_of(&rig, &tune);
    assert_eq!(rig.rows("alice"), std::slice::from_ref(&tune.external_id));

    let reply = rig
        .unstar(&sign_in("alice", OTHER, "unstar"), &tune.param())
        .await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(rig.rows("alice").is_empty(), "off the row");
    assert_eq!(rig.rows("bob"), std::slice::from_ref(&tune.external_id));
    assert!(rig.holds_for(&tune, "bob") && !rig.holds_for(&tune, "alice"));
}

#[tokio::test]
async fn an_album_unstar_releases_the_albums_waiting_favorite() {
    let rig = Rig::new().await;
    let album = rig.album("Mezzanine");
    album_favorite(&rig, &album, "alice");
    assert!(rig.state.star_on_arrival.holds_album(&album.1, &album.0));

    let reply = rig
        .unstar(
            &sign_in("alice", OTHER, "unstar"),
            &format!("albumId={}", album.0),
        )
        .await;

    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(
        !rig.state.star_on_arrival.holds_album(&album.1, &album.0),
        "its favorite is released"
    );
}
