"""Black-box local/server tests. Use the disposable test_acceptance environment."""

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
        raise unittest.SkipTest("Configure disposable server credentials per tests/README.md")
    server = import_module(f"{__package__}.test_acceptance" if __package__ else "test_acceptance")
    server.setUpModule()


class ConnectedWorkflow(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name) / "local"
        self.root.mkdir()
        self.repo = server.uid()
        self.peer = self.root.parent / self.repo
        self.flow("init")

    def flow(self, *args, cwd=None, success=True, **env):
        proc = subprocess.run(
            [server.BIN, "--json", *args], cwd=cwd or self.root, timeout=20,
            env={"HOME": str(self.root.parent), "FLOW_URL": server.URL,
                 "FLOW_TOKEN": server.TOKEN, **env},
            stdin=subprocess.DEVNULL, capture_output=True,
        )
        self.assertGreaterEqual(proc.returncode, 0, args)
        self.assertEqual(proc.returncode == 0, success, (args, proc.stdout, proc.stderr))
        return json.loads(proc.stdout if success else proc.stderr)

    def api(self, method, path, *args, **kwargs):
        return server.request(method, f"/repos/{self.repo}/{path}", *args, **kwargs)

    def head(self, branch="main"):
        return next(b["head"] for b in self.api("GET", "branches") if b["name"] == branch)

    def seed(self):
        self.flow("init", self.repo, cwd=self.root.parent)
        (self.peer / "text").write_bytes(b"one\ntwo\nthree\nfour\n")
        (self.peer / "binary").write_bytes(bytes(range(256)))
        self.publish("seed")

    def publish(self, message):
        self.flow("save", message, cwd=self.peer)
        self.flow("submit", cwd=self.peer)

    def test_create_is_explicit_and_normal_operations_stay_offline(self):
        (self.root / "draft").write_bytes(b"private until published")
        self.flow("save", "draft")
        self.flow("connect", self.repo, success=False)
        self.api("GET", "branches", expected=[404])
        binding = self.flow("connect", self.repo, "--create")
        self.assertEqual((binding["repo"], binding["branch"]), (self.repo, "main"))
        self.assertEqual(self.api("GET", "workspaces"), [])
        initial = self.head()
        for cmd in ["submit", "sync"]:
            self.flow(cmd, FLOW_TOKEN="")
        self.assertEqual(self.head(), initial)
        self.flow("start", "other")
        for cmd in ["sync", "submit"]:
            self.flow(cmd, "--server", success=False)
        self.flow("switch", "default")
        self.flow("submit", "--server", success=False, FLOW_TOKEN="invalid")
        changed_url = self.flow("submit", "--server", success=False, FLOW_URL=server.URL + "/other")
        self.assertEqual(changed_url["code"], "local_error")
        draft = self.root / "draft"
        draft.write_bytes(b"unsaved")
        self.flow("submit", "--server", success=False)
        self.assertEqual(draft.read_bytes(), b"unsaved")
        draft.write_bytes(b"private until published")
        self.assertEqual(self.head(), initial)
        outcome = self.flow("submit", "--server")
        self.assertEqual(outcome["status"], "integrated")
        self.assertEqual(self.flow("submit", "--server"), outcome)
        self.assertEqual(len(self.api("GET", "workspaces")), 1)
        self.assertEqual(self.api("GET", f"files/draft?at={self.head()}", raw=True),
                         b"private until published")
        for path in (self.root / ".flow").rglob("*"):
            if path.is_file():
                self.assertFalse(server.TOKEN.encode() in path.read_bytes(), path.name)
        self.flow("disconnect", FLOW_TOKEN="")
        for cmd in ["sync", "submit"]:
            self.flow(cmd, "--server", success=False)

    def test_pull_and_three_way_merge_with_concurrent_publish(self):
        self.seed()
        previous = self.head()
        self.flow("sync", "--server", cwd=self.peer, success=False)
        self.flow("submit", "--server", cwd=self.peer, success=False)
        self.flow("connect", self.repo)
        self.flow("submit", "--server", success=False)
        self.assertEqual(self.head(), previous)
        self.flow("sync", "--server")
        self.assertEqual((self.root / "binary").read_bytes(), bytes(range(256)))
        (self.root / "binary").unlink()
        text = self.root / "text"
        text.write_bytes(b"ONE\ntwo\nthree\nfour\n")
        self.flow("save", "first line and deletion")
        (self.peer / "text").write_bytes(b"one\ntwo\nthree\nFOUR\n")
        self.publish("last line")
        latest = self.head()
        self.flow("submit", "--server", success=False)
        self.assertEqual(self.head(), latest)
        self.flow("sync", "--server")
        self.assertEqual(text.read_bytes(), b"ONE\ntwo\nthree\nFOUR\n")
        self.assertEqual(self.flow("status")["local_changes"], [])
        self.flow("submit", "--server")
        self.assertEqual(list(self.api("GET", f"tree?at={self.head()}")), ["text"])
        self.assertEqual(self.api("GET", f"files/text?at={self.head()}", raw=True), text.read_bytes())
        self.flow("disconnect")
        self.flow("connect", self.repo)  # identical non-empty trees can reconnect

    def test_dirty_or_conflicting_edits_survive_failed_sync(self):
        self.seed()
        self.flow("connect", self.repo)
        self.flow("sync", "--server")
        (self.peer / "text").write_bytes(b"remote")
        self.publish("overlap")
        before = self.head()
        text = self.root / "text"
        text.write_bytes(b"unsaved")
        self.flow("sync", "--server", success=False)
        self.assertEqual(text.read_bytes(), b"unsaved")
        saved = self.flow("save", "mine")["id"]
        self.flow("sync", "--server", success=False)
        self.assertEqual(self.flow("status")["workspace"]["head"], saved)
        self.assertEqual(text.read_bytes(), b"unsaved")
        self.assertEqual(self.head(), before)
        self.flow("disconnect")
        self.flow("connect", self.repo, success=False)  # no common snapshot

    def test_branch_review_and_blocked_paths(self):
        self.flow("connect", self.repo, "--create")
        self.flow("disconnect")
        initial = self.head()
        self.api("POST", "branches", {"name": "preview", "at": initial})
        self.api("PUT", "policy", {"review": True, "blocked_paths": ["private"]})
        self.flow("connect", self.repo, "--branch", "preview")
        private = self.root / "private"
        private.touch()
        self.flow("save", "restricted")
        self.flow("submit", "--server", success=False)
        self.assertEqual(self.api("GET", "reviews"), [])
        private.rename(self.root / "public")
        self.flow("save", "reviewable")
        pending = self.flow("submit", "--server")
        self.assertEqual(pending["status"], "pending_review")
        self.assertEqual(self.flow("submit", "--server"), pending)
        self.assertEqual(len(self.api("GET", "reviews")), 1)
        self.assertEqual(self.head("preview"), initial)
        self.api("POST", "approvals", {"candidate": pending["candidate"]})
        self.assertEqual(self.head("preview"), pending["candidate"])
        self.assertEqual(self.head(), initial)
        self.flow("sync", "--server")

    @unittest.skipUnless(os.name == "posix", "POSIX file modes")
    def test_modes_survive_connected_exchange_and_rebuild(self):
        self.flow("connect", self.repo, "--create")
        executable = self.root / "tool"
        executable.write_bytes(b"run")
        executable.chmod(0o755)
        (self.root / "link").symlink_to("tool")
        self.flow("save", "executable and link")
        self.flow("submit", "--server")
        self.api("POST", "rebuild")
        self.flow("open", self.repo, cwd=self.root.parent)
        self.assertTrue(os.access(self.peer / "tool", os.X_OK))
        self.assertEqual(os.readlink(self.peer / "link"), "tool")
        self.assertEqual((self.peer / "link").read_bytes(), b"run")
        (self.peer / "tool").chmod(0o644)
        self.publish("remove execute permission")
        self.flow("sync", "--server")
        self.assertFalse(os.access(executable, os.X_OK))
        self.assertEqual(os.readlink(self.root / "link"), "tool")
