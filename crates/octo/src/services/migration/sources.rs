//! Read-only extractors and live connection probes for all 10 universal migration source families:
//! - Self-hosted servers: Navidrome, Plex / Plexamp (SQLite RO + live API), Jellyfin / Emby
//!   (live API + SQLite RO), OpenSubsonic (Subsonic / Airsonic / Gonic live REST)
//! - Streaming platforms: YouTube / YouTube Music (playlist URL + Google Takeout ZIP/CSV/JSON),
//!   Apple Music / iTunes (`Library.xml` plist + Privacy ZIP/CSV), Spotify (Privacy ZIP +
//!   StreamingHistory + CSV + public URL), TIDAL & Qobuz (TuneMyMusic / Soundiiz CSV/JSON)
//! - History & files: Last.fm & ListenBrainz (keyless live API + offline export), batch
//!   M3U / M3U8 / PLS / XSPF / CSV / TXT playlists.

use std::collections::HashMap;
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

use super::model::{
    AnnotationKind, ConnectionProbeRequest, ConnectionProbeResponse, DetectedSourcePath, MigrationBundle,
    SourceAnnotation, SourceFilePayload, SourceKind, SourcePlayEvent, SourcePlaylist, SourceRadio,
    SourceTrack, UniversalInspectRequest,
};
use super::normalizer::{clean_streaming_title, clean_youtube_track, normalize_file_path};
use super::reader::MigrationError;
use crate::services::imports::{ImportFileReader, SpotifyLinkReader};

const MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;
const MAX_ZIP_UNPACKED: usize = 128 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 2_000;
const MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_API_PAGES: usize = 500;
const MAX_API_TRACKS: usize = 500_000;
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
    reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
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
        return Err(MigrationError::OpenFailed(format!(
            "Could not find database file at '{trimmed}'."
        )));
    }
    let meta = std::fs::metadata(p)
        .map_err(|e| MigrationError::OpenFailed(format!("Could not inspect '{trimmed}': {e}")))?;
    if meta.len() > MAX_SQLITE_SNAPSHOT_BYTES {
        return Err(MigrationError::InvalidInput(format!(
            "Database file '{trimmed}' exceeds the 2 GiB safety limit."
        )));
    }
    let mut header = [0u8; 16];
    std::fs::File::open(p)
        .and_then(|mut f| f.read_exact(&mut header))
        .map_err(|_| {
            MigrationError::OpenFailed(format!("'{trimmed}' is not a valid SQLite database file."))
        })?;
    if &header != SQLITE_MAGIC {
        return Err(MigrationError::InvalidInput(format!(
            "'{trimmed}' does not have a valid SQLite database header."
        )));
    }

    let dir = tempfile::tempdir()
        .map_err(|e| MigrationError::Failed(format!("Could not create temp snapshot directory: {e}")))?;
    let copy_db = dir.path().join("source.db");
    std::fs::copy(p, &copy_db)
        .map_err(|e| MigrationError::OpenFailed(format!("Could not snapshot '{trimmed}' read-only: {e}")))?;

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
    .map_err(|e| MigrationError::OpenFailed(format!("Could not open '{trimmed}' read-only: {e}")))?;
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
    let conn = match open_sqlite_readonly(db_path) {
        Ok(c) => c,
        Err(e) => return probe_err(e.to_string()),
    };
    let has_base: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('TypedBaseItems','BaseItems')",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        > 0;
    if !has_base {
        return probe_err(format!(
            "File does not appear to be a {} library database.",
            kind.display_name()
        ));
    }
    ConnectionProbeResponse {
        ok: true,
        summary: format!("{} database verified read-only.", kind.display_name()),
        server_name: Some(kind.display_name().to_string()),
        version: None,
        detected_users: Vec::new(),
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
    let info_resp = client
        .get(format!("{base}/System/Info"))
        .header("X-Emby-Token", tok)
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
        .header("X-Emby-Token", tok)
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

fn subsonic_auth_params(user: &str, pass: &str) -> Vec<(String, String)> {
    let salt = format!("{:012x}", rand::random::<u64>());
    let mut hasher = md5::Md5::new();
    hasher.update(format!("{pass}{salt}").as_bytes());
    let token = hex::encode(hasher.finalize());
    vec![
        ("u".to_string(), user.to_string()),
        ("t".to_string(), token),
        ("s".to_string(), salt),
        ("v".to_string(), "1.16.1".to_string()),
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
                tokio::task::spawn_blocking(move || extract_plex_sqlite(&db, high_love))
                    .await
                    .map_err(|e| MigrationError::Failed(format!("Plex extraction failed: {e}")))?
            } else {
                extract_plex_api(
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
                tokio::task::spawn_blocking(move || extract_jellyfin_sqlite(&db, kind))
                    .await
                    .map_err(|e| MigrationError::Failed(format!("Database extraction failed: {e}")))?
            } else {
                extract_jellyfin_api(
                    req.server_url.as_deref().unwrap_or(""),
                    req.api_token.as_deref().unwrap_or(""),
                    kind,
                )
                .await
            }
        }
        SourceKind::OpenSubsonic => {
            extract_opensubsonic_api(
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
                extract_listenbrainz_live(req.username.as_deref().unwrap_or("")).await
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
            return idx;
        }
        let idx = self.bundle.tracks.len();
        track.local_idx = idx;
        self.track_dedup.insert(key, idx);
        self.bundle.tracks.push(track);
        idx
    }

    fn finish(self) -> MigrationBundle {
        self.bundle
    }
}

// -----------------------------------------------------------------------------
// 1. Plex / Plexamp (SQLite Read-Only + Live X-Plex-Token API)
// -----------------------------------------------------------------------------

fn extract_plex_sqlite(db_path: &str, high_ratings_loved: bool) -> Result<MigrationBundle, MigrationError> {
    let conn = open_sqlite_readonly(db_path)?;
    let mut b = BundleBuilder::new(SourceKind::Plex, format!("Plex DB ({db_path})"));
    if conn.had_wal {
        b.bundle.warnings.push(
            "Plex database had an active -wal file; Octo snapshotted both the DB and WAL together read-only."
                .to_string(),
        );
    }

    // Read music library root paths for Pass 1 prefix stripping.
    if let Ok(mut stmt) = conn.prepare(
        "SELECT sl.root_path FROM section_locations sl
         JOIN library_sections ls ON ls.id = sl.library_section_id
         WHERE ls.section_type = 8",
    ) && let Ok(iter) = stmt.query_map([], |r| r.get::<_, String>(0))
    {
        for root in iter.flatten() {
            if !root.trim().is_empty() {
                b.bundle.source_roots.push(root);
            }
        }
    }

    // Accounts map (account_id -> username)
    let mut acct_names: HashMap<i64, String> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT id, name FROM accounts")
        && let Ok(iter) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))
    {
        for (id, name_opt) in iter.flatten() {
            if let Some(name) = name_opt.filter(|s| !s.trim().is_empty()) {
                acct_names.insert(id, name.clone());
                b.bundle.source_users.push(name);
            }
        }
    }

    // Avoid ORDER BY on columns with Plex's custom `natural_sort` collation.
    let mut plex_id_to_idx: HashMap<i64, usize> = HashMap::new();
    let mut guid_to_idx: HashMap<String, usize> = HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT t.id, t.guid, t.title, COALESCE(ar.title, ''), COALESCE(al.title, ''),
                        t.duration, mp.file
                 FROM metadata_items t
                 LEFT JOIN metadata_items al ON al.id = t.parent_id
                 LEFT JOIN metadata_items ar ON ar.id = al.parent_id
                 LEFT JOIN media_items mi ON mi.metadata_item_id = t.id
                 LEFT JOIN media_parts mp ON mp.media_item_id = mi.id
                 WHERE t.metadata_type = 10",
            )
            .map_err(|e| MigrationError::Failed(format!("Could not read Plex tracks: {e}")))?;
        let iter = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            })
            .map_err(|e| MigrationError::Failed(format!("Could not query Plex tracks: {e}")))?;
        for row in iter.flatten() {
            let (plex_id, guid, title, artist, album, dur_ms, file_path) = row;
            let dur_secs = dur_ms.filter(|&ms| ms > 0).map(|ms| (ms / 1000) as i32);
            let idx = b.intern_track(SourceTrack {
                source_id: Some(plex_id.to_string()),
                file_path,
                title,
                artist,
                album: if album.is_empty() { None } else { Some(album) },
                duration_secs: dur_secs,
                ..Default::default()
            });
            plex_id_to_idx.insert(plex_id, idx);
            if let Some(g) = guid.filter(|s| !s.is_empty()) {
                guid_to_idx.insert(g, idx);
            }
        }
    }

    // Per-account ratings & view counts from `metadata_item_settings`.
    // Plex stores `last_viewed_at` as Unix epoch INTEGER on newer versions and TEXT on older ones.
    if let Ok(mut stmt) = conn.prepare(
        "SELECT account_id, guid, rating, view_count, last_viewed_at
         FROM metadata_item_settings
         WHERE (rating IS NOT NULL AND rating > 0) OR (view_count IS NOT NULL AND view_count > 0)",
    ) && let Ok(iter) = stmt.query_map([], |r| {
        let last_viewed = match r.get_ref(4)? {
            rusqlite::types::ValueRef::Integer(ts) if ts > 0 => {
                chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0).map(|dt| dt.to_rfc3339())
            }
            rusqlite::types::ValueRef::Real(ts) if ts > 0.0 => {
                chrono::DateTime::<chrono::Utc>::from_timestamp(ts as i64, 0).map(|dt| dt.to_rfc3339())
            }
            rusqlite::types::ValueRef::Text(bytes) => {
                let s = String::from_utf8_lossy(bytes).trim().to_string();
                if s.is_empty() { None } else { Some(s) }
            }
            _ => None,
        };
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<f64>>(2)?,
            r.get::<_, Option<i64>>(3)?,
            last_viewed,
        ))
    }) {
        let mut decode_errors = 0usize;
        for row_res in iter {
            let Ok((acct_id, guid, rating_opt, views_opt, last_viewed)) = row_res else {
                decode_errors += 1;
                continue;
            };
            let Some(&track_idx) = guid_to_idx.get(&guid) else {
                continue;
            };
            let rating = rating_opt
                .filter(|&v| v > 0.0)
                .map(|v| ((v / 2.0).round() as i32).clamp(1, 5))
                .unwrap_or(0);
            let starred = high_ratings_loved && rating_opt.is_some_and(|v| v >= 9.0);
            let play_count = views_opt.unwrap_or(0).max(0);
            if rating > 0 || starred || play_count > 0 {
                b.bundle.annotations.push(SourceAnnotation {
                    username: acct_names.get(&acct_id).cloned(),
                    track_idx,
                    starred,
                    starred_utc: if starred { last_viewed.clone() } else { None },
                    rating,
                    play_count,
                    last_played_utc: last_viewed,
                    kind: AnnotationKind::Song,
                });
            }
        }
        if decode_errors > 0 {
            b.bundle.warnings.push(format!(
                "Skipped {decode_errors} Plex rating/play rows with unexpected column types."
            ));
        }
    }

    // Manual audio playlists from `metadata_items` (type 15) + `play_queue_generators`.
    if let Ok(mut pl_stmt) = conn.prepare("SELECT id, title FROM metadata_items WHERE metadata_type = 15")
        && let Ok(pls) = pl_stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))
    {
        for (pl_id, pl_name_opt) in pls.flatten() {
            let pl_name = pl_name_opt.unwrap_or_else(|| format!("Plex Playlist {pl_id}"));
            let mut items: Vec<(f64, usize)> = Vec::new();
            if let Ok(mut item_stmt) = conn.prepare(
                "SELECT metadata_item_id, \"order\" FROM play_queue_generators WHERE playlist_id = ?1",
            ) && let Ok(rows) = item_stmt.query_map([pl_id], |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?,
                    r.get::<_, Option<f64>>(1)?.unwrap_or(0.0),
                ))
            }) {
                for (item_id_opt, ord) in rows.flatten() {
                    if let Some(item_id) = item_id_opt
                        && let Some(&tidx) = plex_id_to_idx.get(&item_id)
                    {
                        items.push((ord, tidx));
                    }
                }
            }
            if !items.is_empty() {
                items.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                b.bundle.playlists.push(SourcePlaylist {
                    source_playlist_id: format!("plex-{pl_id}"),
                    owner_username: None,
                    name: pl_name,
                    comment: "Imported from Plex".to_string(),
                    public: false,
                    smart_rules: None,
                    track_indices: items.into_iter().map(|(_, idx)| idx).collect(),
                });
            }
        }
    }

    Ok(b.finish())
}

async fn extract_plex_api(
    url: &str,
    token: &str,
    high_ratings_loved: bool,
) -> Result<MigrationBundle, MigrationError> {
    let base = validate_remote_url(url)?;
    let tok = token.trim();
    if tok.is_empty() {
        return Err(MigrationError::InvalidInput(
            "Enter your Plex URL and X-Plex-Token, or switch to Plex Database file mode.".to_string(),
        ));
    }
    let client = build_http_client()?;
    let mut b = BundleBuilder::new(SourceKind::Plex, format!("Plex Server ({base})"));
    let mut key_to_idx: HashMap<String, usize> = HashMap::new();

    let sec_resp = client
        .get(format!("{base}/library/sections"))
        .header("Accept", "application/json")
        .header("X-Plex-Token", tok)
        .send()
        .await
        .map_err(|e| MigrationError::OpenFailed(format!("Could not reach Plex: {e}")))?;
    let sec_val = read_capped_json(sec_resp).await?;

    let dirs = sec_val
        .get("MediaContainer")
        .and_then(|mc| mc.get("Directory"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for dir in dirs {
        if dir.get("type").and_then(Value::as_str) != Some("artist") {
            continue;
        }
        let Some(sec_key) = dir.get("key").and_then(Value::as_str) else {
            continue;
        };
        let mut start = 0usize;
        let page = 1000usize;
        let mut pages_fetched = 0usize;
        loop {
            if pages_fetched >= MAX_API_PAGES || b.bundle.tracks.len() >= MAX_API_TRACKS {
                b.bundle
                    .warnings
                    .push("Stopped Plex track fetch after reaching safety pagination cap.".to_string());
                break;
            }
            pages_fetched += 1;
            let page_resp = client
                .get(format!(
                    "{base}/library/sections/{sec_key}/all?type=10&X-Plex-Container-Start={start}&X-Plex-Container-Size={page}"
                ))
                .header("Accept", "application/json")
                .header("X-Plex-Token", tok)
                .send()
                .await
                .map_err(|e| MigrationError::Failed(format!("Plex track fetch failed: {e}")))?;
            let page_val = read_capped_json(page_resp).await.unwrap_or_default();
            let items = page_val
                .get("MediaContainer")
                .and_then(|mc| mc.get("Metadata"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let count = items.len();
            if count == 0 {
                break;
            }
            for item in items {
                let rating_key = item.get("ratingKey").and_then(Value::as_str).map(str::to_string);
                let title = item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let artist = item
                    .get("originalTitle")
                    .or_else(|| item.get("grandparentTitle"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let album = item
                    .get("parentTitle")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let dur = item
                    .get("duration")
                    .and_then(Value::as_i64)
                    .filter(|&ms| ms > 0)
                    .map(|ms| (ms / 1000) as i32);
                let file_path = item
                    .get("Media")
                    .and_then(Value::as_array)
                    .and_then(|m| m.first())
                    .and_then(|m| m.get("Part"))
                    .and_then(Value::as_array)
                    .and_then(|p| p.first())
                    .and_then(|p| p.get("file"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let idx = b.intern_track(SourceTrack {
                    source_id: rating_key.clone(),
                    file_path,
                    title,
                    artist,
                    album,
                    duration_secs: dur,
                    ..Default::default()
                });
                if let Some(rk) = rating_key {
                    key_to_idx.insert(rk, idx);
                }
                let raw_rating = item.get("userRating").and_then(Value::as_f64);
                let rating = raw_rating
                    .filter(|&r| r > 0.0)
                    .map(|r| ((r / 2.0).round() as i32).clamp(1, 5))
                    .unwrap_or(0);
                let starred = high_ratings_loved && raw_rating.is_some_and(|r| r >= 9.0);
                let views = item.get("viewCount").and_then(Value::as_i64).unwrap_or(0);
                if rating > 0 || starred || views > 0 {
                    b.bundle.annotations.push(SourceAnnotation {
                        username: None,
                        track_idx: idx,
                        starred,
                        starred_utc: None,
                        rating,
                        play_count: views,
                        last_played_utc: None,
                        kind: AnnotationKind::Song,
                    });
                }
            }
            if count < page {
                break;
            }
            start += page;
        }
    }

    // Audio playlists (paginated so playlists > 1,000 tracks stay complete)
    if let Ok(pl_resp) = client
        .get(format!("{base}/playlists?playlistType=audio"))
        .header("Accept", "application/json")
        .header("X-Plex-Token", tok)
        .send()
        .await
        && let Ok(pl_val) = read_capped_json(pl_resp).await
        && let Some(arr) = pl_val
            .get("MediaContainer")
            .and_then(|mc| mc.get("Metadata"))
            .and_then(Value::as_array)
    {
        for pl in arr {
            let Some(rk) = pl.get("ratingKey").and_then(Value::as_str) else {
                continue;
            };
            let pl_name = pl.get("title").and_then(Value::as_str).unwrap_or("Plex Playlist");
            let mut indices = Vec::new();
            let mut pstart = 0usize;
            let psize = 1000usize;
            for _ in 0..MAX_API_PAGES {
                let Ok(ir) = client
                    .get(format!(
                        "{base}/playlists/{rk}/items?X-Plex-Container-Start={pstart}&X-Plex-Container-Size={psize}"
                    ))
                    .header("Accept", "application/json")
                    .header("X-Plex-Token", tok)
                    .send()
                    .await
                else {
                    break;
                };
                let Ok(iv) = read_capped_json(ir).await else {
                    break;
                };
                let tracks = iv
                    .get("MediaContainer")
                    .and_then(|mc| mc.get("Metadata"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let batch_len = tracks.len();
                if batch_len == 0 {
                    break;
                }
                for t in tracks {
                    if let Some(trk) = t.get("ratingKey").and_then(Value::as_str)
                        && let Some(&idx) = key_to_idx.get(trk)
                    {
                        indices.push(idx);
                    }
                }
                if batch_len < psize {
                    break;
                }
                pstart += batch_len;
            }
            if !indices.is_empty() {
                b.bundle.playlists.push(SourcePlaylist {
                    source_playlist_id: format!("plex-{rk}"),
                    owner_username: None,
                    name: pl_name.to_string(),
                    comment: "Imported from Plex".to_string(),
                    public: false,
                    smart_rules: None,
                    track_indices: indices,
                });
            }
        }
    }

    Ok(b.finish())
}

// -----------------------------------------------------------------------------
// 2. Jellyfin / Emby (Live API Key REST + SQLite RO fallback)
// -----------------------------------------------------------------------------

async fn extract_jellyfin_api(
    url: &str,
    token: &str,
    kind: SourceKind,
) -> Result<MigrationBundle, MigrationError> {
    let base = validate_remote_url(url)?;
    let tok = token.trim();
    if tok.is_empty() {
        return Err(MigrationError::InvalidInput(format!(
            "Enter your {} server URL and API key.",
            kind.display_name()
        )));
    }
    let client = build_http_client()?;
    let mut b = BundleBuilder::new(kind, format!("{} ({base})", kind.display_name()));

    let users_resp = client
        .get(format!("{base}/Users"))
        .header("X-Emby-Token", tok)
        .send()
        .await
        .map_err(|e| MigrationError::OpenFailed(format!("Could not reach {}: {e}", kind.display_name())))?;
    let users_val = read_capped_json(users_resp).await?;

    let users = users_val.as_array().cloned().unwrap_or_default();
    let mut item_id_to_idx: HashMap<String, usize> = HashMap::new();

    // Fetch the shared audio catalog ONCE; if global /Items is restricted or empty,
    // fall back once to the first user's scoped /Users/{uid}/Items endpoint.
    let first_uid = users.first().and_then(|u| u.get("Id")).and_then(Value::as_str);
    let catalog_endpoints: Vec<String> = match first_uid {
        Some(uid) => vec![format!("{base}/Items"), format!("{base}/Users/{uid}/Items")],
        None => vec![format!("{base}/Items")],
    };
    for endpoint in catalog_endpoints {
        let mut start = 0usize;
        let limit = 1000usize;
        let mut pages_fetched = 0usize;
        let mut fetched_any = false;
        loop {
            if pages_fetched >= MAX_API_PAGES || b.bundle.tracks.len() >= MAX_API_TRACKS {
                b.bundle.warnings.push(format!(
                    "Stopped {} catalog fetch after reaching safety pagination cap.",
                    kind.display_name()
                ));
                break;
            }
            pages_fetched += 1;
            let Ok(resp) = client
                .get(format!(
                    "{endpoint}?IncludeItemTypes=Audio&Recursive=true&Fields=Path,ProviderIds&StartIndex={start}&Limit={limit}"
                ))
                .header("X-Emby-Token", tok)
                .send()
                .await
            else {
                break;
            };
            if !resp.status().is_success() {
                break;
            }
            let Ok(items_val) = read_capped_json(resp).await else {
                break;
            };
            let items = items_val
                .get("Items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let count = items.len();
            if count == 0 {
                break;
            }
            fetched_any = true;
            for item in items {
                let idx = intern_jellyfin_audio(&mut b, &item);
                if let Some(id) = item.get("Id").and_then(Value::as_str) {
                    item_id_to_idx.insert(id.to_string(), idx);
                }
            }
            if count < limit {
                break;
            }
            start += count;
        }
        if fetched_any {
            break;
        }
    }

    for u in &users {
        let Some(uid) = u.get("Id").and_then(Value::as_str) else {
            continue;
        };
        let uname = u
            .get("Name")
            .and_then(Value::as_str)
            .unwrap_or("Listener")
            .to_string();
        b.bundle.source_users.push(uname.clone());

        // Fetch only this user's favorites and played tracks (not the full unplayed catalog).
        let mut seen_user_items = std::collections::HashSet::new();
        for filter in ["IsFavorite", "IsPlayed"] {
            let mut start = 0usize;
            let limit = 1000usize;
            for _ in 0..MAX_API_PAGES {
                let Ok(resp) = client
                    .get(format!(
                        "{base}/Users/{uid}/Items?IncludeItemTypes=Audio&Recursive=true&Filters={filter}&Fields=Path,ProviderIds&EnableUserData=true&StartIndex={start}&Limit={limit}"
                    ))
                    .header("X-Emby-Token", tok)
                    .send()
                    .await
                else {
                    break;
                };
                let Ok(items_val) = read_capped_json(resp).await else {
                    break;
                };
                let items = items_val
                    .get("Items")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let count = items.len();
                if count == 0 {
                    break;
                }
                for item in items {
                    let Some(id) = item.get("Id").and_then(Value::as_str) else {
                        continue;
                    };
                    if !seen_user_items.insert(id.to_string()) {
                        continue;
                    }
                    let idx = match item_id_to_idx.get(id).copied() {
                        Some(existing) => existing,
                        None => {
                            let new_idx = intern_jellyfin_audio(&mut b, &item);
                            item_id_to_idx.insert(id.to_string(), new_idx);
                            new_idx
                        }
                    };
                    if let Some(ud) = item.get("UserData") {
                        let fav = ud.get("IsFavorite").and_then(Value::as_bool).unwrap_or(false);
                        let plays = ud.get("PlayCount").and_then(Value::as_i64).unwrap_or(0);
                        let last = ud
                            .get("LastPlayedDate")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        if fav || plays > 0 {
                            b.bundle.annotations.push(SourceAnnotation {
                                username: Some(uname.clone()),
                                track_idx: idx,
                                starred: fav,
                                starred_utc: if fav { last.clone() } else { None },
                                rating: 0,
                                play_count: plays,
                                last_played_utc: last,
                                kind: AnnotationKind::Song,
                            });
                        }
                    }
                }
                if count < limit {
                    break;
                }
                start += count;
            }
        }

        // User playlists
        if let Ok(pr) = client
            .get(format!(
                "{base}/Users/{uid}/Items?IncludeItemTypes=Playlist&Recursive=true"
            ))
            .header("X-Emby-Token", tok)
            .send()
            .await
            && let Ok(pv) = read_capped_json(pr).await
            && let Some(pls) = pv.get("Items").and_then(Value::as_array)
        {
            for pl in pls {
                let Some(pid) = pl.get("Id").and_then(Value::as_str) else {
                    continue;
                };
                let pname = pl.get("Name").and_then(Value::as_str).unwrap_or("Playlist");
                if let Ok(ir) = client
                    .get(format!("{base}/Playlists/{pid}/Items?UserId={uid}"))
                    .header("X-Emby-Token", tok)
                    .send()
                    .await
                    && let Ok(iv) = read_capped_json(ir).await
                    && let Some(arr) = iv.get("Items").and_then(Value::as_array)
                {
                    let mut indices = Vec::new();
                    for item in arr {
                        if let Some(id) = item.get("Id").and_then(Value::as_str) {
                            let idx = match item_id_to_idx.get(id).copied() {
                                Some(existing) => existing,
                                None => {
                                    let new_idx = intern_jellyfin_audio(&mut b, item);
                                    item_id_to_idx.insert(id.to_string(), new_idx);
                                    new_idx
                                }
                            };
                            indices.push(idx);
                        }
                    }
                    if !indices.is_empty() {
                        b.bundle.playlists.push(SourcePlaylist {
                            source_playlist_id: format!("jf-{pid}"),
                            owner_username: Some(uname.clone()),
                            name: pname.to_string(),
                            comment: format!("Imported from {}", kind.display_name()),
                            public: false,
                            smart_rules: None,
                            track_indices: indices,
                        });
                    }
                }
            }
        }
    }

    Ok(b.finish())
}

fn intern_jellyfin_audio(b: &mut BundleBuilder, item: &Value) -> usize {
    let item_id = item.get("Id").and_then(Value::as_str).map(str::to_string);
    let title = item.get("Name").and_then(Value::as_str).unwrap_or("").to_string();
    let artist = item
        .get("Artists")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .or_else(|| item.get("AlbumArtist").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let album = item.get("Album").and_then(Value::as_str).map(str::to_string);
    let dur = item
        .get("RunTimeTicks")
        .and_then(Value::as_i64)
        .filter(|&t| t > 0)
        .map(|t| (t / 10_000_000) as i32);
    let mbz = item
        .get("ProviderIds")
        .and_then(|p| {
            p.get("MusicBrainzRecording")
                .or_else(|| p.get("MusicBrainzTrack"))
        })
        .and_then(Value::as_str)
        .map(str::to_string);
    let path = item.get("Path").and_then(Value::as_str).map(str::to_string);
    b.intern_track(SourceTrack {
        source_id: item_id,
        file_path: path,
        mbz_recording_id: mbz,
        title,
        artist,
        album,
        duration_secs: dur,
        ..Default::default()
    })
}

fn extract_jellyfin_sqlite(db_path: &str, kind: SourceKind) -> Result<MigrationBundle, MigrationError> {
    let conn = open_sqlite_readonly(db_path)?;
    let mut b = BundleBuilder::new(kind, format!("{} DB ({db_path})", kind.display_name()));
    if conn.had_wal {
        b.bundle.warnings.push(format!(
            "{} database had an active -wal file; Octo snapshotted both the DB and WAL together read-only.",
            kind.display_name()
        ));
    }

    let table = if conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='BaseItems'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        > 0
    {
        "BaseItems"
    } else {
        "TypedBaseItems"
    };

    let sql = format!(
        "SELECT Name, Album, Artists, Path, RunTimeTicks FROM {table}
         WHERE Type LIKE '%Audio%' AND Path IS NOT NULL"
    );
    if let Ok(mut stmt) = conn.prepare(&sql)
        && let Ok(iter) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        })
    {
        for (title, album, artist, path, ticks) in iter.flatten() {
            let dur = ticks.filter(|&t| t > 0).map(|t| (t / 10_000_000) as i32);
            b.intern_track(SourceTrack {
                file_path: path,
                title,
                artist,
                album,
                duration_secs: dur,
                ..Default::default()
            });
        }
    }

    Ok(b.finish())
}

// -----------------------------------------------------------------------------
// 3. Generic OpenSubsonic / Subsonic / Airsonic / Gonic
// -----------------------------------------------------------------------------

async fn extract_opensubsonic_api(
    url: &str,
    user: &str,
    pass: &str,
) -> Result<MigrationBundle, MigrationError> {
    let base = validate_remote_url(url)?;
    let uname = user.trim();
    if uname.is_empty() || pass.is_empty() {
        return Err(MigrationError::InvalidInput(
            "Enter your OpenSubsonic server URL, username, and password.".to_string(),
        ));
    }
    let client = build_http_client()?;
    let mut b = BundleBuilder::new(SourceKind::OpenSubsonic, format!("OpenSubsonic ({base})"));
    b.bundle.source_users.push(uname.to_string());

    // Starred songs
    let st_resp = client
        .get(format!("{base}/rest/getStarred2.view"))
        .query(&subsonic_auth_params(uname, pass))
        .send()
        .await
        .map_err(|e| MigrationError::OpenFailed(format!("Could not reach {base}: {e}")))?;
    let st_val = read_capped_json(st_resp).await.unwrap_or_default();
    if let Some(songs) = st_val
        .pointer("/subsonic-response/starred2/song")
        .and_then(Value::as_array)
    {
        for s in songs {
            let idx = intern_subsonic_song(&mut b, s);
            b.bundle.annotations.push(SourceAnnotation {
                username: Some(uname.to_string()),
                track_idx: idx,
                starred: true,
                starred_utc: s.get("starred").and_then(Value::as_str).map(str::to_string),
                rating: s.get("userRating").and_then(Value::as_i64).unwrap_or(0) as i32,
                play_count: s.get("playCount").and_then(Value::as_i64).unwrap_or(0),
                last_played_utc: s.get("played").and_then(Value::as_str).map(str::to_string),
                kind: AnnotationKind::Song,
            });
        }
    }

    // Starred albums and artists, matched to the library by name when the move runs.
    if let Some(albums) = st_val
        .pointer("/subsonic-response/starred2/album")
        .and_then(Value::as_array)
    {
        for a in albums {
            let title = ["name", "title", "album"]
                .iter()
                .find_map(|key| a.get(*key).and_then(Value::as_str))
                .unwrap_or("")
                .trim()
                .to_string();
            if title.is_empty() {
                continue;
            }
            b.bundle.annotations.push(SourceAnnotation {
                username: Some(uname.to_string()),
                track_idx: 0,
                starred: true,
                starred_utc: a.get("starred").and_then(Value::as_str).map(str::to_string),
                rating: a.get("userRating").and_then(Value::as_i64).unwrap_or(0) as i32,
                play_count: 0,
                last_played_utc: None,
                kind: AnnotationKind::Album {
                    title,
                    album_artist: a
                        .get("artist")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string(),
                    year: a
                        .get("year")
                        .and_then(Value::as_i64)
                        .filter(|year| *year > 0)
                        .and_then(|year| i32::try_from(year).ok()),
                },
            });
        }
    }
    if let Some(artists) = st_val
        .pointer("/subsonic-response/starred2/artist")
        .and_then(Value::as_array)
    {
        for a in artists {
            let Some(name) = a
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            b.bundle.annotations.push(SourceAnnotation {
                username: Some(uname.to_string()),
                track_idx: 0,
                starred: true,
                starred_utc: a.get("starred").and_then(Value::as_str).map(str::to_string),
                rating: a.get("userRating").and_then(Value::as_i64).unwrap_or(0) as i32,
                play_count: 0,
                last_played_utc: None,
                kind: AnnotationKind::Artist {
                    name: name.to_string(),
                },
            });
        }
    }

    // Playlists
    if let Ok(pr) = client
        .get(format!("{base}/rest/getPlaylists.view"))
        .query(&subsonic_auth_params(uname, pass))
        .send()
        .await
        && let Ok(pv) = read_capped_json(pr).await
        && let Some(pls) = pv
            .pointer("/subsonic-response/playlists/playlist")
            .and_then(Value::as_array)
    {
        for pl in pls {
            let Some(pid) = pl.get("id").and_then(Value::as_str) else {
                continue;
            };
            let mut params = subsonic_auth_params(uname, pass);
            params.push(("id".to_string(), pid.to_string()));
            if let Ok(dr) = client
                .get(format!("{base}/rest/getPlaylist.view"))
                .query(&params)
                .send()
                .await
                && let Ok(dv) = read_capped_json(dr).await
                && let Some(entries) = dv
                    .pointer("/subsonic-response/playlist/entry")
                    .and_then(Value::as_array)
            {
                let mut indices = Vec::with_capacity(entries.len());
                for s in entries {
                    indices.push(intern_subsonic_song(&mut b, s));
                }
                b.bundle.playlists.push(SourcePlaylist {
                    source_playlist_id: format!("os-{pid}"),
                    owner_username: Some(uname.to_string()),
                    name: pl
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("Playlist")
                        .to_string(),
                    comment: pl
                        .get("comment")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    public: pl.get("public").and_then(Value::as_bool).unwrap_or(false),
                    smart_rules: None,
                    track_indices: indices,
                });
            }
        }
    }

    // Internet radio stations
    if let Ok(rr) = client
        .get(format!("{base}/rest/getInternetRadioStations.view"))
        .query(&subsonic_auth_params(uname, pass))
        .send()
        .await
        && let Ok(rv) = read_capped_json(rr).await
        && let Some(stations) = rv
            .pointer("/subsonic-response/internetRadioStations/internetRadioStation")
            .and_then(Value::as_array)
    {
        for st in stations {
            if let (Some(name), Some(stream)) = (
                st.get("name").and_then(Value::as_str),
                st.get("streamUrl").and_then(Value::as_str),
            ) {
                b.bundle.radios.push(SourceRadio {
                    name: name.to_string(),
                    stream_url: stream.to_string(),
                    homepage_url: st
                        .get("homePageUrl")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                });
            }
        }
    }

    Ok(b.finish())
}

fn intern_subsonic_song(b: &mut BundleBuilder, s: &Value) -> usize {
    b.intern_track(SourceTrack {
        source_id: s.get("id").and_then(Value::as_str).map(str::to_string),
        file_path: s.get("path").and_then(Value::as_str).map(str::to_string),
        isrc: s
            .get("isrc")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .map(str::to_string),
        mbz_recording_id: s.get("musicBrainzId").and_then(Value::as_str).map(str::to_string),
        title: s.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
        artist: s.get("artist").and_then(Value::as_str).unwrap_or("").to_string(),
        album: s.get("album").and_then(Value::as_str).map(str::to_string),
        duration_secs: s.get("duration").and_then(Value::as_i64).map(|d| d as i32),
        track_number: s.get("track").and_then(Value::as_i64).map(|t| t as i32),
        year: s.get("year").and_then(Value::as_i64).map(|y| y as i32),
        ..Default::default()
    })
}

// -----------------------------------------------------------------------------
// 4. YouTube / YouTube Music (Playlist URL + Google Takeout ZIP/CSV/JSON)
// -----------------------------------------------------------------------------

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
        .map_err(|e| MigrationError::OpenFailed(format!("Could not fetch YouTube playlist: {e}")))?;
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
        owner_username: None,
        name: playlist_title,
        comment: "Imported from YouTube Music with pinned video previews".to_string(),
        public: false,
        smart_rules: None,
        track_indices,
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

fn strip_takeout_watch_prefix(title: &str) -> &str {
    for prefix in [
        "Watched ",
        "Regard\u{00e9} ",
        "Vous avez regard\u{00e9} ",
        "Angesehen: ",
        "Visto ",
        "Has visto ",
        "Assistiu a ",
        "Bekeken: ",
        "\u{8996}\u{8074}\u{3057}\u{307e}\u{3057}\u{305f}: ",
        "\u{c2dc}\u{ccad}\u{d568}: ",
        "\u{041f}\u{0440}\u{043e}\u{0441}\u{043c}\u{043e}\u{0442}\u{0440}\u{0435}\u{043d}\u{043e}: ",
    ] {
        if let Some(rest) = title.strip_prefix(prefix) {
            return rest.trim();
        }
    }
    title.trim()
}

fn extract_youtube_files(files: &[(String, Vec<u8>)]) -> Result<MigrationBundle, MigrationError> {
    let mut b = BundleBuilder::new(SourceKind::YoutubeMusic, "YouTube Music Export");
    let mut expanded = expand_zip_files(files, &mut b.bundle.warnings)?;
    if expanded.is_empty() {
        expanded = files.to_vec();
    }

    for (name, bytes) in &expanded {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with("watch-history.json") {
            if let Ok(Value::Array(arr)) = serde_json::from_slice::<Value>(bytes) {
                for entry in arr {
                    let header = entry.get("header").and_then(Value::as_str).unwrap_or("");
                    let sub_name = entry
                        .pointer("/subtitles/0/name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !header.eq_ignore_ascii_case("YouTube Music") && !sub_name.ends_with(" - Topic") {
                        continue;
                    }
                    let raw_title_full = entry.get("title").and_then(Value::as_str).unwrap_or("");
                    let raw_title = strip_takeout_watch_prefix(raw_title_full);
                    let (artist, title) = clean_youtube_track(raw_title, sub_name);
                    if title.is_empty() {
                        continue;
                    }
                    let idx = b.intern_track(SourceTrack {
                        title,
                        artist,
                        ..Default::default()
                    });
                    if let Some(ts) = entry.get("time").and_then(Value::as_str) {
                        b.bundle.play_events.push(SourcePlayEvent {
                            username: None,
                            track_idx: idx,
                            played_utc: ts.to_string(),
                        });
                    }
                }
            }
        } else if (lower.ends_with(".csv") || lower.ends_with(".txt") || lower.ends_with(".json"))
            && let Ok(lists) = ImportFileReader::read(name, bytes)
        {
            let is_likes = lower.contains("library-songs") || lower.contains("liked");
            for list in lists {
                let mut indices = Vec::with_capacity(list.tracks.len());
                for t in list.tracks {
                    let (artist, title) = clean_youtube_track(&t.title, &t.artist);
                    let idx = b.intern_track(SourceTrack {
                        title,
                        artist,
                        album: t.album,
                        duration_secs: t.seconds,
                        isrc: t.isrc,
                        ..Default::default()
                    });
                    if is_likes {
                        b.bundle.annotations.push(SourceAnnotation {
                            username: None,
                            track_idx: idx,
                            starred: true,
                            starred_utc: None,
                            rating: 0,
                            play_count: 0,
                            last_played_utc: None,
                            kind: AnnotationKind::Song,
                        });
                    }
                    indices.push(idx);
                }
                if !indices.is_empty() {
                    b.bundle.playlists.push(SourcePlaylist {
                        source_playlist_id: format!("ytfile-{}", b.bundle.playlists.len()),
                        owner_username: None,
                        name: list.name,
                        comment: "Imported from YouTube Music export".to_string(),
                        public: false,
                        smart_rules: None,
                        track_indices: indices,
                    });
                }
            }
        }
    }

    if b.bundle.tracks.is_empty() {
        return Err(MigrationError::InvalidInput(
            "No YouTube Music tracks found in the uploaded files. Drop a TuneMyMusic CSV, music-library-songs.csv, or watch-history.json.".to_string(),
        ));
    }
    Ok(b.finish())
}

// -----------------------------------------------------------------------------
// 5. Apple Music / iTunes (`Library.xml` plist + Privacy ZIP/CSV)
// -----------------------------------------------------------------------------

fn extract_apple_files(files: &[(String, Vec<u8>)]) -> Result<MigrationBundle, MigrationError> {
    let mut b = BundleBuilder::new(SourceKind::AppleMusic, "Apple Music / iTunes Export");
    let expanded = expand_zip_files(files, &mut b.bundle.warnings)?;

    for (name, bytes) in &expanded {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".xml") || lower.ends_with(".plist") {
            let text = String::from_utf8_lossy(bytes);
            parse_itunes_library_xml(&text, &mut b);
        } else if (lower.ends_with(".csv") || lower.ends_with(".txt") || lower.ends_with(".json"))
            && let Ok(lists) = ImportFileReader::read(name, bytes)
        {
            for list in lists {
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
                    indices.push(idx);
                }
                if !indices.is_empty() {
                    b.bundle.playlists.push(SourcePlaylist {
                        source_playlist_id: format!("am-{}", b.bundle.playlists.len()),
                        owner_username: None,
                        name: list.name,
                        comment: "Imported from Apple Music".to_string(),
                        public: false,
                        smart_rules: None,
                        track_indices: indices,
                    });
                }
            }
        }
    }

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
                let play_date = plist_val(block, "Play Date UTC");
                if rating > 0 || loved || play_count > 0 {
                    b.bundle.annotations.push(SourceAnnotation {
                        username: None,
                        track_idx: idx,
                        starred: loved,
                        starred_utc: if loved { play_date.clone() } else { None },
                        rating,
                        play_count,
                        last_played_utc: play_date,
                        kind: AnnotationKind::Song,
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
                let mut tc = 0usize;
                while let Some(tp) = block[tc..].find("<key>Track ID</key>") {
                    let slice = &block[tc + tp..];
                    if let Some(tid) = plist_val(slice, "Track ID")
                        && let Some(&idx) = track_id_map.get(&tid)
                    {
                        indices.push(idx);
                    }
                    tc += tp + 19;
                }
                if !indices.is_empty() {
                    b.bundle.playlists.push(SourcePlaylist {
                        source_playlist_id: format!("itunes-{}", b.bundle.playlists.len()),
                        owner_username: None,
                        name: pl_name,
                        comment: "Imported from Apple Music / iTunes".to_string(),
                        public: false,
                        smart_rules: None,
                        track_indices: indices,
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

// -----------------------------------------------------------------------------
// 6. Spotify / TIDAL / Qobuz / TuneMyMusic / Soundiiz
// -----------------------------------------------------------------------------

fn extract_spotify_or_csv_files(
    files: &[(String, Vec<u8>)],
    kind: SourceKind,
) -> Result<MigrationBundle, MigrationError> {
    let mut b = BundleBuilder::new(kind, format!("{} Export", kind.display_name()));
    let expanded = expand_zip_files(files, &mut b.bundle.warnings)?;

    for (name, bytes) in &expanded {
        let lower = name.to_ascii_lowercase();
        // Spotify StreamingHistory_music_*.json or Streaming_History_Audio_*.json
        if (lower.contains("streaminghistory") || lower.contains("streaming_history_audio"))
            && lower.ends_with(".json")
        {
            if let Ok(Value::Array(arr)) = serde_json::from_slice::<Value>(bytes) {
                for ev in arr {
                    let ms = ev
                        .get("msPlayed")
                        .or_else(|| ev.get("ms_played"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    if ms < 30_000 {
                        continue;
                    }
                    let title = ev
                        .get("trackName")
                        .or_else(|| ev.get("master_metadata_track_name"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let artist = ev
                        .get("artistName")
                        .or_else(|| ev.get("master_metadata_album_artist_name"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if title.is_empty() || artist.is_empty() {
                        continue;
                    }
                    let album = ev
                        .get("master_metadata_album_album_name")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let ts = ev
                        .get("endTime")
                        .or_else(|| ev.get("ts"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let idx = b.intern_track(SourceTrack {
                        title,
                        artist,
                        album,
                        ..Default::default()
                    });
                    if !ts.is_empty() {
                        b.bundle.play_events.push(SourcePlayEvent {
                            username: None,
                            track_idx: idx,
                            played_utc: ts,
                        });
                    }
                }
            }
            continue;
        }

        if let Ok(lists) = ImportFileReader::read(name, bytes) {
            let is_liked_file = lower.ends_with("yourlibrary.json") || lower.contains("liked");
            for list in lists {
                let mut indices = Vec::with_capacity(list.tracks.len());
                let is_liked = is_liked_file || list.name.eq_ignore_ascii_case("Liked Songs");
                for t in list.tracks {
                    let idx = b.intern_track(SourceTrack {
                        title: clean_streaming_title(&t.title),
                        artist: t.artist,
                        album: t.album,
                        duration_secs: t.seconds,
                        isrc: t.isrc,
                        ..Default::default()
                    });
                    if is_liked {
                        b.bundle.annotations.push(SourceAnnotation {
                            username: None,
                            track_idx: idx,
                            starred: true,
                            starred_utc: None,
                            rating: 0,
                            play_count: 0,
                            last_played_utc: None,
                            kind: AnnotationKind::Song,
                        });
                    }
                    indices.push(idx);
                }
                if !indices.is_empty() {
                    b.bundle.playlists.push(SourcePlaylist {
                        source_playlist_id: format!("{}-{}", kind.id(), b.bundle.playlists.len()),
                        owner_username: None,
                        name: list.name,
                        comment: format!("Imported from {}", kind.display_name()),
                        public: false,
                        smart_rules: None,
                        track_indices: indices,
                    });
                }
            }
        }
    }

    if b.bundle.tracks.is_empty() {
        return Err(MigrationError::InvalidInput(format!(
            "No tracks found in that {} export. Drop a TuneMyMusic CSV, Exportify CSV, or Privacy Export ZIP.",
            kind.display_name()
        )));
    }
    Ok(b.finish())
}

async fn extract_spotify_public_url(raw_url: &str) -> Result<MigrationBundle, MigrationError> {
    let reader = SpotifyLinkReader::new(SpotifyLinkReader::client());
    let link = reader
        .read(raw_url.trim())
        .await
        .map_err(|e| MigrationError::InvalidInput(e.to_string()))?;
    let mut b = BundleBuilder::new(SourceKind::Spotify, format!("Spotify ({})", link.name));
    if link.capped {
        b.bundle.warnings.push(
            "Spotify public playlist links only expose the first 100 tracks. For larger playlists, click Export via TuneMyMusic and drop the CSV here.".to_string(),
        );
    }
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
        owner_username: None,
        name: link.name,
        comment: "Imported from Spotify link".to_string(),
        public: false,
        smart_rules: None,
        track_indices: indices,
    });
    Ok(b.finish())
}

// -----------------------------------------------------------------------------
// 7. Last.fm & ListenBrainz (Live Keyless API + Offline Export)
// -----------------------------------------------------------------------------

async fn extract_listenbrainz_live(username: &str) -> Result<MigrationBundle, MigrationError> {
    let u = username.trim();
    if u.is_empty() {
        return Err(MigrationError::InvalidInput(
            "Enter your ListenBrainz username or drop a ListenBrainz export ZIP/JSON.".to_string(),
        ));
    }
    let client = build_http_client()?;
    let enc_u = percent_encoding::utf8_percent_encode(u, percent_encoding::NON_ALPHANUMERIC).to_string();
    let mut b = BundleBuilder::new(SourceKind::ListenBrainz, format!("ListenBrainz ({u})"));
    b.bundle.source_users.push(u.to_string());

    // Fetch up to 1,000 recent listens in 10 quick pages (keeps preview fast; offline ZIP handles 100k+).
    let mut max_ts: Option<i64> = None;
    for _ in 0..10 {
        let url = match max_ts {
            Some(ts) => format!("https://api.listenbrainz.org/1/user/{enc_u}/listens?count=100&max_ts={ts}"),
            None => format!("https://api.listenbrainz.org/1/user/{enc_u}/listens?count=100"),
        };
        let resp = client
            .get(&url)
            .send()
            .await
            .map_err(|e| MigrationError::OpenFailed(format!("Could not reach ListenBrainz: {e}")))?;
        if !resp.status().is_success() {
            break;
        }
        let v = read_capped_json(resp).await.unwrap_or_default();
        let listens = v
            .pointer("/payload/listens")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if listens.is_empty() {
            break;
        }
        let mut oldest = i64::MAX;
        for l in &listens {
            let ts = l.get("listened_at").and_then(Value::as_i64).unwrap_or(0);
            if ts > 0 && ts < oldest {
                oldest = ts;
            }
            let meta = l.get("track_metadata").unwrap_or(&Value::Null);
            let title = meta
                .get("track_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let artist = meta
                .get("artist_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if title.is_empty() || artist.is_empty() {
                continue;
            }
            let album = meta
                .get("release_name")
                .and_then(Value::as_str)
                .map(str::to_string);
            let mbz = meta
                .pointer("/additional_info/recording_mbid")
                .and_then(Value::as_str)
                .map(str::to_string);
            let isrc = meta
                .pointer("/additional_info/isrc")
                .and_then(Value::as_str)
                .map(str::to_string);
            let idx = b.intern_track(SourceTrack {
                mbz_recording_id: mbz,
                isrc,
                title,
                artist,
                album,
                ..Default::default()
            });
            if ts > 0
                && let Some(dt) = chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0)
            {
                b.bundle.play_events.push(SourcePlayEvent {
                    username: Some(u.to_string()),
                    track_idx: idx,
                    played_utc: dt.to_rfc3339(),
                });
            }
        }
        if listens.len() < 100 || oldest == i64::MAX {
            break;
        }
        max_ts = Some(oldest);
    }

    // Loved tracks via feedback API
    if let Ok(fr) = client
        .get(format!(
            "https://api.listenbrainz.org/1/feedback/user/{enc_u}/get-feedback?score=1&count=200"
        ))
        .send()
        .await
        && fr.status().is_success()
        && let Ok(fv) = read_capped_json(fr).await
        && let Some(arr) = fv.get("feedback").and_then(Value::as_array)
    {
        for item in arr {
            let meta = item.get("track_metadata").unwrap_or(&Value::Null);
            let title = meta
                .get("track_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let artist = meta
                .get("artist_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mbz = item
                .get("recording_mbid")
                .and_then(Value::as_str)
                .map(str::to_string);
            if title.is_empty() && mbz.is_none() {
                continue;
            }
            let idx = b.intern_track(SourceTrack {
                mbz_recording_id: mbz,
                title,
                artist,
                ..Default::default()
            });
            b.bundle.annotations.push(SourceAnnotation {
                username: Some(u.to_string()),
                track_idx: idx,
                starred: true,
                starred_utc: None,
                rating: 0,
                play_count: 0,
                last_played_utc: None,
                kind: AnnotationKind::Song,
            });
        }
    }

    if b.bundle.play_events.len() >= 1000 {
        b.bundle.warnings.push(
            "Live pull imported your latest 1,000 listens for speed. To import 100,000+ historical listens in seconds, drop your ListenBrainz export ZIP here.".to_string(),
        );
    }
    Ok(b.finish())
}

fn extract_scrobble_export_files(
    files: &[(String, Vec<u8>)],
    kind: SourceKind,
) -> Result<MigrationBundle, MigrationError> {
    let mut b = BundleBuilder::new(kind, format!("{} Export", kind.display_name()));
    let expanded = expand_zip_files(files, &mut b.bundle.warnings)?;

    for (name, bytes) in &expanded {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".jsonl") {
            let text = String::from_utf8_lossy(bytes);
            for line in text.lines() {
                if let Ok(v) = serde_json::from_str::<Value>(line) {
                    let meta = v.get("track_metadata").unwrap_or(&v);
                    let title = meta
                        .get("track_name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let artist = meta
                        .get("artist_name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if title.is_empty() || artist.is_empty() {
                        continue;
                    }
                    let idx = b.intern_track(SourceTrack {
                        title,
                        artist,
                        album: meta
                            .get("release_name")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        mbz_recording_id: meta
                            .pointer("/additional_info/recording_mbid")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        ..Default::default()
                    });
                    if let Some(ts) = v.get("listened_at").and_then(Value::as_i64)
                        && let Some(dt) = chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0)
                    {
                        b.bundle.play_events.push(SourcePlayEvent {
                            username: None,
                            track_idx: idx,
                            played_utc: dt.to_rfc3339(),
                        });
                    }
                }
            }
        } else if lower.ends_with(".csv")
            && parse_timestamped_scrobble_csv(bytes, lower.contains("loved"), &mut b)
        {
            // Parsed directly with timestamps and aggregated play counts.
        } else if let Ok(lists) = ImportFileReader::read(name, bytes) {
            let is_loved = lower.contains("loved");
            let mut counts: HashMap<usize, i64> = HashMap::new();
            for list in lists {
                for t in list.tracks {
                    let idx = b.intern_track(SourceTrack {
                        title: t.title,
                        artist: t.artist,
                        album: t.album,
                        duration_secs: t.seconds,
                        isrc: t.isrc,
                        ..Default::default()
                    });
                    *counts.entry(idx).or_insert(0) += 1;
                }
            }
            for (track_idx, play_count) in counts {
                b.bundle.annotations.push(SourceAnnotation {
                    username: None,
                    track_idx,
                    starred: is_loved,
                    starred_utc: None,
                    rating: 0,
                    play_count,
                    last_played_utc: None,
                    kind: AnnotationKind::Song,
                });
            }
        }
    }

    if b.bundle.tracks.is_empty() {
        return Err(MigrationError::InvalidInput(format!(
            "No scrobbles or loved tracks found in that {} export.",
            kind.display_name()
        )));
    }
    Ok(b.finish())
}

/// Parses standard Last.fm / lastfmstats / ListenBrainz scrobble CSV exports, preserving
/// Unix epoch (`uts`) or ISO timestamps into `play_events` and aggregating play counts.
fn parse_timestamped_scrobble_csv(bytes: &[u8], is_loved: bool, b: &mut BundleBuilder) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let mut records = parse_csv_records(text.trim_start_matches('\u{feff}')).into_iter();
    let Some(header_row) = records.next() else {
        return false;
    };
    let headers: Vec<String> = header_row
        .into_iter()
        .map(|h| h.trim().to_ascii_lowercase())
        .collect();
    let artist_col = headers
        .iter()
        .position(|h| matches!(h.as_str(), "artist" | "artist name" | "artist_name"));
    let track_col = headers.iter().position(|h| {
        matches!(
            h.as_str(),
            "track" | "title" | "track name" | "track_name" | "song"
        )
    });
    let album_col = headers
        .iter()
        .position(|h| matches!(h.as_str(), "album" | "album name" | "release_name"));
    let ts_col = headers.iter().position(|h| {
        matches!(
            h.as_str(),
            "uts" | "utc_time" | "date" | "date_utc" | "timestamp" | "played_at" | "listened_at" | "time"
        )
    });
    let (Some(ai), Some(ti), Some(tsi)) = (artist_col, track_col, ts_col) else {
        return false;
    };

    let mut counts: HashMap<usize, (i64, Option<String>)> = HashMap::new();
    let mut parsed_any = false;
    for cols in records {
        if cols.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        let artist = cols.get(ai).map(|s| s.trim()).unwrap_or("");
        let title = cols.get(ti).map(|s| s.trim()).unwrap_or("");
        if artist.is_empty() || title.is_empty() {
            continue;
        }
        let album = album_col
            .and_then(|ci| cols.get(ci))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let idx = b.intern_track(SourceTrack {
            title: title.to_string(),
            artist: artist.to_string(),
            album,
            ..Default::default()
        });
        let raw_ts = cols.get(tsi).map(|s| s.trim()).unwrap_or("");
        let iso_ts = parse_scrobble_timestamp(raw_ts);
        if let Some(ref ts) = iso_ts {
            b.bundle.play_events.push(SourcePlayEvent {
                username: None,
                track_idx: idx,
                played_utc: ts.clone(),
            });
        }
        let entry = counts.entry(idx).or_insert((0, None));
        entry.0 += 1;
        if let Some(ts) = iso_ts
            && entry.1.as_deref().is_none_or(|prev| ts.as_str() > prev)
        {
            entry.1 = Some(ts);
        }
        parsed_any = true;
    }
    for (track_idx, (play_count, last_played)) in counts {
        b.bundle.annotations.push(SourceAnnotation {
            username: None,
            track_idx,
            starred: is_loved,
            starred_utc: if is_loved { last_played.clone() } else { None },
            rating: 0,
            play_count,
            last_played_utc: last_played,
            kind: AnnotationKind::Song,
        });
    }
    parsed_any
}

fn parse_scrobble_timestamp(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<i64>() {
        let secs = if secs > 10_000_000_000 { secs / 1000 } else { secs };
        return chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0).map(|dt| dt.to_rfc3339());
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&chrono::Utc).to_rfc3339());
    }
    for fmt in [
        "%d %b %Y %H:%M",
        "%d %b %Y, %H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(naive.and_utc().to_rfc3339());
        }
    }
    None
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

// -----------------------------------------------------------------------------
// 8. Batch Playlist Files (M3U / M3U8 / PLS / XSPF / CSV / TXT)
// -----------------------------------------------------------------------------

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

    for (name, bytes) in &expanded {
        let lower = name.to_ascii_lowercase();
        let stem = Path::new(name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Imported Playlist")
            .to_string();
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
                let mut indices = Vec::with_capacity(list.tracks.len());
                for t in list.tracks {
                    indices.push(b.intern_track(SourceTrack {
                        title: clean_streaming_title(&t.title),
                        artist: t.artist,
                        album: t.album,
                        duration_secs: t.seconds,
                        isrc: t.isrc,
                        ..Default::default()
                    }));
                }
                if !indices.is_empty() {
                    b.bundle.playlists.push(SourcePlaylist {
                        source_playlist_id: format!("file-{}", b.bundle.playlists.len()),
                        owner_username: None,
                        name: list.name,
                        comment: "Imported playlist file".to_string(),
                        public: false,
                        smart_rules: None,
                        track_indices: indices,
                    });
                }
            }
        }
    }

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
            owner_username: None,
            name: pl_name,
            comment: "Imported M3U playlist".to_string(),
            public: false,
            smart_rules: None,
            track_indices: indices,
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
            owner_username: None,
            name: default_name.to_string(),
            comment: "Imported PLS playlist".to_string(),
            public: false,
            smart_rules: None,
            track_indices: indices,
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
            owner_username: None,
            name: pl_name,
            comment: "Imported XSPF playlist".to_string(),
            public: false,
            smart_rules: None,
            track_indices: indices,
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

        let bundle = extract_plex_sqlite(&db.to_string_lossy(), true).expect("plex extract");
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
        let bundle = extract_plex_sqlite(&db.to_string_lossy(), true).expect("plex wal extract");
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
