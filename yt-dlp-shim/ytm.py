"""YouTube Music search, albums, artists and radio for Octo, through ytmusicapi (no sign-in)."""
import re
import threading

from ytmusicapi import YTMusic

# One client per thread: ytmusicapi promises no thread safety, and gunicorn serves the shim
# from 32 threads.
_local = threading.local()
_BROWSE_ID = re.compile(r"^[A-Za-z0-9_-]{1,128}$")
_ALBUM_TRACK_LIMIT = 100


class InvalidRef(Exception):
    pass


class NoTracks(Exception):
    pass


def client():
    ytm = getattr(_local, "ytm", None)
    if ytm is None:
        ytm = _local.ytm = YTMusic()
    return ytm


def seconds(length):
    """'2:26' or '1:02:03' as seconds; None when it is not a length."""
    if not length or not isinstance(length, str):
        return None
    total = 0
    for part in length.split(":"):
        if not part.isdigit():
            return None
        total = total * 60 + int(part)
    return total


def _largest_thumbnail(thumbnails):
    usable = [
        t for t in (thumbnails or [])
        if isinstance(t, dict) and isinstance(t.get("url"), str) and t["url"].strip()
    ]
    if not usable:
        return None
    wide = [t for t in usable if (t.get("width") or 0) >= 544]
    pool = wide or usable
    best = max(pool, key=lambda t: ((t.get("width") or 0), (t.get("height") or 0)))
    return best["url"].strip()


def _names(item):
    return [
        a.get("name").strip()
        for a in (item.get("artists") or [])
        if isinstance(a, dict) and isinstance(a.get("name"), str) and a.get("name").strip()
    ]


def _artist_ref(item):
    for artist in item.get("artists") or []:
        if isinstance(artist, dict):
            ident = artist.get("id")
            if isinstance(ident, str) and _BROWSE_ID.match(ident.strip()):
                return f"ytm:artist:{ident.strip()}"
    return None


def _year(value):
    if isinstance(value, int) and value > 0:
        return value
    if isinstance(value, str) and value.strip().isdigit():
        year = int(value.strip())
        return year if year > 0 else None
    return None


def _release_type(value):
    if isinstance(value, str) and value.strip():
        return value.strip().lower()
    return None


def _row(item):
    video_id = item.get("videoId")
    title = item.get("title")
    if not video_id or not title:
        return None
    album = item.get("album")
    return {
        "videoId": video_id,
        "title": title,
        "artists": _names(item),
        "artistRef": _artist_ref(item),
        "album": album.get("name") if isinstance(album, dict) else None,
        "durationSeconds": item.get("duration_seconds") or seconds(item.get("length") or item.get("duration")),
        "videoType": item.get("videoType") or ("MUSIC_VIDEO_TYPE_ATV" if item.get("resultType") == "song" else None),
        "artworkUrl": _largest_thumbnail(item.get("thumbnails")),
    }


def _album_row(item, fallback_name=None, fallback_ref=None):
    browse_id = item.get("browseId")
    title = (item.get("title") or "").strip()
    if not browse_id or not title:
        return None
    artists = _names(item)
    if not artists and fallback_name:
        artists = [fallback_name]
    if not artists:
        return None
    playlist_id = item.get("playlistId")
    url = f"https://music.youtube.com/playlist?list={playlist_id}" if isinstance(playlist_id, str) and playlist_id.strip() else None
    row = {
        "albumRef": f"ytm:album:{browse_id}",
        "title": title,
        "artists": artists,
        "artistRef": _artist_ref(item) or fallback_ref,
        "coverArtUrl": _largest_thumbnail(item.get("thumbnails")),
        "year": _year(item.get("year")),
        "releaseType": _release_type(item.get("type")),
        "url": url,
    }
    if isinstance(item.get("trackCount"), int):
        row["trackCount"] = item["trackCount"]
    return row


def _artist_row(item):
    browse_id = item.get("browseId")
    name = (item.get("artist") or item.get("name") or "").strip()
    if not browse_id or not name:
        return None
    return {
        "artistRef": f"ytm:artist:{browse_id}",
        "name": name,
        "imageUrl": _largest_thumbnail(item.get("thumbnails")),
    }


def search(query, filter_name="songs", limit=10):
    rows = client().search(query, filter=filter_name, limit=limit)
    if filter_name == "albums":
        return [r for r in (_album_row(item) for item in rows) if r]
    if filter_name == "artists":
        return [r for r in (_artist_row(item) for item in rows) if r]
    return [r for r in (_row(item) for item in rows) if r]


def _ref_id(ref, prefix):
    ref = (ref or "").strip()
    if not ref.startswith(prefix):
        raise InvalidRef("bad media ref")
    body = ref[len(prefix):].strip()
    if not _BROWSE_ID.match(body):
        raise InvalidRef("bad media ref")
    return body


def _video_track(item, album, fallback_names, fallback_ref, fallback_art, index):
    video_id = item.get("videoId")
    title = (item.get("title") or "").strip()
    if not video_id or not title:
        return None
    album_name = album
    nested_album = item.get("album")
    if isinstance(nested_album, dict) and nested_album.get("name"):
        album_name = nested_album["name"]
    return {
        "youTubeId": video_id,
        "title": title,
        "artists": _names(item) or list(fallback_names),
        "artistRef": _artist_ref(item) or fallback_ref,
        "album": album_name,
        "durationSeconds": item.get("duration_seconds") or seconds(item.get("length") or item.get("duration")),
        "trackNumber": item.get("trackNumber") if isinstance(item.get("trackNumber"), int) else index,
        "artworkUrl": _largest_thumbnail(item.get("thumbnails")) or fallback_art,
        "videoType": item.get("videoType") or "MUSIC_VIDEO_TYPE_ATV",
    }


def _top_songs(browse_id):
    data = client().get_artist(browse_id) or {}
    name = (data.get("name") or "").strip()
    if not name:
        raise NoTracks("no_tracks")
    cover = _largest_thumbnail(data.get("thumbnails"))
    artist_ref = f"ytm:artist:{browse_id}"
    tracks = []
    for item in (data.get("songs") or {}).get("results") or []:
        row = _video_track(item, None, [name], artist_ref, cover, len(tracks) + 1)
        if row is not None:
            tracks.append(row)
        if len(tracks) >= _ALBUM_TRACK_LIMIT:
            break
    if not tracks:
        raise NoTracks("no_tracks")
    return {
        "title": "Top songs",
        "artists": [name],
        "artistRef": artist_ref,
        "coverArtUrl": cover,
        "year": None,
        "releaseType": None,
        "tracks": tracks,
    }


def album(ref):
    ref = (ref or "").strip()
    if ref.startswith("ytm:top:"):
        return _top_songs(_ref_id(ref, "ytm:top:"))
    browse_id = _ref_id(ref, "ytm:album:")
    data = client().get_album(browse_id) or {}
    title = (data.get("title") or "").strip()
    if not title:
        raise NoTracks("no_tracks")
    artists = _names(data)
    artist_ref = _artist_ref(data)
    cover = _largest_thumbnail(data.get("thumbnails"))
    tracks = []
    for item in data.get("tracks") or []:
        row = _video_track(item, title, artists, artist_ref, cover, len(tracks) + 1)
        if row is not None:
            tracks.append(row)
        if len(tracks) >= _ALBUM_TRACK_LIMIT:
            break
    if not tracks:
        raise NoTracks("no_tracks")
    return {
        "title": title,
        "artists": artists,
        "artistRef": artist_ref,
        "coverArtUrl": cover,
        "year": _year(data.get("year")),
        "releaseType": _release_type(data.get("type")),
        "tracks": tracks,
    }


def artist(ref):
    browse_id = _ref_id((ref or "").strip(), "ytm:artist:")
    data = client().get_artist(browse_id) or {}
    name = (data.get("name") or "").strip()
    if not name:
        raise NoTracks("no_tracks")
    image = _largest_thumbnail(data.get("thumbnails"))
    artist_ref = f"ytm:artist:{browse_id}"
    rows = []
    seen = set()
    for section in (data.get("albums") or {}, data.get("singles") or {}):
        for item in section.get("results") or []:
            row = _album_row(item, fallback_name=name, fallback_ref=artist_ref)
            if row is None or row["albumRef"] in seen:
                continue
            seen.add(row["albumRef"])
            rows.append(row)
            if len(rows) >= 50:
                break
        if len(rows) >= 50:
            break
    if not rows:
        songs = (data.get("songs") or {}).get("results") or []
        if songs:
            rows = [{
                "albumRef": f"ytm:top:{browse_id}",
                "title": "Top songs",
                "artists": [name],
                "artistRef": artist_ref,
                "coverArtUrl": image,
                "year": None,
                "releaseType": None,
                "url": None,
                "trackCount": len(songs),
            }]
    return {"name": name, "imageUrl": image, "albums": rows}


def radio(video_id, limit=50):
    playlist = client().get_watch_playlist(videoId=video_id, radio=True, limit=limit)
    return [r for r in (_row(item) for item in playlist.get("tracks") or []) if r]


def artist_radio(name, limit=50):
    """The artist's radio, found through search: its rows carry the radio's playlist id
    (get_artist's radioId can be None on 1.12.3, ytmusicapi #1019). Returns (artist, rows)."""
    for hit in client().search(name, filter="artists", limit=5):
        radio_id = hit.get("radioId")
        if radio_id:
            playlist = client().get_watch_playlist(playlistId=radio_id, limit=limit)
            return hit.get("artist"), [r for r in (_row(item) for item in playlist.get("tracks") or []) if r]
    return None, []
