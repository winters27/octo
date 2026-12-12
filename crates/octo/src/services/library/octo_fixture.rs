//! A `library.db` with songs on disk, Octo-mode settings that still name a Navidrome address, and
//! a fake at that address that answers 500 to anything and counts what it was asked. For the
//! tests of every consumer that must not call Navidrome in Octo mode.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use image::codecs::jpeg::JpegEncoder;
use image::{Rgb, RgbImage};
use octo_core::common::Clock;
use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SettingsStore, SubsonicSettings};
use octo_library::LibPath;
use octo_store::Store;
use rusqlite::params;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::services::accounts::{AccountService, CreateUserInput, UserRoles};
use crate::services::common::MusicFolder;
use crate::services::library::library_api::LibraryApi;
use crate::services::library::own_library_api::{OwnLibraryApi, OwnLibraryParts};
use crate::services::local::test_support::FakeLocalLibrary;
use crate::services::own_library::{meta, schema};
use crate::services::user_data::UserDataService;

pub(crate) struct OctoRig {
    pub dir: tempfile::TempDir,
    pub root: PathBuf,
    pub store: Store,
    pub settings: Arc<SettingsStore>,
    pub api: Arc<dyn LibraryApi>,
    pub fake: MockServer,
}

impl OctoRig {
    pub async fn new() -> OctoRig {
        OctoRig::at(None).await
    }

    /// The library's folder is `root` when given (a folder the test already filled), else a new one.
    pub async fn at(root: Option<&Path>) -> OctoRig {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = match root {
            Some(root) => root.to_path_buf(),
            None => {
                let root = dir.path().join("music");
                std::fs::create_dir_all(&root).expect("music folder");
                root
            }
        };
        let store = Store::open(dir.path().join("library.db"), schema::schema()).expect("library.db");
        store.opened().await.expect("library.db opens");
        let row_root = root.clone();
        store
            .write(move |tx| {
                meta::create_library(tx, "Music", &row_root, 1, &LibPath::root(), 1_000)?;
                Ok(())
            })
            .await
            .expect("the library row");
        let fake = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(500))
            .mount(&fake)
            .await;
        let settings = Arc::new(SettingsStore::for_tests(AppSettings {
            server: ServerSettings {
                mode: ServerMode::Octo,
                ..Default::default()
            },
            subsonic: SubsonicSettings {
                url: Some(fake.uri()),
                admin_username: Some("amy".to_string()),
                ..Default::default()
            },
            ..Default::default()
        }));
        settings.fix_startup_mode();
        settings.set_keeper_name(Some("amy".to_string()));
        let user_data = UserDataService::new(dir.path(), Clock::system());
        user_data.open_store().await.expect("userdata.db");
        let accounts = AccountService::new(dir.path(), Clock::system());
        for (name, admin) in [("amy", true), ("lee", false)] {
            accounts
                .create_user(CreateUserInput {
                    username: name.to_string(),
                    password: "ApiPass123".to_string(),
                    display_name: name.to_string(),
                    email: format!("{name}@example.com"),
                    is_admin: admin,
                    roles: UserRoles::default(),
                    library_ids: vec![1],
                })
                .await
                .expect("an account");
        }
        let music_folder = MusicFolder::new(&settings);
        music_folder.set_for_tests(&root);
        let source = store.clone();
        let api: Arc<dyn LibraryApi> = Arc::new(OwnLibraryApi::new(OwnLibraryParts {
            library: Arc::new(move || Box::pin(std::future::ready(Some(source.clone())))),
            user_data,
            accounts,
            settings: Arc::clone(&settings),
            music_folder,
        }));
        OctoRig {
            dir,
            root,
            store,
            settings,
            api,
            fake,
        }
    }

    /// How many requests the fake Navidrome has been asked.
    pub async fn requests(&self) -> usize {
        self.fake.received_requests().await.map_or(0, |asked| asked.len())
    }

    /// A stand-in local library service whose own store is this rig's `library.db`.
    pub fn local(&self) -> Arc<FakeLocalLibrary> {
        Arc::new(FakeLocalLibrary::with_own_store(self.store.clone()))
    }

    /// A file under the library folder (its folders made).
    pub fn file(&self, rel: &str) -> PathBuf {
        let file = self.root.join(rel);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("the folders");
        }
        std::fs::write(&file, b"audio").expect("the song file");
        file
    }

    /// A present song: its file on disk and its row.
    pub async fn song(&self, id: &str, rel: &str, title: &str, artist: &str, album: &str) -> PathBuf {
        let file = self.file(rel);
        self.row(id, rel, title, artist, album, "", "").await;
        file
    }

    /// A present song's row alone, 261.0 seconds long, its album id `album-of-<id>`; the size and
    /// time are the file's when it exists.
    pub async fn row(
        &self,
        id: &str,
        rel: &str,
        title: &str,
        artist: &str,
        album: &str,
        lyrics: &str,
        explicit: &str,
    ) {
        let (size, mtime) = match std::fs::metadata(self.root.join(rel)) {
            Ok(metadata) => (metadata.len() as i64, mtime_ns(&metadata)),
            Err(_) => (0, 0),
        };
        let suffix = rel.rsplit('.').next().unwrap_or("").to_string();
        let args = (
            id.to_string(),
            rel.to_string(),
            title.to_string(),
            artist.to_string(),
            album.to_string(),
            lyrics.to_string(),
            explicit.to_string(),
        );
        self.store
            .write(move |tx| {
                let (id, rel, title, artist, album, lyrics, explicit) = args;
                tx.execute(
                    "INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, size, mtime_ns, title,
                         artist, album, suffix, duration, lyrics, explicit_status, album_id, birth_utc,
                         created_utc, created_source, updated_utc)
                     VALUES (?1, 'minted', 1, ?2, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 261.0, ?9, ?10, ?11,
                         1000, 1000, 'first-sight', 1000)",
                    params![
                        id,
                        rel.as_bytes(),
                        size,
                        mtime,
                        title,
                        artist,
                        album,
                        suffix,
                        lyrics,
                        explicit,
                        format!("album-of-{id}")
                    ],
                )?;
                Ok(())
            })
            .await
            .expect("the song row");
    }

    /// A song the library lost: no path, but every other fact a present song of the same title,
    /// artist and album would match on, 261.0 seconds long like `row`, so a read that forgot to
    /// leave missing rows out would find it.
    pub async fn missing(&self, id: &str, rel: &str, title: &str, artist: &str, album: &str) {
        let args = (
            id.to_string(),
            rel.to_string(),
            title.to_string(),
            artist.to_string(),
            album.to_string(),
        );
        self.store
            .write(move |tx| {
                let (id, rel, title, artist, album) = args;
                let suffix = rel.rsplit('.').next().unwrap_or("").to_string();
                tx.execute(
                    "INSERT INTO song (id, id_source, lib, last_rel_path, missing_since, title, artist,
                         album, suffix, duration, album_id, birth_utc, created_utc, created_source,
                         updated_utc)
                     VALUES (?1, 'minted', 1, ?2, 2000, ?3, ?4, ?5, ?6, 261.0, ?7, 1000, 1000,
                         'first-sight', 1000)",
                    params![
                        id,
                        rel.as_bytes(),
                        title,
                        artist,
                        album,
                        suffix,
                        format!("album-of-{id}")
                    ],
                )?;
                Ok(())
            })
            .await
            .expect("the missing row");
    }

    /// An album `alb-1` whose folder `Artist/Album` holds `01.flac` and a real `cover.jpg`.
    pub async fn cover_album(&self) -> PathBuf {
        let song = self.file("Artist/Album/01.flac");
        let image = RgbImage::from_pixel(400, 400, Rgb([200, 40, 40]));
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 88)
            .encode_image(&image)
            .expect("a JPEG encodes");
        std::fs::write(self.root.join("Artist/Album/cover.jpg"), jpeg).expect("the cover");
        self.store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO folder (id, lib, rel_path, images) VALUES ('f-1', 1, ?1, '[\"cover.jpg\"]')",
                    params![b"Artist/Album".to_vec()],
                )?;
                tx.execute(
                    "INSERT INTO album (id, lib, rule, name, folder_ids, created_utc, updated_utc)
                     VALUES ('alb-1', 1, 'x', 'Album', '[\"f-1\"]', 1000, 1000)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO song (id, id_source, lib, folder_fk, album_fk, rel_path, last_rel_path,
                         title, artist, album, album_id, suffix, birth_utc, created_utc, created_source,
                         updated_utc)
                     VALUES ('s-cover', 'minted', 1,
                         (SELECT fk FROM folder WHERE id = 'f-1'), (SELECT ak FROM album WHERE id = 'alb-1'),
                         ?1, ?1, 'One', 'Artist', 'Album', 'alb-1', 'flac', 1000, 1000, 'first-sight', 1000)",
                    params![b"Artist/Album/01.flac".to_vec()],
                )?;
                Ok(())
            })
            .await
            .expect("the album rows");
        song
    }
}

/// The modification time `library.db` keeps for a file, read the way the scanner reads it.
fn mtime_ns(metadata: &std::fs::Metadata) -> i64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.mtime() * 1_000_000_000 + metadata.mtime_nsec()
    }
    #[cfg(not(unix))]
    {
        metadata
            .modified()
            .expect("mtime")
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after 1970")
            .as_nanos() as i64
    }
}
