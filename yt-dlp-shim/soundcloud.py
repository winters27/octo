"""SoundCloud public search and track lookup for Octo's discovery search."""
import re
import threading
import time
import urllib.parse

import requests

_API = "https://api-v2.soundcloud.com"
_WEB = "https://soundcloud.com/"
_TIMEOUT = 6
_USER_AGENT = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/136 Safari/537.36"

_local = threading.local()
_lock = threading.Lock()
_client_id = None
_API_CLIENT = re.compile(
    r'"hydratable"\s*:\s*"apiClient"\s*,\s*"data"\s*:\s*\{\s*"id"\s*:\s*"([0-9A-Za-z]{20,})"'
)


class SoundCloudError(Exception):
    pass


def reset_client_id() -> None:
    global _client_id
    with _lock:
        _client_id = None


def _session() -> requests.Session:
    session = getattr(_local, "session", None)
    if session is None:
        session = _local.session = requests.Session()
        session.headers["User-Agent"] = _USER_AGENT
    return session


def _soundcloud_asset(url: str) -> bool:
    host = (urllib.parse.urlsplit(url).hostname or "").lower()
    return host == "soundcloud.com" or host.endswith(".soundcloud.com") or host.endswith(".sndcdn.com")


_ASSET_MAX = 12
_ASSET_BYTES = 2 * 1024 * 1024
_CLIENT_ID_WAIT = 12.0


def _fetch_client_id() -> str:
    started = time.monotonic()
    page = _session().get(_WEB, timeout=min(_TIMEOUT, _CLIENT_ID_WAIT))
    page.raise_for_status()
    match = _API_CLIENT.search(page.text)
    if match:
        return match.group(1)
    assets = re.findall(r'src="(https://[^"]+\.js[^"]*)"', page.text)
    fetched = 0
    for asset in assets:
        if fetched >= _ASSET_MAX or time.monotonic() - started >= _CLIENT_ID_WAIT:
            break
        if not _soundcloud_asset(asset):
            continue
        fetched += 1
        try:
            script = _session().get(asset, timeout=min(_TIMEOUT, max(0.5, _CLIENT_ID_WAIT - (time.monotonic() - started))))
        except Exception:
            continue
        if script.status_code != 200:
            continue
        text = script.text or ""
        if len(text.encode("utf-8", "ignore")) > _ASSET_BYTES:
            continue
        match = re.search(r'client_id\s*[:=]\s*["\']([0-9A-Za-z]{20,})["\']', text)
        if match:
            return match.group(1)
    raise SoundCloudError("client id not found")


def _client() -> str:
    global _client_id
    if _client_id:
        return _client_id
    with _lock:
        if not _client_id:
            _client_id = _fetch_client_id()
        return _client_id


def _get_json(path: str, params: dict = None):
    for attempt in range(2):
        query = dict(params or {})
        query["client_id"] = _client()
        response = _session().get(_API + path, params=query, timeout=_TIMEOUT)
        if response.status_code == 401 and attempt == 0:
            reset_client_id()
            continue
        response.raise_for_status()
        return response.json()
    raise SoundCloudError("client id refused")


def _artist(item: dict) -> str:
    user = item.get("user") or {}
    return (user.get("username") or "").strip()


def _seconds(milliseconds) -> int | None:
    if isinstance(milliseconds, (int, float)) and milliseconds > 0:
        return round(milliseconds / 1000)
    return None


def _playable(item: dict) -> bool:
    if not item.get("streamable") or item.get("policy") == "BLOCK":
        return False
    media = item.get("media")
    if not isinstance(media, dict):
        return False
    for transcoding in media.get("transcodings") or []:
        if not transcoding.get("url"):
            continue
        preset = (transcoding.get("preset") or "").partition("_")[0]
        protocol = ((transcoding.get("format") or {}).get("protocol") or "").lower()
        if preset != "abr" and not protocol.startswith(("cbc-", "ctr-")):
            return True
    return False


def search(query: str, limit: int = 5) -> list[dict]:
    if not query.strip():
        return []
    wanted = max(limit, 1)
    fetch = min(max(wanted * 3, 10), 50)
    data = _get_json("/search/tracks", {"q": query, "limit": fetch, "offset": 0})
    rows = []
    seen = set()
    for item in data.get("collection") or []:
        if not _playable(item):
            continue
        title = (item.get("title") or "").strip()
        artist = _artist(item)
        url = (item.get("permalink_url") or "").strip()
        if not title or not artist or not url:
            continue
        track_id = item.get("id")
        if not track_id or track_id in seen:
            continue
        seen.add(track_id)
        rows.append({
            "mediaRef": f"sc:{track_id}",
            "title": title,
            "artists": [artist],
            "album": None,
            "durationSeconds": _seconds(item.get("duration")),
            "url": url,
            "artworkUrl": item.get("artwork_url"),
        })
        if len(rows) >= wanted:
            break
    return rows


def track(track_id: str) -> dict:
    track_id = str(track_id).strip()
    if not track_id.isdigit():
        raise SoundCloudError("bad track id")
    item = _get_json(f"/tracks/{track_id}")
    title = (item.get("title") or "").strip()
    artist = _artist(item)
    if not title or not artist:
        raise SoundCloudError("track has no title or artist")
    return {
        "title": title,
        "artists": [artist],
        "durationSeconds": _seconds(item.get("duration")),
        "url": item.get("permalink_url") or "",
        "artworkUrl": item.get("artwork_url"),
    }
