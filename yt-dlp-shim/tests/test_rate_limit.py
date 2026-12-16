"""YouTube's rate limit holds yt-dlp back. A run whose output shows one starts the cooldown and is
answered 503 {"error":"rate_limited","retry_after":N} with Retry-After: N; until the cooldown ends
every route that would start yt-dlp answers the same at once and starts nothing, a full gate still
answers busy, and the next cooldown doubles up to fifteen minutes unless a run succeeded between.
Real processes: tests/fake_ytdlp.py records every start and, with FAKE_YTDLP_FAIL, prints it and
exits 1."""
import json
import os
import sys

import pytest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
sys.path.insert(0, os.path.dirname(__file__))

app = pytest.importorskip("app")

import fake_ytdlp
from cooldown import Cooldown

pytestmark = pytest.mark.skipif(os.name == "nt", reason="runs a zipapp through its shebang line")

LIMITED = "ERROR: [youtube] rlvid000001: Unable to download API page: HTTP Error 429: Too Many Requests"
REMOVED = "ERROR: [youtube] rlvid000301: Video unavailable. This video has been removed by the uploader"

HELD = (
    "/stream?id=rlvid000003",
    "/stream?id=rlvid000004&bg=1",
    "/search?q=rate+limited+song+one",
    "/search?q=rate+limited+song+two&duration=200",
    "/candidates?q=rate+limited+song+three",
    "/meta?q=rate+limited+song+four",
    "/facts?id=rlvid000005",
    "/playlist?id=PLratelimited0001",
)
FRESH = (
    "/facts?id=rlvid000006&fresh=1",
    "/stream?id=rlvid000007&fresh=1",
)


class Clock:
    def __init__(self):
        self.now = 1000.0
        self.slept = []

    def __call__(self):
        return self.now

    def sleep(self, seconds):
        self.slept.append(seconds)
        self.now += seconds


class Shim:
    def __init__(self, tmp_path, monkeypatch):
        self.mp = monkeypatch
        self.log = tmp_path / "runs.jsonl"
        self.clock = Clock()
        self.client = app.app.test_client()

    def runs(self):
        if not self.log.exists():
            return []
        return [json.loads(line) for line in self.log.read_text().splitlines() if line]

    def fail(self, message=LIMITED):
        self.mp.setenv("FAKE_YTDLP_FAIL", message)

    def succeed(self):
        self.mp.delenv("FAKE_YTDLP_FAIL", raising=False)

    def retry_after(self, path):
        answer = self.client.get(path)
        assert answer.status_code == 503, path
        return answer.get_json()["retry_after"]


@pytest.fixture
def shim(tmp_path, monkeypatch):
    zip_path = tmp_path / "yt-dlp"
    fake_ytdlp.make_zip(zip_path, "2026.01.01")
    s = Shim(tmp_path, monkeypatch)
    monkeypatch.setenv("FAKE_YTDLP_LOG", str(s.log))
    monkeypatch.delenv("FAKE_YTDLP_BREAK_UNPACKED", raising=False)
    s.fail()
    settings = {
        "YTDLP": str(zip_path),
        "_UNPACKED_FOLDER": None,
        "_PLAYER_CLIENT": "",
        "_DOWNLOAD_ROOT": os.path.realpath(str(tmp_path / "music")),
        "_COOLDOWN": Cooldown(60, 900, clock=s.clock, sleep=s.clock.sleep),
    }
    for name, value in settings.items():
        monkeypatch.setattr(app, name, value)
    monkeypatch.setattr(app._RAISE_BUSY, "on", False, raising=False)
    return s


@pytest.mark.parametrize("words", [
    "Sign in to confirm you’re not a bot. Use --cookies-from-browser or --cookies",
    "Video unavailable. This content isn't available, try again later.",
    "Unable to download API page: HTTP Error 429: Too Many Requests",
    "Video unavailable. YouTube is requiring a captcha challenge before playback",
    "The current session has been rate-limited by YouTube for up to an hour.",
])
def test_youtubes_words_for_its_rate_limit_read_as_one(words):
    assert app._rate_limit_in(f"ERROR: [youtube] rlvid000601: {words}\n")


@pytest.mark.parametrize("words", [
    "Video unavailable. This video has been removed by the uploader",
    "Sign in to confirm your age. This video may be inappropriate for some users.",
    "Unable to extract nsig function code",
])
def test_other_failures_do_not(words):
    assert not app._rate_limit_in(f"ERROR: [youtube] rlvid000602: {words}\n")


def test_a_run_youtube_rate_limited_is_answered_rate_limited_and_starts_the_cooldown(shim):
    answer = shim.client.get("/stream?id=rlvid000001")
    assert answer.status_code == 503
    assert answer.get_json() == {"error": "rate_limited", "retry_after": 60}
    assert answer.headers.get("Retry-After") == "60"
    assert len(shim.runs()) == 1
    assert app._COOLDOWN.remaining() == 60


def test_while_it_cools_every_route_that_would_start_yt_dlp_answers_at_once(shim):
    shim.client.get("/stream?id=rlvid000002")
    shim.clock.now += 15
    for path in HELD:
        answer = shim.client.get(path)
        assert answer.status_code == 503, path
        assert answer.get_json() == {"error": "rate_limited", "retry_after": 45}, path
        assert answer.headers.get("Retry-After") == "45", path
    for path in FRESH:
        answer = shim.client.get(path)
        assert answer.status_code == 503, path
        assert answer.get_json() == {"error": "rate_limited", "retry_after": 45, "fresh": True}, path
        assert answer.headers.get("X-Octo-Fresh") == "1", path
    dest = os.path.join(app._DOWNLOAD_ROOT, "Artist", "Song")
    answer = shim.client.get("/download", query_string={"id": "rlvid000008", "dest": dest, "format": "m4a"})
    assert answer.status_code == 503
    assert answer.get_json() == {"error": "rate_limited", "retry_after": 45}
    assert len(shim.runs()) == 1


def test_rate_limits_that_follow_one_another_double_the_wait_up_to_fifteen_minutes(shim):
    waits = []
    for at in range(6):
        waits.append(shim.retry_after(f"/stream?id=rlvid00010{at}"))
        shim.clock.now += waits[-1]
    assert waits == [60, 120, 240, 480, 900, 900]
    assert len(shim.runs()) == 6


def test_a_run_that_succeeds_brings_the_next_wait_back_to_a_minute(shim):
    assert shim.retry_after("/stream?id=rlvid000201") == 60
    shim.clock.now += 60
    assert shim.retry_after("/stream?id=rlvid000202") == 120
    shim.clock.now += 120
    shim.succeed()
    assert shim.client.get("/stream?id=rlvid000203").status_code == 502
    shim.fail()
    assert shim.retry_after("/stream?id=rlvid000204") == 60
    assert len(shim.runs()) == 4


def test_a_full_gate_is_still_busy_and_any_other_failed_run_starts_no_cooldown(shim, monkeypatch):
    shim.fail(REMOVED)
    assert shim.client.get("/stream?id=rlvid000301").status_code == 502
    assert app._COOLDOWN.remaining() == 0
    monkeypatch.setattr(app, "_BG_GATE_WAIT_SEC", 0.05)
    held = 0
    while app._GATE.acquire(True, 0.05):
        held += 1
    try:
        answer = shim.client.get("/stream?id=rlvid000302&bg=1")
    finally:
        for _ in range(held):
            app._GATE.release(True)
    assert answer.status_code == 503
    assert answer.get_json() == {"error": "busy"}
    assert "Retry-After" not in answer.headers
    assert len(shim.runs()) == 1


def test_outside_a_request_a_held_run_starts_nothing_and_the_version_still_runs(shim):
    shim.retry_after("/stream?id=rlvid000401")
    assert app._run(["https://www.youtube.com/watch?v=rlvid000402"], label="t") is None
    assert app._run(["--version"], label="version", zip_only=True).strip() == "2026.01.01"
    assert [run["args"][-1] for run in shim.runs()] == [
        "https://www.youtube.com/watch?v=rlvid000401",
        "--version",
    ]
    assert app._COOLDOWN.remaining() == 60


def test_a_measurement_waits_out_the_cooldown_before_it_resolves(shim, monkeypatch):
    shim.retry_after("/stream?id=rlvid000501")
    resolved_at = []

    def resolve(video_id):
        resolved_at.append(shim.clock.now)
        return None, "other"

    monkeypatch.setattr(app, "_measure_resolve", resolve)
    assert app._measure_video("rlvid000502") == ("none", None)
    assert shim.clock.slept == [60]
    assert resolved_at == [1060.0]


def test_after_two_whole_fifteen_minute_cooldowns_youtube_blocks_the_shim_until_a_try_succeeds(shim):
    for at in range(6):
        answer = shim.client.get(f"/stream?id=rlvid00070{at}")
        assert "blocked" not in answer.get_json()
        assert "X-Octo-Blocked" not in answer.headers
        shim.clock.now += answer.get_json()["retry_after"]
    answer = shim.client.get("/stream?id=rlvid000706")
    assert answer.status_code == 503
    assert answer.get_json() == {"error": "rate_limited", "retry_after": 900, "blocked": True}
    assert answer.headers.get("Retry-After") == "900"
    assert answer.headers.get("X-Octo-Blocked") == "1"
    shim.clock.now += 300
    answer = shim.client.get("/search?q=rate+limited+song+five")
    assert answer.get_json() == {"error": "rate_limited", "retry_after": 600, "blocked": True}
    assert len(shim.runs()) == 7
    shim.clock.now += 600
    assert shim.retry_after("/stream?id=rlvid000707") == 900
    answer = shim.client.get("/stream?id=rlvid000708")
    assert answer.get_json() == {"error": "rate_limited", "retry_after": 900, "blocked": True}
    assert len(shim.runs()) == 8
    shim.clock.now += 900
    shim.fail(REMOVED)
    assert shim.client.get("/playlist?id=PLratelimited0002").status_code == 404
    answer = shim.client.get("/stream?id=rlvid000709")
    assert answer.get_json() == {"error": "rate_limited", "retry_after": 900, "blocked": True}
    assert len(shim.runs()) == 9
    shim.clock.now += 900
    assert shim.client.get("/stream?id=rlvid000710").status_code == 502
    answer = shim.client.get("/stream?id=rlvid000711")
    assert answer.get_json() == {"error": "rate_limited", "retry_after": 900, "blocked": True}
    assert len(shim.runs()) == 10
    shim.clock.now += 900
    shim.succeed()
    assert shim.client.get("/stream?id=rlvid000712").status_code == 502
    shim.fail()
    answer = shim.client.get("/stream?id=rlvid000713")
    assert answer.get_json() == {"error": "rate_limited", "retry_after": 60}
    assert "X-Octo-Blocked" not in answer.headers
    assert len(shim.runs()) == 12


def test_a_test_may_start_the_shims_own_cooldown():
    assert app._COOLDOWN.hit() == 60


def test_the_next_test_finds_none_running():
    assert app._COOLDOWN.remaining() == 0
    assert not app._COOLDOWN.blocked()
