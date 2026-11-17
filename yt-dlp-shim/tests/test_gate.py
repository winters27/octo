"""The gate is what stops background prewarm from starving a user pressing play,
so the properties worth pinning are the ones whose failure is invisible.

A leaked permit does not throw: the gate simply stops bounding anything (or
decays toward deadlock) and the box falls over later under load, far from the
edit that caused it. Likewise a doubled timeout budget just looks like "the shim
is slow sometimes". Both are asserted here directly.
"""
import os
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

from gate import URGENT, TieredGate  # noqa: E402


def test_reserved_slots_stay_reachable_when_background_is_saturated():
    """The whole point: background at capacity must not block a play."""
    gate = TieredGate(total=5, reserve=2)

    for _ in range(gate.total - gate.reserve):
        assert gate.acquire(bg=True, timeout=1)

    # Background is now at its ceiling and must be refused...
    assert not gate.acquire(bg=True, timeout=0.2)
    # ...while the reserved slots remain available to interactive work.
    assert gate.acquire(bg=False, timeout=0.2)
    assert gate.acquire(bg=False, timeout=0.2)


def test_failed_background_acquire_does_not_leak_a_permit():
    """A mismatched release is the classic two-semaphore bug and is silent.

    Fill the gate with interactive holders so a background acquire clears the
    outer semaphore and then fails on the main one. If the outer permit is not
    handed back, background capacity shrinks permanently.
    """
    gate = TieredGate(total=3, reserve=1)
    bg_capacity = gate.total - gate.reserve

    for _ in range(gate.total):
        assert gate.acquire(bg=False, timeout=1)

    # Clears _bg, cannot get _main, must return the _bg permit on the way out.
    assert not gate.acquire(bg=True, timeout=0.2)

    for _ in range(gate.total):
        gate.release(bg=False)

    # Full background capacity must still be there.
    for _ in range(bg_capacity):
        assert gate.acquire(bg=True, timeout=0.5), "background permit was leaked"
    assert not gate.acquire(bg=True, timeout=0.2)


def test_total_capacity_is_still_bounded_after_churn():
    """Releasing must not inflate the gate into bounding nothing."""
    gate = TieredGate(total=3, reserve=1)

    for _ in range(4):
        assert gate.acquire(bg=True, timeout=1)
        gate.release(bg=True)

    for _ in range(gate.total):
        assert gate.acquire(bg=False, timeout=0.5)
    assert not gate.acquire(bg=False, timeout=0.2), "gate stopped bounding"


def test_background_acquire_honours_one_shared_deadline():
    """Two per-semaphore timeouts would let background wait twice as long as the
    caller's own HTTP timeout, holding a worker thread for a dead response."""
    gate = TieredGate(total=2, reserve=1)
    for _ in range(gate.total):
        assert gate.acquire(bg=False, timeout=1)

    timeout = 0.4
    started = time.monotonic()
    assert not gate.acquire(bg=True, timeout=timeout)
    elapsed = time.monotonic() - started

    assert elapsed < timeout * 1.8, f"waited {elapsed:.2f}s against a {timeout}s budget"


def test_reserve_is_clamped_so_background_never_collapses():
    """A config typo must degrade background, not deadlock it."""
    gate = TieredGate(total=5, reserve=9)

    assert gate.total - gate.reserve >= 1
    assert gate.acquire(bg=True, timeout=0.5)


def test_interactive_waits_are_served_once_a_slot_frees():
    """Sanity check that the gate blocks rather than busy-fails under contention."""
    gate = TieredGate(total=1, reserve=0)
    assert gate.acquire(bg=False, timeout=1)

    acquired = []

    def waiter():
        acquired.append(gate.acquire(bg=False, timeout=2))

    t = threading.Thread(target=waiter)
    t.start()
    time.sleep(0.1)
    gate.release(bg=False)
    t.join(timeout=3)

    assert acquired == [True]


# ---- the urgent background tier -------------------------------------------------------------


def wait_until(check):
    """Waits for `check` to hold, checking every few milliseconds for at most two seconds."""
    deadline = time.monotonic() + 2.0
    while not check():
        assert time.monotonic() < deadline, "the waiters never queued"
        time.sleep(0.005)


def queue_up(gate, order, name, bg):
    """A thread waiting for a background slot that records `name` once it has one."""

    def run():
        if gate.acquire(bg=bg, timeout=2):
            order.append(name)

    thread = threading.Thread(target=run)
    thread.start()
    return thread


def test_a_released_slot_goes_to_urgent_work_before_background_work_that_waited_longer():
    gate = TieredGate(total=2, reserve=1)
    assert gate.acquire(bg=True, timeout=1)
    order = []
    background = queue_up(gate, order, "background", True)
    wait_until(lambda: gate.waiting() == (0, 1))
    urgent = queue_up(gate, order, "urgent", URGENT)
    wait_until(lambda: gate.waiting() == (1, 1))

    gate.release(bg=True)
    urgent.join(2)
    assert order == ["urgent"]
    gate.release(bg=URGENT)
    background.join(2)
    assert order == ["urgent", "background"]
    gate.release(bg=True)


def test_each_tier_is_first_come_first_served():
    gate = TieredGate(total=2, reserve=1)
    assert gate.acquire(bg=True, timeout=1)
    order = []
    threads = []
    for name in ("u1", "u2", "u3"):
        threads.append(queue_up(gate, order, name, URGENT))
        wait_until(lambda: gate.waiting()[0] == len(threads))
    # Each release hands the one held slot to the next waiter in line.
    for count in (1, 2, 3):
        gate.release(bg=True)
        wait_until(lambda: len(order) == count)
    for thread in threads:
        thread.join(2)
    assert order == ["u1", "u2", "u3"]
    gate.release(bg=URGENT)


def test_urgent_work_never_reaches_the_play_reserve():
    gate = TieredGate(total=5, reserve=2)
    for _ in range(gate.total - gate.reserve):
        assert gate.acquire(bg=URGENT, timeout=1)
    assert not gate.acquire(bg=URGENT, timeout=0.1)
    assert not gate.acquire(bg=True, timeout=0.1)
    assert gate.acquire(bg=False, timeout=0.2)
    assert gate.acquire(bg=False, timeout=0.2)


def test_an_urgent_wait_that_times_out_leaves_its_queue_and_leaks_nothing():
    gate = TieredGate(total=2, reserve=1)
    assert gate.acquire(bg=True, timeout=1)
    assert not gate.acquire(bg=URGENT, timeout=0.05)
    assert gate.waiting() == (0, 0)
    gate.release(bg=True)
    # The slot was freed, not handed to the waiter that left.
    assert gate.acquire(bg=URGENT, timeout=0.2)
    assert not gate.acquire(bg=True, timeout=0.05)
    gate.release(bg=URGENT)
    assert gate.acquire(bg=True, timeout=0.2)


def test_urgent_and_background_share_one_limit():
    gate = TieredGate(total=4, reserve=1)
    assert gate.acquire(bg=URGENT, timeout=1)
    assert gate.acquire(bg=True, timeout=1)
    assert gate.acquire(bg=URGENT, timeout=1)
    assert not gate.acquire(bg=True, timeout=0.05)
    assert not gate.acquire(bg=URGENT, timeout=0.05)
