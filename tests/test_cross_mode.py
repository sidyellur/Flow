"""Run the same merges through a local project and a server checkout.

Both modes must reach the same decision, report the same conflicts and leave
the same files. Use the disposable test_acceptance environment.
"""

from importlib import import_module
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


def setUpModule():
    global server
    if not os.environ.get("FLOW_TOKEN"):
        raise unittest.SkipTest("Configure disposable server credentials per tests/README.md")
    server = import_module(f"{__package__}.test_acceptance" if __package__ else "test_acceptance")
    server.setUpModule()


BIG = "".join(f"line {i}\n" for i in range(5000)).encode()

# name: (base, first writer, second writer). None deletes a path.
SCENARIOS = {
    "disjoint files": ({"a": b"a\n", "b": b"b\n"}, {"a": b"A\n"}, {"b": b"B\n"}),
    "separate lines": ({"f": b"1\n2\n3\n4\n5\n"}, {"f": b"A\n2\n3\n4\n5\n"}, {"f": b"1\n2\n3\n4\nB\n"}),
    "adjacent lines": ({"f": b"1\n2\n3\n4\n5\n"}, {"f": b"1\nA\n3\n4\n5\n"}, {"f": b"1\n2\nB\n4\n5\n"}),
    "same line": ({"f": b"1\n2\n3\n"}, {"f": b"1\nA\n3\n"}, {"f": b"1\nB\n3\n"}),
    "identical edits": ({"f": b"1\n2\n3\n"}, {"f": b"1\nX\n3\n"}, {"f": b"1\nX\n3\n"}),
    "add/add different": ({"k": b"k\n"}, {"n": b"a\n"}, {"n": b"b\n"}),
    "add/add identical": ({"k": b"k\n"}, {"n": b"same\n"}, {"n": b"same\n"}),
    "delete vs edit": ({"f": b"1\n2\n", "k": b"k\n"}, {"f": None}, {"f": b"1\nB\n"}),
    "edit vs delete": ({"f": b"1\n2\n", "k": b"k\n"}, {"f": b"1\nA\n"}, {"f": None}),
    "delete/delete": ({"f": b"1\n", "k": b"k\n"}, {"f": None}, {"f": None}),
    "new file vs new directory": ({"k": b"k\n"}, {"d": b"file\n"}, {"d/x": b"child\n"}),
    "new directory vs new file": ({"k": b"k\n"}, {"d/x": b"child\n"}, {"d": b"file\n"}),
    "file becomes directory, other side untouched": (
        {"f": b"1\n", "k": b"k\n"}, {"f": None, "f/x": b"x\n"}, {"k": b"K\n"}),
    "sibling add and delete": ({"d/x": b"x\n", "d/z": b"z\n"}, {"d/x": None}, {"d/y": b"y\n"}),
    "directory emptied vs add inside": ({"d/x": b"x\n", "k": b"k\n"}, {"d/x": None}, {"d/y": b"y\n"}),
    "binary both changed": ({"b": b"\0\1base"}, {"b": b"\0\1aaaa"}, {"b": b"\0\1bbbb"}),
    "binary one side": ({"b": b"\0\1base", "t": b"t\n"}, {"b": b"\0\1aaaa"}, {"t": b"T\n"}),
    "over the line limit": (
        {"big": BIG}, {"big": BIG.replace(b"line 10\n", b"A\n")}, {"big": BIG.replace(b"line 4900\n", b"B\n")}),
    "CRLF separate lines": (
        {"f": b"1\r\n2\r\n3\r\n4\r\n5"}, {"f": b"A\r\n2\r\n3\r\n4\r\n5"}, {"f": b"1\r\n2\r\n3\r\n4\r\nB"}),
    "no trailing newline": ({"f": b"1\n2"}, {"f": b"1\n2\nA"}, {"f": b"0\n1\n2"}),
    "rename vs edit": ({"old": b"1\n2\n"}, {"old": None, "new": b"1\n2\n"}, {"old": b"1\nB\n"}),
    "renamed two ways": ({"old": b"1\n"}, {"old": None, "n1": b"1\n"}, {"old": None, "n2": b"1\n"}),
    "case-differing paths": ({"k": b"k\n"}, {"Readme": b"a\n"}, {"readme": b"b\n"}),
    "empty file vs content": ({"k": b"k\n"}, {"e": b""}, {"e": b"x\n"}),
    "empty repository, different files": ({}, {"a": b"a\n"}, {"b": b"b\n"}),
    "empty repository, same path": ({}, {"a": b"a\n"}, {"a": b"b\n"}),
    "invalid UTF-8 both changed": (
        {"f": b"\xff\n1\n2\n3\n"}, {"f": b"\xff\nA\n2\n3\n"}, {"f": b"\xff\n1\n2\nB\n"}),
    "nested directories": (
        {"a/b/c/d": b"1\n", "a/b/e": b"2\n"}, {"a/b/c/d": b"A\n"}, {"a/b/e": b"B\n"}),
}
FILE_BECOMES_DIRECTORY = ({"f": b"1\n", "k": b"k\n"}, {"f": None, "f/x": b"x\n"}, {"f": b"2\n"})


class CrossMode(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.top = Path(temp.name)

    def flow(self, cwd, *args, success=True):
        proc = subprocess.run(
            [server.BIN, "--json", *args], cwd=cwd, timeout=60,
            env={"HOME": str(self.top), "FLOW_URL": server.URL, "FLOW_TOKEN": server.TOKEN},
            stdin=subprocess.DEVNULL, capture_output=True,
        )
        self.assertGreaterEqual(proc.returncode, 0, args)
        if success is not None:
            self.assertEqual(proc.returncode == 0, success, (args, proc.stdout, proc.stderr))
        return proc.returncode, json.loads(proc.stdout if proc.returncode == 0 else proc.stderr)

    @staticmethod
    def edit(root, changes):
        for path, content in changes.items():
            target = root / path
            if target.is_dir():
                shutil.rmtree(target)
            elif content is None:
                target.unlink()
            if content is not None:
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(content)

    @staticmethod
    def files(root):
        return {
            str(p.relative_to(root)): p.read_bytes()
            for p in sorted(root.rglob("*")) if p.is_file() and ".flow" not in p.relative_to(root).parts
        }

    def seed(self, root, base):
        if base:
            self.edit(root, base)
            self.flow(root, "save", "base")
            self.flow(root, "submit")

    def finish(self, root, second, operation):
        """Save the second writer's edits and integrate. Return what a client can observe."""
        self.edit(root, second)
        self.flow(root, "save", "second")
        code, body = self.flow(root, operation, success=None)
        if code:
            return {"code": body["code"], "conflicts": sorted((c["path"], c["kind"]) for c in body["conflicts"])}
        if operation == "submit":
            self.flow(root, "sync")
        return {"files": self.files(root)}

    def local(self, base, first, second, operation):
        root = Path(tempfile.mkdtemp(dir=self.top))
        self.flow(root, "init")
        self.seed(root, base)
        self.flow(root, "start", "first", "--branch", "main")
        self.flow(root, "start", "second", "--branch", "main")
        self.flow(root, "switch", "first")
        self.edit(root, first)
        self.flow(root, "save", "first")
        self.flow(root, "submit")
        self.flow(root, "switch", "second")
        return self.finish(root, second, operation)

    def shared(self, base, first, second, operation):
        top = Path(tempfile.mkdtemp(dir=self.top))
        repo = server.uid()
        self.flow(top, "init", repo, "one")
        self.seed(top / "one", base)
        self.flow(top, "open", repo, "two")
        self.edit(top / "one", first)
        self.flow(top / "one", "save", "first")
        self.flow(top / "one", "submit")
        return self.finish(top / "two", second, operation)

    def compare(self, scenario):
        for operation in ("submit", "sync"):
            with self.subTest(operation=operation):
                self.assertEqual(self.local(*scenario, operation), self.shared(*scenario, operation))

    def test_both_modes_agree_on_merges_and_conflicts(self):
        for name, scenario in SCENARIOS.items():
            with self.subTest(name):
                self.compare(scenario)

    # Known differences, tracked in https://github.com/sidyellur/Flow/issues/4.
    # Both modes reject these. Remove the marker once the reports match.

    @unittest.expectedFailure
    def test_file_replaced_by_directory_reports_the_same_conflicts(self):
        self.compare(FILE_BECOMES_DIRECTORY)

    def criss_cross(self, root):
        (root / "k").write_bytes(b"base\n")
        self.flow(root, "save", "base")
        self.flow(root, "submit")
        heads = {}
        for name in ("x", "y"):
            self.flow(root, "branch", name)
        for name in ("x", "y"):
            self.flow(root, "start", f"w{name}", "--branch", name)
            (root / name).write_bytes(b"1\n")
            heads[name] = self.flow(root, "save", name)[1]["id"]
            self.flow(root, "submit")
        for name, other in (("x", "y"), ("y", "x")):
            self.flow(root, "switch", f"w{name}")
            self.flow(root, "merge", heads[other])
        self.flow(root, "submit")
        self.flow(root, "switch", "wx")
        self.flow(root, "submit")
        return self.flow(root, "merge", "y", success=False)[1]["code"]

    def both_criss_cross(self):
        local = Path(tempfile.mkdtemp(dir=self.top))
        self.flow(local, "init")
        self.flow(self.top, "init", server.uid(), "shared")
        return self.criss_cross(local), self.criss_cross(self.top / "shared")

    def test_criss_cross_history_is_rejected_in_both_modes(self):
        for code in self.both_criss_cross():
            self.assertIn(code, ("ambiguous_base", "local_error"))

    @unittest.expectedFailure
    def test_criss_cross_history_reports_the_same_error_code(self):
        local, shared = self.both_criss_cross()
        self.assertEqual(local, shared)


if __name__ == "__main__":
    unittest.main()
