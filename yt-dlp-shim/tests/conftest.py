"""The shim's lookup cache goes to a temporary file in tests, never to the deploy path, and the
background unpack of yt-dlp is off unless a test turns it on."""
import atexit
import os
import shutil
import tempfile

_DIR = tempfile.mkdtemp(prefix="ytshim-test-")
atexit.register(shutil.rmtree, _DIR, True)
os.environ.setdefault("META_DB_PATH", os.path.join(_DIR, "meta.db"))
# Importing app must not start the unpack thread in every test; the tests of it turn it on.
os.environ.setdefault("YTDLP_UNPACK", "0")
