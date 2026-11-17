"""ReplayGain for streamed videos: EBU R128 loudness, measured with ffmpeg from a queue.

Measuring reads the whole audio again, so videos are measured only when asked: a play (`play`),
the next songs of a listener's queue (`next`) or the first songs of a list being served (`list`),
in that order, one measurement at a time, at most a few a minute, and never again once known.
Every measurement that ends, and every ask that is dropped, is a completion Octo reads back from
one feed. Kept free of any app.py import so it stays cheap to unit test.
"""
from __future__ import annotations

import re
import threading
import time
from collections import OrderedDict, deque
from typing import Callable, Optional

# ReplayGain 2.0 plays every track at -18 LUFS.
REFERENCE_LUFS = -18.0

_INTEGRATED = re.compile(r"Integrated loudness:\s*\n\s*I:\s*(-?\d+(?:\.\d+)?)\s*LUFS")
_TRUE_PEAK = re.compile(r"True peak:\s*\n\s*Peak:\s*(-?\d+(?:\.\d+)?|-inf)\s*dBFS")

# The classes of an ask, most urgent first.
CLASSES = ("play", "next", "list")
_RANK = {name: rank for rank, name in enumerate(CLASSES)}

# The most `next` asks one caller holds.
NEXT_PER_CALLER = 3


def ffmpeg_pipe_args() -> list[str]:
    """The ffmpeg run that measures the audio written to its stdin: integrated loudness and true
    peak. It reads nothing but the pipe, and the filter's per-frame lines go to the verbose level,
    which ffmpeg does not print, so the output is the summary alone."""
    return [
        "ffmpeg", "-nostats", "-hide_banner", "-nostdin", "-protocol_whitelist", "pipe",
        "-i", "pipe:0", "-vn", "-af", "ebur128=peak=true:framelog=verbose", "-f", "null", "-",
    ]


def parse_ebur128(output: str) -> Optional[tuple[float, Optional[float]]]:
    """(integrated LUFS, true peak dBFS) from the ebur128 filter's summary, or None without one.

    The summary is the last block ffmpeg prints, so the last match wins over any progress lines.
    """
    integrated = _INTEGRATED.findall(output or "")
    if not integrated:
        return None
    peaks = _TRUE_PEAK.findall(output or "")
    peak = None
    if peaks and peaks[-1] != "-inf":
        peak = float(peaks[-1])
    return float(integrated[-1]), peak


def replay_gain(integrated_lufs: float, true_peak_dbfs: Optional[float]) -> dict:
    """ReplayGain's track gain (dB to reach the reference) and track peak (linear, 1.0 = full scale)."""
    gain = round(REFERENCE_LUFS - integrated_lufs, 2)
    peak = None if true_peak_dbfs is None else round(10 ** (true_peak_dbfs / 20.0), 6)
    return {"track_gain": gain, "track_peak": peak}


class _Entry:
    """One queued video and every reason it is queued for."""

    __slots__ = ("video", "play", "listed", "callers", "order", "attempts")

    def __init__(self, video: str):
        self.video = video
        self.play = False
        self.listed = False
        self.callers: set[str] = set()
        self.order = 0
        self.attempts = 0

    def rank(self) -> Optional[int]:
        """The rank of its most urgent reason, or None when nothing asks for it any more."""
        if self.play:
            return _RANK["play"]
        if self.callers:
            return _RANK["next"]
        if self.listed:
            return _RANK["list"]
        return None


class LoudnessQueue:
    """What is known, what failed, what waits to be measured and why, and what has ended.

    One measurement runs at a time, from a worker of its own, apart from the yt-dlp gate's slots,
    and at most `per_minute` start in any minute. Waiting videos are taken `play` first, then
    `next`, then `list`, each class in the order it was asked; an ask for a video already waiting
    raises it to the more urgent class. Each caller holds at most three `next` asks, which its
    next set replaces. Past `cap` waiting videos, `list` asks are dropped first, then the oldest
    caller's `next` asks. Every measurement that ends and every ask dropped is a completion with
    its own sequence number, kept in a ring of `ring` for `wait_done`.

    A measurement that comes to nothing (`none`) or hit a passing trouble (`transient`: no gate
    slot, a timeout, YouTube asking to try later) leaves the video waiting, behind the others of
    its class, until it has had `attempts` tries; `transient` also gives the minute's start
    back. `failed` is kept, bounded, until `forget_failed`.
    """

    def __init__(self, per_minute: int = 2, cap: int = 64, keep: int = 4096, failed_keep: int = 1024,
                 ring: int = 256, attempts: int = 3, boot: str = "",
                 clock: Callable[[], float] = time.monotonic):
        self.per_minute = max(1, per_minute)
        self.cap = max(1, cap)
        self.keep = max(1, keep)
        self.failed_keep = max(1, failed_keep)
        self.attempts = max(1, attempts)
        self.boot = boot
        self._clock = clock
        self._cond = threading.Condition(threading.Lock())
        self._known: "OrderedDict[str, dict]" = OrderedDict()
        self._failed: "OrderedDict[str, bool]" = OrderedDict()
        self._entries: dict[str, _Entry] = {}
        self._callers: "OrderedDict[str, list[str]]" = OrderedDict()
        self._running: Optional[str] = None
        self._running_start: Optional[float] = None
        self._starts: deque[float] = deque()
        self._ring: deque[dict] = deque(maxlen=max(1, ring))
        self._seq = 0
        self._order = 0
        self._waiting = 0
        self._closed = False
        self._worker: Optional[threading.Thread] = None

    # --- reading ---------------------------------------------------------------------------

    def known(self, video: str) -> Optional[dict]:
        """{track_gain, track_peak} once measured, else None."""
        with self._cond:
            found = self._known.get(video)
            if found is None:
                return None
            self._known.move_to_end(video)
            return dict(found)

    def state(self, video: str) -> str:
        """known, failed, queued (waiting or being measured) or none, in that precedence."""
        with self._cond:
            return self._state_locked(video)

    def _state_locked(self, video: str) -> str:
        if video in self._known:
            return "known"
        if video in self._failed:
            return "failed"
        if video in self._entries:
            return "queued"
        return "none"

    # --- asking ----------------------------------------------------------------------------

    def ask(self, video: str, cls: str) -> str:
        """Queues one `play` or `list` ask for `video`; returns its state after."""
        with self._cond:
            self._add(video, cls, None)
            return self._state_locked(video)

    def set_asks(self, caller: str, cls: str, videos: list[str]) -> dict:
        """Asks for `videos` in class `cls`. For `next` they replace every `next` ask `caller`
        held before (an empty list drops them all), the first three kept. Answers
        {"queued": [...], "known": {video: {track_gain, track_peak}}, "failed": [...]} for the
        videos asked, in their order; a video left out of all three found no room."""
        if cls not in _RANK:
            raise ValueError(f"no class {cls!r}")
        asked = list(dict.fromkeys(v for v in videos if v))
        if cls == "next":
            asked = asked[:NEXT_PER_CALLER]
        with self._cond:
            if cls == "next":
                for video in self._callers.pop(caller, []):
                    if video not in asked:
                        self._drop_reason(video, "next", caller)
                accepted = [video for video in asked if self._add(video, "next", caller)]
                if accepted:
                    self._callers[caller] = accepted
            else:
                for video in asked:
                    self._add(video, cls, caller)
            answer = {"queued": [], "known": {}, "failed": []}
            for video in asked:
                state = self._state_locked(video)
                if state == "known":
                    answer["known"][video] = dict(self._known[video])
                elif state == "failed":
                    answer["failed"].append(video)
                elif state == "queued":
                    answer["queued"].append(video)
            return answer

    def _add(self, video: str, cls: str, caller: Optional[str]) -> bool:
        """Adds one reason to measure `video`. True when it waits or runs now."""
        if not video or video in self._known or video in self._failed:
            return False
        entry = self._entries.get(video)
        if entry is None:
            if not self._make_room(cls, caller):
                return False
            entry = _Entry(video)
            self._entries[video] = entry
        before = entry.rank()
        if cls == "play":
            entry.play = True
        elif cls == "next":
            entry.callers.add(caller or "")
        else:
            entry.listed = True
        if before is None or entry.rank() < before:
            entry.order = self._next_order()
        self._cond.notify_all()
        return True

    def _next_order(self) -> int:
        self._order += 1
        return self._order

    def _waiting_count(self) -> int:
        return len(self._entries) - (1 if self._running in self._entries else 0)

    def _oldest(self, fits: Callable[[_Entry], bool]) -> Optional[_Entry]:
        found = [e for e in self._entries.values() if e.video != self._running and fits(e)]
        return min(found, key=lambda e: e.order) if found else None

    def _make_room(self, cls: str, caller: Optional[str]) -> bool:
        """Room for one more waiting video, dropping `list` asks first, then the oldest other
        caller's `next` asks, and for a `play` ask last the oldest play-only ask. False when the
        ask is the one left out."""
        while self._waiting_count() >= self.cap:
            listed = self._oldest(lambda e: e.rank() == _RANK["list"])
            if listed is not None:
                self._drop_reason(listed.video, "list", None)
                continue
            if cls == "list":
                return False
            other = next((c for c in self._callers if c != caller), None)
            if other is not None:
                for video in self._callers.pop(other):
                    self._drop_reason(video, "next", other)
                continue
            if cls == "next":
                return False
            played = self._oldest(lambda e: e.play and not e.callers and not e.listed)
            if played is None:
                return False
            self._drop_reason(played.video, "play", None)
        return True

    def _drop_reason(self, video: str, cls: str, caller: Optional[str]) -> None:
        entry = self._entries.get(video)
        if entry is None:
            return
        if cls == "play":
            entry.play = False
        elif cls == "next":
            entry.callers.discard(caller or "")
        else:
            entry.listed = False
        if entry.rank() is None and video != self._running:
            del self._entries[video]
            self._complete(video, "dropped", None)

    def _forget_asks(self, video: str) -> None:
        """Takes `video` out of every caller's `next` asks."""
        for caller in list(self._callers):
            videos = self._callers[caller]
            if video in videos:
                videos.remove(video)
                if not videos:
                    del self._callers[caller]

    # --- measuring -------------------------------------------------------------------------

    def try_take(self) -> tuple[Optional[str], Optional[float]]:
        """(video, None) when a measurement of `video` starts now, counted against the minute;
        (None, seconds) when the minute has no room for that many seconds more; (None, None)
        when nothing waits or a measurement runs."""
        with self._cond:
            return self._try_take_locked()

    def _try_take_locked(self) -> tuple[Optional[str], Optional[float]]:
        if self._closed or self._running is not None or not self._entries:
            return None, None
        now = self._clock()
        while self._starts and now - self._starts[0] >= 60.0:
            self._starts.popleft()
        if len(self._starts) >= self.per_minute:
            return None, max(0.0, 60.0 - (now - self._starts[0]))
        entry = min(self._entries.values(), key=lambda e: (e.rank(), e.order))
        self._running = entry.video
        self._running_start = now
        self._starts.append(now)
        return entry.video, None

    def next_job(self) -> Optional[str]:
        """Waits until a measurement may start and returns its video; None once closed."""
        with self._cond:
            while True:
                if self._closed:
                    return None
                video, wait = self._try_take_locked()
                if video is not None:
                    return video
                self._cond.wait(wait)

    def finish(self, video: str, outcome: str, measured: Optional[dict] = None) -> None:
        """Ends the measurement of `video`: `known` with {track_gain, track_peak}, `failed`,
        `none` (it comes to nothing this time) or `transient` (a passing trouble, which gives the
        minute's start back). Both of the last count one try."""
        with self._cond:
            if self._running == video:
                self._running = None
                if outcome == "transient" and self._running_start in self._starts:
                    self._starts.remove(self._running_start)
                self._running_start = None
            entry = self._entries.get(video)
            if outcome == "known" and measured and measured.get("track_gain") is not None:
                self._entries.pop(video, None)
                self._forget_asks(video)
                self._failed.pop(video, None)
                self._known[video] = {"track_gain": measured["track_gain"],
                                      "track_peak": measured.get("track_peak")}
                self._known.move_to_end(video)
                while len(self._known) > self.keep:
                    self._known.popitem(last=False)
                self._complete(video, "known", self._known[video])
            elif outcome == "failed":
                self._entries.pop(video, None)
                self._forget_asks(video)
                self._failed[video] = True
                self._failed.move_to_end(video)
                while len(self._failed) > self.failed_keep:
                    self._failed.popitem(last=False)
                self._complete(video, "failed", None)
            elif entry is not None:
                entry.attempts += 1
                if entry.rank() is None or entry.attempts >= self.attempts:
                    del self._entries[video]
                    self._forget_asks(video)
                    self._complete(video, "dropped", None)
                else:
                    entry.order = self._next_order()
            self._cond.notify_all()

    def forget_failed(self) -> None:
        """Lets every video that failed be measured again (a new yt-dlp can read what an older
        one could not)."""
        with self._cond:
            self._failed.clear()

    def start(self, measure: Callable[[str], tuple]) -> None:
        """Starts the one worker that measures waiting videos with `measure(video) -> (outcome,
        measured)`, once. A `measure` that raises comes to nothing."""
        with self._cond:
            if self._worker is not None or self._closed:
                return
            self._worker = threading.Thread(target=self._work, args=(measure,), name="loudness", daemon=True)
            self._worker.start()

    def _work(self, measure: Callable[[str], tuple]) -> None:
        while True:
            video = self.next_job()
            if video is None:
                return
            outcome, measured = "none", None
            try:
                outcome, measured = measure(video)
            except Exception:
                outcome, measured = "none", None
            finally:
                self.finish(video, outcome, measured)

    # --- completions -----------------------------------------------------------------------

    def _complete(self, video: str, state: str, measured: Optional[dict]) -> None:
        self._seq += 1
        self._ring.append({
            "seq": self._seq,
            "video": video,
            "state": state,
            "track_gain": measured.get("track_gain") if measured else None,
            "track_peak": measured.get("track_peak") if measured else None,
        })
        self._cond.notify_all()

    def _done_locked(self, boot: str, after: int) -> Optional[dict]:
        answer = {
            "boot": self.boot,
            "seq": self._seq,
            "pending": len(self._entries),
            "done": [],
            "restarted": False,
            "lost": False,
        }
        if boot != self.boot:
            answer["restarted"] = True
            return answer
        oldest = self._ring[0]["seq"] if self._ring else self._seq + 1
        if after > self._seq or after < oldest - 1:
            answer["lost"] = True
        answer["done"] = [dict(item) for item in self._ring if item["seq"] > after]
        if answer["done"] or answer["lost"] or not self._entries:
            return answer
        return None

    def wait_done(self, boot: str, after: int) -> Optional[dict]:
        """The completions after `after`: at once when there are any, when `boot` is not this
        shim's (restarted), when `after` is older than the ring keeps (lost) or when nothing waits
        or runs (an empty list); otherwise once the next completion lands. None once closed."""
        with self._cond:
            self._waiting += 1
            try:
                while True:
                    if self._closed:
                        return None
                    answer = self._done_locked(boot, after)
                    if answer is not None:
                        return answer
                    self._cond.wait()
            finally:
                self._waiting -= 1

    def close(self) -> None:
        """Ends every wait: the worker stops and held feed requests answer that the shim is stopping."""
        with self._cond:
            self._closed = True
            self._cond.notify_all()
