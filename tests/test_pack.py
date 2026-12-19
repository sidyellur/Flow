"""Pack lifecycle, recovery, and integrity through the installed Flow CLI."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLOW_BIN", ROOT / "target/debug/flow")).resolve()
KINDS = ("blobs", "revisions", "operations")


class Packing(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        self.repo = self.home / "project"
        self.repo.mkdir()
        self.meta = self.repo / ".flow"
        self.archive = self.home / "snapshot.flowbackup"
        self.env = {"HOME": tmp.name, "PATH": "", "LANG": "C.UTF-8"}
        self.flow("init")

    def flow(self, *args, cwd=None, fail=False):
        result = subprocess.run(
            [BIN, *args], cwd=cwd or self.repo, env=self.env, timeout=30,
            stdin=subprocess.DEVNULL, capture_output=True,
        )
        details = (args, result.returncode, result.stderr)
        if fail:
            self.assertGreater(result.returncode, 0, details)
            self.assertTrue(result.stderr.strip(), details)
            return result.stderr
        self.assertEqual(result.returncode, 0, details)
        return result.stdout

    def data(self, *args, **kwargs):
        return json.loads(self.flow("--json", *args, **kwargs))

    def loose(self, kind="blobs"):
        return sorted((self.meta / kind).glob("*/*"))

    def packs(self, kind="blobs"):
        directory = "packs" if kind == "blobs" else f"{kind}-packs"
        return sorted((self.meta / directory).glob("*.pack"))

    def stored_bytes(self):
        paths = [self.meta / "HEAD"]
        for kind in KINDS:
            paths.extend(self.loose(kind))
            paths.extend(self.packs(kind))
        return {path: path.read_bytes() for path in paths}

    def test_pack_and_repack_leave_history_and_unsaved_files_alone(self):
        initial = self.data("pack")
        self.assertEqual(initial["packed"], 0)
        self.assertEqual(initial["revisions"], 1)
        self.assertEqual(initial["operations"], 1)
        payload = bytes(range(256))
        tracked = self.repo / "bytes"
        tracked.write_bytes(payload)
        (self.repo / "empty").touch()
        first = self.data("save", "base")["id"]
        self.flow("submit")
        self.flow("start", "topic")
        tracked.write_bytes(b"local edits")
        before = [self.data(cmd) for cmd in ("doctor", "timeline", "workspaces", "status")]
        count = len(self.loose())
        self.assertGreater(count, 0)
        self.assertEqual(self.data("pack")["packed"], count)
        self.assertFalse(self.loose())
        pack, = self.packs()
        self.assertRegex(pack.name, r"^[0-9a-f]{64}\.pack$")
        original = pack.read_bytes()
        self.assertEqual(self.data("pack")["packed"], 0)
        self.assertEqual(self.packs(), [pack])
        self.assertEqual(pack.read_bytes(), original)
        self.assertEqual(before, [self.data(cmd) for cmd in ("doctor", "timeline", "workspaces", "status")])
        self.assertEqual(tracked.read_bytes(), b"local edits")

        second = self.data("save", "incremental")["id"]
        self.assertTrue(self.loose())
        self.flow("pack")
        self.assertFalse(self.loose())
        merged, = self.packs()
        self.assertNotEqual(pack, merged)
        self.assertEqual(self.flow("show", first, "bytes"), payload)
        self.assertEqual(self.flow("show", second, "bytes"), b"local edits")
        self.assertEqual(self.flow("show", second, "empty"), b"")
        self.flow("switch", "default")
        self.assertEqual(tracked.read_bytes(), payload)
        self.flow("doctor")

    def test_automatic_pack_mixed_with_loose_edits_round_trips(self):
        expected = {f"item-{i}": i.to_bytes(4, "little") for i in range(256)}
        expected["item-0"] = os.urandom(300 * 1024)  # Standalone block.
        for name, content in expected.items():
            (self.repo / name).write_bytes(content)
        first = self.data("save", "large batch")["id"]
        self.assertTrue(self.packs())
        self.assertLess(len(self.loose()), len(expected))
        expected["item-1"] = b"updated"
        (self.repo / "item-1").write_bytes(expected["item-1"])
        deleted = expected.pop("item-2")
        (self.repo / "item-2").unlink()
        self.flow("save", "edit and delete")
        self.assertTrue(self.loose())
        report = self.data("doctor")
        self.flow("backup", self.archive)
        restored = self.home / "recovered"
        self.flow("recover", self.archive, restored)
        self.assertEqual(self.data("doctor", cwd=restored), report)
        self.assertEqual(
            {p.name: p.read_bytes() for p in restored.iterdir() if p.name != ".flow"},
            expected,
        )
        self.flow("pack", cwd=restored)
        self.assertEqual(self.flow("show", first, "item-2", cwd=restored), deleted)
        self.assertEqual(self.data("doctor", cwd=restored), report)

    def test_mixed_history_preserves_branches_and_removed_workspaces(self):
        tracked = self.repo / "file"
        tracked.write_bytes(b"base")
        first = self.data("save", "base")["id"]
        self.flow("submit")
        self.flow("branch", "stable")
        self.flow("start", "experiment")
        tracked.write_bytes(b"unsubmitted")
        experiment = self.data("save", "private change")["id"]
        self.flow("switch", "default")
        self.flow("workspace", "remove", "experiment")
        timeline = self.data("timeline")
        self.assertEqual(timeline[0]["removed"], ["experiment"])
        counts = {kind: len(self.loose(kind)) for kind in KINDS}
        result = self.data("pack")
        self.assertEqual(result["packed"], counts["blobs"])
        self.assertEqual(result["revisions"], counts["revisions"])
        self.assertEqual(result["operations"], counts["operations"])
        for kind in KINDS:
            self.assertFalse(self.loose(kind), kind)
            self.assertEqual(len(self.packs(kind)), 1, kind)
        self.assertEqual(self.data("timeline"), timeline)
        self.assertEqual(self.flow("show", experiment, "file"), b"unsubmitted")

        tracked.write_bytes(b"new")
        second = self.data("save", "after pack")["id"]
        for kind in KINDS:
            self.assertTrue(self.loose(kind), kind)
        self.assertEqual(self.data("timeline")[1:], timeline)
        self.assertEqual(self.data("history")[0]["parents"], [first])
        before = self.data("doctor")
        self.flow("backup", self.archive)
        restored = self.home / "restored"
        self.flow("recover", self.archive, restored)
        self.assertEqual(self.data("doctor", cwd=restored), before)
        self.assertEqual(self.data("timeline", cwd=restored), self.data("timeline"))
        self.assertEqual(self.flow("show", "stable", "file", cwd=restored), b"base")
        self.assertEqual(self.flow("show", second, "file", cwd=restored), b"new")
        self.flow("pack", cwd=restored)
        self.flow("workspace", "recover", "experiment", cwd=restored)
        self.flow("switch", "experiment", cwd=restored)
        self.assertEqual((restored / "file").read_bytes(), b"unsubmitted")
        self.flow("doctor", cwd=restored)

        self.flow("pack")
        self.assertEqual(self.data("doctor"), before)
        for kind in KINDS:
            self.assertFalse(self.loose(kind), kind)
            self.assertEqual(len(self.packs(kind)), 1, kind)
        packed = self.stored_bytes()
        result = self.data("pack")
        self.assertEqual([result[key] for key in ("packed", "revisions", "operations")], [0, 0, 0])
        self.assertEqual(self.stored_bytes(), packed)

    def test_damaged_historical_metadata_blocks_compaction_before_any_cleanup(self):
        tracked = self.repo / "file"
        tracked.write_bytes(b"first")
        first = self.data("save", "packed")["id"]
        self.flow("pack")
        tracked.write_bytes(b"second")
        self.flow("save", "loose")
        tracked.write_bytes(b"unsaved")
        before = self.data("doctor")
        for kind, command in [("revisions", ("show", first, "file")), ("operations", ("timeline",))]:
            with self.subTest(kind=kind):
                pack, = self.packs(kind)
                raw = pack.read_bytes()
                pack.write_bytes(bytes([raw[0] ^ 1]) + raw[1:])
                damaged = self.stored_bytes()
                self.flow(*command, fail=True)
                error = json.loads(self.flow("--json", "doctor", fail=True))
                self.assertIn(pack.stem, error["message"])
                self.flow("backup", self.archive, fail=True)
                self.flow("pack", fail=True)
                self.assertFalse(self.archive.exists())
                self.assertEqual(self.stored_bytes(), damaged)
                self.assertEqual(tracked.read_bytes(), b"unsaved")
                pack.write_bytes(raw)
                self.assertEqual(self.data("doctor"), before)

    @unittest.skipUnless(sys.platform == "linux", "Linux file size limits")
    def test_metadata_write_failure_preserves_all_three_stores(self):
        def limit_metadata_write():
            import resource
            import signal
            signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
            resource.setrlimit(resource.RLIMIT_FSIZE, (4096, 4096))

        tracked = self.repo / "file"
        tracked.write_bytes(b"first")
        self.flow("save", "base")
        self.flow("pack")
        tracked.write_bytes(b"second")
        # All blob data fits under the cap. The revision and operation
        # messages cannot fit, even after compression.
        self.flow("save", os.urandom(6000).hex())
        before = self.stored_bytes()
        report = self.data("doctor")
        result = subprocess.run(
            [BIN, "pack"], cwd=self.repo, env=self.env, preexec_fn=limit_metadata_write,
            stdin=subprocess.DEVNULL, timeout=15, capture_output=True,
        )
        self.assertGreater(result.returncode, 0, result.stderr)
        self.assertIn(b"File too large", result.stderr)
        # If a redundant verified pack was published already, all original
        # copies must still be intact until the full retry can finish.
        self.assertEqual({path: path.read_bytes() for path in before}, before)
        self.assertEqual(self.data("doctor"), report)
        self.flow("pack")
        self.assertEqual(self.data("doctor"), report)
        self.assertEqual(self.flow("show", "HEAD", "file"), b"second")

    def test_interrupted_cleanup_with_loose_duplicates(self):
        (self.repo / "file").write_bytes(b"saved")
        self.flow("save", "before packing")
        before = self.data("doctor")
        loose = {path: path.read_bytes() for kind in KINDS for path in self.loose(kind)}
        self.flow("pack")
        for kind in KINDS:
            self.assertFalse(self.loose(kind), kind)
        # A crash after durable pack publication can leave redundant files.
        for path, data in loose.items():
            path.parent.mkdir(exist_ok=True)
            path.write_bytes(data)
        self.assertEqual(self.data("doctor"), before)
        self.flow("backup", self.archive)
        restored = self.home / "restored"
        self.flow("recover", self.archive, restored)
        self.assertEqual(self.data("doctor", cwd=restored), before)
        # A valid packed copy must never hide a corrupted loose duplicate.
        for kind in KINDS:
            with self.subTest(kind=kind):
                duplicate = self.loose(kind)[0]
                duplicate.write_bytes(b"damaged")
                self.flow("doctor", fail=True)
                self.flow("pack", fail=True)
                self.assertEqual(duplicate.read_bytes(), b"damaged")
                duplicate.write_bytes(loose[duplicate])
        self.flow("pack")
        for kind in KINDS:
            self.assertFalse(self.loose(kind), kind)
        self.assertEqual(self.data("doctor"), before)
        self.assertEqual(self.flow("show", "HEAD", "file"), b"saved")

    def test_interrupted_cleanup_with_redundant_pack(self):
        (self.repo / "file").write_bytes(b"base")
        first = self.data("save", "base")["id"]
        self.flow("pack")
        old, = self.packs()
        old_data = old.read_bytes()
        (self.repo / "file").write_bytes(b"next")
        self.flow("save", "edit")
        self.flow("pack")
        self.assertFalse(old.exists())
        before = self.data("doctor")
        old.write_bytes(old_data)
        self.assertEqual(self.data("doctor"), before)
        corrupted = bytearray(old_data)
        corrupted[0] ^= 1
        old.write_bytes(corrupted)
        self.flow("doctor", fail=True)
        self.flow("pack", fail=True)
        old.write_bytes(old_data)
        self.flow("pack")
        self.assertEqual(len(self.packs()), 1)
        self.assertEqual(self.data("doctor"), before)
        self.assertEqual(self.flow("show", first, "file"), b"base")
        self.assertEqual(self.flow("show", "HEAD", "file"), b"next")

    def test_damaged_pack_cannot_be_backed_up_or_repacked(self):
        content = os.urandom(65536)
        (self.repo / "file").write_bytes(content)
        first = self.data("save", "saved bytes")["id"]
        self.flow("pack")
        pack, = self.packs()
        original = pack.read_bytes()
        # Ensure corruption of historical content is detected even with a
        # healthy latest revision and more loose objects ready to pack.
        (self.repo / "file").write_bytes(b"latest")
        self.flow("save", "replace")
        head = (self.meta / "HEAD").read_bytes()
        loose = self.loose()
        self.assertTrue(loose)
        damaged = bytearray(original)
        damaged[len(damaged) // 2] ^= 1
        index = bytearray(original)
        index[-17] ^= 1  # Last index byte before the 16-byte footer.
        for name, raw in [
            ("payload", damaged), ("index", index), ("footer", original[:-1]), ("empty", b""),
        ]:
            with self.subTest(damage=name):
                pack.write_bytes(raw)
                self.flow("doctor", fail=True)
                self.flow("show", first, "file", fail=True)
                self.flow("backup", self.archive, fail=True)
                self.flow("pack", fail=True)
                self.assertFalse(self.archive.exists())
                self.assertEqual(self.loose(), loose)
                self.assertEqual((self.meta / "HEAD").read_bytes(), head)
                self.assertEqual((self.repo / "file").read_bytes(), b"latest")
                self.assertEqual(pack.read_bytes(), raw)
                pack.write_bytes(original)
                self.flow("doctor")
        moved = self.home / "missing"
        pack.rename(moved)
        self.flow("doctor", fail=True)
        self.flow("backup", self.archive, fail=True)
        wrong_id = pack.with_name("0" * 64 + ".pack")
        moved.rename(wrong_id)
        self.flow("doctor", fail=True)
        self.flow("pack", fail=True)
        wrong_id.rename(pack)
        self.assertFalse(self.archive.exists())
        self.assertEqual(self.flow("show", first, "file"), content)

    @unittest.skipUnless(os.name == "posix", "requires filesystem symlinks")
    def test_rejects_pack_directory_and_object_symlinks(self):
        (self.repo / "file").write_bytes(b"contents")
        self.flow("save", "loose")
        self.flow("pack")
        pack, = self.packs()
        external = self.home / "outside"
        pack.parent.rename(external)
        pack.parent.symlink_to(external, target_is_directory=True)
        self.flow("doctor", fail=True)
        self.flow("pack", fail=True)
        pack.parent.unlink()
        external.rename(pack.parent)
        pack.rename(external)
        data = external.read_bytes()
        pack.symlink_to(external)
        self.flow("doctor", fail=True)
        self.flow("pack", fail=True)
        self.assertEqual(external.read_bytes(), data)
        pack.unlink()
        external.rename(pack)
        self.flow("doctor")

    @unittest.skipUnless(shutil.which("git"), "requires Git exchange")
    def test_pack_imported_git_history_then_export_exact_refs(self):
        self.env.update(
            PATH=os.environ["PATH"], GIT_CONFIG_NOSYSTEM="1",
            GIT_AUTHOR_NAME="User", GIT_COMMITTER_NAME="User",
            GIT_AUTHOR_EMAIL="user@example.org", GIT_COMMITTER_EMAIL="user@example.org",
        )
        source = self.home / "git"
        source.mkdir()

        def git(*args, cwd=source):
            return subprocess.run(
                ["git", *args], cwd=cwd, env=self.env, check=True,
                stdin=subprocess.DEVNULL, capture_output=True, timeout=15,
            ).stdout

        git("init", "-q", "-b", "main")
        (source / "file").write_bytes(bytes(range(256)))
        git("add", "file")
        git("commit", "-qm", "binary")
        git("branch", "before")
        (source / "file").write_bytes(b"replacement")
        git("commit", "-qam", "updated")
        imported = self.home / "flow"
        self.flow("import", source, imported, cwd=self.home)
        self.assertGreater(self.data("pack", cwd=imported)["packed"], 0)
        self.flow("doctor", cwd=imported)
        exported = self.home / "exported"
        self.flow("export", "--git", exported, cwd=imported)
        self.assertEqual(git("show-ref", "--heads"), git("show-ref", "--heads", cwd=exported))
        self.assertEqual(git("show", "before:file", cwd=exported), bytes(range(256)))
        git("fsck", "--strict", cwd=exported)


if __name__ == "__main__":
    unittest.main()
