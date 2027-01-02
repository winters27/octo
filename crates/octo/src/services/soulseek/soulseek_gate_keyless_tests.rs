use octo_core::fingerprint::heart_gate::WaitingFor;
use wiremock::matchers::{method, path, path_regex, query_param_contains};
use wiremock::{Mock, ResponseTemplate};

use super::*;
use crate::services::fingerprint::heart_test_support::{gate_fixture, sound_bytes, sound_flac_sized};
use crate::services::prefetch::heard_samples::tests::items_of;

const SONG: &str = "help-2009-file";
const OTHER: &str = "mrsrobinson-studio-file";

/// A keyless install: no key of its own, verification on, the catalog's clip host allowed, and the
/// ISRC on the routing of "Started" so a catalog lookup by ISRC is asked.
async fn keyless_rig(root: &Root, peers: Vec<Peer>) -> Gated {
    keyless_rig_with(root, peers, None).await
}

async fn keyless_rig_with(
    root: &Root,
    peers: Vec<Peer>,
    music_brainz: Option<Arc<crate::services::fingerprint::MusicBrainzClient>>,
) -> Gated {
    let g = gated_with(
        root,
        DownloadSource::Soulseek,
        peers,
        Options {
            key: "",
            verify: true,
            clip_host: true,
            music_brainz,
            started_isrc: Some("USCM51400001"),
            started_seconds: Some(139),
            ..Options::default()
        },
    )
    .await;
    g.printer
        .register(SONG, items_of(&gate_fixture("prints/help-2009-240.json")));
    g.printer.register(
        OTHER,
        items_of(&gate_fixture("prints/mrsrobinson-studio-240.json")),
    );
    assert!(g.verification.keyless_shipped(), "the keyless step is on");
    g
}

/// A keyed install: the owner's key and the person's own pasted user key, so it stays keyed when
/// the owner's key is turned off.
async fn keyed_rig(root: &Root, peers: Vec<Peer>) -> Gated {
    let g = gated_with(
        root,
        DownloadSource::Soulseek,
        peers,
        Options {
            key: "key",
            user_key: "user-key",
            verify: true,
            clip_host: true,
            started_isrc: Some("USCM51400001"),
            started_seconds: Some(139),
            ..Options::default()
        },
    )
    .await;
    g.printer
        .register(SONG, items_of(&gate_fixture("prints/help-2009-240.json")));
    assert!(
        !g.verification.keyless_shipped(),
        "a keyed install never runs the keyless step"
    );
    g
}

fn place_of(origin: AcquisitionOrigin, gates: Vec<HeartGate>) -> AcquisitionPlace {
    AcquisitionPlace {
        origin: Some(origin),
        gates,
        ..Default::default()
    }
}

/// The Import place the song tests use.
fn import_place() -> AcquisitionPlace {
    place_of(AcquisitionOrigin::Import, vec![import_gate(&["rec-started"])])
}

/// A peer offering the song as a 139 s FLAC (the length of the catalog's clip fixture and of the
/// routing) whose sound is `print`.
fn song_peer(user: &'static str, file: &'static str, print: &str, isrc: Option<&str>, speed: i64) -> Peer {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("song.flac");
    sound_flac_sized(&path, 139, &sound_bytes(print, "-", "-"), isrc);
    let bytes = std::fs::read(&path).expect("the FLAC bytes");
    Peer {
        seconds: 139,
        ..peer(user, file, bytes, speed)
    }
}

/// MusicBrainz knowing "Started" under its ISRC, at a test's pace.
async fn started_music_brainz() -> (MockServer, Arc<crate::services::fingerprint::MusicBrainzClient>) {
    use crate::services::fingerprint::heart_test_support::MusicBrainzByQuestion;

    const CODE: &str = "USCM51400001";
    let music_brainz = MockServer::builder().start().await;
    let questions = MusicBrainzByQuestion::default();
    questions.code(
        CODE,
        &json!({"recordings": [{
            "id": "rec-started", "title": "Started", "length": 139_000, "disambiguation": "",
            "isrcs": [CODE], "artist-credit": [{"name": "Drake", "artist": {"id": "drake", "name": "Drake"}}],
        }]})
        .to_string(),
    );
    Mock::given(any())
        .respond_with(questions)
        .mount(&music_brainz)
        .await;
    let base = url::Url::parse(&format!("{}/ws/2/", music_brainz.uri())).expect("parses");
    let quick = Duration::from_millis(5);
    let client = Arc::new(
        crate::services::fingerprint::MusicBrainzClient::with_base_url(base).with_pace(
            quick,
            Duration::from_millis(500),
            quick,
        ),
    );
    (music_brainz, client)
}

impl Gated {
    /// The title search the catalog is asked for another version: no versions.
    async fn serve_no_versions(&self) {
        Mock::given(method("GET"))
            .and(path("/search"))
            .and(query_param_contains("limit", ""))
            .respond_with(ResponseTemplate::new(200).set_body_raw(r#"{"data":[]}"#, "application/json"))
            .with_priority(1)
            .mount(&self.walk._server)
            .await;
    }

    /// The catalog's ISRC lookup answers a track of the song whose clip is Help's clip print.
    async fn serve_clip(&self) {
        let preview = format!("{}/clip/help.mp3", self.walk._server.uri());
        Mock::given(method("GET"))
            .and(path_regex(r"^/track/isrc:.*"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!(
                    r#"{{"id":116,"title":"Started","duration":139,"isrc":"USCM51400001","preview":"{preview}","artist":{{"id":1,"name":"Drake"}},"album":{{"id":9,"title":"Nothing Was the Same"}}}}"#
                ),
                "application/json",
            ))
            .with_priority(1)
            .mount(&self.walk._server)
            .await;
        let clip =
            std::fs::read(gate_fixture("../clip").join("help-2009-clip.json")).expect("the clip print");
        Mock::given(method("GET"))
            .and(path("/clip/help.mp3"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(clip, "audio/mpeg"))
            .with_priority(1)
            .mount(&self.walk._server)
            .await;
        self.serve_no_versions().await;
    }

    /// The catalog turns the ISRC lookup away once.
    async fn serve_busy(&self) {
        Mock::given(method("GET"))
            .and(path_regex(r"^/track/isrc:.*"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&self.walk._server)
            .await;
        self.serve_no_versions().await;
    }

    /// The catalog has no track under the code: Deezer's "no data" is a 200 with an `error` body
    /// of code 800, which reads as definitive `NoData` (a 404 reads as Busy).
    async fn serve_no_clip(&self) {
        Mock::given(method("GET"))
            .and(path_regex(r"^/track/isrc:.*"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"error":{"type":"DataException","message":"no data","code":800}}"#,
                "application/json",
            ))
            .with_priority(1)
            .mount(&self.walk._server)
            .await;
        self.serve_no_versions().await;
    }

    /// How many requests the catalog's shim saw: track, clip and title search.
    async fn deezer_requests(&self) -> usize {
        self.walk
            ._server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|request| {
                let path = request.url.path();
                path.starts_with("/track")
                    || path.starts_with("/clip")
                    || (path == "/search" && request.url.query_pairs().any(|(key, _)| key == "limit"))
            })
            .count()
    }
}

#[tokio::test]
async fn keyless_song_lands_unproven() {
    let root = Root::new("octo-keyless-");
    let g = keyless_rig(&root, vec![song_peer("alice", FIRST, SONG, None, 100)]).await;
    review_on(&g.walk);
    g.serve_clip().await;
    let path = acquire_as(&g, DownloadSource::Soulseek, import_place())
        .await
        .expect("landed");
    let (recording, _) = octo_media::tags::tag_writer_extras::read_identity(std::path::Path::new(&path));
    assert_eq!(recording, None, "no recording id written");
    assert!(g.walk.reviews.0.lock().is_empty());
    assert!(g.deezer_requests().await > 0);
}

#[tokio::test]
async fn keyless_isrc_lands_proven() {
    let root = Root::new("octo-keyless-");
    let (_mb, client) = started_music_brainz().await;
    let g = keyless_rig_with(
        &root,
        vec![song_peer("alice", FIRST, SONG, Some("USCM51400001"), 100)],
        Some(client),
    )
    .await;
    g.serve_no_clip().await;
    let path = acquire_as(&g, DownloadSource::Soulseek, import_place())
        .await
        .expect("landed");
    let (recording, _) = octo_media::tags::tag_writer_extras::read_identity(std::path::Path::new(&path));
    assert_eq!(recording.as_deref(), Some("rec-started"));
}

#[tokio::test]
async fn another_take_is_refused_and_denied() {
    let root = Root::new("octo-keyless-");
    let g = keyless_rig(
        &root,
        vec![
            song_peer("alice", FIRST, OTHER, None, 200),
            song_peer("bob", SECOND, SONG, None, 100),
        ],
    )
    .await;
    g.serve_clip().await;
    acquire_as(&g, DownloadSource::Soulseek, import_place())
        .await
        .expect("bob landed");
    assert_eq!(g.batch_users(), ["alice", "bob"]);
    let song = g.started();
    let r = import_gate(&["rec-started"]).r.expect("R");
    assert!(
        g.walk
            .rejected
            .is_denied_for_heart(&song, &r, Some("alice"), Some(FIRST))
    );
    assert!(
        g.walk
            .rejected
            .is_denied_for_song(Some(&started_scope(&g.walk)), Some("alice"), Some(FIRST))
    );
    assert!(
        !g.walk
            .rejected
            .is_denied_for_heart(&song, &r, Some("bob"), Some(SECOND))
    );
    assert!(
        !g.walk
            .rejected
            .is_denied_for_song(Some(&started_scope(&g.walk)), Some("bob"), Some(SECOND))
    );
}

#[tokio::test]
async fn an_unsettled_file_is_kept_with_a_review_question() {
    let places = [
        import_place(),
        place_of(
            AcquisitionOrigin::Request,
            vec![HeartGate {
                origin: AcquisitionOrigin::Request,
                expected_seconds: ExpectedSeconds::Some(139),
                ..started_gate()
            }],
        ),
        place_of(AcquisitionOrigin::Heart, Vec::new()),
    ];
    for place in places {
        let root = Root::new("octo-keyless-");
        let g = keyless_rig(&root, vec![song_peer("alice", FIRST, SONG, None, 100)]).await;
        review_on(&g.walk);
        g.serve_no_clip().await;
        acquire_as(&g, DownloadSource::Soulseek, place)
            .await
            .expect("landed");
        let asked = g.walk.reviews.0.lock().clone();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].reason, InconclusiveReason::KeylessUnproven);
    }
}

#[tokio::test]
async fn a_busy_catalog_parks_the_file() {
    let places = [
        import_place(),
        place_of(
            AcquisitionOrigin::Request,
            vec![HeartGate {
                origin: AcquisitionOrigin::Request,
                expected_seconds: ExpectedSeconds::Some(139),
                ..started_gate()
            }],
        ),
    ];
    for place in places {
        let root = Root::new("octo-keyless-");
        let g = keyless_rig(&root, vec![song_peer("alice", FIRST, SONG, None, 100)]).await;
        review_on(&g.walk);
        g.serve_busy().await;
        let err = acquire_as(&g, DownloadSource::Soulseek, place)
            .await
            .expect_err("held");
        let held = err.downcast_ref::<AcquisitionHeld>().expect("held");
        assert_eq!(held.waiting_for, WaitingFor::Deezer);
        assert!(std::path::Path::new(&held.files[0]).exists());
        assert_eq!(placed_flacs(&root), 0);
        assert!(g.walk.reviews.0.lock().is_empty());
    }
}

#[tokio::test]
async fn a_replacement_keeps_unproven_without_a_question_and_a_wrong_take_is_still_refused() {
    let replacement = || {
        let gate = HeartGate {
            origin: AcquisitionOrigin::Replacement,
            ..import_gate(&["rec-started"])
        };
        AcquisitionPlace {
            import_rule: true,
            ..place_of(AcquisitionOrigin::Replacement, vec![gate])
        }
    };
    {
        let root = Root::new("octo-keyless-");
        let g = keyless_rig(&root, vec![song_peer("alice", FIRST, SONG, None, 100)]).await;
        review_on(&g.walk);
        g.serve_no_clip().await;
        acquire_as(&g, DownloadSource::Soulseek, replacement())
            .await
            .expect("landed");
        assert!(g.walk.reviews.0.lock().is_empty());
    }
    {
        let root = Root::new("octo-keyless-");
        let g = keyless_rig(
            &root,
            vec![
                song_peer("alice", FIRST, OTHER, None, 200),
                song_peer("bob", SECOND, SONG, None, 100),
            ],
        )
        .await;
        g.serve_clip().await;
        acquire_as(&g, DownloadSource::Soulseek, replacement())
            .await
            .expect("bob landed");
        assert_eq!(g.batch_users(), ["alice", "bob"]);
    }
}

#[tokio::test]
async fn a_keyed_install_asks_the_catalog_nothing() {
    let root = Root::new("octo-keyless-");
    let g = keyed_rig(&root, vec![song_peer("alice", FIRST, SONG, None, 100)]).await;
    g.serve_clip().await;
    acquire_as(&g, DownloadSource::Soulseek, import_place())
        .await
        .expect("landed");
    assert_eq!(g.deezer_requests().await, 0);
}

#[tokio::test]
async fn a_pick_reads_no_clip() {
    let root = Root::new("octo-keyless-");
    let g = keyless_rig(&root, vec![song_peer("alice", FIRST, OTHER, None, 100)]).await;
    g.serve_clip().await;
    acquire_as(
        &g,
        DownloadSource::Soulseek,
        place_of(AcquisitionOrigin::SongFinderPick, Vec::new()),
    )
    .await
    .expect("pick landed");
    assert_eq!(g.deezer_requests().await, 0);
}

#[tokio::test]
async fn a_keyless_play_gets_a_gate() {
    let root = Root::new("octo-keyless-");
    let g = keyless_rig(&root, Vec::new()).await;
    g.serve_clip().await;
    let mut download = crate::services::common::TrackDownload {
        track_id: g.started(),
        song: g.walk.songs[3].clone(),
        suppress_notify: true,
        source_override: None,
        upgrade_search: false,
        replacing_path: None,
        fetched_from: None,
        fetched_video: None,
        pinned_source: false,
        muted: false,
        flac_only: false,
        ahead: false,
        held_files: Vec::new(),
        held_lidarr: Vec::new(),
        held_origins: Vec::new(),
        hold_refusals: 0,
        mornye_refused: false,
        held_progress: Default::default(),
        origin: Some(AcquisitionOrigin::Play),
        gates: Vec::new(),
        live_gates: Default::default(),
        acquisition_key: String::new(),
        ledger: Default::default(),
        requested_by: vec!["alice".into()],
        deny: None,
        keep_anyway: false,
        keep_for: Vec::new(),
        held_for_others: false,
        artist_free: false,
        import_rule: false,
        names_rerun: false,
        expected_seconds: octo_core::fingerprint::heart_gate::ExpectedSeconds::None,
        lengths: None,
        judged: None,
        passes: None,
        source_state: None,
        pending_candidate: false,
        lossless_member: None,
    };
    let (provable, _held) = g.walk.backend.own_play_gate(&mut download).await;
    assert!(provable);
    assert_eq!(download.gates.len(), 1, "the play's own gate is built");
}

#[tokio::test]
async fn a_keyless_youtube_download_of_another_take_is_refused() {
    let root = Root::new("octo-keyless-");
    let g = keyless_rig(&root, Vec::new()).await;
    g.serve_clip().await;
    {
        let mut state = g.walk.slskd.state.lock();
        state.search_videos = vec!["OTHERVIDEO1".into()];
        state.download_audio = Some(sound_bytes(OTHER, "-", "-"));
    }
    let refused = acquire_as(
        &g,
        DownloadSource::YouTube,
        place_of(AcquisitionOrigin::Request, Vec::new()),
    )
    .await;
    assert!(refused.is_err(), "{refused:?}");
    let routing = g
        .walk
        .registry
        .resolve_song(&g.started(), false)
        .expect("registered")
        .snapshot();
    assert!(routing.refuses_video("OTHERVIDEO1"));
    assert!(g.deezer_requests().await > 0);
}

#[tokio::test]
async fn a_keyless_youtube_download_the_catalog_cannot_settle_is_kept_with_a_review_question() {
    let root = Root::new("octo-keyless-");
    let g = keyless_rig(&root, Vec::new()).await;
    review_on(&g.walk);
    g.serve_no_clip().await;
    {
        let mut state = g.walk.slskd.state.lock();
        state.search_videos = vec!["UNSETTLED1".into()];
        state.download_audio = Some(sound_bytes(SONG, "-", "-"));
    }
    acquire_as(
        &g,
        DownloadSource::YouTube,
        place_of(AcquisitionOrigin::Request, Vec::new()),
    )
    .await
    .expect("landed");
    let asked = g.walk.reviews.0.lock().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].reason, InconclusiveReason::KeylessUnproven);
}
