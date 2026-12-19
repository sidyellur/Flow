"""Exercise the real CLI worker, including local edits during blocked network I/O."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from importlib import import_module
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time
import unittest
from urllib.error import HTTPError
from urllib.request import Request, urlopen
import uuid


def setUpModule():
    global server
    if not os.environ.get("FLOW_TOKEN"):
        raise unittest.SkipTest("Configure a disposable test service per tests/README.md")
    server = import_module(f"{__package__}.test_acceptance" if __package__ else "test_acceptance")
    server.setUpModule()


class Replication(unittest.TestCase):
    def setUp(self):
        sandbox = tempfile.TemporaryDirectory()
        self.addCleanup(sandbox.cleanup)
        self.root = Path(sandbox.name)
        self.repo = server.uid()
        self.url = server.URL
        self.initial = server.request("POST", "/repos", {"name": self.repo})["head"]
        self.token = uuid.uuid4().hex
        self.api("POST", "agents", {"name": "bot", "role": "writer", "token": self.token})

    def api(self, method, path, *args, **kwargs):
        return server.request(method, f"/repos/{self.repo}/{path}", *args, **kwargs)

    def flow(self, cwd, *args, fail=False, offline=False, token=None):
        env = {"HOME": str(self.root)}
        if not offline:
            env.update(FLOW_URL=self.url, FLOW_TOKEN=token or self.token)
        process = subprocess.run([server.BIN, "--json", *args], cwd=cwd, env=env,
                                 capture_output=True, stdin=subprocess.DEVNULL, timeout=12)
        self.assertEqual(process.returncode, int(fail), (args, process.stdout, process.stderr))
        return json.loads(process.stderr if fail else process.stdout)

    def checkout(self, name="worker"):
        self.flow(self.root, "open", self.repo, name, "--hybrid", "--workspace", name,
                  "--task", "edit the manual")
        tree = self.root / name
        self.addCleanup(self.flow, tree, "replicate", "stop", offline=True)
        return tree

    def wait(self, check):
        end = time.monotonic() + 15
        while time.monotonic() < end:
            value = check()
            if value:
                return value
            time.sleep(.1)
        self.fail("Timed out waiting for worker progress")

    def status(self, tree):
        return self.flow(tree, "replicate", "status", offline=True)

    def test_saved_only_opt_in_activity_stop_and_reconnect(self):
        tree = self.checkout()
        self.assertFalse(self.status(tree)["running"])
        doc = tree / "doc"
        doc.write_text("saved")
        local = self.flow(tree, "save", "one", offline=True)["id"]
        doc.write_text("unsaved")
        (tree / "new").write_text("local")
        self.assertTrue(self.flow(tree, "replicate", "start", "--interval", "1")["running"])
        self.flow(tree, "replicate", "start", fail=True)
        self.flow(tree, "disconnect", fail=True)
        self.wait(lambda: self.status(tree).get("local") == local)
        remote = self.api("GET", "workspaces/worker")["head"]
        self.assertEqual(self.api("GET", "files/doc?at=" + remote, raw=True), b"saved")
        self.assertEqual(list(self.api("GET", "tree?at=" + remote)), ["doc"])
        self.assertEqual(self.api("GET", "activity"), [])
        self.assertFalse(self.flow(tree, "replicate", "stop", offline=True)["running"])
        other = self.checkout("neighbor")
        self.flow(other, "activity", "--path", "new")
        self.flow(tree, "replicate", "start", "--interval", "1", "--activity")
        hints = self.wait(lambda: self.status(tree).get("overlaps"))
        self.assertEqual(hints[0]["workspace"], "neighbor")
        row = next(a for a in self.api("GET", "activity") if a["workspace"] == "worker")
        self.assertEqual(row["task"], "edit the manual")
        self.assertEqual({p["path"] for p in row["paths"]}, {"doc", "new"})
        self.assertEqual(self.api("GET", "branches")[0]["head"], self.initial)
        self.assertEqual(self.api("GET", "workspaces/worker")["head"], remote)
        for filename in (tree / ".flow").glob("replicator*"):
            self.assertNotIn(self.token.encode(), filename.read_bytes())
        self.flow(tree, "replicate", "stop", offline=True)
        self.flow(tree, "disconnect", offline=True)
        self.flow(tree, "replicate", "start", fail=True)

    def test_revocation_disables_worker_but_local_save_remains_available(self):
        tree = self.checkout()
        self.flow(tree, "replicate", "start", "--interval", "1")
        self.wait(lambda: self.status(tree).get("last_success"))
        self.api("DELETE", "agents/bot")
        self.assertIn("denied", self.wait(lambda: self.status(tree).get("error")))
        (tree / "private").write_text("offline")
        self.flow(tree, "save", "after revoke", offline=True)
        self.assertEqual(self.flow(tree, "status", offline=True)["replication"]["state"], "saved")
        self.assertEqual(self.api("GET", "workspaces/worker")["head"], self.initial)
        self.flow(tree, "replicate", "stop", offline=True)

    def test_announce_after_sync_excludes_shared_edits(self):
        worker = self.checkout()
        peer = self.checkout("peer")
        (peer / "upstream").write_text("shared")
        self.flow(peer, "save", "upstream")
        self.flow(peer, "submit", "--server")
        self.flow(worker, "sync", "--server")
        (worker / "mine").write_text("draft")
        self.flow(worker, "save", "--replicate", "mine")
        row = self.flow(worker, "activity", "--announce")
        self.assertEqual([p["path"] for p in row["paths"]], ["mine"])

    def test_a_blocked_server_does_not_lock_local_history(self):
        entered, release = threading.Event(), threading.Event()

        class Proxy(BaseHTTPRequestHandler):
            def do_GET(self):
                if self.command == "POST" and self.path.endswith("/changesets"):
                    entered.set()
                    if not release.wait(timeout=15):
                        self.send_error(504)
                        return
                data = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                request = Request(server.URL + self.path, method=self.command,
                                  data=data if self.command == "POST" else None,
                                  headers={k: self.headers[k] for k in ("Content-Type", "Authorization")
                                           if k in self.headers})
                try:
                    response = urlopen(request, timeout=10)
                except HTTPError as err:
                    response = err
                with response:
                    self.send_response(response.status)
                    self.end_headers()
                    self.wfile.write(response.read())

            do_POST = do_GET

            def log_message(self, *_):
                pass

        proxy = ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
        self.addCleanup(proxy.server_close)
        self.addCleanup(proxy.shutdown)
        threading.Thread(target=proxy.serve_forever, daemon=True).start()
        self.url = "http://127.0.0.1:" + str(proxy.server_port)
        tree = self.checkout()
        self.addCleanup(release.set)
        note = tree / "note"
        note.write_text("one")
        self.flow(tree, "save", "first")
        self.flow(tree, "replicate", "start", "--interval", "1")
        self.assertTrue(entered.wait(timeout=10))
        note.write_text("two")
        tip = self.flow(tree, "save", "second", offline=True)["id"]
        self.assertEqual(self.flow(tree, "history", offline=True)[0]["id"], tip)
        self.assertEqual(self.api("GET", "workspaces/worker")["head"], self.initial)
        release.set()
        self.wait(lambda: self.status(tree).get("local") == tip)
        head = self.api("GET", "workspaces/worker")["head"]
        self.assertEqual(self.api("GET", "files/note?at=" + head, raw=True), b"two")
        self.assertEqual(self.api("GET", "branches")[0]["head"], self.initial)
