#!/usr/bin/env python3
"""Compare full working copies with local commands, no server or credentials."""
import argparse
import json
import math
import os
from pathlib import Path
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time


def fixture(files):
    data = {}
    for i in range(files - 1):
        path = f"component-{i // 100:04}/file-{i:06}.txt"
        data[path] = (path.encode() + b"\n").ljust(511, b"x") + b"\n"
    data["assets/v0.bin"] = random.Random(42).randbytes(65536)
    return data


def disk(path):
    packs = "objects/pack/*.pack" if path.name == ".git" else "*packs/*.pack"
    return {
        "allocated_bytes": int(subprocess.check_output(["du", "-sB1", path]).split()[0]),
        "apparent_bytes": int(subprocess.check_output(["du", "-sb", path]).split()[0]),
        "pack_files": len(list(path.glob(packs))),
    }


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


class Driver:
    def __init__(self, root, name, executable):
        self.name = name
        self.git = name == "git"
        self.path = root / name
        self.path.mkdir()
        self.binary = executable
        self.meta = self.path / (".git" if self.git else ".flow")
        self.env = {"PATH": os.defpath, "HOME": str(root), "LC_ALL": "C",
                    "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1",
                    "GIT_AUTHOR_NAME": "Test", "GIT_AUTHOR_EMAIL": "test@example.invalid",
                    "GIT_COMMITTER_NAME": "Test", "GIT_COMMITTER_EMAIL": "test@example.invalid"}
        if self.git:
            # Keep Git's automatic packing threshold, but wait for any
            # packing before timing the next command and measuring storage.
            self.env.update(GIT_CONFIG_COUNT="2", GIT_CONFIG_KEY_0="gc.autoDetach",
                            GIT_CONFIG_VALUE_0="false", GIT_CONFIG_KEY_1="maintenance.autoDetach",
                            GIT_CONFIG_VALUE_1="false")
        self.times = {}
        self.sizes = {}

    def command(self, *args, measure=None):
        start = time.perf_counter_ns()
        proc = subprocess.run([self.binary, *args], cwd=self.path, env=self.env,
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
        elapsed = round((time.perf_counter_ns() - start) / 1e6, 3)
        check(proc.returncode == 0, f"{self.name} {args}: {proc.stderr[:500]!r}")
        if measure:
            self.times.setdefault(measure, []).append(elapsed)
        return proc.stdout

    def populate(self, data):
        for path, body in data.items():
            p = self.path / path
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(body)

    def save(self, message, tag, tracked_only):
        if not self.git:
            self.command("save", message, measure=tag)
        elif tracked_only:
            self.command("commit", "-qam", message, measure=tag)
        else:
            self.command("add", "-A", measure=tag + "_add")
            self.command("commit", "-qm", message, measure=tag + "_commit")
            total = self.times[tag + "_add"][-1] + self.times[tag + "_commit"][-1]
            self.times.setdefault(tag, []).append(round(total, 3))

    def status(self, path=None, first=False, timed=True):
        args = ("status", "--porcelain") if self.git else ("status",)
        tag = "first_status" if first else "dirty_status" if path else "clean_status"
        out = self.command(*args, measure=tag if timed else None)
        if path:
            check(path.encode() in out, f"{self.name} missed {path}")
        else:
            check(not out if self.git else b"No local edits." in out,
                  f"{self.name} unexpectedly dirty")

    def initialize(self):
        args = ("init", "-q", "-b", "main") if self.git else ("init",)
        self.command(*args, measure="init")
        self.save("Seed", "import", tracked_only=False)
        self.status(first=True)
        self.sizes["after_import"] = disk(self.meta)

    def edit(self, path, data, message):
        (self.path / path).write_bytes(data)
        self.status(path)
        diff = self.command("diff", measure="diff")
        check(path.encode() in diff and message.encode() in diff,
              f"{self.name} did not show the expected diff")
        self.save(message, "save", tracked_only=True)
        self.status()
        args = ("log", "--oneline", "-100") if self.git else ("history",)
        history = self.command(*args, measure="history")
        check(message.encode() in history, f"{self.name} missed {message}")
        steps = ("dirty_status", "diff", "save", "clean_status", "history")
        elapsed = sum(self.times[key][-1] for key in steps)
        self.times.setdefault("text_cycle", []).append(round(elapsed, 3))

    def read_history(self, count):
        if self.git:
            lines = self.command("log", "--format=%H%x09%s").decode().splitlines()
            return {msg: rev for rev, msg in (line.split("\t", 1) for line in lines)}
        value = self.command("--json", "history", "--limit", str(count + 1))
        return {c["message"]: c["id"] for c in json.loads(value)}

    def verify_tree(self, expected):
        actual = {p.relative_to(self.path).as_posix(): p.read_bytes()
                  for top in self.path.iterdir() if top != self.meta
                  for p in (top.rglob("*") if top.is_dir() else [top]) if p.is_file()}
        check(actual == expected, f"{self.name} working copy differs from expected tree")

    def verify_revisions(self, expected, revisions):
        self.status(timed=False)
        self.verify_tree(expected)
        history = self.read_history(len(revisions))
        check(len(set(history.values())) == len(history), f"{self.name} duplicate revision")
        for message, (path, content) in revisions.items():
            rev = history[message]
            args = (f"{rev}:{path}",) if self.git else (rev, path)
            check(self.command("show", *args) == content,
                  f"{self.name} wrong historical bytes at {message} {path}")
        return history

    def verify(self, expected, original, revisions, pack):
        self.sizes["final"] = disk(self.meta)
        history = self.verify_revisions(expected, revisions)
        if pack:
            # Keep manual maintenance separate from automatic packing during
            # normal saves, which remains part of the save measurement.
            args = ("gc", "--quiet") if self.git else ("pack",)
            self.sizes["before_pack"] = disk(self.meta)
            self.command(*args, measure="manual_pack")
            self.sizes["after_pack"] = disk(self.meta)
            args = ("fsck", "--full") if self.git else ("doctor",)
            self.command(*args)
            check(self.verify_revisions(expected, revisions) == history,
                  f"{self.name} history changed during packing")
        if self.git:
            tracked = self.command("ls-tree", "-r", "--name-only", "HEAD").decode().splitlines()
            check(set(tracked) == set(expected), "Git tracking mismatch")
            self.command("restore", "--source", history["Seed"], "--worktree", "--", ".")
        else:
            check(not (self.path / ".git").exists(), "Flow created Git state")
            self.command("restore", history["Seed"])
        # Check every restored byte, including paths touched only during import.
        self.verify_tree(original)


def summarize(samples):
    values = sorted(samples)
    return {"samples": len(values), "p50_ms": round(statistics.median(values), 3),
            "p95_ms": values[math.ceil(0.95 * len(values)) - 1]}


def trial(drivers, data, edits, pack):
    expected = data.copy()
    for driver in drivers:
        driver.populate(data)
    for driver in drivers:
        driver.initialize()
    revisions = {"Seed": ("assets/v0.bin", data["assets/v0.bin"])}
    text = list(data)[:-1]
    for i in range(edits):
        message = f"Edit {i:05}"
        path = text[(i * 137) % len(text)]
        content = (message.encode() + b"\n").ljust(511, b"y") + b"\n"
        revisions[message] = path, content
        expected[path] = content
        for driver in drivers if i % 2 == 0 else reversed(drivers):
            driver.edit(path, content, message)

    # Compare mixed saves using Git's add -A + commit for new/deleted files.
    binary = "assets/v0.bin"
    for i in range(1, edits + 1):
        message = f"Replace {i:05}"
        new = f"assets/v{i}.bin"
        content = random.Random(42 + i).randbytes(65536)
        revisions[message] = new, content
        del expected[binary]
        expected[new] = content
        for driver in drivers if i % 2 == 0 else reversed(drivers):
            (driver.path / binary).unlink()
            (driver.path / new).write_bytes(content)
            driver.save(message, "mixed_save", tracked_only=False)
        binary = new

    for driver in drivers:
        driver.verify(expected, data, revisions, pack)
    return {d.name: {"samples_ms": d.times, "metadata": d.sizes} for d in drivers}


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--files", type=int, default=1000)
    ap.add_argument("--edits", type=int, default=20)
    ap.add_argument("--trials", type=int, default=2)
    ap.add_argument("--temp-dir", type=Path)
    ap.add_argument("--out", type=Path)
    ap.add_argument("--system", choices=["git", "flow", "both"], default="both")
    ap.add_argument("--pack", action="store_true",
                    help="also time flow pack and git gc after normal saves and verify integrity")
    args = ap.parse_args()
    if args.files < 2 or not 1 <= args.edits <= 1000 or args.trials < 1:
        ap.error("require >=2 files, 1–1000 edits and >=1 trial")
    binaries = {"git": "git", "flow": os.getenv("FLOW_BIN", "flow")}
    if args.system != "both":
        binaries = {args.system: binaries[args.system]}
    for name, binary in binaries.items():
        found = shutil.which(binary)
        if not found:
            ap.error(f"executable {binary!r} not found")
        binaries[name] = Path(found).resolve()
    data = fixture(args.files)
    results = {"files": args.files, "edits_per_kind": args.edits, "trials": [],
               "input_bytes": sum(map(len, data.values())), "summary": {}}
    for i in range(args.trials):
        with tempfile.TemporaryDirectory(prefix="flow-offline-", dir=args.temp_dir) as directory:
            drivers = [Driver(Path(directory).resolve(), k, v) for k, v in binaries.items()]
            if i % 2:
                drivers.reverse()
            for d in drivers:
                results[d.name] = d.command("--version").decode().strip()
            report = trial(drivers, data, args.edits, args.pack)
            results["trials"].append(report)
            for name, stats in report.items():
                times = stats["samples_ms"]
                print(f"Trial {i+1} {name} import {times['import'][0]} ms, "
                      f"median save {statistics.median(times['save']):.3f} ms",
                      file=sys.stderr, flush=True)
    for name in binaries:
        summary = {}
        for key in results["trials"][0][name]["samples_ms"]:
            values = [x for row in results["trials"] for x in row[name]["samples_ms"][key]]
            summary[key] = summarize(values)
        results["summary"][name] = summary
    results["verified"] = True
    text = json.dumps(results, indent=2) + "\n"
    if args.out:
        args.out.write_text(text)
    else:
        print(text, end="")


if __name__ == "__main__":
    main()
