"""Check incremental local saves against bytes read directly from disk."""

import ctypes
import json
import mmap
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import time
import unittest


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLOW_BIN", ROOT / "target/debug/flow")).resolve()


def files_read(directory, action):
    """Use Linux IN_ACCESS to observe file reads, independent of elapsed time."""
    libc = ctypes.CDLL(None, use_errno=True)
    libc.inotify_add_watch.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_uint32]
    fd = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
    if fd < 0:
        raise OSError(ctypes.get_errno(), "inotify_init1")
    try:
        access, overflow = 0x1, 0x4000
        if libc.inotify_add_watch(fd, os.fsencode(directory), access) < 0:
            raise OSError(ctypes.get_errno(), "inotify_add_watch")
        action()
        names = set()
        event = struct.Struct("=iIII")
        while True:
            try:
                batch = os.read(fd, 65536)
            except BlockingIOError:
                return names
            offset = 0
            while offset < len(batch):
                _, mask, _, size = event.unpack_from(batch, offset)
                offset += event.size
                if mask & overflow:
                    raise AssertionError("inotify event queue overflow")
                if mask & access and size:
                    names.add(os.fsdecode(batch[offset:offset + size].rstrip(b"\0")))
                offset += size
    finally:
        os.close(fd)


def snapshot(root):
    """Read all working files and link targets without consulting Flow."""
    files = {}
    for folder, dirs, names in os.walk(root):
        if Path(folder) == root:
            dirs.remove(".flow")
        for name in names:
            path = Path(folder) / name
            relative = path.relative_to(root).as_posix()
            if path.is_symlink():
                files[relative] = ("link", os.readlink(path))
            else:
                mode = "executable" if path.stat().st_mode & 0o100 else "regular"
                files[relative] = (mode, path.read_bytes())
    return files


@unittest.skipUnless(sys.platform == "linux", "Linux incremental file index")
class IncrementalSave(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.env = {"HOME": temp.name, "PATH": "", "LANG": "C"}
        self.root = Path(temp.name) / "project"
        self.root.mkdir()
        self.flow("init")
        self.flow("workspace", "create", "empty")
        self.src = self.root / "src"
        self.src.mkdir()
        for i in range(96):
            (self.src / f"f{i}").write_bytes(f"file {i:02}\n".encode())
        (self.src / "large").write_bytes(bytes(range(256)) * 512)
        self.base = snapshot(self.root)
        # Leave at least one filesystem clock tick between the last edit
        # and the first save. Ambiguously recent files must be read again.
        time.sleep(0.02)
        self.first = self.save("initial")

    def flow(self, *args):
        result = subprocess.run(
            [BIN, *args], cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
            capture_output=True, timeout=15,
        )
        self.assertEqual(result.returncode, 0, (args, result.stderr))
        return result.stdout

    def data(self, *args):
        return json.loads(self.flow("--json", *args))

    def save(self, message):
        return self.data("save", message)["id"]

    def check_saved(self, expected, ignored=None):
        ignored = ignored or {}
        self.assertEqual(self.data("status")["local_changes"], [])
        self.flow("doctor")
        # Reconstruct the entire snapshot. Comparing against an unchanged
        # working copy could conceal omissions in the published revision.
        self.flow("switch", "empty")
        self.assertEqual(snapshot(self.root), ignored)
        # This workspace has no .flowignore, so local-only files have to be
        # moved before returning. They must not reappear from saved data.
        for name in ignored:
            (self.root / name).replace(self.root.parent / Path(name).name)
        self.flow("switch", "default")
        tracked = {p: v for p, v in expected.items() if p not in ignored}
        self.assertEqual(snapshot(self.root), tracked)

    def test_successive_saves_read_only_changed_files(self):
        changed = self.src / "f3"
        # Each edit uses the index kept by the previous save, starting
        # immediately after the initial snapshot, with no status or diff.
        for data in (b"edited\n", b"again!\n"):
            changed.write_bytes(data)
            observed = files_read(self.src, lambda: self.save("one edit"))
            self.assertIn(changed.name, observed, "failed to observe the changed file")
            self.assertEqual(len(observed), 1, "save reread clean files")
            self.assertEqual(self.flow("show", "HEAD", "src/f3"), data)

    def test_same_size_edits_with_original_mtime(self):
        self.data("status")
        for name in ["f0", "f1", "large"]:
            file = self.src / name
            old = file.stat()
            target = self.src / "replacement" if name == "f1" else file
            target.write_bytes(b"x" * old.st_size)
            os.utime(target, ns=(old.st_atime_ns, old.st_mtime_ns))
            if target != file:
                target.replace(file)
            self.assertEqual(file.stat().st_mtime_ns, old.st_mtime_ns)
            self.assertEqual(file.stat().st_ino == old.st_ino, name != "f1")
        expected = snapshot(self.root)
        self.save("same length")
        self.check_saved(expected)

    def test_parallel_scan_preserves_edits_in_separate_subtrees(self):
        # Cross the 512-entry parallel walk threshold. Repeated contents
        # exercise independent path identities sharing one stored object.
        groups = [self.root / f"group-{i}" for i in range(6)]
        for folder in groups:
            folder.mkdir()
            for i in range(80):
                (folder / f"unit-{i}").write_text(f"unit {i}\n")
        self.save("multiple subtrees")
        self.data("status")
        (groups[0] / "unit-0").unlink()
        (groups[1] / "unit-0").write_text("new contents")
        (groups[2] / "fresh").write_text("new contents")
        (groups[3] / "unit-0").chmod(0o755)
        (groups[4] / "unit-0").rename(groups[5] / "moved")
        expected = snapshot(self.root)
        self.save("edit separate subtrees")
        self.check_saved(expected)

    def test_mixed_edits_match_full_scan_and_history(self):
        self.data("status")
        (self.src / "f0").unlink()
        (self.src / "f1").chmod(0o755)
        (self.src / "f2").unlink()
        (self.src / "f2").symlink_to("f1")
        (self.src / "f3").rename(self.src / "moved")
        (self.src / "new").write_bytes(b"\0binary\xff")
        expected = snapshot(self.root)
        changes = {p for p in self.base.keys() | expected.keys()
                   if self.base.get(p) != expected.get(p)}
        self.assertEqual({row["path"] for row in self.data("diff")}, changes)
        second = self.save("mixed")
        self.assertEqual(set(self.data("show", second)["changes"]), changes)
        self.check_saved(expected)
        link = self.src / "f2"
        link.unlink()
        link.symlink_to("f4")
        third = self.save("retarget link")
        self.assertEqual(self.flow("show", third, "src/f2"), b"f4")
        self.flow("restore", self.first)
        self.assertEqual(snapshot(self.root), self.base)
        restored = self.save("bring back base")
        self.assertEqual([r["id"] for r in self.data("history", "--limit", "4")],
                         [restored, third, second, self.first])
        self.assertEqual(self.flow("show", second, "src/new"), b"\0binary\xff")
        self.check_saved(self.base)

    def test_new_ignore_rules_do_not_hide_tracked_edits(self):
        self.data("status")
        (self.root / ".flowignore").write_text("src/\n")
        (self.src / "f0").write_text("still tracked")
        (self.src / "f1").unlink()
        (self.src / "extra").write_text("local")
        (self.root / ".env").write_text("local")
        expected = snapshot(self.root)
        self.save("ignore future files")
        ignored = {path: expected[path] for path in ("src/extra", ".env")}
        self.check_saved(expected, ignored)

    def test_stale_and_damaged_index_cannot_hide_edits(self):
        self.data("status")
        index = self.root / ".flow" / "inspect-v1"
        stale = index.read_bytes()
        altered = bytearray(stale)
        altered[len(altered) // 2] ^= 1
        file = self.src / "f0"
        old = file.stat()
        file.write_bytes(b"seeded\n")
        self.save("advance past saved index")
        cases = {"stale": stale, "truncated": stale[:-1], "corrupt": altered, "absent": None}
        for i, (name, contents) in enumerate(cases.items()):
            with self.subTest(index=name):
                if contents is None:
                    index.unlink(missing_ok=True)
                else:
                    index.write_bytes(contents)
                # Do not run status or diff first. The saving process has to
                # handle this index itself, including a valid but stale copy.
                fresh = f"edit {i:02}\n".encode()
                file.write_bytes(fresh)
                os.utime(file, ns=(old.st_atime_ns, old.st_mtime_ns))
                revision = self.save(name)
                self.assertEqual(self.flow("show", revision, "src/f0"), fresh)
        self.check_saved(snapshot(self.root))

    def test_unchanged_stat_after_writable_mapping_and_verify(self):
        path = self.src / "f7"
        with path.open("r+b") as file, mmap.mmap(file.fileno(), 0) as view:
            # Dirty the page without changing its bytes and allow Flow to cache
            # its timestamp. The next store may cause no further timestamp change.
            view[:] = view[:]
            time.sleep(2.1)
            self.flow("status")
            view[:] = b"mapped!\n"
        self.assertIn(b"src/f7", self.flow("status", "--verify"))
        self.assertIn(b"mapped!", self.flow("diff", "--verify"))
        self.flow("save", "--verify", "mapped write")
        self.assertEqual(self.flow("show", "HEAD", "src/f7"), b"mapped!\n")

    def test_verified_save_reads_every_file_without_inspection(self):
        (self.src / "f4").write_bytes(b"edit\n")
        observed = files_read(self.src, lambda: self.flow("save", "read everything", "--verify"))
        self.assertEqual(observed, {p.name for p in self.src.iterdir()})

    def test_index_symlink_is_never_written_through(self):
        self.data("status")
        index = self.root / ".flow" / "inspect-v1"
        outside = self.root.parent / "unrelated"
        outside.write_bytes(b"private")
        index.unlink(missing_ok=True)
        index.symlink_to(outside)
        (self.src / "f1").write_bytes(b"edited\n")
        saved = self.save("unavailable cache")
        self.assertEqual(self.flow("show", saved, "src/f1"), b"edited\n")
        self.assertEqual(outside.read_bytes(), b"private")


if __name__ == "__main__":
    unittest.main()
