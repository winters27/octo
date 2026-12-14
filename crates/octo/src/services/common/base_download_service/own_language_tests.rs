//! A download filed under its names in its own language, end to end: the real catalog and music
//! database clients against a mock server, the real mappings, and real files in a temp folder.

use std::path::Path;
use std::sync::Arc;

use octo_core::common::clock::Clock;
use octo_core::common::layout::Layout;
use octo_core::models::domain::Song;
use octo_core::settings::{
    AppSettings, DownloadMode, FolderStructure, MetadataSettings, SettingsStore, StorageMode,
    SubsonicSettings,
};
use octo_media::tags::TagFile;
use tokio_util::sync::CancellationToken;
use wiremock::MockServer;

use super::super::placement_tests::vorbis;
use super::super::test_support::{Harness, build, catalog};
use super::super::{BaseDownloadService, DownloadServices, IDownloadService, RequestedIdentity};
use crate::services::common::recent_placements::{PlacedScope, RecentPlacements};
use crate::services::library::library_ownership::LibraryOwnership;
use crate::services::library::library_snapshot::LibrarySnapshot;
use crate::services::library::quality_upgrade_worker::LibrarySongRow;
use crate::services::local::{ILocalLibraryService, LocalLibraryService};
use crate::services::metadata::own_names::OwnNamesLookup;
use crate::services::metadata::own_names::tests::{
    BLANK_SPACE, GIVE_ME_TIME, Listed, RICE_FIELD, World, clients,
};
use crate::services::soulseek::ExternalIdRegistry;
use crate::services::subsonic::NavidromeIdentityService;
use crate::services::test_support::flac;

struct Rig {
    root: tempfile::TempDir,
    harness: Harness,
    library: Arc<LocalLibraryService>,
    world: World,
    _server: MockServer,
}

fn settings(on: bool) -> AppSettings {
    AppSettings {
        subsonic: SubsonicSettings {
            folder_structure: FolderStructure::Organized,
            download_mode: DownloadMode::Track,
            storage_mode: StorageMode::Permanent,
            ..Default::default()
        },
        metadata: MetadataSettings {
            own_language_names: on,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn song(id: &str, listed: &Listed, track: i32) -> Song {
    Song {
        title: listed.title.into(),
        artist: listed.artist.into(),
        album: listed.album.into(),
        album_artist: Some(listed.artist.into()),
        isrc: Some(listed.isrc.into()),
        duration: Some(listed.seconds),
        track: Some(track),
        year: Some(2008),
        release_type: Some("album".into()),
        external_provider: Some("test".into()),
        external_id: Some(id.into()),
        ..Default::default()
    }
}

fn library_over(root: &Path) -> Arc<LocalLibraryService> {
    let store = SettingsStore::for_tests(AppSettings::default());
    store.set_raw("Library:DownloadPath", Some(&root.to_string_lossy()));
    let store = Arc::new(store);
    let http = crate::services::http_client_factory::default_client();
    Arc::new(LocalLibraryService::new(
        Arc::clone(&store),
        http.clone(),
        Arc::new(ExternalIdRegistry::in_memory()),
        NavidromeIdentityService::new(store, http),
    ))
}

impl Rig {
    async fn new(on: bool, world: World) -> Rig {
        let root = tempfile::tempdir().expect("a temp dir");
        let library = library_over(root.path());
        Self::over(root, library, on, world).await
    }

    /// A service over a library that is there already, as after a restart.
    async fn over(root: tempfile::TempDir, library: Arc<LocalLibraryService>, on: bool, world: World) -> Rig {
        let server = world.serve().await;
        let (deezer, music_brainz) = clients(&server);
        let songs = [RICE_FIELD, GIVE_ME_TIME, BLANK_SPACE];
        let harness = build(
            root.path(),
            settings(on),
            Some(Arc::clone(&library) as Arc<dyn ILocalLibraryService>),
            Some(catalog(vec![
                ("1", song("1", &songs[0], 1)),
                ("2", song("2", &songs[1], 2)),
                ("3", song("3", &songs[2], 1)),
            ])),
            DownloadServices {
                own_names: Some(OwnNamesLookup::new(deezer.clone(), music_brainz.clone())),
                deezer: Some(deezer),
                music_brainz: Some(music_brainz),
                recent_placements: Some(Arc::new(RecentPlacements::new(None))),
                ..Default::default()
            },
        );
        let peer = root.path().join("peer");
        harness.backend.land(move |_, id| {
            std::fs::create_dir_all(&peer).expect("made");
            let path = peer.join(format!("{id}-{}.flac", uuid::Uuid::new_v4().simple()));
            std::fs::write(&path, flac()).expect("written");
            path.to_string_lossy().into_owned()
        });
        Rig {
            root,
            harness,
            library,
            world,
            _server: server,
        }
    }

    async fn restarted(self, on: bool, world: World) -> Rig {
        Self::over(self.root, self.library, on, world).await
    }

    async fn get(&self, id: &str) -> String {
        let path = self
            .harness
            .service
            .download_song("test", id, &CancellationToken::new())
            .await
            .expect("downloaded");
        Path::new(&path)
            .strip_prefix(self.root.path())
            .expect("in the music folder")
            .to_string_lossy()
            .replace('\\', "/")
    }

    fn tag(&self, path: &str, field: &str) -> Option<String> {
        vorbis(&self.root.path().join(path).to_string_lossy(), field)
    }

    /// A library that lists these songs, each with its file where its row says.
    async fn lists(&self, rows: Vec<LibrarySongRow>) {
        for row in &rows {
            let path = self.root.path().join(&row.path);
            std::fs::create_dir_all(path.parent().expect("a folder")).expect("folders");
            std::fs::write(&path, flac()).expect("written");
            let mut file = TagFile::open(&path).expect("opens");
            file.set_title(Some(&row.title));
            file.set_performers(std::slice::from_ref(&row.artist));
            file.set_album(row.album.as_deref());
            file.set_album_artists(std::slice::from_ref(&row.artist));
            file.set_year(2008);
            file.save_fixture().expect("saved");
        }
        let root = self.root.path().to_path_buf();
        let snapshot = Arc::new(LibrarySnapshot::with(
            Arc::new(move |start, _| {
                let page = if start == 0 { rows.clone() } else { Vec::new() };
                let count = page.len();
                Box::pin(async move { Some((page, count)) })
            }),
            Clock::system(),
        ));
        snapshot.current().await.expect("the library reads");
        self.harness.service.set_library_files(
            snapshot,
            Arc::new(move |row| Some(root.join(&row.path).to_string_lossy().into_owned())),
        );
    }
}

fn row(artist: &str, album: &str, title: &str) -> LibrarySongRow {
    LibrarySongRow {
        id: title.into(),
        path: format!("{artist}/{album}/09 - {title}.flac"),
        title: title.into(),
        artist: artist.into(),
        album: Some(album.into()),
        album_id: Some(album.into()),
        album_artist: Some(artist.into()),
        year: Some(2008),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_song_is_filed_under_its_own_names_and_still_found_by_the_catalogs() {
    let rig = Rig::new(true, World::of(&[RICE_FIELD])).await;

    let path = rig.get("1").await;

    assert_eq!(path, "周杰倫/魔杰座/01 - 稻香.flac");
    for (field, expected) in [
        ("TITLE", "稻香"),
        ("ARTIST", "周杰倫"),
        ("ALBUM", "魔杰座"),
        ("ALBUMARTIST", "周杰倫"),
        ("TITLESORT", "Rice Field"),
        ("ALBUMSORT", "Capricorn"),
        ("ARTISTSORT", "Chou, Jay"),
        ("ALBUMARTISTSORT", "Chou, Jay"),
    ] {
        assert_eq!(rig.tag(&path, field).as_deref(), Some(expected), "{field}");
    }
    let filed = rig.library.filed_in_its_own_language("Jay Chou", "Rice Field");
    assert_eq!(filed.len(), 1);
    assert_eq!(filed[0].title, "稻香");
    assert_eq!(filed[0].catalog_album(), "Capricorn");
    let owned = LibraryOwnership::new(
        Arc::new(SettingsStore::for_tests(AppSettings::default())),
        None,
        Arc::clone(&rig.library) as Arc<dyn ILocalLibraryService>,
    );
    for (artist, title, album) in [
        ("Jay Chou", "Rice Field", Some("Capricorn")),
        ("Jay Chou", "Rice Field", None),
        ("周杰倫", "稻香", Some("魔杰座")),
    ] {
        assert!(
            owned
                .find(Some(artist), Some(title), Some(223), album)
                .await
                .is_some(),
            "{artist} - {title}"
        );
    }
}

#[tokio::test]
async fn off_or_for_a_western_song_nothing_changes() {
    let off = Rig::new(false, World::of(&[RICE_FIELD])).await;
    let path = off.get("1").await;
    assert_eq!(path, "Jay Chou/Capricorn/01 - Rice Field.flac");
    assert_eq!(off.tag(&path, "TITLESORT"), None);
    assert!(off.library.mappings_in_their_own_language().is_empty());

    let on = Rig::new(true, World::of(&[BLANK_SPACE])).await;
    let path = on.get("3").await;
    assert_eq!(path, "Taylor Swift/1989/01 - Blank Space.flac");
    assert_eq!(on.tag(&path, "TITLE").as_deref(), Some("Blank Space"));
    assert_eq!(on.tag(&path, "ARTISTSORT"), None);
    assert!(on.library.mappings_in_their_own_language().is_empty());
}

#[tokio::test]
async fn an_album_begun_in_its_own_language_is_finished_in_it() {
    let silent = World {
        busy: vec![GIVE_ME_TIME.isrc],
        ..World::of(&[RICE_FIELD, GIVE_ME_TIME])
    };
    let rig = Rig::new(true, silent).await;
    rig.get("1").await;
    let path = rig.get("2").await;
    assert_eq!(path, "周杰倫/魔杰座/02 - Give Me the Time of a Song.flac");
    assert_eq!(rig.tag(&path, "ALBUMARTIST").as_deref(), Some("周杰倫"));

    let begun = Rig::new(true, World::of(&[RICE_FIELD])).await;
    begun.get("1").await;
    let turned_off = begun
        .restarted(false, World::of(&[RICE_FIELD, GIVE_ME_TIME]))
        .await;
    assert_eq!(
        turned_off.get("2").await,
        "周杰倫/魔杰座/02 - 給我一首歌的時間.flac"
    );
}

#[tokio::test]
async fn an_album_begun_under_the_catalogs_names_is_finished_under_them() {
    let first_unanswered = World {
        busy: vec![RICE_FIELD.isrc],
        ..World::of(&[RICE_FIELD, GIVE_ME_TIME])
    };
    let rig = Rig::new(true, first_unanswered).await;
    assert_eq!(rig.get("1").await, "Jay Chou/Capricorn/01 - Rice Field.flac");
    assert_eq!(
        rig.get("2").await,
        "Jay Chou/Capricorn/02 - Give Me the Time of a Song.flac"
    );

    let begun = Rig::new(false, World::of(&[RICE_FIELD])).await;
    begun.get("1").await;
    let turned_on = begun
        .restarted(true, World::of(&[RICE_FIELD, GIVE_ME_TIME]))
        .await;
    assert_eq!(
        turned_on.get("2").await,
        "Jay Chou/Capricorn/02 - Give Me the Time of a Song.flac"
    );
}

#[tokio::test]
async fn two_songs_of_one_album_landing_together_are_one_album() {
    for busy in [vec![], vec![RICE_FIELD.isrc], vec![GIVE_ME_TIME.isrc]] {
        let world = World {
            busy: busy.clone(),
            ..World::of(&[RICE_FIELD, GIVE_ME_TIME])
        };
        let rig = Rig::new(true, world).await;
        let (one, two) = tokio::join!(rig.get("1"), rig.get("2"));
        let folder = |path: &str| path.rsplit_once('/').expect("a folder").0.to_string();
        assert_eq!(folder(&one), folder(&two), "busy: {busy:?}");
        assert_eq!(rig.tag(&one, "ALBUM"), rig.tag(&two, "ALBUM"));
        assert_eq!(rig.tag(&one, "ALBUMARTIST"), rig.tag(&two, "ALBUMARTIST"));
    }
}

#[tokio::test]
async fn an_artist_the_library_has_keeps_the_name_it_has_there() {
    let english = Rig::new(true, World::of(&[RICE_FIELD])).await;
    english
        .lists(vec![row("Jay Chou", "Fantasy", "Love Before Anno Domini")])
        .await;
    let path = english.get("1").await;
    assert_eq!(path, "Jay Chou/魔杰座/01 - 稻香.flac");
    assert_eq!(english.tag(&path, "ALBUMARTIST").as_deref(), Some("Jay Chou"));

    let own = Rig::new(true, World::of(&[RICE_FIELD])).await;
    own.lists(vec![row("周杰倫", "范特西", "愛在西元前")]).await;
    assert_eq!(own.get("1").await, "周杰倫/魔杰座/01 - 稻香.flac");
}

#[tokio::test]
async fn a_song_joins_the_album_the_library_has_whichever_names_it_is_under() {
    let english = Rig::new(true, World::of(&[RICE_FIELD])).await;
    english
        .lists(vec![row("Jay Chou", "Capricorn", "Snake Dance")])
        .await;
    let path = english.get("1").await;
    assert_eq!(path, "Jay Chou/Capricorn/01 - Rice Field.flac");

    let own = Rig::new(true, World::of(&[RICE_FIELD])).await;
    own.lists(vec![row("周杰倫", "魔杰座", "蛇舞")]).await;
    assert_eq!(own.get("1").await, "周杰倫/魔杰座/01 - 稻香.flac");
    assert!(own.world.asked.load(std::sync::atomic::Ordering::SeqCst) > 0);
}

#[test]
fn choose_layout_keeps_own_folder_artist_even_with_name_from_match() {
    use octo_core::common::CatalogNames;
    use octo_core::fingerprint::{AcoustIdRecording, VerificationResult, VerificationVerdict};

    let matched = AcoustIdRecording::new(
        "rec-rice",
        "Rice Field",
        ["Jay Chou"],
        Some("Capricorn"),
        Some(2008),
    );
    let song = Song {
        title: "稻香".into(),
        artist: "周杰倫".into(),
        album: "魔杰座".into(),
        album_artist: Some("周杰倫".into()),
        primary_artist: Some("周杰倫".into()),
        track: Some(1),
        catalog_names: Some(Box::new(CatalogNames {
            title: "Rice Field".into(),
            artist: "Jay Chou".into(),
            album: "Capricorn".into(),
            album_artist: "Jay Chou".into(),
            artist_sort: "Chou, Jay".into(),
            album_artist_sort: "Chou, Jay".into(),
        })),
        verification: Some(Box::new(VerificationResult {
            verdict: VerificationVerdict::Confirmed,
            recording_id: Some(matched.recording_id.clone()),
            r#match: Some(matched),
            ..Default::default()
        })),
        ..Default::default()
    };
    let requested = RequestedIdentity::new("Jay Chou", "Rice Field", "Capricorn", Some(1));
    let choice = BaseDownloadService::choose_layout(&song, &requested, true);
    assert_eq!(choice.folder_artist, "周杰倫");
    assert_eq!(choice.file_artist, "周杰倫");
    assert_eq!(choice.title, "稻香");
    assert_eq!(choice.album, "魔杰座");
}

#[tokio::test]
async fn a_family_members_artist_does_not_keep_the_shared_library_in_english() {
    use crate::services::family::library_index::scope_for_tests;

    let rig = Rig::new(true, World::of(&[RICE_FIELD])).await;
    let mut member_row = row("Jay Chou", "Fantasy", "Simple Love");
    member_row.library_path = Some("/members/sam".into());
    member_row.path = "members/sam/Jay Chou/Fantasy/01 - Simple Love.flac".into();
    let rows = vec![member_row];
    let snapshot = Arc::new(
        LibrarySnapshot::with(
            Arc::new(move |start, _| {
                let page = if start == 0 { rows.clone() } else { Vec::new() };
                let count = page.len();
                Box::pin(async move { Some((page, count)) })
            }),
            Clock::system(),
        )
        .with_scope(scope_for_tests(true, &[("sam", 4)])),
    );
    snapshot.current().await.expect("the library reads");
    let root = rig.root.path().to_path_buf();
    rig.harness.service.set_library_files(
        snapshot,
        Arc::new(move |row| Some(root.join(&row.path).to_string_lossy().into_owned())),
    );
    assert_eq!(rig.get("1").await, "周杰倫/魔杰座/01 - 稻香.flac");
}

#[test]
fn choose_layout_keeps_own_album_when_edition_differs_from_request() {
    use octo_core::common::CatalogNames;

    let song = Song {
        title: "稻香".into(),
        artist: "周杰倫".into(),
        album: "魔杰座".into(),
        album_artist: Some("周杰倫".into()),
        primary_artist: Some("周杰倫".into()),
        track: Some(1),
        catalog_names: Some(Box::new(CatalogNames {
            title: "Rice Field".into(),
            artist: "Jay Chou".into(),
            album: "Capricorn (Taiwan Edition)".into(),
            album_artist: "Jay Chou".into(),
            artist_sort: "Chou, Jay".into(),
            album_artist_sort: "Chou, Jay".into(),
        })),
        ..Default::default()
    };
    let requested = RequestedIdentity::new("Jay Chou", "Rice Field", "Capricorn", Some(1));
    let choice = BaseDownloadService::choose_layout(&song, &requested, false);
    assert_eq!(choice.folder_artist, "周杰倫");
    assert_eq!(choice.album, "魔杰座");
    assert_eq!(choice.title, "稻香");
}

#[tokio::test]
async fn unchanged_own_language_song_never_stores_empty_catalog_names() {
    let rig = Rig::new(true, World::of(&[RICE_FIELD])).await;
    let first = rig.get("1").await;
    assert_eq!(first, "周杰倫/魔杰座/01 - 稻香.flac");

    let mut second = Song {
        id: "rice-upgrade".into(),
        title: "稻香".into(),
        artist: "周杰倫".into(),
        album: "魔杰座".into(),
        album_artist: Some("周杰倫".into()),
        isrc: Some(RICE_FIELD.isrc.into()),
        track: Some(1),
        external_provider: Some("soulseek".into()),
        external_id: Some("1".into()),
        ..Default::default()
    };
    let requested = RequestedIdentity::new("周杰倫", "稻香", "魔杰座", Some(1));
    let _ = requested.placing.set(super::super::placement::Placing {
        layout: Layout::preset(FolderStructure::Organized),
        root: rig.root.path().to_string_lossy().into_owned(),
        walk: false,
        library_route: true,
        scope: PlacedScope::Shared,
    });
    rig.harness
        .service
        .name_in_its_own_language(&mut second, &requested, "/tmp/rice.flac", None, false)
        .await;
    assert!(
        second.catalog_names.is_none(),
        "an already own-language song should not emit empty CatalogNames {{}}"
    );
}

#[tokio::test]
async fn album_walk_pins_catalog_album_artist_before_own_naming_and_keeps_album_unified() {
    use octo_core::fingerprint::acoust_id_client::parse_lookup;
    use octo_core::fingerprint::{VerificationResult, VerificationVerdict};
    use octo_core::models::domain::Album;
    use octo_core::settings::DownloadSource;
    use wiremock::Mock;
    use wiremock::matchers::{any, path};

    fn capricorn_lookup(recording: &str, title: &str, place: i32) -> String {
        format!(
            r#"{{"status": "ok", "results": [{{"id": "acoustid-{recording}", "score": 0.97, "recordings": [{{
              "id": "{recording}", "title": "{title}", "duration": 223.0, "sources": 40,
              "artists": [{{"id": "a-jay", "name": "Jay Chou"}}],
              "releasegroups": [{{"id": "g-cap", "title": "Capricorn", "type": "Album",
                "artists": [{{"id": "a-jay", "name": "Jay Chou"}}],
                "releases": [{{"id": "r-cap", "date": {{"year": 2008, "month": 10, "day": 15}}, "country": "TW",
                  "mediums": [{{"position": 1, "track-count": 2, "tracks": [{{"id": "t-r-cap-{place}", "position": {place}}}]}}]}}]}}]}}]}}]}}"#
        )
    }

    let release_details = r#"{"id": "r-cap", "title": "Capricorn", "status": "Official", "date": "2008-10-15", "country": "TW", "barcode": "4710000000001",
      "label-info": [{"catalog-number": "JVR-008", "label": {"id": "l-jvr", "name": "JVR Music"}}],
      "release-group": {"id": "g-cap", "title": "Capricorn", "primary-type": "Album", "secondary-types": [], "first-release-date": "2008-10-15"},
      "artist-credit": [{"name": "Jay Chou", "artist": {"id": "a-jay", "name": "Jay Chou"}}],
      "media": [{"position": 1, "track-count": 2, "tracks": []}]}"#;

    let capricorn_album = || Album {
        id: "cap".into(),
        title: "Capricorn".into(),
        artist: "Jay Chou".into(),
        year: Some(2008),
        songs: [(RICE_FIELD, "1", 1), (GIVE_ME_TIME, "2", 2)]
            .into_iter()
            .map(|(listed, id, track)| Song {
                id: id.into(),
                ..song(id, &listed, track)
            })
            .collect(),
        ..Default::default()
    };

    for busy in [
        Vec::<&'static str>::new(),
        vec![
            GIVE_ME_TIME.isrc,
            "00000000-0000-4000-8000-000000000002",
            "/track/2",
        ],
    ] {
        let track2_busy = !busy.is_empty();
        let world = World {
            busy,
            ..World::of(&[RICE_FIELD, GIVE_ME_TIME])
        };
        let server = MockServer::start().await;
        Mock::given(path("/ws/2/release/r-cap"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_raw(release_details, "application/json"),
            )
            .mount(&server)
            .await;
        Mock::given(any()).respond_with(world).mount(&server).await;

        let root = tempfile::tempdir().expect("a temp dir");
        let library = library_over(root.path());
        let (deezer, music_brainz) = clients(&server);
        let metadata = catalog(vec![
            ("1", song("1", &RICE_FIELD, 1)),
            ("2", song("2", &GIVE_ME_TIME, 2)),
        ]);
        metadata
            .albums
            .lock()
            .insert(("test".into(), "cap".into()), capricorn_album());

        let harness = build(
            root.path(),
            settings(true),
            Some(Arc::clone(&library) as Arc<dyn ILocalLibraryService>),
            Some(metadata),
            DownloadServices {
                own_names: Some(OwnNamesLookup::new(deezer.clone(), music_brainz.clone())),
                deezer: Some(deezer),
                music_brainz: Some(music_brainz),
                recent_placements: Some(Arc::new(RecentPlacements::new(None))),
                ..Default::default()
            },
        );
        let peer = root.path().join("peer");
        harness.backend.land(move |landing_song, id| {
            let (rec_id, title, place) = match id {
                "1" => ("00000000-0000-4000-8000-000000000001", RICE_FIELD.title, 1),
                "2" => ("00000000-0000-4000-8000-000000000002", GIVE_ME_TIME.title, 2),
                _ => unreachable!("unexpected track id {id}"),
            };
            let lookup_json = capricorn_lookup(rec_id, title, place);
            let lookup = parse_lookup(&serde_json::from_str(&lookup_json).expect("json")).expect("lookup");
            let recording = lookup.results[0].recordings[0].clone();
            let verdict = VerificationResult {
                verdict: VerificationVerdict::Confirmed,
                score: 0.97,
                recording_id: Some(recording.recording_id.clone()),
                matched_title: Some(recording.title.clone()),
                matched_artist: Some(recording.artist_credit()),
                matched_album: recording.album_title.clone(),
                matched_year: recording.year,
                r#match: Some(recording),
                lookup: Some(lookup),
                acoust_id: Some(format!("acoustid-{id}")),
                ..Default::default()
            };
            verdict.apply_tags_to(landing_song);
            landing_song.verification = Some(Box::new(verdict));

            std::fs::create_dir_all(&peer).expect("made");
            let path = peer.join(format!("{id}-{}.flac", uuid::Uuid::new_v4().simple()));
            std::fs::write(&path, flac()).expect("written");
            let mut file = TagFile::open(&path).expect("opens");
            file.set_title(Some(title));
            file.set_performers(&["Jay Chou".to_string()]);
            file.set_album(Some("Capricorn"));
            file.save_fixture().expect("saved");
            path.to_string_lossy().into_owned()
        });

        let walked = harness
            .service
            .download_album_with_source(
                "test",
                "cap",
                DownloadSource::Soulseek,
                false,
                &CancellationToken::new(),
                None,
            )
            .await
            .expect("walked");
        assert!(walked);

        let track1 = root.path().join("周杰倫/魔杰座/01 - 稻香.flac");
        let track2_name = if track2_busy {
            "02 - Give Me the Time of a Song.flac"
        } else {
            "02 - 給我一首歌的時間.flac"
        };
        let track2 = root.path().join("周杰倫/魔杰座").join(track2_name);
        assert!(track1.exists(), "track 1 missing at {}", track1.display());
        assert!(track2.exists(), "track 2 missing at {}", track2.display());

        for file in [&track1, &track2] {
            let p = file.to_string_lossy();
            assert_eq!(vorbis(&p, "ALBUM").as_deref(), Some("魔杰座"), "{p}");
            assert_eq!(vorbis(&p, "ALBUMARTIST").as_deref(), Some("周杰倫"), "{p}");
            assert_eq!(vorbis(&p, "ALBUMSORT").as_deref(), Some("Capricorn"), "{p}");
            assert_eq!(vorbis(&p, "ALBUMARTISTSORT").as_deref(), Some("Chou, Jay"), "{p}");
        }

        let mapped = library.mappings_in_their_own_language();
        assert_eq!(mapped.len(), 2, "expected 2 mappings: {mapped:?}");
        for item in &mapped {
            let names = item.catalog_names.as_ref().expect("catalog names kept");
            assert_eq!(names.album, "Capricorn");
            assert_eq!(names.album_artist, "Jay Chou");
            assert_eq!(names.album_artist_sort, "Chou, Jay");
        }
    }
}
