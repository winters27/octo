"""Runs yt-dlp from an unpacked copy of its zip.

yt-dlp is one zipapp. Python never keeps bytecode for a module imported from a zip, so every start
of the zip compiles yt-dlp again (about 2 s on a small CPU). An unpacked folder keeps its bytecode
beside the sources and starts in about a third of that. The zip stays the one thing that is
installed, seeded and updated (yt-dlp's own updater works only on the zip); this module makes the
folder, and app.py decides when to run it.

Nothing here runs at import: no thread, no logging setup, no file access.

A folder is named yt-dlp-unpacked-<first 16 hex of the zip's sha256>. It is made in a sibling named
<that>.partial-<random>, checked (it must print the zip's own version), given a lock file and then,
last, a marker file, and renamed into place, so a folder with its final name and the marker is
whole. A folder without the marker is never used.

Locks: a shim that runs from a folder holds a shared flock on <folder>/.octo-lock for as long as it
lives. Pruning takes the exclusive lock without waiting and removes the folder only when it got it.
A folder whose lock cannot be checked (no flock on this system, no lock file, any error) is never
removed.
"""
from __future__ import annotations

import compileall
import hashlib
import io
import logging
import os
import shutil
import subprocess
import sys
import time
import uuid
import zipfile
from typing import Optional

try:
    import fcntl
except ImportError:  # no flock here (Windows): nothing is ever pruned and nothing is locked
    fcntl = None

log = logging.getLogger("ytdlp-shim.unpack")

PREFIX = "yt-dlp-unpacked-"
MARKER = ".octo-unpacked"
LOCK_FILE = ".octo-lock"
PARTIAL = ".partial-"
# A partial folder this old belongs to an unpack that died.
PARTIAL_MAX_AGE_SEC = 3600
VERIFY_TIMEOUT_SEC = 120
# What yt-dlp reads from beside its own file, and so would no longer find beside an unpacked copy.
BESIDE_FILES = ("yt-dlp.conf", "yt-dlp-plugins")


class FolderBusy(Exception):
    """Another process holds the folder's exclusive lock: it is being removed."""


class Hold:
    """A shared lock on a folder's lock file, or none when this system cannot lock."""

    def __init__(self, fd: Optional[int]):
        self._fd = fd

    def release(self) -> None:
        fd, self._fd = self._fd, None
        if fd is not None:
            try:
                os.close(fd)
            except OSError:
                pass


def hash_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()[:16]


def zip_hash(zip_path: str) -> Optional[str]:
    """The hash of the zip's bytes, or None when it cannot be read."""
    try:
        with open(zip_path, "rb") as fh:
            return hash_bytes(fh.read())
    except OSError:
        return None


def folder_name(wanted_hash: str) -> str:
    return PREFIX + wanted_hash


def command(folder: str) -> list[str]:
    """The command that starts yt-dlp from the folder."""
    return [sys.executable, os.path.join(folder, "__main__.py")]


def read_version(cmd: list[str], timeout: int = VERIFY_TIMEOUT_SEC) -> str:
    """What `cmd --version` prints, or "" when it fails or takes too long."""
    try:
        cp = subprocess.run([*cmd, "--version"], capture_output=True, text=True,
                            timeout=timeout, check=False)
    except (OSError, subprocess.TimeoutExpired) as e:
        log.warning("could not read the version of %s: %s", " ".join(cmd), e)
        return ""
    return cp.stdout.strip() if cp.returncode == 0 else ""


def is_ready(folder: str) -> bool:
    """True for a whole folder: its marker (written last) and its entry point are there."""
    return (os.path.isfile(os.path.join(folder, MARKER))
            and os.path.isfile(os.path.join(folder, "__main__.py")))


def find_ready(wanted_hash: str, roots: list[str]) -> Optional[str]:
    """The whole folder for this hash in the first root that has one."""
    for root in roots:
        path = os.path.join(root, folder_name(wanted_hash))
        if is_ready(path):
            return path
    return None


def beside_zip(zip_path: str) -> list[str]:
    """The files yt-dlp reads from beside its own file that exist beside the zip."""
    here = os.path.dirname(os.path.abspath(zip_path))
    return [name for name in BESIDE_FILES if os.path.exists(os.path.join(here, name))]


def _writable(folder: str) -> bool:
    return os.path.isdir(folder) and os.access(folder, os.W_OK | os.X_OK)


def pick_root(zip_path: str, state_dir: str) -> Optional[str]:
    """Where folders go: beside the zip when that folder is writable, else the state folder."""
    beside = os.path.dirname(os.path.abspath(zip_path))
    if _writable(beside):
        return beside
    try:
        os.makedirs(state_dir, exist_ok=True)
    except OSError:
        return None
    return state_dir if _writable(state_dir) else None


def unpack(zip_path: str, root: str, wanted_hash: Optional[str], version: str,
           reuse_roots: tuple | list = (), bytecode: bool = False) -> Optional[str]:
    """The whole folder for the zip whose bytes hash to `wanted_hash`, or None.

    A whole folder of that hash in `root` or `reuse_roots` is returned as it is, whatever
    `version` is. Otherwise the zip is read once, must still hash to `wanted_hash`, is extracted
    into a partial sibling, compiled when `bytecode` is set (a failure fails the unpack), run as
    `--version` (it must print `version`), given its lock file and marker, and renamed into place.
    Any failure removes the partial and returns None.
    """
    ready = find_ready(wanted_hash or "", [root, *reuse_roots])
    if ready:
        return ready
    if not version:
        log.warning("yt-dlp zip %s printed no version, so an unpacked copy of it cannot be checked "
                    "and none is made", zip_path)
        return None
    final = os.path.join(root, folder_name(wanted_hash or ""))
    partial = f"{final}{PARTIAL}{uuid.uuid4().hex}"
    try:
        with open(zip_path, "rb") as fh:
            data = fh.read()
        if hash_bytes(data) != wanted_hash:
            log.info("yt-dlp zip %s changed while it was read, so no copy is made of this one",
                     zip_path)
            return None
        os.makedirs(partial)
        with zipfile.ZipFile(io.BytesIO(data)) as archive:
            archive.extractall(partial)
        if not os.path.isfile(os.path.join(partial, "__main__.py")):
            raise RuntimeError("the zip has no __main__.py")
        if bytecode and not compileall.compile_dir(partial, ddir=final, quiet=1, force=True,
                                                   workers=0):
            raise RuntimeError("compiling its bytecode failed")
        got = read_version(command(partial))
        if got != version:
            raise RuntimeError(f"the copy printed {got or 'no version'}, the zip {version}")
        open(os.path.join(partial, LOCK_FILE), "wb").close()
        if os.path.isdir(final) and not is_ready(final):
            shutil.rmtree(final, ignore_errors=True)
        with open(os.path.join(partial, MARKER), "w", encoding="utf-8") as fh:
            fh.write(version + "\n")
        os.rename(partial, final)
        return final
    except Exception as e:
        log.warning("could not unpack yt-dlp %s into %s: %s", zip_path, final, e)
        shutil.rmtree(partial, ignore_errors=True)
        return final if is_ready(final) else None


def clean_partials(root: str, max_age: float = PARTIAL_MAX_AGE_SEC) -> list[str]:
    """Removes partial folders older than `max_age` seconds (an unpack that died)."""
    try:
        names = os.listdir(root)
    except OSError:
        return []
    cutoff = time.time() - max_age
    removed = []
    for name in sorted(names):
        if not (name.startswith(PREFIX) and PARTIAL in name):
            continue
        path = os.path.join(root, name)
        try:
            if not os.path.isdir(path) or os.path.getmtime(path) >= cutoff:
                continue
        except OSError:
            continue
        shutil.rmtree(path, ignore_errors=True)
        removed.append(name)
    return removed


def folders_in(root: str) -> list[str]:
    """The names of the unpacked folders in `root`, partials left out."""
    try:
        names = os.listdir(root)
    except OSError:
        return []
    return [name for name in names
            if name.startswith(PREFIX) and PARTIAL not in name
            and os.path.isdir(os.path.join(root, name))]


def _try_exclusive(folder: str) -> Optional[int]:
    """The descriptor holding the folder's exclusive lock, or None when it is held by another or
    cannot be checked."""
    if fcntl is None:
        return None
    try:
        fd = os.open(os.path.join(folder, LOCK_FILE), os.O_RDONLY)
    except OSError:
        return None
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        os.close(fd)
        return None
    return fd


def prune(root: str, keep: set[str]) -> list[str]:
    """Removes every unpacked folder in `root` whose name is not in `keep` and that nobody holds.
    A folder whose lock cannot be checked stays. Returns the names removed."""
    removed = []
    for name in sorted(folders_in(root)):
        if name in keep:
            continue
        path = os.path.join(root, name)
        fd = _try_exclusive(path)
        if fd is None:
            log.info("unpacked yt-dlp %s left alone: in use, or its lock cannot be checked", path)
            continue
        try:
            shutil.rmtree(path, ignore_errors=True)
        finally:
            os.close(fd)
        if not os.path.exists(path):
            removed.append(name)
    return removed


def hold(folder: str) -> Hold:
    """Takes a shared lock on the folder and returns it; the caller keeps it while it may run
    from the folder. Raises FolderBusy when the folder is being removed. Where locking is not
    possible (no flock, no lock file, an error) it returns a Hold that holds nothing: such a
    folder is never pruned either."""
    if fcntl is None:
        return Hold(None)
    try:
        fd = os.open(os.path.join(folder, LOCK_FILE), os.O_RDONLY)
    except OSError as e:
        log.info("no lock taken on %s: %s", folder, e)
        return Hold(None)
    try:
        fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
    except BlockingIOError:
        os.close(fd)
        raise FolderBusy(folder)
    except OSError as e:
        os.close(fd)
        log.info("no lock taken on %s: %s", folder, e)
        return Hold(None)
    return Hold(fd)
