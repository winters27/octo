"""ytdlp_unpack: the folder is whole or absent, never run half-made, and pruning never touches a folder
another shim holds or one whose lock cannot be checked. Runs a real zipapp (tests/fake_ytdlp.py)."""
import os
import sys
import time

import pytest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
sys.path.insert(0, os.path.dirname(__file__))

import fake_ytdlp  # noqa: E402
import ytdlp_unpack as unpack  # noqa: E402

pytestmark = pytest.mark.skipif(os.name == "nt", reason="runs a zipapp through its shebang line")

V1, V2, V3 = "2026.01.01", "2026.02.02", "2026.03.03"


@pytest.fixture
def zips(tmp_path):
    def make(version):
        path = tmp_path / "zips" / version / "yt-dlp"
        fake_ytdlp.make_zip(path, version)
        return str(path)
    return make


def make_folder(zips, root, version, **kwargs):
    path = zips(version)
    return unpack.unpack(path, str(root), unpack.zip_hash(path), version, **kwargs)


def test_unpack_makes_a_whole_folder_named_by_the_hash(zips, tmp_path):
    root = tmp_path / "root"
    path = zips(V1)
    folder = unpack.unpack(path, str(root), unpack.zip_hash(path), V1)

    assert folder == str(root / (unpack.PREFIX + unpack.zip_hash(path)))
    assert unpack.is_ready(folder)
    assert os.path.isfile(os.path.join(folder, unpack.LOCK_FILE))
    assert unpack.read_version(unpack.command(folder)) == V1
    assert os.listdir(root) == [os.path.basename(folder)]


def test_a_whole_folder_is_reused_even_when_the_zip_prints_no_version(zips, tmp_path):
    folder = make_folder(zips, tmp_path / "root", V1)
    marker = os.path.join(folder, unpack.MARKER)
    stamp = os.path.getmtime(marker)
    path = zips(V1)

    again = unpack.unpack(path, str(tmp_path / "root"), unpack.zip_hash(path), "")

    assert again == folder
    assert os.path.getmtime(marker) == stamp


def test_without_a_version_and_without_a_folder_nothing_is_made(zips, tmp_path):
    path = zips(V1)
    assert unpack.unpack(path, str(tmp_path / "root"), unpack.zip_hash(path), "") is None
    assert not (tmp_path / "root").exists()


def test_a_folder_without_the_marker_is_never_reused(zips, tmp_path):
    path = zips(V1)
    wanted = unpack.zip_hash(path)
    unmarked = tmp_path / "root" / (unpack.PREFIX + wanted)
    unmarked.mkdir(parents=True)
    (unmarked / "__main__.py").write_text("raise SystemExit('poison')\n")

    assert unpack.find_ready(wanted, [str(tmp_path / "root")]) is None
    folder = unpack.unpack(path, str(tmp_path / "root"), wanted, V1)

    assert folder == str(unmarked)
    assert unpack.is_ready(folder)
    assert unpack.read_version(unpack.command(folder)) == V1


def test_a_partial_folder_is_never_found_as_ready(zips, tmp_path):
    partial = tmp_path / "root" / (unpack.PREFIX + "abc" + unpack.PARTIAL + "1")
    partial.mkdir(parents=True)
    (partial / "__main__.py").write_text("")
    (partial / unpack.MARKER).write_text("x\n")

    assert unpack.find_ready("abc", [str(tmp_path / "root")]) is None
    assert unpack.folders_in(str(tmp_path / "root")) == []


def test_a_copy_that_prints_another_version_is_discarded(zips, tmp_path, monkeypatch):
    monkeypatch.setattr(unpack, "read_version", lambda cmd, timeout=0: "something else")
    path = zips(V1)

    assert unpack.unpack(path, str(tmp_path / "root"), unpack.zip_hash(path), V1) is None
    assert os.listdir(tmp_path / "root") == []


def test_a_zip_that_is_not_a_zip_makes_nothing(tmp_path):
    bad = tmp_path / "yt-dlp"
    bad.write_bytes(b"not a zip")

    assert unpack.unpack(str(bad), str(tmp_path / "root"), unpack.zip_hash(str(bad)), V1) is None
    assert os.listdir(tmp_path / "root") == []


def test_a_zip_that_changed_after_it_was_hashed_makes_nothing(zips, tmp_path):
    path = zips(V1)

    assert unpack.unpack(path, str(tmp_path / "root"), unpack.zip_hash(zips(V2)), V1) is None
    assert not (tmp_path / "root").exists()


def test_bytecode_is_compiled_when_asked(zips, tmp_path):
    folder = make_folder(zips, tmp_path / "root", V1, bytecode=True)

    cache = os.path.join(folder, "yt_dlp", "__pycache__")
    assert any(name.startswith("unused.cpython-") and name.endswith(".pyc")
               for name in os.listdir(cache))


def test_find_ready_looks_in_every_root(zips, tmp_path):
    baked = make_folder(zips, tmp_path / "baked", V1)
    wanted = unpack.zip_hash(zips(V1))

    assert unpack.find_ready(wanted, [str(tmp_path / "root"), str(tmp_path / "baked")]) == baked
    assert unpack.find_ready("0" * 16, [str(tmp_path / "baked")]) is None


def test_zip_hash_is_sixteen_hex_and_none_for_a_missing_file(zips, tmp_path):
    wanted = unpack.zip_hash(zips(V1))

    assert len(wanted) == 16 and int(wanted, 16) >= 0
    assert unpack.zip_hash(str(tmp_path / "missing")) is None
    assert unpack.zip_hash(zips(V1)) != unpack.zip_hash(zips(V2))


def test_beside_zip_names_a_conf_and_a_plugins_folder(tmp_path):
    (tmp_path / "yt-dlp").write_bytes(b"")
    assert unpack.beside_zip(str(tmp_path / "yt-dlp")) == []

    (tmp_path / "yt-dlp.conf").write_text("--no-mtime\n")
    (tmp_path / "yt-dlp-plugins").mkdir()
    assert unpack.beside_zip(str(tmp_path / "yt-dlp")) == ["yt-dlp.conf", "yt-dlp-plugins"]


def test_the_root_is_beside_the_zip_when_writable_else_the_state_folder(tmp_path, monkeypatch):
    beside = tmp_path / "bin"
    beside.mkdir()
    zip_path = str(beside / "yt-dlp")
    state = tmp_path / "state"

    assert unpack.pick_root(zip_path, str(state)) == str(beside)

    monkeypatch.setattr(unpack, "_writable", lambda folder: folder != str(beside))
    assert unpack.pick_root(zip_path, str(state)) == str(state)
    assert state.is_dir()

    monkeypatch.setattr(unpack, "_writable", lambda folder: False)
    assert unpack.pick_root(zip_path, str(state)) is None


def test_clean_partials_removes_only_old_ones(tmp_path):
    old = tmp_path / (unpack.PREFIX + "aa" + unpack.PARTIAL + "1")
    fresh = tmp_path / (unpack.PREFIX + "bb" + unpack.PARTIAL + "2")
    whole = tmp_path / (unpack.PREFIX + "cc")
    for folder in (old, fresh, whole):
        folder.mkdir()
    ago = time.time() - 2 * 3600
    os.utime(old, (ago, ago))
    os.utime(whole, (ago, ago))

    assert unpack.clean_partials(str(tmp_path)) == [old.name]
    assert not old.exists() and fresh.exists() and whole.exists()


def test_prune_keeps_the_named_folders_and_removes_the_rest(zips, tmp_path):
    root = tmp_path / "root"
    one, two, three = (make_folder(zips, root, v) for v in (V1, V2, V3))
    (root / "other").mkdir()

    removed = unpack.prune(str(root), {os.path.basename(two)})

    assert sorted(removed) == sorted([os.path.basename(one), os.path.basename(three)])
    assert os.path.isdir(two) and (root / "other").is_dir()
    assert not os.path.exists(one) and not os.path.exists(three)


def test_prune_leaves_a_folder_another_shim_holds(zips, tmp_path):
    root = tmp_path / "root"
    held_folder = make_folder(zips, root, V1)
    kept = make_folder(zips, root, V2)
    holder = unpack.hold(held_folder)

    assert unpack.prune(str(root), {os.path.basename(kept)}) == []
    assert os.path.isdir(held_folder)

    holder.release()
    assert unpack.prune(str(root), {os.path.basename(kept)}) == [os.path.basename(held_folder)]


def test_prune_leaves_a_folder_with_no_lock_file(zips, tmp_path):
    root = tmp_path / "root"
    folder = make_folder(zips, root, V1)
    kept = make_folder(zips, root, V2)
    os.remove(os.path.join(folder, unpack.LOCK_FILE))

    assert unpack.prune(str(root), {os.path.basename(kept)}) == []
    assert os.path.isdir(folder)


def test_prune_removes_nothing_where_locks_cannot_be_checked(zips, tmp_path, monkeypatch):
    root = tmp_path / "root"
    folder = make_folder(zips, root, V1)
    kept = make_folder(zips, root, V2)
    monkeypatch.setattr(unpack, "fcntl", None)

    assert unpack.prune(str(root), {os.path.basename(kept)}) == []
    assert os.path.isdir(folder)


def test_a_folder_being_pruned_cannot_be_held(zips, tmp_path):
    folder = make_folder(zips, tmp_path / "root", V1)
    fd = unpack._try_exclusive(folder)
    try:
        assert fd is not None
        with pytest.raises(unpack.FolderBusy):
            unpack.hold(folder)
    finally:
        os.close(fd)
    unpack.hold(folder).release()


def test_hold_where_locks_are_not_possible_holds_nothing_and_does_not_fail(zips, tmp_path, monkeypatch):
    folder = make_folder(zips, tmp_path / "root", V1)
    monkeypatch.setattr(unpack, "fcntl", None)

    unpack.hold(folder).release()
