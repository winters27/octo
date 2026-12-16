"""The shim's answers as Octo reads them, one file both test suites share: every answer in
fixtures/stream-answers.json is made here live by the test client, from the state its videos are
in, and must equal the file. Octo's own tests read the same file, so the two sides cannot drift."""
import json
import os
import subprocess
import sys

import pytest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

app = pytest.importorskip("app")

import loudness  # noqa: E402
from gate import TieredGate  # noqa: E402

FIXTURE = os.path.join(os.path.dirname(__file__), "fixtures", "stream-answers.json")

with open(FIXTURE, encoding="utf-8") as handle:
    ANSWERS = json.load(handle)

# The real resolve, which a fresh stream goes through to reach its own run.
REAL_RESOLVE = app._resolve_url

BOOT = ANSWERS["boot"]
YTDLP = ANSWERS["ytdlp_version"]
GAIN = {"track_gain": -10.0, "track_peak": 1.135011}


def url(itag, mime, clen, dur=None):
    """A googlevideo URL as yt-dlp prints it, with `dur` when the format names one."""
    found = (f"https://rr4---sn-ab5l6nrz.googlevideo.com/videoplayback?expire=1795000000&itag={itag}"
             f"&source=youtube&mime={mime}&clen={clen}")
    return found + (f"&dur={dur}" if dur else "") + "&lmt=1"


# The videos the answers are about, each with the run that resolved it: format line and URL.
RESOLVED = {
    "WM8bTdBs-cw": ("140|7518813|m4a|129.477|NA|465", url(140, "audio%2Fmp4", 7518813, "464.515")),
    "dQw4w9WgXcQ": ("251|3449419|webm|135.6|NA|212", url(251, "audio%2Fwebm", 3449419, "212.091")),
    "kJQP7kiw5Fk": ("140|4277130|m4a|129.5|NA|282", url(140, "audio%2Fmp4", 4277130)),
    "9bZkp7q19f0": ("140|4084311|m4a|129.48|NA", url(140, "audio%2Fmp4", 4084311)),
}
SEARCH_RUN = (
    '{"id": "OPf0YbXqDm0", "title": "Song Title", "duration": 240, "channel": "Artist Name - Topic"}\n'
    "140|3876543|m4a|129.4|NA|240\n" + url(140, "audio%2Fmp4", 3876543, "239.721") + "\n"
)
FRESH_RUN = (
    '{"channel": "Artist Name - Topic", "channel_id": "UCFyDhQ3yNr8eYl895l7nYJw", '
    '"uploader_url": "https://www.youtube.com/@artistname"}\n'
    "251|7861932|webm|135.1|NA|465\n" + url(251, "audio%2Fwebm", 7861932, "464.481") + "\n"
)


class Piece:
    """googlevideo's answer to one range of a file of `total` bytes; its body is made as it is read."""

    def __init__(self, status, headers, length):
        self.status_code = status
        self.headers = headers
        self.length = length

    def iter_content(self, chunk_size):
        sent = 0
        while sent < self.length:
            step = min(chunk_size, self.length - sent)
            sent += step
            yield b"\0" * step

    def close(self):
        pass


def open_upstream(address, headers, video_id):
    """googlevideo answering each range of the resolved files exactly."""
    total = int(address.split("&clen=")[1].split("&")[0])
    first, _, last = headers["Range"][len("bytes="):].partition("-")
    start = int(first)
    if start >= total:
        return Piece(416, {"Content-Range": f"bytes */{total}"}, 0)
    end = min(int(last), total - 1) if last else total - 1
    return Piece(206, {"Content-Type": "audio/mp4", "Content-Range": f"bytes {start}-{end}/{total}",
                       "Content-Length": str(end - start + 1)}, end - start + 1)


def run(args, timeout=20, label="ytdlp", bg=False, capture=False):
    """yt-dlp: a fresh run, or the one search the answers make."""
    if capture:
        return subprocess.CompletedProcess(args=["yt-dlp"], returncode=0, stdout=FRESH_RUN, stderr="")
    if str(args[0]).startswith("ytsearch1:"):
        return SEARCH_RUN
    pytest.fail(f"no other yt-dlp run: {args}")


@pytest.fixture
def shim(monkeypatch):
    """The shim in the state the answers describe: WM8bTdBs-cw measured, dQw4w9WgXcQ failed,
    kJQP7kiw5Fk queued, OPf0YbXqDm0 asked and dropped, 9bZkp7q19f0 never asked."""
    queue = loudness.LoudnessQueue(per_minute=100, boot=BOOT)
    monkeypatch.setattr(app, "_LOUDNESS", queue)
    monkeypatch.setattr(app, "_start_loudness_worker", lambda: None)
    monkeypatch.setattr(app, "_BOOT", BOOT)
    monkeypatch.setattr(app, "_YTDLP_VERSION", YTDLP)
    monkeypatch.setattr(app, "_GATE", TieredGate(5, 2))
    monkeypatch.setattr(app, "_PLAYER_CLIENT", "")
    monkeypatch.setattr(app, "_run", run)
    monkeypatch.setattr(app, "_open_upstream", open_upstream)
    monkeypatch.setattr(app, "_resolve_url", lambda video_id, bg=False: (RESOLVED.get(video_id) or (None, None))[1])
    with app._SEARCH_CACHE_LOCK:
        app._SEARCH_CACHE.clear()
    with app._FACTS_LOCK:
        for video_id in (*RESOLVED, "OPf0YbXqDm0"):
            app._FACTS.pop(video_id, None)
    for video_id, (line, address) in RESOLVED.items():
        app._keep_url(video_id, line, address)

    queue.ask("WM8bTdBs-cw", "play")
    queue.finish(queue.try_take()[0], "known", GAIN)
    queue.ask("dQw4w9WgXcQ", "play")
    queue.finish(queue.try_take()[0], "failed")
    queue.ask("kJQP7kiw5Fk", "play")
    queue.set_asks("7d1f0c2a9b3e", "next", ["OPf0YbXqDm0"])
    queue.set_asks("7d1f0c2a9b3e", "next", [])
    return queue


def gate_full(*args, **kwargs):
    raise app.GateFull()


def rate_limited(*args, **kwargs):
    raise app.RateLimited(120)


def blocked(*args, **kwargs):
    raise app.RateLimited(900, blocked=True)


def fresh_failing(message):
    """Every fresh run ends with `message` from yt-dlp, or times out when it is None."""

    def run_fresh(args, timeout=20, label="ytdlp", bg=False, capture=False):
        if message is None:
            return None
        return subprocess.CompletedProcess(args=["yt-dlp"], returncode=1, stdout="",
                                           stderr=f"ERROR: [youtube] WM8bTdBs-cw: {message}\n")

    return run_fresh


# What each error answer needs beyond the shared state: the trouble its yt-dlp run or googlevideo
# answer meets.
TROUBLES = {
    "facts_busy": lambda mp, q: mp.setattr(app, "_resolve_url", gate_full),
    "facts_fresh_removed": lambda mp, q: mp.setattr(app, "_run", fresh_failing(
        "Video unavailable. This video has been removed by the uploader")),
    "facts_fresh_refused": lambda mp, q: mp.setattr(app, "_run", fresh_failing(
        "Sign in to confirm your age. This video may be inappropriate for some users.")),
    "facts_fresh_busy": lambda mp, q: mp.setattr(app, "_run", fresh_failing(None)),
    "facts_fresh_no_audio_url": lambda mp, q: mp.setattr(app, "_run", fresh_failing(
        "Unable to extract nsig function code")),
    "stream_fresh_itag_gone": lambda mp, q: (
        mp.setattr(app, "_resolve_url", REAL_RESOLVE),
        mp.setattr(app, "_run", fresh_failing(
            "Requested format is not available. Use --list-formats for a list of available formats")),
    ),
    "search_failed": lambda mp, q: mp.setattr(app, "_run", lambda *a, **k: None),
    "search_no_hit": lambda mp, q: mp.setattr(app, "_run", lambda *a, **k: ""),
    "search_busy": lambda mp, q: mp.setattr(app, "_run", gate_full),
    "search_rate_limited": lambda mp, q: mp.setattr(app, "_run", rate_limited),
    "stream_busy": lambda mp, q: mp.setattr(app, "_resolve_url", gate_full),
    "stream_rate_limited": lambda mp, q: mp.setattr(app, "_resolve_url", rate_limited),
    "stream_blocked": lambda mp, q: mp.setattr(app, "_resolve_url", blocked),
    "stream_upstream_failed": lambda mp, q: mp.setattr(
        app, "_open_upstream", lambda address, headers, video_id: Piece(500, {}, 0)),
    "loudness_done_stopping": lambda mp, q: q.close(),
}


def test_every_trouble_names_an_answer_in_the_fixture():
    assert set(TROUBLES) <= set(ANSWERS["answers"])


def test_the_fixture_names_the_same_features_as_the_shim():
    assert ANSWERS["features_header"] == (
        f"features={','.join(app._FEATURES)}; shim={app._SHIM_VERSION}; ytdlp={YTDLP}; run=zip; "
        f"boot={BOOT}")


@pytest.mark.parametrize("name", sorted(ANSWERS["answers"]))
def test_every_answer_in_the_fixture_is_the_shims_own(shim, monkeypatch, name):
    case = ANSWERS["answers"][name]
    if name in TROUBLES:
        TROUBLES[name](monkeypatch, shim)
    client = app.app.test_client()
    send = client.head if case["method"] == "HEAD" else client.get
    answer = send(case["path"], headers=case.get("request_headers", {}))
    try:
        assert answer.status_code == case["status"], name
        for header, value in case["headers"].items():
            assert answer.headers.get(header) == value, f"{name}: {header}"
        for header in case.get("absent_headers", []):
            assert header not in answer.headers, f"{name}: {header}"
        if case["body"] is not None:
            assert answer.get_json() == case["body"], name
    finally:
        answer.close()
