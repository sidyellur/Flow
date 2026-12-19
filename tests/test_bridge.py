"""Offline Git interoperability via the public Flow CLI. Uses no network."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLOW_BIN", ROOT / "target/debug/flow")).resolve()


@unittest.skipUnless(shutil.which("git"), "Git is optional outside import and export")
class GitBridge(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.source = self.root / "original repo"
        self.source.mkdir()
        self.local = self.root / "offline"
        self.export = self.root / "git result"
        self.env = {
            "HOME": str(self.root),
            "PATH": os.environ["PATH"],
            "LANG": "C.UTF-8",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": "Author Name",
            "GIT_AUTHOR_EMAIL": "author@example.org",
            "GIT_AUTHOR_DATE": "2023-10-10T10:00:00-04:00",
            "GIT_COMMITTER_NAME": "Another Person",
            "GIT_COMMITTER_EMAIL": "committer@example.org",
            "GIT_COMMITTER_DATE": "2024-03-14T15:09:26+05:30",
            "FLOW_AUTHOR": "Test User <test@example.org>",
        }

    def git(self, *args, cwd=None):
        return subprocess.run(
            ["git", *args], cwd=cwd or self.source, env=self.env, check=True,
            stdin=subprocess.DEVNULL, capture_output=True, timeout=15,
        ).stdout

    def flow(self, *args, cwd=None, fail=False, env=None):
        result = subprocess.run(
            [BIN, "--json", *args], cwd=cwd or self.local, env=env or self.env,
            stdin=subprocess.DEVNULL, capture_output=True, timeout=30,
        )
        self.assertEqual(result.returncode == 0, not fail,
                         f"flow {args} returned {result.returncode}: {result.stdout!r} {result.stderr!r}")
        if fail:
            self.assertGreater(result.returncode, 0)
            self.assertTrue(json.loads(result.stderr))
            return result.stderr
        return json.loads(result.stdout)

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "--quiet", "-m", message)
        return self.git("rev-parse", "HEAD").strip().decode()

    def example(self, fmt="sha1"):
        self.git("init", "-q", "-b", "trunk", "--object-format=" + fmt)
        (self.source / "first").write_bytes(b"hello\n")
        return self.commit("First subject\n\nMore detail.")

    def load(self, **options):
        return self.flow("import", self.source, self.local, cwd=self.root, **options)

    def dump(self, **options):
        return self.flow("export", "--git", self.export, **options)

    def verify_git(self):
        self.git("fsck", "--strict", cwd=self.export)
        self.assertEqual(b"", self.git("status", "--porcelain", cwd=self.export))
        self.assertFalse((self.export / ".flow").exists())

    @unittest.skipUnless(os.name == "posix", "requires Unix file modes and links")
    def test_identical_git_graph_native_edit_and_reimport(self):
        self.example()
        self.git("switch", "-qc", "features/binary")
        sub = self.source / "folder" / "nested"
        sub.mkdir(parents=True)
        binary = bytes(range(256)) * 512 + b"\nblob\nmark :1\ndone\n"
        (sub / "é data").write_bytes(binary)
        (sub / "empty").touch()
        (sub / "link").symlink_to("../../first")
        self.commit("Binary files")
        self.git("switch", "-q", "trunk")
        script = self.source / "run me"
        script.write_bytes(b"#!/bin/sh\nexit 0\n")
        script.chmod(0o755)
        self.commit("Executable file")
        self.git("merge", "-q", "--no-ff", "features/binary", "-m", "Join both lines")
        self.git("tag", "release")
        self.git("branch", "same-head")
        first_tip = self.git("rev-parse", "HEAD").strip().decode()
        (self.source / "first").write_bytes(b"unsaved\n")
        (self.source / "untracked").touch()

        info = self.load()
        self.assertEqual(info["commits"], 4)
        self.assertEqual(info["branch"], "trunk")
        self.assertEqual(set(info["branches"]), {"trunk", "same-head", "features/binary"})
        self.assertFalse((self.local / ".git").exists())
        self.assertEqual((self.local / "first").read_bytes(), b"hello\n")
        self.assertEqual((self.source / "first").read_bytes(), b"unsaved\n")
        self.assertFalse((self.local / "untracked").exists())
        self.assertTrue((self.local / "run me").stat().st_mode & 0o100)
        self.assertEqual(binary, (self.local / "folder/nested/é data").read_bytes())
        self.assertEqual("../../first", os.readlink(self.local / "folder/nested/link"))
        head = self.flow("show", "HEAD")["commit"]
        self.assertEqual(len(head["parents"]), 2)
        self.assertEqual(head["parents"][1], info["branches"]["features/binary"])
        self.assertEqual(head["author"], "Author Name <author@example.org>")
        self.assertEqual(head["message"], "Join both lines\n")
        self.assertEqual(head["timestamp"], int(self.git("log", "-1", "--format=%at")))

        exported = self.dump()
        self.assertEqual(exported["head"], first_tip)
        self.assertEqual(self.git("show-ref", "--heads"), self.git("show-ref", "--heads", cwd=self.export))
        self.assertEqual(b"", self.git("tag", cwd=self.export))
        self.assertEqual(binary, (self.export / "folder/nested/é data").read_bytes())
        self.verify_git()

        self.export = self.root / "edited"
        (self.local / "new").write_bytes(b"\x01\x00\x02")
        self.flow("save", "Native change")
        (self.local / "new").write_bytes(b"unsaved")
        self.dump()
        self.assertEqual(self.git("rev-parse", "HEAD^", cwd=self.export).strip().decode(), first_tip)
        self.assertEqual((self.export / "new").read_bytes(), b"\x01\x00\x02")
        self.assertEqual(self.git("log", "-1", "--format=%an <%ae>", cwd=self.export),
                         b"Test User <test@example.org>\n")
        self.verify_git()
        self.source = self.export
        self.local = self.root / "second import"
        self.load()
        self.assertEqual(self.flow("show", "HEAD")["commit"]["message"], "Native change")

    def raw_object(self, kind, data):
        path = self.root / "raw"
        path.write_bytes(data)
        return self.git("hash-object", "-w", "--literally", "-t", kind, path).strip().decode()

    def test_late_parent_header_cannot_turn_a_real_merge_into_a_fast_forward(self):
        base = self.example()
        (self.source / "main.txt").write_text("main work")
        self.env["GIT_COMMITTER_DATE"] = "2001-01-01T00:00:00Z"
        main = self.commit("Main work")
        self.git("switch", "-qc", "zother", base)
        (self.source / "other.txt").write_text("other work")
        self.git("add", "other.txt")
        tree = self.git("write-tree").strip().decode()
        raw = (f"tree {tree}\nparent {base}\nauthor E <e@e> 1700000000 +0000\n"
               f"committer E <e@e> 1700000000 +0000\nparent {main}\n\nOther work\n")
        oid = self.raw_object("commit", raw.encode())
        self.git("update-ref", "refs/heads/zother", oid)
        self.git("switch", "-q", "trunk")
        self.git("fsck", "--strict")
        self.assertEqual(self.git("log", "-1", "--format=%P", "zother").strip().decode(), base)
        info = self.load()
        self.flow("merge", "zother")
        self.assertEqual((self.local / "main.txt").read_text(), "main work")
        self.assertEqual((self.local / "other.txt").read_text(), "other work")
        self.assertEqual(self.flow("show", "HEAD")["commit"]["parents"],
                         [info["head"], info["branches"]["zother"]])
        self.dump()
        self.assertEqual(self.git("cat-file", "commit", "zother", cwd=self.export), raw.encode())
        self.verify_git()

    def test_refuse_noncanonical_mode_in_historical_tree_before_publishing(self):
        self.example()
        blob = self.git("rev-parse", "HEAD:first").strip().decode()
        tree = self.raw_object("tree", b"100664 first\0" + bytes.fromhex(blob))
        odd = self.git("commit-tree", tree, "-m", "Noncanonical").strip().decode()
        good = self.git("commit-tree", "HEAD^{tree}", "-p", odd, "-m", "Canonical").strip().decode()
        self.git("update-ref", "refs/heads/trunk", good)
        self.assertIn(b"100644", self.git("ls-tree", "HEAD^"))
        self.assertIn(b"badFilemode", self.load(fail=True))
        self.assertFalse(self.local.exists())
        self.assertEqual([], list(self.root.glob(".flow-exchange-*")))

    def test_header_only_commit_round_trips(self):
        base = self.example()
        tree = self.git("rev-parse", "HEAD^{tree}").strip().decode()
        raw = (f"tree {tree}\nparent {base}\nauthor E <e@e> 1700000000 +0000\n"
               "committer E <e@e> 1700000000 +0000\n").encode()
        tip = self.raw_object("commit", raw)
        self.git("update-ref", "refs/heads/trunk", tip)
        self.git("fsck", "--strict")
        self.load()
        self.assertEqual(self.flow("show", "HEAD")["commit"]["message"], "")
        self.assertEqual(self.dump()["head"], tip)
        self.assertEqual(self.git("cat-file", "commit", "HEAD", cwd=self.export), raw)
        self.verify_git()

    def test_invalid_author_cannot_advance_head(self):
        self.local.mkdir()
        self.flow("init")
        head = self.flow("show", "HEAD")
        (self.local / "f").write_text("data")
        for author in ("Bob <bob@example.org", "Bob >bob<", "Bob <a> <b>", "Bob <>",
                       "Bob\nImp"):
            err = self.flow("save", "bad", env=dict(self.env, FLOW_AUTHOR=author), fail=True)
            self.assertIn(b"FLOW_AUTHOR", err)
            self.assertEqual(head, self.flow("show", "HEAD"))
        self.flow("save", "good", env=dict(self.env, FLOW_AUTHOR="Bob"))
        self.dump()
        self.assertEqual(self.git("log", "-1", "--format=%an <%ae>", cwd=self.export),
                         b"Bob <flow@localhost>\n")
        self.verify_git()

    def test_sha256_nested_native_save(self):
        tip = self.example("sha256")
        self.load()
        (self.local / "first").write_bytes(b"changed\n")
        self.flow("save", "Edit")
        self.dump()
        self.assertEqual(self.git("rev-parse", "HEAD^", cwd=self.export).strip().decode(), tip)
        self.verify_git()

    def test_native_divergent_workspaces_survive_export(self):
        self.local.mkdir()
        self.flow("init")
        self.flow("branch", "flow-workspace-1/conflict")
        self.flow("start", "other")
        (self.local / "other").touch()
        self.flow("save", "Other work")
        self.flow("switch", "default")
        (self.local / "main").touch()
        self.flow("save", "Integrated work")
        self.flow("submit")
        self.flow("switch", "other")
        extra = self.dump()["workspace_branches"]["other"]
        self.assertNotEqual(extra, "flow-workspace-1")
        for ref, names in [("main", b"main\n"), (extra, b"other\n")]:
            self.assertEqual(names, self.git("ls-tree", "--name-only", ref, cwd=self.export))
        self.verify_git()

    def test_refuse_overwrite_and_leave_no_partial_repository(self):
        self.example()
        self.local.mkdir()
        (self.local / "keep").touch()
        self.load(fail=True)
        self.assertEqual([self.local / "keep"], list(self.local.iterdir()))
        self.local = self.root / "another"
        self.load()
        self.export.mkdir()
        self.dump(fail=True)
        self.assertEqual([], list(self.export.iterdir()))
        self.export = self.root / "failed"
        self.flow("branch", "bad ref")
        self.dump(fail=True)
        self.assertFalse(self.export.exists())
        self.assertEqual([], list(self.root.glob(".flow-exchange-*")))

    def test_reject_unrepresentable_gitlinks(self):
        oid = self.example()
        self.git("update-index", "--add", "--cacheinfo", "160000", oid, "sub")
        self.git("commit", "-qm", "Add gitlink")
        self.assertIn(b"Submodules", self.load(fail=True))
        self.assertFalse(self.local.exists())

    @unittest.skipUnless(os.name == "posix", "requires Unix links")
    def test_destinations_outside_existing_repositories(self):
        self.example()
        # Omit DIR to exercise the default sibling name.
        self.flow("import", self.source, cwd=self.root)
        self.local = self.root / "original repo-flow"
        self.assertTrue((self.local / ".flow").is_dir())
        self.flow("import", self.source, self.source / "nested", cwd=self.root, fail=True)
        alias = self.root / "alias"
        alias.symlink_to(self.local)
        for base in [self.local, self.local / ".flow", alias, self.source / ".git"]:
            self.export = base / "nested"
            self.dump(fail=True)
            self.assertFalse(self.export.exists())
        self.export = self.root / "dangling"
        self.export.symlink_to(self.root / "absent")
        self.dump(fail=True)
        self.assertTrue(self.export.is_symlink())
        self.assertFalse((self.root / "absent").exists())

    def test_shallow_source_fails_cleanly(self):
        self.example()
        (self.source / "first").write_text("edited")
        self.commit("Edit")
        shallow = self.root / "shallow"
        self.git("clone", "--no-local", "--depth=1", "--", self.source, shallow, cwd=self.root)
        self.source = shallow
        self.load(fail=True)
        self.assertFalse(self.local.exists())
        self.assertEqual([], list(self.root.glob(".flow-exchange-*")))

    @unittest.skipUnless(os.name == "posix", "requires Unix links")
    def test_reject_escaping_link_in_old_history(self):
        self.example()
        (self.source / "d").mkdir()
        (self.source / "d/link").symlink_to("..")
        (self.source / "trap").symlink_to("d/link/../outside")
        self.commit("Unsafe snapshot")
        (self.source / "trap").unlink()
        self.commit("Safe tip")
        self.assertIn(b"symlink", self.load(fail=True))
        self.assertFalse(self.local.exists())

    def test_unsupported_transports_and_credentials(self):
        for src in ["http://example.invalid/a", "git@example.invalid:a", "ssh://example.invalid/a",
                    "ext::false", "file:///tmp/example", "https://user:secret@example.invalid/a",
                    "https://example.invalid/a?access_token=secret", "https://example.invalid/a\nb"]:
            err = self.flow("import", src, self.local, cwd=self.root, fail=True)
            self.assertNotIn(b"secret", err)
            self.assertFalse(self.local.exists())

    def test_ambient_config_hooks_and_filters_ignored(self):
        self.example()
        (self.source / ".gitattributes").write_text("first filter=external\n")
        self.commit("Declare an external filter")
        marker = self.root / "ran"
        hooks = self.root / "hooks"
        hooks.mkdir()
        hook = hooks / "reference-transaction"
        hook.write_text(f"#!/bin/sh\ntouch '{marker}'\n")
        hook.chmod(0o755)
        (self.root / ".gitconfig").write_text(
            f"[core]\n\thooksPath = {hooks}\n[filter \"external\"]\n\tsmudge = touch '{marker}'\n"
        )
        env = dict(self.env, GIT_DIR=str(self.source / ".git"),
                   GIT_WORK_TREE=str(self.source), GIT_CONFIG_COUNT="1",
                   GIT_CONFIG_KEY_0="core.hooksPath", GIT_CONFIG_VALUE_0=str(hooks))
        self.load(env=env)
        self.dump(env=env)
        self.assertFalse(marker.exists())
        self.assertEqual((self.export / "first").read_bytes(), b"hello\n")
