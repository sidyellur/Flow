"""Direct HTTP coverage for mode-aware merges, bypassing CLI validation."""

from importlib import import_module
import os
import unittest


def setUpModule():
    global server
    if not os.environ.get("FLOW_TOKEN"):
        raise unittest.SkipTest("Configure disposable server credentials per tests/README.md")
    server = import_module(f"{__package__}.test_acceptance" if __package__ else "test_acceptance")
    server.setUpModule()


class ServerModes(unittest.TestCase):
    def setUp(self):
        repo = server.uid()
        self.prefix = "/repos/" + repo
        self.initial = server.request("POST", "/repos", {"name": repo})["head"]

    def get(self, route, **kwargs):
        return server.request("GET", self.prefix + route, **kwargs)

    def post(self, route, body=None, **kwargs):
        return server.request("POST", self.prefix + route, body, **kwargs)

    def blob(self, payload):
        return self.post("/blobs", payload)["hash"]

    def start(self, name):
        return self.post("/workspaces", dict(name=name, branch="main"))["head"]

    def save(self, name, head, changes, **kwargs):
        return self.post("/changesets", dict(workspace=name, expected_head=head, changes=changes,
                                             message="edit", key=server.uid()), **kwargs)

    def submit(self, name, head, **kwargs):
        return self.post("/submissions", dict(workspace=name, expected_head=head, target="main",
                                              key=server.uid()), **kwargs)

    def sync(self, name, head, target, **kwargs):
        return self.post(f"/workspaces/{name}/sync",
                         dict(expected_head=head, at=target, key=server.uid()), **kwargs)

    def test_invalid_modes_and_unsafe_targets_leave_head_unchanged(self):
        base = self.start("w")
        regular = self.blob(b"safe")
        for mode in ("100644", "100600", "040000", "160000", "120000:100755"):
            with self.subTest(mode=mode):
                self.save("w", base, {"f": mode + ":" + regular}, expected=[400])
        for path, target in [
            ("l", b""), ("l", b"\xff"), ("l", b"x" * 4097), ("l", b"/etc"),
            ("d/l", b"../../outside"), ("l", b".flow/head"), ("l", b"l"),
            (".flowignore", b"ignore"),
        ]:
            with self.subTest(path=path, length=len(target)):
                self.save("w", base, {path: "120000:" + self.blob(target)}, expected=[400])
        self.assertEqual(self.get("/workspaces/w")["head"], base)
        self.assertEqual(self.get("/tree?at=" + base), {})

    def test_individually_safe_links_cannot_escape_when_combined(self):
        parent = {"d/l": "120000:" + self.blob(b"..")}
        child = {"x": "120000:" + self.blob(b"d/l/../outside")}
        a = self.save("a", self.start("a"), parent)["id"]
        b = self.save("b", self.start("b"), child)["id"]
        self.assertEqual(self.submit("a", a)["head"], a)
        for rebuild in (False, True):
            if rebuild:
                self.assertEqual(self.post("/rebuild")["id"], a)
            # Exercise the graph in both directions and in a direct save.
            for result in (self.submit("b", b, expected=[400]),
                           self.sync("b", b, a, expected=[400]),
                           self.save("a", a, child, expected=[400])):
                self.assertIn("escape", result["message"])
            self.assertEqual(self.get("/workspaces/b")["head"], b)
            self.assertEqual(self.get("/tree?at=" + a), parent)
            self.assertEqual(self.get("/tree?at=" + b), child)
            self.assertEqual(self.get("/branches")[0]["head"], a)
        # Replacing a link with a regular file must remove the graph edge.
        resolved = self.save("a", a, {"d/l": self.blob(b".."), **child})["id"]
        self.assertEqual(self.submit("a", resolved)["head"], resolved)

    def test_binary_edit_merges_with_executable_bit_and_survives_rebuild(self):
        old = self.blob(b"old\0")
        new = self.blob(b"new\0")
        alias = "120000:" + self.blob(b"bin/run")
        base = self.save("base", self.start("base"), {"bin/run": old, "alias": alias})["id"]
        self.submit("base", base)
        mode = self.save("mode", self.start("mode"), {"bin/run": "100755:" + old})["id"]
        edit = self.save("edit", self.start("edit"), {"bin/run": new})["id"]
        self.submit("mode", mode)
        joined = self.submit("edit", edit)["head"]
        synced = self.sync("edit", edit, mode)["head"]
        self.assertEqual(self.post("/rebuild")["id"], joined)
        patch = {"bin/run": "100755:" + new}
        for rev in (joined, synced):
            self.assertEqual(self.get("/tree?at=" + rev), {**patch, "alias": alias})
            self.assertEqual(self.get("/files/bin/run?at=" + rev, raw=True), b"new\0")
            self.assertEqual(self.get("/files/alias?at=" + rev, raw=True), b"bin/run")
        self.assertEqual(self.get(f"/diff?from={mode}&to={joined}"), patch)

    def test_link_type_and_directory_conflicts_return_downloadable_blob_ids(self):
        original, target, edit = [self.blob(b) for b in (b"old", b"target", b"edit")]
        seed = self.save("seed", self.start("seed"), {"f": original})["id"]
        self.submit("seed", seed)
        link, executable = "120000:" + target, "100755:" + edit
        a = self.save("a", self.start("a"), {"f": link, "dir": link})["id"]
        b = self.save("b", self.start("b"), {"f": executable, "dir/run": executable})["id"]
        self.submit("a", a)
        for result in [self.submit("b", b, expected=[409]), self.sync("b", b, a, expected=[409])]:
            conflicts = {c["path"]: c for c in result["conflicts"]}
            self.assertEqual({p: c["kind"] for p, c in conflicts.items()},
                             {"f": "symlink_or_type", "dir": "file_directory",
                              "dir/run": "file_directory"})
            self.assertEqual(conflicts["dir/run"]["ours"], edit)
            self.assertEqual(conflicts["dir"]["theirs"], target)
            for side, data in [("base", b"old"), ("ours", b"edit"), ("theirs", b"target")]:
                self.assertEqual(self.get("/blobs/" + conflicts["f"][side], raw=True), data)
