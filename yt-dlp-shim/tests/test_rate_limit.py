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
        "_BG_COOLDOWN": Cooldown(60, 900, clock=s.clock, sleep=s.clock.sleep),
    }
    for name, value in settings.items():
        monkeypatch.setattr(app, name, value)
    with app._SOFT_BOT_LOCK:
        app._SOFT_BOT_HITS.clear()
    with app._UNAVAILABLE_LOCK:
        app._UNAVAILABLE.clear()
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
    assert shim.client.get("/stream?id=rlvid000301").status_code == 410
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
    assert shim.client.get("/stream?id=rlvid000710").status_code == 410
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
    assert app._BG_COOLDOWN.remaining() == 0
    assert not app._COOLDOWN.blocked()


SOFT_BOT = "ERROR: [youtube] rlvid000801: Sign in to confirm you’re not a bot. Use --cookies-from-browser or --cookies"


def test_background_rate_limit_sheds_background_without_blocking_interactive(shim):
    bg_answer = shim.client.get("/facts?id=rlvid000801&bg=1")
    assert bg_answer.status_code == 503
    assert bg_answer.get_json() == {"error": "rate_limited", "retry_after": 60}
    assert bg_answer.headers.get("X-Octo-Rate-Limit-Scope") == "background"
    assert app._BG_COOLDOWN.remaining() == 60
    assert app._COOLDOWN.remaining() == 0

    # A second background call is held immediately with background scope and 0 new runs.
    bg_held = shim.client.get("/facts?id=rlvid000802&bg=1")
    assert bg_held.status_code == 503
    assert bg_held.headers.get("X-Octo-Rate-Limit-Scope") == "background"
    assert len(shim.runs()) == 1

    # Interactive play still runs while background cooldown stays active for its window.
    shim.succeed()
    interactive = shim.client.get("/stream?id=rlvid000803")
    assert interactive.status_code == 502  # fake_ytdlp exits 0 with no URL
    assert len(shim.runs()) == 2
    assert app._COOLDOWN.remaining() == 0
    assert app._BG_COOLDOWN.remaining() == 60

    # Once the background cooldown elapses, background work resumes cleanly.
    shim.clock.now += 60
    bg_after = shim.client.get("/facts?id=rlvid000804&bg=1")
    assert bg_after.status_code == 502
    assert len(shim.runs()) == 3
    assert app._BG_COOLDOWN.remaining() == 0


def test_isolated_interactive_soft_bot_check_only_sheds_background_and_second_trips_interactive(shim):
    shim.fail(SOFT_BOT)
    first = shim.client.get("/stream?id=rlvid000811")
    assert first.status_code == 502
    assert app._COOLDOWN.remaining() == 0
    assert app._BG_COOLDOWN.remaining() == 60

    # Background work is immediately held during the background cooldown.
    bg = shim.client.get("/facts?id=rlvid000812&bg=1")
    assert bg.status_code == 503
    assert bg.headers.get("X-Octo-Rate-Limit-Scope") == "background"

    # A second distinct video getting a soft bot-check within 120s trips interactive cooldown.
    second = shim.client.get("/stream?id=rlvid000813")
    assert second.status_code == 503
    assert second.get_json() == {"error": "rate_limited", "retry_after": 60}
    assert "X-Octo-Rate-Limit-Scope" not in second.headers
    assert app._COOLDOWN.remaining() == 60


def test_permanently_removed_video_short_circuits_default_client_and_caches_410(shim, monkeypatch):
    monkeypatch.setattr(app, "_PLAYER_CLIENT", "visionos")
    monkeypatch.setattr(app, "_PLAYER_CLIENT_RESTING_UNTIL", 0.0)
    shim.fail(REMOVED)

    first = shim.client.get("/stream?id=rlvid000821")
    assert first.status_code == 410
    assert first.get_json() == {"error": "video_unavailable"}
    assert len(shim.runs()) == 1

    # Second request hits the negative cache with zero yt-dlp runs.
    second = shim.client.get("/facts?id=rlvid000821")
    assert second.status_code == 410
    assert second.get_json() == {"error": "video_unavailable"}
    assert len(shim.runs()) == 1


def test_stream_403_falls_back_to_default_client_and_rests_player_client(monkeypatch):
    monkeypatch.setattr(app, "_PLAYER_CLIENT", "visionos")
    monkeypatch.setattr(app, "_PLAYER_CLIENT_RESTING_UNTIL", 0.0)
    vid = "rlvid000831"
    app._url_cache_evict(vid)
    vis_url = "https://rr1---sn-x.googlevideo.com/videoplayback?itag=140&mime=audio%2Fmp4&clen=4&src=vis"
    def_url = "https://rr1---sn-x.googlevideo.com/videoplayback?itag=140&mime=audio%2Fmp4&clen=4&src=def"
    run_calls = []

    def fake_run(args, **kwargs):
        run_calls.append(list(args))
        is_vis = "--extractor-args" in args
        url = vis_url if is_vis else def_url
        out = f"140|4|m4a|128|NA|10\n{url}\n"
        if kwargs.get("capture"):
            import subprocess
            return subprocess.CompletedProcess(args, 0, out, "")
        return out

    class FakeResp:
        def __init__(self, status, body=b"abcd"):
            self.status_code = status
            self.headers = {"Content-Type": "audio/mp4", "Content-Length": str(len(body)), "Content-Range": f"bytes 0-{len(body)-1}/{len(body)}"}
            self._body = body

            class Raw:
                @staticmethod
                def read(*a, **k):
                    return b"refused"

            self.raw = Raw()

        def iter_content(self, chunk_size=65536):
            yield self._body

        def close(self):
            pass

    monkeypatch.setattr(app, "_run", fake_run)
    monkeypatch.setattr(
        app,
        "_open_upstream",
        lambda url, headers, video_id: FakeResp(403) if "src=vis" in url else FakeResp(206),
    )

    resp = app.app.test_client().get(f"/stream?id={vid}", headers={"Range": "bytes=0-3"})
    assert resp.status_code == 206
    assert resp.data == b"abcd"
    assert app._url_cache_get(vid) == def_url
    assert app._client_args() == []
    assert any("--extractor-args" not in args for args in run_calls)


def test_bare_video_not_available_short_circuits_410_while_qualified_and_rate_limit_do_not(shim, monkeypatch):
    monkeypatch.setattr(app, "_PLAYER_CLIENT", "visionos")
    monkeypatch.setattr(app, "_PLAYER_CLIENT_RESTING_UNTIL", 0.0)

    # Bare "Video unavailable. This video is not available" short-circuits to 410 in 1 run.
    shim.fail("ERROR: [youtube] rlvid000841: Video unavailable. This video is not available")
    first = shim.client.get("/stream?id=rlvid000841")
    assert first.status_code == 410
    assert first.get_json() == {"error": "video_unavailable"}
    assert len(shim.runs()) == 1
    assert app._unavailable_get("rlvid000841")

    # Qualified client/device restriction must NOT short-circuit: falls through to default client
    # and rests the player client when default succeeds.
    live_url = "https://rr1---sn-x.googlevideo.com/videoplayback?itag=140&mime=audio%2Fmp4&clen=4"
    qualified_runs = []

    def fake_qualified_run(args, **kwargs):
        qualified_runs.append(list(args))
        import subprocess
        if "--extractor-args" in args:
            return subprocess.CompletedProcess(
                args,
                1,
                "",
                "ERROR: [youtube] rlvid000842: Video unavailable. This video is not available on this app\n",
            )
        return subprocess.CompletedProcess(args, 0, f"140|4|m4a|128|NA|180\n{live_url}\n", "")

    with monkeypatch.context() as mp:
        mp.setattr(app, "_run", fake_qualified_run)
        resolved = app._resolve_url("rlvid000842", bg=False)
    assert resolved == live_url
    assert len(qualified_runs) == 2
    assert not app._unavailable_get("rlvid000842")
    assert app._client_args() == []
    monkeypatch.setattr(app, "_PLAYER_CLIENT_RESTING_UNTIL", 0.0)

    # Rate limit "This content isn't available, try again later" still returns 503 rate_limited.
    shim.fail("ERROR: [youtube] rlvid000843: Video unavailable. This content isn't available, try again later.")
    limited = shim.client.get("/stream?id=rlvid000843")
    assert limited.status_code == 503
    assert limited.get_json() == {"error": "rate_limited", "retry_after": 60}
    assert not app._unavailable_get("rlvid000843")


def test_search_with_hint_advances_past_410_and_evicts_dead_cache_but_stops_on_soft_bot(shim, monkeypatch):
    monkeypatch.setattr(app, "_PLAYER_CLIENT", "visionos")
    monkeypatch.setattr(app, "_PLAYER_CLIENT_RESTING_UNTIL", 0.0)
    with app._SEARCH_CACHE_LOCK:
        app._SEARCH_CACHE.clear()

    search_out = "\n".join([
        json.dumps({"id": "deadcand001", "title": "Vogue Song", "duration": 180, "channel": "Topic"}),
        json.dumps({"id": "livecand002", "title": "Vogue Song", "duration": 181, "channel": "Official"}),
    ]) + "\n"
    live_url = "https://rr1---sn-x.googlevideo.com/videoplayback?itag=140&mime=audio%2Fmp4&clen=4"
    resolved_ids = []

    def fake_run(args, **kwargs):
        label = kwargs.get("label", "")
        if label == "search5":
            return search_out
        vid = args[-1].split("v=")[-1]
        resolved_ids.append(vid)
        import subprocess
        if vid == "deadcand001":
            return subprocess.CompletedProcess(
                args, 1, "", "ERROR: [youtube] deadcand001: Video unavailable. This video is not available\n"
            )
        return subprocess.CompletedProcess(args, 0, f"140|4|m4a|128|NA|181\n{live_url}\n", "")

    monkeypatch.setattr(app, "_run", fake_run)
    resp = shim.client.get("/search?q=Vogue+Song&duration=180")
    assert resp.status_code == 200
    assert resp.get_json()["video_id"] == "livecand002"
    assert resolved_ids == ["deadcand001", "livecand002"]
    assert app._unavailable_get("deadcand001")

    # If the cached winner later becomes unavailable, /search evicts it instead of serving it.
    app._unavailable_put("livecand002")
    evicted = shim.client.get("/search?q=Vogue+Song&duration=180")
    assert evicted.status_code == 404
    assert evicted.get_json() == {"error": "no_hit"}

    # Hintless /search (_search_single) falls back to _search_with_hint when ytsearch1 returns an
    # unresolved video already marked unavailable.
    with app._UNAVAILABLE_LOCK:
        app._UNAVAILABLE.clear()
    with app._SEARCH_CACHE_LOCK:
        app._SEARCH_CACHE.clear()
    app._unavailable_put("deadcand001")

    def fake_single_run(args, **kwargs):
        label = kwargs.get("label", "")
        import subprocess
        if label.startswith("search+resolve"):
            meta = json.dumps({"id": "deadcand001", "title": "Vogue Song", "duration": 180, "channel": "Topic"})
            return subprocess.CompletedProcess(args, 0, f"{meta}\nNA\nNA\n", "")
        if label == "search5":
            return search_out
        return subprocess.CompletedProcess(args, 0, f"140|4|m4a|128|NA|181\n{live_url}\n", "")

    monkeypatch.setattr(app, "_run", fake_single_run)
    single_resp = shim.client.get("/search?q=Vogue+Song")
    assert single_resp.status_code == 200
    assert single_resp.get_json()["video_id"] == "livecand002"

    # Soft bot-check on candidate 0 stops after 1 resolve (returns cold, never trips global cooldown).
    with app._UNAVAILABLE_LOCK:
        app._UNAVAILABLE.clear()
    with app._SEARCH_CACHE_LOCK:
        app._SEARCH_CACHE.clear()
    with app._SOFT_BOT_LOCK:
        app._SOFT_BOT_HITS.clear()
    bot_ids = []

    def fake_soft_bot_run(args, **kwargs):
        label = kwargs.get("label", "")
        if label == "search5":
            return search_out
        vid = args[-1].split("v=")[-1]
        bot_ids.append(vid)
        limited, scope = app._youtube_said(
            1,
            SOFT_BOT + "\n",
            label,
            bg=kwargs.get("bg", False),
            poison_interactive=getattr(app._RUN_OPTS, "poison_interactive", True),
            video_key=getattr(app._RUN_OPTS, "video_key", None),
        )
        if limited:
            raise app.RateLimited(limited, scope=scope)
        import subprocess
        return subprocess.CompletedProcess(args, 1, "", SOFT_BOT + "\n")

    monkeypatch.setattr(app, "_run", fake_soft_bot_run)
    bot_resp = shim.client.get("/search?q=Vogue+Soft+Bot&duration=180")
    assert bot_resp.status_code == 200
    assert bot_resp.get_json()["video_id"] == "deadcand001"
    assert set(bot_ids) == {"deadcand001"}, f"must not advance to candidate 1 on soft bot: {bot_ids}"
    assert app._COOLDOWN.remaining() == 0
    assert app._BG_COOLDOWN.remaining() > 0
    assert len(app._SOFT_BOT_HITS) == 1
