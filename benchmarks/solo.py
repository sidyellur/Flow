"""Compare two one-developer workflows. Use an isolated, local test server only.

Creates a unique Flow repository and retains it for inspection. Uses only
synthetic data. Git uses a temporary directory and a new local bare remote.
Requires Python 3.10+, Git, a Flow server and FLOW_TOKEN. Optional FLOW_BIN.
"""
import argparse
import json
import math
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import tempfile
import time
import uuid
from urllib.parse import urlsplit


def command(directory, *args):
    env = os.environ.copy()
    if args[0] == "git":
        env.pop("FLOW_TOKEN", None)
        env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                   GIT_AUTHOR_NAME="Developer", GIT_AUTHOR_EMAIL="pilot@example.org",
                   GIT_COMMITTER_NAME="Developer", GIT_COMMITTER_EMAIL="pilot@example.org")
    return subprocess.check_output(args, cwd=directory, env=env, timeout=180)


def elapsed(directory, *args):
    start = time.perf_counter_ns()
    output = command(directory, *args)
    return round((time.perf_counter_ns() - start) / 1e6, 3), output


def run(root, count, edits, binary):
    repo = "pilot-" + uuid.uuid4().hex
    git_dir = root / "git"
    flow_dir = root / "flow"
    remote = root / "bare"
    command(root, "git", "init", "--bare", "--quiet", "-b", "main", remote)
    command(root, "git", "init", "--quiet", "-b", "main", git_dir)
    command(git_dir, "git", "remote", "add", "origin", remote)
    command(root, binary, "init", repo, "flow")

    paths = [f"area-{i % 20}/data-{i}.txt" for i in range(count)]
    expected = {path: (path + "\n").encode().ljust(512, b"x") for path in paths}
    for directory in (git_dir, flow_dir):
        for path, body in expected.items():
            file = directory / path
            file.parent.mkdir(exist_ok=True)
            file.write_bytes(body)
    command(git_dir, "git", "add", ".")
    command(git_dir, "git", "commit", "--quiet", "-m", "Seed")
    command(git_dir, "git", "push", "--quiet", "origin", "main")
    command(flow_dir, binary, "save", "Seed")
    command(flow_dir, binary, "submit")
    samples = {"git": [], "flow": []}
    for i in range(edits):
        path = paths[(i * 31) % count]
        expected[path] = f"Edit {i}\n".encode().ljust(512, b"y")
        for system in (["git", "flow"] if i % 2 == 0 else ["flow", "git"]):
            directory = root / system
            (directory / path).write_bytes(expected[path])
            if system == "git":
                status, changes = elapsed(git_dir, "git", "status", "--porcelain")
                save, _ = elapsed(git_dir, "git", "commit", "--quiet", "-am", f"Edit {i}")
                publish, _ = elapsed(git_dir, "git", "push", "--quiet", "origin", "main")
                stored = command(remote, "git", "show", "main:" + path)
            else:
                status, changes = elapsed(flow_dir, binary, "status")
                save, _ = elapsed(flow_dir, binary, "save", f"Edit {i}")
                publish, result = elapsed(flow_dir, binary, "submit", "--json")
                outcome = json.loads(result)
                if outcome["status"] != "integrated":
                    raise RuntimeError(outcome)
                stored = command(flow_dir, binary, "show", outcome["head"], path)
            if path.encode() not in changes or stored != expected[path]:
                raise RuntimeError(f"{system} incorrect edit at {path}")
            samples[system].append(dict(status=status, save=save, publish=publish,
                                        total=round(status + save + publish, 3)))
    command(root, "git", "clone", "--quiet", remote, "git-check")
    command(root, binary, "open", repo, "flow-check")
    for system in samples:
        directory = root / (system + "-check")
        tree = {p.relative_to(directory).as_posix(): p.read_bytes()
                for p in directory.rglob("*") if p.is_file()
                and p.relative_to(directory).parts[0] not in (".git", ".flow")}
        if tree != expected:
            raise RuntimeError(f"{system} final manifest mismatch")
    summary = {}
    for system, rows in samples.items():
        summary[system] = {}
        for key in rows[0]:
            values = sorted(row[key] for row in rows)
            summary[system][key] = {"median_ms": round(statistics.median(values), 3),
                                    "p95_ms": values[math.ceil(len(values) * .95) - 1]}
    return {"repo": repo, "files": count, "edits": edits, "verified": True,
            "git": command(root, "git", "--version").decode().strip(),
            "flow": command(root, binary, "--version").decode().strip(),
            "summary": summary, "samples_ms": samples}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--files", type=int, default=1000)
    parser.add_argument("--edits", type=int, default=30)
    args = parser.parse_args()
    if min(args.files, args.edits) < 1:
        parser.error("provide positive counts")
    url = urlsplit(os.environ.get("FLOW_URL", "http://127.0.0.1:3000"))
    if url.hostname not in ("localhost", "127.0.0.1", "::1") or not os.getenv("FLOW_TOKEN"):
        parser.error("select a disposable loopback server with FLOW_URL and FLOW_TOKEN")
    binary = shutil.which(os.environ.get("FLOW_BIN", "flow"))
    if not binary:
        parser.error("install Flow or set FLOW_BIN")
    with tempfile.TemporaryDirectory() as temp:
        print(json.dumps(run(Path(temp), args.files, args.edits, Path(binary).resolve()), indent=2))
