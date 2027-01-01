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
    def __init__(self, status=200, payload=None, text=""):
        self.status_code = status
        self._payload = payload
        self.text = text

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
        self.headers = {}

    def post(self, url, json=None, timeout=None):
        self.calls.append(("POST", url))
        return FakeResponse(payload={"auto": {"results": self.api_results}})

    def get(self, url, headers=None, timeout=None):
        self.calls.append(("GET", url))
        if url not in self.pages:
            return FakeResponse(status=404, text="missing")
        return self.pages[url]


ALBUM_URL = "https://linguistics.bandcamp.com/album/free-speech-ep"
TRACK_URL = "https://linguistics.bandcamp.com/track/linguistics-2"
ART = "https://f4.bcbits.com/img/3718120825_3.jpg"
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
            "title_link": "/track/linguistics-2", "file": {"mp3-128": "https://bc.example/linguistics.mp3"},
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
             "title_link": "/track/linguistics-2", "file": {"mp3-128": "https://bc.example/linguistics.mp3"}},
            {"id": 3993819690, "track_id": 3993819690, "title": "Free Speech EP",
             "artist": None, "duration": 195.0, "track_num": 2,
             "title_link": "/track/free-speech-ep", "file": {"mp3-128": "https://bc.example/free-speech.mp3"}},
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
        {"type": "a", "id": 1563053691, "name": ALBUM_TITLE, "band_name": ALBUM_ARTIST,
         "item_url_root": "https://linguistics.bandcamp.com",
         "item_url_path": ALBUM_URL, "img": ART},
    ]


def fake_search_session():
    pages = {
        TRACK_URL: FakeResponse(text=track_page()),
        ALBUM_URL: FakeResponse(text=album_page()),
        "https://linguistics.bandcamp.com/track/challenged": FakeResponse(text="<html>Client Challenge</html>"),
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
        "artists": [ALBUM_ARTIST], "album": ALBUM_TITLE, "durationSeconds": 193,
        "url": TRACK_URL, "artworkUrl": ART,
    }]
    assert ("POST", "https://bandcamp.com/api/bcsearch_public_api/1/autocomplete_elastic") in session.calls
    assert ("GET", TRACK_URL) in session.calls
    assert ("GET", ALBUM_URL) in session.calls


def test_album_returns_ordered_tracks(monkeypatch):
    session = fake_search_session()
    monkeypatch.setattr(bandcamp, "_session", lambda: session)
    bandcamp.reset_cache()
    ref = bandcamp.album_ref(ALBUM_URL)

    album = bandcamp.album(ref)

    assert album == {
        "title": ALBUM_TITLE, "artist": ALBUM_ARTIST,
        "coverArtUrl": "https://f4.bcbits.com/img/3718120825_10.jpg",
        "tracks": [
            {"mediaRef": "bc:t:" + bandcamp._b64e(TRACK_URL), "albumRef": ref,
             "title": "Linguistics", "artists": [ALBUM_ARTIST], "album": ALBUM_TITLE,
             "durationSeconds": 193, "trackNumber": 1},
            {"mediaRef": "bc:t:" + bandcamp._b64e("https://linguistics.bandcamp.com/track/free-speech-ep"),
             "albumRef": ref, "title": "Free Speech EP", "artists": [ALBUM_ARTIST],
             "album": ALBUM_TITLE, "durationSeconds": 195, "trackNumber": 2},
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
        "durationSeconds": 193, "streamUrl": "https://bc.example/linguistics.mp3",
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

    monkeypatch.setattr(app.bandcamp, "search", lambda *_: (_ for _ in ()).throw(RuntimeError("boom")))
    response = client.get("/bc/search?q=broken")
    assert response.status_code == 502
    assert response.get_json() == {"error": "bc_failed"}


def test_album_route_answers_404_when_missing(client, monkeypatch):
    calls = []
    monkeypatch.setattr(app.bandcamp, "album",
                        lambda ref: calls.append(ref) or {"title": "T", "artist": "A", "tracks": []})
    response = client.get("/bc/album?ref=bc:a:x")
    assert response.status_code == 200
    assert response.get_json() == {"title": "T", "artist": "A", "tracks": []}
    assert calls == ["bc:a:x"]
    assert client.get("/bc/album").status_code == 400

    monkeypatch.setattr(app.bandcamp, "album", lambda *_: (_ for _ in ()).throw(RuntimeError("challenge")))
    missing = client.get("/bc/album?ref=bc:a:missing")
    assert missing.status_code == 404
    assert missing.get_json() == {"error": "bc_album_missing"}
