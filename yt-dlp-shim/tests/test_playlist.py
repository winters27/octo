"""/playlist reads a public/unlisted YouTube or YouTube Music playlist as streamed flat JSON lines
(video_id, title, artist/channel, album, duration) without resolving streams."""
import json
import os
import sys

import pytest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

app_module = pytest.importorskip("app")

client = app_module.app.test_client()


@pytest.fixture
def playlist_runs(monkeypatch):
    state = {
        "calls": [],
        "rows": [],
        "stderr": "",
        "rc": 0,
        "timed_out": False,
        "truncated": False,
        "busy": False,
    }

    def fake_stream(args, timeout, bg, **_kwargs):
        state["calls"].append({"args": list(args), "timeout": timeout, "bg": bg})
        if state["busy"]:
            raise app_module.GateFull()
        lines = [json.dumps(r) + "\n" for r in state["rows"]]
        return lines, state["stderr"], state["rc"], state["timed_out"], state["truncated"]

    monkeypatch.setattr(app_module, "_run_playlist_stream", fake_stream)
    return state


def test_playlist_streams_entries_skips_deleted_and_honors_music_host(playlist_runs):
    playlist_runs["rows"] = [
        {
            "id": "dQw4w9WgXcQ",
            "title": "JAEGER - Overdue",
            "channel": "Trap Nation",
            "duration": 203.4,
            "playlist_title": "Late Night Edits",
            "playlist_uploader": "Fan Curator",
            "playlist_count": 4,
        },
        {
            "id": "abcDEF12345",
            "title": "Holy",
            "artists": ["Stradeus", "Guest"],
            "album": "Single",
            "channel": "Stradeus - Topic",
            "duration": 185,
        },
        {
            "id": "del12345678",
            "title": "[Deleted video]",
            "channel": None,
            "duration": None,
        },
        {
            "id": "prv12345678",
            "title": "Hidden Track",
            "availability": "private",
            "duration": 120,
        },
    ]

    resp = client.get("/playlist?id=PL1234567890abcdef&music=1&bg=1")
    assert resp.status_code == 200
    body = resp.get_json()
    assert body["id"] == "PL1234567890abcdef"
    assert body["title"] == "Late Night Edits"
    assert body["by"] == "Fan Curator"
    assert body["skipped"] == 2
    assert body["capped"] is False
    assert body["entries"] == [
        {
            "video_id": "dQw4w9WgXcQ",
            "title": "JAEGER - Overdue",
            "artist": None,
            "channel": "Trap Nation",
            "album": None,
            "duration": 203,
        },
        {
            "video_id": "abcDEF12345",
            "title": "Holy",
            "artist": "Stradeus, Guest",
            "channel": "Stradeus - Topic",
            "album": "Single",
            "duration": 185,
        },
    ]
    call = playlist_runs["calls"][-1]
    assert call["bg"] is True
    assert "--flat-playlist" in call["args"]
    assert call["args"][-2:] == ["--", "https://music.youtube.com/playlist?list=PL1234567890abcdef"]


def test_playlist_partial_timeout_returns_200_capped(playlist_runs):
    playlist_runs["rows"] = [
        {"id": "dQw4w9WgXcQ", "title": "Artist - Song", "duration": 180, "playlist_title": "Huge"}
    ]
    playlist_runs["timed_out"] = True
    playlist_runs["rc"] = -9
    resp = client.get("/playlist?id=PLhuge123")
    assert resp.status_code == 200
    body = resp.get_json()
    assert body["capped"] is True
    assert len(body["entries"]) == 1


def test_playlist_allows_curated_ytm_rdclak_and_refuses_radio_mixes(playlist_runs):
    assert client.get("/playlist").status_code == 400
    assert client.get("/playlist?id=--exec=bad").status_code == 400
    for mix in ("RDAMVMdQw4w9WgXcQ", "RDMM", "RDEM123456", "RDdQw4w9WgXcQ"):
        resp = client.get(f"/playlist?id={mix}")
        assert resp.status_code == 400
        assert resp.get_json()["error"] == "radio_mix"
    assert playlist_runs["calls"] == []

    playlist_runs["rows"] = [
        {"id": "dQw4w9WgXcQ", "title": "Song", "channel": "Artist - Topic", "duration": 200}
    ]
    for curated in ("RDCLAK5uy_n9Fbdw7e6ap-98_A-8JYBmPv64v-Uaq1g", "RDTMAK5uy_kset8DisdE7LSD4TNjEVvrKRTmG7a56sY"):
        resp = client.get(f"/playlist?id={curated}&music=1")
        assert resp.status_code == 200
        assert len(resp.get_json()["entries"]) == 1


def test_playlist_classifies_bot_check_and_rate_limit_as_503_before_private(playlist_runs):
    playlist_runs["rows"] = []
    playlist_runs["rc"] = 1
    playlist_runs["stderr"] = "ERROR: Sign in to confirm you\u2019re not a bot."
    resp = client.get("/playlist?id=PLbot123")
    assert resp.status_code == 503
    assert resp.get_json()["error"] == "busy"

    playlist_runs["stderr"] = "ERROR: Video unavailable. This content isn't available, try again later."
    resp = client.get("/playlist?id=PLrate123")
    assert resp.status_code == 503
    assert resp.get_json()["error"] == "busy"

    playlist_runs["stderr"] = "ERROR: This playlist is private."
    resp = client.get("/playlist?id=PLpriv123")
    assert resp.status_code == 404
    assert resp.get_json()["error"] == "private"

    playlist_runs["stderr"] = "ERROR: The playlist does not exist."
    resp = client.get("/playlist?id=PLmiss123")
    assert resp.status_code == 404
    assert resp.get_json()["error"] == "not_found"

    playlist_runs["timed_out"] = True
    resp = client.get("/playlist?id=PLtimeout123")
    assert resp.status_code == 504
    assert resp.get_json()["error"] == "timeout"

    playlist_runs["timed_out"] = False
    playlist_runs["busy"] = True
    assert client.get("/playlist?id=PLbusy123").status_code == 503


def test_playlist_rejects_leading_dash_handles_bad_json_types_and_exact_limit_not_capped(playlist_runs):
    assert client.get("/playlist?id=-PLleadingdash").status_code == 400
    assert playlist_runs["calls"] == []

    # Exact limit == playlist_count == len(raw_rows) must NOT be falsely flagged capped.
    playlist_runs["rows"] = [
        {"id": "vid00000001", "title": "Song 1", "duration": True, "channel": ["bad"], "playlist_count": 2},
        {"id": "vid00000002", "title": "Song 2", "duration": float("inf"), "album": 42, "playlist_title": 99},
    ]
    resp = client.get("/playlist?id=PLexact2&limit=2")
    assert resp.status_code == 200
    body = resp.get_json()
    assert body["capped"] is False
    assert body["total"] == 2
    assert body["entries"][0]["duration"] is None
    assert body["entries"][0]["channel"] is None
    assert body["entries"][1]["duration"] is None
    assert body["entries"][1]["album"] is None

    # Returning limit + 1 rows slices to limit and marks capped=True.
    playlist_runs["rows"].append({"id": "vid00000003", "title": "Song 3", "duration": 180})
    resp = client.get("/playlist?id=PLover2&limit=2")
    assert resp.status_code == 200
    body = resp.get_json()
    assert body["capped"] is True
    assert len(body["entries"]) == 2


def test_playlist_rc_zero_with_higher_playlist_count_is_not_capped(playlist_runs):
    playlist_runs["rc"] = 0
    playlist_runs["rows"] = [
        {"id": "vid00000001", "title": "Song 1", "duration": 180, "playlist_count": 3},
        {"id": "vid00000002", "title": "Song 2", "duration": 190},
    ]
    resp = client.get("/playlist?id=PLrczero123&limit=10")
    assert resp.status_code == 200
    body = resp.get_json()
    assert body["capped"] is False
    assert body["total"] == 3
    assert len(body["entries"]) == 2

    playlist_runs["rc"] = 1
    resp_err = client.get("/playlist?id=PLrcerr123&limit=10")
    assert resp_err.status_code == 200
    assert resp_err.get_json()["capped"] is True


def test_run_playlist_stream_enforces_line_and_byte_caps_and_kills_child(tmp_path, monkeypatch):
    import time
    import fake_ytdlp

    fake_bin = tmp_path / "yt-dlp"
    fake_ytdlp.make_zip(fake_bin, "2026.01.01")
    monkeypatch.setattr(app_module, "_exe", lambda _bg=False: [sys.executable, str(fake_bin)])

    # Line cap stops a huge stream early and kills the subprocess promptly.
    monkeypatch.setenv("FAKE_YTDLP_STREAM_LINES", "5000")
    monkeypatch.setenv("FAKE_YTDLP_STREAM_PAD", "0")
    monkeypatch.setenv("FAKE_YTDLP_STREAM_DELAY", "0.01")
    t0 = time.monotonic()
    lines, _err, _rc, timed_out, truncated = app_module._run_playlist_stream(
        ["--flat-playlist", "--", "https://www.youtube.com/playlist?list=PLlinecap"],
        timeout=30,
        bg=False,
        max_lines=3,
        max_bytes=1024 * 1024,
    )
    elapsed = time.monotonic() - t0
    assert truncated is True
    assert timed_out is False
    assert len(lines) == 3
    assert elapsed < 5.0

    # Byte cap stops an oversized-line stream early and kills the subprocess promptly.
    monkeypatch.setenv("FAKE_YTDLP_STREAM_LINES", "5000")
    monkeypatch.setenv("FAKE_YTDLP_STREAM_PAD", "80")
    monkeypatch.setenv("FAKE_YTDLP_STREAM_DELAY", "0.01")
    t1 = time.monotonic()
    lines_b, _err_b, _rc_b, timed_out_b, truncated_b = app_module._run_playlist_stream(
        ["--flat-playlist", "--", "https://www.youtube.com/playlist?list=PLbytecap"],
        timeout=30,
        bg=False,
        max_lines=100,
        max_bytes=260,
    )
    elapsed_b = time.monotonic() - t1
    assert truncated_b is True
    assert timed_out_b is False
    assert 1 <= len(lines_b) < 100
    assert sum(len(l.encode("utf-8")) for l in lines_b) <= 260
    assert elapsed_b < 5.0
