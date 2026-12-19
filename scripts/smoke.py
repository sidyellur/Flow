"""Check a clean Flow deployment and optionally verify it after a restore."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import uuid


binary = os.environ.get("FLOW_BIN", "flow")
if os.path.dirname(binary):
    binary = os.path.abspath(binary)


def flow(cwd, *args):
    return subprocess.check_output([binary, *args], cwd=cwd, timeout=30)


def seed(base):
    repo = f"smoke-{uuid.uuid4().hex[:12]}"
    flow(base, "init", repo)
    workspace = base / repo
    flow(workspace, "start", "First draft")
    (workspace / "sample.bin").write_bytes(bytes(range(256)))
    flow(workspace, "status")
    draft = json.loads(flow(workspace, "--json", "save", "Archive binary sample"))
    (workspace / "sample.bin").unlink()
    (workspace / "notes.txt").write_text("Flow workspace test\n")
    flow(workspace, "save", "Replace the sample with notes")
    result = json.loads(flow(workspace, "--json", "submit"))
    if result["status"] != "integrated":
        raise RuntimeError("Unexpected review policy in fresh deployment")
    return {"repo": repo, "head": result["head"], "draft": draft["id"]}


def verify(base, expected):
    opened = json.loads(flow(base, "--json", "open", expected["repo"], "second"))
    if opened["head"] != expected["head"]:
        raise RuntimeError("Branch head changed")
    checkout = base / "second"
    if (checkout / "notes.txt").read_bytes() != b"Flow workspace test\n":
        raise RuntimeError("Fresh checkout does not match submitted text")
    if (checkout / "sample.bin").exists():
        raise RuntimeError("Deleted file is present")
    if flow(checkout, "show", expected["draft"], "sample.bin") != bytes(range(256)):
        raise RuntimeError("Historical binary content changed")
    print(f"Verified branch head, current checkout and historical bytes in {expected['repo']}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--record", type=Path, help="record expected revision IDs in a new file")
    mode.add_argument("--verify", type=Path, help="verify a restored deployment using recorded IDs")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        expected = json.loads(args.verify.read_text()) if args.verify else seed(base)
        verify(base, expected)
        if args.record:
            with args.record.open("x") as f:
                json.dump(expected, f)


if __name__ == "__main__":
    main()
