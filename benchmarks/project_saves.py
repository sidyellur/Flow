#!/usr/bin/env python3
"""Direct saves in fresh copies of Flow's 0.3 source tree on Linux."""
from contextlib import ExitStack
import io
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile

from offline import Driver, check, summarize
from watch_monitor import Monitor

SOURCE = "bc10008f8d2297d06976e45601431613d2731348"


def source_tree():
    data = {}
    executable = set()
    archive = subprocess.check_output(["git", "archive", "--format=tar", SOURCE])
    with tarfile.open(fileobj=io.BytesIO(archive)) as tree:
        for item in tree:
            if item.isdir():
                continue
            check(item.isfile() and not Path(item.name).is_absolute()
                  and ".." not in Path(item.name).parts, "unexpected source path")
            data[item.name] = tree.extractfile(item).read()
            if item.mode & 0o100:
                executable.add(item.name)
    return data, executable


def trial(root, binaries, data, executable, monitored, number):
    with ExitStack() as cleanup:
        drivers = [Driver(root, name, path) for name, path in binaries.items()]
        if number % 2:
            drivers.reverse()
        for d in drivers:
            d.populate(data)
            for path in executable:
                (d.path / path).chmod(0o755)
            if monitored:
                d.monitor = Monitor(d)
                cleanup.callback(d.monitor.stop)
            d.initialize()
        expected = data.copy()
        revisions = {"Seed": ("README.md", data["README.md"])}
        paths = [p for p in data if p.endswith((".rs", ".md", ".py"))]
        for i in range(40):
            path = paths[(i + 11 * number) % len(paths)]
            message = f"Change {i:02}"
            content = data[path] + f"\n{message}\n".encode()
            revisions[message] = path, content
            expected[path] = content
            replace = (i + number) % 2
            # Reverse the order within each write style as well as across trials.
            for d in drivers if (i // 2) % 2 == 0 else reversed(drivers):
                target = d.path / path
                if replace:
                    temp = target.with_suffix(".tmp")
                    check(not temp.exists(), "fixture temporary path is occupied")
                    temp.write_bytes(content)
                    temp.chmod(target.stat().st_mode & 0o777)
                    temp.replace(target)
                else:
                    target.write_bytes(content)
                d.save(message, "replace" if replace else "in_place", tracked_only=True)
        results = {}
        for d in drivers:
            results[d.name] = {k: d.times[k] for k in ("in_place", "replace")}
            if d.monitor:
                results[d.name]["monitor"] = d.monitor.finish()
        for d in drivers:
            d.verify(expected, data, revisions, pack=False)
        return results


def main():
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    data, executable = source_tree()
    binaries = {"git": "git", "flow": os.getenv("FLOW_BIN", "flow")}
    results = {"source": SOURCE, "files": len(data), "input_bytes": sum(map(len, data.values()))}
    for name, binary in binaries.items():
        binaries[name] = Path(shutil.which(binary)).resolve()
        results[name] = subprocess.check_output([binary, "--version"]).decode().strip()
    for number in range(4):
        for mode in (("off", "both") if number % 2 == 0 else ("both", "off")):
            with tempfile.TemporaryDirectory(prefix="source-") as directory:
                stats = trial(Path(directory), binaries, data, executable, mode == "both", number)
                results.setdefault(mode, []).append(stats)
    results["summary"] = {
        mode: {name: {k: summarize([x for r in results[mode] for x in r[name][k]])
                      for k in ("in_place", "replace")} for name in binaries}
        for mode in ("off", "both")
    }
    results["verified"] = True
    print(json.dumps(results, indent=2))


if __name__ == "__main__":
    main()
