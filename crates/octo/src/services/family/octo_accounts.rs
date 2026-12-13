//! Octo-native [`MemberAccounts`] implementation backed by `accounts.db` (`AccountsService`)
//! and `library.db` (`OwnLibraryService`), plus a mode-dispatched wrapper that switches cleanly
//! between Navidrome and Octo based on `Server:Mode`.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use octo_core::common::Clock;
use octo_core::settings::{ServerMode, SettingsStore};
use rusqlite::params;
use serde_json::{Map, Value};

use super::family_service::MemberAccounts;
use super::navidrome_admin::{AdminError, NavidromeAdmin, NdLibrary, NdUser};
use crate::services::accounts::{AccountError, AccountService, CreateUserInput, UpdateUserInput, UserRoles};
use crate::services::common::MusicFolder;
use crate::services::own_library::libraries;
use crate::services::own_library::service::{OwnLibraryService, REQUEST_OPEN_WAIT};
use crate::services::user_data::UserDataService;
use octo_store::Store;

/// The library each open intent touching library `id` settles in (where its new path is), oldest
/// first.
async fn open_intents(store: &Store, id: i64) -> Result<Vec<i64>, AdminError> {
    store
        .read(move |conn| {
            let mut statement = conn.prepare(
                "SELECT COALESCE(to_lib, lib) FROM pending_move
                  WHERE lib = ?1 OR to_lib = ?1 OR EXISTS (
                      SELECT 1 FROM json_each(pending_move.sources) WHERE json_extract(value, '$.lib') = ?1
                  )
                  ORDER BY pk",
            )?;
            let libs = statement
                .query_map(params![id], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            Ok(libs)
        })
        .await
        .map_err(|error| AdminError::Http(format!("Could not read library {id}'s open changes: {error}")))
}

/// Manages Family member accounts and personal libraries directly in Octo's own `accounts.db`
/// and `library.db` with zero Navidrome dependency.
#[derive(Clone)]
pub struct OctoMemberAccounts {
    accounts: Arc<AccountService>,
    own_library: Arc<OwnLibraryService>,
    user_data: Option<Arc<UserDataService>>,
    music_folder: MusicFolder,
    clock: Clock,
}

impl OctoMemberAccounts {
    pub fn new(
        accounts: Arc<AccountService>,
        own_library: Arc<OwnLibraryService>,
        music_folder: MusicFolder,
        clock: Clock,
    ) -> Self {
        Self {
            accounts,
            own_library,
            user_data: None,
            music_folder,
            clock,
        }
    }

    pub fn with_user_data(mut self, user_data: Arc<UserDataService>) -> Self {
        self.user_data = Some(user_data);
        self
    }

    /// The library's store once it is open; a refusal says `failed` and why.
    async fn store(&self, failed: &str) -> Result<Store, AdminError> {
        self.own_library
            .opened_store(REQUEST_OPEN_WAIT)
            .await
            .map_err(|refusal| AdminError::Http(format!("{failed}: {}", refusal.reason())))
    }

    /// Adds the folder `path` as a library and starts its scanner, or answers the library already
    /// on that folder. `admins_only` is kept on the library in the same write that makes it, so
    /// no moment passes in which a member who sees every shared library gets it.
    ///
    /// Ids are given again after a delete, so a new library never takes an id an account still
    /// holds or one in `named` (ids kept elsewhere): nobody gets it by an old grant. When the
    /// accounts cannot be read, nothing is added.
    pub async fn add_library(
        &self,
        name: &str,
        path: &str,
        admins_only: bool,
        named: &[i64],
    ) -> Result<i64, AdminError> {
        let store = self.store("Could not create library").await?;
        self.accounts.open_store().await.map_err(Self::map_account_err)?;
        let accounts = self.accounts.list_users().await.map_err(Self::map_account_err)?;
        let held: BTreeSet<i64> = accounts
            .into_iter()
            .flat_map(|account| account.library_ids)
            .chain(named.iter().copied())
            .collect();
        let lib_name = name.trim().to_string();
        let norm_path = path.trim().trim_end_matches(['/', '\\']).to_string();
        let now_ms = self.clock.now().timestamp_millis();

        let lib_id = store
            .write(move |tx| {
                let mut stmt = tx.prepare("SELECT lib, root FROM library ORDER BY lib ASC")?;
                let existing = stmt
                    .query_map([], |row| {
                        let id: i64 = row.get(0)?;
                        let root: Vec<u8> = row.get(1)?;
                        Ok((id, String::from_utf8_lossy(&root).into_owned()))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(stmt);

                for (id, existing_path) in &existing {
                    let trimmed = existing_path.trim().trim_end_matches(['/', '\\']);
                    #[cfg(any(target_os = "windows", target_os = "macos"))]
                    let same = trimmed.eq_ignore_ascii_case(&norm_path);
                    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
                    let same = trimmed == norm_path;
                    if same {
                        return Ok(Some(*id));
                    }
                }
                if libraries::no_room(existing.len()).is_some() {
                    return Ok(None);
                }

                let mut next_lib: i64 = existing.iter().map(|(id, _)| id + 1).max().unwrap_or(1);
                while held.contains(&next_lib) {
                    next_lib += 1;
                }
                tx.execute(
                    "INSERT INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc, admins_only)
                     VALUES (?1, ?2, x'', ?3, ?4, ?5, ?6)",
                    params![next_lib, next_lib, lib_name, norm_path.as_bytes(), now_ms, admins_only],
                )?;
                Ok(Some(next_lib))
            })
            .await
            .map_err(|e| AdminError::Http(format!("Could not create library: {e}")))?;
        let Some(lib_id) = lib_id else {
            return Err(libraries::limit_refusal());
        };

        let own = Arc::clone(&self.own_library);
        own.sync_secondary_libraries().await;
        Ok(lib_id)
    }

    /// Settles, before library `id` is deleted, every open move or replacement that touches it
    /// (its old or new path is there, or one of the songs it replaces is): the door of the
    /// library the new path is in settles it from the disk, forward when the file is there and
    /// back when it is not. An intent whose library is not running is left for the delete, which
    /// drops it. A move or replacement Octo is making right now refuses the delete.
    async fn settle_open_intents(&self, store: &Store, id: i64) -> Result<(), AdminError> {
        let doors: BTreeSet<i64> = open_intents(store, id).await?.into_iter().collect();
        for lib in doors {
            let Some(door) = self.own_library.ingest_of(lib) else {
                continue;
            };
            door.finish_pending().await.map_err(|error| AdminError::Status {
                status: 409,
                body: format!(
                    "Octo could not finish its own changes in library {lib} before the delete: {error}"
                ),
            })?;
        }
        let busy = open_intents(store, id)
            .await?
            .into_iter()
            .any(|lib| self.own_library.ingest_of(lib).is_some());
        if busy {
            return Err(AdminError::Status {
                status: 409,
                body: "A file is being placed in this library right now. Try again in a moment.".to_string(),
            });
        }
        Ok(())
    }

    fn map_account_err(err: AccountError) -> AdminError {
        match err {
            AccountError::NotFound | AccountError::ApiKeyNotFound => AdminError::Status {
                status: 404,
                body: err.to_string(),
            },
            AccountError::AlreadyBootstrapped
            | AccountError::UsernameTaken(_)
            | AccountError::LastAdmin(_) => AdminError::Status {
                status: 409,
                body: err.to_string(),
            },
            AccountError::InvalidUsername(_)
            | AccountError::InvalidPassword(_)
            | AccountError::InvalidInput(_) => AdminError::Status {
                status: 400,
                body: err.to_string(),
            },
            other => AdminError::Http(other.to_string()),
        }
    }
}

#[async_trait]
impl MemberAccounts for OctoMemberAccounts {
    async fn users(&self) -> Result<Vec<NdUser>, AdminError> {
        self.accounts.open_store().await.map_err(Self::map_account_err)?;
        let list = self.accounts.list_users().await.map_err(Self::map_account_err)?;
        Ok(list
            .into_iter()
            .map(|u| {
                let mut fields = Map::new();
                fields.insert("id".to_string(), Value::String(u.id));
                fields.insert("userName".to_string(), Value::String(u.username));
                fields.insert("name".to_string(), Value::String(u.display_name));
                fields.insert("isAdmin".to_string(), Value::Bool(u.is_admin));
                NdUser { fields }
            })
            .collect())
    }

    async fn create_user(&self, user_name: &str, name: &str, password: &str) -> Result<String, AdminError> {
        self.accounts.open_store().await.map_err(Self::map_account_err)?;
        let summary = self
            .accounts
            .create_user(CreateUserInput {
                username: user_name.to_string(),
                display_name: name.to_string(),
                email: String::new(),
                is_admin: false,
                password: password.to_string(),
                roles: UserRoles::default(),
                library_ids: Vec::new(),
            })
            .await
            .map_err(Self::map_account_err)?;
        Ok(summary.id)
    }

    async fn delete_user(&self, id: &str) -> Result<(), AdminError> {
        self.accounts.open_store().await.map_err(Self::map_account_err)?;
        let deleted_username = self
            .accounts
            .delete_user_by_id(id)
            .await
            .map_err(Self::map_account_err)?;
        if let Some(ref ud) = self.user_data {
            let _ = ud.purge_user(&deleted_username).await;
        }
        Ok(())
    }

    async fn set_password(&self, id: &str, password: &str) -> Result<(), AdminError> {
        self.accounts.open_store().await.map_err(Self::map_account_err)?;
        self.accounts
            .reset_password_by_id(id, password)
            .await
            .map(|_| ())
            .map_err(Self::map_account_err)
    }

    async fn libraries(&self) -> Result<Vec<NdLibrary>, AdminError> {
        let store = self.store("Could not read libraries").await?;
        let mut libs = store
            .read(|conn| {
                let mut stmt =
                    conn.prepare("SELECT lib, name, root, admins_only FROM library ORDER BY lib ASC")?;
                let rows = stmt
                    .query_map([], |row| {
                        let id: i64 = row.get(0)?;
                        let name: String = row.get(1)?;
                        let root: Vec<u8> = row.get(2)?;
                        Ok(NdLibrary {
                            id,
                            name,
                            path: String::from_utf8_lossy(&root).into_owned(),
                            admins_only: row.get(3)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
            .map_err(|e| AdminError::Http(format!("Could not read libraries: {e}")))?;

        // Ensure the primary shared library row exists when the music folder is known.
        let root_str = self.music_folder.current_string();
        if libs.is_empty() && !root_str.trim().is_empty() {
            let now_ms = self.clock.now().timestamp_millis();
            let root_bytes = root_str.as_bytes().to_vec();
            let inserted = store
                .write(move |tx| {
                    tx.execute(
                        "INSERT OR IGNORE INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                         VALUES (1, 1, x'', 'Music Library', ?1, ?2)",
                        params![root_bytes, now_ms],
                    )?;
                    Ok(())
                })
                .await;
            if inserted.is_ok() {
                libs.push(NdLibrary {
                    id: 1,
                    name: "Music Library".to_string(),
                    path: root_str,
                    admins_only: false,
                });
            }
        }
        Ok(libs)
    }

    async fn create_library(&self, name: &str, path: &str) -> Result<i64, AdminError> {
        self.add_library(name, path, false, &[]).await
    }

    async fn delete_library(&self, id: i64) -> Result<(), AdminError> {
        if id <= 1 {
            return Err(AdminError::Status {
                status: 400,
                body: "The primary shared library cannot be deleted.".to_string(),
            });
        }
        let store = self.store(&format!("Could not delete library {id}")).await?;
        self.settle_open_intents(&store, id).await?;
        store
            .write(move |tx| {
                // Break self-referential folder links and clear all child tables referencing
                // `library(lib)` before deleting the library row (`PRAGMA foreign_keys = ON`).
                tx.execute("UPDATE folder SET parent_fk = NULL WHERE lib = ?1", params![id])?;
                // What `settle_open_intents` left names only libraries that are not running:
                // dropped, as a proven whole pass drops an intent nothing holds.
                tx.execute(
                    "DELETE FROM pending_move WHERE lib = ?1 OR to_lib = ?1 OR EXISTS (
                         SELECT 1 FROM json_each(pending_move.sources) WHERE json_extract(value, '$.lib') = ?1
                     )",
                    params![id],
                )?;
                tx.execute("DELETE FROM pairing WHERE lib = ?1", params![id])?;
                tx.execute("DELETE FROM octo_written WHERE lib = ?1", params![id])?;
                tx.execute("DELETE FROM pass_open WHERE lib = ?1", params![id])?;
                tx.execute("DELETE FROM song WHERE lib = ?1", params![id])?;
                tx.execute("DELETE FROM album WHERE lib = ?1", params![id])?;
                tx.execute("DELETE FROM folder WHERE lib = ?1", params![id])?;
                tx.execute("DELETE FROM library WHERE lib = ?1", params![id])?;
                Ok(())
            })
            .await
            .map_err(|e| AdminError::Http(format!("Could not delete library {id}: {e}")))?;

        // Prune dangling library grants from `accounts.db` and stop any secondary scanner.
        let _ = self.accounts.remove_library_grant_from_all_users(id).await;
        let own = Arc::clone(&self.own_library);
        own.sync_secondary_libraries().await;
        Ok(())
    }

    async fn set_user_libraries(&self, user_id: &str, library_ids: &[i64]) -> Result<(), AdminError> {
        self.accounts.open_store().await.map_err(Self::map_account_err)?;
        self.accounts
            .update_user_by_id(
                user_id,
                UpdateUserInput {
                    library_ids: Some(library_ids.to_vec()),
                    ..Default::default()
                },
            )
            .await
            .map(|_| ())
            .map_err(Self::map_account_err)
    }
}

/// Dispatches [`MemberAccounts`] dynamically to [`OctoMemberAccounts`] in Octo mode and to
/// [`NavidromeAdmin`] in Navidrome mode.
#[derive(Clone)]
pub struct ModeMemberAccounts {
    settings: Arc<SettingsStore>,
    navidrome: Arc<NavidromeAdmin>,
    octo: Arc<OctoMemberAccounts>,
}

impl ModeMemberAccounts {
    pub fn new(
        settings: Arc<SettingsStore>,
        navidrome: Arc<NavidromeAdmin>,
        octo: Arc<OctoMemberAccounts>,
    ) -> Self {
        Self {
            settings,
            navidrome,
            octo,
        }
    }

    fn is_octo(&self) -> bool {
        self.settings.startup_mode().mode() == ServerMode::Octo
    }
}

#[async_trait]
impl MemberAccounts for ModeMemberAccounts {
    async fn users(&self) -> Result<Vec<NdUser>, AdminError> {
        if self.is_octo() {
            self.octo.users().await
        } else {
            self.navidrome.users().await
        }
    }

    async fn create_user(&self, user_name: &str, name: &str, password: &str) -> Result<String, AdminError> {
        if self.is_octo() {
            self.octo.create_user(user_name, name, password).await
        } else {
            self.navidrome.create_user(user_name, name, password).await
        }
    }

    async fn delete_user(&self, id: &str) -> Result<(), AdminError> {
        if self.is_octo() {
            self.octo.delete_user(id).await
        } else {
            self.navidrome.delete_user(id).await
        }
    }

    async fn set_password(&self, id: &str, password: &str) -> Result<(), AdminError> {
        if self.is_octo() {
            self.octo.set_password(id, password).await
        } else {
            self.navidrome.set_password(id, password).await
        }
    }

    async fn libraries(&self) -> Result<Vec<NdLibrary>, AdminError> {
        if self.is_octo() {
            self.octo.libraries().await
        } else {
            self.navidrome.libraries().await
        }
    }

    async fn create_library(&self, name: &str, path: &str) -> Result<i64, AdminError> {
        if self.is_octo() {
            self.octo.create_library(name, path).await
        } else {
            self.navidrome.create_library(name, path).await
        }
    }

    async fn delete_library(&self, id: i64) -> Result<(), AdminError> {
        if self.is_octo() {
            self.octo.delete_library(id).await
        } else {
            self.navidrome.delete_library(id).await
        }
    }

    async fn set_user_libraries(&self, user_id: &str, library_ids: &[i64]) -> Result<(), AdminError> {
        if self.is_octo() {
            self.octo.set_user_libraries(user_id, library_ids).await
        } else {
            self.navidrome.set_user_libraries(user_id, library_ids).await
        }
    }
}

#[cfg(test)]
#[path = "octo_accounts_delete_tests.rs"]
mod delete_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use indexmap::IndexMap;
    use octo_core::family::abilities::Preset;
    use octo_core::settings::{AppSettings, FamilySettings};
    use tower::ServiceExt;

    use crate::app::{AppState, TestServices};
    use crate::http::pipeline;
    use crate::http::static_files::StaticAssets;
    use crate::services::family::family_store::Member;
    use crate::services::family::player_caps::PlayerCaps;
    use crate::services::library_server::query::{LibraryQuery, LibraryScope};
    use crate::services::own_library::service::opening_kit::{Ending, LOCK_FAILED, OpeningKit};
    use tokio_util::sync::CancellationToken;

    fn insert_test_song(
        tx: &mut octo_store::WriteCtx<'_>,
        lib: i64,
        song_id: &str,
        album_id: &str,
        title: &str,
        rel_path: &str,
        explicit_status: &str,
    ) -> Result<(), octo_store::StoreError> {
        let now = 1_733_500_000_000i64;
        tx.execute(
            "INSERT OR IGNORE INTO album (id, lib, rule, name, album_artist, created_utc, updated_utc)
             VALUES (?1, ?2, 'dir', 'Test Album', 'Test Artist', ?3, ?3)",
            params![album_id, lib, now],
        )?;
        let ak: i64 = tx.query_row("SELECT ak FROM album WHERE id = ?1", params![album_id], |r| {
            r.get(0)
        })?;
        tx.execute(
            "INSERT INTO song (
                id, id_source, lib, album_fk, rel_path, last_rel_path, size,
                birth_utc, created_utc, created_source, updated_utc,
                title, album, artist, artist_id, album_artist, album_artist_id,
                suffix, duration, bit_rate, genre, explicit_status, album_id
             ) VALUES (
                ?1, 'minted', ?2, ?3, ?4, ?4, 1024,
                ?5, ?5, 'first-sight', ?5,
                ?6, 'Test Album', 'Test Artist', 'ar-1', 'Test Artist', 'ar-1',
                'flac', 210.0, 900, 'Electronic', ?7, ?8
             )",
            params![
                song_id,
                lib,
                ak,
                rel_path.as_bytes(),
                now,
                title,
                explicit_status,
                album_id,
            ],
        )?;
        Ok(())
    }

    fn member_folder(kit: &OpeningKit) -> String {
        let folder = kit.dir.path().join("alice");
        std::fs::create_dir_all(&folder).expect("a member folder");
        folder.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn a_member_library_made_while_octos_library_opens_waits_for_it() {
        let kit = OpeningKit::start().await;
        let folder = member_folder(&kit);
        let accounts = kit.state.family.hooks(&kit.state).accounts;
        let libraries = kit
            .while_waiting(accounts.libraries(), async || kit.end(Ending::Open))
            .await
            .expect("the libraries");
        assert_eq!(libraries.len(), 1);
        let made = accounts
            .create_library("Alice's library", &folder)
            .await
            .expect("a member library");
        let listed = accounts.libraries().await.expect("the libraries again");
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().any(|library| library.id == made));
    }

    #[tokio::test]
    async fn a_member_library_made_while_octos_library_cannot_open_is_refused_in_its_words() {
        for (ending, why) in [
            (Ending::Held, "library database is in use by "),
            (Ending::Failed, LOCK_FAILED),
        ] {
            let kit = OpeningKit::start().await;
            let folder = member_folder(&kit);
            let accounts = kit.state.family.hooks(&kit.state).accounts;
            let refused = kit
                .while_waiting(accounts.create_library("Alice's library", &folder), async || {
                    kit.end(ending);
                })
                .await
                .expect_err("no library takes it");
            assert!(refused.to_string().contains(why), "{refused}");
            let again = accounts.libraries().await.expect_err("it still cannot open");
            assert!(again.to_string().contains(why), "{again}");
        }
    }

    #[tokio::test]
    async fn octo_mode_family_accounts_libraries_caps_index_and_auth_work_without_navidrome() {
        let dir = tempfile::tempdir().expect("tempdir");
        let music_dir = dir.path().join("music");
        let members_dir = dir.path().join("members");
        std::fs::create_dir_all(&music_dir).expect("mkdir music");
        std::fs::create_dir_all(members_dir.join("alice")).expect("mkdir alice");
        std::fs::create_dir_all(members_dir.join("bob")).expect("mkdir bob");

        let mut settings = AppSettings::default();
        settings.server.mode = ServerMode::Octo;
        settings.subsonic.url = None;
        settings.family = FamilySettings {
            enabled: true,
            ..Default::default()
        };

        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                raw_settings: vec![(
                    "Library:DownloadPath".to_string(),
                    music_dir.to_string_lossy().into_owned(),
                )],
                ..Default::default()
            },
        );
        state.music_folder.set_for_tests(&music_dir);

        // Start own_library so library.db opens with primary lib = 1.
        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        crate::services::common::test_fakes::until(|| state.own_library.live_store().is_some()).await;
        state.accounts.open_store().await.expect("open accounts");
        let owner = state
            .accounts
            .bootstrap_owner("owner", "owner-secret-123", Some("Owner"), None)
            .await
            .expect("bootstrap owner");
        assert!(owner.is_admin);

        // 1. POST /api/family/auth authenticates Octo admin as Role::Owner with zero Navidrome URL.
        let app = pipeline::build((*state).clone(), &StaticAssets::default(), 0);
        let auth_req = Request::builder()
            .method(Method::POST)
            .uri("/api/family/auth")
            .header("content-type", "application/json")
            .header("x-octo-family", "1")
            .body(Body::from(
                r#"{"username":"owner","password":"owner-secret-123"}"#,
            ))
            .expect("auth req");
        let auth_res = app.clone().oneshot(auth_req).await.expect("auth resp");
        assert_eq!(auth_res.status(), StatusCode::OK);
        let auth_bytes = auth_res.into_body().collect().await.expect("body").to_bytes();
        let auth_json: Value = serde_json::from_slice(&auth_bytes).expect("json");
        assert_eq!(auth_json["username"], "owner");
        assert_eq!(auth_json["role"], "Owner");

        // Wrong password returns 401 cleanly without touching Navidrome.
        let bad_req = Request::builder()
            .method(Method::POST)
            .uri("/api/family/auth")
            .header("content-type", "application/json")
            .header("x-octo-family", "1")
            .body(Body::from(r#"{"username":"owner","password":"wrong-password"}"#))
            .expect("bad req");
        let bad_res = app.clone().oneshot(bad_req).await.expect("bad resp");
        assert_eq!(bad_res.status(), StatusCode::UNAUTHORIZED);

        // 2. ModeMemberAccounts manages users & member libraries directly in accounts.db + library.db.
        let hooks = state.family.hooks(&state);
        let users_before = hooks.accounts.users().await.expect("list users");
        assert_eq!(users_before.len(), 1);
        assert!(users_before[0].is_admin());

        let alice_id = hooks
            .accounts
            .create_user("alice", "Alice", "alice-hidden-pass-123")
            .await
            .expect("create alice");
        let libs_initial = hooks.accounts.libraries().await.expect("list libs");
        assert_eq!(libs_initial.len(), 1);
        assert_eq!(libs_initial[0].id, 1);

        let alice_lib = hooks
            .accounts
            .create_library("Alice's library", &members_dir.join("alice").to_string_lossy())
            .await
            .expect("create alice lib");
        assert_eq!(alice_lib, 2);
        // Idempotent when called again for the same folder path
        let alice_lib_again = hooks
            .accounts
            .create_library("Alice's library", &members_dir.join("alice").to_string_lossy())
            .await
            .expect("idempotent alice lib");
        assert_eq!(alice_lib_again, 2);

        let bob_lib = hooks
            .accounts
            .create_library("Bob's library", &members_dir.join("bob").to_string_lossy())
            .await
            .expect("create bob lib");
        assert_eq!(bob_lib, 3);

        hooks
            .accounts
            .set_user_libraries(&alice_id, &[1, alice_lib])
            .await
            .expect("grant alice libs");

        // Seed one song in each library: shared (1), alice (2), bob (3).
        let store = state.own_library.live_store().expect("live store");
        store
            .write(move |tx| {
                insert_test_song(tx, 1, "s-shared", "al-shared", "Shared Track", "shared.flac", "")?;
                insert_test_song(
                    tx,
                    2,
                    "s-alice",
                    "al-alice",
                    "Alice Track",
                    "alice.flac",
                    "explicit",
                )?;
                insert_test_song(tx, 3, "s-bob", "al-bob", "Bob Secret", "bob.flac", "")?;
                Ok(())
            })
            .await
            .expect("seed songs");

        // 3. LibraryIndex refreshes directly from library.db with zero Navidrome URL!
        let indexed_count = state.library_index.refresh().await.expect("refresh index");
        assert_eq!(indexed_count, 3);
        assert_eq!(state.library_index.library_of("s-shared"), Some(1));
        assert_eq!(state.library_index.library_of("s-alice"), Some(2));
        assert_eq!(state.library_index.library_of("s-bob"), Some(3));
        assert_eq!(
            state
                .library_index
                .song("s-alice")
                .expect("alice song")
                .explicit_status,
            "explicit"
        );

        // 4. PlayerCaps enforces stream cap directly in accounts.db without Navidrome!
        let mut edits = Map::new();
        edits.insert("streamCap".to_string(), Value::from(128));
        let mut member = Member {
            username: "alice".to_string(),
            display_name: "Alice".to_string(),
            preset: Preset::Kid,
            edits,
            navidrome_user_id: alice_id.clone(),
            navidrome_password: String::new(),
            personal_library_id: Some(alice_lib),
            shared_libraries: crate::services::family::family_store::SharedLibraries::All,
            account_password: String::new(),
            created: chrono::Utc::now(),
            suspended: false,
            ntfy_topic: String::new(),
        };
        let caps = PlayerCaps::new(
            state.settings.clone(),
            state.family_store.clone(),
            state.navidrome_admin.clone(),
            state.family_devices.clone(),
        )
        .with_accounts(state.accounts.clone());
        assert_eq!(caps.sync_member(&member).await, 1);
        let alice_summary = state
            .accounts
            .get_user_by_id(&alice_id)
            .await
            .expect("get alice")
            .expect("exists");
        assert_eq!(alice_summary.roles.max_bit_rate, 128);
        // Raising a Family-applied cap lifts the Octo account bitrate cleanly instead of
        // permanently trapping the member at the lower cap.
        member.edits.insert("streamCap".to_string(), Value::from(320));
        assert_eq!(caps.sync_member(&member).await, 1);
        assert_eq!(
            state
                .accounts
                .get_user_by_id(&alice_id)
                .await
                .unwrap()
                .unwrap()
                .roles
                .max_bit_rate,
            320
        );
        // Removing the Family cap restores unlimited (0) when Family set it.
        member.edits.insert("streamCap".to_string(), Value::from(0));
        assert_eq!(caps.sync_member(&member).await, 1);
        assert_eq!(
            state
                .accounts
                .get_user_by_id(&alice_id)
                .await
                .unwrap()
                .unwrap()
                .roles
                .max_bit_rate,
            0
        );
        // Never raises a stricter manual admin cap set directly on the account.
        let mut manual_roles = alice_summary.roles.clone();
        manual_roles.max_bit_rate = 96;
        state
            .accounts
            .update_user_by_id(
                &alice_id,
                crate::services::accounts::UpdateUserInput {
                    roles: Some(manual_roles),
                    ..Default::default()
                },
            )
            .await
            .expect("manual admin cap");
        member.edits.insert("streamCap".to_string(), Value::from(320));
        assert_eq!(caps.sync_member(&member).await, 0);
        assert_eq!(
            state
                .accounts
                .get_user_by_id(&alice_id)
                .await
                .unwrap()
                .unwrap()
                .roles
                .max_bit_rate,
            96
        );

        // 5. Alice's LibraryScope sees ONLY libraries 1 & 2, never Bob's library 3!
        let params: IndexMap<String, String> = [
            ("u", "alice"),
            ("p", "alice-hidden-pass-123"),
            ("v", "1.16.1"),
            ("c", "test"),
            ("f", "json"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let auth = state
            .accounts
            .authenticate_params(&params, None, std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
            .await;
        let crate::services::accounts::AccountAuthOutcome::Accepted(alice_principal) = auth else {
            panic!("expected alice to authenticate");
        };
        let scope =
            LibraryScope::for_principal(&crate::services::accounts::Principal::User(alice_principal), None);
        let q = LibraryQuery::new(store);
        let folders = q.list_music_folders(scope.clone()).await.expect("folders");
        let folder_ids: Vec<i64> = folders.iter().map(|f| f.id).collect();
        assert_eq!(folder_ids, vec![1, 2]);
        assert!(
            q.get_song("s-shared".to_string(), scope.clone())
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            q.get_song("s-alice".to_string(), scope.clone())
                .await
                .unwrap()
                .is_some()
        );
        assert!(q.get_song("s-bob".to_string(), scope).await.unwrap().is_none());

        // 6. Removing member library & account cleans up library.db and accounts.db cleanly.
        assert!(hooks.accounts.delete_library(1).await.is_err());
        hooks
            .accounts
            .delete_library(alice_lib)
            .await
            .expect("delete alice lib");
        hooks.accounts.delete_user(&alice_id).await.expect("delete alice");
        assert!(state.accounts.get_user_by_id(&alice_id).await.unwrap().is_none());
        let libs_after = hooks.accounts.libraries().await.expect("libs after");
        assert!(!libs_after.iter().any(|l| l.id == alice_lib));

        stop.cancel();
        let _ = runner.await;
    }
}
