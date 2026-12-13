use std::path::PathBuf;
use std::time::Duration;

use octo_core::settings::{AppSettings, ServerMode};
use rusqlite::types::ValueRef;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::super::aes_gcm::DEFAULT_NAVIDROME_KEY;
use super::super::nd_tables::navidrome_ns;
use super::super::tests::{build_fixture_navidrome_db, write_tagged_mp3};
use super::super::{
    MigrationOptions, MigrationReport, reconcile_pending_source_aliases, run_navidrome_migration,
};
use super::*;
use crate::app::{AppState, TestServices};
use crate::services::library_server::query::{
    AlbumListQuery, AlbumListSort, LibraryQuery, LibraryScope as QueryScope,
};

fn navidrome_ms(value: ValueRef<'_>) -> Option<i64> {
    navidrome_ns(value).map(|ns| ns / 1_000_000)
}

struct Song {
    id: &'static str,
    path: &'static str,
    album: &'static str,
    added: &'static str,
}

const SONGS: &[Song] = &[
    Song {
        id: "nd-a1",
        path: "Band/Alpha/01.mp3",
        album: "Alpha",
        added: "2024-03-02 19:43:35.762680065+00:00",
    },
    Song {
        id: "nd-b1",
        path: "Band/Beta/01.mp3",
        album: "Beta",
        added: "2025-11-08T00:32:35.417309065Z",
    },
    Song {
        id: "nd-c1",
        path: "Band/Gamma/01.mp3",
        album: "Gamma",
        added: "2025-06-13 08:00:00",
    },
    Song {
        id: "nd-a2",
        path: "Band/Alpha/02.mp3",
        album: "Alpha",
        added: "2025-10-01 12:00:00+02:00",
    },
];

const SONGS_NEWEST_FIRST: &[&str] = &[
    "Band/Beta/01.mp3",
    "Band/Alpha/02.mp3",
    "Band/Gamma/01.mp3",
    "Band/Alpha/01.mp3",
];
const ALBUMS_NEWEST_FIRST: &[&str] = &["Beta", "Gamma", "Alpha"];

struct Move {
    _dir: tempfile::TempDir,
    music: PathBuf,
    navidrome: PathBuf,
    state: octo_gate_ticket::Guarded<AppState>,
    opts: MigrationOptions,
    stop: CancellationToken,
    library: Option<JoinHandle<()>>,
}

impl Move {
    fn new() -> Move {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("config");
        let music = dir.path().join("music");
        std::fs::create_dir_all(&config).expect("config");
        std::fs::create_dir_all(&music).expect("music");
        let navidrome = dir.path().join("navidrome.db");
        build_fixture_navidrome_db(&navidrome, 20250601000000, DEFAULT_NAVIDROME_KEY);
        let conn = Connection::open(&navidrome).expect("navidrome.db");
        conn.execute_batch("DELETE FROM media_file; DELETE FROM album;")
            .expect("own songs only");
        for song in SONGS {
            write_tagged_mp3(&music.join(song.path), song.id, "Band", song.album, 2000);
            conn.execute(
                "INSERT INTO media_file (id, library_id, path, album_id, artist_id)
                 VALUES (?1, 1, ?2, ?3, 'nd-ar-1')",
                params![song.id, song.path, format!("nd-{}", song.album)],
            )
            .expect("song");
            conn.execute(
                "INSERT OR IGNORE INTO album (id, name, album_artist) VALUES (?1, ?2, 'Band')",
                params![format!("nd-{}", song.album), song.album],
            )
            .expect("album");
        }
        drop(conn);

        let mut settings = AppSettings::default();
        settings.server.mode = ServerMode::Octo;
        settings.subsonic.url = None;
        settings.subsonic.auto_detect_download_path = false;
        settings.subsonic.enable_search_discovery = false;
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(config),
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
            db_path: navidrome.to_string_lossy().into_owned(),
            switch_to_octo_mode: true,
            ..Default::default()
        };
        Move {
            _dir: dir,
            music,
            navidrome,
            state,
            opts,
            stop: CancellationToken::new(),
            library: None,
        }
    }

    fn navidrome_dates_its_music(&self) {
        let conn = Connection::open(&self.navidrome).expect("navidrome.db");
        conn.execute_batch(
            "ALTER TABLE media_file ADD COLUMN created_at datetime;
             ALTER TABLE media_file ADD COLUMN birth_time datetime;
             ALTER TABLE album ADD COLUMN created_at datetime;",
        )
        .expect("date columns");
        for song in SONGS {
            conn.execute(
                "UPDATE media_file SET created_at = ?2, birth_time = ?2 WHERE id = ?1",
                params![song.id, song.added],
            )
            .expect("song date");
        }
        conn.execute_batch(
            "UPDATE album SET created_at = '2024-03-02 19:43:35.762680065+00:00' WHERE id = 'nd-Alpha';
             UPDATE album SET created_at = '2025-11-08 00:32:35.417309065+00:00' WHERE id = 'nd-Beta';",
        )
        .expect("album dates");
    }

    async fn scan_the_library(&mut self) {
        let library = self.state.own_library.clone();
        let stop = self.stop.clone();
        self.library = Some(tokio::spawn(async move {
            let _ = library.run(stop).await;
        }));
        self.wait_for_pass_after(0).await;
    }

    async fn wait_for_pass_after(&self, pass: i64) {
        tokio::time::timeout(
            Duration::from_secs(30),
            self.state.own_library.state().wait_for(move |s| {
                s.pass.is_none()
                    && s.counts.present == SONGS.len() as u64
                    && s.last_pass.as_ref().is_some_and(|end| end.pass > pass)
            }),
        )
        .await
        .expect("the pass ends");
    }

    async fn run(&self) -> MigrationReport {
        run_navidrome_migration(&self.state, &self.opts)
            .await
            .expect("the move")
    }

    async fn songs_newest_first(&self) -> Vec<String> {
        self.read(|conn| {
            conn.prepare("SELECT last_rel_path FROM song ORDER BY created_utc DESC, sk")?
                .query_map([], |row| row.get::<_, Vec<u8>>(0))?
                .map(|path| path.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
                .collect()
        })
        .await
    }

    async fn albums_newest_first(&self) -> Vec<String> {
        LibraryQuery::new(self.state.own_library.live_store().expect("open library"))
            .get_album_list(
                AlbumListQuery {
                    sort: AlbumListSort::Newest,
                    size: 10,
                    offset: 0,
                    from_year: None,
                    to_year: None,
                    genre: None,
                    seed: 0,
                },
                QueryScope::All,
            )
            .await
            .expect("album list")
            .into_iter()
            .map(|album| album.name)
            .collect()
    }

    async fn assert_navidromes_order(&self) {
        assert_eq!(self.songs_newest_first().await, SONGS_NEWEST_FIRST);
        assert_eq!(self.albums_newest_first().await, ALBUMS_NEWEST_FIRST);
    }

    async fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> T {
        self.state
            .own_library
            .live_store()
            .expect("open library")
            .read(read)
            .await
            .expect("read")
    }

    /// From here on, counts every write of a song's dates. A scan in the background writes songs
    /// too, but never their dates.
    async fn count_date_writes(&self) {
        self.state
            .own_library
            .live_store()
            .expect("library")
            .write(|tx| {
                Ok(tx.execute_batch(
                    "CREATE TABLE date_writes (sk INTEGER NOT NULL) STRICT;
                     CREATE TRIGGER count_date_writes
                         AFTER UPDATE OF created_utc, birth_utc, created_source ON song
                         BEGIN INSERT INTO date_writes VALUES (NEW.sk); END;",
                )?)
            })
            .await
            .expect("trigger");
    }

    async fn date_writes(&self) -> i64 {
        self.read(|conn| conn.query_row("SELECT count(*) FROM date_writes", [], |row| row.get(0)))
            .await
    }

    async fn end(self) {
        self.stop.cancel();
        if let Some(library) = self.library {
            let _ = library.await;
        }
    }
}

#[tokio::test]
async fn a_move_keeps_the_order_music_was_added_in() {
    let mut kit = Move::new();
    kit.navidrome_dates_its_music();
    kit.scan_the_library().await;

    let report = kit.run().await;

    assert_eq!(report.songs_dated, SONGS.len());
    kit.assert_navidromes_order().await;
    let artist_added: i64 = kit
        .read(|conn| conn.query_row("SELECT min(created_utc) FROM artist", [], |row| row.get(0)))
        .await;
    assert_eq!(
        Some(artist_added),
        navidrome_ms(ValueRef::Text(SONGS[0].added.as_bytes()))
    );
    assert!(
        kit.state
            .user_data
            .list_bound_source_dates()
            .await
            .expect("staged")
            .is_empty()
    );
    kit.end().await;
}

#[tokio::test]
async fn music_octo_finds_after_the_move_still_takes_its_added_date() {
    let mut kit = Move::new();
    kit.navidrome_dates_its_music();
    assert_eq!(kit.run().await.songs_dated, 0);

    kit.scan_the_library().await;
    let outcome =
        reconcile_pending_source_aliases(&kit.state.own_library, &kit.state.accounts, &kit.state.user_data)
            .await
            .expect("reconcile");

    assert_eq!((outcome.songs_dated, outcome.albums_dated), (SONGS.len(), 2));
    kit.assert_navidromes_order().await;
    kit.end().await;
}

#[tokio::test]
async fn a_move_run_again_brings_the_dates_the_first_one_left_behind() {
    let mut kit = Move::new();
    kit.scan_the_library().await;
    assert_eq!(kit.run().await.songs_dated, 0);
    assert_ne!(kit.songs_newest_first().await, SONGS_NEWEST_FIRST);

    kit.navidrome_dates_its_music();
    assert_eq!(kit.run().await.songs_dated, SONGS.len());
    kit.assert_navidromes_order().await;

    kit.count_date_writes().await;
    assert_eq!(kit.run().await.songs_dated, SONGS.len());
    assert_eq!(kit.date_writes().await, 0, "a third run writes no dates");
    kit.assert_navidromes_order().await;
    kit.end().await;
}

#[tokio::test]
async fn navidromes_date_replaces_an_older_date_octo_took_from_the_file() {
    let mut kit = Move::new();
    kit.navidrome_dates_its_music();
    kit.scan_the_library().await;
    kit.state
        .own_library
        .live_store()
        .expect("library")
        .write(|tx| {
            Ok(tx.execute_batch(
                "UPDATE song SET created_utc = 946684800000 + sk, birth_utc = 946684800000 + sk,
                     created_source = 'birth';
                 UPDATE album SET created_utc = 946684800000;
                 UPDATE artist SET created_utc = 946684800000;",
            )?)
        })
        .await
        .expect("files from the year 2000");

    assert_eq!(kit.run().await.songs_dated, SONGS.len());

    kit.assert_navidromes_order().await;
    let oldest: Vec<i64> = kit
        .read(|conn| {
            conn.prepare(
                "SELECT min(created_utc) FROM song UNION ALL SELECT min(created_utc) FROM album
                 UNION ALL SELECT min(created_utc) FROM artist",
            )?
            .query_map([], |row| row.get(0))?
            .collect()
        })
        .await;
    assert!(
        oldest.iter().all(|at| *at > 1_577_836_800_000),
        "no date from the files is left: {oldest:?}"
    );
    kit.end().await;
}

#[tokio::test]
async fn a_later_scan_and_a_changed_song_keep_the_dates() {
    let mut kit = Move::new();
    kit.navidrome_dates_its_music();
    kit.scan_the_library().await;
    kit.run().await;

    write_tagged_mp3(
        &kit.music.join("Band/Gamma/01.mp3"),
        "A new title",
        "Band",
        "Gamma Deluxe",
        2001,
    );
    let pass = kit
        .state
        .own_library
        .state()
        .get()
        .last_pass
        .as_ref()
        .map_or(0, |end| end.pass);
    kit.state.own_library.scan(true).expect("scan");
    kit.wait_for_pass_after(pass).await;

    assert_eq!(kit.songs_newest_first().await, SONGS_NEWEST_FIRST);
    assert_eq!(kit.albums_newest_first().await, ["Beta", "Gamma Deluxe", "Alpha"]);
    kit.end().await;
}

#[tokio::test]
async fn the_oldest_date_wins_adopted_dates_stay_and_a_gone_songs_date_waits() {
    let mut kit = Move::new();
    kit.navidrome_dates_its_music();
    kit.scan_the_library().await;
    kit.run().await;
    let ids: Vec<String> = kit
        .read(|conn| {
            conn.prepare("SELECT id FROM song ORDER BY last_rel_path")?
                .query_map([], |row| row.get(0))?
                .collect()
        })
        .await;
    let store = kit.state.own_library.live_store().expect("open library");
    let (adopted, gone) = (ids[1].clone(), ids[3].clone());
    store
        .write(move |tx| {
            tx.execute(
                "UPDATE song SET created_source = 'adopted', created_utc = 5000 WHERE id = ?1",
                [adopted],
            )?;
            tx.execute(
                "DELETE FROM song_artist WHERE sk = (SELECT sk FROM song WHERE id = ?1)",
                [&gone],
            )?;
            tx.execute("DELETE FROM song WHERE id = ?1", [&gone])?;
            Ok(())
        })
        .await
        .expect("edit rows");
    let dated = |source_id: &str, added_ms: i64| StagedSourceDates {
        source_kind: "navidrome".to_string(),
        item_type: ItemType::Song,
        source_id: source_id.to_string(),
        added_ms: Some(added_ms),
        birth_ms: None,
    };
    let staged = [
        dated("nd-a1", 9_999_999_999_999),
        dated("nd-a2", 4_000),
        dated("nd-b1", 3_000),
        dated("nd-c1", 2_000),
    ];
    kit.state
        .user_data
        .stage_source_dates(&staged)
        .await
        .expect("staged");

    let outcome = apply_source_dates(&kit.state.own_library, &kit.state.user_data)
        .await
        .expect("applied");

    assert_eq!(outcome.songs, 3);
    let dates: Vec<i64> = kit
        .read(|conn| {
            conn.prepare("SELECT created_utc FROM song ORDER BY last_rel_path")?
                .query_map([], |row| row.get(0))?
                .collect()
        })
        .await;
    let first = navidrome_ms(ValueRef::Text(SONGS[0].added.as_bytes())).expect("date");
    assert_eq!(dates, [first, 5_000, 3_000]);
    let waiting = kit
        .state
        .user_data
        .list_bound_source_dates()
        .await
        .expect("staged");
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].0.source_id, "nd-c1");
    kit.end().await;
}

#[test]
fn navidrome_times_are_read_however_they_were_written() {
    let text = |raw: &'static str| navidrome_ms(ValueRef::Text(raw.as_bytes()));
    let at = Some(1_786_736_615_762);
    for raw in [
        "2026-08-14 19:43:35.762680065+00:00",
        "2026-08-14T19:43:35.762680065Z",
        "2026-08-14 21:43:35.762+02:00",
        "2026-08-14 19:43:35.762",
        "2026-08-14T19:43:35.762",
        "2026-08-14 19:43:35.762680065 +0000 UTC",
    ] {
        assert_eq!(text(raw), at, "{raw}");
    }
    assert_eq!(
        navidrome_ms(ValueRef::Integer(1_786_736_615)),
        Some(1_786_736_615_000)
    );
    for number in [
        1_786_736_615_762,
        1_786_736_615_762_680,
        1_786_736_615_762_680_065,
    ] {
        assert_eq!(navidrome_ms(ValueRef::Integer(number)), at, "{number}");
    }
    for raw in [
        "",
        "0",
        "soon",
        "0001-01-01 00:00:00+00:00",
        "0001-01-01T00:00:00Z",
    ] {
        assert_eq!(text(raw), None, "{raw}");
    }
    assert_eq!(navidrome_ms(ValueRef::Integer(0)), None);
    assert_eq!(navidrome_ms(ValueRef::Integer(-62_135_596_800)), None);
    assert_eq!(navidrome_ms(ValueRef::Null), None);
}

#[test]
fn a_missing_songs_date_is_left_behind_unless_all_are_missing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("navidrome.db");
    build_fixture_navidrome_db(&path, 20250601000000, DEFAULT_NAVIDROME_KEY);
    let conn = Connection::open(&path).expect("navidrome.db");
    conn.execute_batch(
        "ALTER TABLE media_file ADD COLUMN created_at datetime;
         ALTER TABLE media_file ADD COLUMN missing INTEGER;
         UPDATE media_file SET created_at = '2025-01-01 00:00:00';
         INSERT INTO media_file (id, library_id, path, album_id, artist_id, created_at, missing)
         VALUES ('nd-old', 1, 'Radiohead/Kid A/1.mp3', 'nd-al-1', 'nd-ar-1', '2024-01-01 00:00:00', 1);",
    )
    .expect("dates");
    let ids = || -> Vec<String> {
        let snap = super::super::reader::read_navidrome_snapshot(&path, None).expect("snapshot");
        let mut ids: Vec<String> = navidrome_dates(&snap)
            .into_iter()
            .map(|dates| dates.source_id)
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(), ["nd-song-1"]);
    conn.execute("UPDATE media_file SET missing = 1", [])
        .expect("folder away");
    assert_eq!(ids(), ["nd-old", "nd-song-1"]);
}
