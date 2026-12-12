//! The album a download joins when no album folder holds it: a library song of the same album,
//! or a file placed lately that the library does not list yet. The files are real files in a temp
//! folder, tagged as each case needs, and the library is a list of rows over them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use octo_core::common::clock::Clock;
use octo_core::settings::{AppSettings, DownloadMode, FolderStructure, StorageMode, SubsonicSettings};
use octo_core::tagging::{AlbumGrouping, AlbumTagContext};
use octo_media::audio::Loudness;
use octo_media::tags::tag_writer_extras::set_or_clear_text;
use octo_media::tags::{TagFields, TagFile};
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use super::library_sibling::{FileOfRow, matches_album};
use super::tagging::{AlbumSiblingFile, keep_copied_artist};
use super::test_support::{Harness, build, catalog};
use super::*;
use crate::services::common::album_identity::{
    AlbumIdentity, LayoutTags, Shown, find_album_folder, read_layout_tags,
};
use crate::services::common::recent_placements::{
    IN_TOTAL, PER_GROUP, Placed, PlacedScope, RecentPlacements,
};
use crate::services::common::test_fakes::FakeMetadata;
use crate::services::family::ScopeResolver;
use crate::services::family::library_index::scope_for_tests;
use crate::services::i_download_service::{HeldEnd, IDownloadService};
use crate::services::i_music_metadata_service::IMusicMetadataService;
use crate::services::library::ReplacementHandoff;
use crate::services::library::library_snapshot::LibrarySnapshot;
use crate::services::library::quality_upgrade_worker::LibrarySongRow;
use crate::services::lidarr::HeldPlacement;
use crate::services::test_support::mp3;

// ---- the rig ------------------------------------------------------------------------------

/// What one library file is tagged with.
#[derive(Clone, Default)]
struct Tags<'a> {
    artist: &'a str,
    album: &'a str,
    album_artist: Option<&'a str>,
    year: u32,
    release_type: Option<&'a str>,
    release_group: Option<&'a str>,
    /// The album id (MusicBrainz release id) its tags carry.
    release_id: Option<&'a str>,
    release_date: Option<&'a str>,
    label: Option<&'a str>,
    barcode: Option<&'a str>,
}

/// An MP3 at `path`, tagged with `tags`.
fn tagged(path: &Path, title: &str, track: u32, tags: &Tags) {
    std::fs::create_dir_all(path.parent().expect("a folder")).expect("folders");
    std::fs::write(path, mp3()).expect("written");
    let mut file = TagFile::open(path).expect("an audio file");
    file.set_title(Some(title));
    file.set_album(Some(tags.album));
    file.set_performers(&[tags.artist.to_string()]);
    if let Some(album_artist) = tags.album_artist {
        file.set_album_artists(&[album_artist.to_string()]);
    }
    file.set_year(tags.year);
    file.set_track(track);
    file.set_music_brainz_release_group_id(tags.release_group);
    for (field, value) in [
        (TagFields::RELEASE_TYPE, tags.release_type),
        (TagFields::ALBUM_ID, tags.release_id),
        (TagFields::RELEASE_DATE, tags.release_date),
        (TagFields::LABEL, tags.label),
        (TagFields::BARCODE, tags.barcode),
    ] {
        if value.is_some() {
            set_or_clear_text(&mut file, field, value);
        }
    }
    file.save_fixture().expect("saved");
}

fn preset(structure: FolderStructure) -> SubsonicSettings {
    SubsonicSettings {
        folder_structure: structure,
        download_mode: DownloadMode::Track,
        storage_mode: StorageMode::Permanent,
        ..Default::default()
    }
}

fn custom(template: &str) -> SubsonicSettings {
    SubsonicSettings {
        folder_template: template.to_string(),
        ..preset(FolderStructure::Custom)
    }
}

fn settings_of(subsonic: SubsonicSettings) -> AppSettings {
    AppSettings {
        subsonic,
        ..Default::default()
    }
}

/// The Flat layout: no folder holds an album, so the folder route has nothing to look in.
fn flat() -> AppSettings {
    settings_of(preset(FolderStructure::Flat))
}

fn slashed(path: &str) -> String {
    path.replace('\\', "/")
}

/// The members a scope is for.
fn members(names: &[&str]) -> PlacedScope {
    let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
    PlacedScope::of(Some(&names))
}

/// A song as a download asks for it, with an album's year and kind when it has a year.
fn song(artist: &str, album: &str, title: &str, year: Option<i32>) -> Song {
    Song {
        artist: artist.into(),
        title: title.into(),
        album: album.into(),
        track: Some(1),
        year,
        release_type: year.map(|_| "album".to_string()),
        ..Default::default()
    }
}

/// What the song was asked for under: its own names.
fn asked(song: &Song) -> RequestedIdentity {
    RequestedIdentity::new(&song.artist, &song.title, &song.album, song.track)
}

/// The song's album key and album artist key, as a placement's hints keep them.
fn hints(song: &Song) -> (String, String) {
    let identity = AlbumIdentity::of_song(&BaseDownloadService::layout_values(song, &asked(song), false));
    (identity.album, identity.album_artist)
}

/// A library of rows, as one read of the library server answers it.
fn snapshot_of(rows: Vec<LibrarySongRow>, family: Option<ScopeResolver>) -> LibrarySnapshot {
    let snapshot = LibrarySnapshot::with(
        Arc::new(move |start, _| {
            let page = if start == 0 { rows.clone() } else { Vec::new() };
            let count = page.len();
            Box::pin(async move { Some((page, count)) })
        }),
        Clock::system(),
    );
    match family {
        Some(scope) => snapshot.with_scope(scope),
        None => snapshot,
    }
}

struct Rig {
    dir: TempDir,
    config: TempDir,
    harness: Harness,
    recent: Arc<RecentPlacements>,
    /// The file each library row is.
    files: Arc<Mutex<HashMap<String, String>>>,
}

impl Rig {
    fn new(settings: AppSettings) -> Rig {
        Self::with(settings, None)
    }

    fn with(settings: AppSettings, metadata: Option<Arc<FakeMetadata>>) -> Rig {
        let dir = tempfile::tempdir().expect("a temp dir");
        let config = tempfile::tempdir().expect("a temp dir");
        let recent = Arc::new(RecentPlacements::new(Some(
            config.path().join("recent-placements.json"),
        )));
        let harness = build(
            dir.path(),
            settings,
            None,
            metadata.map(|metadata| metadata as Arc<dyn IMusicMetadataService>),
            DownloadServices {
                recent_placements: Some(Arc::clone(&recent)),
                ..Default::default()
            },
        );
        Rig {
            dir,
            config,
            harness,
            recent,
            files: Arc::default(),
        }
    }

    fn at(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    /// An album in the library at `library`'s root: each of `titles` a file tagged with `tags`
    /// in `folder`, and a row of the library list for it. `id` is the library server's album id.
    fn album_in(
        &self,
        library: &str,
        folder: &str,
        id: &str,
        tags: &Tags,
        titles: &[&str],
    ) -> Vec<LibrarySongRow> {
        titles
            .iter()
            .enumerate()
            .map(|(index, title)| {
                let relative = format!("{folder}/{:02} - {title}.mp3", index + 1);
                let path = self.at(&relative);
                tagged(&path, title, index as u32 + 1, tags);
                let row_id = format!("{id}-{}", index + 1);
                self.files
                    .lock()
                    .insert(row_id.clone(), path.to_string_lossy().into_owned());
                LibrarySongRow {
                    id: row_id,
                    path: relative,
                    library_path: Some(library.to_string()),
                    size: std::fs::metadata(&path).map_or(0, |meta| meta.len() as i64),
                    suffix: "mp3".into(),
                    bit_rate: 320,
                    title: title.to_string(),
                    artist: tags.artist.into(),
                    album: Some(tags.album.into()),
                    album_id: Some(id.into()),
                    album_artist: tags.album_artist.map(str::to_string),
                    year: Some(tags.year as i32).filter(|year| *year > 0),
                    release_id: tags.release_id.map(str::to_string),
                    release_group_id: tags.release_group.map(str::to_string),
                    ..Default::default()
                }
            })
            .collect()
    }

    /// An album of the shared library.
    fn album(&self, folder: &str, id: &str, tags: &Tags, titles: &[&str]) -> Vec<LibrarySongRow> {
        self.album_in(&self.dir.path().to_string_lossy(), folder, id, tags, titles)
    }

    /// The library's three Weezer albums of one name, the blue (1994), the green (2001) and the
    /// red (2008), of the colors asked for.
    fn weezer(&self, colors: &[&str]) -> Vec<LibrarySongRow> {
        let mut rows = Vec::new();
        for color in colors {
            let (year, id) = match *color {
                "blue" => (1994, BLUE),
                "green" => (2001, GREEN),
                _ => (2008, RED),
            };
            rows.extend(self.album(
                &format!("Weezer/Weezer ({color})"),
                &format!("weezer-{color}"),
                &Tags {
                    artist: "Weezer",
                    album: "Weezer",
                    album_artist: Some("Weezer"),
                    year,
                    release_type: Some("album"),
                    release_id: Some(id),
                    ..Tags::default()
                },
                &["Buddy Holly", "Say It Ain't So"],
            ));
        }
        rows
    }

    fn file_of_row(&self) -> FileOfRow {
        let files = Arc::clone(&self.files);
        Arc::new(move |row| files.lock().get(&row.id).cloned())
    }

    /// Hands the service this library, read once so the copy is there.
    async fn open(&self, snapshot: LibrarySnapshot) -> Arc<LibrarySnapshot> {
        let snapshot = Arc::new(snapshot);
        snapshot.current().await.expect("the library reads");
        self.use_library(&snapshot);
        snapshot
    }

    /// Hands the service a library whatever its copy is.
    fn use_library(&self, snapshot: &Arc<LibrarySnapshot>) {
        self.harness
            .service
            .set_library_files(Arc::clone(snapshot), self.file_of_row());
    }

    /// A file a source delivered, outside the library's folders.
    fn landed(&self) -> String {
        let dir = self.at("peer");
        std::fs::create_dir_all(&dir).expect("made");
        let path = dir.join(format!("{}.mp3", uuid::Uuid::new_v4().simple()));
        std::fs::write(&path, mp3()).expect("written");
        path.to_string_lossy().into_owned()
    }

    /// The download's layout and root, read as a download for the library reads them.
    fn placed_for(&self, requested: &RequestedIdentity, scope: PlacedScope, library_route: bool) {
        let placing = Placing {
            scope,
            library_route,
            ..self.harness.service.placing_for(None)
        };
        let _ = requested.placing.set(placing);
    }

    /// Identifies `song` as a download for `scope`'s library.
    async fn identify(&self, song: &mut Song, scope: PlacedScope, album: Option<&AlbumTagContext<Loudness>>) {
        let requested = asked(song);
        self.placed_for(&requested, scope, true);
        let landed = self.landed();
        self.harness
            .service
            .identify(song, &requested, &landed, album)
            .await;
    }

    /// Whether the song joined an album of the library or a file placed lately.
    fn joined(song: &Song) -> bool {
        song.library_pin.is_some()
    }
}

const BLUE: &str = "0000b1e0-0000-4000-8000-000000000001";
const GREEN: &str = "0000673e-0000-4000-8000-000000000002";
const RED: &str = "00000ed0-0000-4000-8000-000000000003";

/// The release id the song's tags will be written with for the album it joined.
fn joined_release(song: &Song) -> Option<&str> {
    song.joins_album
        .as_ref()
        .and_then(|grouping| grouping.album_id.as_deref())
}

// ---- the library's album, its spelling and its grouping -----------------------------------------

/// A single filed flat has no album folder to join. The library's album of the same name is
/// found, and the song takes the album's and the artist's own spelling (no release id, date or
/// version to copy, so only the spelling is left to give). Without the library route the song
/// keeps "Sgt Pepper's" and the library server shows two albums.
#[tokio::test]
async fn a_flat_single_joins_the_library_album_with_its_exact_spelling() {
    let rig = Rig::new(flat());
    let rows = rig.album(
        "The Beatles/Sgt. Pepper's",
        "pepper",
        &Tags {
            artist: "The Beatles",
            album: "Sgt. Pepper's",
            album_artist: Some("The Beatles"),
            year: 1967,
            release_type: Some("album"),
            ..Tags::default()
        },
        &["Lovely Rita", "Fixing a Hole"],
    );
    rig.open(snapshot_of(rows, None)).await;
    let mut song = song("The Beatles", "Sgt Pepper's", "Getting Better", Some(1967));
    song.album_artist = Some("the beatles".into());

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert_eq!(song.album, "Sgt. Pepper's");
    assert_eq!(song.album_artist.as_deref(), Some("The Beatles"));
    assert_eq!(song.joins_album, None, "no release id, date or version to copy");
    assert!(Rig::joined(&song));
}

/// The twin: the same song with no library handed to the service keeps its own spelling. The
/// slot is empty, so the library route is off and the folder route is all there is.
#[tokio::test]
async fn with_no_library_the_song_keeps_its_own_spelling() {
    let rig = Rig::new(flat());
    rig.album(
        "The Beatles/Sgt. Pepper's",
        "pepper",
        &Tags {
            artist: "The Beatles",
            album: "Sgt. Pepper's",
            album_artist: Some("The Beatles"),
            year: 1967,
            release_type: Some("album"),
            ..Tags::default()
        },
        &["Lovely Rita"],
    );
    let mut song = song("The Beatles", "Sgt Pepper's", "Getting Better", Some(1967));

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert!(!rig.harness.service.has_library_sources());
    assert_eq!(song.album, "Sgt Pepper's");
    assert!(!Rig::joined(&song));
}

/// A download that is no new song of the library (a fetch ahead, a cache fill, a replacement)
/// never looks at the library, though the service has one.
#[tokio::test]
async fn a_download_that_is_no_new_song_of_the_library_never_looks_there() {
    let rig = Rig::new(flat());
    let rows = rig.album(
        "The Beatles/Sgt. Pepper's",
        "pepper",
        &Tags {
            artist: "The Beatles",
            album: "Sgt. Pepper's",
            album_artist: Some("The Beatles"),
            year: 1967,
            release_type: Some("album"),
            ..Tags::default()
        },
        &["Lovely Rita"],
    );
    rig.open(snapshot_of(rows, None)).await;
    let mut song = song("The Beatles", "Sgt Pepper's", "Getting Better", Some(1967));
    let requested = asked(&song);
    rig.placed_for(&requested, PlacedScope::Shared, false);
    let landed = rig.landed();

    rig.harness
        .service
        .identify(&mut song, &requested, &landed, None)
        .await;

    assert_eq!(song.album, "Sgt Pepper's");
    assert!(!Rig::joined(&song));
}

/// An album with a release id, a date and a version gives them all, as the folder route does
/// today: the library server then groups the new song with the album's own.
#[tokio::test]
async fn a_single_takes_the_grouping_of_the_library_album() {
    let rig = Rig::new(flat());
    let rows = rig.album(
        "The Beatles/Abbey Road",
        "abbey",
        &Tags {
            artist: "The Beatles",
            album: "Abbey Road",
            album_artist: Some("The Beatles"),
            year: 1969,
            release_type: Some("album"),
            release_id: Some("0000abbe-0000-4000-8000-0000000000aa"),
            release_date: Some("1969-09-26"),
            ..Tags::default()
        },
        &["Something", "Octopus's Garden"],
    );
    rig.open(snapshot_of(rows, None)).await;
    let mut song = song("The Beatles", "Abbey Road", "Come Together", Some(1969));

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert_eq!(
        song.joins_album,
        Some(AlbumGrouping::new(
            Some("0000abbe-0000-4000-8000-0000000000aa".into()),
            Some("1969-09-26".into()),
            None
        ))
    );
}

// ---- namesakes: Weezer's three albums of one name ---------------------------------------------------

/// Blue, green and red are all "Weezer" by Weezer. A single of the green one (2001) joins the
/// green album and no other. Without the pre-filter the three are weak candidates and a single
/// year would join none, or the first.
#[tokio::test]
async fn a_green_single_joins_only_the_green_album() {
    let rig = Rig::new(flat());
    let rows = rig.weezer(&["blue", "green", "red"]);
    rig.open(snapshot_of(rows, None)).await;
    let mut song = song("Weezer", "Weezer", "Island in the Sun", Some(2001));

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert_eq!(joined_release(&song), Some(GREEN));
}

/// Only the blue album (1994) is in the library: a green single (2001) joins nothing. Without
/// the pre-filter a lone namesake would be taken for it, as the folder route takes one.
#[tokio::test]
async fn with_only_the_blue_album_present_a_green_single_joins_none() {
    let rig = Rig::new(flat());
    let rows = rig.weezer(&["blue"]);
    rig.open(snapshot_of(rows, None)).await;
    let mut song = song("Weezer", "Weezer", "Island in the Sun", Some(2001));

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert_eq!(joined_release(&song), None);
    assert!(!Rig::joined(&song));
}

/// The twin: the same lone blue album is the blue single's.
#[tokio::test]
async fn with_only_the_blue_album_present_a_blue_single_joins_it() {
    let rig = Rig::new(flat());
    let rows = rig.weezer(&["blue"]);
    rig.open(snapshot_of(rows, None)).await;
    let mut song = song("Weezer", "Weezer", "Buddy Holly", Some(1994));

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert_eq!(joined_release(&song), Some(BLUE));
}

/// A song with no year and no type (nothing that tells namesakes apart) joins no namesake, even
/// the only one.
#[tokio::test]
async fn a_song_with_no_year_joins_no_namesake() {
    let rig = Rig::new(flat());
    let rows = rig.weezer(&["blue"]);
    rig.open(snapshot_of(rows, None)).await;
    let mut song = song("Weezer", "Weezer", "Buddy Holly", None);

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert!(!Rig::joined(&song));
    assert_eq!(joined_release(&song), None);
}

/// A song that has a type but a year no album carries joins none: each of the year and the type
/// the song has must be the album's.
#[tokio::test]
async fn a_year_the_album_does_not_have_is_not_made_up_for_by_the_type() {
    let rig = Rig::new(flat());
    let rows = rig.weezer(&["blue"]);
    rig.open(snapshot_of(rows, None)).await;
    let mut song = song("Weezer", "Weezer", "Island in the Sun", Some(2001));
    song.release_type = Some("album".into());

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert!(!Rig::joined(&song), "the type matches, the year does not");
}

/// Where the two routes' rules coincide they agree: the green single's folder is the green
/// album's by the folder route, and its album is the green one by the library route.
#[tokio::test]
async fn the_library_route_agrees_with_the_folder_route_where_their_rules_coincide() {
    let rig = Rig::new(flat());
    let rows = rig.weezer(&["blue", "green", "red"]);
    rig.open(snapshot_of(rows, None)).await;
    let mut song = song("Weezer", "Weezer", "Island in the Sun", Some(2001));
    let identity = AlbumIdentity::of_song(&BaseDownloadService::layout_values(&song, &asked(&song), false));

    let folder = find_album_folder(
        &rig.at("Weezer"),
        &identity,
        Shown {
            year: true,
            album_type: true,
        },
        None,
    );
    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert_eq!(folder.as_deref(), Some("Weezer (green)"));
    assert_eq!(joined_release(&song), Some(GREEN));
}

/// The deliberate difference: a song of no year, joining the one namesake folder there is, is
/// that folder's by the folder route, and joins nothing by the library route, which holds
/// namesakes the folders of one artist never do.
#[tokio::test]
async fn the_folder_route_takes_a_lone_namesake_the_library_route_refuses() {
    let rig = Rig::new(flat());
    let rows = rig.weezer(&["blue"]);
    rig.open(snapshot_of(rows, None)).await;
    let mut song = song("Weezer", "Weezer", "Buddy Holly", None);
    let identity = AlbumIdentity::of_song(&BaseDownloadService::layout_values(&song, &asked(&song), false));

    let folder = find_album_folder(
        &rig.at("Weezer"),
        &identity,
        Shown {
            year: true,
            album_type: true,
        },
        None,
    );
    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert_eq!(
        folder.as_deref(),
        Some("Weezer (blue)"),
        "the folder route's rule"
    );
    assert!(!Rig::joined(&song), "the library route's rule");
}

// ---- scope ----------------------------------------------------------------------------------------

fn mezzanine<'a>() -> Tags<'a> {
    Tags {
        artist: "Massive Attack",
        album: "Mezzanine",
        album_artist: Some("Massive Attack"),
        year: 1998,
        release_type: Some("album"),
        ..Tags::default()
    }
}

/// A member's own library album is the library of nobody else: the shared download, another
/// member's and a set of members' joins none of it, and the member's own download joins it.
#[tokio::test]
async fn a_download_joins_only_an_album_its_scope_sees() {
    let rig = Rig::new(flat());
    let rows = rig.album_in(
        "/members/sam",
        "members/sam/Mezzanine",
        "sam-mezz",
        &mezzanine(),
        &["Angel", "Risingson"],
    );
    let scope = scope_for_tests(true, &[("alex", 3), ("sam", 4)]);
    rig.open(snapshot_of(rows, Some(scope))).await;

    assert!(
        !mezzanine_joins(&rig, PlacedScope::Shared).await,
        "not the shared library's"
    );
    assert!(
        !mezzanine_joins(&rig, members(&["alex"])).await,
        "not another member's"
    );
    assert!(
        !mezzanine_joins(&rig, members(&["alex", "sam"])).await,
        "a set of members sees no member's album"
    );
    assert!(mezzanine_joins(&rig, members(&["sam"])).await, "the member's own");
}

/// Whether a download of a Mezzanine track for `scope` joins an album.
async fn mezzanine_joins(rig: &Rig, scope: PlacedScope) -> bool {
    let mut song = song("Massive Attack", "Mezzanine", "Teardrop", Some(1998));
    rig.identify(&mut song, scope, None).await;
    Rig::joined(&song)
}

/// The shared library's album is the shared download's, and not a member's own album of the
/// same name.
#[tokio::test]
async fn the_shared_download_joins_the_shared_album_of_a_name_a_member_also_has() {
    let rig = Rig::new(flat());
    let mut rows = rig.album(
        "Massive Attack/Mezzanine",
        "shared-mezz",
        &Tags {
            release_id: Some("0000a11a-0000-4000-8000-00000000000a"),
            ..mezzanine()
        },
        &["Angel"],
    );
    rows.extend(rig.album_in(
        "/members/sam",
        "members/sam/Mezzanine",
        "sam-mezz",
        &Tags {
            release_id: Some("0000b22b-0000-4000-8000-00000000000b"),
            ..mezzanine()
        },
        &["Risingson"],
    ));
    rig.open(snapshot_of(rows, Some(scope_for_tests(true, &[("sam", 4)]))))
        .await;

    let mut shared = song("Massive Attack", "Mezzanine", "Teardrop", Some(1998));
    rig.identify(&mut shared, PlacedScope::Shared, None).await;
    let mut own = song("Massive Attack", "Mezzanine", "Teardrop", Some(1998));
    rig.identify(&mut own, members(&["sam"]), None).await;

    assert_eq!(
        joined_release(&shared),
        Some("0000a11a-0000-4000-8000-00000000000a")
    );
    assert_eq!(joined_release(&own), Some("0000b22b-0000-4000-8000-00000000000b"));
}

/// A file placed for a set of members is joined only by a download for exactly that set.
#[tokio::test]
async fn a_file_placed_for_a_set_of_members_is_joined_by_that_set_alone() {
    let rig = Rig::new(flat());
    let placed = rig.at("members/set/Mezzanine/01 - Angel.mp3");
    tagged(&placed, "Angel", 1, &mezzanine());
    let sample = song("Massive Attack", "Mezzanine", "Teardrop", Some(1998));
    let (album, artist) = hints(&sample);
    rig.recent.note(Placed::new(
        &placed.to_string_lossy(),
        &members(&["sam", "alex"]),
        &album,
        &artist,
        None,
    ));

    let mut set = sample.clone();
    rig.use_library(&Arc::new(snapshot_of(Vec::new(), None)));
    rig.identify(&mut set, members(&["alex", "sam"]), None).await;
    let mut one = sample.clone();
    rig.identify(&mut one, members(&["sam"]), None).await;
    let mut shared = sample.clone();
    rig.identify(&mut shared, PlacedScope::Shared, None).await;

    assert!(Rig::joined(&set));
    assert!(!Rig::joined(&one));
    assert!(!Rig::joined(&shared));
}

/// The placements outlive a restart: a store read again from its file gives the same placements
/// for the same scope, and a service built over it joins them.
#[tokio::test]
async fn placements_survive_a_restart() {
    let rig = Rig::new(flat());
    let placed = rig.at("Pepper/01 - Lovely Rita.mp3");
    tagged(
        &placed,
        "Lovely Rita",
        1,
        &Tags {
            artist: "The Beatles",
            album: "Sgt. Pepper's",
            album_artist: Some("The Beatles"),
            year: 1967,
            release_type: Some("album"),
            ..Tags::default()
        },
    );
    let sample = song("The Beatles", "Sgt Pepper's", "Getting Better", Some(1967));
    let (album, artist) = hints(&sample);
    rig.recent.note(Placed::new(
        &placed.to_string_lossy(),
        &members(&["sam"]),
        &album,
        &artist,
        None,
    ));
    rig.recent.flush();

    let reloaded = Arc::new(RecentPlacements::new(Some(
        rig.config.path().join("recent-placements.json"),
    )));
    let after = build(
        rig.dir.path(),
        flat(),
        None,
        None,
        DownloadServices {
            recent_placements: Some(Arc::clone(&reloaded)),
            ..Default::default()
        },
    );
    let library = Arc::new(snapshot_of(Vec::new(), None));
    after
        .service
        .set_library_files(library, Arc::new(|_: &LibrarySongRow| None));
    let mut own = sample.clone();
    let requested = asked(&own);
    let _ = requested.placing.set(Placing {
        scope: members(&["sam"]),
        library_route: true,
        ..after.service.placing_for(None)
    });
    let landed = rig.landed();
    after.service.identify(&mut own, &requested, &landed, None).await;

    assert_eq!(reloaded.of(&members(&["sam"]), &album, &artist).len(), 1);
    assert!(reloaded.of(&PlacedScope::Shared, &album, &artist).is_empty());
    assert_eq!(own.album, "Sgt. Pepper's", "joined across the restart");
}

// ---- placements: noted, dropped, kept to a few -------------------------------------------------------

/// A whole download notes the file it placed, for the scope it landed in. Without the note the
/// next single of the album sees no album until the library has scanned the first.
#[tokio::test]
async fn a_download_notes_the_file_it_placed() {
    let first = Song {
        external_provider: Some("test".into()),
        external_id: Some("1".into()),
        year: Some(1977),
        ..song("Fleetwood Mac", "Rumours", "Dreams", Some(1977))
    };
    let rig = Rig::with(flat(), Some(catalog(vec![("1", first.clone())])));
    let peer = rig.at("peer");
    rig.harness.backend.land(move |_, _| {
        std::fs::create_dir_all(&peer).expect("made");
        let path = peer.join("dreams.mp3");
        std::fs::write(&path, mp3()).expect("written");
        path.to_string_lossy().into_owned()
    });

    let path = rig
        .harness
        .service
        .download_song("test", "1", &CancellationToken::new())
        .await
        .expect("downloaded");

    let (album, artist) = hints(&first);
    let noted = rig.recent.of(&PlacedScope::Shared, &album, &artist);
    assert_eq!(noted.len(), 1, "{noted:?}");
    assert_eq!(slashed(&noted[0].path), slashed(&path));
    assert!(noted[0].members.is_empty());
}

/// A file a Lidarr follow held and placed later is noted too.
#[tokio::test]
async fn a_held_file_placed_later_is_noted() {
    let rig = Rig::new(flat());
    let held_path = rig.at(".octo-incoming/held/lidarr-follow-test_1/hey.mp3");
    std::fs::create_dir_all(held_path.parent().expect("a folder")).expect("made");
    std::fs::write(&held_path, mp3()).expect("written");
    let wanted = song("Pink Floyd", "The Wall", "Hey You", Some(1979));
    let held = HeldPlacement {
        song: "test:1".into(),
        held_path: held_path.to_string_lossy().into_owned(),
        target: String::new(),
        kept: false,
        follows: Vec::new(),
        users: Vec::new(),
        proven_for: Vec::new(),
        values: Some(BaseDownloadService::layout_values(
            &wanted,
            &asked(&wanted),
            false,
        )),
        root: String::new(),
        ..Default::default()
    };

    let HeldEnd::Placed(placed) = rig.harness.service.place_held_file(&held).await else {
        panic!("the held file was not placed");
    };

    let (album, artist) = hints(&wanted);
    let noted = rig.recent.of(&PlacedScope::Shared, &album, &artist);
    assert_eq!(noted.len(), 1, "{noted:?}");
    assert_eq!(slashed(&noted[0].path), slashed(&placed));
}

/// Track `track` of Cannons' "Everything Glows", as a Lidarr follow held it: tagged with
/// `release_id`, the release id identify left it, and filed by the Organized layout.
fn held_track(rig: &Rig, track: u32, title: &str, release_id: Option<&str>) -> HeldPlacement {
    let wanted = Song {
        track: Some(track as _),
        ..song("Cannons", "Everything Glows", title, Some(2026))
    };
    let held_path = rig.at(&format!(
        ".octo-incoming/held/lidarr-follow-test_{track}/{title}.mp3"
    ));
    tagged(
        &held_path,
        title,
        track,
        &Tags {
            artist: "Cannons",
            album: "Everything Glows",
            album_artist: Some("Cannons"),
            year: 2026,
            release_type: Some("album"),
            release_id,
            ..Tags::default()
        },
    );
    HeldPlacement {
        song: format!("test:{track}"),
        held_path: held_path.to_string_lossy().into_owned(),
        values: Some(BaseDownloadService::layout_values(
            &wanted,
            &asked(&wanted),
            false,
        )),
        ..Default::default()
    }
}

/// Places the held file and reads the release id it carries where it landed.
async fn placed_release_id(rig: &Rig, held: &HeldPlacement) -> Option<String> {
    let HeldEnd::Placed(placed) = rig.harness.service.place_held_file(held).await else {
        panic!("the held file was not placed");
    };
    AlbumSiblingFile::read(&placed).album_id().map(str::to_string)
}

/// An album's held files go into its folder one after another when the follow ends. The last
/// one was tagged while the files beside it were held too, so it found no album to join and
/// carries no release id. Placed beside the album's files, it takes theirs, and the library
/// server shows one album rather than two.
#[tokio::test]
async fn a_held_file_placed_beside_its_albums_files_takes_their_release_id() {
    let rig = Rig::new(settings_of(preset(FolderStructure::Organized)));
    let first = held_track(&rig, 1, "All I Need", Some(BLUE));
    let last = held_track(&rig, 11, "Take Me to Tokyo", None);

    assert_eq!(placed_release_id(&rig, &first).await.as_deref(), Some(BLUE));
    assert_eq!(placed_release_id(&rig, &last).await.as_deref(), Some(BLUE));
}

/// A held file that carries a release id its album folder's files lack gives it up, as a
/// download joining that folder would: the album keeps one grouping.
#[tokio::test]
async fn a_held_file_placed_beside_files_with_no_release_id_gives_up_its_own() {
    let rig = Rig::new(settings_of(preset(FolderStructure::Organized)));
    let first = held_track(&rig, 1, "All I Need", None);
    let last = held_track(&rig, 11, "Take Me to Tokyo", Some(BLUE));

    assert_eq!(placed_release_id(&rig, &first).await, None);
    assert_eq!(placed_release_id(&rig, &last).await, None);
}

/// A held file that makes its album's folder has nothing to join and keeps what it carries.
#[tokio::test]
async fn a_held_file_that_makes_its_album_folder_keeps_its_release_id() {
    let rig = Rig::new(settings_of(preset(FolderStructure::Organized)));
    let only = held_track(&rig, 1, "All I Need", Some(BLUE));

    assert_eq!(placed_release_id(&rig, &only).await.as_deref(), Some(BLUE));
}

/// A replacement that moves in is noted where it landed.
#[tokio::test]
async fn a_replacement_is_noted_where_it_landed() {
    let rig = Rig::new(settings_of(preset(FolderStructure::Organized)));
    let original = rig.at("Massive Attack/Mezzanine/03 - Teardrop.mp3");
    tagged(&original, "Teardrop", 3, &mezzanine());
    let upload = rig.at("peer/upload.flac");
    std::fs::create_dir_all(rig.at("peer")).expect("made");
    std::fs::write(&upload, crate::services::test_support::flac()).expect("written");
    let staged = rig
        .harness
        .service
        .stage_replacement(&upload.to_string_lossy())
        .expect("staged")
        .path;
    let wanted = song("Massive Attack", "Mezzanine", "Teardrop", Some(1998));
    let handoff = ReplacementHandoff::new(
        original.to_string_lossy().into_owned(),
        octo_media::tags::KeptIdentityTags::read(&original, None).expect("an identity"),
        Arc::new(|_| async { None }.boxed()),
        None,
    );

    let placed = rig
        .harness
        .service
        .reveal_replacement(&wanted, &asked(&wanted), &staged, &handoff)
        .await
        .expect("revealed");

    let (album, artist) = hints(&wanted);
    let noted = rig.recent.of(&PlacedScope::Shared, &album, &artist);
    assert_eq!(noted.len(), 1, "{noted:?}");
    assert_eq!(slashed(&noted[0].path), slashed(&placed.path));
}

fn placement(path: &str, album: &str, album_id: Option<&str>) -> Placed {
    Placed::new(path, &PlacedScope::Shared, album, "weezer", album_id)
}

/// Eight placements are kept for an album, the newest, and they come back newest first.
#[test]
fn eight_placements_are_kept_for_an_album_the_newest() {
    let recent = RecentPlacements::new(None);
    for number in 0..PER_GROUP + 3 {
        recent.note(placement(&format!("/music/a{number}.mp3"), "weezer", None));
    }
    recent.note(placement("/music/other.mp3", "pinkerton", None));

    let kept = recent.of(&PlacedScope::Shared, "weezer", "weezer");
    assert_eq!(kept.len(), PER_GROUP);
    assert_eq!(kept[0].path, format!("/music/a{}.mp3", PER_GROUP + 2));
    assert_eq!(kept[PER_GROUP - 1].path, "/music/a3.mp3");
    assert_eq!(
        recent.of(&PlacedScope::Shared, "pinkerton", "weezer").len(),
        1,
        "another album's placement stays"
    );
}

/// The album id a file was written with makes another group, so two albums of one name keep
/// eight each.
#[test]
fn the_written_album_id_makes_another_group() {
    let recent = RecentPlacements::new(None);
    for number in 0..PER_GROUP {
        recent.note(placement(&format!("/music/a{number}.mp3"), "weezer", Some("aaa")));
        recent.note(placement(&format!("/music/b{number}.mp3"), "weezer", Some("bbb")));
    }
    assert_eq!(recent.len(), PER_GROUP * 2);
}

/// Two thousand placements are kept in all, the oldest going first, and a file placed again
/// keeps one place.
#[test]
fn two_thousand_placements_are_kept_in_all() {
    let recent = RecentPlacements::new(None);
    for number in 0..IN_TOTAL + 50 {
        recent.note(placement(
            &format!("/music/{number}.mp3"),
            &format!("album{number}"),
            None,
        ));
    }
    assert_eq!(recent.len(), IN_TOTAL);
    assert!(recent.of(&PlacedScope::Shared, "album0", "weezer").is_empty());
    assert_eq!(recent.of(&PlacedScope::Shared, "album2049", "weezer").len(), 1);
    recent.note(placement("/music/2049.MP3", "album2049", None));
    assert_eq!(
        recent.len(),
        IN_TOTAL,
        "the same file under other capitals is one place"
    );
}

/// A file that does not parse reads as empty and the next save replaces it; a file that cannot
/// be read at all is never written over.
#[test]
fn a_damaged_file_loads_empty_and_an_unreadable_one_is_left_alone() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let damaged = dir.path().join("damaged.json");
    std::fs::write(&damaged, [0xff_u8, 0xfe, 0x00, 0x41]).expect("written");
    let recent = RecentPlacements::new(Some(damaged.clone()));
    assert!(recent.is_empty());
    recent.note(placement("/music/a.mp3", "weezer", None));
    recent.flush();
    assert!(
        std::fs::read_to_string(&damaged)
            .expect("replaced by a whole file")
            .contains("a.mp3")
    );

    let unreadable = dir.path().join("a-folder.json");
    std::fs::create_dir_all(&unreadable).expect("made");
    let recent = RecentPlacements::new(Some(unreadable.clone()));
    recent.note(placement("/music/b.mp3", "weezer", None));
    recent.flush();
    assert!(unreadable.is_dir(), "never written over");
    assert_eq!(recent.len(), 1, "kept in memory");
}

/// A placed file joins when the library does not list it, and is forgotten once a library row
/// resolves to it. Without the drop a placed file would be taken for an album of its own beside
/// the library's, and the song would join neither.
#[tokio::test]
async fn a_placed_file_the_library_now_lists_is_forgotten() {
    let rig = Rig::new(flat());
    let rows = rig.weezer(&["green"]);
    rig.open(snapshot_of(rows, None)).await;
    let listed = rig.at("Weezer/Weezer (green)/01 - Buddy Holly.mp3");
    let unlisted = rig.at("Elsewhere/Weezer/03 - Hash Pipe.mp3");
    let tags = Tags {
        artist: "Weezer",
        album: "Weezer",
        album_artist: Some("Weezer"),
        year: 2001,
        release_type: Some("album"),
        release_id: Some(GREEN),
        ..Tags::default()
    };
    tagged(&unlisted, "Hash Pipe", 3, &tags);
    let sample = song("Weezer", "Weezer", "Island in the Sun", Some(2001));
    let (album, artist) = hints(&sample);
    for path in [&listed, &unlisted] {
        rig.recent.note(Placed::new(
            &path.to_string_lossy(),
            &PlacedScope::Shared,
            &album,
            &artist,
            Some(GREEN),
        ));
    }
    let mut song = sample;

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    let kept = rig.recent.of(&PlacedScope::Shared, &album, &artist);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(slashed(&kept[0].path), slashed(&unlisted.to_string_lossy()));
    assert_eq!(
        joined_release(&song),
        Some(GREEN),
        "one album: the library's, with the placed file"
    );
}

/// A placed file that is gone is forgotten the next time it is looked at.
#[tokio::test]
async fn a_placed_file_that_is_gone_is_forgotten() {
    let rig = Rig::new(flat());
    rig.use_library(&Arc::new(snapshot_of(Vec::new(), None)));
    let sample = song("Weezer", "Weezer", "Island in the Sun", Some(2001));
    let (album, artist) = hints(&sample);
    rig.recent.note(Placed::new(
        &rig.at("Gone/01 - Buddy Holly.mp3").to_string_lossy(),
        &PlacedScope::Shared,
        &album,
        &artist,
        None,
    ));
    let mut song = sample;

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert!(rig.recent.of(&PlacedScope::Shared, &album, &artist).is_empty());
    assert!(!Rig::joined(&song));
}

/// A placed file that is the same file as a library row's (a link under another name) is
/// forgotten as the row's own.
#[cfg(unix)]
#[tokio::test]
async fn a_placed_file_that_is_the_same_file_as_a_library_row_is_forgotten() {
    let rig = Rig::new(flat());
    let rows = rig.weezer(&["green"]);
    rig.open(snapshot_of(rows, None)).await;
    let link = rig.at("Links/Buddy Holly.mp3");
    std::fs::create_dir_all(link.parent().expect("a folder")).expect("made");
    std::fs::hard_link(rig.at("Weezer/Weezer (green)/01 - Buddy Holly.mp3"), &link).expect("linked");
    let sample = song("Weezer", "Weezer", "Island in the Sun", Some(2001));
    let (album, artist) = hints(&sample);
    rig.recent.note(Placed::new(
        &link.to_string_lossy(),
        &PlacedScope::Shared,
        &album,
        &artist,
        None,
    ));
    let mut song = sample;

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert!(rig.recent.of(&PlacedScope::Shared, &album, &artist).is_empty());
}

/// With no copy of the library at all, a file placed lately is the album. Never waits for a read.
#[tokio::test]
async fn with_no_copy_of_the_library_a_placed_file_is_the_album() {
    let rig = Rig::new(flat());
    let pending: LibrarySnapshot = LibrarySnapshot::with(
        Arc::new(|_, _| {
            Box::pin(async {
                futures::future::pending::<()>().await;
                None
            })
        }),
        Clock::system(),
    );
    let snapshot = Arc::new(pending);
    rig.use_library(&snapshot);
    rig.harness.service.warm_library();
    let placed = rig.at("Pepper/01 - Lovely Rita.mp3");
    tagged(
        &placed,
        "Lovely Rita",
        1,
        &Tags {
            artist: "The Beatles",
            album: "Sgt. Pepper's",
            album_artist: Some("The Beatles"),
            year: 1967,
            release_type: Some("album"),
            ..Tags::default()
        },
    );
    let sample = song("The Beatles", "Sgt Pepper's", "Getting Better", Some(1967));
    let (album, artist) = hints(&sample);
    rig.recent.note(Placed::new(
        &placed.to_string_lossy(),
        &PlacedScope::Shared,
        &album,
        &artist,
        None,
    ));
    let mut song = sample;

    tokio::time::timeout(
        Duration::from_secs(20),
        rig.identify(&mut song, PlacedScope::Shared, None),
    )
    .await
    .expect("identify never waits for the library");

    assert!(snapshot.latest().is_none());
    assert_eq!(song.album, "Sgt. Pepper's", "the placed file's spelling");
}

// ---- placements and the library's albums ---------------------------------------------------------------

/// A second single placed before the library has scanned the first sees one album, not two: the
/// placed file of the green album joins the library's green album. Without the merge the green
/// album and the placed file are two weak candidates and the song joins none.
#[tokio::test]
async fn a_placed_file_of_a_library_album_is_one_album_with_it() {
    let rig = Rig::new(flat());
    let rows = rig.weezer(&["blue", "green"]);
    rig.open(snapshot_of(rows, None)).await;
    let placed = rig.at("New/Weezer/03 - Hash Pipe.mp3");
    tagged(
        &placed,
        "Hash Pipe",
        3,
        &Tags {
            artist: "Weezer",
            album: "Weezer",
            album_artist: Some("Weezer"),
            year: 2001,
            release_type: Some("album"),
            ..Tags::default()
        },
    );
    let sample = song("Weezer", "Weezer", "Island in the Sun", Some(2001));
    let (album, artist) = hints(&sample);
    rig.recent.note(Placed::new(
        &placed.to_string_lossy(),
        &PlacedScope::Shared,
        &album,
        &artist,
        None,
    ));
    let mut song = sample;

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert_eq!(joined_release(&song), Some(GREEN));
}

/// A placed file that is of two library albums joins neither: it is an album of its own, and
/// the song then sees several. Without the rule it would join the first, and the song would take
/// that album though the placed file does not say which it is of.
#[tokio::test]
async fn a_placed_file_that_matches_two_albums_joins_neither() {
    let rig = Rig::new(flat());
    let weezer = |kind: &'static str| Tags {
        artist: "Weezer",
        album: "Weezer",
        album_artist: Some("Weezer"),
        year: 2001,
        release_type: Some(kind),
        ..Tags::default()
    };
    let mut rows = rig.album("Weezer/Green", "weezer-a", &weezer("album"), &["Hash Pipe"]);
    rows.extend(rig.album("Weezer/Green EP", "weezer-b", &weezer("ep"), &["Photograph"]));
    rig.open(snapshot_of(rows, None)).await;
    let placed = rig.at("New/Weezer/03 - Island in the Sun.mp3");
    tagged(&placed, "Island in the Sun", 3, &weezer("album"));
    let sample = song("Weezer", "Weezer", "Photograph", Some(2001));
    let (album, artist) = hints(&sample);
    rig.recent.note(Placed::new(
        &placed.to_string_lossy(),
        &PlacedScope::Shared,
        &album,
        &artist,
        None,
    ));
    let mut song = sample;

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert!(
        !Rig::joined(&song),
        "the library's green album and the placed file are two albums"
    );
}

/// The twin: with only the one library album it matches, the placed file joins it and the song
/// takes that album.
#[tokio::test]
async fn a_placed_file_that_matches_one_album_joins_it() {
    let rig = Rig::new(flat());
    let weezer = Tags {
        artist: "Weezer",
        album: "Weezer",
        album_artist: Some("Weezer"),
        year: 2001,
        release_type: Some("album"),
        ..Tags::default()
    };
    let rows = rig.album("Weezer/Green", "weezer-a", &weezer, &["Hash Pipe"]);
    rig.open(snapshot_of(rows, None)).await;
    let placed = rig.at("New/Weezer/03 - Island in the Sun.mp3");
    tagged(&placed, "Island in the Sun", 3, &weezer);
    let sample = song("Weezer", "Weezer", "Photograph", Some(2001));
    let (album, artist) = hints(&sample);
    rig.recent.note(Placed::new(
        &placed.to_string_lossy(),
        &PlacedScope::Shared,
        &album,
        &artist,
        None,
    ));
    let mut song = sample;

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert!(Rig::joined(&song));
}

fn identity(album: &str, artist: &str, year: Option<i32>, group: Option<&str>) -> AlbumIdentity {
    AlbumIdentity {
        album: album.into(),
        album_artist: artist.into(),
        release_group: group.map(str::to_string),
        year,
        ..Default::default()
    }
}

/// The match rule of a placed file and an album, case by case.
#[test]
fn a_placed_file_matches_an_album_by_group_id_or_year() {
    let album = identity("weezer", "weezer", Some(2001), Some("g1"));
    let ids = vec!["r1".to_string()];

    // The same release group.
    assert!(matches_album(
        &identity("weezer", "weezer", None, Some("g1")),
        None,
        &album,
        &[]
    ));
    // Another release group is another album, whatever else agrees.
    assert!(!matches_album(
        &identity("weezer", "weezer", Some(2001), Some("g2")),
        Some("r1"),
        &album,
        &ids
    ));
    // The same album id.
    assert!(matches_album(
        &identity("weezer", "weezer", None, None),
        Some("r1"),
        &album,
        &ids
    ));
    // The same year, both having one.
    assert!(matches_album(
        &identity("weezer", "weezer", Some(2001), None),
        None,
        &album,
        &[]
    ));
    // A year against an album that has none matches only by group or id.
    let yearless = identity("weezer", "weezer", None, None);
    assert!(!matches_album(
        &identity("weezer", "weezer", Some(2001), None),
        None,
        &yearless,
        &[]
    ));
    assert!(matches_album(
        &identity("weezer", "weezer", Some(2001), None),
        Some("r1"),
        &yearless,
        &ids
    ));
    // Another year, another album.
    assert!(!matches_album(
        &identity("weezer", "weezer", Some(1994), None),
        None,
        &album,
        &[]
    ));
    // Another album key or album artist is never the album.
    assert!(!matches_album(
        &identity("pinkerton", "weezer", Some(2001), Some("g1")),
        None,
        &album,
        &[]
    ));
    assert!(!matches_album(
        &identity("weezer", "cuomo", Some(2001), Some("g1")),
        None,
        &album,
        &[]
    ));
}

// ---- the library's album and a folder found at placement ----------------------------------------------

/// What the folder route would copy onto a song, for a comparison.
fn carried(song: &Song) -> impl PartialEq + std::fmt::Debug {
    (
        song.album.clone(),
        song.album_artist.clone(),
        song.joins_album.clone(),
        song.year,
        song.label.clone(),
        song.catalog_number.clone(),
        song.barcode.clone(),
        song.total_discs,
        song.music_brainz_release_group_id.clone(),
        song.music_brainz_album_title.clone(),
        song.tag_plan.as_deref().map(|plan| plan.notes.clone()),
    )
}

/// The library's album was copied onto the song, and an album folder is there when the file is
/// placed: the song comes out as if only the folder had been there. Without the saved state the
/// library's barcode and grouping would stay on a song the folder says nothing of them for.
async fn folder_found_at_placement(rehearsal: bool) {
    let mut settings = flat();
    settings.metadata.tag_rehearsal = rehearsal;
    let rig = Rig::new(settings);
    let rows = rig.album(
        "The Beatles/Sgt. Pepper's",
        "pepper",
        &Tags {
            artist: "The Beatles",
            album: "Sgt. Pepper's",
            album_artist: Some("The Beatles"),
            year: 1967,
            release_type: Some("album"),
            release_id: Some("0000beef-0000-4000-8000-0000000000cc"),
            release_date: Some("1967-06-01"),
            label: Some("Parlophone"),
            barcode: Some("5099969944956"),
            ..Tags::default()
        },
        &["Lovely Rita", "Fixing a Hole"],
    );
    rig.open(snapshot_of(rows, None)).await;
    let folder_file = rig.at("Elsewhere/Sgt Pepper's/01 - A Day in the Life.mp3");
    tagged(
        &folder_file,
        "A Day in the Life",
        13,
        &Tags {
            artist: "The Beatles",
            album: "Sgt Pepper's",
            album_artist: Some("THE BEATLES"),
            year: 1967,
            release_type: Some("album"),
            label: Some("EMI"),
            ..Tags::default()
        },
    );
    let folder = AlbumSiblingFile::read(&folder_file.to_string_lossy());

    let mut with_library = song("The Beatles", "Sgt Pepper's", "Getting Better", Some(1967));
    rig.identify(&mut with_library, PlacedScope::Shared, None).await;
    assert!(Rig::joined(&with_library), "the library's album was copied");
    assert_eq!(with_library.album, "Sgt. Pepper's");

    let mut alone = song("The Beatles", "Sgt Pepper's", "Getting Better", Some(1967));
    let requested = asked(&alone);
    rig.placed_for(&requested, PlacedScope::Shared, false);
    let landed = rig.landed();
    rig.harness
        .service
        .identify(&mut alone, &requested, &landed, None)
        .await;
    assert!(!Rig::joined(&alone));

    rig.harness.service.pin_to_folder(&mut with_library, &folder);
    rig.harness.service.pin_to_folder(&mut alone, &folder);

    assert_eq!(carried(&with_library), carried(&alone));
    assert!(with_library.library_pin.is_none(), "used up");
    assert_eq!(
        with_library.joins_album, None,
        "the folder has no grouping to give"
    );
}

#[tokio::test]
async fn a_folder_found_at_placement_gives_a_folder_only_result() {
    folder_found_at_placement(false).await;
}

#[tokio::test]
async fn a_folder_found_at_placement_gives_a_folder_only_result_in_a_rehearsal_too() {
    folder_found_at_placement(true).await;
}

/// With no folder found at placement the library's album stays: nothing puts the song back.
#[tokio::test]
async fn with_no_folder_at_placement_the_librarys_album_stays() {
    let rig = Rig::new(flat());
    let rows = rig.album(
        "The Beatles/Sgt. Pepper's",
        "pepper",
        &Tags {
            artist: "The Beatles",
            album: "Sgt. Pepper's",
            album_artist: Some("The Beatles"),
            year: 1967,
            release_type: Some("album"),
            ..Tags::default()
        },
        &["Lovely Rita"],
    );
    rig.open(snapshot_of(rows, None)).await;
    let mut song = song("The Beatles", "Sgt Pepper's", "Getting Better", Some(1967));
    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert_eq!(song.album, "Sgt. Pepper's");
    assert!(
        song.tag_plan
            .as_deref()
            .is_some_and(|plan| plan.notes.iter().any(|note| note.contains("the library's own"))),
        "{:?}",
        song.tag_plan.as_deref().map(|plan| plan.notes.clone())
    );
}

// ---- an album walk -----------------------------------------------------------------------------------------

/// A track of an album walk takes the library's album only when the library album's release id is
/// the walk's or it has none. Without the rule a walk's tracks would be tagged with a release id
/// of another edition of the album.
async fn walk_joins(library_release: Option<&str>, walk_release: Option<&str>) -> bool {
    let rig = Rig::new(flat());
    let rows = rig.album(
        "Weezer/Green",
        "weezer-green",
        &Tags {
            artist: "Weezer",
            album: "Weezer",
            album_artist: Some("Weezer"),
            year: 2001,
            release_type: Some("album"),
            release_id: library_release,
            ..Tags::default()
        },
        &["Hash Pipe"],
    );
    rig.open(snapshot_of(rows, None)).await;
    let walk: AlbumTagContext<Loudness> = AlbumTagContext::new(Some("1"), "Weezer", Some("Weezer"));
    let mut song = song("Weezer", "Weezer", "Island in the Sun", Some(2001));
    song.music_brainz_release_id = walk_release.map(str::to_string);
    rig.identify(&mut song, PlacedScope::Shared, Some(&walk)).await;
    Rig::joined(&song)
}

#[tokio::test]
async fn a_walk_joins_a_library_album_with_no_release_id() {
    assert!(walk_joins(None, None).await);
    assert!(walk_joins(None, Some("0000aaaa-0000-4000-8000-000000000001")).await);
}

#[tokio::test]
async fn a_walk_joins_a_library_album_of_its_own_release() {
    let release = "0000aaaa-0000-4000-8000-000000000001";
    assert!(walk_joins(Some(release), Some(release)).await);
}

#[tokio::test]
async fn a_walk_joins_no_library_album_of_another_release() {
    assert!(
        !walk_joins(
            Some("0000aaaa-0000-4000-8000-000000000001"),
            Some("0000bbbb-0000-4000-8000-000000000002")
        )
        .await
    );
    assert!(!walk_joins(Some("0000aaaa-0000-4000-8000-000000000001"), None).await);
}

/// The walk's pin has replaced the album artist the song copied: the spelling comes back while the
/// walk's album artist is the same artist, and never over another artist.
#[test]
fn the_copied_album_artist_comes_back_after_a_walks_pin() {
    let mut song = Song {
        album_artist: Some("THE BEATLES".into()),
        ..Default::default()
    };
    keep_copied_artist(&mut song, "The Beatles");
    assert_eq!(song.album_artist.as_deref(), Some("The Beatles"));

    let mut other = Song {
        album_artist: Some("Wings".into()),
        ..Default::default()
    };
    keep_copied_artist(&mut other, "The Beatles");
    assert_eq!(other.album_artist.as_deref(), Some("Wings"));
}

// ---- the layout's names and the tags written -----------------------------------------------------------------

/// The names a layout gives the song when it is placed and the names it gives the file once its
/// tags are written are the same, whatever the layout puts in them: so a layout with `{Year}` and
/// `{Album Artist}` and no album folder never files the song again. The album is the library's,
/// of a reissue's year under the song's release group, and its artist spelled another way.
#[tokio::test]
async fn the_names_are_a_fixed_point_with_the_library_albums_year_and_artist() {
    let layouts = [
        preset(FolderStructure::Flat),
        preset(FolderStructure::ByArtist),
        custom("{Album Artist}/{Year} - {Title}"),
        custom("{Album Artist} - {Year} - {Title}"),
    ];
    for subsonic in layouts {
        let rig = Rig::new(settings_of(subsonic));
        let rows = rig.album(
            "The Beatles/Sgt. Pepper's",
            "pepper",
            &Tags {
                artist: "The Beatles",
                album: "Sgt. Pepper's",
                album_artist: Some("The Beatles"),
                year: 1968,
                release_type: Some("album"),
                release_group: Some("0000a001-0000-4000-8000-0000000000dd"),
                ..Tags::default()
            },
            &["Lovely Rita"],
        );
        rig.open(snapshot_of(rows, None)).await;
        let mut wanted = song("The Beatles", "Sgt Pepper's", "Getting Better", Some(1967));
        wanted.album_artist = Some("the beatles".into());
        wanted.music_brainz_release_group_id = Some("0000a001-0000-4000-8000-0000000000dd".into());
        let requested = asked(&wanted);
        rig.placed_for(&requested, PlacedScope::Shared, true);
        let landed = rig.landed();
        rig.harness
            .service
            .identify(&mut wanted, &requested, &landed, None)
            .await;
        assert!(Rig::joined(&wanted));
        assert_eq!(wanted.year, Some(1968), "the album's year");

        let placed = rig
            .harness
            .service
            .place_in_library(&wanted, &requested, &landed)
            .await;
        rig.harness
            .service
            .write_metadata(&placed.path, &mut wanted)
            .await;

        let layout = rig.harness.service.layout_of(&requested);
        let by_song = layout.render_names(
            &BaseDownloadService::layout_values(&wanted, &requested, rig.harness.service.name_from_match()),
            ".mp3",
        );
        let tags = read_layout_tags(Path::new(&placed.path)).expect("tags");
        let by_tags = layout.render_names(&placement_values(&tags), ".mp3");
        assert_eq!(
            by_song,
            by_tags,
            "{:?}",
            rig.harness.service.layout_of(&requested)
        );
        assert_eq!(placed.failed, None);
    }
}

#[tokio::test]
async fn slow_point_two_rerun_repins_album_facts_to_arrived_sibling() {
    use crate::services::gate::check::{GateCancel, PointOneOutcome, TargetSet};
    use crate::services::gate::gated_fs::Target;
    use crate::services::gate::locks::LocksRef;
    use crate::services::gate::outer_loop::Exit;
    use crate::services::gate::test_kit::TestGate;

    let rig = Rig::new(AppSettings {
        subsonic: preset(FolderStructure::Organized),
        ..Default::default()
    });
    let music_root = rig.dir.path().to_path_buf();
    let pool = tempfile::tempdir().expect("pool temp");
    let tg = TestGate::new(&music_root, pool.path());
    let mut unlocked = tg.mint_unlocked();

    let stale_passes = match tg
        .gate
        .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
        .await
    {
        PointOneOutcome::Pass(pass) => pass.into_passes(),
        other => panic!("expected pass, got {other:?}"),
    };

    let mut wanted = song("The Beatles", "Sgt Pepper's", "Getting Better", Some(1967));
    wanted.album_artist = Some("The Beatles".into());
    wanted.music_brainz_release_group_id = Some("0000a001-0000-4000-8000-0000000000dd".into());
    let requested = asked(&wanted);
    let landed = rig.landed();

    // First attempt sees a stale pass (simulating a close before placement ran).
    tg.checker.set_wait(Target::MusicRoot, "transient drop", false);
    let _ = tg
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await;
    let first = rig
        .harness
        .service
        .place_or_hold_with_pass(
            LocksRef::from_unlocked(&unlocked),
            &stale_passes,
            &wanted,
            &requested,
            &landed,
            None,
            None,
            &[],
        )
        .await;
    assert!(matches!(first, Err(Exit::Stale(Target::MusicRoot))));

    // While waiting for the root to reopen, a sibling track of the same album lands with year 1968.
    tagged(
        &rig.at("The Beatles/Sgt Pepper's/01 - Lovely Rita.mp3"),
        "Lovely Rita",
        1,
        &Tags {
            artist: "The Beatles",
            album_artist: Some("The Beatles"),
            album: "Sgt Pepper's",
            year: 1968,
            release_group: Some("0000a001-0000-4000-8000-0000000000dd"),
            ..Tags::default()
        },
    );

    // Reopen and rerun point 2 with a fresh pass: placement re-pins album facts from the arrived sibling.
    tg.checker.set_pass(Target::MusicRoot);
    let fresh_passes = match tg
        .gate
        .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
        .await
    {
        PointOneOutcome::Pass(pass) => pass.into_passes(),
        other => panic!("expected fresh pass, got {other:?}"),
    };
    let placed = rig
        .harness
        .service
        .place_or_hold_with_pass(
            LocksRef::from_unlocked(&unlocked),
            &fresh_passes,
            &wanted,
            &requested,
            &landed,
            None,
            None,
            &[],
        )
        .await
        .expect("second attempt placed");
    assert_eq!(placed.failed, None);
    let pinned = placed
        .pinned
        .expect("re-run pinned album facts from the sibling that arrived during the wait");
    let pinned_tags = read_layout_tags(Path::new(&pinned.path)).expect("pinned tags");
    assert_eq!(pinned_tags.year, Some(1968));
}

/// A song's values from the tags of its file, as the File layout task reads them.
fn placement_values(tags: &LayoutTags) -> octo_core::common::LayoutValues {
    super::values_from_tags(tags).expect("a song")
}

// ---- the copy of the library --------------------------------------------------------------------------------

/// A library whose reads are counted, and whose clock the test moves.
struct Counted {
    snapshot: Arc<LibrarySnapshot>,
    reads: Arc<AtomicUsize>,
    offset: Arc<Mutex<TimeDelta>>,
    fail: Arc<Mutex<bool>>,
}

fn counted() -> Counted {
    let reads = Arc::new(AtomicUsize::new(0));
    let offset = Arc::new(Mutex::new(TimeDelta::zero()));
    let fail = Arc::new(Mutex::new(false));
    let base: DateTime<Utc> = Utc::now();
    let clock = {
        let offset = Arc::clone(&offset);
        Clock::new(move || base + *offset.lock())
    };
    let snapshot = {
        let (reads, fail) = (Arc::clone(&reads), Arc::clone(&fail));
        LibrarySnapshot::with(
            Arc::new(move |_, _| {
                reads.fetch_add(1, Ordering::SeqCst);
                let failing = *fail.lock();
                Box::pin(async move { (!failing).then(|| (Vec::<LibrarySongRow>::new(), 0)) })
            }),
            clock,
        )
    };
    Counted {
        snapshot: Arc::new(snapshot),
        reads,
        offset,
        fail,
    }
}

async fn reads_reach(reads: &AtomicUsize, want: usize) {
    for _ in 0..200 {
        if reads.load(Ordering::SeqCst) >= want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{} reads, wanted {want}", reads.load(Ordering::SeqCst));
}

/// `latest` answers a copy of any age, and nothing before the first read.
#[tokio::test]
async fn latest_answers_a_copy_of_any_age_and_none_before_the_first_read() {
    let library = counted();
    assert!(library.snapshot.latest().is_none());
    library.snapshot.current().await.expect("read");
    *library.offset.lock() = TimeDelta::hours(5);
    assert!(
        library.snapshot.latest().is_some(),
        "far older than a copy is usable for"
    );
    assert_eq!(library.reads.load(Ordering::SeqCst), 1, "asking reads nothing");
}

/// A copy older than five minutes, or none, starts a background read; a fresh one does not; and
/// one that failed less than a minute ago is not tried again yet.
#[tokio::test]
async fn a_stale_copy_starts_a_background_read_and_a_fresh_one_does_not() {
    let library = counted();
    library.snapshot.read_in_background();
    reads_reach(&library.reads, 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(library.snapshot.latest().is_some());

    *library.offset.lock() = TimeDelta::minutes(1);
    library.snapshot.read_in_background();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(library.reads.load(Ordering::SeqCst), 1, "a fresh copy is left");

    *library.offset.lock() = TimeDelta::minutes(10);
    library.snapshot.read_in_background();
    reads_reach(&library.reads, 2).await;
}

/// A young copy marked old (Octo changed a file the copy shows) starts a background read too.
#[tokio::test]
async fn a_young_copy_marked_old_starts_a_background_read() {
    let library = counted();
    library.snapshot.read_in_background();
    reads_reach(&library.reads, 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    library.snapshot.read_in_background();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(library.reads.load(Ordering::SeqCst), 1, "a young copy is left");

    library.snapshot.mark_stale();
    library.snapshot.read_in_background();
    reads_reach(&library.reads, 2).await;
}

#[tokio::test]
async fn a_failed_read_is_not_tried_again_before_the_retry_after() {
    let library = counted();
    *library.fail.lock() = true;
    library.snapshot.read_in_background();
    reads_reach(&library.reads, 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    library.snapshot.read_in_background();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(library.reads.load(Ordering::SeqCst), 1);

    *library.offset.lock() = TimeDelta::minutes(2);
    library.snapshot.read_in_background();
    reads_reach(&library.reads, 2).await;
}

/// The slot is filled once, and the first fills it.
#[tokio::test]
async fn the_library_is_set_once() {
    let rig = Rig::new(flat());
    let first = Arc::new(snapshot_of(Vec::new(), None));
    rig.use_library(&first);
    assert!(rig.harness.service.has_library_sources());
    let rows = rig.weezer(&["green"]);
    let second = Arc::new(snapshot_of(rows, None));
    second.current().await.expect("read");
    rig.use_library(&second);
    let mut song = song("Weezer", "Weezer", "Island in the Sun", Some(2001));

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert!(!Rig::joined(&song), "the first library is the one in use");
}

/// The folder route is as it was where an album folder holds the album, library or not.
#[tokio::test]
async fn an_album_folder_is_joined_before_the_library_is_looked_at() {
    let rig = Rig::new(settings_of(preset(FolderStructure::Organized)));
    let tags = Tags {
        artist: "Daft Punk",
        album: "Discovery",
        album_artist: Some("Daft Punk"),
        year: 2001,
        release_type: Some("album"),
        release_id: Some("0000d1c0-0000-4000-8000-0000000000d1"),
        ..Tags::default()
    };
    let rows = rig.album("Daft Punk/Discovery", "discovery", &tags, &["One More Time"]);
    rig.open(snapshot_of(rows, None)).await;
    let mut song = song("Daft Punk", "Discovery", "Aerodynamic", Some(2001));

    rig.identify(&mut song, PlacedScope::Shared, None).await;

    assert_eq!(
        joined_release(&song),
        Some("0000d1c0-0000-4000-8000-0000000000d1")
    );
    assert!(
        !Rig::joined(&song),
        "the folder route took it: nothing to put back"
    );
}
