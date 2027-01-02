"""Bandcamp search and album endpoints: row mapping, refs, pages and the routes."""
import html
import json
import sys
import threading
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
app = pytest.importorskip("app")
import bandcamp


class FakeResponse:
    def __init__(self, status=200, payload=None, text="", headers=None):
        self.status_code = status
        self._payload = payload
        self.text = text
        self.headers = headers or {}

    def json(self):
        return self._payload

    def raise_for_status(self):
        if self.status_code >= 400:
            raise RuntimeError(f"HTTP {self.status_code}")


def tralbum_page(data: dict) -> str:
    attr = html.escape(json.dumps(data), quote=True)
    return f'<html><div data-tralbum="{attr}"></div></html>'


class FakeSession:
    def __init__(self, api_results, pages):
        self.api_results = api_results
        self.pages = pages
        self.calls = []
        self.posts = []
        self.headers = {}

    def post(self, url, json=None, timeout=None):
        self.calls.append(("POST", url))
        self.posts.append(json)
        return FakeResponse(payload={"auto": {"results": self.api_results}})

    def get(self, url, headers=None, timeout=None, allow_redirects=None):
        self.calls.append(("GET", url))
        page = self.pages.get(url)
        if page is None:
            return FakeResponse(status=404, text="missing")
        if isinstance(page, Exception):
            raise page
        return page


ALBUM_URL = "https://linguistics.bandcamp.com/album/free-speech-ep"
TRACK_URL = "https://linguistics.bandcamp.com/track/linguistics-2"
ART = "https://f4.bcbits.com/img/a3718120825_3.jpg"
ALBUM_TITLE = "Free Speech EP"
ALBUM_ARTIST = "Linguistics & Charlie P"


def track_page():
    data = {
        "artist": ALBUM_ARTIST,
        "album_url": "/album/free-speech-ep",
        "current": {"title": "Linguistics", "type": "track"},
        "trackinfo": [{
            "id": 1179454253, "track_id": 1179454253, "title": "Linguistics",
            "artist": None, "duration": 193.0, "track_num": 1,
            "title_link": "/track/linguistics-2", "file": {"mp3-128": "https://p4.bcbits.com/download/linguistics.mp3"},
        }],
    }
    return tralbum_page(data)


def album_page():
    data = {
        "artist": ALBUM_ARTIST,
        "art_id": 3718120825,
        "album_url": None,
        "current": {"title": ALBUM_TITLE, "type": "album", "id": 1563053691},
        "trackinfo": [
            {"id": 1179454253, "track_id": 1179454253, "title": "Linguistics",
             "artist": None, "duration": 193.0, "track_num": 1,
             "title_link": "/track/linguistics-2", "file": {"mp3-128": "https://p4.bcbits.com/download/linguistics.mp3"}},
            {"id": 3993819690, "track_id": 3993819690, "title": "Free Speech EP",
             "artist": None, "duration": 195.0, "track_num": 2,
             "title_link": "/track/free-speech-ep", "file": {"mp3-128": "https://p4.bcbits.com/download/free-speech.mp3"}},
        ],
    }
    return tralbum_page(data)


def search_results():
    return [
        {"type": "t", "id": 1179454253, "name": "Linguistics", "band_name": ALBUM_ARTIST,
         "album_name": ALBUM_TITLE, "album_id": 1563053691,
         "item_url_root": "https://linguistics.bandcamp.com",
         "item_url_path": TRACK_URL, "img": ART},
        {"type": "t", "id": 999, "name": "Challenged", "band_name": ALBUM_ARTIST,
         "album_name": ALBUM_TITLE, "album_id": 1563053691,
         "item_url_root": "https://linguistics.bandcamp.com",
         "item_url_path": "https://linguistics.bandcamp.com/track/challenged", "img": ART},
        {"type": "t", "id": 1000, "name": "Offline", "band_name": ALBUM_ARTIST,
         "album_name": ALBUM_TITLE, "album_id": 1563053691,
         "item_url_root": "https://linguistics.bandcamp.com",
         "item_url_path": "https://linguistics.bandcamp.com/track/offline", "img": ART},
        {"type": "a", "id": 1563053691, "name": ALBUM_TITLE, "band_name": ALBUM_ARTIST,
         "item_url_root": "https://linguistics.bandcamp.com",
         "item_url_path": ALBUM_URL, "img": ART},
    ]


def fake_search_session():
    pages = {
        TRACK_URL: FakeResponse(text=track_page()),
        ALBUM_URL: FakeResponse(text=album_page()),
        "https://linguistics.bandcamp.com/track/challenged": FakeResponse(text="<html>Client Challenge</html>"),
        "https://linguistics.bandcamp.com/track/offline": RuntimeError("connection reset"),
    }
    return FakeSession(search_results(), pages)


def test_search_maps_rows_and_round_trips_refs(monkeypatch):
    session = fake_search_session()
    monkeypatch.setattr(bandcamp, "_session", lambda: session)
    bandcamp.reset_cache()

    rows = bandcamp.search("Linguistics Free Speech", 5)

    track_ref = "bc:t:" + bandcamp._b64e(TRACK_URL)
    album_ref = "bc:a:" + bandcamp._b64e(ALBUM_URL)
    assert rows == [{
        "mediaRef": track_ref, "albumRef": album_ref, "title": "Linguistics",
        "artists": [ALBUM_ARTIST], "artistRef": "bc:b:" + bandcamp._b64e("https://linguistics.bandcamp.com"),
        "album": ALBUM_TITLE, "durationSeconds": 193,
        "url": TRACK_URL, "artworkUrl": ART,
    }]
    assert ("POST", "https://bandcamp.com/api/bcsearch_public_api/1/autocomplete_elastic") in session.calls
    assert session.posts == [{
        "search_text": "Linguistics Free Speech", "search_filter": "", "full_page": True, "fan_id": None,
    }]
    assert ("GET", TRACK_URL) in session.calls
    assert ("GET", ALBUM_URL) not in session.calls, "autocomplete's album name saves the album page fetch"


def test_album_returns_ordered_tracks(monkeypatch):
    session = fake_search_session()
    monkeypatch.setattr(bandcamp, "_session", lambda: session)
    bandcamp.reset_cache()
    ref = bandcamp.album_ref(ALBUM_URL)

    album = bandcamp.album(ref)

    assert album == {
        "title": ALBUM_TITLE, "artist": ALBUM_ARTIST,
        "artistRef": "bc:b:" + bandcamp._b64e("https://linguistics.bandcamp.com"),
        "coverArtUrl": "https://f4.bcbits.com/img/a3718120825_10.jpg",
        "tracks": [
            {"mediaRef": "bc:t:" + bandcamp._b64e(TRACK_URL), "albumRef": ref,
             "title": "Linguistics", "artists": [ALBUM_ARTIST],
             "artistRef": "bc:b:" + bandcamp._b64e("https://linguistics.bandcamp.com"),
             "album": ALBUM_TITLE, "durationSeconds": 193, "trackNumber": 1,
             "artworkUrl": "https://f4.bcbits.com/img/a3718120825_10.jpg"},
            {"mediaRef": "bc:t:" + bandcamp._b64e("https://linguistics.bandcamp.com/track/free-speech-ep"),
             "albumRef": ref, "title": "Free Speech EP", "artists": [ALBUM_ARTIST],
             "artistRef": "bc:b:" + bandcamp._b64e("https://linguistics.bandcamp.com"),
             "album": ALBUM_TITLE, "durationSeconds": 195, "trackNumber": 2,
             "artworkUrl": "https://f4.bcbits.com/img/a3718120825_10.jpg"},
        ],
    }


def test_track_returns_stream_url_and_refreshes_on_request(monkeypatch):
    session = fake_search_session()
    monkeypatch.setattr(bandcamp, "_session", lambda: session)
    bandcamp.reset_cache()
    ref = bandcamp.track_ref(TRACK_URL)

    track = bandcamp.track(ref)
    assert track == {
        "title": "Linguistics", "artists": [ALBUM_ARTIST], "album": ALBUM_TITLE,
        "durationSeconds": 193, "streamUrl": "https://p4.bcbits.com/download/linguistics.mp3",
        "size": None, "url": TRACK_URL,
    }
    calls = len(session.calls)
    bandcamp.track(ref)
    assert len(session.calls) == calls
    bandcamp.track(ref, refresh=True)
    assert len(session.calls) > calls


def test_session_uses_chrome136_impersonation(monkeypatch):
    made = []

    class Session:
        def __init__(self, impersonate=None):
            made.append(impersonate)
            self.headers = {}

    monkeypatch.setattr(bandcamp.cffi_requests, "Session", Session)
    bandcamp.reset_cache()
    bandcamp._session()
    assert made == ["chrome136"]


def test_stream_requests_use_the_browser_session(monkeypatch):
    calls = []

    class Response:
        status_code = 206
        headers = {"Content-Type": "audio/mpeg"}

        def close(self):
            calls.append(("close",))

    class Session:
        def get(self, url, headers=None, timeout=None, stream=None, allow_redirects=None):
            calls.append(("get", url, dict(headers or {}), stream, allow_redirects))
            return Response()

    session = Session()
    monkeypatch.setattr(bandcamp, "_session", lambda: session)
    response = bandcamp.open_stream(
        "https://p4.bcbits.com/track.mp3", headers={"Range": "bytes=0-9"}
    )
    assert response.status_code == 206
    assert calls == [
        ("get", "https://p4.bcbits.com/track.mp3", {"Range": "bytes=0-9"}, True, False)
    ]


def test_album_drops_duplicate_track_rows(monkeypatch):
    data = {
        "artist": ALBUM_ARTIST,
        "art_id": 3718120825,
        "album_url": None,
        "current": {"title": ALBUM_TITLE, "type": "album", "id": 1563053691},
        "trackinfo": [
            {"id": 1179454253, "track_id": 1179454253, "title": "Linguistics",
             "artist": None, "duration": 193.0, "track_num": 1,
             "title_link": "/track/linguistics-2"},
            {"id": 1179454253, "track_id": 1179454253, "title": "Linguistics",
             "artist": None, "duration": 193.0, "track_num": 1,
             "title_link": "/track/linguistics-2"},
        ],
    }
    session = FakeSession([], {ALBUM_URL: FakeResponse(text=tralbum_page(data))})
    monkeypatch.setattr(bandcamp, "_session", lambda: session)
    bandcamp.reset_cache()

    album = bandcamp.album(bandcamp.album_ref(ALBUM_URL))

    assert len(album["tracks"]) == 1
    assert album["tracks"][0]["title"] == "Linguistics"


def test_standalone_track_has_no_album_ref_and_leaves_no_fake_album(monkeypatch):
    data = {
        "artist": "Solo Artist",
        "album_url": None,
        "current": {"title": "Single", "type": "track"},
        "trackinfo": [{
            "id": 7, "track_id": 7, "title": "Single", "artist": "Solo Artist",
            "duration": 120.0, "title_link": "/track/single",
            "file": {"mp3-128": "https://p4.bcbits.com/download/single.mp3"},
        }],
    }
    session = FakeSession([], {
        TRACK_URL: FakeResponse(text=tralbum_page(data)),
    })
    monkeypatch.setattr(bandcamp, "_session", lambda: session)
    bandcamp.reset_cache()

    row = bandcamp._track_row(TRACK_URL)
    track = bandcamp.track(bandcamp.track_ref(TRACK_URL))

    assert row["album"] is None
    assert row["albumRef"] is None
    assert track["album"] is None
    assert [url for method, url in session.calls if method == "GET"] == [TRACK_URL]


def test_bad_hosts_and_redirects_are_refused(monkeypatch):
    for url in (
        "https://evilbandcamp.com/track/x",
        "http://linguistics.bandcamp.com/track/x",
        "https://bandcamp.com.evil.example/track/x",
        "https://user@linguistics.bandcamp.com/track/x",
    ):
        with pytest.raises(bandcamp.BandcampError):
            bandcamp.track_ref(url)
    with pytest.raises(bandcamp.InvalidRef):
        bandcamp.track("bc:t:!!!")
    with pytest.raises(bandcamp.BandcampError):
        bandcamp.check_stream_url("https://169.254.169.254/latest/meta-data")
    with pytest.raises(bandcamp.BandcampError):
        bandcamp.check_stream_url("https://evilbcbits.com/x.mp3")

    session = FakeSession([], {
        TRACK_URL: FakeResponse(
            status=302, text="", headers={"location": "https://169.254.169.254/latest"}
        ),
    })
    monkeypatch.setattr(bandcamp, "_session", lambda: session)
    bandcamp.reset_cache()
    with pytest.raises(bandcamp.BandcampError):
        bandcamp._track_page(TRACK_URL)
    assert session.calls == [("GET", TRACK_URL)]
    with pytest.raises(bandcamp.InvalidRef):
        bandcamp.validate_ref("bc:t:" + bandcamp._b64e("https://bandcamp.com:99999/x"))
    for bad in ("!!!", "YQ==", "a+b", "a/b"):
        with pytest.raises(bandcamp.InvalidRef):
            bandcamp.validate_ref("bc:t:" + bad)
    with pytest.raises(bandcamp.InvalidRef):
        bandcamp.validate_ref("bc:t:" + "A" * 4097)


def test_get_page_stops_at_its_deadline(monkeypatch):
    import time

    session = FakeSession([], {})
    monkeypatch.setattr(bandcamp, "_session", lambda: session)
    monkeypatch.setattr(bandcamp, "_track_pages", {})
    with pytest.raises(bandcamp.BandcampError):
        bandcamp._get_page(TRACK_URL, timeout=1, deadline=time.monotonic() - 1)
    assert session.calls == []


@pytest.fixture
def client():
    with app._BC_LOCK:
        app._BC_CACHE.clear()
    return app.app.test_client()


def test_search_route_validates_caches_and_maps_failure(client, monkeypatch):
    calls = []
    monkeypatch.setattr(app.bandcamp, "search",
                        lambda q, n: calls.append((q, n)) or [{"mediaRef": "bc:t:x", "title": q}])
    first = client.get("/bc/search?q=Roads&limit=5")
    second = client.get("/bc/search?q=roads&limit=5")
    assert first.status_code == 200
    assert first.get_json() == {"tracks": [{"mediaRef": "bc:t:x", "title": "Roads"}]}
    assert second.get_json() == first.get_json()
    assert calls == [("Roads", 5)]
    assert client.get("/bc/search").status_code == 400

    calls.clear()
    background = client.get("/bc/search?q=bg-only&limit=5&bg=1")
    assert background.status_code == 200
    assert calls == [("bg-only", 5)]
    calls.clear()
    assert client.get("/bc/search?q=bg-only&limit=5").get_json() == {"tracks": [{"mediaRef": "bc:t:x", "title": "bg-only"}]}
    assert len(calls) == 1
    assert client.get("/bc/search?q=bg-only&limit=5").status_code == 200
    assert len(calls) == 1

    monkeypatch.setattr(app.bandcamp, "search", lambda *_: (_ for _ in ()).throw(RuntimeError("boom")))
    response = client.get("/bc/search?q=broken")
    assert response.status_code == 502
    assert response.get_json() == {"error": "bc_failed"}


def test_album_route_answers_404_when_missing(client, monkeypatch):
    calls = []
    album = {"title": "T", "artist": "A", "tracks": [{"mediaRef": "bc:t:x", "title": "X"}]}
    monkeypatch.setattr(app.bandcamp, "album", lambda ref: calls.append(ref) or album)
    response = client.get("/bc/album?ref=bc:a:x")
    assert response.status_code == 200
    assert response.get_json() == album
    assert calls == ["bc:a:x"]
    assert client.get("/bc/album").status_code == 400

    monkeypatch.setattr(app.bandcamp, "album", lambda *_: {"title": "T", "artist": "A", "tracks": []})
    empty = client.get("/bc/album?ref=bc:a:empty")
    assert empty.status_code == 404
    assert empty.get_json() == {"error": "bc_album_missing"}

    monkeypatch.setattr(app.bandcamp, "album", lambda *_: (_ for _ in ()).throw(RuntimeError("challenge")))
    missing = client.get("/bc/album?ref=bc:a:missing")
    assert missing.status_code == 404
    assert missing.get_json() == {"error": "bc_album_missing"}


def test_album_route_rejects_a_malformed_ref(client):
    bad = client.get("/bc/album?ref=not-a-ref")
    assert bad.status_code == 400
    assert bad.get_json() == {"error": "bc_bad_ref"}


def test_search_albums_maps_autocomplete_albums_without_page_fetch(monkeypatch):
    results = [
        {"type": "a", "id": 1563053691, "name": ALBUM_TITLE, "band_name": ALBUM_ARTIST,
         "item_url_root": "https://linguistics.bandcamp.com",
         "item_url_path": ALBUM_URL, "img": ART},
        {"type": "a", "id": 2, "name": ALBUM_TITLE, "band_name": ALBUM_ARTIST,
         "item_url_root": "https://linguistics.bandcamp.com",
         "item_url_path": ALBUM_URL, "img": ART},
        {"type": "a", "id": 3, "name": "Relative", "band_name": "Relative Band",
         "item_url_root": "https://relative.bandcamp.com",
         "item_url_path": "/album/relative", "img": None},
        {"type": "t", "id": 4, "name": "Track", "band_name": "X",
         "item_url_root": "https://x.bandcamp.com", "item_url_path": "/track/x"},
    ]
    session = FakeSession(results, {})
    monkeypatch.setattr(bandcamp, "_session", lambda: session)

    rows = bandcamp.search_albums("Linguistics", 5)

    assert rows == [
        {"albumRef": "bc:a:" + bandcamp._b64e(ALBUM_URL), "title": ALBUM_TITLE,
         "artists": [ALBUM_ARTIST],
         "artistRef": "bc:b:" + bandcamp._b64e("https://linguistics.bandcamp.com"),
         "coverArtUrl": ART, "url": ALBUM_URL},
        {"albumRef": "bc:a:" + bandcamp._b64e("https://relative.bandcamp.com/album/relative"),
         "title": "Relative", "artists": ["Relative Band"],
         "artistRef": "bc:b:" + bandcamp._b64e("https://relative.bandcamp.com"),
         "coverArtUrl": None, "url": "https://relative.bandcamp.com/album/relative"},
    ]
    assert [method for method, _ in session.calls] == ["POST"]


def test_album_and_band_art_urls_add_the_a_prefix_only_for_artwork():
    assert bandcamp._album_art_url("https://f4.bcbits.com/img/3718120825_3.jpg") == \
        "https://f4.bcbits.com/img/a3718120825_3.jpg"
    assert bandcamp._album_art_url("https://f4.bcbits.com/img/a3718120825_3.jpg") == \
        "https://f4.bcbits.com/img/a3718120825_3.jpg"
    assert bandcamp._band_image_url("https://f4.bcbits.com/img/3917135213_23.jpg") == \
        "https://f4.bcbits.com/img/a3917135213_23.jpg"
    assert bandcamp._band_image_url("https://f4.bcbits.com/img/0024377663_23.jpg") == \
        "https://f4.bcbits.com/img/0024377663_23.jpg"


def test_search_artists_maps_bands_and_skips_labels(monkeypatch):
    results = [
        {"type": "b", "id": 1, "name": "Linguistics", "is_label": False,
         "item_url_root": "https://linguistics.bandcamp.com", "img": ART},
        {"type": "b", "id": 2, "name": "Linguistics", "is_label": False,
         "item_url_root": "https://linguistics.bandcamp.com", "img": ART},
        {"type": "b", "id": 3, "name": "Linguistics Records", "is_label": True,
         "item_url_root": "https://linguisticsrecords.bandcamp.com", "img": ART},
        {"type": "b", "id": 4, "name": "Burial", "is_label": False,
         "item_url_root": "https://burial.bandcamp.com", "img": None},
        {"type": "a", "id": 5, "name": "Untrue", "band_name": "Burial",
         "item_url_root": "https://burial.bandcamp.com", "item_url_path": "/album/untrue"},
    ]
    session = FakeSession(results, {})
    monkeypatch.setattr(bandcamp, "_session", lambda: session)

    rows = bandcamp.search_artists("Linguistics", 5)

    assert rows == [
        {"artistRef": "bc:b:" + bandcamp._b64e("https://linguistics.bandcamp.com"),
         "name": "Linguistics", "imageUrl": ART,
         "url": "https://linguistics.bandcamp.com"},
        {"artistRef": "bc:b:" + bandcamp._b64e("https://burial.bandcamp.com"),
         "name": "Burial", "imageUrl": None, "url": "https://burial.bandcamp.com"},
    ]


def artist_music_page():
    return """<html><head>
<title>Music | Linguistics</title>
<meta property="og:title" content="Linguistics" />
<meta property="og:image" content="https://f4.bcbits.com/img/0001689803_23.jpg" />
</head><body>
<li data-item-id="album-1146447065" data-band-id="2013037933" class="music-grid-item square">
  <a href="/album/ups-and-downs-ep">
    <div class="art"><img src="https://f4.bcbits.com/img/a1474586949_2.jpg" alt="" /></div>
    <p class="title">Ups and Downs EP</p>
  </a>
</li>
<li class="music-grid-item square">
  <a href="/album/free-speech-ep">
    <div class="art"><img src="https://f4.bcbits.com/img/a3718120825_2.jpg" alt="" /></div>
    <p class="title">Free Speech EP</p>
  </a>
</li>
</body></html>"""


def test_artist_parses_music_page_albums_titles_and_covers(monkeypatch):
    music = "https://linguistics.bandcamp.com/music"
    session = FakeSession([], {music: FakeResponse(text=artist_music_page())})
    monkeypatch.setattr(bandcamp, "_session", lambda: session)
    bandcamp.reset_cache()

    artist = bandcamp.artist("bc:b:" + bandcamp._b64e("https://linguistics.bandcamp.com"))

    assert artist == {
        "name": "Linguistics",
        "imageUrl": "https://f4.bcbits.com/img/0001689803_23.jpg",
        "albums": [
            {"albumRef": "bc:a:" + bandcamp._b64e("https://linguistics.bandcamp.com/album/ups-and-downs-ep"),
             "title": "Ups and Downs EP", "artists": ["Linguistics"],
             "artistRef": "bc:b:" + bandcamp._b64e("https://linguistics.bandcamp.com"),
             "coverArtUrl": "https://f4.bcbits.com/img/a1474586949_2.jpg",
             "url": "https://linguistics.bandcamp.com/album/ups-and-downs-ep"},
            {"albumRef": "bc:a:" + bandcamp._b64e(ALBUM_URL),
             "title": "Free Speech EP", "artists": ["Linguistics"],
             "artistRef": "bc:b:" + bandcamp._b64e("https://linguistics.bandcamp.com"),
             "coverArtUrl": "https://f4.bcbits.com/img/a3718120825_2.jpg",
             "url": ALBUM_URL},
        ],
    }
    assert session.calls == [("GET", music)]


def test_artist_challenge_answers_source_failure(monkeypatch):
    music = "https://linguistics.bandcamp.com/music"
    session = FakeSession([], {music: FakeResponse(text="<html>Client Challenge</html>")})
    monkeypatch.setattr(bandcamp, "_session", lambda: session)
    with pytest.raises(bandcamp.BandcampError):
        bandcamp.artist("bc:b:" + bandcamp._b64e("https://linguistics.bandcamp.com"))


def test_artist_ref_validates_band_root():
    ref = bandcamp.artist_ref("https://linguistics.bandcamp.com")
    assert ref == "bc:b:" + bandcamp._b64e("https://linguistics.bandcamp.com")
    assert bandcamp.validate_ref(ref) == "b"
    for url in ("https://bandcamp.com", "https://www.bandcamp.com", "https://daily.bandcamp.com"):
        with pytest.raises(bandcamp.BandcampError):
            bandcamp.artist_ref(url)
        with pytest.raises(bandcamp.InvalidRef):
            bandcamp.validate_ref("bc:b:" + bandcamp._b64e(url))
        with pytest.raises(bandcamp.InvalidRef):
            bandcamp.artist("bc:b:" + bandcamp._b64e(url))
    with pytest.raises(bandcamp.InvalidRef):
        bandcamp.validate_ref("bc:b:!!!")


def test_bc_search_kind_and_artist_routes(client, monkeypatch):
    calls = []
    monkeypatch.setattr(app.bandcamp, "search",
                        lambda q, n: calls.append(("tracks", q, n)) or [{"mediaRef": "bc:t:x"}])
    monkeypatch.setattr(app.bandcamp, "search_albums",
                        lambda q, n: calls.append(("albums", q, n)) or [{"albumRef": "bc:a:x"}])
    monkeypatch.setattr(app.bandcamp, "search_artists",
                        lambda q, n: calls.append(("artists", q, n)) or [{"artistRef": "bc:b:x"}])
    assert client.get("/bc/search?q=Roads").get_json() == {"tracks": [{"mediaRef": "bc:t:x"}]}
    assert client.get("/bc/search?q=Roads&kind=albums").get_json() == {"albums": [{"albumRef": "bc:a:x"}]}
    assert client.get("/bc/search?q=Roads&kind=artists").get_json() == {"artists": [{"artistRef": "bc:b:x"}]}
    assert calls == [("tracks", "Roads", 5), ("albums", "Roads", 5), ("artists", "Roads", 5)]
    assert client.get("/bc/search?q=Roads&kind=bad").status_code == 400

    album = {"name": "Linguistics", "imageUrl": None, "albums": []}
    artist_calls = []
    monkeypatch.setattr(app.bandcamp, "artist",
                        lambda ref: artist_calls.append(ref) or album)
    assert client.get("/bc/artist?ref=bc:b:cached").get_json() == album
    assert client.get("/bc/artist?ref=bc:b:cached").get_json() == album
    assert artist_calls == ["bc:b:cached"]
    monkeypatch.setattr(app.bandcamp, "artist",
                        lambda ref: (_ for _ in ()).throw(app.bandcamp.InvalidRef("bad")))
    assert client.get("/bc/artist?ref=bad").status_code == 400
    monkeypatch.setattr(app.bandcamp, "artist",
                        lambda ref: (_ for _ in ()).throw(app.bandcamp.BandcampError("challenge")))
    assert client.get("/bc/artist?ref=bc:b:missing").status_code == 502


def test_bc_artist_busy_gate_and_invalid_band_ref(client, monkeypatch):
    gate = threading.BoundedSemaphore(1)
    gate.acquire()
    monkeypatch.setattr(app, "_BC_GATE", gate)
    monkeypatch.setattr(app, "_BC_GATE_WAIT", 0.05)
    try:
        for path in ("/bc/search?q=busy", "/bc/artist?ref=bc:b:busy"):
            response = client.get(path)
            assert response.status_code == 503, path
            assert response.get_json() == {"error": "busy"}
    finally:
        gate.release()
    apex = "bc:b:" + bandcamp._b64e("https://bandcamp.com")
    response = client.get(f"/bc/artist?ref={apex}")
    assert response.status_code == 400
    assert response.get_json() == {"error": "bc_bad_ref"}
