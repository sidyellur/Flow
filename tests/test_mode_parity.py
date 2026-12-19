"""Run identical histories through local storage and a direct server checkout."""

from importlib import import_module
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


def setUpModule():
    global server
    if not os.environ.get("FLOW_TOKEN"):
        raise unittest.SkipTest("Configure a disposable server per tests/README.md")
    server = import_module(f"{__package__}.test_acceptance" if __package__ else "test_acceptance")
    server.setUpModule()


class ModeParity(unittest.TestCase):
    def setup_checkout(self, mode):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        if mode == "local":
            self.flow("init")
        else:
            repo = server.uid()
            self.flow("init", repo)
            self.root /= repo

    def flow(self, *args, failure=False):
        result = subprocess.run(
            [server.BIN, "--json", *args], cwd=self.root, stdin=subprocess.DEVNULL,
            env={"HOME": str(self.root), "FLOW_URL": server.URL, "FLOW_TOKEN": server.TOKEN},
            capture_output=True, timeout=20,
        )
        self.assertEqual(result.returncode, int(failure), (args, result.stdout, result.stderr))
        return json.loads(result.stderr if failure else result.stdout)

    def save(self, edits, message):
        for name, content in edits.items():
            path = self.root / name
            if content is None:
                path.unlink()
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(content)
        return self.flow("save", message)["id"]

    def snapshot(self):
        return {str(p.relative_to(self.root)): p.read_bytes() for p in self.root.rglob("*")
                if p.relative_to(self.root).parts[0] != ".flow" and p.is_file()}

    def diverge(self, mode, base, upstream, mine):
        self.setup_checkout(mode)
        if base:
            self.save(base, "base")
            self.flow("submit")
        self.flow("start", "upstream", "--branch", "main")
        self.save(upstream, "upstream")
        self.flow("start", "mine", "--branch", "main")
        self.save(mine, "mine")
        self.flow("switch", "upstream")
        self.flow("submit")
        self.flow("switch", "mine")

    def check_merge(self, base, upstream, mine, expected):
        for first in ("sync", "submit"):
            for mode in ("local", "server"):
                with self.subTest(first=first, mode=mode):
                    self.diverge(mode, base, upstream, mine)
                    self.flow(first)
                    self.flow("submit" if first == "sync" else "sync")
                    self.assertEqual(self.snapshot(), expected)

    def test_disjoint_edits_preserve_both_sides_and_exact_bytes(self):
        self.check_merge(
            {"text": b"a\r\nb\r\nc", "remove": b"old", "same": b"a", "binary": b"\0",
             "lines": b"1\n2\n3\n", "no-newline": b"1\n2"},
            {"text": b"A\r\nb\r\nc", "new": b"x", "same": b"b", "binary": b"\0new",
             "lines": b"A\n2\n3\n", "no-newline": b"1\n2\nA"},
            {"text": b"a\r\nb\r\nC", "new": b"x", "same": b"b", "remove": None,
             "lines": b"1\n2\nB\n", "no-newline": b"0\n1\n2"},
            {"text": b"A\r\nb\r\nC", "new": b"x", "same": b"b", "binary": b"\0new",
             "lines": b"A\n2\nB\n", "no-newline": b"0\n1\n2\nA"},
        )

    def test_nested_edits_deletions_and_file_to_directory_changes(self):
        self.check_merge(
            {"a/b/c/d": b"d", "a/b/e": b"e", "f": b"file", "keep/x": b"x", "keep/z": b"z",
             "empty/x": b"x", "old": b"original", "remove": b"remove"},
            {"a/b/c/d": b"D", "f": None, "f/x": b"x", "keep/x": None, "empty/x": None,
             "old": None, "n1": b"original", "remove": None},
            {"a/b/e": b"E", "keep/y": b"y", "empty/y": b"y", "old": None, "n2": b"original",
             "remove": None},
            {"a/b/c/d": b"D", "a/b/e": b"E", "f/x": b"x", "keep/y": b"y", "keep/z": b"z",
             "empty/y": b"y", "n1": b"original", "n2": b"original"},
        )

    def test_distinct_files_from_empty_project(self):
        self.check_merge({}, {"a": b"a"}, {"b": b"b"}, {"a": b"a", "b": b"b"})

    def test_paths_differing_only_by_case(self):
        with tempfile.TemporaryDirectory() as folder:
            (Path(folder) / "Readme").touch()
            if (Path(folder) / "readme").exists():
                self.skipTest("Requires a case-sensitive filesystem")
        self.check_merge({"k": b"k"}, {"Readme": b"a"}, {"readme": b"b"},
                         {"k": b"k", "Readme": b"a", "readme": b"b"})

    def check_conflicts(self, base, upstream, mine, expected, inspect_path=None):
        for mode in ("local", "server"):
            with self.subTest(mode=mode):
                self.diverge(mode, base, upstream, mine)
                before = self.snapshot()
                for command in ("sync", "submit"):
                    result = self.flow(command, failure=True)
                    self.assertEqual(result["code"], "conflict")
                    self.assertCountEqual([(c["path"], c["kind"]) for c in result["conflicts"]],
                                          expected)
                    if inspect_path:
                        for side, edits in [("base", base), ("ours", mine), ("theirs", upstream)]:
                            data = self.flow("conflicts", "--path", inspect_path, "--side", side)
                            self.assertEqual(bytes(data["bytes"]), edits[inspect_path])
                    self.assertEqual(self.snapshot(), before)

    def test_conflicts_match_in_kind_path_and_preserved_work(self):
        self.check_conflicts(
            {"text": b"a\nb\nc\n", "file": b"old", "bin": b"\0old"},
            {"text": b"b\nb\nc\n", "file": None, "file/x": b"new", "add": b"theirs",
             "bin": b"\0b", "shape": b"file"},
            {"text": b"c\nb\nc\n", "file": b"local", "add": b"ours", "bin": b"\0c",
             "shape/child": b"child"},
            [("text", "overlap"), ("bin", "binary"), ("file", "delete_edit"),
             ("add", "add_add"), ("shape", "file_directory"), ("shape/child", "file_directory")],
            inspect_path="bin",
        )

    def test_empty_project_and_conflicting_additions(self):
        self.check_conflicts({}, {"file": b"a"}, {"file": b"b"}, [("file", "add_add")])

    def test_conflicts_on_rename_delete_and_file_directory_collision(self):
        self.check_conflicts(
            {"old": b"original", "edit": b"a"},
            {"old": None, "renamed": b"original", "edit": b"b", "d/x": b"x", "empty": b""},
            {"old": b"edited", "edit": None, "d": b"file", "empty": b"x"},
            [("old", "delete_edit"), ("edit", "delete_edit"), ("empty", "add_add"),
             ("d", "file_directory"), ("d/x", "file_directory")],
        )

    def test_adjacent_lines_invalid_utf8_and_line_limit(self):
        big = b"".join(f"line {i}\n".encode() for i in range(5000))
        self.check_conflicts(
            {"lines": b"1\n2\n3\n4\n", "large": big, "invalid": b"\xff\n1\n2\n3\n"},
            {"lines": b"1\nA\n3\n4\n", "large": big.replace(b"line 10\n", b"A\n"),
             "invalid": b"\xff\nA\n2\n3\n"},
            {"lines": b"1\n2\nB\n4\n", "large": big.replace(b"line 4900\n", b"B\n"),
             "invalid": b"\xff\n1\n2\nB\n"},
            [("lines", "overlap"), ("large", "too_large"), ("invalid", "binary")],
        )

    def criss_cross(self, mode):
        self.setup_checkout(mode)
        self.flow("start", "left", "--branch", "main")
        self.save({"a": b"one"}, "one")
        self.flow("start", "right", "--branch", "main")
        self.save({"b": b"two"}, "two")
        self.flow("start", "other")
        self.flow("switch", "left")
        self.flow("submit")
        self.flow("switch", "right")
        ours = self.flow("sync")["head"]
        self.flow("switch", "other")
        theirs = self.flow("submit")["head"]
        self.flow("switch", "right")
        return ours, theirs

    def test_criss_cross_joins_both_parents_without_changing_the_tree(self):
        for mode in ("local", "server"):
            with self.subTest(mode=mode):
                ours, theirs = self.criss_cross(mode)
                joined = self.flow("sync")["head"]
                self.assertEqual(self.flow("show", joined)["commit"]["parents"], [ours, theirs])
                self.assertEqual(self.snapshot(), {"a": b"one", "b": b"two"})

    def test_criss_cross_with_different_trees_refuses_ambiguous_base(self):
        for mode in ("local", "server"):
            with self.subTest(mode=mode):
                _, target = self.criss_cross(mode)
                changed = self.save({"a": b"different"}, "change a")
                for command in ("sync", "submit"):
                    self.assertEqual(self.flow(command, failure=True)["code"], "ambiguous_base")
                    status = self.flow("status")
                    self.assertEqual(status["workspace"]["head"], changed)
                    self.assertEqual(status["target_head"], target)
                    if mode == "server":
                        self.assertEqual(status["status"], "conflict")
                        self.assertTrue(status["ambiguous_base"])
                        self.assertIsNone(status["merge_base"])
                        self.assertIsNone(status["target_changed_paths"])
                    self.assertEqual(self.snapshot(), {"a": b"different", "b": b"two"})
                self.assertEqual(self.flow("start", "keep-changes")["head"], changed)

    def test_checkout_never_overwrites_an_ignored_file(self):
        for mode in ("local", "server"):
            with self.subTest(mode=mode):
                self.setup_checkout(mode)
                self.flow("start", "left", "--branch", "main")
                self.save({"output": b"tracked"}, "one")
                self.flow("start", "right", "--branch", "main")
                self.save({".flowignore": b"output\n"}, "rules")
                (self.root / "output").write_bytes(b"keep")
                self.flow("switch", "left", failure=True)
                self.assertEqual(self.snapshot(), {".flowignore": b"output\n", "output": b"keep"})
