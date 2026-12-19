"""Exercise the installed CLI in an existing directory, without Git or a server.

Run from the repository root after building flow:
    python3 -m unittest discover -s tests -p test_offline.py -v
Set FLOW_BIN to test a different executable.
"""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLOW_BIN", ROOT / "target/debug/flow")).resolve()


class LocalWorkflow(unittest.TestCase):
    def setUp(self):
        sandbox = tempfile.TemporaryDirectory()
        self.addCleanup(sandbox.cleanup)
        self.home = Path(sandbox.name)
        self.root = self.home / "existing project"
        self.root.mkdir()
        # Resolve the executable up front. Each invocation uses a fresh process,
        # a blank HOME, no inherited Flow credentials and no external commands.
        self.env = {
            "HOME": str(self.home),
            "PATH": str(self.home / "no-tools"),
            "LANG": "C.UTF-8",
        }

    def flow(self, *args, cwd=None, success=True):
        result = subprocess.run(
            [BIN, *args], cwd=cwd or self.root, env=self.env,
            stdin=subprocess.DEVNULL, capture_output=True, timeout=15,
        )
        self.assertEqual(
            result.returncode == 0,
            success,
            f"flow {args} returned {result.returncode}: {result.stdout!r} {result.stderr!r}",
        )
        if not success:
            self.assertGreater(result.returncode, 0, "CLI crashed")
            self.assertTrue(result.stderr.strip(), "CLI must explain a failed command")
            return result.stderr
        return result.stdout

    def data(self, *args, **options):
        return json.loads(self.flow("--json", *args, **options))

    def save(self, message):
        return self.data("save", message)["id"]

    def test_history_across_processes(self):
        nested = self.root / "source"
        nested.mkdir()
        source = nested / "with spaces.txt"
        source.write_bytes(b"first\n")
        self.flow("init")
        self.assertTrue((self.root / ".flow").is_dir())
        status = self.data("status")
        self.assertEqual(status["mode"], "local")
        self.assertEqual(status["workspace"]["name"], "default")
        self.assertEqual(status["workspace"]["branch"], "main")
        self.assertEqual(source.read_bytes(), b"first\n")
        self.assertIn(b"with spaces.txt", self.flow("status", cwd=nested))
        first = self.save("initial text")
        source.write_bytes(b"second\n")
        self.assertIn(b"second", self.flow("diff"))
        second = self.save("edited text")
        self.assertNotEqual(first, second)
        self.assertEqual(self.data("history", "--limit", "1")[0]["id"], second)
        self.assertEqual(self.data("history", "--path", "untracked"), [])
        history = self.flow("history", cwd=nested)
        self.assertIn(b"initial text", history)
        self.assertIn(b"edited text", history)
        self.assertIn(b"initial text", self.flow("show", first))
        for rev, expected in [(first, b"first\n"), (second, b"second\n")]:
            self.assertEqual(self.flow("show", rev, "source/with spaces.txt"), expected)
        self.assertFalse((self.root / ".git").exists())

    def test_restore_and_undo_keep_history(self):
        self.flow("init")
        payload = self.root / "payload"
        empty = self.root / "empty"
        payload.write_bytes(bytes(range(256)))
        empty.touch()
        first = self.save("binary and empty")
        payload.unlink()
        empty.write_bytes(b"not empty")
        second = self.save("remove and edit")
        self.flow("undo")
        self.assertEqual(payload.read_bytes(), bytes(range(256)))
        self.assertEqual(empty.read_bytes(), b"")
        self.assertEqual(self.flow("show", second, "empty"), b"not empty")
        self.assertIn(b"remove and edit", self.flow("history"))
        self.flow("restore", second)
        self.assertFalse(payload.exists())
        self.assertEqual(empty.read_bytes(), b"not empty")
        self.assertIn(b"payload", self.flow("status"))
        self.save("reapply")
        self.assertEqual(self.flow("show", first, "payload"), bytes(range(256)))

    def test_unsaved_work_survives_destructive_commands(self):
        self.flow("init")
        source = self.root / "main.txt"
        source.write_bytes(b"committed")
        saved = self.save("base")
        self.flow("workspace", "create", "other")
        source.write_bytes(b"unsaved")
        for args in [
            ("switch", "other"), ("restore", saved), ("undo",),
            ("start", "new"), ("sync",), ("submit",),
        ]:
            with self.subTest(command=args):
                self.flow(*args, success=False)
                self.assertEqual(source.read_bytes(), b"unsaved")
                self.assertEqual(self.flow("show", saved, "main.txt"), b"committed")

    def test_ignore_new_files_and_keep_tracked_changes(self):
        self.flow("init")
        tracked = self.root / "tracked"
        tracked.write_bytes(b"old")
        self.save("before ignore")
        tracked.write_bytes(b"new")
        (self.root / ".flowignore").write_text("# one per line\ntracked\nbuild/\n")
        (self.root / "build").mkdir()
        for path in ["build/log", ".env", ".env.test", ".env.example", "builds"]:
            (self.root / path).write_bytes(b"sample")
        after = self.save("ignore generated files")
        for path in ["build/log", ".env", ".env.test"]:
            with self.subTest(ignored=path):
                self.flow("show", after, path, success=False)
                self.assertEqual((self.root / path).read_bytes(), b"sample")
        self.assertEqual(self.flow("show", after, ".env.example"), b"sample")
        self.assertEqual(self.flow("show", after, "builds"), b"sample")
        self.assertEqual(self.flow("show", after, "tracked"), b"new")

    def test_independent_workspaces_submit_and_sync(self):
        self.flow("init")
        (self.root / "base").touch()
        root = self.save("starting point")
        self.flow("submit")
        self.flow("workspace", "create", "bob")
        self.flow("start", "Alice task")
        self.assertEqual(self.data("status")["workspace"]["name"], "alice-task")
        workspaces = self.data("workspace", "list")
        self.assertEqual({ws["name"] for ws in workspaces}, {"default", "alice-task", "bob"})
        (self.root / "alice").write_bytes(b"left")
        left = self.save("alice change")
        self.flow("switch", "bob")
        self.assertEqual(self.data("status")["workspace"]["head"], root)
        self.assertFalse((self.root / "alice").exists())
        (self.root / "bob").write_bytes(b"right")
        right = self.save("bob change")
        self.flow("submit")
        self.flow("switch", "alice-task")
        self.assertFalse((self.root / "bob").exists())
        self.flow("submit")
        self.flow("switch", "default")
        self.flow("sync")
        self.assertEqual((self.root / "bob").read_bytes(), b"right")
        self.assertEqual((self.root / "alice").read_bytes(), b"left")
        history = self.data("history")
        self.assertEqual(history[0]["parents"], [right, left])
        self.assertTrue({left, right}.issubset({c["id"] for c in history}))
        self.flow("workspace", "remove", "bob")
        self.assertNotIn("bob", {ws["name"] for ws in self.data("workspaces")})
        self.assertEqual(self.flow("show", right, "bob"), b"right")
        self.flow("workspace", "remove", "default", success=False)

    def restore_ignored_file(self):
        self.flow("init")
        file = self.root / "generated"
        file.write_bytes(b"tracked data")
        self.save("before ignore")
        (self.root / ".flowignore").write_text("generated\n")
        with_file = self.save("ignore new files")
        file.unlink()
        self.save("stop tracking generated")
        self.flow("restore", with_file)
        return file

    def test_restored_ignored_files_remain_visible_after_branch_creation(self):
        self.restore_ignored_file()
        self.flow("branch", "checkpoint")
        changes = self.data("status")["local_changes"]
        self.assertEqual([c["path"] for c in changes], ["generated"])
        restored = self.save("bring back generated")
        self.assertEqual(self.flow("show", restored, "generated"), b"tracked data")

    def test_discarded_restore_does_not_track_new_ignored_files_on_return(self):
        file = self.restore_ignored_file()
        file.unlink()
        self.assertEqual(self.data("status")["local_changes"], [])
        self.flow("start", "other")
        self.flow("switch", "default")
        file.write_bytes(b"new local output")
        self.assertEqual(self.data("status")["local_changes"], [])
        (self.root / "new").touch()
        saved = self.save("unrelated change")
        self.flow("show", saved, "generated", success=False)
        self.assertEqual(file.read_bytes(), b"new local output")

    def test_conflict_does_not_change_main(self):
        self.flow("init")
        f = self.root / "same.txt"
        f.write_bytes(b"base")
        self.save("seed")
        self.flow("submit")
        self.flow("workspace", "create", "left")
        self.flow("workspace", "create", "right")
        for name in ("left", "right"):
            self.flow("switch", name)
            f.write_text(name)
            self.save(name)
        self.flow("submit")
        self.flow("switch", "left")
        error = self.data("submit", success=False)
        self.assertEqual(error["code"], "conflict")
        self.assertEqual(self.data("conflicts"), error["conflicts"])
        self.assertEqual(self.data("status")["status"], "conflict")
        for side, content in [("base", b"base"), ("ours", b"left"), ("theirs", b"right")]:
            self.assertEqual(self.flow("conflicts", "--path", "same.txt", "--side", side), content)
        self.assertEqual(f.read_bytes(), b"left")
        self.flow("switch", "default")
        self.flow("sync")
        self.assertEqual(f.read_bytes(), b"right")
        self.assertEqual(self.data("conflicts"), [])
        self.flow("start", "resolve", "--branch", "main")
        f.write_bytes(b"resolved")
        resolved = self.save("resolve conflict on current main")
        self.assertEqual(self.data("submit")["head"], resolved)
        self.assertEqual(self.flow("show", "main", "same.txt"), b"resolved")

    def test_branch_keeps_experiment_off_main_until_merge(self):
        self.flow("init")
        self.flow("branch", "preview")
        self.assertEqual({b["name"] for b in self.data("branch")}, {"main", "preview"})
        self.flow("start", "try it", "--branch", "preview")
        self.assertEqual(self.data("status")["workspace"]["branch"], "preview")
        (self.root / "feature").write_bytes(b"preview")
        self.save("experiment")
        self.flow("submit")
        self.flow("switch", "default")
        self.flow("sync")
        self.assertFalse((self.root / "feature").exists())
        self.flow("merge", "preview")
        self.assertEqual((self.root / "feature").read_bytes(), b"preview")
        self.flow("submit")
        self.flow("start", "verify", "--branch", "main")
        self.assertEqual((self.root / "feature").read_bytes(), b"preview")

    def test_branch_cannot_shadow_revision_or_head(self):
        self.flow("init")
        file = self.root / "file"
        file.write_bytes(b"first")
        first = self.save("base")
        file.write_bytes(b"second")
        self.save("updated")
        for name in ("HEAD", first):
            with self.subTest(branch=name):
                self.flow("branch", name, success=False)
        self.assertEqual(self.flow("show", first, "file"), b"first")
        self.assertEqual(self.flow("show", "HEAD", "file"), b"second")
        self.flow("restore", first)
        self.assertEqual(file.read_bytes(), b"first")

    @unittest.skipUnless(os.name == "posix", "POSIX permission and symlink semantics")
    def test_executable_and_symlink_metadata_roundtrip(self):
        self.flow("init")
        source = self.root / "run"
        source.write_bytes(b"sample text")
        source.chmod(0o755)
        (self.root / "sub").mkdir()
        link = self.root / "sub/link"
        link.symlink_to("../run")
        first = self.save("initial modes")
        source.chmod(0o644)
        changed = self.data("status")["local_changes"]
        self.assertEqual([c["path"] for c in changed], ["run"])
        self.save("remove executable bit")
        link.unlink()
        link.write_bytes(b"plain")
        self.save("replace symlink")
        self.flow("restore", first)
        self.assertTrue(source.stat().st_mode & 0o100)
        self.assertTrue(link.is_symlink())
        self.assertEqual(os.readlink(link), "../run")
        self.assertEqual(link.read_bytes(), b"sample text")

    @unittest.skipUnless(os.name == "posix", "POSIX symlink semantics")
    def test_unsafe_links_do_not_enter_history(self):
        self.flow("init")
        outside = self.home / "private"
        outside.write_text("private data")
        (self.root / "readme").touch()
        saved = self.save("safe")
        link = self.root / "shortcut"
        for target in [str(outside), "../private", ".flow/HEAD", ".git/config"]:
            with self.subTest(target=target):
                link.symlink_to(target)
                try:
                    self.flow("save", "invalid", success=False)
                    self.assertEqual(outside.read_text(), "private data")
                    self.assertEqual(self.data("history")[0]["id"], saved)
                finally:
                    link.unlink()

    def test_ignored_local_file_blocks_replacement(self):
        self.flow("init")
        (self.root / ".flowignore").write_text("cache\n")
        self.save("ignore cache")
        self.flow("start", "other")
        (self.root / ".flowignore").unlink()
        (self.root / "cache").write_text("tracked")
        self.save("track cache")
        self.flow("switch", "default")
        (self.root / "cache").write_text("local only")
        self.flow("switch", "other", success=False)
        self.assertEqual((self.root / "cache").read_text(), "local only")
        self.assertEqual(self.data("status")["workspace"]["name"], "default")

    def test_concurrent_saves_publish_one_revision(self):
        self.flow("init")
        before = self.data("history")[0]["id"]
        (self.root / "file").write_bytes(b"single change")
        jobs = []
        for i in range(4):
            jobs.append(subprocess.Popen(
                [BIN, "save", f"writer {i}"], cwd=self.root, env=self.env,
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            ))
        for job in jobs:
            job.communicate(timeout=10)
            self.assertGreaterEqual(job.returncode, 0)
        self.assertEqual(sum(p.returncode == 0 for p in jobs), 1)
        history = self.data("history")
        self.assertEqual(len(history), 2)
        self.assertEqual(history[0]["parents"], [before])
        self.assertEqual(self.flow("show", history[0]["id"], "file"), b"single change")

    def test_reinitialization_and_unknown_revisions_preserve_work(self):
        self.flow("init")
        (self.root / "file").write_bytes(b"content")
        revision = self.save("existing work")
        for args in [("init",), ("restore", "0" * 64), ("show", "0" * 64)]:
            with self.subTest(args=args):
                self.flow(*args, success=False)
                self.assertEqual(self.data("status")["workspace"]["head"], revision)
                self.assertEqual((self.root / "file").read_bytes(), b"content")

    def test_file_directory_transitions_roundtrip(self):
        self.flow("init")
        item = self.root / "item"
        item.write_bytes(b"file")
        first = self.save("regular file")
        item.unlink()
        item.mkdir()
        (item / "child").write_bytes(b"child")
        second = self.save("replace with directory")
        self.flow("restore", first)
        self.assertEqual(item.read_bytes(), b"file")
        self.save("restore original")
        self.flow("restore", second)
        self.assertEqual((item / "child").read_bytes(), b"child")

    def test_disjoint_text_edits_merge_only_against_current_target(self):
        self.flow("init")
        text = self.root / "file"
        text.write_bytes(b"one\ntwo\nthree\nfour\n")
        base = self.save("base")
        self.flow("submit")
        self.flow("workspace", "create", "other")
        text.write_bytes(b"first\ntwo\nthree\nfour\n")
        left = self.save("first line")
        self.flow("submit")
        self.flow("switch", "other")
        text.write_bytes(b"one\ntwo\nthree\nlast\n")
        right = self.save("last line")
        self.flow("submit", "--expected-target", base, success=False)
        self.assertEqual(self.data("status")["target_head"], left)
        merged = self.data("submit", "--expected-target", left)["head"]
        expected = b"first\ntwo\nthree\nlast\n"
        self.assertEqual(self.flow("show", "main", "file"), expected)
        self.assertEqual(self.data("show", merged)["commit"]["parents"], [left, right])
        self.flow("sync")
        self.assertEqual(text.read_bytes(), expected)
        self.assertEqual(self.data("submit")["head"], merged)

    @unittest.skipUnless(os.name == "posix", "POSIX symlink semantics")
    def test_merging_two_safe_link_snapshots_must_recheck_combined_graph(self):
        self.flow("init")
        # Both links are safe when the other one is absent. Together the
        # first step in the second link resolves back to the checkout root.
        self.flow("workspace", "create", "other")
        (self.root / "alias").symlink_to(".")
        published = self.save("alias")
        self.flow("submit")
        self.flow("switch", "other")
        (self.root / "relative").symlink_to("alias/../target")
        saved = self.save("relative")
        self.flow("submit", success=False)
        self.flow("sync", success=False)
        state = self.data("status")
        self.assertEqual(state["workspace"]["head"], saved)
        self.assertEqual(state["target_head"], published)
        self.assertFalse((self.root / "alias").is_symlink())
        self.assertEqual(os.readlink(self.root / "relative"), "alias/../target")
