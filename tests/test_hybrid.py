"""Exercise hybrid checkouts against the same disposable service as test_acceptance."""

from http.server import BaseHTTPRequestHandler, HTTPServer, ThreadingHTTPServer
from importlib import import_module
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import unittest
from urllib.error import HTTPError
from urllib.request import Request, urlopen
import uuid


def setUpModule():
    global server
    if not os.environ.get("FLOW_TOKEN"):
        raise unittest.SkipTest("Configure a disposable server per tests/README.md")
    server = import_module(f"{__package__}.test_acceptance" if __package__ else "test_acceptance")
    server.setUpModule()


class HybridWorkflow(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.repo = server.uid()
        self.url = server.URL
        self.initial = server.request("POST", "/repos", {"name": self.repo})["head"]

    def api(self, method, path, *args, **kwargs):
        return server.request(method, f"/repos/{self.repo}/{path}", *args, **kwargs)

    def head(self):
        return next(b["head"] for b in self.api("GET", "branches") if b["name"] == "main")

    def workspace(self, name):
        return self.api("GET", "workspaces/" + name)

    def file(self, path, at=None):
        return self.api("GET", f"files/{path}?at={at or self.head()}", raw=True)

    def flow(self, cwd, *args, token=None, fail=False, offline=False):
        env = {"HOME": str(self.root)}
        if not offline:
            env.update(FLOW_URL=self.url, FLOW_TOKEN=token or server.TOKEN)
        result = subprocess.run(
            [server.BIN, "--json", *args], cwd=cwd, env=env, stdin=subprocess.DEVNULL,
            capture_output=True, timeout=20,
        )
        self.assertEqual(result.returncode, int(fail), (args, result.stdout, result.stderr))
        return json.loads(result.stderr if fail else result.stdout)

    def open(self, name, *args, folder=None, **kwargs):
        folder = folder or name
        self.flow(self.root, "open", self.repo, folder, "--hybrid", "--workspace", name,
                  *args, **kwargs)
        return self.root / folder

    def state(self, cwd):
        return self.flow(cwd, "status", offline=True)["replication"]["state"]

    def agent(self, user):
        owner_token, token = uuid.uuid4().hex, uuid.uuid4().hex
        self.api("POST", "members", {"name": user, "role": "writer", "actor_type": "human",
                                     "token": owner_token})
        self.api("POST", "agents", {"name": user + "-bot", "role": "writer", "token": token},
                 token=owner_token)
        return token

    def test_offline_saves_checkpoint_only_saved_bytes_resume_and_publish(self):
        tree = self.open("notes", "--task", "Write docs")
        status = self.flow(tree, "status", offline=True)["replication"]
        self.assertEqual((status["workspace"], status["task"]), ("notes", "Write docs"))
        path = tree / "note"
        path.write_bytes(b"draft")
        first = self.flow(tree, "save", "first", offline=True)["id"]
        path.write_bytes(b"ready")
        second = self.flow(tree, "save", "second", offline=True)["id"]
        self.assertEqual(self.state(tree), "saved")
        self.assertEqual(self.workspace("notes")["head"], self.initial)
        self.assertEqual(bytes(self.flow(tree, "show", first, "note", offline=True)["bytes"]), b"draft")
        self.assertEqual(self.flow(tree, "history", offline=True)[0]["id"], second)

        path.write_bytes(b"unsaved")
        receipt = self.flow(tree, "checkpoint")
        saved = self.workspace("notes")["head"]
        self.assertEqual((receipt["local"], receipt["remote"], receipt["state"]),
                         (second, saved, "synced"))
        origin = self.api("GET", "changesets/" + saved)["checkpoint"]
        self.assertEqual((origin["repo"], origin["revision"], origin["base"], origin["workspace"]),
                         (self.repo, saved, self.initial, "notes"))
        self.assertEqual((origin["local_id"], origin["task"]), (second, "Write docs"))
        self.assertEqual(self.file("note", saved), b"ready")
        self.assertEqual(self.state(tree), "synced")
        self.flow(tree, "checkpoint")
        self.flow(tree, "submit", "--server", fail=True)
        self.assertEqual(self.workspace("notes")["head"], saved)
        self.assertEqual(self.head(), self.initial)
        self.assertEqual(path.read_bytes(), b"unsaved")
        self.assertEqual(self.flow(tree, "status", offline=True)["local_changes"][0]["path"], "note")

        self.open("notes", folder="duplicate", fail=True)
        peer = self.open("notes", "--resume", folder="resumed")
        self.assertEqual((peer / "note").read_bytes(), b"ready")
        self.assertEqual(self.state(peer), "synced")
        self.assertEqual(self.flow(peer, "status", offline=True)["replication"]["task"], "Write docs")
        self.flow(peer, "submit", "--server")
        self.assertEqual(self.state(peer), "integrated")
        self.assertEqual(self.file("note"), b"ready")
        self.assertEqual(self.api("GET", "changesets/" + saved)["checkpoint"], origin)
        for item in (tree / ".flow").rglob("*"):
            if item.is_file():
                self.assertFalse(server.TOKEN.encode() in item.read_bytes(), item.name)

    def test_connect_populated_local_history_cannot_publish_a_different_workspace(self):
        tree = self.root / "local"
        tree.mkdir()
        self.flow(tree, "init", offline=True)
        (tree / "file").write_bytes(b"local")
        revision = self.flow(tree, "save", "first", offline=True)["id"]
        self.flow(tree, "connect", self.repo, "--hybrid", "--workspace", "existing")
        self.assertEqual(self.state(tree), "saved")
        self.flow(tree, "start", "other", offline=True)
        self.flow(tree, "checkpoint", fail=True)
        self.assertEqual(self.workspace("existing")["head"], self.initial)
        self.flow(tree, "switch", "default", offline=True)
        self.flow(tree, "checkpoint")
        self.assertEqual(self.file("file", self.workspace("existing")["head"]), b"local")
        archive = self.root / "copy.flowbackup"
        copy = self.root / "restored"
        self.flow(tree, "backup", archive, offline=True)
        self.flow(self.root, "recover", archive, copy, offline=True)
        self.assertEqual((copy / "file").read_bytes(), b"local")
        self.flow(copy, "checkpoint", fail=True)
        self.flow(tree, "disconnect", offline=True)
        self.flow(tree, "submit", "--server", fail=True)
        self.assertEqual(self.head(), self.initial)
        self.assertEqual(self.flow(tree, "history", offline=True)[0]["id"], revision)

    def test_two_users_agents_publish_disjoint_work_concurrently(self):
        users = ["alice", "bob"]
        tokens = [self.agent(user) for user in users]

        def publish(i):
            name, token = users[i], tokens[i]
            tree = self.open(name, token=token)
            (tree / name).write_text(name)
            saved = self.flow(tree, "save", "--replicate", name, token=token)
            self.assertEqual(saved["replication"]["local"], saved["id"])
            self.assertEqual(saved["replication"]["state"], "synced")
            self.assertEqual(self.state(tree), "synced")
            ws = self.workspace(name)
            self.assertEqual(ws["owner"], name + "-bot")
            details = self.api("GET", "changesets/" + ws["head"])
            commit, origin = details["commit"], details["checkpoint"]
            self.assertEqual((commit["author"], commit["author_type"]), (name + "-bot", "agent"))
            self.assertEqual((origin["owner"], origin["author"], origin["local_id"]),
                             (name, name + "-bot", saved["id"]))
            return tree

        trees = server.race(2, publish)
        self.assertEqual(self.head(), self.initial)
        server.race(2, lambda i: self.flow(trees[i], "submit", "--server", token=tokens[i]))
        for name, tree in zip(users, trees):
            self.assertEqual(self.file(name), name.encode())
            self.assertEqual(self.state(tree), "integrated")

    def test_conflicts_preserve_local_checkpoint_and_branch(self):
        seed = self.open("seed")
        (seed / "text").write_bytes(b"base\n")
        self.flow(seed, "save", "base")
        self.flow(seed, "submit", "--server")
        left, right = self.open("left"), self.open("right")
        for tree in (left, right):
            (tree / "text").write_text(tree.name)
            self.flow(tree, "save", "--replicate", tree.name)
        self.flow(left, "submit", "--server")
        main = self.head()
        remote = self.workspace("right")["head"]
        local = self.flow(right, "status")["workspace"]["head"]
        for command in ("submit", "sync"):
            error = self.flow(right, command, "--server", fail=True)
            self.assertEqual(error["code"], "conflict")
            self.assertEqual([(c["path"], c["kind"]) for c in error["conflicts"]],
                             [("text", "overlap")])
            for side, expected in [("ours", b"right"), ("theirs", b"left"), ("base", b"base\n")]:
                detail = self.flow(right, "conflicts", "--path", "text", "--side", side, offline=True)
                self.assertEqual(bytes(detail["bytes"]), expected)
            self.assertEqual(self.head(), main)
            self.assertEqual(self.workspace("right")["head"], remote)
            self.assertEqual(self.flow(right, "status")["workspace"]["head"], local)
            self.assertEqual((right / "text").read_bytes(), b"right")
        self.assertEqual(self.file("text", remote), b"right")
        self.assertEqual(self.file("text"), b"left")

    def test_stale_checkpoint_requires_explicit_sync_before_retry(self):
        first = self.open("shared")
        second = self.open("shared", "--resume", folder="second")
        for tree in (first, second):
            (tree / tree.name).write_text(tree.name)
            self.flow(tree, "save", tree.name, offline=True)
        self.flow(first, "checkpoint")
        saved = self.workspace("shared")["head"]
        self.flow(second, "checkpoint", fail=True)
        self.assertEqual(self.state(second), "saved")
        self.assertEqual(self.workspace("shared")["head"], saved)
        self.assertFalse((second / "shared").exists())
        self.flow(second, "sync", "--server")
        self.assertEqual((second / "shared").read_bytes(), b"shared")
        self.assertEqual((second / "second").read_bytes(), b"second")
        self.flow(second, "checkpoint")
        tip = self.workspace("shared")["head"]
        self.assertEqual(self.file("shared", tip), b"shared")
        self.assertEqual(self.file("second", tip), b"second")
        self.assertEqual(self.head(), self.initial)

    def test_sparse_resume_and_submission_leave_other_paths_intact(self):
        seed = self.open("seed")
        (seed / "src").mkdir()
        (seed / "src/code").write_bytes(b"v1")
        (seed / "src2").write_bytes(b"outside")
        self.flow(seed, "save", "initial")
        self.flow(seed, "submit", "--server")
        tree = self.open("partial", "--sparse", "src")
        self.assertFalse((tree / "src2").exists())
        (tree / "src/code").write_bytes(b"v2")
        self.flow(tree, "save", "--replicate", "edit")
        self.open("partial", "--resume", "--sparse", "src2", folder="wrong", fail=True)
        peer = self.open("partial", "--resume", folder="peer")
        self.assertFalse((peer / "src2").exists())
        self.assertEqual((peer / "src/code").read_bytes(), b"v2")
        self.flow(peer, "submit", "--server")
        self.assertEqual(self.file("src/code"), b"v2")
        self.assertEqual(self.file("src2"), b"outside")

    @unittest.skipUnless(os.name == "posix", "POSIX permissions and symlinks")
    def test_executable_and_link_survive_resume_and_server_sync(self):
        first, other = self.open("modes"), self.open("observer")
        (first / "tool").write_bytes(b"run")
        (first / "tool").chmod(0o755)
        (first / "link").symlink_to("tool")
        self.flow(first, "save", "--replicate", "modes")
        peer = self.open("modes", "--resume", folder="peer")
        self.flow(peer, "submit", "--server")
        self.flow(other, "sync", "--server")
        for tree in (peer, other):
            self.assertTrue((tree / "tool").stat().st_mode & 0o100)
            self.assertEqual(os.readlink(tree / "link"), "tool")
            self.assertEqual((tree / "link").read_bytes(), b"run")
        # A mode-only edit and a content-only edit should combine on the server.
        (other / "tool").write_bytes(b"changed")
        self.flow(other, "save", "update tool")
        self.flow(other, "submit", "--server")
        (peer / "tool").chmod(0o644)
        self.flow(peer, "save", "drop executable bit")
        self.flow(peer, "submit", "--server")
        self.flow(other, "sync", "--server")
        self.assertFalse((other / "tool").stat().st_mode & 0o100)
        self.assertEqual((other / "link").read_bytes(), b"changed")

    def test_server_enforces_workspace_owner_review_and_revocation(self):
        alice, bob = self.agent("alice"), self.agent("bob")
        tree = self.open("review", token=alice)
        self.open("review", "--resume", folder="wrong-owner", token=bob, fail=True)
        self.assertFalse((self.root / "wrong-owner").exists())
        (tree / "text").write_bytes(b"review me")
        self.flow(tree, "save", "--replicate", "review me", token=bob, fail=True)
        self.assertEqual(self.workspace("review")["head"], self.initial)
        self.assertEqual(self.state(tree), "saved")
        self.assertEqual(self.flow(tree, "status", offline=True)["local_changes"], [])
        blob = self.flow(tree, "show", "HEAD", "text", offline=True)["hash"]
        self.api("GET", "blobs/" + blob, expected=[404])
        self.flow(tree, "checkpoint", token=alice)
        saved = self.workspace("review")["head"]
        self.assertEqual(self.file("text", saved), b"review me")
        self.api("PUT", "policy", {"review": True, "blocked_paths": ["text"]})
        self.flow(tree, "submit", "--server", token=alice, fail=True)
        self.assertEqual(self.api("GET", "reviews"), [])
        self.api("PUT", "policy", {"review": True, "blocked_paths": []})
        pending = self.flow(tree, "submit", "--server", token=alice)
        self.assertEqual(pending["status"], "pending_review")
        self.assertEqual(self.state(tree), "synced")
        self.assertEqual(self.head(), self.initial)
        self.api("DELETE", "agents/alice-bot")
        (tree / "text").write_bytes(b"still local")
        self.flow(tree, "save", "offline", offline=True)
        self.flow(tree, "checkpoint", token=alice, fail=True)
        self.assertEqual(self.state(tree), "saved")
        self.assertEqual(self.workspace("review")["head"], saved)
        self.assertEqual(self.head(), self.initial)

    def intercept_saves(self, before_first=None, drop_reply=False):
        # The service remains authoritative. Inject a race or cut one response.
        receipts = []

        class Interceptor(BaseHTTPRequestHandler):
            def do_GET(self):
                is_save = self.command == "POST" and self.path.endswith("/changesets")
                if is_save and self.server.before_first:
                    callback, self.server.before_first = self.server.before_first, None
                    callback()
                size = int(self.headers.get("Content-Length", 0))
                data = self.rfile.read(size) if self.command == "POST" else None
                headers = {k: v for k, v in self.headers.items()
                           if k.lower() in ("authorization", "content-type")}
                request = Request(server.URL + self.path, data=data, headers=headers)
                try:
                    response = urlopen(request, timeout=10)
                except HTTPError as exc:
                    response = exc
                with response:
                    body = response.read()
                    if is_save and response.status < 300:
                        receipts.append(json.loads(body)["id"])
                        if drop_reply and len(receipts) == 1:
                            return
                    self.send_response(response.status)
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)

            do_POST = do_GET

            def log_message(self, *args):
                pass

        proxy = HTTPServer(("127.0.0.1", 0), Interceptor)
        proxy.before_first = before_first
        self.addCleanup(proxy.server_close)
        worker = threading.Thread(target=proxy.serve_forever, args=(0.01,))
        worker.start()
        self.addCleanup(worker.join)
        self.addCleanup(proxy.shutdown)
        self.url = f"http://127.0.0.1:{proxy.server_port}"
        return receipts

    def watch_blobs(self, limit):
        """Hold small blob requests until several overlap. Never hold the last ones."""
        class Watch:
            def __init__(self):
                self.ready = threading.Condition()
                self.active = self.peak = 0
                self.small, self.large = [], []
                self.crowded = False
                self.damage = lambda method, body: (200, body)

        watch = Watch()

        class Proxy(BaseHTTPRequestHandler):
            def do_GET(self):
                size = int(self.headers.get("Content-Length", 0))
                data = self.rfile.read(size) if self.command == "POST" else None
                is_blob = "/blobs" in self.path
                headers = {k: v for k, v in self.headers.items()
                           if k.lower() in ("authorization", "content-type")}
                if is_blob:
                    with watch.ready:
                        watch.active += 1
                        watch.peak = max(watch.peak, watch.active)
                        watch.ready.notify_all()
                try:
                    try:
                        with urlopen(Request(server.URL + self.path, data=data, headers=headers),
                                     timeout=10) as response:
                            status, body = response.status, response.read()
                    except HTTPError as exc:
                        with exc:
                            status, body = exc.code, exc.read()
                    if is_blob:
                        content = body if data is None else data
                        with watch.ready:
                            if len(content) > limit:
                                watch.large.append(content)
                                watch.crowded |= data is not None and watch.active > 1
                            else:
                                watch.small.append(content)
                                watch.ready.wait_for(lambda: watch.peak >= 6, timeout=5)
                        if status == 200:
                            status, body = watch.damage(self.command, body)
                finally:
                    if is_blob:
                        with watch.ready:
                            watch.active -= 1
                try:
                    self.send_response(status)
                    if not self.server.chunked:
                        self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                except ConnectionError:
                    pass  # The client abandons a large reply it wants to defer.

            do_POST = do_GET

            def log_message(self, *args):
                pass

        proxy = ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
        proxy.chunked = False
        watch.proxy = proxy
        self.addCleanup(proxy.server_close)
        worker = threading.Thread(target=proxy.serve_forever, args=(0.01,))
        worker.start()
        self.addCleanup(worker.join)
        self.addCleanup(proxy.shutdown)
        self.url = f"http://127.0.0.1:{proxy.server_port}"
        return watch

    def test_small_files_overlap_while_large_files_transfer_alone(self):
        limit = 512 * 1024
        files = {f"d{i % 4}/f{i}": b"%d " % i * 50 for i in range(40)}
        files["at-limit"] = b"a" * limit
        files["over"] = b"b" * (limit + 1)
        files["big"] = os.urandom(3 * limit)
        distinct = len(files)
        files["copy"] = files["big"]
        files["empty"] = b""

        watch = self.watch_blobs(limit)
        tree = self.open("writer")
        for path, data in files.items():
            (tree / path).parent.mkdir(exist_ok=True)
            (tree / path).write_bytes(data)
        self.flow(tree, "save", "many", offline=True)
        self.flow(tree, "checkpoint")
        self.assertTrue(6 <= watch.peak <= 8, watch.peak)
        self.assertFalse(watch.crowded)
        self.assertEqual(len(watch.small), distinct - 2 + 1)
        self.assertCountEqual(watch.large, [files["over"], files["big"]])
        self.flow(tree, "submit", "--server")

        # A reply without a declared length must not be trusted or fetched forever.
        for chunked in (False, True):
            with self.subTest(chunked=chunked):
                watch.peak, watch.small, watch.large = 0, [], []
                watch.proxy.chunked = chunked
                peer = self.open(f"reader-{int(chunked)}")
                self.assertEqual(files, {p.relative_to(peer).as_posix(): p.read_bytes()
                                         for p in peer.rglob("*")
                                         if p.is_file() and ".flow" not in p.parts})
                self.assertTrue(6 <= watch.peak <= 8, watch.peak)
                self.assertEqual(len(watch.small), distinct - 2 + 1)
                # Discovered during the overlapping pass, then fetched alone.
                self.assertEqual(len(watch.large), 4)

    def test_one_failed_transfer_publishes_nothing_and_can_be_retried(self):
        watch = self.watch_blobs(512 * 1024)
        tree = self.open("writer")
        for i in range(30):
            (tree / f"f{i}").write_bytes(b"file %d" % i)
        self.flow(tree, "save", "many", offline=True)

        # A proxy at its connection limit rejects overlapping requests with a
        # page of its own. The same requests succeed one at a time.
        crowded = self.open("crowded")
        (crowded / "a").write_bytes(b"first")
        (crowded / "b").write_bytes(b"second")
        self.flow(crowded, "save", "pair", offline=True)
        refusals = iter([(503, b"<html>busy</html>")] * 2)
        watch.damage = lambda method, body: next(refusals, (200, body))
        watch.peak = 8
        self.flow(crowded, "checkpoint")
        self.assertEqual(self.file("b", self.workspace("crowded")["head"]), b"second")
        self.assertIsNone(next(refusals, None))

        refused = self.api("POST", "blobs", b"file 17")["hash"]
        watch.damage = lambda method, body: (
            (500, b"") if method == "POST" and refused.encode() in body else (200, body))
        self.flow(tree, "checkpoint", fail=True)
        self.assertEqual(self.workspace("writer")["head"], self.initial)
        self.assertEqual(self.state(tree), "saved")
        watch.damage = lambda method, body: (200, body)
        self.flow(tree, "submit", "--server")
        for i in range(30):
            self.assertEqual(self.file(f"f{i}"), b"file %d" % i)

        watch.damage = lambda method, body: (
            (200, b"file XX") if body == b"file 17" else (200, body))
        error = self.flow(self.root, "open", self.repo, "bad", "--hybrid", "--workspace", "bad",
                          fail=True)
        self.assertIn("corrupt", json.dumps(error))
        self.assertFalse((self.root / "bad" / "f0").exists())
        watch.damage = lambda method, body: (200, body)
        good = self.open("good")
        self.assertEqual((good / "f17").read_bytes(), b"file 17")

    def test_racing_update_after_preflight_cannot_be_overwritten(self):
        def competing_save():
            blob = self.api("POST", "blobs", b"winner")["hash"]
            self.api("POST", "changesets", {
                "workspace": "shared", "expected_head": self.initial, "message": "winner",
                "changes": {"their": blob}, "key": server.uid(),
            })

        self.intercept_saves(before_first=competing_save)
        tree = self.open("shared")
        (tree / "mine").write_bytes(b"mine")
        self.flow(tree, "save", "mine", offline=True)
        self.flow(tree, "checkpoint", fail=True)
        winner = self.workspace("shared")["head"]
        self.assertEqual(self.file("their", winner), b"winner")
        self.assertEqual(self.state(tree), "saved")
        self.flow(tree, "sync", "--server")
        self.flow(tree, "checkpoint")
        tip = self.workspace("shared")["head"]
        self.assertEqual(self.file("their", tip), b"winner")
        self.assertEqual(self.file("mine", tip), b"mine")
        self.assertEqual(self.head(), self.initial)

    def lose_reply_then_edit_again(self):
        receipts = self.intercept_saves(drop_reply=True)
        tree = self.open("retry")
        (tree / "note").write_bytes(b"one")
        local = self.flow(tree, "save", "first")["id"]
        self.flow(tree, "checkpoint", fail=True)
        first = self.workspace("retry")["head"]
        self.assertEqual(receipts, [first])
        self.assertEqual(self.api("GET", "changesets/" + first)["checkpoint"]["local_id"], local)
        self.assertEqual(self.file("note", first), b"one")
        (tree / "note").write_bytes(b"two")
        self.flow(tree, "save", "second", offline=True)
        return tree, first

    def test_sync_after_lost_reply_keeps_the_newer_save_local(self):
        tree, first = self.lose_reply_then_edit_again()
        self.flow(tree, "sync", "--server")
        self.assertEqual(self.workspace("retry")["head"], first)
        self.assertEqual((tree / "note").read_bytes(), b"two")
        self.assertEqual(self.flow(tree, "conflicts", offline=True), [])
        self.assertEqual(self.state(tree), "saved")
        self.flow(tree, "checkpoint")
        self.assertEqual(self.state(tree), "synced")
        self.assertEqual(self.file("note", self.workspace("retry")["head"]), b"two")

    def test_peer_advanced_after_lost_reply_requires_sync(self):
        tree, first = self.lose_reply_then_edit_again()
        peer = self.root / "peer"
        peer.mkdir()
        inode = peer.stat().st_ino
        self.flow(peer, "open", self.repo, ".", "--hybrid", "--workspace", "retry", "--resume")
        self.assertEqual(peer.stat().st_ino, inode)
        self.assertEqual((peer / "note").read_bytes(), b"one")
        (peer / "other").write_bytes(b"peer")
        self.flow(peer, "save", "--replicate", "other")
        advanced = self.workspace("retry")["head"]
        self.flow(tree, "checkpoint", fail=True)
        self.assertEqual(self.workspace("retry")["head"], advanced)
        status = self.flow(tree, "status", offline=True)["replication"]
        self.assertEqual((status["remote"], status["state"], status["pending"]),
                         (first, "saved", None))
        self.flow(tree, "sync", "--server")
        self.flow(tree, "checkpoint")
        last = self.workspace("retry")["head"]
        self.assertEqual(self.file("note", last), b"two")
        self.assertEqual(self.file("other", last), b"peer")
        self.assertEqual(self.head(), self.initial)

    def test_lost_checkpoint_reply_replays_before_sending_newer_save(self):
        tree, first = self.lose_reply_then_edit_again()
        self.flow(tree, "checkpoint")
        last = self.workspace("retry")["head"]
        saved = self.api("GET", "changesets/" + last)
        self.assertEqual(saved["commit"]["parents"], [first])
        self.assertEqual(saved["checkpoint"]["local_id"], self.flow(tree, "history")[0]["id"])
        self.assertEqual(self.file("note", last), b"two")
        self.assertEqual(self.state(tree), "synced")
        self.assertEqual(self.head(), self.initial)
