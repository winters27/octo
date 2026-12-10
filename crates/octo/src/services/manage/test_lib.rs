//! A `library.db` and a `userdata.db` in a temp folder, and songs, folders, albums and
//! artists written straight into them, for the list tests.

use std::sync::Arc;

use octo_core::common::Clock;
use octo_store::Store;
use rusqlite::{named_params, params};
use serde_json::Value;

use super::paging::{self, ListCtx};
use super::rules::{RuleError, Rules, parse_sort};
use super::rules_sql::{self, CompileInput, Compiled, ListKind, PlaylistBindings, SqlScope};
use crate::services::accounts::{AccountService, CreateUserInput, UserRoles};
use crate::services::own_library::schema;
use crate::services::user_data::rule_fns;
use crate::services::user_data::{ItemType, UserAnnotation, UserDataService};

/// The person the lists are read for.
pub const OWNER: &str = "ann";
/// 2026-01-01T00:00:00Z.
pub const NOW_MS: i64 = 1_767_225_600_000;
/// 2025-01-01T00:00:00Z.
pub const CREATED_MS: i64 = 1_735_689_600_000;
pub const DAY_MS: i64 = 86_400_000;

/// One song row. `TestSong::new` fills a present song in library 1; set fields with struct
/// update syntax.
#[derive(Debug, Clone)]
pub struct TestSong {
    pub id: String,
    pub lib: i64,
    pub folder_fk: Option<i64>,
    pub album_fk: Option<i64>,
    pub path: String,
    pub missing_since: Option<i64>,
    pub missing_kind: Option<&'static str>,
    pub outside_root: bool,
    pub read_error: Option<&'static str>,
    pub title: String,
    pub album: String,
    pub artist: String,
    pub artist_id: String,
    pub album_artist: String,
    pub album_id: String,
    pub has_cover_art: bool,
    pub track: i64,
    pub disc: i64,
    pub year: i64,
    pub date: String,
    pub suffix: String,
    pub duration: f64,
    pub bit_rate: i64,
    pub sample_rate: i64,
    pub bit_depth: Option<i64>,
    pub channels: i64,
    pub genre: String,
    pub genres: Vec<String>,
    pub compilation: bool,
    pub comment: String,
    pub lyrics: String,
    pub bpm: Option<i64>,
    pub explicit: String,
    pub mbid: String,
    pub tags: String,
    pub created_ms: i64,
}

impl TestSong {
    pub fn new(id: &str, title: &str) -> TestSong {
        TestSong {
            id: id.to_string(),
            lib: 1,
            folder_fk: None,
            album_fk: None,
            path: format!("{id}.flac"),
            missing_since: None,
            missing_kind: None,
            outside_root: false,
            read_error: None,
            title: title.to_string(),
            album: String::new(),
            artist: String::new(),
            artist_id: String::new(),
            album_artist: String::new(),
            album_id: String::new(),
            has_cover_art: false,
            track: 0,
            disc: 0,
            year: 0,
            date: String::new(),
            suffix: "flac".to_string(),
            duration: 0.0,
            bit_rate: 0,
            sample_rate: 0,
            bit_depth: None,
            channels: 0,
            genre: String::new(),
            genres: Vec::new(),
            compilation: false,
            comment: String::new(),
            lyrics: String::new(),
            bpm: None,
            explicit: String::new(),
            mbid: String::new(),
            tags: "{}".to_string(),
            created_ms: CREATED_MS,
        }
    }
}

const INSERT_SONG: &str =
    "INSERT INTO song (id, id_source, lib, folder_fk, album_fk, rel_path, last_rel_path,
     birth_utc, created_utc, created_source, updated_utc, missing_since, missing_kind, outside_root,
     read_error, read_error_kind, title, album, artist, artist_id, album_artist, has_cover_art,
     track_number, disc_number, year, date, suffix, duration, bit_rate, sample_rate, bit_depth,
     channels, genre, compilation, comment, lyrics, bpm, explicit_status, mbz_recording_id, tags,
     album_id)
 VALUES (:id, 'minted', :lib, :folder_fk, :album_fk, :rel_path, :last_rel_path,
     :created, :created, 'first-sight', :created, :missing_since, :missing_kind, :outside_root,
     :read_error, :read_error_kind, :title, :album, :artist, :artist_id, :album_artist, :has_cover_art,
     :track, :disc, :year, :date, :suffix, :duration, :bit_rate, :sample_rate, :bit_depth,
     :channels, :genre, :compilation, :comment, :lyrics, :bpm, :explicit, :mbid, :tags,
     :album_id)";

pub struct TestLib {
    pub library: Store,
    pub user_data: Arc<UserDataService>,
    pub accounts: Arc<AccountService>,
    _dir: tempfile::TempDir,
}

impl TestLib {
    /// Both databases open, with libraries 1 and 2.
    pub async fn new() -> TestLib {
        let dir = tempfile::tempdir().expect("tempdir");
        let library = Store::open_with(
            dir.path().join("library.db"),
            schema::schema(),
            rule_fns::library_open_options(),
        )
        .expect("library opens");
        library.opened().await.expect("library is open");
        let user_data = UserDataService::new(dir.path(), Clock::system());
        user_data.open_store().await.expect("userdata opens");
        let accounts = AccountService::new(dir.path(), Clock::system());
        library
            .write(|tx| {
                for (lib, name) in [(1i64, "Music"), (2, "Other")] {
                    tx.execute(
                        "INSERT INTO library (lib, name, root, created_utc) VALUES (?1, ?2, CAST(?3 AS BLOB), 0)",
                        params![lib, name, format!("/{name}")],
                    )?;
                }
                Ok(())
            })
            .await
            .expect("libraries");
        let lib = TestLib {
            library,
            user_data,
            accounts,
            _dir: dir,
        };
        lib.add_account(OWNER, &[1, 2]).await;
        lib
    }

    /// An account named `name` that sees the libraries `libs`.
    pub async fn add_account(&self, name: &str, libs: &[i64]) {
        self.accounts
            .create_user(CreateUserInput {
                username: name.to_string(),
                password: "Password123!".to_string(),
                display_name: name.to_string(),
                email: format!("{name}@octo.local"),
                is_admin: false,
                roles: UserRoles::default(),
                library_ids: libs.to_vec(),
            })
            .await
            .expect("the account");
    }

    pub fn ctx(&self) -> ListCtx<'_> {
        ListCtx {
            library: &self.library,
            user_data: self.user_data.as_ref(),
            accounts: self.accounts.as_ref(),
        }
    }

    pub async fn add_songs(&self, songs: Vec<TestSong>) {
        self.library
            .write(move |tx| {
                for song in &songs {
                    let rel_path = song
                        .missing_since
                        .is_none()
                        .then(|| song.path.as_bytes().to_vec());
                    tx.prepare_cached(INSERT_SONG)?.execute(named_params! {
                        ":id": song.id,
                        ":lib": song.lib,
                        ":folder_fk": song.folder_fk,
                        ":album_fk": song.album_fk,
                        ":rel_path": rel_path,
                        ":last_rel_path": song.path.as_bytes(),
                        ":created": song.created_ms,
                        ":missing_since": song.missing_since,
                        ":missing_kind": song.missing_kind,
                        ":outside_root": song.outside_root,
                        ":read_error": song.read_error,
                        ":read_error_kind": song.read_error.map(|_| "permanent"),
                        ":title": song.title,
                        ":album": song.album,
                        ":artist": song.artist,
                        ":artist_id": song.artist_id,
                        ":album_artist": song.album_artist,
                        ":has_cover_art": song.has_cover_art,
                        ":track": song.track,
                        ":disc": song.disc,
                        ":year": song.year,
                        ":date": song.date,
                        ":suffix": song.suffix,
                        ":duration": song.duration,
                        ":bit_rate": song.bit_rate,
                        ":sample_rate": song.sample_rate,
                        ":bit_depth": song.bit_depth,
                        ":channels": song.channels,
                        ":genre": song.genre,
                        ":compilation": song.compilation,
                        ":comment": song.comment,
                        ":lyrics": song.lyrics,
                        ":bpm": song.bpm,
                        ":explicit": song.explicit,
                        ":mbid": song.mbid,
                        ":tags": song.tags,
                        ":album_id": song.album_id,
                    })?;
                    let sk = tx.last_insert_rowid();
                    for (position, name) in song.genres.iter().enumerate() {
                        tx.prepare_cached(
                            "INSERT OR IGNORE INTO genre (id, name) VALUES ('g-' || lower(?1), ?1)",
                        )?
                        .execute([name])?;
                        tx.prepare_cached(
                            "INSERT INTO song_genre (sk, gk, position)
                             SELECT ?1, gk, ?2 FROM genre WHERE id = 'g-' || lower(?3)",
                        )?
                        .execute(params![
                            sk,
                            i64::try_from(position).unwrap_or(0),
                            name
                        ])?;
                    }
                }
                Ok(())
            })
            .await
            .expect("songs");
    }

    /// A folder in library 1; `images` and `lyrics` are JSON lists, `lyrics` `None` when the
    /// folder was never scanned for lyrics.
    pub async fn add_folder(&self, fk: i64, images: &str, lyrics: Option<&str>) {
        let (images, lyrics) = (images.to_string(), lyrics.map(str::to_string));
        self.library
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO folder (fk, id, lib, rel_path, images, lyrics)
                     VALUES (?1, 'fo-' || ?1, 1, CAST('d' || ?1 AS BLOB), ?2, ?3)",
                    params![fk, images, lyrics],
                )?;
                Ok(())
            })
            .await
            .expect("folder");
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "each argument is one column of the album row it writes"
    )]
    pub async fn add_album(
        &self,
        ak: i64,
        id: &str,
        name: &str,
        album_artist: &str,
        year: i64,
        created_ms: i64,
        duration: f64,
    ) {
        let (id, name, album_artist) = (id.to_string(), name.to_string(), album_artist.to_string());
        self.library
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO album (ak, id, lib, rule, name, album_artist, max_year, min_year, duration,
                         created_utc, updated_utc)
                     VALUES (?1, ?2, 1, 'test', ?3, ?4, ?5, ?5, ?6, ?7, ?7)",
                    params![ak, id, name, album_artist, year, duration, created_ms],
                )?;
                Ok(())
            })
            .await
            .expect("album");
    }

    pub async fn add_artist(&self, rk: i64, id: &str, name: &str, created_ms: i64) {
        let (id, name) = (id.to_string(), name.to_string());
        self.library
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO artist (rk, id, name_key, name, created_utc, updated_utc)
                     VALUES (?1, ?2, lower(?3), ?3, ?4, ?4)",
                    params![rk, id, name, created_ms],
                )?;
                Ok(())
            })
            .await
            .expect("artist");
    }

    pub async fn link_artist(&self, song_id: &str, rk: i64, role: &str) {
        let (song_id, role) = (song_id.to_string(), role.to_string());
        self.library
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO song_artist (sk, rk, role, position) SELECT sk, ?2, ?3, 0 FROM song WHERE id = ?1",
                    params![song_id, rk, role],
                )?;
                Ok(())
            })
            .await
            .expect("song artist");
    }

    /// `old` becomes an old id of the song `song_id`.
    pub async fn add_alias(&self, old: &str, song_id: &str) {
        let (old, song_id) = (old.to_string(), song_id.to_string());
        self.library
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO song_alias (id, sk) SELECT ?1, sk FROM song WHERE id = ?2",
                    params![old, song_id],
                )?;
                Ok(())
            })
            .await
            .expect("alias");
    }

    pub async fn annotate(&self, user: &str, item_type: ItemType, rows: Vec<UserAnnotation>) {
        self.user_data
            .upsert_annotations_batch(user, item_type, &rows)
            .await
            .expect("annotations");
    }

    /// The ids `compiled` lists for [`OWNER`], every page, up to `cap`.
    pub async fn ids(&self, compiled: &Arc<Compiled>, cap: usize) -> Vec<String> {
        paging::read_all(self.ctx(), OWNER, compiled, cap)
            .await
            .expect("the list reads")
            .into_iter()
            .map(|hit| hit.id)
            .collect()
    }
}

pub fn ann(id: &str, rating: i32, plays: i64, loved: bool, played: Option<&str>) -> UserAnnotation {
    UserAnnotation {
        item_id: id.to_string(),
        starred: loved,
        starred_utc: loved.then(|| "2025-01-01T00:00:00Z".to_string()),
        rating,
        play_count: plays,
        last_played_utc: played.map(str::to_string),
    }
}

pub fn rules(value: Value) -> Rules {
    Rules::from_value(&value).expect("the rules read")
}

pub fn compile_for(
    kind: ListKind,
    rules: &Rules,
    scope: &SqlScope,
    playlists: &PlaylistBindings,
    seed: u32,
) -> Result<Arc<Compiled>, RuleError> {
    rules_sql::compile(&CompileInput {
        kind,
        rules,
        sort: &[],
        scope,
        owner: OWNER,
        now_ms: NOW_MS,
        playlists,
        seed,
    })
    .map(Arc::new)
}

/// `rules` compiled for a saved view, sorted by `sort` (`-` for descending).
pub fn compile_sorted(kind: ListKind, rules: &Rules, sort: &str, seed: u32) -> Arc<Compiled> {
    let sort = parse_sort(sort).expect("the sort reads");
    Arc::new(
        rules_sql::compile(&CompileInput {
            kind,
            rules,
            sort: &sort,
            scope: &SqlScope::saved(),
            owner: OWNER,
            now_ms: NOW_MS,
            playlists: &PlaylistBindings::default(),
            seed,
        })
        .expect("compiles"),
    )
}
