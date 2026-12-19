"""Local integrity and recovery through the real CLI, including an optional Git round trip."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLOW_BIN", ROOT / "target/debug/flow")).resolve()


class Recovery(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        self.repo = self.home / "original"
        self.repo.mkdir()
        self.env = {"HOME": str(self.home), "PATH": "", "LANG": "C.UTF-8"}
        self.archive = self.home / "history.flowbackup"
        self.destination = self.home / "fresh copy"
        self.flow("init")

    def flow(self, *args, cwd=None, success=True):
        result = subprocess.run(
            [BIN, *args], cwd=cwd or self.repo, env=self.env,
            stdin=subprocess.DEVNULL, capture_output=True, timeout=15,
        )
        if success:
            self.assertEqual(result.returncode, 0, (args, result.stdout, result.stderr))
            return result.stdout
        self.assertGreater(result.returncode, 0, (args, result.stdout, result.stderr))
        self.assertTrue(result.stderr.strip(), args)
        return result.stderr

    def data(self, *args, **kwargs):
        return json.loads(self.flow("--json", *args, **kwargs))

    def test_saved_history_round_trip_without_unsaved_or_ignored_files(self):
        payload = self.repo / "binary data"
        payload.write_bytes(bytes(range(256)))
        first = self.data("save", "base")["id"]
        self.flow("submit")
        self.flow("branch", "stable")
        self.flow("start", "new task")
        payload.write_bytes(b"second")
        (self.repo / "empty").touch()
        self.flow("save", "second")
        payload.write_bytes(b"unsaved")
        (self.repo / ".env").write_text("secret")
        report = self.data("doctor")
        self.flow("backup", self.archive)
        self.flow("recover", self.archive, self.destination, cwd=self.home)
        self.assertEqual(self.data("doctor", cwd=self.destination), report)
        self.assertEqual((self.destination / "binary data").read_bytes(), b"second")
        self.assertEqual((self.destination / "empty").read_bytes(), b"")
        self.assertFalse((self.destination / ".env").exists())
        self.assertEqual(payload.read_bytes(), b"unsaved")
        for spec in [first, "main", "stable"]:
            self.assertEqual(
                self.flow("show", spec, "binary data", cwd=self.destination),
                bytes(range(256)),
            )
        self.assertEqual((self.destination / ".flow" / ".gitignore").read_text(), "*\n")

    @unittest.skipUnless(os.name == "posix", "POSIX file modes")
    def test_modes_and_links_round_trip(self):
        program = self.repo / "run"
        program.write_bytes(b"#!/bin/sh\n")
        program.chmod(0o755)
        (self.repo / "entry").symlink_to("run")
        self.flow("save", "program")
        self.flow("backup", self.archive)
        self.flow("recover", self.archive, self.destination)
        self.assertTrue((self.destination / "run").stat().st_mode & 0o100)
        self.assertEqual(os.readlink(self.destination / "entry"), "run")

    def test_deleted_workspace_survives_backup_and_recovery(self):
        self.flow("start", "feature")
        file = self.repo / "task"
        file.write_text("saved feature")
        self.flow("save", "unsubmitted")
        self.flow("switch", "default")
        self.flow("workspace", "remove", "feature")
        timeline = self.data("timeline", "--limit", "2")
        self.assertEqual(len(timeline), 2)
        self.assertEqual(timeline[0]["removed"], ["feature"])
        self.assertEqual(timeline[0]["previous"], timeline[1]["id"])
        self.flow("backup", self.archive)
        self.flow("recover", self.archive, self.destination)
        self.flow("workspace", "recover", "feature", cwd=self.destination)
        self.assertFalse((self.destination / "task").exists())
        self.flow("workspace", "recover", "feature", cwd=self.destination, success=False)
        self.flow("workspace", "recover", "never", cwd=self.destination, success=False)
        self.flow("switch", "feature", cwd=self.destination)
        self.assertEqual((self.destination / "task").read_text(), "saved feature")

    def test_never_overwrite_and_never_nest_backups(self):
        self.flow("backup", self.repo / "nested", success=False)
        self.flow("backup", self.repo / ".flow" / "nested", success=False)
        self.flow("backup", self.archive)
        original = self.archive.read_bytes()
        self.flow("backup", self.archive, success=False)
        self.assertEqual(self.archive.read_bytes(), original)
        self.destination.mkdir()
        self.flow("recover", self.archive, self.destination, success=False)
        self.assertEqual(list(self.destination.iterdir()), [])
        keep = self.destination / "unsaved"
        keep.write_bytes(b"private")
        self.flow("recover", self.archive, self.destination, success=False)
        self.assertEqual(keep.read_bytes(), b"private")
        self.flow("recover", self.archive, self.repo / "nested", success=False)
        self.assertFalse((self.repo / "nested").exists())
        checkout = self.home / "git"
        checkout.mkdir()
        (checkout / ".git").touch()  # Linked worktrees use a file.
        self.flow("backup", checkout / "nested", success=False)
        self.flow("recover", self.archive, checkout / "nested", success=False)
        self.assertFalse((checkout / "nested").exists())
        for name in [".flow", ".git"]:
            self.flow("backup", self.home / name, success=False)
            self.flow("recover", self.archive, self.home / name, success=False)

    def test_recovery_limit_counts_each_path_before_creating_destination(self):
        content = bytes(32 * 1024)
        for i in range(20):
            (self.repo / f"copy-{i}").write_bytes(content)
        self.flow("save", "Shared content")
        self.flow("backup", self.archive)
        self.assertLess(self.archive.stat().st_size, len(content))

        size = len(content) * 20
        for limit in ["invalid", "-1", str(size - 1)]:
            with self.subTest(limit=limit):
                self.env["FLOW_RECOVER_MAX_BYTES"] = limit
                err = self.flow("recover", self.archive, self.destination, success=False)
                self.assertIn(b"FLOW_RECOVER_MAX_BYTES", err)
                self.assertFalse(self.destination.exists())
                self.assertFalse(list(self.home.glob(".flow-recover-*")))

        self.env["FLOW_RECOVER_MAX_BYTES"] = str(size)
        self.flow("recover", self.archive, self.destination)
        for i in range(20):
            self.assertEqual((self.destination / f"copy-{i}").read_bytes(), content)

    def test_bad_archive_fails_before_destination_creation(self):
        self.flow("backup", self.archive)
        raw = self.archive.read_bytes()
        for broken in [b"", raw[:20], raw[:-1], raw[:128] + b"garbage" + raw[135:]]:
            self.archive.write_bytes(broken)
            self.flow("recover", self.archive, self.destination, success=False)
            self.assertFalse(self.destination.exists())

    def test_old_objects_and_damaged_head(self):
        file = self.repo / "task"
        meta = self.repo / ".flow"
        existing = set((meta / "blobs").glob("*/*"))
        file.write_text("first")
        first = self.data("save", "old")["id"]
        # Exercise both old file content and any blob-backed tree pointers.
        first_blobs = set((meta / "blobs").glob("*/*")) - existing
        self.assertTrue(first_blobs)
        old_op_id = (meta / "HEAD").read_text().strip()
        file.write_text("second")
        self.flow("save", "latest")
        self.flow("backup", self.archive)
        for obj in [
            *sorted(first_blobs),
            meta / "revisions" / first[:2] / first,
            meta / "operations" / old_op_id[:2] / old_op_id,
        ]:
            with self.subTest(object=obj):
                saved = obj.read_bytes()
                obj.write_bytes(b"damaged")
                self.flow("doctor", success=False)
                self.flow("backup", self.home / "bad", success=False)
                self.assertFalse((self.home / "bad").exists())
                obj.unlink()
                self.flow("doctor", success=False)
                obj.write_bytes(saved)
                self.flow("doctor")
        (meta / "HEAD").write_bytes(b"damaged")
        self.flow("doctor", success=False)
        self.flow("recover", self.archive, self.destination)
        self.assertEqual((meta / "HEAD").read_bytes(), b"damaged")
        self.assertEqual((self.destination / "task").read_text(), "second")
        self.flow("doctor", cwd=self.destination)

    def test_opt_in_snapshots_are_independent(self):
        self.env["FLOW_BACKUP_DIR"] = str(self.home)
        (self.repo / "task").write_text("first")
        self.flow("save", "one")
        first, = self.home.glob("*.flowbackup")
        self.flow("status")
        self.flow("doctor")
        self.assertEqual(list(self.home.glob("*.flowbackup")), [first])
        (self.repo / "task").write_text("second")
        self.flow("save", "two")
        self.assertEqual(len(list(self.home.glob("*.flowbackup"))), 2)
        del self.env["FLOW_BACKUP_DIR"]
        self.flow("recover", first, self.destination)
        self.assertEqual((self.destination / "task").read_text(), "first")

    def test_failed_backup_warns_without_rolling_back_save(self):
        self.env["FLOW_BACKUP_DIR"] = str(self.home / "missing")
        (self.repo / "work").write_text("must survive")
        result = subprocess.run(
            [BIN, "--json", "save", "local change"], cwd=self.repo, env=self.env,
            stdin=subprocess.DEVNULL, capture_output=True, timeout=15, check=True,
        )
        self.assertEqual(json.loads(result.stderr)["code"], "backup_warning")
        saved = json.loads(result.stdout)["id"]
        self.assertEqual(self.flow("show", saved, "work"), b"must survive")
        self.flow("backup", self.archive)
        self.flow("recover", self.archive, self.destination)
        self.assertEqual((self.destination / "work").read_text(), "must survive")

    @unittest.skipUnless(shutil.which("git"), "Git needed only for import and export")
    def test_auto_backup_on_import_retains_git_graph(self):
        source = self.home / "git"
        source.mkdir()
        self.env.update(
            GIT_CONFIG_NOSYSTEM="1", GIT_AUTHOR_NAME="User", GIT_COMMITTER_NAME="User",
            GIT_AUTHOR_EMAIL="user@example.org", GIT_COMMITTER_EMAIL="user@example.org",
            PATH=os.environ["PATH"], FLOW_BACKUP_DIR=str(self.home),
        )

        def git(*args, cwd=source):
            return subprocess.run(
                ["git", *args], cwd=cwd, env=self.env, check=True,
                stdin=subprocess.DEVNULL, capture_output=True, timeout=15,
            ).stdout

        git("init", "-q", "-b", "main")
        (source / "file").write_bytes(b"base")
        git("add", "file")
        git("commit", "-qm", "first")
        git("switch", "-qc", "topic")
        (source / "file").write_bytes(bytes(range(256)))
        git("commit", "-qam", "second")
        git("switch", "-q", "main")
        git("merge", "-q", "--no-ff", "topic", "-m", "merge")
        git("branch", "old", "HEAD^")
        heads = git("show-ref", "--heads")
        graph = git("rev-list", "--all", "--parents")
        imported = self.home / "imported"
        self.flow("import", source, imported, cwd=self.home)
        archive, = self.home.glob("*.flowbackup")
        del self.env["FLOW_BACKUP_DIR"]
        self.env["PATH"] = ""
        self.flow("recover", archive, self.destination, cwd=self.home)
        self.assertEqual(self.data("doctor", cwd=imported), self.data("doctor", cwd=self.destination))
        self.env["PATH"] = os.environ["PATH"]
        exported = self.home / "exported"
        self.flow("export", "--git", exported, cwd=self.destination)
        self.assertEqual(heads, git("show-ref", "--heads", cwd=exported))
        self.assertEqual(graph, git("rev-list", "--all", "--parents", cwd=exported))
        self.assertEqual((exported / "file").read_bytes(), bytes(range(256)))
        git("fsck", "--strict", cwd=exported)


if __name__ == "__main__":
    unittest.main()
