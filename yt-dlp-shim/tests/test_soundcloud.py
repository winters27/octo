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
             "artwork_url": "https://i1.sndcdn.com/a.jpg", "user": {"username": "KMAC (G4B)"},
             "media": _transcodings("hls")},
            {"id": 2, "title": "Blocked", "streamable": False, "duration": 1000,
             "user": {"username": "Nobody"}},
            {"id": 3, "title": "No artist", "streamable": True, "duration": 1000, "user": {},
             "media": _transcodings("hls")},
            {"id": 4, "title": "No duration", "streamable": True,
             "permalink_url": "https://soundcloud.com/x/no-duration",
             "user": {"username": "X"}, "media": _transcodings("progressive")},
            {"id": 5, "title": "DRM only", "streamable": True, "duration": 1000,
             "permalink_url": "https://soundcloud.com/x/drm",
             "user": {"username": "X"},
             "media": _transcodings("cbc-encrypted-hls", "ctr-encrypted-hls")},
            {"id": 6, "title": "Geo blocked", "streamable": True, "duration": 1000,
             "permalink_url": "https://soundcloud.com/x/geo", "policy": "BLOCK",
             "user": {"username": "X"}, "media": _transcodings("hls")},
            {"id": 7, "title": "Encrypted and playable", "streamable": True, "duration": 1000,
             "permalink_url": "https://soundcloud.com/x/both",
             "user": {"username": "X"},
             "media": _transcodings("cbc-encrypted-hls", "hls")},
        ]
    }
    session = FakeSession([FakeResponse(payload=payload)])
    monkeypatch.setattr(soundcloud, "_session", lambda: session)
    monkeypatch.setattr(soundcloud, "_client", lambda: "cid123")

    rows = soundcloud.search("KMAC White Rhino", 5)

    assert rows == [
        {"mediaRef": "sc:133642975", "title": "White Rhino (Higher)", "artists": ["KMAC (G4B)"],
         "album": None, "durationSeconds": 151,
         "url": "https://soundcloud.com/kmacg4b/white-rhino-higher",
         "artworkUrl": "https://i1.sndcdn.com/a.jpg"},
        {"mediaRef": "sc:4", "title": "No duration", "artists": ["X"], "album": None,
         "durationSeconds": None, "url": "https://soundcloud.com/x/no-duration",
         "artworkUrl": None},
        {"mediaRef": "sc:7", "title": "Encrypted and playable", "artists": ["X"],
         "album": None, "durationSeconds": 1, "url": "https://soundcloud.com/x/both",
         "artworkUrl": None},
    ]
    assert session.calls == [
        ("https://api-v2.soundcloud.com/search/tracks",
         {"q": "KMAC White Rhino", "limit": 15, "offset": 0, "client_id": "cid123"})
    ]


def test_search_refreshes_client_id_once_on_401(monkeypatch):
    payload = {"collection": [{"id": 1, "title": "Free Speech", "streamable": True,
                               "duration": 195000, "permalink_url": "https://soundcloud.com/l/free-speech",
                               "user": {"username": "Linguistics"},
                               "media": _transcodings("hls")}]}
    session = FakeSession([FakeResponse(status=401), FakeResponse(payload=payload)])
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
    assert seen == ["old", "new"]
    assert [call[1]["client_id"] for call in session.calls] == ["old", "new"]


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


def test_route_answers_busy_when_gate_is_held(client, monkeypatch):
    gate = threading.BoundedSemaphore(1)
    gate.acquire()
    monkeypatch.setattr(app, "_SC_GATE", gate)
    monkeypatch.setattr(app, "_SC_GATE_WAIT", 0.05)
    try:
        response = client.get("/sc/search?q=busy")
        assert response.status_code == 503
        assert response.get_json() == {"error": "busy"}
    finally:
        gate.release()
