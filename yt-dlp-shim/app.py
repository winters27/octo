"""
yt-dlp shim — a tiny Flask service that wraps yt-dlp behind two endpoints.

Why this is a separate container instead of in-process inside Octo:
  Spawning yt-dlp from .NET via System.Diagnostics.Process inside an LXC
  produced wedge conditions on client cancellation (the LXC's namespace
  state would lock up). Isolating yt-dlp here means Octo only ever talks
  HTTP to this service, and any process-management quirks stay sandboxed.

Endpoints:
  GET /search?q=<query>[&duration=<sec>]
      One yt-dlp extraction returning {video_id, title, duration, channel}.
      Without a duration hint it also resolves and caches the stream URL in
      the SAME extraction, so a later /stream is a deterministic cache hit.
      With a hint it picks the closest-length of several flat candidates
      (cheap, no per-video extraction), then resolves the winner's URL.

  GET /facts?id=<videoId>
      The stream /stream would send for a video: format id (itag), exact
      size in bytes, container and bit rate. /search carries the same fields
      for the video it found.

  GET /candidates?q=<query>[&duration=<sec>][&skip=<id,id>][&limit=<n>]
      Up to `limit` (1 to 20, 10 when not sent) videos for the query, ranked
      as /search ranks them, without resolving any stream: {"candidates":
      [{video_id, title, duration, channel}, ...], "rank"}. 404 no_hit when
      there is none, 502 search_failed when the search failed, 503 busy when
      the gate is full.

  GET /facts?id=<videoId>&fresh=1
      The same facts from a resolve run now for this request alone: no
      cache is read or written, the answer names the uploading channel
      (channel, channel_id, uploader_url) and says "fresh": true, and a
      resolve that finds no URL says why (410
      removed, 403 refused, 503 busy, 502 anything else).

  GET /stream?id=<videoId>
      Resolves the best-audio URL (cached), then proxies bytes from
      YouTube's CDN to the caller. Streaming chunks so this stays
      flat-memory regardless of song length, and so cancellation is
      honored immediately (the upstream connection closes when the
      caller disconnects).

  GET /stream?id=<videoId>&fresh=1[&itag=<n>]
      The same bytes from a URL resolved now for this request alone, at
      the exact format itag names when given (404 itag_unavailable when
      YouTube no longer serves it). Every fresh answer carries the header
      X-Octo-Fresh: 1.

  Every facts object (/facts, /search, fresh facts) carries the video's
  length: {seconds, seconds_from, seconds_itag}, from the URL's own `dur`
  ("stream", with that format's itag) else yt-dlp's listed length
  ("listed"), else all null; and {loudness}: known (with track_gain and
  track_peak), failed, queued or none. Every /stream answer that sends bytes
  or headers for them (plain, pieced, 416, HEAD) carries X-Octo-Seconds,
  X-Octo-Seconds-From and X-Octo-Itag when they are known, and every answer
  of any kind carries X-Octo-Shim-Features (features, shim and yt-dlp
  versions, whether yt-dlp runs unpacked or as the zip, boot id).

  While YouTube rate-limits this address (a failed run's output shows HTTP Error 429, a bot or
  captcha check, or "try again later"), no yt-dlp starts for a cooldown: a minute, doubling on
  each rate limit that follows the last up to fifteen minutes, back to a minute after a run that
  succeeded. Meanwhile every answer that would start yt-dlp is, at once, 503
  {"error":"rate_limited","retry_after":N} with Retry-After: N ("fresh": true on a fresh one). A
  full gate stays 503 {"error":"busy"}. Rate limits that go on through two whole fifteen-minute
  cooldowns with no run succeeding mean YouTube blocks this address: the answer adds
  "blocked": true and X-Octo-Blocked: 1, one run is let through as each cooldown ends, and the
  first that succeeds ends the block.

  GET /loudness/set?caller=<key>&class=play|next|list&ids=<id,id,id>
      Asks for up to three videos' loudness. class=next replaces every next
      ask `caller` held before (an empty ids drops them). Answers {"queued",
      "known", "failed"} for the videos asked.

  GET /loudness/done?boot=<boot id>&after=<seq>
      The measurements that ended and the asks that were dropped after
      `after`, held until there is one while anything is queued: {"boot",
      "seq", "pending", "done", "restarted", "lost"}. 503 while the shim stops.

  GET /download/progress?dest=<dest>
      How far the running /download of `dest` has got: {"fraction": 0..1}, or
      {"fraction": null} before yt-dlp's first progress line or when no such
      download is running.
"""
from __future__ import annotations

from contextlib import contextmanager
import json
import logging
import math
import os
import re
import shutil
import signal
import sqlite3
import subprocess
import threading
import time
import unicodedata
import uuid
from typing import Optional

import requests
from requests.adapters import HTTPAdapter
from flask import Flask, Response, abort, has_request_context, jsonify, request, stream_with_context

import bandcamp
import extra_media
import soundcloud
import ytm
import ytdlp_unpack

import dlprogress
import facts as stream_info
import loudness as loudness_info
from cooldown import Cooldown
from gate import URGENT, TieredGate
from loudness import LoudnessQueue

# The binary baked into the image. Never written to, so a rebuild is always a
# clean floor to fall back to.
YTDLP_DIST = os.environ.get("YTDLP_DIST_PATH", "/usr/local/bin/yt-dlp")
# The binary actually executed. Compose points this at a volume so a self-update
# survives `docker compose up -d` recreating the container; left at the dist path
# the shim still works, it just re-updates after each recreate.
YTDLP = os.environ.get("YTDLP_PATH", YTDLP_DIST)
PORT = int(os.environ.get("PORT", "8080"))
# Whether yt-dlp runs from an unpacked copy of the zip once one is ready (see _unpack_job).
# YTDLP_UNPACK=0 keeps the zip, as before.
_UNPACK_ON = os.environ.get("YTDLP_UNPACK", "1").strip().lower() not in ("0", "false", "no", "off")
# Where a copy unpacked at image build lives, reused when its hash matches the zip.
_UNPACK_BAKED_ROOT = os.environ.get("YTDLP_UNPACKED_BAKED_ROOT", "/opt")

# Root the /download endpoint is allowed to write under (the shared music mount).
# dest arrives over the wire, so downloads are confined here even though the shim
# is internal-only.
_DOWNLOAD_ROOT = os.path.realpath(os.environ.get("DOWNLOAD_ROOT", "/music"))

# Audio format selector shared by /search (single-extraction warm) and
# /stream's _resolve_url (cold path), so both request the exact same format.
# Format 140 is audio-only m4a (AAC); yt-dlp -g / --print returns one
# contiguous googlevideo URL with a Content-Length for it. Format 18 (the old
# muxed 360p mp4) is being phased out by YouTube and 502s on a growing share.
_AUDIO_FORMAT = os.environ.get(
    "YTDLP_AUDIO_FORMAT",
    "140/bestaudio[ext=m4a]/bestaudio[ext=webm]/bestaudio",
)

# The YouTube player client asked for stream URLs. yt-dlp's own clients hand out URLs that
# googlevideo refuses until 4 to 14 s after the resolve (their `available_at`); the visionos
# client's are ready as the resolve ends. Empty uses yt-dlp's own choice. When this client gives
# no URL but yt-dlp's own does, the client is left out for _PLAYER_CLIENT_REST_SEC.
_PLAYER_CLIENT = os.environ.get("YTDLP_PLAYER_CLIENT", "visionos").strip()
_PLAYER_CLIENT_REST_SEC = int(os.environ.get("YTDLP_PLAYER_CLIENT_REST_SEC", "1800"))
# The longest a fetch waits for its URL's `available_at`. A URL further off than this is
# fetched at the limit and left to the 403 path.
_URL_READY_WAIT_MAX_SEC = float(os.environ.get("URL_READY_WAIT_MAX_SEC", "20"))

# User-Agent sent to googlevideo when proxying bytes. Empty (the default) keeps
# requests' own python-requests/x.y, i.e. existing behaviour. Signed URLs from
# some player clients are refused for a mismatched UA, so this exists to test
# that without a code change; it is off by default so it cannot confound the
# 403 diagnostics in stream().
_UPSTREAM_UA = os.environ.get("UPSTREAM_USER_AGENT", "").strip()

# yt-dlp's cache holds the player base.js and solved signatures, and is
# deliberately persistent (see the note in _run). Nothing invalidates it, so a
# rotated player leaves every resolve producing URLs googlevideo refuses.
# Purging is the standard recovery, but doing it on every 403 would throw the
# cache away during a burst and make things worse -- hence the interval.
_CACHE_PURGE_MIN_INTERVAL_SEC = int(os.environ.get("CACHE_PURGE_MIN_INTERVAL_SEC", "900"))
# A 403 that outlives both a re-resolve and a cache purge is usually a yt-dlp too
# old for YouTube's current player. Updating is rate-limited hard: it is a
# network fetch of a binary, and hammering it during an outage helps nobody.
_SELF_UPDATE_ON_403 = os.environ.get("SELF_UPDATE_ON_403", "1").lower() not in ("0", "false", "no")
_SELF_UPDATE_MIN_INTERVAL_SEC = int(os.environ.get("SELF_UPDATE_MIN_INTERVAL_SEC", "21600"))
_SELF_UPDATE_LOCK = threading.Lock()
# None means "never attempted". Not 0.0: time.monotonic() is time since boot on
# Linux, so on a host up for less than the interval, `now - 0.0` is inside the
# window and the very first self-update would be rate-limited away. That is
# precisely the reboot-then-outage case this exists for.
_last_self_update = None
_CACHE_PURGE_LOCK = threading.Lock()
_last_cache_purge = 0.0

# In-memory LRU cache of search-query -> json result. Cuts repeat searches
# from a 3-8s yt-dlp invocation to a dict lookup. Bounded so we never grow
# without limit. The cache is best-effort; restarts wipe it.
from collections import Counter, OrderedDict
_SEARCH_CACHE_LOCK = threading.Lock()
_SEARCH_CACHE: "OrderedDict[str, dict]" = OrderedDict()
_SEARCH_CACHE_MAX = int(os.environ.get("SEARCH_CACHE_MAX", "1024"))

# Per-video stream URL cache. yt-dlp -g returns a signed YouTube CDN URL good
# for several hours; we cache it so /stream calls don't re-invoke yt-dlp for
# tracks the user just searched.
_URL_CACHE_LOCK = threading.Lock()
_URL_CACHE: "OrderedDict[str, tuple[float, str]]" = OrderedDict()
_URL_CACHE_MAX = int(os.environ.get("URL_CACHE_MAX", "512"))
_URL_CACHE_TTL = int(os.environ.get("URL_CACHE_TTL", "3600"))  # 1 hour, well under signed-URL lifetime

# Single-flight: collapse concurrent resolves of the same video id onto one
# yt-dlp -g. Second callers wait on the per-id lock and reuse the cached URL.
_INFLIGHT_LOCK = threading.Lock()
_INFLIGHT: "dict[str, threading.Lock]" = {}

# What /health reports: /stream bodies being sent now, and yt-dlp processes running now.
_COUNTS_LOCK = threading.Lock()
_COUNTS = {"active_streams": 0, "ytdlp_running": 0}


def _count(name: str, change: int) -> None:
    with _COUNTS_LOCK:
        _COUNTS[name] += change

# One pooled HTTPS session for all upstream googlevideo byte-proxying. Reuses
# the TCP+TLS connection across an iOS client's `Range: bytes=0-1` probe and
# the real range GET that follows, instead of a fresh handshake per request.
_SESSION = requests.Session()
_SESSION.mount("https://", HTTPAdapter(pool_connections=32, pool_maxsize=64))


def _cache_get(key: str):
    with _SEARCH_CACHE_LOCK:
        v = _SEARCH_CACHE.get(key)
        if v is not None:
            _SEARCH_CACHE.move_to_end(key)
        return v

def _cache_put(key: str, value: dict):
    with _SEARCH_CACHE_LOCK:
        _SEARCH_CACHE[key] = value
        _SEARCH_CACHE.move_to_end(key)
        while len(_SEARCH_CACHE) > _SEARCH_CACHE_MAX:
            _SEARCH_CACHE.popitem(last=False)

def _cache_evict(key: str) -> None:
    with _SEARCH_CACHE_LOCK:
        _SEARCH_CACHE.pop(key, None)

def _url_cache_get(video_id: str):
    with _URL_CACHE_LOCK:
        entry = _URL_CACHE.get(video_id)
        if not entry:
            return None
        ts, url = entry
        if time.time() - ts > _URL_CACHE_TTL:
            del _URL_CACHE[video_id]
            return None
        _URL_CACHE.move_to_end(video_id)
        return url

def _url_cache_put(video_id: str, url: str):
    with _URL_CACHE_LOCK:
        _URL_CACHE[video_id] = (time.time(), url)
        _URL_CACHE.move_to_end(video_id)
        while len(_URL_CACHE) > _URL_CACHE_MAX:
            _URL_CACHE.popitem(last=False)

# When each resolved URL may first be fetched, from the run that printed it.
_URL_READY_LOCK = threading.Lock()
_URL_READY: "OrderedDict[str, float]" = OrderedDict()


def _url_ready_put(url: str, at: Optional[float]):
    if not url or at is None:
        return
    with _URL_READY_LOCK:
        _URL_READY[url] = at
        _URL_READY.move_to_end(url)
        while len(_URL_READY) > _URL_CACHE_MAX:
            _URL_READY.popitem(last=False)


def _wait_until_ready(url: str, video_id: str):
    """Sleep until the URL's `available_at`, at most _URL_READY_WAIT_MAX_SEC."""
    with _URL_READY_LOCK:
        at = _URL_READY.get(url)
    if at is None:
        return
    wait = min(at - time.time(), _URL_READY_WAIT_MAX_SEC)
    if wait > 0:
        log.info("stream %s: waiting %.1fs for the URL to be ready", video_id, wait)
        time.sleep(wait)


def _keep_url(video_id: str, format_line: Optional[str], url: str):
    """Cache a resolved URL with its format's facts, its length and the time it may first be fetched."""
    _url_cache_put(video_id, url)
    _url_ready_put(url, stream_info.available_at(format_line))
    _facts_put(video_id, {**stream_info.stream_facts(format_line, url),
                          **stream_info.stream_length(format_line, url)})


# Negative cache for videos YouTube confirmed are permanently gone (removed, private,
# terminated). Avoids re-running yt-dlp across retries and background warm passes.
_UNAVAILABLE_LOCK = threading.Lock()
_UNAVAILABLE: "OrderedDict[str, float]" = OrderedDict()
_UNAVAILABLE_MAX = int(os.environ.get("UNAVAILABLE_CACHE_MAX", "512"))
_UNAVAILABLE_TTL = int(os.environ.get("UNAVAILABLE_CACHE_TTL", "600"))

_PERMANENTLY_REMOVED_SIGNS = (
    "this video has been removed",
    "this video is no longer available",
    "private video",
    "this video is private",
    "account associated with this video has been terminated",
)
# Matches bare "This video is not available" at end-of-line without matching qualified client/geo
# messages like "This video is not available on this app" or "... in your country".
_BARE_UNAVAILABLE_RE = re.compile(r"this video is not available\.?(?:\s*$|\s*\n)")


def _unavailable_get(video_id: str) -> bool:
    if not video_id:
        return False
    with _UNAVAILABLE_LOCK:
        ts = _UNAVAILABLE.get(video_id)
        if ts is None:
            return False
        if time.time() - ts > _UNAVAILABLE_TTL:
            del _UNAVAILABLE[video_id]
            return False
        _UNAVAILABLE.move_to_end(video_id)
        return True


def _unavailable_put(video_id: str) -> None:
    if not video_id:
        return
    with _UNAVAILABLE_LOCK:
        _UNAVAILABLE[video_id] = time.time()
        _UNAVAILABLE.move_to_end(video_id)
        while len(_UNAVAILABLE) > _UNAVAILABLE_MAX:
            _UNAVAILABLE.popitem(last=False)


def _permanently_removed_in(stderr: Optional[str]) -> bool:
    if _rate_limit_in(stderr):
        return False
    text = (stderr or "").replace("’", "'").lower()
    return any(sign in text for sign in _PERMANENTLY_REMOVED_SIGNS) or bool(
        _BARE_UNAVAILABLE_RE.search(text)
    )


# Until when the player client is left out after it gave no URL where yt-dlp's own client did.
_PLAYER_CLIENT_RESTING_UNTIL = 0.0


def _rest_player_client(reason: str) -> None:
    global _PLAYER_CLIENT_RESTING_UNTIL
    log.warning("%s; leaving player client %s out for %ds",
                reason, _PLAYER_CLIENT, _PLAYER_CLIENT_REST_SEC)
    _PLAYER_CLIENT_RESTING_UNTIL = time.time() + _PLAYER_CLIENT_REST_SEC


def _client_args() -> list[str]:
    """The --extractor-args that pick the player client, or none while it rests."""
    if not _PLAYER_CLIENT or time.time() < _PLAYER_CLIENT_RESTING_UNTIL:
        return []
    return ["--extractor-args", f"youtube:player_client={_PLAYER_CLIENT}"]


def _unpack_run(res) -> tuple[Optional[str], str, int]:
    """Normalize _run(..., capture=True) results and legacy str|None monkeypatches."""
    if res is None:
        return None, "", -1
    if isinstance(res, str):
        return res, "", 0
    out = res.stdout if res.returncode == 0 else None
    return out, res.stderr or "", res.returncode


def _run_with_client(args: list[str], label: str, bg: bool, timeout: int = 15,
                     video_id: Optional[str] = None) -> Optional[str]:
    """A format-selecting run with the player client, then with yt-dlp's own client when that
    gives no URL. Permanently-dead videos short-circuit before the fallback run and populate the
    negative cache when `video_id` is given. A video both clients fail on leaves the client in
    use."""
    client = _client_args()
    capture = bool(video_id) or bool(client)
    run_key = video_id or getattr(_RUN_OPTS, "video_key", None)
    with _run_options(poison_interactive=True, video_key=run_key):
        primary_res = _run([*client, *args], timeout=timeout, label=label, bg=bg, capture=capture)
    out, primary_err, _ = _unpack_run(primary_res)
    if out and stream_info.split_run(out)[2]:
        return out
    if video_id and _permanently_removed_in(primary_err):
        _unavailable_put(video_id)
        if has_request_context():
            raise VideoUnavailable(video_id)
        return None
    if not client:
        if video_id and _fresh_trouble(primary_err, False) == "removed":
            _unavailable_put(video_id)
            if has_request_context():
                raise VideoUnavailable(video_id)
            return None
        return out
    with _run_options(poison_interactive=False, video_key=run_key):
        fallback_res = _run(args, timeout=timeout, label=f"{label}-default", bg=bg, capture=capture)
    fallback, fallback_err, _ = _unpack_run(fallback_res)
    if fallback and stream_info.split_run(fallback)[2]:
        if not _rate_limit_in(primary_err):
            _rest_player_client(f"player client {_PLAYER_CLIENT} gave no URL where yt-dlp's own did")
        return fallback
    if video_id and (
        _permanently_removed_in(fallback_err)
        or (
            _fresh_trouble(primary_err, False) == "removed"
            and _fresh_trouble(fallback_err, False) == "removed"
        )
    ):
        _unavailable_put(video_id)
        if has_request_context():
            raise VideoUnavailable(video_id)
        return None
    return fallback or out

# What each video's stream is (itag, size, container, bit rate), learned in the same run that
# picked its URL. A video's format and size do not change, so these outlive the URL itself.
_FACTS_LOCK = threading.Lock()
_FACTS: "OrderedDict[str, dict]" = OrderedDict()
_FACTS_MAX = int(os.environ.get("FACTS_CACHE_MAX", "4096"))


def _facts_get(video_id: str) -> dict:
    with _FACTS_LOCK:
        known = _FACTS.get(video_id)
        if known is None:
            return {}
        _FACTS.move_to_end(video_id)
        return dict(known)


_LENGTH_KEYS = ("seconds", "seconds_from", "seconds_itag")


def _facts_put(video_id: str, learned: dict):
    """Keep what is known; a later answer fills gaps and a measured size replaces a printed one.
    A listed length never replaces a stream's own."""
    if _in_fresh_request():
        # A fresh stream can be another format than the plays get: what it learns is not theirs.
        return
    if not video_id:
        return
    with _FACTS_LOCK:
        known = dict(_FACTS.get(video_id) or {})
        keep_length = learned.get("seconds_from") == "listed" and known.get("seconds_from") == "stream"
        for key, value in learned.items():
            if keep_length and key in _LENGTH_KEYS:
                continue
            if value is not None:
                known[key] = value
        _FACTS[video_id] = known
        _FACTS.move_to_end(video_id)
        while len(_FACTS) > _FACTS_MAX:
            _FACTS.popitem(last=False)


def _with_facts(payload: dict) -> dict:
    """A /search payload with its video's stream facts, when the run that found it had them."""
    known = _facts_get(payload.get("video_id") or "")
    for key in ("size", "itag", "ext", "abr"):
        if known.get(key) is not None:
            payload[key] = known[key]
    payload.update(_length_fields(known))
    return payload


def _length_fields(known: dict) -> dict:
    """{seconds, seconds_from, seconds_itag} of known facts, all None when the length is not known."""
    if known.get("seconds") is None:
        return {"seconds": None, "seconds_from": None, "seconds_itag": None}
    return {key: known.get(key) for key in _LENGTH_KEYS}


def _loudness_fields(video_id: str) -> dict:
    """{loudness} as it stands for a video, with {track_gain, track_peak} once it is known."""
    state = _LOUDNESS.state(video_id) if video_id else "none"
    fields = {"loudness": state}
    if state == "known":
        fields.update(_LOUDNESS.known(video_id) or {})
    return fields


def _answer_payload(payload: dict) -> dict:
    """A /search payload as answered now: its length filled once a later run learned it, and its
    loudness as it stands, which a cached payload would otherwise hold from when it was made."""
    answer = dict(payload)
    video_id = answer.get("video_id") or ""
    if answer.get("seconds") is None:
        answer.update(_length_fields(_facts_get(video_id)))
    answer.update(_loudness_fields(video_id))
    return answer


def _length_headers(video_id: str, url: Optional[str]) -> dict:
    """X-Octo-Seconds, X-Octo-Seconds-From and X-Octo-Itag of the URL a /stream answer serves:
    its own `dur` and itag, else (for the plays' URL, never a fresh one) the video's known facts.
    A header whose value is not known is left out."""
    length = stream_info.stream_length(None, url)
    itag = stream_info.facts_from_url(url)["itag"]
    if not _in_fresh_request():
        known = _facts_get(video_id)
        if length["seconds"] is None:
            length = _length_fields(known)
        itag = itag or known.get("itag")
    headers = {}
    if length["seconds"] is not None:
        headers["X-Octo-Seconds"] = str(length["seconds"])
        headers["X-Octo-Seconds-From"] = length["seconds_from"]
    if itag:
        headers["X-Octo-Itag"] = str(itag)
    return headers


def _url_cache_evict(video_id: str):
    with _URL_CACHE_LOCK:
        _URL_CACHE.pop(video_id, None)

def _url_cache_evict_if(video_id: str, expected_url: str):
    """Evict only if the cache still holds the URL that just failed.

    Two threads can 403 on the same stale URL (an iOS client sends a
    `Range: bytes=0-1` probe and then the real GET). An unconditional evict lets
    the second thread discard the good URL the first one just resolved, and fork
    another yt-dlp to rediscover it.
    """
    with _URL_CACHE_LOCK:
        entry = _URL_CACHE.get(video_id)
        if entry and entry[1] == expected_url:
            _URL_CACHE.pop(video_id, None)

# Cap concurrent yt-dlp processes globally. Each one is fork+exec heavy;
# letting them stack starves a small container. GATE_RESERVE_INTERACTIVE of the
# slots are unreachable by background work (prewarm, /download), so a user
# pressing play never queues behind a prewarm burst.
_MAX_CONCURRENT = int(os.environ.get("MAX_CONCURRENT_YTDLP", "5"))
_RESERVE_INTERACTIVE = int(os.environ.get("GATE_RESERVE_INTERACTIVE", "2"))
_GATE = TieredGate(_MAX_CONCURRENT, _RESERVE_INTERACTIVE)
# Max time a queued request will wait for a free slot. Long enough that a
# burst of 10 parallel radio-resolution searches all eventually succeed
# rather than dropping requests on the floor.
_GATE_WAIT_SEC = int(os.environ.get("GATE_WAIT_SEC", "45"))
# Background waits far less than that: it is fire-and-forget, it is already
# stale by the time a 45s queue clears, and a parked thread is one of a finite
# gunicorn pool. Shedding it early is better than holding a thread for nothing.
_BG_GATE_WAIT_SEC = int(os.environ.get("BG_GATE_WAIT_SEC", "10"))
# How long an interactive resolve coalesces behind an in-flight one before
# giving up and resolving in parallel. See _resolve_url.
_INFLIGHT_WAIT_SEC = float(os.environ.get("INFLIGHT_WAIT_SEC", "0.25"))

logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(message)s")
log = logging.getLogger("ytdlp-shim")

app = Flask(__name__)

log.info(
    "gate: total=%d reserve=%d bg_capacity=%d",
    _GATE.total, _GATE.reserve, _GATE.total - _GATE.reserve,
)


class GateFull(Exception):
    """The yt-dlp gate dropped a request: no slot came free in time."""


@app.errorhandler(GateFull)
def _gate_full(_error):
    body = {"error": "busy"}
    if _in_fresh_request():
        body["fresh"] = True
    return jsonify(body), 503


class VideoUnavailable(Exception):
    """YouTube confirmed the video is permanently unavailable."""


@app.errorhandler(VideoUnavailable)
def _video_unavailable(_error):
    return jsonify(error="video_unavailable"), 410


_RATE_LIMIT_FIRST_SEC = int(os.environ.get("RATE_LIMIT_FIRST_SEC", "60"))
_RATE_LIMIT_LONGEST_SEC = int(os.environ.get("RATE_LIMIT_LONGEST_SEC", "900"))
_COOLDOWN = Cooldown(_RATE_LIMIT_FIRST_SEC, _RATE_LIMIT_LONGEST_SEC)
_BG_RATE_LIMIT_FIRST_SEC = int(os.environ.get("BG_RATE_LIMIT_FIRST_SEC", str(_RATE_LIMIT_FIRST_SEC)))
_BG_RATE_LIMIT_LONGEST_SEC = int(os.environ.get("BG_RATE_LIMIT_LONGEST_SEC", str(_RATE_LIMIT_LONGEST_SEC)))
_BG_COOLDOWN = Cooldown(_BG_RATE_LIMIT_FIRST_SEC, _BG_RATE_LIMIT_LONGEST_SEC)
_HARD_RATE_LIMIT_SIGNS = (
    "try again later",
    "rate-limit",
    "rate limit",
    "captcha",
    "http error 429",
)
_SOFT_BOT_SIGNS = (
    "sign in to confirm you're not a bot",
)
_RATE_LIMIT_SIGNS = _HARD_RATE_LIMIT_SIGNS + _SOFT_BOT_SIGNS
_SOFT_BOT_WINDOW_SEC = float(os.environ.get("SOFT_BOT_WINDOW_SEC", "120"))
_SOFT_BOT_LOCK = threading.Lock()
_SOFT_BOT_HITS: "dict[str, float]" = {}


class RateLimited(GateFull):
    """YouTube rate-limits this address: no yt-dlp starts for `retry_after` seconds. A GateFull, so
    every caller that sheds a full gate sheds this too. `blocked` when the rate limits went on
    through two whole longest cooldowns with no run succeeding (Cooldown.blocked). `scope` is
    "background" when only the background cooldown holds this run."""

    def __init__(self, retry_after: int, blocked: bool = False, scope: str = "interactive"):
        super().__init__(f"rate limited for {retry_after}s")
        self.retry_after = retry_after
        self.blocked = blocked
        self.scope = scope


@app.errorhandler(RateLimited)
def _rate_limited(limited):
    body = {"error": "rate_limited", "retry_after": limited.retry_after}
    headers = {"Retry-After": str(limited.retry_after)}
    if limited.scope == "background":
        headers["X-Octo-Rate-Limit-Scope"] = "background"
    if limited.blocked:
        body["blocked"] = True
        headers["X-Octo-Blocked"] = "1"
    if _in_fresh_request():
        body["fresh"] = True
    return jsonify(body), 503, headers


def _hard_rate_limit_in(stderr: Optional[str]) -> bool:
    text = (stderr or "").replace("’", "'").lower()
    return any(sign in text for sign in _HARD_RATE_LIMIT_SIGNS)


def _soft_bot_in(stderr: Optional[str]) -> bool:
    text = (stderr or "").replace("’", "'").lower()
    return any(sign in text for sign in _SOFT_BOT_SIGNS)


def _rate_limit_in(stderr: Optional[str]) -> bool:
    """Whether a run's output says YouTube rate-limits this address, read in lower case with
    YouTube's curly apostrophe as a plain one."""
    text = (stderr or "").replace("’", "'").lower()
    return any(sign in text for sign in _RATE_LIMIT_SIGNS)


# Set on a thread outside any request (the loudness worker) that wants a full gate raised as
# GateFull, as a request gets it, instead of answered None like a run that failed.
_RAISE_BUSY = threading.local()
# Per-call options for _run (kept thread-local so _run's signature stays stable for callers and tests).
_RUN_OPTS = threading.local()


@contextmanager
def _run_options(poison_interactive: bool = True, video_key: Optional[str] = None):
    prev_poison = getattr(_RUN_OPTS, "poison_interactive", True)
    prev_key = getattr(_RUN_OPTS, "video_key", None)
    _RUN_OPTS.poison_interactive = poison_interactive
    _RUN_OPTS.video_key = video_key
    try:
        yield
    finally:
        _RUN_OPTS.poison_interactive = prev_poison
        _RUN_OPTS.video_key = prev_key


def _raises_busy() -> bool:
    """Whether a full gate or the cooldown raises here (GateFull, RateLimited) instead of answering
    None: inside a request, or on a thread that set _RAISE_BUSY.on."""
    return has_request_context() or getattr(_RAISE_BUSY, "on", False)


def _held_by_cooldown(args: list[str], starting: bool = False, bg: bool = False) -> bool:
    """Whether a cooldown holds this run back. Interactive cooldown holds everything; background
    cooldown holds only background runs and tags RateLimited with scope="background"."""
    left = _COOLDOWN.admit() if starting else _COOLDOWN.remaining()
    if left:
        log.warning("yt-dlp held back %ds more while YouTube rate-limits: %s", left, " ".join(args))
        if _raises_busy():
            raise RateLimited(left, _COOLDOWN.blocked(), scope="interactive")
        return True
    if bg:
        bg_left = _BG_COOLDOWN.admit() if starting else _BG_COOLDOWN.remaining()
        if bg_left:
            log.warning("background yt-dlp held back %ds more while background cools: %s",
                        bg_left, " ".join(args))
            if _raises_busy():
                raise RateLimited(bg_left, False, scope="background")
            return True
    return False


def _record_soft_bot_hit(key: str) -> int:
    """Record a soft bot-check hit for `key` within the sliding window and return distinct hits."""
    now = _COOLDOWN._clock()
    cutoff = now - _SOFT_BOT_WINDOW_SEC
    with _SOFT_BOT_LOCK:
        stale = [k for k, ts in _SOFT_BOT_HITS.items() if ts < cutoff]
        for k in stale:
            del _SOFT_BOT_HITS[k]
        _SOFT_BOT_HITS[key] = now
        return len(_SOFT_BOT_HITS)


def _youtube_said(returncode: int, stderr: Optional[str], label: str,
                  bg: bool = False, poison_interactive: bool = True,
                  video_key: Optional[str] = None) -> tuple[int, str]:
    """Keeps what a finished run says of YouTube's rate limit. Background runs and non-poisoning
    fallback runs trip only _BG_COOLDOWN. An isolated interactive soft bot-check trips _BG_COOLDOWN
    only; a second distinct soft bot-check within the window or any hard interactive rate limit
    trips _COOLDOWN too. Returns (seconds_left, scope)."""
    if returncode != 0:
        hard = _hard_rate_limit_in(stderr)
        soft = (not hard) and _soft_bot_in(stderr)
        if hard or soft:
            bg_left = _BG_COOLDOWN.hit()
            if bg:
                log.warning("YouTube rate-limited background yt-dlp (%s): background paused for %ds",
                            label, bg_left)
                return bg_left, "background"
            if not poison_interactive:
                log.warning("YouTube rate-limited fallback yt-dlp (%s): background paused for %ds",
                            label, bg_left)
                return 0, "background"
            if hard:
                left = _COOLDOWN.hit()
                log.warning("YouTube rate-limited yt-dlp (%s): no yt-dlp starts for %ds", label, left)
                return left, "interactive"
            hits = _record_soft_bot_hit(video_key or label)
            if hits >= 2:
                left = _COOLDOWN.hit()
                log.warning("YouTube bot-checked %d distinct videos (%s): no yt-dlp starts for %ds",
                            hits, label, left)
                return left, "interactive"
            log.warning("YouTube soft bot-check on %s (%s): background paused for %ds, interactive kept open",
                        video_key or label, label, bg_left)
            return 0, "background"
    if returncode == 0:
        _BG_COOLDOWN.clear()
        if not bg:
            with _SOFT_BOT_LOCK:
                _SOFT_BOT_HITS.clear()
            _COOLDOWN.clear()
    return 0, "interactive"


# Set on the thread of a /download that wants yt-dlp's progress: _run then starts yt-dlp with
# Popen and calls `_PROGRESS_SINK.on(fraction)` for every progress line, as it is printed.
_PROGRESS_SINK = threading.local()
# How far each running /download has got (0 to 1, None before its first progress line), by the
# dest the caller named. GET /download/progress reads it.
_DOWNLOAD_PROGRESS: dict = {}
_DOWNLOAD_PROGRESS_LOCK = threading.Lock()

# yt-dlp starts as the zip at YTDLP. Once a background job has an unpacked copy of that zip ready,
# runs start the copy instead, which does not compile yt-dlp again at every start. The zip stays
# what is seeded, version-checked and updated (yt-dlp's own updater works only on the zip).
# _UNPACKED_FOLDER and _live_zip_hash are read and changed under _RUN_LOCK.
_RUN_LOCK = threading.Lock()
# The folder runs start from now, or None while the zip runs.
_UNPACKED_FOLDER: Optional[str] = None
# The hash of the zip's bytes now: read from the file at start, and set by every self-update that
# replaced the zip, before that update starts its own unpack job. A job switches to its folder only
# while the zip it unpacked still has this hash.
_live_zip_hash: Optional[str] = None
# Shared locks on the folders this process ran from, kept until it ends (see ytdlp_unpack).
_HELD_LOCKS: list = []
# The process that started the startup unpack job, so a second call in it does nothing.
_UNPACK_STARTED_PID = 0


def _exe(zip_only: bool = False) -> list[str]:
    """The command that starts yt-dlp: the unpacked copy when the shim switched to one and it is
    still there, else the zip. A folder that vanished is dropped, so this and every later run
    uses the zip."""
    global _UNPACKED_FOLDER
    with _RUN_LOCK:
        folder = _UNPACKED_FOLDER
        if zip_only or folder is None:
            return [YTDLP]
        if not os.path.isfile(os.path.join(folder, "__main__.py")):
            log.warning("unpacked yt-dlp %s is gone, running the zip", folder)
            _UNPACKED_FOLDER = None
            return [YTDLP]
        return ytdlp_unpack.command(folder)


def _run_mode() -> str:
    """How yt-dlp starts now: "unpacked" or "zip"."""
    return "unpacked" if _UNPACKED_FOLDER else "zip"


def _run_reporting(full: list[str], timeout: int, sink) -> "subprocess.CompletedProcess":
    """subprocess.run(full, capture_output=True, text=True, timeout=timeout), except every
    yt-dlp progress line (stdout or stderr) goes to sink(fraction) as it is printed and is left
    out of the captured output. Raises subprocess.TimeoutExpired as run does."""
    proc = subprocess.Popen(full, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    out: list = []
    err: list = []
    timed_out = threading.Event()

    def pump(stream, into):
        for line in stream:
            fraction = dlprogress.parse_progress_line(line)
            if fraction is None:
                into.append(line)
                continue
            try:
                sink(fraction)
            except Exception:
                log.exception("progress sink failed")

    def expire():
        if proc.poll() is None:
            timed_out.set()
            proc.kill()

    err_thread = threading.Thread(target=pump, args=(proc.stderr, err), daemon=True)
    err_thread.start()
    timer = threading.Timer(timeout, expire)
    timer.start()
    try:
        pump(proc.stdout, out)
        proc.wait()
    finally:
        timer.cancel()
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        err_thread.join(5)
    if timed_out.is_set():
        raise subprocess.TimeoutExpired(full, timeout)
    return subprocess.CompletedProcess(full, proc.returncode, "".join(out), "".join(err))


def _run(args: list[str], timeout: int = 20, label: str = "ytdlp",
         bg: bool = False, capture: bool = False, min_wait: float = 0.0,
         zip_only: bool = False, youtube: bool = True):
    """Run yt-dlp with a hard timeout. Returns stdout or None on any failure.

    With capture=True the CompletedProcess is returned instead, so a caller can
    read stderr and tell a 403 apart from an unavailable video. Still None when
    the run times out, since there is no process to report.

    A full gate is None too, except inside a request: there GateFull is raised, which the
    handler answers as 503 {"error":"busy"}, apart from the 502 of a failed run. A thread that
    set _RAISE_BUSY.on gets GateFull too. While YouTube's rate-limit cooldown runs no yt-dlp starts:
    the run is None, or RateLimited where a full gate raises GateFull; a failed run whose output
    shows the rate limit starts the cooldown and is answered the same way. A `zip_only` run never
    reaches YouTube, so the cooldown neither holds nor hears it. `min_wait` makes the wait for a
    slot at least that many
    seconds, whatever the lane's own wait is set to. `zip_only` starts the zip even when an
    unpacked copy is running: the update and the version reads need the zip, which is what
    updates.

    Logs gate-wait and wall time so a real box can show whether interactive
    resolves are queuing behind background prewarm (grep `gate_wait_ms`), and
    `bg` so the two can actually be told apart in the log.
    """
    if youtube and not zip_only and _held_by_cooldown(args, bg=bg):
        return None
    t_acquire = time.monotonic()
    wait = max(min_wait, _BG_GATE_WAIT_SEC if bg else _GATE_WAIT_SEC)
    if not _GATE.acquire(bg, wait):
        log.warning("yt-dlp gate full after %ds (bg=%d), dropping: %s",
                    wait, int(bg), " ".join(args))
        if _raises_busy():
            raise GateFull()
        return None
    gate_ms = (time.monotonic() - t_acquire) * 1000.0
    try:
        if youtube and not zip_only and _held_by_cooldown(args, starting=True, bg=bg):
            return None
        # NOTE: --no-cache-dir intentionally removed. The cache stores the
        # player base.js + solved nsig signatures; disabling it forced a
        # re-download and re-solve on every fork. A persistent cache volume is
        # mounted in compose.
        exe = _exe(zip_only)
        full = [*exe, "--no-warnings", "--no-playlist", *args]
        t_run = time.monotonic()
        try:
            _count("ytdlp_running", 1)
            try:
                sink = getattr(_PROGRESS_SINK, "on", None) if capture else None
                if sink is None:
                    cp = subprocess.run(
                        full,
                        capture_output=True,
                        text=True,
                        timeout=timeout,
                        check=False,
                    )
                else:
                    cp = _run_reporting(full, timeout, sink)
            finally:
                _count("ytdlp_running", -1)
        except subprocess.TimeoutExpired:
            log.warning("yt-dlp timed out (%s, gate_wait_ms=%.0f): %s", label, gate_ms, " ".join(args))
            return None
        except OSError as e:
            # Binary missing or not executable. Every caller already handles
            # None, so degrade to "this run failed" rather than letting an
            # exception escape: raised from the startup version probe it would
            # abort module import and take the whole shim down, turning a bad
            # YTDLP_PATH into total loss of playback instead of one log line.
            log.warning("yt-dlp could not be executed as %s (%s): %s", " ".join(exe), label, e)
            return None
        wall_ms = (time.monotonic() - t_run) * 1000.0
        log.info("ytdlp label=%s bg=%d gate_wait_ms=%.0f wall_ms=%.0f rc=%d",
                 label, int(bg), gate_ms, wall_ms, cp.returncode)
        poison_interactive = getattr(_RUN_OPTS, "poison_interactive", True)
        video_key = getattr(_RUN_OPTS, "video_key", None)
        limited, scope = (
            (0, "interactive")
            if zip_only or not youtube
            else _youtube_said(
                cp.returncode, cp.stderr, label,
                bg=bg, poison_interactive=poison_interactive, video_key=video_key,
            )
        )
        if cp.returncode != 0:
            log.warning("yt-dlp exit %d (%s): %s", cp.returncode, label, cp.stderr.strip()[:300])
            if limited and _raises_busy():
                blocked = _COOLDOWN.blocked() if scope == "interactive" else False
                raise RateLimited(limited, blocked, scope=scope)
            return cp if capture else None
        return cp if capture else cp.stdout
    finally:
        _GATE.release(bg)


# What this shim answers that an older one does not, named on every answer so Octo knows what it
# may ask: lengths on facts and streams, the loudness queue, the urgent background tier, and the
# uploading channel's id and handle URL on fresh facts.
_FEATURES = ("seconds", "loudness", "urgent", "channels")
# The version of the shim's answers, raised whenever an answer gains or changes a field.
_SHIM_VERSION = "3"
# Tells one run of the shim from the next: the loudness queue and its completions live this long.
_BOOT = uuid.uuid4().hex[:12]
# The yt-dlp version running now, read at start and after every self-update.
_YTDLP_VERSION = ""


def _features_header() -> str:
    return (f"features={','.join(_FEATURES)}; shim={_SHIM_VERSION}; "
            f"ytdlp={_YTDLP_VERSION or 'unknown'}; run={_run_mode()}; boot={_BOOT}")


@app.after_request
def _mark_features(response):
    """Every answer names the shim's features, versions and boot id, errors included, so Octo
    sees a shim that was updated or restarted on the next answer of any kind."""
    response.headers["X-Octo-Shim-Features"] = _features_header()
    return response


@app.get("/health")
def health():
    """Up, plus how busy: /stream bodies being sent now, yt-dlp processes running now, and how
    many yt-dlp may run at once. Octo's family load view reads these. Also what this shim
    answers: its features, versions, whether yt-dlp runs unpacked or as the zip, and boot id."""
    with _COUNTS_LOCK:
        active, running = _COUNTS["active_streams"], _COUNTS["ytdlp_running"]
    return jsonify(
        ok=True,
        active_streams=active,
        ytdlp_running=running,
        ytdlp_limit=_GATE.total,
        features=list(_FEATURES),
        shim_version=_SHIM_VERSION,
        ytdlp_version=_YTDLP_VERSION or "unknown",
        run=_run_mode(),
        boot=_BOOT,
    )


def _is_bg():
    """True for fire-and-forget prewarm (bg=1), which yields gate slots to real plays; URGENT for
    bg=1&urgent=1, background work a person waits on, queued in the gate ahead of other
    background work but under the same background limit, and background everywhere else; False
    otherwise. A shim without the urgent tier reads bg=1&urgent=1 as plain background.

    Absence means interactive, so a caller that forgets the flag fails safe:
    slower background, never a deprioritized play. NEVER fold this into a cache
    key -- the result is identical either way, and keying on it would halve the
    hit rate for no benefit.
    """
    if request.args.get("bg") != "1":
        return False
    return URGENT if request.args.get("urgent") == "1" else True


# The version of the ranking, sent with every ranked answer so Octo knows which picks to look at again.
_RANK = 3


@app.get("/search")
def search():
    q = request.args.get("q", "").strip()
    if not q:
        abort(400, "missing q")

    hint_str = request.args.get("duration", "").strip()
    duration_hint = int(hint_str) if hint_str.isdigit() else None
    bg = _is_bg()
    skip = tuple(s for s in request.args.get("skip", "").split(",") if s)

    resolve = request.args.get("resolve") != "0"
    # Rank-only background work neither reads nor fills the caches.
    uncached = bg and not resolve

    cache_key = f"{q.lower()}|{duration_hint or ''}|{','.join(sorted(skip))}"
    cached = None if uncached else _cache_get(cache_key)
    if cached is not None:
        if _unavailable_get(cached.get("video_id") or ""):
            _cache_evict(cache_key)
        else:
            return jsonify(**_answer_payload(cached))

    if duration_hint is not None or skip or not resolve:
        payload = _search_with_hint(q, duration_hint, bg, skip, resolve=resolve)
    else:
        payload = _search_single(q, bg)
    if payload is None:
        return jsonify(error="search_failed"), 502
    if not payload.get("video_id"):
        return jsonify(error="no_hit"), 404

    payload = {**payload, "rank": _RANK}
    if not uncached:
        _cache_put(cache_key, payload)
    return jsonify(**_answer_payload(payload))


def _payload_from(data: dict) -> dict:
    return {
        "video_id": data.get("id"),
        "title": data.get("title"),
        "duration": data.get("duration"),
        "channel": data.get("channel"),
    }


def _search_single(q: str, bg: bool = False) -> Optional[dict]:
    """No duration hint: fast path. One extraction yields metadata AND the
    stream URL, which we warm into the URL cache so /stream is a cache hit."""
    with _run_options(video_key=f"search:{q.lower()}"):
        out = _run_with_client(
            [
                f"ytsearch1:{q}",
                "-f", _AUDIO_FORMAT,
                "--ignore-no-formats-error",
                "--print", "%(.{id,title,duration,channel})j",
                "--print", stream_info.FORMAT_PRINT,
                "--print", "%(urls)s",
            ],
            label="search+resolve",
            bg=bg,
        )
    if out is None:
        return None
    lines, format_line, stream_url = stream_info.split_run(out)
    if not lines:
        return {}
    try:
        data = json.loads(lines[0])
    except json.JSONDecodeError as e:
        log.warning("search: bad json from yt-dlp: %s", e)
        return None
    # YouTube's first hit is kept only when it names the song and is no other take; otherwise the
    # five are ranked.
    core, extra = _query_words(q)
    if _rank_key(data, core, extra, _takes(q), None)[:3] != (0, 0, 0):
        return _search_with_hint(q, None, bg)
    payload = _payload_from(data)
    if not stream_url and _unavailable_get(payload.get("video_id") or ""):
        return _search_with_hint(q, None, bg)
    if payload.get("video_id") and stream_url:
        # Warm the URL cache from the SAME extraction. This used to be a second
        # `yt-dlp -g` on a detached daemon thread; folding it in removes an
        # entire yt-dlp invocation per track and makes the warm /stream path a
        # deterministic cache hit instead of a gate-race.
        _keep_url(payload["video_id"], format_line, stream_url)
    return _with_facts(payload)


# Words that make a video another take of a song than the plain studio one.
_TAKE = re.compile(
    r"\b(live|unplugged|in concert|concert|bootleg|remix(?:ed)?|rmx|sped[\s-]*up|speed[\s-]*up|slowed|"
    r"nightcore|daycore|reverb|8d|karaoke|instrumental|cover|acapella|a cappella|acoustic|demo|mashup|"
    r"bass boosted|lo[\s-]?fi|\d+\s*hours?)\b",
    re.IGNORECASE,
)
# Spellings of one take word that count as the same word.
_TAKE_SPELLINGS = {"remixed": "remix", "rmx": "remix", "speedup": "spedup", "acappella": "acapella",
                   "inconcert": "concert"}
# A bracketed clause: "(feat. Drake)", "[Official Video]", "(Radio Edit)".
_BRACKETED = re.compile(r"[(\[][^)\]]*[)\]]")
# Words a video's title may leave out without being another song.
_FILLER = {"feat", "ft", "featuring", "with", "x", "and", "the", "a", "an", "of", "vs",
           "official", "video", "audio", "lyrics", "lyric", "music", "topic", "prod"}


_SCRIPT_FOLD = {"HIRAGANA", "KATAKANA", "BOPOMOFO", "CJK", "IDEOGRAPHIC", "KATAKANA-HIRAGANA"}


def _script_of(ch: str) -> Optional[str]:
    """The script one letter is written in, or None for a letter that joins any script."""
    if not ch.isalpha():
        return None
    first = unicodedata.name(ch, "").split(" ", 1)[0]
    if not first or first == "MODIFIER":
        return None
    return "HAN" if first in _SCRIPT_FOLD else first


def _scripts(text: str) -> set:
    """The scripts a text's letters are written in, with Japanese kana and Chinese characters
    counted as one."""
    return {s for s in map(_script_of, text) if s}


def _words(text: str) -> set:
    """The words of a title or a query, in lower case, accents and punctuation gone. A run of
    letters changing script splits into one word per script."""
    plain = unicodedata.normalize("NFKD", text or "")
    plain = "".join(c for c in plain if not unicodedata.combining(c))
    found = set()
    for run in re.findall(r"\w+", plain.casefold()):
        start, current = 0, None
        for i, ch in enumerate(run):
            s = _script_of(ch)
            if s is None:
                continue
            if current is not None and s != current:
                found.add(run[start:i])
                start = i
            current = s
        found.add(run[start:])
    return found


def _takes(text: str) -> Counter:
    """The other-take words a title or a query carries, each spelling counted as one word."""
    found = Counter()
    for match in _TAKE.finditer(text or ""):
        word = re.sub(r"[\s-]+", "", match.group(1).casefold())
        if word.endswith(("hour", "hours")):
            word = "hours"
        found[_TAKE_SPELLINGS.get(word, word)] += 1
    return found


def _query_words(q: str) -> tuple:
    """The query's core words (bracketed clauses and any " - " tail taken off) and its extra
    words (the rest), filler left out of both."""
    core_text = re.split(r"\s+-\s+", _BRACKETED.sub(" ", q), maxsplit=1)[0]
    core = _words(core_text) - _FILLER
    return core, _words(q) - _FILLER - core


def _rank_by_length(candidates: list, q: str, duration_hint: Optional[int]) -> list:
    """Ranks search candidates for the query, best first: the video whose title and channel name
    the query's core words (artist and title), then the one that is no other take than the query
    asks for (live, remix, sped up, cover...), then the one naming its extra words (a featured
    artist, an edit), then the closest length.

    Take words are counted, so a title that holds one ("Live Forever") is not held against a
    video saying it once. A word no video has adds the same to every key, so a title in another
    script leaves the order to the rest. Without a length hint, ties keep YouTube's order.
    Candidates without a duration sort last.

    A query word in another script than the words the candidate's own title adds is not held
    against an upload whose channel names the song, so a native-script title on the artist's
    channel wins over a translated fan upload."""
    core, extra = _query_words(q)
    asked = _takes(q)
    return sorted(candidates, key=lambda r: _rank_key(r, core, extra, asked, duration_hint))


def _rank_key(r: dict, core: set, extra: set, asked: Counter, duration_hint: Optional[int]) -> tuple:
    """The sort key of one candidate: core words it does not name, other takes it holds, extra
    words it does not name, then its distance in length from the hint."""
    tw, cw = _words(r.get("title") or ""), _words(r.get("channel") or "")
    named = tw | cw
    loose = tw - core - extra - _FILLER
    foreign = set().union(*map(_scripts, loose)) if loose else set()
    vouched = bool(core & cw)  # the channel names the song: the artist's own or Topic upload

    def judged(w):
        s = _scripts(w)
        return not (vouched and s and (foreign - s))

    missing = sum(1 for w in core - named if judged(w))
    other = sum((_takes(r.get("title") or "") - asked).values())
    if not r.get("duration"):
        length = float("inf")
    elif duration_hint is None:
        length = 0
    else:
        length = abs(r["duration"] - duration_hint)
    return (missing, other, len(extra - named), length)


def _search_with_hint(q: str, duration_hint: Optional[int], bg: bool = False, skip: tuple = (),
                      resolve: bool = True) -> Optional[dict]:
    """Five flat candidates for the query, ranked by `_rank_by_length` (named words, other
    takes, then length), then the winner's URL resolved once unless `resolve` is false.
    Videos in `skip` are left out.

    Note this path costs TWO gated yt-dlp runs per track (search5 then resolve),
    where the no-hint path gets both from one extraction.
    """
    with _run_options(video_key=f"search:{q.lower()}"):
        out = _run(
            [
                f"ytsearch5:{q}",
                "--flat-playlist",
                "--print", "%(.{id,title,duration,channel})j",
            ],
            timeout=20,
            label="search5",
            bg=bg,
        )
    if out is None:
        return None
    candidates = []
    for ln in out.strip().split("\n"):
        ln = ln.strip()
        if not ln:
            continue
        try:
            candidates.append(json.loads(ln))
        except json.JSONDecodeError:
            pass
    candidates = [
        c for c in candidates
        if c.get("id") and c.get("id") not in skip and not _unavailable_get(c.get("id"))
    ]
    if not candidates:
        return {}
    # Ranked by the words they name, then other takes, then length; candidates without a duration
    # sort last so a hint never drags us onto an entry we can't length-match.
    candidates = _rank_by_length(candidates, q, duration_hint)
    if not resolve:
        return _with_facts(_payload_from(candidates[0]))
    for candidate in candidates[:3]:
        payload = _payload_from(candidate)
        # Warm the URL cache for the coming /stream (single-flight + cached). Advance only when
        # YouTube confirms a candidate is permanently unavailable (410); a full gate, rate limit,
        # or unresolved None stops immediately so soft bot-checks never cascade across videos.
        try:
            _resolve_url(payload["video_id"], bg)
            return _with_facts(payload)
        except VideoUnavailable:
            continue
        except GateFull:
            return _with_facts(payload)
    if len(candidates) > 3:
        return _with_facts(_payload_from(candidates[3]))
    return {}


@app.get("/candidates")
def candidates():
    """Up to `limit` flat candidates for the query, ranked by `_rank_by_length` (named words,
    other takes, then length), videos in `skip` left out, for a person choosing which video a
    song plays from. No stream URL is resolved. Answers are kept in the search cache; a miss or a
    failure is not."""
    q = request.args.get("q", "").strip()
    if not q:
        abort(400, "missing q")
    hint_str = request.args.get("duration", "").strip()
    duration_hint = int(hint_str) if hint_str.isdigit() else None
    skip = tuple(s for s in request.args.get("skip", "").split(",") if s)
    limit = _arg_int("limit", 10, 1, 20)

    cache_key = f"candidates|{q.lower()}|{duration_hint or ''}|{','.join(sorted(skip))}|{limit}"
    cached = _cache_get(cache_key)
    if cached is not None:
        return jsonify(**cached)

    # Enough rows that `limit` are left once the skipped ones are out.
    with _run_options(video_key=f"candidates:{q.lower()}"):
        out = _run(
            [
                f"ytsearch{min(limit + len(skip), 25)}:{q}",
                "--flat-playlist",
                "--print", "%(.{id,title,duration,channel})j",
            ],
            timeout=20,
            label="candidates",
            bg=_is_bg(),
        )
    if out is None:
        return jsonify(error="search_failed"), 502
    rows = []
    for ln in out.strip().split("\n"):
        ln = ln.strip()
        if not ln:
            continue
        try:
            rows.append(json.loads(ln))
        except json.JSONDecodeError:
            pass
    rows = [r for r in rows if r.get("id") and r.get("id") not in skip]
    if not rows:
        return jsonify(error="no_hit"), 404
    ranked = _rank_by_length(rows, q, duration_hint)[:limit]
    payload = {"candidates": [_payload_from(r) for r in ranked], "rank": _RANK}
    _cache_put(cache_key, payload)
    return jsonify(**payload)


_PLAYLIST_ID_RE = re.compile(r"^[A-Za-z0-9_][A-Za-z0-9_-]{1,127}$")
_VIDEO_ID_RE = re.compile(r"^[A-Za-z0-9_-]{11}$")
_UNAVAILABLE_TITLES = frozenset({"[deleted video]", "[private video]"})
_UNAVAILABLE_AVAILABILITY = frozenset({"private", "needs_auth", "unavailable"})
_PLAYLIST_DEFAULT_LIMIT = 10000
_PLAYLIST_MAX_LIMIT = 25000
_PLAYLIST_MAX_BYTES = 32 * 1024 * 1024
_PLAYLIST_SEM = threading.Semaphore(1)
_PLAYLIST_PRINT_SPEC = (
    "%(.{id,title,duration,channel,uploader,artist,artists,album,availability,"
    "playlist_title,playlist_uploader,playlist_channel,playlist_count})j"
)


def _as_str(val: object) -> str:
    return val.strip() if isinstance(val, str) else ""


def _is_radio_mix_playlist_id(pid: str) -> bool:
    upper = pid.upper()
    if upper.startswith(("RDCLAK5UY_", "RDTMAK5UY_")):
        return False
    if upper.startswith(("RDMM", "RDAMVM", "RDEM", "RDGMEM")):
        return True
    return upper.startswith("RD") and len(pid) == 13


def _playlist_timeout(limit: int) -> int:
    return max(90, min(180, 60 + limit // 100))


def _playlist_entry_artist(entry: dict) -> Optional[str]:
    artists = entry.get("artists")
    if isinstance(artists, list):
        names = [a.strip() for a in artists if isinstance(a, str) and a.strip()]
        if names:
            return ", ".join(names)
    artist = _as_str(entry.get("artist"))
    if artist:
        return artist
    return None


def _playlist_entry(entry: object) -> Optional[dict]:
    if not isinstance(entry, dict):
        return None
    video_id = _as_str(entry.get("id"))
    if not _VIDEO_ID_RE.match(video_id):
        return None
    title = _as_str(entry.get("title"))
    if not title or title.lower() in _UNAVAILABLE_TITLES:
        return None
    availability = _as_str(entry.get("availability")).lower()
    if availability in _UNAVAILABLE_AVAILABILITY:
        return None
    raw_duration = entry.get("duration")
    duration = None
    if (
        isinstance(raw_duration, (int, float))
        and not isinstance(raw_duration, bool)
        and math.isfinite(raw_duration)
        and raw_duration > 0
    ):
        duration = int(round(raw_duration))
    channel = _as_str(entry.get("channel")) or _as_str(entry.get("uploader")) or None
    album = _as_str(entry.get("album")) or None
    return {
        "video_id": video_id,
        "title": title,
        "artist": _playlist_entry_artist(entry),
        "channel": channel,
        "album": album,
        "duration": duration,
    }


def _playlist_error_kind(stderr: str) -> str:
    low = (stderr or "").replace("\u2019", "'").lower()
    for kind, signs in _FRESH_TROUBLES:
        if kind == "busy" and any(sign in low for sign in signs):
            return "busy"
    if any(tok in low for tok in ("private", "members-only", "members only", "unviewable", "login", "sign in")):
        return "private"
    if any(tok in low for tok in ("does not exist", "not found", "404", "no playlist", "unavailable")):
        return "not_found"
    return "playlist_failed"


def _kill_proc_tree(proc: subprocess.Popen) -> None:
    if proc.poll() is not None:
        return
    try:
        if os.name != "nt":
            os.killpg(proc.pid, signal.SIGKILL)
        else:
            proc.kill()
    except OSError:
        try:
            proc.kill()
        except OSError:
            pass


def _run_playlist_stream(
    args: list[str],
    timeout: int,
    bg: bool,
    max_lines: int = _PLAYLIST_MAX_LIMIT + 1,
    max_bytes: int = _PLAYLIST_MAX_BYTES,
    video_key: Optional[str] = None,
) -> tuple[list[str], str, int, bool, bool]:
    """Stream flat-playlist JSON lines under one overall deadline (gate wait + yt-dlp run),
    enforcing line and byte caps and preserving lines already read if a massive playlist hits
    the deadline or cap."""
    if _held_by_cooldown(args, bg=bg):
        return [], "", -1, False, False
    deadline = time.monotonic() + timeout
    wait = _BG_GATE_WAIT_SEC if bg else _GATE_WAIT_SEC
    if not _GATE.acquire(bg, wait):
        raise GateFull()
    try:
        if _held_by_cooldown(args, starting=True, bg=bg):
            return [], "", -1, False, False
        remaining = max(10.0, deadline - time.monotonic())
        exe = _exe(False)
        full = [*exe, "--no-warnings", "--yes-playlist", *args]
        lock = threading.Lock()
        lines: list[str] = []
        err_parts: list[str] = []
        timed_out = False
        truncated = False
        _count("ytdlp_running", 1)
        try:
            with subprocess.Popen(
                full,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                encoding="utf-8",
                errors="replace",
                start_new_session=(os.name != "nt"),
            ) as proc:
                def _pump_out():
                    nonlocal truncated
                    assert proc.stdout is not None
                    seen_bytes = 0
                    for line in proc.stdout:
                        line_bytes = len(line.encode("utf-8", errors="replace"))
                        with lock:
                            if len(lines) >= max_lines or seen_bytes + line_bytes > max_bytes:
                                truncated = True
                                break
                            lines.append(line)
                            seen_bytes += line_bytes
                    if truncated:
                        _kill_proc_tree(proc)

                def _pump_err():
                    assert proc.stderr is not None
                    for chunk in iter(lambda: proc.stderr.read(4096), ""):
                        with lock:
                            if len(err_parts) < 32:
                                err_parts.append(chunk)

                t_out = threading.Thread(target=_pump_out, daemon=True)
                t_err = threading.Thread(target=_pump_err, daemon=True)
                try:
                    t_out.start()
                    t_err.start()
                    try:
                        proc.wait(timeout=remaining)
                    except subprocess.TimeoutExpired:
                        timed_out = True
                finally:
                    _kill_proc_tree(proc)
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        pass
                    if t_out.is_alive():
                        t_out.join(timeout=2)
                    if t_err.is_alive():
                        t_err.join(timeout=2)
                rc = proc.returncode if proc.returncode is not None else -1
                with lock:
                    found, stderr = list(lines), "".join(err_parts)
                _youtube_said(rc, stderr, "playlist", bg=bg, video_key=video_key)
                return found, stderr, rc, timed_out, truncated
        except OSError as e:
            log.warning("yt-dlp could not be executed for playlist: %s", e)
            return [], str(e), -1, False, False
        finally:
            _count("ytdlp_running", -1)
    finally:
        _GATE.release(bg)


@app.get("/playlist")
def playlist():
    """Reads a public/unlisted YouTube or YouTube Music playlist as flat entries (video_id,
    title, artist/channel, duration) streamed line-by-line without resolving stream URLs."""
    pid = request.args.get("id", "").strip()
    if not pid or not _PLAYLIST_ID_RE.match(pid):
        return jsonify(error="invalid_playlist_id"), 400
    if _is_radio_mix_playlist_id(pid):
        return jsonify(error="radio_mix"), 400
    limit = _arg_int("limit", _PLAYLIST_DEFAULT_LIMIT, 1, _PLAYLIST_MAX_LIMIT)
    is_music = request.args.get("music") == "1"
    bg = _is_bg()
    host = "music.youtube.com" if is_music else "www.youtube.com"
    url = f"https://{host}/playlist?list={pid}"
    # Background refreshes never queue ahead of interactive adds; they yield and retry next pass.
    acquired = _PLAYLIST_SEM.acquire(blocking=False) if bg else _PLAYLIST_SEM.acquire(timeout=15.0)
    if not acquired:
        return jsonify(error="busy"), 503
    try:
        lines, stderr, rc, timed_out, truncated = _run_playlist_stream(
            [
                "--flat-playlist",
                "--skip-download",
                "--ignore-errors",
                "--playlist-end", str(limit + 1),
                "--print", _PLAYLIST_PRINT_SPEC,
                "--",
                url,
            ],
            timeout=_playlist_timeout(limit),
            bg=bg,
            max_lines=limit + 1,
            video_key=f"playlist:{pid}",
        )
    finally:
        _PLAYLIST_SEM.release()

    raw_rows = []
    for ln in lines:
        ln = ln.strip()
        if not ln:
            continue
        try:
            parsed = json.loads(ln)
            if isinstance(parsed, dict):
                raw_rows.append(parsed)
        except json.JSONDecodeError:
            pass

    if not raw_rows:
        if timed_out:
            return jsonify(error="timeout"), 504
        kind = _playlist_error_kind(stderr)
        if kind == "busy":
            left = _COOLDOWN.remaining()
            if left:
                raise RateLimited(left, _COOLDOWN.blocked())
            if bg:
                bg_left = _BG_COOLDOWN.remaining()
                if bg_left:
                    raise RateLimited(bg_left, False, scope="background")
            return jsonify(error="busy"), 503
        if kind in ("private", "not_found"):
            return jsonify(error=kind), 404
        if rc == 0:
            return jsonify(error="not_found"), 404
        return jsonify(error="playlist_failed"), 502

    has_more = len(raw_rows) > limit
    if has_more:
        raw_rows = raw_rows[:limit]

    entries = []
    skipped = 0
    title = None
    by = None
    playlist_count = None
    for item in raw_rows:
        if title is None:
            t = _as_str(item.get("playlist_title"))
            if t:
                title = t
        if by is None:
            b = _as_str(item.get("playlist_channel")) or _as_str(item.get("playlist_uploader"))
            if b:
                by = b
        raw_count = item.get("playlist_count")
        if playlist_count is None and isinstance(raw_count, int) and not isinstance(raw_count, bool):
            playlist_count = raw_count
        parsed_entry = _playlist_entry(item)
        if parsed_entry is None:
            skipped += 1
        else:
            entries.append(parsed_entry)

    total = playlist_count if (playlist_count is not None and playlist_count >= len(raw_rows)) else len(raw_rows)
    capped = (
        timed_out
        or truncated
        or has_more
        or (rc != 0 and playlist_count is not None and playlist_count > len(raw_rows))
    )

    return jsonify(
        id=pid,
        title=title or f"YouTube playlist {pid}",
        by=by,
        thumbnail=None,
        entries=entries,
        skipped=skipped,
        total=total,
        capped=capped,
    )


_META_CACHE_LOCK = threading.Lock()
_META_CACHE: "OrderedDict[str, dict]" = OrderedDict()

# Persistent duration cache. YouTube is the single source of truth for a track's
# length, and a resolved "artist - title" -> {video_id, duration} mapping is
# stable forever, so it is worth surviving process restarts. This is what turns
# the speed-vs-accuracy tradeoff into "both": once a track is resolved (by a real
# search or a background warm) its accurate duration is a disk lookup for every
# future search and play, in BOTH Subsonic and Navidrome modes. The in-memory
# _META_CACHE stays as a hot front; this is the durable backing store.
# Mount META_DB_PATH's directory as a volume to also survive container recreation.
_META_DB_PATH = os.environ.get("META_DB_PATH", "/var/lib/ytshim/meta.db")
_META_DB_LOCK = threading.Lock()


def _norm_q(q: str) -> str:
    """Normalize a query so trivially-different spellings share a cache row:
    lowercase and collapse runs of whitespace. The duration hint is deliberately
    NOT part of the key — a resolved track's YouTube length is what we trust, and
    a slightly different Deezer hint next time must still hit the same row."""
    return " ".join(q.lower().split())


def _meta_db_init() -> None:
    try:
        os.makedirs(os.path.dirname(_META_DB_PATH) or ".", exist_ok=True)
        with sqlite3.connect(_META_DB_PATH, timeout=5) as c:
            c.execute("PRAGMA journal_mode=WAL")
            c.execute(
                "CREATE TABLE IF NOT EXISTS meta ("
                "key TEXT PRIMARY KEY, video_id TEXT, title TEXT, "
                "duration INTEGER, updated REAL)"
            )
    except Exception as e:  # a broken db must never take the shim down
        log.warning("meta db init failed (%s); persistence disabled", e)


def _meta_db_get(key: str) -> Optional[dict]:
    try:
        with sqlite3.connect(_META_DB_PATH, timeout=5) as c:
            c.execute("PRAGMA busy_timeout=5000")
            row = c.execute(
                "SELECT video_id, title, duration FROM meta WHERE key=?", (key,)
            ).fetchone()
        if row and row[0]:
            return {"video_id": row[0], "title": row[1], "duration": row[2]}
    except Exception as e:
        log.warning("meta db get failed: %s", e)
    return None


def _meta_db_put(key: str, payload: dict) -> None:
    if not payload.get("video_id"):
        return
    try:
        with _META_DB_LOCK, sqlite3.connect(_META_DB_PATH, timeout=5) as c:
            c.execute("PRAGMA busy_timeout=5000")
            c.execute(
                "INSERT OR REPLACE INTO meta(key, video_id, title, duration, updated) "
                "VALUES(?,?,?,?,?)",
                (key, payload.get("video_id"), payload.get("title"),
                 payload.get("duration"), time.time()),
            )
    except Exception as e:
        log.warning("meta db put failed: %s", e)


_meta_db_init()


@app.get("/meta")
def meta():
    """Fast metadata-only lookup (flat search, NO url solve) for an accurate
    duration on search rows. With a duration hint it ranks 5 candidates by
    `_rank_by_length` (named words, other takes, then length) (avoids long-form/compilation uploads); otherwise the top result.
    Cached, so repeat searches are a dict lookup."""
    q = request.args.get("q", "").strip()
    if not q:
        abort(400, "missing q")
    hint_str = request.args.get("duration", "").strip()
    duration_hint = int(hint_str) if hint_str.isdigit() else None
    bg = _is_bg()

    # The ranking's version leads the key, so a lookup answered by an older ranking is searched again.
    key = "v3|" + _norm_q(q)
    # Hot front: exact repeat within this process.
    with _META_CACHE_LOCK:
        c = _META_CACHE.get(key)
        if c is not None:
            _META_CACHE.move_to_end(key)
            return jsonify(**c, rank=_RANK)
    # Durable backing: resolved in a past search/warm, possibly a past process.
    persisted = _meta_db_get(key)
    if persisted is not None:
        with _META_CACHE_LOCK:
            _META_CACHE[key] = persisted
            _META_CACHE.move_to_end(key)
        return jsonify(**persisted, rank=_RANK)

    data = None
    if duration_hint is None:
        with _run_options(video_key=f"meta:{q.lower()}"):
            out = _run([f"ytsearch1:{q}", "--flat-playlist", "--print", "%(.{id,title,duration,channel})j"],
                       timeout=15, label="meta", bg=bg)
        if out is None:
            return jsonify(error="search_failed"), 502
        line = next((ln.strip() for ln in out.strip().split("\n") if ln.strip()), "")
        if not line:
            return jsonify(error="no_hit"), 404
        try:
            data = json.loads(line)
        except json.JSONDecodeError:
            return jsonify(error="bad_yt_response"), 502
        # YouTube's first hit is kept only when it names the song and is no other take; otherwise the
        # five are ranked.
        core, extra = _query_words(q)
        if _rank_key(data, core, extra, _takes(q), None)[:3] != (0, 0, 0):
            data = None
    if data is None:
        with _run_options(video_key=f"meta:{q.lower()}"):
            out = _run([f"ytsearch5:{q}", "--flat-playlist", "--print", "%(.{id,title,duration,channel})j"],
                       timeout=20, label="meta5", bg=bg)
        cands = []
        for ln in (out or "").strip().split("\n"):
            ln = ln.strip()
            if ln:
                try:
                    cands.append(json.loads(ln))
                except json.JSONDecodeError:
                    pass
        if not cands:
            return jsonify(error="no_hit"), 404
        data = _rank_by_length(cands, q, duration_hint)[0]

    payload = {"video_id": data.get("id"), "title": data.get("title"), "duration": data.get("duration")}
    if payload["video_id"]:
        with _META_CACHE_LOCK:
            _META_CACHE[key] = payload
            _META_CACHE.move_to_end(key)
            while len(_META_CACHE) > _SEARCH_CACHE_MAX:
                _META_CACHE.popitem(last=False)
        _meta_db_put(key, payload)  # persist so it survives restarts, for both modes
    return jsonify(**payload, rank=_RANK)


def _resolve_url(video_id: str, bg: bool = False) -> Optional[str]:
    # A fresh /stream resolves anew every time, past the cache and the single-flight below, on the
    # lane its own request names.
    if _in_fresh_request():
        return _fresh_url(video_id)
    cached = _url_cache_get(video_id)
    if cached:
        return cached
    if _unavailable_get(video_id):
        if has_request_context():
            raise VideoUnavailable(video_id)
        return None

    # Single-flight per video id: if a prefetch/other /stream is already
    # resolving this id, wait for it and reuse its result instead of forking a
    # second identical `yt-dlp -g`.
    with _INFLIGHT_LOCK:
        lock = _INFLIGHT.setdefault(video_id, threading.Lock())

    # An interactive caller must not inherit a background leader's queue
    # position. The leader may be parked in the gate for seconds, and that wait
    # is invisible to the reserve because a follower never reaches a gate at
    # all -- it is asleep on this lock. If the leader does not hand over
    # promptly, resolve in parallel: one extra yt-dlp fork is far cheaper than a
    # user-visible stall.
    coalesced = lock.acquire(timeout=_GATE_WAIT_SEC if bg else _INFLIGHT_WAIT_SEC)
    try:
        # Re-check on BOTH branches. The leader may have finished while we
        # waited, and without this every interactive caller for a contended id
        # forks its own resolve -- burning the very slots the reserve protects.
        cached = _url_cache_get(video_id)
        if cached:
            return cached
        if _unavailable_get(video_id):
            if has_request_context():
                raise VideoUnavailable(video_id)
            return None
        # The same URL `-g` printed, plus the picked format's facts from the same run.
        out = _run_with_client(
            [
                "-f", _AUDIO_FORMAT,
                "--print", stream_info.FORMAT_PRINT,
                "--print", "%(urls)s",
                f"https://www.youtube.com/watch?v={video_id}",
            ],
            label="resolve",
            bg=bg,
            video_id=video_id,
        )
        if not out:
            return None
        _, format_line, url = stream_info.split_run(out)
        if url:
            _keep_url(video_id, format_line, url)
        return url or None
    finally:
        # Only the thread that actually holds the lock may pop and release it.
        if coalesced:
            with _INFLIGHT_LOCK:
                _INFLIGHT.pop(video_id, None)
            lock.release()


def _purge_ytdlp_cache(video_id: str) -> None:
    """Drop yt-dlp's player/signature cache after a 403 survives a re-resolve.

    The cache is persistent by design (see _run), which means a rotated YouTube
    player leaves every resolve producing URLs googlevideo refuses, forever.
    Purging is the standard recovery. It is rate-limited because doing it on
    every 403 would throw away base.js during a burst and make things worse, and
    it deliberately does not retry the current play -- the next one benefits.
    """
    global _last_cache_purge
    with _CACHE_PURGE_LOCK:
        now = time.monotonic()
        if now - _last_cache_purge < _CACHE_PURGE_MIN_INTERVAL_SEC:
            return
        _last_cache_purge = now
    log.warning(
        "stream %s: 403 survived a re-resolve, purging yt-dlp cache "
        "(rotated player is the usual cause)", video_id,
    )
    _purge_cache_contents()


def _purge_cache_contents() -> None:
    """Empty yt-dlp's cache without removing the directory itself.

    yt-dlp --rm-cache-dir rmtree's the cache root, and compose mounts a named
    volume at exactly that path. Removing a mount point from inside the
    container is EBUSY, so the flag deletes the contents and then dies on the
    final rmdir with exit 1. The purge looked like it failed and the log filled
    with a traceback, when the part that mattered had already happened. Clearing
    the contents directly does the same job and reports honestly.
    """
    root = os.environ.get("XDG_CACHE_HOME") or os.path.expanduser("~/.cache")
    cache_dir = os.path.join(root, "yt-dlp")
    if not os.path.isdir(cache_dir):
        return
    removed = 0
    for name in os.listdir(cache_dir):
        target = os.path.join(cache_dir, name)
        try:
            if os.path.isdir(target) and not os.path.islink(target):
                shutil.rmtree(target)
            else:
                os.remove(target)
            removed += 1
        except OSError as e:
            log.warning("cache purge could not remove %s: %s", target, e)
    log.info("yt-dlp cache purged (%d entries)", removed)


def _seed_writable_ytdlp() -> None:
    """Copy the image's yt-dlp into the writable location when it is the newer one.

    Runs only when YTDLP_PATH points somewhere other than the image copy. Seeds
    on first boot, and re-seeds after an image rebuild so a freshly built version
    wins over an older self-updated one on the volume. Any failure is logged and
    ignored: falling back to whatever is already there beats refusing to start.
    """
    if YTDLP == YTDLP_DIST:
        return
    try:
        if not os.path.isfile(YTDLP_DIST):
            log.warning("no dist yt-dlp at %s to seed from", YTDLP_DIST)
            return
        os.makedirs(os.path.dirname(YTDLP) or ".", exist_ok=True)
        if os.path.isfile(YTDLP) and os.path.getmtime(YTDLP) >= os.path.getmtime(YTDLP_DIST):
            return
        shutil.copy2(YTDLP_DIST, YTDLP)
        os.chmod(YTDLP, 0o755)
        log.info("seeded %s from %s", YTDLP, YTDLP_DIST)
    except OSError as e:
        log.warning("could not seed %s from %s: %s", YTDLP, YTDLP_DIST, e)


def _ytdlp_version() -> str:
    """The version of the zip, which is what updates: always read from the zip, never from an
    unpacked copy, so a self-update is seen."""
    try:
        out = _run(["--version"], timeout=30, label="version", bg=False, zip_only=True)
    except GateFull:
        out = None
    return (out or "").strip()


def _note_ytdlp_version(version: str) -> None:
    """Keeps the yt-dlp version every answer names. A new version may read videos the old one
    could not measure, so their failures are forgotten."""
    global _YTDLP_VERSION
    if not version or version == _YTDLP_VERSION:
        return
    _YTDLP_VERSION = version
    _LOUDNESS.forget_failed()


def _unpack_in_background(zip_hash: Optional[str], version: str,
                          startup: bool = False) -> Optional[threading.Thread]:
    """Starts a job that finds or makes the unpacked copy of the zip with this hash. None when
    unpacking is off or the zip could not be read."""
    if not _UNPACK_ON or not zip_hash:
        return None
    thread = threading.Thread(target=_unpack_job, args=(zip_hash, version, startup),
                              name="ytdlp-unpack", daemon=True)
    thread.start()
    return thread


def _ensure_unpack_started() -> Optional[threading.Thread]:
    """Starts the job for the zip as the shim started with it, once per process."""
    global _UNPACK_STARTED_PID
    if not _UNPACK_ON or _UNPACK_STARTED_PID == os.getpid():
        return None
    _UNPACK_STARTED_PID = os.getpid()
    return _unpack_in_background(_live_zip_hash, _YTDLP_VERSION, startup=True)


def _unpack_job(zip_hash: str, version: str, startup: bool) -> None:
    """Switches runs to an unpacked copy of the zip whose bytes hash to `zip_hash`, reusing a whole
    folder of that hash (beside the zip, or baked into the image) or making one. Until it switches
    the zip runs, so a start is never slower than without this. Nothing here may fail the shim:
    any failure is logged and the zip keeps running.

    The switch happens only while `zip_hash` is still _live_zip_hash, so a job that finishes after
    a self-update replaced the zip never puts the old copy back. At start (`startup`) old partial
    folders are cleaned, and, once the switch is made on a zip whose version was read, the other
    folders beside the zip are pruned (those another shim holds, and the baked ones, stay)."""
    global _UNPACKED_FOLDER
    try:
        if zip_hash != _live_zip_hash:
            return
        beside = ytdlp_unpack.beside_zip(YTDLP)
        if beside:
            log.info("yt-dlp stays the zip: %s beside it would not be read by an unpacked copy",
                     ", ".join(beside))
            return
        root = ytdlp_unpack.pick_root(YTDLP, os.path.dirname(_META_DB_PATH))
        if root is None:
            log.warning("yt-dlp stays the zip: there is no writable folder to unpack into")
            return
        if startup:
            ytdlp_unpack.clean_partials(root)
        folder = ytdlp_unpack.unpack(YTDLP, root, zip_hash, version,
                                     reuse_roots=[_UNPACK_BAKED_ROOT])
        if folder is None:
            log.warning("yt-dlp stays the zip: no unpacked copy of it could be made")
            return
        try:
            held = ytdlp_unpack.hold(folder)
        except ytdlp_unpack.FolderBusy:
            log.info("yt-dlp stays the zip: %s is being removed", folder)
            return
        with _RUN_LOCK:
            switched = zip_hash == _live_zip_hash
            if switched:
                _UNPACKED_FOLDER = folder
                _HELD_LOCKS.append(held)
        if not switched:
            held.release()
            log.info("yt-dlp was updated while %s was made; the zip runs until its own copy is "
                     "ready", folder)
            return
        log.info("yt-dlp runs unpacked from %s", folder)
        if startup and version:
            keep = {os.path.basename(folder), *ytdlp_unpack.folders_in(_UNPACK_BAKED_ROOT)}
            ytdlp_unpack.prune(root, keep)
    except Exception:
        log.exception("yt-dlp stays the zip: unpacking failed")


def _zip_replaced(zip_hash: str, version: str) -> None:
    """The zip has new bytes: runs go back to the zip at once, and a job makes its copy."""
    global _live_zip_hash, _UNPACKED_FOLDER
    with _RUN_LOCK:
        _live_zip_hash = zip_hash
        _UNPACKED_FOLDER = None
    _unpack_in_background(zip_hash, version)


def _maybe_self_update(reason: str) -> bool:
    """Update yt-dlp in place. True only when the version actually changed.

    This is the last rung of the 403 ladder. YouTube rotates its player on its
    own schedule and the Dockerfile's YTDLP_VERSION=latest is resolved at build
    time, so an image that is not rebuilt ships one frozen version forever. That
    is exactly how the 2026-08-21 outage happened: previews and downloads were
    refused for days on 2026.07.04 while the fix sat published in 2026.08.19.
    """
    if not _SELF_UPDATE_ON_403:
        return False
    global _last_self_update
    with _SELF_UPDATE_LOCK:
        now = time.monotonic()
        if (_last_self_update is not None
                and now - _last_self_update < _SELF_UPDATE_MIN_INTERVAL_SEC):
            return False
        _last_self_update = now

    before = _ytdlp_version()
    log.warning("%s: attempting yt-dlp self-update (current %s)", reason, before or "unknown")
    try:
        _run(["-U"], timeout=180, label="self-update", bg=True, zip_only=True)
    except GateFull:
        log.warning("%s: the gate was full, so yt-dlp was not updated", reason)
    after = _ytdlp_version()
    new_hash = ytdlp_unpack.zip_hash(YTDLP)
    if new_hash and new_hash != _live_zip_hash:
        _zip_replaced(new_hash, after)
    if after and after != before:
        # The old player cache belongs to the old binary; keep them together.
        log.warning("yt-dlp self-updated %s -> %s, purging cache and retrying", before or "unknown", after)
        _purge_cache_contents()
        _note_ytdlp_version(after)
        return True
    log.warning(
        "yt-dlp self-update left version at %s, so the refusal is not a stale binary",
        after or before or "unknown",
    )
    return False


# ReplayGain for streamed videos, measured from a queue (loudness.py): plays first, then the next
# songs of a listener's queue, then the first songs of a list being served, one at a time and
# LOUDNESS_PER_MINUTE at most a minute. A measurement reads the audio through the piece reader;
# only a resolve of a URL not cached takes a yt-dlp gate slot, on the background lane, so
# measuring never makes a play wait.
_LOUDNESS = LoudnessQueue(per_minute=int(os.environ.get("LOUDNESS_PER_MINUTE", "2")), boot=_BOOT)
_LOUDNESS_TIMEOUT_SEC = int(os.environ.get("LOUDNESS_TIMEOUT_SEC", "120"))


def _start_loudness_worker() -> None:
    """Starts the loudness queue's worker, once."""
    _LOUDNESS.start(_measure_video)


def _queue_play_loudness(video_id: str) -> None:
    """Queues a play's measurement: only for an interactive stream of a video id that is neither
    fresh, nor a HEAD, nor Octo's own whole fetch (purpose=check). Background streams (bg=1, with
    or without urgent=1) and fresh ones, which nobody listens to, ask nothing."""
    if (
        request.method == "HEAD"
        or _is_bg()
        or _in_fresh_request()
        or request.args.get("purpose") == "check"
        or not stream_info.is_video_id(video_id)
    ):
        return
    if _LOUDNESS.ask(video_id, "play") == "queued":
        _start_loudness_worker()


# The least a measurement's resolve waits for a background slot, whatever BG_GATE_WAIT_SEC says, so
# a worker that finds the gate full never asks again at once.
_MEASURE_GATE_WAIT_MIN_SEC = 1.0


def _measure_video(video_id: str) -> tuple:
    """The loudness worker's measurement of one video: the plays' URL (cached, else resolved on
    the background lane by `_measure_resolve`) read whole into ffmpeg. With no URL: ("failed",
    None) when YouTube says the video is gone, ("transient", None) when the gate had no slot or a
    run timed out or was told to try later, ("none", None) for anything else; with one, what
    `_measure_stream` found. A video with no URL cached first waits out YouTube's rate-limit
    cooldown, so no try is spent on it."""
    _RAISE_BUSY.on = True
    url = _url_cache_get(video_id)
    if not url:
        while _COOLDOWN.remaining() or _BG_COOLDOWN.remaining():
            _COOLDOWN.wait_out()
            _BG_COOLDOWN.wait_out()
        url, trouble = _measure_resolve(video_id)
        if not url:
            return {"removed": "failed", "busy": "transient"}.get(trouble, "none"), None
    return _measure_stream(video_id, url)


def _measure_resolve(video_id: str) -> tuple:
    """Resolves the plays' URL for a measurement, as `_resolve_url` runs it (the plays' format, the
    player client's run then yt-dlp's own client's), reading each run's stderr for why it found
    none. Returns (url, None), kept like any resolve, or (None, trouble): busy when the gate had
    no slot, a run timed out or any run was busy; removed when every run said the video is gone;
    else other."""
    args = [
        "-f", _AUDIO_FORMAT,
        "--print", stream_info.FORMAT_PRINT,
        "--print", "%(urls)s",
        f"https://www.youtube.com/watch?v={video_id}",
    ]
    client = _client_args()
    runs = [([*client, *args], "loudness-resolve")]
    if client:
        runs.append((args, "loudness-resolve-default"))
    troubles = []
    for run_args, label in runs:
        try:
            with _run_options(poison_interactive=False, video_key=video_id):
                cp = _run(run_args, timeout=15, label=label, bg=True, capture=True,
                          min_wait=_MEASURE_GATE_WAIT_MIN_SEC)
        except GateFull:
            return None, "busy"
        if cp is None:
            troubles.append("busy")
            continue
        _, format_line, url = stream_info.split_run(cp.stdout)
        if cp.returncode == 0 and url:
            _keep_url(video_id, format_line, url)
            return url, None
        troubles.append(_fresh_trouble(cp.stderr, False))
    if "busy" in troubles:
        return None, "busy"
    if troubles and all(trouble == "removed" for trouble in troubles):
        return None, "removed"
    return None, "other"


def _kill(proc) -> None:
    try:
        proc.kill()
    except OSError:
        pass


def _measure_stream(video_id: str, url: str) -> tuple:
    """Reads a video's whole stream through the piece reader into ffmpeg's ebur128 filter, written
    from one thread while another drains ffmpeg's output.

    ("known", gain) only when every byte of the file went in and ffmpeg exited 0 with its summary;
    ("failed", None) when every byte went in and ffmpeg exited 0 with no summary; ("transient",
    None) when a mid-song resolve found the gate full; ("none", None) for anything else: a piece
    that would not come, a refusal, another file, ffmpeg ending before the last byte or killed
    (out of memory, a signal), or a run past LOUDNESS_TIMEOUT_SEC. A read that fails kills
    ffmpeg at once."""
    try:
        proc = subprocess.Popen(
            loudness_info.ffmpeg_pipe_args(),
            stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
    except OSError as e:
        log.warning("loudness %s: ffmpeg could not start: %s", video_id, e)
        return "none", None
    seen = {}
    fed = {"bytes": 0, "error": None}
    output = []

    def drain():
        output.append(proc.stderr.read())

    def feed():
        try:
            for chunk in iter_pieces(video_id, url, 0, None, bg=True, seen=seen, raise_busy=True):
                proc.stdin.write(chunk)
                fed["bytes"] += len(chunk)
        except Exception as e:  # a read that broke off, another file, or ffmpeg gone
            fed["error"] = e
            _kill(proc)
        finally:
            try:
                proc.stdin.close()
            except OSError:
                pass

    drainer = threading.Thread(target=drain, name=f"loudness-drain-{video_id}", daemon=True)
    writer = threading.Thread(target=feed, name=f"loudness-feed-{video_id}", daemon=True)
    drainer.start()
    writer.start()
    try:
        code = proc.wait(timeout=_LOUDNESS_TIMEOUT_SEC)
    except subprocess.TimeoutExpired:
        _kill(proc)
        proc.wait()
        code = None
    writer.join(_LOUDNESS_TIMEOUT_SEC)
    drainer.join(_LOUDNESS_TIMEOUT_SEC)
    total = seen.get("total")
    if isinstance(fed["error"], GateFull):
        log.warning("loudness %s: the gate was full for a fresh URL partway through", video_id)
        return "transient", None
    if fed["error"] is not None or code is None or total is None or fed["bytes"] != total:
        log.warning("loudness %s: no measurement (%s, %d of %s bytes, exit %s)",
                    video_id, fed["error"] or "read whole", fed["bytes"], total, code)
        return "none", None
    measured = loudness_info.parse_ebur128(b"".join(output).decode("utf-8", "replace"))
    if measured is None:
        # Only a run that ended by itself said the audio has no loudness to read; a killed one
        # (out of memory, a signal) says nothing of the video.
        log.warning("loudness %s: ffmpeg read every byte and gave no summary (exit %s)", video_id, code)
        return ("failed" if code == 0 else "none"), None
    if code != 0:
        return "none", None
    log.info("loudness %s: measured %s", video_id, measured)
    return "known", loudness_info.replay_gain(*measured)


def _open_upstream(url: str, headers: dict, video_id: str, allow_redirects: bool = True):
    _wait_until_ready(url, video_id)
    try:
        return _SESSION.get(
            url, stream=True, timeout=(8, 30), headers=headers, allow_redirects=allow_redirects
        )
    except Exception as e:
        log.warning("stream upstream failed for %s: %s", video_id, e)
        return None


# googlevideo sends a range that spans at most 10 MiB at full speed and a wider one at about
# 33 KB/s, so a wider range is asked for in pieces of this size.
_UPSTREAM_PIECE = int(os.environ.get("UPSTREAM_PIECE_BYTES", str(8 * 1024 * 1024)))
# A piece that breaks, or cannot be opened, is asked for again from where the answer stopped,
# this many times in a row before the answer is cut off.
_PIECE_RETRIES = 2
# The wait before asking again for a piece that could not be opened.
_PIECE_RETRY_WAIT = float(os.environ.get("UPSTREAM_PIECE_RETRY_WAIT", "0.5"))


class _OtherFile(Exception):
    """A piece answered from another file than the one the answer began with."""


def _is_pieced(wanted) -> bool:
    """Whether a range is wider than one piece: an open one, or one spanning more than a piece.
    A suffix range (no first byte) and an unreadable one go upstream as they are."""
    if wanted is None or wanted[0] is None:
        return False
    start, end = wanted
    return end is None or end - start + 1 > _UPSTREAM_PIECE


def _piece_end(start: int, end: Optional[int]) -> int:
    """The last byte of the piece that starts at `start`, within the range's own last byte."""
    last = start + _UPSTREAM_PIECE - 1
    return last if end is None else min(last, end)


def iter_pieces(video_id, url, start, last, bg=True, upstream_headers=None, first=None, total=None, seen=None,
                raise_busy=False):
    """The bytes `start` to `last` of a video's stream, each piece asked for as the one before it
    ends. `last` None reads to the end of the file. `first` is a piece already open at `start`
    and `total` the file's length; without them the first piece is opened here and names the
    length, which `seen["total"]` receives.

    A URL that runs out partway is resolved once more on the `bg` lane; a piece that breaks or
    cannot be opened is asked for again from where it stopped, `_PIECE_RETRIES` times in a row.
    Raises ConnectionAbortedError when the bytes cannot all be read and _OtherFile when a piece
    is of another file, and with `raise_busy` GateFull when that resolve found the gate full,
    on whatever thread reads it. Needs no request and counts no stream, so it serves a /stream
    answer and a loudness measurement alike."""
    headers_base = {k: v for k, v in (upstream_headers or {}).items() if k != "Range"}
    if _UPSTREAM_UA:
        headers_base.setdefault("User-Agent", _UPSTREAM_UA)
    current = {"url": url}
    span = {"total": total, "last": None}
    if total is not None:
        span["last"] = total - 1 if last is None else min(last, total - 1)
        if seen is not None:
            seen["total"] = total

    def open_piece(pos):
        end = span["last"] if span["last"] is not None else last
        headers = dict(headers_base, Range=f"bytes={pos}-{_piece_end(pos, end)}")
        piece = _open_upstream(current["url"], headers, video_id)
        if piece is not None and piece.status_code in (403, 410):
            # The signed URL ran out partway through a long song: one fresh URL, then on.
            piece.close()
            _url_cache_evict_if(video_id, current["url"])
            raised_before = getattr(_RAISE_BUSY, "on", False)
            if raise_busy:
                _RAISE_BUSY.on = True
            try:
                current["url"] = _resolve_url(video_id, bg)
            except GateFull:
                if raise_busy:
                    raise
                # Mid-answer there is no way to say busy or gone: the piece simply fails.
                current["url"] = None
            except (FreshRefused, VideoUnavailable):
                current["url"] = None
            finally:
                _RAISE_BUSY.on = raised_before
            piece = _open_upstream(current["url"], headers, video_id) if current["url"] else None
        if piece is None or piece.status_code != 206:
            if piece is not None:
                log.warning("stream %s: the piece from byte %d answered %d", video_id, pos, piece.status_code)
                piece.close()
            return None
        # A fresh URL can name another format of the video: a piece must go on with this file.
        answered = piece.headers.get("Content-Range")
        answered_total = stream_info.total_from_content_range(answered)
        if (
            stream_info.range_start(answered) != pos
            or answered_total is None
            or (span["total"] is not None and answered_total != span["total"])
        ):
            piece.close()
            raise _OtherFile(f"stream {video_id}: the piece from byte {pos} is {answered!r}, "
                             f"not of {span['total']} bytes")
        if span["total"] is None:
            span["total"] = answered_total
            span["last"] = answered_total - 1 if last is None else min(last, answered_total - 1)
            if seen is not None:
                seen["total"] = answered_total
        return piece

    pos = start
    piece = first
    failures = 0
    try:
        while failures <= _PIECE_RETRIES and (span["last"] is None or pos <= span["last"]):
            if piece is None:
                piece = open_piece(pos)
                if piece is None:
                    failures += 1
                    time.sleep(_PIECE_RETRY_WAIT)
                    continue
            before = pos
            try:
                for chunk in piece.iter_content(chunk_size=64 * 1024):
                    if not chunk:
                        continue
                    chunk = chunk[: span["last"] - pos + 1]
                    pos += len(chunk)
                    yield chunk
                    if pos > span["last"]:
                        break
            except requests.RequestException as e:
                log.warning("stream %s: the piece broke at byte %d: %s", video_id, pos, e)
            finally:
                piece.close()
                piece = None
            failures = 0 if pos > before else failures + 1
        if span["last"] is None or pos <= span["last"]:
            ends = "an unknown length" if span["last"] is None else str(span["last"] + 1)
            raise ConnectionAbortedError(f"stream {video_id}: ended at byte {pos} of {ends}")
    finally:
        if piece is not None:
            piece.close()


def _pieced_answer(video_id, url, upstream_headers, first, wanted, total, synthesized, t_enter, bg=False):
    """The answer to a range wider than one piece: the first piece already open, then each next
    piece asked for as the one before it ends (`iter_pieces`), all sent as one body under the
    range's own status, length and Content-Range. A caller that sent no Range gets a plain 200."""
    start = wanted[0]
    last = total - 1 if wanted[1] is None else min(wanted[1], total - 1)
    status = 200 if synthesized else 206
    _facts_put(video_id, {"size": total})

    @stream_with_context
    def generator():
        pieces = iter_pieces(video_id, url, start, last, bg, upstream_headers, first, total)
        logged = False
        _count("active_streams", 1)
        try:
            for chunk in pieces:
                if not logged:
                    log.info("stream %s ttfb_ms=%.0f status=%d pieced",
                             video_id, (time.monotonic() - t_enter) * 1000.0, status)
                    logged = True
                yield chunk
            # The headers promised every byte; when they cannot all come, iter_pieces ends the
            # connection, so the player knows at once instead of waiting on bytes that will not.
        finally:
            pieces.close()
            _count("active_streams", -1)

    headers = {
        "Content-Type": first.headers.get("Content-Type", "audio/mp4"),
        "Accept-Ranges": "bytes",
        "Cache-Control": "no-store",
        "Content-Length": str(last - start + 1),
        **_length_headers(video_id, url),
    }
    if not synthesized:
        headers["Content-Range"] = f"bytes {start}-{last}/{total}"
    if request.method == "HEAD":
        first.close()
        return Response(iter(()), headers=headers, status=status)
    return Response(generator(), headers=headers, status=status)


# --- YouTube Music (Octo's radio) -------------------------------------------------
# Search and radio through ytmusicapi, no sign-in. These are plain HTTP calls to YouTube
# Music, not yt-dlp processes, so they have their own small gate instead of TieredGate.
_YTM_GATE = threading.BoundedSemaphore(int(os.environ.get("YTM_MAX_CONCURRENT", "3")))
# Octo gives a radio source 8 s; a request still queued past this has no one waiting for it, and
# would only hold a gunicorn thread that playback needs.
_YTM_GATE_WAIT = float(os.environ.get("YTM_GATE_WAIT_SEC", "3"))
# Background searches share one slot, so they never crowd out a radio someone is waiting on.
_YTM_BG_GATE = threading.BoundedSemaphore(1)
# One cache per kind, so a burst of radios never pushes the searches out.
_YTM_CACHE: "dict[str, OrderedDict]" = {"search": OrderedDict(), "radio": OrderedDict(), "artist": OrderedDict(), "album": OrderedDict()}
_YTM_LIMIT = {"search": 2000, "radio": 500, "artist": 500, "album": 500}
_YTM_LOCK = threading.Lock()
_YTM_TTL = {"search": 24 * 3600, "radio": 3600, "artist": 3600, "album": 3600}


def _arg_int(name, default, low, high):
    try:
        return min(max(int(request.args.get(name, default)), low), high)
    except (TypeError, ValueError):
        return default


def _ytm_cached(kind, key, load, bg=False):
    """A cached answer, else load() under the gate; None when the gate stays full.
    Background work has its own one-slot gate that never waits, and never fills the cache."""
    cache = _YTM_CACHE[kind]
    with _YTM_LOCK:
        hit = cache.get(key)
        if hit and time.time() - hit[0] < _YTM_TTL[kind]:
            cache.move_to_end(key)
            return hit[1]
    gate = _YTM_BG_GATE if bg else _YTM_GATE
    taken = gate.acquire(blocking=False) if bg else gate.acquire(timeout=_YTM_GATE_WAIT)
    if not taken:
        return None
    try:
        value = load()
    finally:
        gate.release()
    if bg:
        return value
    with _YTM_LOCK:
        cache[key] = (time.time(), value)
        while len(cache) > _YTM_LIMIT[kind]:
            cache.popitem(last=False)
    return value


@app.get("/ytm/search")
def ytm_search():
    q = request.args.get("q", "").strip()
    if not q:
        abort(400, "missing q")
    filter_name = request.args.get("filter", "songs")
    if filter_name not in ("songs", "videos", "albums", "artists"):
        abort(400, "filter must be songs, videos, albums or artists")
    limit = _arg_int("limit", 10, 1, 20)
    try:
        rows = _ytm_cached("search", (q.lower(), filter_name, limit), lambda: ytm.search(q, filter_name, limit),
                           bg=_is_bg())
    except Exception as e:  # ytmusicapi raises plain exceptions when YouTube Music changes its pages
        log.warning("ytm search failed for %r: %s", q, e)
        return jsonify(error="ytm_failed"), 502
    if rows is None:
        return jsonify(error="busy"), 503
    if filter_name == "albums":
        return jsonify(albums=rows)
    if filter_name == "artists":
        return jsonify(artists=rows)
    return jsonify(tracks=rows)


@app.get("/ytm/album")
def ytm_album():
    ref = request.args.get("ref", "").strip()
    if not ref:
        abort(400, "missing ref")
    try:
        album = _ytm_cached("album", ("ref", ref), lambda: ytm.album(ref), bg=_is_bg())
    except ytm.InvalidRef as e:
        log.warning("ytm album bad ref %r: %s", ref, e)
        return jsonify(error="ytm_bad_ref"), 400
    except ytm.NoTracks:
        return jsonify(error="no_tracks"), 404
    except Exception as e:
        log.warning("ytm album failed for %r: %s", ref, e)
        return jsonify(error="ytm_failed"), 502
    if album is None:
        return jsonify(error="busy"), 503
    return jsonify(album)


@app.get("/ytm/artist")
def ytm_artist():
    ref = request.args.get("ref", "").strip()
    if not ref:
        abort(400, "missing ref")
    try:
        artist = _ytm_cached("artist", ("ref", ref), lambda: ytm.artist(ref), bg=_is_bg())
    except ytm.InvalidRef as e:
        log.warning("ytm artist bad ref %r: %s", ref, e)
        return jsonify(error="ytm_bad_ref"), 400
    except ytm.NoTracks:
        return jsonify(error="ytm_failed"), 502
    except Exception as e:
        log.warning("ytm artist failed for %r: %s", ref, e)
        return jsonify(error="ytm_failed"), 502
    if artist is None:
        return jsonify(error="busy"), 503
    return jsonify(artist)


_SC_GATE = threading.BoundedSemaphore(int(os.environ.get("SC_MAX_CONCURRENT", "3")))
_SC_BG_GATE = threading.BoundedSemaphore(1)
_SC_GATE_WAIT = float(os.environ.get("SC_GATE_WAIT_SEC", "2"))
_SC_CACHE: "OrderedDict[tuple, tuple[float, list]]" = OrderedDict()
_SC_LIMIT = 500
_SC_TTL = 24 * 3600
_SC_LOCK = threading.Lock()


@app.get("/sc/search")
def sc_search():
    q = request.args.get("q", "").strip()
    if not q:
        abort(400, "missing q")
    kind = (request.args.get("kind", "tracks").strip() or "tracks")
    if kind not in ("tracks", "albums", "artists"):
        abort(400, "bad kind")
    limit = _arg_int("limit", 5, 1, 10)
    key = ("search", kind, q.lower(), limit)
    with _SC_LOCK:
        hit = _SC_CACHE.get(key)
        if hit and time.time() - hit[0] < _SC_TTL:
            _SC_CACHE.move_to_end(key)
            return jsonify(**{kind: hit[1]})
    bg = _is_bg()
    gate = _SC_BG_GATE if bg else _SC_GATE
    taken = gate.acquire(blocking=False) if bg else gate.acquire(timeout=_SC_GATE_WAIT)
    if not taken:
        return jsonify(error="busy"), 503
    try:
        if kind == "albums":
            rows = soundcloud.search_playlists(q, limit)
        elif kind == "artists":
            rows = soundcloud.search_users(q, limit)
        else:
            rows = soundcloud.search(q, limit)
    except Exception as e:
        log.warning("soundcloud search failed for %r: %s", q, e)
        return jsonify(error="sc_failed"), 502
    finally:
        gate.release()
    if not bg:
        with _SC_LOCK:
            _SC_CACHE[key] = (time.time(), rows)
            while len(_SC_CACHE) > _SC_LIMIT:
                _SC_CACHE.popitem(last=False)
    return jsonify(**{kind: rows})


@app.get("/sc/album")
def sc_album():
    ref = request.args.get("ref", "").strip()
    if not ref:
        abort(400, "missing ref")
    key = ("album", ref)
    with _SC_LOCK:
        hit = _SC_CACHE.get(key)
        if hit and time.time() - hit[0] < _SC_TTL:
            _SC_CACHE.move_to_end(key)
            return jsonify(hit[1])
    bg = _is_bg()
    gate = _SC_BG_GATE if bg else _SC_GATE
    taken = gate.acquire(blocking=False) if bg else gate.acquire(timeout=_SC_GATE_WAIT)
    if not taken:
        return jsonify(error="busy"), 503
    try:
        album = soundcloud.album(ref)
    except soundcloud.InvalidRef as e:
        log.warning("soundcloud album bad ref %r: %s", ref, e)
        return jsonify(error="sc_bad_ref"), 400
    except soundcloud.NoTracks:
        return jsonify(error="no_tracks"), 404
    except Exception as e:
        log.warning("soundcloud album failed for %r: %s", ref, e)
        return jsonify(error="sc_failed"), 502
    finally:
        gate.release()
    if not bg:
        with _SC_LOCK:
            _SC_CACHE[key] = (time.time(), album)
            while len(_SC_CACHE) > _SC_LIMIT:
                _SC_CACHE.popitem(last=False)
    return jsonify(album)


@app.get("/sc/artist")
def sc_artist():
    ref = request.args.get("ref", "").strip()
    if not ref:
        abort(400, "missing ref")
    key = ("artist", ref)
    with _SC_LOCK:
        hit = _SC_CACHE.get(key)
        if hit and time.time() - hit[0] < _SC_TTL:
            _SC_CACHE.move_to_end(key)
            return jsonify(hit[1])
    bg = _is_bg()
    gate = _SC_BG_GATE if bg else _SC_GATE
    taken = gate.acquire(blocking=False) if bg else gate.acquire(timeout=_SC_GATE_WAIT)
    if not taken:
        return jsonify(error="busy"), 503
    try:
        artist = soundcloud.artist(ref)
    except soundcloud.InvalidRef as e:
        log.warning("soundcloud artist bad ref %r: %s", ref, e)
        return jsonify(error="sc_bad_ref"), 400
    except Exception as e:
        log.warning("soundcloud artist failed for %r: %s", ref, e)
        return jsonify(error="sc_failed"), 502
    finally:
        gate.release()
    if not bg:
        with _SC_LOCK:
            _SC_CACHE[key] = (time.time(), artist)
            while len(_SC_CACHE) > _SC_LIMIT:
                _SC_CACHE.popitem(last=False)
    return jsonify(artist)


_BC_GATE = threading.BoundedSemaphore(int(os.environ.get("BC_MAX_CONCURRENT", "2")))
_BC_BG_GATE = threading.BoundedSemaphore(1)
_BC_GATE_WAIT = float(os.environ.get("BC_GATE_WAIT_SEC", "2"))
_BC_CACHE: "OrderedDict[tuple, tuple[float, object]]" = OrderedDict()
_BC_LIMIT = 200
_BC_TTL = 24 * 3600
_BC_LOCK = threading.Lock()


@app.get("/bc/search")
def bc_search():
    q = request.args.get("q", "").strip()
    if not q:
        abort(400, "missing q")
    kind = (request.args.get("kind", "tracks").strip() or "tracks")
    if kind not in ("tracks", "albums", "artists"):
        abort(400, "bad kind")
    limit = _arg_int("limit", 5, 1, 10)
    key = ("search", kind, q.lower(), limit)
    with _BC_LOCK:
        hit = _BC_CACHE.get(key)
        if hit and time.time() - hit[0] < _BC_TTL:
            _BC_CACHE.move_to_end(key)
            return jsonify(**{kind: hit[1]})
    bg = _is_bg()
    gate = _BC_BG_GATE if bg else _BC_GATE
    taken = gate.acquire(blocking=False) if bg else gate.acquire(timeout=_BC_GATE_WAIT)
    if not taken:
        return jsonify(error="busy"), 503
    try:
        if kind == "albums":
            rows = bandcamp.search_albums(q, limit)
        elif kind == "artists":
            rows = bandcamp.search_artists(q, limit)
        else:
            rows = bandcamp.search(q, limit)
    except Exception as e:
        log.warning("bandcamp search failed for %r: %s", q, e)
        return jsonify(error="bc_failed"), 502
    finally:
        gate.release()
    if not bg:
        with _BC_LOCK:
            _BC_CACHE[key] = (time.time(), rows)
            while len(_BC_CACHE) > _BC_LIMIT:
                _BC_CACHE.popitem(last=False)
    return jsonify(**{kind: rows})


@app.get("/bc/artist")
def bc_artist():
    ref = request.args.get("ref", "").strip()
    if not ref:
        abort(400, "missing ref")
    key = ("artist", ref)
    with _BC_LOCK:
        hit = _BC_CACHE.get(key)
        if hit and time.time() - hit[0] < _BC_TTL:
            _BC_CACHE.move_to_end(key)
            return jsonify(hit[1])
    bg = _is_bg()
    gate = _BC_BG_GATE if bg else _BC_GATE
    taken = gate.acquire(blocking=False) if bg else gate.acquire(timeout=_BC_GATE_WAIT)
    if not taken:
        return jsonify(error="busy"), 503
    try:
        artist = bandcamp.artist(ref)
    except bandcamp.InvalidRef as e:
        log.warning("bandcamp artist bad ref %r: %s", ref, e)
        return jsonify(error="bc_bad_ref"), 400
    except Exception as e:
        log.warning("bandcamp artist failed for %r: %s", ref, e)
        return jsonify(error="bc_artist_failed"), 502
    finally:
        gate.release()
    if not bg:
        with _BC_LOCK:
            _BC_CACHE[key] = (time.time(), artist)
            while len(_BC_CACHE) > _BC_LIMIT:
                _BC_CACHE.popitem(last=False)
    return jsonify(artist)


@app.get("/bc/album")
def bc_album():
    ref = request.args.get("ref", "").strip()
    if not ref:
        abort(400, "missing ref")
    key = ("album", ref)
    with _BC_LOCK:
        hit = _BC_CACHE.get(key)
        if hit and time.time() - hit[0] < _BC_TTL:
            _BC_CACHE.move_to_end(key)
            return jsonify(hit[1])
    bg = _is_bg()
    gate = _BC_BG_GATE if bg else _BC_GATE
    taken = gate.acquire(blocking=False) if bg else gate.acquire(timeout=_BC_GATE_WAIT)
    if not taken:
        return jsonify(error="busy"), 503
    try:
        album = bandcamp.album(ref)
    except bandcamp.InvalidRef as e:
        log.warning("bandcamp album bad ref %r: %s", ref, e)
        return jsonify(error="bc_bad_ref"), 400
    except Exception as e:
        log.warning("bandcamp album failed for %r: %s", ref, e)
        return jsonify(error="bc_album_missing"), 404
    finally:
        gate.release()
    if not album.get("tracks"):
        return jsonify(error="bc_album_missing"), 404
    if not bg:
        with _BC_LOCK:
            _BC_CACHE[key] = (time.time(), album)
            while len(_BC_CACHE) > _BC_LIMIT:
                _BC_CACHE.popitem(last=False)
    return jsonify(album)


@app.get("/ytm/radio")
def ytm_radio():
    video_id = request.args.get("videoId", "").strip()
    if not video_id:
        abort(400, "missing videoId")
    limit = _arg_int("limit", 50, 1, 100)
    try:
        rows = _ytm_cached("radio", (video_id, limit), lambda: ytm.radio(video_id, limit))
    except Exception as e:
        log.warning("ytm radio failed for %s: %s", video_id, e)
        return jsonify(error="ytm_failed"), 502
    if rows is None:
        return jsonify(error="busy"), 503
    return jsonify(tracks=rows)


@app.get("/ytm/artist-radio")
def ytm_artist_radio():
    q = request.args.get("q", "").strip()
    if not q:
        abort(400, "missing q")
    limit = _arg_int("limit", 50, 1, 100)
    try:
        found = _ytm_cached("artist", (q.lower(), limit), lambda: ytm.artist_radio(q, limit))
    except Exception as e:
        log.warning("ytm artist radio failed for %r: %s", q, e)
        return jsonify(error="ytm_failed"), 502
    if found is None:
        return jsonify(error="busy"), 503
    artist, rows = found
    return jsonify(artist=artist, tracks=rows)


# --- Fresh resolves ---------------------------------------------------------------
# /facts and /stream with fresh=1 resolve the video for that one request. Octo asks them to prove
# that yt-dlp works right now and to fetch the very audio a person heard, so the answer never
# comes from a cache, never waits on another resolve of the same video, and a resolve at another
# format than the plays get (itag=) never reaches them.

# The endpoints that take fresh=1.
_FRESH_ENDPOINTS = ("stream", "stream_facts")

# What a fresh run's stderr says went wrong, read in this order: the first kind with a sign in the
# text wins. yt-dlp joins YouTube's reason and subreason, so its rate limit reads "Video
# unavailable. This content isn't available, try again later" and is read as busy before it could
# read as removed. The text is read in lower case, YouTube's curly apostrophe as a plain one.
_FRESH_TROUBLES = (
    ("busy", _RATE_LIMIT_SIGNS),
    ("removed", (
        "video unavailable",
        "this video has been removed",
        "this video is no longer available",
        "private video",
        "this video is not available",
    )),
    ("refused", (
        "sign in to confirm your age",
        "available in your country",
        "from your location",
        "playback on other websites has been disabled",
        "members only",
        "members-only",
    )),
    # Read only when a format was asked for by its itag.
    ("format_gone", (
        "requested format is not available",
    )),
)

# A format id as itag= names it: digits only, so it can never be another format selector.
_ITAG = re.compile(r"[0-9]{1,4}")


def _in_fresh_request() -> bool:
    """True while serving /facts or /stream asked with fresh=1."""
    return (
        has_request_context()
        and request.endpoint in _FRESH_ENDPOINTS
        and request.args.get("fresh") == "1"
    )


class FreshRefused(Exception):
    """A fresh resolve gave no URL: the status and the error it is answered with."""

    def __init__(self, status: int, error: str):
        super().__init__(error)
        self.status = status
        self.error = error


@app.errorhandler(FreshRefused)
def _fresh_refused(refusal):
    return jsonify(error=refusal.error, fresh=True), refusal.status


@app.after_request
def _mark_fresh(response):
    """Every answer to a fresh request says so in a header. An older shim ignores fresh=1, answers
    from its cache and never sends it."""
    if _in_fresh_request():
        response.headers["X-Octo-Fresh"] = "1"
    return response


def _fresh_trouble(stderr: Optional[str], itag_asked: bool) -> str:
    """What one fresh run's stderr says went wrong: busy, removed, refused, format_gone (only when
    a format was asked for by its itag) or other."""
    text = (stderr or "").replace("’", "'").lower()
    for trouble, signs in _FRESH_TROUBLES:
        if trouble == "format_gone" and not itag_asked:
            continue
        if any(sign in text for sign in signs):
            return trouble
    return "other"


def _fresh_failure(troubles: list) -> tuple:
    """The status and error of a fresh resolve no run gave a URL for: busy when any run was busy,
    the asked format gone when a run said so, removed when every run said so, refused when every
    run was refused or removed, else a failure it cannot name."""
    if "busy" in troubles:
        return 503, "busy"
    if "format_gone" in troubles:
        return 404, "itag_unavailable"
    if troubles and all(trouble == "removed" for trouble in troubles):
        return 410, "video_unavailable"
    if troubles and all(trouble in ("removed", "refused") for trouble in troubles):
        return 403, "video_refused"
    return 502, "no_audio_url"


# What a fresh run prints of the uploading channel: its name, its id and its handle URL.
_CHANNEL_PRINT = "%(.{channel,channel_id,uploader_url})j"
_CHANNEL_FIELDS = ("channel", "channel_id", "uploader_url")


def _channel_of(lines: list) -> dict:
    """The channel a run printed with _CHANNEL_PRINT: {channel, channel_id, uploader_url}, each
    None when it printed none."""
    found = dict.fromkeys(_CHANNEL_FIELDS)
    for line in lines:
        if not line.startswith("{"):
            continue
        try:
            printed = json.loads(line)
        except ValueError:
            return found
        if not isinstance(printed, dict):
            return found
        for field in _CHANNEL_FIELDS:
            value = printed.get(field)
            found[field] = (value.strip() or None) if isinstance(value, str) else None
        return found
    return found


def _fresh_resolve(video_id: str, itag: Optional[str] = None, with_channel: bool = False) -> tuple:
    """Resolves `video_id` for this request alone: the player client's run, then yt-dlp's own
    client's when that gives no URL, as `_run_with_client` runs them, with each run's stderr read
    for why it found none. `itag` asks for that exact format instead of the plays' choice, and
    `with_channel` prints the uploading channel too: its name, id and handle URL.

    Returns (url, format line, channel), the channel as `_channel_of` reads it, or raises
    FreshRefused with the answer. Only the URL's ready time is kept, by the URL itself, which no
    other request holds; and the player client is never set to rest from here, since a run at
    another format says nothing of the plays'."""
    args = ["--print", _CHANNEL_PRINT] if with_channel else []
    args += [
        "-f", itag or _AUDIO_FORMAT,
        "--print", stream_info.FORMAT_PRINT,
        "--print", "%(urls)s",
        f"https://www.youtube.com/watch?v={video_id}",
    ]
    client = _client_args()
    runs = [([*client, *args], "fresh")]
    if client:
        runs.append((args, "fresh-default"))
    troubles = []
    for run_args, label in runs:
        try:
            with _run_options(poison_interactive=(label == "fresh"), video_key=video_id):
                cp = _run(run_args, timeout=15, label=label, bg=_is_bg(), capture=True)
        except RateLimited:
            raise
        except GateFull:
            raise FreshRefused(503, "busy") from None
        if cp is None:
            # A timeout, or a binary that would not start: no process ran.
            troubles.append("busy")
            continue
        rest, format_line, url = stream_info.split_run(cp.stdout)
        if cp.returncode == 0 and url:
            _url_ready_put(url, stream_info.available_at(format_line))
            return url, format_line, _channel_of(rest)
        troubles.append(_fresh_trouble(cp.stderr, itag is not None))
    status, error = _fresh_failure(troubles)
    if status == 410 and error == "video_unavailable":
        _unavailable_put(video_id)
    raise FreshRefused(status, error)


def _fresh_url(video_id: str) -> str:
    """The URL a fresh /stream sends: resolved now, at the format itag= names when it names one.
    A bad id or itag is refused before yt-dlp runs."""
    itag = request.args.get("itag", "").strip()
    if not stream_info.is_video_id(video_id):
        abort(400, "not a video id")
    if itag and not _ITAG.fullmatch(itag):
        abort(400, "itag is not a format id")
    return _fresh_resolve(video_id, itag or None)[0]


def _fresh_facts(video_id: str):
    """/facts?fresh=1: the facts of a resolve run now for this request alone, with the uploading
    channel's name, id and handle URL, and "fresh": true, which an older shim answering from its
    cache never says."""
    url, format_line, channel = _fresh_resolve(video_id, with_channel=True)
    known = stream_info.stream_facts(format_line, url)
    return jsonify(
        video_id=video_id,
        itag=known["itag"],
        size=known["size"],
        ext=known["ext"],
        abr=known["abr"],
        **stream_info.stream_length(format_line, url),
        **_loudness_fields(video_id),
        channel=channel["channel"],
        channel_id=channel["channel_id"],
        uploader_url=channel["uploader_url"],
        fresh=True,
    )


def _extra_stream_headers(meta: dict) -> dict:
    headers = {"Accept-Ranges": "bytes", "Cache-Control": "no-store"}
    seconds = meta.get("seconds")
    if seconds is not None:
        headers["X-Octo-Seconds"] = str(seconds)
        headers["X-Octo-Seconds-From"] = "listed"
    return headers


def _validate_extra_ref(video_id: str) -> None:
    if video_id.startswith("sc:"):
        if not video_id[3:].strip().isdigit():
            abort(400, "bad media ref")
        return
    if video_id.startswith("bc:t:"):
        try:
            bandcamp.validate_ref(video_id)
        except bandcamp.InvalidRef:
            abort(400, "bad media ref")
        return
    abort(400, "not a playable ref")


def _extra_facts(video_id: str):
    if not (video_id.startswith("sc:") or video_id.startswith("bc:t:")):
        abort(400, "not a playable ref")
    _validate_extra_ref(video_id)
    try:
        if video_id.startswith("sc:"):
            meta = extra_media.soundcloud_facts(video_id[3:])
        else:
            meta = extra_media.bandcamp_stream(video_id)
    except GateFull:
        raise
    except (bandcamp.InvalidRef, extra_media.InvalidRef):
        abort(400, "bad media ref")
    except Exception as e:
        log.warning("extra facts %s failed: %s", video_id, e)
        body = {"error": "no_audio_url"}
        if _in_fresh_request():
            body["fresh"] = True
        return jsonify(**body), 502
    seconds = meta.get("seconds")
    body = {"fresh": True} if _in_fresh_request() else {}
    return jsonify(
        video_id=video_id,
        itag=None,
        size=meta.get("size"),
        ext=meta.get("ext"),
        abr=meta.get("abr"),
        seconds=seconds,
        seconds_from="listed" if seconds is not None else None,
        seconds_itag=None,
        **_loudness_fields(video_id),
        **body,
    )



def _serve_extra_file(meta: dict, video_id: str):
    path = meta["path"]
    extra_media.use_file(path)
    released = False

    def release():
        nonlocal released
        if not released:
            released = True
            extra_media.release_file(path)

    try:
        try:
            size = os.path.getsize(path)
        except OSError:
            release()
            return jsonify(error="extra_file_gone"), 404
        range_header = request.headers.get("Range")
        status = 200
        content_range = None
        start, end = 0, size - 1
        if range_header:
            wanted = stream_info.parse_range(range_header)
            if wanted is None:
                release()
                return Response(b"", status=416, headers={"Content-Range": f"bytes */{size}",
                                                           **_extra_stream_headers(meta)})
            first, last = wanted
            if first is None:
                length = last or 0
                start, end = max(size - length, 0), size - 1
            else:
                start = first
                end = size - 1 if last is None else min(last, size - 1)
            if start < 0 or start >= size or end < start:
                release()
                return Response(b"", status=416, headers={"Content-Range": f"bytes */{size}",
                                                           **_extra_stream_headers(meta)})
            status = 206
            content_range = f"bytes {start}-{end}/{size}"
        length = end - start + 1 if size else 0
        content_type = "audio/mp4" if meta.get("ext") == "m4a" else "audio/mpeg"
        headers = {
            "Content-Type": content_type,
            "Content-Length": str(length),
            **_extra_stream_headers(meta),
        }
        if content_range:
            headers["Content-Range"] = content_range
        if request.method == "HEAD":
            release()
            return Response(iter(()), status=status, headers=headers)

        def generator():
            _count("active_streams", 1)
            try:
                with open(path, "rb") as audio:
                    audio.seek(start)
                    remaining = length
                    while remaining > 0:
                        chunk = audio.read(min(64 * 1024, remaining))
                        if not chunk:
                            break
                        remaining -= len(chunk)
                        yield chunk
            finally:
                _count("active_streams", -1)
                release()

        return Response(generator(), status=status, headers=headers)
    except Exception:
        release()
        raise


def _content_range_parts(value):
    if not value:
        return None
    value = value.strip()
    if not value.lower().startswith("bytes "):
        return None
    try:
        span, total = value[6:].split("/", 1)
        first, last = span.split("-", 1)
        return int(first), int(last), int(total) if total.isdigit() else None
    except (TypeError, ValueError):
        return None



def _open_bandcamp_upstream(url: str, headers: dict, video_id: str):
    try:
        return bandcamp.open_stream(
            url, headers=headers, timeout=(8, 30), stream=True, allow_redirects=False
        )
    except Exception as e:
        log.warning("bandcamp stream open failed for %s: %s", video_id, e)
        return None


def _bandcamp_page_answer(response) -> bool:
    content_type = (response.headers.get("Content-Type") or "").lower()
    return "html" in content_type or content_type.startswith("text/")


def _stream_bandcamp(video_id: str):
    _validate_extra_ref(video_id)
    try:
        meta = extra_media.bandcamp_stream(video_id)
        meta["url"] = bandcamp.check_stream_url(meta["url"])
    except GateFull:
        raise
    except (bandcamp.InvalidRef, extra_media.InvalidRef):
        abort(400, "bad media ref")
    except Exception as e:
        log.warning("bandcamp stream %s failed: %s", video_id, e)
        return jsonify(error="no_audio_url"), 502
    incoming_range = request.headers.get("Range")

    def open_upstream(meta_now, range_header):
        headers = {"Range": range_header} if range_header else {}
        return _open_bandcamp_upstream(meta_now["url"], headers, video_id)

    upstream = open_upstream(meta, incoming_range)
    if upstream is not None and (upstream.status_code in (403, 410) or _bandcamp_page_answer(upstream)):
        upstream.close()
        try:
            meta = extra_media.bandcamp_stream(video_id, refresh=True)
            meta["url"] = bandcamp.check_stream_url(meta["url"])
        except GateFull:
            raise
        except Exception as e:
            log.warning("bandcamp stream %s refresh failed: %s", video_id, e)
            return jsonify(error="no_audio_url"), 502
        upstream = open_upstream(meta, incoming_range)
    if upstream is None:
        return jsonify(error="upstream_failed"), 502
    if upstream.status_code == 416:
        total = stream_info.total_from_content_range(upstream.headers.get("Content-Range"))
        upstream.close()
        headers = {"Content-Length": "0", **_extra_stream_headers(meta)}
        if total is not None:
            headers["Content-Range"] = f"bytes */{total}"
        return Response(b"", status=416, headers=headers)
    if upstream.status_code not in (200, 206) or _bandcamp_page_answer(upstream):
        code = upstream.status_code
        upstream.close()
        log.warning("bandcamp stream upstream %s for %s", code, video_id)
        return jsonify(error="upstream_failed"), 502

    headers = {
        "Content-Type": upstream.headers.get("Content-Type", "audio/mpeg"),
        **_extra_stream_headers(meta),
    }
    for name in ("Content-Length", "Content-Range"):
        value = upstream.headers.get(name)
        if value is not None:
            headers[name] = value
    if request.method == "HEAD":
        upstream.close()
        return Response(iter(()), status=upstream.status_code, headers=headers)

    start_offset = 0
    end_offset = None
    total_size = None
    content_range = upstream.headers.get("Content-Range")
    if upstream.status_code == 206:
        parts = _content_range_parts(content_range)
        if parts is None:
            upstream.close()
            log.warning("bandcamp stream %s answered 206 without a byte range", video_id)
            return jsonify(error="upstream_failed"), 502
        start_offset, end_offset, total_size = parts
    expected = None
    content_length = upstream.headers.get("Content-Length")
    if content_length and str(content_length).isdigit():
        expected = int(content_length)

    @stream_with_context
    def generator():
        nonlocal meta, upstream
        _count("active_streams", 1)
        sent = 0
        refreshed = False
        try:
            while True:
                try:
                    for chunk in upstream.iter_content(chunk_size=64 * 1024):
                        if chunk:
                            sent += len(chunk)
                            yield chunk
                except Exception as e:
                    log.warning("bandcamp stream %s interrupted: %s", video_id, e)
                if expected is None or sent >= expected:
                    break
                if refreshed:
                    break
                refreshed = True
                try:
                    upstream.close()
                except Exception:
                    pass
                try:
                    meta = extra_media.bandcamp_stream(video_id, refresh=True)
                    meta["url"] = bandcamp.check_stream_url(meta["url"])
                    resume_at = start_offset + sent
                    if end_offset is not None:
                        resume_range = f"bytes={resume_at}-{end_offset}"
                    else:
                        resume_range = f"bytes={resume_at}-"
                    upstream = _open_bandcamp_upstream(
                        meta["url"], {"Range": resume_range}, video_id
                    )
                except Exception as e:
                    log.warning("bandcamp stream %s mid-stream refresh failed: %s", video_id, e)
                    break
                if upstream is None or upstream.status_code != 206:
                    if upstream is not None:
                        try:
                            upstream.close()
                        except Exception:
                            pass
                    log.warning("bandcamp stream %s could not resume at %d", video_id, resume_at)
                    break
                parts = _content_range_parts(upstream.headers.get("Content-Range"))
                if parts is None or parts[0] != resume_at:
                    try:
                        upstream.close()
                    except Exception:
                        pass
                    log.warning("bandcamp stream %s resumed at another offset", video_id)
                    break
        finally:
            _count("active_streams", -1)
            try:
                upstream.close()
            except Exception:
                pass

    return Response(generator(), status=upstream.status_code, headers=headers)


@app.get("/facts")
def stream_facts():
    """What /stream would send for a video: {video_id, itag, size, ext, abr}, its length
    {seconds, seconds_from, seconds_itag} and {loudness}, with {track_gain, track_peak} once it is
    known.

    Resolves the URL the way /stream does (same format, same cache, same gate) when this video
    has not been resolved yet, so a later play of it is a cache hit. A video whose size is known
    but whose stream length is not takes it from its cached URL's `dur`, with no new run.

    With fresh=1 the video is resolved anew for this request alone instead: see `_fresh_facts`.
    """
    video_id = request.args.get("id", "").strip()
    if not video_id:
        abort(400, "missing id")
    if extra_media.is_extra_ref(video_id):
        return _extra_facts(video_id)
    if not stream_info.is_video_id(video_id):
        abort(400, "not a video id")
    if _in_fresh_request():
        return _fresh_facts(video_id)
    known = _facts_get(video_id)
    if known.get("size") is None:
        if not _resolve_url(video_id, _is_bg()):
            return jsonify(error="no_audio_url"), 502
        known = _facts_get(video_id)
    elif known.get("seconds_from") != "stream":
        length = stream_info.stream_length(None, _url_cache_get(video_id))
        if length["seconds"] is not None:
            _facts_put(video_id, length)
            known = _facts_get(video_id)
    return jsonify(
        video_id=video_id,
        itag=known.get("itag"),
        size=known.get("size"),
        ext=known.get("ext"),
        abr=known.get("abr"),
        **_length_fields(known),
        **_loudness_fields(video_id),
    )


@app.get("/stream")
def stream():
    video_id = request.args.get("id", "").strip()
    if not video_id:
        abort(400, "missing id")
    if extra_media.is_extra_ref(video_id):
        if video_id.startswith("sc:"):
            _validate_extra_ref(video_id)
            try:
                meta = extra_media.soundcloud_file(video_id[3:], background=bool(_is_bg()))
            except GateFull:
                raise
            except (extra_media.InvalidRef, bandcamp.InvalidRef):
                abort(400, "bad media ref")
            except Exception as e:
                log.warning("soundcloud stream %s failed: %s", video_id, e)
                return jsonify(error="no_audio_url"), 502
            return _serve_extra_file(meta, video_id)
        if video_id.startswith("bc:t:"):
            return _stream_bandcamp(video_id)
        abort(400, "not a playable ref")
    t_enter = time.monotonic()

    # Work nobody waits on (bg=1, such as Octo's library check) resolves in the background
    # lane, so a play never queues behind it.
    bg = _is_bg()
    url = _resolve_url(video_id, bg)
    if not url:
        return jsonify(error="no_audio_url"), 502

    # Forward the caller's Range header to googlevideo, which supports byte
    # ranges natively. iOS Subsonic clients (Arpeggi, Narjo) probe with
    # `Range: bytes=0-1` first and refuse to play if the server can't satisfy
    # range requests on an audio/mp4 container — without this passthrough they
    # silently drop the song from the queue. Browsers and Feishin don't care
    # about Range for short clips, hence why those clients worked anyway.
    #
    # A caller that sends NO Range at all still needs one synthesized upstream:
    # googlevideo serves a plain unranged GET at ~30KB/s (a whole song's worth
    # of trickle) but the exact same bytes at multiple MB/s the instant the
    # request carries any Range header, even a fully open-ended "bytes=0-".
    # Measured 2026-09-08: unranged GET of a 3.6MB track topped out at 32KB/s
    # and never finished in 60s; "Range: bytes=0-" pulled the whole file in
    # 1.1s. Since the caller never asked for a partial response here, we
    # translate upstream's 206 back to a plain 200 below so this stays
    # invisible to clients that did not request a range themselves.
    #
    # The full speed holds only for a range that spans at most 10 MiB. A wider
    # one (the rest of any song over about ten minutes) trickles at about 33 KB/s
    # after a 2 s wait (measured 2026-10-21), so it is asked for in pieces and the
    # pieces go back as one answer: see `_pieced_answer`.
    upstream_headers = {}
    incoming_range = request.headers.get("Range")
    synthesized_range = not incoming_range
    wanted = (0, None) if synthesized_range else stream_info.parse_range(incoming_range)
    pieced = _is_pieced(wanted)
    if pieced:
        upstream_headers["Range"] = f"bytes={wanted[0]}-{_piece_end(wanted[0], wanted[1])}"
    else:
        upstream_headers["Range"] = incoming_range if incoming_range else "bytes=0-"
    if _UPSTREAM_UA:
        upstream_headers["User-Agent"] = _UPSTREAM_UA

    upstream = _open_upstream(url, upstream_headers, video_id)
    # A signed googlevideo URL can expire between resolve and play (long or
    # paused song, or a stale cache entry). Expiry shows up as 403/410. Evict
    # the bad entry, re-resolve once, and retry before surfacing a failure, so
    # one stale URL does not fail every play of this id for the cache TTL.
    if upstream is not None and upstream.status_code in (403, 410):
        # Google states the reason in the body and headers. Closing without
        # reading them threw away the only direct evidence of why a play failed,
        # which cost a long debugging session on 2026-08-14. Bounded read: a
        # refusal body is small, and we are about to discard the response.
        try:
            detail = upstream.raw.read(512, decode_content=True) or b""
        except Exception:
            detail = b""
        log.warning(
            "stream %s: upstream %d headers=%s body=%r",
            video_id, upstream.status_code, dict(upstream.headers), detail[:200],
        )
        upstream.close()
        _url_cache_evict_if(video_id, url)
        url = _resolve_url(video_id, bg)
        upstream = _open_upstream(url, upstream_headers, video_id) if url else None
        # If the active player client's signed URL was refused twice (for example visionos
        # handed out a googlevideo URL that 403s on fetch), try yt-dlp's own default client
        # once before blaming the cache or binary, and rest the player client if that works.
        if (
            upstream is not None
            and upstream.status_code in (403, 410)
            and not _in_fresh_request()
            and bool(_client_args())
        ):
            upstream.close()
            _url_cache_evict_if(video_id, url)
            with _run_options(poison_interactive=False, video_key=video_id):
                fb_out = _run(
                    [
                        "-f", _AUDIO_FORMAT,
                        "--print", stream_info.FORMAT_PRINT,
                        "--print", "%(urls)s",
                        f"https://www.youtube.com/watch?v={video_id}",
                    ],
                    timeout=15,
                    label="resolve-403-default",
                    bg=bg,
                )
            fb_format_line, fb_url = (None, None)
            if fb_out:
                _, fb_format_line, fb_url = stream_info.split_run(fb_out)
            if fb_url:
                _url_ready_put(fb_url, stream_info.available_at(fb_format_line))
            fb_upstream = _open_upstream(fb_url, upstream_headers, video_id) if fb_url else None
            if fb_upstream is not None and fb_upstream.status_code in (200, 206):
                _rest_player_client(
                    f"stream {video_id}: {_PLAYER_CLIENT} URL returned 403/410 while default client succeeded"
                )
                _keep_url(video_id, fb_format_line, fb_url)
                url = fb_url
                upstream = fb_upstream
            elif fb_upstream is not None and fb_upstream.status_code == 416 and fb_url:
                url = fb_url
                upstream = fb_upstream
            else:
                upstream = fb_upstream
        # A freshly resolved URL that is refused again is not an expiry; the
        # most common remaining cause is a stale cached player. A fresh request
        # is Octo proving one video in the background: its refusal is that
        # video's answer, never a reason to purge the plays' cache or update.
        if (
            upstream is not None
            and upstream.status_code in (403, 410)
            and not _in_fresh_request()
        ):
            _purge_ytdlp_cache(video_id)
            # Last rung: a refusal that outlives a fresh URL and a purged cache
            # points at the binary, not at this play. Only retry when the update
            # actually moved the version, so a healthy shim never pays for it.
            if _maybe_self_update(f"stream {video_id}: 403 survived a cache purge"):
                upstream.close()
                _url_cache_evict_if(video_id, url)
                url = _resolve_url(video_id, bg)
                upstream = _open_upstream(url, upstream_headers, video_id) if url else None

    # A range past the end is the caller's mistake, not an upstream failure: pass the 416 and
    # its `bytes */<size>` back, which is how a player probing the end learns the length.
    if upstream is not None and upstream.status_code == 416:
        total = stream_info.total_from_content_range(upstream.headers.get("Content-Range"))
        upstream.close()
        if total is not None:
            _facts_put(video_id, {"size": total})
        headers = {"Accept-Ranges": "bytes", "Cache-Control": "no-store", "Content-Length": "0",
                   **_length_headers(video_id, url)}
        if total is not None:
            headers["Content-Range"] = f"bytes */{total}"
        return Response(b"", status=416, headers=headers)

    if upstream is None or upstream.status_code not in (200, 206):
        code = upstream.status_code if upstream is not None else "n/a"
        if upstream is not None:
            upstream.close()
        log.warning("stream upstream %s for %s", code, video_id)
        return jsonify(error="upstream_failed"), 502

    # A play from the first byte (not a seek) is when a video's loudness is worth measuring.
    if not incoming_range or incoming_range.replace(" ", "").lower().startswith("bytes=0-"):
        _queue_play_loudness(video_id)

    content_range = upstream.headers.get("Content-Range")
    total = stream_info.total_from_content_range(content_range)
    if (
        pieced
        and upstream.status_code == 206
        and total is not None
        and stream_info.range_end(content_range) is not None
    ):
        return _pieced_answer(
            video_id, url, upstream_headers, upstream, wanted, total, synthesized_range, t_enter, bg
        )
    if pieced:
        # The piece came back with no Content-Range to go on from: the range goes up as it came.
        upstream.close()
        upstream_headers["Range"] = incoming_range if incoming_range else "bytes=0-"
        upstream = _open_upstream(url, upstream_headers, video_id)
        if upstream is None or upstream.status_code not in (200, 206):
            code = upstream.status_code if upstream is not None else "n/a"
            if upstream is not None:
                upstream.close()
            log.warning("stream upstream %s for %s", code, video_id)
            return jsonify(error="upstream_failed"), 502

    @stream_with_context
    def generator():
        first = True
        _count("active_streams", 1)
        try:
            for chunk in upstream.iter_content(chunk_size=64 * 1024):
                if chunk:
                    if first:
                        log.info("stream %s ttfb_ms=%.0f status=%d",
                                 video_id, (time.monotonic() - t_enter) * 1000.0,
                                 upstream.status_code)
                        first = False
                    yield chunk
        finally:
            _count("active_streams", -1)
            try:
                upstream.close()
            except Exception:
                pass

    # Reflect upstream's status (200 for full body, 206 for partial). Forward
    # the metadata that AVPlayer / Subsonic clients need to seek correctly.
    #
    # A synthesized Range (see above) makes upstream answer 206 to a request
    # the caller never made as partial. Report 200 to the caller instead and
    # drop Content-Range: upstream's Content-Length already equals the full
    # size here since the synthesized range always starts at byte 0.
    # The bytes themselves are the last word on the size: the total of a partial answer, or
    # the whole body of one that starts at the first byte.
    played_size = stream_info.total_from_content_range(upstream.headers.get("Content-Range"))
    if played_size is None and upstream.status_code == 200:
        played_size = stream_info.total_from_content_range(f"/{upstream.headers.get('Content-Length', '')}")
    if played_size is not None:
        _facts_put(video_id, {"size": played_size})

    response_status = upstream.status_code
    headers = {
        "Content-Type": upstream.headers.get("Content-Type", "audio/mp4"),
        "Accept-Ranges": "bytes",
        "Cache-Control": "no-store",
        **_length_headers(video_id, url),
    }
    skip_headers = {"Content-Range"} if synthesized_range and upstream.status_code == 206 else set()
    if synthesized_range and upstream.status_code == 206:
        response_status = 200
    for h in ("Content-Length", "Content-Range"):
        if h in skip_headers:
            continue
        v = upstream.headers.get(h)
        if v is not None:
            headers[h] = v
    if request.method == "HEAD":
        upstream.close()
        return Response(iter(()), headers=headers, status=response_status)
    return Response(generator(), headers=headers, status=response_status)


# Who asks: Octo's own key for one listener on one player, letters, digits and . _ : - only.
_CALLER = re.compile(r"[A-Za-z0-9_.:-]{1,128}")


@app.get("/loudness/set")
def loudness_set():
    """Asks for up to three videos' loudness in one class: `play`, `next` (which replaces every
    `next` ask the caller held, an empty ids dropping them) or `list`. Answers {"queued": [...],
    "known": {video: {track_gain, track_peak}}, "failed": [...]} for the videos asked; a video in
    none of them found no room in the queue. 400 for a bad class, caller or id, or more than three."""
    cls = request.args.get("class", "").strip()
    if cls not in loudness_info.CLASSES:
        abort(400, "class must be play, next or list")
    caller = request.args.get("caller", "").strip()
    if (caller or cls == "next") and not _CALLER.fullmatch(caller):
        abort(400, "caller is not a caller key")
    ids = [v.strip() for v in request.args.get("ids", "").split(",") if v.strip()]
    if any(not stream_info.is_video_id(v) for v in ids):
        abort(400, "not a video id")
    if len(ids) > loudness_info.NEXT_PER_CALLER:
        abort(400, "at most three ids")
    answer = _LOUDNESS.set_asks(caller, cls, ids)
    if answer["queued"]:
        _start_loudness_worker()
    return jsonify(answer)


@app.get("/loudness/done")
def loudness_done():
    """The completions after `after` (measurements that ended, asks that were dropped), each
    {seq, video, state: known|failed|dropped, track_gain, track_peak}, under {"boot", "seq",
    "pending", "done", "restarted", "lost"}. Answers at once when there are any, when `boot` is
    not this shim's (restarted), when `after` is older than the shim keeps (lost) or when nothing
    is queued or measured (pending 0); otherwise holds the request until the next one lands. 503
    while the shim stops."""
    boot = request.args.get("boot", "").strip()
    after = request.args.get("after", "0").strip() or "0"
    if not after.isdigit():
        abort(400, "after is not a sequence number")
    answer = _LOUDNESS.wait_done(boot, int(after))
    if answer is None:
        return jsonify(error="stopping"), 503
    return jsonify(answer)


# What /download writes for each format= it takes: yt-dlp's format selector, its arguments, and
# the extensions the file may land with. "opus" and "m4a" extract YouTube's own stream and keep
# its codec (yt-dlp's -x copies a codec it is not asked to change), so the audio is never
# re-encoded; when a video lacks the asked stream, the other one is kept as it comes. "mp3"
# encodes YouTube's best audio with LAME at V0 and embeds the thumbnail.
_DOWNLOAD_FORMATS = {
    "opus": {
        "select": "251/bestaudio[acodec=opus]/140/bestaudio[ext=m4a]",
        "args": [],
        "exts": (".opus", ".m4a"),
    },
    "m4a": {
        "select": "140/bestaudio[ext=m4a]/251/bestaudio[acodec=opus]",
        "args": [],
        "exts": (".m4a", ".opus"),
    },
    "mp3": {
        "select": "251/bestaudio[acodec=opus]/140/bestaudio",
        "args": [
            "--audio-format", "mp3",
            "--audio-quality", "0",
            "--embed-thumbnail",
            "--convert-thumbnails", "jpg",
        ],
        "exts": (".mp3",),
    },
}

# The format a /download without format= writes, as every Octo before the choice asked for.
_DOWNLOAD_DEFAULT_FORMAT = "mp3"


def _download_args(fmt: str, full_dest: str, video_id: str) -> list:
    """yt-dlp's arguments for one /download in `fmt`, one of _DOWNLOAD_FORMATS."""
    spec = _DOWNLOAD_FORMATS[fmt]
    return [
        "-x",
        "-f", spec["select"],
        *spec["args"],
        "--embed-metadata",
        *dlprogress.ARGS,
        "-o", f"{full_dest}.%(ext)s",
        f"https://www.youtube.com/watch?v={video_id}",
    ]


def _landed(full_dest: str, fmt: str) -> Optional[str]:
    """The file a /download in `fmt` wrote for `full_dest`, or None when it wrote none."""
    for ext in _DOWNLOAD_FORMATS[fmt]["exts"]:
        path = full_dest + ext
        if os.path.exists(path):
            return path
    return None


@app.get("/download/progress")
def download_progress():
    """How far the /download of <dest> (the dest it was started with) has got:
    {"fraction": 0..1}, or {"fraction": null} before yt-dlp's first progress line or when no
    such download is running. An Octo older than this route gets a 404 and stops asking."""
    dest = request.args.get("dest", "").strip()
    if not dest:
        abort(400, "missing dest")
    with _DOWNLOAD_PROGRESS_LOCK:
        fraction = _DOWNLOAD_PROGRESS.get(dest)
    return jsonify(fraction=fraction)


def _finish_download(full_dest: str, path: str, artist: str, title: str, video_id: str):
    if artist or title:
        tagged = f"{full_dest}.tagged{os.path.splitext(path)[1]}"
        meta = []
        if artist:
            meta += ["-metadata", f"artist={artist}", "-metadata", f"album_artist={artist}"]
        if title:
            meta += ["-metadata", f"title={title}"]
        try:
            rc = subprocess.run(
                ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y",
                 "-i", path, "-map", "0", "-map_metadata", "0", "-codec", "copy",
                 *meta, tagged],
                timeout=60, check=False,
            ).returncode
            if rc == 0 and os.path.exists(tagged):
                os.replace(tagged, path)
            elif os.path.exists(tagged):
                os.remove(tagged)
        except Exception as e:
            log.warning("retag failed for %s: %s", video_id, e)
    log.info("downloaded %s -> %s", video_id, path)
    return jsonify(path=path)


@app.get("/download")
def download():
    """Download a YouTube video's audio, tagged, to <dest>.<ext>.

    GET /download?id=<videoId>&dest=<path_no_ext>[&format=opus|m4a|mp3][&artist=<a>&title=<t>]
    format=opus (YouTube's Opus as it comes, <dest>.opus) and format=m4a (YouTube's AAC as it
    comes, <dest>.m4a) never re-encode; format=mp3 (the default) encodes <dest>.mp3.
    Returns {"path": "<dest>.<ext>"} on success.
    """
    video_id = request.args.get("id", "").strip()
    dest = request.args.get("dest", "").strip()
    artist = request.args.get("artist", "").strip()
    title = request.args.get("title", "").strip()
    fmt = (request.args.get("format", "") or _DOWNLOAD_DEFAULT_FORMAT).strip().lower()
    if not video_id or not dest:
        abort(400, "missing id or dest")
    if fmt not in _DOWNLOAD_FORMATS:
        abort(400, "format is not opus, m4a or mp3")

    # Confine writes to the shared music root.
    full_dest = os.path.realpath(dest)
    if not full_dest.startswith(_DOWNLOAD_ROOT + os.sep):
        abort(400, "dest outside download root")
    os.makedirs(os.path.dirname(full_dest) or ".", exist_ok=True)

    if extra_media.is_extra_ref(video_id):
        _validate_extra_ref(video_id)
        try:
            path = extra_media.download(video_id, full_dest, fmt)
        except GateFull:
            raise
        except Exception as e:
            log.warning("extra download %s failed: %s", video_id, e)
            path = None
        if path is None:
            return jsonify(error="download_failed", expected=full_dest + _DOWNLOAD_FORMATS[fmt]["exts"][0]), 502
        return _finish_download(full_dest, path, artist, title, video_id)

    ytdlp_args = _download_args(fmt, full_dest, video_id)

    def _sweep_partials() -> None:
        for ext in (".jpg", ".webp", ".png", ".mp3", ".opus", ".m4a", ".webm"):
            leftover = full_dest + ext
            if os.path.exists(leftover):
                try:
                    os.remove(leftover)
                except OSError:
                    pass

    def _attempt():
        # Background on purpose, regardless of what triggered it: this holds its
        # slot for up to five minutes, and a single star-triggered download must
        # never be able to sit in a slot a play is waiting for.
        def sink(fraction):
            with _DOWNLOAD_PROGRESS_LOCK:
                _DOWNLOAD_PROGRESS[dest] = fraction

        # Each attempt starts its ring over: a retry's yt-dlp counts from nothing again.
        sink(0.0)
        _PROGRESS_SINK.on = sink
        try:
            return _run(ytdlp_args, timeout=300, label="download", bg=True, capture=True)
        except RateLimited:
            _sweep_partials()
            raise
        except GateFull:
            return None
        finally:
            _PROGRESS_SINK.on = None
            with _DOWNLOAD_PROGRESS_LOCK:
                _DOWNLOAD_PROGRESS.pop(dest, None)

    cp = _attempt()
    path = _landed(full_dest, fmt)
    if cp is None or cp.returncode != 0 or path is None:
        # Downloads can be the only thing exercising YouTube on an instance with
        # DownloadSource=YouTube, so this path needs its own rung of the ladder
        # rather than waiting for a play to notice the binary went stale. Gated
        # on a 403 in stderr so an unavailable or private video never triggers a
        # binary fetch.
        stderr = (cp.stderr if cp is not None else "") or ""
        if "403" in stderr and _maybe_self_update("download: yt-dlp refused with 403"):
            _sweep_partials()
            cp = _attempt()
            path = _landed(full_dest, fmt)

    if cp is None or cp.returncode != 0 or path is None:
        _sweep_partials()
        return jsonify(error="download_failed", expected=full_dest + _DOWNLOAD_FORMATS[fmt]["exts"][0]), 502

    return _finish_download(full_dest, path, artist, title, video_id)


# Runs under gunicorn too, where __main__ never fires. Seeding must happen
# before anything executes the binary. The version goes in the log because a
# stale yt-dlp still answers /health with ok:true and still resolves metadata,
# so "which version is this" needs to be answerable without docker exec.
# The zip's hash is read once seeding is done and before the unpack job starts; the shim runs
# the zip until that job has a copy ready.
_seed_writable_ytdlp()
_live_zip_hash = ytdlp_unpack.zip_hash(YTDLP)
_note_ytdlp_version(_ytdlp_version())
log.info("yt-dlp %s at %s", _YTDLP_VERSION or "unknown", YTDLP)
_ensure_unpack_started()


def _answer_stopping_on_sigterm() -> None:
    """When the process is told to stop, held /loudness/done requests answer 503 and the
    loudness worker ends; then the handler that was there before (gunicorn's graceful stop, or
    Python's own) runs as it would have."""
    if threading.current_thread() is not threading.main_thread():
        return
    try:
        previous = signal.getsignal(signal.SIGTERM)
    except (AttributeError, ValueError):
        return

    def on_term(signum, frame):
        # The queue's lock is taken on a thread of its own, never inside the handler.
        threading.Thread(target=_LOUDNESS.close, name="loudness-stop", daemon=True).start()
        if callable(previous):
            previous(signum, frame)
        elif previous == signal.SIG_DFL:
            signal.signal(signum, signal.SIG_DFL)
            os.kill(os.getpid(), signum)

    try:
        signal.signal(signal.SIGTERM, on_term)
    except (OSError, ValueError):
        pass


_answer_stopping_on_sigterm()


if __name__ == "__main__":
    log.info("yt-dlp-shim listening on :%d using %s", PORT, YTDLP)
    app.run(host="0.0.0.0", port=PORT, threaded=True)
