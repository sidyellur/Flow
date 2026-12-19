# Filesystem monitoring for local edits

**At 10,000 files the faster text workflow depended on monitoring.** With both monitors off, Git finished a typical cycle in 60.2 ms and Flow 0.4.0 took 79.3 ms. With both on, Flow took 37.9 ms and Git took 47.2 ms. Flow's two status checks were faster. Git still had the faster diff and tracked save in this pairing.

These are single-developer CLI measurements on one Linux host. They cover scripted edits in synthetic working copies and Flow's own source tree. They do not measure concurrent writers, networked filesystems or build times. Small gaps, especially at 1,000 files, merit more trials.

## Paired results

Each cell shows **Flow / Git median milliseconds** from the same pairing. Links open the raw JSON. A text cycle checks dirty status, diffs, saves one tracked file, checks clean status and lists history. A direct save follows an edit without a preceding status or diff. The 0.3.0 baseline predates the direct-save phase.

| Files | Pairing | Text cycle | Save in cycle | Direct save | Binary replacement |
| ---: | --- | ---: | ---: | ---: | ---: |
| 1,000 | [0.3.0 default](results/monitor/v030-1000.json) | 28.2 / 23.6 | 13.4 / 9.4 | — | 14.6 / 15.1 |
| 1,000 | [0.4.0 default](results/monitor/off-1000.json) | 21.6 / 21.3 | 8.8 / 9.3 | 9.1 / 10.4 | 9.3 / 14.6 |
| 1,000 | [Flow monitor only](results/monitor/flow-1000.json) | 18.3 / 22.4 | 8.1 / 9.6 | 7.7 / 10.2 | 8.9 / 14.8 |
| 1,000 | [Both monitored](results/monitor/both-1000.json) | 17.5 / 18.8 | 7.5 / 7.5 | 7.2 / 9.0 | 8.4 / 12.4 |
| 10,000 | [0.3.0 default](results/monitor/v030-10000.json) | 90.0 / 61.2 | 34.4 / 19.2 | — | 33.1 / 35.2 |
| 10,000 | [0.4.0 default](results/monitor/off-10000.json) | 79.3 / 60.2 | 25.2 / 18.9 | 25.3 / 20.6 | 26.2 / 35.3 |
| 10,000 | [Flow monitor only](results/monitor/flow-10000.json) | 36.1 / 58.4 | 14.5 / 17.6 | 15.3 / 19.5 | 14.2 / 36.5 |
| 10,000 | [Both monitored](results/monitor/both-10000.json) | 37.9 / 47.2 | 15.1 / 14.6 | 15.6 / 17.7 | 14.1 / 26.8 |

Both default rows use ordinary Git. Flow 0.4.0 also changed how saves flush data to disk and prepare snapshot data. Comparing the default rows helps separate these changes from the additional effect of monitoring. The pairings ran at different times. For example, the default Git cycle at 10,000 files varied from 58.4 to 61.2 ms.

## With both monitors active

Each cell shows **median / p95 in milliseconds**. Each monitored Flow trial reported 120 fast scans and zero full scans during the timed edits. Each monitored Git trial showed an advancing token from a single built-in daemon.

| Operation | Flow 1k | Git 1k | Flow 10k | Git 10k |
| --- | ---: | ---: | ---: | ---: |
| Dirty status | 2.7 / 6.8 | 3.5 / 6.0 | 6.3 / 10.7 | 12.1 / 23.5 |
| Diff | 2.7 / 5.9 | 2.3 / 3.5 | 7.0 / 14.5 | 4.4 / 10.2 |
| Save in cycle | 7.5 / 18.4 | 7.5 / 17.2 | 15.1 / 22.7 | 14.6 / 23.4 |
| Clean status | 2.5 / 6.2 | 3.3 / 6.0 | 6.5 / 10.1 | 12.0 / 23.0 |
| History | 1.8 / 5.2 | 1.9 / 3.0 | 1.9 / 3.0 | 2.2 / 3.2 |
| **Text cycle** | 17.5 / 49.5 | 18.8 / 45.5 | 37.9 / 60.0 | 47.2 / 84.8 |
| Binary replacement | 8.4 / 13.0 | 12.4 / 14.6 | 14.1 / 16.7 | 26.8 / 32.1 |
| Direct save | 7.2 / 10.5 | 9.0 / 10.6 | 15.6 / 22.4 | 17.7 / 28.3 |

### Startup and shutdown

The monitor startup and first monitored status are separate from the steady-state results. These are medians in milliseconds with two trials per row.

| Files | Tool | Start | First monitored status | Stop | Direct save after stop |
| ---: | --- | ---: | ---: | ---: | ---: |
| 1,000 | Flow | 9.3 | 2.3 | 1.5 | 9.1 |
| 1,000 | Git | 9.0 | 9.5 | 51.7 | 9.9 |
| 10,000 | Flow | 74.0 | 6.0 | 3.7 | 35.9 |
| 10,000 | Git | 33.0 | 21.1 | 91.2 | 27.7 |

At 10,000 files, adding monitor startup, first status and the first actual edit cycle gave 113.6 ms for Flow and 99.3 ms for Git. Including all 20 cycles instead gave 883.0 ms and 1,153.0 ms respectively. These are medians of per-trial sums, excluding initialization, import and shutdown. Startup can outweigh the savings for a short session.

All saved edits, post-stop saves and restored trees passed verification. A [separate crash test](../tests/test_monitor_faults.py) killed a Flow worker, saved a change with the monitor unavailable, checked historical bytes, backed up and recovered the repository, then restarted the monitor and saved another change. It passed on the measured release binary.

## Direct saves on Flow's source tree

We also ran [a separate comparison](project_saves.py) on the 115 tracked files of Flow 0.3 (`bc10008`, 1,142,217 bytes). This uses real source files with scripted changes. Each tool starts from the same files and executable bits in a new local repository. The previous Git history is excluded.

Each trial edits 40 Rust, Python or Markdown files one at a time. Half the edits overwrite the file in place. The other half write a sibling temporary file and rename it over the original, as many editors do. Only `flow save` and `git commit -qam` are timed. There is no status or diff between writing the file and saving the change. Four fresh trials per configuration alternate tool order and which configuration runs first.

Each cell shows **median / p95 in milliseconds** over 80 saves. See the [raw observations](results/monitor/source.json).

| Monitors | Editor write | Flow | Git |
| --- | --- | ---: | ---: |
| Off | In place | 6.8 / 14.6 | 9.5 / 17.4 |
| Off | Replace | 6.8 / 11.2 | 9.7 / 15.6 |
| Both on | In place | 6.0 / 11.6 | 7.0 / 10.9 |
| Both on | Replace | 6.3 / 13.8 | 6.7 / 14.0 |

Flow had lower medians in this small project. For in-place edits with monitoring enabled, Git had the lower p95. Flow used 159 fast scans and one full scan during the 160 monitored saves. Both tools returned the expected bytes for every saved edit, the final tree and the restored original files.

## Synthetic checkout protocol

Each trial starts in two separate directories with identical files, a blank home and no server or credentials. Each tool initializes and records the tree before any monitor starts. The [original local comparison](OFFLINE.md) describes the file layout, CLI commands and Git maintenance settings. Both workloads have 512-byte text files and a single 64 KiB binary. The file count includes that binary.

For each size and configuration, the tools alternate who starts across two trials and who edits first within each trial. Each invocation runs a fresh CLI process. Wall time includes process startup and output capture. File generation, external edits and validation are untimed. Each repeated operation has 40 samples. A p95 is the nearest-rank percentile. Startup and shutdown each have only two observations. Fresh working copies can still benefit from the OS page cache.

1. Each of 20 same-length text edits runs dirty status, diff, save, clean status and history. One **text cycle** sums the five commands for that edit before taking percentiles.
2. Each of 20 binary replacements deletes one version and creates a new one under another name. Flow runs `save`. Git runs `add -A` and `commit -qm`.
3. With `--direct`, each of 20 more text edits goes straight to `flow save` or `git commit -qam`. Neither tool gets an intervening status or diff. This phase follows the two original phases so earlier results remain comparable.
4. Each monitored trial stops the workers it started, confirms exit and records one more direct edit. Validation reads each saved edit back by revision, compares every final working file, restores the seed revision and compares every original file byte for byte.

The driver checks Flow's worker PID and scan counters. Git runs with `core.fsmonitor=true` in its command environment after `git fsmonitor--daemon start`. Untimed trace probes check that Git read the built-in fsmonitor extension, refreshed it and advanced the same daemon's token across edits. The driver fails if those checks are inconclusive. Cleanup runs on normal completion, exceptions, Ctrl+C and SIGTERM.

We tested on Debian 13 with an AMD EPYC 9V74, a four-CPU quota, overlay storage, Python 3.12.14 and Git 2.56.1. The 0.3.0 binary matched the shipped Linux package byte for byte. The 0.4.0 CLI was built from `eb65023` with SHA-256 `3c301311fd711fbd447245857f85d56255a0f587af69be51c11289b8d2e3ad4f`.

## Reproduce

The monitored pair needs Linux with Unix sockets, filesystem notifications, Python with pidfd support and a Git build that includes the built-in daemon. Check `git --version --build-options`. The driver expects the trace format used by Git 2.56.1. Use a short temporary path outside any Flow checkout so local socket names fit.

Run from the repository root. Set `TMPDIR` to select a filesystem. The first pair reproduces the previous release with the current driver. The others use the 0.4 CLI. The source comparison needs the original 0.3 commit in your local Git history.

```bash
set -eu
scratch=$(mktemp -d)
export CARGO_TARGET_DIR="$scratch/target"
export FLOW_BIN="$CARGO_TARGET_DIR/release/flow"

run_pair() {
    name=$1
    shift
    for n in 1000 10000; do
        python3 benchmarks/offline.py --files "$n" --trials 2 --edits 20 \
            --temp-dir "$scratch" --out "$scratch/$name-$n.json" "$@"
    done
}

git worktree add -q --detach "$scratch/old" bc10008
cargo build --locked --release -p flow-cli --manifest-path "$scratch/old/Cargo.toml"
run_pair v030
git worktree remove "$scratch/old"

git worktree add -q --detach "$scratch/new" eb65023
cargo build --locked --release -p flow-cli --manifest-path "$scratch/new/Cargo.toml"
run_pair off --direct
run_pair both --direct --monitor both
run_pair flow --direct --monitor flow
TMPDIR="$scratch" python3 benchmarks/project_saves.py > "$scratch/source.json"
python3 -m unittest discover -s tests -p test_monitor_faults.py -k killed_daemon
git worktree remove "$scratch/new"
printf 'Results in %s\n' "$scratch"
```
