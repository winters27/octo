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

pub fn routes() -> RouteSet {
    RouteSet::new()
        .route("/share/{id}", get(share_page))
        .route_with_head("/share/{id}/stream/{songId}", get(share_stream))
        .route("/share/{id}/cover/{songId}", get(share_cover))
}

async fn share_page(State(state): State<AppState>, Path(id): Path<String>, req: Request) -> Response {
    if state.settings.current().server.mode != ServerMode::Octo {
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

    let songs = match state.own_library.live_store() {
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
    if state.settings.current().server.mode != ServerMode::Octo {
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

    let Some(store) = state.own_library.live_store() else {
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
    let wants_download = share.downloadable
        && req.uri().query().is_some_and(|q| {
            q.split('&')
                .any(|pair| pair == "download=1" || pair == "download=true")
        });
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
    if state.settings.current().server.mode != ServerMode::Octo {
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

    let Some(store) = state.own_library.live_store() else {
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
                r#"<a class="dl" href="/share/{share_id_esc}/stream/{sid}?download=1" title="Download" onclick="event.stopPropagation()">Download</a>"#
            )
        } else {
            String::new()
        };
        rows_html.push_str(&format!(
            r#"<li class="track" data-index="{idx}">
  <span class="num">{}</span>
  <span class="meta">
    <span class="t-title">{t}</span>
    <span class="t-artist">{a}</span>
  </span>
  {dl_link}
  <span class="dur">{dur}</span>
</li>"#,
            idx + 1
        ));
    }

    let art_inner = match songs.first() {
        Some(s) => {
            let first_cover = format!("/share/{share_id_esc}/cover/{}", escape_html(&s.id));
            format!(
                r#"<img id="coverImg" src="{first_cover}" alt="" onerror="this.style.display='none';document.getElementById('artFallback').style.display='block'">
      <span id="artFallback" style="display:none">&#9835;</span>"#
            )
        }
        None => r#"<span id="artFallback">&#9835;</span>"#.to_string(),
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title_esc} | Octo Share</title>
<style>
:root {{
  color-scheme: dark;
  --accent: #34d6cb;
  --accent-soft: rgba(52, 214, 203, 0.15);
  --surface: rgba(16, 18, 23, 0.78);
  --border: rgba(255, 255, 255, 0.09);
  --text: #ffffff;
  --muted: rgba(255, 255, 255, 0.64);
}}
* {{ box-sizing: border-box; }}
body {{
  margin: 0; min-height: 100vh; padding: 28px 18px 48px;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  color: var(--text);
  background:
    radial-gradient(50% 42% at 50% 10%, rgba(52, 214, 203, 0.20), transparent 72%),
    radial-gradient(40% 40% at 85% 22%, rgba(96, 178, 255, 0.14), transparent 68%),
    #080a0d;
}}
.shell {{
  max-width: 720px; margin: 0 auto; border-radius: 22px; overflow: hidden;
  background: linear-gradient(145deg, rgba(19, 21, 26, 0.86), rgba(11, 13, 16, 0.92));
  border: 1px solid var(--border);
  backdrop-filter: blur(28px) saturate(180%); -webkit-backdrop-filter: blur(28px) saturate(180%);
  box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.08), 0 32px 90px rgba(0, 0, 0, 0.68);
}}
.hero {{
  display: flex; gap: 22px; padding: 28px; align-items: center;
  border-bottom: 1px solid var(--border);
}}
.art {{
  width: 128px; height: 128px; border-radius: 16px; flex-shrink: 0;
  background: linear-gradient(135deg, rgba(52, 214, 203, 0.24), rgba(96, 178, 255, 0.24));
  border: 1.5px solid rgba(255, 255, 255, 0.14); overflow: hidden;
  box-shadow: 0 16px 40px rgba(0, 0, 0, 0.55);
  display: grid; place-items: center; font-size: 38px; color: rgba(255,255,255,0.75);
}}
.art img {{ width: 100%; height: 100%; object-fit: cover; display: block; }}
.hero-info {{ min-width: 0; flex: 1; }}
.eyebrow {{ font-size: 12px; letter-spacing: 0.12em; text-transform: uppercase; color: var(--accent); font-weight: 650; }}
h1 {{ margin: 6px 0; font-size: 26px; line-height: 1.2; font-weight: 700; overflow-wrap: anywhere; }}
.sub {{ color: var(--muted); font-size: 14px; }}
.player {{
  padding: 20px 26px; background: rgba(0, 0, 0, 0.22); border-bottom: 1px solid var(--border);
}}
.now {{ display: flex; justify-content: space-between; align-items: baseline; gap: 12px; margin-bottom: 12px; }}
.now-title {{ font-weight: 600; font-size: 15px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }}
.now-time {{ font-variant-numeric: tabular-nums; font-size: 13px; color: var(--muted); flex-shrink: 0; }}
.seek {{
  width: 100%; accent-color: var(--accent); cursor: pointer; height: 6px; margin: 0 0 14px;
}}
.controls {{ display: flex; align-items: center; gap: 10px; }}
button {{
  appearance: none; border: 1px solid var(--border); background: rgba(255,255,255,0.07);
  color: var(--text); border-radius: 999px; padding: 9px 16px; font-size: 14px; font-weight: 600;
  cursor: pointer; transition: background 120ms ease, transform 120ms ease;
}}
button:hover {{ background: rgba(255,255,255,0.14); }}
button.primary {{
  background: #ededed; color: #141619; border-color: transparent; padding: 9px 24px; font-weight: 700;
  box-shadow: 0 0 0 1px rgba(0,0,0,0.5), 0 0 18px rgba(255,255,255,0.14), inset 0 1px 0.5px rgba(255,255,255,0.95);
}}
button.primary:hover {{ background: #ffffff; }}
ul.tracks {{ list-style: none; margin: 0; padding: 10px 12px 14px; }}
li.track {{
  display: flex; align-items: center; gap: 14px; padding: 11px 14px; border-radius: 12px;
  cursor: pointer; transition: background 120ms ease;
}}
li.track:hover {{ background: rgba(255,255,255,0.06); }}
li.track.active {{ background: var(--accent-soft); box-shadow: inset 0 0 0 1px rgba(52, 214, 203, 0.30); }}
.num {{ width: 22px; text-align: right; color: var(--muted); font-size: 13px; font-variant-numeric: tabular-nums; }}
.meta {{ flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 2px; }}
.t-title {{ font-size: 15px; font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }}
.t-artist {{ font-size: 13px; color: var(--muted); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }}
.dur {{ color: var(--muted); font-size: 13px; font-variant-numeric: tabular-nums; }}
a.dl {{
  font-size: 12px; color: var(--accent); text-decoration: none; padding: 4px 11px; font-weight: 600;
  border-radius: 999px; border: 1px solid rgba(52, 214, 203, 0.35);
}}
a.dl:hover {{ background: var(--accent-soft); }}
@media (max-width: 560px) {{
  .hero {{ flex-direction: column; text-align: center; }}
  .art {{ width: 148px; height: 148px; }}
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
      <div class="eyebrow">Shared by {owner_esc}</div>
      <h1>{title_esc}</h1>
      <div class="sub">{subtitle}</div>
    </div>
  </header>
  <section class="player">
    <div class="now">
      <div class="now-title" id="nowTitle">Ready to play</div>
      <div class="now-time" id="nowTime">0:00 / 0:00</div>
    </div>
    <input class="seek" id="seekBar" type="range" min="0" max="100" value="0" step="0.1" aria-label="Seek">
    <div class="controls">
      <button type="button" id="prevBtn">Prev</button>
      <button type="button" class="primary" id="playBtn">Play</button>
      <button type="button" id="nextBtn">Next</button>
    </div>
    <audio id="audio" preload="metadata"></audio>
  </section>
  <ul class="tracks" id="trackList">{rows_html}</ul>
</main>
<script>
const TRACKS = {tracks_json};
const audio = document.getElementById('audio');
const playBtn = document.getElementById('playBtn');
const prevBtn = document.getElementById('prevBtn');
const nextBtn = document.getElementById('nextBtn');
const seekBar = document.getElementById('seekBar');
const nowTitle = document.getElementById('nowTitle');
const nowTime = document.getElementById('nowTime');
const coverImg = document.getElementById('coverImg');
const artFallback = document.getElementById('artFallback');
const rows = Array.from(document.querySelectorAll('li.track'));
let current = 0;

function fmt(sec) {{
  const s = Math.max(0, Math.floor(sec || 0));
  return Math.floor(s / 60) + ':' + String(s % 60).padStart(2, '0');
}}
function load(index, autoplay) {{
  if (!TRACKS.length) return;
  current = ((index % TRACKS.length) + TRACKS.length) % TRACKS.length;
  const t = TRACKS[current];
  audio.src = t.streamUrl;
  nowTitle.textContent = t.title + (t.artist ? ' - ' + t.artist : '');
  nowTime.textContent = '0:00 / ' + fmt(t.duration);
  seekBar.value = '0';
  coverImg.style.display = 'block';
  artFallback.style.display = 'none';
  coverImg.src = t.coverUrl;
  rows.forEach((r, i) => r.classList.toggle('active', i === current));
  if (autoplay) audio.play().catch(() => {{}});
}}
playBtn.addEventListener('click', () => {{
  if (!TRACKS.length) return;
  if (!audio.src) {{ load(0, true); return; }}
  if (audio.paused) audio.play().catch(() => {{}}); else audio.pause();
}});
prevBtn.addEventListener('click', () => load(current - 1, true));
nextBtn.addEventListener('click', () => load(current + 1, true));
rows.forEach((row) => row.addEventListener('click', () => load(Number(row.dataset.index || 0), true)));
audio.addEventListener('play', () => {{ playBtn.textContent = 'Pause'; }});
audio.addEventListener('pause', () => {{ playBtn.textContent = 'Play'; }});
audio.addEventListener('ended', () => {{ if (current + 1 < TRACKS.length) load(current + 1, true); }});
audio.addEventListener('timeupdate', () => {{
  const dur = Number.isFinite(audio.duration) && audio.duration > 0 ? audio.duration : (TRACKS[current]?.duration || 0);
  if (dur > 0) seekBar.value = String((audio.currentTime / dur) * 100);
  nowTime.textContent = fmt(audio.currentTime) + ' / ' + fmt(dur);
}});
seekBar.addEventListener('input', () => {{
  if (Number.isFinite(audio.duration) && audio.duration > 0) {{
    audio.currentTime = (Number(seekBar.value) / 100) * audio.duration;
  }}
}});
if (TRACKS.length) load(0, false);
</script>
</body>
</html>"#
    )
}
