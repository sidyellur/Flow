"""Black-box tests of delegated credentials and advisory team activity."""

from importlib import import_module
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest
import uuid


def setUpModule():
    global server
    if not os.environ.get("FLOW_TOKEN"):
        raise unittest.SkipTest("Configure disposable server credentials per tests/README.md")
    server = import_module(f"{__package__}.test_acceptance" if __package__ else "test_acceptance")
    server.setUpModule()


def token():
    return uuid.uuid4().hex


class Coordination(unittest.TestCase):
    def setUp(self):
        self.repo = server.uid()
        self.prefix = "/repos/" + self.repo
        self.base = server.request("POST", "/repos", {"name": self.repo})["head"]
        self.alice = self.human("alice")
        self.bob = self.human("bob")

    def api(self, method, route, *args, **kwargs):
        return server.request(method, self.prefix + route, *args, **kwargs)

    def human(self, name, role="writer", rotate=False):
        secret = token()
        member = dict(name=name, role=role, actor_type="human", token=secret)
        self.api("PUT" if rotate else "POST", "/members" + ("/" + name if rotate else ""), member)
        return secret

    def delegate(self, name="bot", owner=None, role="writer"):
        secret = token()
        agent = self.api("POST", "/agents", dict(name=name, role=role, token=secret),
                         token=owner or self.alice)
        self.assertEqual(set(agent), {"name", "role", "owner", "active", "expires_at"})
        return secret

    def work(self, name, secret, **params):
        return self.api("POST", "/workspaces", {"name": name, "branch": "main", **params},
                        token=secret)

    def test_delegation_owner_credential_boundaries_and_admin_revoke(self):
        bot = self.delegate()
        [agent] = self.api("GET", "/agents", token=self.bob)
        self.assertIsInstance(agent.pop("expires_at"), int)
        self.assertEqual(agent, dict(name="bot", role="writer", owner="alice", active=True))
        self.assertEqual(self.work("one", bot)["owner"], "bot")
        grant = dict(name="eve", role="writer", token=token())
        self.api("POST", "/agents", grant, token=bot, expected=[403])
        self.api("POST", "/members", grant, token=bot, expected=[403])
        self.api("POST", "/agents", dict(grant, role="admin"), token=self.alice, expected=[400])
        for field in [dict(owner="bob"), dict(actor_type="human")]:
            self.api("POST", "/agents", {**grant, **field}, token=self.alice, expected=[422])
        for bad in ["short", server.TOKEN]:
            self.api("POST", "/agents", dict(grant, token=bad), token=self.alice, expected=[400])
        self.api("POST", "/agents", dict(grant, token=bot), token=self.alice, expected=[409])
        self.api("PUT", "/members/bot", dict(grant, name="bot", actor_type="human"), expected=[400])
        for who in [self.bob, bot]:
            self.api("DELETE", "/agents/bot", token=who, expected=[403])
        self.api("DELETE", "/agents/bob", expected=[403])
        self.api("DELETE", "/agents/bot", token=self.alice)
        self.api("GET", "/branches", token=bot, expected=[401])
        self.api("POST", "/agents", dict(grant, name="bot"), token=self.bob, expected=[409])
        self.api("PUT", "/members/bot", dict(grant, name="bot"))
        self.assertEqual(self.api("GET", "/agents", token=grant["token"])[0]["owner"], "alice")
        self.api("DELETE", "/agents/bot")
        self.assertFalse(self.api("GET", "/agents")[0]["active"])

    def test_credential_expiry_hides_activity_and_preserves_identity(self):
        secret = token()
        grant = dict(name="bot", role="writer", token=secret)
        for ttl in [0, 2592001]:
            self.api("POST", "/agents", dict(grant, ttl_seconds=ttl), token=self.alice, expected=[400])
        info = self.api("POST", "/agents", dict(grant, ttl_seconds=2), token=self.alice)
        self.work("short", secret)
        self.beat(secret, "short", [])
        self.assertEqual(self.api("GET", "/agents"), [info])
        time.sleep(2.1)
        self.api("GET", "/branches", token=secret, expected=[401])
        self.assertEqual(self.api("GET", "/activity"), [])
        self.assertEqual(self.api("GET", "/agents"), [dict(info, active=False)])
        self.api("POST", "/agents", grant, token=self.bob, expected=[409])
        new_token = token()
        self.api("PUT", "/members/bot", dict(grant, token=new_token))
        [rotated] = self.api("GET", "/agents", token=new_token)
        self.assertTrue(rotated["active"])
        self.assertEqual(rotated["owner"], "alice")
        self.assertGreaterEqual(rotated["expires_at"] - info["expires_at"], 86399)

    def test_current_owner_role_and_revocation(self):
        bot = self.delegate()
        reader = self.human("alice", "reader", rotate=True)
        self.api("POST", "/workspaces", dict(name="w", branch="main"), token=bot, expected=[403])
        self.assertEqual(self.api("GET", "/agents", token=bot)[0]["role"], "reader")
        self.api("POST", "/agents", dict(name="bad", token=token(), role="writer"),
                 token=reader, expected=[403])
        observer = self.delegate("watch", owner=reader, role="reader")
        self.api("GET", "/branches", token=observer)
        self.api("DELETE", "/members/alice")
        self.human("alice", rotate=True)
        for credential in [bot, observer]:
            self.api("GET", "/branches", token=credential, expected=[401])
        self.assertFalse(any(row["active"] for row in self.api("GET", "/agents")))

    def test_competing_delegations_with_revocation(self):
        def race(i):
            if i == 0:
                return self.api("DELETE", "/members/alice")
            return self.api("POST", "/agents", dict(name="bot" + str(i), role="writer", token=token()),
                            token=self.alice, expected=[200, 401, 403])

        server.race(12, race)
        self.human("alice", rotate=True)
        self.assertFalse(any(row["active"] for row in self.api("GET", "/agents")))

    def test_repository_scope_and_legacy_agent(self):
        service = token()
        self.api("POST", "/members", dict(name="service", role="writer", token=service))
        [legacy] = self.api("GET", "/agents", token=service)
        self.assertIsNone(legacy["owner"])
        self.assertIsNone(legacy["expires_at"])
        self.api("DELETE", "/agents/service", token=self.alice, expected=[403])
        bot = self.delegate(owner=server.TOKEN)
        self.assertEqual(self.api("GET", "/agents", token=bot)[0]["owner"], "admin")
        repo = server.uid()
        server.request("POST", "/repos", dict(name=repo))
        for path in ["/agents", "/activity"]:
            server.request("GET", "/repos/" + repo + path, token=bot, expected=[401])
            self.assertEqual(server.request("GET", "/repos/" + repo + path), [])

    def beat(self, secret, workspace, paths, **opts):
        return self.api("POST", "/activity", dict(workspace=workspace, task="Share status",
                        paths=paths, **opts), token=secret)

    def test_heartbeat_authentication_validation_and_workspace_deletion(self):
        bot = self.delegate()
        self.work("one", bot, paths=["src"])
        valid = dict(workspace="one", paths=[{"path": "src/a"}], task="Fix a regression")
        self.api("POST", "/activity", dict(valid, workspace="missing"), token=bot, expected=[404])
        for secret in [self.alice, self.bob, server.TOKEN]:
            self.api("POST", "/activity", valid, token=secret, expected=[403])
            self.api("DELETE", "/activity/one", token=secret, expected=[403])
        for params in [dict(ttl_seconds=0), dict(ttl_seconds=301), dict(task="\t"),
                       dict(task="x" * 257), dict(task="quiet\nline"),
                       dict(paths=[{"path": p} for p in ("src/a", "src/a")]),
                       dict(paths=[{"path": f"src/a{i}"} for i in range(129)]),
                       dict(paths=[{"path": f"src/{i}/" + "a" * 250} for i in range(34)]),
                       *[dict(paths=[{"path": p}]) for p in ("src/../x", "src/.git/a", "src2/a")],
                       *[dict(paths=[{"path": "src/a", "lines": r}]) for r in ([0, 1], [3, 2])]]:
            self.api("POST", "/activity", {**valid, **params}, token=bot, expected=[400])
        for field in ["actor", "owner", "base", "head", "branch"]:
            self.api("POST", "/activity", {**valid, field: "spoof"}, token=bot, expected=[422])
        self.assertEqual(self.api("GET", "/activity"), [])
        status = self.api("POST", "/activity", valid, token=bot)
        self.assertEqual((status["actor"], status["owner"]), ("bot", "alice"))
        self.assertEqual(status["base"], self.base)
        self.assertEqual(status["head"], self.base)
        self.assertEqual(self.api("GET", "/activity", token=self.bob), [status])
        self.api("DELETE", f"/workspaces/one?head={self.base}", token=bot)
        self.assertEqual(self.api("GET", "/activity"), [])

    def test_overlap_is_advisory_and_conservative_across_bases(self):
        bot = self.delegate()
        self.work("one", bot)
        self.work("two", self.bob)
        self.api("POST", "/branches", dict(name="release", at=self.base))
        self.work("release", self.alice, branch="release")
        def span(start, end):
            return [dict(path="src/a", lines=[start, end])]

        self.assertEqual(self.beat(bot, "one", span(2, 7))["overlaps"], [])
        self.assertEqual(self.beat(self.alice, "release", span(2, 7))["overlaps"], [])
        self.assertEqual(self.beat(self.bob, "two", span(8, 9))["overlaps"], [])
        self.assertEqual(self.beat(self.bob, "two", span(7, 9))["overlaps"], [
            dict(workspace="one", actor="bot", path="src/a", other_path="src/a")])
        self.assertEqual(self.beat(self.bob, "two", [dict(path="src/abc")])["overlaps"], [])
        self.assertEqual(self.beat(self.bob, "two", [dict(path="src")])["overlaps"], [
            dict(workspace="one", actor="bot", path="src", other_path="src/a")])
        self.assertEqual(self.beat(bot, "one", span(2, 7))["overlaps"], [
            dict(workspace="two", actor="bob", path="src/a", other_path="src")])
        stored = self.api("POST", "/blobs", b"change", token=bot)
        head = self.api("POST", "/changesets", dict(workspace="one", expected_head=self.base,
                        message="Advisory", changes={"src/a": stored["hash"]}, key=server.uid()),
                        token=bot)["id"]
        self.assertEqual(self.api("GET", "/activity")[0]["head"], head)
        self.work("three", self.bob, at=head)
        self.assertEqual({item["workspace"] for item in
                          self.beat(self.bob, "three", span(20, 30))["overlaps"]}, {"one", "two"})
        self.assertEqual(len(self.api("GET", "/activity")), 4)
        self.api("DELETE", "/members/alice")
        self.assertEqual([row["actor"] for row in self.api("GET", "/activity")], ["bob", "bob"])

    def test_expiration_replacement_and_idempotent_clear(self):
        self.work("one", self.alice)
        self.beat(self.alice, "one", [dict(path="a")])
        active = self.beat(self.alice, "one", [], ttl_seconds=1)
        self.assertEqual(self.api("GET", "/activity"), [active])
        self.assertEqual(active["owner"], "alice")
        time.sleep(1.1)
        self.assertEqual(self.api("GET", "/activity"), [])
        self.beat(self.alice, "one", [])
        for _ in range(2):
            self.api("DELETE", "/activity/one", token=self.alice)
        self.assertEqual(self.api("GET", "/activity"), [])

    def test_overlap_summary_is_bounded(self):
        self.work("one", self.alice)
        self.work("two", self.bob)
        self.beat(self.alice, "one", [dict(path=f"src/{i}") for i in range(128)])
        current = self.beat(self.bob, "two", [dict(path="src")])
        self.assertTrue(current["truncated"])
        self.assertEqual(len(current["overlaps"]), 16)
        self.assertEqual(self.api("GET", "/activity")[1], current)

    def test_hot_path_finds_late_matches_after_disjoint_lines(self):
        for i in range(34):
            name = f"active{i:02}"
            self.work(name, self.alice)
            self.beat(self.alice, name, [dict(path="hot", lines=[i + 1, i + 1])], ttl_seconds=300)
        self.work("latest", self.bob)
        match = self.beat(self.bob, "latest", [dict(path="hot", lines=[34, 34])])
        self.assertEqual([overlap["workspace"] for overlap in match["overlaps"]], ["active33"])
        self.assertFalse(match["truncated"])
        hot = self.beat(self.bob, "latest", [dict(path="hot")])
        self.assertEqual(len(hot["overlaps"]), 16)
        self.assertTrue(hot["truncated"])

    def test_cli_grant_announce_explicit_lines_auto_detect_clear_revoke(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        checkout = root / "refunds"
        bot = token()

        def flow(secret, *args, cwd=root, fail=False, **extra):
            run = subprocess.run(
                [server.BIN, "--json", *args], cwd=cwd, timeout=20,
                env={"HOME": str(root), "FLOW_TOKEN": secret, "FLOW_URL": server.URL, **extra},
                stdin=subprocess.DEVNULL, capture_output=True, text=True,
            )
            for credential in [self.alice, self.bob, bot]:
                self.assertNotIn(credential, run.stdout + run.stderr)
            self.assertGreaterEqual(run.returncode, 0)
            self.assertEqual(run.returncode == 0, not fail, (args, run.stdout, run.stderr))
            return json.loads(run.stderr if fail else run.stdout)

        agents = ("agents", "--repo", self.repo)
        grant = flow(self.alice, *agents, "add", "alice-refunds", "--role", "writer", "--ttl",
                     "3600", FLOW_AGENT_TOKEN=bot)
        self.assertEqual(grant["owner"], "alice")
        self.assertEqual(flow(self.bob, *agents), [grant])
        flow(bot, "open", self.repo, "refunds", "--hybrid", "--workspace", "refunds-01",
             "--task", "Check duplicate refunds")
        self.assertEqual(flow(bot, "activity", cwd=checkout), [])
        explicit = flow(bot, "activity", "--path", "src/refund.rs", "--lines", "5-10", cwd=checkout)
        self.assertEqual(explicit["paths"], [dict(path="src/refund.rs", lines=[5, 10])])
        self.assertEqual(explicit["actor"], "alice-refunds")
        self.assertEqual(explicit["task"], "Check duplicate refunds")
        self.assertEqual(flow(self.bob, "activity", "--repo", self.repo), [explicit])
        flow(bot, "activity", "--path", "one", "--path", "two", "--lines", "1-2",
             cwd=checkout, fail=True)
        (checkout / "saved").write_text("saved locally")
        flow(bot, "save", "draft", cwd=checkout)
        (checkout / "unsaved").write_text("private contents")
        auto = flow(bot, "activity", "--announce", cwd=checkout)
        self.assertEqual(auto["paths"], [dict(path=p, lines=None) for p in ("saved", "unsaved")])
        self.assertEqual(auto["head"], self.base)
        self.assertNotIn("private contents", json.dumps(auto))
        flow(bot, "activity", "--clear", cwd=checkout)
        self.assertEqual(flow(self.alice, "activity", "--repo", self.repo), [])
        flow(self.bob, *agents, "revoke", "alice-refunds", fail=True)
        flow(self.alice, *agents, "revoke", "alice-refunds")
        flow(bot, "activity", cwd=checkout, fail=True)
        self.assertFalse(flow(self.alice, *agents)[0]["active"])
