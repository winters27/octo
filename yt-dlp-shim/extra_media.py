"""Streaming and download support for SoundCloud and Bandcamp media refs."""
import glob
import os
import subprocess
import threading

import bandcamp
import soundcloud
from facts import total_from_content_range

CACHE_DIR = os.environ.get("EXTRA_MEDIA_CACHE_DIR", "/tmp/octo-shim-media")

_lock = threading.Lock()
_locks = {}
_sc_meta = {}
_bc_meta = {}


class ExtraMediaError(Exception):
    pass


def reset_cache() -> None:
    with _lock:
        _locks.clear()
        _sc_meta.clear()
        _bc_meta.clear()


def is_extra_ref(media_id: str) -> bool:
    return media_id.startswith("sc:") or media_id.startswith("bc:")


def _ref_lock(key: str) -> threading.Lock:
    with _lock:
        lock = _locks.get(key)
        if lock is None:
            lock = _locks[key] = threading.Lock()
        return lock


def _run_ytdlp(args: list, timeout: int, label: str):
    import app as shim
    return shim._run(args, timeout=timeout, label=label, bg=True, capture=True)


def _download_bytes(url: str) -> bytes:
    import app as shim
    response = shim._SESSION.get(url, timeout=(8, 30))
    response.raise_for_status()
    return response.content


def _probe_size(url: str):
    import app as shim
    try:
        response = shim._SESSION.get(url, headers={"Range": "bytes=0-0"}, stream=True, timeout=(8, 30))
    except Exception:
        return None
    try:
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


def soundcloud_file(track_id: str) -> dict:
    track_id = str(track_id).strip()
    if not track_id:
        raise ExtraMediaError("missing SoundCloud track id")
    os.makedirs(CACHE_DIR, exist_ok=True)
    target = os.path.join(CACHE_DIR, f"sc-{track_id}.m4a")
    with _ref_lock(f"sc:{track_id}"):
        if os.path.exists(target):
            with _lock:
                cached = _sc_meta.get(track_id)
            if cached is not None:
                return dict(cached)
            track = soundcloud.track(track_id)
            result = {
                "path": target,
                "size": os.path.getsize(target),
                "seconds": track.get("durationSeconds"),
                "ext": "m4a",
                "abr": 160,
            }
            with _lock:
                _sc_meta[track_id] = dict(result)
            return result
        meta = _sc_meta.get(track_id)
        if meta is None:
            track = soundcloud.track(track_id)
            url = (track.get("url") or "").strip()
            if not url:
                raise ExtraMediaError("SoundCloud track has no URL")
            meta = {"seconds": track.get("durationSeconds")}
            pattern = os.path.join(CACHE_DIR, f"sc-{track_id}-tmp.%(ext)s")
            cp = _run_ytdlp(
                ["-f", "hls_aac_160k/hls_aac_96k/bestaudio", "--no-playlist", "-o", pattern, url],
                timeout=300,
                label="soundcloud",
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
                rc = subprocess.run(
                    ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", source,
                     "-vn", "-c:a", "copy", converted],
                    timeout=120, check=False,
                ).returncode
                if rc != 0 or not os.path.exists(converted):
                    raise ExtraMediaError("SoundCloud audio could not be packaged as m4a")
                os.replace(converted, target)
                try:
                    os.remove(source)
                except OSError:
                    pass
            else:
                os.replace(source, target)
            _clean_temp(pattern.replace("%(ext)s", "*"))
        result = {
            "path": target,
            "size": os.path.getsize(target),
            "seconds": meta.get("seconds"),
            "ext": "m4a",
            "abr": 160,
        }
        with _lock:
            _sc_meta[track_id] = dict(result)
        return result


def bandcamp_stream(media_ref: str, refresh: bool = False) -> dict:
    if not media_ref.startswith("bc:t:"):
        raise ExtraMediaError("not a Bandcamp track ref")
    with _lock:
        cached = None if refresh else _bc_meta.get(media_ref)
    if cached is not None:
        return dict(cached)
    track = bandcamp.track(media_ref, refresh=refresh)
    url = (track.get("streamUrl") or "").strip()
    if not url:
        raise ExtraMediaError("Bandcamp track has no stream URL")
    result = {
        "url": url,
        "size": _probe_size(url),
        "seconds": track.get("durationSeconds"),
        "ext": "mp3",
        "abr": 128,
    }
    with _lock:
        _bc_meta[media_ref] = dict(result)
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
    rc = subprocess.run(
        ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", source, *args, target],
        timeout=180, check=False,
    ).returncode
    if rc != 0 or not os.path.exists(target):
        return None
    return target


def download(media_id: str, full_dest: str, fmt: str) -> str | None:
    if media_id.startswith("sc:"):
        track_id = media_id[3:].strip()
        if not track_id:
            return None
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
            data = _download_bytes(meta["url"])
        except Exception:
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
