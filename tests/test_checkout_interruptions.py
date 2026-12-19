"""Interrupt the real offline CLI at specific working directory changes."""

import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import unittest

if __package__:
    from .test_incremental import snapshot
else:
    from test_incremental import snapshot


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLOW_BIN", ROOT / "target/debug/flow")).resolve()


@unittest.skipUnless(os.name == "posix", "POSIX symlinks and permissions")
class CheckoutInterruptions(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name) / "project"
        self.root.mkdir()
        self.meta = self.root / ".flow"
        self.options = dict(
            cwd=self.root, env={"HOME": tmp.name, "PATH": "", "LANG": "C"},
            stdin=subprocess.DEVNULL, capture_output=True, timeout=15,
        )
        self.flow("init")
        self.first = self.root / "a"
        self.last = self.root / "z" / "last"
        self.last.parent.mkdir()
        # Keep this directory in place so its notification descriptor stays valid.
        (self.last.parent / "keep").touch()
        (self.root / ".env").write_bytes(b"private")
        self.first.write_bytes(b"one")
        self.last.write_bytes(b"one")
        shape = self.root / "shape"
        shape.write_bytes(b"file")
        link = self.root / "link"
        link.symlink_to("z/last")
        self.old = self.data("save", "base")["id"]
        self.flow("submit")
        self.flow("workspace", "create", "original")
        self.original = snapshot(self.root)

        self.first.write_bytes(b"two")
        self.last.write_bytes(b"two")
        (self.root / "extra").write_bytes(b"extra")
        shape.unlink()
        shape.mkdir()
        (shape / "child").write_bytes(b"executable")
        (shape / "child").chmod(0o755)
        link.unlink()
        link.symlink_to("a")
        self.new = self.data("save", "new")["id"]
        self.current = snapshot(self.root)
        self.before = self.data("timeline")

    def flow(self, *args, fail=False):
        result = subprocess.run([BIN, *args], **self.options)
        if fail:
            self.assertGreater(result.returncode, 0, args)
            self.assertTrue(result.stderr.strip(), args)
            return result.stderr
        self.assertEqual(result.returncode, 0, (args, result.stderr))
        return result.stdout

    def data(self, *args):
        return json.loads(self.flow("--json", *args))

    def interrupt(self, directory, *args, event="DN_CREATE"):
        """Use Linux dnotify to kill only the child at the chosen syscall."""
        if sys.platform != "linux":
            self.skipTest("Linux directory notifications")
        import fcntl

        enabled = Path("/proc/sys/fs/dir-notify-enable")
        if not all(hasattr(fcntl, c) for c in ["F_NOTIFY", "F_SETSIG", event]) or (
            enabled.exists() and enabled.read_text().strip() == "0"
        ):
            self.skipTest("dnotify disabled")
        fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)

        def arm():
            # No sleeps or polling. The kernel sends the signal as soon as the
            # first matching directory entry changes.
            fcntl.fcntl(fd, fcntl.F_SETOWN, os.getpid())
            fcntl.fcntl(fd, fcntl.F_SETSIG, signal.SIGKILL)
            fcntl.fcntl(fd, fcntl.F_NOTIFY, getattr(fcntl, event))

        try:
            result = subprocess.run([BIN, *args], pass_fds=(fd,), preexec_fn=arm, **self.options)
            self.assertEqual(result.returncode, -signal.SIGKILL, (args, result.stderr))
        finally:
            os.close(fd)

    def check_recovered(self):
        # The first command after an interruption must be enough to recover.
        state = self.data("status")
        self.assertEqual(state["workspace"]["name"], "default")
        self.assertEqual(state["workspace"]["head"], self.new)
        self.assertEqual(state["local_changes"], [])
        self.assertEqual(snapshot(self.root), self.current)
        self.assertEqual(self.data("timeline"), self.before)
        self.assertFalse((self.meta / "checkout-v1").exists())
        self.flow("doctor")

    def test_reserved_start_never_replaces_files(self):
        before = self.first.stat()
        for task in ["aux", "CON", "nul", "prn", "com1", "lpt1"]:
            with self.subTest(task=task):
                self.flow("start", task, "--branch", "main", fail=True)
                self.assertEqual(snapshot(self.root), self.current)
                self.assertEqual(self.first.stat().st_ino, before.st_ino)
                self.assertEqual(self.first.stat().st_ctime_ns, before.st_ctime_ns)
        self.check_recovered()

    def test_interrupted_removal_then_retry(self):
        self.interrupt(self.root, "switch", "original", event="DN_DELETE")
        self.assertFalse(self.first.exists())
        self.check_recovered()
        self.flow("switch", "original")
        self.assertEqual(snapshot(self.root), self.original)
        self.flow("switch", "default")
        self.assertEqual(snapshot(self.root), self.current)

    def test_interrupted_install_before_publication(self):
        for args in [
            ("switch", "original"), ("start", "other", "--branch", "main"),
            ("undo",), ("restore", self.old),
        ]:
            with self.subTest(command=args):
                self.interrupt(self.last.parent, *args)
                self.assertEqual(snapshot(self.root), self.original)
                self.check_recovered()

    def test_interrupted_sync_reverts_directory_to_file(self):
        self.flow("submit")
        self.flow("switch", "original")
        self.interrupt(self.last.parent, "sync")
        self.assertEqual(snapshot(self.root), self.current)
        state = self.data("status")
        self.assertEqual(state["workspace"]["head"], self.old)
        self.assertEqual(state["local_changes"], [])
        self.assertEqual(snapshot(self.root), self.original)
        self.flow("sync")
        self.assertEqual(snapshot(self.root), self.current)

    def test_interruption_between_mkdir_and_installing_child(self):
        self.flow("workspace", "create", "folder")
        shape = self.root / "shape"
        (shape / "child").unlink()
        shape.rmdir()
        shape.write_bytes(b"old file")
        self.flow("save", "file instead of directory")
        # The first installation creates the directory. There is no child to
        # unlink yet, so rollback must also handle that empty directory alone.
        self.interrupt(self.root, "switch", "folder")
        self.assertEqual(list(shape.iterdir()), [])
        self.assertEqual(self.data("status")["local_changes"], [])
        self.assertEqual(shape.read_bytes(), b"old file")
        self.flow("switch", "folder")
        self.assertEqual(snapshot(self.root), self.current)

    def test_published_checkout_survives_interruption(self):
        # Replacing HEAD publishes the operation. A crash here leaves the new
        # files authoritative even if the recovery directory is still present.
        self.interrupt(self.meta, "switch", "original", event="DN_RENAME")
        state = self.data("status")
        self.assertEqual(state["workspace"]["name"], "original")
        self.assertEqual(state["local_changes"], [])
        self.assertEqual(snapshot(self.root), self.original)
        self.assertFalse((self.meta / "checkout-v1").exists())
        self.flow("switch", "default")
        self.assertEqual(snapshot(self.root), self.current)

    def test_published_restore_remains_unsaved_work(self):
        # A restore publishes a hint instead of advancing the operation log.
        self.interrupt(self.meta, "restore", self.old, event="DN_RENAME")
        state = self.data("status")
        self.assertEqual(state["workspace"]["head"], self.new)
        self.assertEqual(self.data("timeline"), self.before)
        self.assertEqual(snapshot(self.root), self.original)
        self.assertEqual(
            {c["path"] for c in state["local_changes"]},
            {"a", "extra", "link", "shape", "shape/child", "z/last"},
        )
        self.assertFalse((self.meta / "checkout-v1").exists())
        self.flow("save", "keep restored files")
        self.assertEqual(self.flow("show", "HEAD", "shape"), b"file")

    def test_recovery_can_itself_be_interrupted(self):
        self.interrupt(self.last.parent, "switch", "original")
        self.interrupt(self.last.parent, "status")
        self.check_recovered()

    def test_recovery_will_not_follow_a_replaced_parent(self):
        self.interrupt(self.last.parent, "switch", "original")
        outside = self.root.parent / "outside"
        self.last.parent.rename(outside)
        self.last.parent.symlink_to(outside, target_is_directory=True)
        self.flow("status", fail=True)
        self.assertEqual((outside / "last").read_bytes(), b"one")
        self.last.parent.unlink()
        outside.rename(self.last.parent)
        self.check_recovered()

    def test_recovery_preserves_edits_made_after_interruption(self):
        self.interrupt(self.last.parent, "switch", "original")
        self.first.write_bytes(b"new unsaved work")
        self.flow("status", fail=True)
        self.assertEqual(self.first.read_bytes(), b"new unsaved work")
        moved = self.root.parent / "moved aside"
        self.first.rename(moved)
        self.check_recovered()
        self.assertEqual(moved.read_bytes(), b"new unsaved work")

    def test_failed_removal_or_operation_write_rolls_back(self):
        operations = self.meta / "operations"
        for blocked in [[self.last.parent], [operations, *operations.iterdir()]]:
            with self.subTest(directory=blocked[0]):
                try:
                    for folder in blocked:
                        folder.chmod(0o555)
                    if os.access(blocked[0], os.W_OK):
                        self.skipTest("effective privileges bypass directory permissions")
                    self.flow("switch", "original", fail=True)
                    self.assertEqual(snapshot(self.root), self.current)
                finally:
                    for folder in blocked:
                        folder.chmod(0o755)
                self.check_recovered()

    def test_interrupted_staging_and_save_discard_temporary_files(self):
        # Cleanup must leave unrelated files and original recovery data alone.
        legacy = self.meta / "recovery-123456"
        legacy.mkdir()
        saved = legacy / "only copy"
        saved.write_bytes(b"old recovery")
        unrelated = self.meta / ".flow-tmp-123456"
        unrelated.symlink_to(saved)
        for args in [("switch", "original"), ("save", "third")]:
            with self.subTest(command=args):
                if args[0] == "save":
                    self.first.write_bytes(b"pending")
                before = set(self.meta.iterdir())
                self.interrupt(self.meta, *args)
                state = self.data("status")
                self.assertEqual(state["workspace"]["head"], self.new)
                self.assertFalse(set(self.meta.iterdir()) - before - {self.meta / "inspect-v1"})
                self.assertTrue(unrelated.is_symlink())
                self.assertEqual(saved.read_bytes(), b"old recovery")
                if args[0] == "save":
                    self.assertEqual(self.first.read_bytes(), b"pending")
                    self.flow("save", "retry")
                    self.assertEqual(self.flow("show", "HEAD", "a"), b"pending")
                else:
                    self.check_recovered()


if __name__ == "__main__":
    unittest.main()
