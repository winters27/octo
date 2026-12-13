//! Read-only extractors and live connection probes for all 10 universal migration source families:
//! - Self-hosted servers: Navidrome, Plex / Plexamp (SQLite RO + live API), Jellyfin / Emby
//!   (live API + SQLite RO), OpenSubsonic (Subsonic / Airsonic / Gonic live REST)
//! - Streaming platforms: YouTube / YouTube Music (playlist URL + Google Takeout ZIP/CSV/JSON),
//!   Apple Music / iTunes (`Library.xml` plist + Privacy ZIP/CSV), Spotify (Privacy ZIP +
//!   StreamingHistory + CSV + public URL), TIDAL & Qobuz (TuneMyMusic / Soundiiz CSV/JSON)
//! - History & files: Last.fm & ListenBrainz (keyless live API + offline export), batch
//!   M3U / M3U8 / PLS / XSPF / CSV / TXT playlists.

pub(super) mod dates;
mod fetch;
mod jellyfin;
mod jellyfin_db;
mod listens;
mod plex;
mod streaming;
mod subsonic;
mod table;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Cursor, Read};
use std::net::{IpAddr, SocketAddr};
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use md5::Digest as _;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use listens::{LISTENBRAINZ_API, extract_listenbrainz_live, extract_scrobble_export_files};
use streaming::{extract_spotify_or_csv_files, extract_youtube_files, report_unread};

use super::model::{
    AnnotationKind, ConnectionProbeRequest, ConnectionProbeResponse, DetectedSourcePath, MigrationBundle,
    SourceAnnotation, SourceFilePayload, SourceKind, SourcePlaylist, SourceTrack, UniversalInspectRequest,
};
use super::normalizer::{clean_streaming_title, clean_youtube_track, normalize_file_path};
use super::reader::MigrationError;
use crate::services::imports::liked_lists::is_likes_list;
use crate::services::imports::{ImportFileReader, SpotifyLinkReader};

const MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;
const MAX_ZIP_UNPACKED: usize = 128 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 2_000;
const MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_SQLITE_SNAPSHOT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Probes well-known host/Docker paths for readable local music server databases.
pub fn detect_local_sources() -> Vec<DetectedSourcePath> {
    let candidates: &[(SourceKind, &str, &str)] = &[
        (
            SourceKind::Navidrome,
            "/navidrome-data/navidrome.db",
            "Navidrome Docker mount",
        ),
        (SourceKind::Navidrome, "/data/navidrome.db", "Navidrome /data"),
        (
            SourceKind::Navidrome,
            "/var/lib/navidrome/navidrome.db",
            "Navidrome Linux service",
        ),
        (
            SourceKind::Navidrome,
            "/opt/navidrome/data/navidrome.db",
            "Navidrome /opt",
        ),
        (
            SourceKind::Plex,
            "/plex/Plug-in Support/Databases/com.plexapp.plugins.library.db",
            "Plex Docker mount",
        ),
        (
            SourceKind::Plex,
            "/var/lib/plexmediaserver/Library/Application Support/Plex Media Server/Plug-in Support/Databases/com.plexapp.plugins.library.db",
            "Plex Linux service",
        ),
        (
            SourceKind::Jellyfin,
            "/jellyfin/data/jellyfin.db",
            "Jellyfin Docker mount",
        ),
        (
            SourceKind::Jellyfin,
            "/jellyfin/data/library.db",
            "Jellyfin legacy DB",
        ),
        (
            SourceKind::Jellyfin,
            "/var/lib/jellyfin/data/jellyfin.db",
            "Jellyfin Linux service",
        ),
    ];
    let mut found = Vec::new();
    for (kind, path, label) in candidates {
        if Path::new(path).is_file() {
            found.push(DetectedSourcePath {
                kind: *kind,
                path: (*path).to_string(),
                label: (*label).to_string(),
            });
        }
    }
    found
}

struct SafeDnsResolver;

impl Resolve for SafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
                .collect();
            if addrs.is_empty() {
                let err: Box<dyn std::error::Error + Send + Sync> = Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("Host '{host}' did not resolve to any IP address."),
                ));
                return Err(err);
            }
            for addr in &addrs {
                if is_blocked_ssrf_ip(addr.ip()) {
                    let err: Box<dyn std::error::Error + Send + Sync> = Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("Host '{host}' resolved to blocked address {}.", addr.ip()),
                    ));
                    return Err(err);
                }
            }
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

fn build_http_client() -> Result<reqwest::Client, MigrationError> {
    build_http_client_with(Duration::from_secs(12))
}

fn build_http_client_with(timeout: Duration) -> Result<reqwest::Client, MigrationError> {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(SafeDnsResolver))
        .user_agent("Octo-Migration/1.0")
        .build()
        .map_err(|e| MigrationError::Failed(format!("Could not create HTTP client: {e}")))
}

/// Validates a user-supplied server URL: allows only `http`/`https`, rejects embedded
/// credentials, cloud-metadata hostnames, and link-local / metadata / unspecified IPs
/// while permitting LAN/Docker hosts where self-hosted Plex/Jellyfin/Emby servers live.
pub(crate) fn validate_remote_url(raw: &str) -> Result<String, MigrationError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = url::Url::parse(trimmed).map_err(|_| {
        MigrationError::InvalidInput(format!(
            "'{trimmed}' is not a valid URL. Include http:// or https://."
        ))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(MigrationError::InvalidInput(
            "Only http:// and https:// server URLs are supported.".to_string(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(MigrationError::InvalidInput(
            "Do not embed credentials in the server URL; use the dedicated fields instead.".to_string(),
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err(MigrationError::InvalidInput(
            "Server URL must include a hostname or IP address.".to_string(),
        ));
    };
    let lower_host = host.to_ascii_lowercase();
    if lower_host == "metadata.google.internal"
        || lower_host == "metadata.goog"
        || lower_host == "instance-data"
        || lower_host.ends_with(".metadata.google.internal")
    {
        return Err(MigrationError::InvalidInput(
            "Cloud metadata addresses are not allowed.".to_string(),
        ));
    }
    let bare_host = lower_host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare_host.parse::<IpAddr>()
        && is_blocked_ssrf_ip(ip)
    {
        return Err(MigrationError::InvalidInput(
            "Link-local, multicast, and cloud metadata IP addresses are not allowed.".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

fn is_blocked_ssrf_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast(),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped()
                && (mapped.is_link_local()
                    || mapped.is_unspecified()
                    || mapped.is_multicast()
                    || mapped.is_broadcast())
            {
                return true;
            }
            let segs = v6.segments();
            let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
            let is_aws_imds = segs == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254];
            is_link_local || is_aws_imds || v6.is_unspecified() || v6.is_multicast()
        }
    }
}

async fn read_capped_bytes(mut resp: reqwest::Response, limit: usize) -> Result<Vec<u8>, MigrationError> {
    if let Some(len) = resp.content_length()
        && len as usize > limit
    {
        return Err(MigrationError::Failed(format!(
            "Remote response exceeded the {} MB safety cap.",
            limit / (1024 * 1024)
        )));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| MigrationError::Failed(format!("Could not read remote response body: {e}")))?
    {
        if buf.len().saturating_add(chunk.len()) > limit {
            return Err(MigrationError::Failed(format!(
                "Remote response exceeded the {} MB safety cap.",
                limit / (1024 * 1024)
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn read_capped_json(resp: reqwest::Response) -> Result<Value, MigrationError> {
    let bytes = read_capped_bytes(resp, MAX_HTTP_BODY_BYTES).await?;
    serde_json::from_slice(&bytes)
        .map_err(|e| MigrationError::Failed(format!("Invalid JSON from remote server: {e}")))
}

async fn read_capped_text(resp: reqwest::Response) -> Result<String, MigrationError> {
    let bytes = read_capped_bytes(resp, MAX_HTTP_BODY_BYTES).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

struct ReadOnlySqlite {
    conn: Connection,
    _snapshot_dir: tempfile::TempDir,
    had_wal: bool,
}

impl Deref for ReadOnlySqlite {
    type Target = Connection;
    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

fn sqlite_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(raw.len() + 16);
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            ' ' => encoded.push_str("%20"),
            _ => encoded.push(ch),
        }
    }
    if encoded.starts_with('/') {
        format!("file:{encoded}?mode=ro")
    } else {
        format!("file:///{encoded}?mode=ro")
    }
}

/// Copies the target SQLite database and any sibling `-wal`/`-shm`/`-journal` files into a
/// private temp directory after validating size and SQLite header magic bytes so live
/// transactions are preserved cleanly without ever touching the source server's files.
fn open_sqlite_readonly(path: &str) -> Result<ReadOnlySqlite, MigrationError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(MigrationError::InvalidInput(
            "Database path is required.".to_string(),
        ));
    }
    let p = Path::new(trimmed);
    if !p.is_file() {
        return Err(MigrationError::InvalidInput(format!(
            "Could not find database file at '{trimmed}'."
        )));
    }
    let meta = std::fs::metadata(p)
        .map_err(|e| MigrationError::InvalidInput(format!("Could not inspect '{trimmed}': {e}")))?;
    if meta.len() > MAX_SQLITE_SNAPSHOT_BYTES {
        return Err(MigrationError::InvalidInput(format!(
            "Database file '{trimmed}' exceeds the 2 GiB safety limit."
        )));
    }
    let mut header = [0u8; 16];
    std::fs::File::open(p)
        .and_then(|mut f| f.read_exact(&mut header))
        .map_err(|_| {
            MigrationError::InvalidInput(format!("'{trimmed}' is not a valid SQLite database file."))
        })?;
    if &header != SQLITE_MAGIC {
        return Err(MigrationError::InvalidInput(format!(
            "'{trimmed}' does not have a valid SQLite database header."
        )));
    }

    let dir = tempfile::tempdir()
        .map_err(|e| MigrationError::Failed(format!("Could not create temp snapshot directory: {e}")))?;
    let copy_db = dir.path().join("source.db");
    std::fs::copy(p, &copy_db).map_err(|e| {
        MigrationError::InvalidInput(format!("Could not snapshot '{trimmed}' read-only: {e}"))
    })?;

    let mut had_wal = false;
    let mut had_journal = false;
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut src_os = p.as_os_str().to_os_string();
        src_os.push(suffix);
        let src_side = Path::new(&src_os);
        if src_side.is_file() {
            if suffix == "-wal" {
                had_wal = true;
            } else if suffix == "-journal" {
                had_journal = true;
            }
            let dst_side = dir.path().join(format!("source.db{suffix}"));
            let _ = std::fs::copy(src_side, dst_side);
        }
    }

    let conn = if had_wal || had_journal {
        // Open our private temp copy read-write so SQLite replays active WAL/journal frames cleanly.
        Connection::open_with_flags(
            &copy_db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
    } else {
        let uri = sqlite_file_uri(&copy_db);
        Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
    }
    .map_err(|e| MigrationError::InvalidInput(format!("Could not open '{trimmed}' read-only: {e}")))?;
    Ok(ReadOnlySqlite {
        conn,
        _snapshot_dir: dir,
        had_wal,
    })
}

/// Fast (< 3s) credential/file check before running a full migration inspect.
pub async fn probe_connection(req: &ConnectionProbeRequest) -> ConnectionProbeResponse {
    match req.source_kind {
        SourceKind::Navidrome => {
            let db_path = req.db_path.as_deref().unwrap_or("").trim().to_string();
            let res = tokio::task::spawn_blocking(move || {
                super::reader::inspect_navidrome_db(&super::reader::MigrationOptions {
                    db_path,
                    ..Default::default()
                })
            })
            .await;
            match res {
                Ok(Ok(prev)) => ConnectionProbeResponse {
                    ok: true,
                    summary: format!(
                        "Navidrome DB ready ({} users, {} playlists, {} annotations)",
                        prev.counts.users, prev.counts.playlists, prev.counts.annotations
                    ),
                    server_name: Some("Navidrome".to_string()),
                    version: Some(prev.schema_version.to_string()),
                    detected_users: Vec::new(),
                },
                Ok(Err(e)) => ConnectionProbeResponse {
                    ok: false,
                    summary: e.to_string(),
                    server_name: None,
                    version: None,
                    detected_users: Vec::new(),
                },
                Err(e) => ConnectionProbeResponse {
                    ok: false,
                    summary: format!("Probe task failed: {e}"),
                    server_name: None,
                    version: None,
                    detected_users: Vec::new(),
                },
            }
        }
        SourceKind::Plex => {
            if let Some(db) = req.db_path.as_deref().filter(|s| !s.trim().is_empty()) {
                let db = db.trim().to_string();
                return match tokio::task::spawn_blocking(move || probe_plex_sqlite(&db)).await {
                    Ok(resp) => resp,
                    Err(e) => probe_err(format!("Plex DB probe failed: {e}")),
                };
            }
            probe_plex_api(
                req.server_url.as_deref().unwrap_or(""),
                req.api_token.as_deref().unwrap_or(""),
            )
            .await
        }
        SourceKind::Jellyfin | SourceKind::Emby => {
            if let Some(db) = req.db_path.as_deref().filter(|s| !s.trim().is_empty()) {
                let db = db.trim().to_string();
                let kind = req.source_kind;
                return match tokio::task::spawn_blocking(move || probe_jellyfin_sqlite(&db, kind)).await {
                    Ok(resp) => resp,
                    Err(e) => probe_err(format!("Database probe failed: {e}")),
                };
            }
            probe_jellyfin_api(
                req.server_url.as_deref().unwrap_or(""),
                req.api_token.as_deref().unwrap_or(""),
                req.source_kind,
            )
            .await
        }
        SourceKind::OpenSubsonic => {
            probe_opensubsonic_api(
                req.server_url.as_deref().unwrap_or(""),
                req.username.as_deref().unwrap_or(""),
                req.password.as_deref().unwrap_or(""),
            )
            .await
        }
        SourceKind::ListenBrainz => probe_listenbrainz(req.username.as_deref().unwrap_or("")).await,
        SourceKind::LastFm => ConnectionProbeResponse {
            ok: true,
            summary: "Last.fm imports use offline CSV or JSON exports (drop your export file below)."
                .to_string(),
            server_name: Some("Last.fm".to_string()),
            version: None,
            detected_users: Vec::new(),
        },
        _ => ConnectionProbeResponse {
            ok: true,
            summary: format!(
                "{} is ready for file or URL scan.",
                req.source_kind.display_name()
            ),
            server_name: Some(req.source_kind.display_name().to_string()),
            version: None,
            detected_users: Vec::new(),
        },
    }
}

fn probe_err(msg: impl Into<String>) -> ConnectionProbeResponse {
    ConnectionProbeResponse {
        ok: false,
        summary: msg.into(),
        server_name: None,
        version: None,
        detected_users: Vec::new(),
    }
}

fn probe_plex_sqlite(db_path: &str) -> ConnectionProbeResponse {
    let conn = match open_sqlite_readonly(db_path) {
        Ok(c) => c,
        Err(e) => return probe_err(e.to_string()),
    };
    let tracks: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM metadata_items WHERE metadata_type = 10",
            [],
            |r| r.get(0),
        )
        .unwrap_or(-1);
    if tracks < 0 {
        return probe_err(
            "That file does not look like a Plex library database (missing metadata_items table).",
        );
    }
    let mut users = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT name FROM accounts WHERE name IS NOT NULL AND name != ''")
        && let Ok(iter) = stmt.query_map([], |r| r.get::<_, String>(0))
    {
        for name in iter.flatten() {
            users.push(name);
        }
    }
    ConnectionProbeResponse {
        ok: true,
        summary: format!(
            "Plex database readable ({tracks} audio tracks, {} accounts)",
            users.len().max(1)
        ),
        server_name: Some("Plex SQLite (Read-Only)".to_string()),
        version: None,
        detected_users: users,
    }
}

async fn probe_plex_api(url: &str, token: &str) -> ConnectionProbeResponse {
    let base = match validate_remote_url(url) {
        Ok(u) => u,
        Err(e) => return probe_err(e.to_string()),
    };
    let tok = token.trim();
    if tok.is_empty() {
        return probe_err("Enter both your Plex server URL and X-Plex-Token.");
    }
    let Ok(client) = build_http_client() else {
        return probe_err("HTTP client unavailable.");
    };
    let resp = client
        .get(format!("{base}/"))
        .header("Accept", "application/json")
        .header("X-Plex-Token", tok)
        .send()
        .await;
    match resp {
        Ok(r) if r.status().is_success() => {
            let body = read_capped_json(r).await.unwrap_or_default();
            let mc = body.get("MediaContainer");
            let name = mc
                .and_then(|v| v.get("friendlyName"))
                .and_then(Value::as_str)
                .unwrap_or("Plex Media Server")
                .to_string();
            let ver = mc
                .and_then(|v| v.get("version"))
                .and_then(Value::as_str)
                .map(str::to_string);
            ConnectionProbeResponse {
                ok: true,
                summary: format!("Connected to {name}"),
                server_name: Some(name),
                version: ver,
                detected_users: Vec::new(),
            }
        }
        Ok(r) if r.status().as_u16() == 401 => {
            probe_err("Plex answered 401 Unauthorized. Check that your X-Plex-Token is valid.")
        }
        Ok(r) => probe_err(format!(
            "Plex answered with an error ({}). Check the address and that Plex is running.",
            r.status().as_u16()
        )),
        Err(e) => probe_err(format!("Could not reach {base}: {e}")),
    }
}

fn probe_jellyfin_sqlite(db_path: &str, kind: SourceKind) -> ConnectionProbeResponse {
    let source = kind.display_name();
    let people = match jellyfin_db::people_in(db_path, kind) {
        Ok(people) => people,
        Err(e) => return probe_err(e.to_string()),
    };
    ConnectionProbeResponse {
        ok: true,
        summary: format!(
            "{source} database readable ({})",
            counted(people.len(), "person", "people")
        ),
        server_name: Some(source.to_string()),
        version: None,
        detected_users: people,
    }
}

async fn probe_jellyfin_api(url: &str, token: &str, kind: SourceKind) -> ConnectionProbeResponse {
    let base = match validate_remote_url(url) {
        Ok(u) => u,
        Err(e) => return probe_err(e.to_string()),
    };
    let tok = token.trim();
    if tok.is_empty() {
        return probe_err(format!(
            "Enter both your {} server URL and API key.",
            kind.display_name()
        ));
    }
    let Ok(client) = build_http_client() else {
        return probe_err("HTTP client unavailable.");
    };
    let sign_in = media_server_sign_in(kind, tok);
    let info_resp = client
        .get(format!("{base}/System/Info"))
        .header(sign_in.0, &sign_in.1)
        .send()
        .await;
    let (server_name, version) = match info_resp {
        Ok(r) if r.status().is_success() => {
            let v = read_capped_json(r).await.unwrap_or_default();
            (
                v.get("ServerName")
                    .and_then(Value::as_str)
                    .unwrap_or(kind.display_name())
                    .to_string(),
                v.get("Version").and_then(Value::as_str).map(str::to_string),
            )
        }
        Ok(r) if r.status().as_u16() == 401 => {
            return probe_err(format!(
                "{} answered 401 Unauthorized. Check your API key.",
                kind.display_name()
            ));
        }
        Ok(r) => {
            return probe_err(format!(
                "{} answered with an error ({}). Check the address and that it is running.",
                kind.display_name(),
                r.status().as_u16()
            ));
        }
        Err(e) => return probe_err(format!("Could not reach {base}: {e}")),
    };

    let mut users = Vec::new();
    if let Ok(ur) = client
        .get(format!("{base}/Users"))
        .header(sign_in.0, &sign_in.1)
        .send()
        .await
        && ur.status().is_success()
        && let Ok(Value::Array(arr)) = read_capped_json(ur).await
    {
        for u in arr {
            if let Some(name) = u.get("Name").and_then(Value::as_str) {
                users.push(name.to_string());
            }
        }
    }
    ConnectionProbeResponse {
        ok: true,
        summary: format!(
            "Connected to {server_name}{} ({} users)",
            version.as_deref().map(|v| format!(" v{v}")).unwrap_or_default(),
            users.len()
        ),
        server_name: Some(server_name),
        version,
        detected_users: users,
    }
}

/// The header a Jellyfin or Emby key goes in. Jellyfin 12 no longer reads the one Emby uses.
fn media_server_sign_in(kind: SourceKind, key: &str) -> (&'static str, String) {
    if kind == SourceKind::Emby {
        ("X-Emby-Token", key.to_string())
    } else {
        ("Authorization", format!("MediaBrowser Token=\"{key}\""))
    }
}

/// Signs in as a client of API 1.13, the first with tokens. A server that knows an older API
/// than its client names turns it away, as Airsonic with its 1.15 does.
fn subsonic_auth_params(user: &str, pass: &str) -> Vec<(String, String)> {
    let salt = format!("{:012x}", rand::random::<u64>());
    let mut hasher = md5::Md5::new();
    hasher.update(format!("{pass}{salt}").as_bytes());
    let token = hex::encode(hasher.finalize());
    vec![
        ("u".to_string(), user.to_string()),
        ("t".to_string(), token),
        ("s".to_string(), salt),
        ("v".to_string(), "1.13.0".to_string()),
        ("c".to_string(), "OctoMigration".to_string()),
        ("f".to_string(), "json".to_string()),
    ]
}

async fn probe_opensubsonic_api(url: &str, user: &str, pass: &str) -> ConnectionProbeResponse {
    let base = match validate_remote_url(url) {
        Ok(u) => u,
        Err(e) => return probe_err(e.to_string()),
    };
    if user.trim().is_empty() || pass.is_empty() {
        return probe_err("Enter your OpenSubsonic server URL, username, and password.");
    }
    let Ok(client) = build_http_client() else {
        return probe_err("HTTP client unavailable.");
    };
    let params = subsonic_auth_params(user.trim(), pass);
    let resp = client
        .get(format!("{base}/rest/ping.view"))
        .query(&params)
        .send()
        .await;
    match resp {
        Ok(r) if r.status().is_success() => {
            let v = read_capped_json(r).await.unwrap_or_default();
            let sub = v.get("subsonic-response");
            if sub.and_then(|s| s.get("status")).and_then(Value::as_str) == Some("ok") {
                let stype = sub
                    .and_then(|s| s.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("OpenSubsonic")
                    .to_string();
                let ver = sub
                    .and_then(|s| s.get("serverVersion"))
                    .or_else(|| sub.and_then(|s| s.get("version")))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                ConnectionProbeResponse {
                    ok: true,
                    summary: format!("Connected to {stype} as {}", user.trim()),
                    server_name: Some(stype),
                    version: ver,
                    detected_users: vec![user.trim().to_string()],
                }
            } else {
                let msg = sub
                    .and_then(|s| s.get("error"))
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Authentication rejected.");
                probe_err(msg)
            }
        }
        Ok(r) => probe_err(format!(
            "The server answered with an error ({}). Check the address and that it is running.",
            r.status().as_u16()
        )),
        Err(e) => probe_err(format!("Could not reach {base}: {e}")),
    }
}

async fn probe_listenbrainz(username: &str) -> ConnectionProbeResponse {
    let u = username.trim();
    if u.is_empty() {
        return probe_err("Enter your ListenBrainz username or drop a ListenBrainz export ZIP/JSON.");
    }
    let Ok(client) = build_http_client() else {
        return probe_err("HTTP client unavailable.");
    };
    let url = format!(
        "https://api.listenbrainz.org/1/user/{}/listen-count",
        percent_encoding::utf8_percent_encode(u, percent_encoding::NON_ALPHANUMERIC)
    );
    match client.get(url).send().await {
        Ok(r) if r.status().is_success() => {
            let v = read_capped_json(r).await.unwrap_or_default();
            let count = v
                .get("payload")
                .and_then(|p| p.get("count"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            ConnectionProbeResponse {
                ok: true,
                summary: format!("Found ListenBrainz profile '{u}' ({count} recorded listens)"),
                server_name: Some("ListenBrainz".to_string()),
                version: None,
                detected_users: vec![u.to_string()],
            }
        }
        Ok(r) if r.status().as_u16() == 404 => probe_err(format!("ListenBrainz user '{u}' was not found.")),
        Ok(r) => probe_err(format!(
            "ListenBrainz answered with an error ({}). Try again in a moment.",
            r.status().as_u16()
        )),
        Err(e) => probe_err(format!("Could not reach ListenBrainz: {e}")),
    }
}

/// Decodes uploaded base64 files safely within size bounds.
fn decode_uploaded_files(files: &[SourceFilePayload]) -> Result<Vec<(String, Vec<u8>)>, MigrationError> {
    let mut out = Vec::with_capacity(files.len());
    let mut total = 0usize;
    for f in files {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(f.content_base64.trim())
            .map_err(|_| {
                MigrationError::InvalidInput(format!("Could not decode uploaded file '{}'.", f.name))
            })?;
        total = total.saturating_add(bytes.len());
        if total > MAX_DECODED_BYTES {
            return Err(MigrationError::InvalidInput(
                "Uploaded files exceed the 64 MB safety limit. Split into smaller exports.".to_string(),
            ));
        }
        out.push((f.name.clone(), bytes));
    }
    Ok(out)
}

/// Extracts a canonical [`MigrationBundle`] from whichever source the user selected.
pub async fn extract_bundle(req: &UniversalInspectRequest) -> Result<MigrationBundle, MigrationError> {
    let kind = req.source_kind.unwrap_or(SourceKind::PlaylistFiles);
    let files = decode_uploaded_files(&req.files)?;

    match kind {
        SourceKind::Plex => {
            if let Some(db) = req.db_path.as_deref().filter(|s| !s.trim().is_empty()) {
                let db = db.trim().to_string();
                let high_love = req.treat_high_ratings_as_loved;
                tokio::task::spawn_blocking(move || plex::from_database(&db, high_love))
                    .await
                    .map_err(|e| MigrationError::Failed(format!("Plex extraction failed: {e}")))?
            } else {
                plex::from_server(
                    req.server_url.as_deref().unwrap_or(""),
                    req.api_token.as_deref().unwrap_or(""),
                    req.treat_high_ratings_as_loved,
                )
                .await
            }
        }
        SourceKind::Jellyfin | SourceKind::Emby => {
            if let Some(db) = req.db_path.as_deref().filter(|s| !s.trim().is_empty()) {
                let db = db.trim().to_string();
                tokio::task::spawn_blocking(move || jellyfin_db::from_database(&db, kind))
                    .await
                    .map_err(|e| MigrationError::Failed(format!("Database extraction failed: {e}")))?
            } else {
                jellyfin::from_server(
                    req.server_url.as_deref().unwrap_or(""),
                    req.api_token.as_deref().unwrap_or(""),
                    kind,
                )
                .await
            }
        }
        SourceKind::OpenSubsonic => {
            subsonic::from_server(
                req.server_url.as_deref().unwrap_or(""),
                req.username.as_deref().unwrap_or(""),
                req.password.as_deref().unwrap_or(""),
            )
            .await
        }
        SourceKind::YoutubeMusic => {
            if !files.is_empty() {
                tokio::task::spawn_blocking(move || extract_youtube_files(&files))
                    .await
                    .map_err(|e| MigrationError::Failed(format!("YouTube file parse failed: {e}")))?
            } else {
                extract_youtube_playlist_url(req.playlist_url.as_deref().unwrap_or("")).await
            }
        }
        SourceKind::AppleMusic => {
            if files.is_empty() {
                return Err(MigrationError::InvalidInput(
                    "Drop an Apple Music / iTunes Library.xml, Privacy Export ZIP, or TuneMyMusic CSV."
                        .to_string(),
                ));
            }
            tokio::task::spawn_blocking(move || extract_apple_files(&files))
                .await
                .map_err(|e| MigrationError::Failed(format!("Apple Music parse failed: {e}")))?
        }
        SourceKind::Spotify => {
            if !files.is_empty() {
                tokio::task::spawn_blocking(move || extract_spotify_or_csv_files(&files, SourceKind::Spotify))
                    .await
                    .map_err(|e| MigrationError::Failed(format!("Spotify parse failed: {e}")))?
            } else if let Some(url) = req.playlist_url.as_deref().filter(|s| !s.trim().is_empty()) {
                extract_spotify_public_url(url).await
            } else {
                Err(MigrationError::InvalidInput(
                    "Paste a public Spotify playlist URL or drop a Spotify Privacy ZIP / TuneMyMusic CSV."
                        .to_string(),
                ))
            }
        }
        SourceKind::Tidal | SourceKind::Qobuz => {
            if files.is_empty() {
                return Err(MigrationError::InvalidInput(format!(
                    "Drop a TuneMyMusic, Soundiiz, or {} CSV/JSON export.",
                    kind.display_name()
                )));
            }
            tokio::task::spawn_blocking(move || extract_spotify_or_csv_files(&files, kind))
                .await
                .map_err(|e| MigrationError::Failed(format!("Export parse failed: {e}")))?
        }
        SourceKind::ListenBrainz => {
            if !files.is_empty() {
                tokio::task::spawn_blocking(move || {
                    extract_scrobble_export_files(&files, SourceKind::ListenBrainz)
                })
                .await
                .map_err(|e| MigrationError::Failed(format!("ListenBrainz parse failed: {e}")))?
            } else {
                extract_listenbrainz_live(req.username.as_deref().unwrap_or(""), LISTENBRAINZ_API).await
            }
        }
        SourceKind::LastFm => {
            if !files.is_empty() {
                tokio::task::spawn_blocking(move || extract_scrobble_export_files(&files, SourceKind::LastFm))
                    .await
                    .map_err(|e| MigrationError::Failed(format!("Last.fm parse failed: {e}")))?
            } else {
                Err(MigrationError::InvalidInput(
                    "Drop a Last.fm offline CSV/JSON export (from lastfmstats.com or benjaminbenben.com)."
                        .to_string(),
                ))
            }
        }
        SourceKind::PlaylistFiles | SourceKind::Navidrome => {
            if files.is_empty() {
                return Err(MigrationError::InvalidInput(
                    "Drop one or more M3U, M3U8, PLS, XSPF, CSV, or TXT playlist files.".to_string(),
                ));
            }
            tokio::task::spawn_blocking(move || extract_playlist_files(&files))
                .await
                .map_err(|e| MigrationError::Failed(format!("Playlist parse failed: {e}")))?
        }
    }
}

struct BundleBuilder {
    bundle: MigrationBundle,
    track_dedup: HashMap<String, usize>,
}

impl BundleBuilder {
    fn new(kind: SourceKind, label: impl Into<String>) -> Self {
        Self {
            bundle: MigrationBundle {
                source_kind: kind,
                source_label: label.into(),
                source_roots: Vec::new(),
                source_users: Vec::new(),
                tracks: Vec::new(),
                playlists: Vec::new(),
                annotations: Vec::new(),
                play_events: Vec::new(),
                items: Vec::new(),
                bookmarks: Vec::new(),
                queues: Vec::new(),
                radios: Vec::new(),
                warnings: Vec::new(),
            },
            track_dedup: HashMap::new(),
        }
    }

    fn intern_track(&mut self, mut track: SourceTrack) -> usize {
        let key = if let Some(fp) = track.file_path.as_deref().filter(|s| !s.trim().is_empty()) {
            format!("fp:{}", normalize_file_path(fp))
        } else if let Some(vid) = track.youtube_video_id.as_deref().filter(|s| !s.trim().is_empty()) {
            format!("yt:{}", vid.trim())
        } else if let Some(isrc) = track.isrc.as_deref().filter(|s| !s.trim().is_empty()) {
            format!(
                "isrc:{}|{}",
                isrc.trim().to_ascii_uppercase(),
                track.title.to_ascii_lowercase()
            )
        } else {
            format!(
                "meta:{}|{}|{}",
                track.artist.trim().to_ascii_lowercase(),
                track.title.trim().to_ascii_lowercase(),
                track.album.as_deref().unwrap_or("").trim().to_ascii_lowercase()
            )
        };
        if let Some(&idx) = self.track_dedup.get(&key) {
            // Merge any newly discovered enrichment fields onto the existing track.
            let existing = &mut self.bundle.tracks[idx];
            if existing.file_path.is_none() {
                existing.file_path = track.file_path;
            }
            if existing.isrc.is_none() {
                existing.isrc = track.isrc;
            }
            if existing.youtube_video_id.is_none() {
                existing.youtube_video_id = track.youtube_video_id;
            }
            if existing.duration_secs.is_none() {
                existing.duration_secs = track.duration_secs;
            }
            existing.added_ms = match (existing.added_ms, track.added_ms) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            existing.album_source_id = existing.album_source_id.take().or(track.album_source_id);
            existing.artist_source_id = existing.artist_source_id.take().or(track.artist_source_id);
            return idx;
        }
        let idx = self.bundle.tracks.len();
        track.local_idx = idx;
        self.track_dedup.insert(key, idx);
        self.bundle.tracks.push(track);
        idx
    }

    fn warn(&mut self, words: impl Into<String>) {
        self.bundle.warnings.push(words.into());
    }

    /// Carries the star and rating of an album or artist. Its plays follow from its songs.
    fn mark_item(&mut self, source_id: &str, kind: AnnotationKind, mark: SourceAnnotation) {
        if mark.starred || mark.rating > 0 {
            self.bundle.annotations.push(SourceAnnotation {
                track_idx: 0,
                kind,
                source_item_id: Some(source_id.to_string()),
                play_count: 0,
                last_played_utc: None,
                ..mark
            });
        }
    }

    /// Lists everyone who holds something, also one the source no longer names, so a move never
    /// puts two people's things into one account.
    fn finish(mut self) -> MigrationBundle {
        let bundle = &mut self.bundle;
        let marks = bundle.annotations.iter().map(|ann| &ann.username);
        let plays = bundle.play_events.iter().map(|event| &event.username);
        let lists = bundle.playlists.iter().map(|list| &list.owner_username);
        let holding: BTreeSet<String> = marks.chain(plays).chain(lists).flatten().cloned().collect();
        let unlisted = holding
            .into_iter()
            .filter(|name| !bundle.source_users.contains(name))
            .collect::<Vec<_>>();
        bundle.source_users.extend(unlisted);
        self.bundle
    }
}

/// A rating out of 10 as 1 to 5 stars; 0 when there is none.
fn stars_of_ten(rating: Option<f64>) -> i32 {
    rating
        .filter(|rating| *rating > 0.0)
        .map_or(0, |rating| ((rating / 2.0).round() as i32).clamp(1, 5))
}

/// The end of the notice that a database was read while its server ran. The preview explains it,
/// and the report leaves it out, since nothing is missing.
pub(super) const READ_WHILE_RUNNING: &str =
    "database had an active -wal file; Octo snapshotted both the DB and WAL together read-only.";

pub(super) fn counted(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// Up to ten names in quotation marks, and how many more there are.
pub(super) fn names_list(names: &[String]) -> String {
    const SHOWN: usize = 10;
    let shown: Vec<String> = names
        .iter()
        .take(SHOWN)
        .map(|name| format!("\"{name}\""))
        .collect();
    let more = names.len().saturating_sub(SHOWN);
    if more == 0 {
        shown.join(", ")
    } else {
        format!("{} and {more} more", shown.join(", "))
    }
}

fn is_valid_yt_list_id(id: &str) -> bool {
    (8..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn parse_youtube_playlist_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if (trimmed.starts_with("PL") || trimmed.starts_with("OLAK") || trimmed.starts_with("RDCLAK"))
        && !trimmed.contains('/')
        && is_valid_yt_list_id(trimmed)
    {
        return Some(trimmed.to_string());
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !matches!(
        host.as_str(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com"
    ) {
        return None;
    }
    for (k, v) in parsed.query_pairs() {
        let val = v.trim();
        if k == "list" && is_valid_yt_list_id(val) {
            return Some(val.to_string());
        }
    }
    None
}

async fn extract_youtube_playlist_url(raw_url: &str) -> Result<MigrationBundle, MigrationError> {
    let list_id = parse_youtube_playlist_id(raw_url).ok_or_else(|| {
        MigrationError::InvalidInput(
            "Paste a YouTube or YouTube Music playlist link (youtube.com or music.youtube.com with ?list=...) or drop a Google Takeout / TuneMyMusic CSV.".to_string(),
        )
    })?;
    let client = build_http_client()?;
    let page_url = format!("https://www.youtube.com/playlist?list={list_id}");
    let resp = client
        .get(&page_url)
        .header("Accept-Language", "en-US,en;q=0.9")
        .send()
        .await
        .map_err(|e| MigrationError::InvalidInput(format!("Could not fetch YouTube playlist: {e}")))?;
    let html = read_capped_text(resp).await?;

    let mut b = BundleBuilder::new(SourceKind::YoutubeMusic, format!("YouTube Playlist ({list_id})"));
    let mut playlist_title = format!("YouTube Playlist {list_id}");
    let mut track_indices = Vec::new();
    let mut truncated = false;

    if let Some(initial_json) = extract_yt_initial_data(&html) {
        if initial_json.contains("continuationItemRenderer") {
            truncated = true;
        }
        if let Ok(root) = serde_json::from_str::<Value>(&initial_json) {
            if let Some(t) = root
                .pointer("/metadata/playlistMetadataRenderer/title")
                .and_then(Value::as_str)
            {
                playlist_title = t.to_string();
            }
            let mut videos = Vec::new();
            collect_yt_playlist_videos(&root, &mut videos);
            for (vid, title, channel, dur_secs) in videos {
                let (artist, clean_title) = clean_youtube_track(&title, &channel);
                let idx = b.intern_track(SourceTrack {
                    youtube_video_id: Some(vid),
                    title: clean_title,
                    artist,
                    duration_secs: dur_secs,
                    ..Default::default()
                });
                track_indices.push(idx);
            }
        }
    }

    if truncated {
        b.bundle.warnings.push(format!(
            "YouTube's public playlist page returned the first {} tracks (additional pages require export). For playlists over 100 tracks, export via TuneMyMusic or Google Takeout CSV.",
            track_indices.len()
        ));
    }

    if track_indices.is_empty() {
        return Err(MigrationError::InvalidInput(
            "No public tracks found in that YouTube playlist. Make sure the playlist is Public or Unlisted, or drop a TuneMyMusic / Google Takeout CSV.".to_string(),
        ));
    }

    b.bundle.playlists.push(SourcePlaylist {
        source_playlist_id: format!("yt-{list_id}"),
        name: playlist_title,
        comment: "Imported from YouTube Music with pinned video previews".to_string(),
        track_indices,
        ..Default::default()
    });
    Ok(b.finish())
}

fn extract_yt_initial_data(html: &str) -> Option<String> {
    let marker = "var ytInitialData = ";
    let start = html.find(marker)? + marker.len();
    let tail = &html[start..];
    let end = tail.find(";</script>")?;
    Some(tail[..end].trim().to_string())
}

fn collect_yt_playlist_videos(v: &Value, out: &mut Vec<(String, String, String, Option<i32>)>) {
    match v {
        Value::Object(map) => {
            if let Some(r) = map.get("playlistVideoRenderer") {
                let vid = r.get("videoId").and_then(Value::as_str).unwrap_or("").to_string();
                let title = r
                    .pointer("/title/runs/0/text")
                    .or_else(|| r.pointer("/title/simpleText"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let channel = r
                    .pointer("/shortBylineText/runs/0/text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let dur = r
                    .get("lengthSeconds")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<i32>().ok());
                if !vid.is_empty() && !title.is_empty() {
                    out.push((vid, title, channel, dur));
                }
                return;
            }
            for child in map.values() {
                collect_yt_playlist_videos(child, out);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_yt_playlist_videos(child, out);
            }
        }
        _ => {}
    }
}

/// What Apple Music calls the playlist it keeps of a person's favorites.
const APPLE_FAVORITES: &str = "Favorite Songs";

fn extract_apple_files(files: &[(String, Vec<u8>)]) -> Result<MigrationBundle, MigrationError> {
    let mut b = BundleBuilder::new(SourceKind::AppleMusic, "Apple Music / iTunes Export");
    let expanded = expand_zip_files(files, &mut b.bundle.warnings)?;
    let mut unread = Vec::new();

    for (name, bytes) in &expanded {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".xml") || lower.ends_with(".plist") {
            let text = String::from_utf8_lossy(bytes);
            parse_itunes_library_xml(&text, &mut b);
        } else if !(lower.ends_with(".csv") || lower.ends_with(".txt") || lower.ends_with(".json")) {
            unread.push(name.clone());
        } else if let Ok(lists) = ImportFileReader::read(name, bytes) {
            for list in lists {
                let liked = is_likes_list(&list.name) || list.name.eq_ignore_ascii_case(APPLE_FAVORITES);
                let mut indices = Vec::with_capacity(list.tracks.len());
                for t in list.tracks {
                    let idx = b.intern_track(SourceTrack {
                        title: clean_streaming_title(&t.title),
                        artist: t.artist,
                        album: t.album,
                        duration_secs: t.seconds,
                        isrc: t.isrc,
                        ..Default::default()
                    });
                    if liked {
                        b.bundle.annotations.push(SourceAnnotation {
                            track_idx: idx,
                            starred: true,
                            starred_utc: t.added_utc,
                            ..Default::default()
                        });
                    }
                    indices.push(idx);
                }
                if !indices.is_empty() {
                    b.bundle.playlists.push(SourcePlaylist {
                        source_playlist_id: format!("am-{}", b.bundle.playlists.len()),
                        name: list.name,
                        comment: "Imported from Apple Music".to_string(),
                        track_indices: indices,
                        ..Default::default()
                    });
                }
            }
        } else if files.iter().any(|(picked, _)| picked == name) {
            unread.push(name.clone());
        }
    }
    report_unread(&mut b, &unread);

    if b.bundle.tracks.is_empty() {
        return Err(MigrationError::InvalidInput(
            "No tracks found in that Apple Music export. Choose File > Library > Export Library... to save Library.xml, or drop a TuneMyMusic CSV.".to_string(),
        ));
    }
    Ok(b.finish())
}

/// Fast, zero-dependency parser for Apple Music / iTunes `Library.xml` plist files.
fn parse_itunes_library_xml(xml: &str, b: &mut BundleBuilder) {
    let mut track_id_map: HashMap<String, usize> = HashMap::new();
    let mut loved_albums: HashSet<(String, String)> = HashSet::new();

    // Parse <key>Tracks</key><dict> ... </dict> by tracking nested <dict> / </dict> depth so
    // any nested <dict> inside a track entry cannot misalign parsing.
    if let Some(tracks_pos) = xml.find("<key>Tracks</key>") {
        let rest = &xml[tracks_pos..];
        let playlists_limit = rest.find("<key>Playlists</key>").unwrap_or(rest.len());
        let tracks_slice = &rest[..playlists_limit];

        if let Some(outer_start) = tracks_slice.find("<dict>") {
            let dict_body = &tracks_slice[outer_start + 6..];
            for block in extract_top_level_plist_dict_values(dict_body) {
                if !block.contains("<key>Track ID</key>") {
                    continue;
                }
                let tid = plist_val(block, "Track ID").unwrap_or_default();
                let title = xml_unescape(&plist_val(block, "Name").unwrap_or_default());
                let artist = xml_unescape(&plist_val(block, "Artist").unwrap_or_default());
                if title.is_empty() {
                    continue;
                }
                let album = plist_val(block, "Album").map(|s| xml_unescape(&s));
                let album_artist = plist_val(block, "Album Artist").map(|s| xml_unescape(&s));
                let location = plist_val(block, "Location").map(|s| xml_unescape(&s));
                let total_ms = plist_val(block, "Total Time").and_then(|s| s.parse::<i64>().ok());
                let dur_secs = total_ms.filter(|&ms| ms > 0).map(|ms| (ms / 1000) as i32);
                let track_num = plist_val(block, "Track Number").and_then(|s| s.parse::<i32>().ok());
                let year = plist_val(block, "Year").and_then(|s| s.parse::<i32>().ok());
                let added_ms = plist_val(block, "Date Added")
                    .and_then(|raw| dates::parse(&raw))
                    .map(|date| date.timestamp_millis());
                if plist_has_true(block, "Album Loved")
                    && let Some(title) = album.clone().filter(|title| !title.is_empty())
                {
                    let album_artist = album_artist.clone().unwrap_or_else(|| artist.clone());
                    if loved_albums.insert((album_artist.clone(), title.clone())) {
                        let kind = AnnotationKind::Album {
                            title,
                            album_artist,
                            year: None,
                        };
                        let loved = SourceAnnotation {
                            starred: true,
                            ..Default::default()
                        };
                        b.mark_item("", kind, loved);
                    }
                }

                let idx = b.intern_track(SourceTrack {
                    source_id: if tid.is_empty() { None } else { Some(tid.clone()) },
                    file_path: location,
                    title,
                    artist,
                    album,
                    album_artist,
                    duration_secs: dur_secs,
                    track_number: track_num,
                    year,
                    added_ms,
                    ..Default::default()
                });
                if !tid.is_empty() {
                    track_id_map.insert(tid, idx);
                }

                let rating_computed = plist_has_true(block, "Rating Computed");
                let rating = if rating_computed {
                    0
                } else {
                    plist_val(block, "Rating")
                        .and_then(|s| s.parse::<i32>().ok())
                        .filter(|&r| r > 0)
                        .map(|r| (r / 20).clamp(1, 5))
                        .unwrap_or(0)
                };
                let loved = plist_has_true(block, "Loved") || plist_has_true(block, "Favorited");
                let play_count = plist_val(block, "Play Count")
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                let play_date = plist_val(block, "Play Date UTC").and_then(|raw| dates::kept(&raw));
                if rating > 0 || loved || play_count > 0 {
                    b.bundle.annotations.push(SourceAnnotation {
                        track_idx: idx,
                        starred: loved,
                        starred_utc: if loved { play_date.clone() } else { None },
                        rating,
                        play_count,
                        last_played_utc: play_date,
                        ..Default::default()
                    });
                }
            }
        }
    }

    // Parse <key>Playlists</key><array> ... </array> by tracking nested <dict> / </dict> depth
    // so keys placed BEFORE <key>Name</key> (such as <key>Master</key><true/>) are always seen.
    if let Some(pl_pos) = xml.find("<key>Playlists</key>") {
        let rest = &xml[pl_pos..];
        if let Some(arr_start) = rest.find("<array>") {
            let arr_slice = &rest[arr_start + 7..];
            for block in extract_top_level_plist_dicts(arr_slice) {
                if plist_has_true(block, "Master")
                    || plist_has_true(block, "Folder")
                    || block.contains("<key>Distinguished Kind</key>")
                {
                    continue;
                }
                let pl_name = xml_unescape(&plist_val(block, "Name").unwrap_or_default());
                if pl_name.is_empty() {
                    continue;
                }
                let mut indices = Vec::new();
                let mut gone = 0usize;
                let mut tc = 0usize;
                while let Some(tp) = block[tc..].find("<key>Track ID</key>") {
                    let slice = &block[tc + tp..];
                    match plist_val(slice, "Track ID").and_then(|tid| track_id_map.get(&tid)) {
                        Some(&idx) => indices.push(idx),
                        None => gone += 1,
                    }
                    tc += tp + 19;
                }
                if gone > 0 {
                    b.warn(format!(
                        "The playlist \"{pl_name}\" arrives without {} that the library file doesn't describe.",
                        counted(gone, "song", "songs")
                    ));
                }
                if !indices.is_empty() {
                    b.bundle.playlists.push(SourcePlaylist {
                        source_playlist_id: format!("itunes-{}", b.bundle.playlists.len()),
                        name: pl_name,
                        comment: "Imported from Apple Music / iTunes".to_string(),
                        track_indices: indices,
                        ..Default::default()
                    });
                }
            }
        }
    }
}

/// Extracts direct child `<dict>...</dict>` values inside an already-opened outer `<dict>`
/// (such as Apple Music's `<key>Tracks</key><dict>...</dict>`), tracking nesting depth so
/// nested `<dict>` tags inside a track entry do not truncate or misalign parsing.
fn extract_top_level_plist_dict_values(dict_body: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let bytes = dict_body.as_bytes();
    let mut i = 0usize;
    let mut dict_depth = 1usize;
    let mut block_start: Option<usize> = None;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &dict_body[i..];
            if rest.starts_with("<dict>") {
                if dict_depth == 1 {
                    block_start = Some(i + 6);
                }
                dict_depth += 1;
                i += 6;
                continue;
            } else if rest.starts_with("</dict>") {
                dict_depth = dict_depth.saturating_sub(1);
                if dict_depth == 1
                    && let Some(start) = block_start.take()
                {
                    blocks.push(&dict_body[start..i]);
                } else if dict_depth == 0 {
                    break;
                }
                i += 7;
                continue;
            }
        }
        i += 1;
    }
    blocks
}

/// Extracts top-level `<dict>...</dict>` blocks inside a plist `<array>` by tracking nesting
/// depth across `<dict>`, `</dict>`, `<array>`, and `</array>`.
fn extract_top_level_plist_dicts(arr_slice: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let bytes = arr_slice.as_bytes();
    let mut i = 0usize;
    let mut dict_depth = 0usize;
    let mut arr_depth = 1usize;
    let mut block_start: Option<usize> = None;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &arr_slice[i..];
            if rest.starts_with("<dict>") {
                if dict_depth == 0 && arr_depth == 1 {
                    block_start = Some(i + 6);
                }
                dict_depth += 1;
                i += 6;
                continue;
            } else if rest.starts_with("</dict>") {
                if dict_depth > 0 {
                    dict_depth -= 1;
                    if dict_depth == 0
                        && arr_depth == 1
                        && let Some(start) = block_start.take()
                    {
                        blocks.push(&arr_slice[start..i]);
                    }
                }
                i += 7;
                continue;
            } else if rest.starts_with("<array>") {
                arr_depth += 1;
                i += 7;
                continue;
            } else if rest.starts_with("</array>") {
                arr_depth = arr_depth.saturating_sub(1);
                i += 8;
                if arr_depth == 0 {
                    break;
                }
                continue;
            }
        }
        i += 1;
    }
    blocks
}

fn plist_val(block: &str, key: &str) -> Option<String> {
    let needle = format!("<key>{key}</key>");
    let pos = block.find(&needle)? + needle.len();
    let tail = block[pos..].trim_start();
    for tag in ["string", "integer", "date"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        if let Some(rest) = tail.strip_prefix(&open)
            && let Some(end) = rest.find(&close)
        {
            return Some(rest[..end].trim().to_string());
        }
    }
    None
}

fn plist_has_true(block: &str, key: &str) -> bool {
    let needle = format!("<key>{key}</key>");
    let Some(pos) = block.find(&needle) else {
        return false;
    };
    block[pos + needle.len()..].trim_start().starts_with("<true/>")
}

/// Decodes XML named and numeric entities in a single pass so double-escaped entities
/// such as `&amp;lt;` become `&lt;` instead of `<`.
pub(crate) fn xml_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';')
            && semi <= 12
        {
            let entity = &after[..semi];
            let decoded = match entity {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "amp" => Some('&'),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

async fn extract_spotify_public_url(raw_url: &str) -> Result<MigrationBundle, MigrationError> {
    let reader = SpotifyLinkReader::new(SpotifyLinkReader::client());
    let link = reader
        .read(raw_url.trim())
        .await
        .map_err(|e| MigrationError::InvalidInput(e.to_string()))?;
    let mut b = BundleBuilder::new(SourceKind::Spotify, format!("Spotify ({})", link.name));
    b.bundle
        .warnings
        .extend(link.missing_note("Try the link again later"));
    let mut indices = Vec::with_capacity(link.tracks.len());
    for t in link.tracks {
        let idx = b.intern_track(SourceTrack {
            title: clean_streaming_title(&t.title),
            artist: t.artist,
            album: t.album,
            duration_secs: t.seconds,
            isrc: t.isrc,
            ..Default::default()
        });
        indices.push(idx);
    }
    b.bundle.playlists.push(SourcePlaylist {
        source_playlist_id: format!("sp-{}", link.id),
        name: link.name,
        comment: "Imported from Spotify link".to_string(),
        track_indices: indices,
        ..Default::default()
    });
    Ok(b.finish())
}

/// RFC 4180 CSV record splitter that preserves newlines inside quoted fields.
fn parse_csv_records(text: &str) -> Vec<Vec<String>> {
    let mut records = Vec::new();
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            in_quotes = true;
        } else if c == ',' {
            fields.push(std::mem::take(&mut cur));
        } else if c == '\r' || c == '\n' {
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            if !cur.is_empty() || !fields.is_empty() {
                fields.push(std::mem::take(&mut cur));
                records.push(std::mem::take(&mut fields));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() || !fields.is_empty() {
        fields.push(cur);
        records.push(fields);
    }
    records
}

pub fn extract_playlist_files(files: &[(String, Vec<u8>)]) -> Result<MigrationBundle, MigrationError> {
    let mut b = BundleBuilder::new(
        SourceKind::PlaylistFiles,
        if files.len() == 1 {
            files[0].0.clone()
        } else {
            format!("{} playlist files", files.len())
        },
    );
    let expanded = expand_zip_files(files, &mut b.bundle.warnings)?;

    let mut unread = Vec::new();
    for (name, bytes) in &expanded {
        let lower = name.to_ascii_lowercase();
        let stem = Path::new(name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Imported Playlist")
            .to_string();
        let lists_before = b.bundle.playlists.len();
        if lower.ends_with(".m3u") || lower.ends_with(".m3u8") {
            let text = String::from_utf8_lossy(bytes);
            parse_m3u(&stem, &text, &mut b);
        } else if lower.ends_with(".pls") {
            let text = String::from_utf8_lossy(bytes);
            parse_pls(&stem, &text, &mut b);
        } else if lower.ends_with(".xspf") {
            let text = String::from_utf8_lossy(bytes);
            parse_xspf(&stem, &text, &mut b);
        } else if let Ok(lists) = ImportFileReader::read(name, bytes) {
            for list in lists {
                let liked = is_likes_list(&list.name);
                let mut indices = Vec::with_capacity(list.tracks.len());
                for t in list.tracks {
                    let idx = b.intern_track(SourceTrack {
                        title: clean_streaming_title(&t.title),
                        artist: t.artist,
                        album: t.album,
                        duration_secs: t.seconds,
                        isrc: t.isrc,
                        ..Default::default()
                    });
                    if liked {
                        b.bundle.annotations.push(SourceAnnotation {
                            track_idx: idx,
                            starred: true,
                            starred_utc: t.added_utc,
                            ..Default::default()
                        });
                    }
                    indices.push(idx);
                }
                if !indices.is_empty() {
                    b.bundle.playlists.push(SourcePlaylist {
                        source_playlist_id: format!("file-{}", b.bundle.playlists.len()),
                        name: list.name,
                        comment: "Imported playlist file".to_string(),
                        track_indices: indices,
                        ..Default::default()
                    });
                }
            }
        }
        if b.bundle.playlists.len() == lists_before {
            unread.push(name.clone());
        }
    }
    report_unread(&mut b, &unread);

    if b.bundle.tracks.is_empty() {
        return Err(MigrationError::InvalidInput(
            "No tracks found in the dropped playlist files.".to_string(),
        ));
    }
    Ok(b.finish())
}

fn parse_m3u(default_name: &str, text: &str, b: &mut BundleBuilder) {
    let mut pl_name = default_name.to_string();
    let mut pending_meta: Option<(Option<i32>, String, String)> = None;
    let mut indices = Vec::new();

    for raw_line in text.trim_start_matches('\u{feff}').lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#PLAYLIST:") {
            if !rest.trim().is_empty() {
                pl_name = rest.trim().to_string();
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let mut parts = rest.splitn(2, ',');
            let dur = parts
                .next()
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|&d| d > 0.0)
                .map(|d| d.round() as i32);
            let label = parts.next().unwrap_or("").trim();
            let (artist, title) = clean_youtube_track(label, "");
            pending_meta = Some((dur, artist, title));
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let (dur, artist, title) = pending_meta.take().unwrap_or_else(|| {
            let stem = Path::new(line)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(line);
            let (a, t) = clean_youtube_track(stem, "");
            (None, a, t)
        });
        let idx = b.intern_track(SourceTrack {
            file_path: Some(line.to_string()),
            title,
            artist,
            duration_secs: dur,
            ..Default::default()
        });
        indices.push(idx);
    }

    if !indices.is_empty() {
        b.bundle.playlists.push(SourcePlaylist {
            source_playlist_id: format!("m3u-{}", b.bundle.playlists.len()),
            name: pl_name,
            comment: "Imported M3U playlist".to_string(),
            track_indices: indices,
            ..Default::default()
        });
    }
}

fn parse_pls(default_name: &str, text: &str, b: &mut BundleBuilder) {
    let mut files: HashMap<usize, String> = HashMap::new();
    let mut titles: HashMap<usize, String> = HashMap::new();
    let mut lengths: HashMap<usize, i32> = HashMap::new();

    for line in text.trim_start_matches('\u{feff}').lines() {
        let Some((k, v)) = line.trim().split_once('=') else {
            continue;
        };
        let kl = k.trim().to_ascii_lowercase();
        if let Some(n) = kl.strip_prefix("file").and_then(|s| s.parse::<usize>().ok()) {
            files.insert(n, v.trim().to_string());
        } else if let Some(n) = kl.strip_prefix("title").and_then(|s| s.parse::<usize>().ok()) {
            titles.insert(n, v.trim().to_string());
        } else if let Some(n) = kl.strip_prefix("length").and_then(|s| s.parse::<usize>().ok())
            && let Ok(len) = v.trim().parse::<i32>()
            && len > 0
        {
            lengths.insert(n, len);
        }
    }

    let mut keys: Vec<usize> = files.keys().copied().collect();
    keys.sort_unstable();
    let mut indices = Vec::with_capacity(keys.len());
    for n in keys {
        let fp = files.remove(&n).unwrap_or_default();
        let raw_t = titles.remove(&n).unwrap_or_else(|| {
            Path::new(&fp)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&fp)
                .to_string()
        });
        let (artist, title) = clean_youtube_track(&raw_t, "");
        indices.push(b.intern_track(SourceTrack {
            file_path: Some(fp),
            title,
            artist,
            duration_secs: lengths.remove(&n),
            ..Default::default()
        }));
    }
    if !indices.is_empty() {
        b.bundle.playlists.push(SourcePlaylist {
            source_playlist_id: format!("pls-{}", b.bundle.playlists.len()),
            name: default_name.to_string(),
            comment: "Imported PLS playlist".to_string(),
            track_indices: indices,
            ..Default::default()
        });
    }
}

fn parse_xspf(default_name: &str, xml: &str, b: &mut BundleBuilder) {
    let pl_name = xml_tag_text(xml, "title")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_name.to_string());
    let mut indices = Vec::new();
    let mut cursor = 0usize;
    while let Some(ts) = xml[cursor..].find("<track>") {
        let abs = cursor + ts + 7;
        let Some(te) = xml[abs..].find("</track>") else {
            break;
        };
        let block = &xml[abs..abs + te];
        cursor = abs + te + 8;

        let location = xml_tag_text(block, "location");
        let title = xml_tag_text(block, "title").unwrap_or_default();
        let artist = xml_tag_text(block, "creator").unwrap_or_default();
        let album = xml_tag_text(block, "album");
        let dur = xml_tag_text(block, "duration")
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|&ms| ms > 0)
            .map(|ms| (ms / 1000) as i32);
        if title.is_empty() && location.is_none() {
            continue;
        }
        indices.push(b.intern_track(SourceTrack {
            file_path: location,
            title,
            artist,
            album,
            duration_secs: dur,
            ..Default::default()
        }));
    }
    if !indices.is_empty() {
        b.bundle.playlists.push(SourcePlaylist {
            source_playlist_id: format!("xspf-{}", b.bundle.playlists.len()),
            name: pl_name,
            comment: "Imported XSPF playlist".to_string(),
            track_indices: indices,
            ..Default::default()
        });
    }
}

fn xml_tag_text(xml: &str, tag: &str) -> Option<String> {
    let prefix = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut from = 0usize;
    while let Some(rel) = xml[from..].find(&prefix) {
        let pos = from + rel;
        let after = pos + prefix.len();
        let next_ch = xml.as_bytes().get(after).copied();
        if matches!(
            next_ch,
            Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r')
        ) {
            let gt = xml[after..].find('>')?;
            if xml[after..after + gt].ends_with('/') {
                from = after + gt + 1;
                continue;
            }
            let content_start = after + gt + 1;
            let content_end = xml[content_start..].find(&close)?;
            let raw = xml[content_start..content_start + content_end].trim();
            if let Some(cdata) = raw.strip_prefix("<![CDATA[").and_then(|s| s.strip_suffix("]]>")) {
                return Some(cdata.trim().to_string());
            }
            return Some(xml_unescape(raw));
        }
        from = after;
    }
    None
}

fn is_relevant_migration_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".csv")
        || lower.ends_with(".json")
        || lower.ends_with(".jsonl")
        || lower.ends_with(".xml")
        || lower.ends_with(".plist")
        || lower.ends_with(".m3u")
        || lower.ends_with(".m3u8")
        || lower.ends_with(".pls")
        || lower.ends_with(".xspf")
        || lower.ends_with(".txt")
        || lower.ends_with("watch-history.html")
}

/// Safely expands any `.zip` files inside `files` with zip-bomb byte caps, pre-filtering
/// irrelevant binary entries and emitting explicit warnings on truncated or unreadable items.
fn expand_zip_files(
    files: &[(String, Vec<u8>)],
    warnings: &mut Vec<String>,
) -> Result<Vec<(String, Vec<u8>)>, MigrationError> {
    let mut out = Vec::new();
    let mut unpacked_total = 0usize;
    for (name, bytes) in files {
        if name.to_ascii_lowercase().ends_with(".zip") {
            let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
                .map_err(|e| MigrationError::InvalidInput(format!("Could not read ZIP '{name}': {e}")))?;
            let total_entries = archive.len();
            let mut extracted_count = 0usize;
            let mut unreadable_count = 0usize;
            for i in 0..total_entries {
                if extracted_count >= MAX_ZIP_ENTRIES {
                    warnings.push(format!(
                        "ZIP archive '{name}' exceeded the {MAX_ZIP_ENTRIES} music-file entry limit; remaining files were skipped."
                    ));
                    break;
                }
                let Ok(mut entry) = archive.by_index(i) else {
                    unreadable_count += 1;
                    continue;
                };
                if entry.is_dir() {
                    continue;
                }
                let entry_name = match entry.name() {
                    Ok(cow) => cow.into_owned(),
                    Err(_) => {
                        unreadable_count += 1;
                        continue;
                    }
                };
                if entry_name.to_ascii_lowercase().ends_with(".zip") {
                    warnings.push(format!(
                        "'{entry_name}' is another ZIP inside '{name}', so it wasn't read. Unpack '{name}' and drop that ZIP too."
                    ));
                    continue;
                }
                if !is_relevant_migration_file(&entry_name) {
                    continue;
                }
                let mut buf = Vec::new();
                let mut limited = entry
                    .by_ref()
                    .take((MAX_ZIP_UNPACKED - unpacked_total) as u64 + 1);
                if limited.read_to_end(&mut buf).is_ok() {
                    unpacked_total = unpacked_total.saturating_add(buf.len());
                    if unpacked_total > MAX_ZIP_UNPACKED {
                        return Err(MigrationError::InvalidInput(
                            "ZIP archive exceeds the 128 MB unpacked safety limit.".to_string(),
                        ));
                    }
                    extracted_count += 1;
                    out.push((entry_name, buf));
                } else {
                    unreadable_count += 1;
                }
            }
            if unreadable_count > 0 {
                warnings.push(format!(
                    "Skipped {unreadable_count} unreadable or encrypted entries inside '{name}'."
                ));
            }
        } else {
            out.push((name.clone(), bytes.clone()));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_m3u8_pls_xspf_and_itunes_library_xml_cleanly() {
        let m3u = "#EXTM3U\n#PLAYLIST:Late Night Drive\n#EXTINF:251,Radiohead - Everything In Its Right Place\n/music/Radiohead/Kid A/01.flac\n";
        let bundle =
            extract_playlist_files(&[("drive.m3u8".to_string(), m3u.as_bytes().to_vec())]).expect("m3u8");
        assert_eq!(bundle.playlists.len(), 1);
        assert_eq!(bundle.playlists[0].name, "Late Night Drive");
        assert_eq!(bundle.tracks[0].artist, "Radiohead");
        assert_eq!(bundle.tracks[0].duration_secs, Some(251));

        let xspf = r#"<playlist><title>Synth Mix</title><trackList><track><location>file:///music/daft.flac</location><creator>Daft Punk</creator><title>Voyager</title><album>Discovery</album><duration>227000</duration></track></trackList></playlist>"#;
        let xb = extract_playlist_files(&[("mix.xspf".to_string(), xspf.as_bytes().to_vec())]).expect("xspf");
        assert_eq!(xb.playlists[0].name, "Synth Mix");
        assert_eq!(xb.tracks[0].duration_secs, Some(227));

        let itunes_xml = r#"
        <plist><dict>
            <key>Tracks</key><dict>
                <key>101</key><dict>
                    <key>Track ID</key><integer>101</integer>
                    <key>Name</key><string>Idioteque</string>
                    <key>Artist</key><string>Radiohead</string>
                    <key>Album</key><string>Kid A</string>
                    <key>Total Time</key><integer>309000</integer>
                    <key>Rating</key><integer>100</integer>
                    <key>Loved</key><true/>
                    <key>Play Count</key><integer>42</integer>
                    <key>Location</key><string>file://localhost/D:/Music/Radiohead/Kid%20A/08.flac</string>
                </dict>
            </dict>
            <key>Playlists</key><array>
                <dict>
                    <key>Name</key><string>Roadtrip</string>
                    <key>Playlist Items</key><array>
                        <dict><key>Track ID</key><integer>101</integer></dict>
                    </array>
                </dict>
            </array>
        </dict></plist>"#;
        let ab = extract_apple_files(&[("Library.xml".to_string(), itunes_xml.as_bytes().to_vec())])
            .expect("itunes xml");
        assert_eq!(ab.tracks.len(), 1);
        assert_eq!(ab.tracks[0].title, "Idioteque");
        assert_eq!(ab.annotations.len(), 1);
        assert_eq!(ab.annotations[0].rating, 5);
        assert!(ab.annotations[0].starred);
        assert_eq!(ab.annotations[0].play_count, 42);
        assert_eq!(ab.playlists.len(), 1);
        assert_eq!(ab.playlists[0].name, "Roadtrip");
    }

    #[test]
    fn parses_plex_sqlite_readonly_without_custom_collation_errors() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("com.plexapp.plugins.library.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE library_sections (id INTEGER PRIMARY KEY, section_type INTEGER);
             CREATE TABLE section_locations (library_section_id INTEGER, root_path TEXT);
             CREATE TABLE accounts (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE metadata_items (id INTEGER PRIMARY KEY, parent_id INTEGER, metadata_type INTEGER, guid TEXT, title TEXT, duration INTEGER);
             CREATE TABLE media_items (id INTEGER PRIMARY KEY, metadata_item_id INTEGER);
             CREATE TABLE media_parts (id INTEGER PRIMARY KEY, media_item_id INTEGER, file TEXT);
             CREATE TABLE metadata_item_settings (account_id INTEGER, guid TEXT, rating REAL, view_count INTEGER, last_viewed_at TEXT);
             CREATE TABLE play_queue_generators (playlist_id INTEGER, metadata_item_id INTEGER, \"order\" REAL);
             INSERT INTO library_sections VALUES (1, 8);
             INSERT INTO section_locations VALUES (1, '/music');
             INSERT INTO accounts VALUES (1, 'brandon');
             INSERT INTO metadata_items VALUES (10, NULL, 8, 'plex://artist/1', 'Radiohead', NULL);
             INSERT INTO metadata_items VALUES (20, 10, 9, 'plex://album/1', 'Kid A', NULL);
             INSERT INTO metadata_items VALUES (30, 20, 10, 'plex://track/1', 'Idioteque', 309000);
             INSERT INTO metadata_items VALUES (40, NULL, 15, 'plex://pl/1', 'Plex Favs', NULL);
             INSERT INTO media_items VALUES (100, 30);
             INSERT INTO media_parts VALUES (200, 100, '/music/Radiohead/Kid A/08.flac');
             INSERT INTO metadata_item_settings VALUES (1, 'plex://track/1', 10.0, 12, '2026-12-01T00:00:00Z');
             INSERT INTO play_queue_generators VALUES (40, 30, 1.0);",
        )
        .unwrap();
        drop(conn);

        let bundle = plex::from_database(&db.to_string_lossy(), true).expect("plex extract");
        assert_eq!(bundle.tracks.len(), 1);
        assert_eq!(bundle.annotations.len(), 1);
        assert_eq!(bundle.annotations[0].rating, 5);
        assert!(bundle.annotations[0].starred);
        assert_eq!(bundle.annotations[0].play_count, 12);
        assert_eq!(bundle.playlists.len(), 1);
        assert_eq!(bundle.playlists[0].name, "Plex Favs");
        assert!(!dir.path().join("com.plexapp.plugins.library.db-wal").exists());
    }

    #[test]
    fn validates_remote_urls_youtube_hosts_and_blocks_ssrf_metadata_ips() {
        assert!(validate_remote_url("http://192.168.1.10:32400").is_ok());
        assert!(validate_remote_url("https://music.example.com:8096/").is_ok());
        assert!(validate_remote_url("file:///etc/passwd").is_err());
        assert!(validate_remote_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_remote_url("http://metadata.google.internal/computeMetadata/v1/").is_err());
        assert!(validate_remote_url("http://[fe80::1]:8096").is_err());
        assert!(validate_remote_url("http://[fd00:ec2::254]/latest").is_err());
        assert!(validate_remote_url("http://user:pass@192.168.1.10:32400").is_err());

        assert_eq!(
            parse_youtube_playlist_id("https://music.youtube.com/playlist?list=PL1234567890abcdef"),
            Some("PL1234567890abcdef".to_string())
        );
        assert_eq!(
            parse_youtube_playlist_id("https://evil.example.com/playlist?list=PL1234567890abcdef"),
            None
        );
        assert_eq!(
            parse_youtube_playlist_id("https://www.youtube.com/playlist?list=PL../../bad"),
            None
        );
    }

    #[test]
    fn plex_sqlite_preserves_wal_and_integer_epoch_last_viewed_at() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("plex #1.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE library_sections (id INTEGER PRIMARY KEY, section_type INTEGER);
             CREATE TABLE section_locations (library_section_id INTEGER, root_path TEXT);
             CREATE TABLE accounts (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE metadata_items (id INTEGER PRIMARY KEY, parent_id INTEGER, metadata_type INTEGER, guid TEXT, title TEXT, duration INTEGER);
             CREATE TABLE media_items (id INTEGER PRIMARY KEY, metadata_item_id INTEGER);
             CREATE TABLE media_parts (id INTEGER PRIMARY KEY, media_item_id INTEGER, file TEXT);
             CREATE TABLE metadata_item_settings (account_id INTEGER, guid TEXT, rating REAL, view_count INTEGER, last_viewed_at INTEGER);
             CREATE TABLE play_queue_generators (playlist_id INTEGER, metadata_item_id INTEGER, \"order\" REAL);
             INSERT INTO library_sections VALUES (1, 8);
             INSERT INTO accounts VALUES (1, 'alice');
             INSERT INTO metadata_items VALUES (10, NULL, 8, 'plex://artist/1', 'Burial', NULL);
             INSERT INTO metadata_items VALUES (20, 10, 9, 'plex://album/1', 'Untrue', NULL);
             INSERT INTO metadata_items VALUES (30, 20, 10, 'plex://track/1', 'Archangel', 238000);
             INSERT INTO media_items VALUES (100, 30);
             INSERT INTO media_parts VALUES (200, 100, '/music/Burial/Untrue/02 Archangel.flac');
             INSERT INTO metadata_item_settings VALUES (1, 'plex://track/1', 10.0, 27, 1733011200);",
        )
        .unwrap();
        // Keep `conn` open so the live -wal holds uncommitted checkpointed frames!
        let bundle = plex::from_database(&db.to_string_lossy(), true).expect("plex wal extract");
        assert_eq!(bundle.tracks.len(), 1);
        assert_eq!(bundle.annotations.len(), 1);
        assert_eq!(bundle.annotations[0].play_count, 27);
        assert_eq!(bundle.annotations[0].rating, 5);
        assert!(
            bundle.annotations[0]
                .last_played_utc
                .as_deref()
                .unwrap_or("")
                .starts_with("2024-12-01")
        );
        drop(conn);
    }

    #[test]
    fn apple_xml_skips_master_before_name_and_folders_and_unescapes_safely() {
        assert_eq!(
            xml_unescape("Rock &amp; Roll &apos;99 &#x21; &amp;lt;tag&amp;gt;"),
            "Rock & Roll '99 ! &lt;tag&gt;"
        );

        let itunes_xml = r#"
        <plist><dict>
            <key>Tracks</key><dict>
                <key>1</key><dict>
                    <key>Track ID</key><integer>1</integer>
                    <key>Name</key><string>A &amp; B &apos;Live&apos;</string>
                    <key>Artist</key><string>Band</string>
                </dict>
            </dict>
            <key>Playlists</key><array>
                <dict>
                    <key>Master</key><true/>
                    <key>Name</key><string>Library</string>
                    <key>Playlist Items</key><array><dict><key>Track ID</key><integer>1</integer></dict></array>
                </dict>
                <dict>
                    <key>Folder</key><true/>
                    <key>Name</key><string>Folder Wrapper</string>
                    <key>Playlist Items</key><array><dict><key>Track ID</key><integer>1</integer></dict></array>
                </dict>
                <dict>
                    <key>Name</key><string>Real Mix</string>
                    <key>Playlist Items</key><array><dict><key>Track ID</key><integer>1</integer></dict></array>
                </dict>
            </array>
        </dict></plist>"#;
        let bundle = extract_apple_files(&[("Library.xml".to_string(), itunes_xml.as_bytes().to_vec())])
            .expect("apple xml");
        assert_eq!(bundle.tracks[0].title, "A & B 'Live'");
        assert_eq!(bundle.playlists.len(), 1);
        assert_eq!(bundle.playlists[0].name, "Real Mix");
    }

    #[test]
    fn youtube_takeout_non_english_and_timestamped_scrobble_csv_work() {
        let takeout = r#"[
            {"header":"YouTube Music","title":"Regardé Daft Punk - Voyager","subtitles":[{"name":"Daft Punk - Topic"}],"time":"2026-11-01T12:00:00Z"},
            {"header":"YouTube Music","title":"Idioteque","subtitles":[{"name":"Radiohead - Topic"}],"time":"2026-11-02T12:00:00Z"}
        ]"#;
        let yb = extract_youtube_files(&[("watch-history.json".to_string(), takeout.as_bytes().to_vec())])
            .expect("takeout");
        assert_eq!(yb.tracks.len(), 2);
        assert_eq!(yb.play_events.len(), 2);

        let scrobble_csv = "artist,album,track,uts\nRadiohead,Kid A,Idioteque,1733011200\nRadiohead,Kid A,Idioteque,1733097600\n";
        let lb = extract_scrobble_export_files(
            &[("scrobbles.csv".to_string(), scrobble_csv.as_bytes().to_vec())],
            SourceKind::LastFm,
        )
        .expect("scrobble csv");
        assert_eq!(lb.play_events.len(), 2);
        assert_eq!(lb.annotations.len(), 1);
        assert_eq!(lb.annotations[0].play_count, 2);
    }

    #[test]
    fn sqlite_snapshot_rejects_non_sqlite_header_and_multiline_csv_and_nested_apple_dict() {
        // Non-SQLite file must fail header validation before copy.
        let dir = tempfile::tempdir().unwrap();
        let fake_db = dir.path().join("not-sqlite.db");
        std::fs::write(&fake_db, b"this is definitely not a sqlite header").unwrap();
        let err = open_sqlite_readonly(&fake_db.to_string_lossy())
            .err()
            .expect("must reject");
        assert!(err.to_string().contains("SQLite"));

        // Nested <dict> inside a track entry in Apple Library.xml must not misalign tracks.
        let nested_xml = r#"
        <plist><dict>
            <key>Tracks</key><dict>
                <key>1</key><dict>
                    <key>Track ID</key><integer>1</integer>
                    <key>ExtraMeta</key><dict><key>Note</key><string>Nested</string></dict>
                    <key>Name</key><string>Track One</string>
                    <key>Artist</key><string>Artist One</string>
                </dict>
                <key>2</key><dict>
                    <key>Track ID</key><integer>2</integer>
                    <key>Name</key><string>Track Two</string>
                    <key>Artist</key><string>Artist Two</string>
                </dict>
            </dict>
        </dict></plist>"#;
        let ab = extract_apple_files(&[("Library.xml".to_string(), nested_xml.as_bytes().to_vec())])
            .expect("nested apple xml");
        assert_eq!(ab.tracks.len(), 2);
        assert_eq!(ab.tracks[0].title, "Track One");
        assert_eq!(ab.tracks[1].title, "Track Two");

        // Quoted multiline field in scrobble CSV must stay a single record.
        let multiline_csv =
            "artist,album,track,uts\nRadiohead,\"Kid A\nCollector Edition\",Idioteque,1733011200\n";
        let ml = extract_scrobble_export_files(
            &[("scrobbles.csv".to_string(), multiline_csv.as_bytes().to_vec())],
            SourceKind::LastFm,
        )
        .expect("multiline scrobble csv");
        assert_eq!(ml.tracks.len(), 1);
        assert_eq!(ml.play_events.len(), 1);
        assert_eq!(ml.tracks[0].album.as_deref(), Some("Kid A\nCollector Edition"));
    }
}

#[cfg(test)]
mod export_tests;
#[cfg(test)]
mod server_tests;
