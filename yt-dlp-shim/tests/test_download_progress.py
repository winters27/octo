"""The progress of a /download: yt-dlp's template line parsed, read live from a running process,
kept per dest, and answered at /download/progress."""
import os
import subprocess
import sys
import types

import pytest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

app = pytest.importorskip("app")
import dlprogress  # noqa: E402


@pytest.fixture
def client():
    app.app.config["TESTING"] = True
    return app.app.test_client()


@pytest.mark.parametrize("line,expected", [
    ("octo-progress 500 1000 NA\n", 0.5),
    ("octo-progress 250 NA 1000\n", 0.25),
    ("octo-progress 500 1000 2000\n", 0.5),
    ("octo-progress 1500 1000 NA\n", 1.0),
    ("octo-progress 1 3 NA\n", 0.3333),
    ("octo-progress 0 1000 NA\n", 0.0),
    ("octo-progress NA NA NA\n", None),
    ("octo-progress 500 NA NA\n", None),
    ("octo-progress 500 0 NA\n", None),
    ("octo-progress 500 None NA\n", None),
    ("octo-progress -5 1000 NA\n", None),
    ("octo-progress nan 1000 NA\n", None),
    ("[download]  50.0% of 1000B\n", None),
    ("octo-progress 500 1000\n", None),
    ("", None),
])
def test_a_progress_line_parses_to_a_fraction_and_any_other_line_to_none(line, expected):
    assert dlprogress.parse_progress_line(line) == expected


def test_the_template_names_the_prefix_and_runs_one_update_per_line():
    assert "--newline" in dlprogress.ARGS
    template = dlprogress.ARGS[dlprogress.ARGS.index("--progress-template") + 1]
    assert template.startswith("download:" + dlprogress.PREFIX + " ")
    assert "progress.downloaded_bytes" in template and "progress.total_bytes" in template


def test_every_download_asks_yt_dlp_for_progress_lines():
    for fmt in ("opus", "m4a", "mp3"):
        args = app._download_args(fmt, "/music/x", "vid")
        assert args[args.index("--progress-template") + 1] == dlprogress.ARGS[-1]
        assert "--newline" in args
        assert "--quiet" not in args and "--no-progress" not in args


def test_a_running_process_is_read_line_by_line_and_progress_lines_are_not_kept():
    script = (
        "import sys\n"
        "print('hello')\n"
        "print('octo-progress 250 1000 NA', flush=True)\n"
        "print('octo-progress 1000 1000 NA', flush=True)\n"
        "print('oops', file=sys.stderr)\n"
        "sys.exit(0)\n"
    )
    seen = []
    cp = app._run_reporting([sys.executable, "-c", script], 20, seen.append)
    assert seen == [0.25, 1.0]
    assert cp.returncode == 0
    assert cp.stdout == "hello\n"
    assert cp.stderr == "oops\n"


def test_a_process_past_its_time_is_killed_and_times_out():
    with pytest.raises(subprocess.TimeoutExpired):
        app._run_reporting([sys.executable, "-c", "import time; time.sleep(30)"], 1, lambda f: None)


def test_run_hands_progress_to_the_threads_sink_and_keeps_its_output_clean(monkeypatch):
    script = (
        "print('octo-progress 250 1000 NA', flush=True)\n"
        "print('done', flush=True)\n"
    )
    monkeypatch.setattr(app, "_exe", lambda zip_only=False: [sys.executable, "-c", script])
    seen = []
    app._PROGRESS_SINK.on = seen.append
    try:
        cp = app._run(["--ignored"], timeout=20, label="download", bg=True, capture=True)
    finally:
        app._PROGRESS_SINK.on = None
    assert seen == [0.25]
    assert cp.returncode == 0
    assert cp.stdout == "done\n"


def test_run_without_a_sink_reads_the_process_as_before(monkeypatch):
    monkeypatch.setattr(app, "_exe", lambda zip_only=False: [sys.executable, "-c", "print('octo-progress 250 1000 NA')"])
    app._PROGRESS_SINK.on = None
    cp = app._run(["--ignored"], timeout=20, label="download", bg=True, capture=True)
    assert cp.stdout == "octo-progress 250 1000 NA\n"


def test_progress_route_answers_the_dest_and_null_for_an_unknown_one(client):
    with app._DOWNLOAD_PROGRESS_LOCK:
        app._DOWNLOAD_PROGRESS["/music/a/b"] = 0.42
    try:
        assert client.get("/download/progress", query_string={"dest": "/music/a/b"}).get_json() == {"fraction": 0.42}
        assert client.get("/download/progress", query_string={"dest": "/music/none"}).get_json() == {"fraction": None}
        assert client.get("/download/progress").status_code == 400
    finally:
        with app._DOWNLOAD_PROGRESS_LOCK:
            app._DOWNLOAD_PROGRESS.pop("/music/a/b", None)


def test_a_download_keeps_its_progress_while_it_runs_and_forgets_it_after(tmp_path, monkeypatch, client):
    root = os.path.realpath(tmp_path)
    monkeypatch.setattr(app, "_DOWNLOAD_ROOT", root)
    dest = os.path.join(root, "incoming", "vid-p")
    during = []

    def run(args, timeout=None, label=None, bg=False, capture=False):
        app._PROGRESS_SINK.on(0.5)
        during.append(client.get("/download/progress", query_string={"dest": dest}).get_json())
        with open(dest + ".opus", "wb") as f:
            f.write(b"x")
        return types.SimpleNamespace(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(app, "_run", run)
    response = client.get("/download", query_string={"id": "vid", "dest": dest, "format": "opus"})
    assert response.status_code == 200, response.get_data(as_text=True)
    assert during == [{"fraction": 0.5}]
    assert client.get("/download/progress", query_string={"dest": dest}).get_json() == {"fraction": None}
    assert getattr(app._PROGRESS_SINK, "on", None) is None
