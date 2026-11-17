"""ReplayGain for streamed videos: the ebur128 summary read right; the queue that orders plays,
next songs and lists, holds three next asks per caller, keeps its cap and its minute; the feed of
completions; and the measurement that reads the audio through the piece reader into ffmpeg's
stdin. No network here, and no wait longer than a condition takes to be signaled."""
import os
import subprocess
import sys
import threading
import time

import pytest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

import facts  # noqa: E402
import loudness  # noqa: E402

# The tail of a real ffmpeg run (d-OGBZSDKBU, format 140, 2026-10-09).
SUMMARY = """[Parsed_ebur128_0 @ 0x7dc4a0004600] t: 417.2 TARGET:-23 LUFS M: -9.1 S: -8.4 I: -8.0 LUFS
[Parsed_ebur128_0 @ 0x7dc4a0004600] Summary:

  Integrated loudness:
    I:          -8.0 LUFS
    Threshold: -18.1 LUFS

  Loudness range:
    LRA:         7.0 LU
    Threshold: -28.1 LUFS
    LRA low:   -13.3 LUFS
    LRA high:   -6.4 LUFS

  True peak:
    Peak:        1.1 dBFS
[out#0/null @ 0x62b043d472c0] video:0KiB audio:71900KiB subtitle:0KiB other streams:0KiB
"""
GAIN = {"track_gain": -10.0, "track_peak": 1.135011}


def test_the_summary_gives_integrated_loudness_and_true_peak():
    assert loudness.parse_ebur128(SUMMARY) == (-8.0, 1.1)


def test_no_summary_is_no_measurement():
    assert loudness.parse_ebur128("Error opening input: 403 Forbidden") is None
    assert loudness.parse_ebur128("") is None


def test_silence_has_no_peak():
    silent = SUMMARY.replace("Peak:        1.1 dBFS", "Peak:       -inf dBFS")
    assert loudness.parse_ebur128(silent) == (-8.0, None)


def test_replay_gain_is_relative_to_minus_18_and_the_peak_is_linear():
    assert loudness.replay_gain(-8.0, 1.1) == GAIN
    assert loudness.replay_gain(-20.5, -3.0) == {"track_gain": 2.5, "track_peak": 0.707946}
    assert loudness.replay_gain(-14.0, None) == {"track_gain": -4.0, "track_peak": None}


def test_the_ffmpeg_run_reads_only_its_stdin_and_prints_only_the_summary():
    args = loudness.ffmpeg_pipe_args()
    assert args[0] == "ffmpeg" and "-nostdin" in args
    assert args[args.index("-protocol_whitelist") + 1] == "pipe"
    assert args.index("-protocol_whitelist") < args.index("-i")
    assert args[args.index("-i") + 1] == "pipe:0"
    assert args[args.index("-af") + 1] == "ebur128=peak=true:framelog=verbose"
    assert not any(a.startswith("http") for a in args)


# ---- the queue ----------------------------------------------------------------------------


class Clock:
    def __init__(self):
        self.now = 1000.0

    def __call__(self):
        return self.now


def queue(**kwargs):
    kwargs.setdefault("per_minute", 100)
    kwargs.setdefault("boot", "boot0000001")
    return loudness.LoudnessQueue(clock=Clock(), **kwargs)


def done_of(q, boot, after):
    """`q.wait_done(boot, after)` asked from a thread of its own, waited for at most five seconds."""
    answers = []
    asker = threading.Thread(target=lambda: answers.append(q.wait_done(boot, after)), daemon=True)
    asker.start()
    asker.join(5)
    assert answers, "the feed held its answer"
    return answers[0]


def take_all(q):
    """Takes every waiting video in turn, ending each as measured, and returns the order they
    were taken in."""
    taken = []
    while True:
        video, _ = q.try_take()
        if video is None:
            return taken
        taken.append(video)
        q.finish(video, "known", {"track_gain": -1.0, "track_peak": None})


def test_at_most_per_minute_measurements_start_in_a_minute_counted_before_the_resolve():
    clock = Clock()
    q = loudness.LoudnessQueue(per_minute=2, clock=clock)
    for video in ("aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc"):
        q.ask(video, "play")
    first, _ = q.try_take()
    q.finish(first, "none")
    second, _ = q.try_take()
    q.finish(second, "none")
    video, wait = q.try_take()
    assert video is None and wait == 60.0
    clock.now += 59
    assert q.try_take() == (None, 1.0)
    clock.now += 1
    assert q.try_take()[0] is not None


def test_a_passing_trouble_gives_the_minutes_start_back_but_counts_a_try():
    q = loudness.LoudnessQueue(per_minute=1, attempts=3, boot="boot0000001", clock=Clock())
    q.ask("aaaaaaaaaaa", "play")
    for _ in range(2):
        video, _ = q.try_take()
        q.finish(video, "transient")
        # Still queued, and the minute has its start back.
        assert q.state("aaaaaaaaaaa") == "queued"
    assert q.try_take() == ("aaaaaaaaaaa", None)
    q.finish("aaaaaaaaaaa", "transient")
    # The third try was the last: it never spins on a trouble that does not pass.
    assert q.state("aaaaaaaaaaa") == "none"
    assert done_of(q, "boot0000001", 0)["done"][0]["state"] == "dropped"


def test_a_passing_trouble_waits_behind_the_others_of_its_class():
    q = queue()
    q.ask("aaaaaaaaaaa", "play")
    q.ask("bbbbbbbbbbb", "play")
    q.finish(q.try_take()[0], "transient")
    assert q.try_take()[0] == "bbbbbbbbbbb"


def test_one_measurement_runs_at_a_time():
    q = queue()
    q.ask("aaaaaaaaaaa", "play")
    q.ask("bbbbbbbbbbb", "play")
    assert q.try_take() == ("aaaaaaaaaaa", None)
    assert q.try_take() == (None, None)
    q.finish("aaaaaaaaaaa", "known", GAIN)
    assert q.try_take() == ("bbbbbbbbbbb", None)


def test_plays_go_first_then_next_songs_then_lists_each_in_the_order_asked():
    q = queue()
    q.set_asks("", "list", ["list0000001", "list0000002"])
    q.set_asks("callerA", "next", ["next0000001", "next0000002"])
    q.ask("play0000001", "play")
    q.ask("play0000002", "play")
    assert take_all(q) == ["play0000001", "play0000002", "next0000001", "next0000002",
                           "list0000001", "list0000002"]


def test_an_ask_for_a_waiting_video_raises_it_to_the_more_urgent_class():
    q = queue()
    q.set_asks("callerA", "next", ["next0000001"])
    q.set_asks("", "list", ["shared00001"])
    q.ask("shared00001", "play")
    assert take_all(q) == ["shared00001", "next0000001"]
    # One entry for the video: one measurement, one completion.
    assert [item["video"] for item in done_of(q, "boot0000001", 0)["done"]] == ["shared00001", "next0000001"]


def test_a_lower_ask_never_lowers_a_waiting_video():
    q = queue()
    q.ask("shared00001", "play")
    q.set_asks("callerA", "next", ["next0000001"])
    q.set_asks("", "list", ["shared00001"])
    assert take_all(q) == ["shared00001", "next0000001"]


def test_a_caller_holds_three_next_asks_and_its_next_set_replaces_them():
    q = queue()
    answer = q.set_asks("callerA", "next", ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc", "ddddddddddd"])
    assert answer == {"queued": ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc"], "known": {}, "failed": []}
    assert q.state("ddddddddddd") == "none"
    q.set_asks("callerA", "next", ["ccccccccccc", "eeeeeeeeeee"])
    assert [q.state(v) for v in ("aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc", "eeeeeeeeeee")] == [
        "none", "none", "queued", "queued"]
    done = done_of(q, "boot0000001", 0)["done"]
    assert [(item["video"], item["state"]) for item in done] == [("aaaaaaaaaaa", "dropped"), ("bbbbbbbbbbb", "dropped")]
    # An empty set drops them all.
    q.set_asks("callerA", "next", [])
    assert q.state("ccccccccccc") == "none" and q.state("eeeeeeeeeee") == "none"


def test_two_callers_asks_stay_apart():
    q = queue()
    q.set_asks("callerA", "next", ["shared00001", "aaaaaaaaaaa"])
    q.set_asks("callerB", "next", ["shared00001", "bbbbbbbbbbb"])
    q.set_asks("callerA", "next", [])
    # callerB still wants the shared video; only callerA's own is dropped.
    assert q.state("shared00001") == "queued"
    assert q.state("aaaaaaaaaaa") == "none"
    assert q.state("bbbbbbbbbbb") == "queued"


def test_past_the_cap_lists_go_first_then_the_oldest_callers_next_asks():
    q = queue(cap=4)
    q.set_asks("", "list", ["list0000001", "list0000002"])
    q.set_asks("callerOld", "next", ["old00000001"])
    q.set_asks("callerNew", "next", ["new00000001"])
    q.set_asks("callerMe", "next", ["mine0000001", "mine0000002"])
    assert q.state("list0000001") == "none" and q.state("list0000002") == "none"
    assert q.state("old00000001") == "queued"
    q.set_asks("callerMe2", "next", ["me200000001"])
    # The oldest caller's asks went to make room.
    assert q.state("old00000001") == "none"
    assert q.state("new00000001") == "queued" and q.state("me200000001") == "queued"


def test_a_list_ask_never_pushes_out_a_next_or_a_play_ask():
    q = queue(cap=2)
    q.ask("play0000001", "play")
    q.set_asks("callerA", "next", ["next0000001"])
    answer = q.set_asks("", "list", ["list0000001"])
    assert answer == {"queued": [], "known": {}, "failed": []}
    assert q.state("play0000001") == "queued" and q.state("next0000001") == "queued"


def test_a_play_past_a_cap_of_plays_drops_the_oldest_play():
    q = queue(cap=2)
    q.ask("play0000001", "play")
    q.ask("play0000002", "play")
    assert q.ask("play0000003", "play") == "queued"
    assert q.state("play0000001") == "none"
    assert done_of(q, "boot0000001", 0)["done"][0]["video"] == "play0000001"


def test_a_measurement_that_comes_to_nothing_waits_again_behind_its_class_then_is_dropped():
    q = queue(attempts=2)
    q.ask("aaaaaaaaaaa", "play")
    q.ask("bbbbbbbbbbb", "play")
    q.finish(q.try_take()[0], "none")
    assert q.state("aaaaaaaaaaa") == "queued"
    assert q.try_take()[0] == "bbbbbbbbbbb"
    q.finish("bbbbbbbbbbb", "known", GAIN)
    assert q.try_take()[0] == "aaaaaaaaaaa"
    q.finish("aaaaaaaaaaa", "none")
    assert q.state("aaaaaaaaaaa") == "none"
    assert done_of(q, "boot0000001", 1)["done"] == [
        {"seq": 2, "video": "aaaaaaaaaaa", "state": "dropped", "track_gain": None, "track_peak": None}]


def test_a_video_dropped_while_it_is_measured_still_completes():
    q = queue()
    q.set_asks("callerA", "next", ["aaaaaaaaaaa"])
    assert q.try_take()[0] == "aaaaaaaaaaa"
    q.set_asks("callerA", "next", ["bbbbbbbbbbb"])
    assert q.state("aaaaaaaaaaa") == "queued"
    q.finish("aaaaaaaaaaa", "known", GAIN)
    assert q.state("aaaaaaaaaaa") == "known"
    # Dropped while measured, and the measurement came to nothing: dropped then.
    assert q.try_take()[0] == "bbbbbbbbbbb"
    q.set_asks("callerA", "next", [])
    q.finish("bbbbbbbbbbb", "none")
    assert q.state("bbbbbbbbbbb") == "none"
    assert [i["state"] for i in done_of(q, "boot0000001", 0)["done"]] == ["known", "dropped"]


def test_known_and_failed_videos_are_never_queued_again_until_failures_are_forgotten():
    q = queue()
    q.ask("aaaaaaaaaaa", "play")
    q.ask("bbbbbbbbbbb", "play")
    q.finish(q.try_take()[0], "known", GAIN)
    q.finish(q.try_take()[0], "failed")
    answer = q.set_asks("callerA", "next", ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc"])
    assert answer == {"queued": ["ccccccccccc"], "known": {"aaaaaaaaaaa": GAIN}, "failed": ["bbbbbbbbbbb"]}
    assert q.ask("bbbbbbbbbbb", "play") == "failed"
    q.forget_failed()
    assert q.ask("bbbbbbbbbbb", "play") == "queued"


def test_states_go_known_failed_queued_none():
    q = queue()
    assert q.state("aaaaaaaaaaa") == "none"
    q.ask("aaaaaaaaaaa", "play")
    assert q.state("aaaaaaaaaaa") == "queued"
    q.try_take()
    assert q.state("aaaaaaaaaaa") == "queued"
    q.finish("aaaaaaaaaaa", "failed")
    assert q.state("aaaaaaaaaaa") == "failed"
    q.forget_failed()
    q.ask("aaaaaaaaaaa", "play")
    q.try_take()
    q.finish("aaaaaaaaaaa", "known", GAIN)
    assert q.state("aaaaaaaaaaa") == "known"
    assert q.known("aaaaaaaaaaa") == GAIN


def test_the_known_book_forgets_the_oldest_past_its_size():
    q = queue(keep=2)
    for video in ("aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc"):
        q.ask(video, "play")
        q.finish(q.try_take()[0], "known", GAIN)
    assert q.known("aaaaaaaaaaa") is None and q.known("ccccccccccc") == GAIN


def test_failures_are_bounded():
    q = queue(failed_keep=2)
    for video in ("aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc"):
        q.ask(video, "play")
        q.finish(q.try_take()[0], "failed")
    assert [q.state(v) for v in ("aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc")] == ["none", "failed", "failed"]


# ---- the completions feed ----------------------------------------------------------------


def test_done_answers_at_once_with_what_ended_after_the_sequence_asked():
    q = queue()
    q.ask("aaaaaaaaaaa", "play")
    q.ask("bbbbbbbbbbb", "play")
    q.finish(q.try_take()[0], "known", GAIN)
    answer = done_of(q, "boot0000001", 0)
    assert answer == {
        "boot": "boot0000001",
        "seq": 1,
        "pending": 1,
        "done": [{"seq": 1, "video": "aaaaaaaaaaa", "state": "known", "track_gain": -10.0, "track_peak": 1.135011}],
        "restarted": False,
        "lost": False,
    }


def test_done_says_restarted_for_another_boot_and_lost_past_the_ring():
    q = queue(ring=2)
    for video in ("aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc"):
        q.ask(video, "play")
        q.finish(q.try_take()[0], "failed")
    q.ask("ddddddddddd", "play")
    restarted = q.wait_done("another0001", 0)
    assert restarted["restarted"] is True and restarted["done"] == [] and restarted["seq"] == 3
    lost = done_of(q, "boot0000001", 0)
    assert lost["lost"] is True and [i["seq"] for i in lost["done"]] == [2, 3]
    assert done_of(q, "boot0000001", 1)["lost"] is False
    assert done_of(q, "boot0000001", 9)["lost"] is True


def test_done_answers_an_empty_list_at_once_when_nothing_waits():
    q = queue()
    assert done_of(q, "boot0000001", 0) == {
        "boot": "boot0000001", "seq": 0, "pending": 0, "done": [], "restarted": False, "lost": False}


def wait_until(check):
    """Waits for `check` to hold, checking every few milliseconds for at most two seconds."""
    deadline = time.monotonic() + 2.0
    while not check():
        assert time.monotonic() < deadline, "the state never came"
        time.sleep(0.005)


def test_done_holds_the_request_until_a_measurement_ends():
    q = queue()
    q.ask("aaaaaaaaaaa", "play")
    answers = []
    holder = threading.Thread(target=lambda: answers.append(q.wait_done("boot0000001", 0)))
    holder.start()
    wait_until(lambda: q._waiting == 1)
    assert answers == []
    q.try_take()
    q.finish("aaaaaaaaaaa", "known", GAIN)
    holder.join(2)
    assert answers[0]["done"][0]["video"] == "aaaaaaaaaaa" and answers[0]["pending"] == 0


def test_closing_ends_every_held_request_and_the_worker():
    q = queue()
    q.ask("aaaaaaaaaaa", "play")
    q.try_take()
    answers = []
    holder = threading.Thread(target=lambda: answers.append(q.wait_done("boot0000001", 0)))
    holder.start()
    wait_until(lambda: q._waiting == 1)
    q.close()
    holder.join(2)
    assert answers == [None]
    assert q.next_job() is None


def test_the_worker_measures_what_is_asked_and_a_measure_that_raises_comes_to_nothing():
    q = queue(attempts=1)
    measured = []

    def measure(video):
        measured.append(video)
        if video == "bbbbbbbbbbb":
            raise RuntimeError("ffmpeg went away")
        return "known", GAIN

    q.ask("aaaaaaaaaaa", "play")
    q.ask("bbbbbbbbbbb", "play")
    q.start(measure)
    q.start(measure)
    first = done_of(q, "boot0000001", 0)
    after = first["seq"]
    states = [(i["video"], i["state"]) for i in first["done"]]
    while len(states) < 2:
        answer = done_of(q, "boot0000001", after)
        after = answer["seq"]
        states += [(i["video"], i["state"]) for i in answer["done"]]
    assert states == [("aaaaaaaaaaa", "known"), ("bbbbbbbbbbb", "dropped")]
    assert measured == ["aaaaaaaaaaa", "bbbbbbbbbbb"]
    q.close()


# ---- the shim: what asks, the measurement, the endpoints -----------------------------------

app = pytest.importorskip("app")

BOOT = "feedb00t0001"


@pytest.fixture
def book(monkeypatch):
    """A queue of its own whose worker never starts unless a test starts it."""
    q = loudness.LoudnessQueue(per_minute=100, boot=BOOT, clock=Clock())
    monkeypatch.setattr(app, "_LOUDNESS", q)
    started = []
    monkeypatch.setattr(app, "_start_loudness_worker", lambda: started.append(True))
    q.started = started
    return q


class Piece:
    def __init__(self, status, headers, body):
        self.status_code = status
        self.headers = headers
        self.body = body

    def iter_content(self, chunk_size):
        for at in range(0, len(self.body), chunk_size):
            yield self.body[at:at + chunk_size]

    def close(self):
        pass


def two_bytes(url, headers, video_id):
    """googlevideo serving a two-byte file by exact ranges."""
    start = int(headers["Range"][len("bytes="):].partition("-")[0])
    if start >= 2:
        return Piece(416, {"Content-Range": "bytes */2"}, b"")
    return Piece(206, {"Content-Range": f"bytes {start}-1/2", "Content-Length": str(2 - start)}, b"ab"[start:])


@pytest.mark.parametrize(
    "query,method,range_header,asked",
    [
        ("", "GET", None, True),
        ("", "GET", "bytes=0-", True),
        ("", "GET", "bytes=0-1", True),
        ("", "GET", "bytes=4096-", False),
        ("&bg=1", "GET", None, False),
        ("&bg=1&urgent=1", "GET", None, False),
        ("&purpose=check", "GET", None, False),
        ("&purpose=check", "GET", "bytes=0-", False),
        ("&urgent=1", "GET", None, True),
        ("", "HEAD", None, False),
    ],
)
def test_only_an_interactive_play_from_the_first_byte_asks(monkeypatch, book, query, method, range_header, asked):
    monkeypatch.setattr(app, "_resolve_url", lambda video_id, bg=False: "https://googlevideo.example/x")
    monkeypatch.setattr(app, "_open_upstream", two_bytes)
    headers = {"Range": range_header} if range_header else {}
    client = app.app.test_client()
    answer = (client.head if method == "HEAD" else client.get)(f"/stream?id=playask0001{query}", headers=headers)
    answer.get_data()
    assert (book.state("playask0001") == "queued") is asked
    assert bool(book.started) is asked


def test_a_stream_of_an_id_that_is_no_video_id_asks_nothing(monkeypatch, book):
    monkeypatch.setattr(app, "_resolve_url", lambda video_id, bg=False: "https://googlevideo.example/x")
    monkeypatch.setattr(app, "_open_upstream", two_bytes)
    app.app.test_client().get("/stream?id=vid-play").get_data()
    assert book.started == []


# The audio of a song of 11 MiB: two pieces of googlevideo's 8 MiB.
SONG = bytes(range(256)) * (11 * 4096)
SONG_URL = "https://googlevideo.example/song?itag=140&dur=464.515"


class Song:
    """googlevideo serving SONG by exact ranges, with pieces from `unreachable_from` never opening
    and pieces from `refused_from` refused once, as a URL that ran out is."""

    def __init__(self):
        self.asked = []
        self.unreachable_from = set()
        self.refused_from = set()

    def open(self, url, headers, video_id):
        rng = headers["Range"][len("bytes="):]
        first, _, last = rng.partition("-")
        start, end = int(first), min(int(last), len(SONG) - 1)
        self.asked.append(headers["Range"])
        if start in self.unreachable_from:
            return None
        if start in self.refused_from:
            self.refused_from.discard(start)
            return Piece(403, {}, b"")
        return Piece(206, {"Content-Range": f"bytes {start}-{end}/{len(SONG)}"}, SONG[start:end + 1])


def child(script):
    """An ffmpeg stand-in: a Python child reading its stdin as ffmpeg would."""
    return [sys.executable, "-I", "-c", script]


# Reads every byte, checks there are exactly as many as the song has, prints the real summary.
READS_ALL = (
    "import sys\n"
    "data = sys.stdin.buffer.read()\n"
    f"sys.stderr.write({SUMMARY!r})\n"
    f"sys.exit(0 if len(data) == {len(SONG)} else 3)\n"
)


@pytest.fixture
def song(monkeypatch):
    upstream = Song()
    monkeypatch.setattr(app, "_open_upstream", upstream.open)
    monkeypatch.setattr(app, "_PIECE_RETRY_WAIT", 0)
    monkeypatch.setattr(app, "_url_cache_evict_if", lambda video_id, url: None)
    return upstream


def in_thread(target, *args):
    """Runs `target` on a thread of its own, as the loudness worker does, and returns its result."""
    result = []
    worker = threading.Thread(target=lambda: result.append(target(*args)))
    worker.start()
    worker.join(5)
    assert result, "the measurement never ended"
    return result[0]


def test_a_measurement_reads_the_whole_song_in_pieces_into_ffmpegs_stdin(monkeypatch, song):
    monkeypatch.setattr(app.loudness_info, "ffmpeg_pipe_args", lambda: child(READS_ALL))
    assert in_thread(app._measure_stream, "measured001", SONG_URL) == ("known", GAIN)
    assert song.asked == ["bytes=0-8388607", "bytes=8388608-11534335"]
    assert app._COUNTS["active_streams"] == 0


def test_every_byte_in_and_no_summary_from_a_run_that_ended_by_itself_is_failed(monkeypatch, song):
    monkeypatch.setattr(app.loudness_info, "ffmpeg_pipe_args",
                        lambda: child("import sys\nsys.stdin.buffer.read()\nsys.exit(0)\n"))
    assert in_thread(app._measure_stream, "measured002", SONG_URL) == ("failed", None)


def test_a_killed_ffmpeg_with_no_summary_comes_to_nothing(monkeypatch, song):
    # Killed after reading every byte (out of memory, a signal): nothing is said of the video.
    monkeypatch.setattr(app.loudness_info, "ffmpeg_pipe_args",
                        lambda: child("import os, sys\nsys.stdin.buffer.read()\nos._exit(137)\n"))
    assert in_thread(app._measure_stream, "measured010", SONG_URL) == ("none", None)


def test_a_full_gate_for_a_fresh_url_partway_is_transient_on_the_feed_thread(monkeypatch, song):
    song.refused_from = {8388608}
    asked = []

    def resolve(video_id, bg=False):
        raising = getattr(app._RAISE_BUSY, "on", False)
        asked.append((threading.current_thread().name, raising, bg))
        if raising:
            raise app.GateFull()
        return None

    monkeypatch.setattr(app, "_resolve_url", resolve)
    monkeypatch.setattr(app.loudness_info, "ffmpeg_pipe_args", lambda: child(READS_ALL))
    assert in_thread(app._measure_stream, "measured009", SONG_URL) == ("transient", None)
    # The re-resolve ran on the feed thread, which holds no flag of its own, on the background lane.
    assert asked == [("loudness-feed-measured009", True, True)]


def test_a_full_gate_partway_raises_only_with_raise_busy(monkeypatch, song):
    def resolve(video_id, bg=False):
        raise app.GateFull()

    monkeypatch.setattr(app, "_resolve_url", resolve)
    song.refused_from = {8388608}
    with pytest.raises(app.GateFull):
        b"".join(app.iter_pieces("measured011", SONG_URL, 0, None, raise_busy=True))
    # Without it (a /stream answer) the piece just fails and is asked for again.
    song.refused_from = {8388608}
    assert b"".join(app.iter_pieces("measured011", SONG_URL, 0, None)) == SONG
    assert getattr(app._RAISE_BUSY, "on", False) is False


def test_a_read_that_breaks_off_kills_ffmpeg_and_comes_to_nothing(monkeypatch, song):
    song.unreachable_from = {8388608}
    killed = []
    real_kill = app._kill
    monkeypatch.setattr(app, "_kill", lambda proc: killed.append(True) or real_kill(proc))
    monkeypatch.setattr(app.loudness_info, "ffmpeg_pipe_args", lambda: child(READS_ALL))
    assert in_thread(app._measure_stream, "measured003", SONG_URL) == ("none", None)
    assert killed


def test_ffmpeg_ending_before_the_last_byte_comes_to_nothing(monkeypatch, song):
    monkeypatch.setattr(app.loudness_info, "ffmpeg_pipe_args",
                        lambda: child(f"import sys\nsys.stdin.buffer.read(1000)\nsys.stderr.write({SUMMARY!r})\n"))
    assert in_thread(app._measure_stream, "measured004", SONG_URL) == ("none", None)


def test_ffmpeg_that_cannot_start_comes_to_nothing(monkeypatch, song):
    monkeypatch.setattr(app.loudness_info, "ffmpeg_pipe_args", lambda: [os.path.join("no", "such", "ffmpeg")])
    assert in_thread(app._measure_stream, "measured005", SONG_URL) == ("none", None)


class NoGate:
    def acquire(self, bg, timeout):
        pytest.fail("a measurement of a cached URL never takes a yt-dlp slot")

    def release(self, bg):
        pytest.fail("a measurement of a cached URL never takes a yt-dlp slot")


def test_a_measurement_of_a_cached_url_never_takes_a_yt_dlp_slot(monkeypatch, song):
    monkeypatch.setattr(app, "_GATE", NoGate())
    monkeypatch.setattr(app.loudness_info, "ffmpeg_pipe_args", lambda: child(READS_ALL))
    app._url_cache_put("measured006", SONG_URL)
    assert in_thread(app._measure_video, "measured006") == ("known", GAIN)


class FullGate:
    """A gate with no slot free that records how long each caller would have waited."""

    def __init__(self):
        self.waits = []

    def acquire(self, bg, timeout):
        self.waits.append((bg, timeout))
        return False

    def release(self, bg):
        pytest.fail("no slot was taken")


def test_a_full_gate_for_the_resolve_is_transient_and_waits_at_least_a_second(monkeypatch):
    gate = FullGate()
    monkeypatch.setattr(app, "_GATE", gate)
    monkeypatch.setattr(app, "_BG_GATE_WAIT_SEC", 0)
    app._url_cache_evict("measured007")
    assert in_thread(app._measure_video, "measured007") == ("transient", None)
    assert gate.waits == [(True, 1.0)]
    # Outside the worker a full gate is still answered None, as before.
    assert getattr(app._RAISE_BUSY, "on", False) is False


def measure_runs(monkeypatch, *outcomes):
    """yt-dlp answers the measurement's resolve runs with `outcomes` in turn, the player client
    in use; returns each run's arguments and keywords."""
    asked = []
    left = list(outcomes)

    def run(args, **kwargs):
        asked.append((list(args), kwargs))
        return left.pop(0)

    monkeypatch.setattr(app, "_run", run)
    monkeypatch.setattr(app, "_client_args", lambda: ["--extractor-args", "youtube:player_client=visionos"])
    return asked


def ran(stdout="", stderr="", returncode=0):
    return subprocess.CompletedProcess(args=["yt-dlp"], returncode=returncode, stdout=stdout, stderr=stderr)


def failed(message):
    return ran(stderr=f"ERROR: [youtube] measuredvid: {message}\n", returncode=1)


@pytest.mark.parametrize(
    "outcomes,result",
    [
        # YouTube says the video is gone, on both clients: it will never be measured.
        ((failed("Video unavailable. This video has been removed by the uploader"),
          failed("Video unavailable. This video has been removed by the uploader")), "failed"),
        # A limit, a bot check or a timeout passes: the minute's start goes back.
        ((failed("Sign in to confirm you're not a bot"), failed("Video unavailable")), "transient"),
        ((None, None), "transient"),
        ((failed("Video unavailable"), None), "transient"),
        # Anything else comes to nothing this time.
        ((failed("Unable to extract nsig function code"), ran(stdout="NA|NA|NA|NA|NA|NA\nNA\n")), "none"),
    ],
)
def test_the_measurements_resolve_reads_why_it_found_no_url(monkeypatch, outcomes, result):
    app._url_cache_evict("measuredvid")
    asked = measure_runs(monkeypatch, *outcomes)
    assert in_thread(app._measure_video, "measuredvid") == (result, None)
    # The player client's run, then yt-dlp's own, both on the background lane with their stderr.
    assert [args[:2] == ["--extractor-args", "youtube:player_client=visionos"] for args, _ in asked] == [True, False]
    assert all(kw["bg"] is True and kw["capture"] is True and kw["min_wait"] == 1.0 for _, kw in asked)
    assert all(facts.FORMAT_PRINT in args and args[args.index("-f") + 1] == app._AUDIO_FORMAT for args, _ in asked)


def test_the_measurements_resolve_keeps_the_url_it_found_and_measures_it(monkeypatch, song):
    with app._FACTS_LOCK:
        app._FACTS.pop("measuredurl", None)
    app._url_cache_evict("measuredurl")
    measure_runs(monkeypatch, failed("Video unavailable"), ran(stdout="140|11534336|m4a|129.5|NA|465\n" + SONG_URL + "\n"))
    monkeypatch.setattr(app.loudness_info, "ffmpeg_pipe_args", lambda: child(READS_ALL))
    assert in_thread(app._measure_video, "measuredurl") == ("known", GAIN)
    assert app._url_cache_get("measuredurl") == SONG_URL
    assert app._facts_get("measuredurl")["seconds"] == 465


def test_a_play_is_measured_by_the_worker_and_lands_in_facts(monkeypatch):
    q = loudness.LoudnessQueue(per_minute=100, boot=BOOT)
    monkeypatch.setattr(app, "_LOUDNESS", q)
    monkeypatch.setattr(app, "_measure_video", lambda video_id: ("known", GAIN))
    monkeypatch.setattr(app, "_resolve_url", lambda video_id, bg=False: "https://googlevideo.example/x")
    monkeypatch.setattr(app, "_open_upstream", two_bytes)
    app.app.test_client().get("/stream?id=workerplay1").get_data()
    done = done_of(q, BOOT, 0)
    assert done["done"][0]["video"] == "workerplay1" and done["done"][0]["state"] == "known"
    app._facts_put("workerplay1", {"itag": "140", "size": 6755585, "ext": "m4a", "abr": 129})
    answer = app.app.test_client().get("/facts?id=workerplay1").get_json()
    assert answer["loudness"] == "known"
    assert answer["track_gain"] == -10.0 and answer["track_peak"] == 1.135011
    q.close()


def test_facts_name_each_loudness_state(monkeypatch, book):
    for video in ("stateknown1", "statefail01", "statequeue1", "statenone01"):
        app._facts_put(video, {"itag": "140", "size": 100, "ext": "m4a", "abr": 129})
    book.ask("stateknown1", "play")
    book.finish(book.try_take()[0], "known", GAIN)
    book.ask("statefail01", "play")
    book.finish(book.try_take()[0], "failed")
    book.ask("statequeue1", "play")
    client = app.app.test_client()
    states = {v: client.get(f"/facts?id={v}").get_json() for v in
              ("stateknown1", "statefail01", "statequeue1", "statenone01")}
    assert {v: a["loudness"] for v, a in states.items()} == {
        "stateknown1": "known", "statefail01": "failed", "statequeue1": "queued", "statenone01": "none"}
    assert states["stateknown1"]["track_gain"] == -10.0
    assert "track_gain" not in states["statefail01"]


def test_a_new_yt_dlp_version_forgets_failures(monkeypatch, book):
    monkeypatch.setattr(app, "_YTDLP_VERSION", "2026.11.13")
    book.ask("failedvid01", "play")
    book.finish(book.try_take()[0], "failed")
    app._note_ytdlp_version("2026.11.13")
    assert book.state("failedvid01") == "failed"
    app._note_ytdlp_version("2026.11.20")
    assert book.state("failedvid01") == "none"
    assert app._features_header().split("; ")[2] == "ytdlp=2026.11.20"


@pytest.mark.parametrize(
    "query",
    [
        "class=next&ids=WM8bTdBs-cw",
        "caller=abc&class=soon&ids=WM8bTdBs-cw",
        "caller=abc&ids=WM8bTdBs-cw",
        "caller=abc&class=next&ids=short",
        "caller=a%20b&class=next&ids=WM8bTdBs-cw",
        "caller=abc&class=next&ids=aaaaaaaaaaa,bbbbbbbbbbb,ccccccccccc,ddddddddddd",
    ],
)
def test_a_bad_ask_is_400(book, query):
    answer = app.app.test_client().get(f"/loudness/set?{query}")
    assert answer.status_code == 400
    assert book.started == []


def test_an_ask_answers_what_is_queued_known_and_failed(book):
    book.ask("knownvid001", "play")
    book.finish(book.try_take()[0], "known", GAIN)
    client = app.app.test_client()
    answer = client.get("/loudness/set?caller=k1&class=next&ids=knownvid001,newvideo001")
    assert answer.status_code == 200
    assert answer.get_json() == {"queued": ["newvideo001"], "known": {"knownvid001": GAIN}, "failed": []}
    assert book.started == [True]
    # The caller's next set replaces it, and an empty one is allowed.
    assert client.get("/loudness/set?caller=k1&class=next&ids=").get_json() == {
        "queued": [], "known": {}, "failed": []}
    assert book.state("newvideo001") == "none"
    assert client.get("/loudness/set?class=list&ids=listvideo01").get_json()["queued"] == ["listvideo01"]


def test_the_feed_holds_until_a_measurement_ends_and_answers_503_on_a_stop(book):
    book.ask("feedvideo01", "play")
    book.ask("feedvideo02", "play")
    answers = []

    def hold(after):
        answers.append(app.app.test_client().get(f"/loudness/done?boot={BOOT}&after={after}"))

    holder = threading.Thread(target=hold, args=(0,))
    holder.start()
    wait_until(lambda: book._waiting == 1)
    book.finish(book.try_take()[0], "known", GAIN)
    holder.join(2)
    first = answers[0].get_json()
    assert first["done"][0]["video"] == "feedvideo01" and first["seq"] == 1 and first["pending"] == 1

    holder = threading.Thread(target=hold, args=(first["seq"],))
    holder.start()
    wait_until(lambda: book._waiting == 1)
    book.close()
    holder.join(2)
    assert answers[1].status_code == 503
    assert answers[1].get_json() == {"error": "stopping"}


def test_the_feed_refuses_a_sequence_that_is_no_number(book):
    assert app.app.test_client().get(f"/loudness/done?boot={BOOT}&after=-1").status_code == 400


@pytest.fixture
def sigterm(monkeypatch):
    """The SIGTERM handler the shim installs, with what was installed before it given by the test."""
    q = loudness.LoudnessQueue(boot=BOOT)
    monkeypatch.setattr(app, "_LOUDNESS", q)
    installed = {}
    monkeypatch.setattr(app.signal, "signal", lambda signum, handler: installed.__setitem__(signum, handler))

    def install(previous):
        monkeypatch.setattr(app.signal, "getsignal", lambda signum: previous)
        app._answer_stopping_on_sigterm()
        return installed[app.signal.SIGTERM]

    return q, installed, install


def test_sigterm_closes_the_queue_then_runs_the_handler_that_was_there(sigterm):
    q, _, install = sigterm
    called = []
    handler = install(lambda signum, frame: called.append(signum))
    handler(app.signal.SIGTERM, None)
    assert called == [app.signal.SIGTERM]
    wait_until(lambda: q._closed)
    assert q.wait_done(BOOT, 0) is None


def test_sigterm_with_pythons_own_handler_before_it_still_ends_the_process(sigterm, monkeypatch):
    q, installed, install = sigterm
    killed = []
    monkeypatch.setattr(app.os, "kill", lambda pid, signum: killed.append(signum))
    handler = install(app.signal.SIG_DFL)
    handler(app.signal.SIGTERM, None)
    assert installed[app.signal.SIGTERM] == app.signal.SIG_DFL
    assert killed == [app.signal.SIGTERM]
    wait_until(lambda: q._closed)
