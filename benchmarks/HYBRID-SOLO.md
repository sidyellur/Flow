# Everyday saves and history in Flow 0.5.0

The strongest local result was replacing one binary with another in a 10,000-file project. Median time was 16.08 ms in Flow and 28.79 ms in Git. For a tracked edit with both monitors active, direct save medians were close. After a status and diff, Git saved the tracked change faster. The [team benchmark](HYBRID.md) measures the separate costs of replication and integration.

## Direct saves on a 115-file source tree

All times are milliseconds, median / p95. Each cell covers 80 saves in four fresh checkouts. Edits alternate between writing in place and replacing the file via rename. Both tools run locally without a preceding status or diff. Each timed command includes process startup. The [source benchmark](project_saves.py) uses commit `bc10008f8d2297d06976e45601431613d2731348` to keep the input fixed across versions. See [raw results](results/hybrid/solo-source.json).

| Monitoring | Edit | Flow | Git |
| --- | --- | ---: | ---: |
| Off | In place | 8.71 / 14.58 | 10.80 / 17.50 |
| Off | Replace | 8.46 / 13.94 | 10.57 / 15.20 |
| Both | In place | 8.45 / 16.70 | 8.68 / 12.86 |
| Both | Replace | 8.30 / 14.47 | 9.06 / 17.64 |

## 10,000 files with both monitors active

The [offline driver](offline.py) alternates tool order between two fresh checkouts and records 20 edits per type in each. The table gives milliseconds, median / p95 across 40 samples. A tracked edit uses `flow save` or `git commit -am`. A mixed save removes the prior binary and adds a 64 KiB replacement at a new path. Git uses `git add -A` and `git commit` for that workload. The full cycle sums dirty status, diff, save, clean status and recent history. See [raw results](results/hybrid/solo-10000.json).

| Operation | Flow | Git |
| --- | ---: | ---: |
| Direct tracked save | 16.17 / 22.95 | 16.55 / 41.54 |
| Tracked save after status and diff | 15.78 / 25.14 | 14.90 / 21.32 |
| Mixed save | 16.08 / 23.12 | 28.79 / 48.45 |
| Diff | 7.60 / 14.67 | 4.40 / 6.39 |
| Clean status | 7.28 / 11.34 | 11.81 / 17.25 |
| Full cycle | 40.80 / 56.79 | 46.61 / 64.47 |

## Shared history

The [depth test](history.py) creates a fresh server repository and checks first-parent history and exact file contents through 2,000 sequential fast-forward submissions. This is a Flow regression check for [history depth](HISTORY.md). The median / p95 in milliseconds covers the last 100 requests at each depth. See [raw results](results/hybrid/history.json).

| Depth | Submit | Read last 20 |
| ---: | ---: | ---: |
| 100 | 3.93 / 10.93 | 1.17 / 2.77 |
| 1,000 | 2.83 / 3.70 | 0.89 / 1.32 |
| 2,000 | 3.14 / 4.92 | 0.99 / 1.64 |

## Reproduce

Run from a full source clone on Linux with filesystem monitoring supported in both tools. Set `TMPDIR` to a local directory with enough space. For the final command use a running disposable release server and its `FLOW_URL` and `FLOW_TOKEN`. It creates a persistent benchmark repository.

```sh
cargo build --locked --release -p flow-cli
export FLOW_BIN="$PWD/target/release/flow"
python3 benchmarks/project_saves.py > solo-source.json
python3 benchmarks/offline.py --files 10000 --trials 2 --edits 20 --direct \
  --monitor both --temp-dir "$TMPDIR" --out solo-10000.json
python3 benchmarks/history.py --out history.json
```

These runs used Flow 0.5.0 release binaries, Git 2.56.1, Linux x86-64, a four-CPU quota and local overlay storage. The local tests exercise ordinary offline repositories with no replication process. The server test uses PostgreSQL 17 and loopback HTTP. Both local drivers verify the final tree and history. Times include ordinary filesystem and scheduler variation. The small differences between some medians may change sign on another run.
