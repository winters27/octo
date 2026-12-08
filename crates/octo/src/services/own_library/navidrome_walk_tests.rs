use std::collections::{BTreeSet, VecDeque};
use std::path::Path;

use futures::FutureExt;
use octo_library::AlbumFacts;
use octo_library::read::{AlbumSong, AudioProperties, Container, ExtractSource, ReadError};
use octo_library::rules::RuleSource;
use rusqlite::types::Value as SqlValue;
use serde::de::DeserializeOwned;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

use super::*;
use crate::services::own_library::album_rule::AlbumRuleReport;
use crate::services::own_library::clock::ManualClock;
use crate::services::own_library::schema::schema;

macro_rules! fixture {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../tests/fixtures/navidrome-0.64/",
            $name
        )))
        .expect("the fixture is JSON")["body"]
            .clone()
    };
}

const LAST: &str = "2026-11-22T04:06:26.69425059Z";
const LATER: &str = "2026-11-22T05:00:00Z";
const V64: &str = "0.64.2 (10114574)";
const KEY: &str = "test-key";

fn status(scanning: bool, last: &str, version: &str) -> Value {
    json!({ "subsonic-response": {
        "status": "ok", "version": "1.16.1", "type": "navidrome", "serverVersion": version,
        "scanStatus": { "scanning": scanning, "count": 1, "lastScan": last, "elapsedTime": 1_000_000_000i64 }
    }})
}

fn nd_row(id: &str, path: &str) -> Value {
    json!({
        "id": id, "libraryId": 1, "libraryPath": "/music", "path": path, "title": id,
        "album": "X", "albumId": "nd-album", "missing": false, "size": 100,
        "updatedAt": LATER, "createdAt": "2026-01-02T00:00:00Z", "birthTime": "2026-01-01T00:00:00Z"
    })
}

fn with(mut row: Value, key: &str, value: Value) -> Value {
    row[key] = value;
    row
}

fn raw_with_album(album: &str) -> String {
    RawRead {
        container: Container::Flac,
        source: ExtractSource::Rust,
        tags: BTreeMap::from([("album".to_owned(), vec![album.to_owned()])]),
        audio: AudioProperties::default(),
        has_picture: false,
        lyrics: BTreeMap::new(),
        picture_marks: None,
    }
    .stored()
    .raw
}

struct Script {
    /// Each read takes the front; the last one stays.
    statuses: VecDeque<Value>,
    libraries: Result<Value, SourceError>,
    config: Result<Value, SourceError>,
    songs: Vec<Value>,
    /// None: Navidrome does not offer the list (404).
    missing: Option<Vec<Value>>,
    albums: Vec<Value>,
    /// The first song page reports a total its rows do not reach.
    miscount_once: bool,
    asked: Vec<NativeList>,
}

impl Default for Script {
    fn default() -> Script {
        Script {
            statuses: VecDeque::from([status(false, LAST, V64)]),
            libraries: Ok(json!([{ "id": 1, "name": "Music Library", "path": "/music" }])),
            config: Err(SourceError::Refused {
                status: 404,
                line: "404 page not found".to_owned(),
            }),
            songs: Vec::new(),
            missing: Some(Vec::new()),
            albums: Vec::new(),
            miscount_once: false,
            asked: Vec::new(),
        }
    }
}

#[derive(Default)]
struct ScriptedSource {
    script: Mutex<Script>,
    memory: WalkMemory,
}

#[async_trait]
impl NavidromeSource for ScriptedSource {
    async fn scan_status(&self) -> Result<Value, SourceError> {
        let mut script = self.script.lock();
        let status = if script.statuses.len() > 1 {
            script.statuses.pop_front()
        } else {
            script.statuses.front().cloned()
        };
        Ok(status.expect("a scripted status"))
    }

    async fn libraries(&self) -> Result<Value, SourceError> {
        self.script.lock().libraries.clone()
    }

    async fn config(&self) -> Result<Value, SourceError> {
        self.script.lock().config.clone()
    }

    async fn page(
        &self,
        list: NativeList,
        start: usize,
        end: usize,
        _sort: SongSort,
    ) -> Result<RawPage<Value>, PageFailure> {
        let mut script = self.script.lock();
        script.asked.push(list);
        let rows = match list {
            NativeList::Songs => script.songs.clone(),
            NativeList::Missing => match &script.missing {
                Some(rows) => rows.clone(),
                None => {
                    return Err(PageFailure::Refused {
                        start,
                        status: 404,
                        line: "404 page not found".to_owned(),
                    });
                }
            },
            NativeList::Albums => script.albums.clone(),
        };
        let mut total = rows.len();
        if list == NativeList::Songs && script.miscount_once {
            script.miscount_once = false;
            total += 4;
        }
        let items: Vec<Value> = rows
            .into_iter()
            .skip(start)
            .take(end.saturating_sub(start))
            .collect();
        Ok(RawPage {
            raw: items.len(),
            items,
            total: Some(total),
        })
    }

    fn walk_memory(&self, list: NativeList) -> (WalkMemory, String) {
        (self.memory.clone(), list.memory_key("scripted"))
    }
}

/// Album ids are the rule and the album tag, so a test sets which rule matches Navidrome.
struct TestDeriver;

impl Deriver for TestDeriver {
    fn derive(
        &self,
        input: &DeriveInput<'_>,
        _settings: &NavidromeSettings,
        rules: &LibraryRules,
    ) -> Result<SongFacts, ReadError> {
        let album = input
            .raw
            .tags
            .get("album")
            .and_then(|values| values.first())
            .cloned()
            .unwrap_or_default();
        Ok(SongFacts {
            album_id: format!("{}/{album}", rules.album),
            ..SongFacts::default()
        })
    }

    fn derive_key(&self, _settings: &NavidromeSettings, _rules: &LibraryRules) -> String {
        KEY.to_owned()
    }

    fn album_of(&self, _songs: &[AlbumSong<'_>], _settings: &NavidromeSettings) -> AlbumFacts {
        AlbumFacts::default()
    }
}

fn refused(error: LibraryError) -> StoreError {
    StoreError::Refused(error.to_string())
}

fn skip_of(outcome: SyncOutcome) -> Skip {
    match outcome {
        SyncOutcome::Skipped(skip) => skip,
        other => panic!("not skipped: {other:?}"),
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    store: Store,
    lib: i64,
    source: Arc<ScriptedSource>,
    sync: NavidromeSync,
    state: LibraryStateCell,
    scan: ScanNoticeCell,
}

impl Rig {
    /// A store in a temporary folder with one library, Navidrome's library 1, at `prefix`.
    async fn new(prefix: &str) -> Rig {
        let dir = tempfile::tempdir().expect("a temporary folder");
        let store = Store::open(dir.path().join("library.db"), schema()).expect("the store opens");
        store.opened().await.expect("the store is open");
        let prefix = LibPath::from_text(prefix);
        let lib = store
            .write(move |ctx| {
                Ok(meta::create_library(
                    ctx,
                    "Music",
                    Path::new("/music"),
                    1,
                    &prefix,
                    1_000,
                )?)
            })
            .await
            .expect("the library row");
        let source = Arc::new(ScriptedSource::default());
        let state = LibraryStateCell::new();
        let scan = ScanNoticeCell::new(ScanNotice::default());
        let sync = NavidromeSync::new(SyncParts {
            lib,
            store: store.clone(),
            source: source.clone(),
            deriver: Arc::new(TestDeriver),
            state: state.clone(),
            scan: scan.clone(),
            clock: ManualClock::new(60_000),
        });
        Rig {
            _dir: dir,
            store,
            lib,
            source,
            sync,
            state,
            scan,
        }
    }

    fn script(&self) -> parking_lot::MutexGuard<'_, Script> {
        self.source.script.lock()
    }

    /// A present song derived under the test key.
    async fn song(&self, id: &str, path: &[u8]) -> i64 {
        let (lib, id, path) = (self.lib, id.to_owned(), path.to_vec());
        self.store
            .write(move |ctx| {
                ctx.execute(
                    "INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, birth_utc, created_utc,
                         created_source, updated_utc, derive_key)
                     VALUES (?1, 'minted', ?2, ?3, ?3, 1000, 1000, 'first-sight', 1000, ?4)",
                    params![id, lib, path, KEY],
                )?;
                Ok(ctx.last_insert_rowid())
            })
            .await
            .expect("the song row")
    }

    async fn exec(&self, sql: &'static str, values: Vec<SqlValue>) {
        self.store
            .write(move |ctx| {
                ctx.execute(sql, rusqlite::params_from_iter(values))?;
                Ok(())
            })
            .await
            .expect("written");
    }

    async fn set_rules(&self, rules: LibraryRules) {
        let lib = self.lib;
        self.store
            .write(move |ctx| meta::set_json(ctx, &meta::keys::rules(lib), &rules).map_err(refused))
            .await
            .expect("the rules");
    }

    /// A proven whole pass ends now.
    async fn passed(&self) {
        let lib = self.lib;
        self.store
            .write(move |ctx| {
                let pass = meta::next_pass(ctx).map_err(refused)?;
                let last = LastWholePass {
                    pass,
                    ended_ms: 50_000,
                    proven: true,
                };
                meta::set_json(ctx, &meta::keys::last_whole_pass(lib), &last).map_err(refused)
            })
            .await
            .expect("a whole pass");
    }

    /// The first sync sees Navidrome's scan and asks for a pass; the pass ends.
    async fn ready(&self) {
        let outcome = self.sync.sync(SyncTrigger::ScanEnded).await.expect("synced");
        assert!(matches!(outcome, SyncOutcome::NeedsPass), "{outcome:?}");
        self.passed().await;
    }

    async fn adopted(&self) -> Box<Adopted> {
        match self.sync.sync(SyncTrigger::ScanEnded).await.expect("synced") {
            SyncOutcome::Adopted(adopted) => adopted,
            other => panic!("not adopted: {other:?}"),
        }
    }

    async fn id_of(&self, sk: i64) -> String {
        self.store
            .read(move |conn| conn.query_row("SELECT id FROM song WHERE sk = ?1", [sk], |row| row.get(0)))
            .await
            .expect("the row")
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |conn| conn.query_row(sql, [], |row| row.get(0)))
            .await
            .expect("counted")
    }

    async fn latest<T: DeserializeOwned + Send + 'static>(&self, kind: ReportKind) -> Option<T> {
        self.store
            .read(move |conn| Ok(reports::latest_body::<T>(conn, kind)))
            .await
            .expect("read")
            .expect("the report reads")
    }

    async fn decisions(&self) -> Vec<Value> {
        self.store
            .read(|conn| Ok(reports::list(conn, ReportKind::AlbumRule, 10)))
            .await
            .expect("read")
            .expect("the reports read")
            .into_iter()
            .map(|report| report.body["decision"].clone())
            .collect()
    }

    async fn meta_json<T: DeserializeOwned + Send + 'static>(&self, key: String) -> Option<T> {
        self.store
            .read(move |conn| Ok(meta::get_json::<T>(conn, &key)))
            .await
            .expect("read")
            .expect("the value reads")
    }

    async fn close(self) {
        self.store.close().await;
    }
}

#[test]
fn settings_come_from_navidromes_config_by_path() {
    let settings = settings_from_config(&fixture!("s4-config-default.json"), &RULE_TABLES[0]);
    assert_eq!(settings.pid_album, RULE_TABLES[0].album);
    assert_eq!(settings.pid_track, RULE_TABLES[0].track);
    assert_eq!(settings.artist_joiner, " \u{2022} ");
    assert!(settings.follow_symlinks);
    assert_eq!(settings.recently_added_by, RecentlyAddedBy::Scan);
    assert_eq!(
        settings.assumed_default,
        ["respect_no_media", "tags"]
            .map(str::to_owned)
            .into_iter()
            .collect::<BTreeSet<String>>()
    );
    let folder = settings_from_config(&fixture!("s4-config-pid-album-folder.json"), &RULE_TABLES[1]);
    assert_eq!(folder.pid_album, "musicbrainz_albumid|folder");
}

#[test]
fn a_full_config_sets_every_setting_and_other_shapes_keep_the_default() {
    let answer = json!({ "config": {
        "pid": { "album": "folder", "track": "title" },
        "Scanner": {
            "ArtistJoiner": " / ", "ArtistSplitExceptions": ["AC/DC"], "GenreSeparators": ";",
            "FollowSymlinks": false, "IgnoreDotFolders": false, "RespectNoMedia": true,
            "PurgeMissing": "Full", "GroupAlbumReleases": true
        },
        "Tags": { "genre": { "split": [";"] } },
        "IgnoredArticles": "The", "PreferSortTags": true, "RecentlyAddedByModTime": true,
        "Subsonic": { "AppendAlbumVersion": false, "AppendSubtitle": false },
        "EnableMediaFileCoverArt": false, "IndexGroups": "A B"
    }});
    let settings = settings_from_config(&answer, &RULE_TABLES[1]);
    assert!(
        settings.assumed_default.is_empty(),
        "{:?}",
        settings.assumed_default
    );
    assert_eq!(settings.pid_album, "folder");
    assert_eq!(settings.recently_added_by, RecentlyAddedBy::ModTime);
    assert_eq!(settings.purge_missing, PurgeMissing::Full);
    assert_eq!(settings.artist_split_exceptions, ["AC/DC"]);
    assert!(settings.group_album_releases && settings.respect_no_media && !settings.follow_symlinks);

    let odd = settings_from_config(
        &json!({ "config": { "PreferSortTags": "yes", "PID": { "Album": "" } } }),
        &RULE_TABLES[1],
    );
    assert!(odd.assumed_default.contains("prefer_sort_tags"));
    assert!(odd.assumed_default.contains("pid_album"));
    assert_eq!(odd.pid_album, RULE_TABLES[1].album);
    assert!(!odd.prefer_sort_tags);
}

#[test]
fn a_refused_config_keeps_the_stored_settings_marked_stale() {
    let read = settings_from_config(&fixture!("s4-config-default.json"), &RULE_TABLES[0]);
    let (kept, how) = settings_when_refused(Some(read.clone()), &RULE_TABLES[0], 7_000);
    assert_eq!(how, SettingsRead::Kept);
    assert_eq!(kept.stale_since_ms, Some(7_000));
    assert_eq!(kept.pid_album, read.pid_album);
    let (again, _) = settings_when_refused(Some(kept), &RULE_TABLES[0], 9_000);
    assert_eq!(again.stale_since_ms, Some(7_000));

    let (none, how) = settings_when_refused(None, &RULE_TABLES[1], 7_000);
    assert_eq!(how, SettingsRead::Refused);
    assert_eq!(none.assumed_default.len(), SETTING_PATHS.len());
    assert_eq!(none.stale_since_ms, None);
    assert_eq!(none.pid_album, RULE_TABLES[1].album);
}

#[test]
fn version_lines_follow_the_rule_tables() {
    let (ported, table) = VersionReport::for_version(Some(V64));
    assert_eq!(ported.fit, VersionFit::Ported);
    assert_eq!(table.version, RULE_TABLES[0].version);
    assert!(ported.import_allowed && !ported.path_only && ported.line.is_none());

    let (newer, table) = VersionReport::for_version(Some("0.66.0"));
    assert_eq!(newer.fit, VersionFit::Newer);
    assert_eq!(table.version, RULE_TABLES[1].version);
    assert_eq!(newer.line.as_deref(), Some(NEWER_LINE));
    assert!(!newer.import_allowed && !newer.path_only);

    let (older, table) = VersionReport::for_version(Some("0.54.5 (287079a9)"));
    assert_eq!(older.fit, VersionFit::Older);
    assert_eq!(table.version, RULE_TABLES[0].version);
    assert_eq!(older.line.as_deref(), Some(OLDER_LINE));
    assert!(older.path_only && !older.import_allowed);
    assert_eq!(older.floor, "0.64.2");

    let (unknown, table) = VersionReport::for_version(None);
    assert_eq!(unknown.fit, VersionFit::Unknown);
    assert_eq!(table.version, RULE_TABLES[1].version);
    assert_eq!(unknown.line.as_deref(), Some(UNKNOWN_LINE));
}

#[test]
fn the_scan_mark_reads_lastscan_and_when_the_scan_began() {
    let mark = read_scan_mark(&fixture!("s13-scan-status-idle-0.64.2.json")).expect("reads");
    assert!(!mark.scanning);
    assert_eq!(mark.last_scan.as_deref(), Some(LAST));
    assert_eq!(mark.server_version.as_deref(), Some(V64));
    let end = parse_time_ms(LAST).expect("a time");
    assert_eq!(mark.scan_start_ms(), Some(end - 694));

    let old = read_scan_mark(&fixture!("s8-scan-status-0.54.5.json")).expect("reads");
    assert_eq!(old.elapsed_ns, 0);

    let never = read_scan_mark(&status(false, "0001-01-01T00:00:00Z", V64)).expect("reads");
    assert_eq!(never.last_scan, None);

    let failed = json!({ "subsonic-response": {
        "status": "failed", "error": { "code": 50, "message": "not authorized" }
    }});
    assert_eq!(
        read_scan_mark(&failed),
        Err(SourceError::Refused {
            status: 200,
            line: "not authorized".to_owned()
        })
    );
    let no_flag = json!({ "subsonic-response": { "status": "ok", "scanStatus": { "lastScan": LAST } } });
    assert!(matches!(read_scan_mark(&no_flag), Err(SourceError::Down(_))));
    assert!(matches!(
        read_scan_mark(&status(false, "yesterday", V64)),
        Err(SourceError::Down(_))
    ));
}

#[test]
fn go_lossy_replaces_each_invalid_byte() {
    assert_eq!(go_lossy(b"caf\xe9.flac"), "caf\u{fffd}.flac");
    // A cut sequence is two bytes, so two replacements, where Rust's lossy text writes one.
    assert_eq!(go_lossy(b"a\xe2\x82b"), "a\u{fffd}\u{fffd}b");
    assert_eq!(go_lossy(b"\xed\xa0\x80"), "\u{fffd}\u{fffd}\u{fffd}");
    assert_eq!(go_lossy("café".as_bytes()), "café");
}

#[test]
fn library_relative_strips_only_the_library_folder() {
    assert_eq!(library_relative("Artist/a.flac", "/music"), "Artist/a.flac");
    assert_eq!(
        library_relative("/music/Artist/a.flac", "/music"),
        "Artist/a.flac"
    );
    assert_eq!(
        library_relative("/music/Artist/a.flac", "/music/"),
        "Artist/a.flac"
    );
    assert_eq!(library_relative("/musicx/a.flac", "/music"), "/musicx/a.flac");
    assert_eq!(library_relative("/music/a.flac", ""), "/music/a.flac");
}

#[test]
fn the_page_gate_holds_two_pages() {
    let gate = PageGate::new();
    assert_eq!(gate.wait().now_or_never(), Some(true));
    assert!(gate.take());
    assert!(gate.take());
    assert_eq!(gate.wait().now_or_never(), None);
    assert!(!gate.take());
    gate.done();
    assert_eq!(gate.wait().now_or_never(), Some(true));
    gate.close();
    assert_eq!(gate.wait().now_or_never(), Some(false));
}

#[tokio::test]
async fn waits_for_a_whole_pass_after_the_scan_then_adopts_by_path() {
    let rig = Rig::new("Music").await;
    let sk = rig.song("o-a", b"a.flac").await;
    // A pass that ended before Octo saw Navidrome's scan does not count.
    rig.passed().await;
    rig.script().songs = vec![nd_row("nd-a", "Music/a.flac")];
    let outcome = rig.sync.sync(SyncTrigger::ScanEnded).await.expect("synced");
    assert!(matches!(outcome, SyncOutcome::NeedsPass), "{outcome:?}");
    assert_eq!(rig.state.get().adoption, Adoption::Waiting);
    assert_eq!(rig.id_of(sk).await, "o-a");

    rig.passed().await;
    let adopted = rig.adopted().await;
    assert_eq!(adopted.report.matched, 1);
    assert_eq!(rig.id_of(sk).await, "nd-a");
    assert_eq!(rig.state.get().adoption, Adoption::Adopted);
    rig.close().await;
}

#[tokio::test]
async fn other_libraries_rows_are_left_out() {
    let rig = Rig::new("").await;
    let sk = rig.song("o-a", b"a.flac").await;
    rig.script().songs = vec![with(nd_row("nd-a", "a.flac"), "libraryId", json!(2))];
    rig.ready().await;
    let adopted = rig.adopted().await;
    assert_eq!(adopted.report.matched, 0);
    assert_eq!(rig.id_of(sk).await, "o-a");
    let parity: ParityReport = rig.latest(ReportKind::Parity).await.expect("a parity report");
    assert_eq!(parity.other_library_rows, 1);
    assert_eq!(parity.navidrome_rows, 0);
    rig.close().await;
}

#[tokio::test]
async fn a_scan_during_the_walk_adopts_nothing() {
    let rig = Rig::new("").await;
    let sk = rig.song("o-a", b"a.flac").await;
    rig.script().songs = vec![nd_row("nd-a", "a.flac")];
    rig.ready().await;

    rig.script().statuses = VecDeque::from([status(false, LAST, V64), status(false, LATER, V64)]);
    let outcome = rig.sync.sync(SyncTrigger::ScanEnded).await.expect("synced");
    assert_eq!(skip_of(outcome), Skip::ScanMoved);
    assert_eq!(rig.id_of(sk).await, "o-a");
    assert_eq!(
        rig.count("SELECT count(*) FROM report WHERE kind = 'adoption'")
            .await,
        0
    );

    rig.script().statuses = VecDeque::from([status(true, LAST, V64)]);
    let outcome = rig.sync.sync(SyncTrigger::ScanEnded).await.expect("synced");
    assert_eq!(skip_of(outcome), Skip::Scanning);

    rig.script().statuses = VecDeque::from([status(false, "0001-01-01T00:00:00Z", V64)]);
    let outcome = rig.sync.sync(SyncTrigger::ScanEnded).await.expect("synced");
    assert_eq!(skip_of(outcome), Skip::NeverScanned);
    assert_eq!(rig.id_of(sk).await, "o-a");
    rig.close().await;
}

#[tokio::test]
async fn a_config_that_does_not_answer_skips_the_walk() {
    let rig = Rig::new("").await;
    rig.script().config = Err(SourceError::Down("connection refused".to_owned()));
    let outcome = rig.sync.sync(SyncTrigger::ScanEnded).await.expect("synced");
    assert_eq!(
        skip_of(outcome),
        Skip::Down {
            what: "config",
            error: "connection refused".to_owned()
        }
    );
    rig.script().config = Err(SourceError::NoIdentity);
    let outcome = rig.sync.sync(SyncTrigger::ScanEnded).await.expect("synced");
    assert_eq!(skip_of(outcome), Skip::NoIdentity);
    rig.close().await;
}

#[tokio::test]
async fn a_one_walk_winner_confirms_at_once_and_switches() {
    let rig = Rig::new("").await;
    let a = rig.song("o-a", b"a.flac").await;
    let b = rig.song("o-b", b"b.flac").await;
    for (sk, album) in [(a, "X"), (b, "Y")] {
        rig.exec(
            "UPDATE song SET raw = ?2 WHERE sk = ?1",
            vec![SqlValue::Integer(sk), SqlValue::Text(raw_with_album(album))],
        )
        .await;
    }
    rig.set_rules(LibraryRules::defaults(&RULE_TABLES[1])).await;
    rig.script().songs = vec![
        with(nd_row("nd-a", "a.flac"), "albumId", json!("folder/X")),
        with(nd_row("nd-b", "b.flac"), "albumId", json!("folder/Y")),
    ];
    rig.ready().await;

    let adopted = rig.adopted().await;
    assert_eq!(adopted.decision, Some(Decision::Switched));
    assert_eq!(rig.decisions().await, [json!("switched"), json!("challenged")]);
    let rules: LibraryRules = rig
        .meta_json(meta::keys::rules(rig.lib))
        .await
        .expect("rules stored");
    assert_eq!(rules.album, "folder");
    assert_eq!(rules.album_source, RuleSource::Tested);
    rig.close().await;
}

#[tokio::test]
async fn parity_counts_rows_only_one_side_holds() {
    let rig = Rig::new("").await;
    rig.song("o-a", b"a.flac").await;
    let b = rig.song("o-b", b"b.flac").await;
    rig.song("o-c", b"c.flac").await;
    rig.exec(
        "UPDATE song SET extract_source = 'ffprobe' WHERE sk = ?1",
        vec![SqlValue::Integer(b)],
    )
    .await;
    rig.script().songs = vec![nd_row("nd-a", "a.flac"), nd_row("nd-n", "n.flac")];
    rig.ready().await;
    rig.adopted().await;

    let parity: ParityReport = rig.latest(ReportKind::Parity).await.expect("a parity report");
    assert_eq!(parity.matched, 1);
    assert_eq!(parity.rows_differing, 1);
    assert_eq!(parity.octo_not_rederived, 0);
    assert_eq!(parity.navidrome_only.examples, ["n.flac"]);
    assert_eq!(parity.octo_only.examples, ["c.flac"]);
    assert_eq!(parity.octo_only_ffprobe.examples, ["b.flac"]);
    assert_eq!(parity.walk_facts.song_rows, 2);
    rig.close().await;
}

#[tokio::test]
async fn below_the_floor_adopts_by_path_only() {
    let rig = Rig::new("").await;
    let sk = rig.song("o-a", b"a.flac").await;
    rig.script().statuses = VecDeque::from([status(false, LAST, "0.54.5 (287079a9)")]);
    rig.script().songs = vec![nd_row("nd-a", "a.flac")];
    rig.ready().await;

    let adopted = rig.adopted().await;
    assert!(adopted.report.path_only);
    assert_eq!(adopted.decision, None);
    assert_eq!(rig.id_of(sk).await, "nd-a");
    assert!(
        rig.latest::<AlbumRuleReport>(ReportKind::AlbumRule)
            .await
            .is_none()
    );
    let version: VersionReport = rig.latest(ReportKind::Version).await.expect("a version report");
    assert_eq!(version.line.as_deref(), Some(OLDER_LINE));
    assert!(!rig.script().asked.contains(&NativeList::Albums));
    rig.close().await;
}

#[tokio::test]
async fn the_timer_skips_when_nothing_changed_and_poll_scan_sets_the_notice() {
    let rig = Rig::new("").await;
    rig.song("o-a", b"a.flac").await;
    rig.script().songs = vec![nd_row("nd-a", "a.flac")];
    rig.ready().await;
    rig.adopted().await;

    let outcome = rig.sync.sync(SyncTrigger::Timer).await.expect("synced");
    assert_eq!(skip_of(outcome), Skip::Unchanged);

    rig.script().statuses = VecDeque::from([status(true, LAST, V64)]);
    let mark = rig.sync.poll_scan().await.expect("read");
    assert!(mark.scanning);
    assert_eq!(
        rig.scan.get(),
        ScanNotice {
            scanning: true,
            last_scan: Some(LAST.to_owned())
        }
    );
    rig.close().await;
}

#[tokio::test]
async fn the_missing_list_adds_rows_the_song_list_lacks() {
    let rig = Rig::new("").await;
    rig.song("o-a", b"a.flac").await;
    rig.script().songs = vec![nd_row("nd-a", "a.flac")];
    rig.script().missing = Some(vec![
        nd_row("nd-a", "a.flac"),
        with(nd_row("nd-m", "m.flac"), "missing", json!(true)),
    ]);
    rig.ready().await;

    let adopted = rig.adopted().await;
    assert_eq!(adopted.report.inserted_missing.examples, ["m.flac"]);
    assert_eq!(
        rig.count("SELECT count(*) FROM song WHERE id = 'nd-m' AND rel_path IS NULL")
            .await,
        1
    );
    let parity: ParityReport = rig.latest(ReportKind::Parity).await.expect("a parity report");
    assert!(parity.walk_facts.missing_list);
    assert_eq!(parity.walk_facts.missing_rows, 1);
    assert_eq!(parity.navidrome_rows, 2);
    assert_eq!(parity.navidrome_missing_rows, 1);

    // Not offered: the song list's own flags are used alone.
    rig.script().missing = None;
    rig.adopted().await;
    let parity: ParityReport = rig.latest(ReportKind::Parity).await.expect("a parity report");
    assert!(!parity.walk_facts.missing_list);
    rig.close().await;
}

#[tokio::test]
async fn a_refused_library_list_uses_no_library_rule() {
    let rig = Rig::new("").await;
    let sk = rig.song("o-a", b"a.flac").await;
    rig.script().songs = vec![nd_row("nd-a", "a.flac")];
    rig.script().libraries = Err(SourceError::Refused {
        status: 404,
        line: "404 page not found".to_owned(),
    });
    rig.ready().await;
    rig.adopted().await;
    assert_eq!(rig.id_of(sk).await, "nd-a");
    let rule: AlbumRuleReport = rig.latest(ReportKind::AlbumRule).await.expect("a rule report");
    assert!(
        rule.candidates
            .iter()
            .all(|candidate| candidate.source != RuleSource::Property)
    );

    rig.script().libraries = Ok(json!([{ "id": 1, "path": "/music", "pidAlbum": "folder" }]));
    rig.adopted().await;
    let rule: AlbumRuleReport = rig.latest(ReportKind::AlbumRule).await.expect("a rule report");
    assert!(
        rule.candidates
            .iter()
            .any(|candidate| candidate.source == RuleSource::Property && candidate.album == "folder")
    );

    rig.script().libraries = Ok(json!([{ "id": 2, "path": "/members/alex" }]));
    let outcome = rig.sync.sync(SyncTrigger::ScanEnded).await.expect("synced");
    assert_eq!(skip_of(outcome), Skip::LibraryNotListed { id: 1 });
    rig.close().await;
}

#[tokio::test]
async fn odd_names_match_by_navidromes_text() {
    let rig = Rig::new("").await;
    let cafe = rig.song("o-cafe", b"caf\xe9.flac").await;
    let first = rig.song("o-x1", b"x\xe9.flac").await;
    let second = rig.song("o-x2", b"x\xe8.flac").await;
    rig.script().songs = vec![
        nd_row("nd-cafe", "caf\u{fffd}.flac"),
        nd_row("nd-x", "x\u{fffd}.flac"),
    ];
    rig.ready().await;
    rig.adopted().await;

    assert_eq!(rig.id_of(cafe).await, "nd-cafe");
    // Two of Octo's files show as one text: neither is guessed.
    assert_eq!(rig.id_of(first).await, "o-x1");
    assert_eq!(rig.id_of(second).await, "o-x2");
    let parity: ParityReport = rig.latest(ReportKind::Parity).await.expect("a parity report");
    assert_eq!(parity.odd_names.examples, ["x\u{fffd}.flac"]);
    rig.close().await;
}

#[tokio::test]
async fn a_settings_change_holds_rows_until_navidrome_rescans() {
    const RESCAN: &str = "2026-11-22T06:00:00Z";
    let rig = Rig::new("").await;
    rig.song("o-a", b"a.flac").await;
    rig.script().songs = vec![nd_row("nd-a", "a.flac")];
    rig.ready().await;
    rig.adopted().await;
    let parity: ParityReport = rig.latest(ReportKind::Parity).await.expect("a parity report");
    assert_eq!(parity.matched, 1);

    // Another library's sync already stored the new settings; this library still sees the change.
    let changed = json!({ "config": { "IgnoredArticles": "The" } });
    let stored = settings_from_config(&changed, &RULE_TABLES[0]);
    rig.store
        .write(move |ctx| meta::set_json(ctx, meta::keys::NAVIDROME_SETTINGS, &stored).map_err(refused))
        .await
        .expect("the settings");
    rig.script().config = Ok(changed);
    rig.adopted().await;
    let parity: ParityReport = rig.latest(ReportKind::Parity).await.expect("a parity report");
    assert_eq!(parity.matched, 0);
    assert_eq!(parity.navidrome_not_rescanned, 1);

    // Navidrome scans again: rows it updated from that scan's start on are compared again.
    rig.script().statuses = VecDeque::from([status(false, RESCAN, V64)]);
    rig.ready().await;
    rig.script().songs = vec![with(
        nd_row("nd-a", "a.flac"),
        "updatedAt",
        json!("2026-11-22T05:59:59.500Z"),
    )];
    rig.adopted().await;
    let parity: ParityReport = rig.latest(ReportKind::Parity).await.expect("a parity report");
    assert_eq!(parity.matched, 1);
    assert_eq!(parity.navidrome_not_rescanned, 0);
    rig.close().await;
}

#[tokio::test]
async fn a_restarted_walk_forgets_what_it_read() {
    let rig = Rig::new("").await;
    rig.song("o-a", b"a.flac").await;
    rig.script().songs = vec![nd_row("nd-a", "a.flac")];
    rig.ready().await;
    rig.script().miscount_once = true;

    let adopted = rig.adopted().await;
    assert_eq!(adopted.report.duplicate_paths.count, 0);
    let parity: ParityReport = rig.latest(ReportKind::Parity).await.expect("a parity report");
    assert_eq!(parity.navidrome_rows, 1);
    assert_eq!(parity.matched, 1);
    let songs_asked = rig
        .script()
        .asked
        .iter()
        .filter(|list| **list == NativeList::Songs)
        .count();
    assert_eq!(songs_asked, 2);
    rig.close().await;
}

#[tokio::test]
async fn a_live_source_reads_navidrome_through_the_admin() {
    use crate::services::family::navidrome_admin::tests::{admin_for, navidrome};

    let server = navidrome().await;
    Mock::given(method("GET"))
        .and(path("/rest/getScanStatus"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture!("s13-scan-status-idle-0.64.2.json")))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/config/config"))
        .respond_with(ResponseTemplate::new(404).set_body_string("404 page not found\n"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/library"))
        .respond_with(ResponseTemplate::new(502).set_body_string("bad gateway"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/missing"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-total-count", "1")
                .set_body_json(json!([nd_row("nd-m", "m.flac")])),
        )
        .mount(&server)
        .await;
    let (admin, identity, settings) = admin_for(&server.uri());
    let api = Arc::new(NavidromePlaylistApi::new(
        crate::services::http_client_factory::default_client(),
        identity,
        settings,
    ));
    let live = LiveNavidrome::new(admin, api);

    let mark = read_scan_mark(&live.scan_status().await.expect("answered")).expect("reads");
    assert_eq!(mark.last_scan.as_deref(), Some(LAST));
    assert_eq!(
        live.config().await,
        Err(SourceError::Refused {
            status: 404,
            line: "404 page not found".to_owned()
        })
    );
    assert!(matches!(live.libraries().await, Err(SourceError::Down(_))));
    let page = live
        .page(NativeList::Missing, 0, 1000, SongSort::Id)
        .await
        .expect("a page");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.total, Some(1));
    let (_, key) = live.walk_memory(NativeList::Missing);
    assert!(key.ends_with("#missing"));
}

#[test]
fn stored_readers_answer_what_the_sync_stored_and_the_defaults_before() {
    let conn = crate::services::own_library::schema::test_db::conn();
    let lib = crate::services::own_library::schema::test_db::add_library(&conn);
    let before = stored_readers(&conn, lib).expect("read");
    assert_eq!(before.version, None);
    assert_eq!(before.settings.pid_album, newest_table().album);
    assert_eq!(before.rules, LibraryRules::defaults(newest_table()));

    let (report, table) = VersionReport::for_version(Some(V64));
    let mut settings = defaults_for(table);
    settings.pid_album = "musicbrainz_albumid|albumartistid|album".to_owned();
    let mut rules = LibraryRules::defaults(table);
    rules.group_album_releases = !rules.group_album_releases;
    meta::set_json(&conn, meta::keys::NAVIDROME_VERSION, &report).expect("stored");
    meta::set_json(&conn, meta::keys::NAVIDROME_SETTINGS, &settings).expect("stored");
    meta::set_json(&conn, &meta::keys::rules(lib), &rules).expect("stored");
    let after = stored_readers(&conn, lib).expect("read");
    assert_eq!(after.version, NavidromeVersion::parse(V64));
    assert_eq!(after.settings, settings);
    assert_eq!(after.rules, rules);
}

#[test]
fn a_skip_has_words_only_when_a_person_should_know() {
    for quiet in [
        Skip::Scanning,
        Skip::NeverScanned,
        Skip::ScanMoved,
        Skip::Unchanged,
    ] {
        assert_eq!(quiet.line(), None, "{quiet:?}");
    }
    for told in [
        Skip::NoIdentity,
        Skip::Refused {
            what: "config",
            status: 403,
            line: "no".to_owned(),
        },
        Skip::Down {
            what: "scan status",
            error: "refused".to_owned(),
        },
        Skip::NoLibraryRow,
        Skip::LibraryNotListed { id: 2 },
        Skip::Walk {
            list: "song",
            error: "cut".to_owned(),
        },
    ] {
        assert!(told.line().is_some_and(|line| !line.is_empty()), "{told:?}");
    }
}
