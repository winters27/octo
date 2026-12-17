//! Moves of databases real Navidrome versions made (`crates/octo/testdata/navidrome`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read as _;
use std::path::PathBuf;
use std::time::Duration;

use octo_core::settings::{AppSettings, ServerMode};
use rusqlite::{Connection, params};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::nd_tables::navidrome_ns;
use super::reader::{
    NEWEST_TESTED_NAVIDROME_MIGRATION, NavidromeSnapshot, inspect_navidrome_db, read_navidrome_snapshot,
};
use super::tests::write_tagged_mp3;
use super::{
    MigrationOptions, MigrationReport, library_map, reconcile_pending_source_aliases, run_navidrome_migration,
};
use crate::app::{AppState, TestServices};
use crate::services::accounts::{CreateUserInput, UserRoles};
use crate::services::own_library::kinds::{PassKind, PassPhase};
use crate::services::own_library::state::PassNow;
use crate::services::playlist_files;
use crate::services::user_data::{ItemType, PlayQueueRecord, USERDATA_SCHEMA, UserAnnotation, format_utc};

const VERSIONS: &[(&str, &[u8])] = &[
    (
        "0.52.0",
        include_bytes!("../../../testdata/navidrome/navidrome-0.52.0.db.gz"),
    ),
    (
        "0.65.0",
        include_bytes!("../../../testdata/navidrome/navidrome-0.65.0.db.gz"),
    ),
    (
        "0.52-to-0.65",
        include_bytes!("../../../testdata/navidrome/navidrome-0.52-to-0.65.db.gz"),
    ),
    (
        "develop",
        include_bytes!("../../../testdata/navidrome/navidrome-develop.db.gz"),
    ),
];

type Row = Vec<Option<String>>;

struct Kit {
    dir: tempfile::TempDir,
    state: octo_gate_ticket::Guarded<AppState>,
    opts: MigrationOptions,
    stop: CancellationToken,
    library: Option<JoinHandle<()>>,
}

impl Kit {
    /// Octo in Octo mode with its library not started, beside the database `version` made.
    fn new(version: &str) -> Kit {
        let dir = tempfile::tempdir().expect("tempdir");
        for folder in ["config", "music", "music2"] {
            std::fs::create_dir_all(dir.path().join(folder)).expect("folder");
        }
        let packed = VERSIONS
            .iter()
            .find(|(name, _)| *name == version)
            .expect("version")
            .1;
        let mut database = Vec::new();
        flate2::read::GzDecoder::new(packed)
            .read_to_end(&mut database)
            .expect("unpack");
        let path = dir.path().join("navidrome.db");
        std::fs::write(&path, database).expect("navidrome.db");

        let music = dir.path().join("music");
        let mut settings = AppSettings::default();
        settings.server.mode = ServerMode::Octo;
        settings.subsonic.url = None;
        settings.subsonic.auto_detect_download_path = false;
        settings.subsonic.enable_search_discovery = false;
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(dir.path().join("config")),
                deezer_base_url: Some("http://127.0.0.1:1".to_string()),
                last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
                raw_settings: vec![(
                    "Library:DownloadPath".to_string(),
                    music.to_string_lossy().into_owned(),
                )],
                ..Default::default()
            },
        );
        state.music_folder.set_for_tests(&music);
        let opts = MigrationOptions {
            db_path: path.to_string_lossy().into_owned(),
            ..Default::default()
        };
        Kit {
            dir,
            state,
            opts,
            stop: CancellationToken::new(),
            library: None,
        }
    }

    fn music(&self) -> PathBuf {
        self.dir.path().join("music")
    }

    fn navidrome(&self) -> Connection {
        Connection::open(&self.opts.db_path).expect("navidrome.db")
    }

    fn snapshot(&self) -> NavidromeSnapshot {
        read_navidrome_snapshot(self.opts.db_path.as_ref(), None).expect("snapshot")
    }

    async fn run(&self) -> MigrationReport {
        run_navidrome_migration(&self.state, &self.opts)
            .await
            .expect("move")
    }

    /// The songs `mara` has starred, as Navidrome knows them.
    fn starred_by_mara(&self) -> Vec<String> {
        self.snapshot()
            .annotations
            .into_iter()
            .filter(|ann| ann.username == "mara" && ann.item_type == "song" && ann.starred)
            .map(|ann| ann.item_id)
            .collect()
    }

    /// Puts Navidrome's second library where Octo can read it, and an `.mp3` at the path of every
    /// song that has one. Answers how many songs each library got.
    fn put_the_music_there(&self) -> HashMap<i64, usize> {
        let second = self.dir.path().join("music2");
        self.navidrome()
            .execute(
                "UPDATE library SET path = ?1 WHERE id = 2",
                [second.to_string_lossy()],
            )
            .expect("second library");
        let mut written = HashMap::new();
        for song in self.snapshot().songs {
            if song.missing || !song.path.ends_with(".mp3") {
                continue;
            }
            let root = if song.library_id == 2 {
                second.clone()
            } else {
                self.music()
            };
            write_tagged_mp3(
                &root.join(&song.path),
                &song.title,
                &song.artist,
                &song.album,
                2000,
            );
            *written.entry(song.library_id).or_default() += 1;
        }
        written
    }

    fn age_the_music(&self) {
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
        let mut folders = vec![self.music(), self.dir.path().join("music2")];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).expect("a music folder") {
                let path = entry.expect("an entry").path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    std::fs::File::options()
                        .write(true)
                        .open(&path)
                        .and_then(|file| file.set_modified(long_ago))
                        .expect("an older song");
                }
            }
        }
    }

    async fn start_the_library(&mut self) {
        let library = self.state.own_library.clone();
        let stop = self.stop.clone();
        self.library = Some(tokio::spawn(async move {
            let _ = library.run(stop).await;
        }));
        tokio::time::timeout(
            Duration::from_secs(60),
            self.state.own_library.state().wait_for(|state| {
                state.pass.is_none() && state.last_pass.is_some() && state.counts.present > 0
            }),
        )
        .await
        .expect("first scan");
    }

    async fn ask_library(&self, sql: &'static str) -> Vec<Row> {
        self.state
            .own_library
            .live_store()
            .expect("library")
            .read(move |conn| Ok(rows_of(conn, sql)))
            .await
            .expect("read")
    }

    async fn second_library_scanned(&self) {
        let second = self
            .state
            .own_library
            .member_state(2)
            .expect("the second library runs");
        tokio::time::timeout(
            Duration::from_secs(60),
            second.wait_for(|state| state.pass.is_none() && state.last_pass.is_some()),
        )
        .await
        .expect("the second library's first scan");
    }

    async fn wait_for_second_library(&self, songs: usize) {
        let wanted = vec![vec![Some(songs.to_string())]];
        for _ in 0..600 {
            if self.ask_library("SELECT count(*) FROM song WHERE lib = 2").await == wanted {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("library 2 never held its {songs} songs");
    }

    /// Reconciles as the background worker does: once more when a scan began meanwhile.
    async fn reconcile(&self) {
        for _ in 0..20 {
            let before = self.quiet_library().await;
            library_map::land_waiting(
                &self.state.own_library,
                &self.state.accounts,
                &self.state.user_data,
            )
            .await
            .expect("libraries");
            reconcile_pending_source_aliases(
                &self.state.own_library,
                &self.state.accounts,
                &self.state.user_data,
            )
            .await
            .expect("reconcile");
            let now = self.state.own_library.state().get();
            if now.pass.is_none() && now.last_pass.as_ref().map(|pass| pass.pass) == before {
                return;
            }
        }
        panic!("the library never stopped scanning");
    }

    async fn quiet_library(&self) -> Option<i64> {
        let state = self.state.own_library.state();
        tokio::time::timeout(
            Duration::from_secs(60),
            state.wait_for(|state| state.pass.is_none()),
        )
        .await
        .expect("a quiet library");
        state.get().last_pass.as_ref().map(|pass| pass.pass)
    }

    async fn ask(&self, sql: &'static str) -> Vec<Row> {
        self.state
            .user_data
            .live_store()
            .expect("userdata")
            .read(move |conn| Ok(rows_of(conn, sql)))
            .await
            .expect("read")
    }

    async fn tell(&self, sql: &'static str) {
        self.state
            .user_data
            .live_store()
            .expect("userdata")
            .write(move |tx| Ok(tx.execute_batch(sql)?))
            .await
            .expect("write");
    }

    async fn end(self) {
        self.stop.cancel();
        if let Some(library) = self.library {
            let _ = library.await;
        }
    }
}

fn rows_of(conn: &Connection, sql: &str) -> Vec<Row> {
    let mut stmt = conn.prepare(sql).expect("sql");
    let width = stmt.column_count();
    stmt.query_map([], |row| {
        (0..width)
            .map(|at| {
                let cell = row.get_ref(at)?;
                Ok(match cell {
                    rusqlite::types::ValueRef::Null => None,
                    rusqlite::types::ValueRef::Integer(number) => Some(number.to_string()),
                    rusqlite::types::ValueRef::Real(number) => Some(number.to_string()),
                    rusqlite::types::ValueRef::Text(raw) | rusqlite::types::ValueRef::Blob(raw) => {
                        Some(String::from_utf8_lossy(raw).into_owned())
                    }
                })
            })
            .collect()
    })
    .expect("rows")
    .collect::<rusqlite::Result<_>>()
    .expect("rows")
}

/// A date as Octo must hold it, from the text of Navidrome's cell.
fn stored(cell: &Option<String>) -> Option<String> {
    let raw = cell.as_deref()?;
    let ms = navidrome_ns(rusqlite::types::ValueRef::Text(raw.as_bytes()))? / 1_000_000;
    chrono::DateTime::from_timestamp_millis(ms).map(format_utc)
}

/// The rows with every cell from `first` on read as a date.
fn dated_from(first: usize, rows: Vec<Row>) -> Vec<Row> {
    rows.into_iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(at, cell)| if at >= first { stored(cell) } else { cell.clone() })
                .collect()
        })
        .collect()
}

/// The share of "The Wall", which Navidrome 0.65 gave a new id when it upgraded the 0.52 database.
/// The link opens empty there.
const DEAD_SHARE: &str = "hWxfXa6tzr";

const SMART: &str = "(rules IS NOT NULL AND CAST(rules AS TEXT) NOT IN ('', 'null'))";

async fn check_annotations(version: &str, kit: &Kit, navidrome: &Connection) {
    let keeps_rated_at = !rows_of(
        navidrome,
        "SELECT 1 FROM pragma_table_info('annotation') WHERE name = 'rated_at'",
    )
    .is_empty();
    let theirs: BTreeMap<Row, Row> = rows_of(
        navidrome,
        &format!(
            "SELECT u.user_name, replace(a.item_type, 'media_file', 'song'), a.item_id,
                    a.starred, a.starred_at, a.rating, a.play_count, a.play_date, {}
             FROM annotation a JOIN user u ON u.id = a.user_id
             WHERE a.item_type IN ('media_file', 'album', 'artist')",
            if keeps_rated_at { "a.rated_at" } else { "NULL" }
        ),
    )
    .into_iter()
    .map(|row| {
        let starred = row[3].as_deref() == Some("1");
        let cells = vec![
            row[3].clone(),
            stored(&row[4]).filter(|_| starred),
            row[5].clone(),
            row[6].clone(),
            stored(&row[7]),
            stored(&row[8]),
        ];
        (row[..3].to_vec(), cells)
    })
    .collect();
    let ours: BTreeMap<Row, Row> = kit
        .ask(
            "SELECT username, item_type, item_id, starred, starred_utc, rating, play_count,
                    last_played_utc, rated_utc FROM annotation",
        )
        .await
        .into_iter()
        .map(|row| (row[..3].to_vec(), row[3..].to_vec()))
        .collect();
    assert!(theirs.len() > 40, "{version}");
    assert_eq!(ours, theirs, "{version}: stars, ratings and plays");
}

async fn check_playlists(version: &str, kit: &Kit, navidrome: &Connection, report: &MigrationReport) {
    let theirs: Vec<Row> = rows_of(
        navidrome,
        &format!(
            "SELECT p.id, u.user_name, p.name, p.comment, p.public, {SMART}, p.created_at, p.updated_at
             FROM playlist p JOIN user u ON u.id = p.owner_id ORDER BY p.id"
        ),
    );
    let theirs = dated_from(6, theirs);
    let ours = kit
        .ask(
            "SELECT id, owner, name, comment, public, rules_json IS NOT NULL, created_utc, updated_utc
             FROM playlist ORDER BY id",
        )
        .await;
    assert!(theirs.len() >= 17, "{version}");
    assert_eq!(ours, theirs, "{version}: playlists, the smart ones still smart");
    assert!(report.smart_playlists_as_manual.is_empty(), "{version}");
    assert!(report.smart_playlists_imported >= 10, "{version}");
    assert_eq!(report.playlists_imported, theirs.len(), "{version}");

    let songs = rows_of(
        navidrome,
        &format!(
            "SELECT t.playlist_id, t.media_file_id FROM playlist_tracks t
             JOIN playlist p ON p.id = t.playlist_id WHERE NOT {SMART} ORDER BY t.playlist_id, t.id"
        ),
    );
    let ours = kit
        .ask("SELECT playlist_id, song_id FROM playlist_track ORDER BY playlist_id, position")
        .await;
    assert_eq!(ours, songs, "{version}: playlist songs, repeats included");
}

#[tokio::test]
async fn everything_each_navidrome_holds_comes_across() {
    for (version, _) in VERSIONS {
        let kit = Kit::new(version);
        let navidrome = kit.navidrome();
        let preview = inspect_navidrome_db(&kit.opts).expect("review");
        let report = kit.run().await;
        for lines in [&preview.warnings, &report.not_carried] {
            assert!(
                lines.iter().all(|line| !line.contains("couldn't read")),
                "{version}: {lines:?}"
            );
        }
        check_annotations(version, &kit, &navidrome).await;
        check_playlists(version, &kit, &navidrome, &report).await;

        let queue = kit
            .state
            .user_data
            .get_play_queue("mara")
            .await
            .expect("queue")
            .expect("mara's queue");
        assert_eq!(queue.song_ids.len(), 5, "{version}");
        assert_eq!(queue.current_index, Some(3), "{version}");
        assert_eq!(queue.current_id.as_ref(), queue.song_ids.get(3), "{version}");
        assert_eq!(queue.position_ms, 2400, "{version}");
        assert_eq!(queue.changed_by, "Symfonium", "{version}");
        let saved = rows_of(
            &navidrome,
            "SELECT q.updated_at FROM playqueue q JOIN user u ON u.id = q.user_id
             WHERE u.user_name = 'mara'",
        );
        assert_eq!(Some(queue.changed_utc), stored(&saved[0][0]), "{version}");
        assert_eq!(report.play_queues_imported, 2, "{version}");

        let bookmarks = rows_of(
            &navidrome,
            "SELECT u.user_name, b.item_id, b.position, b.comment, b.created_at, b.updated_at
             FROM bookmark b JOIN user u ON u.id = b.user_id ORDER BY 1, 2",
        );
        assert_eq!(bookmarks.len(), 3, "{version}");
        assert_eq!(
            kit.ask(
                "SELECT username, song_id, position_ms, comment, created_utc, updated_utc
                 FROM bookmark ORDER BY 1, 2"
            )
            .await,
            dated_from(4, bookmarks),
            "{version}"
        );
        let shares = rows_of(
            &navidrome,
            "SELECT s.id, u.user_name, s.description, s.visit_count, s.created_at, s.updated_at,
                    s.expires_at, s.last_visited_at FROM share s JOIN user u ON u.id = s.user_id ORDER BY 1",
        );
        assert_eq!(shares.len(), 4, "{version}");
        assert!(
            !report.not_carried.iter().any(|line| line.contains("share link")),
            "{version}"
        );
        assert_eq!(
            kit.ask(
                "SELECT id, owner, description, visit_count, created_utc, updated_utc, expires_utc,
                        last_visited_utc
                 FROM share ORDER BY 1"
            )
            .await,
            dated_from(4, shares),
            "{version}"
        );
        assert!(
            kit.ask("SELECT id FROM share WHERE entry_ids_json = '[]'")
                .await
                .is_empty(),
            "{version}: every share link has its songs"
        );

        let plays = match *version {
            "0.65.0" | "develop" => 17,
            _ => 0,
        };
        assert_eq!(report.plays_imported, plays, "{version}");
        assert!(report.plays_listed > 0 || plays == 0, "{version}");
        assert!(report.plays_listed <= plays, "{version}");
        assert_eq!(report.listen_brainz_tokens_imported, 1, "{version}");
        assert_eq!(report.last_fm_users_to_relink, ["mara", "theo"], "{version}");
        assert_eq!(report.internet_radios_imported, 2, "{version}");
        kit.end().await;
    }
}

const EVERYTHING: &str = "
    SELECT 'a', username, item_id, starred, starred_utc, rating, rated_utc, play_count, last_played_utc FROM annotation
    UNION ALL SELECT 'p', id, name, owner, created_utc, updated_utc, rules_json, comment, public FROM playlist
    UNION ALL SELECT 't', playlist_id, position, song_id, added_utc, 0, 0, 0, 0 FROM playlist_track
    UNION ALL SELECT 'q', username, current_id, position_ms, changed_utc, song_ids_json, 0, 0, 0 FROM play_queue
    UNION ALL SELECT 'b', username, song_id, position_ms, comment, created_utc, updated_utc, 0, 0 FROM bookmark
    UNION ALL SELECT 's', id, visit_count, created_utc, updated_utc, expires_utc, entry_ids_json, 0, 0 FROM share
    UNION ALL SELECT 'h', username, song_id, played_utc, 0, 0, 0, 0, 0 FROM scrobble_history
    UNION ALL SELECT 'r', name, stream_url, 0, 0, 0, 0, 0, 0 FROM internet_radio
    ORDER BY 1, 2, 3, 4";

#[tokio::test]
async fn running_the_same_move_again_changes_nothing() {
    let kit = Kit::new("0.65.0");
    kit.run().await;
    let before = kit.ask(EVERYTHING).await;
    let again = kit.run().await;
    assert_eq!(kit.ask(EVERYTHING).await, before);
    assert_eq!(again.playlists_imported, 0);
    assert_eq!(again.play_queues_imported, 0);
    assert_eq!(again.bookmarks_imported, 0);
    assert_eq!(again.shares_imported, 0);
    assert_eq!(again.plays_imported, 0);
    assert_eq!(again.plays_listed, 0);
    assert!(again.playlists_kept.is_empty());
    kit.end().await;
}

#[tokio::test]
async fn what_cannot_be_read_is_named_before_and_after_the_move() {
    let kit = Kit::new("0.65.0");
    kit.navidrome()
        .execute_batch(
            "UPDATE playlist SET rules = x'FFFE' WHERE name = 'Smart: loved';
             UPDATE annotation SET rating = 'many' WHERE rowid = (SELECT min(rowid) FROM annotation);
             UPDATE bookmark SET created_at = 'yesterday';
             DROP TABLE radio;
             UPDATE goose_db_version SET version_id = 20990101000000
                 WHERE version_id = (SELECT max(version_id) FROM goose_db_version);",
        )
        .expect("damage");
    let preview = inspect_navidrome_db(&kit.opts).expect("review");
    let report = kit.run().await;
    for line in [
        "This database comes from a newer Navidrome than any this Octo was tested with. Check these numbers against Navidrome before you switch.",
        "Octo couldn't read 1 of 55 stars, ratings and play counts in this database, so they don't come across.",
        "Octo couldn't read 1 of 18 playlists in this database, so they don't come across.",
        "3 of 3 bookmarks have a date Octo couldn't read, so they come across without it.",
        "Octo couldn't read the radio stations in this database, so none come across.",
    ] {
        for found in [&preview.warnings, &report.not_carried] {
            assert!(found.iter().any(|said| said == line), "{line}\n{found:?}");
        }
    }
    kit.end().await;
}

#[tokio::test]
async fn the_newest_tested_navidrome_is_the_newest_test_database() {
    let newest = VERSIONS
        .iter()
        .map(|(version, _)| Kit::new(version).snapshot().schema_version)
        .max();
    assert_eq!(newest, Some(NEWEST_TESTED_NAVIDROME_MIGRATION));
}

#[tokio::test]
async fn a_share_link_the_navidrome_upgrade_broke_opens_its_album_again() {
    let kit = Kit::new("0.52-to-0.65");
    kit.run().await;
    let shared = kit
        .ask("SELECT entry_ids_json FROM share WHERE description = 'A whole album'")
        .await;
    let shared: Vec<String> = serde_json::from_str(shared[0][0].as_deref().expect("ids")).expect("ids");
    let wall: Vec<String> = rows_of(
        &kit.navidrome(),
        "SELECT id FROM media_file WHERE album = 'The Wall' ORDER BY disc_number, track_number",
    )
    .into_iter()
    .map(|row| row[0].clone().expect("id"))
    .collect();
    assert_eq!(wall.len(), 5);
    assert_eq!(shared, wall);
    kit.end().await;

    let kit = Kit::new("0.52-to-0.65");
    kit.navidrome()
        .execute(
            "UPDATE album SET name = 'Another Wall' WHERE name = 'The Wall'",
            [],
        )
        .expect("the shared album is gone");
    let report = kit.run().await;
    assert!(
        !kit.ask("SELECT id FROM share")
            .await
            .contains(&vec![Some(DEAD_SHARE.to_string())])
    );
    assert!(
        report
            .not_carried
            .iter()
            .any(|line| line.starts_with("1 share link leads to nothing in Navidrome anymore")),
        "{:?}",
        report.not_carried
    );
    kit.end().await;
}

#[tokio::test]
async fn what_octo_cannot_do_is_said_and_an_app_keeps_the_limit_used_last() {
    let kit = Kit::new("0.65.0");
    kit.navidrome()
        .execute_batch(
            "UPDATE player SET max_bit_rate = 128 WHERE client = 'Feishin';
             INSERT INTO player (id, name, user_agent, user_id, client, last_seen, max_bit_rate, scrobble_enabled)
                 SELECT 'old-phone', 'Feishin [old]', 'old', user_id, 'Feishin', '2020-01-01 00:00:00+00:00', 320, 1
                 FROM player WHERE client = 'Feishin';
             UPDATE user SET scrobble_filter = '{\"all\":[{\"is\":{\"genre\":\"Sleep\"}}]}' WHERE user_name = 'june';",
        )
        .expect("players");
    let report = kit.run().await;
    for line in [
        "theo uses Feishin on devices with different streaming limits. Octo keeps one limit per app, so it takes the one of the device used last.",
        "Navidrome keeps the plays of these apps from Last.fm and ListenBrainz: theo (Feishin). Octo can't turn that off for one app, so their plays will be sent.",
        "Navidrome keeps some songs from Last.fm and ListenBrainz for: june. Octo has no such filter, so all their plays will be sent.",
    ] {
        assert!(
            report.not_carried.iter().any(|said| said == line),
            "{line}\n{:?}",
            report.not_carried
        );
    }
    let cap = kit
        .state
        .user_data
        .get_player_cap("theo", "Feishin")
        .await
        .expect("cap")
        .expect("theo's limit");
    assert_eq!(cap.max_bit_rate, 128);
    kit.end().await;
}

#[tokio::test]
async fn a_second_library_moved_before_octos_library_runs_is_added_at_its_first_start() {
    let mut kit = Kit::new("0.65.0");
    let songs = kit.put_the_music_there();
    let report = kit.run().await;
    assert_eq!(report.libraries_imported, 1);

    kit.start_the_library().await;
    kit.reconcile().await;
    kit.wait_for_second_library(songs[&2]).await;
    kit.reconcile().await;

    let libraries = kit
        .ask_library("SELECT lib, name FROM library ORDER BY lib")
        .await;
    assert_eq!(libraries.len(), 2);
    assert_eq!(
        libraries[0][1].as_deref(),
        Some("Music Library"),
        "the main one keeps its name"
    );
    assert_eq!(libraries[1], [Some("2".to_string()), Some("Kids".to_string())]);
    for (name, libraries) in [("mara", vec![1, 2]), ("theo", vec![1]), ("june", vec![2])] {
        let account = kit
            .state
            .accounts
            .get_user_by_username(name)
            .await
            .expect("account")
            .expect(name);
        assert_eq!(account.library_ids, libraries, "{name}");
    }
    let junes = kit
        .ask(
            "SELECT t.song_id FROM playlist_track t JOIN playlist p ON p.id = t.playlist_id
             WHERE p.name = 'Bedtime'",
        )
        .await;
    let old: HashSet<String> = kit.snapshot().songs.into_iter().map(|song| song.id).collect();
    assert_eq!(junes.len(), 2);
    assert!(
        junes
            .iter()
            .all(|row| !old.contains(row[0].as_deref().unwrap_or_default())),
        "june's playlist names the songs of library 2 as Octo knows them"
    );
    let shared = kit
        .ask("SELECT entry_ids_json FROM share WHERE description = 'A playlist'")
        .await;
    let shared: Vec<String> = serde_json::from_str(shared[0][0].as_deref().expect("ids")).expect("ids");
    let different: HashSet<&String> = shared.iter().collect();
    assert_eq!(
        (shared.len(), different.len()),
        (7, 6),
        "a shared playlist keeps the song it holds twice once Octo knows it"
    );
    kit.end().await;
}

#[tokio::test]
async fn songs_of_a_library_still_to_be_scanned_never_land_on_the_same_path_in_another() {
    let mut kit = Kit::new("0.65.0");
    kit.navidrome()
        .execute_batch(
            "UPDATE media_file SET path = replace(path, '.flac', '.mp3')
             WHERE album = 'Discovery';
             INSERT INTO user_library (user_id, library_id) SELECT id, 1 FROM user WHERE user_name = 'june';",
        )
        .expect("mp3s");
    let songs = kit.put_the_music_there();
    let second = kit.dir.path().join("music2");
    let away = kit.dir.path().join("music2-not-there-yet");
    std::fs::rename(&second, &away).expect("away");
    kit.run().await;
    kit.start_the_library().await;
    kit.reconcile().await;

    let where_they_landed = "SELECT a.library_id, a.bound_id FROM pending_source_alias a
         WHERE a.item_type = 'song' AND a.album = 'Discovery' ORDER BY 1";
    let bound = |rows: &[Row], library: &str| {
        rows.iter()
            .filter(|row| row[0].as_deref() == Some(library) && row[1].is_some())
            .count()
    };
    let rows = kit.ask(where_they_landed).await;
    assert_eq!(
        (bound(&rows, "1"), bound(&rows, "2")),
        (4, 0),
        "library 2's songs wait for their own files"
    );

    std::fs::rename(&away, &second).expect("back");
    kit.state.own_library.sync_secondary_libraries().await;
    kit.wait_for_second_library(songs[&2]).await;
    tokio::time::timeout(
        Duration::from_secs(60),
        kit.state
            .own_library
            .state()
            .wait_for(super::binder::is_reconcile_ready),
    )
    .await
    .expect("scan");
    kit.reconcile().await;
    let rows = kit.ask(where_they_landed).await;
    assert_eq!((bound(&rows, "1"), bound(&rows, "2")), (4, 4));
    let homes: HashMap<Option<String>, Option<String>> = kit
        .ask_library("SELECT id, lib FROM song WHERE album = 'Discovery'")
        .await
        .into_iter()
        .map(|row| (row[0].clone(), row[1].clone()))
        .collect();
    for row in &rows {
        assert_eq!(
            homes.get(&row[1]),
            Some(&row[0]),
            "each song is in its own library"
        );
    }
    kit.end().await;
}

fn picture(shade: u8) -> Vec<u8> {
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(8, 8, image::Rgb([shade, 0, 0]))
        .write_to(&mut png, image::ImageFormat::Png)
        .expect("png");
    png.into_inner()
}

#[tokio::test]
async fn an_artist_keeps_the_picture_uploaded_in_navidrome_until_octo_gets_another() {
    let mut kit = Kit::new("0.65.0");
    let artist = |sql: &str| -> String {
        kit.navidrome()
            .query_row(sql, [], |row| row.get(0))
            .expect("Jay-Z")
    };
    let file = artist("SELECT uploaded_image FROM artist WHERE name = 'Jay-Z'");
    let folder = kit.dir.path().join("artwork/artist");
    let shown = |config: &std::path::Path, id: &str| {
        std::fs::read(config.join("artist-images").join(format!("{id}.jpg"))).ok()
    };
    let config = kit.dir.path().join("config");
    write_tagged_mp3(
        &kit.music().join("Jay-Z/The Blueprint/01.mp3"),
        "Takeover",
        "Jay-Z",
        "The Blueprint",
        2001,
    );

    let report = kit.run().await;
    assert!(
        report
            .not_carried
            .iter()
            .any(|line| line.starts_with("3 pictures you uploaded aren't beside navidrome.db")),
        "{:?}",
        report.not_carried
    );

    std::fs::create_dir_all(&folder).expect("artwork");
    std::fs::write(folder.join(&file), picture(10)).expect("picture");
    let report = kit.run().await;
    assert!(
        !report
            .not_carried
            .iter()
            .any(|line| line.starts_with("3 pictures"))
    );
    kit.start_the_library().await;
    kit.reconcile().await;
    let octo = kit
        .ask_library("SELECT id FROM artist WHERE name = 'Jay-Z'")
        .await[0][0]
        .clone()
        .expect("id");
    let first = shown(&config, &octo).expect("Jay-Z's picture");

    std::fs::write(folder.join(&file), picture(90)).expect("picture");
    kit.run().await;
    let second = shown(&config, &octo).expect("Jay-Z's picture");
    assert_ne!(first, second, "a new picture in Navidrome follows");

    std::fs::write(
        config.join("artist-images").join(format!("{octo}.jpg")),
        b"set in Octo",
    )
    .expect("picture");
    std::fs::write(folder.join(&file), picture(200)).expect("picture");
    kit.run().await;
    assert_eq!(shown(&config, &octo).as_deref(), Some(&b"set in Octo"[..]));
    std::fs::remove_file(config.join("artist-images").join(format!("{octo}.jpg"))).expect("remove");
    kit.run().await;
    assert_eq!(shown(&config, &octo), None, "one removed in Octo stays away");
    kit.end().await;
}

#[tokio::test]
async fn playlists_and_stations_keep_their_pictures_through_every_run_until_they_are_deleted() {
    for version in ["0.65.0", "develop"] {
        let kit = Kit::new(version);
        let ask = |sql: &str| -> (String, String) {
            kit.navidrome()
                .query_row(sql, [], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("uploaded picture")
        };
        let (playlist, playlist_file) =
            ask("SELECT id, uploaded_image FROM playlist WHERE name = 'Morning Coffee'");
        let (_, station_file) = ask("SELECT id, uploaded_image FROM radio WHERE name = 'Radio Fenwick'");
        let (playlists, stations) = (
            kit.dir.path().join("artwork/playlist"),
            kit.dir.path().join("artwork/radio"),
        );
        let config = kit.dir.path().join("config");
        let of_playlist = || std::fs::read(config.join(format!("playlist-images/{playlist}.jpg"))).ok();
        let of_station = |id: &str| std::fs::read(config.join(format!("station-images/{id}.jpg"))).ok();

        kit.run().await;
        assert_eq!(of_playlist(), None, "{version}: no file, no picture");
        for (folder, file, shade) in [(&playlists, &playlist_file, 10), (&stations, &station_file, 20)] {
            std::fs::create_dir_all(folder).expect("artwork");
            std::fs::write(folder.join(file), picture(shade)).expect("picture");
        }
        let report = kit.run().await;
        assert!(
            report
                .not_carried
                .iter()
                .all(|line| !line.contains("playlists or stations")),
            "{version}: {:?}",
            report.not_carried
        );
        let radios = kit
            .state
            .user_data
            .list_internet_radios()
            .await
            .expect("stations");
        let fenwick = radios
            .iter()
            .find(|radio| radio.name == "Radio Fenwick")
            .expect("Radio Fenwick");
        assert_eq!(
            fenwick.picture.as_ref().map(|shown| (shown.width, shown.height)),
            Some((8, 8)),
            "{version}"
        );
        assert_eq!(radios.iter().filter(|radio| radio.picture.is_some()).count(), 1);
        let (first_list, first_station) = (of_playlist(), of_station(&fenwick.id));
        assert!(first_list.is_some() && first_station.is_some(), "{version}");
        assert_ne!(first_list, first_station, "{version}: each has its own");

        kit.run().await;
        assert_eq!(
            of_playlist(),
            first_list,
            "{version}: a second run changes nothing"
        );
        assert_eq!(of_station(&fenwick.id), first_station, "{version}");

        kit.state
            .user_data
            .update_internet_radio(&fenwick.id, "Radio Fenwick", "http://moved.example.test/live", "")
            .await
            .expect("new address");
        std::fs::write(playlists.join(&playlist_file), picture(90)).expect("picture");
        std::fs::write(stations.join(&station_file), picture(100)).expect("picture");
        kit.run().await;
        let second = of_playlist();
        assert!(
            second.is_some() && second != first_list,
            "{version}: the newer one wins"
        );
        assert!(
            of_station(&fenwick.id).is_some_and(|now| Some(now) != first_station),
            "{version}: also for a station whose address changed in Octo"
        );

        std::fs::remove_file(config.join(format!("playlist-images/{playlist}.jpg"))).expect("lost");
        kit.run().await;
        assert_eq!(of_playlist(), second, "{version}: a lost picture comes back");

        std::fs::write(
            config.join(format!("playlist-images/{playlist}.jpg")),
            b"set in Octo",
        )
        .expect("own");
        std::fs::write(playlists.join(&playlist_file), picture(200)).expect("picture");
        kit.run().await;
        assert_eq!(of_playlist().as_deref(), Some(&b"set in Octo"[..]), "{version}");

        kit.state
            .user_data
            .delete_playlist(&playlist, "mara", true)
            .await
            .expect("delete the playlist");
        kit.state
            .user_data
            .delete_internet_radio(&fenwick.id)
            .await
            .expect("delete the station");
        assert_eq!(
            of_playlist(),
            None,
            "{version}: the picture goes with the playlist"
        );
        assert_eq!(of_station(&fenwick.id), None, "{version}: and with the station");
        kit.end().await;
    }
}

#[test]
fn a_picture_kept_under_the_old_id_moves_to_the_artist_once_it_is_known() {
    let data = tempfile::tempdir().expect("tempdir");
    let images = data.path().join("artist-images");
    std::fs::create_dir_all(&images).expect("folder");
    std::fs::write(images.join("old.jpg"), b"moved").expect("picture");
    std::fs::write(images.join("other.jpg"), b"moved").expect("picture");
    std::fs::write(images.join("mine.jpg"), b"set in Octo").expect("picture");
    let pair = |old: &str, octo: &str| (old.to_string(), octo.to_string());
    super::pictures::settle(data.path(), &[pair("old", "new"), pair("other", "mine")]).expect("settle");
    assert_eq!(std::fs::read(images.join("new.jpg")).expect("new"), b"moved");
    assert_eq!(
        std::fs::read(images.join("mine.jpg")).expect("mine"),
        b"set in Octo"
    );
}

#[test]
fn things_added_within_one_millisecond_keep_their_order() {
    let ids = |raw: &[(&str, i64)]| -> HashMap<String, i64> {
        raw.iter().map(|(id, ns)| (id.to_string(), *ns)).collect()
    };
    let at = 1_797_160_568_000_000_000_i64;
    let kept = super::nd_tables::in_their_order(ids(&[
        ("first", at + 100),
        ("second", at + 200),
        ("twin", at + 200),
        ("third", at + 1_000_000),
        ("later", at + 9_000_000),
    ]));
    let ms = at / 1_000_000;
    assert_eq!(
        kept,
        ids(&[
            ("first", ms),
            ("second", ms + 1),
            ("twin", ms + 1),
            ("third", ms + 2),
            ("later", ms + 9),
        ])
    );
}

#[tokio::test]
async fn a_moved_playlist_still_follows_its_file_and_is_not_made_twice() {
    for version in ["0.65.0", "0.52.0"] {
        let mut kit = Kit::new(version);
        let folder = kit.music().join("Playlists");
        std::fs::create_dir_all(&folder).expect("folder");
        let file = folder.join("Road Trip.m3u");
        write_tagged_mp3(&kit.music().join("A/One.mp3"), "One", "A", "A", 2000);
        write_tagged_mp3(&kit.music().join("A/Two.mp3"), "Two", "A", "A", 2000);
        std::fs::write(&file, "../A/One.mp3\n").expect("playlist file");
        kit.run().await;
        kit.start_the_library().await;

        let files = playlist_files::phase::PlaylistFiles::new(
            kit.state.own_library.clone(),
            kit.state.user_data.clone(),
            kit.state.accounts.clone(),
            kit.state.settings.clone(),
        );
        files.run_once().await;
        std::fs::write(&file, "../A/One.mp3\n../A/Two.mp3\n").expect("playlist file");
        files.run_once().await;

        let lists = kit
            .ask(
                "SELECT p.owner, (SELECT count(*) FROM playlist_track t WHERE t.playlist_id = p.id)
                 FROM playlist p WHERE p.name = 'Road Trip'",
            )
            .await;
        assert_eq!(
            lists,
            [[Some("mara".to_string()), Some("2".to_string())]],
            "{version}"
        );
        kit.end().await;
    }
}

#[tokio::test]
async fn a_second_move_follows_navidrome_where_octo_was_left_alone() {
    let kit = Kit::new("0.65.0");
    kit.run().await;
    let user_data = &kit.state.user_data;
    let [here, there, both] = kit.starred_by_mara()[..3].to_vec().try_into().expect("three");

    user_data
        .set_starred("mara", &[(ItemType::Song, String::clone(&here))], false)
        .await
        .expect("unstar in Octo");
    user_data
        .record_scrobble("mara", &both, None, &[], Some("2026-12-20T10:00:00Z"))
        .await
        .expect("play in Octo");
    user_data
        .save_play_queue(PlayQueueRecord {
            username: "mara".to_string(),
            current_id: Some(String::clone(&both)),
            current_index: Some(0),
            position_ms: 7,
            changed_by: "Octo".to_string(),
            changed_utc: "2026-12-20T10:00:00Z".to_string(),
            song_ids: vec![String::clone(&both)],
        })
        .await
        .expect("queue in Octo");
    kit.tell(
        "UPDATE playlist SET name = 'Tea', updated_utc = '2026-12-20T10:00:00Z' WHERE name = 'Morning Coffee';
         DELETE FROM playlist WHERE name = 'Empty One';",
    )
    .await;

    let navidrome = kit.navidrome();
    let plays_before: i64 = navidrome
        .query_row(
            "SELECT play_count FROM annotation WHERE item_id = ?1
                 AND user_id = (SELECT id FROM user WHERE user_name = 'mara')",
            [&both],
            |row| row.get(0),
        )
        .expect("plays");
    navidrome
        .execute(
            "UPDATE annotation SET starred = 0, starred_at = NULL WHERE item_id = ?1",
            [&there],
        )
        .expect("unstar in Navidrome");
    navidrome
        .execute(
            "UPDATE annotation SET play_count = play_count + 2, play_date = '2026-12-19 09:00:00.5+00:00'
             WHERE item_id = ?1",
            [&both],
        )
        .expect("plays in Navidrome");
    navidrome
        .execute_batch(
            "UPDATE playlist SET comment = 'new words', updated_at = '2026-12-19 09:00:00+00:00'
                 WHERE name IN ('Bedtime', 'Morning Coffee', 'Empty One');
             UPDATE playqueue SET position = 9, updated_at = '2026-12-19 09:00:00+00:00';",
        )
        .expect("edits in Navidrome");

    let report = kit.run().await;

    let mut rows = Vec::new();
    for id in [&here, &there, &both] {
        rows.push(
            user_data
                .get_annotation("mara", ItemType::Song, id)
                .await
                .expect("read")
                .expect("row"),
        );
    }
    assert!(!rows[0].starred, "a star removed in Octo stays removed");
    assert!(!rows[1].starred, "a star removed in Navidrome goes");
    assert!(rows[2].starred);
    assert_eq!(
        rows[2].play_count,
        plays_before + 3,
        "the plays of both sides count"
    );
    assert_eq!(
        rows[2].last_played_utc.as_deref(),
        Some("2026-12-20T10:00:00.000Z"),
        "the newer play stays"
    );

    let mut kept = report.playlists_kept.clone();
    kept.sort();
    assert_eq!(kept, ["Empty One", "Morning Coffee"]);
    let cell = |text: &str| Some(text.to_string());
    assert_eq!(
        kit.ask(
            "SELECT name, comment, updated_utc FROM playlist
             WHERE name IN ('Tea', 'Morning Coffee', 'Bedtime', 'Empty One') ORDER BY name"
        )
        .await,
        [
            vec![
                cell("Bedtime"),
                cell("new words"),
                cell("2026-12-19T09:00:00.000Z")
            ],
            vec![
                cell("Tea"),
                cell("Slow starts \u{2013} no rush"),
                cell("2026-12-20T10:00:00Z")
            ],
        ]
    );
    assert_eq!(
        kit.ask("SELECT username, position_ms FROM play_queue ORDER BY username")
            .await,
        [[cell("mara"), cell("7")], [cell("theo"), cell("9")]],
        "the newer queue stays"
    );
    kit.end().await;
}

#[tokio::test]
async fn a_move_after_one_an_older_octo_made_brings_what_was_lost_and_keeps_octos_changes() {
    let kit = Kit::new("0.65.0");
    kit.run().await;
    let removed = kit.starred_by_mara()[0].clone();
    kit.state
        .user_data
        .set_starred("mara", &[(ItemType::Song, removed.clone())], false)
        .await
        .expect("unstar in Octo");
    kit.tell(
        "DELETE FROM moved_state;
         UPDATE pending_source_alias SET created_utc = '2026-12-14T00:00:00Z';
         UPDATE playlist SET created_utc = '2026-12-14T00:00:00Z', updated_utc = '2026-12-14T00:00:00Z';
         DELETE FROM playlist WHERE rules_json IS NOT NULL OR name = 'Empty One';
         DELETE FROM play_queue;
         UPDATE annotation SET last_played_utc = '2020-01-01T00:00:00Z' WHERE last_played_utc IS NOT NULL;",
    )
    .await;
    kit.navidrome()
        .execute_batch(
            "UPDATE annotation SET starred = 1, starred_at = '2026-12-15 00:00:00+00:00'
             WHERE item_type = 'album' AND starred = 0
               AND user_id = (SELECT id FROM user WHERE user_name = 'mara');",
        )
        .expect("new stars");

    let report = kit.run().await;

    let row = kit
        .state
        .user_data
        .get_annotation("mara", ItemType::Song, &removed)
        .await
        .expect("read")
        .expect("row");
    assert!(!row.starred, "a star removed in Octo stays removed");
    assert!(
        report.smart_playlists_imported >= 10,
        "the smart ones come at last"
    );
    assert_eq!(report.play_queues_imported, 2, "and the queues");
    assert_eq!(report.playlists_kept, ["Empty One"]);
    let wrong = kit
        .ask(
            "SELECT item_id FROM annotation WHERE last_played_utc = '2020-01-01T00:00:00Z'
             UNION ALL SELECT name FROM playlist
                 WHERE '2026-12-14T00:00:00Z' IN (created_utc, updated_utc)
             UNION ALL SELECT item_id FROM annotation
                 WHERE username = 'mara' AND item_type = 'album' AND starred = 0",
        )
        .await;
    assert_eq!(wrong, Vec::<Row>::new());
    kit.end().await;
}

#[tokio::test]
async fn last_fm_links_come_only_with_the_keys_that_made_them() {
    let kit = Kit::new("0.65.0");
    assert_eq!(kit.run().await.last_fm_users_to_relink, ["mara", "theo"]);
    let opts = MigrationOptions {
        last_fm_api_key: Some("their-key".to_string()),
        last_fm_secret: Some("their-secret".to_string()),
        ..kit.opts.clone()
    };
    let report = run_navidrome_migration(&kit.state, &opts).await.expect("move");
    assert_eq!(report.last_fm_sessions_imported, 2);
    assert!(report.last_fm_users_to_relink.is_empty());
    kit.end().await;
}

#[tokio::test]
async fn an_account_octo_already_had_becomes_the_admin_it_is_in_navidrome() {
    let kit = Kit::new("0.65.0");
    kit.state.accounts.open_store().await.expect("accounts");
    for username in ["mara", "theo"] {
        kit.state
            .accounts
            .create_user(CreateUserInput {
                username: username.to_string(),
                display_name: String::new(),
                email: String::new(),
                is_admin: false,
                password: "a-test-password-1".to_string(),
                roles: UserRoles::default(),
                library_ids: vec![1],
            })
            .await
            .expect("account");
    }
    kit.run().await;
    for (username, admin) in [("mara", true), ("theo", false)] {
        let account = kit
            .state
            .accounts
            .get_user_by_username(username)
            .await
            .expect("read")
            .expect("account");
        assert_eq!(account.is_admin, admin, "{username}");
    }
    kit.end().await;
}

#[tokio::test]
async fn songs_without_a_match_are_listed_after_the_first_scan() {
    let mut kit = Kit::new("0.65.0");
    kit.put_the_music_there();
    kit.run().await;
    let unmatched = || super::unmatched(&kit.state.user_data);
    let early = unmatched().await.expect("read");
    assert!(
        early.looking && early.songs.is_empty(),
        "nothing is said before the first scan"
    );

    kit.start_the_library().await;
    kit.reconcile().await;
    let found = super::unmatched(&kit.state.user_data).await.expect("read");
    assert!(!found.looking || found.songs.iter().all(|song| !song.path.is_empty()));
    let missing: Vec<_> = found.songs.iter().filter(|song| song.missing_there).collect();
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].title, "Deleted Later");
    assert!(missing[0].wanted, "it is hearted, played and on a playlist");
    assert!(found.songs.iter().any(|song| song.path.ends_with(".flac")));
    assert!(
        !found
            .songs
            .iter()
            .any(|song| song.path.starts_with("Björk/") && song.path.ends_with(".mp3")),
        "a song Octo found is not listed"
    );
    assert!(super::unmatched_songs_csv(&found.songs).contains("\"Deleted Later\""));

    kit.tell(
        "INSERT INTO pending_source_alias
             (source_kind, item_type, source_id, library_id, rel_path, title, created_utc)
         SELECT 'navidrome', 'song', 'just-moved', p.library_id, 'Just/Moved.mp3', 'Just Moved',
                strftime('%Y-%m-%dT%H:%M:%fZ', t.ours, '+0.001 seconds')
         FROM pending_source_alias p
         JOIN moved_state t ON t.kind = 'tried' AND t.source_id = CAST(p.library_id AS TEXT)
         WHERE p.title = 'Deleted Later';",
    )
    .await;
    let lists_it = |found: &super::Unmatched| found.songs.iter().any(|song| song.title == "Just Moved");
    let before = super::unmatched(&kit.state.user_data).await.expect("read");
    assert!(
        before.looking && !lists_it(&before),
        "a song a later move brought is not missing until Octo has looked for it"
    );
    kit.reconcile().await;
    let after = super::unmatched(&kit.state.user_data).await.expect("read");
    assert!(lists_it(&after), "and then it is");
    kit.end().await;
}

#[tokio::test]
async fn a_scan_that_stops_unfinished_does_not_leave_a_move_looking_forever() {
    let mut kit = Kit::new("0.65.0");
    kit.put_the_music_there();
    kit.age_the_music();
    kit.run().await;
    kit.start_the_library().await;
    kit.reconcile().await;
    kit.second_library_scanned().await;
    kit.reconcile().await;

    let state = kit.state.own_library.state();
    let debounce = Duration::from_millis(300);
    let stop = CancellationToken::new();
    let worker = tokio::spawn(super::drive_migration_reconciler_loop(
        kit.state.own_library.clone(),
        kit.state.accounts.clone(),
        kit.state.user_data.clone(),
        std::sync::Arc::default(),
        stop.clone(),
        debounce,
    ));
    let seen = || {
        let now = state.get();
        (
            now.last_pass.map(|pass| pass.pass),
            now.counts.present,
            now.commits,
        )
    };
    let mut settled = seen();
    loop {
        tokio::time::sleep(debounce * 4).await;
        let now = seen();
        if now == settled && state.get().pass.is_none() {
            break;
        }
        settled = now;
    }
    let looking = async || {
        super::unmatched(&kit.state.user_data)
            .await
            .expect("read")
            .looking
    };
    kit.tell("DELETE FROM moved_state WHERE kind = 'tried';").await;
    assert!(looking().await);

    state.update(|now| now.commits += 1);
    let woken = seen();
    tokio::time::sleep(debounce / 3).await;
    state.update(|now| {
        now.pass = Some(PassNow {
            lib: 1,
            pass: 1,
            kind: PassKind::Whole,
            phase: PassPhase::Listing,
            started_ms: 0,
            listed: 0,
            to_read: 0,
            read: 0,
        });
    });
    tokio::time::sleep(debounce * 4).await;
    assert!(looking().await, "a scan was open when Octo looked");
    assert_eq!(seen(), woken, "nothing but the scan's end can wake Octo");
    state.update(|now| now.pass = None);

    for _ in 0..60 {
        if !looking().await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!looking().await, "Octo looked again once the scan was gone");
    stop.cancel();
    worker.await.expect("worker");
    kit.end().await;
}

#[test]
fn every_navidrome_rule_field_means_the_same_in_octo_or_is_refused() {
    use super::reader::{NdRulesContext, convert_navidrome_smart_rules};
    let none = HashMap::new();
    let ctx = NdRulesContext {
        playlist_id: "new",
        owner_username: "mara",
        playlists: &none,
    };
    let convert = |raw: &str| convert_navidrome_smart_rules(raw, &ctx);
    for (raw, field) in [
        (r#"{"all":[{"contains":{"composer":"Bach"}}]}"#, "role:composer"),
        (r#"{"all":[{"isNot":{"producer":"Nobody"}}]}"#, "role:producer"),
        (r#"{"all":[{"is":{"codec":"flac"}}]}"#, "codec"),
        (r#"{"all":[{"inTheLast":{"daterated":30}}]}"#, "daterated"),
        (r#"{"all":[{"before":{"dateloved":"2030-01-01"}}]}"#, "dateloved"),
        (r#"{"all":[{"gt":{"size":1000}}]}"#, "size"),
        (r#"{"all":[{"is":{"mood":"calm"}}]}"#, "tag:mood"),
    ] {
        let rules = convert(raw).unwrap_or_else(|| panic!("{raw} converts"));
        assert_eq!(rules["rules"][0]["field"], field, "{raw}");
    }
    let sorted =
        convert(r#"{"all":[{"is":{"loved":true}}],"sort":"-dateloved,bitrate"}"#).expect("sort converts");
    assert_eq!(
        sorted["sort"],
        serde_json::json!([
            { "field": "dateloved", "order": "desc" },
            { "field": "bitrate", "order": "asc" }
        ])
    );
    assert!(convert(r#"{"all":[{"is":{"genre_id":"abc"}}]}"#).is_none());
}

#[test]
fn dates_an_older_octo_kept_are_rewritten_in_the_one_format() {
    let conn = Connection::open_in_memory().expect("memory");
    let steps = |new: bool| {
        USERDATA_SCHEMA
            .migrations
            .iter()
            .filter(move |step| (step.to_version >= 9) == new)
    };
    for step in steps(false) {
        conn.execute_batch(step.sql).expect("schema");
    }
    let dates = [
        ("2026-12-13 02:06:43.842+00:00", "2026-12-13T02:06:43.842Z"),
        ("2026-12-13 02:06:43.999999999+00:00", "2026-12-13T02:06:43.999Z"),
        ("2026-12-12 18:06:43.84-08:00", "2026-12-13T02:06:43.840Z"),
        ("2026-12-13T02:06:43.8420000Z", "2026-12-13T02:06:43.842Z"),
        ("2026-12-13 02:06:43", "2026-12-13T02:06:43.000Z"),
        ("2026-12-13T02:06:43Z", "2026-12-13T02:06:43.000Z"),
        ("", ""),
        ("soon", "soon"),
    ];
    for (at, (raw, _)) in dates.iter().enumerate() {
        conn.execute(
            "INSERT INTO annotation (username, item_type, item_id, starred, starred_utc) VALUES ('a', 'song', ?1, 1, ?2)",
            params![at.to_string(), raw],
        )
        .expect("heart");
        conn.execute(
            "INSERT INTO carry_log (seq, user, item_type, old_row, new_row) VALUES (?1, 'a', 'song', ?2, NULL)",
            params![
                at as i64,
                serde_json::json!({"starred": true, "starred_utc": raw, "last_played_utc": null}).to_string()
            ],
        )
        .expect("undo note");
    }
    conn.execute_batch(
        "INSERT INTO playlist (id, owner, name, created_utc, updated_utc)
             VALUES ('p', 'a', 'Matched', '2026-12-11T15:55:48Z', '2026-12-11T15:57:47Z');
         INSERT INTO pending_source_alias (source_kind, item_type, source_id, bound_id, bound_utc, created_utc)
             VALUES ('navidrome', 'song', 's', 'o', '2026-12-11T15:57:47Z', '2026-12-11T15:55:48Z');",
    )
    .expect("an older move");
    for step in steps(true) {
        conn.execute_batch(step.sql).expect("rewrite");
    }
    assert_eq!(
        rows_of(
            &conn,
            "SELECT p.updated_utc FROM playlist p JOIN pending_source_alias a ON a.bound_utc = p.updated_utc"
        ),
        [[Some("2026-12-11T15:57:47.000Z".to_string())]],
        "a playlist last written when its songs were matched still shows it"
    );
    let found = rows_of(
        &conn,
        "SELECT a.starred_utc, a.last_played_utc, json_extract(c.old_row, '$.starred_utc'),
                json_type(c.old_row, '$.last_played_utc'), c.new_row
         FROM annotation a JOIN carry_log c ON c.seq = CAST(a.item_id AS INTEGER) ORDER BY c.seq",
    );
    assert_eq!(found.len(), dates.len());
    for ((raw, want), row) in dates.iter().zip(found) {
        let want = Some(want.to_string());
        let null = Some("null".to_string());
        assert_eq!(row, [want.clone(), None, want, null, None], "{raw}");
    }
}

/// The two albums called Abbey Road in the 0.52.0 database.
const ABBEY_ROAD_2019: &str = "2f85bba11322d154224f5dee3151bad2";
const ABBEY_ROAD_1987: &str = "02bb97c88fa9b22a86bccf5910f6bde9";

/// Both editions of Abbey Road as Navidrome 0.52 had them, in Octo's music folder.
async fn both_abbey_roads() -> Kit {
    let mut kit = Kit::new("0.52.0");
    kit.navidrome()
        .execute(
            "INSERT INTO annotation (ann_id, user_id, item_id, item_type, starred, starred_at, rating, play_count, play_date)
             SELECT 'abbey', id, ?1, 'album', 1, '2026-12-01T10:00:00.25-08:00', 5, 4, '2026-12-02T10:00:00-08:00'
             FROM user WHERE user_name = 'mara'",
            [ABBEY_ROAD_2019],
        )
        .expect("mara hearts the 2019 one");
    for song in kit.snapshot().songs {
        let release = match song.album_id.as_str() {
            ABBEY_ROAD_2019 => "11111111-1111-4111-8111-111111112019",
            ABBEY_ROAD_1987 => "11111111-1111-4111-8111-111111111987",
            _ => continue,
        };
        let path = kit
            .music()
            .join(song.path.trim_start_matches("/music/"))
            .with_extension("mp3");
        write_tagged_mp3(&path, &song.title, &song.artist, &song.album, 1969);
        let mut tags = octo_media::tags::TagFile::open(&path).expect("tags");
        tags.set_music_brainz_release_id(Some(release));
        tags.save_fixture().expect("tags");
    }
    kit.run().await;
    kit.start_the_library().await;
    kit.reconcile().await;
    kit
}

/// Octo's ids of the 1987 and the 2019 edition.
async fn abbey_road_ids(kit: &Kit) -> [String; 2] {
    let albums = kit
        .ask_library(
            "SELECT DISTINCT a.id, CAST(s.rel_path AS TEXT) LIKE '%2019%' AS later
             FROM album a JOIN song s ON s.album_fk = a.ak ORDER BY later",
        )
        .await;
    assert_eq!(albums.len(), 2, "two editions of one name");
    [0, 1].map(|at: usize| albums[at][0].clone().expect("id"))
}

async fn album_of(kit: &Kit, person: &str, album: &str) -> Option<UserAnnotation> {
    kit.state
        .user_data
        .get_annotation(person, ItemType::Album, album)
        .await
        .expect("read")
}

#[tokio::test]
async fn a_heart_stays_on_its_own_edition_of_two_albums_with_one_name() {
    let kit = both_abbey_roads().await;
    let [old, new] = abbey_road_ids(&kit).await;
    let hearted = album_of(&kit, "mara", &new).await.expect("row");
    assert!(hearted.starred);
    assert_eq!(hearted.rating, 5);
    assert!(
        album_of(&kit, "mara", &old)
            .await
            .is_none_or(|row| !row.starred && row.rating == 0)
    );
    kit.end().await;
}

#[tokio::test]
async fn a_hearted_album_never_lands_on_another_artists_album_of_that_name() {
    let mut kit = Kit::new("0.65.0");
    write_tagged_mp3(
        &kit.music().join("Someone Else/Homogenic/01 - Other.mp3"),
        "Other",
        "Someone Else",
        "Homogenic",
        2001,
    );
    kit.run().await;
    kit.start_the_library().await;
    kit.reconcile().await;

    let theirs = kit
        .ask_library("SELECT id FROM album WHERE name = 'Homogenic'")
        .await;
    let theirs = theirs[0][0].clone().expect("id");
    assert!(
        album_of(&kit, "theo", &theirs).await.is_none(),
        "theo hearted the one by Björk"
    );
    let waiting = kit
        .ask(
            "SELECT a.starred FROM annotation a JOIN pending_source_alias p
                 ON p.source_id = a.item_id AND p.item_type = 'album' AND p.bound_id IS NULL
             WHERE a.username = 'theo' AND p.title = 'Homogenic'",
        )
        .await;
    assert_eq!(
        waiting,
        [[Some("1".to_string())]],
        "the heart waits for its album"
    );
    kit.end().await;
}

#[tokio::test]
async fn a_second_move_puts_a_heart_back_on_the_right_edition() {
    let kit = both_abbey_roads().await;
    let [old, new] = abbey_road_ids(&kit).await;
    let right = album_of(&kit, "mara", &new).await.expect("row");
    let (wrong_id, right_id) = (old.clone(), new.clone());
    kit.state
        .user_data
        .live_store()
        .expect("userdata")
        .write(move |tx| {
            tx.execute("DELETE FROM moved_state", [])?;
            tx.execute(
                "UPDATE pending_source_alias SET in_album = NULL, by_artist = NULL",
                [],
            )?;
            tx.execute(
                "UPDATE pending_source_alias SET bound_id = ?1 WHERE source_id = ?2",
                params![wrong_id, ABBEY_ROAD_2019],
            )?;
            tx.execute(
                "DELETE FROM annotation WHERE item_type = 'album' AND item_id = ?1",
                [&wrong_id],
            )?;
            tx.execute(
                "UPDATE annotation SET item_id = ?1 WHERE item_type = 'album' AND item_id = ?2",
                params![wrong_id, right_id],
            )?;
            Ok(())
        })
        .await
        .expect("an older move");
    let wrong_id = old.clone();
    kit.state
        .own_library
        .live_store()
        .expect("library")
        .write(move |tx| {
            tx.execute(
                "UPDATE album_alias SET ak = (SELECT ak FROM album WHERE id = ?1) WHERE id = ?2",
                params![wrong_id, ABBEY_ROAD_2019],
            )?;
            Ok(())
        })
        .await
        .expect("an older move");
    kit.state
        .user_data
        .set_starred("theo", &[(ItemType::Album, old.clone())], true)
        .await
        .expect("theo hearts the old one in Octo");

    kit.run().await;
    kit.reconcile().await;

    let moved_back = album_of(&kit, "mara", &new).await.expect("row");
    assert_eq!(moved_back, right, "heart, rating and plays");
    assert!(
        album_of(&kit, "mara", &old)
            .await
            .is_none_or(|row| !row.starred && row.rating == 0)
    );
    assert!(album_of(&kit, "theo", &old).await.expect("row").starred);
    let opens = kit
        .ask_library(
            "SELECT a.id FROM album_alias x JOIN album a ON a.ak = x.ak
             WHERE x.id = '2f85bba11322d154224f5dee3151bad2'",
        )
        .await;
    assert_eq!(opens, [[Some(new)]], "the old id opens the right edition");

    let before = kit.ask(EVERYTHING).await;
    kit.run().await;
    kit.reconcile().await;
    assert_eq!(kit.ask(EVERYTHING).await, before);
    kit.end().await;
}

#[tokio::test]
async fn a_shared_album_keeps_its_order_and_a_shared_playlist_its_repeats() {
    for (version, _) in VERSIONS {
        let kit = Kit::new(version);
        let songs: HashMap<String, (i64, i64)> = kit
            .snapshot()
            .songs
            .into_iter()
            .map(|song| (song.id, (song.disc, song.track)))
            .collect();
        kit.run().await;
        let shares: HashMap<String, Vec<String>> = kit
            .ask("SELECT description, entry_ids_json FROM share")
            .await
            .into_iter()
            .map(|row| {
                let ids = row[1].as_deref().expect("ids");
                (
                    row[0].clone().unwrap_or_default(),
                    serde_json::from_str(ids).expect("ids"),
                )
            })
            .collect();
        if let Some(album) = shares.get("A whole album") {
            let album: Vec<(i64, i64)> = album.iter().map(|id| songs[id]).collect();
            assert!(album.len() > 2, "{version}");
            assert!(album.is_sorted(), "{version}: {album:?}");
        }
        let playlist = &shares["A playlist"];
        let different: HashSet<&String> = playlist.iter().collect();
        assert!(different.len() < playlist.len(), "{version}: a song twice");
        kit.end().await;
    }
}
