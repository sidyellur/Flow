#!/usr/bin/env python3
"""Measure server fast-forward submissions and a bounded history query by depth."""
import argparse
import json
from pathlib import Path
import sys
from time import perf_counter_ns
import uuid

from compare import summarize
from flow_api import Flow


def run(depths, window, limit):
    repo = "history-" + uuid.uuid4().hex
    print("Using new repository " + repo, file=sys.stderr, flush=True)
    api = Flow(repo)
    api.call("/workspaces", {"name": "chain", "branch": "main"})
    versions = [b"even\n", b"odd\n"]
    hashes = [api.call("/blobs", value)["hash"] for value in versions]
    revisions = [api.initial]
    results = []
    for depth in depths:
        samples = {"submit": [], "history": []}
        for n in range(len(revisions), depth + 1):
            previous = revisions[-1]
            patch = {"file.txt": hashes[n % 2]}
            head = api.post_change("chain", previous, patch, f"save-{n}")
            request = {"workspace": "chain", "target": "main",
                       "expected_head": head, "expected_target": previous, "key": f"submit-{n}"}
            start = perf_counter_ns()
            outcome = api.call("/submissions", request)
            submit_ms = (perf_counter_ns() - start) / 1e6
            assert outcome["status"] == "integrated" and outcome["head"] == head
            revisions.append(head)
            if n <= depth - window:
                continue
            samples["submit"].append(round(submit_ms, 4))
            endpoint = f"/history?at={head}&limit={limit}"
            start = perf_counter_ns()
            history = api.call(endpoint)
            samples["history"].append(round((perf_counter_ns() - start) / 1e6, 4))
            assert [row["id"] for row in history] == revisions[-limit:][::-1]
            for index, row in enumerate(history):
                pos = n - index
                assert row["parents"] == ([revisions[pos - 1]] if pos else [])
        assert api.head("main") == revisions[-1]
        api.verify(revisions[-1], "file.txt", versions[depth % 2])
        summary = {k: summarize(v) for k, v in samples.items()}
        print(f"{depth} saves: {summary}", file=sys.stderr, flush=True)
        results.append({"saves": depth, "summary": summary, "samples_ms": samples})
    return {"repo": repo, "window": window, "history_limit": limit, "verified": True,
            "results": results}


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--depths", nargs="+", type=int, default=[100, 1000, 2000])
    ap.add_argument("--window", type=int, default=100, help="samples ending at each depth")
    ap.add_argument("--limit", type=int, default=20, help="history entries to request")
    ap.add_argument("--out", type=Path)
    args = ap.parse_args()
    if not __debug__ or args.window < 1 or not 1 <= args.limit <= 10000:
        ap.error("Require assertions enabled, positive window and limit between 1 and 10000")
    if any(b - a < args.window for a, b in zip([0] + args.depths, args.depths)):
        ap.error("Depths must increase by at least the window size, starting from zero")
    report = json.dumps(run(args.depths, args.window, args.limit), indent=2) + "\n"
    if args.out:
        args.out.write_text(report)
    else:
        print(report, end="")
