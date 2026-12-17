use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::Method;
use chrono::Utc;
use futures::FutureExt;
use http_body_util::BodyExt;
use octo_core::family::abilities::{Abilities, AddToLibrary, Preset, RequestQuality};
use octo_core::family::request::{FamilyRequest, FixRequestSpec, RequestKind, RequestState};
use octo_core::settings::{
    AppSettings, LibraryAction, LibraryActionSettings, SoulseekSettings, SubsonicSettings,
};
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use octo_media::audio::{VocalDetector, VocalProfile, VocalVerdict, WindowSource};
use octo_subsonic::xml::XElement;
use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

use super::song_fix::{fix_song, get_song_fix_options};
use super::test_app::*;
use crate::app::{AppState, TestServices};
use crate::services::common::song_finder::FindTarget;
use crate::services::family::FamilyCaller;
use crate::services::family::test_support::member;
use crate::services::gate::{CheckVerdict, HandleTracker, Target, TargetChecker};
use crate::services::library::{
    BadCopyScope, CandidateCheckDeps, FFMPEG_MISSING_VOCAL_DETAIL, FixIssue, FixJobObserver,
    LibraryActionEntry, LibraryActionJournal, ROLE_REASON_LIBRARY_ACTIONS_OFF, SongFixCaller, SongFixParts,
    SongFixService, StoredActionState, UpgradeStates, WrongVersionKind,
};

const SHARED_ID: &str = "song-shared";
const SHARED_REL: &str = "Drake/Album/01 - Wick Man.flac";
const PERSONAL_ID: &str = "song-personal";
const PERSONAL_REL: &str = "Drake/Album/02 - Personal.flac";
const MANUAL_ID: &str = "song-manual";
const MANUAL_REL: &str = "Drake/Album/03 - Manual.flac";
const AUDIO_BYTES: &[u8] = b"fLaC-song-fix-test-audio-payload";

struct SongFixNavidrome {
    music_root: String,
    alex_root: String,
    admin_ok: Arc<AtomicBool>,
}

impl Respond for SongFixNavidrome {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let path = request.url.path();
        let query = query_of(request);
        if path.ends_with("/rest/ping") {
            return if query.get("t").map(String::as_str) == Some("good") {
                navidrome_json(NAVIDROME_OK)
            } else {
                navidrome_json(NAVIDROME_WRONG_PASSWORD)
            };
        }
        if path.ends_with("/rest/getUser") {
            let username = query.get("username").cloned().unwrap_or_default();
            let is_admin = username == "winters" && self.admin_ok.load(Ordering::SeqCst);
            return navidrome_json(
                &json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.16.1",
                        "type": "navidrome",
                        "user": {
                            "username": username,
                            "adminRole": is_admin,
                        }
                    }
                })
                .to_string(),
            );
        }
        if path == "/auth/login" {
            return navidrome_json(
                r#"{"token":"admin-jwt","isAdmin":true,"username":"admin","subsonicToken":"st","subsonicSalt":"ss"}"#,
            );
        }
        if path == "/api/song" {
            return navidrome_json(
                &json!([
                    {
                        "id": SHARED_ID,
                        "albumId": "al-shared",
                        "artistId": "ar-1",
                        "albumArtistId": "ar-1",
                        "libraryId": 1,
                        "libraryPath": self.music_root,
                        "path": SHARED_REL,
                        "explicitStatus": "explicit",
                        "size": AUDIO_BYTES.len(),
                        "title": "Wick Man",
                        "artist": "Drake",
                        "album": "Scary Hours",
                        "duration": 210.0,
                        "suffix": "flac"
                    },
                    {
                        "id": PERSONAL_ID,
                        "albumId": "al-personal",
                        "artistId": "ar-1",
                        "albumArtistId": "ar-1",
                        "libraryId": 3,
                        "libraryPath": self.alex_root,
                        "path": PERSONAL_REL,
                        "explicitStatus": "",
                        "size": AUDIO_BYTES.len(),
                        "title": "Personal Track",
                        "artist": "Drake",
                        "album": "Scary Hours",
                        "duration": 200.0,
                        "suffix": "flac"
                    },
                    {
                        "id": MANUAL_ID,
                        "albumId": "al-manual",
                        "artistId": "ar-1",
                        "albumArtistId": "ar-1",
                        "libraryId": 1,
                        "libraryPath": self.music_root,
                        "path": MANUAL_REL,
                        "explicitStatus": "",
                        "size": AUDIO_BYTES.len(),
                        "title": "Manual Track",
                        "artist": "Drake",
                        "album": "Scary Hours",
                        "duration": 195.0,
                        "suffix": "flac"
                    }
                ])
                .to_string(),
            );
        }
        if let Some(song_id) = path.strip_prefix("/api/song/") {
            let entry = match song_id {
                SHARED_ID => Some((1, &self.music_root, SHARED_REL, "Wick Man", 210)),
                PERSONAL_ID => Some((3, &self.alex_root, PERSONAL_REL, "Personal Track", 200)),
                MANUAL_ID => Some((1, &self.music_root, MANUAL_REL, "Manual Track", 195)),
                _ => None,
            };
            if let Some((lib_id, lib_path, rel, title, duration)) = entry {
                return navidrome_json(
                    &json!({
                        "id": song_id,
                        "libraryId": lib_id,
                        "libraryPath": lib_path,
                        "path": rel,
                        "size": AUDIO_BYTES.len(),
                        "suffix": "flac",
                        "title": title,
                        "artist": "Drake",
                        "album": "Scary Hours",
                        "duration": duration
                    })
                    .to_string(),
                );
            }
            return ResponseTemplate::new(404);
        }
        ResponseTemplate::new(404)
    }
}

struct AlwaysClosedChecker(PathBuf);

#[async_trait]
impl TargetChecker for AlwaysClosedChecker {
    fn root_path(&self, _target: Target) -> PathBuf {
        self.0.clone()
    }

    async fn check_target(
        &self,
        _target: Target,
        root: &Path,
        _tracker: Option<Arc<HandleTracker>>,
    ) -> CheckVerdict {
        CheckVerdict::Wait {
            root: root.to_path_buf(),
            line: "Music folder disconnected".to_string(),
            ask_proof: false,
        }
    }
}

async fn read_envelope(response: axum::response::Response) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("read body")
        .to_bytes();
    let doc: Value = serde_json::from_slice(&bytes).expect("valid json");
    doc["subsonic-response"].clone()
}

fn direct_get_request(uri: &str, caller: Option<FamilyCaller>) -> Request {
    let mut req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    if let Some(caller) = caller {
        req.extensions_mut().insert(caller);
    }
    req
}

fn direct_post_form_request(uri: &str, form_body: &str, caller: Option<FamilyCaller>) -> Request {
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form_body.to_string()))
        .expect("request");
    if let Some(caller) = caller {
        req.extensions_mut().insert(caller);
    }
    req
}

struct SongFixRig {
    state: octo_gate_ticket::Guarded<AppState>,
    navidrome: MockServer,
    _dir: tempfile::TempDir,
    music_dir: PathBuf,
    outside_dir: PathBuf,
}

impl SongFixRig {
    async fn new(library_actions_enabled: bool, overrides: TestServices) -> SongFixRig {
        let dir = tempfile::tempdir().expect("tempdir");
        let music_dir = dir.path().join("music");
        let members_dir = dir.path().join("members");
        let alex_dir = members_dir.join("alex");
        let outside_dir = dir.path().join("outside");
        for path in [
            music_dir.join(SHARED_REL),
            music_dir.join(MANUAL_REL),
            alex_dir.join(PERSONAL_REL),
        ] {
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(&path, AUDIO_BYTES).expect("write audio");
        }
        std::fs::create_dir_all(&outside_dir).expect("mkdir outside");

        let navidrome = MockServer::builder().start().await;
        Mock::given(any())
            .respond_with(SongFixNavidrome {
                music_root: music_dir.to_string_lossy().into_owned(),
                alex_root: alex_dir.to_string_lossy().into_owned(),
                admin_ok: Arc::new(AtomicBool::new(true)),
            })
            .with_priority(u8::MAX)
            .mount(&navidrome)
            .await;

        let mut app_settings = AppSettings {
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
                enabled: library_actions_enabled,
                dry_run: false,
                allowed_users: vec!["winters".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        app_settings.family.enabled = true;
        app_settings.family.members_path = members_dir.to_string_lossy().into_owned();
        app_settings.metadata.fetch_lyrics = true;

        let mut merged_overrides = overrides;
        merged_overrides.raw_settings.push((
            "Library:DownloadPath".into(),
            music_dir.to_string_lossy().into_owned(),
        ));

        let state = AppState::for_tests_with(app_settings, merged_overrides);
        state.music_folder.set_for_tests(&music_dir);
        state.family_store.set_owner("winters");

        let mut alex = member("alex", Preset::Member, 3);
        alex.edits.insert("autoApprove".into(), json!(true));
        alex.edits.insert("weeklyRequestLimit".into(), json!(1));
        state.family_store.upsert_member(alex);

        state
            .family_store
            .upsert_member(member("sam", Preset::Listener, 4));

        let mut dee = member("dee", Preset::Listener, 5);
        dee.edits.insert("addToLibrary".into(), json!("SaveOnly"));
        state.family_store.upsert_member(dee);

        state.family_store.upsert_member(member("kid", Preset::Kid, 6));

        state
            .library_index
            .refresh()
            .await
            .expect("library index refresh");

        SongFixRig {
            state,
            navidrome,
            _dir: dir,
            music_dir,
            outside_dir,
        }
    }

    async fn call_options(&self, song_id: &str, user: &str, caller: Option<FamilyCaller>) -> Value {
        let uri = format!(
            "/rest/getSongFixOptions.view?id={song_id}&{}&f=json",
            auth(user, "good", "octo-android")
        );
        let req = direct_get_request(&uri, caller);
        let state = (*self.state).clone();
        let response = self
            .state
            .placement_gate
            .run_root(|unlocked| get_song_fix_options(State(state), unlocked, req))
            .await
            .expect("options response");
        read_envelope(response).await
    }

    async fn call_fix_post(&self, user: &str, form_body: &str, caller: Option<FamilyCaller>) -> Value {
        let uri = format!("/rest/fixSong.view?{}&f=json", auth(user, "good", "octo-android"));
        let req = direct_post_form_request(&uri, form_body, caller);
        let state = (*self.state).clone();
        let response = self
            .state
            .placement_gate
            .run_root(|unlocked| fix_song(State(state), unlocked, req))
            .await
            .expect("fix response");
        read_envelope(response).await
    }
}

#[tokio::test]
async fn options_roles_nonblocking_and_fix_request() {
    let rig_off = SongFixRig::new(false, TestServices::default()).await;
    let owner_off = rig_off.call_options(SHARED_ID, "winters", None).await;
    assert_eq!(owner_off["status"], "ok", "{owner_off}");
    let opts_off = &owner_off["songFixOptions"];
    assert_eq!(opts_off["origin"], "library");
    assert_eq!(opts_off["canReplace"], false);
    assert_eq!(opts_off["canRequestFix"], false);
    assert_eq!(opts_off["canEditMetadata"], false);
    assert_eq!(opts_off["canPickManually"], false);
    assert_eq!(opts_off["canOpenManage"], false);
    assert_eq!(opts_off["serverMode"], "navidrome");
    assert_eq!(opts_off["roleReason"], ROLE_REASON_LIBRARY_ACTIONS_OFF);
    assert_eq!(opts_off["metadataPaths"]["canChooseLyrics"], true);
    assert_eq!(opts_off["metadataPaths"]["canOpenManage"], false);

    let rig = SongFixRig::new(true, TestServices::default()).await;
    let owner_on = rig.call_options(SHARED_ID, "winters", None).await;
    let opts_on = &owner_on["songFixOptions"];
    assert_eq!(opts_on["canReplace"], true);
    assert_eq!(opts_on["canPickManually"], true);
    assert_eq!(opts_on["canEditMetadata"], true);
    assert_eq!(opts_on["canRequestFix"], false);
    assert_eq!(opts_on["canOpenManage"], false);
    assert!(opts_on.get("roleReason").is_none());
    assert_eq!(opts_on["metadataPaths"]["canLookupTags"], true);
    assert_eq!(opts_on["metadataPaths"]["canOpenManage"], false);

    let song_fix_manage = Arc::clone(&rig.state.song_fix);
    let with_manage = rig
        .state
        .placement_gate
        .run_root(|mut unlocked| async move {
            song_fix_manage
                .get_options(
                    &mut unlocked,
                    SHARED_ID,
                    &SongFixCaller {
                        username: "winters".into(),
                        is_admin: true,
                        family: None,
                        octo_manage_offered: true,
                    },
                )
                .await
        })
        .await;
    assert!(with_manage.can_open_manage);
    assert!(with_manage.metadata_paths.can_open_manage);

    let song_fix_no_manage = Arc::clone(&rig.state.song_fix);
    let without_manage = rig
        .state
        .placement_gate
        .run_root(|mut unlocked| async move {
            song_fix_no_manage
                .get_options(
                    &mut unlocked,
                    SHARED_ID,
                    &SongFixCaller {
                        username: "winters".into(),
                        is_admin: true,
                        family: None,
                        octo_manage_offered: false,
                    },
                )
                .await
        })
        .await;
    assert!(!without_manage.can_open_manage);
    assert!(!without_manage.metadata_paths.can_open_manage);

    let ext_id = rig.state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Drake".into()),
        title: Some("Outside Track".into()),
        duration: Some(190),
        ..Default::default()
    });
    let stream_opts = rig.call_options(&ext_id, "winters", None).await;
    assert_eq!(stream_opts["songFixOptions"]["origin"], "stream");
    assert_eq!(stream_opts["songFixOptions"]["canPickStreamVersion"], true);
    assert_eq!(stream_opts["songFixOptions"]["canReplace"], false);
    assert_eq!(
        stream_opts["songFixOptions"]["metadataPaths"]["canChooseLyrics"],
        true
    );

    let alex_member = rig.state.family_store.member("alex").expect("alex");
    let alex_caller = FamilyCaller::member("alex", Preset::Member, alex_member.abilities());
    let alex_personal = rig
        .call_options(PERSONAL_ID, "alex", Some(alex_caller.clone()))
        .await;
    assert_eq!(alex_personal["songFixOptions"]["canReplace"], true);
    assert_eq!(alex_personal["songFixOptions"]["canPickManually"], false);
    assert_eq!(alex_personal["songFixOptions"]["canEditMetadata"], false);
    assert_eq!(alex_personal["songFixOptions"]["canRequestFix"], false);
    assert_eq!(alex_personal["songFixOptions"]["canOpenManage"], false);
    assert_eq!(
        alex_personal["songFixOptions"]["metadataPaths"]["canLookupTags"],
        false
    );
    assert_eq!(
        alex_personal["songFixOptions"]["metadataPaths"]["canSwapCover"],
        false
    );
    assert_eq!(
        alex_personal["songFixOptions"]["metadataPaths"]["canChooseLyrics"],
        true
    );

    let alex_manual_pick = rig
        .call_fix_post(
            "alex",
            &format!("id={PERSONAL_ID}&action=replace&issue=wrongVersion&manualPick=true"),
            Some(alex_caller.clone()),
        )
        .await;
    assert_eq!(alex_manual_pick["status"], "failed", "{alex_manual_pick}");
    assert_eq!(alex_manual_pick["error"]["code"], 50);

    let alex_shared = rig
        .call_options(SHARED_ID, "alex", Some(alex_caller.clone()))
        .await;
    assert_eq!(alex_shared["songFixOptions"]["canReplace"], false);
    assert_eq!(alex_shared["songFixOptions"]["canRequestFix"], true);
    assert_eq!(alex_shared["songFixOptions"]["canEditMetadata"], false);
    assert_eq!(
        alex_shared["songFixOptions"]["metadataPaths"]["canChooseLyrics"],
        true
    );

    rig.state.family_requests.create(
        FamilyRequest {
            id: "r_quota_used".into(),
            username: "alex".into(),
            kind: RequestKind::Song,
            target: "ext-quota-used".into(),
            title: "Already Used Quota".into(),
            artist: "Drake".into(),
            album: String::new(),
            cover_art: String::new(),
            quality: RequestQuality::Best,
            state: RequestState::Pending,
            created: Utc::now(),
            decided: None,
            decided_by: None,
            note: String::new(),
            library_song_id: None,
            failure: None,
            outcome: None,
            fix: None,
            title_facts: None,
        },
        Utc::now(),
    );

    let requested = rig
        .call_fix_post(
            "alex",
            &format!(
                "id={SHARED_ID}&action=requestFix&issue=wrongVersion&mismatch=clean&note=Clean+copy+instead+of+explicit"
            ),
            Some(alex_caller),
        )
        .await;
    assert_eq!(requested["status"], "ok", "{requested}");
    let fix_snap = &requested["songFix"];
    assert_eq!(fix_snap["state"], "requested");
    assert_eq!(fix_snap["issue"], "wrongVersion");
    assert_eq!(fix_snap["mismatch"], "clean");
    assert_eq!(fix_snap["reloadMode"], "none");
    let fix_req_id = fix_snap["fixId"].as_str().expect("fix request id");
    let stored_req = rig
        .state
        .family_requests
        .get(fix_req_id)
        .expect("persisted fix request");
    assert_eq!(stored_req.kind, RequestKind::Fix);
    assert_eq!(stored_req.state, RequestState::Pending);
    assert_eq!(stored_req.note, "Clean copy instead of explicit");
    assert_eq!(
        stored_req.fix,
        Some(FixRequestSpec {
            issue: "wrongVersion".into(),
            mismatch: Some("clean".into()),
            song_id: Some(SHARED_ID.into()),
        })
    );

    let sam_caller = FamilyCaller::member("sam", Preset::Listener, Abilities::preset(Preset::Listener));
    let sam_shared = rig.call_options(SHARED_ID, "sam", Some(sam_caller.clone())).await;
    assert_eq!(sam_shared["songFixOptions"]["canRequestFix"], true);
    assert_eq!(sam_shared["songFixOptions"]["canReplace"], false);
    assert_eq!(
        sam_shared["songFixOptions"]["metadataPaths"]["canChooseLyrics"],
        false
    );
    let sam_stream = rig.call_options(&ext_id, "sam", Some(sam_caller)).await;
    assert_eq!(sam_stream["songFixOptions"]["canPickStreamVersion"], false);

    let dee_member = rig.state.family_store.member("dee").expect("dee");
    assert_eq!(dee_member.abilities().add_to_library, AddToLibrary::SaveOnly);
    let dee_caller = FamilyCaller::member("dee", Preset::Listener, dee_member.abilities());
    let dee_shared = rig.call_options(SHARED_ID, "dee", Some(dee_caller)).await;
    assert_eq!(dee_shared["songFixOptions"]["canRequestFix"], false);
    assert_eq!(dee_shared["songFixOptions"]["canReplace"], false);

    let kid_caller = FamilyCaller::member("kid", Preset::Kid, Abilities::preset(Preset::Kid));
    let kid_shared = rig.call_options(SHARED_ID, "kid", Some(kid_caller.clone())).await;
    assert_eq!(kid_shared["songFixOptions"]["canReplace"], false);
    assert_eq!(kid_shared["songFixOptions"]["canRequestFix"], false);
    assert_eq!(kid_shared["songFixOptions"]["canEditMetadata"], false);
    let kid_stream = rig.call_options(&ext_id, "kid", Some(kid_caller)).await;
    assert_eq!(kid_stream["songFixOptions"]["canPickStreamVersion"], false);

    let outside_trash = rig.outside_dir.join("outside.flac");
    std::fs::write(&outside_trash, AUDIO_BYTES).expect("write outside trash");
    rig.state.library_action_journal.record(LibraryActionEntry {
        key: LibraryActionJournal::make_key(LibraryAction::WrongVersion, SHARED_ID, "1:1"),
        action: LibraryAction::WrongVersion,
        navidrome_id: SHARED_ID.to_string(),
        source_path: Some(rig.music_dir.join(SHARED_REL).to_string_lossy().into_owned()),
        quarantine_path: Some(outside_trash.to_string_lossy().into_owned()),
        revealed_path: Some(rig.music_dir.join(SHARED_REL).to_string_lossy().into_owned()),
        state: StoredActionState::Applied,
        at_utc: Utc::now(),
        fix_id: Some("fx-outside".into()),
        ..Default::default()
    });
    let outside_opts = rig.call_options(SHARED_ID, "winters", None).await;
    assert!(
        outside_opts["songFixOptions"].get("putBack").is_none(),
        "RootMatch::Outside must yield putBack: None, got {outside_opts}"
    );

    let closed_dir = tempfile::tempdir().expect("closed dir");
    let closed_music = closed_dir.path().join("music");
    let closed_rig = SongFixRig::new(
        true,
        TestServices {
            gate_checker: Some(Arc::new(AlwaysClosedChecker(closed_music.clone()))),
            ..Default::default()
        },
    )
    .await;
    closed_rig
        .state
        .library_action_journal
        .record(LibraryActionEntry {
            key: LibraryActionJournal::make_key(LibraryAction::WrongVersion, SHARED_ID, "1:1"),
            action: LibraryAction::WrongVersion,
            navidrome_id: SHARED_ID.to_string(),
            source_path: Some(closed_music.join(SHARED_REL).to_string_lossy().into_owned()),
            quarantine_path: Some(
                closed_music
                    .join(".octo-trash/2026-12-10/old.flac")
                    .to_string_lossy()
                    .into_owned(),
            ),
            revealed_path: Some(closed_music.join(SHARED_REL).to_string_lossy().into_owned()),
            state: StoredActionState::Applied,
            at_utc: Utc::now(),
            fix_id: Some("fx-closed".into()),
            ..Default::default()
        });
    let started = Instant::now();
    let closed_opts = closed_rig.call_options(SHARED_ID, "winters", None).await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "closed root probe must not block: {:?}",
        started.elapsed()
    );
    assert!(
        closed_opts["songFixOptions"].get("putBack").is_none(),
        "closed root must yield putBack: None, got {closed_opts}"
    );
    let _ = &rig.navidrome;
}

#[tokio::test]
async fn single_flight_manual_pick_get_and_post_fix_song() {
    let rig = SongFixRig::new(true, TestServices::default()).await;
    let router = app(&rig.state);
    let winters_auth = auth("winters", "good", "octo-android");

    let post_reply = send(
        &router,
        Method::POST,
        &format!("/rest/fixSong?{winters_auth}&f=json"),
        &[("content-type", "application/x-www-form-urlencoded")],
        format!("id={SHARED_ID}&action=replace&issue=qualityGlitch"),
    )
    .await;
    assert!(post_reply.status.is_success());
    let post_env = post_reply.envelope();
    assert_eq!(post_env["status"], "ok", "{post_env}");
    let fix_id = post_env["songFix"]["fixId"].as_str().expect("fixId").to_string();
    assert_eq!(post_env["songFix"]["state"], "queued");
    assert_eq!(post_env["songFix"]["reloadMode"], "keepPosition");
    assert_eq!(post_env["songFix"]["issue"], "qualityGlitch");

    let get_reply = get(
        &router,
        &format!(
            "/rest/fixSong.view?{winters_auth}&f=json&id={SHARED_ID}&action=replace&issue=qualityGlitch"
        ),
    )
    .await;
    let get_env = get_reply.envelope();
    assert_eq!(get_env["status"], "ok", "{get_env}");
    assert_eq!(
        get_env["songFix"]["fixId"].as_str(),
        Some(fix_id.as_str()),
        "single-flight GET must join active fixId"
    );

    let sha = crate::services::library::replacement_handoff::sha256_file(&rig.music_dir.join(SHARED_REL))
        .await
        .expect("sha256");
    assert!(
        rig.state
            .bad_copies
            .is_rejected(&BadCopyScope::Shared, &sha, None)
            .is_some()
    );

    let job = rig
        .state
        .upgrade_queue
        .job_for_song(SHARED_ID)
        .expect("queued fix job");
    let persisted = job.fix.clone().expect("persisted fix");
    assert_eq!(persisted.fix_id, fix_id);

    let cb = rig
        .state
        .song_fix
        .on_fix_started(SHARED_ID, &persisted)
        .expect("progress callback");
    cb(2, 5, "checking");

    let status_by_fix = get(
        &router,
        &format!("/rest/getSongFixStatus.view?{winters_auth}&f=json&fixId={fix_id}"),
    )
    .await
    .envelope();
    assert_eq!(status_by_fix["songFix"]["state"], "checking");
    assert_eq!(status_by_fix["songFix"]["candidateIndex"], 2);
    assert_eq!(status_by_fix["songFix"]["candidateTotal"], 5);
    assert_eq!(status_by_fix["songFix"]["stageText"], "Checking copy 2 of 5");

    rig.state
        .song_fix
        .on_fix_finished(SHARED_ID, &persisted, UpgradeStates::UPGRADED, None);
    let status_done = get(
        &router,
        &format!("/rest/getSongFixStatus?{winters_auth}&f=json&id={SHARED_ID}"),
    )
    .await
    .envelope();
    assert_eq!(status_done["songFix"]["state"], "done");
    assert_eq!(status_done["songFix"]["putBackAvailable"], true);
    assert_eq!(status_done["songFix"]["reloadMode"], "keepPosition");
    assert!(status_done["songFix"]["revision"].as_str().is_some());

    let missing_status = get(
        &router,
        &format!("/rest/getSongFixStatus?{winters_auth}&f=json&fixId=fx-missing"),
    )
    .await
    .envelope();
    assert_eq!(missing_status["status"], "failed");
    assert_eq!(missing_status["error"]["code"], 70);

    let hydrated = SongFixService::new(SongFixParts {
        settings: Arc::clone(&rig.state.settings),
        resolver: Arc::clone(&rig.state.navidrome_song_path_resolver),
        local_library: Arc::clone(&rig.state.local_library),
        library_edits: Arc::clone(&rig.state.library_edits),
        personal_library: Arc::clone(&rig.state.personal_library),
        family_request_service: Arc::clone(&rig.state.family_request_service),
        upgrade_queue: Arc::clone(&rig.state.upgrade_queue),
        upgrade_sources: Arc::clone(&rig.state.upgrade_sources),
        action_journal: Arc::clone(&rig.state.library_action_journal),
        bad_copies: Arc::clone(&rig.state.bad_copies),
        rejected_peers: Arc::clone(&rig.state.rejected_peers),
        id_registry: Arc::clone(&rig.state.external_id_registry),
        song_finder: Arc::clone(&rig.state.song_finder),
        lyrics_service: Arc::clone(&rig.state.lyrics_service),
        lyrics_choices: Arc::clone(&rig.state.lyrics_choice_store),
        candidate_deps: Arc::new(CandidateCheckDeps::new()),
        keeper: rig.state.placement_gate.keeper(),
    });
    let hydrated_snap = hydrated
        .status(Some(&fix_id), None)
        .expect("hydrated fix snapshot");
    assert_eq!(hydrated_snap.fix_id, fix_id);

    rig.state.song_finder.seams(|seams| {
        seams.resolve = Arc::new(|_, _| {
            async {
                Some(FindTarget {
                    library_id: Some(MANUAL_ID.into()),
                    ..FindTarget::new("Drake", "Manual Track", Some("Scary Hours"), Some(195), MANUAL_ID)
                })
            }
            .boxed()
        });
        seams.sources_for = Arc::new(|_| vec![("Soulseek".to_string(), None)]);
        seams.search_soulseek = Arc::new(|_, _| async { Ok((Vec::new(), Vec::new(), None)) }.boxed());
    });

    let manual_reply = send(
        &router,
        Method::POST,
        &format!("/rest/fixSong.view?{winters_auth}&f=json"),
        &[("content-type", "application/x-www-form-urlencoded")],
        format!("id={MANUAL_ID}&action=replace&issue=wrongVersion&mismatch=liveOrAcoustic&manualPick=true"),
    )
    .await
    .envelope();
    assert_eq!(manual_reply["status"], "ok", "{manual_reply}");
    assert_eq!(manual_reply["songFix"]["state"], "manualPick");
    assert_eq!(manual_reply["songFix"]["mismatch"], "liveOrAcoustic");
    let search_id = manual_reply["songFix"]["searchId"]
        .as_str()
        .expect("searchId for manualPick");
    assert!(!search_id.is_empty());

    let xml_options = get(
        &router,
        &format!("/rest/getSongFixOptions?{winters_auth}&id={SHARED_ID}"),
    )
    .await;
    let xml_root = XElement::parse(&xml_options.text()).expect("valid xml");
    let xml_el = xml_root
        .elements()
        .find(|e| e.name == "songFixOptions")
        .expect("songFixOptions xml element");
    assert_eq!(xml_el.attribute("id"), Some(SHARED_ID));
    assert_eq!(xml_el.attribute("origin"), Some("library"));
}

/// With hearted albums left to Lidarr, a fix of a song that is or may be Lidarr's is turned down
/// with the reason before anything is searched for, and the page offers none.
#[tokio::test]
async fn a_song_lidarr_keeps_is_not_octos_to_fix() {
    let rig = SongFixRig::new(true, TestServices::default()).await;
    let mut settings = (*rig.state.settings.current()).clone();
    settings.lidarr.base_url = Some("http://127.0.0.1:1".into());
    settings.lidarr.api_key = Some("k".into());
    settings.lidarr.keeps_albums = true;
    rig.state.settings.set(settings);

    let options = rig.call_options(SHARED_ID, "winters", None).await;
    let options = &options["songFixOptions"];
    let why = crate::services::lidarr::lidarr_files::LIDARR_SILENT;
    assert_eq!(options["roleReason"], why, "{options}");
    for offer in [
        "canReplace",
        "canPickManually",
        "canEditMetadata",
        "canOpenManage",
    ] {
        assert_eq!(options[offer], false, "{offer}");
    }
    assert_eq!(options["metadataPaths"]["canOpenManage"], false);
    assert!(
        options["putBack"].is_null(),
        "putBack hidden for kept song: {options}"
    );

    let reply = rig
        .call_fix_post(
            "winters",
            &format!("id={SHARED_ID}&action=replace&issue=wrongVersion&mismatch=liveOrAcoustic"),
            None,
        )
        .await;
    assert_eq!(reply["status"], "failed", "{reply}");
    assert_eq!(reply["error"]["message"], why);

    let put_back = rig
        .call_fix_post("winters", &format!("id={SHARED_ID}&action=putBack"), None)
        .await;
    assert_eq!(put_back["status"], "failed", "{put_back}");
    assert_eq!(put_back["error"]["message"], why);
    assert!(rig.music_dir.join(SHARED_REL).exists());
}

#[tokio::test]
async fn a_song_lidarr_keeps_still_refuses_when_library_actions_is_off() {
    let rig = SongFixRig::new(false, TestServices::default()).await;
    let mut settings = (*rig.state.settings.current()).clone();
    settings.lidarr.base_url = Some("http://127.0.0.1:1".into());
    settings.lidarr.api_key = Some("k".into());
    settings.lidarr.keeps_albums = true;
    rig.state.settings.set(settings);

    let options = rig.call_options(SHARED_ID, "winters", None).await;
    let options = &options["songFixOptions"];
    let why = crate::services::lidarr::lidarr_files::LIDARR_SILENT;
    assert_eq!(options["roleReason"], why, "{options}");
    assert_eq!(options["canOpenManage"], false);
    assert_eq!(options["metadataPaths"]["canOpenManage"], false);
    assert!(options["putBack"].is_null());

    let reply = rig
        .call_fix_post(
            "winters",
            &format!("id={SHARED_ID}&action=replace&issue=wrongVersion&mismatch=liveOrAcoustic"),
            None,
        )
        .await;
    assert_eq!(reply["status"], "failed", "{reply}");
    assert_eq!(reply["error"]["message"], why);
}

#[tokio::test]
async fn instrumental_fix_with_missing_ffmpeg_fails_honestly_with_manual_pick_guidance() {
    let mut deps = CandidateCheckDeps::new();
    deps.vocal_detector = Arc::new(VocalDetector::with_config(
        "nonexistent-octo-ffmpeg-binary-xyz",
        Duration::from_millis(200),
        Duration::from_millis(200),
    ));
    let rig = SongFixRig::new(
        true,
        TestServices {
            candidate_deps: Some(Arc::new(deps)),
            ..Default::default()
        },
    )
    .await;
    let router = app(&rig.state);
    let winters_auth = auth("winters", "good", "octo-android");

    let reply = send(
        &router,
        Method::POST,
        &format!("/rest/fixSong?{winters_auth}&f=json"),
        &[("content-type", "application/x-www-form-urlencoded")],
        format!("id={SHARED_ID}&action=replace&issue=instrumental"),
    )
    .await
    .envelope();

    assert_eq!(reply["status"], "ok", "{reply}");
    assert_eq!(reply["songFix"]["state"], "failed");
    assert_eq!(reply["songFix"]["detail"], FFMPEG_MISSING_VOCAL_DETAIL);
    assert!(rig.state.upgrade_queue.job_for_song(SHARED_ID).is_none());
}

#[tokio::test]
#[allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; no gate guard held"
)]
async fn concurrent_replace_joins_same_fix_id_and_blocks_put_back_while_preparing() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let entered_cb = Arc::clone(&entered);
    let release_cb = Arc::clone(&release);

    let mut deps = CandidateCheckDeps::new();
    deps.vocal_override = Some(Arc::new(move |_path, _dur, _lrc| {
        let entered = Arc::clone(&entered_cb);
        let release = Arc::clone(&release_cb);
        async move {
            entered.notify_one();
            release.notified().await;
            VocalVerdict::Absent(VocalProfile {
                score: 0.22,
                mod_3_8: 0.04,
                formant_flux: 0.08,
                mid_excess: 0.05,
                voiced_ratio: 0.12,
                bass_norm_db: -6.0,
                is_mono: false,
                window_source: WindowSource::Body,
            })
        }
        .boxed()
    }));

    let rig = Arc::new(
        SongFixRig::new(
            true,
            TestServices {
                candidate_deps: Some(Arc::new(deps)),
                ..Default::default()
            },
        )
        .await,
    );

    let rig_first = Arc::clone(&rig);
    let first_task = tokio::spawn(async move {
        rig_first
            .call_fix_post(
                "winters",
                &format!("id={SHARED_ID}&action=replace&issue=instrumental"),
                None,
            )
            .await
    });

    entered.notified().await;

    let second = rig
        .call_fix_post(
            "winters",
            &format!("id={SHARED_ID}&action=replace&issue=instrumental"),
            None,
        )
        .await;
    assert_eq!(second["status"], "ok", "{second}");
    assert_eq!(second["songFix"]["state"], "queued");
    let joined_fix_id = second["songFix"]["fixId"]
        .as_str()
        .expect("joined fixId")
        .to_string();

    let put_back = rig
        .call_fix_post("winters", &format!("id={SHARED_ID}&action=putBack"), None)
        .await;
    assert_eq!(put_back["status"], "ok", "{put_back}");
    assert_eq!(
        put_back["songFix"]["state"], "busy",
        "putBack must see busy while replace is preparing: {put_back}"
    );

    release.notify_one();
    let first = first_task.await.expect("first replace finishes");
    assert_eq!(first["status"], "ok", "{first}");
    assert_eq!(
        first["songFix"]["fixId"].as_str(),
        Some(joined_fix_id.as_str()),
        "concurrent replace must join the single reserved fixId"
    );

    let queued = rig
        .state
        .upgrade_queue
        .job_for_song(SHARED_ID)
        .expect("queued fix job");
    assert_eq!(
        queued.fix.as_ref().map(|f| f.fix_id.as_str()),
        Some(joined_fix_id.as_str())
    );
}

#[tokio::test]
async fn fast_worker_completing_before_replace_returns_never_reverts_to_queued() {
    let song_fix_slot: Arc<parking_lot::Mutex<Option<Arc<SongFixService>>>> =
        Arc::new(parking_lot::Mutex::new(None));
    let slot_cb = Arc::clone(&song_fix_slot);

    let mut deps = CandidateCheckDeps::new();
    deps.vocal_override = Some(Arc::new(move |_path, _dur, _lrc| {
        let slot = Arc::clone(&slot_cb);
        async move {
            let service = slot.lock().clone().expect("song_fix wired");
            let active = service
                .status(None, Some(SHARED_ID))
                .expect("reservation already active before enqueue");
            let persisted = crate::services::library::PersistedFixJob {
                fix_id: active.fix_id.clone(),
                issue: FixIssue::Instrumental,
                mismatch: None,
                scope: BadCopyScope::Shared,
                requested_by: "winters".to_string(),
                old_vocal_profile: None,
                bad_sha256: "0000".to_string(),
                started_utc: Utc::now(),
                lrc_text: None,
                expected_duration_s: Some(210.0),
                personal_library_id: None,
                personal_root: None,
            };
            let _ = service.on_fix_started(SHARED_ID, &persisted);
            service.on_fix_finished(SHARED_ID, &persisted, UpgradeStates::UPGRADED, None);
            VocalVerdict::Absent(VocalProfile {
                score: 0.20,
                mod_3_8: 0.03,
                formant_flux: 0.06,
                mid_excess: 0.04,
                voiced_ratio: 0.10,
                bass_norm_db: -6.0,
                is_mono: false,
                window_source: WindowSource::Body,
            })
        }
        .boxed()
    }));

    let rig = SongFixRig::new(
        true,
        TestServices {
            candidate_deps: Some(Arc::new(deps)),
            ..Default::default()
        },
    )
    .await;
    *song_fix_slot.lock() = Some(Arc::clone(&rig.state.song_fix));

    let reply = rig
        .call_fix_post(
            "winters",
            &format!("id={SHARED_ID}&action=replace&issue=instrumental"),
            None,
        )
        .await;
    assert_eq!(reply["status"], "ok", "{reply}");
    let fix_id = reply["songFix"]["fixId"].as_str().expect("fixId").to_string();
    assert_eq!(
        reply["songFix"]["state"], "done",
        "fast worker terminal state must not be overwritten back to queued: {reply}"
    );

    let by_fix = rig
        .state
        .song_fix
        .status(Some(&fix_id), None)
        .expect("status by fixId");
    assert_eq!(by_fix.state, "done");
    let opts = rig.call_options(SHARED_ID, "winters", None).await;
    assert!(
        opts["songFixOptions"].get("activeFix").is_none(),
        "completed fix must not remain zombie activeFix: {opts}"
    );
}

#[tokio::test]
async fn approving_family_fix_request_invokes_song_fix_and_queues_shared_fix() {
    let rig = SongFixRig::new(true, TestServices::default()).await;
    let alex_member = rig.state.family_store.member("alex").expect("alex");
    let alex_caller = FamilyCaller::member("alex", Preset::Member, alex_member.abilities());

    let requested = rig
        .call_fix_post(
            "alex",
            &format!(
                "id={SHARED_ID}&action=requestFix&issue=wrongVersion&mismatch=clean&note=Clean+radio+edit"
            ),
            Some(alex_caller),
        )
        .await;
    assert_eq!(requested["status"], "ok", "{requested}");
    let req_id = requested["songFix"]["fixId"]
        .as_str()
        .expect("request id")
        .to_string();

    rig.state
        .family_request_service
        .approve(&req_id, "winters", Some("Starting fix now"))
        .expect("owner approves fix request");

    assert!(
        crate::services::family::test_support::eventually(|| {
            rig.state
                .family_requests
                .get(&req_id)
                .is_some_and(|r| r.state == RequestState::Done)
        })
        .await,
        "approved fix request must transition to Done"
    );

    let queued = rig
        .state
        .upgrade_queue
        .job_for_song(SHARED_ID)
        .expect("approving RequestKind::Fix must enqueue fix job in UpgradeQueue");
    let fix = queued.fix.expect("persisted fix attached");
    assert_eq!(fix.issue, FixIssue::WrongVersion);
    assert_eq!(fix.mismatch, Some(WrongVersionKind::Clean));
    assert_eq!(fix.requested_by, "winters");
}
