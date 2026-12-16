"""The rate-limit cooldown: a minute first, doubling up to fifteen while rate limits follow one
another, back to a minute after a run that succeeded, deaf to what runs that started before it
report while it runs, and waited out by sleeping. Rate limits through two whole fifteen-minute
cooldowns mean YouTube blocks the address: one try starts as each cooldown ends, and its success
ends the block."""
import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from cooldown import Cooldown


class Clock:
    def __init__(self):
        self.now = 500.0
        self.slept = []

    def __call__(self):
        return self.now

    def sleep(self, seconds):
        self.slept.append(seconds)
        self.now += seconds


def cooldown(clock):
    return Cooldown(60, 900, clock=clock, sleep=clock.sleep)


def blocked(clock):
    """A cooldown whose seventh rate limit in a row, after two whole fifteen-minute cooldowns,
    has just started the next one."""
    held = cooldown(clock)
    for _ in range(6):
        clock.now += held.hit()
    held.hit()
    return held


def test_none_runs_before_a_rate_limit():
    assert cooldown(Clock()).remaining() == 0


def test_a_rate_limit_holds_a_minute_rounded_up_to_whole_seconds():
    clock = Clock()
    held = cooldown(clock)
    assert held.hit() == 60
    assert held.remaining() == 60
    clock.now += 0.5
    assert held.remaining() == 60
    clock.now += 59.5
    assert held.remaining() == 0


def test_rate_limits_that_follow_one_another_double_up_to_fifteen_minutes():
    clock = Clock()
    held = cooldown(clock)
    waits = []
    for _ in range(6):
        waits.append(held.hit())
        clock.now += waits[-1]
    assert waits == [60, 120, 240, 480, 900, 900]


def test_a_success_brings_the_next_back_to_a_minute():
    clock = Clock()
    held = cooldown(clock)
    held.hit()
    clock.now += 60
    assert held.hit() == 120
    clock.now += 120
    held.clear()
    assert held.hit() == 60


def test_what_runs_report_while_it_runs_changes_nothing():
    clock = Clock()
    held = cooldown(clock)
    held.hit()
    clock.now += 10
    assert held.hit() == 50
    held.clear()
    assert held.remaining() == 50
    clock.now += 50
    assert held.hit() == 120


def test_wait_out_sleeps_until_it_ends_and_not_at_all_when_none_runs():
    clock = Clock()
    held = cooldown(clock)
    held.wait_out()
    assert clock.slept == []
    held.hit()
    held.wait_out()
    assert clock.slept == [60]
    assert held.remaining() == 0


def test_rate_limits_through_two_whole_fifteen_minute_cooldowns_mean_youtube_blocks_the_address():
    clock = Clock()
    held = cooldown(clock)
    for wait in (60, 120, 240, 480, 900, 900):
        assert held.hit() == wait
        assert not held.blocked()
        clock.now += wait
    assert held.hit() == 900
    assert held.blocked()


def test_before_a_block_every_run_may_start_once_a_cooldown_ends():
    clock = Clock()
    held = cooldown(clock)
    clock.now += held.hit()
    assert held.admit() == 0
    assert held.admit() == 0
    assert held.remaining() == 0


def test_while_blocked_one_try_starts_as_each_cooldown_ends_and_the_next_starts_with_it():
    clock = Clock()
    held = blocked(clock)
    assert held.admit() == 900
    clock.now += 900
    assert held.admit() == 0
    assert held.admit() == 900
    clock.now += 30
    assert held.hit() == 870
    held.clear()
    assert held.blocked()
    assert held.remaining() == 870
    clock.now += 870
    assert held.admit() == 0
    clock.now += 900
    assert held.admit() == 0
    assert held.blocked()


def test_the_tries_success_ends_the_block_and_the_back_off():
    clock = Clock()
    held = blocked(clock)
    clock.now += 900
    assert held.admit() == 0
    clock.now += 5
    held.clear()
    assert not held.blocked()
    assert held.remaining() == 0
    assert held.hit() == 60


def test_while_blocked_a_success_that_is_not_the_try_changes_nothing():
    clock = Clock()
    held = blocked(clock)
    held.clear()
    assert held.blocked()
    assert held.remaining() == 900
