//! Passwords in a move from Navidrome, proven on ciphertexts a real Navidrome 0.65.0 wrote.

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use octo_core::settings::{AppSettings, ServerMode};
use octo_gate_ticket::Guarded;
use rusqlite::{Connection, params};

use super::{PasswordChoices, PasswordStatus, UserPasswordOutcome};
use crate::app::{AppState, TestServices};
use crate::services::accounts::{
    AccountAuthOutcome, CreateUserInput, MOVE_STAND_IN_PREFIX, NAVIDROME_AUTOGEN_PREFIX, UserRoles,
};
use crate::services::migration::aes_gcm::tests::{
    GOLDEN_CUSTOM, GOLDEN_CUSTOM_KEY, GOLDEN_CUSTOM_KEY_SUM, GOLDEN_DEFAULT_KEY,
};
use crate::services::migration::aes_gcm::{DEFAULT_NAVIDROME_KEY, encode_navidrome_password};
use crate::services::migration::{
    MigrationError, MigrationOptions, inspect_navidrome_db, inspect_navidrome_move, run_navidrome_migration,
    run_navidrome_migration_with,
};

const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// A Navidrome database holding `users` as `(username, stored user.password)`, laid out like
/// Navidrome 0.65.0's own (`user_library` grants, `property` for a custom key's sum).
fn navidrome_db(dir: &Path, users: &[(&str, &str, &str)], key_sum: Option<&str>) -> PathBuf {
    let path = dir.join("navidrome.db");
    let conn = Connection::open(&path).expect("create navidrome.db");
    conn.execute_batch(
        "
        CREATE TABLE goose_db_version (id INTEGER PRIMARY KEY, version_id INTEGER NOT NULL, is_applied INTEGER NOT NULL);
        CREATE TABLE library (id INTEGER PRIMARY KEY, name TEXT, path TEXT);
        CREATE TABLE user (id TEXT PRIMARY KEY, user_name TEXT, name TEXT, email TEXT, password TEXT, is_admin INTEGER);
        CREATE TABLE user_library (user_id TEXT, library_id INTEGER);
        CREATE TABLE property (id TEXT PRIMARY KEY, value TEXT);
        INSERT INTO goose_db_version (version_id, is_applied) VALUES (20261127164354, 1);
        INSERT INTO library (id, name, path) VALUES (1, 'Music Library', '/music');
        INSERT INTO library (id, name, path) VALUES (2, 'Kids', '/kids');
        ",
    )
    .expect("schema");
    for (i, &(username, _, stored)) in users.iter().enumerate() {
        let id = format!("nd-u-{i}");
        conn.execute(
            "INSERT INTO user (id, user_name, name, email, password, is_admin) VALUES (?1, ?2, ?2, '', ?3, ?4)",
            params![id, username, stored, i == 0],
        )
        .expect("user");
        conn.execute(
            "INSERT INTO user_library (user_id, library_id) VALUES (?1, ?2)",
            params![id, if i == 0 { 1 } else { 2 }],
        )
        .expect("grant");
    }
    if let Some(sum) = key_sum {
        conn.execute(
            "INSERT INTO property (id, value) VALUES ('PasswordsEncryptedKey', ?1)",
            params![sum],
        )
        .expect("key sum");
    }
    path
}

fn navidrome_mode_state(config_dir: &Path) -> Guarded<AppState> {
    let mut settings = AppSettings::default();
    settings.server.mode = ServerMode::Navidrome;
    AppState::for_tests_with(
        settings,
        TestServices {
            config_dir: Some(config_dir.to_path_buf()),
            ..Default::default()
        },
    )
}

fn options(db: &Path, key: Option<&str>) -> MigrationOptions {
    MigrationOptions {
        db_path: db.to_string_lossy().into_owned(),
        password_key: key.map(str::to_string),
        switch_to_octo_mode: true,
        ..Default::default()
    }
}

fn outcome<'a>(outcomes: &'a [UserPasswordOutcome], username: &str) -> &'a UserPasswordOutcome {
    outcomes
        .iter()
        .find(|o| o.username == username)
        .unwrap_or_else(|| panic!("no password outcome for {username}"))
}

async fn signs_in(state: &AppState, username: &str, password: &str) -> bool {
    matches!(
        state.accounts.verify_password(username, password, LOCAL).await,
        AccountAuthOutcome::Accepted(_)
    )
}

async fn make_octo_account(state: &AppState, username: &str, password: &str) {
    state.accounts.open_store().await.expect("open accounts");
    state
        .accounts
        .create_user(CreateUserInput {
            username: username.to_string(),
            password: password.to_string(),
            display_name: String::new(),
            email: String::new(),
            is_admin: false,
            roles: UserRoles::default(),
            library_ids: vec![1],
        })
        .await
        .expect("create Octo account");
}

/// Golden default key, end to end: every password a real default-key Navidrome stored is carried,
/// the 6-character one included, and each person signs in to Octo with the password they chose.
#[tokio::test]
async fn real_default_key_navidrome_passwords_carry_and_sign_in_after_the_switch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = navidrome_db(dir.path(), &GOLDEN_DEFAULT_KEY, None);
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let state = navidrome_mode_state(&config);

    let preview = inspect_navidrome_move(state.accounts.clone(), options(&db, None), None)
        .await
        .expect("preview");
    assert!(!preview.custom_password_key_required);
    assert!(preview.password_key_verified);
    assert!(preview.users_needing_password_reset.is_empty());
    assert_eq!(preview.counts.user_library_grants, 3);
    for (username, _, _) in GOLDEN_DEFAULT_KEY {
        let o = outcome(&preview.password_outcomes, username);
        assert_eq!(o.status, PasswordStatus::Carried, "{username}");
        assert_eq!(o.reason, None, "{username}");
        assert!(!o.octo_account_exists, "{username}");
    }
    assert!(outcome(&preview.password_outcomes, "shorty").under_octo_minimum);
    assert!(!outcome(&preview.password_outcomes, "golden").under_octo_minimum);

    let report = run_navidrome_migration(&state, &options(&db, None))
        .await
        .expect("move");
    assert!(report.switched_to_octo_mode);
    assert_eq!(report.users_created, 3);
    assert!(report.users_needing_password_reset.is_empty());
    for (username, password, _) in GOLDEN_DEFAULT_KEY {
        assert!(
            signs_in(&state, username, password).await,
            "{username} signs in with their Navidrome password"
        );
    }
    assert!(!signs_in(&state, "shorty", "abc1234").await);

    let kid = state
        .accounts
        .get_user_by_username("shorty")
        .await
        .unwrap()
        .expect("shorty");
    assert_eq!(
        kid.library_ids,
        vec![2],
        "Navidrome's user_library grants carry over"
    );
}

/// Existing account + default key: an account an earlier, broken move made with a stand-in
/// password (Brandon's canary), and one that got the raw ciphertext as its password, both take
/// the Navidrome password; an account with a password set in Octo takes it too, and the preview
/// says so first. A second run changes nothing.
#[tokio::test]
async fn existing_accounts_take_the_navidrome_password_with_the_default_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = navidrome_db(dir.path(), &GOLDEN_DEFAULT_KEY, None);
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let state = navidrome_mode_state(&config);

    make_octo_account(
        &state,
        "golden",
        &format!("{MOVE_STAND_IN_PREFIX}0123456789abcdef"),
    )
    .await;
    make_octo_account(&state, "shorty", GOLDEN_DEFAULT_KEY[1].2).await;
    make_octo_account(&state, "unicode", "chosen-in-octo-1").await;

    let preview = inspect_navidrome_move(state.accounts.clone(), options(&db, None), None)
        .await
        .expect("preview");
    for username in ["golden", "shorty"] {
        let o = outcome(&preview.password_outcomes, username);
        assert_eq!(o.status, PasswordStatus::Carried, "{username}");
        assert!(o.octo_account_exists, "{username}");
        assert!(!o.replaces_octo_password, "{username}: nobody knew the old one");
    }
    let unicode = outcome(&preview.password_outcomes, "unicode");
    assert_eq!(unicode.status, PasswordStatus::Carried);
    assert!(unicode.replaces_octo_password);

    let report = run_navidrome_migration(&state, &options(&db, None))
        .await
        .expect("move");
    assert!(report.switched_to_octo_mode);
    assert_eq!(report.users_created, 0);
    assert_eq!(report.users_updated, 3);
    for (username, password, _) in GOLDEN_DEFAULT_KEY {
        assert!(signs_in(&state, username, password).await, "{username}");
    }
    assert!(!signs_in(&state, "unicode", "chosen-in-octo-1").await);

    let again = run_navidrome_migration(&state, &options(&db, None))
        .await
        .expect("second move");
    assert_eq!(again.users_created, 0);
    assert!(
        again
            .password_outcomes
            .iter()
            .all(|o| o.status == PasswordStatus::Carried)
    );
    assert!(again.password_outcomes.iter().all(|o| !o.replaces_octo_password));
    for (username, password, _) in GOLDEN_DEFAULT_KEY {
        assert!(
            signs_in(&state, username, password).await,
            "{username} after the second run"
        );
    }
}

/// Keeping an Octo password is a choice the run honors by name.
#[tokio::test]
async fn keep_octo_passwords_leaves_a_chosen_octo_password_in_place() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = navidrome_db(dir.path(), &GOLDEN_DEFAULT_KEY, None);
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let state = navidrome_mode_state(&config);
    make_octo_account(&state, "unicode", "chosen-in-octo-1").await;

    let choices = PasswordChoices {
        keep_octo_passwords: vec!["UNICODE".to_string()],
        ..Default::default()
    };
    let report = run_navidrome_migration_with(&state, &options(&db, None), &choices)
        .await
        .expect("move");
    assert_eq!(
        outcome(&report.password_outcomes, "unicode").status,
        PasswordStatus::KeepsOctoPassword
    );
    assert!(signs_in(&state, "unicode", "chosen-in-octo-1").await);
    assert!(signs_in(&state, "golden", "golden-pass-1234").await);
}

/// Undecryptable: a real custom-key Navidrome with no key entered. The preview names everyone
/// and says why; a switching run refuses before writing anything and Octo stays in Navidrome
/// mode; the same run with a password set for each person switches and they sign in with it.
#[tokio::test]
async fn passwords_that_cannot_be_unlocked_block_the_switch_until_one_is_set() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = navidrome_db(dir.path(), &GOLDEN_CUSTOM, Some(GOLDEN_CUSTOM_KEY_SUM));
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let state = navidrome_mode_state(&config);

    let preview = inspect_navidrome_move(state.accounts.clone(), options(&db, None), None)
        .await
        .expect("preview");
    assert!(preview.custom_password_key_required);
    assert!(!preview.password_key_verified);
    assert_eq!(
        preview.users_needing_password_reset,
        vec!["golden", "shorty", "unicode"]
    );
    for (username, _, _) in GOLDEN_CUSTOM {
        let o = outcome(&preview.password_outcomes, username);
        assert_eq!(o.status, PasswordStatus::NotCarried, "{username}");
        assert!(
            o.reason
                .as_deref()
                .is_some_and(|r| r.contains("PasswordEncryptionKey")),
            "{username}: {:?}",
            o.reason
        );
    }

    let refused = run_navidrome_migration(&state, &options(&db, None))
        .await
        .expect_err("a switch that would lock people out is refused");
    match refused {
        MigrationError::InvalidInput(msg) => {
            assert!(msg.contains("golden, shorty, unicode"), "{msg}");
            assert!(msg.contains("Nothing was changed"), "{msg}");
        }
        other => panic!("expected InvalidInput, got {other:?}"),
    }
    assert_eq!(state.settings.current().server.mode, ServerMode::Navidrome);
    assert!(state.accounts.list_users().await.unwrap().is_empty());

    let wrong_key = inspect_navidrome_move(state.accounts.clone(), options(&db, Some("not-the-key")), None)
        .await
        .expect("preview with a wrong key");
    assert!(
        outcome(&wrong_key.password_outcomes, "golden")
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("key entered isn't"))
    );

    let mut too_short = PasswordChoices::default();
    for (username, _, _) in GOLDEN_CUSTOM {
        too_short
            .passwords
            .insert(username.to_string(), "short".to_string());
    }
    let short_refused = run_navidrome_migration_with(&state, &options(&db, None), &too_short)
        .await
        .expect_err("a new password set here follows Octo's 8-character rule");
    assert!(matches!(short_refused, MigrationError::InvalidInput(ref m) if m.contains("at least 8")));
    assert!(state.accounts.list_users().await.unwrap().is_empty());

    let mut set_here = PasswordChoices::default();
    set_here
        .passwords
        .insert("golden".to_string(), "picked-for-golden".to_string());
    set_here
        .passwords
        .insert("Shorty".to_string(), "picked-for-shorty".to_string());
    let one_missing = run_navidrome_migration_with(&state, &options(&db, None), &set_here)
        .await
        .expect_err("unicode still has no password");
    assert!(
        matches!(one_missing, MigrationError::InvalidInput(ref m) if m.contains("unicode") && !m.contains("golden"))
    );

    set_here
        .passwords
        .insert("unicode".to_string(), "picked-for-unicode".to_string());
    let report = run_navidrome_migration_with(&state, &options(&db, None), &set_here)
        .await
        .expect("move with passwords set");
    assert!(report.switched_to_octo_mode);
    assert!(report.users_needing_password_reset.is_empty());
    assert!(
        report
            .password_outcomes
            .iter()
            .all(|o| o.status == PasswordStatus::SetHere)
    );
    for username in ["golden", "shorty", "unicode"] {
        assert!(
            signs_in(&state, username, &format!("picked-for-{username}")).await,
            "{username}"
        );
    }
}

/// With Navidrome's custom key entered, the same real custom-key passwords carry; the key is
/// verified against Navidrome's own recorded key sum.
#[tokio::test]
async fn the_right_custom_key_carries_every_password_and_is_verified() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = navidrome_db(dir.path(), &GOLDEN_CUSTOM, Some(GOLDEN_CUSTOM_KEY_SUM));
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let state = navidrome_mode_state(&config);

    let preview = inspect_navidrome_move(
        state.accounts.clone(),
        options(&db, Some(GOLDEN_CUSTOM_KEY)),
        None,
    )
    .await
    .expect("preview");
    assert!(!preview.custom_password_key_required);
    assert!(preview.password_key_verified);
    assert!(preview.users_needing_password_reset.is_empty());

    let report = run_navidrome_migration(&state, &options(&db, Some(GOLDEN_CUSTOM_KEY)))
        .await
        .expect("move");
    assert!(report.switched_to_octo_mode);
    for (username, password, _) in GOLDEN_CUSTOM {
        assert!(signs_in(&state, username, password).await, "{username}");
    }
}

/// An import that does not switch still runs; the people with no known password are named in the
/// report, and a later switching run still asks for their password.
#[tokio::test]
async fn an_import_without_the_switch_names_people_without_a_password_and_the_switch_still_asks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = navidrome_db(dir.path(), &GOLDEN_CUSTOM, Some(GOLDEN_CUSTOM_KEY_SUM));
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let state = navidrome_mode_state(&config);

    let mut import_only = options(&db, None);
    import_only.switch_to_octo_mode = false;
    let report = run_navidrome_migration(&state, &import_only)
        .await
        .expect("import");
    assert!(!report.switched_to_octo_mode);
    assert_eq!(
        report.users_needing_password_reset,
        vec!["golden", "shorty", "unicode"]
    );

    let preview = inspect_navidrome_move(state.accounts.clone(), options(&db, None), None)
        .await
        .expect("preview after import");
    let golden = outcome(&preview.password_outcomes, "golden");
    assert_eq!(golden.status, PasswordStatus::NotCarried);
    assert!(golden.octo_account_exists);
    assert!(
        run_navidrome_migration(&state, &options(&db, None))
            .await
            .is_err()
    );
}

/// The pure precheck (no accounts) reports the same per-person outcomes.
#[test]
fn the_plain_precheck_names_each_password_outcome() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = navidrome_db(dir.path(), &GOLDEN_DEFAULT_KEY, None);
    let preview = inspect_navidrome_db(&options(&db, None)).expect("preview");
    assert_eq!(preview.password_outcomes.len(), 3);
    assert!(
        preview
            .password_outcomes
            .iter()
            .all(|o| o.status == PasswordStatus::Carried)
    );
    let json = serde_json::to_value(&preview).expect("json");
    assert_eq!(json["passwordOutcomes"][1]["status"], "carried");
    assert_eq!(json["passwordOutcomes"][1]["underOctoMinimum"], true);
}

/// What Navidrome 0.65.0 stores for an account it makes from a sign-in gateway's header
/// (`server/auth.go`: `consts.PasswordAutogenPrefix + id.NewRandom()`), in its real format.
fn gateway_password() -> (String, String) {
    let plain = format!("{NAVIDROME_AUTOGEN_PREFIX}4Bq0Zx1mJk9Lw2Pp7Rr3Ts");
    let stored = encode_navidrome_password(&plain, DEFAULT_NAVIDROME_KEY, &[7u8; 12]);
    (plain, stored)
}

/// Fable M1: an account Navidrome made for Authelia or Authentik decrypts fine, yet nobody knows
/// its password. It is not carried, the preview says why, a switching run refuses and names it,
/// and a password set for it works after the switch.
#[tokio::test]
async fn gateway_accounts_are_not_carried_and_the_switch_asks_for_their_password() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (autogen, stored) = gateway_password();
    let users = [GOLDEN_DEFAULT_KEY[0], ("gate", autogen.as_str(), stored.as_str())];
    let db = navidrome_db(dir.path(), &users, None);
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let state = navidrome_mode_state(&config);

    let preview = inspect_navidrome_move(state.accounts.clone(), options(&db, None), None)
        .await
        .expect("preview");
    assert!(
        !preview.custom_password_key_required,
        "the gateway password decrypts"
    );
    assert_eq!(preview.users_needing_password_reset, vec!["gate"]);
    assert_eq!(
        outcome(&preview.password_outcomes, "golden").status,
        PasswordStatus::Carried
    );
    let gate = outcome(&preview.password_outcomes, "gate");
    assert_eq!(gate.status, PasswordStatus::NotCarried);
    let reason = gate.reason.as_deref().unwrap_or_default();
    assert!(reason.contains("Authelia or Authentik"), "{reason}");
    assert!(reason.contains(NAVIDROME_AUTOGEN_PREFIX), "{reason}");
    assert!(
        !reason.contains("PasswordEncryptionKey"),
        "a key would not help: {reason}"
    );

    let refused = run_navidrome_migration(&state, &options(&db, None))
        .await
        .expect_err("switching would lock gate out");
    assert!(matches!(refused, MigrationError::InvalidInput(ref m) if m.contains("for gate.")));
    assert_eq!(state.settings.current().server.mode, ServerMode::Navidrome);
    assert!(state.accounts.list_users().await.unwrap().is_empty());

    let mut choices = PasswordChoices::default();
    choices
        .passwords
        .insert("gate".to_string(), "picked-for-gate".to_string());
    let report = run_navidrome_migration_with(&state, &options(&db, None), &choices)
        .await
        .expect("move with gate's password set");
    assert!(report.switched_to_octo_mode);
    assert!(signs_in(&state, "gate", "picked-for-gate").await);
    assert!(!signs_in(&state, "gate", &autogen).await);
    assert!(signs_in(&state, "golden", "golden-pass-1234").await);
}

/// Fable M1, after the earlier build: an Octo account that already holds the gateway's automatic
/// password counts as having none, so it is still named and never kept.
#[tokio::test]
async fn an_octo_account_holding_the_gateway_password_still_needs_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (autogen, stored) = gateway_password();
    let db = navidrome_db(dir.path(), &[("gate", autogen.as_str(), stored.as_str())], None);
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let state = navidrome_mode_state(&config);
    make_octo_account(&state, "gate", &autogen).await;

    let preview = inspect_navidrome_move(state.accounts.clone(), options(&db, None), None)
        .await
        .expect("preview");
    let gate = outcome(&preview.password_outcomes, "gate");
    assert_eq!(gate.status, PasswordStatus::NotCarried);
    assert!(gate.octo_account_exists);
    assert!(
        run_navidrome_migration(&state, &options(&db, None))
            .await
            .is_err()
    );
}

fn add_library_rows(db: &Path, owner_id: &str) {
    let conn = Connection::open(db).expect("open navidrome.db");
    conn.execute_batch(
        "
        CREATE TABLE media_file (id TEXT PRIMARY KEY, library_id INTEGER, path TEXT, album_id TEXT, artist_id TEXT);
        CREATE TABLE playlist (id TEXT PRIMARY KEY, owner_id TEXT, name TEXT, comment TEXT, public INTEGER, rules TEXT);
        CREATE TABLE playlist_tracks (id INTEGER PRIMARY KEY, playlist_id TEXT, media_file_id TEXT);
        INSERT INTO media_file (id, library_id, path, album_id, artist_id) VALUES ('nd-song-1', 1, 'A/B/01.flac', '', '');
        ",
    )
    .expect("library rows");
    conn.execute(
        "INSERT INTO playlist (id, owner_id, name, comment, public, rules) VALUES ('pl-1', ?1, 'Roadtrip', '', 1, NULL)",
        params![owner_id],
    )
    .expect("playlist");
    conn.execute(
        "INSERT INTO playlist_tracks (id, playlist_id, media_file_id) VALUES (1, 'pl-1', 'nd-song-1')",
        [],
    )
    .expect("playlist track");
}

/// Fable M4: Navidrome only requires a username to be present. Names Octo can't use are named in
/// the preview with the reason, and every run (switching or not) refuses before writing anything:
/// no accounts (not even the valid ones before them), no song aliases, no playlists, same mode.
#[tokio::test]
async fn usernames_octo_cannot_use_are_named_and_the_run_writes_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let users = [
        GOLDEN_DEFAULT_KEY[0],
        ("Jo Ann", "golden-pass-1234", GOLDEN_DEFAULT_KEY[0].2),
        ("sam@home.lan", "golden-pass-1234", GOLDEN_DEFAULT_KEY[0].2),
    ];
    let db = navidrome_db(dir.path(), &users, None);
    add_library_rows(&db, "nd-u-0");
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let state = navidrome_mode_state(&config);

    let preview = inspect_navidrome_move(state.accounts.clone(), options(&db, None), None)
        .await
        .expect("preview");
    let named: Vec<&str> = preview
        .unusable_usernames
        .iter()
        .map(|u| u.username.as_str())
        .collect();
    assert_eq!(named, vec!["Jo Ann", "sam@home.lan"]);
    for unusable in &preview.unusable_usernames {
        assert!(
            unusable.reason.contains("may only contain letters"),
            "{}",
            unusable.reason
        );
    }
    assert!(preview.warnings.iter().any(|w| w.contains("\"sam@home.lan\"")));
    let json = serde_json::to_value(&preview).expect("json");
    assert_eq!(json["unusableUsernames"][0]["username"], "Jo Ann");

    let mut import_only = options(&db, None);
    import_only.switch_to_octo_mode = false;
    for opts in [options(&db, None), import_only] {
        let refused = run_navidrome_migration(&state, &opts)
            .await
            .expect_err("Octo can't make these accounts");
        match refused {
            MigrationError::InvalidInput(msg) => {
                assert!(
                    msg.contains("\"Jo Ann\"") && msg.contains("\"sam@home.lan\""),
                    "{msg}"
                );
                assert!(!msg.contains("\"golden\""), "{msg}");
                assert!(msg.contains("Nothing was changed"), "{msg}");
            }
            other => panic!("expected InvalidInput, got {other:?}"),
        }
        assert!(state.accounts.list_users().await.unwrap().is_empty());
        let aliases: i64 = state
            .user_data
            .live_store()
            .expect("userdata open")
            .read(|c| c.query_row("SELECT COUNT(*) FROM pending_source_alias", [], |r| r.get(0)))
            .await
            .expect("count aliases");
        assert_eq!(aliases, 0, "no song aliases were queued");
        assert!(
            state
                .user_data
                .list_visible_playlists("golden", None)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(state.settings.current().server.mode, ServerMode::Navidrome);
    }
}

/// Fable M4, collateral: Octo account names ignore case, so two Navidrome people who differ only
/// by case would share one Octo account. The later one is named with the other's name.
#[test]
fn navidrome_names_that_differ_only_by_case_are_named() {
    let dir = tempfile::tempdir().expect("tempdir");
    let users = [
        ("Sam", "golden-pass-1234", GOLDEN_DEFAULT_KEY[0].2),
        ("sam", "golden-pass-1234", GOLDEN_DEFAULT_KEY[0].2),
    ];
    let db = navidrome_db(dir.path(), &users, None);
    let preview = inspect_navidrome_db(&options(&db, None)).expect("preview");
    assert_eq!(preview.unusable_usernames.len(), 1);
    assert_eq!(preview.unusable_usernames[0].username, "sam");
    assert!(
        preview.unusable_usernames[0]
            .reason
            .contains("Navidrome also has Sam"),
        "{}",
        preview.unusable_usernames[0].reason
    );
}
