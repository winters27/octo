//! Public share player page (`/share/{id}`), scoped audio stream (`/share/{id}/stream/{songId}`),
//! and scoped cover art (`/share/{id}/cover/{songId}`).
//!
//! No Subsonic credentials are required to open a valid share link. Access to audio streams and
//! cover art is strictly scoped to songs belonging to that non-expired share. In Navidrome mode
//! every `/share/*` request falls back transparently to `catch_all` so Navidrome's own shares
//! continue working untouched.

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use octo_core::settings::ServerMode;
use serde_json::json;

use crate::app::AppState;
use crate::http::catch_all;
use crate::http::routes::RouteSet;
use crate::services::library_server::cover;
use crate::services::library_server::media;
use crate::services::library_server::query::{LibraryQuery, LibraryScope, SongItem};
use crate::services::library_server::transcode::{self, TranscodeFormat};

pub fn routes() -> RouteSet {
    RouteSet::new()
        .route("/share/{id}", get(share_page))
        .route_with_head("/share/{id}/stream/{songId}", get(share_stream))
        .route("/share/{id}/cover/{songId}", get(share_cover))
}

async fn share_page(State(state): State<AppState>, Path(id): Path<String>, req: Request) -> Response {
    if state.settings.startup_mode().mode() != ServerMode::Octo {
        return catch_all::catch_all(State(state), req).await;
    }

    let share = match state.user_data.get_share(&id).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return html_response(
                StatusCode::NOT_FOUND,
                render_status_page(
                    404,
                    "Share not found",
                    "This share link does not exist or has been removed.",
                ),
            );
        }
        Err(_) => {
            return html_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                render_status_page(
                    500,
                    "Something went wrong",
                    "Unable to load this share right now.",
                ),
            );
        }
    };

    if share.is_expired_at(state.user_data.now_utc()) {
        return html_response(
            StatusCode::GONE,
            render_status_page(
                410,
                "Share link expired",
                "This share link has expired and is no longer available.",
            ),
        );
    }

    let _ = state.user_data.increment_share_visit(&share.id).await;

    let songs = match state.own_library.request_store().await {
        Some(store) => LibraryQuery::new(store)
            .get_songs_by_ids(share.entry_ids.clone(), LibraryScope::All)
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    };

    html_response(
        StatusCode::OK,
        render_player_page(
            &share.id,
            &share.owner,
            &share.description,
            share.downloadable,
            &songs,
        ),
    )
}

async fn share_stream(
    State(state): State<AppState>,
    Path((id, song_id)): Path<(String, String)>,
    req: Request,
) -> Response {
    if state.settings.startup_mode().mode() != ServerMode::Octo {
        return catch_all::catch_all(State(state), req).await;
    }

    let share = match state.user_data.get_share(&id).await {
        Ok(Some(s)) => s,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    if share.is_expired_at(state.user_data.now_utc()) {
        return StatusCode::GONE.into_response();
    }

    let Some(store) = state.own_library.request_store().await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let query = LibraryQuery::new(store);
    let resolved = match query.resolve_song_file(song_id.clone(), LibraryScope::All).await {
        Ok(Some(r)) => r,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    // Match either raw entry IDs or alias-resolved live IDs so shares keep working after moves/migrations.
    let direct_match = share
        .entry_ids
        .iter()
        .any(|allowed| allowed == &song_id || allowed == &resolved.song.id);
    if !direct_match {
        let allowed_live = query
            .get_songs_by_ids(share.entry_ids.clone(), LibraryScope::All)
            .await
            .unwrap_or_default();
        if !allowed_live.iter().any(|s| s.id == resolved.song.id) {
            return StatusCode::NOT_FOUND.into_response();
        }
    }

    let is_head = req.method() == Method::HEAD;
    let query_str = req.uri().query().unwrap_or("");
    let mut wants_download = false;
    let mut requested_format: Option<TranscodeFormat> = None;
    let mut time_offset: u64 = 0;
    for pair in query_str.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "download" && (v == "1" || v == "true") {
                wants_download = share.downloadable;
            } else if k == "format" {
                requested_format = TranscodeFormat::parse(v);
            } else if k == "timeOffset"
                && let Ok(secs) = v.parse::<u64>()
            {
                time_offset = secs;
            }
        }
    }

    if !wants_download && let Some(fmt) = requested_format {
        return match transcode::stream_transcoded(
            &resolved.path,
            fmt,
            fmt.default_kbps(),
            time_offset,
            is_head,
        )
        .await
        {
            Ok(resp) => resp,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND.into_response(),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            }
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
    }

    let download_name = if wants_download {
        let fallback = format!("{}.{}", resolved.song.title, resolved.song.suffix);
        let name = resolved
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or(fallback);
        Some(name)
    } else {
        None
    };

    match media::serve_library_file(&resolved.path, req.headers(), is_head, download_name.as_deref()).await {
        Ok(resp) => resp,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn share_cover(
    State(state): State<AppState>,
    Path((id, song_id)): Path<(String, String)>,
    req: Request,
) -> Response {
    if state.settings.startup_mode().mode() != ServerMode::Octo {
        return catch_all::catch_all(State(state), req).await;
    }

    let share = match state.user_data.get_share(&id).await {
        Ok(Some(s)) => s,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    if share.is_expired_at(state.user_data.now_utc()) {
        return StatusCode::GONE.into_response();
    }

    let Some(store) = state.own_library.request_store().await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let query = LibraryQuery::new(store);
    let resolved_id = match query.resolve_song_file(song_id.clone(), LibraryScope::All).await {
        Ok(Some(r)) => r.song.id,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let direct_match = share
        .entry_ids
        .iter()
        .any(|allowed| allowed == &song_id || allowed == &resolved_id);
    if !direct_match {
        let allowed_live = query
            .get_songs_by_ids(share.entry_ids.clone(), LibraryScope::All)
            .await
            .unwrap_or_default();
        if !allowed_live.iter().any(|s| s.id == resolved_id) {
            return StatusCode::NOT_FOUND.into_response();
        }
    }
    let target = match query
        .resolve_cover_target(format!("mf-{resolved_id}"), LibraryScope::All)
        .await
    {
        Ok(Some(t)) => t,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let Some(art) = cover::extract_cover(target, Some(600)).await else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let mut resp = Response::new(Body::from(art.bytes));
    *resp.status_mut() = StatusCode::OK;
    let out = resp.headers_mut();
    out.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&art.content_type).unwrap_or(HeaderValue::from_static("image/jpeg")),
    );
    if let Ok(val) = HeaderValue::from_str(&art.last_modified) {
        out.insert(header::LAST_MODIFIED, val);
    }
    if let Ok(val) = HeaderValue::from_str(&art.etag) {
        out.insert(header::ETAG, val);
    }
    out.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    resp
}

fn html_response(status: StatusCode, body: String) -> Response {
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

fn format_duration(seconds: i64) -> String {
    let secs = seconds.max(0);
    let m = secs / 60;
    let s = secs % 60;
    format!("{m}:{s:02}")
}

fn render_status_page(code: u16, heading: &str, detail: &str) -> String {
    let h = escape_html(heading);
    let d = escape_html(detail);
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{h} | Octo</title>
<style>
:root {{ color-scheme: dark; }}
* {{ box-sizing: border-box; }}
body {{
  margin: 0; min-height: 100vh; display: grid; place-items: center; padding: 24px;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  color: #ffffff;
  background: radial-gradient(circle at 50% 20%, rgba(52, 214, 203, 0.16) 0%, #080a0d 62%);
}}
.card {{
  max-width: 440px; width: 100%; padding: 36px 32px; border-radius: 20px; text-align: center;
  background: linear-gradient(145deg, rgba(18, 20, 25, 0.92), rgba(11, 13, 16, 0.95));
  border: 1px solid rgba(255, 255, 255, 0.10);
  backdrop-filter: blur(24px); -webkit-backdrop-filter: blur(24px);
  box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.08), 0 28px 72px rgba(0, 0, 0, 0.62);
}}
.code {{ font-size: 13px; letter-spacing: 0.14em; color: #34d6cb; font-weight: 700; margin-bottom: 10px; }}
h1 {{ margin: 0 0 10px; font-size: 24px; font-weight: 750; }}
p {{ margin: 0; color: rgba(255, 255, 255, 0.66); line-height: 1.55; font-size: 15px; }}
</style>
</head>
<body>
<main class="card">
  <div class="code">{code}</div>
  <h1>{h}</h1>
  <p>{d}</p>
</main>
</body>
</html>"#
    )
}

fn render_player_page(
    share_id: &str,
    owner: &str,
    description: &str,
    downloadable: bool,
    songs: &[SongItem],
) -> String {
    let heading_raw = if !description.trim().is_empty() {
        description.trim().to_string()
    } else if songs.len() == 1 {
        songs[0].title.clone()
    } else if let Some(first) = songs.first() {
        first.album.clone()
    } else {
        "Shared Music".to_string()
    };
    let title_esc = escape_html(&heading_raw);
    let owner_esc = escape_html(owner);
    let share_id_esc = escape_html(share_id);
    let total_secs: i64 = songs.iter().map(|s| s.duration.max(0)).sum();
    let subtitle = if songs.len() == 1 {
        format!("1 track, {}", format_duration(total_secs))
    } else {
        format!("{} tracks, {}", songs.len(), format_duration(total_secs))
    };

    let tracks_json = serde_json::to_string(
        &songs
            .iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "title": s.title,
                    "artist": s.artist,
                    "album": s.album,
                    "duration": s.duration,
                    "streamUrl": format!("/share/{share_id}/stream/{}", s.id),
                    "downloadUrl": if downloadable {
                        Some(format!("/share/{share_id}/stream/{}?download=1", s.id))
                    } else {
                        None
                    },
                    "coverUrl": format!("/share/{share_id}/cover/{}", s.id),
                })
            })
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_string())
    .replace('<', "\\u003c")
    .replace('>', "\\u003e")
    .replace('&', "\\u0026")
    .replace('\u{2028}', "\\u2028")
    .replace('\u{2029}', "\\u2029");

    let mut rows_html = String::new();
    for (idx, song) in songs.iter().enumerate() {
        let t = escape_html(&song.title);
        let a = escape_html(&song.artist);
        let dur = format_duration(song.duration);
        let dl_link = if downloadable {
            let sid = escape_html(&song.id);
            format!(
                r#"<a class="dl-btn" href="/share/{share_id_esc}/stream/{sid}?download=1" title="Download track" aria-label="Download {t}" onclick="event.stopPropagation()"><svg class="ic" viewBox="0 0 256 256"><path d="M224,144v64a8,8,0,0,1-8,8H40a8,8,0,0,1-8-8V144a8,8,0,0,1,16,0v56H208V144a8,8,0,0,1,16,0Zm-101.66,5.66a8,8,0,0,0,11.32,0l40-40a8,8,0,0,0-11.32-11.32L136,124.69V32a8,8,0,0,0-16,0v92.69L93.66,98.34a8,8,0,0,0-11.32,11.32Z"/></svg></a>"#
            )
        } else {
            String::new()
        };
        rows_html.push_str(&format!(
            r#"<li class="track" data-index="{idx}" tabindex="0" role="button">
  <span class="num" data-num="{num}">{num}</span>
  <span class="meta">
    <span class="t-title">{t}</span>
    <span class="t-artist">{a}</span>
  </span>
  {dl_link}
  <span class="dur">{dur}</span>
</li>"#,
            num = idx + 1
        ));
    }

    let first_cover_opt = songs
        .first()
        .map(|s| format!("/share/{share_id_esc}/cover/{}", escape_html(&s.id)));
    let og_image = first_cover_opt
        .as_deref()
        .map(|url| format!(r#"<meta property="og:image" content="{url}">"#))
        .unwrap_or_default();
    let art_inner = match first_cover_opt.as_deref() {
        Some(first_cover) => format!(
            r#"<img id="coverImg" src="{first_cover}" alt="" onerror="this.style.display='none';document.getElementById('artFallback').style.display='block'">
      <span id="artFallback" style="display:none">&#9835;</span>"#
        ),
        None => r#"<span id="artFallback">&#9835;</span>"#.to_string(),
    };
    let og_desc = escape_html(&format!("Shared by {owner} · {subtitle}"));

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover">
<meta name="color-scheme" content="dark">
<meta property="og:type" content="music.playlist">
<meta property="og:title" content="{title_esc}">
<meta property="og:description" content="{og_desc}">
{og_image}
<title>{title_esc} | Octo Share</title>
<link rel="icon" type="image/png" href="/Assets/octo_logo.png">
<link rel="stylesheet" href="/fonts/inter.css">
<style>
:root {{
  color-scheme: dark;
  --accent: #34d6cb;
  --accent-bright: #52e5db;
  --accent-soft: rgba(52, 214, 203, 0.14);
  --border: rgba(255, 255, 255, 0.09);
  --text: #f3f6fa;
  --muted: rgba(255, 255, 255, 0.62);
}}
* {{ box-sizing: border-box; }}
body {{
  margin: 0; min-height: 100vh; padding: 28px 18px 52px;
  font-family: 'Inter', -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  color: var(--text);
  background:
    radial-gradient(52% 40% at 50% 8%, rgba(52, 214, 203, 0.18), transparent 72%),
    radial-gradient(40% 38% at 86% 20%, rgba(96, 178, 255, 0.12), transparent 68%),
    #080a0d;
}}
.ic {{ width: 18px; height: 18px; fill: currentColor; display: block; flex-shrink: 0; }}
.shell {{
  max-width: 720px; margin: 0 auto; border-radius: 22px; overflow: hidden;
  background: linear-gradient(145deg, rgba(19, 21, 26, 0.86), rgba(11, 13, 16, 0.94));
  border: 1px solid var(--border);
  backdrop-filter: blur(28px) saturate(180%); -webkit-backdrop-filter: blur(28px) saturate(180%);
  box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.08), 0 32px 90px rgba(0, 0, 0, 0.68);
}}
.hero {{
  display: flex; gap: 22px; padding: 26px 28px; align-items: center;
  border-bottom: 1px solid var(--border);
}}
.art {{
  width: 128px; height: 128px; border-radius: 16px; flex-shrink: 0;
  background: linear-gradient(135deg, rgba(52, 214, 203, 0.22), rgba(96, 178, 255, 0.22));
  border: 1.5px solid rgba(255, 255, 255, 0.14); overflow: hidden;
  box-shadow: 0 16px 40px rgba(0, 0, 0, 0.55);
  display: grid; place-items: center; font-size: 38px; color: rgba(255,255,255,0.75);
}}
.art img {{ width: 100%; height: 100%; object-fit: cover; display: block; }}
.hero-info {{ min-width: 0; flex: 1; }}
.hero-top {{ display: flex; align-items: center; justify-content: space-between; gap: 12px; margin-bottom: 6px; }}
.eyebrow {{ font-size: 11.5px; letter-spacing: 0.11em; text-transform: uppercase; color: var(--accent); font-weight: 700; }}
.brand-pill {{
  display: inline-flex; align-items: center; gap: 6px; padding: 4px 10px 4px 6px;
  border-radius: 999px; background: rgba(255,255,255,0.05); border: 1px solid rgba(255,255,255,0.08);
  font-size: 11.5px; font-weight: 700; color: rgba(255,255,255,0.78); flex-shrink: 0;
}}
.brand-pill img {{ width: 16px; height: 16px; border-radius: 4px; display: block; }}
h1 {{ margin: 0 0 6px; font-size: 26px; line-height: 1.18; font-weight: 800; letter-spacing: -0.02em; overflow-wrap: anywhere; }}
.sub {{ color: var(--muted); font-size: 13.5px; }}
.player {{
  padding: 20px 26px 22px; background: rgba(0, 0, 0, 0.24); border-bottom: 1px solid var(--border);
}}
.now {{ display: flex; justify-content: space-between; align-items: baseline; gap: 12px; margin-bottom: 12px; }}
.now-title {{ font-weight: 650; font-size: 14.5px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }}
.now-time {{ font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-variant-numeric: tabular-nums; font-size: 12px; color: var(--muted); flex-shrink: 0; }}
.range {{
  -webkit-appearance: none; appearance: none; width: 100%; height: 4px; border-radius: 999px;
  background: linear-gradient(to right, var(--accent) 0%, var(--accent) var(--pct, 0%), rgba(255,255,255,0.14) var(--pct, 0%), rgba(255,255,255,0.14) 100%);
  cursor: pointer; outline: none; margin: 0 0 16px;
}}
.range::-webkit-slider-thumb {{
  -webkit-appearance: none; width: 12px; height: 12px; border-radius: 50%; background: #ffffff;
  box-shadow: 0 0 8px rgba(0,0,0,0.6); transition: transform 120ms ease;
}}
.range:hover::-webkit-slider-thumb {{ transform: scale(1.2); }}
.range::-moz-range-thumb {{
  width: 12px; height: 12px; border: 0; border-radius: 50%; background: #ffffff;
}}
.controls-row {{ display: flex; align-items: center; justify-content: space-between; gap: 14px; flex-wrap: wrap; }}
.controls {{ display: flex; align-items: center; gap: 10px; }}
.vol-wrap {{ display: flex; align-items: center; gap: 8px; width: 136px; }}
.vol-wrap .range {{ margin: 0; flex: 1; }}
button.ctl {{
  appearance: none; width: 38px; height: 38px; border-radius: 50%; border: 1px solid var(--border);
  background: rgba(255,255,255,0.06); color: var(--text); display: inline-flex; align-items: center;
  justify-content: center; cursor: pointer; transition: background 120ms ease, transform 120ms ease;
}}
button.ctl:hover {{ background: rgba(255,255,255,0.13); }}
button.ctl:focus-visible, li.track:focus-visible, a.dl-btn:focus-visible {{
  outline: 2px solid var(--accent-bright); outline-offset: 2px;
}}
button.ctl.primary {{
  width: 44px; height: 44px; background: #ededed; color: #141619; border-color: transparent;
  box-shadow: 0 0 0 1px rgba(0,0,0,0.45), 0 0 20px rgba(255,255,255,0.14), inset 0 1px 0.5px rgba(255,255,255,0.95);
}}
button.ctl.primary:hover {{ background: #ffffff; transform: scale(1.04); }}
button.ctl.primary.loading {{ opacity: 0.7; }}
.err-banner {{
  margin-top: 12px; padding: 10px 13px; border-radius: 10px; font-size: 13px; color: #fecaca;
  background: rgba(248, 113, 113, 0.12); border: 1px solid rgba(248, 113, 113, 0.35);
}}
ul.tracks {{ list-style: none; margin: 0; padding: 10px 12px 14px; }}
li.track {{
  display: flex; align-items: center; gap: 14px; padding: 11px 14px; border-radius: 12px;
  cursor: pointer; transition: background 120ms ease;
}}
li.track:hover {{ background: rgba(255,255,255,0.055); }}
li.track.active {{ background: var(--accent-soft); box-shadow: inset 0 0 0 1px rgba(52, 214, 203, 0.30); }}
.num {{ width: 22px; text-align: right; color: var(--muted); font-size: 12.5px; font-variant-numeric: tabular-nums; flex-shrink: 0; }}
li.track.active .num {{ color: var(--accent-bright); font-weight: 700; }}
.meta {{ flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 2px; }}
.t-title {{ font-size: 14.5px; font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }}
li.track.active .t-title {{ color: var(--accent-bright); }}
.t-artist {{ font-size: 12.5px; color: var(--muted); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }}
.dur {{ font-family: ui-monospace, SFMono-Regular, Menlo, monospace; color: var(--muted); font-size: 12px; font-variant-numeric: tabular-nums; flex-shrink: 0; }}
a.dl-btn {{
  width: 32px; height: 32px; border-radius: 50%; display: inline-flex; align-items: center; justify-content: center;
  color: var(--muted); text-decoration: none; border: 1px solid transparent; flex-shrink: 0;
  transition: color 120ms ease, background 120ms ease, border-color 120ms ease;
}}
a.dl-btn:hover {{ color: var(--accent-bright); background: var(--accent-soft); border-color: rgba(52, 214, 203, 0.30); }}
@media (max-width: 560px) {{
  body {{ padding: 14px 12px 36px; }}
  .hero {{ flex-direction: column; text-align: center; padding: 22px 20px; }}
  .hero-top {{ justify-content: center; flex-wrap: wrap; }}
  .art {{ width: 148px; height: 148px; }}
  .vol-wrap {{ display: none; }}
  .controls-row {{ justify-content: center; }}
}}
</style>
</head>
<body>
<main class="shell">
  <header class="hero">
    <div class="art" id="artBox">
      {art_inner}
    </div>
    <div class="hero-info">
      <div class="hero-top">
        <div class="eyebrow">Shared by {owner_esc}</div>
        <span class="brand-pill"><img src="/Assets/octo_logo.png" alt="">Octo</span>
      </div>
      <h1>{title_esc}</h1>
      <div class="sub">{subtitle}</div>
    </div>
  </header>
  <section class="player">
    <div class="now">
      <div class="now-title" id="nowTitle">Ready to play</div>
      <div class="now-time" id="nowTime">0:00 / 0:00</div>
    </div>
    <input class="range" id="seekBar" type="range" min="0" max="100" value="0" step="0.1" aria-label="Seek">
    <div class="controls-row">
      <div class="controls">
        <button type="button" class="ctl" id="prevBtn" aria-label="Previous track">
          <svg class="ic" viewBox="0 0 256 256"><path d="M208,47.88V208.12a16,16,0,0,1-24.43,13.43L64,146.77V216a8,8,0,0,1-16,0V40a8,8,0,0,1,16,0v69.23L183.57,34.45A15.95,15.95,0,0,1,208,47.88Z"/></svg>
        </button>
        <button type="button" class="ctl primary" id="playBtn" aria-label="Play">
          <svg class="ic" id="playIcon" viewBox="0 0 256 256"><path d="M240,128a15.74,15.74,0,0,1-7.6,13.51L88.32,229.65a16,16,0,0,1-16.2.3A15.86,15.86,0,0,1,64,216.13V39.87a15.86,15.86,0,0,1,8.12-13.82,16,16,0,0,1,16.2.3L232.4,114.49A15.74,15.74,0,0,1,240,128Z"/></svg>
        </button>
        <button type="button" class="ctl" id="nextBtn" aria-label="Next track">
          <svg class="ic" viewBox="0 0 256 256"><path d="M208,40V216a8,8,0,0,1-16,0V146.77L72.43,221.55A15.95,15.95,0,0,1,48,208.12V47.88A15.95,15.95,0,0,1,72.43,34.45L192,109.23V40a8,8,0,0,1,16,0Z"/></svg>
        </button>
      </div>
      <div class="vol-wrap">
        <button type="button" class="ctl" id="muteBtn" aria-label="Mute" style="width:32px;height:32px">
          <svg class="ic" id="volIcon" viewBox="0 0 256 256"><path d="M155.51,24.81a8,8,0,0,0-8.42.88L77.25,80H32A16,16,0,0,0,16,96v64a16,16,0,0,0,16,16H77.25l69.84,54.31A8,8,0,0,0,160,224V32A8,8,0,0,0,155.51,24.81ZM197.6,102.07a8,8,0,1,0-11.2,11.42,20,20,0,0,1,0,29,8,8,0,1,0,11.2,11.42,36,36,0,0,0,0-51.86Z"/></svg>
        </button>
        <input class="range" id="volBar" type="range" min="0" max="1" step="0.02" value="0.85" aria-label="Volume">
      </div>
    </div>
    <div class="err-banner" id="errBanner" hidden></div>
    <audio id="audio" preload="metadata"></audio>
  </section>
  <ul class="tracks" id="trackList">{rows_html}</ul>
</main>
<script>
const TRACKS = {tracks_json};
const PLAY_PATH = 'M240,128a15.74,15.74,0,0,1-7.6,13.51L88.32,229.65a16,16,0,0,1-16.2.3A15.86,15.86,0,0,1,64,216.13V39.87a15.86,15.86,0,0,1,8.12-13.82,16,16,0,0,1,16.2.3L232.4,114.49A15.74,15.74,0,0,1,240,128Z';
const PAUSE_PATH = 'M216,48V208a16,16,0,0,1-16,16H160a16,16,0,0,1-16-16V48a16,16,0,0,1,16-16h40A16,16,0,0,1,216,48ZM96,32H56A16,16,0,0,0,40,48V208a16,16,0,0,0,16,16H96a16,16,0,0,0,16-16V48A16,16,0,0,0,96,32Z';
const VOL_ON = 'M155.51,24.81a8,8,0,0,0-8.42.88L77.25,80H32A16,16,0,0,0,16,96v64a16,16,0,0,0,16,16H77.25l69.84,54.31A8,8,0,0,0,160,224V32A8,8,0,0,0,155.51,24.81ZM197.6,102.07a8,8,0,1,0-11.2,11.42,20,20,0,0,1,0,29,8,8,0,1,0,11.2,11.42,36,36,0,0,0,0-51.86Z';
const VOL_OFF = 'M155.51,24.81a8,8,0,0,0-8.42.88L77.25,80H32A16,16,0,0,0,16,96v64a16,16,0,0,0,16,16H77.25l69.84,54.31A8,8,0,0,0,160,224V32A8,8,0,0,0,155.51,24.81ZM245.66,154.34a8,8,0,0,1-11.32,11.32L216,147.31l-18.34,18.35a8,8,0,0,1-11.32-11.32L204.69,136l-18.35-18.34a8,8,0,0,1,11.32-11.32L216,124.69l18.34-18.35a8,8,0,0,1,11.32,11.32L227.31,136Z';

const audio = document.getElementById('audio');
const playBtn = document.getElementById('playBtn');
const playIcon = document.getElementById('playIcon');
const prevBtn = document.getElementById('prevBtn');
const nextBtn = document.getElementById('nextBtn');
const muteBtn = document.getElementById('muteBtn');
const volIcon = document.getElementById('volIcon');
const volBar = document.getElementById('volBar');
const seekBar = document.getElementById('seekBar');
const nowTitle = document.getElementById('nowTitle');
const nowTime = document.getElementById('nowTime');
const errBanner = document.getElementById('errBanner');
const coverImg = document.getElementById('coverImg');
const artFallback = document.getElementById('artFallback');
const rows = Array.from(document.querySelectorAll('li.track'));

let current = 0;
let usingFallback = false;
let baseOffset = 0;
let isSeeking = false;
let lastVol = 0.85;

function setIcon(svgEl, d) {{ svgEl.innerHTML = '<path d="' + d + '"/>'; }}
function fmt(sec) {{
  const s = Math.max(0, Math.floor(sec || 0));
  return Math.floor(s / 60) + ':' + String(s % 60).padStart(2, '0');
}}
function applyVol(v) {{
  const clamped = Math.max(0, Math.min(1, Number(v)));
  if (clamped > 0) lastVol = clamped;
  audio.muted = clamped === 0;
  audio.volume = Math.pow(clamped, 1.5);
  volBar.value = String(clamped);
  volBar.style.setProperty('--pct', Math.round(clamped * 100) + '%');
  setIcon(volIcon, clamped === 0 ? VOL_OFF : VOL_ON);
}}
applyVol(0.85);

function showError(msg) {{
  errBanner.hidden = !msg;
  errBanner.textContent = msg || '';
}}

function syncMediaSession(t) {{
  if (!('mediaSession' in navigator) || !t) return;
  try {{
    navigator.mediaSession.metadata = new MediaMetadata({{
      title: t.title || 'Shared Track',
      artist: t.artist || '',
      album: t.album || '',
      artwork: t.coverUrl ? [{{ src: t.coverUrl, sizes: '600x600', type: 'image/jpeg' }}] : [],
    }});
    navigator.mediaSession.playbackState = audio.paused ? 'paused' : 'playing';
  }} catch (e) {{}}
}}

function load(index, autoplay, opts) {{
  if (!TRACKS.length) return;
  const o = opts || {{}};
  current = ((index % TRACKS.length) + TRACKS.length) % TRACKS.length;
  const t = TRACKS[current];
  usingFallback = Boolean(o.fallback);
  baseOffset = usingFallback ? Math.max(0, Math.floor(o.startAt || 0)) : 0;
  let url = t.streamUrl;
  if (usingFallback) {{
    url += '?format=mp3' + (baseOffset > 0 ? '&timeOffset=' + baseOffset : '');
  }}
  showError('');
  audio.src = url;
  nowTitle.textContent = t.title + (t.artist ? ' · ' + t.artist : '');
  nowTime.textContent = fmt(baseOffset) + ' / ' + fmt(t.duration);
  const startPct = t.duration > 0 ? Math.min(100, (baseOffset / t.duration) * 100) : 0;
  seekBar.value = String(startPct);
  seekBar.style.setProperty('--pct', startPct.toFixed(2) + '%');
  if (coverImg && artFallback) {{
    coverImg.style.display = 'block';
    artFallback.style.display = 'none';
    coverImg.src = t.coverUrl;
  }}
  rows.forEach((r, i) => r.classList.toggle('active', i === current));
  syncMediaSession(t);
  if (autoplay) {{
    playBtn.classList.add('loading');
    audio.play().catch(() => {{ playBtn.classList.remove('loading'); }});
  }}
}}

playBtn.addEventListener('click', () => {{
  if (!TRACKS.length) return;
  if (!audio.src) {{ load(0, true); return; }}
  if (audio.paused) audio.play().catch(() => {{}}); else audio.pause();
}});
prevBtn.addEventListener('click', () => load(current - 1, true));
nextBtn.addEventListener('click', () => load(current + 1, true));
muteBtn.addEventListener('click', () => applyVol(audio.muted || Number(volBar.value) === 0 ? (lastVol || 0.85) : 0));
volBar.addEventListener('input', () => applyVol(volBar.value));

rows.forEach((row) => {{
  row.addEventListener('click', () => load(Number(row.dataset.index || 0), true));
  row.addEventListener('keydown', (ev) => {{
    if (ev.key === 'Enter' || ev.key === ' ') {{ ev.preventDefault(); load(Number(row.dataset.index || 0), true); }}
  }});
}});

audio.addEventListener('play', () => {{
  playBtn.classList.remove('loading');
  playBtn.setAttribute('aria-label', 'Pause');
  setIcon(playIcon, PAUSE_PATH);
  syncMediaSession(TRACKS[current]);
}});
audio.addEventListener('pause', () => {{
  playBtn.classList.remove('loading');
  playBtn.setAttribute('aria-label', 'Play');
  setIcon(playIcon, PLAY_PATH);
  syncMediaSession(TRACKS[current]);
}});
audio.addEventListener('waiting', () => playBtn.classList.add('loading'));
audio.addEventListener('playing', () => playBtn.classList.remove('loading'));
audio.addEventListener('ended', () => {{ if (current + 1 < TRACKS.length) load(current + 1, true); }});
audio.addEventListener('error', () => {{
  if (!audio.src) return;
  if (!usingFallback) {{
    load(current, true, {{ fallback: true, startAt: baseOffset + (audio.currentTime || 0) }});
    return;
  }}
  playBtn.classList.remove('loading');
  showError('Could not play this track in your browser. Try downloading it or refreshing the page.');
}});
audio.addEventListener('timeupdate', () => {{
  if (isSeeking) return;
  const dur = (!usingFallback && Number.isFinite(audio.duration) && audio.duration > 0)
    ? audio.duration : (TRACKS[current]?.duration || 0);
  const pos = baseOffset + (audio.currentTime || 0);
  const pct = dur > 0 ? Math.min(100, (pos / dur) * 100) : 0;
  seekBar.value = String(pct);
  seekBar.style.setProperty('--pct', pct.toFixed(2) + '%');
  nowTime.textContent = fmt(pos) + ' / ' + fmt(dur);
}});

seekBar.addEventListener('input', () => {{
  isSeeking = true;
  const dur = (!usingFallback && Number.isFinite(audio.duration) && audio.duration > 0)
    ? audio.duration : (TRACKS[current]?.duration || 0);
  const pct = Math.max(0, Math.min(100, Number(seekBar.value) || 0));
  seekBar.style.setProperty('--pct', pct.toFixed(2) + '%');
  if (dur > 0) nowTime.textContent = fmt((pct / 100) * dur) + ' / ' + fmt(dur);
}});
seekBar.addEventListener('change', () => {{
  isSeeking = false;
  const dur = (!usingFallback && Number.isFinite(audio.duration) && audio.duration > 0)
    ? audio.duration : (TRACKS[current]?.duration || 0);
  if (dur <= 0) return;
  const target = (Number(seekBar.value) / 100) * dur;
  if (usingFallback) {{
    load(current, !audio.paused, {{ fallback: true, startAt: target }});
  }} else {{
    audio.currentTime = target;
  }}
}});

document.addEventListener('keydown', (ev) => {{
  const tag = (ev.target && ev.target.tagName || '').toLowerCase();
  if (tag === 'input' || tag === 'button' || tag === 'a') return;
  if (ev.key === ' ') {{ ev.preventDefault(); playBtn.click(); }}
}});
if ('mediaSession' in navigator && navigator.mediaSession.setActionHandler) {{
  try {{
    navigator.mediaSession.setActionHandler('play', () => audio.play().catch(() => {{}}));
    navigator.mediaSession.setActionHandler('pause', () => audio.pause());
    navigator.mediaSession.setActionHandler('previoustrack', () => load(current - 1, true));
    navigator.mediaSession.setActionHandler('nexttrack', () => load(current + 1, true));
  }} catch (e) {{}}
}}
if (TRACKS.length) load(0, false);
</script>
</body>
</html>"#
    )
}
