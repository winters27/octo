"""Bandcamp search, track pages and album pages for Octo's discovery search."""
import base64
import html
import json
import re
import threading
import urllib.parse

import curl_cffi.requests as cffi_requests

_SEARCH = "https://bandcamp.com/api/bcsearch_public_api/1/autocomplete_elastic"
_TIMEOUT = 20
_BROWSER = "chrome136"

_local = threading.local()
_lock = threading.Lock()
_track_pages = {}
_album_pages = {}


class BandcampError(Exception):
    pass


def reset_cache() -> None:
    with _lock:
        _track_pages.clear()
        _album_pages.clear()
    _local.session = None


def _session() -> cffi_requests.Session:
    session = getattr(_local, "session", None)
    if session is None:
        session = _local.session = cffi_requests.Session(impersonate=_BROWSER)
    return session


def _b64e(value: str) -> str:
    return base64.urlsafe_b64encode(value.encode()).decode().rstrip("=")


def _b64d(value: str) -> str:
    try:
        return base64.urlsafe_b64decode(value + "=" * (-len(value) % 4)).decode()
    except Exception as e:
        raise BandcampError("bad media ref") from e


def _check_url(url: str) -> str:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme != "https" or not parsed.netloc.endswith("bandcamp.com"):
        raise BandcampError("not a Bandcamp URL")
    return url


def track_ref(url: str) -> str:
    return "bc:t:" + _b64e(_check_url(url))


def album_ref(url: str) -> str:
    return "bc:a:" + _b64e(_check_url(url))


def _decode(ref: str, kind: str) -> str:
    prefix = f"bc:{kind}:"
    if not ref.startswith(prefix):
        raise BandcampError("wrong media ref kind")
    return _check_url(_b64d(ref[len(prefix):]))


def _tralbum(url: str, cache: dict, refresh: bool = False) -> dict:
    if not refresh:
        with _lock:
            hit = cache.get(url)
        if hit is not None:
            return hit
    response = _session().get(url, headers={"Accept-Language": "en-AU,en;q=0.9"}, timeout=_TIMEOUT)
    if response.status_code != 200:
        raise BandcampError(f"page answered {response.status_code}")
    if "Client Challenge" in response.text:
        raise BandcampError("client challenge")
    match = re.search(r'data-tralbum="([^"]+)"', response.text)
    if not match:
        raise BandcampError("no data-tralbum")
    try:
        data = json.loads(html.unescape(match.group(1)))
    except json.JSONDecodeError as e:
        raise BandcampError("bad data-tralbum") from e
    with _lock:
        cache[url] = data
    return data


def _track_page(url: str, refresh: bool = False) -> dict:
    return _tralbum(url, _track_pages, refresh)


def _album_page(url: str, refresh: bool = False) -> dict:
    return _tralbum(url, _album_pages, refresh)


def _seconds(value) -> int | None:
    if isinstance(value, (int, float)) and value > 0:
        return round(value)
    return None


def _track_row(url: str) -> dict:
    data = _track_page(url)
    tracks = data.get("trackinfo") or []
    if not tracks:
        raise BandcampError("track page has no track")
    track = tracks[0]
    title = (track.get("title") or "").strip()
    if not title:
        raise BandcampError("track has no title")
    artist = (track.get("artist") or data.get("artist") or "").strip()
    if not artist:
        raise BandcampError("track has no artist")
    album_url = urllib.parse.urljoin(url, data.get("album_url") or "")
    album = None
    cover = None
    if album_url:
        try:
            album_data = _album_page(album_url)
            album = ((album_data.get("current") or {}).get("title") or "").strip() or None
            art_id = album_data.get("art_id")
            cover = f"https://f4.bcbits.com/img/{art_id}_10.jpg" if art_id else None
        except BandcampError:
            album = None
    return {
        "mediaRef": track_ref(url),
        "albumRef": album_ref(album_url) if album_url else None,
        "title": title,
        "artists": [artist],
        "album": album,
        "durationSeconds": _seconds(track.get("duration")),
        "url": url,
        "artworkUrl": cover,
    }


def search(query: str, limit: int = 5) -> list[dict]:
    if not query.strip():
        return []
    response = _session().post(
        _SEARCH,
        json={"search_text": query, "search_filter": "", "full_page": True, "fan_id": None},
        timeout=_TIMEOUT,
    )
    response.raise_for_status()
    results = ((response.json() or {}).get("auto") or {}).get("results") or []
    rows = []
    for item in results:
        if item.get("type") != "t":
            continue
        url = (item.get("item_url_path") or "").strip()
        if not url.startswith("https://"):
            root = (item.get("item_url_root") or "").rstrip("/")
            path = item.get("item_url_path") or ""
            url = root + (path if path.startswith("/") else "/" + path)
        try:
            row = _track_row(url)
        except BandcampError:
            continue
        if item.get("img"):
            row["artworkUrl"] = item["img"]
        rows.append(row)
        if len(rows) >= limit:
            break
    return rows


def album(ref: str) -> dict:
    album_url = _decode(ref, "a")
    data = _album_page(album_url)
    current = data.get("current") or {}
    title = (current.get("title") or "").strip()
    artist = (data.get("artist") or current.get("artist") or "").strip()
    if not title or not artist:
        raise BandcampError("album has no title or artist")
    art_id = data.get("art_id")
    tracks = []
    for track in data.get("trackinfo") or []:
        track_id = track.get("track_id") or track.get("id")
        title_link = track.get("title_link")
        track_title = (track.get("title") or "").strip()
        if not track_id or not title_link or not track_title:
            continue
        track_url = urllib.parse.urljoin(album_url, title_link)
        tracks.append({
            "mediaRef": track_ref(track_url),
            "albumRef": ref,
            "title": track_title,
            "artists": [(track.get("artist") or artist).strip()],
            "album": title,
            "durationSeconds": _seconds(track.get("duration")),
            "trackNumber": track.get("track_num"),
        })
    return {
        "title": title,
        "artist": artist,
        "coverArtUrl": f"https://f4.bcbits.com/img/{art_id}_10.jpg" if art_id else None,
        "tracks": tracks,
    }


def track(ref: str, refresh: bool = False) -> dict:
    url = _decode(ref, "t")
    data = _track_page(url, refresh=refresh)
    tracks = data.get("trackinfo") or []
    if not tracks:
        raise BandcampError("track page has no track")
    item = tracks[0]
    title = (item.get("title") or "").strip()
    artist = (item.get("artist") or data.get("artist") or "").strip()
    stream_url = ((item.get("file") or {}).get("mp3-128") or "").strip()
    if not title or not artist or not stream_url:
        raise BandcampError("track page has no playable stream")
    album_url = urllib.parse.urljoin(url, data.get("album_url") or "")
    album_title = None
    if album_url:
        try:
            album_data = _album_page(album_url)
            album_title = ((album_data.get("current") or {}).get("title") or "").strip() or None
        except BandcampError:
            album_title = None
    return {
        "title": title,
        "artists": [artist],
        "album": album_title,
        "durationSeconds": _seconds(item.get("duration")),
        "streamUrl": stream_url,
        "size": None,
        "url": url,
    }
