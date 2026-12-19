"""Local Git comparison using a shared object database and sparse linked worktrees."""
import hashlib
import os
import subprocess
import time
import threading


def blob_hash(data):
    # Match the object IDs in the explicitly SHA-1-format benchmark repository.
    return hashlib.sha1(b"blob %d\0" % len(data) + data, usedforsecurity=False).hexdigest()


class Git:
    def __init__(self, directory):
        self.root = directory
        self.register = threading.Lock()
        self.gitdir = directory / "repo.git"
        self.gitdir.mkdir()
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        # Keep benchmark results independent of user-defined hooks, signing and aliases.
        self.env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                        GIT_AUTHOR_NAME="Agent", GIT_AUTHOR_EMAIL="agent@example.invalid",
                        GIT_COMMITTER_NAME="Agent", GIT_COMMITTER_EMAIL="agent@example.invalid",
                        LC_ALL="C")
        self.git("init", "--bare", "-q", "-b", "main", "--object-format=sha1")
        self.git("config", "gc.auto", "0")
        # Configure this up front, not concurrently in each sparse checkout.
        self.git("config", "extensions.worktreeConfig", "true")
        self.git("config", "--worktree", "core.bare", "true")
        self.git("config", "--unset", "core.bare")

    def git(self, *args, cwd=None, data=None, ok=(0,)):
        cmd = ["git", *args]
        result = subprocess.run(cmd, cwd=cwd or self.gitdir, env=self.env, input=data,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if result.returncode not in ok:
            raise RuntimeError(f"{cmd}: {result.stderr.decode()}")
        return result

    def rev(self, ref, cwd=None):
        return self.git("rev-parse", ref, cwd=cwd).stdout.decode().strip()

    def seed(self, paths, bodies):
        # Bulk load the common snapshot without writing a full working directory.
        data = bytearray()
        for i, content in enumerate(bodies, 1):
            data.extend(f"blob\nmark :{i}\ndata {len(content)}\n".encode() + content + b"\n")
        data.extend(b"commit refs/heads/main\ncommitter Agent <a@example.invalid> 1234567890 +0000\ndata 4\nseed\n")
        for path, idx in paths.items():
            data.extend(f"M 100644 :{idx+1} {path}\n".encode())
        data.extend(b"\ndone\n")
        self.git("fast-import", "--quiet", data=data)
        return self.rev("main"), list(map(blob_hash, bodies))

    def branch(self, target, base):
        self.git("branch", target, base)

    def head(self, target):
        return self.rev("refs/heads/" + target)

    def open(self, name, target, base, path):
        wt = self.root / name
        # Git 2.56 scans peer worktrees while creating one. Racing attempts can
        # observe a partial commondir. Serialize registration, not checkout or edits.
        with self.register:
            self.git("worktree", "add", "--quiet", "--detach", "--no-checkout", str(wt), base)
        self.git("sparse-checkout", "set", "--cone", "--sparse-index",
                 path.rsplit("/", 1)[0], cwd=wt)
        self.git("checkout", "-q", cwd=wt)
        return (wt / path).read_bytes()

    def save(self, name, base, path, content):
        wt = self.root / name
        (wt / path).write_bytes(content)
        self.git("commit", "-qam", name, cwd=wt)
        return self.rev("HEAD", cwd=wt), blob_hash(content)

    def submit(self, name, target, path, revision):
        ref = "refs/heads/" + target
        for retry in range(100):
            old = self.rev(ref)
            result = self.git("merge-tree", "--write-tree", old, revision, ok=(0, 1))
            if result.returncode:
                assert path.encode() in result.stdout, result.stdout
                return False, retry
            tree = result.stdout.splitlines()[0].decode()
            head = self.git("commit-tree", tree, "-p", old, "-p", revision,
                            "-m", f"Merge {name}").stdout.decode().strip()
            update = self.git("update-ref", ref, head, old, ok=(0, 128))
            if update.returncode == 0:
                return True, retry
            if b"cannot lock ref" not in update.stderr:
                raise RuntimeError(update.stderr.decode())
            time.sleep(min(0.001 * (retry + 1), 0.05))
        raise RuntimeError("Git update-ref retry limit exceeded")

    def ancestors(self, revision):
        return set(self.git("rev-list", revision).stdout.decode().splitlines())

    def tree(self, revision):
        files = self.git("ls-tree", "-r", "-z", revision).stdout
        return {entry.split(b"\t")[1].decode(): entry.split()[2].decode()
                for entry in files.split(b"\0") if entry}

    def verify(self, revision, path, expected):
        assert self.git("show", revision + ":" + path).stdout == expected

    def disk(self):
        result = subprocess.check_output(["du", "-sB1", self.root])
        return {"git_allocated": int(result.split()[0])}

    def traffic(self):
        return {"http_body_bytes": 0, "http_requests": 0}


class GitBare(Git):
    """Optional control for agents capable of avoiding the checkout entirely."""

    def open(self, name, target, base, path):
        self.git("update-ref", "refs/heads/" + name, base, "")
        return self.git("show", f"{base}:{path}").stdout

    def save(self, name, base, path, content):
        ref = "refs/heads/" + name
        # fast-import applies only the changed paths to the existing tree.
        command = (f"commit {ref}\ncommitter Agent <a@example.invalid> 1234567891 +0000\n"
                   f"data {len(name)}\n{name}\nfrom {base}\n"
                   f"M 100644 inline {path}\ndata {len(content)}\n").encode()
        self.git("fast-import", "--quiet", data=command + content + b"\n\ndone\n")
        return self.rev(ref), blob_hash(content)
