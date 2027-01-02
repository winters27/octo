"""Playback, facts and download for SoundCloud and Bandcamp media refs."""
import os
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
app = pytest.importorskip("app")
import extra_media


class FakeResponse:
    def __init__(self, status=200, headers=None, body=b""):
        self.status_code = status
        self.headers = headers or {}
        self.body = body
        self.closed = False

    def iter_content(self, chunk_size):
        if self.body:
            yield self.body

    def close(self):
        self.closed = True


def test_extra_ref_prefixes():
    assert extra_media.is_extra_ref("sc:123")
    assert extra_media.is_extra_ref("bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg")
    assert extra_media.is_extra_ref("bc:a:abc")
    assert not extra_media.is_extra_ref("dQw4w9WgXcQ")


def test_soundcloud_file_caches_one_download(monkeypatch, tmp_path):
    monkeypatch.setattr(extra_media, "CACHE_DIR", str(tmp_path))
    calls = []

    def run(args, timeout, label, background=True):
        calls.append(list(args))
        pattern = args[args.index("-o") + 1]
        path = pattern.replace("%(ext)s", "m4a")
        Path(path).write_bytes(b"0123456789")
        return type("Done", (), {"returncode": 0, "stderr": ""})()

    monkeypatch.setattr(extra_media, "_run_ytdlp", run)
    monkeypatch.setattr(extra_media.soundcloud, "track",
                        lambda track_id, background=True: {"url": "https://soundcloud.com/x/y", "durationSeconds": 196})
    extra_media.reset_cache()

    first = extra_media.soundcloud_file("123")
    second = extra_media.soundcloud_file("123")

    expected_path = str(tmp_path / "sc-123.m4a")
    assert first == {"path": expected_path, "size": 10, "seconds": 196, "ext": "m4a", "abr": 160}
    assert second == first
    assert len(calls) == 1


def test_soundcloud_file_transcodes_an_mp3_fallback_to_aac_m4a(monkeypatch, tmp_path):
    monkeypatch.setattr(extra_media, "CACHE_DIR", str(tmp_path))
    ffmpeg = []

    def run(args, timeout, label, background=True):
        pattern = args[args.index("-o") + 1]
        Path(pattern.replace("%(ext)s", "mp3")).write_bytes(b"mp3-audio")
        return type("Done", (), {"returncode": 0, "stderr": ""})()

    def fake_ffmpeg(cmd, timeout, check=False):
        ffmpeg.append(list(cmd))
        Path(cmd[-1]).write_bytes(b"aac-audio")
        return type("Done", (), {"returncode": 0})()

    monkeypatch.setattr(extra_media, "_run_ytdlp", run)
    monkeypatch.setattr(extra_media.subprocess, "run", fake_ffmpeg)
    monkeypatch.setattr(extra_media.soundcloud, "track",
                        lambda track_id, background=True: {"url": "https://soundcloud.com/x/y", "durationSeconds": 195})
    monkeypatch.setattr(extra_media, "_audio_bitrate", lambda path: 160)
    extra_media.reset_cache()

    result = extra_media.soundcloud_file("124")

    assert ffmpeg == [[
        "ffmpeg", "-hide_banner", "-loglevel", "error", "-y",
        "-i", str(tmp_path / "sc-124-tmp.mp3"),
        "-vn", "-c:a", "aac", "-b:a", "160k",
        str(tmp_path / "sc-124-conv.m4a"),
    ]]
    assert result == {"path": str(tmp_path / "sc-124.m4a"), "size": 9, "seconds": 195,
                      "ext": "m4a", "abr": 160}
    assert (tmp_path / "sc-124.m4a").read_bytes() == b"aac-audio"
    assert not (tmp_path / "sc-124-tmp.mp3").exists()
    assert not (tmp_path / "sc-124-conv.m4a").exists()


def test_bandcamp_stream_reports_url_and_refreshes(monkeypatch):
    calls = []

    def track(ref, refresh=False):
        calls.append((ref, refresh))
        return {"streamUrl": "https://p4.bcbits.com/track.mp3", "durationSeconds": 193}

    monkeypatch.setattr(extra_media.bandcamp, "track", track)
    monkeypatch.setattr(extra_media, "_probe_size", lambda url: 3148537)
    extra_media.reset_cache()

    first = extra_media.bandcamp_stream("bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg")
    second = extra_media.bandcamp_stream("bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg", refresh=True)

    assert first == {"url": "https://p4.bcbits.com/track.mp3", "size": 3148537, "seconds": 193,
                     "ext": "mp3", "abr": 128}
    assert second == first
    assert calls == [("bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg", False), ("bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg", True)]


def test_facts_for_extra_refs(tmp_path, monkeypatch):
    client = app.app.test_client()
    monkeypatch.setattr(extra_media, "bandcamp_stream", lambda ref, refresh=False: {
        "url": "https://p4.bcbits.com/track.mp3", "size": 1000, "seconds": 193, "ext": "mp3", "abr": 128,
    })
    response = client.get("/facts?id=bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg")
    assert response.status_code == 200
    assert response.get_json() == {
        "video_id": "bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg", "itag": None, "size": 1000, "ext": "mp3", "abr": 128,
        "seconds": 193, "seconds_from": "listed", "seconds_itag": None, "loudness": "none",
    }

    audio = tmp_path / "track.m4a"
    audio.write_bytes(b"0123456789")
    monkeypatch.setattr(extra_media, "soundcloud_facts", lambda track_id: {
        "path": str(audio), "size": 10, "seconds": 196, "ext": "m4a", "abr": 160,
    })
    sc = client.get("/facts?id=sc:123")
    assert sc.status_code == 200
    assert sc.get_json()["size"] == 10
    assert sc.get_json()["ext"] == "m4a"
    assert sc.get_json()["seconds"] == 196

    assert client.get("/facts?id=bc:a:not-a-track").status_code == 400
    monkeypatch.setattr(extra_media, "soundcloud_facts",
                        lambda track_id: (_ for _ in ()).throw(app.GateFull()))
    busy = client.get("/facts?id=sc:123")
    assert busy.status_code == 503
    assert busy.get_json() == {"error": "busy"}


def test_fresh_facts_for_extra_refs_say_fresh(tmp_path, monkeypatch):
    client = app.app.test_client()
    ref = "bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg"
    monkeypatch.setattr(extra_media, "bandcamp_stream", lambda ref, refresh=False: {
        "url": "https://p4.bcbits.com/track.mp3", "size": 1000, "seconds": 193, "ext": "mp3", "abr": 128,
    })
    response = client.get(f"/facts?id={ref}&fresh=1&bg=1")
    assert response.status_code == 200
    assert response.get_json()["fresh"] is True
    assert response.headers["X-Octo-Fresh"] == "1"

    monkeypatch.setattr(extra_media, "soundcloud_facts",
                        lambda track_id: (_ for _ in ()).throw(app.GateFull()))
    busy = client.get("/facts?id=sc:123&fresh=1&bg=1")
    assert busy.status_code == 503
    assert busy.get_json() == {"error": "busy", "fresh": True}

    monkeypatch.setattr(extra_media, "bandcamp_stream",
                        lambda ref, refresh=False: (_ for _ in ()).throw(extra_media.ExtraMediaError("gone")))
    failed = client.get(f"/facts?id={ref}&fresh=1&bg=1")
    assert failed.status_code == 502
    assert failed.get_json() == {"error": "no_audio_url", "fresh": True}


def test_soundcloud_stream_serves_ranges_from_cache(tmp_path, monkeypatch):
    audio = tmp_path / "track.m4a"
    audio.write_bytes(b"0123456789")
    monkeypatch.setattr(extra_media, "soundcloud_file", lambda track_id, background=True: {
        "path": str(audio), "size": 10, "seconds": 196, "ext": "m4a", "abr": 160,
    })
    client = app.app.test_client()
    response = client.get("/stream?id=sc:123", headers={"Range": "bytes=2-5"})
    assert response.status_code == 206
    assert response.data == b"2345"
    assert response.headers["Content-Range"] == "bytes 2-5/10"
    assert response.headers["Content-Length"] == "4"
    assert response.headers["Accept-Ranges"] == "bytes"
    assert response.headers["X-Octo-Seconds"] == "196"


def test_bandcamp_stream_proxies_range_and_refreshes_once(monkeypatch):
    client = app.app.test_client()
    urls = ["https://p4.bcbits.com/one.mp3", "https://p4.bcbits.com/two.mp3"]
    calls = []

    def bandcamp_stream(ref, refresh=False):
        calls.append((ref, refresh))
        return {"url": urls[1 if refresh else 0], "size": 1000, "seconds": 193,
                "ext": "mp3", "abr": 128}

    monkeypatch.setattr(extra_media, "bandcamp_stream", bandcamp_stream)
    first = FakeResponse(status=410)
    second = FakeResponse(status=206, headers={
        "Content-Type": "audio/mpeg", "Content-Length": "10", "Content-Range": "bytes 0-9/1000",
    }, body=b"0123456789")
    opened = []
    monkeypatch.setattr(
        app, "_open_bandcamp_upstream",
        lambda url, headers, vid, **kw: opened.append((url, dict(headers))) or (first if len(opened) == 1 else second),
    )
    response = client.get("/stream?id=bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg", headers={"Range": "bytes=0-9"})
    assert response.status_code == 206
    assert response.data == b"0123456789"
    assert response.headers["Content-Range"] == "bytes 0-9/1000"
    assert response.headers["X-Octo-Seconds"] == "193"
    assert calls == [("bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg", False), ("bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg", True)]
    assert first.closed
    assert opened == [("https://p4.bcbits.com/one.mp3", {"Range": "bytes=0-9"}),
                      ("https://p4.bcbits.com/two.mp3", {"Range": "bytes=0-9"})]


def test_bandcamp_stream_resumes_midstream_after_interruption(monkeypatch):
    client = app.app.test_client()
    calls = []

    def bandcamp_stream(ref, refresh=False):
        calls.append((ref, refresh))
        return {"url": "https://p4.bcbits.com/one.mp3" if not refresh else "https://p4.bcbits.com/two.mp3",
                "size": 10, "seconds": 193, "ext": "mp3", "abr": 128}

    class Breaking(FakeResponse):
        def iter_content(self, chunk_size):
            yield b"abcd"
            raise RuntimeError("connection reset")

    first = Breaking(status=200, headers={"Content-Type": "audio/mpeg", "Content-Length": "10"}, body=b"")
    second = FakeResponse(
        status=206,
        headers={"Content-Type": "audio/mpeg", "Content-Length": "6", "Content-Range": "bytes 4-9/10"},
        body=b"efghij",
    )
    opened = []
    monkeypatch.setattr(extra_media, "bandcamp_stream", bandcamp_stream)
    monkeypatch.setattr(
        app, "_open_bandcamp_upstream",
        lambda url, headers, vid, **kw: opened.append((url, dict(headers))) or (first if len(opened) == 1 else second),
    )
    response = client.get("/stream?id=bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg")
    assert response.status_code == 200
    assert response.data == b"abcdefghij"
    assert calls == [("bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg", False), ("bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg", True)]
    assert opened == [
        ("https://p4.bcbits.com/one.mp3", {}),
        ("https://p4.bcbits.com/two.mp3", {"Range": "bytes=4-"}),
    ]


def test_download_extra_refs_land_files_and_confine_dest(monkeypatch, tmp_path):
    monkeypatch.setattr(app, "_DOWNLOAD_ROOT", str(tmp_path))
    client = app.app.test_client()
    extra_media.reset_cache()

    monkeypatch.setattr(extra_media.soundcloud, "track",
                        lambda track_id, background=True: {"url": "https://soundcloud.com/x/y", "durationSeconds": 196})

    def run(args, timeout, label, background=True):
        full_dest = args[args.index("-o") + 1].split(".source.")[0]
        Path(full_dest + ".source.m4a").write_bytes(b"sc-audio")
        return type("Done", (), {"returncode": 0, "stderr": ""})()

    monkeypatch.setattr(extra_media, "_run_ytdlp", run)
    sc = client.get(f"/download?id=sc:123&dest={tmp_path}/track&format=m4a")
    assert sc.status_code == 200
    assert Path(sc.get_json()["path"]).read_bytes() == b"sc-audio"

    monkeypatch.setattr(extra_media, "_download_bytes", lambda url: b"bc-mp3-audio")
    monkeypatch.setattr(extra_media, "bandcamp_stream", lambda ref, refresh=False: {
        "url": "https://p4.bcbits.com/track.mp3", "size": 11, "seconds": 193, "ext": "mp3", "abr": 128,
    })
    bc = client.get(f"/download?id=bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg&dest={tmp_path}/bc-track&format=mp3")
    assert bc.status_code == 200
    assert Path(bc.get_json()["path"]).read_bytes() == b"bc-mp3-audio"

    outside = tmp_path.parent / "outside-track"
    denied = client.get(f"/download?id=bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg&dest={outside}&format=mp3")
    assert denied.status_code == 400
    assert not outside.with_suffix(".mp3").exists()

    root = client.get(f"/download?id=bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg&dest={tmp_path}&format=mp3")
    assert root.status_code == 400
    assert not Path(str(tmp_path) + ".source.mp3").exists()
    assert not Path(str(tmp_path) + ".mp3").exists()


def test_bandcamp_download_refreshes_an_expired_url_once(monkeypatch, tmp_path):
    monkeypatch.setattr(app, "_DOWNLOAD_ROOT", str(tmp_path))
    client = app.app.test_client()
    extra_media.reset_cache()
    streams = []
    seen = []

    def bandcamp_stream(ref, refresh=False):
        streams.append(refresh)
        return {"url": "https://p4.bcbits.com/two.mp3" if refresh else "https://p4.bcbits.com/one.mp3",
                "size": 5, "seconds": 193, "ext": "mp3", "abr": 128}

    def download_bytes(url):
        seen.append(url)
        if len(seen) == 1:
            raise extra_media.ExpiredStream()
        return b"fresh"

    monkeypatch.setattr(extra_media, "bandcamp_stream", bandcamp_stream)
    monkeypatch.setattr(extra_media, "_download_bytes", download_bytes)
    response = client.get(f"/download?id=bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg&dest={tmp_path}/track&format=mp3")
    assert response.status_code == 200
    assert Path(response.get_json()["path"]).read_bytes() == b"fresh"
    assert streams == [False, True]
    assert seen == ["https://p4.bcbits.com/one.mp3", "https://p4.bcbits.com/two.mp3"]


def test_bad_refs_return_400(tmp_path, monkeypatch):
    monkeypatch.setattr(app, "_DOWNLOAD_ROOT", str(tmp_path))
    client = app.app.test_client()
    for view in ("/facts", "/stream"):
        assert client.get(f"{view}?id=sc:abc").status_code == 400
        assert client.get(f"{view}?id=bc:t:").status_code == 400
        assert client.get(f"{view}?id=bc:t:%21%21%21").status_code == 400
        assert client.get(f"{view}?id=bc:a:not-a-track").status_code == 400
    for target in ("sc:abc", "bc:t:", "bc:t:%21%21%21", "bc:a:not-a-track"):
        response = client.get(f"/download?id={target}&dest={tmp_path}/x&format=mp3")
        assert response.status_code == 400, (target, response.status_code, response.data)


def test_soundcloud_cache_redownloads_a_missing_file(monkeypatch, tmp_path):
    monkeypatch.setattr(extra_media, "CACHE_DIR", str(tmp_path))
    calls = []

    def run(args, timeout, label, background=True):
        calls.append(background)
        Path(args[args.index("-o") + 1].replace("%(ext)s", "m4a")).write_bytes(b"audio")
        return type("Done", (), {"returncode": 0, "stderr": ""})()

    monkeypatch.setattr(extra_media, "_run_ytdlp", run)
    monkeypatch.setattr(extra_media.soundcloud, "track",
                        lambda track_id, background=True: {"url": "https://soundcloud.com/x/y", "durationSeconds": 196})
    extra_media.reset_cache()

    first = extra_media.soundcloud_file("123")
    os.remove(first["path"])
    second = extra_media.soundcloud_file("123")
    assert len(calls) == 2
    assert second["size"] == 5
    assert second["seconds"] == 196
    assert second["path"] == str(tmp_path / "sc-123.m4a")


def test_soundcloud_cached_file_plays_when_the_api_is_offline(monkeypatch, tmp_path):
    monkeypatch.setattr(extra_media, "CACHE_DIR", str(tmp_path))
    path = tmp_path / "sc-456.m4a"
    path.write_bytes(b"0123456789")
    monkeypatch.setattr(extra_media, "_run_ytdlp",
                        lambda *a, **k: (_ for _ in ()).throw(AssertionError("no download")))
    monkeypatch.setattr(extra_media.soundcloud, "track",
                        lambda track_id, background=True: (_ for _ in ()).throw(RuntimeError("offline")))
    extra_media.reset_cache()

    result = extra_media.soundcloud_file("456", background=False)
    assert result == {"path": str(path), "size": 10, "seconds": None, "ext": "m4a", "abr": 160}


def test_soundcloud_ytdlp_run_uses_the_requested_lane_and_not_youtube(monkeypatch):
    calls = []
    monkeypatch.setattr(
        app, "_run", lambda args, **kw: calls.append(kw) or type("Done", (), {"returncode": 0})()
    )
    extra_media._run_ytdlp(["x"], 10, "soundcloud", background=False)
    assert calls[0]["bg"] is False
    assert calls[0]["capture"] is True
    assert calls[0]["youtube"] is False


def test_download_bytes_rejects_redirects_pages_and_empty_bodies(monkeypatch):
    class Resp:
        def __init__(self, status, headers, body):
            self.status_code = status
            self.headers = headers
            self.body = body
            self.closed = False

        def raise_for_status(self):
            if self.status_code >= 400:
                raise RuntimeError(f"HTTP {self.status_code}")

        def iter_content(self, chunk_size):
            if self.body:
                yield self.body

        def close(self):
            self.closed = True

    class Session:
        def __init__(self, response):
            self.response = response

        def get(self, *a, **k):
            return self.response

    url = "https://p4.bcbits.com/track.mp3"
    for response in (
        Resp(302, {}, b""),
        Resp(200, {"Content-Type": "text/html"}, b"<html>challenge</html>"),
        Resp(200, {"Content-Type": "audio/mpeg"}, b""),
        Resp(206, {"Content-Type": "audio/mpeg", "Content-Range": "bytes 10-19/20"}, b"0123456789"),
    ):
        monkeypatch.setattr(extra_media.bandcamp, "open_stream", lambda *a, _r=response, **k: _r)
        with pytest.raises(extra_media.ExtraMediaError):
            extra_media._download_bytes(url)
    monkeypatch.setattr(
        extra_media.bandcamp,
        "open_stream",
        lambda *a, **k: Resp(200, {"Content-Type": "audio/mpeg"}, b"sound"),
    )
    assert extra_media._download_bytes(url) == b"sound"


def test_bandcamp_stream_rejects_an_unparsed_206(monkeypatch):
    client = app.app.test_client()
    monkeypatch.setattr(extra_media, "bandcamp_stream", lambda ref, refresh=False: {
        "url": "https://p4.bcbits.com/track.mp3", "size": 10, "seconds": 193, "ext": "mp3", "abr": 128,
    })
    monkeypatch.setattr(
        app, "_open_bandcamp_upstream",
        lambda url, headers, vid, **kw: FakeResponse(
            status=206, headers={"Content-Type": "audio/mpeg", "Content-Length": "10"}, body=b"0123456789"
        ),
    )
    response = client.get(
        "/stream?id=bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg"
    )
    assert response.status_code == 502
    assert response.get_json() == {"error": "upstream_failed"}


def test_facts_for_soundcloud_does_not_download_the_track(monkeypatch):
    client = app.app.test_client()
    monkeypatch.setattr(extra_media, "_run_ytdlp",
                        lambda *a, **k: (_ for _ in ()).throw(AssertionError("no download for facts")))
    monkeypatch.setattr(extra_media.soundcloud, "track",
                        lambda track_id: {"title": "X", "durationSeconds": 196, "url": "https://soundcloud.com/x/y"})
    monkeypatch.setattr(extra_media, "CACHE_DIR", "/nonexistent-octo-cache")
    extra_media.reset_cache()

    response = client.get("/facts?id=sc:123")

    assert response.status_code == 200
    body = response.get_json()
    assert body["size"] is None
    assert body["ext"] == "m4a"
    assert body["seconds"] == 196


def test_bandcamp_stream_refreshes_on_an_html_challenge_page(monkeypatch):
    client = app.app.test_client()
    calls = []

    def bandcamp_stream(ref, refresh=False):
        calls.append(refresh)
        return {"url": "https://p4.bcbits.com/two.mp3" if refresh else "https://p4.bcbits.com/one.mp3",
                "size": 10, "seconds": 193, "ext": "mp3", "abr": 128}

    page = FakeResponse(status=200, headers={"Content-Type": "text/html"}, body=b"<html>challenge</html>")
    audio = FakeResponse(status=206, headers={
        "Content-Type": "audio/mpeg", "Content-Length": "10", "Content-Range": "bytes 0-9/1000",
    }, body=b"0123456789")
    opened = []
    monkeypatch.setattr(extra_media, "bandcamp_stream", bandcamp_stream)
    monkeypatch.setattr(
        app, "_open_bandcamp_upstream",
        lambda url, headers, vid, **kw: opened.append(url) or (page if len(opened) == 1 else audio),
    )
    response = client.get(
        "/stream?id=bc:t:aHR0cHM6Ly9saW5ndWlzdGljcy5iYW5kY2FtcC5jb20vdHJhY2svbGluZ3Vpc3RpY3MtMg",
        headers={"Range": "bytes=0-9"},
    )
    assert response.status_code == 206
    assert response.data == b"0123456789"
    assert calls == [False, True]
    assert page.closed


def test_soundcloud_cache_prune_skips_a_file_in_use(monkeypatch, tmp_path):
    monkeypatch.setattr(extra_media, "CACHE_DIR", str(tmp_path))
    monkeypatch.setattr(extra_media, "_SC_CACHE_FILES", 1)
    old = tmp_path / "sc-1.m4a"
    new = tmp_path / "sc-2.m4a"
    old.write_bytes(b"old")
    new.write_bytes(b"new")
    extra_media.reset_cache()
    extra_media.use_file(str(old))
    try:
        extra_media._prune_soundcloud_cache(str(new))
        assert old.exists(), "a file being served is not pruned"
    finally:
        extra_media.release_file(str(old))
    extra_media._prune_soundcloud_cache(str(new))
    assert not old.exists()
