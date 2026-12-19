#!/usr/bin/env python3
"""Validate a hybrid benchmark matrix and print paired measurements as CSV."""
import argparse
import csv
import json
from math import isclose
from pathlib import Path
import sys


def load(directory, system, agents, workload):
    path = directory / f"{system}-{agents}-{workload}.json"
    record = json.loads(path.read_text())
    contested = workload == "contested"
    conflicts = agents // 10 - 5 if contested else 0
    expected = dict(system=system, agents=agents, owners=10, verified_agents=agents,
                    integrated=agents - conflicts, conflicts=conflicts,
                    hot_files=5 if contested else 0)
    for key, value in expected.items():
        if record[key] != value:
            raise ValueError(f"{path}: expected {key}={value}")
    seconds = sum(record[phase]["wall_s"] for phase in ("save", "replicate", "integrate"))
    if not isclose(seconds, record["total_s"], abs_tol=.000002):
        raise ValueError(f"{path}: inconsistent initial timings")
    if contested:
        recovery = record["recovery"]
        attempts = recovery["attempts_by_rejected_agent"]
        if (recovery["recovered"] != conflicts or len(attempts) != conflicts
                or any(n < 2 for n in attempts.values())
                or not isclose(seconds + recovery["wall_s"], record["resolved_total_s"],
                               abs_tol=.000003)):
            raise ValueError(f"{path}: incomplete conflict recovery")
        seconds = record["resolved_total_s"]
    for burst in ("activity", "activity_hot"):
        if burst in record and record[burst].get("verified_actors") != agents:
            raise ValueError(f"{path}: unverified {burst}")
    return record, seconds


def report(directory):
    for workload in ("clean", "contested"):
        for count in (100, 250, 500, 1000):
            flow, f = load(directory, "flow", count, workload)
            git, g = load(directory, "git", count, workload)
            for key in ("workers", "bytes_per_agent"):
                if flow[key] != git[key]:
                    raise ValueError(f"Mismatch for {count} agents on {key}")
            row = dict(workload=workload, agents=count, workers=flow["workers"],
                       conflicts=flow["conflicts"], flow_s=round(f, 4), git_s=round(g, 4),
                       flow_time_saved_pct=round(100 * (1 - f / g), 2))
            for name, run in (("flow", flow), ("git", git)):
                for phase in ("open", "save", "replicate", "integrate"):
                    row[f"{name}_{phase}_s"] = run[phase]["wall_s"]
                recovery = run.get("recovery", {})
                row[f"{name}_recovery_s"] = recovery.get("wall_s", 0)
                row[f"{name}_recovery_pct"] = recovery.get("share_pct", 0)
                row[f"{name}_attempts"] = recovery.get("attempts_per_change", 1)
                for q in ("p50_ms", "p95_ms"):
                    row[f"{name}_rejection_to_land_{q}"] = recovery.get(
                        "rejection_to_integration", {}).get(q)
            yield row


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, nargs="?",
                        default=Path(__file__).parent / "results" / "hybrid")
    rows = list(report(parser.parse_args().directory))
    writer = csv.DictWriter(sys.stdout, fieldnames=rows[0])
    writer.writeheader()
    writer.writerows(rows)
