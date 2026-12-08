//! Unit and integration tests for `AccountVault`, `AccountStore`, `AccountThrottle`,
//! `AccountService`, all four Subsonic/OpenSubsonic auth forms, and encrypted backup round-trip.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{TimeDelta, TimeZone, Utc};
use indexmap::IndexMap;
use octo_core::common::Clock;
use octo_core::family::codes::subsonic_token;
use octo_core::settings::{AppSettings, SettingsStore};
use octo_subsonic::SubsonicCredential;
use parking_lot::Mutex;

use super::*;
use crate::services::backup::{
    BackupRegistry, BackupSeams, BackupService, ScryptParams, StoreSource, apply_pending_restore_if_ready,
};

fn test_clock(start: chrono::DateTime<Utc>) -> (Arc<Mutex<chrono::DateTime<Utc>>>, Clock) {
    let now = Arc::new(Mutex::new(start));
    let clock = {
        let now = Arc::clone(&now);
        Clock::new(move || *now.lock())
    };
    (now, clock)
}

fn params(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

const CLIENT_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 42));

#[test]
fn vault_seals_opens_signs_jwts_and_preserves_corrupt_key_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let vault = AccountVault::open(dir.path());
    assert!(!vault.has_key());
    assert_eq!(vault.seal("secret-pass"), None);
    assert!(!dir.path().join(ACCOUNTS_KEY_FILE).exists());

    assert!(vault.create_key_if_missing().expect("creates"));
    assert!(vault.has_key());
    let key_bytes = std::fs::read(dir.path().join(ACCOUNTS_KEY_FILE)).expect("reads key");
    assert_eq!(key_bytes.len(), 64);

    let sealed_a = vault.seal("top-secret-password").expect("sealed");
    let sealed_b = vault.seal("top-secret-password").expect("sealed");
    assert!(sealed_a.starts_with(SEALED_PREFIX));
    assert_ne!(sealed_a, sealed_b, "fresh nonce each seal");
    assert_eq!(
        vault.open_sealed(&sealed_a).as_deref(),
        Some("top-secret-password")
    );

    // Tampered ciphertext fails.
    let mut raw = STANDARD
        .decode(sealed_a.strip_prefix(SEALED_PREFIX).expect("prefix"))
        .expect("b64");
    let last = raw.len() - 1;
    raw[last] ^= 0x01;
    let tampered = format!("{SEALED_PREFIX}{}", STANDARD.encode(raw));
    assert_eq!(vault.open_sealed(&tampered), None);
    assert_eq!(vault.open_sealed("plaintext"), None);
    assert_eq!(AccountVault::without_key().seal("x"), None);

    // Survives reload from disk and signs/verifies HS256 JWT.
    let reloaded = AccountVault::open(dir.path());
    assert_eq!(
        reloaded.open_sealed(&sealed_a).as_deref(),
        Some("top-secret-password")
    );
    let claims = JwtClaims {
        iss: JWT_ISSUER.to_string(),
        sub: "alice".to_string(),
        uid: "u123".to_string(),
        adm: true,
        pe: 1,
        iat: 1_000,
        exp: 2_000,
    };
    let jwt = reloaded.sign_jwt(&claims).expect("signs jwt");
    assert_eq!(reloaded.verify_jwt(&jwt, 1_500), Some(claims));
    assert_eq!(reloaded.verify_jwt(&jwt, 2_000), None, "expired");
    assert_eq!(
        AccountVault::in_memory().verify_jwt(&jwt, 1_500),
        None,
        "wrong key"
    );

    // Corrupt key file is never overwritten.
    let bad_dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(bad_dir.path().join(ACCOUNTS_KEY_FILE), b"corrupt").expect("writes");
    let bad_vault = AccountVault::open(bad_dir.path());
    assert!(!bad_vault.has_key());
    assert!(!bad_vault.create_key_if_missing().expect("refuses overwrite"));
    assert_eq!(
        std::fs::read(bad_dir.path().join(ACCOUNTS_KEY_FILE)).expect("reads"),
        b"corrupt"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join(ACCOUNTS_KEY_FILE))
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn username_and_password_validation_rules() {
    for good in ["ab", "alice", "Bob_123", "a.b-c_9", "user.name"] {
        assert!(validate_username(good).is_ok(), "expected valid: {good}");
    }
    for bad in [
        "",
        "a",
        ".alice",
        "alice.",
        "bad user",
        "user@home",
        &"x".repeat(33),
    ] {
        assert!(validate_username(bad).is_err(), "expected invalid: {bad}");
    }
    assert!(validate_password("short7!").is_err());
    assert!(validate_password("        ").is_err());
    assert!(validate_password("goodpass").is_ok());
}

#[tokio::test]
async fn all_four_auth_forms_invalidation_and_last_admin_protection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let start = Utc.with_ymd_and_hms(2026, 12, 7, 10, 0, 0).unwrap();
    let (_now, clock) = test_clock(start);
    let svc = AccountService::new(dir.path(), clock);

    // Lazy open: neither accounts.db nor accounts.key exists before first use.
    assert_eq!(svc.user_count().await.expect("count"), 0);
    assert!(!dir.path().join(ACCOUNTS_DB).exists());
    assert!(!dir.path().join(ACCOUNTS_KEY_FILE).exists());

    // First-run bootstrap succeeds once and refuses second call with AlreadyBootstrapped.
    let owner = svc
        .bootstrap_owner("owner", "OwnerPass123", Some("Owner"), Some("owner@example.com"))
        .await
        .expect("bootstrap");
    assert!(owner.is_admin);
    assert_eq!(owner.library_ids, vec![1]);
    assert!(matches!(
        svc.bootstrap_owner("owner2", "AnotherPass1", None, None).await,
        Err(AccountError::AlreadyBootstrapped)
    ));

    // 1. Plain u+p and enc:<hex> u+p
    let res = svc
        .authenticate_params(&params(&[("u", "owner"), ("p", "OwnerPass123")]), None, CLIENT_IP)
        .await;
    let auth_user = match res {
        AccountAuthOutcome::Accepted(u) => u,
        other => panic!("expected Accepted, got {other:?}"),
    };
    assert_eq!(auth_user.username, "owner");

    let enc = format!("enc:{}", hex::encode("OwnerPass123"));
    assert!(matches!(
        svc.authenticate_params(&params(&[("u", "OWNER"), ("p", &enc)]), None, CLIENT_IP)
            .await,
        AccountAuthOutcome::Accepted(_)
    ));

    // 2. u+t+s (including subsonic_token_for helper)
    let (salt, tok) = svc.subsonic_token_for(&auth_user).await.expect("token");
    assert_eq!(tok, subsonic_token("OwnerPass123", &salt));
    assert!(matches!(
        svc.authenticate_params(
            &params(&[("u", "owner"), ("t", &tok), ("s", &salt)]),
            None,
            CLIENT_IP
        )
        .await,
        AccountAuthOutcome::Accepted(_)
    ));
    // Wrong salt/token rejected.
    assert_eq!(
        svc.authenticate_params(
            &params(&[("u", "owner"), ("t", &tok), ("s", "wrongsalt")]),
            None,
            CLIENT_IP
        )
        .await,
        AccountAuthOutcome::InvalidCredentials
    );

    // 3. apiKey + error 43 when combined with u
    let created_key = svc
        .create_api_key(&owner.id, "Symfonium")
        .await
        .expect("create key");
    assert!(created_key.raw_key.starts_with("octo_"));
    assert!(matches!(
        svc.authenticate_params(&params(&[("apiKey", &created_key.raw_key)]), None, CLIENT_IP)
            .await,
        AccountAuthOutcome::Accepted(ref u) if u.username == "owner"
    ));
    assert_eq!(
        svc.authenticate_params(
            &params(&[("apiKey", &created_key.raw_key), ("u", "owner")]),
            None,
            CLIENT_IP
        )
        .await,
        AccountAuthOutcome::MultipleAuthMechanisms
    );
    // Revoking key invalidates immediately.
    svc.revoke_api_key(&owner.id, &created_key.id)
        .await
        .expect("revoke");
    assert_eq!(
        svc.authenticate_params(&params(&[("apiKey", &created_key.raw_key)]), None, CLIENT_IP)
            .await,
        AccountAuthOutcome::InvalidCredentials
    );
    assert_eq!(svc.resolve_api_key_username(&created_key.raw_key).await, None);

    // 4. JWT via param and via Bearer header; password change invalidates immediately via password_epoch!
    let jwt = svc
        .issue_jwt(&auth_user, Duration::from_secs(3600))
        .await
        .expect("jwt");
    assert!(matches!(
        svc.authenticate_params(&params(&[("jwt", &jwt)]), None, CLIENT_IP)
            .await,
        AccountAuthOutcome::Accepted(_)
    ));
    assert!(matches!(
        svc.authenticate_params(&params(&[]), Some(&jwt), CLIENT_IP).await,
        AccountAuthOutcome::Accepted(_)
    ));

    // SubsonicCredential verification helper works across forms.
    let cred = SubsonicCredential::from(&params(&[("u", "owner"), ("t", &tok), ("s", &salt)])).expect("cred");
    assert!(matches!(
        svc.verify_subsonic_credential(&cred, IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await,
        AccountAuthOutcome::Accepted(_)
    ));

    // Change password -> old password, old token, and old JWT all fail immediately!
    svc.reset_password_by_id(&owner.id, "NewOwnerPass99")
        .await
        .expect("reset password");
    assert_eq!(
        svc.authenticate_params(&params(&[("u", "owner"), ("p", "OwnerPass123")]), None, CLIENT_IP)
            .await,
        AccountAuthOutcome::InvalidCredentials
    );
    assert_eq!(
        svc.authenticate_params(&params(&[("jwt", &jwt)]), None, CLIENT_IP)
            .await,
        AccountAuthOutcome::InvalidCredentials
    );
    assert!(matches!(
        svc.authenticate_params(
            &params(&[("u", "owner"), ("p", "NewOwnerPass99")]),
            None,
            CLIENT_IP
        )
        .await,
        AccountAuthOutcome::Accepted(_)
    ));

    // Last-active-admin protection: cannot delete, demote, or disable last active admin.
    assert!(matches!(
        svc.delete_user_by_id(&owner.id).await,
        Err(AccountError::LastAdmin(_))
    ));
    assert!(matches!(
        svc.update_user_by_id(
            &owner.id,
            UpdateUserInput {
                is_admin: Some(false),
                ..Default::default()
            }
        )
        .await,
        Err(AccountError::LastAdmin(_))
    ));
    assert!(matches!(
        svc.update_user_by_id(
            &owner.id,
            UpdateUserInput {
                disabled: Some(true),
                ..Default::default()
            }
        )
        .await,
        Err(AccountError::LastAdmin(_))
    ));

    // Add a listener, verify disabled user refusal and immediate deletion invalidation.
    let listener = svc
        .create_user(CreateUserInput {
            username: "listener".to_string(),
            password: "ListenerPass1".to_string(),
            display_name: "Listener".to_string(),
            email: "l@example.com".to_string(),
            is_admin: false,
            roles: UserRoles::default(),
            library_ids: vec![1],
        })
        .await
        .expect("listener");

    svc.update_user_by_id(
        &listener.id,
        UpdateUserInput {
            disabled: Some(true),
            ..Default::default()
        },
    )
    .await
    .expect("disable listener");
    assert_eq!(
        svc.authenticate_params(
            &params(&[("u", "listener"), ("p", "ListenerPass1")]),
            None,
            CLIENT_IP
        )
        .await,
        AccountAuthOutcome::Disabled
    );

    svc.delete_user_by_id(&listener.id).await.expect("delete");
    assert_eq!(
        svc.authenticate_params(
            &params(&[("u", "listener"), ("p", "ListenerPass1")]),
            None,
            CLIENT_IP
        )
        .await,
        AccountAuthOutcome::InvalidCredentials
    );

    svc.close().await;
}

#[tokio::test]
async fn brute_force_throttle_enforces_per_account_and_per_ip_limits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let start = Utc.with_ymd_and_hms(2026, 12, 7, 12, 0, 0).unwrap();
    let (now, clock) = test_clock(start);
    let svc = AccountService::new(dir.path(), clock);
    svc.bootstrap_owner("owner", "OwnerPass123", None, None)
        .await
        .expect("bootstrap");

    // 20 wrong attempts on (ip, username) triggers RateLimited on attempt 21.
    for _ in 0..AccountThrottle::MAX_PER_ACCOUNT {
        assert_eq!(
            svc.authenticate_params(&params(&[("u", "owner"), ("p", "wrongpass")]), None, CLIENT_IP)
                .await,
            AccountAuthOutcome::InvalidCredentials
        );
    }
    assert!(matches!(
        svc.authenticate_params(&params(&[("u", "owner"), ("p", "OwnerPass123")]), None, CLIENT_IP)
            .await,
        AccountAuthOutcome::RateLimited(_)
    ));

    // Another IP is not blocked for the same account.
    let other_ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 99));
    assert!(matches!(
        svc.authenticate_params(&params(&[("u", "owner"), ("p", "OwnerPass123")]), None, other_ip)
            .await,
        AccountAuthOutcome::Accepted(_)
    ));

    // Advancing past the 15-minute window clears the throttle.
    *now.lock() = start + TimeDelta::minutes(16);
    assert!(matches!(
        svc.authenticate_params(&params(&[("u", "owner"), ("p", "OwnerPass123")]), None, CLIENT_IP)
            .await,
        AccountAuthOutcome::Accepted(_)
    ));

    // 100 wrong attempts across distinct usernames from one IP triggers per-IP RateLimited.
    let flood_ip = IpAddr::V4(Ipv4Addr::new(10, 0, 1, 5));
    for i in 0..AccountThrottle::MAX_PER_IP {
        let user = format!("user{i}");
        assert_eq!(
            svc.authenticate_params(&params(&[("u", &user), ("p", "badpass12")]), None, flood_ip)
                .await,
            AccountAuthOutcome::InvalidCredentials
        );
    }
    assert!(matches!(
        svc.authenticate_params(&params(&[("u", "owner"), ("p", "OwnerPass123")]), None, flood_ip)
            .await,
        AccountAuthOutcome::RateLimited(_)
    ));

    svc.close().await;
}

#[tokio::test]
async fn accounts_db_and_key_round_trip_through_encrypted_backup_and_restore() {
    let dir = tempfile::tempdir().expect("tempdir");
    let start = Utc.with_ymd_and_hms(2026, 12, 7, 14, 0, 0).unwrap();
    let (_now, clock) = test_clock(start);
    let svc = AccountService::new(dir.path(), clock.clone());
    let owner = svc
        .bootstrap_owner("owner", "BackupSecret1", Some("Owner"), Some("o@example.com"))
        .await
        .expect("bootstrap");
    let api_key = svc.create_api_key(&owner.id, "Phone").await.expect("api key");

    let registry = Arc::new(BackupRegistry::empty());
    {
        let accts = Arc::clone(&svc);
        let fallback_path = svc.db_path();
        registry.register_store(
            "accounts",
            ACCOUNTS_DB,
            StoreSource::Live {
                get_store: Arc::new(move || accts.live_store()),
                fallback_path,
            },
        );
        registry.register_file(ACCOUNTS_KEY_FILE);
    }
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    let backup = BackupService::new_with(
        dir.path().to_path_buf(),
        settings,
        registry,
        clock.clone(),
        ScryptParams::FAST_TEST,
        Arc::new(BackupSeams::default()),
    );

    let (encrypted, manifest) = backup
        .create_encrypted_backup("strong-backup-passphrase")
        .await
        .expect("encrypted backup");
    assert!(manifest.databases.iter().any(|d| d.filename == ACCOUNTS_DB));
    assert!(manifest.files.iter().any(|f| f.path == ACCOUNTS_KEY_FILE));

    // Close live store, stage restore into a fresh config dir, apply at startup!
    svc.close().await;

    let restored_dir = tempfile::tempdir().expect("restored tempdir");
    let restore_svc = BackupService::new_with(
        restored_dir.path().to_path_buf(),
        Arc::new(SettingsStore::for_tests(AppSettings::default())),
        Arc::new(BackupRegistry::empty()),
        clock.clone(),
        ScryptParams::FAST_TEST,
        Arc::new(BackupSeams::default()),
    );
    restore_svc
        .stage_restore(encrypted, "strong-backup-passphrase".to_string())
        .await
        .expect("stage restore");
    let outcome = apply_pending_restore_if_ready(restored_dir.path(), None).expect("applied");
    assert!(outcome.ok, "{outcome:?}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(restored_dir.path().join(ACCOUNTS_KEY_FILE))
            .expect("restored key")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "accounts.key must keep 0600 after restore");
    }

    // Reopen AccountService on restored dir: both sealed password and API key still work!
    let reopened = AccountService::new(restored_dir.path(), clock);
    assert!(matches!(
        reopened
            .authenticate_params(
                &params(&[("u", "owner"), ("p", "BackupSecret1")]),
                None,
                CLIENT_IP
            )
            .await,
        AccountAuthOutcome::Accepted(ref u) if u.username == "owner"
    ));
    assert!(matches!(
        reopened
            .authenticate_params(&params(&[("apiKey", &api_key.raw_key)]), None, CLIENT_IP)
            .await,
        AccountAuthOutcome::Accepted(ref u) if u.username == "owner"
    ));
    reopened.close().await;
}

#[tokio::test]
async fn empty_library_grants_fail_closed_and_deleting_sole_library_never_grants_library_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let svc = AccountService::new(dir.path(), Clock::system());
    svc.bootstrap_owner("owner", "OwnerPass123", None, None)
        .await
        .expect("bootstrap");

    // 1. Creating a restricted account with empty library_ids must persist [] (never default to [1]).
    let kid = svc
        .create_user(CreateUserInput {
            username: "kid".to_string(),
            password: "KidPassword1".to_string(),
            display_name: "Kid".to_string(),
            email: String::new(),
            is_admin: false,
            roles: UserRoles::default(),
            library_ids: Vec::new(),
        })
        .await
        .expect("create kid");
    assert!(
        kid.library_ids.is_empty(),
        "empty create must fail closed: {:?}",
        kid.library_ids
    );

    // 2. Grant only personal library 2 (explicitly excluding shared library 1).
    let granted = svc
        .update_user_by_id(
            &kid.id,
            UpdateUserInput {
                library_ids: Some(vec![2]),
                ..Default::default()
            },
        )
        .await
        .expect("grant lib 2");
    assert_eq!(granted.summary.library_ids, vec![2]);

    // 3. Explicit revocation to Some(vec![]) must persist [] (never silently grant library 1).
    let revoked = svc
        .update_user_by_id(
            &kid.id,
            UpdateUserInput {
                library_ids: Some(vec![]),
                ..Default::default()
            },
        )
        .await
        .expect("revoke all libs");
    assert!(
        revoked.summary.library_ids.is_empty(),
        "explicit revocation must fail closed: {:?}",
        revoked.summary.library_ids
    );
    let reloaded = svc
        .get_user_by_id(&kid.id)
        .await
        .expect("reload")
        .expect("exists");
    assert!(reloaded.library_ids.is_empty());

    // 4. Grant library 2 again, then delete library 2 globally: kid must fail closed with []!
    svc.update_user_by_id(
        &kid.id,
        UpdateUserInput {
            library_ids: Some(vec![2]),
            ..Default::default()
        },
    )
    .await
    .expect("re-grant lib 2");
    svc.remove_library_grant_from_all_users(2)
        .await
        .expect("remove lib 2 globally");
    let after_del = svc
        .get_user_by_id(&kid.id)
        .await
        .expect("reload after lib delete")
        .expect("exists");
    assert!(
        after_del.library_ids.is_empty(),
        "deleting sole library must never escalate user into library 1: {:?}",
        after_del.library_ids
    );
    svc.close().await;
}

#[tokio::test]
async fn keeper_is_chosen_once_and_stays_across_restarts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let admin = |name: &str| CreateUserInput {
        username: name.to_string(),
        password: "KeeperPass1".to_string(),
        display_name: name.to_string(),
        email: format!("{name}@example.com"),
        is_admin: true,
        roles: UserRoles::default(),
        library_ids: vec![1],
    };
    let svc = AccountService::new(dir.path(), Clock::system());
    svc.create_user(admin("zed")).await.expect("zed");
    let amy = svc.create_user(admin("amy")).await.expect("amy");
    assert_eq!(svc.keeper(Some("amy")).await.as_deref(), Some("amy"));
    assert_eq!(
        svc.keeper(None).await.as_deref(),
        Some("amy"),
        "kept, not chosen again"
    );
    assert_eq!(
        svc.keeper(Some("zed")).await.as_deref(),
        Some("amy"),
        "a later name does not swap it"
    );
    svc.close().await;
    let again = AccountService::new(dir.path(), Clock::system());
    assert_eq!(
        again.keeper(None).await.as_deref(),
        Some("amy"),
        "stable across a restart"
    );
    again
        .update_user_by_id(
            &amy.id,
            UpdateUserInput {
                disabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("amy disabled");
    assert_eq!(
        again.keeper(None).await.as_deref(),
        Some("zed"),
        "the lowest key among active admins"
    );
}

#[tokio::test]
async fn keeper_without_a_name_is_the_first_admin_made() {
    let dir = tempfile::tempdir().expect("tempdir");
    let svc = AccountService::new(dir.path(), Clock::system());
    for name in ["bea", "cal"] {
        svc.create_user(CreateUserInput {
            username: name.to_string(),
            password: "KeeperPass1".to_string(),
            display_name: name.to_string(),
            email: format!("{name}@example.com"),
            is_admin: true,
            roles: UserRoles::default(),
            library_ids: vec![1],
        })
        .await
        .expect("an admin");
    }
    assert_eq!(svc.keeper(Some("nobody")).await.as_deref(), Some("bea"));
}

#[tokio::test]
async fn keeper_follows_the_first_admin_made_and_a_keeper_disabled_without_a_restart() {
    use octo_core::settings::ServerMode;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = AppSettings::default();
    settings.server.mode = ServerMode::Octo;
    let settings = Arc::new(SettingsStore::for_tests(settings));
    settings.fix_startup_mode();
    let svc = AccountService::new(dir.path(), Clock::system());
    svc.keep_keeper_in(Arc::clone(&settings)).await;
    assert_eq!(settings.marks_admin(), None, "a new install has no admin yet");

    let owner = svc
        .bootstrap_owner("amy", "KeeperPass1", Some("Amy"), None)
        .await
        .expect("the owner");
    assert_eq!(
        settings.marks_admin().as_deref(),
        Some("amy"),
        "the first admin, no restart"
    );

    svc.create_user(CreateUserInput {
        username: "zed".to_string(),
        password: "KeeperPass1".to_string(),
        display_name: "Zed".to_string(),
        email: "zed@example.com".to_string(),
        is_admin: true,
        roles: UserRoles::default(),
        library_ids: vec![1],
    })
    .await
    .expect("zed");
    assert_eq!(
        settings.marks_admin().as_deref(),
        Some("amy"),
        "kept while active"
    );

    svc.update_user_by_id(
        &owner.id,
        UpdateUserInput {
            disabled: Some(true),
            ..Default::default()
        },
    )
    .await
    .expect("amy disabled");
    assert_eq!(
        settings.marks_admin().as_deref(),
        Some("zed"),
        "handed over at once"
    );
}
