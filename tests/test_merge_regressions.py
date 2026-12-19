"""Local integration across opposite merges, using separate CLI processes."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLOW_BIN", ROOT / "target/debug/flow")).resolve()


class MergeRegressions(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.flow("init")

    def flow(self, *args, fail=False):
        result = subprocess.run(
            [BIN, "--json", *args], cwd=self.root, capture_output=True, timeout=15,
            env={"HOME": str(self.root), "PATH": "", "LANG": "C.UTF-8"},
        )
        self.assertEqual(result.returncode, int(fail), (args, result.stdout, result.stderr))
        return json.loads(result.stderr if fail else result.stdout)

    def crossed(self):
        (self.root / "a").write_bytes(b"a")
        self.flow("save", "a1")
        self.flow("start", "feature b", "--branch", "main")
        (self.root / "b").write_bytes(b"b")
        self.flow("save", "b1")
        self.flow("start", "follow up")
        self.flow("switch", "default")
        self.flow("submit")
        self.flow("switch", "feature-b")
        ours = self.flow("sync")["head"]
        self.flow("switch", "follow-up")
        theirs = self.flow("submit")["head"]
        self.flow("switch", "feature-b")
        return ours, theirs

    def check_join(self, joined, parents):
        details = self.flow("show", joined)
        self.assertEqual(details["commit"]["parents"], parents)
        self.assertEqual(details["changes"], {})
        self.assertEqual(self.flow("submit")["head"], joined)
        self.assertEqual(self.flow("status")["status"], "integrated")
        for path in ("a", "b"):
            self.assertEqual((self.root / path).read_bytes(), path.encode())
        self.flow("doctor")

    def test_opposite_merges_sync(self):
        ours, theirs = self.crossed()
        self.check_join(self.flow("sync")["head"], [ours, theirs])

    def test_opposite_merges_submit(self):
        ours, theirs = self.crossed()
        self.check_join(self.flow("submit")["head"], [theirs, ours])

    def test_opposite_merges_with_mode_change_still_refuse(self):
        _, target = self.crossed()
        (self.root / "a").chmod(0o755)
        head = self.flow("save", "make executable")["id"]
        for command in ("sync", "submit"):
            self.assertEqual(self.flow(command, fail=True)["code"], "ambiguous_base")
            status = self.flow("status")
            self.assertEqual(status["workspace"]["head"], head)
            self.assertEqual(status["target_head"], target)
            self.assertEqual(status["local_changes"], [])

    def test_delete_edit_at_replaced_file_is_one_conflict(self):
        file = self.root / "f"
        file.write_bytes(b"before")
        self.flow("save", "before")
        self.flow("submit")
        self.flow("start", "replace")
        file.unlink()
        file.mkdir()
        (file / "child").write_bytes(b"new child")
        self.flow("save", "replace with directory")
        self.flow("submit")
        self.flow("switch", "default")
        file.write_bytes(b"edited")
        self.flow("save", "edit file")
        for command in ("sync", "submit"):
            result = self.flow(command, fail=True)
            self.assertEqual([(c["path"], c["kind"]) for c in result["conflicts"]],
                             [("f", "delete_edit")])
            self.assertEqual(file.read_bytes(), b"edited")
