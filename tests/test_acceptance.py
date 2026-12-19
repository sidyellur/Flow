"""Black-box tests against a disposable Flow deployment. See tests/README.md."""

from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
import unittest
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen
import uuid


ROOT = Path(__file__).resolve().parents[1]
URL = os.environ.get("FLOW_URL", "http://127.0.0.1:3000").rstrip("/")
TOKEN = os.environ["FLOW_TOKEN"]
BIN = Path(os.environ.get("FLOW_BIN", ROOT / "target/debug/flow")).resolve()
SERVER = os.environ.get("FLOW_SERVER")


def start_server():
    process = subprocess.Popen([SERVER], env=dict(os.environ, FLOW_BIND=URL.split("//")[1]))

    def cleanup():
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=10)

    unittest.addModuleCleanup(cleanup)
    for _ in range(100):
        if process.poll() is not None:
            raise RuntimeError(f"flow-server failed with exit code {process.returncode}")
        try:
            with urlopen(URL + "/health", timeout=1):
                return process
        except URLError:
            time.sleep(0.1)
    raise RuntimeError("flow-server did not become healthy in 10s")


def setUpModule():
    global URL, server
    if SERVER:
        if not (os.environ.get("DATABASE_URL") and os.environ.get("FLOW_DATA")):
            raise RuntimeError("Set DATABASE_URL and FLOW_DATA to disposable test storage")
        with socket.socket() as port:
            port.bind(("127.0.0.1", 0))
            URL = f"http://127.0.0.1:{port.getsockname()[1]}"
        server = start_server()


def uid():
    return "qa-" + uuid.uuid4().hex[:12]


def request(method, route, body=None, *, token=TOKEN, expected=None, raw=False):
    headers = {"Authorization": f"Bearer {token}"} if token else {}
    if isinstance(body, bytes):
        headers["Content-Type"] = "application/octet-stream"
    elif body is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(body).encode()
    req = Request(URL + route, data=body, method=method, headers=headers)
    try:
        response = urlopen(req, timeout=15)
    except HTTPError as err:
        response = err
    with response:
        data = response.read()
        allowed = expected if expected is not None else range(200, 300)
        if response.status not in allowed:
            raise AssertionError(f"{method} {route} returned {response.status}: {data[:512]!r}")
        if raw:
            return data
        return json.loads(data) if data else None


def race(count, action):
    ready = threading.Barrier(count, timeout=20)

    def run(i):
        ready.wait()
        return action(i)

    with ThreadPoolExecutor(max_workers=count) as pool:
        return list(pool.map(run, range(count)))


class CliWorkflow(unittest.TestCase):
    def setUp(self):
        sandbox = tempfile.TemporaryDirectory()
        self.addCleanup(sandbox.cleanup)
        self.root = Path(sandbox.name)
        self.repo = uid()
        self.flow(self.root, "init", self.repo)
        self.tree = self.root / self.repo

    def flow(self, cwd, *args, success=True):
        result = subprocess.run(
            [BIN, *args], cwd=cwd, stdin=subprocess.DEVNULL, capture_output=True,
            env=dict(os.environ, FLOW_URL=URL, FLOW_TOKEN=TOKEN), timeout=20,
        )
        self.assertEqual(
            result.returncode == 0, success, f"flow {args}: {result.stdout!r} {result.stderr!r}"
        )
        return result.stdout if success else result.stderr

    def test_six_commands_and_sparse_reopen(self):
        self.flow(self.tree, "start", "Fix duplicate refunds")
        (self.tree / "src").mkdir()
        (self.tree / "src/refund").write_text("version 1\n")
        (self.tree / "other").write_bytes(b"\x00\xff")
        self.assertIn(b"src/refund", self.flow(self.tree, "status"))
        status = json.loads(self.flow(self.tree, "--json", "status"))
        self.assertEqual({change["path"] for change in status["local_changes"]}, {"src/refund", "other"})
        self.flow(self.tree, "save", "First draft")
        self.flow(self.root, "open", self.repo, "before")
        self.assertFalse((self.root / "before/src/refund").exists())
        self.flow(self.tree, "submit")

        self.flow(self.root, "open", self.repo, "sparse", "--sparse", "src")
        task = self.root / "sparse"
        self.assertEqual((task / "src/refund").read_text(), "version 1\n")
        self.assertFalse((task / "other").exists())
        (task / "src/refund").write_text("version 2\n")
        self.assertIn(b"src/refund", self.flow(task, "diff"))
        self.flow(task, "save", "Sparse edit")
        self.flow(task, "submit")

        self.flow(self.root, "open", self.repo, "after")
        self.assertEqual((self.root / "after/src/refund").read_text(), "version 2\n")
        self.assertEqual((self.root / "after/other").read_bytes(), b"\x00\xff")
        self.assertIn(b"Sparse edit", self.flow(task, "history"))

    def test_sparse_checkout_keeps_local_ignore_rules(self):
        (self.tree / "src").mkdir()
        tracked = self.tree / "src/work"
        tracked.write_text("first")
        first = json.loads(self.flow(self.tree, "--json", "save", "First"))["id"]
        self.flow(self.tree, "submit")
        self.flow(self.root, "open", self.repo, "sparse", "--sparse", "src")
        task = self.root / "sparse"
        (task / ".flowignore").write_text("build/\n")
        (task / "build").mkdir()
        (task / "build/output").write_text("private")
        status = json.loads(self.flow(task, "--json", "status"))
        self.assertEqual(status["local_changes"], [])
        self.flow(task, "start", "another task")
        self.flow(task, "switch", status["workspace"]["name"])

        tracked.write_text("second")
        self.flow(self.tree, "save", "Second")
        self.flow(self.tree, "submit")
        self.flow(task, "sync")
        self.assertEqual((task / "src/work").read_text(), "second")
        self.flow(task, "restore", first)
        self.assertEqual((task / "src/work").read_text(), "first")
        self.assertEqual((task / ".flowignore").read_text(), "build/\n")
        self.assertEqual((task / "build/output").read_text(), "private")
        self.assertIn(b"local edits at src/work", self.flow(task, "sync", success=False))

    def test_switch_sparse_and_full_views_protects_local_ignore_file(self):
        (self.tree / ".flowignore").write_text("cache/\n")
        (self.tree / "src").mkdir()
        (self.tree / "src/file").write_bytes(b"tracked")
        (self.tree / "src2").write_bytes(b"other")
        self.flow(self.tree, "save", "full view")
        self.flow(self.tree, "submit")
        full = json.loads(self.flow(self.tree, "--json", "status"))["workspace"]["name"]
        sparse = json.loads(self.flow(self.root, "--json", "open", self.repo,
                                      "partial", "--sparse", "src"))["name"]
        task = self.root / "partial"
        local = task / ".flowignore"
        local.write_text("build/\n")
        self.assertIn(b"move ignored file", self.flow(task, "switch", full, success=False))
        self.assertEqual(local.read_text(), "build/\n")
        self.assertFalse((task / "src2").exists())
        local.unlink()
        self.flow(task, "switch", full)
        self.assertEqual(local.read_text(), "cache/\n")
        self.assertEqual((task / "src2").read_bytes(), b"other")
        self.flow(task, "switch", sparse)
        self.assertFalse(local.exists())
        self.assertFalse((task / "src2").exists())
        self.assertEqual((task / "src/file").read_bytes(), b"tracked")

    def test_hybrid_sparse_guard_tracks_destination_workspace(self):
        self.flow(self.root, "open", self.repo, "partial", "--hybrid",
                  "--workspace", "scoped", "--sparse", "src")
        task = self.root / "partial"
        self.flow(task, "start", "elsewhere")
        outside = task / "src2"
        outside.write_bytes(b"other")
        revision = json.loads(self.flow(task, "--json", "save", "other workspace"))["id"]
        self.flow(task, "switch", "default")
        self.assertFalse(outside.exists())
        for action in ("restore", "merge"):
            self.assertIn(b"outside your sparse selection",
                          self.flow(task, action, revision, success=False))
            self.assertFalse(outside.exists())
            self.assertEqual(json.loads(self.flow(task, "--json", "diff")), [])
        self.flow(task, "switch", "elsewhere")
        self.assertEqual(outside.read_bytes(), b"other")

    @unittest.skipUnless(hasattr(os, "pidfd_open") and "FLOW_NO_MONITOR" not in os.environ,
                         "requires Linux monitor support")
    def test_hybrid_sparse_monitor_checks_outside_files_before_saving(self):
        import select
        if __package__:
            from .monitor_workers import adopt_workers, reap_worker
        else:
            from monitor_workers import adopt_workers, reap_worker

        adopt_workers(self)
        (self.tree / "src").mkdir()
        (self.tree / "src/file").write_bytes(b"original")
        self.flow(self.tree, "save", "seed")
        self.flow(self.tree, "submit")
        self.flow(self.root, "open", self.repo, "partial", "--hybrid",
                  "--workspace", "watched", "--sparse", "src")
        task = self.root / "partial"
        info = json.loads(self.flow(task, "--json", "monitor", "start"))
        worker = os.pidfd_open(info["pid"])
        try:
            (task / "src/file").write_bytes(b"edited")
            self.flow(task, "save", "in scope")
            scans = json.loads(self.flow(task, "--json", "monitor", "status"))
            self.assertGreater(scans["fast_scans"], info["fast_scans"])
            (task / "src2").write_bytes(b"outside")
            for command in (("save", "outside"), ("status",), ("diff",), ("status", "--verify")):
                self.assertIn(b"outside your sparse selection",
                              self.flow(task, *command, success=False))
            (task / ".flowignore").write_text("src2\n")
            self.assertEqual(json.loads(self.flow(task, "--json", "diff")), [])
            (task / "src/file").write_bytes(b"latest")
            saved = json.loads(self.flow(task, "--json", "save", "local rules"))["id"]
            self.assertEqual(set(json.loads(self.flow(task, "--json", "show", saved))["changes"]),
                             {"src/file"})
        finally:
            self.flow(task, "monitor", "stop")
            select.select([worker], [], [], 3)
            reap_worker(worker)
            os.close(worker)

    @unittest.skipUnless(os.name == "posix", "requires Unix executable bits and symlinks")
    def test_server_checkout_preserves_mode_changes_and_reads_link_text(self):
        program = self.tree / "run"
        program.write_text("private program contents\n")
        program.chmod(0o644)
        self.flow(self.tree, "save", "Plain file")
        program.chmod(0o755)
        alias = self.tree / "alias"
        alias.symlink_to("run")
        diff = self.flow(self.tree, "diff")
        self.assertIn(b"100644 -> 100755", diff)
        self.assertIn(b"120000", diff)
        self.assertNotIn(b"private program contents", diff)
        saved = json.loads(self.flow(self.tree, "--json", "save", "Make executable"))["id"]
        self.flow(self.tree, "submit")
        self.assertEqual(self.flow(self.tree, "show", saved, "alias"), b"run")

        self.flow(self.root, "open", self.repo, "fresh")
        fresh = self.root / "fresh"
        self.assertEqual((fresh / "run").read_bytes(), program.read_bytes())
        self.assertTrue((fresh / "run").stat().st_mode & 0o100)
        self.assertEqual(os.readlink(fresh / "alias"), "run")
        self.assertEqual(json.loads(self.flow(fresh, "--json", "diff")), [])

        (fresh / "alias").unlink()
        (fresh / "alias").symlink_to("missing")
        diff = json.loads(self.flow(fresh, "--json", "diff"))
        self.assertEqual([entry["path"] for entry in diff], ["alias"])
        self.assertIn("-run", diff[0]["patch"])
        self.assertIn("+missing", diff[0]["patch"])
        self.flow(fresh, "save", "Retarget dangling link")
        self.flow(fresh, "submit")
        self.flow(self.tree, "sync")
        self.assertEqual(os.readlink(alias), "missing")

    @unittest.skipUnless(os.name == "posix", "requires symlinks")
    def test_server_scan_rejects_composed_symlink_escape(self):
        (self.tree / "d").mkdir()
        (self.tree / "d/link").symlink_to("..")
        (self.tree / "escape").symlink_to("d/link/../outside")
        for command in (("diff",), ("status",), ("save", "unsafe")):
            self.assertIn(b"escapes", self.flow(self.tree, *command, success=False))
        self.assertEqual(os.readlink(self.tree / "escape"), "d/link/../outside")

    def test_ignore_new_files_but_preserve_tracked_edits(self):
        tracked = self.tree / "tracked"
        tracked.write_text("initial")
        self.flow(self.tree, "save", "First")
        tracked.write_text("updated")
        (self.tree / ".flowignore").write_text("build/\nlocal.txt\ntracked\n")
        (self.tree / "build").mkdir()
        (self.tree / ".git").mkdir()
        for path in ("build/log", ".git/config", ".env", ".env.local", "local.txt"):
            (self.tree / path).write_text("local only")
        (self.tree / ".env.example").write_text("template")
        (self.tree / "builds").write_text("adjacent prefix")
        self.flow(self.tree, "save", "Apply ignores")
        self.flow(self.tree, "submit")
        self.flow(self.root, "open", self.repo, "fresh")
        fresh = self.root / "fresh"
        self.assertEqual((fresh / "tracked").read_text(), "updated")
        self.assertEqual((fresh / ".env.example").read_text(), "template")
        self.assertEqual((fresh / "builds").read_text(), "adjacent prefix")
        for path in ("build/log", ".git/config", ".env", ".env.local", "local.txt"):
            self.assertFalse((fresh / path).exists())
            self.assertEqual((self.tree / path).read_text(), "local only")

    def test_recreated_workspace_cannot_replay_a_previous_save(self):
        self.flow(self.tree, "workspace", "create", "return-here")
        for _ in range(2):
            self.flow(self.tree, "start", "same-name")
            (self.tree / "file").write_text("same bytes")
            self.flow(self.tree, "save", "same message")
            status = json.loads(self.flow(self.tree, "--json", "status"))
            self.assertEqual(status["remote_head"], status["workspace"]["head"])
            self.flow(self.tree, "switch", "return-here")
            self.flow(self.tree, "workspace", "remove", "same-name")

    def test_protect_unsaved_edits(self):
        tracked = self.tree / "draft"
        tracked.write_text("committed")
        saved = json.loads(self.flow(self.tree, "--json", "save", "Base"))["id"]
        self.flow(self.tree, "submit")
        self.flow(self.tree, "workspace", "create", "different")
        active = json.loads(self.flow(self.tree, "--json", "status"))["workspace"]["name"]
        tracked.write_text("unsaved")
        for command in [
            ("start", "another"), ("sync",), ("undo",),
            ("switch", "different"), ("restore", saved), ("workspace", "remove", active),
        ]:
            with self.subTest(command=command):
                message = self.flow(self.tree, *command, success=False)
                self.assertTrue(message.strip())
                self.assertEqual(tracked.read_text(), "unsaved")

    def test_json_conflict_recovery(self):
        self.flow(self.tree, "start", "alice")
        self.flow(self.root, "open", self.repo, "bob")
        other = self.root / "bob"
        for name, tree in (("alice", self.tree), ("bob", other)):
            (tree / "same").write_text(name)
            self.flow(tree, "save", name)
        self.flow(self.tree, "submit")
        status = json.loads(self.flow(other, "--json", "status"))
        self.assertEqual(status["overlaps"], ["same"])
        self.assertEqual(status["conflicts"], [])
        error = json.loads(self.flow(other, "--json", "submit", success=False))
        self.assertEqual(error["code"], "conflict")
        self.assertFalse(error["retryable"])
        conflicts = json.loads(self.flow(other, "--json", "conflicts"))
        self.assertEqual(conflicts, error["conflicts"])
        self.assertEqual(conflicts[0]["path"], "same")
        for side, expected in [("ours", b"bob"), ("theirs", b"alice")]:
            contents = self.flow(other, "conflicts", "--path", "same", "--side", side)
            self.assertEqual(contents, expected)
        self.assertEqual((other / "same").read_text(), "bob")
        self.flow(other, "start", "resolved", "--branch", "main")
        self.assertEqual((other / "same").read_text(), "alice")
        (other / "same").write_text("alice and bob")
        self.flow(other, "save", "resolution")
        self.flow(other, "submit")
        self.flow(self.tree, "sync")
        self.assertEqual((self.tree / "same").read_text(), "alice and bob")

    def test_pending_review_approval_roundtrip(self):
        request("PUT", f"/repos/{self.repo}/policy", {"review": True, "blocked_paths": []})
        (self.tree / "note").write_text("reviewed")
        self.flow(self.tree, "save", "Request review")
        pending = json.loads(self.flow(self.tree, "--json", "submit"))
        self.assertEqual(pending["status"], "pending_review")
        rows = json.loads(self.flow(self.tree, "--json", "reviews"))
        self.assertEqual([row["candidate"] for row in rows], [pending["candidate"]])
        outcome = json.loads(self.flow(self.tree, "--json", "approve", pending["candidate"]))
        self.assertEqual(outcome["status"], "integrated")
        self.assertEqual(outcome["head"], pending["candidate"])
        self.assertEqual(json.loads(self.flow(self.tree, "--json", "reviews")), [])
        self.flow(self.root, "open", self.repo, "after")
        self.assertEqual((self.root / "after/note").read_text(), "reviewed")

    def test_shared_undo_preserves_history(self):
        draft = self.tree / "state"
        draft.write_text("first")
        self.flow(self.tree, "save", "first")
        self.flow(self.tree, "submit")
        draft.write_text("next")
        saved = json.loads(self.flow(self.tree, "--json", "save", "second"))["id"]
        self.flow(self.tree, "submit")
        self.flow(self.tree, "undo")
        self.flow(self.tree, "submit")
        self.flow(self.root, "open", self.repo, "reverted")
        self.assertEqual((self.root / "reverted/state").read_text(), "first")
        self.assertEqual(self.flow(self.tree, "show", saved, "state").strip(), b"next")
        self.assertIn(b"second", self.flow(self.root / "reverted", "history"))


class ApiWorkflow(unittest.TestCase):
    def setUp(self):
        name = uid()
        self.prefix = "/repos/" + name
        self.initial = request("POST", "/repos", {"name": name})["head"]

    def api(self, method, route, *args, **kwargs):
        return request(method, self.prefix + route, *args, **kwargs)

    def head(self):
        return next(b["head"] for b in self.api("GET", "/branches") if b["name"] == "main")

    def workspace(self, name, **kwargs):
        data = {"name": name, "branch": "main"}
        return self.api("POST", "/workspaces", data, **kwargs)["head"]

    def blob(self, contents):
        return self.api("POST", "/blobs", contents)["hash"]

    def save_request(self, name, rev, patch):
        return {"workspace": name, "expected_head": rev, "message": "Change " + name,
                "changes": patch, "key": uid()}

    def save(self, name, rev, patch):
        data = self.save_request(name, rev, patch)
        return self.api("POST", "/changesets", data)["id"]

    def submission(self, name, rev):
        return {"workspace": name, "expected_head": rev, "target": "main", "key": uid()}

    def submit(self, name, rev):
        out = self.api("POST", "/submissions", self.submission(name, rev))
        self.assertEqual(out["status"], "integrated")
        return out["head"]

    def tree(self, rev):
        return self.api("GET", "/tree?at=" + rev)

    def test_checkpoint_origin_is_bound_to_server_revision_across_retry_and_recreation(self):
        local_id = "ab" * 32
        data = self.save_request("task", self.workspace("task"), {"file": self.blob(b"one")})
        data["checkpoint"] = {"local_id": local_id, "task": "Documentation"}
        revision = self.api("POST", "/changesets", data)["id"]
        self.assertEqual(str(uuid.UUID(revision)), revision)
        self.assertEqual(self.api("POST", "/changesets", data), {"id": revision})
        changed = data | {"checkpoint": data["checkpoint"] | {"task": "Other task"}}
        self.assertEqual(self.api("POST", "/changesets", changed, expected=[409])["code"],
                         "key_reused")
        self.api("GET", "/changesets/" + local_id, expected=[404])
        self.assertNotIn("checkpoint", self.api("GET", "/changesets/" + self.initial))
        self.api("DELETE", "/workspaces/task?head=" + revision)
        # A different save may claim the same client hash. Only the UUID identifies a revision.
        data = self.save_request("task", self.workspace("task"), {"file": self.blob(b"two")})
        data["checkpoint"] = {"local_id": local_id, "task": "Second checkout"}
        other = self.api("POST", "/changesets", data)["id"]
        self.assertNotEqual(revision, other)
        self.api("POST", "/rebuild")
        for saved, task in [(revision, "Documentation"), (other, "Second checkout")]:
            details = self.api("GET", "/changesets/" + saved)
            self.assertEqual(details["commit"]["id"], saved)
            self.assertEqual(details["checkpoint"], {
                "repo": self.prefix.split("/")[-1], "revision": saved, "local_id": local_id,
                "workspace": "task", "owner": "admin", "author": "admin", "task": task,
                "base": self.initial,
            })

    def test_invalid_checkpoint_metadata_cannot_create_a_revision_or_reserve_a_key(self):
        data = self.save_request("task", self.workspace("task"), {"file": self.blob(b"bytes")})
        origin = {"local_id": "a" * 64, "task": "Write docs"}
        for fields in ({"local_id": "A" * 64}, {"local_id": "a" * 63}, {"local_id": "g" * 64},
                       {"task": " "}, {"task": "bad\nline"}, {"task": "é" * 129},
                       {"author": "spoofed"}, {"owner": "spoofed"}, {"base": self.initial}):
            with self.subTest(fields=fields):
                self.api("POST", "/changesets", data | {"checkpoint": origin | fields},
                         expected=[400, 422])
        self.assertEqual(self.api("GET", "/workspaces/task")["head"], self.initial)
        revision = self.api("POST", "/changesets", data)["id"]
        self.assertNotIn("checkpoint", self.api("GET", "/changesets/" + revision))

    def test_redundant_edits_cannot_overwrite_concurrent_changes(self):
        original = self.blob(b"old")
        updated = self.blob(b"new")
        initial = self.save("seed", self.workspace("seed"), {"a/b": original})
        base = self.submit("seed", initial)
        self.workspace("alice")
        self.workspace("bob")
        actual = {"docs/readme": updated}
        body = self.save_request("bob", base, {"a/b": original, "x": None, **actual})
        saved = self.api("POST", "/changesets", body)
        self.assertEqual(self.api("POST", "/changesets", body), saved)
        self.assertEqual(self.api("GET", "/changesets/" + saved["id"])["changes"], actual)
        concurrent = {"a/b": updated, "x": original}
        self.submit("alice", self.save("alice", base, concurrent))
        result = self.submit("bob", saved["id"])
        self.assertEqual(self.tree(result), concurrent | actual)
        self.api("POST", "/rebuild")
        self.assertEqual(self.tree(result), concurrent | actual)

    def test_multicommit_submission_never_drops_earlier_edits(self):
        first = self.save("alice", self.workspace("alice"), {"src/x": self.blob(b"x")})
        second = self.save("alice", first, {"src/y": self.blob(b"y")})
        other = self.save("bob", self.workspace("bob"), {"other": self.blob(b"z")})
        self.submit("bob", other)
        head = self.submit("alice", second)
        self.assertEqual(self.tree(head), self.tree(second) | self.tree(other))
        self.assertEqual(self.submit("alice", second), head)

    def test_history_binary_sparse_merge_and_rebuild(self):
        binary = bytes(range(256))
        blob = self.blob(binary)
        self.assertEqual(self.blob(binary), blob)
        base_tree = {"a/b": blob, "a/c": blob, "unrelated": self.blob(b"")}
        rev = self.save("seed", self.workspace("seed"), base_tree)
        self.assertEqual(self.head(), self.initial)
        base = self.submit("seed", rev)
        self.assertEqual(self.api("GET", f"/files/a/b?at={base}", raw=True), binary)
        self.assertEqual(self.api("GET", f"/tree?at={base}&path=a"), {"a/b": blob, "a/c": blob})
        self.assertEqual(self.api("GET", f"/tree?at={base}&path=a/b"), {"a/b": blob})

        self.assertEqual(self.workspace("alice"), base)
        self.assertEqual(self.workspace("bob"), base)
        left = self.save("alice", base, {"a/b": None})
        right_patch = {"d": self.blob(b"new")}
        right = self.save("bob", base, right_patch)
        first = self.submit("alice", left)
        both = self.submit("bob", right)
        details = self.api("GET", "/changesets/" + both)
        self.assertEqual(details["commit"]["parents"], [first, right])
        self.assertEqual(details["changes"], right_patch)
        self.assertEqual(self.api("GET", f"/diff?from={first}&to={both}"), right_patch)
        self.assertEqual(self.api("GET", f"/merge-base?from={right}&to={left}")["id"], base)
        history = self.api("GET", f"/history?at={both}")
        self.assertTrue({left, right, base, both}.issubset({c["id"] for c in history}))
        self.assertEqual(self.api("GET", f"/history?at={both}&limit=1"), history[:1])
        self.assertEqual(self.api("POST", "/rebuild")["id"], both)
        self.assertEqual(self.tree(self.initial), {})
        self.assertEqual(self.tree(base), base_tree)
        self.assertEqual(self.tree(right), base_tree | right_patch)
        self.assertEqual(self.tree(both), {"a/c": blob, "unrelated": base_tree["unrelated"]} | right_patch)

    def test_incompatible_edits_keep_both_revisions(self):
        seed = {p: self.blob(b"base\n") for p in ["binary", "delete", "text"]}
        self.submit("seed", self.save("seed", self.workspace("seed"), seed))
        self.workspace("left")
        self.workspace("right")
        a = {"binary": self.blob(b"\x00a"), "delete": None, "text": self.blob(b"a\n")}
        b = {"binary": self.blob(b"\x00b"), "delete": self.blob(b"b"), "text": self.blob(b"b\n")}
        left = self.save("left", self.head(), a)
        right = self.save("right", self.head(), b)
        accepted = self.submit("left", left)
        conflict = self.api("POST", "/submissions", self.submission("right", right), expected=[409])
        self.assertEqual(conflict["code"], "conflict")
        self.assertFalse(conflict["retryable"])
        self.assertEqual({c["path"] for c in conflict["conflicts"]}, set(seed))
        for c in conflict["conflicts"]:
            path = c["path"]
            self.assertEqual((c["base"], c["ours"], c["theirs"]), (seed[path], b[path], a[path]))
        self.assertEqual(self.head(), accepted)
        self.assertEqual(self.tree(right), b)
        self.assertEqual(self.tree(left), {p: h for p, h in a.items() if h})

    def test_file_directory_collision_cannot_overwrite_children(self):
        blob = self.blob(b"v")
        left = self.save("l", self.workspace("l"), {"src": blob})
        right = self.save("r", self.workspace("r"), {"src/child": blob})
        dest = self.submit("r", right)
        conflict = self.api("POST", "/submissions", self.submission("l", left), expected=[409])
        self.assertEqual(conflict["code"], "conflict")
        self.assertTrue(conflict["conflicts"])
        self.assertEqual(self.head(), dest)
        self.assertEqual(self.tree(dest), {"src/child": blob})

    def test_workspace_sync_and_guarded_removal(self):
        task = self.save("task", self.workspace("task"), {"mine": self.blob(b"mine")})
        other = self.save("other", self.workspace("other"), {"theirs": self.blob(b"other")})
        shared = self.submit("other", other)
        route = "/workspaces/task"
        body = {"expected_head": task, "at": shared, "key": uid()}
        updated = self.api("POST", route + "/sync", body)
        self.assertEqual(self.api("POST", route + "/sync", body), updated)
        self.assertEqual(self.tree(updated["head"]), self.tree(task) | self.tree(shared))
        self.assertEqual(self.head(), shared)
        self.api("DELETE", f"{route}?head={task}", expected=[409])
        self.api("DELETE", f"{route}?head={updated['head']}")
        self.api("GET", route, expected=[404])
        self.assertEqual(set(self.tree(task)), {"mine"})

    def test_query_errors_are_machine_readable(self):
        for route in ["/tree", "/history?at=abc&limit=invalid", "/merge-base?from=abc", "/diff"]:
            with self.subTest(route=route):
                body = self.api("GET", route, expected=[400])
                self.assertEqual(body["code"], "invalid_request")
                self.assertTrue(body["message"])
                self.assertFalse(body["retryable"])

    def test_unknown_revisions(self):
        missing = str(uuid.uuid4())
        self.api("GET", "/history?at=" + missing, expected=[404])
        self.api("GET", "/changesets/" + missing, expected=[404])
        for a, b in [(self.initial, missing), (missing, self.initial), (missing, missing)]:
            result = self.api("GET", f"/merge-base?from={a}&to={b}", expected=[404])
            self.assertEqual(result["code"], "not_found")

    def test_fast_forward_and_history_across_the_recent_parent_window(self):
        head = self.workspace("linear")
        distant = self.workspace("distant")
        interleaved = self.workspace("other")
        values = [self.blob(b"even"), self.blob(b"odd")]
        chain = [head]
        for index in range(36):
            path = "rare" if index == 0 else "ordinary"
            head = self.save("linear", head, {path: values[index % 2]})
            chain.append(head)
            if index == 17:
                self.save("other", interleaved, {"unrelated": values[0]})
        for gap in (0, 1, 2, 32, 33, 36):
            other = chain[-1 - gap]
            for first, second in ((head, other), (other, head)):
                self.assertEqual(self.api("GET", f"/merge-base?from={first}&to={second}")["id"], other)
        self.assertEqual(self.submit("linear", head), head)
        self.assertEqual(self.submit("distant", distant), head)
        for limit in (1, 20, 36, 40):
            history = self.api("GET", f"/history?at={head}&limit={limit}")
            self.assertEqual([entry["id"] for entry in history], chain[::-1][:limit])
        history = self.api("GET", f"/history?at={head}&path=rare&limit=1")
        self.assertEqual([entry["id"] for entry in history], [chain[1]])

    def test_direct_forks_and_resubmissions_through_either_parent(self):
        seed = self.save("seed", self.workspace("seed"), {"seed": self.blob(b"seed")})
        self.submit("seed", seed)
        for name in ("a", "b"):
            self.api("POST", "/workspaces", {"name": name, "branch": "main", "at": seed})
        left = self.save("a", seed, {"left": self.blob(b"a")})
        right = self.save("b", seed, {"right": self.blob(b"b")})
        self.assertEqual(self.submit("a", left), left)
        joined = self.submit("b", right)
        details = self.api("GET", "/changesets/" + joined)
        self.assertEqual(details["commit"]["parents"], [left, right])
        self.assertEqual(self.tree(joined), self.tree(left) | self.tree(right))
        # Fresh request keys exercise ancestry, not receipt replay.
        self.assertEqual(self.submit("a", left), joined)
        self.assertEqual(self.submit("b", right), joined)

    def test_explicit_non_tip_and_cross_branch_bases_are_not_assumed_reachable(self):
        for name in ("explicit", "cross"):
            own = self.save(name, self.workspace(name), {name: self.blob(name.encode())})
            branch = "main"
            if name == "cross":
                branch = "side"
                self.api("POST", "/branches", {"name": branch, "at": own})
            task = "task-" + name
            self.api("POST", "/workspaces", {"name": task, "branch": branch, "at": own})
            child = self.save(task, own, {task: self.blob(task.encode())})
            # Submitting onto main must also include the unpublished parent.
            dest = self.head()
            head = self.submit(task, child)
            self.assertEqual(self.tree(head), self.tree(dest) | self.tree(child))
            self.assertEqual(head, child)

    def test_criss_cross_history_joins_only_identical_trees(self):
        # A and B have common parent R. Each workspace now merges the other
        # original commit, creating opposite merges (A, B) and (B, A).
        # Both A and B are maximal common ancestors of the new workspace tips.
        left = self.save("a", self.workspace("a"), {"a": self.blob(b"a")})
        right = self.save("b", self.workspace("b"), {"b": self.blob(b"b")})

        def sync(name, own, incoming):
            return self.api("POST", f"/workspaces/{name}/sync", {
                "expected_head": own, "at": incoming, "key": uid(),
            })["head"]

        a = sync("a", left, right)
        b = sync("b", right, left)
        self.assertEqual(self.tree(a), self.tree(b))
        out = self.api("GET", f"/merge-base?from={a}&to={b}", expected=[409])
        self.assertEqual(out["code"], "ambiguous_base")
        dest = self.submit("a", a)
        for name in ("different", "identical"):
            self.api("POST", "/workspaces", {"name": name, "branch": "main", "at": b})
        changed = self.save("different", b, {"a": self.blob(b"edited")})
        failed = self.api("POST", "/submissions", self.submission("different", changed), expected=[409])
        self.assertEqual(failed["code"], "ambiguous_base")
        self.assertEqual(self.head(), dest)

        synced = sync("identical", b, a)
        published = self.submit("b", b)
        for rev, parents in ((synced, [b, a]), (published, [a, b])):
            details = self.api("GET", "/changesets/" + rev)
            self.assertEqual(details["commit"]["parents"], parents)
            self.assertEqual(details["changes"], {})
            self.assertEqual(self.tree(rev), self.tree(a))
        self.assertEqual(self.submit("b", b), published)
        self.assertEqual(self.api("POST", "/rebuild")["id"], published)

    def test_nonoverlapping_text_edits(self):
        original = self.blob(b"one\ntwo\nthree\nfour\n")
        self.submit("seed", self.save("seed", self.workspace("seed"), {"f": original}))
        left = self.save("left", self.workspace("left"), {"f": self.blob(b"A\ntwo\nthree\nfour\n")})
        right = self.save("right", self.workspace("right"), {"f": self.blob(b"one\ntwo\nthree\nB\n")})
        self.submit("left", left)
        head = self.submit("right", right)
        self.assertEqual(self.api("GET", "/files/f?at=" + head, raw=True), b"A\ntwo\nthree\nB\n")

    def test_sparse_writes_are_scoped_to_complete_path_segments(self):
        data = self.blob(b"text")
        self.api("POST", "/workspaces", {"name": "docs", "branch": "main", "paths": ["doc"]})
        patch = {"doc/ok": data, "docs/bad": data}
        request_body = self.save_request("docs", self.initial, patch)
        self.api("POST", "/changesets", request_body, expected=[400])
        rev = self.save("docs", self.initial, {"doc/ok": data})
        self.assertEqual(self.tree(rev), {"doc/ok": data})

    def test_invalid_paths_and_missing_content_are_atomic(self):
        rev = self.workspace("client")
        blob = self.blob(b"ok")
        for path in ["../outside", "a/../b", "/root", "a/.flow/x", ".git/config", "a\\b", "a//b"]:
            with self.subTest(path=path):
                data = self.save_request("client", rev, {"ok": blob, path: blob})
                self.api("POST", "/changesets", data, expected=[400, 422])
        data = self.save_request("client", rev, {"ok": blob, "bad": "0" * 64})
        self.api("POST", "/changesets", data, expected=[400, 404, 422])
        self.assertEqual(self.api("GET", "/workspaces/client")["head"], rev)
        self.assertEqual(self.tree(self.head()), {})

    def test_access_boundaries(self):
        self.api("GET", "/branches", token=None, expected=[401])
        self.api("GET", "/branches", token="short", expected=[401])
        self.api("GET", "/branches", token=uid(), expected=[401, 403])
        self.api("POST", "/members", {
            "name": "sam", "role": "reader", "token": "short",
        }, expected=[400])
        reader, writer = uuid.uuid4().hex, uuid.uuid4().hex
        for name, role, token in [("sam", "reader", reader), ("alex", "writer", writer)]:
            self.api("POST", "/members", {"name": name, "role": role, "token": token})
        other = uid()
        request("POST", "/repos", {"name": other})
        request("GET", f"/repos/{other}/branches", token=writer, expected=[401, 403, 404])
        blob = self.blob(b"not shared across repositories")
        request("GET", f"/repos/{other}/blobs/{blob}", raw=True, expected=[404])
        self.api("GET", "/branches", token=reader)
        self.api("POST", "/blobs", b"bad", token=reader, expected=[403])
        self.api("POST", "/members", {"name": "bob", "role": "admin", "token": uuid.uuid4().hex},
                 token=writer, expected=[403])
        rev = self.workspace("alice")
        data = self.save_request("alice", rev, {"x": blob})
        self.api("POST", "/changesets", data, token=writer, expected=[403])
        self.assertEqual(self.api("GET", "/workspaces/alice")["head"], rev)
        self.workspace("alex", token=writer)
        data = self.save_request("alex", rev, {"x": blob})
        saved = self.api("POST", "/changesets", data, token=writer)["id"]
        info = self.api("GET", "/changesets/" + saved)["commit"]
        self.assertEqual((info["author"], info["author_type"]), ("alex", "agent"))

        replacement = uuid.uuid4().hex
        member = {"name": "alex", "role": "reader", "token": replacement}
        self.api("PUT", "/members/alex", member)
        self.api("GET", "/branches", token=writer, expected=[401])
        self.api("GET", "/branches", token=replacement)
        self.api("POST", "/blobs", b"restricted", token=replacement, expected=[403])
        self.api("DELETE", "/members/alex")
        self.api("GET", "/branches", token=replacement, expected=[401])
        self.api("POST", "/members", member, expected=[409])

    def test_scoped_human_identity_survives_rotation_and_agent_cannot_approve(self):
        human = {"name": "jo", "role": "admin", "actor_type": "human", "token": uuid.uuid4().hex}
        agent = {"name": "bot", "role": "writer", "token": uuid.uuid4().hex}
        self.api("POST", "/members", human)
        self.api("POST", "/members", dict(agent, role="admin"), expected=[400])
        self.api("POST", "/members", agent)
        self.api("PUT", "/members/bot", dict(agent, role="admin"), expected=[400])
        self.api("PUT", "/members/bot", dict(agent, actor_type="human"), expected=[400])
        self.api("PUT", "/policy", {"review": True, "blocked_paths": []}, token=human["token"])
        new_token = uuid.uuid4().hex
        self.api("PUT", "/members/jo", {"name": "jo", "role": "admin", "token": new_token})
        self.api("GET", "/branches", token=human["token"], expected=[401])
        base = self.workspace("task", token=agent["token"])
        data = self.save_request("task", base, {"note": self.blob(b"review")})
        saved = self.api("POST", "/changesets", data, token=agent["token"])["id"]
        pending = self.api("POST", "/submissions", self.submission("task", saved), token=agent["token"])
        approval = {"candidate": pending["candidate"]}
        self.api("POST", "/approvals", approval, token=agent["token"], expected=[403])
        self.assertEqual(self.head(), self.initial)
        self.api("POST", "/approvals", approval, token=new_token)
        self.assertEqual(self.head(), pending["candidate"])
        base = self.workspace("followup", token=new_token)
        data = self.save_request("followup", base, {"note": self.blob(b"updated")})
        saved = self.api("POST", "/changesets", data, token=new_token)["id"]
        commit = self.api("GET", "/changesets/" + saved)["commit"]
        self.assertEqual((commit["author"], commit["author_type"]), ("jo", "human"))

    def test_review_gate_is_bound_to_exact_target_and_rechecks_constraints(self):
        token = uuid.uuid4().hex
        self.api("POST", "/members", {"name": "bob", "role": "writer", "token": token})
        policy = {"review": True, "blocked_paths": ["secret"]}
        self.api("PUT", "/policy", policy, token=token, expected=[403])
        self.api("PUT", "/policy", policy)
        data = self.blob(b"text")
        bad = self.save("blocked", self.workspace("blocked"), {"secret/key": data})
        result = self.api("POST", "/submissions", self.submission("blocked", bad), expected=[422])
        self.assertEqual(result["code"], "validation_failed")
        self.assertEqual(self.head(), self.initial)

        def review(name):
            item = self.save(name, self.workspace(name), {name: data})
            out = self.api("POST", "/submissions", self.submission(name, item))
            self.assertEqual(out["status"], "pending_review")
            return {"candidate": out["candidate"]}

        first, second = review("one"), review("two")
        pending = self.api("GET", "/reviews")
        self.assertEqual({item["candidate"] for item in pending}, {first["candidate"], second["candidate"]})
        for item in pending:
            self.assertEqual(item["target"], "main")
            self.assertEqual(item["expected"], self.initial)
            self.assertEqual(item["requester"], "admin")
            self.assertFalse(item["stale"])
        self.api("POST", "/approvals", first, token=token, expected=[403])
        self.assertEqual(self.head(), self.initial)
        accepted = self.api("POST", "/approvals", first)
        self.assertEqual(accepted["status"], "integrated")
        pending = self.api("GET", "/reviews")
        self.assertEqual([item["candidate"] for item in pending], [second["candidate"]])
        self.assertTrue(pending[0]["stale"])
        self.api("POST", "/approvals", second, expected=[409])
        self.assertEqual(self.head(), accepted["head"])
        self.assertEqual(self.tree(self.head()), {"one": data})

        third = review("three")
        self.api("PUT", "/policy", {"review": True, "blocked_paths": ["three"]})
        self.api("POST", "/approvals", third, expected=[409, 422])
        self.assertEqual(self.head(), accepted["head"])

    def test_retries_do_not_duplicate_changes(self):
        data = self.save_request("task", self.workspace("task"), {"file": self.blob(b"v1")})
        saves = race(4, lambda _: self.api("POST", "/changesets", data))
        self.assertTrue(all(r == saves[0] for r in saves))
        self.api("POST", "/changesets", dict(data, message="altered"), expected=[409])
        body = self.submission("task", saves[0]["id"])
        submits = race(4, lambda _: self.api("POST", "/submissions", body))
        self.assertTrue(all(r == submits[0] for r in submits))
        self.assertEqual(self.head(), submits[0]["head"])
        self.api("POST", "/submissions", dict(body, expected_target=self.initial), expected=[409])
        advanced = self.save("another", self.workspace("another"), {"file": self.blob(b"v2")})
        new_head = self.submit("another", advanced)
        self.assertEqual(self.api("POST", "/submissions", body), submits[0])
        self.assertEqual(self.head(), new_head)

    def test_stale_target_guard_and_branch_isolation(self):
        old = self.head()
        self.api("POST", "/branches", {"name": "experiment", "at": old})
        a = self.save("a", self.workspace("a"), {"a": self.blob(b"a")})
        b = self.save("b", self.workspace("b"), {"b": self.blob(b"b")})
        current = self.submit("a", a)
        pinned = self.submission("b", b) | {"expected_target": old}
        rejected = self.api("POST", "/submissions", pinned, expected=[409])
        self.assertEqual(rejected["code"], "stale_head")
        experiment = self.submission("b", b) | {"target": "experiment", "expected_target": old}
        accepted = self.api("POST", "/submissions", experiment)
        self.assertEqual(accepted["status"], "integrated")
        self.assertEqual(self.tree(accepted["head"]), self.tree(b))
        self.assertEqual(self.head(), current)

    def test_workspace_compare_and_swap(self):
        base = self.workspace("task")
        blob = self.blob(b"v")
        bodies = [self.save_request("task", base, {str(i): blob}) for i in range(6)]
        saves = race(6, lambda i: self.api("POST", "/changesets", bodies[i], expected=[200, 201, 409]))
        self.assertEqual(sum("id" in s for s in saves), 1)
        self.assertEqual(sum(s.get("code") == "stale_head" for s in saves), 5)
        actual = self.api("GET", "/workspaces/task")["head"]
        self.assertEqual(len(self.tree(actual)), 1)

    def test_concurrent_integrations_preserve_all_paths(self):
        blob = self.blob(b"v")
        jobs = []
        for i in range(8):
            name = f"task{i}"
            rev = self.save(name, self.workspace(name), {name: blob})
            jobs.append(self.submission(name, rev))

        def integrate(i):
            for _ in range(5):
                out = self.api("POST", "/submissions", jobs[i], expected=[200, 201, 409])
                if out.get("status") == "integrated":
                    return out["head"]
                self.assertTrue(out["retryable"], out)
            self.fail("server remained busy")

        self.assertEqual(len(set(race(len(jobs), integrate))), len(jobs))
        self.assertEqual(self.tree(self.head()), {j["workspace"]: blob for j in jobs})

    @unittest.skipUnless(SERVER, "set FLOW_SERVER for a disposable local server and restart check")
    def test_restart_preserves_history_workspaces_and_retry_keys(self):
        global server
        patch = {"f": self.blob(b"written")}
        rev = self.save("task", self.workspace("task"), patch)
        body = self.submission("task", rev)
        out = self.api("POST", "/submissions", body)
        # Interrupt a new save before its full body reaches the service. The
        # previous commit must remain the last visible one after restart.
        data = self.save_request("task", rev, {"new": self.blob(b"incomplete")})
        conn = HTTPConnection(URL.split("//")[1], timeout=2)
        encoded = json.dumps(data).encode()
        conn.request("POST", self.prefix + "/changesets", encoded[:-1], {
            "Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json",
            "Content-Length": str(len(encoded)),
        })
        server.kill()
        server.wait(timeout=5)
        conn.close()
        server = start_server()
        self.assertEqual(self.api("GET", "/workspaces/task")["head"], rev)
        self.assertEqual(self.head(), out["head"])
        self.assertEqual(self.api("POST", "/submissions", body), out)
        self.assertEqual(self.api("GET", f"/files/f?at={rev}", raw=True), b"written")
        self.assertEqual(self.tree(self.initial), {})
