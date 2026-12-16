//! A Manage service over a real `library.db` (with the rule functions) in a temp folder, Octo
//! mode, a test clock, and the real accounts and user data of a test `AppState`. The test
//! builder makes the service, as start-up does, over this store and clock.

use std::path::Path;
use std::sync::Arc;

use octo_core::settings::{AppSettings, ServerMode};
use octo_library::LibPath;
use octo_store::Store;
use rusqlite::params;
use tempfile::TempDir;

use super::service::{ManageClock, ManageService, TestClock};
use crate::app::{AppState, TestServices};
use crate::services::accounts::{AuthUser, CreateUserInput, Principal, UpdateUserInput, UserRoles};
use crate::services::own_library::{meta, schema};
use crate::services::user_data::rule_fns::library_open_options;

pub const START_MS: i64 = 1_765_000_000_000;

pub struct Fixture {
    pub state: octo_gate_ticket::Guarded<AppState>,
    pub store: Store,
    pub service: Arc<ManageService>,
    pub clock: Arc<TestClock>,
    _dir: TempDir,
}

/// One song row's facts for [`Fixture::add_song`].
#[derive(Debug, Clone)]
pub struct SongSpec {
    pub lib: i64,
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_fk: Option<i64>,
    pub year: i64,
    pub genre: String,
    pub explicit: String,
    pub duration: f64,
}

impl SongSpec {
    pub fn new(lib: i64, id: &str, title: &str) -> SongSpec {
        SongSpec {
            lib,
            id: id.to_string(),
            title: title.to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            album_fk: None,
            year: 2020,
            genre: "Pop".to_string(),
            explicit: String::new(),
            duration: 180.0,
        }
    }
}

impl Fixture {
    /// Octo mode, the owner account `owner` (admin, library 1), no library rows yet.
    pub async fn start() -> Fixture {
        let dir = tempfile::tempdir().expect("a temp folder");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&config).expect("the config folder");
        let store = Store::open_with(
            dir.path().join("library.db"),
            schema::schema(),
            library_open_options(),
        )
        .expect("the library store");
        store.opened().await.expect("the library store opens");
        let clock = TestClock::new(START_MS);
        let library = store.clone();
        let mut settings = AppSettings::default();
        settings.server.mode = ServerMode::Octo;
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(config),
                manage_library: Some(Arc::new(move || Some(library.clone()))),
                manage_clock: Some(Arc::clone(&clock) as Arc<dyn ManageClock>),
                ..TestServices::default()
            },
        );
        state
            .accounts
            .bootstrap_owner("owner", "OwnerPass123!", Some("Owner"), Some("owner@octo.local"))
            .await
            .expect("the owner account");
        let service: Arc<ManageService> = state.manage.clone().expect("Octo mode builds the manage service");
        Fixture {
            state,
            store,
            service,
            clock,
            _dir: dir,
        }
    }

    /// The state as a handler takes it.
    pub fn app_state(&self) -> AppState {
        AppState::clone(&self.state)
    }

    /// A signed-in person: the account (made now) and the principal a request carries.
    pub async fn user(&self, name: &str, admin: bool, libs: &[i64]) -> Principal {
        let summary = self
            .state
            .accounts
            .create_user(CreateUserInput {
                username: name.to_string(),
                password: "Password123!".to_string(),
                display_name: name.to_string(),
                email: format!("{name}@octo.local"),
                is_admin: admin,
                roles: UserRoles::default(),
                library_ids: libs.to_vec(),
            })
            .await
            .expect("the account");
        Principal::User(AuthUser {
            id: summary.id,
            username: summary.username,
            display_name: summary.display_name,
            email: summary.email,
            is_admin: summary.is_admin,
            roles: summary.roles,
            library_ids: summary.library_ids,
            api_key_id: None,
        })
    }

    pub async fn disable(&self, name: &str) {
        self.state
            .accounts
            .update_user_by_username(
                name,
                UpdateUserInput {
                    disabled: Some(true),
                    ..UpdateUserInput::default()
                },
            )
            .await
            .expect("the account is disabled");
    }

    /// A library row; answers its `lib`.
    pub async fn add_library(&self, name: &str) -> i64 {
        let name = name.to_string();
        self.store
            .write(move |tx| {
                let root = format!("/music/{name}");
                Ok(meta::create_library(
                    tx,
                    &name,
                    Path::new(&root),
                    1,
                    &LibPath::root(),
                    START_MS,
                )?)
            })
            .await
            .expect("the library row")
    }

    /// An album row; answers its `ak`.
    pub async fn add_album(&self, lib: i64, id: &str, name: &str, artist: &str) -> i64 {
        let (id, name, artist) = (id.to_string(), name.to_string(), artist.to_string());
        self.store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO album (id, lib, rule, name, album_artist, created_utc, updated_utc)
                     VALUES (?1, ?2, 'musicbrainz_albumid|albumartistid,album,albumversion', ?3, ?4, ?5, ?5)",
                    params![id, lib, name, artist, START_MS],
                )?;
                Ok(tx.last_insert_rowid())
            })
            .await
            .expect("the album row")
    }

    /// A present song row; answers its `sk`.
    pub async fn add_song(&self, song: SongSpec) -> i64 {
        self.store
            .write(move |tx| {
                let path = format!("{}/{}.flac", song.album, song.id);
                tx.execute(
                    "INSERT INTO song (id, id_source, lib, album_fk, rel_path, last_rel_path, birth_utc, created_utc,
                         created_source, updated_utc, title, artist, album, album_artist, year, genre,
                         explicit_status, duration, size, mtime_ns, suffix)
                     VALUES (?1, 'minted', ?2, ?3, ?4, ?4, ?5, ?5, 'first-sight', ?5, ?6, ?7, ?8, ?7, ?9, ?10, ?11,
                         ?12, 1000, 7, 'flac')",
                    params![
                        song.id,
                        song.lib,
                        song.album_fk,
                        path.as_bytes(),
                        START_MS,
                        song.title,
                        song.artist,
                        song.album,
                        song.year,
                        song.genre,
                        song.explicit,
                        song.duration,
                    ],
                )?;
                Ok(tx.last_insert_rowid())
            })
            .await
            .expect("the song row")
    }

    /// Runs `sql` with no parameters on the writer.
    pub async fn exec(&self, sql: &str) {
        let sql = sql.to_string();
        self.store
            .write(move |tx| {
                tx.execute_batch(&sql)?;
                Ok(())
            })
            .await
            .expect("the statement runs");
    }
}
