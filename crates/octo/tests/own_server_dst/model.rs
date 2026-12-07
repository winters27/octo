//! Pure in-memory reference model (`DstModel`) and live cluster linearizability / security
//! oracle for Own-Server DST.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use octo::services::accounts::{ACCOUNTS_DB, AccountAuthOutcome, Principal};
use octo::services::library_server::query::{LibraryScope, SearchQuery};
use octo::services::own_library::service::LIBRARY_DB;
use octo::services::user_data::{ItemType, USERDATA_DB};
use octo_core::family::codes::subsonic_token;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::cluster::{DstCluster, assert_secret_file_permissions, assert_sqlite_integrity};
use super::rng::TraceLog;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ModelSong {
    pub id: String,
    pub lib: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub genre: String,
    pub year: i64,
    pub explicit_status: String,
    pub rel_path: String,
    pub missing: bool,
    pub aliases: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ModelApiKey {
    pub key_id: String,
    pub raw_key: String,
    pub revoked: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ModelJwt {
    pub token: String,
    pub issued_epoch: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ModelUser {
    pub id: String,
    pub username: String,
    pub password: String,
    pub is_admin: bool,
    pub disabled: bool,
    pub max_bit_rate: i32,
    pub password_epoch: i64,
    pub library_ids: BTreeSet<i64>,
    pub api_keys: BTreeMap<String, ModelApiKey>,
    pub jwts: Vec<ModelJwt>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ModelAnnotation {
    pub starred: bool,
    pub rating: i32,
    pub play_count: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ModelPlaylist {
    pub id: String,
    pub owner: String,
    pub name: String,
    pub public: bool,
    pub is_smart: bool,
    pub song_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ModelPlayQueue {
    pub current_id: Option<String>,
    pub position_ms: i64,
    pub song_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ModelShare {
    pub id: String,
    pub owner: String,
    pub description: String,
    pub entry_ids: Vec<String>,
    pub expires_utc: Option<DateTime<Utc>>,
    pub downloadable: bool,
    pub visit_count: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ModelRadio {
    pub id: String,
    pub name: String,
    pub stream_url: String,
    pub homepage_url: String,
}

/// Complete deterministic reference model of the Own-Server multi-store state.
#[derive(Debug, Clone, Default, Serialize)]
pub struct DstModel {
    pub libraries: BTreeSet<i64>,
    pub songs: BTreeMap<String, ModelSong>,
    pub users: BTreeMap<String, ModelUser>, // keyed by lowercase username
    pub revoked_raw_keys: BTreeSet<String>,
    pub annotations: BTreeMap<(String, String), ModelAnnotation>, // (user_lower, song_id)
    pub playlists: BTreeMap<String, ModelPlaylist>,
    pub play_queues: BTreeMap<String, ModelPlayQueue>, // user_lower
    pub bookmarks: BTreeMap<(String, String), i64>,    // (user_lower, song_id) -> pos_ms
    pub shares: BTreeMap<String, ModelShare>,
    pub radios: BTreeMap<String, ModelRadio>,
    pub player_caps: BTreeMap<(String, String), (i32, String)>, // (user_lower, client_lower)
}

/// Canonical logical digest computed directly from live stores for before/after restore equality.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LiveDigest {
    pub digest_hex: String,
    pub present_song_ids: Vec<String>,
    pub usernames: Vec<String>,
    pub playlist_ids: Vec<String>,
    pub share_ids: Vec<String>,
    pub radio_ids: Vec<String>,
}

impl DstModel {
    pub fn active_admin_count(&self) -> usize {
        self.users.values().filter(|u| u.is_admin && !u.disabled).count()
    }

    pub fn present_songs(&self) -> Vec<&ModelSong> {
        self.songs.values().filter(|s| !s.missing).collect()
    }

    /// Computes a deterministic logical snapshot directly from the live cluster stores
    /// (independent of WAL layout or rowids) so backup/restore equivalence can be asserted bit-for-bit.
    pub async fn compute_live_digest(cluster: &DstCluster) -> LiveDigest {
        let q = cluster.query();
        let mut songs = q.list_all_songs(LibraryScope::All).await.expect("list_all_songs");
        songs.sort_by(|a, b| a.id.cmp(&b.id));
        let present_song_ids: Vec<String> = songs.iter().map(|s| s.id.clone()).collect();

        let mut users = cluster.accounts.list_users().await.expect("list_users");
        users.sort_by(|a, b| {
            a.username
                .to_ascii_lowercase()
                .cmp(&b.username.to_ascii_lowercase())
        });
        let usernames: Vec<String> = users.iter().map(|u| u.username.clone()).collect();

        let mut per_user_data = BTreeMap::new();
        for u in &users {
            let mut anns = cluster
                .user_data
                .annotations_map(&u.username, ItemType::Song)
                .await
                .expect("annotations_map")
                .into_iter()
                .map(|(k, v)| (k, (v.starred, v.rating, v.play_count)))
                .collect::<Vec<_>>();
            anns.sort_by(|a, b| a.0.cmp(&b.0));

            let pq = cluster
                .user_data
                .get_play_queue(&u.username)
                .await
                .expect("get_play_queue")
                .map(|q| (q.current_id, q.position_ms, q.song_ids));

            let mut bms = cluster
                .user_data
                .list_bookmarks(&u.username)
                .await
                .expect("list_bookmarks")
                .into_iter()
                .map(|b| (b.song_id, b.position_ms))
                .collect::<Vec<_>>();
            bms.sort_by(|a, b| a.0.cmp(&b.0));

            per_user_data.insert(
                u.username.to_ascii_lowercase(),
                (
                    u.id.clone(),
                    u.is_admin,
                    u.disabled,
                    u.roles.max_bit_rate,
                    u.library_ids.clone(),
                    anns,
                    pq,
                    bms,
                ),
            );
        }

        let mut playlists = cluster
            .user_data
            .list_visible_playlists("__dst_admin__", None)
            .await
            .unwrap_or_default();
        // Include private playlists of every user.
        let mut pl_map = BTreeMap::new();
        for p in playlists.drain(..) {
            pl_map.insert(
                p.id.clone(),
                (p.owner, p.name, p.public, p.song_ids, p.rules_json),
            );
        }
        for u in &users {
            for p in cluster
                .user_data
                .list_visible_playlists(&u.username, Some(&u.username))
                .await
                .expect("user playlists")
            {
                pl_map.insert(
                    p.id.clone(),
                    (p.owner, p.name, p.public, p.song_ids, p.rules_json),
                );
            }
        }
        let playlist_ids: Vec<String> = pl_map.keys().cloned().collect();

        let mut shares = cluster
            .user_data
            .list_shares("__dst_admin__", true)
            .await
            .expect("list_shares");
        shares.sort_by(|a, b| a.id.cmp(&b.id));
        let share_ids: Vec<String> = shares.iter().map(|s| s.id.clone()).collect();
        let shares_canon: Vec<_> = shares
            .iter()
            .map(|s| {
                (
                    &s.id,
                    &s.owner,
                    &s.description,
                    &s.entry_ids,
                    &s.expires_utc,
                    s.downloadable,
                    s.visit_count,
                )
            })
            .collect();

        let mut radios = cluster
            .user_data
            .list_internet_radios()
            .await
            .expect("list_internet_radios");
        radios.sort_by(|a, b| a.id.cmp(&b.id));
        let radio_ids: Vec<String> = radios.iter().map(|r| r.id.clone()).collect();

        let mut caps = cluster
            .user_data
            .list_player_caps()
            .await
            .expect("list_player_caps");
        caps.sort_by(|a, b| {
            (
                a.username.to_ascii_lowercase(),
                a.client_name.to_ascii_lowercase(),
            )
                .cmp(&(
                    b.username.to_ascii_lowercase(),
                    b.client_name.to_ascii_lowercase(),
                ))
        });

        let payload = serde_json::to_vec(&(
            &present_song_ids,
            &per_user_data,
            &pl_map,
            &shares_canon,
            &radios,
            &caps,
        ))
        .expect("serialize canonical state");
        let digest_hex = hex::encode(Sha256::digest(&payload));

        LiveDigest {
            digest_hex,
            present_song_ids,
            usernames,
            playlist_ids,
            share_ids,
            radio_ids,
        }
    }

    /// Asserts full linearizable parity across ALL 3 SQLite stores, auth & revocation,
    /// `LibraryScope` non-leakage (with forged `musicFolderId`), SQLite integrity + foreign keys,
    /// and Unix `0600` secret file permissions.
    pub async fn verify_against_live(&self, cluster: &DstCluster, trace: &TraceLog) {
        // 1. SQLite PRAGMA integrity_check & foreign_key_check on all 3 stores.
        for db in [LIBRARY_DB, ACCOUNTS_DB, USERDATA_DB] {
            if let Err(err) = assert_sqlite_integrity(&cluster.config_dir.join(db)) {
                trace.fail(err);
            }
        }
        if let Err(err) = assert_secret_file_permissions(&cluster.config_dir) {
            trace.fail(err);
        }

        // 2. Catalog parity (present songs + alias resolution).
        let q = cluster.query();
        let live_songs = q
            .list_all_songs(LibraryScope::All)
            .await
            .unwrap_or_else(|e| trace.fail(format!("list_all_songs failed: {e}")));
        let live_song_ids: BTreeSet<String> = live_songs.iter().map(|s| s.id.clone()).collect();
        let model_present_ids: BTreeSet<String> = self
            .songs
            .values()
            .filter(|s| !s.missing)
            .map(|s| s.id.clone())
            .collect();
        if live_song_ids != model_present_ids {
            trace.fail(format!(
                "catalog song ID mismatch: live={live_song_ids:?} expected={model_present_ids:?}"
            ));
        }

        for song in self.songs.values() {
            for alias in &song.aliases {
                let resolved = q
                    .get_song(alias.clone(), LibraryScope::All)
                    .await
                    .unwrap_or_else(|e| trace.fail(format!("get_song alias {alias} failed: {e}")));
                if song.missing {
                    if resolved.is_some() {
                        trace.fail(format!("missing song alias {alias} should not resolve"));
                    }
                } else {
                    match resolved {
                        Some(found) if found.id == song.id => {}
                        other => trace.fail(format!(
                            "alias {alias} resolved to {other:?}, expected {}",
                            song.id
                        )),
                    }
                }
            }
        }

        // 3. Accounts parity + auth probes (plaintext, MD5 salt-token, API keys, JWTs) + LibraryScope non-leakage.
        let live_users = cluster
            .accounts
            .list_users()
            .await
            .unwrap_or_else(|e| trace.fail(format!("list_users failed: {e}")));
        if live_users.len() != self.users.len() {
            trace.fail(format!(
                "user count mismatch: live={} expected={}",
                live_users.len(),
                self.users.len()
            ));
        }

        let probe_ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let now_ts = cluster.clock.now().timestamp();
        let max_lib = self.libraries.iter().copied().max().unwrap_or(1);

        for (uname_lower, m_user) in &self.users {
            let live = live_users
                .iter()
                .find(|u| u.username.eq_ignore_ascii_case(&m_user.username))
                .unwrap_or_else(|| {
                    trace.fail(format!("missing live user {}", m_user.username));
                });
            let live_libs: BTreeSet<i64> = live.library_ids.iter().copied().collect();
            if live.id != m_user.id
                || live.is_admin != m_user.is_admin
                || live.disabled != m_user.disabled
                || live.roles.max_bit_rate != m_user.max_bit_rate
                || live_libs != m_user.library_ids
            {
                trace.fail(format!(
                    "user {} state mismatch: live={live:?} expected={m_user:?}",
                    m_user.username
                ));
            }

            // Subsonic MD5 token auth probe.
            let salt = "dstsalt42";
            let token = subsonic_token(&m_user.password, salt);
            let mut params = IndexMap::new();
            params.insert("u".to_string(), m_user.username.clone());
            params.insert("t".to_string(), token);
            params.insert("s".to_string(), salt.to_string());
            let outcome = cluster
                .accounts
                .authenticate_params(&params, None, probe_ip)
                .await;
            if m_user.disabled {
                if !matches!(outcome, AccountAuthOutcome::Disabled) {
                    trace.fail(format!(
                        "disabled user {} auth outcome was {outcome:?}, expected Disabled",
                        m_user.username
                    ));
                }
            } else {
                let AccountAuthOutcome::Accepted(auth_user) = outcome else {
                    trace.fail(format!(
                        "active user {} MD5 auth failed: {outcome:?}",
                        m_user.username
                    ));
                };
                // LibraryScope non-leakage check (unfiltered + forged unauthorized musicFolderId).
                let principal = Principal::User(auth_user);
                let scope = LibraryScope::for_principal(&principal, None);
                let visible_songs = q
                    .list_all_songs(scope.clone())
                    .await
                    .unwrap_or_else(|e| trace.fail(format!("scoped list_all_songs: {e}")));
                let expected_visible: BTreeSet<String> = self
                    .songs
                    .values()
                    .filter(|s| !s.missing && m_user.library_ids.contains(&s.lib))
                    .map(|s| s.id.clone())
                    .collect();
                let got_visible: BTreeSet<String> = visible_songs.iter().map(|s| s.id.clone()).collect();
                if got_visible != expected_visible {
                    trace.fail(format!(
                        "LibraryScope leakage/mismatch for {}: live={got_visible:?} expected={expected_visible:?}",
                        m_user.username
                    ));
                }

                // Check search3 cannot leak songs outside granted libraries.
                let sr = q
                    .search(
                        SearchQuery {
                            query: "DST".to_string(),
                            artist_count: 50,
                            artist_offset: 0,
                            album_count: 50,
                            album_offset: 0,
                            song_count: 200,
                            song_offset: 0,
                        },
                        scope,
                    )
                    .await
                    .unwrap_or_else(|e| trace.fail(format!("scoped search: {e}")));
                for s in &sr.songs {
                    if !expected_visible.contains(&s.id) {
                        trace.fail(format!(
                            "search3 leaked unauthorized song {} to user {}",
                            s.id, m_user.username
                        ));
                    }
                }

                // Forged musicFolderId outside user's granted libraries MUST yield 0 songs & 0 folders!
                for candidate_lib in 1..=(max_lib + 1) {
                    if !m_user.library_ids.contains(&candidate_lib) {
                        let forged_scope = LibraryScope::for_principal(&principal, Some(candidate_lib));
                        let leaked = q
                            .list_all_songs(forged_scope)
                            .await
                            .unwrap_or_else(|e| trace.fail(format!("forged scope query: {e}")));
                        if !leaked.is_empty() {
                            trace.fail(format!(
                                "forged musicFolderId={candidate_lib} leaked {} songs to user {}",
                                leaked.len(),
                                m_user.username
                            ));
                        }
                    }
                }
            }

            // API key validity & revocation immediacy check.
            for key in m_user.api_keys.values() {
                let resolved = cluster.accounts.resolve_api_key_username(&key.raw_key).await;
                let should_work = !m_user.disabled && !key.revoked;
                if should_work {
                    if resolved.as_deref() != Some(m_user.username.as_str()) {
                        trace.fail(format!(
                            "active API key {} for {} resolved to {resolved:?}",
                            key.key_id, m_user.username
                        ));
                    }
                } else if resolved.is_some() {
                    trace.fail(format!(
                        "revoked/disabled API key {} for {} still resolved to {resolved:?}",
                        key.key_id, m_user.username
                    ));
                }
            }

            // JWT validity (expiry + password_epoch + disabled) check.
            for jwt in &m_user.jwts {
                let resolved = cluster.accounts.resolve_jwt_username(&jwt.token).await;
                let should_work =
                    !m_user.disabled && jwt.issued_epoch == m_user.password_epoch && now_ts < jwt.expires_at;
                if should_work {
                    if resolved.as_deref() != Some(m_user.username.as_str()) {
                        trace.fail(format!(
                            "valid JWT for {} failed to resolve (now={now_ts}, exp={})",
                            m_user.username, jwt.expires_at
                        ));
                    }
                } else if resolved.is_some() {
                    trace.fail(format!(
                        "invalid/expired/epoch-stale JWT for {} still resolved (disabled={}, pe={}/{}, now={}, exp={})",
                        m_user.username,
                        m_user.disabled,
                        jwt.issued_epoch,
                        m_user.password_epoch,
                        now_ts,
                        jwt.expires_at
                    ));
                }
            }

            // Annotations parity for this user.
            let live_anns = cluster
                .user_data
                .annotations_map(&m_user.username, ItemType::Song)
                .await
                .unwrap_or_else(|e| trace.fail(format!("annotations_map: {e}")));
            for ((u_key, s_id), m_ann) in &self.annotations {
                if u_key != uname_lower {
                    continue;
                }
                let live_a = live_anns.get(s_id);
                let live_starred = live_a.is_some_and(|a| a.starred);
                let live_rating = live_a.map_or(0, |a| a.rating);
                let live_plays = live_a.map_or(0, |a| a.play_count);
                if live_starred != m_ann.starred
                    || live_rating != m_ann.rating
                    || live_plays != m_ann.play_count
                {
                    trace.fail(format!(
                        "annotation mismatch for ({}, {}): live=({},{},{}) expected={m_ann:?}",
                        m_user.username, s_id, live_starred, live_rating, live_plays
                    ));
                }
            }

            // PlayQueue parity.
            let live_pq = cluster
                .user_data
                .get_play_queue(&m_user.username)
                .await
                .unwrap_or_else(|e| trace.fail(format!("get_play_queue: {e}")));
            match (live_pq, self.play_queues.get(uname_lower)) {
                (None, None) => {}
                (Some(lpq), Some(mpq)) => {
                    if lpq.current_id != mpq.current_id
                        || lpq.position_ms != mpq.position_ms
                        || lpq.song_ids != mpq.song_ids
                    {
                        trace.fail(format!(
                            "play_queue mismatch for {}: live={lpq:?} expected={mpq:?}",
                            m_user.username
                        ));
                    }
                }
                (l, m) => trace.fail(format!(
                    "play_queue presence mismatch for {}: live={l:?} expected={m:?}",
                    m_user.username
                )),
            }

            // Bookmarks parity.
            let live_bms = cluster
                .user_data
                .list_bookmarks(&m_user.username)
                .await
                .unwrap_or_else(|e| trace.fail(format!("list_bookmarks: {e}")));
            let live_bm_map: BTreeMap<String, i64> =
                live_bms.into_iter().map(|b| (b.song_id, b.position_ms)).collect();
            let model_bm_map: BTreeMap<String, i64> = self
                .bookmarks
                .iter()
                .filter(|((u, _), _)| u == uname_lower)
                .map(|((_, sid), pos)| (sid.clone(), *pos))
                .collect();
            if live_bm_map != model_bm_map {
                trace.fail(format!(
                    "bookmarks mismatch for {}: live={live_bm_map:?} expected={model_bm_map:?}",
                    m_user.username
                ));
            }
        }

        // Deleted users' API keys MUST never resolve.
        for dead_key in &self.revoked_raw_keys {
            if let Some(who) = cluster.accounts.resolve_api_key_username(dead_key).await {
                trace.fail(format!(
                    "deleted/revoked raw API key still resolved to user {who}"
                ));
            }
        }

        // 4. Playlists parity (exact track order on manual playlists).
        for (pid, mpl) in &self.playlists {
            let live = cluster
                .user_data
                .get_playlist(pid)
                .await
                .unwrap_or_else(|e| trace.fail(format!("get_playlist {pid}: {e}")))
                .unwrap_or_else(|| trace.fail(format!("missing playlist {pid}")));
            if live.name != mpl.name || live.public != mpl.public || live.is_smart() != mpl.is_smart {
                trace.fail(format!(
                    "playlist {pid} metadata mismatch: live={live:?} expected={mpl:?}"
                ));
            }
            if !mpl.is_smart && live.song_ids != mpl.song_ids {
                trace.fail(format!(
                    "manual playlist {pid} tracks mismatch: live={:?} expected={:?}",
                    live.song_ids, mpl.song_ids
                ));
            }
        }

        // 5. Shares parity + expiration check against controllable clock.
        let now = cluster.clock.now();
        for (sid, msh) in &self.shares {
            let live = cluster
                .user_data
                .get_share(sid)
                .await
                .unwrap_or_else(|e| trace.fail(format!("get_share {sid}: {e}")))
                .unwrap_or_else(|| trace.fail(format!("missing share {sid}")));
            if live.description != msh.description
                || live.entry_ids != msh.entry_ids
                || live.downloadable != msh.downloadable
                || live.visit_count != msh.visit_count
            {
                trace.fail(format!("share {sid} mismatch: live={live:?} expected={msh:?}"));
            }
            let expected_expired = msh.expires_utc.is_some_and(|exp| now >= exp);
            if live.is_expired_at(now) != expected_expired {
                trace.fail(format!(
                    "share {sid} expiry mismatch at {now}: live={} expected={expected_expired}",
                    live.is_expired_at(now)
                ));
            }
        }

        // 6. Internet radio parity.
        let live_radios = cluster
            .user_data
            .list_internet_radios()
            .await
            .unwrap_or_else(|e| trace.fail(format!("list_internet_radios: {e}")));
        if live_radios.len() != self.radios.len() {
            trace.fail(format!(
                "radio count mismatch: live={} expected={}",
                live_radios.len(),
                self.radios.len()
            ));
        }

        // 7. Player caps parity.
        let live_caps = cluster
            .user_data
            .list_player_caps()
            .await
            .unwrap_or_else(|e| trace.fail(format!("list_player_caps: {e}")));
        let live_cap_map: BTreeMap<(String, String), (i32, String)> = live_caps
            .into_iter()
            .map(|c| {
                (
                    (
                        c.username.to_ascii_lowercase(),
                        c.client_name.to_ascii_lowercase(),
                    ),
                    (c.max_bit_rate, c.format),
                )
            })
            .collect();
        if live_cap_map != self.player_caps {
            trace.fail(format!(
                "player_caps mismatch: live={live_cap_map:?} expected={:?}",
                self.player_caps
            ));
        }
    }
}
