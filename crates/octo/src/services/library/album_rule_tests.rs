#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use chrono::TimeZone;
use serde_json::json;
use tokio::sync::Notify;

use super::*;
use crate::services::library::quality_upgrade_worker::parse_songs;
use crate::services::subsonic::navidrome_identity_service::library_pid;

/// One answer a spike recorded from a real Navidrome, as committed under
/// `tests/fixtures/navidrome-0.64/`.
macro_rules! recorded {
    ($name:literal) => {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/navidrome-0.64/",
            $name
        ))
    };
}

/// A recorded answer's HTTP status and its parsed body.
fn status_and_body(text: &str) -> (u16, Value) {
    let file: Value = serde_json::from_str(text).expect("a recorded answer");
    let status = file["status"]
        .as_u64()
        .and_then(|status| u16::try_from(status).ok())
        .expect("a status");
    (status, file["body"].clone())
}

/// A recorded settings page as the setting read takes it.
fn config_answer(text: &str) -> Result<Option<String>, ReadFailure> {
    use crate::services::family::navidrome_admin::AdminError;
    match status_and_body(text) {
        (200, body) => Ok(config_pid_album(&body)),
        (status, _) => Err(ReadFailure::from(AdminError::Status {
            status,
            body: String::new(),
        })),
    }
}

/// A recorded library list as the identity service reads it: each entry through `library_pid`,
/// 401, 403 and 404 a refusal.
fn library_answer(text: &str) -> Result<Vec<(i64, Option<String>)>, ReadFailure> {
    match status_and_body(text) {
        (200, Value::Array(entries)) => Ok(entries
            .iter()
            .filter_map(library_pid)
            .map(|library| (library.id, library.pid_album))
            .collect()),
        (401 | 403 | 404, _) => Err(ReadFailure::Refused),
        _ => Err(ReadFailure::Down),
    }
}

/// The version a recorded ping names.
fn ping_version(text: &str) -> Option<(u32, u32, u32)> {
    ServerInfo::read(&status_and_body(text).1).and_then(|info| info.version())
}

// ---- helpers ---------------------------------------------------------------------------------

fn side(dir: &str, release: Option<&str>) -> JoinSide {
    JoinSide {
        library_id: Some(1),
        dir: Some(dir.to_string()),
        album_id: release.map(str::to_string),
        album_level: AlbumLevel::new(
            AlbumColumns {
                album: "Album".into(),
                album_artist: "Artist".into(),
                ..Default::default()
            },
            [],
        ),
        ..Default::default()
    }
}

fn spec(text: &str) -> LibraryRule {
    LibraryRule::Spec(classify(text))
}

fn predicted(
    rule: &LibraryRule,
    source: RuleSource,
    a: &JoinSide,
    b: &JoinSide,
) -> (Merge, Option<MergeReason>) {
    predict(rule, source, a, b)
}

fn row(id: &str, album_id: &str, path: &str, release: Option<&str>) -> LibrarySongRow {
    LibrarySongRow {
        id: id.into(),
        album_id: Some(album_id.into()),
        album: Some("Album".into()),
        path: path.into(),
        release_id: release.map(str::to_string),
        library_id: Some(1),
        album_level: Arc::new(AlbumLevel::new(
            AlbumColumns {
                album: "Album".into(),
                album_artist: "Artist".into(),
                ..Default::default()
            },
            [],
        )),
        ..Default::default()
    }
}

fn tag(values: &[&str]) -> Option<Vec<String>> {
    Some(values.iter().map(|value| value.to_string()).collect())
}

fn level_tag(level: &AlbumLevel, key: &str) -> Option<Vec<String>> {
    level
        .tag(key)
        .map(|values| values.iter().map(|value| value.to_string()).collect())
}

fn still(rows: Vec<LibrarySongRow>) -> LibraryAlbumIndex {
    LibraryAlbumIndex::new(rows).with_still(true)
}

/// A setting source that answers from a script, one answer per read, the last one repeated.
struct FakeSettings {
    ready: AtomicBool,
    reads: AtomicUsize,
    answers: Mutex<VecDeque<SettingRead>>,
    gate: Mutex<Option<Arc<Notify>>>,
}

impl FakeSettings {
    fn new(ready: bool, answers: Vec<SettingRead>) -> Arc<FakeSettings> {
        Arc::new(FakeSettings {
            ready: AtomicBool::new(ready),
            reads: AtomicUsize::new(0),
            answers: Mutex::new(answers.into()),
            gate: Mutex::new(None),
        })
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

impl RuleSettings for FakeSettings {
    fn ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }

    fn read(&self) -> BoxFuture<'static, SettingRead> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let answer = {
            let mut answers = self.answers.lock();
            if answers.len() > 1 {
                answers.pop_front()
            } else {
                answers.front().cloned()
            }
        }
        .unwrap_or(SettingRead::Down);
        let gate = self.gate.lock().clone();
        async move {
            if let Some(gate) = gate {
                gate.notified().await;
            }
            answer
        }
        .boxed()
    }
}

fn setting(global: Option<&str>) -> SettingRead {
    SettingRead::Read(Setting {
        libraries: Vec::new(),
        global: global.map(str::to_string),
    })
}

struct Time(Arc<Mutex<DateTime<Utc>>>);

impl Time {
    fn new() -> Time {
        Time(Arc::new(Mutex::new(
            Utc.with_ymd_and_hms(2026, 11, 1, 10, 0, 0).unwrap(),
        )))
    }

    fn clock(&self) -> Clock {
        let now = Arc::clone(&self.0);
        Clock::new(move || *now.lock())
    }

    fn advance(&self, by: TimeDelta) {
        *self.0.lock() += by;
    }
}

fn reader(settings: &Arc<FakeSettings>, time: &Time) -> AlbumRuleReader {
    AlbumRuleReader::new(Arc::clone(settings) as Arc<dyn RuleSettings>, time.clock(), None)
}

/// A reader that never reads a setting, so only what the library shows can rule.
fn evidence_reader(path: Option<PathBuf>) -> AlbumRuleReader {
    AlbumRuleReader::new(FakeSettings::new(false, Vec::new()), Clock::system(), path)
}

fn grouping_of(reader: &AlbumRuleReader) -> (LibraryRule, RuleSource) {
    reader.rules(Some(1))
}

// ---- reading the setting ---------------------------------------------------------------------

#[test]
fn classify_reads_every_attribute_and_keeps_other_tags_by_name() {
    let read = classify(
        " MusicBrainz_AlbumID | AlbumArtistID , Album,albumversion,releasedate,compilation|folder,catalognumber",
    );
    assert_eq!(
        read.fields,
        vec![
            vec![SpecAttr::MbzAlbumId],
            vec![
                SpecAttr::AlbumArtistId,
                SpecAttr::Album,
                SpecAttr::AlbumVersion,
                SpecAttr::ReleaseDate,
                SpecAttr::Compilation
            ],
            vec![SpecAttr::Folder, SpecAttr::Other("catalognumber".into())],
        ]
    );
    assert_eq!(classify(DEFAULT_ALBUM_PID).fields.len(), 2);
}

#[test]
fn the_wire_class_of_a_setting_is_what_a_tags_only_join_of_plain_songs_gets() {
    let cases = [
        (DEFAULT_ALBUM_PID, "tags"),
        ("musicbrainz_albumid|folder", "folder"),
        ("folder", "folderOnly"),
        ("musicbrainz_albumid|albumartistid,folder", "folder"),
        ("catalognumber|album", "unknown"),
        ("musicbrainz_albumid|catalognumber", "unknown"),
        ("musicbrainz_albumid", "unknown"),
    ];
    for (text, wire) in cases {
        assert_eq!(
            album_rule_wire(&spec(text), RuleSource::Setting),
            Some(wire),
            "{text}"
        );
    }
    // Only a read setting names a class; what was seen is "unknown", and none is left out.
    let seen = LibraryRule::Seen {
        with_release: Some(Grouping::Tags),
        without_release: Some(Grouping::Tags),
    };
    assert_eq!(album_rule_wire(&seen, RuleSource::Evidence), Some("unknown"));
    assert_eq!(album_rule_wire(&LibraryRule::Unknown, RuleSource::None), None);
    assert_eq!(album_rule_wire(&spec(DEFAULT_ALBUM_PID), RuleSource::None), None);
}

#[test]
fn a_navidrome_before_0_55_is_unknown_and_a_404_from_0_55_on_stays_refused() {
    // 0.54.5 has neither route: both answer 404, and its ping names its version.
    let old = ping_version(recorded!("s8-ping-0.54.5.json"));
    assert_eq!(old, Some((0, 54, 5)));
    let libraries = library_answer(recorded!("s8-library-0.54.5.json"));
    let config = config_answer(recorded!("s8-config-0.54.5.json"));
    assert_eq!(libraries, Err(ReadFailure::Refused));
    assert_eq!(config, Err(ReadFailure::Refused));
    assert_eq!(
        combine(libraries.clone(), config.clone(), old),
        SettingRead::Unknown
    );
    // The same two refusals with the 0.64.2 ping stay a refusal.
    let new = ping_version(recorded!("s8-ping-0.64.2.json"));
    assert_eq!(new, Some((0, 64, 2)));
    assert_eq!(combine(libraries, config, new), SettingRead::Refused);

    // An old server is never the default, whatever its settings page says.
    assert_eq!(combine(Ok(Vec::new()), Ok(None), old), SettingRead::Unknown);
    for version in [Some((0, 55, 0)), new, None] {
        assert_eq!(
            combine(Ok(Vec::new()), Ok(None), version),
            setting(None),
            "{version:?}"
        );
    }
    assert_eq!(
        combine(Ok(Vec::new()), Ok(Some("folder".into())), new),
        setting(Some("folder"))
    );
    // 0.64.2 with its settings page hidden (404) beside its real library list: one answer is a read.
    let hidden = config_answer(recorded!("s4-config-devuishowconfig-off.json"));
    assert_eq!(hidden, Err(ReadFailure::Refused));
    assert_eq!(
        combine(library_answer(recorded!("s5-library-list.json")), hidden, new),
        SettingRead::Read(Setting {
            libraries: vec![(1, None), (2, None)],
            global: None
        })
    );
}

#[tokio::test]
async fn every_library_of_the_real_0_64_2_list_takes_the_server_wide_rule() {
    let new = ping_version(recorded!("s8-ping-0.64.2.json"));
    let cases = [
        (
            recorded!("s5-library-list.json"),
            recorded!("s4-config-default.json"),
            DEFAULT_ALBUM_PID,
        ),
        (
            recorded!("s5-library-list-pid-album-folder.json"),
            recorded!("s4-config-pid-album-folder.json"),
            "musicbrainz_albumid|folder",
        ),
    ];
    for (list, page, global) in cases {
        let libraries = library_answer(list);
        assert_eq!(
            libraries,
            Ok(vec![(1, None), (2, None)]),
            "no library names its own"
        );
        let time = Time::new();
        let settings = FakeSettings::new(true, vec![combine(libraries, config_answer(page), new)]);
        let reader = reader(&settings, &time);
        reader.rules_waiting(None).await;
        for library in [Some(1), Some(2), None] {
            assert_eq!(
                reader.rules(library),
                (spec(global), RuleSource::Setting),
                "{global} {library:?}"
            );
        }
    }
}

#[test]
fn a_read_that_failed_in_both_places_says_why_and_one_that_failed_in_one_is_still_a_read() {
    use ReadFailure::{Down, NoIdentity, Refused};
    assert_eq!(combine(Err(Refused), Err(Refused), None), SettingRead::Refused);
    assert_eq!(combine(Err(Refused), Err(Down), None), SettingRead::Down);
    assert_eq!(
        combine(Err(NoIdentity), Err(Refused), None),
        SettingRead::NoIdentity
    );
    let libraries = Ok(vec![(1, Some("folder".to_string()))]);
    assert_eq!(
        combine(libraries.clone(), Err(Refused), None),
        SettingRead::Read(Setting {
            libraries: vec![(1, Some("folder".into()))],
            global: None
        })
    );
    assert_eq!(
        combine(Err(Down), Ok(Some("folder".into())), None),
        setting(Some("folder"))
    );
}

#[test]
fn navidromes_refusals_are_told_from_its_failures() {
    use crate::services::family::navidrome_admin::AdminError;
    let status = |status: u16| AdminError::Status {
        status,
        body: String::new(),
    };
    for refused in [401, 403, 404] {
        assert_eq!(
            ReadFailure::from(status(refused)),
            ReadFailure::Refused,
            "{refused}"
        );
    }
    for down in [400, 500, 502, 503] {
        assert_eq!(ReadFailure::from(status(down)), ReadFailure::Down, "{down}");
    }
    assert_eq!(
        ReadFailure::from(AdminError::Http("timed out".into())),
        ReadFailure::Down
    );
    assert_eq!(ReadFailure::from(AdminError::NoServer), ReadFailure::NoIdentity);
    assert_eq!(ReadFailure::from(AdminError::NoIdentity), ReadFailure::NoIdentity);
    use crate::services::subsonic::LibraryReadFailure;
    assert_eq!(
        ReadFailure::from(LibraryReadFailure::Refused),
        ReadFailure::Refused
    );
    assert_eq!(ReadFailure::from(LibraryReadFailure::Down), ReadFailure::Down);
    assert_eq!(
        ReadFailure::from(LibraryReadFailure::NoIdentity),
        ReadFailure::NoIdentity
    );
}

#[test]
fn the_settings_answer_is_walked_by_name_in_any_case() {
    let answer =
        json!({ "id": "config", "config": { "Address": "0.0.0.0", "pid": { "ALBUM": " folder " } } });
    assert_eq!(config_pid_album(&answer).as_deref(), Some("folder"));
    assert_eq!(
        config_pid_album(&json!({ "PID": { "Album": "a|b" } })).as_deref(),
        Some("a|b")
    );
    assert_eq!(
        config_pid_album(&json!({ "config": { "PID": { "Album": "  " } } })),
        None
    );
    assert_eq!(config_pid_album(&json!({ "config": { "Scanner": {} } })), None);
    assert_eq!(config_pid_album(&json!("not an object")), None);
}

// ---- the rows ----------------------------------------------------------------------------------

#[test]
fn rows_carry_the_library_the_dates_the_version_the_tag_map_and_the_columns() {
    // The real 0.64.2 list: the FLAC of the album the spike tagged with every album-level tag.
    let (_, list) = status_and_body(recorded!("s10-songs.json"));
    let (rows, _) = parse_songs(&list).expect("a list").expect("rows");
    let row = rows
        .iter()
        .find(|row| row.path == "Artist B/Tagged Album/01 - Rich.flac")
        .expect("the tagged song");
    assert_eq!(row.library_id, Some(1));
    assert_eq!(row.release_date.as_deref(), Some("2001-02-03"));
    assert_eq!(row.album_version.as_deref(), Some("Deluxe Edition"));
    assert_eq!(row.updated_at.as_deref(), Some("2026-11-22T04:06:09.722891664Z"));
    assert_eq!(
        row.album_level.columns,
        AlbumColumns {
            album: "Tagged Album".into(),
            album_artist: "Artist B".into(),
            catalog_num: "CAT-001".into(),
            original_date: "1999-05-01".into(),
            release_date: "2001-02-03".into(),
            date: "2001".into(),
            mbz_release_group_id: "22222222-2222-4222-8222-222222222222".into(),
            sort_album_name: "Tagged Album, The".into(),
            sort_album_artist_name: "B, Artist".into(),
            compilation: false,
        }
    );
    assert_eq!((row.disc, row.disc_total), (Some(1), Some(2)));
    // The album level holds only the map's tags with no column of their own that are not per
    // track, in lower case; the album artist's MusicBrainz id is in neither.
    assert_eq!(
        row.album_level.tags().map(|(key, _)| key).collect::<Vec<_>>(),
        ["albumversion"]
    );
    assert!(rows.iter().all(|row| row.library_id.is_some()));
    assert!(rows.iter().any(|row| row.library_id == Some(2)));

    // A tag sent as one string is a list of one; blanks and numbers are left out; a `discTotal`
    // column is not read.
    let list = json!([
        {
            "id": "s1", "path": "/m/a.flac", "discTotal": 9,
            "tags": { "genre": "Rock", "label": ["X", ""], "Mood": 5, "disctotal": [" 3 "] }
        },
        { "id": "s2", "path": "/m/b.flac", "discTotal": 4 }
    ]);
    let (rows, _) = parse_songs(&list).expect("a list").expect("rows");
    assert_eq!(level_tag(&rows[0].album_level, "genre"), tag(&["Rock"]));
    assert_eq!(level_tag(&rows[0].album_level, "label"), tag(&["X"]));
    assert_eq!(
        level_tag(&rows[0].album_level, "mood"),
        None,
        "a number is no tag value"
    );
    assert_eq!(rows[0].disc_total, Some(3));
    assert_eq!(rows[1].disc_total, None);
}

#[test]
fn a_064_song_with_every_map_tag_has_an_album_level_of_the_album_tags_alone_in_order() {
    // The tag map Navidrome 0.64.2 sends: the main tags it rolls up onto the album and every
    // additional tag, as the recorded song list carries them.
    let every = [
        "albumversion",
        "genre",
        "mood",
        "tracktotal",
        "disctotal",
        "releasetype",
        "grouping",
        "media",
        "recordlabel",
        "releasecountry",
        "releasestatus",
        "asin",
        "barcode",
        "copyright",
        "encodedby",
        "encodersettings",
        "key",
        "isrc",
        "language",
        "license",
        "movementname",
        "movementtotal",
        "movement",
        "musicbrainz_discid",
        "musicbrainz_workid",
        "script",
        "subtitle",
        "website",
        "work",
    ];
    let tags: serde_json::Map<String, Value> = every
        .iter()
        .map(|key| (key.to_string(), json!([format!("{key} value")])))
        .collect();
    let list = json!([{
        "id": "s1", "path": "Artist B/Tagged Album/01 - Rich.flac", "libraryId": 1,
        "album": "Tagged Album", "albumArtist": "Artist B", "discNumber": 1,
        "tags": tags
    }]);
    let (rows, _) = parse_songs(&list).expect("a list").expect("rows");
    let level = &rows[0].album_level;
    assert_eq!(
        level.tags().map(|(key, _)| key).collect::<Vec<_>>(),
        [
            "albumversion",
            "asin",
            "barcode",
            "copyright",
            "genre",
            "grouping",
            "license",
            "media",
            "mood",
            "recordlabel",
            "releasecountry",
            "releasestatus",
            "releasetype",
            "script",
            "website",
        ]
    );
    assert_eq!(level_tag(level, "isrc"), None);
    assert_eq!(level_tag(level, "musicbrainz_discid"), None);
    assert_eq!(level_tag(level, "mood"), tag(&["mood value"]));
}

#[test]
fn two_discs_of_one_album_have_one_album_level() {
    let disc = |number: i32, id: &str| {
        let list = json!([{
            "id": format!("s{number}"), "path": format!("A/Album/{number}-01.flac"), "libraryId": 1,
            "album": "Album", "albumArtist": "Artist", "discNumber": number,
            "tags": { "musicbrainz_discid": [id], "disctotal": ["2"], "genre": ["Rock"] }
        }]);
        parse_songs(&list).expect("a list").expect("rows").0.remove(0)
    };
    let (one, two) = (disc(1, "disc-one-id"), disc(2, "disc-two-id"));
    assert_eq!(one.album_level, two.album_level);
    assert!(AlbumLevel::same(&one.album_level, &two.album_level));
    assert_eq!(
        JoinSide::from_row(&one).album_level,
        JoinSide::from_row(&two).album_level
    );
}

#[test]
fn rows_from_an_older_navidrome_have_empty_album_fields_and_a_library_sent_as_text_reads() {
    let list = json!([
        { "id": "s1", "path": "/m/a.flac", "libraryId": "3", "tags": null, "releaseDate": null },
        { "id": "s2", "path": "/m/b.flac", "libraryId": [1], "tags": ["x"] },
        { "id": "s3", "path": "/m/c.flac" }
    ]);
    let (rows, _) = parse_songs(&list).expect("a list").expect("rows");
    assert_eq!(rows[0].library_id, Some(3));
    assert_eq!(rows[1].library_id, None);
    assert_eq!(rows[2].library_id, None);
    for row in &rows {
        assert_eq!(row.album_level.tags().count(), 0);
        assert_eq!(row.release_date, None);
        assert_eq!(row.album_version, None);
        assert_eq!(row.updated_at, None);
        assert_eq!(row.album_level.columns, AlbumColumns::default());
    }
}

#[test]
fn a_join_side_is_made_from_a_row_and_a_join_copies_the_leads_album_level_values() {
    let mut lead_row = row("a", "al1", "/m/Artist/One/01.flac", Some("rel"));
    lead_row.album_version = Some("Deluxe".into());
    lead_row.release_date = Some("2001-05-06".into());
    {
        let level = lead_row.album_level_mut();
        level.columns.release_date = "2001-05-06".into();
        level.columns.date = "2001".into();
        level.columns.compilation = true;
        level.set_tag("albumversion", tag(&["Deluxe"]));
        level.set_tag("title", tag(&["Lead title"]));
    }
    let mut other = row("b", "al2", "/m/Artist/Two/01.flac", None);
    {
        let level = other.album_level_mut();
        level.columns.album = "Other".into();
        level.columns.catalog_num = "CAT".into();
        level.set_tag("label", tag(&["Own label"]));
        level.set_tag("title", tag(&["Own title"]));
    }

    let lead = JoinSide::from_row(&lead_row);
    assert_eq!(lead.dir.as_deref(), Some("/m/Artist/One"));
    assert_eq!(lead.album_id.as_deref(), Some("rel"));
    assert_eq!(lead.library_id, Some(1));
    let moved = JoinSide::from_row(&other).after_join(&lead);
    assert_eq!(moved.album_level.columns.album, "Album");
    assert_eq!(moved.album_version.as_deref(), Some("Deluxe"));
    assert_eq!(moved.release_date.as_deref(), Some("2001-05-06"));
    assert!(moved.compilation);
    assert_eq!(level_tag(&moved.album_level, "albumversion"), tag(&["Deluxe"]));
    // What is the song's own stays: its folder, its release id (none), its label and its
    // catalog number; a per-track tag is in no album level.
    assert_eq!(moved.dir.as_deref(), Some("/m/Artist/Two"));
    assert_eq!(moved.album_id, None);
    assert_eq!(level_tag(&moved.album_level, "label"), tag(&["Own label"]));
    assert_eq!(moved.album_level.columns.catalog_num, "CAT");
    assert_eq!(level_tag(&moved.album_level, "title"), None);
    // With the lead's label and catalog number too, the moved side's album level is the lead's.
    let mut same = other.clone();
    {
        let level = same.album_level_mut();
        level.columns.catalog_num = String::new();
        level.set_tag("label", None);
    }
    let moved = JoinSide::from_row(&same).after_join(&lead);
    assert_eq!(moved.album_level, lead.album_level);
}

#[test]
fn a_folder_is_the_path_up_to_its_last_separator() {
    assert_eq!(dir_of("/m/A/One/01.flac").as_deref(), Some("/m/A/One"));
    assert_eq!(dir_of("A\\One\\01.flac").as_deref(), Some("A\\One"));
    assert_eq!(dir_of("01.flac").as_deref(), Some("."));
    assert_eq!(dir_of("/01.flac").as_deref(), Some("/"));
    assert_eq!(dir_of(""), None);
}

#[test]
fn a_row_is_proven_read_only_by_an_updated_at_equal_to_the_files_last_write() {
    let when = Utc.with_ymd_and_hms(2026, 11, 1, 10, 0, 0).unwrap() + TimeDelta::microseconds(123_456);
    let ticks = dotnet_ticks(when);
    assert!(updated_at_is(Some(&when.to_rfc3339()), ticks));
    // Navidrome stores more digits than a file system keeps, and the library's mount keeps whole
    // seconds: the same second is the same.
    assert!(updated_at_is(Some("2026-11-01T10:00:00.123456789Z"), ticks));
    assert!(updated_at_is(
        Some(&(when + TimeDelta::milliseconds(1)).to_rfc3339()),
        ticks
    ));
    // An older read (a case-only edit written later has a later time) is not proof.
    assert!(!updated_at_is(Some("2026-11-01T09:59:59.123456Z"), ticks));
    assert!(!updated_at_is(Some("2026-11-01T10:00:01Z"), ticks));
    assert!(!updated_at_is(None, ticks));
    assert!(!updated_at_is(Some("not a time"), ticks));
}

// ---- the prediction ----------------------------------------------------------------------------

#[test]
fn the_default_setting_joins_songs_in_other_folders_when_nobody_has_a_release_id() {
    let rule = spec(DEFAULT_ALBUM_PID);
    let (lead, target) = (side("/m/One", None), side("/m/Two", None));
    assert_eq!(
        predicted(&rule, RuleSource::Setting, &lead, &target),
        (Merge::Yes, None)
    );
}

#[test]
fn a_folder_setting_keeps_songs_in_other_folders_apart_and_a_same_folder_pair_joins() {
    let rule = spec("musicbrainz_albumid|folder");
    let apart = predicted(
        &rule,
        RuleSource::Setting,
        &side("/m/One", None),
        &side("/m/Two", None),
    );
    assert_eq!(apart, (Merge::No, Some(MergeReason::Folder)));
    let together = predicted(
        &rule,
        RuleSource::Setting,
        &side("/m/One", None),
        &side("/m/One", None),
    );
    assert_eq!(together, (Merge::Yes, None));
    // The same release id makes them one whatever the folders (the id field decides first).
    let by_id = predicted(
        &rule,
        RuleSource::Setting,
        &side("/m/One", Some("rel")),
        &side("/m/Two", Some("rel")),
    );
    assert_eq!(by_id, (Merge::Yes, None));
}

#[test]
fn a_setting_with_no_release_id_field_says_folder_only() {
    let rule = spec("folder");
    let apart = predicted(
        &rule,
        RuleSource::Setting,
        &side("/m/One", None),
        &side("/m/Two", None),
    );
    assert_eq!(apart, (Merge::No, Some(MergeReason::FolderOnly)));
}

#[test]
fn a_release_id_on_one_song_or_two_different_ones_keep_songs_apart_under_the_default() {
    let rule = spec(DEFAULT_ALBUM_PID);
    let one_has = predicted(
        &rule,
        RuleSource::Setting,
        &side("/m/One", Some("rel-a")),
        &side("/m/Two", None),
    );
    assert_eq!(one_has, (Merge::No, Some(MergeReason::ReleaseIds)));
    let differ = predicted(
        &rule,
        RuleSource::Setting,
        &side("/m/One", Some("rel-a")),
        &side("/m/Two", Some("rel-b")),
    );
    assert_eq!(differ, (Merge::No, Some(MergeReason::ReleaseIds)));
    let same = predicted(
        &rule,
        RuleSource::Setting,
        &side("/m/One", Some("rel-a")),
        &side("/m/Two", Some("rel-a")),
    );
    assert_eq!(same, (Merge::Yes, None));
}

#[test]
fn songs_in_different_libraries_never_merge_and_an_unknown_library_cannot_be_told() {
    let mut other_library = side("/m/Two", None);
    other_library.library_id = Some(2);
    for (rule, source) in [
        (spec(DEFAULT_ALBUM_PID), RuleSource::Setting),
        (LibraryRule::Unknown, RuleSource::None),
    ] {
        assert_eq!(
            predicted(&rule, source, &side("/m/One", None), &other_library),
            (Merge::No, Some(MergeReason::Libraries)),
            "{source:?}"
        );
    }
    let mut unknown = side("/m/Two", None);
    unknown.library_id = None;
    assert_eq!(
        predicted(
            &spec(DEFAULT_ALBUM_PID),
            RuleSource::Setting,
            &side("/m/One", None),
            &unknown
        ),
        (Merge::Unknown, None)
    );
    // A server that names no library at all has one.
    let mut first = side("/m/One", None);
    first.library_id = None;
    assert_eq!(
        predicted(&spec(DEFAULT_ALBUM_PID), RuleSource::Setting, &first, &unknown),
        (Merge::Yes, None)
    );
}

#[test]
fn nothing_is_claimed_without_a_setting_or_evidence() {
    let (lead, target) = (side("/m/One", None), side("/m/Two", None));
    assert_eq!(
        predicted(&spec(DEFAULT_ALBUM_PID), RuleSource::None, &lead, &target),
        (Merge::Unknown, None)
    );
    assert_eq!(
        predicted(&LibraryRule::Unknown, RuleSource::None, &lead, &target),
        (Merge::Unknown, None)
    );
    // A rule that was only seen is not a setting.
    let seen = LibraryRule::Seen {
        with_release: Some(Grouping::Tags),
        without_release: Some(Grouping::Tags),
    };
    assert_eq!(
        predicted(&seen, RuleSource::Setting, &lead, &target),
        (Merge::Unknown, None)
    );
}

#[test]
fn a_field_with_another_tag_or_an_unknown_folder_cannot_be_told() {
    let (lead, target) = (side("/m/One", None), side("/m/Two", None));
    assert_eq!(
        predicted(&spec("catalognumber|folder"), RuleSource::Setting, &lead, &target),
        (Merge::Unknown, None)
    );
    let mut unplaced = side("/m/Two", None);
    unplaced.dir = None;
    assert_eq!(
        predicted(&spec("folder"), RuleSource::Setting, &lead, &unplaced),
        (Merge::Unknown, None)
    );
    // The folder is not asked where an earlier field already decides.
    let mut with_id = side("/m/One", Some("rel"));
    let mut also = side("/m/Two", Some("rel"));
    with_id.dir = None;
    also.dir = None;
    assert_eq!(
        predicted(
            &spec("musicbrainz_albumid|folder"),
            RuleSource::Setting,
            &with_id,
            &also
        ),
        (Merge::Yes, None)
    );
}

#[test]
fn what_was_seen_claims_only_what_it_saw() {
    let tags = LibraryRule::Seen {
        with_release: Some(Grouping::Tags),
        without_release: Some(Grouping::Tags),
    };
    let (lead, target) = (side("/m/One", None), side("/m/Two", None));
    assert_eq!(
        predicted(&tags, RuleSource::Evidence, &lead, &target),
        (Merge::Yes, None)
    );

    // A different label (any tag outside the per-track ones) may be what a setting groups by.
    let mut labelled = target.clone();
    labelled.album_level.set_tag("label", tag(&["Other label"]));
    assert_eq!(
        predicted(&tags, RuleSource::Evidence, &lead, &labelled),
        (Merge::Unknown, None)
    );
    // A per-track tag is no reason.
    let mut titled = target.clone();
    titled.album_level.set_tag("title", tag(&["Own title"]));
    assert_eq!(
        predicted(&tags, RuleSource::Evidence, &lead, &titled),
        (Merge::Yes, None)
    );
    // A column that says something of the album is.
    let mut numbered = target.clone();
    numbered.album_level.columns.catalog_num = "CAT2".into();
    assert_eq!(
        predicted(&tags, RuleSource::Evidence, &lead, &numbered),
        (Merge::Unknown, None)
    );

    // One carrying a release id and the other not: nothing was seen of that.
    assert_eq!(
        predicted(&tags, RuleSource::Evidence, &side("/m/One", Some("rel")), &target),
        (Merge::Unknown, None)
    );
    // A case that was not seen.
    let only_without = LibraryRule::Seen {
        with_release: None,
        without_release: Some(Grouping::Tags),
    };
    assert_eq!(
        predicted(
            &only_without,
            RuleSource::Evidence,
            &side("/m/One", Some("rel")),
            &side("/m/Two", Some("rel"))
        ),
        (Merge::Unknown, None)
    );

    let folder = LibraryRule::Seen {
        with_release: Some(Grouping::Folder),
        without_release: Some(Grouping::Folder),
    };
    assert_eq!(
        predicted(&folder, RuleSource::Evidence, &lead, &target),
        (Merge::No, Some(MergeReason::Folder))
    );
    assert_eq!(
        predicted(&folder, RuleSource::Evidence, &lead, &side("/m/One", None)),
        (Merge::Yes, None)
    );
}

// ---- how the setting is held -------------------------------------------------------------------

#[tokio::test]
async fn the_setting_is_read_once_and_reused_until_it_is_old() {
    let time = Time::new();
    let settings = FakeSettings::new(true, vec![setting(Some("folder"))]);
    let reader = reader(&settings, &time);
    let (rule, source) = reader.rules_waiting(Some(1)).await;
    assert_eq!((rule, source), (spec("folder"), RuleSource::Setting));
    for _ in 0..3 {
        reader.rules_waiting(Some(1)).await;
    }
    assert_eq!(settings.reads(), 1);

    time.advance(TimeDelta::minutes(31));
    // The old answer is served while the new read runs.
    assert_eq!(reader.rules(Some(1)).1, RuleSource::Setting);
    reader.rules_waiting(Some(1)).await;
    assert_eq!(settings.reads(), 2);
}

#[tokio::test]
async fn a_refusal_is_remembered_until_a_fresh_read_asks_again() {
    let time = Time::new();
    let settings = FakeSettings::new(true, vec![SettingRead::Refused, setting(Some("folder"))]);
    let reader = reader(&settings, &time);
    assert_eq!(reader.rules_waiting(Some(1)).await.1, RuleSource::None);
    time.advance(TimeDelta::hours(5));
    assert_eq!(reader.rules_waiting(Some(1)).await.1, RuleSource::None);
    assert_eq!(settings.reads(), 1, "a refusal is not asked again by itself");

    reader.refresh_on_fresh_read();
    assert_eq!(
        reader.rules_waiting(Some(1)).await,
        (spec("folder"), RuleSource::Setting)
    );
    assert_eq!(settings.reads(), 2);
}

#[tokio::test]
async fn a_failed_read_keeps_the_last_good_setting_and_waits_a_minute() {
    let time = Time::new();
    let settings = FakeSettings::new(
        true,
        vec![setting(Some("folder")), SettingRead::Down, setting(None)],
    );
    let reader = reader(&settings, &time);
    reader.rules_waiting(Some(1)).await;
    time.advance(TimeDelta::minutes(31));
    // The read that is due fails: the old setting stays.
    reader.rules_waiting(Some(1)).await;
    assert_eq!(settings.reads(), 2);
    assert_eq!(reader.rules(Some(1)), (spec("folder"), RuleSource::Setting));
    time.advance(TimeDelta::seconds(30));
    reader.rules_waiting(Some(1)).await;
    assert_eq!(settings.reads(), 2, "not before the backoff ends");
    time.advance(TimeDelta::seconds(31));
    reader.rules_waiting(Some(1)).await;
    assert_eq!(settings.reads(), 3);
    // A good read with no setting in it replaces the old one.
    assert_eq!(reader.rules(Some(1)).1, RuleSource::None);
}

#[tokio::test]
async fn a_navidrome_before_0_55_makes_no_claim_from_a_setting_or_from_what_it_shows() {
    let time = Time::new();
    let settings = FakeSettings::new(true, vec![SettingRead::Unknown, setting(None)]);
    let reader = reader(&settings, &time);
    let rows = vec![
        row("a", "al1", "/m/One/1.flac", None),
        row("b", "al1", "/m/Two/2.flac", None),
    ];
    assert_eq!(
        reader.rules_waiting(Some(1)).await,
        (LibraryRule::Unknown, RuleSource::None)
    );
    // Rows that show a tags rule from a newer server show nothing from an old one.
    reader.observe(&still(rows.clone()));
    assert_eq!(reader.rules(Some(1)), (LibraryRule::Unknown, RuleSource::None));
    assert_eq!(settings.reads(), 1, "an old server is a read that ended");

    // Asked again once the answer is old: a newer server with no setting, and the same rows teach.
    time.advance(TimeDelta::minutes(31));
    assert_eq!(reader.rules_waiting(Some(1)).await.1, RuleSource::None);
    assert_eq!(settings.reads(), 2);
    reader.observe(&still(rows));
    assert_eq!(
        reader.rules(Some(1)),
        (
            LibraryRule::Seen {
                with_release: None,
                without_release: Some(Grouping::Tags)
            },
            RuleSource::Evidence
        )
    );
}

#[tokio::test]
async fn no_sign_in_yet_is_not_remembered() {
    let time = Time::new();
    let settings = FakeSettings::new(false, vec![setting(Some("folder"))]);
    let reader = reader(&settings, &time);
    assert_eq!(reader.rules_waiting(Some(1)).await.1, RuleSource::None);
    assert_eq!(settings.reads(), 0);
    settings.ready.store(true, Ordering::SeqCst);
    assert_eq!(reader.rules_waiting(Some(1)).await.1, RuleSource::Setting);
    assert_eq!(settings.reads(), 1);
}

#[tokio::test]
async fn rules_never_wait_and_rules_waiting_waits_only_for_the_read_that_is_going() {
    let time = Time::new();
    let settings = FakeSettings::new(true, vec![setting(Some("folder"))]);
    let gate = Arc::new(Notify::new());
    *settings.gate.lock() = Some(Arc::clone(&gate));
    let reader = reader(&settings, &time);
    reader.set_config_wait(Duration::from_millis(30));

    // The read is started and the answer is what is known: nothing.
    assert_eq!(reader.rules(Some(1)).1, RuleSource::None);
    // The wait ends at its cap while the read is still held.
    assert_eq!(reader.rules_waiting(Some(1)).await.1, RuleSource::None);
    assert_eq!(settings.reads(), 1, "the read going is joined, not doubled");

    gate.notify_one();
    reader.set_config_wait(Duration::from_secs(5));
    assert_eq!(
        reader.rules_waiting(Some(1)).await,
        (spec("folder"), RuleSource::Setting)
    );
}

#[tokio::test]
async fn a_librarys_own_setting_beats_the_server_wide_one_and_no_library_needs_them_to_agree() {
    let time = Time::new();
    let answer = SettingRead::Read(Setting {
        libraries: vec![(1, Some("folder".into())), (2, None)],
        global: Some(DEFAULT_ALBUM_PID.into()),
    });
    let settings = FakeSettings::new(true, vec![answer]);
    let reader = reader(&settings, &time);
    reader.rules_waiting(None).await;
    assert_eq!(reader.rules(Some(1)), (spec("folder"), RuleSource::Setting));
    assert_eq!(
        reader.rules(Some(2)),
        (spec(DEFAULT_ALBUM_PID), RuleSource::Setting)
    );
    assert_eq!(
        reader.rules(Some(9)),
        (spec(DEFAULT_ALBUM_PID), RuleSource::Setting)
    );
    assert_eq!(reader.rules(None).1, RuleSource::None, "two libraries, two rules");

    let same = SettingRead::Read(Setting {
        libraries: vec![(1, None), (2, Some(DEFAULT_ALBUM_PID.into()))],
        global: Some(DEFAULT_ALBUM_PID.into()),
    });
    let reader = AlbumRuleReader::new(FakeSettings::new(true, vec![same]), time.clock(), None);
    reader.rules_waiting(None).await;
    assert_eq!(reader.rules(None), (spec(DEFAULT_ALBUM_PID), RuleSource::Setting));
}

#[test]
fn a_fixed_reader_answers_one_rule_until_it_is_set_again() {
    let reader = AlbumRuleReader::fixed(spec(DEFAULT_ALBUM_PID), RuleSource::Setting);
    assert_eq!(
        reader.rules(Some(1)),
        (spec(DEFAULT_ALBUM_PID), RuleSource::Setting)
    );
    reader.set_fixed(spec("folder"), RuleSource::Setting);
    assert_eq!(reader.rules(None), (spec("folder"), RuleSource::Setting));
    // It learns nothing.
    reader.observe(&still(vec![
        row("a", "al", "/m/One/1.flac", None),
        row("b", "al", "/m/Two/1.flac", None),
    ]));
    assert_eq!(reader.rules(Some(1)), (spec("folder"), RuleSource::Setting));
}

// ---- what the library shows --------------------------------------------------------------------

#[test]
fn one_album_over_two_folders_in_a_still_read_shows_tags_for_songs_without_ids() {
    let reader = evidence_reader(None);
    assert_eq!(grouping_of(&reader).1, RuleSource::None);
    reader.observe(&still(vec![
        row("a", "al1", "/m/One/1.flac", None),
        row("b", "al1", "/m/Two/2.flac", None),
    ]));
    assert_eq!(
        grouping_of(&reader),
        (
            LibraryRule::Seen {
                with_release: None,
                without_release: Some(Grouping::Tags)
            },
            RuleSource::Evidence
        )
    );
}

#[test]
fn one_album_over_two_folders_with_one_shared_release_id_shows_tags_for_songs_with_ids() {
    let reader = evidence_reader(None);
    reader.observe(&still(vec![
        row("a", "al1", "/m/One/1.flac", Some("rel")),
        row("b", "al1", "/m/Two/2.flac", Some("rel")),
    ]));
    assert_eq!(
        grouping_of(&reader).0,
        LibraryRule::Seen {
            with_release: Some(Grouping::Tags),
            without_release: None
        }
    );
    // A mixed album (one song with the id, one without) shows nothing about either case.
    let mixed = evidence_reader(None);
    mixed.observe(&still(vec![
        row("a", "al1", "/m/One/1.flac", Some("rel")),
        row("b", "al1", "/m/Two/2.flac", None),
    ]));
    assert_eq!(grouping_of(&mixed).1, RuleSource::None);
}

#[test]
fn two_albums_alike_in_separate_folders_show_a_folder_rule_and_only_when_nothing_else_differs() {
    let alike = vec![
        row("a", "al1", "/m/One/1.flac", None),
        row("b", "al2", "/m/Two/1.flac", None),
    ];
    let reader = evidence_reader(None);
    reader.observe(&still(alike.clone()));
    assert_eq!(
        grouping_of(&reader).0,
        LibraryRule::Seen {
            with_release: None,
            without_release: Some(Grouping::Folder)
        }
    );

    // A different genre tag (or any album-level tag) may be what a setting groups by.
    let mut genre = alike.clone();
    genre[1].album_level_mut().set_tag("genre", tag(&["Rock"]));
    let other = evidence_reader(None);
    other.observe(&still(genre));
    assert_eq!(other.rules(Some(1)).1, RuleSource::None);

    // A different album column.
    let mut cat = alike.clone();
    cat[1].album_level_mut().columns.catalog_num = "CAT".into();
    let other = evidence_reader(None);
    other.observe(&still(cat));
    assert_eq!(other.rules(Some(1)).1, RuleSource::None);

    // Two albums that share a folder were not kept apart by it.
    let mut shared = alike.clone();
    shared[1].path = "/m/One/2.flac".into();
    let other = evidence_reader(None);
    other.observe(&still(shared));
    assert_eq!(other.rules(Some(1)).1, RuleSource::None);

    // A release id on either song says nothing about the tags-only case.
    let mut ids = alike;
    ids[0].release_id = Some("rel".into());
    let other = evidence_reader(None);
    other.observe(&still(ids));
    assert_eq!(other.rules(Some(1)).1, RuleSource::None);
}

#[test]
fn a_read_that_was_not_still_shows_nothing() {
    let reader = evidence_reader(None);
    reader.observe(&LibraryAlbumIndex::new(vec![
        row("a", "al1", "/m/One/1.flac", None),
        row("b", "al1", "/m/Two/2.flac", None),
    ]));
    assert_eq!(grouping_of(&reader).1, RuleSource::None);
}

#[test]
fn reads_that_contradict_each_other_leave_no_claim() {
    // Tags and folder in one read.
    let both = evidence_reader(None);
    both.observe(&still(vec![
        row("a", "al1", "/m/One/1.flac", None),
        row("b", "al1", "/m/Two/2.flac", None),
        row("c", "al2", "/m/Three/1.flac", None),
        row("d", "al3", "/m/Four/1.flac", None),
    ]));
    // al1 spans two folders (tags) and al2 and al3 are alike in separate folders (folder): two
    // answers for one case, and no claim.
    assert_eq!(grouping_of(&both).1, RuleSource::None);

    // One then the other across reads.
    let reader = evidence_reader(None);
    reader.observe(&still(vec![
        row("a", "al1", "/m/One/1.flac", None),
        row("b", "al1", "/m/Two/2.flac", None),
    ]));
    assert_eq!(grouping_of(&reader).1, RuleSource::Evidence);
    reader.observe(&still(vec![
        row("a", "al1", "/m/One/1.flac", None),
        row("c", "al2", "/m/Two/1.flac", None),
    ]));
    assert_eq!(grouping_of(&reader).1, RuleSource::None);
}

#[test]
fn what_was_seen_is_kept_across_a_restart() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-rules.json");
    let first = evidence_reader(Some(path.clone()));
    first.observe(&still(vec![
        row("a", "al1", "/m/One/1.flac", None),
        row("b", "al1", "/m/Two/2.flac", None),
    ]));
    drop(first);
    assert!(path.exists());

    let second = evidence_reader(Some(path));
    assert_eq!(
        second.rules(Some(1)),
        (
            LibraryRule::Seen {
                with_release: None,
                without_release: Some(Grouping::Tags)
            },
            RuleSource::Evidence
        )
    );
}

#[tokio::test]
async fn a_known_setting_replaces_what_was_seen_and_the_file_forgets_it() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-rules.json");
    let seeded = evidence_reader(Some(path.clone()));
    seeded.observe(&still(vec![
        row("a", "al1", "/m/One/1.flac", None),
        row("b", "al1", "/m/Two/2.flac", None),
    ]));
    drop(seeded);

    let time = Time::new();
    let settings = FakeSettings::new(true, vec![setting(Some(DEFAULT_ALBUM_PID))]);
    let reader = AlbumRuleReader::new(settings, time.clock(), Some(path.clone()));
    assert_eq!(reader.rules_waiting(Some(1)).await.1, RuleSource::Setting);
    let saved: Saved =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("json");
    assert!(saved.libraries.is_empty(), "{saved:?}");

    // And no evidence is formed for a library the setting rules.
    reader.observe(&still(vec![
        row("a", "al1", "/m/One/1.flac", None),
        row("b", "al1", "/m/Two/2.flac", None),
    ]));
    let saved: Saved =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("json");
    assert!(saved.libraries.is_empty(), "{saved:?}");
}

#[test]
fn a_damaged_file_loads_empty_and_is_written_whole_by_the_next_observation() {
    let dir = tempfile::tempdir().expect("a temp dir");
    for bytes in [b"{ not json".to_vec(), vec![0xff, 0xfe, 0x00, 0x41]] {
        let path = dir.path().join("album-rules.json");
        std::fs::write(&path, &bytes).expect("written");
        let reader = evidence_reader(Some(path.clone()));
        assert_eq!(grouping_of(&reader).1, RuleSource::None);
        reader.observe(&still(vec![
            row("a", "al1", "/m/One/1.flac", None),
            row("b", "al1", "/m/Two/2.flac", None),
        ]));
        let saved: Saved =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("json");
        assert_eq!(saved.libraries["1"].without_release, Some(Grouping::Tags));
    }
}

#[test]
fn a_file_that_could_not_be_read_at_boot_is_read_again_before_it_is_written_over() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-rules.json");
    // A folder where the file belongs: reading it is an IO error, not a damaged file.
    std::fs::create_dir(&path).expect("a folder");
    let reader = evidence_reader(Some(path.clone()));
    std::fs::remove_dir(&path).expect("gone");
    let earlier = Saved {
        libraries: BTreeMap::from([(
            "7".to_string(),
            Seen {
                with_release: None,
                without_release: Some(Grouping::Folder),
            },
        )]),
    };
    std::fs::write(&path, serde_json::to_string(&earlier).expect("json")).expect("written");

    reader.observe(&still(vec![
        row("a", "al1", "/m/One/1.flac", None),
        row("b", "al1", "/m/Two/2.flac", None),
    ]));
    let saved: Saved =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("json");
    assert_eq!(
        saved.libraries["7"].without_release,
        Some(Grouping::Folder),
        "what was there stays"
    );
    assert_eq!(saved.libraries["1"].without_release, Some(Grouping::Tags));
}

#[test]
fn a_file_that_still_cannot_be_read_is_never_written_over() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-rules.json");
    std::fs::create_dir(&path).expect("a folder");
    let reader = evidence_reader(Some(path.clone()));
    reader.observe(&still(vec![
        row("a", "al1", "/m/One/1.flac", None),
        row("b", "al1", "/m/Two/2.flac", None),
    ]));
    assert!(path.is_dir(), "the folder is still there");
    // What was seen is still held in memory.
    assert_eq!(grouping_of(&reader).1, RuleSource::Evidence);
}

// ---- Octo's own joins --------------------------------------------------------------------------

struct Joins(Vec<JoinRecord>);

impl JoinSource for Joins {
    fn joins(&self) -> Vec<JoinRecord> {
        self.0.clone()
    }
}

fn stamp(seconds: i64) -> (FileStamp, String) {
    let when = Utc.with_ymd_and_hms(2026, 11, 1, 10, 0, 0).unwrap() + TimeDelta::seconds(seconds);
    (
        FileStamp {
            size: 1000 + seconds,
            write_ticks: dotnet_ticks(when),
        },
        when.to_rfc3339(),
    )
}

fn record(entry: &str, lead: &str, lead_at: i64, target: &str, target_at: i64) -> JoinRecord {
    JoinRecord {
        entry_id: entry.into(),
        lead_id: lead.into(),
        lead_stamp: stamp(lead_at).0,
        target_id: target.into(),
        target_stamp: stamp(target_at).0,
        holds: true,
    }
}

/// The lead's and the target's rows after a join, each read by Navidrome at the given second
/// (None: not read), both carrying `release`.
fn joined_rows(
    lead_read: Option<i64>,
    target_read: Option<i64>,
    release: Option<&str>,
) -> Vec<LibrarySongRow> {
    let mut lead = row("lead", "al1", "/m/One/1.flac", release);
    let mut target = row("target", "al2", "/m/Two/1.flac", release);
    lead.updated_at = lead_read.map(|s| stamp(s).1);
    target.updated_at = target_read.map(|s| stamp(s).1);
    vec![lead, target]
}

fn folder_with_release() -> LibraryRule {
    LibraryRule::Seen {
        with_release: Some(Grouping::Folder),
        without_release: None,
    }
}

#[test]
fn a_join_with_a_shared_release_id_that_navidrome_has_read_shows_the_folder_rule_for_songs_with_ids() {
    let reader = evidence_reader(None);
    reader.use_joins(Arc::new(Joins(vec![record("e1", "lead", 5, "target", 6)])));
    // Without the join the rows alone show nothing: they carry a release id.
    let alone = evidence_reader(None);
    alone.observe(&still(joined_rows(Some(5), Some(6), Some("rel"))));
    assert_eq!(grouping_of(&alone).1, RuleSource::None);

    reader.observe(&still(joined_rows(Some(5), Some(6), Some("rel"))));
    assert_eq!(
        grouping_of(&reader),
        (folder_with_release(), RuleSource::Evidence)
    );
}

#[test]
fn a_join_of_songs_with_no_release_id_shows_the_folder_rule_for_songs_without() {
    let reader = evidence_reader(None);
    reader.use_joins(Arc::new(Joins(vec![record("e1", "lead", 5, "target", 6)])));
    // Songs with no album name: the rows' own evidence leaves those out, the join does not.
    let mut rows = joined_rows(Some(5), Some(6), None);
    for row in &mut rows {
        row.album_level_mut().columns.album.clear();
    }
    reader.observe(&still(rows));
    assert_eq!(
        grouping_of(&reader).0,
        LibraryRule::Seen {
            with_release: None,
            without_release: Some(Grouping::Folder)
        }
    );
}

#[test]
fn a_join_navidrome_has_not_read_shows_nothing_until_it_has() {
    let reader = evidence_reader(None);
    reader.use_joins(Arc::new(Joins(vec![record("e1", "lead", 5, "target", 6)])));
    // The target's row is from an earlier write (a case-only edit left the old time).
    reader.observe(&still(joined_rows(Some(5), Some(2), Some("rel"))));
    assert_eq!(grouping_of(&reader).1, RuleSource::None);
    reader.observe(&still(joined_rows(Some(5), None, Some("rel"))));
    assert_eq!(grouping_of(&reader).1, RuleSource::None);
    // A later read has it.
    reader.observe(&still(joined_rows(Some(5), Some(6), Some("rel"))));
    assert_eq!(
        grouping_of(&reader),
        (folder_with_release(), RuleSource::Evidence)
    );
}

#[test]
fn a_join_shows_nothing_when_the_songs_share_a_folder_differ_in_the_album_or_stopped_holding() {
    let joins = || Arc::new(Joins(vec![record("e1", "lead", 5, "target", 6)]));

    let same_folder = evidence_reader(None);
    same_folder.use_joins(joins());
    let mut rows = joined_rows(Some(5), Some(6), Some("rel"));
    rows[1].path = "/m/One/2.flac".into();
    same_folder.observe(&still(rows));
    assert_eq!(grouping_of(&same_folder).1, RuleSource::None);

    let mut changed = record("e1", "lead", 5, "target", 6);
    changed.holds = false;
    let moved_on = evidence_reader(None);
    moved_on.use_joins(Arc::new(Joins(vec![changed])));
    moved_on.observe(&still(joined_rows(Some(5), Some(6), Some("rel"))));
    assert_eq!(grouping_of(&moved_on).1, RuleSource::None);

    let mut other_label = joined_rows(Some(5), Some(6), Some("rel"));
    other_label[1].album_level_mut().set_tag("label", tag(&["X"]));
    let labelled = evidence_reader(None);
    labelled.use_joins(joins());
    labelled.observe(&still(other_label));
    assert_eq!(grouping_of(&labelled).1, RuleSource::None);

    let mut libraries = joined_rows(Some(5), Some(6), Some("rel"));
    libraries[1].library_id = Some(2);
    let apart = evidence_reader(None);
    apart.use_joins(joins());
    apart.observe(&still(libraries));
    assert_eq!(apart.rules(Some(2)).1, RuleSource::None);
    assert_eq!(apart.rules(Some(1)).1, RuleSource::None);
}

#[test]
fn a_join_that_made_the_songs_one_album_shows_a_tags_rule_and_never_a_folder_one() {
    let reader = evidence_reader(None);
    reader.use_joins(Arc::new(Joins(vec![record("e1", "lead", 5, "target", 6)])));
    let mut rows = joined_rows(Some(5), Some(6), Some("rel"));
    rows[1].album_id = rows[0].album_id.clone();
    reader.observe(&still(rows));
    // One album over two folders with one release id: what the rows show, not what the join did.
    assert_eq!(
        grouping_of(&reader).0,
        LibraryRule::Seen {
            with_release: Some(Grouping::Tags),
            without_release: None
        }
    );
}

#[tokio::test]
async fn a_setting_that_rules_every_library_builds_no_evidence_from_a_read() {
    use std::sync::atomic::Ordering;
    let time = Time::new();
    // Folder evidence for library 1: two albums alike in every tag, in two folders.
    let alike = || {
        vec![
            row("a", "al1", "/m/One/1.flac", None),
            row("b", "al2", "/m/Two/1.flac", None),
        ]
    };

    let ruled = reader(&FakeSettings::new(true, vec![setting(Some("folder"))]), &time);
    ruled.rules_waiting(None).await;
    ruled.observe(&still(alike()));
    assert_eq!(ruled.inner.evidence_built.load(Ordering::SeqCst), 0);

    // Each library ruled by its own setting, and none server-wide: no evidence either.
    let own = SettingRead::Read(Setting {
        libraries: vec![(1, Some("folder".into()))],
        global: None,
    });
    let each = reader(&FakeSettings::new(true, vec![own]), &time);
    each.rules_waiting(None).await;
    each.observe(&still(alike()));
    assert_eq!(each.inner.evidence_built.load(Ordering::SeqCst), 0);

    // The twin: a library no setting rules is still read for evidence.
    let other = SettingRead::Read(Setting {
        libraries: vec![(2, Some("folder".into()))],
        global: None,
    });
    let partial = reader(&FakeSettings::new(true, vec![other]), &time);
    partial.rules_waiting(None).await;
    partial.observe(&still(alike()));
    assert_eq!(partial.inner.evidence_built.load(Ordering::SeqCst), 1);
    assert_eq!(partial.rules(Some(1)).1, RuleSource::Evidence);
}

#[test]
fn a_whole_second_updated_at_is_the_stamp_of_that_second_and_an_old_fraction_still_matches() {
    let ticks = |text: &str| dotnet_ticks(datetime::parse_utc(text).expect("a time"));
    let stamp = ticks("2026-11-27T06:22:31Z");
    assert!(updated_at_is(Some("2026-11-27T06:22:31Z"), stamp));
    assert!(
        !updated_at_is(Some("2026-11-27T06:22:32Z"), stamp),
        "the next second"
    );
    // An entry recorded with a fraction before stamps were whole seconds, against the row of its
    // file once the mount cut the time to the second.
    let fraction = ticks("2026-11-27T06:22:31.570150111Z");
    assert!(updated_at_is(Some("2026-11-27T06:22:31Z"), fraction));
    assert!(updated_at_is(Some("2026-11-27T06:22:31.570150111Z"), fraction));
}
