"""SoundCloud public search, albums and artists for Octo's discovery search."""
import re
import threading
import time
import urllib.parse

import requests

_API = "https://api-v2.soundcloud.com"
_WEB = "https://soundcloud.com/"
_TIMEOUT = 6
_USER_AGENT = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/136 Safari/537.36"
_TRACK_LIMIT = 100

_local = threading.local()
_lock = threading.Lock()
_client_id = None
_API_CLIENT = re.compile(
    r'"hydratable"\s*:\s*"apiClient"\s*,\s*"data"\s*:\s*\{\s*"id"\s*:\s*"([0-9A-Za-z]{20,})"'
)


class SoundCloudError(Exception):
    pass


class InvalidRef(SoundCloudError):
    pass


class NoTracks(SoundCloudError):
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


def _art_url(url) -> str | None:
    value = (url or "").strip()
    if not value:
        return None
    return re.sub(r"-(?:large|small|mini|tiny|t\d+x\d+)\.(jpg|jpeg|png)$", r"-t500x500.\1", value, flags=re.I)


def _user_ref(user_id) -> str | None:
    if isinstance(user_id, bool):
        return None
    if isinstance(user_id, int) and user_id > 0:
        return f"sc:u:{user_id}"
    if isinstance(user_id, str):
        body = user_id.strip()
        if body and body.isascii() and body.isdigit() and int(body) > 0:
            return f"sc:u:{body.lstrip('0') or '0'}"
    return None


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


def _track_row(item: dict, album: str | None = None, album_ref: str | None = None,
               track_number: int | None = None, fallback_art: str | None = None) -> dict | None:
    title = (item.get("title") or "").strip()
    artist = _artist(item)
    url = (item.get("permalink_url") or "").strip()
    track_id = item.get("id")
    if not title or not artist or not url or not track_id:
        return None
    user = item.get("user") or {}
    row = {
        "mediaRef": f"sc:{track_id}",
        "title": title,
        "artists": [artist],
        "artistRef": _user_ref(user.get("id")),
        "album": album,
        "durationSeconds": _seconds(item.get("duration")),
        "artworkUrl": _art_url(item.get("artwork_url") or fallback_art or user.get("avatar_url")),
    }
    if album_ref is not None:
        row["albumRef"] = album_ref
        if track_number is not None:
            row["trackNumber"] = track_number
    else:
        row["url"] = url
    return row


def _album_row(item: dict) -> dict | None:
    playlist_id = item.get("id")
    title = (item.get("title") or "").strip()
    user = item.get("user") or {}
    artist = (user.get("username") or "").strip()
    url = (item.get("permalink_url") or "").strip()
    track_count = item.get("track_count")
    if not playlist_id or not title or not artist or not url:
        return None
    if isinstance(track_count, int) and track_count <= 0:
        return None
    artwork = _art_url(item.get("artwork_url") or user.get("avatar_url"))
    return {
        "albumRef": f"sc:p:{playlist_id}",
        "title": title,
        "artists": [artist],
        "artistRef": _user_ref(user.get("id")),
        "coverArtUrl": artwork,
        "trackCount": track_count if isinstance(track_count, int) else None,
        "url": url,
    }


def _artist_row(item: dict) -> dict | None:
    user_id = item.get("id")
    name = (item.get("username") or "").strip()
    url = (item.get("permalink_url") or "").strip()
    if not user_id or not name or not url:
        return None
    tracks = item.get("track_count")
    playlists = item.get("playlist_count")
    if isinstance(tracks, int) and isinstance(playlists, int) and tracks <= 0 and playlists <= 0:
        return None
    return {
        "artistRef": f"sc:u:{user_id}",
        "name": name,
        "imageUrl": _art_url(item.get("avatar_url")),
        "trackCount": tracks if isinstance(tracks, int) else None,
        "url": url,
    }


def _query_words(value: str) -> set[str]:
    return {word for word in re.findall(r"[a-z0-9]+", (value or "").lower()) if len(word) >= 2}


def _row_matches_query(query: str, row: dict) -> bool:
    words = _query_words(query)
    if not words:
        return False
    artists = _query_words(" ".join(row.get("artists") or []))
    title = _query_words(row.get("title") or "")
    return bool(words & artists) and bool(words & title)


def _own_playlist(user_ref: str | None, track_id) -> dict | None:
    if not user_ref or track_id is None:
        return None
    try:
        data = _get_json(f"/tracks/{track_id}/playlists", {"limit": 10})
    except Exception:
        return None
    for item in (data or {}).get("collection") or []:
        if not isinstance(item, dict):
            continue
        if _user_ref((item.get("user") or {}).get("id")) != user_ref:
            continue
        playlist = _album_row(item)
        if playlist is not None:
            return playlist
    return None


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
        row = _track_row(item)
        if row is None or row["mediaRef"] in seen:
            continue
        seen.add(row["mediaRef"])
        if _row_matches_query(query, row):
            playlist = _own_playlist(row.get("artistRef"), item.get("id"))
            if playlist is not None:
                linked = _track_row(
                    item,
                    album=playlist["title"],
                    album_ref=playlist["albumRef"],
                    track_number=None,
                    fallback_art=playlist.get("coverArtUrl"),
                )
                if linked is not None:
                    if playlist.get("coverArtUrl"):
                        linked["artworkUrl"] = playlist["coverArtUrl"]
                    row = linked
        rows.append(row)
        if len(rows) >= wanted:
            break
    return rows


def search_playlists(query: str, limit: int = 5) -> list[dict]:
    if not query.strip():
        return []
    wanted = max(limit, 1)
    fetch = min(max(wanted * 3, 10), 50)
    data = _get_json("/search/playlists", {"q": query, "limit": fetch, "offset": 0})
    rows = []
    seen = set()
    for item in data.get("collection") or []:
        row = _album_row(item)
        if row is None or row["albumRef"] in seen:
            continue
        seen.add(row["albumRef"])
        rows.append(row)
        if len(rows) >= wanted:
            break
    return rows


def search_users(query: str, limit: int = 5) -> list[dict]:
    if not query.strip():
        return []
    wanted = max(limit, 1)
    fetch = min(max(wanted * 3, 10), 50)
    data = _get_json("/search/users", {"q": query, "limit": fetch, "offset": 0})
    rows = []
    seen = set()
    for item in data.get("collection") or []:
        row = _artist_row(item)
        if row is None or row["artistRef"] in seen:
            continue
        seen.add(row["artistRef"])
        rows.append(row)
        if len(rows) >= wanted:
            break
    return rows


def _digits(value: str, prefix: str) -> str:
    if not value.startswith(prefix):
        raise InvalidRef("bad media ref")
    body = value[len(prefix):]
    if not body or not body.isascii() or not body.isdigit():
        raise InvalidRef("bad media ref")
    return body.lstrip("0") or "0"


def _resolve_playlist_tracks(items) -> list[dict]:
    items = [item for item in (items or []) if isinstance(item, dict)]
    missing = list(dict.fromkeys(
        str(item["id"])
        for item in items
        if item.get("id") is not None and not item.get("title") and not _playable(item)
    ))
    if not missing:
        return items
    resolved = {}
    for start in range(0, len(missing), 50):
        chunk = missing[start:start + 50]
        try:
            data = _get_json("/tracks", {"ids": ",".join(chunk)})
        except Exception:
            continue
        for track in data or []:
            if isinstance(track, dict) and track.get("id") is not None:
                resolved[str(track["id"])] = track
    rows = []
    for item in items:
        if item.get("title") or _playable(item):
            rows.append(item)
            continue
        full = resolved.get(str(item.get("id")))
        if full is not None:
            rows.append(full)
    return rows


def _album_tracks(items, album: str, album_ref: str, fallback_art: str | None) -> list[dict]:
    rows = []
    seen = set()
    for item in items or []:
        if not _playable(item):
            continue
        row = _track_row(item, album=album, album_ref=album_ref,
                         track_number=len(rows) + 1, fallback_art=fallback_art)
        if row is None or row["mediaRef"] in seen:
            continue
        seen.add(row["mediaRef"])
        rows.append(row)
        if len(rows) >= _TRACK_LIMIT:
            break
    return rows


def album(ref: str) -> dict:
    ref = (ref or "").strip()
    if ref.startswith("sc:p:"):
        playlist_id = _digits(ref, "sc:p:")
        canonical = f"sc:p:{playlist_id}"
        data = _get_json(f"/playlists/{playlist_id}")
        title = (data.get("title") or "").strip()
        user = data.get("user") or {}
        artist = (user.get("username") or "").strip()
        if not title or not artist:
            raise SoundCloudError("playlist has no title or artist")
        art = _art_url(data.get("artwork_url") or user.get("avatar_url"))
        rows = _album_tracks(_resolve_playlist_tracks(data.get("tracks")), title, canonical, art)
        if not rows:
            raise NoTracks("no_tracks")
        return {
            "title": title,
            "artist": artist,
            "artistRef": _user_ref(user.get("id")),
            "coverArtUrl": art,
            "tracks": rows,
        }
    if ref.startswith("sc:ua:"):
        user_id = _digits(ref, "sc:ua:")
        canonical = f"sc:ua:{user_id}"
        user = _get_json(f"/users/{user_id}")
        artist = (user.get("username") or "").strip()
        if not artist:
            raise SoundCloudError("user has no name")
        art = _art_url(user.get("avatar_url"))
        tracks = _get_json(f"/users/{user_id}/tracks", {"limit": _TRACK_LIMIT, "offset": 0})
        rows = _album_tracks((tracks or {}).get("collection"), "All tracks", canonical, art)
        if not rows:
            raise NoTracks("no_tracks")
        return {
            "title": "All tracks",
            "artist": artist,
            "artistRef": _user_ref(user_id),
            "coverArtUrl": art,
            "tracks": rows,
        }
    raise InvalidRef("bad album ref")


def artist(ref: str) -> dict:
    user_id = _digits((ref or "").strip(), "sc:u:")
    user = _get_json(f"/users/{user_id}")
    name = (user.get("username") or "").strip()
    if not name:
        raise SoundCloudError("user has no name")
    image = _art_url(user.get("avatar_url"))
    data = _get_json(f"/users/{user_id}/playlists", {"limit": 20, "offset": 0})
    albums = []
    seen = set()
    for item in (data or {}).get("collection") or []:
        row = _album_row(item)
        if row is None or row["albumRef"] in seen:
            continue
        seen.add(row["albumRef"])
        albums.append(row)
        if len(albums) >= 20:
            break
    if not albums and isinstance(user.get("track_count"), int) and user["track_count"] > 0:
        albums = [{
            "albumRef": f"sc:ua:{user_id}",
            "title": "All tracks",
            "artists": [name],
            "artistRef": f"sc:u:{user_id}",
            "coverArtUrl": image,
            "trackCount": user.get("track_count"),
            "url": user.get("permalink_url") or "",
        }]
    return {"name": name, "imageUrl": image, "albums": albums}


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
        "artworkUrl": _art_url(item.get("artwork_url")),
    }
