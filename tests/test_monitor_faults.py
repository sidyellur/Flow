"""Linux daemon faults must never make unsaved edits invisible to Flow."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
import os
from pathlib import Path
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest

if __package__:
    from .monitor_workers import adopt_workers, reap_worker
else:
    from monitor_workers import adopt_workers, reap_worker


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLOW_BIN", ROOT / "target/debug/flow")).resolve()
PIDFD = hasattr(os, "pidfd_open") and hasattr(signal, "pidfd_send_signal")


@unittest.skipUnless(sys.platform == "linux", "Linux filesystem monitor")
class MonitorFaults(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        adopt_workers(self)
        self.home = Path(temp.name)
        self.repo = self.home / "repo"
        self.repo.mkdir()
        self.control = self.repo / ".flow" / "monitor-v1"
        self.endpoint = self.control / "worker.sock"
        self.env = {"HOME": temp.name, "PATH": "", "LANG": "C"}
        self.flow("init")
        self.tracked = self.repo / "tracked"
        self.tracked.write_bytes(b"base")
        self.other = self.repo / "src" / "other"
        self.other.parent.mkdir()
        self.other.write_bytes(b"original")
        (self.repo / "noise").touch()
        self.base = self.data("save", "baseline")["id"]

    def flow(self, *args, cwd=None, fail=False, **options):
        result = subprocess.run(
            [BIN, *args], cwd=cwd or self.repo, env=self.env, timeout=15,
            stdin=subprocess.DEVNULL, capture_output=True, **options,
        )
        details = (args, result.returncode, result.stderr)
        if fail:
            self.assertGreater(result.returncode, 0, details)
            self.assertTrue(result.stderr.strip(), details)
            return result.stderr
        self.assertEqual(result.returncode, 0, details)
        return result.stdout

    def data(self, *args, **options):
        return json.loads(self.flow("--json", *args, **options))

    def start(self):
        if not PIDFD:
            self.skipTest("pidfds needed to signal only this test's daemon")
        state = self.data("monitor", "start")
        pid = state["pid"]
        self.assertTrue(state["running"])
        self.assertEqual(Path(f"/proc/{pid}/exe").resolve(), BIN)
        self.pid = pid
        self.fd = os.pidfd_open(pid)
        self.addCleanup(self.cleanup_daemon, self.fd)
        self.assertTrue(state["ready"])
        self.assertTrue(self.endpoint.is_socket())
        self.assertEqual(self.data("status")["local_changes"], [])

    @staticmethod
    def exited(fd, timeout=0):
        return bool(select.select([fd], [], [], timeout)[0])

    def cleanup_daemon(self, fd):
        try:
            if not self.exited(fd):
                try:
                    self.flow("monitor", "stop")
                finally:
                    if not self.exited(fd, 2):
                        signal.pidfd_send_signal(fd, signal.SIGKILL)
                        self.assertTrue(self.exited(fd, 5))
        finally:
            try:
                reap_worker(fd)
            finally:
                os.close(fd)

    def kill(self):
        signal.pidfd_send_signal(self.fd, signal.SIGKILL)
        self.assertTrue(self.exited(self.fd, 5))

    @contextmanager
    def paused(self):
        signal.pidfd_send_signal(self.fd, signal.SIGSTOP)
        try:
            # Wait for actual suspension before changing any files.
            deadline = time.monotonic() + 5
            while "State:\tT" not in Path(f"/proc/{self.pid}/status").read_text():
                self.assertLess(time.monotonic(), deadline, "daemon did not stop")
                time.sleep(0.005)
            yield
        finally:
            if not self.exited(self.fd):
                signal.pidfd_send_signal(self.fd, signal.SIGCONT)

    def assert_saved(self, message, expected):
        revision = self.data("save", message)["id"]
        for path, data in expected.items():
            self.assertEqual(self.flow("show", revision, path), data, path)
        self.assertEqual(self.flow("show", self.base, "tracked"), b"base")
        self.assertEqual(self.data("status")["local_changes"], [])
        self.flow("doctor")

    def test_killed_daemon_leaves_recoverable_checkout_and_reusable_lock(self):
        self.start()
        self.kill()
        self.assertTrue(self.endpoint.is_socket(), "expected a stale socket after SIGKILL")
        self.tracked.write_bytes(b"offline")
        self.assert_saved("without daemon", {"tracked": b"offline"})
        self.assertFalse(self.data("monitor", "status")["running"])
        archive = self.home / "saved.flowbackup"
        restored = self.home / "restored"
        self.flow("backup", archive)
        self.flow("recover", archive, restored)
        self.assertEqual((restored / "tracked").read_bytes(), b"offline")
        self.assertFalse((restored / ".flow" / "monitor-v1").exists())
        self.assertFalse(self.data("monitor", "status", cwd=restored)["running"])
        self.start()
        self.other.write_bytes(b"restarted")
        self.assert_saved("after restart", {"src/other": b"restarted"})

    def test_stop_permits_immediate_restart_without_waiting_for_lock_release(self):
        self.start()
        for _ in range(3):
            previous = self.fd
            self.flow("monitor", "stop")
            self.start()
            info = self.data("monitor", "status")
            self.assertEqual(info["pid"], self.pid)
            self.assertTrue(info["ready"])
            self.assertTrue(self.exited(previous, 2))

    def test_frozen_daemon_cannot_block_or_overrule_offline_saves(self):
        self.start()
        with self.paused():
            self.tracked.write_bytes(b"changed")
            self.assertEqual([c["path"] for c in self.data("status")["local_changes"]], ["tracked"])
            self.assertEqual([c["path"] for c in self.data("diff")], ["tracked"])
            self.assert_saved("while stopped", {"tracked": b"changed"})
        # Previously queued requests may now arrive after the HEAD update.
        self.other.write_bytes(b"second change")
        self.assert_saved("after resume", {"tracked": b"changed", "src/other": b"second change"})

    def test_lost_events_force_a_fresh_view(self):
        limit = int(Path("/proc/sys/fs/inotify/max_queued_events").read_text())
        if limit > 131072:
            self.skipTest("unusually large system queue")
        self.start()
        a, b = self.repo / "noise", self.repo / "renamed"
        with self.paused():
            # Alternate names so Linux cannot coalesce adjacent events.
            # The only lasting changes occur *after* the kernel queue fills.
            for _ in range(limit // 2 + 16):
                a.rename(b)
                b.rename(a)
            self.other.write_bytes(b"lost update")
            extra = self.repo / "new" / "deep" / "file"
            extra.parent.mkdir(parents=True)
            extra.write_bytes(b"first")
        self.assert_saved("overflow", {"src/other": b"lost update", "new/deep/file": b"first"})
        extra.write_bytes(b"second")
        self.assert_saved("watch replacement", {"new/deep/file": b"second"})

    def test_failed_save_does_not_acknowledge_dirty_paths(self):
        def limit_file_size():
            import resource
            signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
            resource.setrlimit(resource.RLIMIT_FSIZE, (512, 512))

        self.start()
        content = os.urandom(32768)
        self.tracked.write_bytes(content)
        err = self.flow("save", "interrupted", fail=True, preexec_fn=limit_file_size)
        self.assertIn(b"File too large", err)
        self.assertEqual(self.flow("show", "HEAD", "tracked"), b"base")
        # No second write to tracked and no status query before the retry.
        self.other.write_bytes(b"next")
        self.assert_saved("retry", {"tracked": content, "src/other": b"next"})

    def test_malformed_reply_triggers_fallback(self):
        self.start()
        self.kill()
        self.endpoint.unlink()
        with socket.socket(socket.AF_UNIX) as listener, ThreadPoolExecutor(1) as executor:
            listener.bind(str(self.endpoint))
            listener.listen()
            self.tracked.write_bytes(b"real edit")
            request = executor.submit(self.data, "save", "bad reply")
            connections = 0
            while not request.done():
                if not select.select([listener], [], [], 0.05)[0]:
                    continue
                with listener.accept()[0] as conn:
                    conn.settimeout(2)
                    if conn.recv(4096):
                        connections += 1
                        conn.sendall(b"{incomplete reply\n")
            revision = request.result()["id"]
            self.assertGreater(connections, 0)
        self.assertEqual(self.flow("show", revision, "tracked"), b"real edit")
        self.flow("doctor")

    def copied_checkout(self):
        self.start()
        # Make HEAD and every tracked ID identical, but leave each copy with
        # its own repository root and different files on disk.
        other = self.home / "copy"
        shutil.copytree(self.repo, other, ignore=shutil.ignore_patterns("monitor-v1"))
        (other / "tracked").write_bytes(b"copy")
        return other

    def test_hardlinked_socket_cannot_report_another_checkout_clean(self):
        other = self.copied_checkout()
        endpoint = other / ".flow" / "monitor-v1" / "worker.sock"
        endpoint.parent.mkdir(mode=0o700)
        os.link(self.endpoint, endpoint)
        try:
            saved = self.data("save", "independent copy", cwd=other)["id"]
            self.assertEqual(self.flow("show", saved, "tracked", cwd=other), b"copy")
            self.assertEqual(self.flow("show", "HEAD", "tracked"), b"base")
        finally:
            endpoint.unlink(missing_ok=True)

    def test_daemon_from_another_checkout_cannot_report_this_checkout_clean(self):
        other = self.copied_checkout()
        other_control = other / ".flow" / "monitor-v1"
        self.control.rename(other_control)
        try:
            saved = self.data("save", "copied directory", cwd=other)["id"]
            self.assertEqual(self.flow("show", saved, "tracked", cwd=other), b"copy")
            self.assertEqual(self.flow("show", "HEAD", "tracked"), b"base")
            self.flow("doctor", cwd=other)
        finally:
            if other_control.exists() and not self.control.exists():
                other_control.rename(self.control)

    def test_monitor_does_not_follow_control_or_socket_symlinks(self):
        outside = self.home / "external"
        outside.mkdir(mode=0o700)
        endpoint = outside / "worker.sock"
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(str(endpoint))
            listener.listen()
            self.control.symlink_to(outside, target_is_directory=True)
            for case in ["directory", "socket"]:
                with self.subTest(case=case):
                    if case == "socket":
                        self.control.unlink()
                        self.control.mkdir(mode=0o700)
                        self.endpoint.symlink_to(endpoint)
                    self.tracked.write_text(case)
                    self.assert_saved(case, {"tracked": case.encode()})
                    self.flow("monitor", "start", fail=True)
                    self.assertTrue(endpoint.is_socket())
                    self.assertTrue((self.control if case == "directory" else self.endpoint).is_symlink())
                    self.assertFalse(select.select([listener], [], [], 0)[0])
                    self.assertEqual(list(outside.iterdir()), [endpoint])

    def test_unexpected_lock_and_socket_files_are_preserved(self):
        self.control.mkdir(mode=0o700)
        unrelated = self.home / "other.lock"
        unrelated.write_bytes(b"private")
        lock = self.control / "lock"
        lock.symlink_to(unrelated)
        self.flow("monitor", "start", fail=True)
        self.assertTrue(lock.is_symlink())
        self.assertEqual(unrelated.read_bytes(), b"private")
        lock.unlink()
        self.endpoint.write_bytes(b"keep me")
        self.flow("monitor", "start", fail=True)
        self.tracked.write_bytes(b"offline")
        self.assert_saved("unsafe socket", {"tracked": b"offline"})
        self.assertEqual(self.endpoint.read_bytes(), b"keep me")


if __name__ == "__main__":
    unittest.main()
