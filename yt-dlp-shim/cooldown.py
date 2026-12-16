"""How long the shim leaves YouTube alone after YouTube rate-limited it.

A run whose output shows a rate limit starts a cooldown, and no yt-dlp starts until it ends. The
first lasts `first` seconds; each rate limit that comes after a cooldown ended, with no successful
run between, doubles the next one, up to `longest`. A successful run brings the next one back to
`first`. A rate limit or a success reported while a cooldown runs comes from a run that started
before it, and changes nothing.

Rate limits that go on through BLOCKED_AFTER whole cooldowns of `longest` with no run succeeding
mean YouTube blocks this address. Then one run is let through as each cooldown ends, and the next
cooldown starts with it; that run's success ends the block and the back-off.

Kept free of any app.py import, as gate.py is, so it stays cheap to unit test.
"""
from __future__ import annotations

import math
import threading
import time
from typing import Callable

BLOCKED_AFTER = 2


class Cooldown:
    """The process-wide back-off after YouTube's rate limits."""

    def __init__(self, first: int, longest: int, clock: Callable[[], float] = time.monotonic,
                 sleep: Callable[[float], None] = time.sleep):
        self.first = max(1, first)
        self.longest = max(self.first, longest)
        self._clock = clock
        self._sleep = sleep
        self._lock = threading.Lock()
        self._until: float | None = None
        self._next = self.first
        self._longest_in_a_row = 0
        self._trying = False

    def remaining(self) -> int:
        """Whole seconds until the cooldown ends, rounded up; 0 when none runs."""
        with self._lock:
            return self._left()

    def blocked(self) -> bool:
        """Whether YouTube blocks this address: a rate limit came after BLOCKED_AFTER whole
        cooldowns of `longest` in a row, with no run succeeding since."""
        with self._lock:
            return self._blocked()

    def admit(self) -> int:
        """What a run about to start meets: 0 lets it start, else the seconds left. While blocked,
        the first run after a cooldown ended is the one try, and the next cooldown starts with it."""
        with self._lock:
            left = self._left()
            if left or not self._blocked():
                return left
            self._until = self._clock() + self.longest
            self._trying = True
            return 0

    def hit(self) -> int:
        """A run met the rate limit: the next cooldown starts unless one runs. Its seconds left."""
        with self._lock:
            self._trying = False
            left = self._left()
            if left:
                return left
            seconds = self._next
            if seconds == self.longest:
                self._longest_in_a_row += 1
            self._until = self._clock() + seconds
            self._next = min(seconds * 2, self.longest)
            return seconds

    def clear(self) -> None:
        """A run succeeded: the next cooldown is the first again and any block ends, unless a
        cooldown runs that this run is not the try of."""
        with self._lock:
            if self._trying or not self._left():
                self._until = None
                self._next = self.first
                self._longest_in_a_row = 0
                self._trying = False

    def wait_out(self) -> None:
        """Sleeps until no cooldown runs."""
        left = self.remaining()
        while left:
            self._sleep(left)
            left = self.remaining()

    def _blocked(self) -> bool:
        return self._longest_in_a_row > BLOCKED_AFTER

    def _left(self) -> int:
        if self._until is None:
            return 0
        return max(0, math.ceil(self._until - self._clock()))
