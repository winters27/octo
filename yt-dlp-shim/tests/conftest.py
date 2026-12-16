"""The shim's lookup cache goes to a temporary file in tests, never to the deploy path, the
background unpack of yt-dlp is off unless a test turns it on, and every test starts with a fresh
rate-limit cooldown, so one a test met never holds or blocks the next test's runs."""
import atexit
import os
import shutil
import sys
import tempfile

import pytest

_DIR = tempfile.mkdtemp(prefix="ytshim-test-")
atexit.register(shutil.rmtree, _DIR, True)
os.environ.setdefault("META_DB_PATH", os.path.join(_DIR, "meta.db"))
# Importing app must not start the unpack thread in every test; the tests of it turn it on.
os.environ.setdefault("YTDLP_UNPACK", "0")


@pytest.fixture(autouse=True)
def fresh_cooldown(monkeypatch):
    """The shim's rate-limit cooldown, new for each test once a test module imported app."""
    shim = sys.modules.get("app")
    if shim is not None:
        monkeypatch.setattr(shim, "_COOLDOWN", shim.Cooldown(60, 900))
