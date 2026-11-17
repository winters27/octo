"""/stream resolves in the background lane only when the caller says bg=1."""
import os
import sys

import pytest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

app = pytest.importorskip("app")


class FakeUpstream:
    status_code = 200
    headers = {"Content-Type": "audio/mp4", "Content-Range": "bytes 0-3/4"}

    def iter_content(self, chunk_size):
        yield b"abcd"

    def close(self):
        pass


def lanes_asked(monkeypatch, query):
    asked = []

    def resolve(video_id, bg=False):
        asked.append(bg)
        return "https://googlevideo.example/x"

    monkeypatch.setattr(app, "_resolve_url", resolve)
    monkeypatch.setattr(app, "_open_upstream", lambda url, headers, video_id: FakeUpstream())
    answer = app.app.test_client().get(f"/stream?id=vid-lane{query}")
    answer.get_data()
    return asked


def test_a_play_resolves_in_the_foreground(monkeypatch):
    assert lanes_asked(monkeypatch, "") == [False]


def test_bg_resolves_in_the_background(monkeypatch):
    assert lanes_asked(monkeypatch, "&bg=1") == [True]


def test_urgent_background_resolves_in_the_urgent_tier(monkeypatch):
    asked = lanes_asked(monkeypatch, "&bg=1&urgent=1")
    assert asked == [app.URGENT] and asked[0] is not True


def test_urgent_alone_is_no_background_and_bg_2_is_no_lane(monkeypatch):
    # Only bg=1 asks for the background, so a shim without the urgent tier reads bg=1&urgent=1 as
    # plain background, and nothing reads urgent=1 or bg=2 alone as anything but a play.
    assert lanes_asked(monkeypatch, "&urgent=1") == [False]
    assert lanes_asked(monkeypatch, "&bg=2") == [False]


class Ran:
    returncode = 0
    stdout = "140|6755585|m4a|129.486|NA|417\nhttps://rr1---sn-x.googlevideo.com/videoplayback?itag=140&dur=417.381\n"
    stderr = ""


def test_an_urgent_resolve_waits_in_the_gates_urgent_tier_for_the_background_wait(monkeypatch):
    asked = []

    class Gate:
        total = 5
        reserve = 2

        def acquire(self, bg, timeout):
            asked.append((bg, timeout))
            return True

        def release(self, bg):
            asked.append(("release", bg))

    monkeypatch.setattr(app, "_GATE", Gate())
    monkeypatch.setattr(app.subprocess, "run", lambda *a, **k: Ran())
    monkeypatch.setattr(app, "_PLAYER_CLIENT", "")
    app._url_cache_evict("urgentfact1")
    answer = app.app.test_client().get("/facts?id=urgentfact1&bg=1&urgent=1")
    assert answer.status_code == 200 and answer.get_json()["seconds"] == 417
    assert asked == [(app.URGENT, app._BG_GATE_WAIT_SEC), ("release", app.URGENT)]


def test_urgent_youtube_music_work_is_background_work(monkeypatch):
    monkeypatch.setattr(app.ytm, "search", lambda q, f, n: [{"videoId": "x"}])
    before = dict(app._YTM_CACHE["search"])
    assert app.app.test_client().get("/ytm/search?q=urgent-only-query&bg=1&urgent=1").status_code == 200
    assert dict(app._YTM_CACHE["search"]) == before
