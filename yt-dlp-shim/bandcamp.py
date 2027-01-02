"""Bandcamp search, track pages and album pages for Octo's discovery search."""
import base64
import collections
from concurrent.futures import ThreadPoolExecutor
import html
import json
import re
import threading
import time
import urllib.parse

import curl_cffi.requests as cffi_requests

_SEARCH = "https://bandcamp.com/api/bcsearch_public_api/1/autocomplete_elastic"
_TIMEOUT = 20
_SEARCH_BUDGET = 2.5
_BROWSER = "chrome136"
_PAGE_CACHE_LIMIT = 256

_local = threading.local()
_lock = threading.Lock()
_B64URL = re.compile(r"[A-Za-z0-9_-]+")
_track_pages: "collections.OrderedDict[str, dict]" = collections.OrderedDict()
_album_pages: "collections.OrderedDict[str, dict]" = collections.OrderedDict()


class BandcampError(Exception):
    pass


class InvalidRef(BandcampError):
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
    if not value or len(value) > 4096 or not _B64URL.fullmatch(value):
        raise InvalidRef("bad media ref")
    try:
        raw = base64.b64decode(value + "=" * (-len(value) % 4), altchars=b"-_", validate=True)
        return raw.decode()
    except Exception as e:
        raise InvalidRef("bad media ref") from e


def _https_host(parsed, allowed) -> bool:
    host = (parsed.hostname or "").lower()
    try:
        port = parsed.port
    except ValueError:
        return False
    return (
        parsed.scheme == "https"
        and not parsed.username
        and not parsed.password
        and port in (None, 443)
        and any(host == suffix or host.endswith("." + suffix) for suffix in allowed)
    )


def _album_art_url(url: str | None) -> str | None:
    value = (url or "").strip()
    if not value:
        return None
    return re.sub(r"(/img/)(?!a)(\d+_)", r"\1a\2", value)


def _band_image_url(url: str | None) -> str | None:
    value = (url or "").strip()
    if not value:
        return None
    match = re.search(r"/img/(\d+)_", value)
    if match and match.group(1).startswith("0"):
        return value
    return _album_art_url(value)


def _check_page_url(url: str) -> str:
    parsed = urllib.parse.urlsplit(url)
    if not _https_host(parsed, ("bandcamp.com",)):
        raise BandcampError("not a Bandcamp URL")
    host = (parsed.hostname or "").lower()
    path = parsed.path or "/"
    if len(path) > 1:
        path = path.rstrip("/")
    return urllib.parse.urlunsplit(("https", host, path, "", ""))


def check_stream_url(url: str) -> str:
    parsed = urllib.parse.urlsplit(url)
    if not _https_host(parsed, ("bandcamp.com", "bcbits.com")):
        raise BandcampError("not a Bandcamp stream URL")
    return url


def open_stream(url: str, headers: dict | None = None, timeout=(8, 30), stream: bool = True,
                allow_redirects: bool = False):
    return _session().get(
        check_stream_url(url),
        headers=headers or {},
        timeout=timeout,
        stream=stream,
        allow_redirects=allow_redirects,
    )


def track_ref(url: str) -> str:
    return "bc:t:" + _b64e(_check_page_url(url))


def album_ref(url: str) -> str:
    return "bc:a:" + _b64e(_check_page_url(url))


def _band_url(url: str) -> str:
    cleaned = _check_page_url(url)
    parsed = urllib.parse.urlsplit(cleaned)
    host = (parsed.hostname or "").lower()
    if host == "bandcamp.com" or host in ("www.bandcamp.com", "daily.bandcamp.com"):
        raise InvalidRef("not a band page")
    return f"https://{host}"


def artist_ref(url: str) -> str:
    return "bc:b:" + _b64e(_band_url(url))


def _decode(ref: str, kind: str) -> str:
    prefix = f"bc:{kind}:"
    if not ref.startswith(prefix):
        raise InvalidRef("wrong media ref kind")
    try:
        return _check_page_url(_b64d(ref[len(prefix):]))
    except InvalidRef:
        raise
    except BandcampError as e:
        raise InvalidRef("bad media ref") from e


def validate_ref(ref: str) -> str:
    if ref.startswith("bc:t:"):
        _decode(ref, "t")
        return "t"
    if ref.startswith("bc:a:"):
        _decode(ref, "a")
        return "a"
    if ref.startswith("bc:b:"):
        _band_url(_decode(ref, "b"))
        return "b"
    raise InvalidRef("wrong media ref kind")


def _cache_get(cache, url: str):
    with _lock:
        hit = cache.get(url)
        if hit is not None:
            cache.move_to_end(url)
        return hit


def _cache_put(cache, url: str, data: dict) -> None:
    with _lock:
        cache[url] = data
        cache.move_to_end(url)
        while len(cache) > _PAGE_CACHE_LIMIT:
            cache.popitem(last=False)


def _get_page(url: str, timeout: float, deadline: float | None = None):
    current = _check_page_url(url)
    for _ in range(4):
        if deadline is not None:
            left = deadline - time.monotonic()
            if left <= 0:
                raise BandcampError("search budget exhausted")
            timeout = min(timeout, left)
        response = _session().get(
            current,
            headers={"Accept-Language": "en-AU,en;q=0.9"},
            timeout=max(0.05, timeout),
            allow_redirects=False,
        )
        if response.status_code in (301, 302, 303, 307, 308):
            headers = getattr(response, "headers", {}) or {}
            location = headers.get("location") or headers.get("Location")
            if not location:
                raise BandcampError("redirect without a location")
            current = _check_page_url(urllib.parse.urljoin(current, location))
            continue
        return response
    raise BandcampError("too many redirects")


def _tralbum(
    url: str,
    cache,
    refresh: bool = False,
    timeout: float = _TIMEOUT,
    deadline: float | None = None,
) -> dict:
    if not refresh:
        hit = _cache_get(cache, url)
        if hit is not None:
            return hit
    try:
        response = _get_page(url, timeout, deadline)
    except BandcampError:
        raise
    except Exception as e:
        raise BandcampError(f"request failed: {type(e).__name__}") from e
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
    _cache_put(cache, url, data)
    return data


def _track_page(
    url: str,
    refresh: bool = False,
    timeout: float = _TIMEOUT,
    deadline: float | None = None,
) -> dict:
    return _tralbum(url, _track_pages, refresh, timeout, deadline)


def _album_page(
    url: str,
    refresh: bool = False,
    timeout: float = _TIMEOUT,
    deadline: float | None = None,
) -> dict:
    return _tralbum(url, _album_pages, refresh, timeout, deadline)


def _seconds(value) -> int | None:
    if isinstance(value, (int, float)) and value > 0:
        return round(value)
    return None


def _album_url_for(track_url: str, raw) -> str | None:
    raw = (raw or "").strip()
    if not raw:
        return None
    try:
        return _check_page_url(urllib.parse.urljoin(track_url, raw))
    except BandcampError:
        return None


def _track_row(
    url: str,
    timeout: float = _TIMEOUT,
    deadline: float | None = None,
    album_hint: str | None = None,
    artwork_hint: str | None = None,
) -> dict:
    url = _check_page_url(url)
    data = _track_page(url, timeout=timeout, deadline=deadline)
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
    album_url = _album_url_for(url, data.get("album_url"))
    album = (album_hint or "").strip() or None
    cover = _album_art_url(artwork_hint)
    if album_url and album is None:
        try:
            album_data = _album_page(album_url, timeout=timeout, deadline=deadline)
            album = ((album_data.get("current") or {}).get("title") or "").strip() or None
            if cover is None:
                art_id = album_data.get("art_id")
                cover = _album_art_url(f"https://f4.bcbits.com/img/a{art_id}_10.jpg") if art_id else None
        except BandcampError:
            album = None
    return {
        "mediaRef": track_ref(url),
        "albumRef": album_ref(album_url) if album_url else None,
        "title": title,
        "artists": [artist],
        "artistRef": artist_ref(url),
        "album": album,
        "durationSeconds": _seconds(track.get("duration")),
        "url": url,
        "artworkUrl": cover,
    }


def _autocomplete(query: str) -> list[dict]:
    try:
        response = _session().post(
            _SEARCH,
            json={"search_text": query, "search_filter": "", "full_page": True, "fan_id": None},
            timeout=min(_TIMEOUT, _SEARCH_BUDGET),
        )
        response.raise_for_status()
        return ((response.json() or {}).get("auto") or {}).get("results") or []
    except Exception as e:
        raise BandcampError(f"search failed: {type(e).__name__}") from e


def _item_url(item: dict) -> str:
    url = (item.get("item_url_path") or "").strip()
    if not url.startswith("https://"):
        root = (item.get("item_url_root") or "").rstrip("/")
        path = item.get("item_url_path") or ""
        url = root + (path if path.startswith("/") else "/" + path)
    return _check_page_url(url)


def search(query: str, limit: int = 5) -> list[dict]:
    if not query.strip():
        return []
    deadline = time.monotonic() + _SEARCH_BUDGET
    results = _autocomplete(query)
    candidates = []
    seen_urls = set()
    for item in results:
        if item.get("type") != "t":
            continue
        try:
            url = _item_url(item)
        except BandcampError:
            continue
        if url in seen_urls:
            continue
        seen_urls.add(url)
        candidates.append((url, item))
        if len(candidates) >= max(limit * 4, 20):
            break
    if not candidates:
        return []
    rows = []
    seen_rows = set()
    max_workers = min(4, len(candidates))
    with ThreadPoolExecutor(max_workers=max_workers) as pool:
        futures = [
            pool.submit(
                _track_row,
                url,
                max(0.05, min(_TIMEOUT, deadline - time.monotonic())),
                deadline,
                (item.get("album_name") or "").strip() or None,
                (item.get("img") or "").strip() or None,
            )
            for url, item in candidates[: max(limit * 3, 12)]
        ]
        for future in futures:
            if len(rows) >= limit or time.monotonic() >= deadline:
                break
            try:
                row = future.result(timeout=max(0.01, deadline - time.monotonic()))
            except Exception:
                if time.monotonic() >= deadline:
                    break
                continue
            key = (
                row.get("title", "").strip().lower(),
                tuple(a.strip().lower() for a in row.get("artists", [])),
                (row.get("album") or "").strip().lower(),
            )
            if key in seen_rows:
                continue
            seen_rows.add(key)
            rows.append(row)
    return rows


def search_albums(query: str, limit: int = 5) -> list[dict]:
    if not query.strip():
        return []
    wanted = max(limit, 1)
    rows = []
    seen = set()
    for item in _autocomplete(query):
        if item.get("type") != "a":
            continue
        try:
            url = _item_url(item)
            band = _band_url(item.get("item_url_root") or url)
        except BandcampError:
            continue
        title = (item.get("name") or "").strip()
        artist = (item.get("band_name") or "").strip()
        if not title or not artist:
            continue
        ref = album_ref(url)
        if ref in seen:
            continue
        seen.add(ref)
        rows.append({
            "albumRef": ref,
            "title": title,
            "artists": [artist],
            "artistRef": "bc:b:" + _b64e(band),
            "coverArtUrl": _album_art_url(item.get("img")),
            "url": url,
        })
        if len(rows) >= wanted:
            break
    return rows


def search_artists(query: str, limit: int = 5) -> list[dict]:
    if not query.strip():
        return []
    wanted = max(limit, 1)
    rows = []
    seen_refs = set()
    seen_names = set()
    for item in _autocomplete(query):
        if item.get("type") != "b" or item.get("is_label"):
            continue
        try:
            band = _band_url(item.get("item_url_root") or _item_url(item))
        except BandcampError:
            continue
        name = (item.get("name") or "").strip()
        if not name:
            continue
        ref = "bc:b:" + _b64e(band)
        key = name.casefold()
        if ref in seen_refs or key in seen_names:
            continue
        seen_refs.add(ref)
        seen_names.add(key)
        rows.append({
            "artistRef": ref,
            "name": name,
            "imageUrl": _band_image_url(item.get("img")),
            "url": band,
        })
        if len(rows) >= wanted:
            break
    return rows


def _page_text(url: str) -> str:
    try:
        response = _get_page(url, _TIMEOUT)
    except BandcampError:
        raise
    except Exception as e:
        raise BandcampError(f"request failed: {type(e).__name__}") from e
    if response.status_code != 200:
        raise BandcampError(f"page answered {response.status_code}")
    text = response.text or ""
    if "Client Challenge" in text:
        raise BandcampError("client challenge")
    return text


def _meta_content(text: str, prop: str) -> str | None:
    match = re.search(
        rf'<meta[^>]+property="{re.escape(prop)}"[^>]+content="([^"]*)"', text
    ) or re.search(
        rf'<meta[^>]+content="([^"]*)"[^>]+property="{re.escape(prop)}"', text
    )
    if not match:
        return None
    value = html.unescape(match.group(1)).strip()
    return value or None


def _plain_text(fragment: str) -> str:
    text = re.sub(r"<[^>]+>", " ", fragment)
    return html.unescape(" ".join(text.split())).strip()


def artist(ref: str) -> dict:
    band_url = _band_url(_decode(ref, "b"))
    music_url = band_url + "/music"
    text = _page_text(music_url)
    name = _meta_content(text, "og:title")
    if not name:
        title = re.search(r"<title>(.*?)</title>", text, re.S)
        if title:
            name = re.split(r"\s+[|\u2014-]\s+", html.unescape(title.group(1)).strip())[0].strip() or None
    if not name:
        raise BandcampError("artist has no name")
    image = _band_image_url(_meta_content(text, "og:image"))
    albums = []
    seen = set()
    for match in re.finditer(r'<li[^>]*music-grid-item[^>]*>(.*?)</li>', text, re.S):
        block = match.group(1)
        link = re.search(r'<a[^>]+href="([^"]+)"', block)
        if not link:
            continue
        try:
            album_url = _check_page_url(urllib.parse.urljoin(music_url, html.unescape(link.group(1))))
        except BandcampError:
            continue
        if "/album/" not in urllib.parse.urlsplit(album_url).path:
            continue
        ref_out = album_ref(album_url)
        if ref_out in seen:
            continue
        title_match = re.search(r'<p[^>]*class="[^"]*title[^"]*"[^>]*>(.*?)</p>', block, re.S)
        if not title_match:
            continue
        title_html = re.split(r"<br|<span", title_match.group(1), maxsplit=1, flags=re.I)[0]
        title = _plain_text(title_html)
        if not title:
            continue
        img = re.search(r'<img[^>]+src="([^"]+)"', block)
        cover = None
        if img:
            raw_cover = html.unescape(img.group(1)).strip()
            if raw_cover:
                cover = urllib.parse.urljoin(music_url, raw_cover)
        seen.add(ref_out)
        albums.append({
            "albumRef": ref_out,
            "title": title,
            "artists": [name],
            "artistRef": "bc:b:" + _b64e(band_url),
            "coverArtUrl": _album_art_url(cover),
            "url": album_url,
        })
        if len(albums) >= 50:
            break
    if not albums:
        raise BandcampError("artist has no albums")
    return {"name": name, "imageUrl": image, "albums": albums}


def album(ref: str) -> dict:
    album_url = _decode(ref, "a")
    data = _album_page(album_url)
    current = data.get("current") or {}
    title = (current.get("title") or "").strip()
    artist = (data.get("artist") or current.get("artist") or "").strip()
    if not title or not artist:
        raise BandcampError("album has no title or artist")
    art_id = data.get("art_id")
    cover_url = _album_art_url(f"https://f4.bcbits.com/img/a{art_id}_10.jpg") if art_id else None
    album_artist_ref = artist_ref(album_url)
    tracks = []
    seen = set()
    for track in data.get("trackinfo") or []:
        track_id = track.get("track_id") or track.get("id")
        title_link = track.get("title_link")
        track_title = (track.get("title") or "").strip()
        if not track_id or not title_link or not track_title:
            continue
        try:
            track_url = _check_page_url(urllib.parse.urljoin(album_url, title_link))
        except BandcampError:
            continue
        if track_url in seen:
            continue
        seen.add(track_url)
        tracks.append({
            "mediaRef": track_ref(track_url),
            "albumRef": album_ref(album_url),
            "title": track_title,
            "artists": [(track.get("artist") or artist).strip()],
            "artistRef": album_artist_ref,
            "album": title,
            "durationSeconds": _seconds(track.get("duration")),
            "trackNumber": track.get("track_num"),
            "artworkUrl": cover_url,
        })
    if not tracks:
        raise BandcampError("album has no tracks")
    return {
        "title": title,
        "artist": artist,
        "artistRef": album_artist_ref,
        "coverArtUrl": cover_url,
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
    raw_stream = ((item.get("file") or {}).get("mp3-128") or "").strip()
    if not title or not artist or not raw_stream:
        raise BandcampError("track page has no playable stream")
    stream_url = check_stream_url(raw_stream)
    album_url = _album_url_for(url, data.get("album_url"))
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
