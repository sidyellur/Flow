"""Exercise failed local saves and compaction in disposable Linux checkouts."""

import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLOW_BIN", ROOT / "target/debug/flow")).resolve()


def limit_file_size():
    # Only the child runs this hook. Ask Linux to return EFBIG on the next
    # write past the limit, so the CLI gets to handle an actual write error.
    import resource

    signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
    resource.setrlimit(resource.RLIMIT_FSIZE, (512, 512))


def interrupt_pack_write():
    # The kernel terminates this child during its write. Unlike a timed kill
    # after polling for a file, this cannot race a fast save or publication.
    import resource

    signal.signal(signal.SIGXFSZ, signal.SIG_DFL)
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    resource.setrlimit(resource.RLIMIT_FSIZE, (4096, 4096))


@unittest.skipUnless(sys.platform == "linux", "Linux write errors and signals")
class InterruptedSave(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name) / "project"
        self.root.mkdir()
        self.options = dict(
            cwd=self.root, env={"HOME": tmp.name, "PATH": "", "LANG": "C"},
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        self.flow("init")
        (self.root / "tracked").write_bytes(b"original")
        self.first = self.data("save", "before interruption")["id"]
        self.flow("submit")
        self.flow("workspace", "create", "original")
        self.before = self.data("doctor")
        self.history = self.data("history")
        self.files = {}

    def flow(self, *args):
        result = subprocess.run([BIN, *args], timeout=15, **self.options)
        self.assertEqual(result.returncode, 0, (args, result.stderr))
        return result.stdout

    def data(self, *args):
        return json.loads(self.flow("--json", *args))

    def edit(self, name, content):
        self.files[name] = content
        (self.root / name).write_bytes(content)

    def verify_and_retry(self):
        # New processes must acquire the lock promptly even after termination.
        state = self.data("status")
        report = self.data("doctor")
        self.assertEqual(self.flow("show", self.first, "tracked"), b"original")
        self.assertEqual(state["target_head"], self.first)
        for name, content in self.files.items():
            self.assertEqual((self.root / name).read_bytes(), content, name)

        self.assertEqual(state["workspace"]["head"], self.first)
        self.assertEqual(report["head"], self.before["head"])
        self.assertEqual(self.data("history"), self.history)
        self.assertEqual({c["path"] for c in state["local_changes"]}, set(self.files))
        saved = self.data("save", "retry")["id"]

        self.assertEqual(self.data("status")["local_changes"], [])
        history = self.data("history")
        self.assertEqual(history[0]["id"], saved)
        self.assertEqual(history[0]["parents"], [self.first])
        self.assertEqual(history[1:], self.history)
        self.flow("doctor")
        # Re-materialize every file from saved data, independent of any
        # original working files that happened to survive the interruption.
        self.flow("switch", "original")
        self.assertEqual((self.root / "tracked").read_bytes(), b"original")
        self.assertEqual({p.name for p in self.root.iterdir()}, {".flow", "tracked"})
        self.flow("switch", "default")
        for name, content in self.files.items():
            self.assertEqual((self.root / name).read_bytes(), content, name)

    def limited_save(self):
        result = subprocess.run(
            [BIN, "save", "limited"], preexec_fn=limit_file_size,
            timeout=15, **self.options,
        )
        self.assertGreater(result.returncode, 0, (result.stdout, result.stderr))
        self.assertIn(b"File too large", result.stderr)
        self.verify_and_retry()

    def test_blob_write_error(self):
        # Incompressible input forces even a compressed object past the cap.
        self.edit("tracked", os.urandom(32768))
        self.limited_save()

    def test_manifest_write_error_after_blob_writes(self):
        # Each small file fits within the limit, the combined tree does not.
        for i in range(64):
            self.edit(f"item-{i}", os.urandom(64))
        self.limited_save()

    def test_killed_while_saving_many_files(self):
        self.edit("tracked", b"replacement")
        for i in range(768):
            self.edit(f"new-{i}", f"content {i}\n".encode())
        result = subprocess.run(
            [BIN, "save", "interrupted"], preexec_fn=interrupt_pack_write,
            timeout=15, **self.options,
        )
        self.assertEqual(result.returncode, -signal.SIGXFSZ, result.stderr)
        self.assertEqual([p.stat().st_size for p in (self.root / ".flow").glob(".pack-*")], [4096])
        self.verify_and_retry()

    def test_interrupted_pack_preserves_loose_data_and_allows_retry(self):
        content = os.urandom(32768)
        self.edit("tracked", content)
        self.flow("save", "loose data")
        meta = self.root / ".flow"
        loose = {p: p.read_bytes() for p in (meta / "blobs").glob("*/*")}
        before = self.data("doctor")
        for limit in (limit_file_size, interrupt_pack_write):
            with self.subTest(limit=limit.__name__):
                result = subprocess.run(
                    [BIN, "pack"], preexec_fn=limit, timeout=15, **self.options,
                )
                if limit == limit_file_size:
                    self.assertGreater(result.returncode, 0, result.stderr)
                    self.assertIn(b"File too large", result.stderr)
                else:
                    self.assertEqual(result.returncode, -signal.SIGXFSZ, result.stderr)
                self.assertEqual(self.data("doctor"), before)
                self.assertFalse(list((meta / "packs").glob("*.pack")))
                self.assertEqual({p: p.read_bytes() for p in (meta / "blobs").glob("*/*")}, loose)
                self.assertEqual(self.flow("show", "HEAD", "tracked"), content)
        self.flow("pack")
        self.assertFalse(list((meta / "blobs").glob("*/*")))
        self.assertEqual(self.data("doctor"), before)
        self.assertEqual(self.flow("show", self.first, "tracked"), b"original")
        self.assertEqual(self.flow("show", "HEAD", "tracked"), content)


if __name__ == "__main__":
    unittest.main()
