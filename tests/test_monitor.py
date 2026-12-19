"""Linux monitor correctness through the installed CLI and real filesystem."""

import json
import mmap
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import tempfile
import unittest

if __package__:
    from .monitor_workers import adopt_workers, reap_worker
else:
    from monitor_workers import adopt_workers, reap_worker


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLOW_BIN", ROOT / "target/debug/flow")).resolve()


def snapshot(root):
    """Build the expected tree from file bytes, executable bits and link text."""
    tree = {}
    for folder, dirs, names in os.walk(root):
        if Path(folder) == root:
            dirs.remove(".flow")
        for name in names + dirs:
            path = Path(folder) / name
            relative = path.relative_to(root).as_posix()
            if path.is_symlink():
                tree[relative] = (0o120000, os.fsencode(os.readlink(path)))
            elif path.is_file():
                mode = 0o100755 if path.stat().st_mode & 0o100 else 0o100644
                tree[relative] = (mode, path.read_bytes())
    return tree


def changes(before, after):
    return {
        p: "deleted" if p not in after else "added" if p not in before else "modified"
        for p in before.keys() | after.keys() if before.get(p) != after.get(p)
    }


@unittest.skipUnless(
    sys.platform == "linux" and hasattr(os, "pidfd_open") and hasattr(signal, "pidfd_send_signal"),
    "Linux with pidfd support for isolated monitor cleanup",
)
class Monitor(unittest.TestCase):
    def setUp(self):
        adopt_workers(self)
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        self.root = self.home / "checkout"
        self.root.mkdir()
        self.env = {"HOME": temp.name, "PATH": "", "LANG": "C"}
        self.history = [self.data("init")["head"]]
        self.workers = []
        self.flow("workspace", "create", "empty")
        self.src = self.root / "src"
        self.src.mkdir()
        self.file = self.src / "main"
        self.file.write_bytes(b"first\n")
        (self.src / "other").write_bytes(b"\x00\xff")
        (self.root / "notes").write_text("initial")
        self.saved = {}
        self.seed = self.save("initial files")
        self.initial = self.saved

    def run_cli(self, *args):
        return subprocess.run(
            [BIN, *args], cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
            capture_output=True, timeout=15,
        )

    def flow(self, *args):
        result = self.run_cli(*args)
        self.assertEqual(result.returncode, 0, (args, result.stdout, result.stderr))
        return result.stdout

    def data(self, *args):
        return json.loads(self.flow("--json", *args))

    def start(self):
        if not self.workers:
            self.addCleanup(self.shutdown)
        info = self.data("monitor", "start")
        self.assertTrue(info["running"])
        self.assertGreater(info["pid"], 1)
        # Pin the exact process so cleanup can never signal a recycled PID.
        self.assertTrue(Path(f"/proc/{info['pid']}/exe").samefile(BIN))
        self.workers.append(os.pidfd_open(info["pid"]))
        self.assertTrue(info["ready"])
        return info

    def shutdown(self):
        try:
            self.flow("monitor", "stop")
        finally:
            leaked = False
            for fd in self.workers:
                try:
                    if not select.select([fd], [], [], 3)[0]:
                        signal.pidfd_send_signal(fd, signal.SIGKILL)
                        select.select([fd], [], [], 3)
                        leaked = True
                finally:
                    reap_worker(fd)
                    os.close(fd)
            self.assertFalse(leaked, "monitor worker remained live after stop")

    def expected(self, ignored):
        files = snapshot(self.root)
        for path in ignored:
            del files[path]
        return files

    def inspect(self, ignored=()):
        expected = changes(self.saved, self.expected(ignored))
        for rows in (self.data("status")["local_changes"], self.data("diff")):
            self.assertEqual({row["path"]: row["kind"] for row in rows}, expected)

    def save(self, message, ignored=()):
        # No implicit status or diff. Each save must see pending edits itself.
        expected = self.expected(ignored)
        revision = self.data("save", message)["id"]
        patch = self.data("show", revision)["changes"]
        self.assertEqual(set(patch), set(changes(self.saved, expected)))
        for path, entry in patch.items():
            if path in expected:
                self.assertEqual(entry["mode"], expected[path][0], path)
                self.assertEqual(self.flow("show", revision, path), expected[path][1], path)
            else:
                self.assertIsNone(entry)
        history = self.data("history")
        self.assertEqual(history[0]["parents"], self.history[:1])
        self.history.insert(0, revision)
        self.assertEqual([r["id"] for r in history], self.history)
        self.saved = expected
        return revision

    def materialize(self):
        # Forget all working bytes and recreate them from saved objects.
        self.flow("switch", "empty")
        self.assertEqual(snapshot(self.root), {})
        self.assertEqual(self.data("status")["local_changes"], [])
        self.flow("switch", "default")
        self.assertEqual(snapshot(self.root), self.saved)
        self.inspect()
        self.flow("doctor")

    def test_direct_save_and_repeated_inspection(self):
        info = self.start()
        old = self.file.stat()
        self.file.write_bytes(b"again\n")
        os.utime(self.file, ns=(old.st_atime_ns, old.st_mtime_ns))
        self.save("same size and mtime")
        after = self.data("monitor", "status")
        self.assertGreater(after["fast_scans"], info["fast_scans"])

        replacement = self.home / "replacement"
        replacement.write_bytes(b"third\n")
        os.utime(replacement, ns=(old.st_atime_ns, old.st_mtime_ns))
        replacement.replace(self.file)
        self.inspect()
        # A later write to a path already reported dirty must win at save.
        self.file.write_bytes(b"final\n")
        self.save("atomic replacement then edit")
        self.materialize()

    def test_status_and_diff_retain_pending_edits_until_saved(self):
        initial = self.start()
        notes = self.root / "notes"
        notes.write_text("temporary")
        self.file.write_bytes(b"unsaved\n")
        self.inspect()
        seen = self.data("monitor", "status")
        self.assertGreaterEqual(seen["fast_scans"], initial["fast_scans"] + 2)
        notes.write_text("initial")
        (self.src / "other").unlink()
        self.inspect()
        self.save("keep edit and deletion only")
        self.materialize()

    def test_populated_directory_moves_and_followup_edits(self):
        self.start()
        incoming = self.home / "incoming"
        (incoming / "deep").mkdir(parents=True)
        (incoming / "deep" / "new").write_bytes(b"imported")
        imported = self.root / "imported"
        incoming.rename(imported)
        moved = self.root / "renamed"
        self.src.rename(moved)
        self.inspect()
        self.save("move directories")
        (imported / "deep" / "new").write_bytes(b"followup")
        (moved / "main").rename(self.root / "entry")
        (moved / "other").unlink()
        (moved / "nested").mkdir()
        (moved / "nested" / "code").touch()
        self.save("edit moved trees")
        imported.rename(incoming)
        self.save("move outside")
        self.materialize()

    def test_ignore_rules_and_tracked_files(self):
        self.start()
        rules = self.root / ".flowignore"
        rules.write_text("src/\n")
        self.file.write_bytes(b"tracked edit")
        (self.src / "extra").write_bytes(b"hidden")
        secret = self.root / ".env"
        secret.write_bytes(b"local")
        self.inspect(("src/extra", ".env"))
        self.save("new rules", ("src/extra", ".env"))
        rules.unlink()
        self.save("expose existing file", (".env",))
        secret.unlink()
        self.materialize()

    def test_executable_and_symlink_changes(self):
        self.start()
        self.file.chmod(0o755)
        link = self.root / "link"
        link.symlink_to("src/main")
        self.save("add executable and link")
        self.file.chmod(0o644)
        link.unlink()
        link.symlink_to("src/other")
        self.inspect()
        self.save("retarget")
        link.unlink()
        link.symlink_to("../outside")
        self.assertGreater(self.run_cli("save", "invalid link").returncode, 0)
        link.unlink()
        link.write_text("regular")
        self.save("repaired")
        self.materialize()

    def test_external_hardlink_write(self):
        alias = self.home / "external"
        os.link(self.file, alias)
        internal = self.src / "alias"
        os.link(self.file, internal)
        self.save("two names")
        self.start()
        self.inspect()
        old = self.file.stat()
        alias.write_bytes(b"alias\n")
        os.utime(alias, ns=(old.st_atime_ns, old.st_mtime_ns))
        self.save("external alias updated")
        self.assertTrue(self.data("monitor", "status")["running"])
        internal.unlink()
        os.link(self.file, self.root / "new-alias")
        alias.write_bytes(b"again\n")
        self.inspect()
        self.save("new aliases")
        alias.unlink()
        self.materialize()

    def test_stopped_fallback_restart_and_restore(self):
        self.file.write_bytes(b"before start")
        initial = self.start()
        self.assertEqual(self.data("monitor", "start")["pid"], initial["pid"])
        self.inspect()
        self.save("already dirty")
        for _ in range(2):
            self.assertFalse(self.data("monitor", "stop")["running"])
        self.file.write_bytes(b"while stopped")
        self.save("without monitor")
        self.assertFalse(self.data("monitor", "status")["running"])
        self.file.write_bytes(b"before restart")
        self.start()
        self.save("new baseline")
        self.flow("restore", self.seed)
        self.assertEqual(snapshot(self.root), self.initial)
        self.inspect()
        self.save("restore")
        self.materialize()

    def test_changed_repository_version_requires_a_full_scan(self):
        initial = self.start()
        self.env["FLOW_NO_MONITOR"] = "1"
        self.file.write_bytes(b"out of band")
        self.save("bypass watcher")
        del self.env["FLOW_NO_MONITOR"]
        (self.src / "other").write_bytes(b"after version change")
        self.save("fresh baseline")
        refreshed = self.data("monitor", "status")
        self.assertGreater(refreshed["full_scans"], initial["full_scans"])
        self.materialize()

    def test_verify_bypasses_live_worker_and_retains_pending_edits(self):
        self.start()
        with self.file.open("r+b") as writer, mmap.mmap(writer.fileno(), 0) as view:
            view[:] = b"first\n"
            self.flow("status")
            view[:] = b"again\n"
            self.assertEqual(self.data("status", "--verify")["local_changes"][0]["path"], "src/main")
            self.assertIn(b"again", self.flow("diff", "--verify"))
            self.inspect()
            self.flow("save", "--verify", "first verified edit")
            self.assertEqual(self.flow("show", "HEAD", "src/main"), b"again\n")
            view[:] = b"third\n"
            (self.root / "notes").write_text("other changes")
            self.flow("save", "include mapped changes", "--verify")
            self.assertEqual(self.flow("show", "HEAD", "src/main"), b"third\n")
            self.assertEqual(self.flow("show", "HEAD", "notes"), b"other changes")
            view[:] = b"final\n"
            failure = self.run_cli("switch", "empty")
            self.assertNotEqual(failure.returncode, 0)
            self.assertIn(b"--verify", failure.stderr)
            self.flow("save", "after failed checkout")
            self.assertEqual(self.flow("show", "HEAD", "src/main"), b"final\n")

    def test_bypass_for_mapped_edits_with_writer_still_open(self):
        """FLOW_NO_MONITOR=1 must read bytes for mmap writers despite stale stat data."""
        before = self.start()
        self.env["FLOW_NO_MONITOR"] = "1"
        with self.file.open("r+b") as writer, mmap.mmap(writer.fileno(), 0) as view:
            # A second write to the same dirty page need not trigger a new
            # filesystem notification or update timestamps. No close or flush.
            view[:] = b"again\n"
            self.inspect()
            self.save("first mapped write")
            view[:] = b"third\n"
            self.inspect()
            self.save("second mapped write")
        del self.env["FLOW_NO_MONITOR"]
        after = self.data("monitor", "status")
        for field in ("fast_scans", "full_scans"):
            self.assertEqual(after[field], before[field])
        self.materialize()


if __name__ == "__main__":
    unittest.main()
