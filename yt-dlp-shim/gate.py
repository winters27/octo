"""Global cap on concurrent yt-dlp processes, with a slice reserved for
interactive work.

Octo prewarms upcoming tracks in the background. Those resolves are
fire-and-forget, but they used to compete on equal terms with a user pressing
play, so a burst could leave an interactive resolve queued behind eight
background ones.

Background callers must clear an outer limit sized (total - reserve) before
they reach the main gate, so background can never hold more than that many slots
and `reserve` slots stay reachable by an interactive request. Interactive
callers take the main gate directly and are never blocked by the outer one.

Background work comes in two tiers. Urgent background work (`bg=URGENT`, work a
person waits on that must still never take a play's slot) and plain background
work wait in two queues for the outer limit, each first come first served, and a
slot handed back goes straight to the head of the urgent queue, else to the head
of the background one. Urgent work shares background's limit, so it never
reaches the reserve either.

Acquire and release are paired on one object on purpose. The failure mode of a
hand-rolled two-semaphore scheme is a mismatched release: forget to hand back
the outer permit and background capacity decays toward zero, hand back a permit
that was never taken and the gate silently stops bounding anything. Both are
invisible in production until the box falls over.

Kept free of any app.py import so it stays cheap to unit test: importing app.py
initializes a sqlite meta cache and pulls in flask and requests.
"""
from __future__ import annotations

import threading
import time
from collections import deque

# The `bg` value of urgent background work. False is interactive work and True plain background.
URGENT = 2


class _Waiter:
    """One background caller waiting for the outer limit; `granted` once a slot was handed to it."""

    __slots__ = ("event", "granted")

    def __init__(self):
        self.event = threading.Event()
        self.granted = False


class TieredGate:
    """A counting gate where background work cannot consume every slot."""

    def __init__(self, total: int, reserve: int):
        # Clamp rather than trust the environment. reserve >= total would leave
        # background with a zero-capacity limit, which is not "background is
        # deprioritized" but "background deadlocks until it times out", and the
        # symptom (discovery quietly stops working) is far from the cause.
        total = max(1, total)
        reserve = min(max(0, reserve), total - 1)
        self.total = total
        self.reserve = reserve
        self._main = threading.Semaphore(total)
        self._bg_limit = total - reserve
        self._bg_lock = threading.Lock()
        self._bg_held = 0
        self._urgent: deque[_Waiter] = deque()
        self._background: deque[_Waiter] = deque()

    def acquire(self, bg, timeout: float) -> bool:
        """Take a slot. `bg` is False (interactive), True (background) or URGENT. Returns False if
        `timeout` elapsed without one."""
        if not bg:
            return self._main.acquire(timeout=timeout)

        # One budget spanning both acquisitions, not `timeout` each. Two
        # independent waits would let a background request block for twice the
        # caller's own HTTP timeout, holding a worker thread for a response
        # nobody is left to read.
        deadline = time.monotonic() + timeout
        if not self._take_background(bg == URGENT, timeout):
            return False
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not self._main.acquire(timeout=remaining):
            self._give_background()
            return False
        return True

    def release(self, bg) -> None:
        """Hand a slot back. `bg` must match the value passed to acquire."""
        self._main.release()
        if bg:
            self._give_background()

    def _take_background(self, urgent: bool, timeout: float) -> bool:
        """One slot of the background limit, waiting in the caller's tier queue for one handed back."""
        with self._bg_lock:
            # A slot is only ever free while both queues are empty: a release with waiters hands
            # its slot on instead of freeing it.
            if self._bg_held < self._bg_limit:
                self._bg_held += 1
                return True
            waiter = _Waiter()
            queue = self._urgent if urgent else self._background
            queue.append(waiter)
        if waiter.event.wait(max(0.0, timeout)):
            return True
        with self._bg_lock:
            if waiter.granted:
                return True
            queue.remove(waiter)
            return False

    def _give_background(self) -> None:
        """Hands a background slot to the head of the urgent queue, else of the background one,
        else frees it."""
        with self._bg_lock:
            for queue in (self._urgent, self._background):
                if queue:
                    waiter = queue.popleft()
                    waiter.granted = True
                    waiter.event.set()
                    return
            self._bg_held -= 1

    def waiting(self) -> tuple[int, int]:
        """How many urgent and background callers wait for the background limit now."""
        with self._bg_lock:
            return len(self._urgent), len(self._background)
