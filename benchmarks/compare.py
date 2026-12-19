#!/usr/bin/env python3
"""Run the two local clients against the same deterministic files and assignments."""
import argparse
import concurrent.futures
import json
import math
from pathlib import Path
import shutil
import statistics
import sys
import tempfile
import threading
from time import perf_counter
import uuid

from git_worktrees import Git, GitBare


def summarize(values):
    return {"median_ms": round(statistics.median(values), 3),
            "p95_ms": round(sorted(values)[math.ceil(len(values) * 0.95) - 1], 3)}


def phase(workers, tasks, operation):
    """Synchronize starts. Report both elapsed time and per-operation latency."""
    gate = threading.Barrier(workers + 1, timeout=60)
    start = threading.Event()

    def warmup():
        gate.wait()
        start.wait()

    def timed(task):
        t = perf_counter()
        value = operation(task)
        return (perf_counter() - t) * 1000, value

    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        for _ in range(workers):
            pool.submit(warmup)
        gate.wait()
        futures = [pool.submit(timed, task) for task in tasks]
        t = perf_counter()
        start.set()
        samples = [f.result() for f in futures]
        elapsed = perf_counter() - t
    return {"elapsed_s": round(elapsed, 5),
            "ops_s": round(len(tasks) / elapsed, 2),
            **summarize([x[0] for x in samples])}, [x[1] for x in samples]


def path_for(index, agents):
    folder = f"component-{index % agents:03d}"
    if index < agents:
        return folder + "/src/item.txt"
    return folder + f"/data/item-{index:06d}.txt"


def difference(after, before):
    return {key: value - before[key] for key, value in after.items()}


def run_round(client, base, expected, bodies, paths, number, args):
    """Every writer starts from the same base. Several edit the same line."""
    target = f"round{number}"
    client.branch(target, base)
    jobs = []
    for index in range(args.agents):
        slot = 0 if index <= args.collisions else index
        path = path_for(slot, args.agents)
        name = f"{target}-agent{index}"
        jobs.append((name, path, name.encode().ljust(127, b"~") + b"\n"))

    def open_job(job):
        name, path, _ = job
        assert client.open(name, target, base, path) == bodies[paths[path]]

    def edit(job):
        name, path, content = job
        return client.save(name, base, path, content)

    def publish(pair):
        (name, path, _), (revision, _) = pair
        return client.submit(name, target, path, revision)

    initial = client.disk()
    before = client.traffic()
    opening, _ = phase(args.agents, jobs, open_job)
    opened = client.disk()
    saving, revisions = phase(args.agents, jobs, edit)
    submit_workers = args.submit_workers or args.agents
    submitting, outcomes = phase(submit_workers, list(zip(jobs, revisions)), publish)
    final = client.disk()
    traffic = difference(client.traffic(), before)

    # Independently verify all paths, untouched seed files, and successful and
    # rejected workspace revisions. Verification is outside the timed intervals.
    published = client.head(target)
    ancestors = client.ancestors(published)
    assert base in ancestors, "base missing from history"
    submitted = expected.copy()
    for (_, path, content), (revision, blob), (accepted, _) in zip(jobs, revisions, outcomes):
        client.verify(revision, path, content)
        assert (revision in ancestors) == accepted, f"bad merge ancestry for {revision}"
        if accepted:
            assert submitted[path] == expected[path], f"multiple winners for {path}"
            submitted[path] = blob
        else:
            assert path == path_for(0, args.agents), f"unexpected conflict on {path}"
    integrated = sum(success for success, _ in outcomes)
    assert integrated == args.agents - args.collisions
    if args.system == "flow":
        traffic["verified_replays"] = client.verify_replays(target, published)
        assert traffic["verified_replays"] == integrated
    assert client.tree(published) == submitted, "wrong integrated tree"
    assert client.tree(base) == expected, "historical revision changed"
    elapsed = opening["elapsed_s"] + saving["elapsed_s"] + submitting["elapsed_s"]
    return {"round": number, "open_and_read": opening, "save": saving,
            "submit": submitting, "phase_total_s": round(elapsed, 5),
            "integrated_per_s": round(integrated / elapsed, 2),
            "integrated": integrated, "conflicts": args.agents - integrated,
            "retries": sum(count for _, count in outcomes), **traffic,
            "allocated_open_delta_bytes": difference(opened, initial),
            "allocated_total_delta_bytes": difference(final, initial),
            "verified": True}


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("system", choices=["git", "git-bare", "flow"])
    ap.add_argument("--agents", type=int, default=10)
    ap.add_argument("--files", type=int, default=1_000)
    ap.add_argument("--collisions", type=int, help="extra writers sharing a path, default 10%%")
    ap.add_argument("--rounds", type=int, default=2)
    ap.add_argument("--upload-workers", type=int, default=8,
                    help="Flow seed upload concurrency, outside timed phases (1-32)")
    ap.add_argument("--submit-workers", type=int, default=1,
                    help="1 = integration queue, 0 = simultaneous submissions by all agents")
    ap.add_argument("--temp-dir", type=Path, help="parent of the temporary Git fixture")
    ap.add_argument("--out", type=Path, help="results JSON file")
    args = ap.parse_args()
    if not __debug__:
        ap.error("Validation requires Python without -O")
    if not 1 <= args.upload_workers <= 32:
        ap.error("require 1 to 32 concurrent uploads")
    if args.collisions is None:
        args.collisions = args.agents // 10
    if not (0 <= args.collisions < args.agents <= args.files and args.rounds > 0
            and 0 <= args.submit_workers <= args.agents):
        ap.error("require 0 <= collisions < agents <= files and positive rounds")
    bodies = [f"seed {i}".encode().ljust(127, b".") + b"\n"
              for i in range(min(1_000, args.files))]
    paths = {path_for(i, args.agents): i % len(bodies) for i in range(args.files)}
    assert len(paths) == args.files
    results = {"system": args.system, "files": args.files, "agents": args.agents,
               "submit_workers": args.submit_workers or args.agents,
               "unique_seed_blobs": len(bodies), "rounds": []}
    with tempfile.TemporaryDirectory(prefix="flowbench-", dir=args.temp_dir) as root:
        if args.system != "flow":
            if not shutil.which("git"):
                ap.error("install Git to run the comparison")
            backend = Git if args.system == "git" else GitBare
            client = backend(Path(root).resolve())
            results["version"] = client.git("--version").stdout.decode().strip()
        else:
            from flow_api import Flow
            repo = "bench-" + uuid.uuid4().hex
            print(f"Using new repository {repo}", file=sys.stderr, flush=True)
            client = Flow(repo, args.upload_workers)
            results["repo"] = repo
        t = perf_counter()
        base, hashes = client.seed(paths, bodies)
        results["seed_s"] = round(perf_counter() - t, 4)
        if args.system == "flow":
            results["seed_upload_workers"] = args.upload_workers
            results["seed_upload_s"] = client.upload_s
        results["seed_disk_bytes"] = client.disk()
        print(f"Seeded {len(paths)} files in {results['seed_s']}s", file=sys.stderr, flush=True)
        expected = {path: hashes[idx] for path, idx in paths.items()}
        for n in range(1, args.rounds + 1):
            result = run_round(client, base, expected, bodies, paths, n, args)
            results["rounds"].append(result)
            print(f"Round {n} verified in {result['phase_total_s']}s (timed phases)",
                  file=sys.stderr, flush=True)
    report = json.dumps(results, indent=2) + "\n"
    if args.out:
        args.out.write_text(report)
    else:
        print(report, end="")


if __name__ == "__main__":
    main()
