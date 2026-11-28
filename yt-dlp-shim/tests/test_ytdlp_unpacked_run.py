"""yt-dlp runs from an unpacked copy of its zip once one is ready, and the zip stays what updates.
Real processes: tests/fake_ytdlp.py is a zipapp shaped like yt-dlp's, which records how it was
started."""
import json
import logging
import os
import shutil
import subprocess
import sys
import threading
import time

import pytest

SHIM = os.path.join(os.path.dirname(__file__), "..")
sys.path.insert(0, SHIM)
sys.path.insert(0, os.path.dirname(__file__))

app = pytest.importorskip("app")

import fake_ytdlp  # noqa: E402
import ytdlp_unpack as unpack  # noqa: E402

pytestmark = pytest.mark.skipif(os.name == "nt", reason="runs a zipapp through its shebang line")

V1, V2, V3 = "2026.01.01", "2026.02.02", "2026.03.03"


def join_jobs():
    for thread in threading.enumerate():
        if thread.name == "ytdlp-unpack":
            thread.join(60)


def wait_until(check, seconds=60):
    deadline = time.monotonic() + seconds
    while not check():
        assert time.monotonic() < deadline, "timed out"
        time.sleep(0.02)


class Box:
    def __init__(self, tmp_path, monkeypatch):
        self.tmp = tmp_path
        self.mp = monkeypatch
        self.volume = tmp_path / "volume"
        self.zip = self.volume / "yt-dlp"
        self.log = tmp_path / "runs.jsonl"

    def make_zip(self, version):
        fake_ytdlp.make_zip(self.zip, version)

    def hash(self):
        return unpack.zip_hash(str(self.zip))

    def runs(self):
        if not self.log.exists():
            return []
        return [json.loads(line) for line in self.log.read_text().splitlines() if line]

    def folders(self):
        return sorted(unpack.folders_in(str(self.volume)))

    def start(self):
        """The startup job, as the module's last lines start it."""
        self.mp.setattr(app, "_UNPACK_STARTED_PID", 0)
        return app._ensure_unpack_started()

    def restart(self):
        """What a new process has: nothing held, nothing switched."""
        for held in app._HELD_LOCKS:
            held.release()
        app._HELD_LOCKS.clear()
        self.mp.setattr(app, "_UNPACKED_FOLDER", None)


@pytest.fixture
def box(tmp_path, monkeypatch):
    b = Box(tmp_path, monkeypatch)
    b.make_zip(V1)
    monkeypatch.setenv("FAKE_YTDLP_LOG", str(b.log))
    monkeypatch.delenv("FAKE_YTDLP_BREAK_UNPACKED", raising=False)
    settings = {
        "YTDLP": str(b.zip),
        "YTDLP_DIST": str(b.zip),
        "_META_DB_PATH": str(tmp_path / "state" / "meta.db"),
        "_UNPACK_BAKED_ROOT": str(tmp_path / "baked"),
        "_UNPACK_ON": True,
        "_UNPACK_STARTED_PID": 0,
        "_UNPACKED_FOLDER": None,
        "_live_zip_hash": b.hash(),
        "_YTDLP_VERSION": V1,
        "_HELD_LOCKS": [],
        "_last_self_update": None,
        "_SELF_UPDATE_ON_403": True,
        "_SELF_UPDATE_MIN_INTERVAL_SEC": 0,
        "_purge_cache_contents": lambda: None,
    }
    for name, value in settings.items():
        monkeypatch.setattr(app, name, value)
    yield b
    join_jobs()
    for held in app._HELD_LOCKS:
        held.release()


def test_start_unpacks_in_the_background_and_run_switches(box):
    assert app._run(["--version"], label="t").strip() == V1
    assert box.runs()[-1]["zipped"] is True

    box.start().join(60)

    assert app._UNPACKED_FOLDER == str(box.volume / (unpack.PREFIX + box.hash()))
    assert app._run_mode() == "unpacked"
    assert app._run(["--version"], label="t").strip() == V1
    last = box.runs()[-1]
    assert last["zipped"] is False and last["where"] == app._UNPACKED_FOLDER


def test_the_start_job_runs_once_per_process(box):
    assert app._ensure_unpack_started() is not None
    assert app._ensure_unpack_started() is None
    join_jobs()
    assert len(box.folders()) == 1


def test_a_partial_folder_is_never_run_and_an_old_one_is_cleaned(box):
    old = box.volume / (unpack.PREFIX + "deadbeef" + unpack.PARTIAL + "old")
    fresh = box.volume / (unpack.PREFIX + "deadbeef" + unpack.PARTIAL + "fresh")
    for partial in (old, fresh):
        partial.mkdir()
        (partial / "__main__.py").write_text("raise SystemExit(9)\n")
        (partial / unpack.MARKER).write_text("x\n")
    ago = time.time() - 2 * 3600
    os.utime(old, (ago, ago))

    box.start().join(60)

    assert not old.exists() and fresh.exists()
    assert unpack.find_ready("deadbeef", [str(box.volume)]) is None
    assert app._run(["--version"], label="t").strip() == V1
    assert box.runs()[-1]["zipped"] is False


def test_an_unpack_failure_keeps_the_zip(box, monkeypatch):
    monkeypatch.setenv("FAKE_YTDLP_BREAK_UNPACKED", "1")

    box.start().join(60)

    assert app._run_mode() == "zip"
    assert os.listdir(box.volume) == ["yt-dlp"]
    assert app._run(["--version"], label="t").strip() == V1
    assert box.runs()[-1]["zipped"] is True


def test_self_update_reaches_the_zip_sees_the_new_version_and_runs_it(box, monkeypatch):
    box.start().join(60)
    old_folder = app._UNPACKED_FOLDER
    before = len(box.runs())
    monkeypatch.setenv("FAKE_YTDLP_NEXT", V2)

    assert app._maybe_self_update("test") is True

    mine = box.runs()[before:before + 3]
    assert [run["zipped"] for run in mine] == [True, True, True]
    assert "--version" in mine[0]["args"] and "-U" in mine[1]["args"] and "--version" in mine[2]["args"]
    assert app._YTDLP_VERSION == V2
    assert app._live_zip_hash == box.hash()
    join_jobs()
    assert app._UNPACKED_FOLDER == str(box.volume / (unpack.PREFIX + box.hash()))
    assert app._run(["--version"], label="t").strip() == V2
    assert box.runs()[-1]["zipped"] is False
    assert os.path.isdir(old_folder)


def test_a_startup_job_finishing_after_a_self_update_never_switches_back(box, monkeypatch):
    real = unpack.read_version
    entered, release, seen = threading.Event(), threading.Event(), []

    def held_once(cmd, *args, **kwargs):
        if not seen:
            seen.append(1)
            entered.set()
            assert release.wait(60)
        return real(cmd, *args, **kwargs)

    monkeypatch.setattr(unpack, "read_version", held_once)
    box.start()
    assert entered.wait(60)
    # While the copy is made, the zip runs.
    assert app._run(["--version"], label="t").strip() == V1
    assert box.runs()[-1]["zipped"] is True

    monkeypatch.setenv("FAKE_YTDLP_NEXT", V2)
    assert app._maybe_self_update("test") is True
    wait_until(lambda: app._UNPACKED_FOLDER is not None)
    new_folder = str(box.volume / (unpack.PREFIX + box.hash()))
    assert app._UNPACKED_FOLDER == new_folder

    release.set()
    join_jobs()

    assert app._UNPACKED_FOLDER == new_folder
    assert app._run(["--version"], label="t").strip() == V2
    assert len(box.folders()) == 2


def test_an_image_copy_newer_than_the_volume_reseeds_reuses_the_baked_folder_and_drops_the_old(
        box, tmp_path, monkeypatch):
    box.start().join(60)
    old_folder = app._UNPACKED_FOLDER
    assert old_folder
    box.restart()

    dist = tmp_path / "dist" / "yt-dlp"
    fake_ytdlp.make_zip(dist, V3)
    now = time.time()
    os.utime(box.zip, (now - 600, now - 600))
    os.utime(dist, (now, now))
    baked = tmp_path / "baked"
    baked_folder = unpack.unpack(str(dist), str(baked), unpack.zip_hash(str(dist)), V3, bytecode=True)
    monkeypatch.setattr(app, "YTDLP_DIST", str(dist))

    app._seed_writable_ytdlp()
    monkeypatch.setattr(app, "_live_zip_hash", box.hash())
    monkeypatch.setattr(app, "_YTDLP_VERSION", app._ytdlp_version())
    assert app._YTDLP_VERSION == V3
    box.start().join(60)

    assert app._UNPACKED_FOLDER == baked_folder
    assert not os.path.exists(old_folder)
    assert box.folders() == []
    assert app._run(["--version"], label="t").strip() == V3
    assert box.runs()[-1]["where"] == baked_folder


def test_a_baked_folder_of_another_zip_is_not_reused(box, tmp_path):
    other = tmp_path / "other" / "yt-dlp"
    fake_ytdlp.make_zip(other, V3)
    baked_folder = unpack.unpack(str(other), str(tmp_path / "baked"), unpack.zip_hash(str(other)),
                                 V3, bytecode=True)

    box.start().join(60)

    assert app._UNPACKED_FOLDER == str(box.volume / (unpack.PREFIX + box.hash()))
    assert unpack.is_ready(baked_folder)
    assert app._run(["--version"], label="t").strip() == V1


def test_a_conf_beside_the_zip_keeps_the_zip(box, caplog):
    (box.volume / "yt-dlp.conf").write_text("--no-mtime\n")
    caplog.set_level(logging.INFO, logger="ytdlp-shim")

    box.start().join(60)

    assert app._run_mode() == "zip"
    assert box.folders() == []
    assert "yt-dlp.conf" in caplog.text


def test_a_vanished_folder_falls_back_to_the_zip(box):
    box.start().join(60)
    shutil.rmtree(app._UNPACKED_FOLDER)

    assert app._run(["--version"], label="t").strip() == V1

    assert box.runs()[-1]["zipped"] is True
    assert app._run_mode() == "zip"


def test_health_and_the_header_say_how_yt_dlp_runs(box):
    client = app.app.test_client()
    first = client.get("/health")
    assert first.get_json()["run"] == "zip"
    assert "; run=zip;" in first.headers["X-Octo-Shim-Features"]

    box.start().join(60)

    second = client.get("/health")
    assert second.get_json()["run"] == "unpacked"
    assert "; run=unpacked;" in second.headers["X-Octo-Shim-Features"]


def test_importing_the_shim_unpacks_in_the_background_and_knows_the_zip(tmp_path):
    volume = tmp_path / "volume"
    zip_path = volume / "yt-dlp"
    fake_ytdlp.make_zip(zip_path, V1)
    env = {
        **os.environ,
        "YTDLP_PATH": str(zip_path),
        "YTDLP_DIST_PATH": str(zip_path),
        "YTDLP_UNPACK": "1",
        "YTDLP_UNPACKED_BAKED_ROOT": str(tmp_path / "baked"),
        "META_DB_PATH": str(tmp_path / "state" / "meta.db"),
    }
    code = (
        "import json, threading, app\n"
        "[t.join(60) for t in threading.enumerate() if t.name == 'ytdlp-unpack']\n"
        "print(json.dumps({'hash': app._live_zip_hash, 'folder': app._UNPACKED_FOLDER,\n"
        "                  'run': app._run_mode(), 'version': app._YTDLP_VERSION}))\n"
    )

    done = subprocess.run([sys.executable, "-c", code], cwd=SHIM, env=env,
                          capture_output=True, text=True, timeout=180)

    answer = json.loads(done.stdout.strip().splitlines()[-1])
    wanted = unpack.zip_hash(str(zip_path))
    assert answer == {"hash": wanted, "folder": str(volume / (unpack.PREFIX + wanted)),
                      "run": "unpacked", "version": V1}


def test_a_zip_that_fails_its_version_keeps_a_marked_folder_and_prunes_nothing(box, tmp_path):
    box.start().join(60)
    folder = app._UNPACKED_FOLDER
    box.restart()
    other = tmp_path / "other" / "yt-dlp"
    fake_ytdlp.make_zip(other, V3)
    stale = unpack.unpack(str(other), str(box.volume), unpack.zip_hash(str(other)), V3)

    app._unpack_job(box.hash(), "", True)

    assert app._UNPACKED_FOLDER == folder
    assert os.path.isdir(stale)

    # No marked folder for this zip and no version to check a new one by: the zip keeps running.
    box.restart()
    shutil.rmtree(folder)
    app._unpack_job(box.hash(), "", True)
    assert app._run_mode() == "zip"
    assert not os.path.exists(folder)
    assert os.path.isdir(stale)


def test_a_folder_another_shim_holds_survives_the_start(box, tmp_path):
    box.start().join(60)
    box.restart()
    other = tmp_path / "other" / "yt-dlp"
    fake_ytdlp.make_zip(other, V3)
    stale = unpack.unpack(str(other), str(box.volume), unpack.zip_hash(str(other)), V3)
    holder = unpack.hold(stale)

    box.start().join(60)
    assert app._run_mode() == "unpacked"
    assert os.path.isdir(stale)

    holder.release()
    app._unpack_job(box.hash(), V1, True)
    assert not os.path.exists(stale)


def test_the_image_copies_every_module_and_bakes_the_unpacked_copy():
    with open(os.path.join(SHIM, "Dockerfile"), encoding="utf-8") as handle:
        text = handle.read()
    copy = next(line for line in text.splitlines() if line.startswith("COPY app.py")).split()
    for name in sorted(os.listdir(SHIM)):
        if name.endswith(".py"):
            assert name in copy, f"the image does not copy {name}"
    after_copy = text.split("COPY app.py", 1)[1]
    assert "ytdlp_unpack" in after_copy and "bytecode=True" in after_copy
    assert "sys.exit(0 if f else 1)" in after_copy
