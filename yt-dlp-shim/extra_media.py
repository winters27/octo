"""Streaming and download support for SoundCloud and Bandcamp media refs."""
import collections
import glob
import os
import subprocess
import threading

import bandcamp
import soundcloud
from facts import total_from_content_range

CACHE_DIR = os.environ.get("EXTRA_MEDIA_CACHE_DIR", "/tmp/octo-shim-media")
_META_LIMIT = 256
_SC_CACHE_FILES = 200
_DOWNLOAD_MAX = 200 * 1024 * 1024

_lock = threading.Lock()
_LOCK_STRIPES = [threading.Lock() for _ in range(64)]
_sc_meta: "collections.OrderedDict[str, dict]" = collections.OrderedDict()
_bc_meta: "collections.OrderedDict[str, dict]" = collections.OrderedDict()


class ExtraMediaError(Exception):
    pass


class InvalidRef(ExtraMediaError):
    pass


class ExpiredStream(Exception):
    pass


def reset_cache() -> None:
    with _lock:
        _sc_meta.clear()
        _bc_meta.clear()


def is_extra_ref(media_id: str) -> bool:
    return media_id.startswith("sc:") or media_id.startswith("bc:")


def _ref_lock(key: str) -> threading.Lock:
    return _LOCK_STRIPES[hash(key) % len(_LOCK_STRIPES)]


def _meta_get(cache, key: str):
    with _lock:
        hit = cache.get(key)
        if hit is not None:
            cache.move_to_end(key)
        return hit


def _meta_put(cache, key: str, value: dict) -> None:
    with _lock:
        cache[key] = value
        cache.move_to_end(key)
        while len(cache) > _META_LIMIT:
            cache.popitem(last=False)


def _run_ytdlp(args: list, timeout: int, label: str, background: bool = True):
    import app as shim
    return shim._run(
        args, timeout=timeout, label=label, bg=background, capture=True, youtube=False
    )


def _download_bytes(url: str) -> bytes:
    import app as shim
    url = bandcamp.check_stream_url(url)
    response = shim._SESSION.get(url, timeout=(8, 30), stream=True, allow_redirects=False)
    try:
        if response.status_code in (403, 410):
            raise ExpiredStream(f"stream answered {response.status_code}")
        if response.status_code not in (200, 206):
            raise ExtraMediaError(f"stream answered {response.status_code}")
        content_type = (response.headers.get("Content-Type") or "").lower()
        if "html" in content_type or content_type.startswith("text/"):
            raise ExtraMediaError("stream returned a page instead of audio")
        chunks = []
        total = 0
        for chunk in response.iter_content(chunk_size=64 * 1024):
            if not chunk:
                continue
            total += len(chunk)
            if total > _DOWNLOAD_MAX:
                raise ExtraMediaError("stream is too large")
            chunks.append(chunk)
        data = b"".join(chunks)
        if not data:
            raise ExtraMediaError("stream returned no audio")
        return data
    finally:
        try:
            response.close()
        except Exception:
            pass


def _probe_size(url: str):
    import app as shim
    try:
        url = bandcamp.check_stream_url(url)
        response = shim._SESSION.get(
            url, headers={"Range": "bytes=0-0"}, stream=True, timeout=(8, 30), allow_redirects=False
        )
    except Exception:
        return None
    try:
        if response.status_code not in (200, 206):
            return None
        content_type = (response.headers.get("Content-Type") or "").lower()
        if "html" in content_type or content_type.startswith("text/"):
            return None
        total = total_from_content_range(response.headers.get("Content-Range"))
        if total is None and response.status_code == 200:
            try:
                total = int(response.headers.get("Content-Length", ""))
            except (TypeError, ValueError):
                total = None
        return total
    finally:
        try:
            response.close()
        except Exception:
            pass


def _clean_temp(pattern: str) -> None:
    for path in glob.glob(pattern):
        try:
            os.remove(path)
        except OSError:
            pass


def _audio_bitrate(path: str) -> int:
    try:
        cp = subprocess.run(
            ["ffprobe", "-v", "error", "-select_streams", "a:0", "-show_entries",
             "stream=bit_rate", "-of", "default=nw=1:nk=1", path],
            capture_output=True, text=True, timeout=15, check=False,
        )
        lines = (cp.stdout or "").strip().splitlines()
        if cp.returncode == 0 and lines:
            return max(1, round(int(lines[0].strip()) / 1000))
    except (OSError, subprocess.TimeoutExpired, ValueError):
        pass
    return 160


def _prune_soundcloud_cache(keep: str) -> None:
    files = []
    for path in glob.glob(os.path.join(CACHE_DIR, "sc-*.m4a")):
        try:
            files.append((os.path.getmtime(path), path))
        except OSError:
            continue
    if len(files) <= _SC_CACHE_FILES:
        return
    files.sort()
    for _, path in files[: len(files) - _SC_CACHE_FILES]:
        if path == keep:
            continue
        try:
            os.remove(path)
        except OSError:
            pass


def soundcloud_file(track_id: str, background: bool = True) -> dict:
    track_id = str(track_id).strip()
    if not track_id.isdigit():
        raise InvalidRef("bad SoundCloud track id")
    os.makedirs(CACHE_DIR, exist_ok=True)
    target = os.path.join(CACHE_DIR, f"sc-{track_id}.m4a")
    with _ref_lock(f"sc:{track_id}"):
        if os.path.exists(target):
            cached = _meta_get(_sc_meta, track_id)
            if cached is not None:
                return dict(cached)
            seconds = None
            try:
                seconds = soundcloud.track(track_id).get("durationSeconds")
            except Exception:
                pass
            result = {
                "path": target,
                "size": os.path.getsize(target),
                "seconds": seconds,
                "ext": "m4a",
                "abr": _audio_bitrate(target),
            }
            _meta_put(_sc_meta, track_id, dict(result))
            return result
        track = soundcloud.track(track_id)
        url = (track.get("url") or "").strip()
        if not url:
            raise ExtraMediaError("SoundCloud track has no URL")
        seconds = track.get("durationSeconds")
        pattern = os.path.join(CACHE_DIR, f"sc-{track_id}-tmp.%(ext)s")
        cp = _run_ytdlp(
            ["-f", "hls_aac_160k/hls_aac_96k/bestaudio", "--no-playlist", "-o", pattern, url],
            timeout=300,
            label="soundcloud",
            background=background,
        )
        if cp is None or cp.returncode != 0:
            _clean_temp(pattern.replace("%(ext)s", "*"))
            raise ExtraMediaError("SoundCloud audio download failed")
        files = [p for p in glob.glob(pattern.replace("%(ext)s", "*")) if os.path.isfile(p)]
        if not files:
            raise ExtraMediaError("SoundCloud audio file landed nowhere")
        source = files[0]
        if not source.endswith(".m4a"):
            converted = os.path.join(CACHE_DIR, f"sc-{track_id}-conv.m4a")
            try:
                rc = subprocess.run(
                    ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", source,
                     "-vn", "-c:a", "copy", converted],
                    timeout=120, check=False,
                ).returncode
            except (OSError, subprocess.TimeoutExpired):
                rc = 1
            if rc != 0 or not os.path.exists(converted):
                _clean_temp(pattern.replace("%(ext)s", "*"))
                try:
                    os.remove(converted)
                except OSError:
                    pass
                raise ExtraMediaError("SoundCloud audio could not be packaged as m4a")
            os.replace(converted, target)
            try:
                os.remove(source)
            except OSError:
                pass
        else:
            os.replace(source, target)
        _clean_temp(pattern.replace("%(ext)s", "*"))
        _prune_soundcloud_cache(target)
        result = {
            "path": target,
            "size": os.path.getsize(target),
            "seconds": seconds,
            "ext": "m4a",
            "abr": _audio_bitrate(target),
        }
        _meta_put(_sc_meta, track_id, dict(result))
        return result


def bandcamp_stream(media_ref: str, refresh: bool = False) -> dict:
    try:
        kind = bandcamp.validate_ref(media_ref)
    except bandcamp.InvalidRef as e:
        raise InvalidRef("bad Bandcamp ref") from e
    if kind != "t":
        raise InvalidRef("not a Bandcamp track ref")
    cached = None if refresh else _meta_get(_bc_meta, media_ref)
    if cached is not None:
        return dict(cached)
    import app as shim
    background = bool(shim._is_bg()) if shim.has_request_context() else False
    gate = shim._BC_BG_GATE if background else shim._BC_GATE
    taken = (
        gate.acquire(blocking=False)
        if background
        else gate.acquire(timeout=shim._BC_GATE_WAIT)
    )
    if not taken:
        raise shim.GateFull()
    try:
        track = bandcamp.track(media_ref, refresh=refresh)
    finally:
        gate.release()
    url = (track.get("streamUrl") or "").strip()
    if not url:
        raise ExtraMediaError("Bandcamp track has no stream URL")
    url = bandcamp.check_stream_url(url)
    result = {
        "url": url,
        "size": _probe_size(url),
        "seconds": track.get("durationSeconds"),
        "ext": "mp3",
        "abr": 128,
    }
    _meta_put(_bc_meta, media_ref, dict(result))
    return result


def _convert_with_ffmpeg(source: str, full_dest: str, fmt: str) -> str | None:
    ext = {"m4a": ".m4a", "mp3": ".mp3", "opus": ".opus"}[fmt]
    target = full_dest + ext
    if fmt == "m4a":
        args = ["-vn", "-c:a", "aac", "-b:a", "160k"]
    elif fmt == "mp3":
        args = ["-vn", "-c:a", "libmp3lame", "-q:a", "0"]
    else:
        args = ["-vn", "-c:a", "libopus", "-b:a", "160k"]
    try:
        rc = subprocess.run(
            ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", source, *args, target],
            timeout=180, check=False,
        ).returncode
    except (OSError, subprocess.TimeoutExpired):
        return None
    if rc != 0 or not os.path.exists(target):
        return None
    return target


def download(media_id: str, full_dest: str, fmt: str) -> str | None:
    if media_id.startswith("sc:"):
        track_id = media_id[3:].strip()
        if not track_id.isdigit():
            raise InvalidRef("bad SoundCloud track id")
        track = soundcloud.track(track_id)
        url = (track.get("url") or "").strip()
        if not url:
            return None
        pattern = full_dest + ".source.%(ext)s"
        cp = _run_ytdlp(
            ["-f", "hls_aac_160k/hls_aac_96k/bestaudio", "--no-playlist", "-o", pattern, url],
            timeout=300,
            label="download",
        )
        files = [p for p in glob.glob(full_dest + ".source.*") if os.path.isfile(p)]
        if cp is None or cp.returncode != 0 or not files:
            _clean_temp(full_dest + ".source.*")
            return None
        source = files[0]
        target = full_dest + {"m4a": ".m4a", "mp3": ".mp3", "opus": ".opus"}[fmt]
        if fmt == "m4a" and source.endswith(".m4a"):
            os.replace(source, target)
            _clean_temp(full_dest + ".source.*")
            return target
        converted = _convert_with_ffmpeg(source, full_dest, fmt)
        _clean_temp(full_dest + ".source.*")
        return converted
    if media_id.startswith("bc:t:"):
        try:
            meta = bandcamp_stream(media_id)
            try:
                data = _download_bytes(meta["url"])
            except ExpiredStream:
                meta = bandcamp_stream(media_id, refresh=True)
                data = _download_bytes(meta["url"])
        except Exception as e:
            import app as shim
            if isinstance(e, shim.GateFull):
                raise
            return None
        source = full_dest + ".source.mp3"
        with open(source, "wb") as out:
            out.write(data)
        target = full_dest + {"m4a": ".m4a", "mp3": ".mp3", "opus": ".opus"}[fmt]
        if fmt == "mp3":
            os.replace(source, target)
            return target
        converted = _convert_with_ffmpeg(source, full_dest, fmt)
        try:
            os.remove(source)
        except OSError:
            pass
        return converted
    return None
