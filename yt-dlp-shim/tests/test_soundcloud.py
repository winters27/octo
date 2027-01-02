"""SoundCloud search: the row shape Octo reads, the API client and the route."""
import sys
import threading
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
app = pytest.importorskip("app")
soundcloud = pytest.importorskip("soundcloud")


class FakeResponse:
    def __init__(self, status=200, payload=None, text=""):
        self.status_code = status
        self._payload = payload
        self.text = text

    def json(self):
        return self._payload

    def raise_for_status(self):
        if self.status_code >= 400:
            raise RuntimeError(f"HTTP {self.status_code}")


class FakeSession:
    def __init__(self, responses):
        self.responses = list(responses)
        self.calls = []
        self.headers = {}

    def get(self, url, params=None, timeout=None):
        self.calls.append((url, params))
        return self.responses.pop(0)


def _transcodings(*protocols):
    return {"transcodings": [
        {"url": "https://api-v2.soundcloud.com/media/t/stream", "preset": "aac_160k",
         "format": {"protocol": protocol, "mime_type": "audio/mp4"}}
        for protocol in protocols
    ]}


def test_search_maps_playable_rows_and_converts_milliseconds(monkeypatch):
    payload = {
        "collection": [
            {"id": 133642975, "title": "White Rhino (Higher)", "streamable": True,
             "duration": 150646, "permalink_url": "https://soundcloud.com/kmacg4b/white-rhino-higher",
             "artwork_url": "https://i1.sndcdn.com/a.jpg",
             "user": {"id": 640692, "username": "KMAC (G4B)"},
             "media": _transcodings("hls")},
            {"id": 2, "title": "Blocked", "streamable": False, "duration": 1000,
             "user": {"username": "Nobody"}},
            {"id": 3, "title": "No artist", "streamable": True, "duration": 1000, "user": {},
             "media": _transcodings("hls")},
            {"id": 4, "title": "No duration", "streamable": True,
             "permalink_url": "https://soundcloud.com/x/no-duration",
             "user": {"id": 8, "username": "X"}, "media": _transcodings("progressive")},
            {"id": 5, "title": "DRM only", "streamable": True, "duration": 1000,
             "permalink_url": "https://soundcloud.com/x/drm",
             "user": {"username": "X"},
             "media": _transcodings("cbc-encrypted-hls", "ctr-encrypted-hls")},
            {"id": 6, "title": "Geo blocked", "streamable": True, "duration": 1000,
             "permalink_url": "https://soundcloud.com/x/geo", "policy": "BLOCK",
             "user": {"username": "X"}, "media": _transcodings("hls")},
            {"id": 7, "title": "Encrypted and playable", "streamable": True, "duration": 1000,
             "permalink_url": "https://soundcloud.com/x/both",
             "user": {"id": 9, "username": "X", "avatar_url": "https://i1.sndcdn.com/avatar.jpg"},
             "media": _transcodings("cbc-encrypted-hls", "hls")},
        ]
    }
    playlists = {"collection": [{
        "id": 560825, "title": "Sunken Gardens", "track_count": 3,
        "permalink_url": "https://soundcloud.com/kmacg4b/sets/sunken-gardens",
        "artwork_url": "https://i1.sndcdn.com/set.jpg",
        "user": {"id": 640692, "username": "KMAC (G4B)"},
    }]}
    session = FakeSession([FakeResponse(payload=payload), FakeResponse(payload=playlists)])
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    monkeypatch.setattr(soundcloud, "_client", lambda: "cid123")

    rows = soundcloud.search("KMAC White Rhino", 5)

    assert rows == [
        {"mediaRef": "sc:133642975", "albumRef": "sc:p:560825",
         "title": "White Rhino (Higher)", "artists": ["KMAC (G4B)"],
         "artistRef": "sc:u:640692", "album": "Sunken Gardens", "durationSeconds": 151,
         "artworkUrl": "https://i1.sndcdn.com/set.jpg"},
        {"mediaRef": "sc:4", "title": "No duration", "artists": ["X"],
         "artistRef": "sc:u:8", "album": None,
         "durationSeconds": None, "url": "https://soundcloud.com/x/no-duration",
         "artworkUrl": None},
        {"mediaRef": "sc:7", "title": "Encrypted and playable", "artists": ["X"],
         "artistRef": "sc:u:9", "album": None, "durationSeconds": 1,
         "url": "https://soundcloud.com/x/both",
         "artworkUrl": "https://i1.sndcdn.com/avatar.jpg"},
    ]
    assert session.calls == [
        ("https://api-v2.soundcloud.com/search/tracks",
         {"q": "KMAC White Rhino", "limit": 15, "offset": 0, "client_id": "cid123"}),
        ("https://api-v2.soundcloud.com/tracks/133642975/playlists",
         {"limit": 10, "client_id": "cid123"})
    ]


def test_search_uses_only_the_artists_own_playlist_for_the_query_row(monkeypatch):
    payload = {"collection": [
        {"id": 31, "title": "White Rhino", "duration": 150000, "streamable": True,
         "permalink_url": "https://soundcloud.com/white-rhino/white-rhino",
         "artwork_url": "https://i1.sndcdn.com/track.jpg",
         "user": {"id": 77, "username": "White Rhino"},
         "media": _transcodings("hls")},
    ]}
    playlists = {"collection": [
        {"id": 900, "title": "Fan Mix", "track_count": 2,
         "permalink_url": "https://soundcloud.com/fan/sets/fan-mix",
         "artwork_url": "https://i1.sndcdn.com/fan.jpg",
         "user": {"id": 1, "username": "Fan"}},
        {"id": 901, "title": "White Rhino", "track_count": 2,
         "permalink_url": "https://soundcloud.com/white-rhino/sets/white-rhino",
         "artwork_url": "https://i1.sndcdn.com/own.jpg",
         "user": {"id": 77, "username": "White Rhino"}},
    ]}
    session = FakeSession([FakeResponse(payload=payload), FakeResponse(payload=playlists)])
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    monkeypatch.setattr(soundcloud, "_client", lambda: "cid")

    rows = soundcloud.search("White Rhino", 5)

    assert rows == [{
        "mediaRef": "sc:31", "albumRef": "sc:p:901", "title": "White Rhino",
        "artists": ["White Rhino"], "artistRef": "sc:u:77", "album": "White Rhino",
        "durationSeconds": 150, "artworkUrl": "https://i1.sndcdn.com/own.jpg",
    }]


def test_search_playlists_maps_album_rows_and_skips_empty_sets(monkeypatch):
    payload = {
        "collection": [
            {"id": 560825, "title": "Free Speech EP", "track_count": 8,
             "permalink_url": "https://soundcloud.com/linguistics/sets/free-speech-ep",
             "artwork_url": "https://i1.sndcdn.com/set.jpg",
             "user": {"id": 640692, "username": "Linguistics"}},
            {"id": 561, "title": "Empty", "track_count": 0,
             "permalink_url": "https://soundcloud.com/x/sets/empty",
             "user": {"id": 1, "username": "X"}},
            {"id": 562, "title": "No art", "track_count": 2,
             "permalink_url": "https://soundcloud.com/x/sets/no-art",
             "artwork_url": None,
             "user": {"id": 2, "username": "X", "avatar_url": "https://i1.sndcdn.com/av.jpg"}},
        ]
    }
    session = FakeSession([FakeResponse(payload=payload)])
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    monkeypatch.setattr(soundcloud, "_client", lambda: "cid")

    rows = soundcloud.search_playlists("Linguistics", 5)

    assert rows == [
        {"albumRef": "sc:p:560825", "title": "Free Speech EP", "artists": ["Linguistics"],
         "artistRef": "sc:u:640692", "coverArtUrl": "https://i1.sndcdn.com/set.jpg",
         "trackCount": 8, "url": "https://soundcloud.com/linguistics/sets/free-speech-ep"},
        {"albumRef": "sc:p:562", "title": "No art", "artists": ["X"],
         "artistRef": "sc:u:2", "coverArtUrl": "https://i1.sndcdn.com/av.jpg",
         "trackCount": 2, "url": "https://soundcloud.com/x/sets/no-art"},
    ]


def test_soundcloud_artwork_urls_upgrade_to_t500x500():
    assert soundcloud._art_url("https://i1.sndcdn.com/artworks-1-large.jpg") == \
        "https://i1.sndcdn.com/artworks-1-t500x500.jpg"
    assert soundcloud._art_url("https://i1.sndcdn.com/avatars-1-large.jpg") == \
        "https://i1.sndcdn.com/avatars-1-t500x500.jpg"
    assert soundcloud._art_url("https://i1.sndcdn.com/artworks-1-t300x300.jpg") == \
        "https://i1.sndcdn.com/artworks-1-t500x500.jpg"
    assert soundcloud._art_url("https://i1.sndcdn.com/artworks-1-t500x500.jpg") == \
        "https://i1.sndcdn.com/artworks-1-t500x500.jpg"
    assert soundcloud._art_url(None) is None


def test_search_users_maps_artist_rows_and_skips_empty_users(monkeypatch):
    payload = {
        "collection": [
            {"id": 640692, "username": "Linguistics", "track_count": 21, "playlist_count": 2,
             "permalink_url": "https://soundcloud.com/linguistics",
             "avatar_url": "https://i1.sndcdn.com/av.jpg"},
            {"id": 1, "username": "Empty", "track_count": 0, "playlist_count": 0,
             "permalink_url": "https://soundcloud.com/empty", "avatar_url": None},
            {"id": 2, "username": "No name", "track_count": 3, "playlist_count": 0,
             "permalink_url": "https://soundcloud.com/no-name", "avatar_url": None},
        ]
    }
    session = FakeSession([FakeResponse(payload=payload)])
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    monkeypatch.setattr(soundcloud, "_client", lambda: "cid")

    rows = soundcloud.search_users("Linguistics", 5)

    assert rows == [
        {"artistRef": "sc:u:640692", "name": "Linguistics",
         "imageUrl": "https://i1.sndcdn.com/av.jpg", "trackCount": 21,
         "url": "https://soundcloud.com/linguistics"},
        {"artistRef": "sc:u:2", "name": "No name", "imageUrl": None, "trackCount": 3,
         "url": "https://soundcloud.com/no-name"},
    ]


def test_search_refreshes_client_id_once_on_401(monkeypatch):
    payload = {"collection": [{"id": 1, "title": "Free Speech", "streamable": True,
                               "duration": 195000, "permalink_url": "https://soundcloud.com/l/free-speech",
                               "user": {"id": 5, "username": "Linguistics"},
                               "media": _transcodings("hls")}]}
    session = FakeSession([
        FakeResponse(status=401),
        FakeResponse(payload=payload),
        FakeResponse(payload={"collection": []}),
    ])
    seen = []
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    monkeypatch.setattr(soundcloud, "_client_id", "old")
    monkeypatch.setattr(soundcloud, "_fetch_client_id", lambda: "new")
    real_client = soundcloud._client

    def client():
        value = real_client()
        seen.append(value)
        return value

    monkeypatch.setattr(soundcloud, "_client", client)

    rows = soundcloud.search("Linguistics Free Speech", 5)

    assert [r["mediaRef"] for r in rows] == ["sc:1"]
    assert rows[0]["artistRef"] == "sc:u:5"
    assert seen == ["old", "new", "new"]
    assert [call[1]["client_id"] for call in session.calls] == ["old", "new", "new"]


def test_soundcloud_album_returns_ordered_playable_tracks(monkeypatch):
    payload = {
        "id": 560825,
        "title": "Free Speech EP",
        "artwork_url": "https://i1.sndcdn.com/set.jpg",
        "user": {"id": 640692, "username": "Linguistics", "avatar_url": "https://i1.sndcdn.com/av.jpg"},
        "tracks": [
            {"id": 101, "title": "First", "duration": 120000, "streamable": True,
             "permalink_url": "https://soundcloud.com/linguistics/first",
             "artwork_url": "https://i1.sndcdn.com/t1.jpg",
             "user": {"id": 640692, "username": "Linguistics"},
             "media": _transcodings("hls")},
            {"id": 102, "title": "DRM", "duration": 120000, "streamable": True,
             "permalink_url": "https://soundcloud.com/linguistics/drm",
             "user": {"id": 640692, "username": "Linguistics"},
             "media": _transcodings("cbc-encrypted-hls")},
            {"id": 103, "title": "Second", "duration": 180000, "streamable": True,
             "permalink_url": "https://soundcloud.com/linguistics/second",
             "artwork_url": None,
             "user": {"id": 640692, "username": "Linguistics"},
             "media": _transcodings("hls")},
        ],
    }
    session = FakeSession([FakeResponse(payload=payload)])
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    monkeypatch.setattr(soundcloud, "_client", lambda: "cid")

    album = soundcloud.album("sc:p:560825")

    assert album == {
        "title": "Free Speech EP",
        "artist": "Linguistics",
        "artistRef": "sc:u:640692",
        "coverArtUrl": "https://i1.sndcdn.com/set.jpg",
        "tracks": [
            {"mediaRef": "sc:101", "albumRef": "sc:p:560825", "title": "First",
             "artists": ["Linguistics"], "artistRef": "sc:u:640692",
             "album": "Free Speech EP", "durationSeconds": 120,
             "artworkUrl": "https://i1.sndcdn.com/t1.jpg", "trackNumber": 1},
            {"mediaRef": "sc:103", "albumRef": "sc:p:560825", "title": "Second",
             "artists": ["Linguistics"], "artistRef": "sc:u:640692",
             "album": "Free Speech EP", "durationSeconds": 180,
             "artworkUrl": "https://i1.sndcdn.com/set.jpg", "trackNumber": 2},
        ],
    }
    assert session.calls[0][0] == "https://api-v2.soundcloud.com/playlists/560825"


def test_soundcloud_album_resolves_playlist_track_stubs_in_order(monkeypatch):
    payload = {
        "id": 560825,
        "title": "Free Speech EP",
        "artwork_url": "https://i1.sndcdn.com/set.jpg",
        "user": {"id": 640692, "username": "Linguistics", "avatar_url": "https://i1.sndcdn.com/av.jpg"},
        "tracks": [
            {"id": 101, "title": "First", "duration": 120000, "streamable": True,
             "permalink_url": "https://soundcloud.com/linguistics/first",
             "user": {"id": 640692, "username": "Linguistics"},
             "media": _transcodings("hls")},
            {"id": 102, "kind": "track", "policy": "MONETIZE"},
            {"id": 103, "kind": "track", "policy": "MONETIZE"},
        ],
    }
    resolved = [
        {"id": 103, "title": "Third", "duration": 180000, "streamable": True,
         "permalink_url": "https://soundcloud.com/linguistics/third",
         "user": {"id": 640692, "username": "Linguistics"},
         "media": _transcodings("hls")},
        {"id": 102, "title": "Second", "duration": 150000, "streamable": True,
         "permalink_url": "https://soundcloud.com/linguistics/second",
         "user": {"id": 640692, "username": "Linguistics"},
         "media": _transcodings("hls")},
    ]
    session = FakeSession([
        FakeResponse(payload=payload),
        FakeResponse(payload=resolved),
    ])
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    monkeypatch.setattr(soundcloud, "_client", lambda: "cid")

    album = soundcloud.album("sc:p:560825")

    assert [track["title"] for track in album["tracks"]] == ["First", "Second", "Third"]
    assert [track["mediaRef"] for track in album["tracks"]] == ["sc:101", "sc:102", "sc:103"]
    assert [track["trackNumber"] for track in album["tracks"]] == [1, 2, 3]
    assert session.calls[1] == ("https://api-v2.soundcloud.com/tracks",
                                {"ids": "102,103", "client_id": "cid"})


def test_soundcloud_album_all_tracks_uses_user_tracks_and_caps_100(monkeypatch):
    tracks = [
        {"id": 1000 + i, "title": f"Track {i}", "duration": 60000, "streamable": True,
         "permalink_url": f"https://soundcloud.com/u/t{i}",
         "user": {"id": 77, "username": "U"},
         "media": _transcodings("hls")}
        for i in range(105)
    ]
    user = {"id": 77, "username": "U", "avatar_url": "https://i1.sndcdn.com/u.jpg",
            "track_count": 105, "permalink_url": "https://soundcloud.com/u"}
    session = FakeSession([
        FakeResponse(payload=user),
        FakeResponse(payload={"collection": tracks}),
    ])
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    monkeypatch.setattr(soundcloud, "_client", lambda: "cid")

    album = soundcloud.album("sc:ua:77")

    assert album["title"] == "All tracks"
    assert album["artist"] == "U"
    assert album["artistRef"] == "sc:u:77"
    assert album["coverArtUrl"] == "https://i1.sndcdn.com/u.jpg"
    assert len(album["tracks"]) == 100
    assert album["tracks"][0]["mediaRef"] == "sc:1000"
    assert album["tracks"][99]["trackNumber"] == 100
    assert session.calls[1] == ("https://api-v2.soundcloud.com/users/77/tracks",
                                {"limit": 100, "offset": 0, "client_id": "cid"})


def test_soundcloud_album_no_tracks_raises(monkeypatch):
    payload = {"id": 1, "title": "Empty", "user": {"id": 1, "username": "U"}, "tracks": []}
    session = FakeSession([FakeResponse(payload=payload)])
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    monkeypatch.setattr(soundcloud, "_client", lambda: "cid")

    with pytest.raises(soundcloud.NoTracks):
        soundcloud.album("sc:p:1")


def test_soundcloud_artist_lists_sets_and_falls_back_to_all_tracks(monkeypatch):
    user = {"id": 640692, "username": "Linguistics", "avatar_url": "https://i1.sndcdn.com/av.jpg",
            "track_count": 21, "permalink_url": "https://soundcloud.com/linguistics"}
    playlist = {"id": 560825, "title": "Free Speech EP", "track_count": 8,
                "permalink_url": "https://soundcloud.com/linguistics/sets/free-speech-ep",
                "artwork_url": None,
                "user": {"id": 640692, "username": "Linguistics",
                         "avatar_url": "https://i1.sndcdn.com/av.jpg"}}
    session = FakeSession([
        FakeResponse(payload=user),
        FakeResponse(payload={"collection": [playlist]}),
    ])
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    monkeypatch.setattr(soundcloud, "_client", lambda: "cid")

    artist = soundcloud.artist("sc:u:640692")

    assert artist == {
        "name": "Linguistics",
        "imageUrl": "https://i1.sndcdn.com/av.jpg",
        "albums": [{
            "albumRef": "sc:p:560825", "title": "Free Speech EP", "artists": ["Linguistics"],
            "artistRef": "sc:u:640692", "coverArtUrl": "https://i1.sndcdn.com/av.jpg",
            "trackCount": 8, "url": "https://soundcloud.com/linguistics/sets/free-speech-ep",
        }],
    }

    session = FakeSession([
        FakeResponse(payload=user),
        FakeResponse(payload={"collection": []}),
    ])
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    artist = soundcloud.artist("sc:u:640692")
    assert artist["albums"] == [{
        "albumRef": "sc:ua:640692", "title": "All tracks", "artists": ["Linguistics"],
        "artistRef": "sc:u:640692", "coverArtUrl": "https://i1.sndcdn.com/av.jpg",
        "trackCount": 21, "url": "https://soundcloud.com/linguistics",
    }]


def test_fetch_client_id_reads_hydrated_api_client(monkeypatch):
    page = (
        '<script>window.__sc_hydration = [{"hydratable":"apiClient",'
        '"data":{"id":"12345678901234567890","isExpiring":true}}];</script>'
    )
    session = FakeSession([FakeResponse(text=page)])
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    monkeypatch.setattr(soundcloud, "_client_id", None)

    assert soundcloud._fetch_client_id() == "12345678901234567890"
    assert session.calls == [("https://soundcloud.com/", None)]


def test_fetch_client_id_skips_third_party_and_failing_assets(monkeypatch):
    page = (
        '<script src="https://cdn.cookielaw.org/consent/x.js"></script>'
        '<script src="https://a-v2.sndcdn.com/assets/0-a.js"></script>'
        '<script src="https://a-v2.sndcdn.com/assets/1-b.js"></script>'
    )

    class FailingSession(FakeSession):
        def get(self, url, params=None, timeout=None):
            self.calls.append((url, params))
            if "0-a.js" in url:
                raise RuntimeError("blocked")
            return self.responses.pop(0)

    session = FailingSession([
        FakeResponse(text=page),
        FakeResponse(text='client_id:"12345678901234567890"'),
    ])
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    monkeypatch.setattr(soundcloud, "_client_id", None)

    assert soundcloud._fetch_client_id() == "12345678901234567890"
    assert [url for url, _ in session.calls] == [
        "https://soundcloud.com/",
        "https://a-v2.sndcdn.com/assets/0-a.js",
        "https://a-v2.sndcdn.com/assets/1-b.js",
    ]


def test_track_returns_playable_metadata(monkeypatch):
    item = {"title": "Free Speech", "duration": 194000,
            "permalink_url": "https://soundcloud.com/linguistics/free-speech",
            "artwork_url": "https://i1.sndcdn.com/b.jpg", "user": {"username": "Linguistics"}}
    session = FakeSession([FakeResponse(payload=item)])
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    monkeypatch.setattr(soundcloud, "_client", lambda: "cid")

    assert soundcloud.track("10024725") == {
        "title": "Free Speech", "artists": ["Linguistics"], "durationSeconds": 194,
        "url": "https://soundcloud.com/linguistics/free-speech",
        "artworkUrl": "https://i1.sndcdn.com/b.jpg",
    }


@pytest.fixture
def client(monkeypatch):
    with app._SC_LOCK:
        app._SC_CACHE.clear()
    return app.app.test_client()


def test_route_validates_answers_and_caches(client, monkeypatch):
    calls = []
    monkeypatch.setattr(app.soundcloud, "search",
                        lambda q, n: calls.append((q, n)) or [{"mediaRef": "sc:1", "title": q}])
    first = client.get("/sc/search?q=Roads&limit=5").get_json()
    second = client.get("/sc/search?q=roads&limit=5").get_json()
    assert first == {"tracks": [{"mediaRef": "sc:1", "title": "Roads"}]}
    assert second == first
    assert calls == [("Roads", 5)]
    assert client.get("/sc/search").status_code == 400


def test_route_answers_502_on_source_failure(client, monkeypatch):
    def broken(*_):
        raise RuntimeError("boom")
    monkeypatch.setattr(app.soundcloud, "search", broken)
    response = client.get("/sc/search?q=broken")
    assert response.status_code == 502
    assert response.get_json() == {"error": "sc_failed"}


def test_sc_search_kind_switches_payload_and_cache_key(client, monkeypatch):
    calls = []
    monkeypatch.setattr(app.soundcloud, "search",
                        lambda q, n: calls.append(("tracks", q, n)) or [{"mediaRef": "sc:1"}])
    monkeypatch.setattr(app.soundcloud, "search_playlists",
                        lambda q, n: calls.append(("albums", q, n)) or [{"albumRef": "sc:p:2"}])
    monkeypatch.setattr(app.soundcloud, "search_users",
                        lambda q, n: calls.append(("artists", q, n)) or [{"artistRef": "sc:u:3"}])
    assert client.get("/sc/search?q=Roads").get_json() == {"tracks": [{"mediaRef": "sc:1"}]}
    assert client.get("/sc/search?q=Roads&kind=albums").get_json() == {"albums": [{"albumRef": "sc:p:2"}]}
    assert client.get("/sc/search?q=Roads&kind=artists").get_json() == {"artists": [{"artistRef": "sc:u:3"}]}
    assert calls == [("tracks", "Roads", 5), ("albums", "Roads", 5), ("artists", "Roads", 5)]
    assert client.get("/sc/search?q=Roads&kind=bad").status_code == 400


def test_route_album_and_artist_pages_cache_and_validate(client, monkeypatch):
    calls = []
    monkeypatch.setattr(app.soundcloud, "album", lambda ref: calls.append(("album", ref)) or {
        "title": "Set", "artist": "A", "artistRef": "sc:u:1", "coverArtUrl": None,
        "tracks": [{"mediaRef": "sc:9"}],
    })
    monkeypatch.setattr(app.soundcloud, "artist", lambda ref: calls.append(("artist", ref)) or {
        "name": "A", "imageUrl": None, "albums": [],
    })
    assert client.get("/sc/album?ref=sc:p:2").get_json()["title"] == "Set"
    assert client.get("/sc/album?ref=sc:p:2").get_json()["title"] == "Set"
    assert client.get("/sc/artist?ref=sc:u:1").get_json() == {"name": "A", "imageUrl": None, "albums": []}
    assert client.get("/sc/artist?ref=sc:u:1").status_code == 200
    assert calls == [("album", "sc:p:2"), ("artist", "sc:u:1")]
    assert client.get("/sc/album").status_code == 400
    assert client.get("/sc/artist").status_code == 400

    monkeypatch.setattr(app.soundcloud, "album",
                        lambda ref: (_ for _ in ()).throw(RuntimeError("boom")))
    monkeypatch.setattr(app.soundcloud, "artist",
                        lambda ref: (_ for _ in ()).throw(RuntimeError("boom")))
    for path in ("/sc/album?ref=sc:p:404", "/sc/artist?ref=sc:u:404"):
        response = client.get(path)
        assert response.status_code == 502, path
        assert response.get_json() == {"error": "sc_failed"}


def test_soundcloud_refs_validate_and_canonicalize(monkeypatch):
    with pytest.raises(soundcloud.InvalidRef):
        soundcloud._digits("sc:p: 2", "sc:p:")
    with pytest.raises(soundcloud.InvalidRef):
        soundcloud._digits("sc:p:\u00b2", "sc:p:")
    assert soundcloud._digits("sc:p:0007", "sc:p:") == "7"
    payload = {
        "id": 7, "title": "Set",
        "user": {"id": 8, "username": "U", "avatar_url": None},
        "tracks": [{"id": 9, "title": "T", "duration": 60000, "streamable": True,
                    "permalink_url": "https://soundcloud.com/u/t", "user": {"id": 8, "username": "U"},
                    "media": _transcodings("hls")}],
    }
    monkeypatch.setattr(soundcloud, "_session", lambda: FakeSession([FakeResponse(payload=payload)]))
    monkeypatch.setattr(soundcloud, "_client", lambda: "cid")
    album = soundcloud.album("sc:p:0007")
    assert album["tracks"][0]["albumRef"] == "sc:p:7"


def test_sc_album_no_tracks_answers_404(client, monkeypatch):
    def empty(ref):
        raise app.soundcloud.NoTracks("no_tracks")
    monkeypatch.setattr(app.soundcloud, "album", empty)
    response = client.get("/sc/album?ref=sc:p:2")
    assert response.status_code == 404
    assert response.get_json() == {"error": "no_tracks"}


def test_sc_album_bad_ref_answers_400(client, monkeypatch):
    def bad(ref):
        raise app.soundcloud.InvalidRef("bad ref")
    monkeypatch.setattr(app.soundcloud, "album", bad)
    monkeypatch.setattr(app.soundcloud, "artist", bad)
    assert client.get("/sc/album?ref=bc:a:abc").status_code == 400
    assert client.get("/sc/artist?ref=sc:p:2").status_code == 400


def test_route_answers_busy_when_gate_is_held(client, monkeypatch):
    gate = threading.BoundedSemaphore(1)
    gate.acquire()
    monkeypatch.setattr(app, "_SC_GATE", gate)
    monkeypatch.setattr(app, "_SC_GATE_WAIT", 0.05)
    try:
        for path in ("/sc/search?q=busy", "/sc/album?ref=sc:p:99", "/sc/artist?ref=sc:u:99"):
            response = client.get(path)
            assert response.status_code == 503, path
            assert response.get_json() == {"error": "busy"}
    finally:
        gate.release()
