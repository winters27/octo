"""/download's format choice: opus and m4a keep YouTube's own stream (yt-dlp's -x copies a codec
it is not asked to change, and the shim's retag copies it again), mp3 encodes it. yt-dlp itself
is stood in for by a fake _run that writes the file yt-dlp would; the checks on the file are real
ffmpeg and ffprobe. Without ffmpeg they skip, unless OCTO_TESTS_NEED_FFMPEG=1 makes them fail."""
import os
import shutil
import subprocess
import sys
import types

import pytest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

app = pytest.importorskip("app")

_HAVE_FFMPEG = bool(shutil.which("ffmpeg") and shutil.which("ffprobe"))
needs_ffmpeg = pytest.mark.skipif(
    not _HAVE_FFMPEG and os.environ.get("OCTO_TESTS_NEED_FFMPEG") != "1",
    reason="ffmpeg is not on the PATH",
)


def _ffmpeg(*args):
    subprocess.run(["ffmpeg", "-v", "error", "-nostdin", "-y", *args], check=True)


def _packets(path):
    """Every audio packet of a file, as ffmpeg reads them without decoding."""
    return subprocess.run(
        ["ffmpeg", "-v", "error", "-i", path, "-map", "0:a:0", "-c", "copy", "-f", "data", "-"],
        check=True, capture_output=True,
    ).stdout


def _probe(path, entry):
    return subprocess.run(
        ["ffprobe", "-v", "error", "-select_streams", "a:0", "-show_entries", entry,
         "-of", "default=noprint_wrappers=1:nokey=1", path],
        check=True, capture_output=True, text=True,
    ).stdout.strip()


@pytest.fixture
def root(tmp_path, monkeypatch):
    real = os.path.realpath(tmp_path)
    monkeypatch.setattr(app, "_DOWNLOAD_ROOT", real)
    return type(tmp_path)(real)


@pytest.fixture
def client():
    app.app.config["TESTING"] = True
    return app.app.test_client()


def _fake_ytdlp(monkeypatch, made, calls):
    """A _run that records yt-dlp's arguments and writes what yt-dlp would: the extracted stream
    as it is (`made[ext]` copied) when no --audio-format is asked, else an MP3 of it."""

    def run(args, timeout=None, label=None, bg=False, capture=False):
        calls.append(list(args))
        out = args[args.index("-o") + 1]
        if "--audio-format" in args:
            _ffmpeg("-i", made["opus"], "-c:a", "libmp3lame", "-q:a", "0", out.replace("%(ext)s", "mp3"))
        else:
            ext = "opus" if args[args.index("-f") + 1].startswith("251") else "m4a"
            shutil.copy(made[ext], out.replace("%(ext)s", ext))
        return types.SimpleNamespace(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(app, "_run", run)


@pytest.fixture
def made(tmp_path):
    """YouTube's two streams as yt-dlp -x extracts them: Ogg Opus and M4A AAC."""
    src = tmp_path / "src"
    src.mkdir()
    tone = ["-f", "lavfi", "-i", "sine=frequency=440:duration=2"]
    if not _HAVE_FFMPEG:
        pytest.fail("ffmpeg is not on the PATH, and OCTO_TESTS_NEED_FFMPEG=1 needs it")
    _ffmpeg(*tone, "-c:a", "libopus", "-b:a", "128k", str(src / "yt.opus"))
    _ffmpeg(*tone, "-c:a", "aac", "-b:a", "128k", str(src / "yt.m4a"))
    return {"opus": str(src / "yt.opus"), "m4a": str(src / "yt.m4a")}


def test_each_format_asks_yt_dlp_for_its_own_stream_and_only_mp3_encodes():
    opus = app._download_args("opus", "/music/x", "vid")
    m4a = app._download_args("m4a", "/music/x", "vid")
    mp3 = app._download_args("mp3", "/music/x", "vid")
    assert opus[opus.index("-f") + 1].startswith("251/")
    assert m4a[m4a.index("-f") + 1].startswith("140/")
    assert mp3[mp3.index("-f") + 1].startswith("251/")
    for args in (opus, m4a):
        assert "-x" in args
        assert "--audio-format" not in args, "yt-dlp keeps the codec it is not asked to change"
        assert "--embed-thumbnail" not in args
    assert mp3[mp3.index("--audio-format") + 1] == "mp3"
    assert mp3[mp3.index("--audio-quality") + 1] == "0"
    assert app._DOWNLOAD_DEFAULT_FORMAT == "mp3", "an Octo older than the choice still gets its MP3"


def test_an_unknown_format_or_a_dest_outside_the_root_is_refused(root, client):
    assert client.get(f"/download?id=vid&dest={root}/a&format=flac").status_code == 400
    assert client.get("/download?id=vid&dest=/elsewhere/a&format=opus").status_code == 400


@needs_ffmpeg
@pytest.mark.parametrize("fmt,codec,ext", [("opus", "opus", ".opus"), ("m4a", "aac", ".m4a")])
def test_opus_and_m4a_land_youtubes_stream_never_re_encoded_and_retagged(
    root, client, made, monkeypatch, fmt, codec, ext
):
    calls = []
    _fake_ytdlp(monkeypatch, made, calls)
    dest = root / "incoming" / "vid-1"
    response = client.get(
        "/download", query_string={"id": "vid", "dest": str(dest), "format": fmt,
                                   "artist": "Shankar Mahadevan", "title": "Sham"}
    )
    assert response.status_code == 200, response.get_data(as_text=True)
    path = response.get_json()["path"]
    assert path == str(dest) + ext
    assert _probe(path, "stream=codec_name") == codec
    assert _packets(path) == _packets(made[fmt]), "the audio is YouTube's, packet for packet"
    tags = _probe(path, "format_tags=title") + _probe(path, "stream_tags=title")
    assert "Sham" in tags
    assert not any(name.endswith(".tagged" + ext) for name in os.listdir(dest.parent))
    assert "--audio-format" not in calls[0]


@needs_ffmpeg
def test_mp3_encodes_and_is_the_default(root, client, made, monkeypatch):
    calls = []
    _fake_ytdlp(monkeypatch, made, calls)
    dest = root / "incoming" / "vid-2"
    response = client.get("/download", query_string={"id": "vid", "dest": str(dest)})
    assert response.status_code == 200, response.get_data(as_text=True)
    path = response.get_json()["path"]
    assert path == str(dest) + ".mp3"
    assert _probe(path, "stream=codec_name") == "mp3"
    assert "--audio-format" in calls[0]


@needs_ffmpeg
def test_a_video_without_the_asked_stream_keeps_the_other_one_as_it_comes(root, client, made, monkeypatch):
    """yt-dlp fell back to the AAC stream for an Opus download: the .m4a it wrote is the answer."""

    def run(args, timeout=None, label=None, bg=False, capture=False):
        shutil.copy(made["m4a"], args[args.index("-o") + 1].replace("%(ext)s", "m4a"))
        return types.SimpleNamespace(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(app, "_run", run)
    dest = root / "incoming" / "vid-3"
    response = client.get("/download", query_string={"id": "vid", "dest": str(dest), "format": "opus"})
    assert response.status_code == 200
    assert response.get_json()["path"] == str(dest) + ".m4a"


def test_a_download_yt_dlp_could_not_write_fails_and_leaves_nothing(root, client, monkeypatch):
    monkeypatch.setattr(app, "_run", lambda *a, **k: types.SimpleNamespace(returncode=1, stdout="", stderr="no"))
    dest = root / "incoming" / "vid-4"
    response = client.get("/download", query_string={"id": "vid", "dest": str(dest), "format": "opus"})
    assert response.status_code == 502
    assert response.get_json()["expected"] == str(dest) + ".opus"
