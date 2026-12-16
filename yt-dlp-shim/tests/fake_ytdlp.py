"""A zipapp shaped like yt-dlp's release file: a shebang line, then a zip with __main__.py at its
root and the yt_dlp package beside it. Run for real by the tests of the unpacked run.

The fake records every start as a JSON line in the file named by FAKE_YTDLP_LOG (whether it ran
from a zip, where from, and its arguments), prints its version for --version, and on -U rewrites
its own zip to the version named by FAKE_YTDLP_NEXT. Run from an unpacked folder, -U refuses as
yt-dlp's updater does for a manual build. FAKE_YTDLP_BREAK_UNPACKED makes an unpacked copy exit 3.
FAKE_YTDLP_FAIL makes every other run print it to stderr and exit 1, as yt-dlp ends a run YouTube
refused.
"""
import os
import sys
import zipfile

MAIN = '''#!/usr/bin/env python3
# Execute with
# $ python3 -m yt_dlp
import sys

if __package__ is None and not getattr(sys, 'frozen', False):
    # direct call of __main__.py
    import os.path
    path = os.path.realpath(os.path.abspath(__file__))
    sys.path.insert(0, os.path.dirname(os.path.dirname(path)))

import yt_dlp

if __name__ == '__main__':
    yt_dlp.main()
'''

INIT = r'''
import json
import os
import shutil
import sys
import zipfile

from .version import __version__


def _where():
    here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    return os.path.isfile(here) and zipfile.is_zipfile(here), here


def _update(path, version):
    with open(path, "rb") as fh:
        first = fh.readline()
    with zipfile.ZipFile(path) as old:
        entries = [(name, old.read(name)) for name in old.namelist()]
    tmp = path + ".new"
    with open(tmp, "wb") as out:
        out.write(first)
        with zipfile.ZipFile(out, "w") as new:
            for name, data in entries:
                if name == "yt_dlp/version.py":
                    data = ('__version__ = "%s"\n' % version).encode()
                new.writestr(name, data)
    shutil.copymode(path, tmp)
    os.replace(tmp, path)


def main():
    args = sys.argv[1:]
    zipped, here = _where()
    log = os.environ.get("FAKE_YTDLP_LOG")
    if log:
        with open(log, "a", encoding="utf-8") as fh:
            fh.write(json.dumps({"zipped": zipped, "where": here, "args": args}) + "\n")
    if not zipped and os.environ.get("FAKE_YTDLP_BREAK_UNPACKED"):
        sys.exit(3)
    if "--version" in args:
        print(__version__)
        return
    if "-U" in args:
        if not zipped:
            print("You installed yt-dlp from a manual build or with a package manager", file=sys.stderr)
            sys.exit(1)
        _update(here, os.environ["FAKE_YTDLP_NEXT"])
        return
    fail = os.environ.get("FAKE_YTDLP_FAIL")
    if fail:
        print(fail, file=sys.stderr)
        sys.exit(1)
    stream_lines = os.environ.get("FAKE_YTDLP_STREAM_LINES")
    if stream_lines:
        import time
        n = int(stream_lines)
        pad = "x" * int(os.environ.get("FAKE_YTDLP_STREAM_PAD", "0"))
        delay = float(os.environ.get("FAKE_YTDLP_STREAM_DELAY", "0"))
        for i in range(n):
            sys.stdout.write(json.dumps({"id": f"vid{i:08d}", "title": f"Song {i} {pad}"}) + "\n")
            sys.stdout.flush()
            if delay > 0:
                time.sleep(delay)
        return
    print("ok")
'''


def make_zip(path, version):
    """Writes the fake yt-dlp for `version` at `path` (executable, shebang first)."""
    path = str(path)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    # Pin DOS zip entry timestamps so repeated calls for the same version hash identically across
    # wall-clock second boundaries.
    stamp = (2026, 1, 1, 0, 0, 0)
    with open(path, "wb") as out:
        out.write(("#!%s\n" % sys.executable).encode())
        with zipfile.ZipFile(out, "w") as archive:
            archive.writestr(zipfile.ZipInfo("__main__.py", stamp), MAIN)
            archive.writestr(zipfile.ZipInfo("yt_dlp/__init__.py", stamp), INIT)
            archive.writestr(zipfile.ZipInfo("yt_dlp/version.py", stamp), '__version__ = "%s"\n' % version)
            # Imported by nothing, so only a compile step leaves bytecode for it.
            archive.writestr(zipfile.ZipInfo("yt_dlp/unused.py", stamp), "X = 1\n")
    os.chmod(path, 0o755)
