#!/usr/bin/env python3
"""Independent Flow capacity probes outside the timed comparison."""
import argparse
import json
import random
import sys
import time
import uuid
from pathlib import Path

from compare import difference, phase, summarize
from flow_api import Flow


def run(history, workspace_count, binary_size):
    repo = "scale-" + uuid.uuid4().hex
    print("Using new repository " + repo, file=sys.stderr, flush=True)
    api = Flow(repo)
    api.call("/workspaces", {"name": "chain", "branch": "main"})
    start = api.disk()
    samples = {}
    head = api.initial
    pool = [api.call("/blobs", f"version {i}\n".encode())["hash"] for i in range(256)]
    times = []
    for revision in range(1, history + 1):
        # Rotate across a shared content pool. Disjoint odd/even slots force
        # all ten files to change each time without 100,000 extra uploads.
        patch = {f"doc{j}.txt": pool[128 * (revision % 2) + (revision // j % 128)]
                 for j in range(1, 11)}
        t = time.perf_counter()
        head = api.post_change("chain", head, patch, f"edit-{revision}")
        times.append(1000 * (time.perf_counter() - t))
        if revision in (1, (history + 1) // 2, history):
            samples[head] = patch
        if revision % 1000 == 0:
            print(f"Saved {revision} revisions", file=sys.stderr, flush=True)
    assert len(samples) == min(3, history)
    for old, tree in samples.items():
        assert api.tree(old) == tree
    after_history = api.disk()

    data = random.Random(42).randbytes(binary_size)
    t = time.perf_counter()
    binary_head, digest = api.save("chain", head, "large.bin", data)
    save_s = time.perf_counter() - t
    t = time.perf_counter()
    api.verify(binary_head, "large.bin", data)
    read_s = time.perf_counter() - t
    assert api.tree(binary_head) == dict(samples[head], **{"large.bin": digest})
    assert "large.bin" not in api.tree(head)
    before_open = api.disk()

    def create(i):
        name = f"agent-{i}"
        workspace = api.call("/workspaces", {"name": name, "branch": "main",
                                              "at": binary_head})
        assert workspace["name"] == name and workspace["head"] == binary_head

    create_stats, _ = phase(min(100, workspace_count), range(workspace_count), create)
    after_open = api.disk()
    listed = api.call("/workspaces")
    assert len(listed) == workspace_count + 1
    assert all(w["head"] == binary_head for w in listed)
    if "objects_allocated" in before_open:
        assert before_open["objects_allocated"] == after_open["objects_allocated"]
    return {"repo": repo, "verified": True, "changesets": history, "file_edits": history * 10,
            "sequential_saves": {**summarize(times), "total_s": round(sum(times)/1000, 4)},
            "history_growth_bytes": difference(after_history, start),
            "binary_bytes": binary_size, "binary_save_s": round(save_s, 4),
            "binary_read_verify_s": round(read_s, 4),
            "binary_growth_bytes": difference(before_open, after_history),
            "workspaces_created": workspace_count, "workspace_creation": create_stats,
            "workspace_growth_bytes": difference(after_open, before_open)}


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--history", type=int, default=10_000)
    ap.add_argument("--workspaces", type=int, default=1_000)
    ap.add_argument("--mib", type=int, default=100)
    ap.add_argument("--out", type=Path)
    args = ap.parse_args()
    if not __debug__ or min(args.history, args.workspaces, args.mib) <= 0:
        ap.error("Positive arguments and Python without -O required")
    stats = run(args.history, args.workspaces, args.mib * 1024**2)
    report = json.dumps(stats, indent=2) + "\n"
    if args.out:
        args.out.write_text(report)
    else:
        print(report, end="")
