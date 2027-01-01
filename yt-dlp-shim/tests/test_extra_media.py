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
    assert extra_media.is_extra_ref("bc:t:abc")
    assert extra_media.is_extra_ref("bc:a:abc")
    assert not extra_media.is_extra_ref("dQw4w9WgXcQ")


def test_soundcloud_file_caches_one_download(monkeypatch, tmp_path):
    monkeypatch.setattr(extra_media, "CACHE_DIR", str(tmp_path))
    calls = []

    def run(args, timeout, label):
        calls.append(list(args))
        pattern = args[args.index("-o") + 1]
        path = pattern.replace("%(ext)s", "m4a")
        Path(path).write_bytes(b"0123456789")
        return type("Done", (), {"returncode": 0, "stderr": ""})()

    monkeypatch.setattr(extra_media, "_run_ytdlp", run)
    monkeypatch.setattr(extra_media.soundcloud, "track",
                        lambda track_id: {"url": "https://soundcloud.com/x/y", "durationSeconds": 196})
    extra_media.reset_cache()

    first = extra_media.soundcloud_file("123")
    second = extra_media.soundcloud_file("123")

    expected_path = str(tmp_path / "sc-123.m4a")
    assert first == {"path": expected_path, "size": 10, "seconds": 196, "ext": "m4a", "abr": 160}
    assert second == first
    assert len(calls) == 1


def test_bandcamp_stream_reports_url_and_refreshes(monkeypatch):
    calls = []

    def track(ref, refresh=False):
        calls.append((ref, refresh))
        return {"streamUrl": "https://p4.bcbits.com/track.mp3", "durationSeconds": 193}

    monkeypatch.setattr(extra_media.bandcamp, "track", track)
    monkeypatch.setattr(extra_media, "_probe_size", lambda url: 3148537)
    extra_media.reset_cache()

    first = extra_media.bandcamp_stream("bc:t:abc")
    second = extra_media.bandcamp_stream("bc:t:abc", refresh=True)

    assert first == {"url": "https://p4.bcbits.com/track.mp3", "size": 3148537, "seconds": 193,
                     "ext": "mp3", "abr": 128}
    assert second == first
    assert calls == [("bc:t:abc", False), ("bc:t:abc", True)]


def test_facts_for_extra_refs(tmp_path, monkeypatch):
    client = app.app.test_client()
    monkeypatch.setattr(extra_media, "bandcamp_stream", lambda ref, refresh=False: {
        "url": "https://p4.bcbits.com/track.mp3", "size": 1000, "seconds": 193, "ext": "mp3", "abr": 128,
    })
    response = client.get("/facts?id=bc:t:abc")
    assert response.status_code == 200
    assert response.get_json() == {
        "video_id": "bc:t:abc", "itag": None, "size": 1000, "ext": "mp3", "abr": 128,
        "seconds": 193, "seconds_from": "listed", "seconds_itag": None, "loudness": "none",
    }

    audio = tmp_path / "track.m4a"
    audio.write_bytes(b"0123456789")
    monkeypatch.setattr(extra_media, "soundcloud_file", lambda track_id: {
        "path": str(audio), "size": 10, "seconds": 196, "ext": "m4a", "abr": 160,
    })
    sc = client.get("/facts?id=sc:123")
    assert sc.status_code == 200
    assert sc.get_json()["size"] == 10
    assert sc.get_json()["ext"] == "m4a"
    assert sc.get_json()["seconds"] == 196

    assert client.get("/facts?id=bc:a:not-a-track").status_code == 400
    monkeypatch.setattr(extra_media, "soundcloud_file",
                        lambda track_id: (_ for _ in ()).throw(app.GateFull()))
    busy = client.get("/facts?id=sc:123")
    assert busy.status_code == 503
    assert busy.get_json() == {"error": "busy"}


def test_soundcloud_stream_serves_ranges_from_cache(tmp_path, monkeypatch):
    audio = tmp_path / "track.m4a"
    audio.write_bytes(b"0123456789")
    monkeypatch.setattr(extra_media, "soundcloud_file", lambda track_id: {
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
        app, "_open_upstream",
        lambda url, headers, vid, **kw: opened.append((url, dict(headers))) or (first if len(opened) == 1 else second),
    )
    response = client.get("/stream?id=bc:t:abc", headers={"Range": "bytes=0-9"})
    assert response.status_code == 206
    assert response.data == b"0123456789"
    assert response.headers["Content-Range"] == "bytes 0-9/1000"
    assert response.headers["X-Octo-Seconds"] == "193"
    assert calls == [("bc:t:abc", False), ("bc:t:abc", True)]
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
        app, "_open_upstream",
        lambda url, headers, vid, **kw: opened.append((url, dict(headers))) or (first if len(opened) == 1 else second),
    )
    response = client.get("/stream?id=bc:t:abc")
    assert response.status_code == 200
    assert response.data == b"abcdefghij"
    assert calls == [("bc:t:abc", False), ("bc:t:abc", True)]
    assert opened == [
        ("https://p4.bcbits.com/one.mp3", {}),
        ("https://p4.bcbits.com/two.mp3", {"Range": "bytes=4-"}),
    ]


def test_download_extra_refs_land_files_and_confine_dest(monkeypatch, tmp_path):
    monkeypatch.setattr(app, "_DOWNLOAD_ROOT", str(tmp_path))
    client = app.app.test_client()
    extra_media.reset_cache()

    monkeypatch.setattr(extra_media.soundcloud, "track",
                        lambda track_id: {"url": "https://soundcloud.com/x/y", "durationSeconds": 196})

    def run(args, timeout, label):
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
    bc = client.get(f"/download?id=bc:t:abc&dest={tmp_path}/bc-track&format=mp3")
    assert bc.status_code == 200
    assert Path(bc.get_json()["path"]).read_bytes() == b"bc-mp3-audio"

    outside = tmp_path.parent / "outside-track"
    denied = client.get(f"/download?id=bc:t:abc&dest={outside}&format=mp3")
    assert denied.status_code == 400
    assert not outside.with_suffix(".mp3").exists()

    root = client.get(f"/download?id=bc:t:abc&dest={tmp_path}&format=mp3")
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
    response = client.get(f"/download?id=bc:t:abc&dest={tmp_path}/track&format=mp3")
    assert response.status_code == 200
    assert Path(response.get_json()["path"]).read_bytes() == b"fresh"
    assert streams == [False, True]
    assert seen == ["https://p4.bcbits.com/one.mp3", "https://p4.bcbits.com/two.mp3"]
